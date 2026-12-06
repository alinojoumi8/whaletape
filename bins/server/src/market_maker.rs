//! Paper market making: bots that keep a buy order under the price and a sell
//! order over it on Binance's perpetuals, at Binance's live best bid and ask,
//! and earn the gap when trades take both sides. Never a real order.
//!
//! Three strategies run side by side on BTC, ETH and SOL (`Model`):
//! - `fixed`: a fixed spread, moved by inventory.
//! - `stoikov`: Avellaneda-Stoikov; volatility sets the spread, inventory the centre.
//! - `flow`: `stoikov` on the microprice, leaning away from one-sided taker flow and whale alerts.
//!
//! A quote fills only when a real trade prints *through* its price: a sell at
//! a price below our bid, a buy above our ask. A trade at exactly our price may
//! have filled the orders queued before ours, so it is not counted. A new or
//! moved quote waits `LATENCY_MS` before it can fill, as an order sent over the
//! network would, and the quote it replaces can still fill for that long, as a
//! cancel on its way can. Quotes rest for `refresh_ms` before they move, unless
//! the price runs far from them. Every fill pays Binance's retail maker fee.
//!
//! Each fill is saved (`mm_fill`), with its markouts: how far the middle price
//! moved for or against it 1 s, 10 s and 60 s later. A bot that keeps losing on
//! its markouts is being picked off by traders who know more.
//!
//! A bot's position, cash and fees are the sum of its saved fills, so a restart
//! keeps them; open quotes and markouts still pending are gone, as on a real exchange.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::{Query, State};
use axum::Json;
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::mpsc;
use tokio::time::{sleep, sleep_until, Instant};
use tokio_tungstenite::tungstenite::Message;
use tradoor_store::now_ms;
use tradoor_venues::Venue;

use crate::api::{ApiError, ApiResult, AppState};
use crate::dns::Doh;
use crate::trades;

/// Binance's retail maker fee (VIP 0), paid on every fill.
pub const MAKER_FEE: f64 = 0.0002;
/// A new or moved quote can fill only this long after it was placed.
const LATENCY_MS: i64 = 150;
/// Markout horizons, in milliseconds: 1 s, 10 s and 60 s after a fill.
const MARKOUTS_MS: [i64; 3] = [1_000, 10_000, 60_000];
/// Nothing from Binance for this long means the socket is gone.
const SILENCE: Duration = Duration::from_secs(60);
const RETRY_SECS: [u64; 5] = [1, 3, 5, 10, 30];
/// Binance sends trades on `/market` and the best bid and ask on `/public`; the old `/ws` sends both.
const STREAMS: [(&str, &str); 2] = [
    ("wss://fstream.binance.com/market/ws", "wss://fstream.binance.com/public/ws"),
    ("wss://fstream.binance.com/ws", "wss://fstream.binance.com/ws"),
];

/// Volatility is sampled at most once a second, as an average over about this many samples.
const VOL_SAMPLES: f64 = 300.0;
/// Model bots wait for this many volatility samples before they quote.
const VOL_WARMUP: u64 = 30;
/// A gap longer than this (a reconnect) restarts the volatility sample, so it is not read as one huge move.
const VOL_GAP_MS: i64 = 60_000;
/// Trade flow fades with this time constant.
const FLOW_TAU_MS: f64 = 5_000.0;
/// Flow under this many order sizes reads as weak: it damps the flow signal in quiet markets.
const FLOW_FLOOR_ORDERS: f64 = 20.0;
/// How long a whale confluence alert affects the flow bot before fading to zero.
const WHALE_TTL_MS: i64 = 15 * 60_000;
/// Above this faded whale strength (e.g. |score| >= 3 in its first ~3.75 min), pull the side at risk.
const WHALE_PULL: f64 = 0.75;
const DAY_MS: i64 = 86_400_000;
/// Default UTC daily loss stop per strategy, in USDT (0 disables).
pub const DEFAULT_DAILY_LOSS_USD: f64 = 5_000.0;
const STRATEGIES: [&str; 3] = ["fixed", "stoikov", "flow"];

/// Binance perpetuals' price step, per coin.
fn tick(symbol: &str) -> f64 {
    match symbol {
        "BTCUSDT" => 0.1,
        _ => 0.01,
    }
}

