//! Phase 5.3: Shadow Paper-Trade R-Multiple Tracker.
//!
//! Automatically paper-trades high-conviction System-1 consensus directional alerts
//! (`models_agreed == true`, directional `bullish`/`bearish`, max 1 open trade per coin)
//! using deterministic structural invalidation stops from WhaleTape's live `keyLevels`
//! (Session Whale Buy/Sell VWAP, L2 walls, iceberg absorptions, OI buildup zones) with
//! a clean 2R primary take-profit (or 3R on gap-through) and 24-hour time expiry.
//!
//! Exposes `GET /api/whales/paper-trades`, Telegram `/paper`, and a compact summary
//! embedded in `GET /api/whales/decisions/eval` for the Whales `AI` scorecard UI.

use std::collections::{BTreeMap, HashMap};

use axum::extract::{Query, State};
use axum::Json;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tradoor_core::format::format_price;
use tradoor_store::now_ms;

use crate::api::{ApiError, ApiResult, AppState};
use crate::decisions::{humanize_archetype, DecisionBundle};
use crate::whale_brief::build_coin_brief;
use crate::whales::valid_coin;

const MIN_STOP_PCT: f64 = 0.0045; // 0.45% minimum structural stop distance
const MAX_STOP_PCT: f64 = 0.0260; // 2.60% maximum structural stop distance
const DEFAULT_STOP_PCT: f64 = 0.0125; // 1.25% fallback if no nearby structural level
const STOP_BUFFER_PCT: f64 = 0.0010; // 0.10% breathing buffer beyond structural level
pub const EXPIRY_MS: i64 = 24 * 3_600_000;

