//! Server-side Whale Watcher Context Multipliers (Step 2 — LLM-Ready Microstructure State):
//!
//! 1. `SizeFlowTracker`:
//!    - Coin-scaled disjoint order-size buckets (`retail` / `mid` / `whale`) × (`spot` / `perp`)
//!      fed from exact reconstructed `MarketOrder`s across a rolling 24h 1-minute ring.
//!    - Separate **Whale Buy VWAP** & **Whale Sell VWAP** (window + UTC daily session, seeded
//!      from `whale_event` on startup so session VWAP is available immediately).
//!    - **Non-zero baseline z-scores** (`non_zero_z`) excluding zero-activity windows so sparse
//!      whale buckets never over-trigger, plus activity-gated dominance flags and `AverageSize`
//!      buy/sell skew (`log2(avg_buy / avg_sell)`).
//! 2. `NlNsAttributor`:
//!    - Minute-by-minute per-venue ΔOI attribution (`New Longs / New Shorts / Longs Closed /
//!      Shorts Closed`) joining Tradoor's existing 9-venue `open_interest` table with per-venue
//!      perp taker delta (`flow_minute` + live in-memory `SizeFlowTracker`).
//! 3. `DepthContextTracker`:
//!    - Live ±0.5% / ±1.0% / ±2.5% orderbook depth imbalance + `spread_bps` + explicit
//!      `DepthCoverage` guard (`reaches_bounds` vs `falls_short`) so thin books never lie.
//!    - Exponentially distance-weighted Liquidity Tracker (`LT`, half-lives 10 / 50 / 250 bp,
//!      anchored to best bid / best ask).
//!    - Non-parametric empirical percentile ranking against 16-minute closing-minute book
//!      snapshots (seeded from Postgres `heatmap_block` 1m history for instant 7d baselines).

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::Read;

use flate2::read::DeflateDecoder;
use serde::Serialize;
use tradoor_codec::heat::{self, Column, MID, ROWS};
use tradoor_venues::MarketRef;

use crate::whale_signals::{coin_scale, MarketOrder};
use crate::whales::coin_of_symbol;

const MINUTE_MS: i64 = 60_000;
const DAY_MS: i64 = 24 * 3_600_000;
const MAX_FLOW_MINUTES: usize = 1_440; // 24h at 1m resolution
const MAX_TRACKED_COINS: usize = 24;
const DEPTH_BANDS_BP: [f64; 3] = [50.0, 100.0, 250.0]; // 0.5%, 1.0%, 2.5%
const LT_HALF_LIVES_BP: [f64; 3] = [10.0, 50.0, 250.0];
const DEPTH_CLOSING_STRIDE_MIN: i64 = 16; // closing snapshot every 16m (LiquidityMapperFast DepthWatch)
const MAX_DEPTH_HISTORY: usize = 640; // ~7.1 days at 16m stride

// ---------------------------------------------------------------- 1. Size-Tiered Flow & Whale VWAP

#[derive(Clone, Copy, Debug, Default)]
struct TierAcc {
    buy_usd: f64,
    sell_usd: f64,
    buy_coins: f64,
    sell_coins: f64,
    buy_orders: u32,
    sell_orders: u32,
}

impl TierAcc {
    fn add(&mut self, buy: bool, usd: f64, coins: f64) {
        if buy {
            self.buy_usd += usd;
            self.buy_coins += coins;
            self.buy_orders = self.buy_orders.saturating_add(1);
        } else {
            self.sell_usd += usd;
            self.sell_coins += coins;
            self.sell_orders = self.sell_orders.saturating_add(1);
        }
    }

    fn merge(&mut self, other: &Self) {
        self.buy_usd += other.buy_usd;
        self.sell_usd += other.sell_usd;
        self.buy_coins += other.buy_coins;
        self.sell_coins += other.sell_coins;
        self.buy_orders = self.buy_orders.saturating_add(other.buy_orders);
        self.sell_orders = self.sell_orders.saturating_add(other.sell_orders);
    }

    fn net(&self) -> f64 {
        self.buy_usd - self.sell_usd
    }

    fn total(&self) -> f64 {
        self.buy_usd + self.sell_usd
    }

    fn orders(&self) -> u32 {
        self.buy_orders.saturating_add(self.sell_orders)
    }
}

#[derive(Clone, Debug, Default)]
struct MinuteFlow {
    minute: i64,
    retail_spot: TierAcc,
    retail_perp: TierAcc,
    mid_spot: TierAcc,
    mid_perp: TierAcc,
    whale_spot: TierAcc,
    whale_perp: TierAcc,
    close_price: f64,
    /// Per-venue perp taker delta (`buy_usd - sell_usd`) for live minute NL/NS attribution.
    perp_venue_delta: HashMap<String, f64>,
}

impl MinuteFlow {
    fn total_usd(&self) -> f64 {
        self.retail_spot.total()
            + self.retail_perp.total()
            + self.mid_spot.total()
            + self.mid_perp.total()
            + self.whale_spot.total()
            + self.whale_perp.total()
    }

    fn whale_total_usd(&self) -> f64 {
        self.whale_spot.total() + self.whale_perp.total()
    }

    fn all_buy_usd(&self) -> f64 {
        self.retail_spot.buy_usd
            + self.retail_perp.buy_usd
            + self.mid_spot.buy_usd
            + self.mid_perp.buy_usd
            + self.whale_spot.buy_usd
            + self.whale_perp.buy_usd
    }

    fn all_sell_usd(&self) -> f64 {
        self.retail_spot.sell_usd
            + self.retail_perp.sell_usd
            + self.mid_spot.sell_usd
            + self.mid_perp.sell_usd
            + self.whale_spot.sell_usd
            + self.whale_perp.sell_usd
    }

    fn all_buy_orders(&self) -> u32 {
        self.retail_spot.buy_orders
            + self.retail_perp.buy_orders
            + self.mid_spot.buy_orders
            + self.mid_perp.buy_orders
            + self.whale_spot.buy_orders
            + self.whale_perp.buy_orders
    }

    fn all_sell_orders(&self) -> u32 {
        self.retail_spot.sell_orders
            + self.retail_perp.sell_orders
            + self.mid_spot.sell_orders
            + self.mid_perp.sell_orders
            + self.whale_spot.sell_orders
            + self.whale_perp.sell_orders
    }
}

