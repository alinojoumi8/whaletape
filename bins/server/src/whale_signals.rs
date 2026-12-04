//! Server-side Whale Watcher microstructure signal engines (Step 1):
//!
//! 1. `OrderBuilder`: Exact fill-to-market-order reconstruction using venue order keys
//!    (Coinbase `taker_order_id`, Bybit `seq`, Hyperliquid non-zero `hash`) with
//!    same-millisecond fallback and 150ms quiet flush.
//! 2. `CrossVenueCoincidenceTracker`: Flags simultaneous same-side sweeps (>= $100K scaled)
//!    landing across >= 2 distinct venues within 5ms (first-to-last, no chaining).
//! 3. `RepeatBurstTracker`: Flags rapid equal-size clip bursts (>= 5 consecutive orders
//!    within ±1.5% USD and <= 10s apart).
//! 4. `SlicerDetector`: Dual-profile (`exact` ±0.2%, `wide` ±50%) TWAP / algo slicer
//!    detector over rolling 10m windows with log-size family clustering, cadence modal
//!    gap checks, and stateful episode tracking.
//! 5. `PassiveAbsorptionDetector`: 10ms single-price hidden iceberg / passive limit
//!    absorption detector with 250ms late-arrival ordering and 30m online Chan/Welford
//!    variance baselines (`mean + k*sigma`).
//!
//! Every detector exposes bounded, serializable snapshots for `GET /api/whales/signals`
//! and downstream Step 2/3 LLM market-brief & MCP integration.

use std::collections::{HashMap, HashSet, VecDeque};

use serde::Serialize;
use tradoor_core::format::{format_price, format_turnover};
use tradoor_venues::{Kind, MarketRef};

use crate::trade_hub::NormalizedTrade;
use crate::whales::{coin_of_symbol, WhaleEventRow, CAPTURE_MIN_USD};

pub const ORDER_QUIET_MS: i64 = 150;
pub const COINCIDENCE_WINDOW_MS: i64 = 5;
pub const COINCIDENCE_RETAIN_MS: i64 = 40;
pub const COINCIDENCE_COOLDOWN_MS: i64 = 2_000;
pub const REPEAT_MAX_GAP_MS: i64 = 10_000;
pub const REPEAT_TOLERANCE: f64 = 0.015;
pub const REPEAT_MIN_CLIPS: usize = 5;
pub const REPEAT_COOLDOWN_MS: i64 = 60_000;

pub const SLICER_WINDOW_MS: i64 = 10 * 60_000;
pub const SLICER_STALE_MAX_S: i64 = 90;
pub const SLICER_SUSTAIN_MIN: u32 = 5;
pub const SLICER_PENDING_SLACK: u32 = 2;
pub const SLICER_INACTIVITY_MIN: u32 = 5;
pub const SLICER_SUPPRESS_MS: i64 = 60 * 60_000;
const MAX_CLIPS_PER_MARKET: usize = 8_000;
const MAX_SLICER_MARKETS: usize = 128;

pub const ABSORB_LATE_MS: i64 = 250;
pub const ABSORB_WINDOW_MS: i64 = 10;
pub const ABSORB_BASELINE_MINS: usize = 30;
pub const ABSORB_SIGMA_K: f64 = 8.0;
pub const ABSORB_COOLDOWN_MS: i64 = 15_000;
const MAX_ABSORB_KEYS: usize = 1_024;
const SIGNAL_RING_TTL_MS: i64 = 15 * 60_000;
const SIGNAL_RING_MAX: usize = 64;

/// Coin liquidity scale factor (relative to BTC = 1.0) so altcoins do not require
/// manual per-coin threshold tuning.
pub fn coin_scale(coin: &str) -> f64 {
    match coin {
        "BTC" => 1.0,
        "ETH" => 0.6,
        "SOL" => 0.35,
        "XRP" | "BNB" | "DOGE" | "HYPE" | "SUI" => 0.25,
        _ => 0.20,
    }
}

fn market_kind_str(kind: Kind) -> &'static str {
    match kind {
        Kind::Spot => "spot",
        Kind::Perp => "perp",
    }
}

// ---------------------------------------------------------------- 1. Exact Venue-Key Order Builder

#[derive(Clone, Debug, PartialEq, Eq)]
enum OpenKey {
    Venue(String),
    TimeMs(i64),
}

#[derive(Clone, Debug)]
struct OpenOrder {
    key: OpenKey,
    market: String,
    coin: String,
    venue: String,
    market_kind: &'static str,
    buy: bool,
    start_at: i64,
    last_at: i64,
    local_last_at: i64,
    start_price: f64,
    end_price: f64,
    lo_price: f64,
    hi_price: f64,
    qty: f64,
    usd: f64,
    fills: i32,
    wallet: Option<String>,
}

/// One reconstructed aggressive market order (possibly composed of many passive fills).
#[derive(Clone, Debug)]
pub struct MarketOrder {
    pub market: String,
    pub coin: String,
    pub venue: String,
    pub market_kind: &'static str,
    pub buy: bool,
    pub start_at: i64,
    pub last_at: i64,
    pub start_price: f64,
    pub end_price: f64,
    pub lo_price: f64,
    pub hi_price: f64,
    pub vwap: f64,
    pub qty: f64,
    pub usd: f64,
    pub fills: i32,
    pub wallet: Option<String>,
    /// True when fills were grouped using an explicit venue order/tx/seq key.
    pub exact_key: bool,
}

impl OpenOrder {
    fn finish(self) -> MarketOrder {
        let vwap = if self.qty > 0.0 { self.usd / self.qty } else { self.start_price };
        let exact_key = matches!(self.key, OpenKey::Venue(_));
        MarketOrder {
            market: self.market,
            coin: self.coin,
            venue: self.venue,
            market_kind: self.market_kind,
            buy: self.buy,
            start_at: self.start_at,
            last_at: self.last_at,
            start_price: self.start_price,
            end_price: self.end_price,
            lo_price: self.lo_price,
            hi_price: self.hi_price,
            vwap: if vwap.is_finite() && vwap > 0.0 { vwap } else { self.start_price },
            qty: self.qty,
            usd: self.usd,
            fills: self.fills,
            wallet: self.wallet,
            exact_key,
        }
    }
}

#[derive(Default)]
pub struct OrderBuilder {
    open: HashMap<(String, bool), OpenOrder>,
}