/// Catalyst-tuned paper-trade defaults for `news_only` and `news` (15m–4h half-life).
pub const NEWS_EXPIRY_MS: i64 = 4 * 3_600_000;
const NEWS_MIN_STOP_MAJOR: f64 = 0.0050; // 0.50%
const NEWS_MAX_STOP_MAJOR: f64 = 0.0125; // 1.25%
const NEWS_DEFAULT_STOP_MAJOR: f64 = 0.0080; // 0.80%
const NEWS_MIN_STOP_ALT: f64 = 0.0080; // 0.80%
const NEWS_MAX_STOP_ALT: f64 = 0.0180; // 1.80%
const NEWS_DEFAULT_STOP_ALT: f64 = 0.0120; // 1.20%
pub const NEWS_TP1_R: f64 = 1.5;
pub const NEWS_TP2_R: f64 = 2.5;

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PaperTradeRow {
    pub id: i64,
    pub opened_at: i64,
    pub coin: String,
    pub side: String,
    pub source: String,
    pub entry_price: f64,
    pub stop_price: f64,
    pub target_2r: f64,
    pub target_3r: f64,
    pub risk_pct: f64,
    pub stop_reason: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub archetype: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub alert_p: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub models_agreed: Option<bool>,
    pub status: String,
    pub high_price: f64,
    pub low_price: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_price: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub realized_r: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pnl_pct: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<i64>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EquityPoint {
    pub at: i64,
    pub coin: String,
    pub side: String,
    pub status: String,
    pub realized_r: f64,
    pub cum_r: f64,
}

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PaperReport {
    pub hours: i64,
    pub total_trades: usize,
    pub open_count: usize,
    pub closed_count: usize,
    pub wins: usize,
    pub losses: usize,
    pub tp2_hits: usize,
    pub tp3_hits: usize,
    pub stopped_hits: usize,
    pub expired_hits: usize,
    pub win_rate: Option<f64>,
    pub total_r: f64,
    pub expectancy_r: Option<f64>,
    pub profit_factor: Option<f64>,
    pub max_drawdown_r: f64,
    pub avg_risk_pct: Option<f64>,
    pub equity_curve: Vec<EquityPoint>,
}

/// Choose a deterministic structural invalidation stop from `brief["confluence"]["keyLevels"]`.
/// Returns `(stop_price, risk_pct_percent, stop_reason)`.
pub fn select_structural_stop(side: &str, entry_price: f64, brief: &Value) -> (f64, f64, String) {
    let is_long = side == "long";
    let mut best: Option<(i32, f64, f64, String)> = None; // (priority_lower_better, dist_frac, price, reason)

    if let Some(levels) = brief["confluence"]["keyLevels"].as_array() {
        for lvl in levels {
            let Some(px) = lvl["price"].as_f64().filter(|p| p.is_finite() && *p > 0.0) else { continue };
            let dist_frac = if is_long {
                (entry_price - px) / entry_price
            } else {
                (px - entry_price) / entry_price
            };
            if !(MIN_STOP_PCT..=MAX_STOP_PCT).contains(&dist_frac) {
                continue;
            }
            let kind = lvl["kind"].as_str().unwrap_or("");
            let lvl_side = lvl["side"].as_str().unwrap_or("");
            let priority = match (is_long, kind, lvl_side) {
                (true, "whale_buy_vwap", _) => 0,
                (false, "whale_sell_vwap", _) => 0,
                (true, "l2_wall" | "wall", "buy") => 1,
                (false, "l2_wall" | "wall", "sell") => 1,
                (true, "iceberg_absorption", "buy") => 2,
                (false, "iceberg_absorption", "sell") => 2,
                (_, "oi_buildup_zone", _) => 3,
                _ => continue,
            };
            let reason = match kind {
                "whale_buy_vwap" => "Whale Buy VWAP".to_string(),
                "whale_sell_vwap" => "Whale Sell VWAP".to_string(),
                "l2_wall" | "wall" => if is_long { "Bid Wall" } else { "Ask Wall" }.to_string(),
                "iceberg_absorption" => if is_long { "Bid Iceberg" } else { "Ask Iceberg" }.to_string(),
                "oi_buildup_zone" => "OI Buildup Zone".to_string(),
                _ => "Structural Level".to_string(),
            };
            let buffered = if is_long {
                px * (1.0 - STOP_BUFFER_PCT)
            } else {
                px * (1.0 + STOP_BUFFER_PCT)
            };
            let replace = match &best {
                None => true,
                Some((bp, bd, _, _)) => priority < *bp || (priority == *bp && dist_frac < *bd),
            };
            if replace {
                best = Some((priority, dist_frac, buffered, reason));
            }
        }
    }

    let (stop_price, stop_reason) = match best {
        Some((_, _, sp, reason)) => (sp, reason),
        None => {
            let sp = if is_long {
                entry_price * (1.0 - DEFAULT_STOP_PCT)
            } else {
                entry_price * (1.0 + DEFAULT_STOP_PCT)
            };
            (sp, "Default 1.25% stop".to_string())
        }
    };
    let risk_pct = ((entry_price - stop_price).abs() / entry_price) * 100.0;
    (stop_price, risk_pct, stop_reason)
}

/// Choose a catalyst-tuned structural invalidation stop for breaking news trades (`news_only` / `news`).
/// Clamps final buffered risk distance to 0.50–1.25% (0.80% fallback) for BTC/ETH and
/// 0.80–1.80% (1.20% fallback) for alts.
pub fn select_catalyst_stop(side: &str, coin: &str, entry_price: f64, brief: &Value) -> (f64, f64, String) {
    let is_long = side == "long";
    let is_major = matches!(coin, "BTC" | "ETH");
    let (min_pct, max_pct, default_pct) = if is_major {
        (NEWS_MIN_STOP_MAJOR, NEWS_MAX_STOP_MAJOR, NEWS_DEFAULT_STOP_MAJOR)
    } else {
        (NEWS_MIN_STOP_ALT, NEWS_MAX_STOP_ALT, NEWS_DEFAULT_STOP_ALT)
    };
    let mut best: Option<(i32, f64, f64, String)> = None;

    if let Some(levels) = brief["confluence"]["keyLevels"].as_array() {
        for lvl in levels {
            let Some(px) = lvl["price"].as_f64().filter(|p| p.is_finite() && *p > 0.0) else { continue };
            let buffered = if is_long {
                px * (1.0 - STOP_BUFFER_PCT)
            } else {
                px * (1.0 + STOP_BUFFER_PCT)
            };
            let dist_frac = if is_long {
                (entry_price - buffered) / entry_price
            } else {
                (buffered - entry_price) / entry_price
            };
            if !(min_pct..=max_pct).contains(&dist_frac) {
                continue;
            }
            let kind = lvl["kind"].as_str().unwrap_or("");
            let lvl_side = lvl["side"].as_str().unwrap_or("");
            let priority = match (is_long, kind, lvl_side) {
                (true, "whale_buy_vwap", _) => 0,
                (false, "whale_sell_vwap", _) => 0,
                (true, "l2_wall" | "wall", "buy") => 1,
                (false, "l2_wall" | "wall", "sell") => 1,
                (true, "iceberg_absorption", "buy") => 2,
                (false, "iceberg_absorption", "sell") => 2,
                (_, "oi_buildup_zone", _) => 3,
                _ => continue,
            };
            let reason = match kind {
                "whale_buy_vwap" => "Whale Buy VWAP".to_string(),
                "whale_sell_vwap" => "Whale Sell VWAP".to_string(),
                "l2_wall" | "wall" => if is_long { "Bid Wall" } else { "Ask Wall" }.to_string(),
                "iceberg_absorption" => if is_long { "Bid Iceberg" } else { "Ask Iceberg" }.to_string(),
                "oi_buildup_zone" => "OI Buildup Zone".to_string(),
                _ => "Structural Level".to_string(),
            };
            let replace = match &best {
                None => true,
                Some((bp, bd, _, _)) => priority < *bp || (priority == *bp && dist_frac < *bd),
            };
            if replace {
                best = Some((priority, dist_frac, buffered, reason));
            }
        }
    }

    let (stop_price, stop_reason) = match best {
        Some((_, _, sp, reason)) => (sp, reason),
        None => {
            let sp = if is_long {
                entry_price * (1.0 - default_pct)
            } else {
                entry_price * (1.0 + default_pct)
            };
            (sp, format!("Default {:.2}% catalyst stop", default_pct * 100.0))
        }
    };
    let risk_pct = ((entry_price - stop_price).abs() / entry_price) * 100.0;
    (stop_price, risk_pct, stop_reason)
}

/// Evaluate a live mark price against an open trade and decide if it exits.
/// Computes actual R-multiples from `(target - entry) / risk` (supports 1.5R/2.5R news trades
/// as well as 2R/3R whale/AI trades) and honors `expires_at` (`None` falls back to `opened_at + 24h`).
/// Returns `Some((new_status, exit_price, realized_r, pnl_pct))` if closed.
#[allow(clippy::too_many_arguments)]
pub fn evaluate_open_trade_exit(
    side: &str,
    entry: f64,
    stop: f64,
    target_2r: f64,
    target_3r: f64,
    opened_at: i64,
    expires_at: Option<i64>,
    mark_price: f64,
    now: i64,
) -> Option<(&'static str, f64, f64, f64)> {
    let risk = (entry - stop).abs();
    if !mark_price.is_finite() || mark_price <= 0.0 || !risk.is_finite() || risk <= 0.0 {
        return None;
    }
    let is_long = side == "long";
    // Conservative ordering: check stop-loss first.
    if (is_long && mark_price <= stop) || (!is_long && mark_price >= stop) {
        let pnl_pct = -((risk / entry) * 100.0);
        return Some(("stopped", stop, -1.0, pnl_pct));
    }
    if (is_long && mark_price >= target_3r) || (!is_long && mark_price <= target_3r) {
        let signed = if is_long { target_3r - entry } else { entry - target_3r };
        let r = signed / risk;
        let pnl_pct = (signed / entry) * 100.0;
        return Some(("tp3", target_3r, r, pnl_pct));
    }
    if (is_long && mark_price >= target_2r) || (!is_long && mark_price <= target_2r) {
        let signed = if is_long { target_2r - entry } else { entry - target_2r };
        let r = signed / risk;
        let pnl_pct = (signed / entry) * 100.0;
        return Some(("tp2", target_2r, r, pnl_pct));
    }
    let deadline = expires_at.unwrap_or(opened_at + EXPIRY_MS);
    if now >= deadline {
        let signed = if is_long { mark_price - entry } else { entry - mark_price };
        let r = signed / risk;
        let pnl_pct = (signed / entry) * 100.0;
        return Some(("expired", mark_price, r, pnl_pct));
    }
    None
}

/// Open a catalyst-tuned shadow paper trade (`news_only` at `t0` or tape-confirmed `news`),
/// locked per-source (`max 1 open per coin per source`), with tight catalyst stop, 1.5R/2.5R targets,
/// and 4-hour expiry.
#[allow(clippy::too_many_arguments)]
pub async fn open_news_paper_trade(
    pool: &deadpool_postgres::Pool,
    source: &str,
    coin: &str,
    side: &str,
    entry_price: f64,
    brief: &Value,
    category: &str,
    relevance_p: f64,
    models_agreed: Option<bool>,
) -> Option<PaperTradeRow> {
    if !entry_price.is_finite() || entry_price <= 0.0 || !matches!(side, "long" | "short") {
        return None;
    }
    let Ok(client) = pool.get().await else { return None };
    let existing: i64 = client
        .query_one(
            "SELECT COUNT(*) FROM whale_paper_trade WHERE coin = $1 AND status = 'open' AND source = $2",
            &[&coin, &source],
        )
        .await
        .map(|r| r.get(0))
        .unwrap_or(1);
    if existing > 0 {
        return None;
    }

    let (stop_price, risk_pct, stop_reason) = select_catalyst_stop(side, coin, entry_price, brief);
    let risk = (entry_price - stop_price).abs();
    let (target_2r, target_3r) = if side == "long" {
        (entry_price + NEWS_TP1_R * risk, entry_price + NEWS_TP2_R * risk)
    } else {
        (entry_price - NEWS_TP1_R * risk, entry_price - NEWS_TP2_R * risk)
    };
    let opened_at = now_ms();
    let expires_at = opened_at + NEWS_EXPIRY_MS;
    let archetype = format!("{source}_{category}");

    let Ok(row) = client
        .query_one(
            "INSERT INTO whale_paper_trade (
                opened_at, coin, side, source, entry_price, stop_price, target_2r, target_3r,
                risk_pct, stop_reason, archetype, alert_p, models_agreed, status, high_price, low_price, expires_at
             ) VALUES (
                $1, $2, $3, $4, $5, $6, $7, $8,
                $9, $10, $11, $12, $13, 'open', $5, $5, $14
             ) RETURNING id",
            &[
                &opened_at,
                &coin,
                &side,
                &source,
                &entry_price,
                &stop_price,
                &target_2r,
                &target_3r,
                &risk_pct,
                &stop_reason,
                &archetype,
                &relevance_p,
                &models_agreed,
                &expires_at,
            ],
        )
        .await
    else {
        return None;
    };
    let id: i64 = row.get(0);
    tracing::info!(
        id,
        source,
        coin,
        side,
        entry = entry_price,
        stop = stop_price,
        target_1_5r = target_2r,
        risk_pct = format!("{risk_pct:.2}%"),
        stop_reason = %stop_reason,
        "opened catalyst news shadow paper trade (4h)"
    );

    Some(PaperTradeRow {
        id,
        opened_at,
        coin: coin.to_string(),
        side: side.to_string(),
        source: source.to_string(),
        entry_price,
        stop_price,
        target_2r,
        target_3r,
        risk_pct,
        stop_reason,
        archetype: Some(archetype),
        alert_p: Some(relevance_p),
        models_agreed,
        status: "open".to_string(),
        high_price: entry_price,
        low_price: entry_price,
        exit_price: None,
        exit_at: None,
        realized_r: None,
        pnl_pct: None,
        expires_at: Some(expires_at),
    })
}