/// Base coin name used by whale alerts (`"BTCUSDT"` -> `"BTC"`).
fn sym_coin(symbol: &str) -> &str {
    symbol.strip_suffix("USDT").unwrap_or(symbol)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WhaleBias {
    Bullish,
    Bearish,
    Conflicted,
}

impl WhaleBias {
    fn name(self) -> &'static str {
        match self {
            Self::Bullish => "bullish",
            Self::Bearish => "bearish",
            Self::Conflicted => "conflicted",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct WhaleAlert {
    bias: WhaleBias,
    score: i32,
    at: i64,
}

/// How a bot sets its centre and spread.
#[derive(Clone, Copy, Debug)]
pub enum Model {
    /// A fixed spread around the middle, moved by inventory (`skew`).
    Fixed,
    /// Avellaneda-Stoikov, in basis points: volatility sets the spread, inventory moves the centre.
    /// `gamma` is risk aversion (per bp), `kappa` how fast fills fall off with distance (per bp),
    /// `horizon_s` the time the risk is held for.
    Stoikov { gamma: f64, kappa: f64, horizon_s: f64 },
    /// Stoikov, centred on the microprice, and leaning away from one-sided trade flow:
    /// the centre moves `lean` half spreads with the flow, and the side the flow hits widens by `widen`.
    Flow { gamma: f64, kappa: f64, horizon_s: f64, lean: f64, widen: f64 },
}

impl Model {
    fn name(&self) -> &'static str {
        match self {
            Self::Fixed => "fixed",
            Self::Stoikov { .. } => "stoikov",
            Self::Flow { .. } => "flow",
        }
    }
}

/// One strategy's settings.
#[derive(Clone, Debug)]
pub struct Params {
    pub strategy: &'static str,
    pub symbol: &'static str,
    pub model: Model,
    /// Distance of each quote from the centre, in basis points (1 bp = 0.01%).
    /// For the model bots it is the smallest half spread they will quote.
    pub half_spread_bps: f64,
    /// Size of each quote, in USDT.
    pub order_usd: f64,
    /// Largest position either way, in USDT; at it the side that would add stops quoting.
    pub max_pos_usd: f64,
    /// How far a full position moves the centre against itself, in half spreads (0 = never).
    pub skew: f64,
    /// A quote is moved only when its price is off by more than this, in basis points.
    pub requote_bps: f64,
    /// A quote rests at least this long before it is moved, unless it is off by more than a half spread.
    pub refresh_ms: i64,
}

/// The bots this server runs: each strategy on BTC, ETH and SOL, same size and caps, so they compare fairly.
pub fn default_bots() -> Vec<Params> {
    let (gamma, kappa, horizon_s) = (0.05, 0.25, 60.0);
    let models = [
        (Model::Fixed, 5.0),
        (Model::Stoikov { gamma, kappa, horizon_s }, 3.0),
        (Model::Flow { gamma, kappa, horizon_s, lean: 1.0, widen: 1.0 }, 3.0),
    ];
    let mut bots = Vec::new();
    for (model, half_spread_bps) in models {
        for symbol in ["BTCUSDT", "ETHUSDT", "SOLUSDT"] {
            bots.push(Params {
                strategy: model.name(),
                symbol,
                model,
                half_spread_bps,
                order_usd: 1_000.0,
                max_pos_usd: 5_000.0,
                skew: 1.0,
                requote_bps: 1.0,
                refresh_ms: 10_000,
            });
        }
    }
    bots
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Book {
    pub bid: f64,
    pub ask: f64,
    pub bid_qty: f64,
    pub ask_qty: f64,
}

impl Book {
    fn mid(&self) -> f64 {
        (self.bid + self.ask) / 2.0
    }
    /// The middle, weighted toward the side with less size on it (where the price is likely to go next).
    fn micro(&self) -> f64 {
        let q = self.bid_qty + self.ask_qty;
        if q > 0.0 { (self.bid * self.ask_qty + self.ask * self.bid_qty) / q } else { self.mid() }
    }
    fn ok(&self) -> bool {
        self.bid > 0.0 && self.ask >= self.bid
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Quote {
    price: f64,
    qty: f64,
    /// When it reaches the exchange and can fill.
    live_at: i64,
    /// When its cancel reaches the exchange; `i64::MAX` while it stands.
    dead_at: i64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Fill {
    pub id: String,
    pub at: i64,
    pub strategy: &'static str,
    pub symbol: &'static str,
    pub buy: bool,
    pub price: f64,
    pub qty: f64,
    pub fee: f64,
    pub mid: f64,
    /// What the fill earned against the middle price, before fees, in USDT.
    pub edge: f64,
    pub pos_after: f64,
}

struct Pending {
    id: String,
    at: i64,
    price: f64,
    buy: bool,
    next: usize,
}

/// One bot: a strategy on one coin.
pub struct Bot {
    pub p: Params,
    pos: f64,
    cash: f64,
    fees: f64,
    edge: f64,
    fills: u64,
    volume: f64,
    bid: Option<Quote>,
    ask: Option<Quote>,
    /// Quotes being cancelled: they can still fill until their `dead_at`.
    old_bid: Option<Quote>,
    old_ask: Option<Quote>,
    book: Book,
    seq: u64,
    pending: Vec<Pending>,
    requotes: u64,
    /// Volatility: variance of the middle's moves, in bp² per second, and its last sample.
    var_s: f64,
    vol_n: u64,
    vol_mid: f64,
    vol_at: i64,
    /// Fading sums of signed and absolute traded USDT (buyers taking = +).
    flow: f64,
    flow_abs: f64,
    flow_at: i64,
    /// Latest whale confluence alert for this coin (used by `Model::Flow`).
    whale: Option<WhaleAlert>,
    /// The half spread last quoted, in bp.
    half_bps: f64,
    /// Last known middle price (loaded from saved fills so restarts value inventory before the first live tick).
    last_mid: f64,
    /// UTC day number (`now / DAY_MS`) and equity at the start of that day, for daily loss stops.
    day_id: i64,
    day_start_equity: f64,
    /// True once this strategy has tripped its daily loss stop for the current UTC day.
    stopped: bool,
}

impl Bot {
    pub fn new(p: Params) -> Self {
        Self {
            p, pos: 0.0, cash: 0.0, fees: 0.0, edge: 0.0, fills: 0, volume: 0.0, bid: None, ask: None, old_bid: None, old_ask: None,
            book: Book::default(), seq: 0, pending: Vec::new(), requotes: 0,
            var_s: 0.0, vol_n: 0, vol_mid: 0.0, vol_at: 0, flow: 0.0, flow_abs: 0.0, flow_at: 0, whale: None, half_bps: 0.0,
            last_mid: 0.0, day_id: 0, day_start_equity: 0.0, stopped: false,
        }
    }

    fn mark(&self) -> f64 {
        if self.book.ok() { self.book.mid() } else { self.last_mid }
    }

    fn equity(&self) -> f64 {
        self.cash + self.pos * self.mark()
    }

    fn day_pnl(&self) -> f64 {
        self.equity() - self.day_start_equity
    }

    /// Rolls the UTC-day equity baseline when the clock enters a new UTC day.
    fn roll_day(&mut self, now: i64) {
        let d = now.div_euclid(DAY_MS);
        if d != self.day_id {
            if self.day_id != 0 {
                self.day_start_equity = self.equity();
            }
            self.day_id = d;
        }
    }

    /// Pulls open quotes immediately (cancels still travel for `LATENCY_MS`).
    fn cancel_quotes(&mut self, now: i64) {
        for (have, old) in [(&mut self.bid, &mut self.old_bid), (&mut self.ask, &mut self.old_ask)] {
            if let Some(q) = have.take().filter(|q| q.live_at <= now) {
                *old = Some(Quote { dead_at: now + LATENCY_MS, ..q });
            }
        }
    }

    /// Records the latest whale confluence alert for this bot's coin.
    pub fn on_whale(&mut self, bias: &str, score: i32, at: i64) {
        let b = match bias.trim().to_ascii_lowercase().as_str() {
            "bullish" => WhaleBias::Bullish,
            "bearish" => WhaleBias::Bearish,
            "conflicted" => WhaleBias::Conflicted,
            _ => return,
        };
        if self.whale.is_none_or(|prev| at >= prev.at) {
            self.whale = Some(WhaleAlert { bias: b, score, at });
        }
    }

    /// Active whale alert as `(directional signal in [-1, 1], conflicted strength in [0, 1])`.
    /// Linearly fades over `WHALE_TTL_MS`.
    fn whale_signal(&self, now: i64) -> (f64, f64) {
        let Some(w) = self.whale else { return (0.0, 0.0) };
        let age = (now - w.at).max(0);
        if age >= WHALE_TTL_MS {
            return (0.0, 0.0);
        }
        let decay = 1.0 - age as f64 / WHALE_TTL_MS as f64;
        let mag = (w.score.abs().max(1) as f64 / 3.0).min(1.0) * decay;
        match w.bias {
            WhaleBias::Bullish => (mag, 0.0),
            WhaleBias::Bearish => (-mag, 0.0),
            WhaleBias::Conflicted => (0.0, decay),
        }
    }

    /// Adds a volatility sample when a second or more has passed.
    fn sample_vol(&mut self, mid: f64, now: i64) {
        let dt = now - self.vol_at;
        if self.vol_at == 0 || dt > VOL_GAP_MS {
            (self.vol_mid, self.vol_at) = (mid, now);
            return;
        }
        if dt < 1_000 {
            return;
        }
        let r = (mid / self.vol_mid).ln() * 1e4;
        let sample = r * r / (dt as f64 / 1e3);
        self.var_s = if self.vol_n == 0 { sample } else { self.var_s + (sample - self.var_s) * 2.0 / (VOL_SAMPLES + 1.0) };
        self.vol_n += 1;
        (self.vol_mid, self.vol_at) = (mid, now);
    }

    /// Adds a trade to the fading flow sums.
    fn add_flow(&mut self, usd: f64, now: i64) {
        let fade = (-((now - self.flow_at).max(0) as f64) / FLOW_TAU_MS).exp();
        self.flow = self.flow * fade + usd;
        self.flow_abs = self.flow_abs * fade + usd.abs();
        self.flow_at = now;
    }

    /// From -1 (all sellers taking) to +1 (all buyers taking); weak flow reads near 0.
    fn flow_signal(&self) -> f64 {
        (self.flow / (self.flow_abs + FLOW_FLOOR_ORDERS * self.p.order_usd)).clamp(-1.0, 1.0)
    }

    /// Avellaneda-Stoikov in bp: `(centre shift, half spread)` for a normalised inventory `inv`, or `None` while warming up.
    fn stoikov(&self, gamma: f64, kappa: f64, horizon_s: f64, inv: f64) -> Option<(f64, f64)> {
        if self.vol_n < VOL_WARMUP {
            return None;
        }
        let var_t = self.var_s * horizon_s;
        let half = (0.5 * (gamma * var_t + 2.0 / gamma * (1.0 + gamma / kappa).ln())).max(self.p.half_spread_bps);
        // Inventory in order sizes, as the model counts it.
        let q = inv * self.p.max_pos_usd / self.p.order_usd;
        let shift = (q * gamma * var_t).clamp(-2.0 * half, 2.0 * half);
        Some((shift, half))
    }

    /// Where the quotes should be now: `(bid, ask, active half spread bp, base half spread bp)`.
    /// Each side is `None` when it must not quote (stopped, at cap, warming up, or pulled by a whale alert).
    fn targets(&self, book: Book, now: i64) -> (Option<Quote>, Option<Quote>, f64, f64) {
        if self.stopped {
            return (None, None, 0.0, 0.0);
        }
        let mid = book.mid();
        let t = tick(self.p.symbol);
        // A long position moves the centre down (sell sooner, buy later), a short one up.
        let inv = (self.pos * mid / self.p.max_pos_usd).clamp(-1.0, 1.0);
        let (centre, half_bid, half_ask, base_half, pull_bid, pull_ask) = match self.p.model {
            Model::Fixed => {
                let h = self.p.half_spread_bps;
                (mid * (1.0 - self.p.skew * inv * h / 1e4), h, h, h, false, false)
            }
            Model::Stoikov { gamma, kappa, horizon_s } => {
                let Some((shift, h)) = self.stoikov(gamma, kappa, horizon_s, inv) else { return (None, None, 0.0, 0.0) };
                (mid * (1.0 - shift / 1e4), h, h, h, false, false)
            }
            Model::Flow { gamma, kappa, horizon_s, lean, widen } => {
                let Some((shift, h)) = self.stoikov(gamma, kappa, horizon_s, inv) else { return (None, None, 0.0, 0.0) };
                let f = self.flow_signal();
                let (w, conflict) = self.whale_signal(now);
                // Buyers taking or bullish whale alert: lean up and widen (or pull) the ask; opposite for sellers/bearish.
                // Keep exit quotes open when already heavily loaded (>50% of cap) in the alert's direction.
                let dir = (f + 0.5 * w).clamp(-1.5, 1.5);
                let centre = book.micro() * (1.0 + (lean * dir * h - shift) / 1e4);
                let hb = h * (1.0 + widen * ((-f).max(0.0) + (-w).max(0.0) + conflict));
                let ha = h * (1.0 + widen * (f.max(0.0) + w.max(0.0) + conflict));
                (centre, hb, ha, h, w <= -WHALE_PULL && inv >= -0.5, w >= WHALE_PULL && inv <= 0.5)
            }
        };
        // Never cross the book: a maker order sits at or behind the best price.
        let bid = ((centre * (1.0 - half_bid / 1e4)) / t).floor() * t;
        let bid = bid.min(book.bid);
        let ask = ((centre * (1.0 + half_ask / 1e4)) / t).ceil() * t;
        let ask = ask.max(book.ask);
        let qty = self.p.order_usd / mid;
        let pos_usd = self.pos * mid;
        let room_buy = self.p.max_pos_usd - pos_usd;
        let room_sell = self.p.max_pos_usd + pos_usd;
        let side = |price: f64, room: f64, pull: bool| {
            (!pull && room > 1.0).then(|| Quote { price, qty: qty.min(room / mid), live_at: 0, dead_at: i64::MAX })
        };
        let (qb, qa) = (side(bid, room_buy, pull_bid), side(ask, room_sell, pull_ask));
        let half = match (qb.is_some(), qa.is_some()) {
            (true, true) => half_bid.min(half_ask),
            (true, false) => half_bid,
            (false, true) => half_ask,
            (false, false) => base_half,
        };
        (qb, qa, half, base_half)
    }

    /// A new best bid and ask: move quotes that are off, and return markouts now due as `(fill id, horizon index, bps)`.
    pub fn on_book(&mut self, book: Book, now: i64) -> Vec<(String, usize, f64)> {
        if !book.ok() {
            return Vec::new();
        }
        self.book = book;
        self.last_mid = book.mid();
        self.sample_vol(book.mid(), now);
        let (want_bid, want_ask, half, base_half) = self.targets(book, now);
        self.half_bps = half;
        let (requote, refresh) = (self.p.requote_bps, self.p.refresh_ms);
        let whale_at = matches!(self.p.model, Model::Flow { .. }).then_some(self.whale).flatten().map(|w| w.at);
        let off = |have: &Option<Quote>, want: &Option<Quote>| match (have, want) {
            (Some(h), Some(w)) => {
                let bps = (h.price - w.price).abs() / w.price * 1e4;
                let placed = h.live_at - LATENCY_MS;
                let fresh_whale = whale_at.is_some_and(|t| t > placed);
                (bps > requote && (now >= placed + refresh || fresh_whale)) || bps > base_half
            }
            (None, None) => false,
            _ => true,
        };
        let replace = |have: &mut Option<Quote>, old: &mut Option<Quote>, want: Option<Quote>| {
            if let Some(q) = have.take().filter(|q| q.live_at <= now) {
                *old = Some(Quote { dead_at: now + LATENCY_MS, ..q });
            }
            *have = want.map(|q| Quote { live_at: now + LATENCY_MS, ..q });
        };
        if off(&self.bid, &want_bid) {
            replace(&mut self.bid, &mut self.old_bid, want_bid);
            self.requotes += 1;
        }
        if off(&self.ask, &want_ask) {
            replace(&mut self.ask, &mut self.old_ask, want_ask);
            self.requotes += 1;
        }
        let mid = book.mid();
        let mut due = Vec::new();
        self.pending.retain_mut(|f| {
            while f.next < MARKOUTS_MS.len() && now >= f.at + MARKOUTS_MS[f.next] {
                let dir = if f.buy { 1.0 } else { -1.0 };
                due.push((f.id.clone(), f.next, dir * (mid - f.price) / f.price * 1e4));
                f.next += 1;
            }
            f.next < MARKOUTS_MS.len()
        });
        due
    }

    /// A trade printed: fill a live quote it went through.
    pub fn on_trade(&mut self, price: f64, qty: f64, buyer_took: bool, now: i64) -> Option<Fill> {
        self.add_flow(if buyer_took { price * qty } else { -price * qty }, now);
        let mid = self.book.mid();
        if mid <= 0.0 {
            return None;
        }
        let buy = !buyer_took;
        let fills = |q: &Option<Quote>| q.is_some_and(|q| now >= q.live_at && now < q.dead_at && if buy { price < q.price } else { price > q.price });
        let (cur, old) = if buy { (&mut self.bid, &mut self.old_bid) } else { (&mut self.ask, &mut self.old_ask) };
        let quote = if fills(cur) {
            cur
        } else if fills(old) {
            old
        } else {
            return None;
        };
        let q = quote.as_mut()?;
        let fill_qty = q.qty.min(qty);
        let fill_price = q.price;
        q.qty -= fill_qty;
        if q.qty * fill_price < 1.0 {
            *quote = None;
        }
        let dir = if buy { 1.0 } else { -1.0 };
        let notional = fill_qty * fill_price;
        let fee = notional * MAKER_FEE;
        self.pos += dir * fill_qty;
        self.cash -= dir * notional + fee;
        self.fees += fee;
        let edge = dir * (mid - fill_price) * fill_qty;
        self.edge += edge;
        self.fills += 1;
        self.volume += notional;
        self.seq += 1;
        let id = format!("{}:{}:{now}:{}", self.p.strategy, self.p.symbol, self.seq);
        self.pending.push(Pending { id: id.clone(), at: now, price: fill_price, buy, next: 0 });
        Some(Fill { id, at: now, strategy: self.p.strategy, symbol: self.p.symbol, buy, price: fill_price, qty: fill_qty, fee, mid, edge, pos_after: self.pos })
    }

    fn json(&self, now: i64, stopped_at: Option<i64>) -> Value {
        let mid = self.mark();
        let equity = self.cash + self.pos * mid;
        let q = |o: &Option<Quote>| o.map(|q| json!({ "price": q.price, "qty": q.qty }));
        let whale = if matches!(self.p.model, Model::Flow { .. }) {
            let (w_dir, w_conf) = self.whale_signal(now);
            self.whale.filter(|_| w_dir != 0.0 || w_conf > 0.0).map(|w| {
                let inv = if mid > 0.0 { (self.pos * mid / self.p.max_pos_usd).clamp(-1.0, 1.0) } else { 0.0 };
                let pulled = if w_dir >= WHALE_PULL && inv <= 0.5 {
                    Some("ask")
                } else if w_dir <= -WHALE_PULL && inv >= -0.5 {
                    Some("bid")
                } else {
                    None
                };
                json!({
                    "bias": w.bias.name(),
                    "score": w.score,
                    "signal": w_dir,
                    "conflict": w_conf,
                    "ageSec": (now - w.at).max(0) / 1_000,
                    "pulledSide": pulled,
                })
            })
        } else {
            None
        };
        json!({
            "strategy": self.p.strategy,
            "symbol": self.p.symbol,
            "params": {
                "model": format!("{:?}", self.p.model),
                "halfSpreadBps": self.p.half_spread_bps, "orderUsd": self.p.order_usd,
                "maxPosUsd": self.p.max_pos_usd, "skew": self.p.skew, "makerFee": MAKER_FEE,
            },
            "halfBps": self.half_bps,
            "vol1mBps": (self.vol_n >= VOL_WARMUP).then(|| (self.var_s * 60.0).sqrt()),
            "warmingUp": !matches!(self.p.model, Model::Fixed) && self.vol_n < VOL_WARMUP,
            "stopped": self.stopped,
            "stoppedAt": stopped_at,
            "flow": self.flow_signal(),
            "whale": whale,
            "mid": (mid > 0.0).then_some(mid),
            "bid": q(&self.bid),
            "ask": q(&self.ask),
            "pos": self.pos,
            "posUsd": self.pos * mid,
            "pnl": equity,
            "dayPnl": self.day_pnl(),
            "edge": self.edge,
            "fees": self.fees,
            "inventoryPnl": equity + self.fees - self.edge,
            "fills": self.fills,
            "volumeUsd": self.volume,
            "requotes": self.requotes,
        })
    }
}

enum Write {
    Fill(Fill),
    Markout(String, usize, f64),
}

struct Engine {
    bots: Vec<Bot>,
    /// Per-strategy daily loss stop latches: `strategy -> (utc_day_id, tripped_at_ms)`.
    stopped: HashMap<&'static str, (i64, i64)>,
}

impl Engine {
    fn new(bots: Vec<Bot>) -> Self {
        Self { bots, stopped: HashMap::new() }
    }

    /// Advances UTC day baselines, clears expired daily stops at UTC midnight, and trips any strategy
    /// whose combined UTC-day PnL has reached `-limit`.
    fn eval_stops(&mut self, limit: f64, now: i64) {
        let today = now.div_euclid(DAY_MS);
        for b in &mut self.bots {
            b.roll_day(now);
        }
        self.stopped.retain(|_, (d, _)| *d == today);
        if limit > 0.0 {
            for &s in &STRATEGIES {
                if self.stopped.contains_key(s) {
                    continue;
                }
                let priced = self.bots.iter().filter(|b| b.p.strategy == s).all(|b| b.pos.abs() < 1e-12 || b.mark() > 0.0);
                if !priced {
                    continue;
                }
                let day_pnl: f64 = self.bots.iter().filter(|b| b.p.strategy == s).map(Bot::day_pnl).sum();
                if day_pnl <= -limit {
                    self.stopped.insert(s, (today, now));
                    for b in self.bots.iter_mut().filter(|b| b.p.strategy == s) {
                        b.stopped = true;
                        b.cancel_quotes(now);
                    }
                    tracing::warn!(strategy = s, day_pnl, limit, "market maker daily loss stop tripped");
                }
            }
        }
        for b in &mut self.bots {
            b.stopped = self.stopped.contains_key(b.p.strategy);
        }
    }
}

pub struct MarketMaker {
    engine: Mutex<Engine>,
    on: bool,
    daily_loss_limit_usd: f64,
}

impl MarketMaker {
    pub fn new(mode: &str, daily_loss_limit_usd: f64) -> Arc<Self> {
        let on = matches!(mode.trim().to_ascii_lowercase().as_str(), "paper" | "on" | "true" | "1");
        let limit = if daily_loss_limit_usd.is_finite() && daily_loss_limit_usd > 0.0 { daily_loss_limit_usd } else { 0.0 };
        Arc::new(Self { engine: Mutex::new(Engine::new(default_bots().into_iter().map(Bot::new).collect())), on, daily_loss_limit_usd: limit })
    }

    /// Passes a fired whale confluence alert to the bots on that coin (used by `flow`).
    pub fn on_whale_alert(&self, coin: &str, bias: &str, score: i32, now: i64) {
        if !self.on {
            return;
        }
        let Ok(mut eng) = self.engine.lock() else { return };
        for b in eng.bots.iter_mut().filter(|b| sym_coin(b.p.symbol).eq_ignore_ascii_case(coin)) {
            b.on_whale(bias, score, now);
        }
    }

    /// Starts the bots: loads their saved fills and recent whale alerts, then follows Binance for as long as the server runs.
    pub fn start(self: &Arc<Self>, pool: deadpool_postgres::Pool, doh: Arc<Doh>, whales: Arc<crate::whale_alerts::ConfluenceAlerts>) {
        if !self.on {
            return;
        }
        if let Ok(mut eng) = self.engine.lock() {
            for b in &mut eng.bots {
                if let Some(rec) = whales.recent(Some(sym_coin(b.p.symbol)), 1).into_iter().next() {
                    b.on_whale(&rec.bias, rec.raw_score.unwrap_or(rec.score), rec.at);
                }
            }
        }
        let mm = self.clone();
        tokio::spawn(async move {
            mm.load(&pool).await;
            let (tx, rx) = mpsc::unbounded_channel();
            tokio::spawn(writer(pool, rx));
            let (mut attempt, mut at) = (0usize, 0usize);
            loop {
                match mm.session(STREAMS[at % STREAMS.len()], &doh, &tx).await {
                    Ok(()) => attempt = 0,
                    Err(e) => {
                        tracing::warn!(error = %e, "market maker stream lost");
                        sleep(Duration::from_secs(RETRY_SECS[attempt.min(RETRY_SECS.len() - 1)])).await;
                        (attempt, at) = (attempt + 1, at + 1);
                    }
                }
                // A gap in the stream: the quotes were not watched, so they are gone.
                if let Ok(mut eng) = mm.engine.lock() {
                    for b in &mut eng.bots {
                        b.bid = None;
                        b.ask = None;
                        b.old_bid = None;
                        b.old_ask = None;
                    }
                }
            }
        });
    }

    async fn load(&self, pool: &deadpool_postgres::Pool) {
        let Ok(c) = pool.get().await else { return };
        let now = now_ms();
        let today = now.div_euclid(DAY_MS);
        let day_start = today * DAY_MS;
        let rows = c
            .query(
                "SELECT strategy, symbol,
                        COALESCE(SUM(CASE WHEN side = 'buy' THEN qty ELSE -qty END), 0),
                        COALESCE(SUM(CASE WHEN side = 'buy' THEN -qty * price ELSE qty * price END) - SUM(fee), 0),
                        COALESCE(SUM(fee), 0), COALESCE(SUM(edge), 0), COUNT(*), COALESCE(SUM(qty * price), 0),
                        (SELECT f2.mid FROM mm_fill f2 WHERE f2.strategy = mm_fill.strategy AND f2.symbol = mm_fill.symbol ORDER BY f2.at DESC LIMIT 1)
                 FROM mm_fill GROUP BY strategy, symbol",
                &[],
            )
            .await
            .unwrap_or_default();
        let prev_rows = c
            .query(
                "SELECT strategy, symbol,
                        COALESCE(SUM(CASE WHEN side = 'buy' THEN qty ELSE -qty END), 0),
                        COALESCE(SUM(CASE WHEN side = 'buy' THEN -qty * price ELSE qty * price END) - SUM(fee), 0),
                        (SELECT f2.mid FROM mm_fill f2 WHERE f2.strategy = mm_fill.strategy AND f2.symbol = mm_fill.symbol AND f2.at < $1 ORDER BY f2.at DESC LIMIT 1)
                 FROM mm_fill WHERE at < $1 GROUP BY strategy, symbol",
                &[&day_start],
            )
            .await
            .unwrap_or_default();
        let mut prev_eq: HashMap<(String, String), f64> = HashMap::new();
        for r in prev_rows {
            let (s, sym): (String, String) = (r.get(0), r.get(1));
            let (pos, cash, mid): (f64, f64, Option<f64>) = (r.get(2), r.get(3), r.get(4));
            prev_eq.insert((s, sym), cash + pos * mid.unwrap_or(0.0));
        }
        let Ok(mut eng) = self.engine.lock() else { return };
        for b in &mut eng.bots {
            b.day_id = today;
            b.day_start_equity = prev_eq.get(&(b.p.strategy.to_string(), b.p.symbol.to_string())).copied().unwrap_or(0.0);
        }
        for r in rows {
            let (s, sym): (String, String) = (r.get(0), r.get(1));
            if let Some(b) = eng.bots.iter_mut().find(|b| b.p.strategy == s && b.p.symbol == sym) {
                b.pos = r.get(2);
                b.cash = r.get(3);
                b.fees = r.get(4);
                b.edge = r.get(5);
                b.fills = r.get::<_, i64>(6) as u64;
                b.volume = r.get(7);
                b.last_mid = r.get::<_, Option<f64>>(8).unwrap_or(0.0);
            }
        }
        eng.eval_stops(self.daily_loss_limit_usd, now);
        tracing::info!(bots = eng.bots.len(), daily_loss_limit_usd = self.daily_loss_limit_usd, "market maker loaded");
    }

    async fn session(&self, (trade_url, book_url): (&'static str, &'static str), doh: &Doh, tx: &mpsc::UnboundedSender<Write>) -> anyhow::Result<()> {
        let symbols: Vec<String> = {
            let eng = self.engine.lock().map_err(|_| anyhow::anyhow!("poisoned"))?;
            let mut s: Vec<String> = eng.bots.iter().map(|b| b.p.symbol.to_string()).collect();
            s.sort();
            s.dedup();
            s
        };
        let connect = |url: &'static str| async move {
            tokio::time::timeout(Duration::from_secs(15), doh.connect_ws(url)).await.map_err(|_| anyhow::anyhow!("connecting timed out"))?
        };
        let mut tws = connect(trade_url).await?;
        for frame in trades::subscribe(Venue::BinancePerp, &symbols) {
            tws.send(Message::text(frame)).await?;
        }
        let mut bws = connect(book_url).await?;
        let books: Vec<String> = symbols.iter().map(|s| format!("\"{}@bookTicker\"", s.to_lowercase())).collect();
        bws.send(Message::text(format!("{{\"method\":\"SUBSCRIBE\",\"params\":[{}],\"id\":3}}", books.join(",")))).await?;
        tracing::info!(trade_url, book_url, "market maker quoting on Binance's live book (paper)");
        let (mut heard_t, mut heard_b) = (Instant::now(), Instant::now());
        loop {
            tokio::select! {
                frame = tws.next() => {
                    let Some(frame) = frame else { return Ok(()) };
                    heard_t = Instant::now();
                    let text = match frame? {
                        Message::Text(t) => t.to_string(),
                        Message::Close(_) => return Ok(()),
                        _ => continue,
                    };
                    self.on_frame(&text, tx)?;
                }
                frame = bws.next() => {
                    let Some(frame) = frame else { return Ok(()) };
                    heard_b = Instant::now();
                    let text = match frame? {
                        Message::Text(t) => t.to_string(),
                        Message::Close(_) => return Ok(()),
                        _ => continue,
                    };
                    self.on_frame(&text, tx)?;
                }
                () = sleep_until(heard_t.min(heard_b) + SILENCE) => anyhow::bail!("nothing heard for {} seconds", SILENCE.as_secs()),
            }
        }
    }

    /// One frame from either socket: a best bid and ask, or trades.
    fn on_frame(&self, text: &str, tx: &mpsc::UnboundedSender<Write>) -> anyhow::Result<()> {
        let now = now_ms();
        let mut eng = self.engine.lock().map_err(|_| anyhow::anyhow!("poisoned"))?;
        eng.eval_stops(self.daily_loss_limit_usd, now);
        if let Some((sym, book)) = book_ticker(text) {
            for b in eng.bots.iter_mut().filter(|b| b.p.symbol == sym) {
                for (id, i, bps) in b.on_book(book, now) {
                    let _ = tx.send(Write::Markout(id, i, bps));
                }
            }
        }
        for (sym, price, qty, buyer_took) in trades::prints(Venue::BinancePerp, text) {
            for b in eng.bots.iter_mut().filter(|b| b.p.symbol == sym) {
                if let Some(f) = b.on_trade(price, qty, buyer_took, now) {
                    let _ = tx.send(Write::Fill(f));
                }
            }
        }
        eng.eval_stops(self.daily_loss_limit_usd, now);
        Ok(())
    }
}

/// `{"e":"bookTicker","s":"BTCUSDT","b":"84000.1","B":"3","a":"84000.2","A":"1"}`
fn book_ticker(text: &str) -> Option<(String, Book)> {
    let v: Value = serde_json::from_str(text).ok()?;
    let v = v.get("data").unwrap_or(&v);
    (v["e"].as_str()? == "bookTicker").then_some(())?;
    let num = |k: &str| v[k].as_str().and_then(|s| s.parse::<f64>().ok());
    let book = Book { bid: num("b")?, ask: num("a")?, bid_qty: num("B").unwrap_or(0.0), ask_qty: num("A").unwrap_or(0.0) };
    Some((v["s"].as_str()?.to_owned(), book))
}

/// Saves fills and markouts in order, off the stream's path.
async fn writer(pool: deadpool_postgres::Pool, mut rx: mpsc::UnboundedReceiver<Write>) {
    while let Some(w) = rx.recv().await {
        let res = async {
            let c = pool.get().await?;
            match w {
                Write::Fill(f) => {
                    c.execute(
                        "INSERT INTO mm_fill (id, at, strategy, symbol, side, price, qty, fee, mid, edge, pos_after)
                         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11) ON CONFLICT (id) DO NOTHING",
                        &[&f.id, &f.at, &f.strategy, &f.symbol, &(if f.buy { "buy" } else { "sell" }), &f.price, &f.qty, &f.fee, &f.mid, &f.edge, &f.pos_after],
                    )
                    .await?;
                }
                Write::Markout(id, i, bps) => {
                    let sql = ["UPDATE mm_fill SET mo_1s = $2 WHERE id = $1", "UPDATE mm_fill SET mo_10s = $2 WHERE id = $1", "UPDATE mm_fill SET mo_60s = $2 WHERE id = $1"];
                    c.execute(sql[i.min(2)], &[&id, &bps]).await?;
                }
            }
            anyhow::Ok(())
        }
        .await;
        if let Err(e) = res {
            tracing::warn!(error = %e, "market maker: could not save");
        }
    }
}

fn db_error(e: impl std::fmt::Display) -> ApiError {
    tracing::warn!(error = %e, "market maker query failed");
    ApiError(axum::http::StatusCode::SERVICE_UNAVAILABLE, "market maker data is not available right now".to_string())
}

#[derive(Deserialize)]
pub struct MmQuery {
    pub hours: Option<i64>,
}

/// Combines per-coin inventory series into a single strategy series `[at, netPosUsd, grossPosUsd]`.
fn merge_strategy_inventory(coin_series: &[&Vec<(i64, f64)>], now: i64, cur_net: f64, cur_gross: f64) -> Vec<Value> {
    let mut times: Vec<i64> = coin_series.iter().flat_map(|s| s.iter().map(|(t, _)| *t)).collect();
    times.sort_unstable();
    times.dedup();
    if times.is_empty() {
        return if cur_gross > 0.0 { vec![json!([now, cur_net, cur_gross])] } else { Vec::new() };
    }
    let mut idx = vec![0usize; coin_series.len()];
    let mut last = vec![0.0f64; coin_series.len()];
    let mut out = Vec::with_capacity(times.len() + 1);
    for t in times {
        let (mut net, mut gross) = (0.0, 0.0);
        for (i, s) in coin_series.iter().enumerate() {
            while idx[i] < s.len() && s[idx[i]].0 <= t {
                last[i] = s[idx[i]].1;
                idx[i] += 1;
            }
            net += last[i];
            gross += last[i].abs();
        }
        out.push(json!([t, net, gross]));
    }
    out.push(json!([now, cur_net, cur_gross]));
    out
}

/// `GET /api/market-maker?hours=24`: each strategy and bot now, with fills, markouts and inventory history over the window.
pub async fn get_market_maker(State(state): State<AppState>, Query(q): Query<MmQuery>) -> ApiResult<Json<Value>> {
    let hours = q.hours.unwrap_or(24).clamp(1, 24 * 90);
    let now = now_ms();
    let since = now - hours * 3_600_000;
    let bucket_ms = ((hours * 3_600_000) / 60).max(10_000);
    let mm = &state.market_maker;
    let (mut bots, stopped_map): (Vec<Value>, HashMap<&'static str, i64>) = mm
        .engine
        .lock()
        .map(|mut eng| {
            eng.eval_stops(mm.daily_loss_limit_usd, now);
            let stopped: HashMap<&'static str, i64> = eng.stopped.iter().map(|(&k, &(_, at))| (k, at)).collect();
            let list = eng.bots.iter().map(|b| b.json(now, stopped.get(b.p.strategy).copied())).collect();
            (list, stopped)
        })
        .unwrap_or_default();
    let c = state.pool.get().await.map_err(db_error)?;
    let rows = c
        .query(
            "SELECT strategy, symbol, COUNT(*), COALESCE(SUM(qty * price), 0), COALESCE(SUM(edge), 0), COALESCE(SUM(fee), 0),
                    AVG(mo_1s), AVG(mo_10s), AVG(mo_60s), COUNT(mo_60s)
             FROM mm_fill WHERE at >= $1 GROUP BY strategy, symbol",
            &[&since],
        )
        .await
        .map_err(db_error)?;
    let mut window: HashMap<(String, String), Value> = HashMap::new();
    for r in rows {
        window.insert(
            (r.get(0), r.get(1)),
            json!({
                "fills": r.get::<_, i64>(2), "volumeUsd": r.get::<_, f64>(3), "edge": r.get::<_, f64>(4), "fees": r.get::<_, f64>(5),
                "markoutBps": { "1s": r.get::<_, Option<f64>>(6), "10s": r.get::<_, Option<f64>>(7), "60s": r.get::<_, Option<f64>>(8) },
                "graded60s": r.get::<_, i64>(9),
            }),
        );
    }
    let strat_rows = c
        .query(
            "SELECT strategy, COUNT(*), COALESCE(SUM(qty * price), 0), COALESCE(SUM(edge), 0), COALESCE(SUM(fee), 0),
                    AVG(mo_1s), AVG(mo_10s), AVG(mo_60s), COUNT(mo_60s)
             FROM mm_fill WHERE at >= $1 GROUP BY strategy",
            &[&since],
        )
        .await
        .map_err(db_error)?;
    let mut strat_window: HashMap<String, Value> = HashMap::new();
    for r in strat_rows {
        strat_window.insert(
            r.get(0),
            json!({
                "fills": r.get::<_, i64>(1), "volumeUsd": r.get::<_, f64>(2), "edge": r.get::<_, f64>(3), "fees": r.get::<_, f64>(4),
                "markoutBps": { "1s": r.get::<_, Option<f64>>(5), "10s": r.get::<_, Option<f64>>(6), "60s": r.get::<_, Option<f64>>(7) },
                "graded60s": r.get::<_, i64>(8),
            }),
        );
    }
    let inv_rows = c
        .query(
            "SELECT strategy, symbol, at, pos_after * mid
             FROM (
                 SELECT DISTINCT ON (strategy, symbol, at / $2)
                        strategy, symbol, at, pos_after, mid
                 FROM mm_fill
                 WHERE at >= $1
                 ORDER BY strategy, symbol, at / $2, at DESC
             ) s
             ORDER BY strategy, symbol, at ASC",
            &[&since, &bucket_ms],
        )
        .await
        .map_err(db_error)?;
    let mut inv_series: HashMap<(String, String), Vec<(i64, f64)>> = HashMap::new();
    for r in inv_rows {
        inv_series.entry((r.get(0), r.get(1))).or_default().push((r.get(2), r.get(3)));
    }
    for b in &mut bots {
        let key = (b["strategy"].as_str().unwrap_or("").to_string(), b["symbol"].as_str().unwrap_or("").to_string());
        b["window"] = window.remove(&key).unwrap_or(Value::Null);
        let cur_pos = b["posUsd"].as_f64().unwrap_or(0.0);
        let mut pts: Vec<Value> = inv_series.get(&key).map(|v| v.iter().map(|(t, p)| json!([t, p])).collect()).unwrap_or_default();
        if !pts.is_empty() || cur_pos.abs() > 0.01 {
            pts.push(json!([now, cur_pos]));
        }
        b["inventorySeries"] = Value::Array(pts);
    }
    let strategies: Vec<Value> = STRATEGIES
        .iter()
        .map(|&s| {
            let members: Vec<&Value> = bots.iter().filter(|b| b["strategy"].as_str() == Some(s)).collect();
            let sum_f = |k: &str| members.iter().map(|b| b[k].as_f64().unwrap_or(0.0)).sum::<f64>();
            let fills: u64 = members.iter().map(|b| b["fills"].as_u64().unwrap_or(0)).sum();
            let pos_usd = sum_f("posUsd");
            let gross_pos_usd: f64 = members.iter().map(|b| b["posUsd"].as_f64().unwrap_or(0.0).abs()).sum();
            let max_pos_usd: f64 = members.iter().map(|b| b["params"]["maxPosUsd"].as_f64().unwrap_or(0.0)).sum();
            let coin_refs: Vec<&Vec<(i64, f64)>> = members
                .iter()
                .filter_map(|b| inv_series.get(&(s.to_string(), b["symbol"].as_str().unwrap_or("").to_string())))
                .collect();
            let series = merge_strategy_inventory(&coin_refs, now, pos_usd, gross_pos_usd);
            let stopped_at = stopped_map.get(s).copied();
            json!({
                "strategy": s,
                "pnl": sum_f("pnl"),
                "dayPnl": sum_f("dayPnl"),
                "edge": sum_f("edge"),
                "fees": sum_f("fees"),
                "inventoryPnl": sum_f("inventoryPnl"),
                "fills": fills,
                "volumeUsd": sum_f("volumeUsd"),
                "posUsd": pos_usd,
                "grossPosUsd": gross_pos_usd,
                "maxPosUsd": max_pos_usd,
                "dailyLossLimitUsd": mm.daily_loss_limit_usd,
                "stopped": stopped_at.is_some(),
                "stoppedAt": stopped_at,
                "window": strat_window.remove(s).unwrap_or(Value::Null),
                "inventorySeries": series,
            })
        })
        .collect();
    Ok(Json(json!({
        "on": mm.on,
        "hours": hours,
        "now": now,
        "dailyLossLimitUsd": mm.daily_loss_limit_usd,
        "strategies": strategies,
        "bots": bots,
        "paperOnly": true,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bot() -> Bot {
        Bot::new(default_bots().remove(0))
    }

    fn bk(bid: f64, ask: f64) -> Book {
        Book { bid, ask, bid_qty: 1.0, ask_qty: 1.0 }
    }

    fn model_bot(name: &str) -> Bot {
        Bot::new(default_bots().into_iter().find(|p| p.strategy == name && p.symbol == "BTCUSDT").unwrap())
    }

    /// Feeds `n` one-second book updates that wiggle by `step` bp, starting at `t0`; returns the time after.
    fn warm(b: &mut Bot, n: i64, step: f64, t0: i64) -> i64 {
        for i in 0..n {
            let sign = if i % 2 == 0 { 1.0 } else { -1.0 };
            let m = 100_000.0 * (1.0 + sign * step / 1e4);
            b.on_book(bk(m - 0.05, m + 0.05), t0 + i * 1_000);
        }
        t0 + n * 1_000
    }

    #[test]
    fn quotes_sit_around_the_middle_and_never_cross() {
        let mut b = bot();
        b.on_book(bk(100_000.0, 100_000.1), 0);
        let (bid, ask) = (b.bid.unwrap(), b.ask.unwrap());
        assert!(bid.price < 100_000.0 && ask.price > 100_000.1);
        // 5 bp from the middle each side.
        assert!((100_000.05 - bid.price - 50.0).abs() < 0.2, "bid {}", bid.price);
        assert!((ask.price - 100_000.05 - 50.0).abs() < 0.2, "ask {}", ask.price);
        assert!((bid.qty * bid.price - 1_000.0).abs() < 1.0);
    }

    #[test]
    fn fills_only_through_the_price_and_after_latency() {
        let mut b = bot();
        b.on_book(bk(100_000.0, 100_000.1), 0);
        let bid = b.bid.unwrap().price;
        // Too early: the quote is still on its way.
        assert!(b.on_trade(bid - 1.0, 1.0, false, 10).is_none());
        // At exactly our price: others were in the queue first.
        assert!(b.on_trade(bid, 1.0, false, 1_000).is_none());
        // A buyer taking the ask side does not fill our bid.
        assert!(b.on_trade(bid - 1.0, 1.0, true, 1_000).is_none());
        // A seller through our bid fills it, partly when the trade is small.
        let f = b.on_trade(bid - 1.0, 0.004, false, 1_000).unwrap();
        assert!(f.buy && f.price == bid && (f.qty - 0.004).abs() < 1e-12);
        assert!((f.fee - 0.004 * bid * MAKER_FEE).abs() < 1e-9);
        assert!(f.edge > 0.0, "bought under the middle");
        assert!((b.pos - 0.004).abs() < 1e-12);
    }

    #[test]
    fn quotes_rest_until_refresh_and_a_cancelled_one_can_still_fill() {
        let mut b = bot();
        b.on_book(bk(100_000.0, 100_000.1), 0);
        let first = b.bid.unwrap().price;
        // 2 bp later, 1 s on: it rests (refresh is 10 s, and 2 bp is under a half spread).
        b.on_book(bk(100_020.0, 100_020.1), 1_000);
        assert_eq!(b.bid.unwrap().price, first);
        // After the refresh time it moves; the old one can fill while its cancel travels.
        b.on_book(bk(100_020.0, 100_020.1), 11_000);
        assert!(b.bid.unwrap().price > first);
        let f = b.on_trade(first - 1.0, 1.0, false, 11_050).unwrap();
        assert_eq!(f.price, first);
        // A far move (over a half spread) moves it at once.
        let mut b = bot();
        b.on_book(bk(100_000.0, 100_000.1), 0);
        b.on_book(bk(100_100.0, 100_100.1), 500);
        assert!(b.bid.unwrap().price > 100_000.0);
    }

    #[test]
    fn a_long_position_moves_quotes_down_and_stops_buying_at_the_cap() {
        let mut b = bot();
        let book = bk(100_000.0, 100_000.1);
        b.on_book(book, 0);
        let flat_bid = b.bid.unwrap().price;
        b.pos = 0.025; // $2,500 long: half the cap
        b.on_book(book, 20_000);
        assert!(b.bid.unwrap().price < flat_bid);
        b.pos = 0.05; // at the cap
        b.on_book(book, 40_000);
        assert!(b.bid.is_none(), "no more buying");
        assert!(b.ask.is_some(), "still selling");
    }

    #[test]
    fn markouts_come_due_at_1_10_and_60_seconds() {
        let mut b = bot();
        let book = bk(100_000.0, 100_000.1);
        b.on_book(book, 0);
        let bid = b.bid.unwrap().price;
        b.on_trade(bid - 1.0, 1.0, false, 1_000).unwrap();
        assert!(b.on_book(book, 1_500).is_empty());
        let due = b.on_book(book, 2_000);
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].1, 0);
        assert!(due[0].2 > 0.0, "bought under the middle that held");
        assert_eq!(b.on_book(book, 61_000).len(), 2);
        assert!(b.on_book(book, 100_000).is_empty());
    }

    #[test]
    fn pnl_splits_into_edge_inventory_and_fees() {
        let mut b = bot();
        b.on_book(bk(100_000.0, 100_000.1), 0);
        let (bid, ask) = (b.bid.unwrap().price, b.ask.unwrap().price);
        b.on_trade(bid - 1.0, 0.005, false, 1_000).unwrap();
        b.on_trade(ask + 1.0, 0.005, true, 1_000).unwrap();
        let v = b.json(1_000, None);
        let (pnl, edge, fees, inv) = (v["pnl"].as_f64().unwrap(), v["edge"].as_f64().unwrap(), v["fees"].as_f64().unwrap(), v["inventoryPnl"].as_f64().unwrap());
        assert!((pnl - (edge - fees + inv)).abs() < 1e-9);
        assert!(edge > fees, "a round trip at 5 bp each side beats 2 bp fees each side");
        assert!(b.pos.abs() < 1e-12);
    }

    #[test]
    fn reads_binance_book_ticker() {
        let t = r#"{"e":"bookTicker","u":1,"s":"BTCUSDT","b":"84000.10","B":"3.1","a":"84000.20","A":"1.2","T":1,"E":1}"#;
        assert_eq!(book_ticker(t), Some(("BTCUSDT".into(), Book { bid: 84_000.1, ask: 84_000.2, bid_qty: 3.1, ask_qty: 1.2 })));
        assert_eq!(book_ticker(r#"{"e":"aggTrade","s":"BTCUSDT"}"#), None);
    }

    #[test]
    fn model_bots_wait_for_volatility_then_quote_wider_when_it_is_wild() {
        let mut calm = model_bot("stoikov");
        calm.on_book(bk(100_000.0, 100_000.1), 0);
        assert!(calm.bid.is_none(), "no quotes while warming up");
        let t = warm(&mut calm, 40, 0.5, 1_000);
        assert!(calm.bid.is_some() && calm.ask.is_some());
        assert!(calm.half_bps >= 3.0, "never under the floor: {}", calm.half_bps);
        let mut wild = model_bot("stoikov");
        warm(&mut wild, 40, 10.0, 1_000);
        assert!(wild.half_bps > calm.half_bps + 1.0, "calm {} wild {}", calm.half_bps, wild.half_bps);
        // Inventory moves the centre against itself.
        let flat = calm.bid.unwrap().price;
        calm.pos = 0.025;
        calm.on_book(bk(100_000.0, 100_000.1), t + 20_000);
        assert!(calm.bid.unwrap().price < flat);
    }

    #[test]
    fn flow_bot_leans_with_buyers_and_widens_its_ask() {
        let mut quiet = model_bot("flow");
        let mut hot = model_bot("flow");
        let t = warm(&mut quiet, 40, 2.0, 1_000);
        warm(&mut hot, 40, 2.0, 1_000);
        // $2m of buyers taking in a few seconds: strong one-sided flow.
        for i in 0..20 {
            hot.on_trade(100_000.0, 1.0, true, t + i * 100);
        }
        assert!(hot.flow_signal() > 0.8, "flow {}", hot.flow_signal());
        let book = bk(100_000.0, 100_000.1);
        quiet.on_book(book, t + 20_000);
        hot.on_book(book, t + 20_000);
        let (qb, qa) = (quiet.bid.unwrap().price, quiet.ask.unwrap().price);
        let (hb, ha) = (hot.bid.unwrap().price, hot.ask.unwrap().price);
        assert!(ha - hb > qa - qb, "wider when flow is one-sided");
        assert!(ha > qa, "ask moves away from the buyers");
        // Flow fades: a minute later it is gone.
        hot.on_trade(100_000.0, 0.0, true, t + 80_000);
        assert!(hot.flow_signal().abs() < 0.01);
    }

    #[test]
    fn microprice_leans_toward_the_thin_side() {
        let b = Book { bid: 100.0, ask: 101.0, bid_qty: 9.0, ask_qty: 1.0 };
        assert!(b.micro() > b.mid(), "big bid, thin ask: price likely goes up");
    }

    #[test]
    fn every_strategy_runs_on_btc_eth_and_sol() {
        let bots = default_bots();
        assert_eq!(bots.len(), 9);
        for s in ["fixed", "stoikov", "flow"] {
            for c in ["BTCUSDT", "ETHUSDT", "SOLUSDT"] {
                assert!(bots.iter().any(|p| p.strategy == s && p.symbol == c), "{s} {c}");
            }
        }
    }

    #[test]
    fn flow_bot_reacts_to_whale_alerts_and_fades_them() {
        let mut quiet = model_bot("flow");
        let mut hot = model_bot("flow");
        let t = warm(&mut quiet, 40, 2.0, 1_000);
        warm(&mut hot, 40, 2.0, 1_000);
        let book = bk(100_000.0, 100_000.1);
        quiet.on_book(book, t + 20_000);
        hot.on_book(book, t + 20_000);
        let (qb, qa) = (quiet.bid.unwrap().price, quiet.ask.unwrap().price);

        // Moderate bullish alert (score +2): leans up and widens the ask without pulling it.
        hot.on_whale("bullish", 2, t + 21_000);
        quiet.on_book(book, t + 21_000);
        hot.on_book(book, t + 21_000);
        assert!(hot.ask.unwrap().price > qa, "moderate bullish alert widens ask");
        assert!(hot.bid.is_some());

        // Strong fresh bullish alert (score +3): pulls the ask completely while keeping the bid.
        hot.on_whale("bullish", 3, t + 22_000);
        quiet.on_book(book, t + 22_000);
        hot.on_book(book, t + 22_000);
        assert!(hot.ask.is_none(), "strong bullish whale alert pulls the ask");
        assert!(hot.bid.is_some(), "bid stays open");

        // Heavily long (>50% of cap): keeps the ask open to take profit instead of trapping inventory.
        hot.pos = 0.03; // $3,000 long (>50% of $5,000 cap)
        quiet.on_book(book, t + 23_000);
        hot.on_book(book, t + 23_000);
        assert!(hot.ask.is_some(), "heavy long keeps exit ask open");
        hot.pos = 0.0;

        // Strong fresh bearish alert (score -3): pulls the bid completely while keeping the ask.
        hot.on_whale("bearish", -3, t + 24_000);
        quiet.on_book(book, t + 24_000);
        hot.on_book(book, t + 24_000);
        assert!(hot.bid.is_none(), "strong bearish whale alert pulls the bid");
        assert!(hot.ask.is_some(), "ask stays open");

        // Conflicted alert: widens both sides without pulling either.
        hot.on_whale("conflicted", 0, t + 25_000);
        quiet.on_book(book, t + 25_000);
        hot.on_book(book, t + 25_000);
        assert!(hot.bid.unwrap().price < qb && hot.ask.unwrap().price > qa, "conflicted widens both sides");

        // After WHALE_TTL_MS the alert has expired and targets match the quiet baseline exactly.
        let end = t + 25_000 + WHALE_TTL_MS + 1_000;
        quiet.on_book(book, end);
        hot.on_book(book, end);
        assert_eq!(hot.whale_signal(end), (0.0, 0.0));
        assert_eq!(hot.targets(book, end), quiet.targets(book, end));
        assert!((hot.bid.unwrap().price - quiet.bid.unwrap().price).abs() / 100_000.0 * 1e4 <= hot.p.requote_bps);
        assert!((hot.ask.unwrap().price - quiet.ask.unwrap().price).abs() / 100_000.0 * 1e4 <= hot.p.requote_bps);
    }

    #[test]
    fn rapid_requotes_during_latency_do_not_erase_live_cancelling_quote() {
        let mut b = bot();
        b.on_book(bk(100_000.0, 100_000.1), 0);
        let original_bid = b.bid.unwrap().price; // live at 150ms
        // Jump > half spread at t=1_000: original_bid moves to old_bid (dead_at=1_150), new bid live at 1_150.
        b.on_book(bk(100_100.0, 100_100.1), 1_000);
        // Another jump 20ms later while new bid is still in flight: old_bid must stay alive until 1_150.
        b.on_book(bk(100_200.0, 100_200.1), 1_020);
        let f = b.on_trade(original_bid - 1.0, 0.005, false, 1_050).unwrap();
        assert_eq!(f.price, original_bid);
    }

    #[test]
    fn daily_loss_stop_turns_off_one_strategy_and_resets_next_utc_day() {
        let mut eng = Engine::new(default_bots().into_iter().map(Bot::new).collect());
        let day1 = 10 * DAY_MS + 3_600_000;
        // Price every bot and give `fixed` a -$550 loss today while `stoikov` stays near 0.
        for b in &mut eng.bots {
            b.roll_day(day1);
            b.on_book(bk(100_000.0, 100_000.1), day1);
        }
        let fixed_btc = eng.bots.iter_mut().find(|b| b.p.strategy == "fixed" && b.p.symbol == "BTCUSDT").unwrap();
        fixed_btc.cash = -550.0;
        eng.eval_stops(500.0, day1 + 1_000);
        // Every `fixed` bot is stopped and has pulled quotes; `stoikov` and `flow` keep running.
        for b in &eng.bots {
            if b.p.strategy == "fixed" {
                assert!(b.stopped, "{} should be stopped", b.p.symbol);
                assert!(b.bid.is_none() && b.ask.is_none(), "stopped bot cancels open quotes");
            } else {
                assert!(!b.stopped, "{} should stay on", b.p.strategy);
            }
        }
        // Further book updates on the same UTC day do not re-quote a stopped strategy, even if cash recovers.
        let fixed_btc = eng.bots.iter_mut().find(|b| b.p.strategy == "fixed" && b.p.symbol == "BTCUSDT").unwrap();
        fixed_btc.cash = -100.0;
        eng.eval_stops(500.0, day1 + 2_000);
        let fixed_btc = eng.bots.iter_mut().find(|b| b.p.strategy == "fixed" && b.p.symbol == "BTCUSDT").unwrap();
        fixed_btc.on_book(bk(100_000.0, 100_000.1), day1 + 2_000);
        assert!(fixed_btc.stopped && fixed_btc.bid.is_none(), "latch holds until UTC midnight");

        // Next UTC day resets the baseline and re-enables quoting.
        let day2 = 11 * DAY_MS + 1_000;
        eng.eval_stops(500.0, day2);
        let fixed_btc = eng.bots.iter_mut().find(|b| b.p.strategy == "fixed" && b.p.symbol == "BTCUSDT").unwrap();
        assert!(!fixed_btc.stopped);
        assert!(fixed_btc.day_pnl().abs() < 1e-9);
        fixed_btc.on_book(bk(100_000.0, 100_000.1), day2);
        assert!(fixed_btc.bid.is_some() && fixed_btc.ask.is_some());
    }

    #[test]
    fn merges_per_coin_inventory_series_chronologically() {
        let btc = vec![(100, 1_000.0), (300, -500.0)];
        let eth = vec![(200, 2_000.0)];
        let merged = merge_strategy_inventory(&[&btc, &eth], 400, 1_500.0, 2_500.0);
        assert_eq!(
            merged,
            vec![
                json!([100, 1_000.0, 1_000.0]),
                json!([200, 3_000.0, 3_000.0]),
                json!([300, 1_500.0, 2_500.0]),
                json!([400, 1_500.0, 2_500.0]),
            ]
        );
    }
}