impl OrderBuilder {
    pub fn push(&mut self, trade: &NormalizedTrade, local_now: i64) -> Option<MarketOrder> {
        if !(trade.price.is_finite() && trade.price > 0.0 && trade.qty.is_finite() && trade.qty > 0.0 && trade.usd.is_finite() && trade.usd > 0.0) {
            return None;
        }
        let map_key = (trade.market.clone(), trade.buy);
        let fill_key = match trade.order_key.as_deref() {
            Some(k) if !k.is_empty() => OpenKey::Venue(k.to_string()),
            _ => OpenKey::TimeMs(trade.at),
        };
        if let Some(cur) = self.open.get_mut(&map_key) {
            let same = match (&cur.key, &fill_key) {
                (OpenKey::Venue(a), OpenKey::Venue(b)) => a == b,
                (OpenKey::TimeMs(a), OpenKey::TimeMs(b)) => a == b,
                _ => false,
            };
            if same && local_now - cur.local_last_at <= ORDER_QUIET_MS * 4 {
                cur.last_at = cur.last_at.max(trade.at);
                cur.local_last_at = local_now;
                cur.end_price = trade.price;
                cur.lo_price = cur.lo_price.min(trade.price);
                cur.hi_price = cur.hi_price.max(trade.price);
                cur.qty += trade.qty;
                cur.usd += trade.usd;
                cur.fills = cur.fills.saturating_add(1);
                if cur.wallet.is_none() {
                    cur.wallet = trade.taker_wallet.clone();
                }
                return None;
            }
        }
        let closed = self.open.remove(&map_key).map(OpenOrder::finish);
        let coin = MarketRef::parse(&trade.market).map_or_else(|| coin_of_symbol(&trade.native), |m| coin_of_symbol(&m.symbol));
        self.open.insert(
            map_key,
            OpenOrder {
                key: fill_key,
                market: trade.market.clone(),
                coin,
                venue: trade.venue.id().to_string(),
                market_kind: market_kind_str(trade.venue.kind()),
                buy: trade.buy,
                start_at: trade.at,
                last_at: trade.at,
                local_last_at: local_now,
                start_price: trade.price,
                end_price: trade.price,
                lo_price: trade.price,
                hi_price: trade.price,
                qty: trade.qty,
                usd: trade.usd,
                fills: 1,
                wallet: trade.taker_wallet.clone(),
            },
        );
        closed
    }

    pub fn flush_expired(&mut self, local_now: i64) -> Vec<MarketOrder> {
        let expired: Vec<(String, bool)> = self
            .open
            .iter()
            .filter_map(|(k, o)| (local_now - o.local_last_at >= ORDER_QUIET_MS).then(|| k.clone()))
            .collect();
        let mut out = Vec::with_capacity(expired.len());
        for k in expired {
            if let Some(o) = self.open.remove(&k) {
                out.push(o.finish());
            }
        }
        out
    }

    pub fn flush_all(&mut self) -> Vec<MarketOrder> {
        self.open.drain().map(|(_, o)| o.finish()).collect()
    }
}

// ---------------------------------------------------------------- 2. Cross-Venue 5ms Coincidences

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CoincidenceSignal {
    pub at: i64,
    pub coin: String,
    pub side: &'static str,
    pub venues: Vec<String>,
    pub span_ms: i64,
    pub price: f64,
    pub usd: f64,
    pub fills: i32,
}

#[derive(Clone, Debug)]
struct RecentLeg {
    at: i64,
    venue: String,
    price: f64,
    end_price: f64,
    qty: f64,
    usd: f64,
    fills: i32,
}

#[derive(Default)]
pub struct CrossVenueCoincidenceTracker {
    recent: HashMap<(String, bool), VecDeque<RecentLeg>>,
    cooldown: HashMap<(String, bool), i64>,
    history: VecDeque<CoincidenceSignal>,
}

impl CrossVenueCoincidenceTracker {
    pub fn push(&mut self, order: &MarketOrder) -> Option<WhaleEventRow> {
        let scale = coin_scale(&order.coin);
        let leg_floor = (50_000.0 * scale).max(25_000.0);
        if order.usd < leg_floor {
            return None;
        }
        let key = (order.coin.clone(), order.buy);
        let q = self.recent.entry(key.clone()).or_default();
        let cutoff = order.start_at - COINCIDENCE_RETAIN_MS;
        while q.front().is_some_and(|l| l.at < cutoff) {
            q.pop_front();
        }
        q.push_back(RecentLeg {
            at: order.start_at,
            venue: order.venue.clone(),
            price: order.vwap,
            end_price: order.end_price,
            qty: order.qty,
            usd: order.usd,
            fills: order.fills,
        });
        while q.len() > 64 {
            q.pop_front();
        }

        // Strict first-to-last <= 5ms window anchored on this order (no chaining).
        let mut best_legs: Vec<&RecentLeg> = q
            .iter()
            .filter(|l| (l.at - order.start_at).abs() <= COINCIDENCE_WINDOW_MS)
            .collect();
        if best_legs.len() < 2 {
            return None;
        }
        best_legs.sort_by_key(|l| l.at);
        // Trim from earliest until strict first-to-last <= COINCIDENCE_WINDOW_MS.
        let mut lo = 0usize;
        while lo < best_legs.len() && best_legs[best_legs.len() - 1].at - best_legs[lo].at > COINCIDENCE_WINDOW_MS {
            lo += 1;
        }
        let window = &best_legs[lo..];
        let mut seen_venues: HashSet<&str> = HashSet::new();
        let mut venues: Vec<String> = Vec::new();
        let mut total_usd = 0.0;
        let mut total_qty = 0.0;
        let mut total_fills = 0i32;
        let mut vwap_num = 0.0;
        let mut min_px = f64::INFINITY;
        let mut max_px = 0.0f64;
        for leg in window {
            if seen_venues.insert(leg.venue.as_str()) {
                venues.push(leg.venue.clone());
            }
            total_usd += leg.usd;
            total_qty += leg.qty;
            total_fills = total_fills.saturating_add(leg.fills);
            vwap_num += leg.price * leg.usd;
            min_px = min_px.min(leg.price).min(leg.end_price);
            max_px = max_px.max(leg.price).max(leg.end_price);
        }
        let min_total = (100_000.0 * scale).max(CAPTURE_MIN_USD);
        if venues.len() < 2 || total_usd < min_total {
            return None;
        }
        if self.cooldown.get(&key).is_some_and(|&t| order.start_at - t < COINCIDENCE_COOLDOWN_MS) {
            return None;
        }
        self.cooldown.insert(key, order.start_at);
        venues.sort();
        let span_ms = (window[window.len() - 1].at - window[0].at).max(0);
        let price = if total_usd > 0.0 { vwap_num / total_usd } else { order.vwap };
        let end_price = (max_px > min_px).then(|| if order.buy { max_px } else { min_px });
        let side = if order.buy { "buy" } else { "sell" };

        let sig = CoincidenceSignal {
            at: order.last_at,
            coin: order.coin.clone(),
            side,
            venues: venues.clone(),
            span_ms,
            price,
            usd: total_usd,
            fills: total_fills,
        };
        self.history.push_front(sig);
        while self.history.len() > SIGNAL_RING_MAX {
            self.history.pop_back();
        }
        let venue_summary = venues.iter().take(4).cloned().collect::<Vec<_>>().join(", ");
        let label = format!(
            "Cross-venue SOR sweep · {} venues in {}ms ({venue_summary})",
            venues.len(),
            span_ms
        );
        Some(WhaleEventRow {
            id: format!("coinc:{}:{}:{}:{}", order.coin, if order.buy { 'b' } else { 's' }, order.start_at, total_usd.round() as i64),
            at: order.last_at,
            coin: order.coin.clone(),
            market: order.market.clone(),
            venue: "multi".to_string(),
            market_kind: order.market_kind.to_string(),
            kind: "sweep".to_string(),
            side: side.to_string(),
            price,
            end_price,
            qty: total_qty,
            usd: total_usd,
            prints: Some(total_fills.max(venues.len() as i32)),
            label: Some(label),
            wallet: None,
        })
    }

    pub fn recent(&self, coin: Option<&str>, now: i64) -> Vec<CoincidenceSignal> {
        let cutoff = now - SIGNAL_RING_TTL_MS;
        self.history
            .iter()
            .filter(|s| s.at >= cutoff && coin.is_none_or(|c| s.coin == c))
            .cloned()
            .collect()
    }
}