/// Open a shadow paper trade when a System-1 consensus directional alert passes (max 1 open per coin).
pub async fn maybe_open_from_alert(
    pool: &deadpool_postgres::Pool,
    coin: &str,
    entry_price: f64,
    brief: &Value,
    bundle: &DecisionBundle,
    alert_min_p: f64,
) -> Option<PaperTradeRow> {
    if !entry_price.is_finite() || entry_price <= 0.0 {
        return None;
    }
    let c = &bundle.consensus;
    let side = match c.bias.as_str() {
        "bullish" => "long",
        "bearish" => "short",
        _ => return None,
    };
    // Require consensus agreement (when both models answered) and minimum alert conviction.
    if c.models_agreed == Some(false) || c.alert_worthy < alert_min_p {
        return None;
    }
    let source = if bundle.mode == "gate" { "gate_alert" } else { "consensus_shadow" };
    let Ok(client) = pool.get().await else { return None };
    let existing: i64 = client
        .query_one(
            "SELECT COUNT(*) FROM whale_paper_trade WHERE coin = $1 AND status = 'open' AND source = $2",
            &[&coin, &source],
        )
        .await
        .map(|r| r.get(0))
        .unwrap_or(1);
    if existing > 0 {
        return None;
    }

    let (stop_price, risk_pct, stop_reason) = select_structural_stop(side, entry_price, brief);
    let risk = (entry_price - stop_price).abs();
    let (target_2r, target_3r) = if side == "long" {
        (entry_price + 2.0 * risk, entry_price + 3.0 * risk)
    } else {
        (entry_price - 2.0 * risk, entry_price - 3.0 * risk)
    };
    let opened_at = bundle.evaluated_at;
    let expires_at = opened_at + EXPIRY_MS;

    let Ok(row) = client
        .query_one(
            "INSERT INTO whale_paper_trade (
                opened_at, coin, side, source, entry_price, stop_price, target_2r, target_3r,
                risk_pct, stop_reason, archetype, alert_p, models_agreed, status, high_price, low_price, expires_at
             ) VALUES (
                $1, $2, $3, $4, $5, $6, $7, $8,
                $9, $10, $11, $12, $13, 'open', $5, $5, $14
             ) RETURNING id",
            &[
                &opened_at,
                &coin,
                &side,
                &source,
                &entry_price,
                &stop_price,
                &target_2r,
                &target_3r,
                &risk_pct,
                &stop_reason,
                &c.archetype,
                &c.alert_worthy,
                &c.models_agreed,
                &expires_at,
            ],
        )
        .await
    else {
        return None;
    };
    let id: i64 = row.get(0);
    tracing::info!(
        id,
        coin,
        side,
        entry = entry_price,
        stop = stop_price,
        target_2r,
        risk_pct = format!("{risk_pct:.2}%"),
        stop_reason = %stop_reason,
        "opened shadow paper trade"
    );

    Some(PaperTradeRow {
        id,
        opened_at,
        coin: coin.to_string(),
        side: side.to_string(),
        source: source.to_string(),
        entry_price,
        stop_price,
        target_2r,
        target_3r,
        risk_pct,
        stop_reason,
        archetype: Some(c.archetype.clone()),
        alert_p: Some(c.alert_worthy),
        models_agreed: c.models_agreed,
        status: "open".to_string(),
        high_price: entry_price,
        low_price: entry_price,
        exit_price: None,
        exit_at: None,
        realized_r: None,
        pnl_pct: None,
        expires_at: Some(expires_at),
    })
}