#[derive(Clone, Debug, Default)]
struct CoinFlowState {
    minutes: VecDeque<MinuteFlow>,
    last_price: f64,
    last_at: i64,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TierFlowSnapshot {
    pub buy_usd: f64,
    pub sell_usd: f64,
    pub net_usd: f64,
    pub total_usd: f64,
    pub orders: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub non_zero_z: Option<f64>,
    pub baseline_samples: usize,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WhaleVwapSnapshot {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub buy_vwap: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sell_vwap: Option<f64>,
    /// `(price - buy_vwap) / buy_vwap * 100`: positive = whale longs/buyers in profit.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub buy_dist_pct: Option<f64>,
    /// `(sell_vwap - price) / sell_vwap * 100`: positive = whale sellers in profit.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sell_dist_pct: Option<f64>,
    pub buy_usd: f64,
    pub sell_usd: f64,
    pub buy_coins: f64,
    pub sell_coins: f64,
    pub seeded_from_db: bool,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FlowTiersSnapshot {
    pub retail_spot: TierFlowSnapshot,
    pub retail_perp: TierFlowSnapshot,
    pub mid_spot: TierFlowSnapshot,
    pub mid_perp: TierFlowSnapshot,
    pub whale_spot: TierFlowSnapshot,
    pub whale_perp: TierFlowSnapshot,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FlowContextSnapshot {
    pub coin: String,
    pub window_min: i64,
    pub whale_cutoff_usd: f64,
    pub mid_cutoff_usd: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub price: Option<f64>,
    pub recorded_minutes: usize,
    pub total_usd: f64,
    pub whale_share_pct: f64,
    pub dominant_whale_share: bool,
    pub avg_buy_usd: f64,
    pub avg_sell_usd: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size_skew_log2: Option<f64>,
    pub whale_vwap_window: WhaleVwapSnapshot,
    pub whale_vwap_session: WhaleVwapSnapshot,
    pub tiers: FlowTiersSnapshot,
}

fn median_sorted(vals: &mut [f64]) -> Option<f64> {
    if vals.is_empty() {
        return None;
    }
    vals.sort_by(|a, b| a.total_cmp(b));
    let m = vals.len() / 2;
    Some(if vals.len() % 2 == 1 { vals[m] } else { (vals[m - 1] + vals[m]) * 0.5 })
}

fn non_zero_zscore(current_net: f64, current_total: f64, hist_nets: &[f64]) -> (Option<f64>, usize) {
    let n = hist_nets.len();
    if n < 6 || current_total <= 0.0 {
        return (None, n);
    }
    let mean = hist_nets.iter().sum::<f64>() / n as f64;
    let var = hist_nets.iter().map(|&x| (x - mean).powi(2)).sum::<f64>() / n as f64;
    let std = var.sqrt();
    if !(std.is_finite() && std > 1e-6) {
        return (None, n);
    }
    Some(((current_net - mean) / std).clamp(-20.0, 20.0)).map_or((None, n), |z| (Some(z), n))
}

fn build_vwap(
    buy_usd: f64,
    buy_coins: f64,
    sell_usd: f64,
    sell_coins: f64,
    price: Option<f64>,
    seeded_from_db: bool,
) -> WhaleVwapSnapshot {
    let buy_vwap = (buy_coins > 0.0 && buy_usd > 0.0).then(|| buy_usd / buy_coins).filter(|v| v.is_finite() && *v > 0.0);
    let sell_vwap = (sell_coins > 0.0 && sell_usd > 0.0).then(|| sell_usd / sell_coins).filter(|v| v.is_finite() && *v > 0.0);
    let buy_dist_pct = match (price, buy_vwap) {
        (Some(px), Some(vw)) if px > 0.0 && vw > 0.0 => Some(((px - vw) / vw) * 100.0),
        _ => None,
    };
    let sell_dist_pct = match (price, sell_vwap) {
        (Some(px), Some(vw)) if px > 0.0 && vw > 0.0 => Some(((vw - px) / vw) * 100.0),
        _ => None,
    };
    WhaleVwapSnapshot {
        buy_vwap,
        sell_vwap,
        buy_dist_pct,
        sell_dist_pct,
        buy_usd,
        sell_usd,
        buy_coins,
        sell_coins,
        seeded_from_db,
    }
}

#[derive(Default)]
pub struct SizeFlowTracker {
    coins: HashMap<String, CoinFlowState>,
}

impl SizeFlowTracker {
    pub fn push_order(&mut self, order: &MarketOrder) {
        if !(order.usd.is_finite() && order.usd > 0.0 && order.qty.is_finite() && order.qty > 0.0 && order.vwap.is_finite() && order.vwap > 0.0) {
            return;
        }
        if !self.coins.contains_key(&order.coin) && self.coins.len() >= MAX_TRACKED_COINS {
            if let Some(oldest) = self
                .coins
                .iter()
                .min_by_key(|(_, st)| st.last_at)
                .map(|(k, _)| k.clone())
            {
                self.coins.remove(&oldest);
            }
        }
        let scale = coin_scale(&order.coin);
        let mid_cut = 25_000.0 * scale;
        let whale_cut = 100_000.0 * scale;
        let minute = order.last_at.div_euclid(MINUTE_MS) * MINUTE_MS;

        let st = self.coins.entry(order.coin.clone()).or_default();
        st.last_price = order.vwap;
        st.last_at = st.last_at.max(order.last_at);

        let bucket = match st.minutes.back_mut() {
            Some(last) if last.minute == minute => last,
            Some(last) if minute < last.minute => {
                // Late out-of-order fill belonging to a recent prior minute.
                match st.minutes.iter_mut().rev().take(5).find(|m| m.minute == minute) {
                    Some(found) => found,
                    None => return,
                }
            }
            _ => {
                st.minutes.push_back(MinuteFlow { minute, close_price: order.vwap, ..Default::default() });
                while st.minutes.len() > MAX_FLOW_MINUTES {
                    st.minutes.pop_front();
                }
                st.minutes.back_mut().unwrap()
            }
        };
        bucket.close_price = order.vwap;

        let is_spot = order.market_kind == "spot";
        let slot = if order.usd >= whale_cut {
            if is_spot { &mut bucket.whale_spot } else { &mut bucket.whale_perp }
        } else if order.usd >= mid_cut {
            if is_spot { &mut bucket.mid_spot } else { &mut bucket.mid_perp }
        } else if is_spot {
            &mut bucket.retail_spot
        } else {
            &mut bucket.retail_perp
        };
        slot.add(order.buy, order.usd, order.qty);

        if !is_spot {
            let signed = if order.buy { order.usd } else { -order.usd };
            *bucket.perp_venue_delta.entry(order.venue.clone()).or_insert(0.0) += signed;
        }
    }

    /// Extract live minute-level perp taker delta & close price per venue for NL/NS attribution
    /// (supplements `flow_minute` for the current open minute and recent live minutes).
    pub fn live_perp_minutes(&self, coin: &str, since_ms: i64) -> (HashMap<(String, i64), f64>, HashMap<i64, f64>) {
        let mut deltas = HashMap::new();
        let mut prices = HashMap::new();
        let Some(st) = self.coins.get(coin) else { return (deltas, prices) };
        for m in &st.minutes {
            if m.minute < since_ms {
                continue;
            }
            if m.close_price > 0.0 {
                prices.insert(m.minute, m.close_price);
            }
            for (venue, &delta) in &m.perp_venue_delta {
                deltas.insert((venue.clone(), m.minute), delta);
            }
        }
        (deltas, prices)
    }

    pub fn last_price(&self, coin: &str) -> Option<f64> {
        self.coins.get(coin).map(|s| s.last_price).filter(|p| p.is_finite() && *p > 0.0)
    }

    /// Compute full Step-2 flow & Whale VWAP snapshot over `window_min` (and UTC daily session).
    /// `db_session_whale` optionally supplies `(buy_usd, buy_coins, sell_usd, sell_coins)` from
    /// Postgres `whale_event` for the portion of the UTC day prior to in-memory recording.
    pub fn snapshot(
        &self,
        coin: &str,
        window_min: i64,
        now: i64,
        db_session_whale: Option<(f64, f64, f64, f64)>,
    ) -> FlowContextSnapshot {
        let w_min = window_min.clamp(1, 1_440);
        let scale = coin_scale(coin);
        let mid_cut = 25_000.0 * scale;
        let whale_cut = 100_000.0 * scale;
        let cur_min = now.div_euclid(MINUTE_MS) * MINUTE_MS;
        let win_start = cur_min - (w_min - 1) * MINUTE_MS;
        let utc_day_start = now.div_euclid(DAY_MS) * DAY_MS;

        let Some(st) = self.coins.get(coin) else {
            let empty_tier = || TierFlowSnapshot {
                buy_usd: 0.0,
                sell_usd: 0.0,
                net_usd: 0.0,
                total_usd: 0.0,
                orders: 0,
                non_zero_z: None,
                baseline_samples: 0,
            };
            let session_vwap = match db_session_whale {
                Some((bu, bc, su, sc)) => build_vwap(bu, bc, su, sc, None, true),
                None => build_vwap(0.0, 0.0, 0.0, 0.0, None, false),
            };
            return FlowContextSnapshot {
                coin: coin.to_string(),
                window_min: w_min,
                whale_cutoff_usd: whale_cut,
                mid_cutoff_usd: mid_cut,
                price: None,
                recorded_minutes: 0,
                total_usd: 0.0,
                whale_share_pct: 0.0,
                dominant_whale_share: false,
                avg_buy_usd: 0.0,
                avg_sell_usd: 0.0,
                size_skew_log2: None,
                whale_vwap_window: build_vwap(0.0, 0.0, 0.0, 0.0, None, false),
                whale_vwap_session: session_vwap,
                tiers: FlowTiersSnapshot {
                    retail_spot: empty_tier(),
                    retail_perp: empty_tier(),
                    mid_spot: empty_tier(),
                    mid_perp: empty_tier(),
                    whale_spot: empty_tier(),
                    whale_perp: empty_tier(),
                },
            };
        };

        let price = (st.last_price.is_finite() && st.last_price > 0.0).then_some(st.last_price);
        let mut cur_rs = TierAcc::default();
        let mut cur_rp = TierAcc::default();
        let mut cur_ms = TierAcc::default();
        let mut cur_mp = TierAcc::default();
        let mut cur_ws = TierAcc::default();
        let mut cur_wp = TierAcc::default();
        let mut cur_buy_usd = 0.0;
        let mut cur_sell_usd = 0.0;
        let mut cur_buy_ord = 0u32;
        let mut cur_sell_ord = 0u32;

        let mut sess_whale = TierAcc::default();
        let earliest_in_mem = st.minutes.front().map_or(now, |m| m.minute);

        // Historical non-overlapping `w_min` chunks prior to `win_start` for non-zero z-scores.
        let win_ms = w_min * MINUTE_MS;
        let mut hist_chunks: HashMap<i64, [TierAcc; 6]> = HashMap::new();
        let mut hist_totals: HashMap<i64, (f64, f64)> = HashMap::new(); // (total_usd, whale_total_usd)

        for m in &st.minutes {
            if m.minute >= utc_day_start {
                sess_whale.merge(&m.whale_spot);
                sess_whale.merge(&m.whale_perp);
            }
            if m.minute >= win_start {
                cur_rs.merge(&m.retail_spot);
                cur_rp.merge(&m.retail_perp);
                cur_ms.merge(&m.mid_spot);
                cur_mp.merge(&m.mid_perp);
                cur_ws.merge(&m.whale_spot);
                cur_wp.merge(&m.whale_perp);
                cur_buy_usd += m.all_buy_usd();
                cur_sell_usd += m.all_sell_usd();
                cur_buy_ord = cur_buy_ord.saturating_add(m.all_buy_orders());
                cur_sell_ord = cur_sell_ord.saturating_add(m.all_sell_orders());
            } else {
                let cid = m.minute.div_euclid(win_ms);
                let arr = hist_chunks.entry(cid).or_default();
                arr[0].merge(&m.retail_spot);
                arr[1].merge(&m.retail_perp);
                arr[2].merge(&m.mid_spot);
                arr[3].merge(&m.mid_perp);
                arr[4].merge(&m.whale_spot);
                arr[5].merge(&m.whale_perp);
                let tot = hist_totals.entry(cid).or_insert((0.0, 0.0));
                tot.0 += m.total_usd();
                tot.1 += m.whale_total_usd();
            }
        }

        let make_tier = |cur: &TierAcc, idx: usize| -> TierFlowSnapshot {
            let non_zero_nets: Vec<f64> = hist_chunks
                .values()
                .filter_map(|arr| (arr[idx].total() > 0.0).then_some(arr[idx].net()))
                .collect();
            let (non_zero_z, baseline_samples) = non_zero_zscore(cur.net(), cur.total(), &non_zero_nets);
            TierFlowSnapshot {
                buy_usd: cur.buy_usd,
                sell_usd: cur.sell_usd,
                net_usd: cur.net(),
                total_usd: cur.total(),
                orders: cur.orders(),
                non_zero_z,
                baseline_samples,
            }
        };

        let mut win_whale = cur_ws;
        win_whale.merge(&cur_wp);
        let total_usd = cur_rs.total() + cur_rp.total() + cur_ms.total() + cur_mp.total() + win_whale.total();
        let whale_share_pct = if total_usd > 0.0 { (win_whale.total() / total_usd) * 100.0 } else { 0.0 };

        // Activity-gated dominance share dot: only flag when window total >= median window total
        // AND whale share exceeds historical median whale share by >= 12 percentage points.
        let mut tot_vals: Vec<f64> = hist_totals.values().filter(|(t, _)| *t > 0.0).map(|(t, _)| *t).collect();
        let mut share_vals: Vec<f64> = hist_totals
            .values()
            .filter(|(t, _)| *t > 0.0)
            .map(|(t, w)| (w / t) * 100.0)
            .collect();
        let dominant_whale_share = match (median_sorted(&mut tot_vals), median_sorted(&mut share_vals)) {
            (Some(med_tot), Some(med_share)) if tot_vals.len() >= 6 => {
                total_usd >= med_tot && whale_share_pct >= med_share + 12.0
            }
            _ => false,
        };

        let avg_buy_usd = if cur_buy_ord > 0 { cur_buy_usd / cur_buy_ord as f64 } else { 0.0 };
        let avg_sell_usd = if cur_sell_ord > 0 { cur_sell_usd / cur_sell_ord as f64 } else { 0.0 };
        let size_skew_log2 = (avg_buy_usd > 0.0 && avg_sell_usd > 0.0).then(|| (avg_buy_usd / avg_sell_usd).log2());

        // Combine in-memory UTC session whale flow with Postgres `whale_event` rows strictly before `earliest_in_mem`.
        let (sess_bu, sess_bc, sess_su, sess_sc, seeded) = match db_session_whale {
            Some((db_bu, db_bc, db_su, db_sc)) if earliest_in_mem > utc_day_start && (db_bu > 0.0 || db_su > 0.0) => (
                sess_whale.buy_usd + db_bu,
                sess_whale.buy_coins + db_bc,
                sess_whale.sell_usd + db_su,
                sess_whale.sell_coins + db_sc,
                true,
            ),
            _ => (sess_whale.buy_usd, sess_whale.buy_coins, sess_whale.sell_usd, sess_whale.sell_coins, false),
        };

        FlowContextSnapshot {
            coin: coin.to_string(),
            window_min: w_min,
            whale_cutoff_usd: whale_cut,
            mid_cutoff_usd: mid_cut,
            price,
            recorded_minutes: st.minutes.len(),
            total_usd,
            whale_share_pct,
            dominant_whale_share,
            avg_buy_usd,
            avg_sell_usd,
            size_skew_log2,
            whale_vwap_window: build_vwap(win_whale.buy_usd, win_whale.buy_coins, win_whale.sell_usd, win_whale.sell_coins, price, false),
            whale_vwap_session: build_vwap(sess_bu, sess_bc, sess_su, sess_sc, price, seeded),
            tiers: FlowTiersSnapshot {
                retail_spot: make_tier(&cur_rs, 0),
                retail_perp: make_tier(&cur_rp, 1),
                mid_spot: make_tier(&cur_ms, 2),
                mid_perp: make_tier(&cur_mp, 3),
                whale_spot: make_tier(&cur_ws, 4),
                whale_perp: make_tier(&cur_wp, 5),
            },
        }
    }

    pub fn earliest_minute(&self, coin: &str) -> Option<i64> {
        self.coins.get(coin).and_then(|s| s.minutes.front()).map(|m| m.minute)
    }
}

// ---------------------------------------------------------------- 2. Minute-by-Minute NL/NS OI Attribution

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NlNsSnapshot {
    pub window_min: i64,
    pub new_longs_usd: f64,
    pub new_shorts_usd: f64,
    pub longs_closed_usd: f64,
    pub shorts_closed_usd: f64,
    pub net_oi_change_usd: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub net_oi_change_pct: Option<f64>,
    pub total_oi_usd: f64,
    /// Fraction `[0..100]` of attributed |ΔOI| backed by recorded taker delta (vs price-direction fallback).
    pub taker_attributed_pct: f64,
    pub venues_covered: usize,
    pub minutes_covered: usize,
    /// `"long_buildup" | "short_buildup" | "short_covering" | "long_unwinding" | "mixed" | "no_data"`
    pub regime: &'static str,
}

/// Map `open_interest.venue` id to its matching `TradeHub` / `flow_minute` perp venue prefix.
pub fn oi_venue_to_perp_venue(oi_venue: &str) -> Option<&'static str> {
    match oi_venue {
        "binance-usdt" | "binance-usd" => Some("binance-perp"),
        "bybit-usdt" | "bybit-usd" => Some("bybit-perp"),
        "okx-usdt" | "okx-usd" => Some("okx-perp"),
        "deribit-usd" => Some("deribit-perp"),
        "hyperliquid-usd" => Some("hyperliquid-perp"),
        "blofin-usdt" => Some("blofin-perp"),
        _ => None,
    }
}

/// Pure minute-by-minute per-venue NL/NS attribution (`LiquidityMapperFast` `nlns.ts` `fineParts`).
/// `oi_by_venue`: `oi_venue -> sorted Vec<(minute_ms, oi_coins)>`.
/// `venue_delta`: `(perp_venue, minute_ms) -> buy_usd - sell_usd`.
/// `coin_delta`: `minute_ms -> aggregate perp buy_usd - sell_usd`.
/// `prices`: `minute_ms -> price` (plus `fallback_price`).
pub fn attribute_nlns(
    window_min: i64,
    oi_by_venue: &HashMap<String, Vec<(i64, f64)>>,
    venue_delta: &HashMap<(String, i64), f64>,
    coin_delta: &HashMap<i64, f64>,
    prices: &BTreeMap<i64, f64>,
    fallback_price: Option<f64>,
) -> NlNsSnapshot {
    let mut new_longs = 0.0f64;
    let mut new_shorts = 0.0f64;
    let mut longs_closed = 0.0f64;
    let mut shorts_closed = 0.0f64;
    let mut total_abs_doi = 0.0f64;
    let mut taker_backed_doi = 0.0f64;
    let mut total_oi_start_usd = 0.0f64;
    let mut total_oi_end_usd = 0.0f64;
    let mut venues_covered = 0usize;
    let mut distinct_minutes: std::collections::HashSet<i64> = std::collections::HashSet::new();

    let price_at = |t: i64| -> Option<f64> {
        prices
            .range(..=t)
            .next_back()
            .map(|(_, &p)| p)
            .or_else(|| prices.range(t..).next().map(|(_, &p)| p))
            .or(fallback_price)
            .filter(|p| p.is_finite() && *p > 0.0)
    };

    for (oi_venue, pts) in oi_by_venue {
        if pts.len() < 2 {
            continue;
        }
        let Some(end_px) = price_at(pts.last().unwrap().0) else { continue };
        let Some(start_px) = price_at(pts.first().unwrap().0) else { continue };
        venues_covered += 1;
        total_oi_start_usd += pts.first().unwrap().1 * start_px;
        total_oi_end_usd += pts.last().unwrap().1 * end_px;

        let perp_venue = oi_venue_to_perp_venue(oi_venue);
        for pair in pts.windows(2) {
            let (t0, oi0) = pair[0];
            let (t1, oi1) = pair[1];
            if t1 <= t0 || t1 - t0 > 15 * MINUTE_MS {
                continue;
            }
            let Some(px) = price_at(t1) else { continue };
            let doi_usd = (oi1 - oi0) * px;
            if !(doi_usd.is_finite() && doi_usd.abs() > 1.0) {
                continue;
            }
            distinct_minutes.insert(t1);
            let mut taker_dir: Option<f64> = None;
            if let Some(pv) = perp_venue {
                if let Some(&d) = venue_delta.get(&(pv.to_string(), t1)) {
                    if d.abs() > 1e-6 {
                        taker_dir = Some(d);
                    }
                }
            }
            if taker_dir.is_none() {
                if let Some(&d) = coin_delta.get(&t1) {
                    if d.abs() > 1e-6 {
                        taker_dir = Some(d);
                    }
                }
            }
            let is_buy = match taker_dir {
                Some(d) => {
                    taker_backed_doi += doi_usd.abs();
                    d >= 0.0
                }
                None => {
                    // Fallback to price change only when no taker delta was recorded for that minute.
                    let prev_px = price_at(t0).unwrap_or(px);
                    px >= prev_px
                }
            };
            total_abs_doi += doi_usd.abs();
            if doi_usd > 0.0 {
                if is_buy {
                    new_longs += doi_usd;
                } else {
                    new_shorts += doi_usd;
                }
            } else if is_buy {
                shorts_closed += doi_usd.abs();
            } else {
                longs_closed += doi_usd.abs();
            }
        }
    }

    let net_oi_change_usd = (new_longs + new_shorts) - (longs_closed + shorts_closed);
    let net_oi_change_pct = (total_oi_start_usd > 0.0).then(|| (net_oi_change_usd / total_oi_start_usd) * 100.0);
    let taker_attributed_pct = if total_abs_doi > 0.0 {
        (taker_backed_doi / total_abs_doi) * 100.0
    } else {
        0.0
    };

    let regime = if venues_covered == 0 || total_abs_doi < 1_000.0 {
        "no_data"
    } else {
        let buckets = [
            ("long_buildup", new_longs),
            ("short_buildup", new_shorts),
            ("short_covering", shorts_closed),
            ("long_unwinding", longs_closed),
        ];
        let (top_name, top_val) = buckets
            .into_iter()
            .max_by(|a, b| a.1.total_cmp(&b.1))
            .unwrap_or(("mixed", 0.0));
        if top_val / total_abs_doi >= 0.42 {
            top_name
        } else {
            "mixed"
        }
    };

    NlNsSnapshot {
        window_min,
        new_longs_usd: new_longs,
        new_shorts_usd: new_shorts,
        longs_closed_usd: longs_closed,
        shorts_closed_usd: shorts_closed,
        net_oi_change_usd,
        net_oi_change_pct,
        total_oi_usd: total_oi_end_usd,
        taker_attributed_pct,
        venues_covered,
        minutes_covered: distinct_minutes.len(),
        regime,
    }
}

/// Load Postgres `open_interest` + `flow_minute` merged with live in-memory taker deltas to
/// compute accurate NL/NS OI attribution immediately (zero cold-start delay after restarts).
pub async fn query_nlns(
    pool: &deadpool_postgres::Pool,
    coin: &str,
    window_min: i64,
    now: i64,
    live_deltas: HashMap<(String, i64), f64>,
    live_prices: HashMap<i64, f64>,
    fallback_price: Option<f64>,
) -> NlNsSnapshot {
    let w_min = window_min.clamp(1, 1_440);
    let since_ms = (now.div_euclid(MINUTE_MS) - w_min - 1) * MINUTE_MS;

    let Ok(client) = pool.get().await else {
        return attribute_nlns(w_min, &HashMap::new(), &live_deltas, &HashMap::new(), &BTreeMap::new(), fallback_price);
    };

    let oi_rows = client
        .query(
            "SELECT venue, time, oi FROM open_interest WHERE coin = $1 AND time >= $2 AND time <= $3 ORDER BY venue, time ASC",
            &[&coin, &since_ms, &now],
        )
        .await
        .unwrap_or_default();

    let mut oi_by_venue: HashMap<String, Vec<(i64, f64)>> = HashMap::new();
    for r in &oi_rows {
        let venue: String = r.get(0);
        let time: i64 = r.get(1);
        let oi: f64 = r.get(2);
        if oi.is_finite() && oi >= 0.0 {
            oi_by_venue.entry(venue).or_default().push((time, oi));
        }
    }

    let flow_rows = client
        .query(
            "SELECT market, minute, buy_usd - sell_usd, price FROM flow_minute WHERE minute >= $1 AND minute <= $2",
            &[&since_ms, &now],
        )
        .await
        .unwrap_or_default();

    let mut venue_delta: HashMap<(String, i64), f64> = HashMap::new();
    let mut coin_delta: HashMap<i64, f64> = HashMap::new();
    let mut prices: BTreeMap<i64, f64> = BTreeMap::new();

    for r in &flow_rows {
        let market: String = r.get(0);
        let Some(mr) = MarketRef::parse(&market) else { continue };
        if mr.venue.kind() != tradoor_venues::Kind::Perp {
            continue;
        }
        if coin_of_symbol(&mr.symbol) != coin {
            continue;
        }
        let minute: i64 = r.get(1);
        let delta: f64 = r.get(2);
        let px: f64 = r.get(3);
        if delta.is_finite() {
            *venue_delta.entry((mr.venue.id().to_string(), minute)).or_insert(0.0) += delta;
            *coin_delta.entry(minute).or_insert(0.0) += delta;
        }
        if px.is_finite() && px > 0.0 {
            prices.insert(minute, px);
        }
    }

    // Overlay fresher live in-memory deltas and prices (especially for the open current minute).
    for ((venue, minute), delta) in live_deltas {
        let entry = venue_delta.entry((venue, minute)).or_insert(0.0);
        if delta.abs() > entry.abs() {
            let diff = delta - *entry;
            *entry = delta;
            *coin_delta.entry(minute).or_insert(0.0) += diff;
        }
    }
    for (minute, px) in live_prices {
        if px.is_finite() && px > 0.0 {
            prices.insert(minute, px);
        }
    }

    attribute_nlns(w_min, &oi_by_venue, &venue_delta, &coin_delta, &prices, fallback_price)
}

/// Seed UTC daily session Whale Buy/Sell VWAP from Postgres `whale_event` rows prior to `before_ms`.
pub async fn query_session_whale_vwap_seed(
    pool: &deadpool_postgres::Pool,
    coin: &str,
    utc_day_start: i64,
    before_ms: i64,
) -> Option<(f64, f64, f64, f64)> {
    if before_ms <= utc_day_start {
        return None;
    }
    let min_whale = 100_000.0 * coin_scale(coin);
    let client = pool.get().await.ok()?;
    let row = client
        .query_one(
            "SELECT
                 COALESCE(SUM(usd) FILTER (WHERE side = 'buy'), 0.0),
                 COALESCE(SUM(qty) FILTER (WHERE side = 'buy'), 0.0),
                 COALESCE(SUM(usd) FILTER (WHERE side = 'sell'), 0.0),
                 COALESCE(SUM(qty) FILTER (WHERE side = 'sell'), 0.0)
             FROM whale_event
             WHERE coin = $1
               AND at >= $2
               AND at < $3
               AND usd >= $4
               AND kind IN ('print', 'sweep')",
            &[&coin, &utc_day_start, &before_ms, &min_whale],
        )
        .await
        .ok()?;
    Some((row.get(0), row.get(1), row.get(2), row.get(3)))
}

// ---------------------------------------------------------------- 3. ±X% Book Depth, LT & Empirical Percentiles

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DepthBandSnapshot {
    pub band_bp: f64,
    pub bid_usd: f64,
    pub ask_usd: f64,
    /// `(bid - ask) / (bid + ask)` in `[-1.0, 1.0]`.
    pub imbalance: f64,
    /// `"reaches_bounds"` when both book sides reach `±band_bp`, else `"falls_short"`.
    pub coverage: &'static str,
    pub bid_reach_bp: f64,
    pub ask_reach_bp: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub imbalance_pct_rank: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bid_pct_rank: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ask_pct_rank: Option<f64>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LtLevelSnapshot {
    pub half_life_bp: f64,
    pub bid_usd: f64,
    pub ask_usd: f64,
    pub skew: f64,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DepthContextSnapshot {
    pub coin: String,
    pub market: String,
    pub updated_at: i64,
    pub mid: f64,
    pub spread_bps: f64,
    pub bands: Vec<DepthBandSnapshot>,
    pub lt: Vec<LtLevelSnapshot>,
    pub history_samples: usize,
    pub history_span_hours: f64,
}

#[derive(Clone, Copy, Debug)]
struct DepthHistoryPoint {
    at_min: i64,
    /// `[band_0.5%, band_1.0%, band_2.5%]` storing `(bid_usd, ask_usd, imbalance)`
    bands: [(f64, f64, f64); 3],
}

#[derive(Clone, Debug)]
struct LiveDepthReading {
    updated_at: i64,
    mid: f64,
    spread_bps: f64,
    /// Per band: `(bid_usd, ask_usd, imbalance, reaches_bounds, bid_reach_bp, ask_reach_bp)`
    bands: [(f64, f64, f64, bool, f64, f64); 3],
    /// Per LT half-life: `(bid_usd, ask_usd, skew)`
    lt: [(f64, f64, f64); 3],
}

#[derive(Clone, Debug)]
struct CoinDepthState {
    market: String,
    latest: Option<LiveDepthReading>,
    /// Closing-minute snapshots spaced by `DEPTH_CLOSING_STRIDE_MIN` (16m) for multi-day percentile ranks.
    history: VecDeque<DepthHistoryPoint>,
    /// Last 1-minute sample staged until the 16-minute boundary closes.
    last_recorded_slot: i64,
}

fn empirical_percentile(current: f64, vals: impl Iterator<Item = f64>) -> Option<f64> {
    let mut n = 0usize;
    let mut le = 0usize;
    for v in vals {
        if v.is_finite() {
            n += 1;
            if v <= current {
                le += 1;
            }
        }
    }
    (n >= 10).then(|| (le as f64 / n as f64) * 100.0)
}

#[derive(Default)]
pub struct DepthContextTracker {
    coins: HashMap<String, CoinDepthState>,
}

impl DepthContextTracker {
    /// Sample a live L2 order book (`bids`/`asks` keyed in cents -> coin qty) for `coin`/`market`.
    pub fn sample_book(
        &mut self,
        coin: &str,
        market: &str,
        bids: &BTreeMap<i64, f64>,
        asks: &BTreeMap<i64, f64>,
        mid: f64,
        now: i64,
    ) {
        if !(mid.is_finite() && mid > 0.0) || bids.is_empty() || asks.is_empty() {
            return;
        }
        let best_bid = (*bids.keys().next_back().unwrap() as f64) / 100.0;
        let best_ask = (*asks.keys().next().unwrap() as f64) / 100.0;
        if !(best_bid > 0.0 && best_ask >= best_bid) {
            return;
        }
        let spread_bps = 20_000.0 * (best_ask - best_bid) / (best_ask + best_bid);
        let lowest_bid = (*bids.keys().next().unwrap() as f64) / 100.0;
        let highest_ask = (*asks.keys().next_back().unwrap() as f64) / 100.0;
        let bid_reach_bp = ((mid - lowest_bid) / mid * 10_000.0).max(0.0);
        let ask_reach_bp = ((highest_ask - mid) / mid * 10_000.0).max(0.0);

        let mut band_bids = [0.0f64; 3];
        let mut band_asks = [0.0f64; 3];
        let mut lt_bids = [0.0f64; 3];
        let mut lt_asks = [0.0f64; 3];
        let max_band_bp = DEPTH_BANDS_BP[2];

        for (&cents, &qty) in bids.iter().rev() {
            if qty <= 0.0 {
                continue;
            }
            let px = cents as f64 / 100.0;
            let usd = px * qty;
            let d_mid_bp = ((mid - px) / mid * 10_000.0).max(0.0);
            if d_mid_bp <= max_band_bp {
                for (i, &bp) in DEPTH_BANDS_BP.iter().enumerate() {
                    if d_mid_bp <= bp {
                        band_bids[i] += usd;
                    }
                }
            }
            let d_bbo_bp = ((best_bid - px) / best_bid * 10_000.0).max(0.0);
            let mut any_lt = false;
            for (i, &hl) in LT_HALF_LIVES_BP.iter().enumerate() {
                if d_bbo_bp <= 40.0 * hl {
                    lt_bids[i] += usd * (-d_bbo_bp / hl).exp2();
                    any_lt = true;
                }
            }
            if !any_lt && d_mid_bp > max_band_bp {
                break;
            }
        }

        for (&cents, &qty) in asks.iter() {
            if qty <= 0.0 {
                continue;
            }
            let px = cents as f64 / 100.0;
            let usd = px * qty;
            let d_mid_bp = ((px - mid) / mid * 10_000.0).max(0.0);
            if d_mid_bp <= max_band_bp {
                for (i, &bp) in DEPTH_BANDS_BP.iter().enumerate() {
                    if d_mid_bp <= bp {
                        band_asks[i] += usd;
                    }
                }
            }
            let d_bbo_bp = ((px - best_ask) / best_ask * 10_000.0).max(0.0);
            let mut any_lt = false;
            for (i, &hl) in LT_HALF_LIVES_BP.iter().enumerate() {
                if d_bbo_bp <= 40.0 * hl {
                    lt_asks[i] += usd * (-d_bbo_bp / hl).exp2();
                    any_lt = true;
                }
            }
            if !any_lt && d_mid_bp > max_band_bp {
                break;
            }
        }

        let mut bands = [(0.0, 0.0, 0.0, false, 0.0, 0.0); 3];
        let mut hist_bands = [(0.0, 0.0, 0.0); 3];
        for i in 0..3 {
            let (b, a) = (band_bids[i], band_asks[i]);
            let imb = if b + a > 0.0 { (b - a) / (b + a) } else { 0.0 };
            let ok = bid_reach_bp >= DEPTH_BANDS_BP[i] && ask_reach_bp >= DEPTH_BANDS_BP[i];
            bands[i] = (b, a, imb, ok, bid_reach_bp, ask_reach_bp);
            hist_bands[i] = (b, a, imb);
        }

        let mut lt = [(0.0, 0.0, 0.0); 3];
        for i in 0..3 {
            let (b, a) = (lt_bids[i], lt_asks[i]);
            let skew = if b + a > 0.0 { (b - a) / (b + a) } else { 0.0 };
            lt[i] = (b, a, skew);
        }

        let entry = self.coins.entry(coin.to_string()).or_insert_with(|| CoinDepthState {
            market: market.to_string(),
            latest: None,
            history: VecDeque::new(),
            last_recorded_slot: -1,
        });
        entry.market = market.to_string();
        entry.latest = Some(LiveDepthReading {
            updated_at: now,
            mid,
            spread_bps,
            bands,
            lt,
        });

        let minute_k = now.div_euclid(MINUTE_MS);
        let slot = minute_k.div_euclid(DEPTH_CLOSING_STRIDE_MIN);
        if slot > entry.last_recorded_slot {
            entry.last_recorded_slot = slot;
            entry.history.push_back(DepthHistoryPoint {
                at_min: minute_k,
                bands: hist_bands,
            });
            while entry.history.len() > MAX_DEPTH_HISTORY {
                entry.history.pop_front();
            }
        } else if let Some(back) = entry.history.back_mut() {
            // Update the current 16-minute closing snapshot in place until the slot rolls over.
            back.at_min = minute_k;
            back.bands = hist_bands;
        }
    }

    /// Seed 7-day closing-minute depth percentile baselines from decoded `heatmap_block` 1m columns.
    pub fn seed_heatmap_columns(&mut self, coin: &str, market: &str, step: f64, columns: &[Column]) {
        if !(step.is_finite() && step > 0.0) || columns.is_empty() {
            return;
        }
        let entry = self.coins.entry(coin.to_string()).or_insert_with(|| CoinDepthState {
            market: market.to_string(),
            latest: None,
            history: VecDeque::new(),
            last_recorded_slot: -1,
        });
        for col in columns {
            let slot = col.k.div_euclid(DEPTH_CLOSING_STRIDE_MIN);
            if slot <= entry.last_recorded_slot {
                continue;
            }
            let mid = (col.base + MID as i64) as f64 * step + step * 0.5;
            if !(mid.is_finite() && mid > 0.0) {
                continue;
            }
            let mut b_usd = [0.0f64; 3];
            let mut a_usd = [0.0f64; 3];
            for r in 0..ROWS {
                let (bid_coins, ask_coins) = col.sides(r);
                if bid_coins <= 0.0 && ask_coins <= 0.0 {
                    continue;
                }
                let px = (col.base + r as i64) as f64 * step + step * 0.5;
                let d_bp = ((px - mid).abs() / mid) * 10_000.0;
                if d_bp > DEPTH_BANDS_BP[2] {
                    continue;
                }
                for (i, &bp) in DEPTH_BANDS_BP.iter().enumerate() {
                    if d_bp <= bp {
                        b_usd[i] += bid_coins * px;
                        a_usd[i] += ask_coins * px;
                    }
                }
            }
            let mut hist_bands = [(0.0, 0.0, 0.0); 3];
            for i in 0..3 {
                let (b, a) = (b_usd[i], a_usd[i]);
                let imb = if b + a > 0.0 { (b - a) / (b + a) } else { 0.0 };
                hist_bands[i] = (b, a, imb);
            }
            entry.last_recorded_slot = slot;
            entry.history.push_back(DepthHistoryPoint { at_min: col.k, bands: hist_bands });
            while entry.history.len() > MAX_DEPTH_HISTORY {
                entry.history.pop_front();
            }
        }
    }

    pub fn snapshot(&self, coin: &str) -> Option<DepthContextSnapshot> {
        let st = self.coins.get(coin)?;
        let live = st.latest.as_ref()?;
        let history_samples = st.history.len();
        let history_span_hours = match (st.history.front(), st.history.back()) {
            (Some(a), Some(b)) if b.at_min > a.at_min => (b.at_min - a.at_min) as f64 / 60.0,
            _ => 0.0,
        };
        let mut bands = Vec::with_capacity(3);
        for (i, &band_bp) in DEPTH_BANDS_BP.iter().enumerate() {
            let (bid_usd, ask_usd, imbalance, ok, bid_reach_bp, ask_reach_bp) = live.bands[i];
            bands.push(DepthBandSnapshot {
                band_bp,
                bid_usd,
                ask_usd,
                imbalance,
                coverage: if ok { "reaches_bounds" } else { "falls_short" },
                bid_reach_bp,
                ask_reach_bp,
                imbalance_pct_rank: empirical_percentile(imbalance, st.history.iter().map(|h| h.bands[i].2)),
                bid_pct_rank: empirical_percentile(bid_usd, st.history.iter().map(|h| h.bands[i].0)),
                ask_pct_rank: empirical_percentile(ask_usd, st.history.iter().map(|h| h.bands[i].1)),
            });
        }
        let lt = LT_HALF_LIVES_BP
            .iter()
            .enumerate()
            .map(|(i, &hl)| LtLevelSnapshot {
                half_life_bp: hl,
                bid_usd: live.lt[i].0,
                ask_usd: live.lt[i].1,
                skew: live.lt[i].2,
            })
            .collect();
        Some(DepthContextSnapshot {
            coin: coin.to_string(),
            market: st.market.clone(),
            updated_at: live.updated_at,
            mid: live.mid,
            spread_bps: live.spread_bps,
            bands,
            lt,
            history_samples,
            history_span_hours,
        })
    }
}

/// Load up to 7 days of 1-minute `heatmap_block` columns from Postgres to seed `DepthContextTracker`
/// immediately on server startup.
pub async fn load_heatmap_seed(
    pool: &deadpool_postgres::Pool,
    market: &str,
    now: i64,
) -> Vec<(f64, Vec<Column>)> {
    let since = now - 7 * DAY_MS;
    let Ok(client) = pool.get().await else { return Vec::new() };
    let Ok(rows) = client
        .query(
            "SELECT step, data FROM heatmap_block WHERE market = $1 AND res = 60000 AND start >= $2 ORDER BY start ASC",
            &[&market, &since],
        )
        .await
    else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(rows.len());
    for r in &rows {
        let step: f64 = r.get(0);
        let bytes: Vec<u8> = r.get(1);
        let mut raw = Vec::new();
        if DeflateDecoder::new(bytes.as_slice()).read_to_end(&mut raw).is_ok() {
            if let Some(cols) = heat::decode(&raw) {
                out.push((step, cols));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_order(coin: &str, venue: &str, market_kind: &'static str, buy: bool, price: f64, usd: f64, at: i64) -> MarketOrder {
        MarketOrder {
            market: format!("{venue}:{coin}USDT"),
            coin: coin.to_string(),
            venue: venue.to_string(),
            market_kind,
            buy,
            start_at: at,
            last_at: at,
            start_price: price,
            end_price: price,
            lo_price: price,
            hi_price: price,
            vwap: price,
            qty: usd / price,
            usd,
            fills: 1,
            wallet: None,
            exact_key: true,
        }
    }

    #[test]
    fn size_flow_tracker_computes_whale_vwap_spot_vs_perp_tiers_and_nonzero_zscore() {
        let mut tracker = SizeFlowTracker::default();
        let base_min = (1_700_000_000_000i64 / MINUTE_MS) * MINUTE_MS;

        // Seed 8 non-overlapping 15m historical chunks with moderate alternating whale spot activity
        // (~$200K net +/- $40K) plus empty chunks that MUST be ignored by non-zero z-score.
        for chunk in 0..8 {
            let at = base_min + chunk * 15 * MINUTE_MS + 5_000;
            let buy_sz = 200_000.0 + ((chunk % 2) as f64) * 30_000.0;
            let sell_sz = 180_000.0 - ((chunk % 2) as f64) * 20_000.0;
            tracker.push_order(&mk_order("BTC", "coinbase-spot", "spot", true, 90_000.0, buy_sz, at));
            tracker.push_order(&mk_order("BTC", "coinbase-spot", "spot", false, 90_100.0, sell_sz, at + 1_000));
            // Retail perp baseline
            tracker.push_order(&mk_order("BTC", "binance-perp", "perp", false, 90_000.0, 5_000.0, at + 2_000));
        }

        // Current 15m window: massive whale spot accumulation ($1.5M @ $91,000) vs retail perp selling ($8K @ $91,500).
        let now = base_min + 10 * 15 * MINUTE_MS + 10_000;
        tracker.push_order(&mk_order("BTC", "coinbase-spot", "spot", true, 91_000.0, 1_500_000.0, now - 5_000));
        tracker.push_order(&mk_order("BTC", "binance-perp", "perp", false, 92_000.0, 200_000.0, now - 2_000));
        tracker.push_order(&mk_order("BTC", "binance-perp", "perp", false, 92_500.0, 8_000.0, now));

        let snap = tracker.snapshot("BTC", 15, now, None);
        assert_eq!(snap.price, Some(92_500.0));
        // Whale buy VWAP should be exactly $91,000 -> whales are +1.648% in profit at $92,500!
        assert!((snap.whale_vwap_window.buy_vwap.unwrap() - 91_000.0).abs() < 1e-3);
        assert!(snap.whale_vwap_window.buy_dist_pct.unwrap() > 1.6);
        // Whale sell VWAP should be $92,000 -> whale shorts are underwater (-0.54%) at $92,500!
        assert!((snap.whale_vwap_window.sell_vwap.unwrap() - 92_000.0).abs() < 1e-3);
        assert!(snap.whale_vwap_window.sell_dist_pct.unwrap() < -0.5);
        // Non-zero z-score on whale_spot should be strongly positive (> +5σ).
        assert_eq!(snap.tiers.whale_spot.baseline_samples, 8);
        assert!(snap.tiers.whale_spot.non_zero_z.unwrap() > 5.0);
        // Average buy order ($1.5M) >> average sell order ($104K) -> positive sizeSkewLog2.
        assert!(snap.size_skew_log2.unwrap() > 3.0);
    }

    #[test]
    fn nlns_attribution_separates_new_longs_new_shorts_short_covering_and_long_unwinding() {
        let m0 = 1_700_000_040_000i64;
        let mut oi = HashMap::new();
        // Minute 1: OI +10 BTC, taker delta > 0 -> New Longs ($1M)
        // Minute 2: OI +20 BTC, taker delta < 0 -> New Shorts ($2M)
        // Minute 3: OI -5 BTC, taker delta > 0 -> Shorts Closed ($500K)
        // Minute 4: OI -3 BTC, taker delta < 0 -> Longs Closed ($300K)
        oi.insert(
            "binance-usdt".to_string(),
            vec![
                (m0, 1_000.0),
                (m0 + MINUTE_MS, 1_010.0),
                (m0 + 2 * MINUTE_MS, 1_030.0),
                (m0 + 3 * MINUTE_MS, 1_025.0),
                (m0 + 4 * MINUTE_MS, 1_022.0),
            ],
        );
        let mut vdelta = HashMap::new();
        vdelta.insert(("binance-perp".to_string(), m0 + MINUTE_MS), 400_000.0);
        vdelta.insert(("binance-perp".to_string(), m0 + 2 * MINUTE_MS), -600_000.0);
        vdelta.insert(("binance-perp".to_string(), m0 + 3 * MINUTE_MS), 250_000.0);
        vdelta.insert(("binance-perp".to_string(), m0 + 4 * MINUTE_MS), -150_000.0);

        let mut prices = BTreeMap::new();
        for i in 0..=4 {
            prices.insert(m0 + i * MINUTE_MS, 100_000.0);
        }

        let res = attribute_nlns(15, &oi, &vdelta, &HashMap::new(), &prices, Some(100_000.0));
        assert!((res.new_longs_usd - 1_000_000.0).abs() < 1.0);
        assert!((res.new_shorts_usd - 2_000_000.0).abs() < 1.0);
        assert!((res.shorts_closed_usd - 500_000.0).abs() < 1.0);
        assert!((res.longs_closed_usd - 300_000.0).abs() < 1.0);
        assert!((res.net_oi_change_usd - 2_200_000.0).abs() < 1.0);
        assert!((res.taker_attributed_pct - 100.0).abs() < 1e-6);
        assert_eq!(res.regime, "short_buildup");
    }

    #[test]
    fn depth_context_tracks_coverage_guard_lt_weighting_and_empirical_percentiles() {
        let mut depth = DepthContextTracker::default();
        let base_t = 1_700_000_000_000i64;

        // Record 12 distinct 16-minute closing snapshots with balanced ~0.0 imbalance,
        // spanning ±1.2% of mid ($100,000 -> bids down to $98,800, asks up to $101,200).
        for step in 0..12 {
            let mut bids = BTreeMap::new();
            let mut asks = BTreeMap::new();
            for lvl in 1..=12 {
                // Every $100 (10 bp) out to 120 bp (1.2%)
                bids.insert(10_000_000 - lvl * 10_000, 1.0);
                asks.insert(10_000_000 + lvl * 10_000, 1.0);
            }
            depth.sample_book("BTC", "binance-perp:BTCUSDT", &bids, &asks, 100_000.0, base_t + step * 16 * MINUTE_MS);
        }

        // Now add a heavy bid wall near touch on the 13th snapshot -> imbalance jumps to top percentile!
        let mut bids = BTreeMap::new();
        let mut asks = BTreeMap::new();
        for lvl in 1..=12 {
            bids.insert(10_000_000 - lvl * 10_000, if lvl <= 2 { 10.0 } else { 1.0 });
            asks.insert(10_000_000 + lvl * 10_000, 1.0);
        }
        depth.sample_book("BTC", "binance-perp:BTCUSDT", &bids, &asks, 100_000.0, base_t + 12 * 16 * MINUTE_MS);

        let snap = depth.snapshot("BTC").expect("BTC depth snapshot");
        assert!(snap.spread_bps > 15.0 && snap.spread_bps < 25.0);
        assert_eq!(snap.history_samples, 13);
        // ±0.5% (50 bp) and ±1.0% (100 bp) reach bounds; ±2.5% (250 bp) falls short because book only reaches 120 bp!
        assert_eq!(snap.bands[0].coverage, "reaches_bounds");
        assert_eq!(snap.bands[1].coverage, "reaches_bounds");
        assert_eq!(snap.bands[2].coverage, "falls_short");
        assert!(snap.bands[0].imbalance > 0.4);
        assert_eq!(snap.bands[0].imbalance_pct_rank, Some(100.0));
        // Near-touch LT (10 bp half-life) should skew strongly bullish (> 0.6).
        assert!(snap.lt[0].skew > 0.6);
    }
}