// ---------------------------------------------------------------- 3. Equal-Size Clip Burst Tracker

#[derive(Clone, Debug)]
struct RepeatRun {
    start_at: i64,
    last_at: i64,
    last_usd: f64,
    total_usd: f64,
    total_qty: f64,
    vwap_num: f64,
    count: usize,
    emitted: bool,
}

#[derive(Default)]
pub struct RepeatBurstTracker {
    runs: HashMap<(String, bool), RepeatRun>,
    cooldown: HashMap<(String, bool), i64>,
}

impl RepeatBurstTracker {
    pub fn push(&mut self, order: &MarketOrder) -> Option<WhaleEventRow> {
        let scale = coin_scale(&order.coin);
        let min_clip = (5_000.0 * scale).max(2_000.0);
        if order.usd < min_clip {
            return None;
        }
        let key = (order.market.clone(), order.buy);
        let run = match self.runs.get_mut(&key) {
            Some(r)
                if order.start_at >= r.last_at
                    && order.start_at - r.last_at <= REPEAT_MAX_GAP_MS
                    && ((order.usd / r.last_usd) - 1.0).abs() <= REPEAT_TOLERANCE =>
            {
                r.last_at = order.last_at;
                r.last_usd = order.usd;
                r.total_usd += order.usd;
                r.total_qty += order.qty;
                r.vwap_num += order.vwap * order.usd;
                r.count += 1;
                r
            }
            _ => {
                self.runs.insert(
                    key.clone(),
                    RepeatRun {
                        start_at: order.start_at,
                        last_at: order.last_at,
                        last_usd: order.usd,
                        total_usd: order.usd,
                        total_qty: order.qty,
                        vwap_num: order.vwap * order.usd,
                        count: 1,
                        emitted: false,
                    },
                );
                if self.runs.len() > 512 {
                    let stale = order.last_at - REPEAT_MAX_GAP_MS * 3;
                    self.runs.retain(|_, r| r.last_at >= stale);
                }
                return None;
            }
        };

        if run.emitted || run.count < REPEAT_MIN_CLIPS || run.total_usd < CAPTURE_MIN_USD {
            return None;
        }
        if self.cooldown.get(&key).is_some_and(|&t| order.last_at - t < REPEAT_COOLDOWN_MS) {
            return None;
        }
        run.emitted = true;
        self.cooldown.insert(key, order.last_at);
        let avg_clip = run.total_usd / run.count as f64;
        let span_s = ((run.last_at - run.start_at) as f64 / 1000.0).max(0.1);
        let avg_gap_s = span_s / (run.count.saturating_sub(1).max(1) as f64);
        let price = if run.total_usd > 0.0 { run.vwap_num / run.total_usd } else { order.vwap };
        let side = if order.buy { "buy" } else { "sell" };
        let label = format!(
            "Clip burst · {}× ~${} every {:.1}s (${} total)",
            run.count,
            format_turnover(avg_clip),
            avg_gap_s,
            format_turnover(run.total_usd),
        );
        Some(WhaleEventRow {
            id: format!("rep:{}:{}:{}:{}", order.market, if order.buy { 'b' } else { 's' }, run.start_at, run.count),
            at: run.last_at,
            coin: order.coin.clone(),
            market: order.market.clone(),
            venue: order.venue.clone(),
            market_kind: order.market_kind.to_string(),
            kind: "slicer".to_string(),
            side: side.to_string(),
            price,
            end_price: None,
            qty: run.total_qty,
            usd: run.total_usd,
            prints: Some(run.count as i32),
            label: Some(label),
            wallet: order.wallet.clone(),
        })
    }
}

// ---------------------------------------------------------------- 4. TWAP / Algo Slicer Detector

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SlicerProfile {
    Exact,
    Wide,
}

impl SlicerProfile {
    pub fn as_str(self) -> &'static str {
        match self {
            SlicerProfile::Exact => "exact",
            SlicerProfile::Wide => "wide",
        }
    }

    fn params(self) -> SlicerParams {
        match self {
            SlicerProfile::Exact => SlicerParams {
                bucket: 0.002,
                min_rate_per_min: 5.0,
                max_gap_s: 30,
                max_mad_spread: 0.005,
                min_direction: 0.90,
            },
            SlicerProfile::Wide => SlicerParams {
                bucket: 0.50,
                min_rate_per_min: 20.0,
                max_gap_s: 5,
                max_mad_spread: f64::INFINITY,
                min_direction: 0.90,
            },
        }
    }
}

#[derive(Clone, Copy)]
struct SlicerParams {
    bucket: f64,
    min_rate_per_min: f64,
    max_gap_s: i64,
    max_mad_spread: f64,
    min_direction: f64,
}

#[derive(Clone, Debug)]
struct ClipSample {
    at: i64,
    usd: f64,
    qty: f64,
    price: f64,
    buy: bool,
}

#[derive(Clone, Debug)]
struct MarketClips {
    coin: String,
    venue: String,
    market_kind: &'static str,
    clips: VecDeque<ClipSample>,
}

#[derive(Clone, Debug)]
struct SlicerCandidate {
    market: String,
    coin: String,
    venue: String,
    market_kind: &'static str,
    buy: bool,
    profile: SlicerProfile,
    clip_usd: f64,
    every_s: i64,
    rate_usd_min: f64,
    directionality: f64,
    window_usd: f64,
    window_qty: f64,
    vwap: f64,
    first_at: i64,
    last_at: i64,
    clip_count: i32,
}

#[derive(Clone, Debug)]
struct TrackedSlicer {
    market: String,
    coin: String,
    venue: String,
    market_kind: &'static str,
    buy: bool,
    profile: SlicerProfile,
    clip_usd: f64,
    every_s: i64,
    rate_usd_min: f64,
    directionality: f64,
    vwap: f64,
    started_at: i64,
    last_at: i64,
    total_usd: f64,
    total_qty: f64,
    total_clips: i32,
    hits: u32,
    misses: u32,
    confirmed: bool,
    last_emitted_at: i64,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ActiveSlicerSnapshot {
    pub coin: String,
    pub market: String,
    pub venue: String,
    pub market_kind: &'static str,
    pub side: &'static str,
    pub profile: &'static str,
    pub clip_usd: f64,
    pub every_s: i64,
    pub rate_usd_min: f64,
    pub directionality: f64,
    pub duration_min: f64,
    pub total_usd: f64,
    pub vwap: f64,
    pub started_at: i64,
    pub last_at: i64,
    pub clips: i32,
}

fn median_f64(vals: &mut [f64]) -> f64 {
    if vals.is_empty() {
        return 0.0;
    }
    vals.sort_by(|a, b| a.total_cmp(b));
    let mid = vals.len() / 2;
    if vals.len() % 2 == 1 {
        vals[mid]
    } else {
        (vals[mid - 1] + vals[mid]) * 0.5
    }
}

#[derive(Default)]
pub struct SlicerDetector {
    markets: HashMap<String, MarketClips>,
    episodes: Vec<TrackedSlicer>,
}

impl SlicerDetector {
    pub fn push(&mut self, order: &MarketOrder) {
        let scale = coin_scale(&order.coin);
        let min_clip = (1_000.0 * scale).max(250.0);
        if order.usd < min_clip {
            return;
        }
        if !self.markets.contains_key(&order.market) && self.markets.len() >= MAX_SLICER_MARKETS {
            // Evict stalest market.
            if let Some(oldest) = self
                .markets
                .iter()
                .min_by_key(|(_, m)| m.clips.back().map_or(0, |c| c.at))
                .map(|(k, _)| k.clone())
            {
                self.markets.remove(&oldest);
            }
        }
        let entry = self.markets.entry(order.market.clone()).or_insert_with(|| MarketClips {
            coin: order.coin.clone(),
            venue: order.venue.clone(),
            market_kind: order.market_kind,
            clips: VecDeque::new(),
        });
        entry.clips.push_back(ClipSample {
            at: order.last_at,
            usd: order.usd,
            qty: order.qty,
            price: order.vwap,
            buy: order.buy,
        });
        while entry.clips.len() > MAX_CLIPS_PER_MARKET {
            entry.clips.pop_front();
        }
    }