/// Update live MFE/MAE highs/lows and check stop/TP2/TP3/24h-expiry on all open paper trades.
pub async fn update_open_paper_trades(state: &AppState) -> usize {
    let Ok(client) = state.work.get().await else { return 0 };
    let Ok(rows) = client
        .query(
            "SELECT id, opened_at, coin, side, entry_price, stop_price, target_2r, target_3r, high_price, low_price, expires_at
             FROM whale_paper_trade
             WHERE status = 'open'
             ORDER BY opened_at ASC",
            &[],
        )
        .await
    else {
        return 0;
    };
    if rows.is_empty() {
        return 0;
    }

    let now = now_ms();
    let mut prices: HashMap<String, f64> = HashMap::new();
    let mut closed = 0usize;

    for r in rows {
        let id: i64 = r.get(0);
        let opened_at: i64 = r.get(1);
        let coin: String = r.get(2);
        let side: String = r.get(3);
        let entry: f64 = r.get(4);
        let stop: f64 = r.get(5);
        let target_2r: f64 = r.get(6);
        let target_3r: f64 = r.get(7);
        let high_prev: f64 = r.get(8);
        let low_prev: f64 = r.get(9);
        let expires_at: Option<i64> = r.get(10);

        let mark = if let Some(&p) = prices.get(&coin) {
            p
        } else {
            let brief = build_coin_brief(state, &coin, 5, false).await;
            let Some(p) = brief["price"].as_f64().filter(|v| v.is_finite() && *v > 0.0) else {
                continue;
            };
            prices.insert(coin.clone(), p);
            p
        };

        let new_high = high_prev.max(mark);
        let new_low = low_prev.min(mark);
        if let Some((status, exit_px, realized_r, pnl_pct)) =
            evaluate_open_trade_exit(&side, entry, stop, target_2r, target_3r, opened_at, expires_at, mark, now)
        {
            if client
                .execute(
                    "UPDATE whale_paper_trade
                     SET status = $2, high_price = $3, low_price = $4,
                         exit_price = $5, exit_at = $6, realized_r = $7, pnl_pct = $8
                     WHERE id = $1 AND status = 'open'",
                    &[&id, &status, &new_high, &new_low, &exit_px, &now, &realized_r, &pnl_pct],
                )
                .await
                .is_ok()
            {
                tracing::info!(
                    id,
                    coin = %coin,
                    side = %side,
                    status,
                    realized_r = format!("{realized_r:+.2}R"),
                    pnl_pct = format!("{pnl_pct:+.2}%"),
                    "closed shadow paper trade"
                );
                closed += 1;
            }
        } else if new_high > high_prev || new_low < low_prev {
            let _ = client
                .execute(
                    "UPDATE whale_paper_trade SET high_price = $2, low_price = $3 WHERE id = $1",
                    &[&id, &new_high, &new_low],
                )
                .await;
        }
    }
    closed
}