    /// Evaluate rolling 10-minute windows across all markets (designed to run once per minute).
    pub fn evaluate(&mut self, now: i64) -> Vec<WhaleEventRow> {
        let cutoff = now - SLICER_WINDOW_MS;
        self.markets.retain(|_, m| {
            while m.clips.front().is_some_and(|c| c.at < cutoff) {
                m.clips.pop_front();
            }
            !m.clips.is_empty()
        });

        let mut candidates: Vec<SlicerCandidate> = Vec::new();
        for (market, mc) in &self.markets {
            if mc.clips.len() < 21 {
                continue;
            }
            let min_usd_min = (50_000.0 * coin_scale(&mc.coin)).max(10_000.0);
            let mut found_exact_side: HashSet<bool> = HashSet::new();
            for profile in [SlicerProfile::Exact, SlicerProfile::Wide] {
                let cands = detect_families(market, mc, profile, now, min_usd_min);
                for c in cands {
                    if profile == SlicerProfile::Exact {
                        found_exact_side.insert(c.buy);
                        candidates.push(c);
                    } else if !found_exact_side.contains(&c.buy) {
                        // Prefer exact over wide when both trigger on the same market/side.
                        candidates.push(c);
                    }
                }
            }
        }

        // Match candidates to tracked episodes in log-clip space (`|ln(a/b)| <= 0.35`).
        let mut matched_ep: HashSet<usize> = HashSet::new();
        let mut matched_cand: HashSet<usize> = HashSet::new();
        let mut pairs: Vec<(f64, usize, usize)> = Vec::new();
        for (ei, ep) in self.episodes.iter().enumerate() {
            for (ci, cand) in candidates.iter().enumerate() {
                if ep.market == cand.market && ep.buy == cand.buy && ep.profile == cand.profile {
                    let dist = (cand.clip_usd / ep.clip_usd.max(1.0)).ln().abs();
                    if dist <= 0.35 {
                        pairs.push((dist, ei, ci));
                    }
                }
            }
        }
        pairs.sort_by(|a, b| a.0.total_cmp(&b.0));

        let mut events = Vec::new();
        for (_, ei, ci) in pairs {
            if matched_ep.contains(&ei) || matched_cand.contains(&ci) {
                continue;
            }
            matched_ep.insert(ei);
            matched_cand.insert(ci);
            let cand = &candidates[ci];
            let ep = &mut self.episodes[ei];
            ep.hits = ep.hits.saturating_add(1);
            ep.misses = 0;
            ep.clip_usd = cand.clip_usd;
            ep.every_s = cand.every_s;
            ep.rate_usd_min = cand.rate_usd_min;
            ep.directionality = cand.directionality;
            ep.vwap = cand.vwap;
            if cand.last_at > ep.last_at {
                // Accumulate incremental volume beyond the sliding 10m window cleanly.
                let dt_min = ((cand.last_at - ep.last_at) as f64 / 60_000.0).clamp(0.0, 10.0);
                let inc_usd = cand.rate_usd_min * dt_min;
                ep.total_usd = (ep.total_usd + inc_usd).max(cand.window_usd);
                ep.total_qty = ep.total_usd / ep.vwap.max(1e-9);
                ep.total_clips = ep.total_clips.max(cand.clip_count);
                ep.last_at = cand.last_at;
            } else {
                ep.total_usd = ep.total_usd.max(cand.window_usd);
                ep.total_qty = ep.total_qty.max(cand.window_qty);
            }

            if !ep.confirmed && ep.hits >= SLICER_SUSTAIN_MIN {
                ep.confirmed = true;
                ep.last_emitted_at = now;
                events.push(ep.to_event(now));
            } else if ep.confirmed && now - ep.last_emitted_at >= SLICER_SUPPRESS_MS {
                ep.last_emitted_at = now;
                events.push(ep.to_event(now));
            }
        }

        // Age unmatched episodes; prune expired ones.
        for (ei, ep) in self.episodes.iter_mut().enumerate() {
            if !matched_ep.contains(&ei) {
                ep.misses = ep.misses.saturating_add(1);
            }
        }
        self.episodes.retain(|ep| {
            if ep.confirmed {
                ep.misses < SLICER_INACTIVITY_MIN
            } else {
                ep.misses <= SLICER_PENDING_SLACK
            }
        });

        // Start new pending episodes for unmatched candidates.
        for (ci, cand) in candidates.into_iter().enumerate() {
            if matched_cand.contains(&ci) {
                continue;
            }
            self.episodes.push(TrackedSlicer {
                market: cand.market,
                coin: cand.coin,
                venue: cand.venue,
                market_kind: cand.market_kind,
                buy: cand.buy,
                profile: cand.profile,
                clip_usd: cand.clip_usd,
                every_s: cand.every_s,
                rate_usd_min: cand.rate_usd_min,
                directionality: cand.directionality,
                vwap: cand.vwap,
                started_at: cand.first_at,
                last_at: cand.last_at,
                total_usd: cand.window_usd,
                total_qty: cand.window_qty,
                total_clips: cand.clip_count,
                hits: 1,
                misses: 0,
                confirmed: false,
                last_emitted_at: 0,
            });
        }
        events
    }