pub fn compute_paper_report(rows: &[PaperTradeRow], hours: i64) -> PaperReport {
    let mut rep = PaperReport { hours, total_trades: rows.len(), ..Default::default() };
    let mut risk_sum = 0.0;
    let mut pos_r = 0.0;
    let mut neg_r = 0.0;

    // Sort closed trades chronologically for cumulative R & drawdown calculation.
    let mut closed_chrono: Vec<&PaperTradeRow> = Vec::new();
    for r in rows {
        risk_sum += r.risk_pct;
        if r.status == "open" {
            rep.open_count += 1;
        } else {
            rep.closed_count += 1;
            match r.status.as_str() {
                "tp2" => rep.tp2_hits += 1,
                "tp3" => rep.tp3_hits += 1,
                "stopped" => rep.stopped_hits += 1,
                "expired" => rep.expired_hits += 1,
                _ => {}
            }
            if let Some(rr) = r.realized_r {
                rep.total_r += rr;
                if rr > 0.0 {
                    rep.wins += 1;
                    pos_r += rr;
                } else {
                    rep.losses += 1;
                    neg_r += rr.abs();
                }
                closed_chrono.push(r);
            }
        }
    }
    closed_chrono.sort_by_key(|r| r.exit_at.unwrap_or(r.opened_at));

    let mut cum_r = 0.0;
    let mut peak_r = 0.0;
    let mut max_dd = 0.0;
    for r in closed_chrono {
        let rr = r.realized_r.unwrap_or(0.0);
        cum_r += rr;
        if cum_r > peak_r {
            peak_r = cum_r;
        }
        let dd = peak_r - cum_r;
        if dd > max_dd {
            max_dd = dd;
        }
        rep.equity_curve.push(EquityPoint {
            at: r.exit_at.unwrap_or(r.opened_at),
            coin: r.coin.clone(),
            side: r.side.clone(),
            status: r.status.clone(),
            realized_r: rr,
            cum_r,
        });
    }

    rep.max_drawdown_r = max_dd;
    if !rows.is_empty() {
        rep.avg_risk_pct = Some(risk_sum / rows.len() as f64);
    }
    if rep.closed_count > 0 {
        rep.win_rate = Some(rep.wins as f64 / rep.closed_count as f64);
        rep.expectancy_r = Some(rep.total_r / rep.closed_count as f64);
    }
    if neg_r > 0.0 {
        rep.profit_factor = Some(pos_r / neg_r);
    } else if pos_r > 0.0 {
        rep.profit_factor = Some(99.0);
    }
    rep
}

pub async fn load_paper_trades(
    pool: &deadpool_postgres::Pool,
    hours: i64,
    coin: Option<&str>,
) -> anyhow::Result<Vec<PaperTradeRow>> {
    let client = pool.get().await?;
    let since = now_ms() - hours.clamp(1, 24 * 90) * 3_600_000;
    let sql_all = "SELECT id, opened_at, coin, side, source, entry_price, stop_price, target_2r, target_3r,
                          risk_pct, stop_reason, archetype, alert_p, models_agreed, status,
                          high_price, low_price, exit_price, exit_at, realized_r, pnl_pct, expires_at
                   FROM whale_paper_trade
                   WHERE opened_at >= $1 OR status = 'open'
                   ORDER BY opened_at DESC
                   LIMIT 500";
    let sql_coin = "SELECT id, opened_at, coin, side, source, entry_price, stop_price, target_2r, target_3r,
                           risk_pct, stop_reason, archetype, alert_p, models_agreed, status,
                           high_price, low_price, exit_price, exit_at, realized_r, pnl_pct, expires_at
                    FROM whale_paper_trade
                    WHERE (opened_at >= $1 OR status = 'open') AND coin = $2
                    ORDER BY opened_at DESC
                    LIMIT 500";
    let rows = match coin {
        Some(c) => client.query(sql_coin, &[&since, &c]).await?,
        None => client.query(sql_all, &[&since]).await?,
    };
    Ok(rows
        .into_iter()
        .map(|r| PaperTradeRow {
            id: r.get(0),
            opened_at: r.get(1),
            coin: r.get(2),
            side: r.get(3),
            source: r.get(4),
            entry_price: r.get(5),
            stop_price: r.get(6),
            target_2r: r.get(7),
            target_3r: r.get(8),
            risk_pct: r.get(9),
            stop_reason: r.get(10),
            archetype: r.get(11),
            alert_p: r.get(12),
            models_agreed: r.get(13),
            status: r.get(14),
            high_price: r.get(15),
            low_price: r.get(16),
            exit_price: r.get(17),
            exit_at: r.get(18),
            realized_r: r.get(19),
            pnl_pct: r.get(20),
            expires_at: r.get(21),
        })
        .collect())
}