    pub fn active(&self, coin: Option<&str>, now: i64) -> Vec<ActiveSlicerSnapshot> {
        let mut out: Vec<ActiveSlicerSnapshot> = self
            .episodes
            .iter()
            .filter(|ep| ep.confirmed && coin.is_none_or(|c| ep.coin == c))
            .map(|ep| ActiveSlicerSnapshot {
                coin: ep.coin.clone(),
                market: ep.market.clone(),
                venue: ep.venue.clone(),
                market_kind: ep.market_kind,
                side: if ep.buy { "buy" } else { "sell" },
                profile: ep.profile.as_str(),
                clip_usd: ep.clip_usd,
                every_s: ep.every_s,
                rate_usd_min: ep.rate_usd_min,
                directionality: ep.directionality,
                duration_min: ((now.max(ep.last_at) - ep.started_at) as f64 / 60_000.0).max(1.0),
                total_usd: ep.total_usd,
                vwap: ep.vwap,
                started_at: ep.started_at,
                last_at: ep.last_at,
                clips: ep.total_clips,
            })
            .collect();
        out.sort_by(|a, b| b.rate_usd_min.total_cmp(&a.rate_usd_min));
        out
    }
}

impl TrackedSlicer {
    fn to_event(&self, now: i64) -> WhaleEventRow {
        let side = if self.buy { "buy" } else { "sell" };
        let dur_min = ((now.max(self.last_at) - self.started_at) as f64 / 60_000.0).max(1.0);
        let dir_pct = (self.directionality * 100.0).round() as i32;
        let label = format!(
            "TWAP {} ({}) · ~${} every {}s · ${}/min · {}% dir ({:.0}m, ${} total)",
            side,
            self.profile.as_str(),
            format_turnover(self.clip_usd),
            self.every_s,
            format_turnover(self.rate_usd_min),
            dir_pct,
            dur_min,
            format_turnover(self.total_usd),
        );
        WhaleEventRow {
            id: format!(
                "twap:{}:{}:{}:{}:{}",
                self.market,
                if self.buy { 'b' } else { 's' },
                self.profile.as_str(),
                self.started_at / 60_000,
                now / 60_000
            ),
            at: now,
            coin: self.coin.clone(),
            market: self.market.clone(),
            venue: self.venue.clone(),
            market_kind: self.market_kind.to_string(),
            kind: "slicer".to_string(),
            side: side.to_string(),
            price: self.vwap,
            end_price: None,
            qty: self.total_qty.max(self.total_usd / self.vwap.max(1e-9)),
            usd: self.total_usd,
            prints: Some(self.total_clips.max(1)),
            label: Some(label),
            wallet: None,
        }
    }
}

fn detect_families(
    market: &str,
    mc: &MarketClips,
    profile: SlicerProfile,
    now: i64,
    min_usd_per_min: f64,
) -> Vec<SlicerCandidate> {
    let p = profile.params();
    let log_base = (1.0 + p.bucket).ln();
    let mut by_bucket: HashMap<i64, Vec<usize>> = HashMap::new();
    for (idx, c) in mc.clips.iter().enumerate() {
        if c.usd <= 0.0 || !c.usd.is_finite() {
            continue;
        }
        let b = (c.usd.ln() / log_base).round() as i64;
        by_bucket.entry(b).or_default().push(idx);
    }

    let mut seeds: Vec<(i64, usize)> = by_bucket.iter().map(|(&b, v)| (b, v.len())).collect();
    seeds.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    let mut claimed: HashSet<i64> = HashSet::new();
    let mut out = Vec::new();

    for (seed, _) in seeds {
        if out.len() >= 4 {
            break;
        }
        if claimed.contains(&seed) {
            continue;
        }
        let mut idxs = Vec::new();
        for b in (seed - 1)..=(seed + 1) {
            if claimed.contains(&b) {
                continue;
            }
            if let Some(list) = by_bucket.get(&b) {
                idxs.extend_from_slice(list);
            }
        }
        if idxs.len() < 21 {
            continue;
        }
        for b in (seed - 1)..=(seed + 1) {
            claimed.insert(b);
        }
        if let Some(cand) = read_family(market, mc, &idxs, profile, p, now, min_usd_per_min) {
            out.push(cand);
        }
    }
    out
}

fn read_family(
    market: &str,
    mc: &MarketClips,
    idxs: &[usize],
    profile: SlicerProfile,
    p: SlicerParams,
    now: i64,
    min_usd_per_min: f64,
) -> Option<SlicerCandidate> {
    let (mut buy_usd, mut sell_usd) = (0.0f64, 0.0f64);
    for &i in idxs {
        let c = &mc.clips[i];
        if c.buy {
            buy_usd += c.usd;
        } else {
            sell_usd += c.usd;
        }
    }
    let total_both = buy_usd + sell_usd;
    if total_both <= 0.0 {
        return None;
    }
    let buy = buy_usd >= sell_usd;
    let dom_usd = if buy { buy_usd } else { sell_usd };
    let directionality = dom_usd / total_both;
    if directionality < p.min_direction {
        return None;
    }

    let mut dom: Vec<&ClipSample> = idxs.iter().map(|&i| &mc.clips[i]).filter(|c| c.buy == buy).collect();
    if dom.len() < 21 {
        return None;
    }
    dom.sort_by_key(|c| c.at);
    let first_at = dom.first()?.at;
    let last_at = dom.last()?.at;
    let stale_s = (now - last_at) / 1000;
    if stale_s > SLICER_STALE_MAX_S || stale_s < -10 {
        return None;
    }
    let span_min = (last_at - first_at) as f64 / 60_000.0;
    if span_min < 2.5 {
        return None;
    }
    let rate_usd_min = dom_usd / span_min;
    let clips_per_min = dom.len() as f64 / span_min;
    if rate_usd_min < min_usd_per_min || clips_per_min < p.min_rate_per_min {
        return None;
    }

    // Clip median + MAD relative spread check.
    let mut usds: Vec<f64> = dom.iter().map(|c| c.usd).collect();
    let clip_usd = median_f64(&mut usds);
    if clip_usd <= 0.0 {
        return None;
    }
    if p.max_mad_spread.is_finite() {
        let mut devs: Vec<f64> = dom.iter().map(|c| (c.usd - clip_usd).abs() / clip_usd).collect();
        let mad = median_f64(&mut devs);
        if mad > p.max_mad_spread {
            return None;
        }
    }

    // Inter-clip cadence test: modal whole-second gap in `1..=max_gap_s` with >= 50% share.
    let mut gap_counts: HashMap<i64, usize> = HashMap::new();
    let mut positive_gaps = 0usize;
    let mut all_gaps: Vec<i64> = Vec::with_capacity(dom.len());
    for pair in dom.windows(2) {
        let dt_ms = pair[1].at - pair[0].at;
        let dt_s = (dt_ms as f64 / 1000.0).round() as i64;
        if dt_s > 0 {
            positive_gaps += 1;
            all_gaps.push(dt_s);
            *gap_counts.entry(dt_s).or_insert(0) += 1;
        }
    }
    if positive_gaps < 20 {
        return None;
    }
    let (&mode_s, _) = gap_counts.iter().max_by(|a, b| a.1.cmp(b.1).then_with(|| b.0.cmp(a.0)))?;
    if mode_s <= 0 || mode_s > p.max_gap_s {
        return None;
    }
    // Allow ±1s jitter on cadences >= 4s so real exchange/network jitter doesn't break periodic bots.
    let tol = if mode_s >= 4 { 1 } else { 0 };
    let near_mode = all_gaps.iter().filter(|&&g| (g - mode_s).abs() <= tol).count();
    let gap_share = near_mode as f64 / positive_gaps as f64;
    if gap_share < 0.50 {
        return None;
    }

    let mut total_qty = 0.0;
    let mut vwap_num = 0.0;
    for c in &dom {
        total_qty += c.qty;
        vwap_num += c.price * c.usd;
    }
    let vwap = if dom_usd > 0.0 { vwap_num / dom_usd } else { dom.last()?.price };

    Some(SlicerCandidate {
        market: market.to_string(),
        coin: mc.coin.clone(),
        venue: mc.venue.clone(),
        market_kind: mc.market_kind,
        buy,
        profile,
        clip_usd,
        every_s: mode_s,
        rate_usd_min,
        directionality,
        window_usd: dom_usd,
        window_qty: total_qty,
        vwap,
        first_at,
        last_at,
        clip_count: dom.len() as i32,
    })
}

// ---------------------------------------------------------------- 5. 10ms Passive Iceberg Absorption Detector

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IcebergSignal {
    pub at: i64,
    pub coin: String,
    pub market: String,
    pub venue: String,
    /// Absorbing passive side (`"buy"` = bid iceberg absorbing aggressive sells).
    pub side: &'static str,
    pub price: f64,
    pub absorbed_usd: f64,
    pub fills: i32,
    pub duration_ms: i64,
    pub sigma: f64,
}

#[derive(Clone, Debug)]
struct AbsorbTick {
    at: i64,
    local_at: i64,
    price: f64,
    qty: f64,
    usd: f64,
}

#[derive(Clone, Debug)]
struct AbsorbStream {
    coin: String,
    market: String,
    venue: String,
    market_kind: &'static str,
    taker_buy: bool,
    pending: Vec<AbsorbTick>,
    window: VecDeque<AbsorbTick>,
    window_usd: f64,
    window_qty: f64,
    last_local_at: i64,
}

/// Rolling minute-bucketed Welford/Chan online moments for dynamic `mean + k * sigma` thresholds.
#[derive(Clone, Debug, Default)]
struct MinuteMoments {
    minute: i64,
    n: u64,
    mean: f64,
    m2: f64,
}

impl MinuteMoments {
    fn add(&mut self, x: f64) {
        self.n += 1;
        let delta = x - self.mean;
        self.mean += delta / self.n as f64;
        let delta2 = x - self.mean;
        self.m2 += delta * delta2;
    }

    fn merge(&self, other: &Self) -> Self {
        if self.n == 0 {
            return other.clone();
        }
        if other.n == 0 {
            return self.clone();
        }
        let n = self.n + other.n;
        let delta = other.mean - self.mean;
        let mean = self.mean + delta * (other.n as f64 / n as f64);
        let m2 = self.m2 + other.m2 + delta * delta * (self.n as f64 * other.n as f64 / n as f64);
        Self { minute: self.minute.max(other.minute), n, mean, m2 }
    }
}

#[derive(Default)]
struct MarketBaseline {
    minutes: VecDeque<MinuteMoments>,
}

impl MarketBaseline {
    fn push(&mut self, minute: i64, usd: f64) {
        if let Some(back) = self.minutes.back_mut() {
            if back.minute == minute {
                back.add(usd);
                return;
            }
        }
        let mut m = MinuteMoments { minute, ..Default::default() };
        m.add(usd);
        self.minutes.push_back(m);
        let min_keep = minute - ABSORB_BASELINE_MINS as i64;
        while self.minutes.front().is_some_and(|x| x.minute < min_keep) {
            self.minutes.pop_front();
        }
        while self.minutes.len() > ABSORB_BASELINE_MINS + 2 {
            self.minutes.pop_front();
        }
    }

    fn stats(&self, now_minute: i64) -> (u64, f64, f64) {
        let min_keep = now_minute - ABSORB_BASELINE_MINS as i64;
        let mut acc = MinuteMoments::default();
        for m in &self.minutes {
            if m.minute >= min_keep {
                acc = acc.merge(m);
            }
        }
        let std = if acc.n > 1 { (acc.m2 / acc.n as f64).max(0.0).sqrt() } else { 0.0 };
        (acc.n, acc.mean, std)
    }
}

/// Bucket price to ~1e-5 relative precision (~0.1 bp) so exact single-level touches group
/// cleanly across assets from $0.0001 memecoins to $100,000 BTC.
fn absorb_price_key(price: f64) -> i64 {
    if !(price.is_finite() && price > 0.0) {
        return 0;
    }
    let exp = price.log10().floor() as i32;
    let step = 10f64.powi(exp - 4);
    (price / step).round() as i64
}

#[derive(Default)]
pub struct PassiveAbsorptionDetector {
    streams: HashMap<(String, i64, bool), AbsorbStream>,
    baselines: HashMap<String, MarketBaseline>,
    cooldown: HashMap<(String, i64, bool), i64>,
    history: VecDeque<IcebergSignal>,
}

impl PassiveAbsorptionDetector {
    pub fn push(&mut self, trade: &NormalizedTrade, local_now: i64) {
        if !(trade.price.is_finite() && trade.price > 0.0 && trade.usd.is_finite() && trade.usd > 0.0) {
            return;
        }
        let pkey = absorb_price_key(trade.price);
        let key = (trade.market.clone(), pkey, trade.buy);
        if !self.streams.contains_key(&key) && self.streams.len() >= MAX_ABSORB_KEYS {
            let stale = local_now - ABSORB_LATE_MS * 4;
            self.streams.retain(|_, s| s.last_local_at >= stale);
            if self.streams.len() >= MAX_ABSORB_KEYS {
                return;
            }
        }
        let entry = self.streams.entry(key).or_insert_with(|| {
            let coin = MarketRef::parse(&trade.market).map_or_else(|| coin_of_symbol(&trade.native), |m| coin_of_symbol(&m.symbol));
            AbsorbStream {
                coin,
                market: trade.market.clone(),
                venue: trade.venue.id().to_string(),
                market_kind: market_kind_str(trade.venue.kind()),
                taker_buy: trade.buy,
                pending: Vec::new(),
                window: VecDeque::new(),
                window_usd: 0.0,
                window_qty: 0.0,
                last_local_at: local_now,
            }
        });
        entry.last_local_at = local_now;
        entry.pending.push(AbsorbTick {
            at: trade.at,
            local_at: local_now,
            price: trade.price,
            qty: trade.qty,
            usd: trade.usd,
        });
    }