/// Group paper trades by `source` (`gate_alert`, `news_only`, `news`, `ai`, ...) and compute a report for each.
pub fn compute_reports_by_source(rows: &[PaperTradeRow], hours: i64) -> serde_json::Map<String, Value> {
    let mut grouped: BTreeMap<&str, Vec<PaperTradeRow>> = BTreeMap::new();
    for r in rows {
        grouped.entry(r.source.as_str()).or_default().push(r.clone());
    }
    grouped
        .into_iter()
        .map(|(src, group)| (src.to_string(), json!(compute_paper_report(&group, hours))))
        .collect()
}

fn source_label(src: &str) -> &str {
    match src {
        "gate_alert" => "Whale gate (24h)",
        "consensus_shadow" => "Whale consensus (24h)",
        "news_only" => "News only (4h)",
        "news" => "News + tape (4h)",
        "ai" => "AI trader (24h)",
        other => other,
    }
}

fn fmt_px(p: f64) -> String {
    let a = p.abs();
    let d = if a >= 100.0 { 2 } else if a >= 1.0 { 4 } else { 5 };
    format_price(p, Some(d))
}

pub fn format_telegram_paper_report(report: &PaperReport, rows: &[PaperTradeRow]) -> String {
    let pct = |o: Option<f64>| o.map_or_else(|| "n/a".into(), |v| format!("{:.0}%", v * 100.0));
    let exp = report.expectancy_r.map_or_else(|| "n/a".into(), |v| format!("{v:+.2}R"));
    let pf = report.profit_factor.map_or_else(|| "n/a".into(), |v| format!("{v:.2}"));
    let mut lines = vec![
        format!("Shadow Paper-Trade R-Multiple Tracker ({}h)", report.hours),
        format!(
            "Trades: {} total ({} open · {} closed: {}W / {}L) · Win {}",
            report.total_trades,
            report.open_count,
            report.closed_count,
            report.wins,
            report.losses,
            pct(report.win_rate),
        ),
        format!(
            "Total R: {:+.2}R · Expectancy: {exp} · PF: {pf} · Max DD: -{:.2}R",
            report.total_r, report.max_drawdown_r,
        ),
        format!(
            "Exits: TP1/2={} · TP_Runner={} · Stopped={} · Expired={}",
            report.tp2_hits, report.tp3_hits, report.stopped_hits, report.expired_hits,
        ),
    ];

    // Split scorecard cleanly by source so 4h catalyst tracks and 24h whale/AI tracks never blend.
    let mut by_src: BTreeMap<&str, Vec<PaperTradeRow>> = BTreeMap::new();
    for r in rows {
        by_src.entry(r.source.as_str()).or_default().push(r.clone());
    }
    if !by_src.is_empty() {
        lines.push(String::new());
        lines.push("By Source:".into());
        for (src, group) in &by_src {
            let sr = compute_paper_report(group, report.hours);
            let sexp = sr.expectancy_r.map_or_else(|| "n/a".into(), |v| format!("{v:+.2}R"));
            lines.push(format!(
                "  {}: {} ({} open · {}W/{}L) · Win {} · {:+.2}R · Exp {}",
                source_label(src),
                sr.total_trades,
                sr.open_count,
                sr.wins,
                sr.losses,
                pct(sr.win_rate),
                sr.total_r,
                sexp,
            ));
        }
    }

    let open: Vec<&PaperTradeRow> = rows.iter().filter(|r| r.status == "open").collect();
    if !open.is_empty() {
        lines.push(String::new());
        lines.push("Open Shadow Positions:".into());
        for t in open.iter().take(6) {
            let icon = if t.side == "long" { "🟢" } else { "🔴" };
            let arch = t
                .archetype
                .as_deref()
                .map(humanize_archetype)
                .unwrap_or_else(|| "Consensus".into());
            let risk = (t.entry_price - t.stop_price).abs();
            let tp_r = if risk > 0.0 { (t.target_2r - t.entry_price).abs() / risk } else { 2.0 };
            lines.push(format!(
                "{icon} [{}] {} {} @ {} · Stop {} ({:.2}%, {}) · {:.1}R {}",
                t.source,
                t.coin,
                t.side.to_uppercase(),
                fmt_px(t.entry_price),
                fmt_px(t.stop_price),
                t.risk_pct,
                t.stop_reason,
                tp_r,
                fmt_px(t.target_2r),
            ));
            lines.push(format!("   └ {arch}"));
        }
    }

    let closed: Vec<&PaperTradeRow> = rows.iter().filter(|r| r.status != "open").take(5).collect();
    if !closed.is_empty() {
        lines.push(String::new());
        lines.push("Recent Closed:".into());
        for t in closed {
            let rr = t.realized_r.unwrap_or(0.0);
            let icon = if rr > 0.0 { "✅" } else { "❌" };
            lines.push(format!(
                "{icon} [{}] {} {} ({}) · {:+.2}R ({:+.2}%) · stop {}",
                t.source,
                t.coin,
                t.side.to_uppercase(),
                t.status.to_uppercase(),
                rr,
                t.pnl_pct.unwrap_or(0.0),
                t.stop_reason,
            ));
        }
    }
    if rows.is_empty() {
        lines.push(String::new());
        lines.push("No consensus paper trades opened yet — trades auto-open on 2/2 Consensus directional alerts with Whale VWAP / wall stops.".into());
    }
    lines.join("\n")
}