    /// Release fills older than `ABSORB_LATE_MS` (250ms) in timestamp order and evaluate
    /// 10ms sliding single-price absorption bursts against each market's 30m baseline.
    pub fn flush(&mut self, local_now: i64) -> Vec<WhaleEventRow> {
        let ready_cutoff = local_now - ABSORB_LATE_MS;
        let mut events = Vec::new();
        let mut dead_keys = Vec::new();

        for (key, s) in &mut self.streams {
            if !s.pending.is_empty() && s.pending.iter().any(|t| t.local_at <= ready_cutoff) {
                s.pending.sort_by_key(|t| t.at);
                let mut still_pending = Vec::new();
                let mut peak_usd = 0.0f64;
                let mut peak_qty = 0.0f64;
                let mut peak_fills = 0i32;
                let mut peak_price = 0.0f64;
                let mut peak_t0 = 0i64;
                let mut peak_t1 = 0i64;

                for tick in s.pending.drain(..) {
                    if tick.local_at > ready_cutoff {
                        still_pending.push(tick);
                        continue;
                    }
                    s.window_usd += tick.usd;
                    s.window_qty += tick.qty;
                    s.window.push_back(tick);
                    let newest_at = s.window.back().map_or(0, |t| t.at);
                    while s.window.front().is_some_and(|t| newest_at - t.at > ABSORB_WINDOW_MS) {
                        if let Some(old) = s.window.pop_front() {
                            s.window_usd = (s.window_usd - old.usd).max(0.0);
                            s.window_qty = (s.window_qty - old.qty).max(0.0);
                        }
                    }
                    if s.window.len() >= 2 && s.window_usd > peak_usd {
                        peak_usd = s.window_usd;
                        peak_qty = s.window_qty;
                        peak_fills = s.window.len() as i32;
                        peak_price = s.window.back().map_or(0.0, |t| t.price);
                        peak_t0 = s.window.front().map_or(0, |t| t.at);
                        peak_t1 = newest_at;
                    }
                }
                s.pending = still_pending;

                let scale = coin_scale(&s.coin);
                let group_floor = (25_000.0 * scale).max(10_000.0);
                if peak_usd >= group_floor && peak_fills >= 2 {
                    let minute = peak_t1 / 60_000;
                    let base = self.baselines.entry(s.market.clone()).or_default();
                    let (n, mean, std) = base.stats(minute);
                    // Record burst into baseline AFTER evaluating against prior baseline so an outlier doesn't mask itself.
                    base.push(minute, peak_usd);

                    let hard_floor = (100_000.0 * scale).max(35_000.0);
                    let (triggered, sigma) = if n >= 20 && std > 1e-6 {
                        let z = (peak_usd - mean) / std;
                        let thresh = (mean + ABSORB_SIGMA_K * std).max(hard_floor);
                        (peak_usd >= thresh, z)
                    } else {
                        (peak_usd >= hard_floor * 2.5, 0.0)
                    };

                    if triggered {
                        // Passive side is the opposite of the aggressor: taker sells absorbed by passive bids = bullish `"buy"`.
                        let passive_is_bid = !s.taker_buy;
                        let cd_key = (s.market.clone(), key.1, passive_is_bid);
                        let cooled = self.cooldown.get(&cd_key).is_none_or(|&t| peak_t1 - t >= ABSORB_COOLDOWN_MS);
                        if cooled {
                            self.cooldown.insert(cd_key, peak_t1);
                            let side = if passive_is_bid { "buy" } else { "sell" };
                            let dur_ms = (peak_t1 - peak_t0).max(1);
                            let sigma_tag = if sigma > 0.0 { format!(", {sigma:.1}σ") } else { String::new() };
                            let label = format!(
                                "Iceberg absorption · ${} {} absorbed in {}ms ({} fills{sigma_tag})",
                                format_turnover(peak_usd),
                                if passive_is_bid { "bid" } else { "ask" },
                                dur_ms,
                                peak_fills,
                            );
                            self.history.push_front(IcebergSignal {
                                at: peak_t1,
                                coin: s.coin.clone(),
                                market: s.market.clone(),
                                venue: s.venue.clone(),
                                side,
                                price: peak_price,
                                absorbed_usd: peak_usd,
                                fills: peak_fills,
                                duration_ms: dur_ms,
                                sigma,
                            });
                            while self.history.len() > SIGNAL_RING_MAX {
                                self.history.pop_back();
                            }
                            events.push(WhaleEventRow {
                                id: format!(
                                    "ice:{}:{}:{}:{}",
                                    s.market,
                                    if passive_is_bid { 'b' } else { 's' },
                                    key.1,
                                    peak_t1
                                ),
                                at: peak_t1,
                                coin: s.coin.clone(),
                                market: s.market.clone(),
                                venue: s.venue.clone(),
                                market_kind: s.market_kind.to_string(),
                                kind: "absorption".to_string(),
                                side: side.to_string(),
                                price: peak_price,
                                end_price: None,
                                qty: peak_qty,
                                usd: peak_usd,
                                prints: Some(peak_fills),
                                label: Some(label),
                                wallet: None,
                            });
                        }
                    }
                }
            }
            if s.pending.is_empty() && local_now - s.last_local_at > ABSORB_LATE_MS * 4 {
                dead_keys.push(key.clone());
            }
        }

        for k in dead_keys {
            self.streams.remove(&k);
        }
        if self.cooldown.len() > 512 {
            self.cooldown.retain(|_, t| local_now - *t < ABSORB_COOLDOWN_MS * 4);
        }
        events
    }

    pub fn recent(&self, coin: Option<&str>, now: i64) -> Vec<IcebergSignal> {
        let cutoff = now - SIGNAL_RING_TTL_MS;
        self.history
            .iter()
            .filter(|s| s.at >= cutoff && coin.is_none_or(|c| s.coin == c))
            .cloned()
            .collect()
    }
}

/// Format a clean `WhaleEventRow` from a single exact-key `MarketOrder` that meets `min_usd`.
pub fn market_order_to_event(o: &MarketOrder, min_usd: f64) -> Option<WhaleEventRow> {
    if !(o.usd.is_finite() && o.usd >= min_usd && o.start_price > 0.0) {
        return None;
    }
    let price_span = (o.hi_price - o.lo_price).abs();
    let price_moved = price_span > o.start_price * 1e-6;
    let is_sweep = o.fills > 1 && price_moved;
    let side = if o.buy { "buy" } else { "sell" };
    let id = format!(
        "ord:{}:{}:{}:{}:{}",
        o.market,
        if o.buy { 'b' } else { 's' },
        o.start_at,
        o.fills,
        o.usd.round() as i64
    );
    let label = if is_sweep {
        Some(format!("{} fills across {}", o.fills, format_price(price_span, None)))
    } else if o.fills > 1 {
        Some(format!("{} fills reconstructed", o.fills))
    } else {
        None
    };
    Some(WhaleEventRow {
        id,
        at: o.last_at,
        coin: o.coin.clone(),
        market: o.market.clone(),
        venue: o.venue.clone(),
        market_kind: o.market_kind.to_string(),
        kind: if is_sweep { "sweep".to_string() } else { "print".to_string() },
        side: side.to_string(),
        price: o.vwap,
        end_price: is_sweep.then_some(if o.buy { o.hi_price } else { o.lo_price }),
        qty: o.qty,
        usd: o.usd,
        prints: (o.fills > 1).then_some(o.fills),
        label,
        wallet: o.wallet.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tradoor_venues::Venue;

    fn mk_trade(market: &str, venue: Venue, price: f64, qty: f64, buy: bool, at: i64, order_key: Option<&str>) -> NormalizedTrade {
        NormalizedTrade {
            market: market.to_string(),
            venue,
            native: market.split_once(':').map_or(market, |(_, s)| s).to_string(),
            price,
            qty,
            usd: price * qty,
            buy,
            at,
            lighter_id: None,
            taker_wallet: None,
            maker_wallet: None,
            order_key: order_key.map(str::to_string),
        }
    }

    #[test]
    fn order_builder_groups_by_venue_order_key_without_conflating_adjacent_orders() {
        let mut b = OrderBuilder::default();
        // Order A split across 3 fills spanning 30ms with the same Coinbase taker_order_id.
        assert!(b.push(&mk_trade("coinbase-spot:BTCUSDT", Venue::CoinbaseSpot, 100_000.0, 0.3, true, 1_000, Some("ord-A")), 1_000).is_none());
        assert!(b.push(&mk_trade("coinbase-spot:BTCUSDT", Venue::CoinbaseSpot, 100_010.0, 0.4, true, 1_015, Some("ord-A")), 1_015).is_none());
        assert!(b.push(&mk_trade("coinbase-spot:BTCUSDT", Venue::CoinbaseSpot, 100_020.0, 0.3, true, 1_030, Some("ord-A")), 1_030).is_none());

        // Order B arrives 1ms later with a different key — immediately closes Order A without merging.
        let closed_a = b
            .push(&mk_trade("coinbase-spot:BTCUSDT", Venue::CoinbaseSpot, 100_025.0, 0.2, true, 1_031, Some("ord-B")), 1_031)
            .expect("Order A should flush immediately on key change");
        assert!(closed_a.exact_key);
        assert_eq!(closed_a.fills, 3);
        assert!((closed_a.qty - 1.0).abs() < 1e-9);
        assert!((closed_a.lo_price - 100_000.0).abs() < 1e-6);
        assert!((closed_a.hi_price - 100_020.0).abs() < 1e-6);

        // Order B flushes after 150ms quiet period.
        assert!(b.flush_expired(1_100).is_empty());
        let flushed = b.flush_expired(1_182);
        assert_eq!(flushed.len(), 1);
        assert_eq!(flushed[0].fills, 1);
        assert!((flushed[0].qty - 0.2).abs() < 1e-9);
    }

    #[test]
    fn cross_venue_coincidence_triggers_within_5ms_and_rejects_wider_gaps() {
        let mut tracker = CrossVenueCoincidenceTracker::default();
        let o1 = MarketOrder {
            market: "binance-perp:BTCUSDT".into(),
            coin: "BTC".into(),
            venue: "binance-perp".into(),
            market_kind: "perp",
            buy: true,
            start_at: 10_000,
            last_at: 10_000,
            start_price: 90_000.0,
            end_price: 90_010.0,
            lo_price: 90_000.0,
            hi_price: 90_010.0,
            vwap: 90_005.0,
            qty: 0.7,
            usd: 63_000.0,
            fills: 2,
            wallet: None,
            exact_key: false,
        };
        assert!(tracker.push(&o1).is_none());

        // 8ms later on Bybit — outside strict 5ms window.
        let mut o_late = o1.clone();
        o_late.market = "bybit-perp:BTCUSDT".into();
        o_late.venue = "bybit-perp".into();
        o_late.start_at = 10_008;
        o_late.last_at = 10_008;
        assert!(tracker.push(&o_late).is_none());

        // 3ms after o_late on Coinbase -> triggers coincidence between Bybit & Coinbase!
        let mut o_hit = o1.clone();
        o_hit.market = "coinbase-spot:BTCUSDT".into();
        o_hit.venue = "coinbase-spot".into();
        o_hit.market_kind = "spot";
        o_hit.start_at = 10_011;
        o_hit.last_at = 10_011;
        let ev = tracker.push(&o_hit).expect("2 venues within 3ms should emit coincidence");
        assert_eq!(ev.venue, "multi");
        assert_eq!(ev.kind, "sweep");
        assert_eq!(ev.side, "buy");
        assert!(ev.usd >= 120_000.0);
        assert!(ev.label.as_deref().unwrap().contains("Cross-venue SOR sweep"));
        assert_eq!(tracker.recent(Some("BTC"), 11_000).len(), 1);
    }

    #[test]
    fn repeat_burst_detects_five_equal_clips_within_ten_seconds() {
        let mut rep = RepeatBurstTracker::default();
        let mut emitted = None;
        for i in 0..5 {
            let o = MarketOrder {
                market: "coinbase-spot:BTCUSDT".into(),
                coin: "BTC".into(),
                venue: "coinbase-spot".into(),
                market_kind: "spot",
                buy: true,
                start_at: 20_000 + i * 2_000,
                last_at: 20_000 + i * 2_000,
                start_price: 90_000.0,
                end_price: 90_000.0,
                lo_price: 90_000.0,
                hi_price: 90_000.0,
                vwap: 90_000.0,
                qty: 0.15,
                usd: 13_500.0 * (1.0 + (i as f64 - 2.0) * 0.002),
                fills: 1,
                wallet: None,
                exact_key: true,
            };
            if let Some(ev) = rep.push(&o) {
                emitted = Some(ev);
            }
        }
        let ev = emitted.expect("5 equal clips totaling $67.5K should emit slicer burst");
        assert_eq!(ev.kind, "slicer");
        assert_eq!(ev.side, "buy");
        assert!(ev.label.as_deref().unwrap().contains("Clip burst"));
    }

    #[test]
    fn slicer_detector_identifies_sustained_exact_twap_bot() {
        let mut det = SlicerDetector::default();
        let base_t = 1_700_000_000_000i64;
        let mut emitted_events = Vec::new();

        // Simulate a steady Coinbase spot buyer clipping ~$10K every 5s ($120K/min) for 9 minutes.
        for minute in 0..9 {
            for step in 0..12 {
                let at = base_t + minute * 60_000 + step * 5_000;
                let o = MarketOrder {
                    market: "coinbase-spot:BTCUSDT".into(),
                    coin: "BTC".into(),
                    venue: "coinbase-spot".into(),
                    market_kind: "spot",
                    buy: true,
                    start_at: at,
                    last_at: at,
                    start_price: 95_000.0,
                    end_price: 95_000.0,
                    lo_price: 95_000.0,
                    hi_price: 95_000.0,
                    vwap: 95_000.0,
                    qty: 10_000.0 / 95_000.0,
                    usd: 10_000.0,
                    fills: 1,
                    wallet: None,
                    exact_key: true,
                };
                det.push(&o);
            }
            let eval_at = base_t + (minute + 1) * 60_000;
            emitted_events.extend(det.evaluate(eval_at));
        }

        assert_eq!(emitted_events.len(), 1, "sustained TWAP should emit exactly once on confirmation");
        let ev = &emitted_events[0];
        assert_eq!(ev.kind, "slicer");
        assert_eq!(ev.side, "buy");
        assert!(ev.label.as_deref().unwrap().contains("TWAP buy"));
        let active = det.active(Some("BTC"), base_t + 9 * 60_000);
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].every_s, 5);
        assert_eq!(active[0].profile, "exact");
        assert!(active[0].rate_usd_min >= 100_000.0);
    }

    #[test]
    fn passive_absorption_detector_flags_10ms_iceberg_spike() {
        let mut det = PassiveAbsorptionDetector::default();
        let base_t = 1_700_000_000_000i64;

        // Seed 24 ordinary ~$30K 10ms bursts across minutes to build a clean baseline.
        for i in 0..24 {
            let t = base_t + i * 20_000;
            let px = 90_000.0 + (i as f64) * 5.0;
            let usd_each = 15_000.0 + ((i % 3) as f64) * 500.0;
            det.push(&mk_trade("binance-perp:BTCUSDT", Venue::BinancePerp, px, usd_each / px, false, t, None), t);
            det.push(&mk_trade("binance-perp:BTCUSDT", Venue::BinancePerp, px, usd_each / px, false, t + 4, None), t + 4);
            assert!(det.flush(t + 300).is_empty(), "baseline bursts must not trigger");
        }

        // Now slam a passive bid iceberg at $90,500 with 4 aggressive sells totaling $320K inside 6ms.
        let spike_t = base_t + 25 * 20_000;
        for j in 0..4 {
            det.push(
                &mk_trade("binance-perp:BTCUSDT", Venue::BinancePerp, 90_500.0, 80_000.0 / 90_500.0, false, spike_t + j * 2, None),
                spike_t + j * 2,
            );
        }
        let evs = det.flush(spike_t + 300);
        assert_eq!(evs.len(), 1, "huge 10ms single-price sell burst should emit bullish bid iceberg absorption");
        assert_eq!(evs[0].kind, "absorption");
        assert_eq!(evs[0].side, "buy", "passive bid absorbing aggressive sells is bullish");
        assert!(evs[0].usd >= 319_000.0);
        assert!(evs[0].label.as_deref().unwrap().contains("Iceberg absorption"));
        assert_eq!(det.recent(Some("BTC"), spike_t + 1_000).len(), 1);
    }
}