/// Compact summary JSON embedded inside `GET /api/whales/decisions/eval`.
pub async fn compact_summary_json(pool: &deadpool_postgres::Pool, hours: i64, coin: Option<&str>) -> Value {
    let Ok(rows) = load_paper_trades(pool, hours, coin).await else {
        return Value::Null;
    };
    let report = compute_paper_report(&rows, hours);
    let by_source = compute_reports_by_source(&rows, hours);
    let open: Vec<&PaperTradeRow> = rows.iter().filter(|r| r.status == "open").take(5).collect();
    let recent_closed: Vec<&PaperTradeRow> = rows.iter().filter(|r| r.status != "open").take(5).collect();
    json!({
        "report": report,
        "bySource": by_source,
        "open": open,
        "recentClosed": recent_closed,
    })
}

// ---------------------------------------------------------------- HTTP Handler

#[derive(Deserialize)]
pub struct PaperQuery {
    pub hours: Option<i64>,
    pub coin: Option<String>,
    pub source: Option<String>,
}

fn valid_source(s: &str) -> bool {
    (1..=32).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// `GET /api/whales/paper-trades?hours=168&coin=&source=`
pub async fn get_paper_trades(
    State(state): State<AppState>,
    Query(q): Query<PaperQuery>,
) -> ApiResult<Json<Value>> {
    let hours = q.hours.unwrap_or(168).clamp(1, 24 * 90);
    let coin = q
        .coin
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_uppercase);
    if let Some(c) = coin.as_deref() {
        if !valid_coin(c) {
            return Err(ApiError::bad_request("invalid coin"));
        }
    }
    let source = q
        .source
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);
    if let Some(s) = source.as_deref() {
        if !valid_source(s) {
            return Err(ApiError::bad_request("invalid source"));
        }
    }
    let all_rows = load_paper_trades(&state.pool, hours, coin.as_deref()).await?;
    let by_source = compute_reports_by_source(&all_rows, hours);
    let view_rows: Vec<PaperTradeRow> = match source.as_deref() {
        Some(src) => all_rows.into_iter().filter(|r| r.source == src).collect(),
        None => all_rows,
    };
    let report = compute_paper_report(&view_rows, hours);
    let open: Vec<&PaperTradeRow> = view_rows.iter().filter(|r| r.status == "open").collect();
    let closed: Vec<&PaperTradeRow> = view_rows.iter().filter(|r| r.status != "open").take(30).collect();
    Ok(Json(json!({
        "now": now_ms(),
        "report": report,
        "bySource": by_source,
        "open": open,
        "closed": closed,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_whale_vwap_stop_before_walls_and_falls_back_cleanly() {
        let brief = json!({
            "confluence": {
                "keyLevels": [
                    { "kind": "l2_wall", "side": "buy", "price": 49_500.0 },
                    { "kind": "whale_buy_vwap", "side": "buy", "price": 49_400.0 },
                    { "kind": "whale_sell_vwap", "side": "sell", "price": 50_650.0 }
                ]
            }
        });
        let (stop, risk_pct, reason) = select_structural_stop("long", 50_000.0, &brief);
        assert_eq!(reason, "Whale Buy VWAP");
        assert!((stop - 49_400.0 * 0.999).abs() < 1e-6);
        assert!(risk_pct > 1.2 && risk_pct < 1.4);

        // No nearby structural levels -> clean 1.25% fallback.
        let empty = json!({ "confluence": { "keyLevels": [] } });
        let (fb_stop, fb_risk, fb_reason) = select_structural_stop("short", 100.0, &empty);
        assert_eq!(fb_reason, "Default 1.25% stop");
        assert!((fb_stop - 101.25).abs() < 1e-6);
        assert!((fb_risk - 1.25).abs() < 1e-6);
    }

    #[test]
    fn evaluates_stop_tp2_tp3_expiry_and_aggregates_expectancy_and_drawdown() {
        let t0 = 1_700_000_000_000;
        // Entry 100, stop 99 (risk = 1), TP2 = 102, TP3 = 103 (2R/3R, expires_at = None -> 24h)
        assert_eq!(
            evaluate_open_trade_exit("long", 100.0, 99.0, 102.0, 103.0, t0, None, 98.5, t0 + 60_000),
            Some(("stopped", 99.0, -1.0, -1.0))
        );
        assert_eq!(
            evaluate_open_trade_exit("long", 100.0, 99.0, 102.0, 103.0, t0, None, 102.2, t0 + 60_000),
            Some(("tp2", 102.0, 2.0, 2.0))
        );
        assert_eq!(
            evaluate_open_trade_exit("long", 100.0, 99.0, 102.0, 103.0, t0, None, 103.5, t0 + 60_000),
            Some(("tp3", 103.0, 3.0, 3.0))
        );
        let exp = evaluate_open_trade_exit("short", 100.0, 101.0, 98.0, 97.0, t0, None, 99.2, t0 + EXPIRY_MS + 1000).unwrap();
        assert_eq!(exp.0, "expired");
        assert!((exp.2 - 0.8).abs() < 1e-6);

        // Catalyst news trade: 1.5R / 2.5R dynamic R math + 4h expires_at
        let news_exp = Some(t0 + NEWS_EXPIRY_MS);
        // Entry 100, stop 99.2 (risk = 0.8), TP1 = 101.2 (1.5R), TP2 = 102.0 (2.5R)
        let tp15 = evaluate_open_trade_exit("long", 100.0, 99.2, 101.2, 102.0, t0, news_exp, 101.3, t0 + 300_000).unwrap();
        assert_eq!(tp15.0, "tp2");
        assert!((tp15.2 - 1.5).abs() < 1e-6);
        assert!((tp15.3 - 1.2).abs() < 1e-6);

        let tp25 = evaluate_open_trade_exit("short", 100.0, 100.8, 98.8, 98.0, t0, news_exp, 97.9, t0 + 300_000).unwrap();
        assert_eq!(tp25.0, "tp3");
        assert!((tp25.2 - 2.5).abs() < 1e-6);
        assert!((tp25.3 - 2.0).abs() < 1e-6);

        // Not expired at 3h59m, expires at 4h00m
        assert_eq!(
            evaluate_open_trade_exit("long", 100.0, 99.2, 101.2, 102.0, t0, news_exp, 100.4, t0 + NEWS_EXPIRY_MS - 1_000),
            None
        );
        let exp4h = evaluate_open_trade_exit("long", 100.0, 99.2, 101.2, 102.0, t0, news_exp, 100.4, t0 + NEWS_EXPIRY_MS).unwrap();
        assert_eq!(exp4h.0, "expired");
        assert!((exp4h.2 - 0.5).abs() < 1e-6);

        let mk = |id: i64, at: i64, source: &str, status: &str, rr: Option<f64>| PaperTradeRow {
            id,
            opened_at: at,
            coin: "BTC".into(),
            side: "long".into(),
            source: source.into(),
            entry_price: 100.0,
            stop_price: 99.0,
            target_2r: 102.0,
            target_3r: 103.0,
            risk_pct: 1.0,
            stop_reason: "Whale Buy VWAP".into(),
            archetype: Some("spot_led_breakout".into()),
            alert_p: Some(0.8),
            models_agreed: Some(true),
            status: status.into(),
            high_price: 102.0,
            low_price: 99.0,
            exit_price: rr.map(|r| 100.0 + r),
            exit_at: rr.map(|_| at + 3600_000),
            realized_r: rr,
            pnl_pct: rr,
            expires_at: None,
        };
        let rows = vec![
            mk(1, 1000, "gate_alert", "tp2", Some(2.0)),
            mk(2, 2000, "gate_alert", "stopped", Some(-1.0)),
            mk(3, 3000, "news_only", "stopped", Some(-1.0)),
            mk(4, 4000, "news_only", "tp2", Some(1.5)),
            mk(5, 5000, "gate_alert", "open", None),
        ];
        let rep = compute_paper_report(&rows, 168);
        assert_eq!(rep.open_count, 1);
        assert_eq!(rep.closed_count, 4);
        assert_eq!(rep.wins, 2);
        assert!((rep.total_r - 1.5).abs() < 1e-6);
        assert!((rep.expectancy_r.unwrap() - 0.375).abs() < 1e-6);
        assert!((rep.profit_factor.unwrap() - 1.75).abs() < 1e-6);
        assert!((rep.max_drawdown_r - 2.0).abs() < 1e-6);
        assert_eq!(rep.equity_curve.len(), 4);

        let by_src = compute_reports_by_source(&rows, 168);
        assert_eq!(by_src.len(), 2);
        assert!((by_src["gate_alert"]["totalR"].as_f64().unwrap() - 1.0).abs() < 1e-6);
        assert!((by_src["news_only"]["totalR"].as_f64().unwrap() - 0.5).abs() < 1e-6);

        let tg = format_telegram_paper_report(&rep, &rows);
        assert!(tg.contains("By Source:"));
        assert!(tg.contains("Whale gate (24h):"));
        assert!(tg.contains("News only (4h):"));
    }

    #[test]
    fn catalyst_stop_clamps_tight_for_majors_and_wider_for_alts() {
        // BTC major: 2% wall is outside 0.50-1.25%, so falls back to 0.80%; 0.90% wall is picked.
        let wide_only = json!({
            "confluence": { "keyLevels": [{ "kind": "l2_wall", "side": "buy", "price": 49_000.0 }] }
        });
        let (stop, risk, reason) = select_catalyst_stop("long", "BTC", 50_000.0, &wide_only);
        assert!((risk - 0.80).abs() < 1e-6);
        assert!((stop - 49_600.0).abs() < 1e-6);
        assert!(reason.contains("0.80%"));

        let tight_wall = json!({
            "confluence": { "keyLevels": [{ "kind": "l2_wall", "side": "buy", "price": 49_600.0 }] }
        });
        let (stop2, risk2, reason2) = select_catalyst_stop("long", "BTC", 50_000.0, &tight_wall);
        assert_eq!(reason2, "Bid Wall");
        assert!((0.50..=1.25).contains(&risk2));
        assert!(stop2 < 49_600.0);

        // Alt (SOL): fallback 1.20%, accepts 1.50% structural stop.
        let empty = json!({ "confluence": { "keyLevels": [] } });
        let (_, alt_risk, alt_reason) = select_catalyst_stop("short", "SOL", 100.0, &empty);
        assert!((alt_risk - 1.20).abs() < 1e-6);
        assert!(alt_reason.contains("1.20%"));

        let alt_wall = json!({
            "confluence": { "keyLevels": [{ "kind": "l2_wall", "side": "sell", "price": 101.4 }] }
        });
        let (_, alt_risk2, alt_reason2) = select_catalyst_stop("short", "SOL", 100.0, &alt_wall);
        assert_eq!(alt_reason2, "Ask Wall");
        assert!((0.80..=1.80).contains(&alt_risk2));
    }
}
