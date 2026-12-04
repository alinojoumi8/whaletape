//! Optional keyless Hyperliquid whale wallet attribution & position poller (Track 2C).
//!
//! 100% public & keyless — zero API keys, zero private keys, zero authentication:
//! - Seeds up to 12 top active accounts from `GET https://stats-data.hyperliquid.xyz/Mainnet/leaderboard`
//!   (refreshed every 30 minutes) plus the HLP Vault (`0xdfc24b077bc1425ad1dea75bcb6f8158e10df303`).
//! - Dynamically tracks Hyperliquid wallets observed executing >= $100K prints on the shared
//!   `TradeHub` (capped at 24 tracked wallets with deterministic LRU eviction of non-seeded wallets).
//! - Polls `POST https://api.hyperliquid.xyz/info` strictly paced to at most 1 request every
//!   3 seconds (~20 req/min, < 2% of Hyperliquid's 1,200/min IP budget):
//!   - `clearinghouseState` for every tracked wallet (tracking all open positions for accurate
//!     delta diffing, exposing positions >= $50K in the public snapshot).
//!   - `frontendOpenOrders` for the top 6 wallets by `accountValue` (keeping orders >= $250K).
//!   - `vaultDetails` for the HLP Vault summary (refreshed every 10 minutes).
//! - Detects meaningful position deltas (>= $250K open, add, reduce, flip, or close) and emits
//!   wallet-attributed `WhaleEventRow` entries via the server whale emitter.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use reqwest::StatusCode;
use serde::de::{self, Deserializer, Visitor};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::time::{sleep, Instant};
use tradoor_core::format::{format_price, format_turnover};
use tradoor_store::now_ms;
use tradoor_venues::Venue;

use crate::dns::Doh;
use crate::trade_hub::NormalizedTrade;
use crate::whales::WhaleEventRow;

const INFO_URL: &str = tradoor_venues::hyperliquid::INFO;
const LEADERBOARD_URL: &str = "https://stats-data.hyperliquid.xyz/Mainnet/leaderboard";
const HLP_VAULT_ADDRESS: &str = "0xdfc24b077bc1425ad1dea75bcb6f8158e10df303";
const HLP_VAULT_LABEL: &str = "HLP Vault";

const MAX_TRACKED_WALLETS: usize = 24;
const LEADERBOARD_SEED_COUNT: usize = 12;
const OPEN_ORDERS_TOP_WALLETS: usize = 6;
const DYNAMIC_TRADE_MIN_USD: f64 = 100_000.0;
const MIN_POSITION_USD: f64 = 50_000.0;
const MIN_ORDER_USD: f64 = 250_000.0;
const EVENT_DELTA_MIN_USD: f64 = 250_000.0;
const MAX_ORDERS_PER_WALLET: usize = 40;
const SNAPSHOT_MAX_POSITIONS: usize = 200;
const SNAPSHOT_MAX_ORDERS: usize = 100;

/// Strict pacing: at most 1 `/info` request every 3 seconds (~20 req/min).
const POLL_INTERVAL: Duration = Duration::from_secs(3);
const BACKOFF_INTERVAL: Duration = Duration::from_secs(30);
const LEADERBOARD_REFRESH: Duration = Duration::from_secs(30 * 60);
const HLP_REFRESH: Duration = Duration::from_secs(10 * 60);
const OPEN_ORDERS_REFRESH_MS: i64 = 90_000;
const INFO_TIMEOUT: Duration = Duration::from_secs(15);
const LEADERBOARD_TIMEOUT: Duration = Duration::from_secs(35);

type Emitter = Arc<dyn Fn(WhaleEventRow) + Send + Sync>;

/// Validate and normalize a 20-byte EVM hex wallet address to lowercase `0x...`.
fn normalize_wallet(raw: &str) -> Option<String> {
    let s = raw.trim();
    if s.len() != 42 {
        return None;
    }
    let hex = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X"))?;
    if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some(format!("0x{}", hex.to_ascii_lowercase()))
}

/// Truncated address for compact labels: `0x1234…abcd`.
fn short_wallet(addr: &str) -> String {
    if addr.len() <= 10 {
        return addr.to_string();
    }
    match (addr.get(..6), addr.get(addr.len() - 4..)) {
        (Some(head), Some(tail)) => format!("{head}…{tail}"),
        _ => addr.to_string(),
    }
}

/// Map Hyperliquid native coin names (`BTC`, `kPEPE`, `xyz:SP500`) to canonical Tradoor coin ids.
fn canonical_coin(raw: &str) -> String {
    let trimmed = raw.trim();
    let base = trimmed.split_once(':').map_or(trimmed, |(_, b)| b);
    tradoor_venues::hyperliquid::base_of(base).to_ascii_uppercase()
}

fn sanitize_display_name(raw: Option<&str>) -> Option<String> {
    let cleaned: String = raw?
        .chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .chars()
        .take(32)
        .collect();
    (!cleaned.is_empty()).then_some(cleaned)
}

fn parse_f64(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    }
    .filter(|x| x.is_finite())
}

fn parse_pos_f64(v: &Value) -> Option<f64> {
    parse_f64(v).filter(|x| *x > 0.0)
}

/// Zero-Value-allocation serde helper for numeric strings or JSON numbers in the 38 MB leaderboard.
fn de_opt_f64<'de, D>(deserializer: D) -> Result<Option<f64>, D::Error>
where
    D: Deserializer<'de>,
{
    struct OptF64Visitor;
    impl<'de> Visitor<'de> for OptF64Visitor {
        type Value = Option<f64>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a float, integer, numeric string, or null")
        }

        fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_some<D2: Deserializer<'de>>(self, d: D2) -> Result<Self::Value, D2::Error> {
            d.deserialize_any(self)
        }

        fn visit_f64<E: de::Error>(self, v: f64) -> Result<Self::Value, E> {
            Ok(v.is_finite().then_some(v))
        }

        fn visit_i64<E: de::Error>(self, v: i64) -> Result<Self::Value, E> {
            Ok(Some(v as f64))
        }

        fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
            Ok(Some(v as f64))
        }

        fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
            Ok(v.trim().parse::<f64>().ok().filter(|x| x.is_finite()))
        }
    }
    deserializer.deserialize_option(OptF64Visitor)
}

// ---------------------------------------------------------------- Parsed Upstream Shapes

#[derive(Clone, Debug, PartialEq)]
struct LeaderboardEntry {
    address: String,
    account_value: f64,
    display_name: Option<String>,
    day_volume: f64,
}

#[derive(Deserialize)]
struct RawLeaderboard {
    #[serde(rename = "leaderboardRows", default)]
    leaderboard_rows: Vec<RawLeaderboardRow>,
}

#[derive(Deserialize)]
struct RawLeaderboardRow {
    #[serde(rename = "ethAddress", default)]
    eth_address: String,
    #[serde(rename = "accountValue", default, deserialize_with = "de_opt_f64")]
    account_value: Option<f64>,
    #[serde(rename = "displayName", default)]
    display_name: Option<String>,
    #[serde(rename = "windowPerformances", default)]
    window_performances: Vec<(String, RawWindowPerf)>,
}

#[derive(Deserialize)]
struct RawWindowPerf {
    #[serde(default, deserialize_with = "de_opt_f64")]
    vlm: Option<f64>,
}

/// Extract up to `limit` top whale wallets by `accountValue` from Hyperliquid's leaderboard JSON.
/// Prefers accounts with recent 24h trading volume (`day.vlm > 0`) so dormant bridge/treasury
/// addresses do not crowd out active perp whales, then fills remaining slots from all accounts.
fn parse_leaderboard(bytes: &[u8], limit: usize) -> anyhow::Result<Vec<LeaderboardEntry>> {
    let raw: RawLeaderboard = serde_json::from_slice(bytes)?;
    let mut dedup: HashMap<String, LeaderboardEntry> = HashMap::new();
    for row in raw.leaderboard_rows {
        let Some(address) = normalize_wallet(&row.eth_address) else { continue };
        if address == HLP_VAULT_ADDRESS {
            continue;
        }
        let Some(account_value) = row.account_value.filter(|v| v.is_finite() && *v > 0.0) else {
            continue;
        };
        let day_volume = row
            .window_performances
            .iter()
            .find(|(w, _)| w == "day")
            .and_then(|(_, p)| p.vlm)
            .filter(|v| v.is_finite() && *v > 0.0)
            .unwrap_or(0.0);
        let display_name = sanitize_display_name(row.display_name.as_deref());
        dedup
            .entry(address.clone())
            .and_modify(|e| {
                if account_value > e.account_value {
                    e.account_value = account_value;
                }
                if day_volume > e.day_volume {
                    e.day_volume = day_volume;
                }
                if e.display_name.is_none() {
                    e.display_name = display_name.clone();
                }
            })
            .or_insert(LeaderboardEntry {
                address,
                account_value,
                display_name,
                day_volume,
            });
    }
    let mut active: Vec<LeaderboardEntry> = Vec::new();
    let mut passive: Vec<LeaderboardEntry> = Vec::new();
    for entry in dedup.into_values() {
        if entry.day_volume > 0.0 {
            active.push(entry);
        } else {
            passive.push(entry);
        }
    }
    let cmp = |a: &LeaderboardEntry, b: &LeaderboardEntry| {
        b.account_value
            .total_cmp(&a.account_value)
            .then_with(|| a.address.cmp(&b.address))
    };
    active.sort_by(cmp);
    passive.sort_by(cmp);
    let mut out: Vec<LeaderboardEntry> = active.into_iter().take(limit).collect();
    if out.len() < limit {
        out.extend(passive.into_iter().take(limit - out.len()));
    }
    Ok(out)
}

#[derive(Clone, Debug, PartialEq)]
struct WhalePosition {
    coin: String,
    /// Signed base coins (`> 0` long, `< 0` short).
    szi: f64,
    notional_usd: f64,
    entry_px: f64,
    mark_px: f64,
    liquidation_px: Option<f64>,
    leverage: Option<f64>,
    unrealized_pnl: f64,
}

#[derive(Clone, Debug, PartialEq)]
struct ClearinghouseSnapshot {
    account_value: f64,
    total_ntl_pos: f64,
    positions: HashMap<String, WhalePosition>,
}

fn parse_clearinghouse_state(v: &Value) -> Option<ClearinghouseSnapshot> {
    let list = v.get("assetPositions").and_then(Value::as_array)?;
    let summary = if v.get("marginSummary").is_some_and(Value::is_object) {
        &v["marginSummary"]
    } else {
        &v["crossMarginSummary"]
    };
    let account_value = parse_f64(&summary["accountValue"]).filter(|x| *x >= 0.0).unwrap_or(0.0);
    let total_ntl_pos = parse_f64(&summary["totalNtlPos"]).filter(|x| *x >= 0.0).unwrap_or(0.0);

    let mut positions = HashMap::new();
    for item in list {
        let p = item.get("position").filter(|p| p.is_object())?;
        let raw_coin = p.get("coin").and_then(Value::as_str)?;
        let coin = canonical_coin(raw_coin);
        if coin.is_empty() {
            return None;
        }
        let szi = p.get("szi").and_then(parse_f64)?;
        if szi == 0.0 {
            continue;
        }
        let raw_entry = p.get("entryPx").and_then(parse_pos_f64);
        let raw_val = p.get("positionValue").and_then(parse_f64).map(f64::abs).filter(|x| *x > 0.0);
        let notional_usd = match (raw_val, raw_entry) {
            (Some(val), _) => val,
            (None, Some(ep)) => szi.abs() * ep,
            (None, None) => return None,
        };
        if !(notional_usd.is_finite() && notional_usd > 0.0) {
            return None;
        }
        let mark_px = notional_usd / szi.abs();
        let entry_px = raw_entry.unwrap_or(mark_px);
        if !(mark_px.is_finite() && mark_px > 0.0 && entry_px.is_finite() && entry_px > 0.0) {
            return None;
        }
        let liquidation_px = parse_pos_f64(&p["liquidationPx"]);
        let leverage = parse_pos_f64(&p["leverage"]["value"]).or_else(|| parse_pos_f64(&p["leverage"]));
        let unrealized_pnl = parse_f64(&p["unrealizedPnl"]).unwrap_or(0.0);
        positions.insert(
            coin.clone(),
            WhalePosition {
                coin,
                szi,
                notional_usd,
                entry_px,
                mark_px,
                liquidation_px,
                leverage,
                unrealized_pnl,
            },
        );
    }
    Some(ClearinghouseSnapshot {
        account_value,
        total_ntl_pos,
        positions,
    })
}

#[derive(Clone, Debug, PartialEq)]
struct WhaleOrder {
    coin: String,
    side: &'static str,
    price: f64,
    usd: f64,
    reduce_only: bool,
    is_trigger: bool,
    order_type: Option<String>,
}

fn parse_frontend_open_orders(v: &Value, min_usd: f64) -> Vec<WhaleOrder> {
    let Some(list) = v.as_array() else { return Vec::new() };
    let mut out = Vec::new();
    for o in list {
        let Some(raw_coin) = o["coin"].as_str() else { continue };
        // Skip spot market identifiers like `@107` or `PURR/USDC`.
        if raw_coin.starts_with('@') || raw_coin.contains('/') {
            continue;
        }
        let coin = canonical_coin(raw_coin);
        if coin.is_empty() {
            continue;
        }
        let side = match o["side"].as_str() {
            Some("B") => "buy",
            Some("A") => "sell",
            _ => continue,
        };
        let is_trigger = o["isTrigger"].as_bool().unwrap_or(false);
        let reduce_only = o["reduceOnly"].as_bool().unwrap_or(false);
        let trigger_px = if is_trigger { parse_pos_f64(&o["triggerPx"]) } else { None };
        let Some(price) = trigger_px.or_else(|| parse_pos_f64(&o["limitPx"])) else {
            continue;
        };
        let Some(sz) = parse_pos_f64(&o["sz"]).or_else(|| parse_pos_f64(&o["origSz"])) else {
            continue;
        };
        let usd = price * sz;
        if !(usd.is_finite() && usd >= min_usd) {
            continue;
        }
        let order_type = sanitize_display_name(o["orderType"].as_str());
        out.push(WhaleOrder {
            coin,
            side,
            price,
            usd,
            reduce_only,
            is_trigger,
            order_type,
        });
    }
    out.sort_by(|a, b| b.usd.total_cmp(&a.usd).then_with(|| a.coin.cmp(&b.coin)));
    out.truncate(MAX_ORDERS_PER_WALLET);
    out
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
struct HlpSummary {
    vault_address: String,
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    account_value: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    apr: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_distributable: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    leader: Option<String>,
    is_closed: bool,
    child_count: usize,
    updated_at: i64,
}

fn parse_vault_details(v: &Value, now: i64) -> Option<HlpSummary> {
    if !v.is_object() {
        return None;
    }
    let name = sanitize_display_name(v["name"].as_str()).unwrap_or_else(|| HLP_VAULT_LABEL.to_string());
    let vault_address = v["vaultAddress"]
        .as_str()
        .and_then(normalize_wallet)
        .unwrap_or_else(|| HLP_VAULT_ADDRESS.to_string());
    let apr = parse_f64(&v["apr"]);
    let max_distributable = parse_f64(&v["maxDistributable"]).filter(|x| *x >= 0.0);
    let leader = v["leader"].as_str().and_then(normalize_wallet);
    let is_closed = v["isClosed"].as_bool().unwrap_or(false);
    let child_count = v["relationship"]["data"]["childAddresses"]
        .as_array()
        .map_or(0, Vec::len);

    // Extract latest vault TVL from `portfolio` (preferring `"day"` window, falling back to any).
    let mut portfolio_tvl: Option<f64> = None;
    if let Some(windows) = v["portfolio"].as_array() {
        let extract = |entry: &Value| -> Option<f64> {
            let hist = entry.get(1)?.get("accountValueHistory")?.as_array()?;
            let last = hist.last()?;
            parse_pos_f64(last.get(1)?)
        };
        portfolio_tvl = windows
            .iter()
            .find(|w| w.get(0).and_then(Value::as_str) == Some("day"))
            .and_then(extract)
            .or_else(|| windows.iter().find_map(extract));
    }
    let account_value = portfolio_tvl.or(max_distributable);

    Some(HlpSummary {
        vault_address,
        name,
        account_value,
        apr,
        max_distributable,
        leader,
        is_closed,
        child_count,
        updated_at: now,
    })
}

// ---------------------------------------------------------------- State & Diff Engine

#[derive(Clone, Debug)]
struct TrackedWallet {
    address: String,
    custom_label: Option<String>,
    seeded: bool,
    pinned: bool,
    account_value: f64,
    last_seen_ms: i64,
    last_seen_seq: u64,
    last_polled_ms: i64,
    last_orders_ms: i64,
    has_baseline: bool,
    positions: HashMap<String, WhalePosition>,
    orders: Vec<WhaleOrder>,
}

impl TrackedWallet {
    fn display_label(&self) -> String {
        self.custom_label
            .clone()
            .unwrap_or_else(|| format!("HL Whale {}", short_wallet(&self.address)))
    }

    fn event_prefix(&self) -> &str {
        self.custom_label.as_deref().unwrap_or("HL Whale")
    }
}

#[derive(Clone, Debug, PartialEq)]
enum PollJob {
    Clearinghouse(String),
    OpenOrders(String),
}

struct TrackerState {
    wallets: HashMap<String, TrackedWallet>,
    hlp: Option<HlpSummary>,
    updated_at: i64,
    seq: u64,
}

impl TrackerState {
    fn new(now: i64) -> Self {
        let mut state = Self {
            wallets: HashMap::new(),
            hlp: None,
            updated_at: 0,
            seq: 0,
        };
        state.seq += 1;
        state.wallets.insert(
            HLP_VAULT_ADDRESS.to_string(),
            TrackedWallet {
                address: HLP_VAULT_ADDRESS.to_string(),
                custom_label: Some(HLP_VAULT_LABEL.to_string()),
                seeded: true,
                pinned: true,
                account_value: 0.0,
                last_seen_ms: now,
                last_seen_seq: state.seq,
                last_polled_ms: 0,
                last_orders_ms: 0,
                has_baseline: false,
                positions: HashMap::new(),
                orders: Vec::new(),
            },
        );
        state
    }

    fn apply_leaderboard(&mut self, entries: Vec<LeaderboardEntry>, now: i64) {
        for w in self.wallets.values_mut() {
            if !w.pinned {
                w.seeded = false;
            }
        }
        for entry in entries.into_iter().take(LEADERBOARD_SEED_COUNT) {
            if entry.address == HLP_VAULT_ADDRESS {
                continue;
            }
            self.seq += 1;
            let seq = self.seq;
            self.wallets
                .entry(entry.address.clone())
                .and_modify(|w| {
                    w.seeded = true;
                    w.last_seen_ms = w.last_seen_ms.max(now);
                    w.last_seen_seq = seq;
                    if w.custom_label.is_none() {
                        w.custom_label = entry.display_name.clone();
                    }
                    if !w.has_baseline || w.account_value <= 0.0 {
                        w.account_value = entry.account_value;
                    }
                })
                .or_insert(TrackedWallet {
                    address: entry.address,
                    custom_label: entry.display_name,
                    seeded: true,
                    pinned: false,
                    account_value: entry.account_value,
                    last_seen_ms: now,
                    last_seen_seq: seq,
                    last_polled_ms: 0,
                    last_orders_ms: 0,
                    has_baseline: false,
                    positions: HashMap::new(),
                    orders: Vec::new(),
                });
        }
        self.enforce_cap();
    }

    fn observe_wallet(&mut self, raw_addr: &str, at: i64) {
        let Some(addr) = normalize_wallet(raw_addr) else { return };
        self.seq += 1;
        let seq = self.seq;
        if let Some(existing) = self.wallets.get_mut(&addr) {
            existing.last_seen_ms = existing.last_seen_ms.max(at);
            existing.last_seen_seq = seq;
            return;
        }
        self.wallets.insert(
            addr.clone(),
            TrackedWallet {
                address: addr,
                custom_label: None,
                seeded: false,
                pinned: false,
                account_value: 0.0,
                last_seen_ms: at,
                last_seen_seq: seq,
                last_polled_ms: 0,
                last_orders_ms: 0,
                has_baseline: false,
                positions: HashMap::new(),
                orders: Vec::new(),
            },
        );
        self.enforce_cap();
    }

    fn enforce_cap(&mut self) {
        while self.wallets.len() > MAX_TRACKED_WALLETS {
            let victim = self
                .wallets
                .values()
                .filter(|w| !w.seeded && !w.pinned)
                .min_by(|a, b| {
                    a.last_seen_ms
                        .cmp(&b.last_seen_ms)
                        .then_with(|| a.last_seen_seq.cmp(&b.last_seen_seq))
                        .then_with(|| a.address.cmp(&b.address))
                })
                .map(|w| w.address.clone());
            match victim {
                Some(addr) => {
                    self.wallets.remove(&addr);
                }
                None => break,
            }
        }
    }

    fn top_order_wallets(&self) -> HashSet<String> {
        let mut ranked: Vec<&TrackedWallet> = self.wallets.values().collect();
        ranked.sort_by(|a, b| {
            b.account_value
                .total_cmp(&a.account_value)
                .then_with(|| a.address.cmp(&b.address))
        });
        ranked
            .into_iter()
            .take(OPEN_ORDERS_TOP_WALLETS)
            .map(|w| w.address.clone())
            .collect()
    }

    /// Pick the next `/info` job for this 3-second tick:
    /// 1. Any never-polled wallet's `clearinghouseState` first (highest `accountValue` first).
    /// 2. Any top-6 wallet whose `frontendOpenOrders` has not been polled in the last 90s.
    /// 3. Otherwise the stalest `clearinghouseState`.
    fn next_poll_job(&self, now: i64) -> Option<PollJob> {
        if let Some(unpolled) = self
            .wallets
            .values()
            .filter(|w| w.last_polled_ms == 0)
            .max_by(|a, b| {
                a.account_value
                    .total_cmp(&b.account_value)
                    .then_with(|| b.address.cmp(&a.address))
            })
        {
            return Some(PollJob::Clearinghouse(unpolled.address.clone()));
        }

        let top6 = self.top_order_wallets();
        if let Some(orders_target) = self
            .wallets
            .values()
            .filter(|w| {
                top6.contains(&w.address)
                    && (w.last_orders_ms == 0 || now - w.last_orders_ms >= OPEN_ORDERS_REFRESH_MS)
            })
            .min_by(|a, b| {
                a.last_orders_ms
                    .cmp(&b.last_orders_ms)
                    .then_with(|| b.account_value.total_cmp(&a.account_value))
                    .then_with(|| a.address.cmp(&b.address))
            })
        {
            return Some(PollJob::OpenOrders(orders_target.address.clone()));
        }

        self.wallets
            .values()
            .min_by(|a, b| {
                a.last_polled_ms
                    .cmp(&b.last_polled_ms)
                    .then_with(|| b.account_value.total_cmp(&a.account_value))
                    .then_with(|| a.address.cmp(&b.address))
            })
            .map(|w| PollJob::Clearinghouse(w.address.clone()))
    }

    /// Parse a raw `clearinghouseState` JSON response and diff against tracked state.
    /// Returns `None` (skipping diffing while advancing `last_polled_ms`) when the response
    /// is null, an error object, or lacks an `assetPositions` array, so transient bad payloads
    /// never emit bogus "Closed Long/Short" events.
    fn apply_clearinghouse_payload(
        &mut self,
        addr: &str,
        v: &Value,
        now: i64,
    ) -> Option<(f64, f64, usize, Vec<WhaleEventRow>)> {
        let Some(snap) = parse_clearinghouse_state(v) else {
            if let Some(w) = self.wallets.get_mut(addr) {
                w.last_polled_ms = now;
            }
            return None;
        };
        let account_value = snap.account_value;
        let total_ntl_pos = snap.total_ntl_pos;
        let positions_count = snap.positions.len();
        let events = self.apply_clearinghouse_state(addr, snap, now);
        Some((account_value, total_ntl_pos, positions_count, events))
    }

    fn apply_clearinghouse_state(
        &mut self,
        addr: &str,
        snap: ClearinghouseSnapshot,
        now: i64,
    ) -> Vec<WhaleEventRow> {
        let Some(w) = self.wallets.get_mut(addr) else {
            return Vec::new();
        };
        w.last_polled_ms = now;
        if snap.account_value > 0.0 || !w.has_baseline {
            w.account_value = snap.account_value;
        }
        self.updated_at = self.updated_at.max(now);

        if !w.has_baseline {
            w.positions = snap.positions;
            w.has_baseline = true;
            return Vec::new();
        }

        let prefix = w.event_prefix().to_string();
        let old_positions = std::mem::replace(&mut w.positions, snap.positions);
        let mut coins: BTreeSet<String> = old_positions.keys().cloned().collect();
        coins.extend(w.positions.keys().cloned());

        let mut events = Vec::new();
        for coin in coins {
            match (old_positions.get(&coin), w.positions.get(&coin)) {
                (None, Some(new)) => {
                    if new.notional_usd >= EVENT_DELTA_MIN_USD {
                        let side = if new.szi > 0.0 { "buy" } else { "sell" };
                        let action = if new.szi > 0.0 { "Long" } else { "Short" };
                        events.push(build_position_event(
                            addr,
                            &prefix,
                            &coin,
                            side,
                            action,
                            new.mark_px,
                            new.entry_px,
                            new.liquidation_px,
                            new.szi.abs(),
                            new.notional_usd,
                            now,
                        ));
                    }
                }
                (Some(old), None) => {
                    if old.notional_usd >= EVENT_DELTA_MIN_USD {
                        let side = if old.szi > 0.0 { "sell" } else { "buy" };
                        let action = if old.szi > 0.0 { "Closed Long" } else { "Closed Short" };
                        events.push(build_position_event(
                            addr,
                            &prefix,
                            &coin,
                            side,
                            action,
                            old.mark_px,
                            old.mark_px,
                            None,
                            old.szi.abs(),
                            old.notional_usd,
                            now,
                        ));
                    }
                }
                (Some(old), Some(new)) => {
                    let delta_szi = new.szi - old.szi;
                    let delta_usd = delta_szi.abs() * new.mark_px;
                    if delta_usd >= EVENT_DELTA_MIN_USD {
                        let side = if delta_szi > 0.0 { "buy" } else { "sell" };
                        let same_dir = (old.szi > 0.0) == (new.szi > 0.0);
                        let action = if !same_dir {
                            if new.szi > 0.0 { "Flipped Long" } else { "Flipped Short" }
                        } else if new.szi.abs() > old.szi.abs() {
                            if new.szi > 0.0 { "Long" } else { "Short" }
                        } else if old.szi > 0.0 {
                            "Reduced Long"
                        } else {
                            "Reduced Short"
                        };
                        events.push(build_position_event(
                            addr,
                            &prefix,
                            &coin,
                            side,
                            action,
                            new.mark_px,
                            new.entry_px,
                            new.liquidation_px,
                            delta_szi.abs(),
                            delta_usd,
                            now,
                        ));
                    }
                }
                (None, None) => {}
            }
        }
        events
    }

    fn apply_open_orders(&mut self, addr: &str, orders: Vec<WhaleOrder>, now: i64) {
        if let Some(w) = self.wallets.get_mut(addr) {
            w.last_orders_ms = now;
            w.orders = orders;
            self.updated_at = self.updated_at.max(now);
        }
    }

    fn apply_hlp(&mut self, summary: HlpSummary) {
        self.updated_at = self.updated_at.max(summary.updated_at);
        if let Some(hlp_wallet) = self.wallets.get_mut(HLP_VAULT_ADDRESS) {
            if let Some(av) = summary.account_value.filter(|v| *v > 0.0) {
                if hlp_wallet.account_value <= 0.0 {
                    hlp_wallet.account_value = av;
                }
            }
        }
        self.hlp = Some(summary);
    }

    fn snapshot(&self, coin_filter: Option<&str>) -> Value {
        let filter = coin_filter
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(canonical_coin);

        let top6 = self.top_order_wallets();

        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct PosRow<'a> {
            wallet: &'a str,
            label: String,
            coin: &'a str,
            side: &'static str,
            size_coins: f64,
            notional_usd: f64,
            entry_px: f64,
            liquidation_px: Option<f64>,
            leverage: Option<f64>,
            unrealized_pnl: f64,
            account_value: f64,
        }

        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct OrderRow<'a> {
            wallet: &'a str,
            label: String,
            coin: &'a str,
            side: &'static str,
            price: f64,
            usd: f64,
            #[serde(skip_serializing_if = "std::ops::Not::not")]
            reduce_only: bool,
            #[serde(skip_serializing_if = "std::ops::Not::not")]
            is_trigger: bool,
            #[serde(skip_serializing_if = "Option::is_none")]
            order_type: Option<&'a str>,
        }

        let mut positions: Vec<PosRow<'_>> = Vec::new();
        let mut orders: Vec<OrderRow<'_>> = Vec::new();

        for w in self.wallets.values() {
            let label = w.display_label();
            for p in w.positions.values() {
                if p.notional_usd < MIN_POSITION_USD {
                    continue;
                }
                if filter.as_deref().is_some_and(|c| p.coin != c) {
                    continue;
                }
                positions.push(PosRow {
                    wallet: &w.address,
                    label: label.clone(),
                    coin: &p.coin,
                    side: if p.szi > 0.0 { "long" } else { "short" },
                    size_coins: p.szi.abs(),
                    notional_usd: p.notional_usd,
                    entry_px: p.entry_px,
                    liquidation_px: p.liquidation_px,
                    leverage: p.leverage,
                    unrealized_pnl: p.unrealized_pnl,
                    account_value: w.account_value,
                });
            }
            if top6.contains(&w.address) {
                for o in &w.orders {
                    if filter.as_deref().is_some_and(|c| o.coin != c) {
                        continue;
                    }
                    orders.push(OrderRow {
                        wallet: &w.address,
                        label: label.clone(),
                        coin: &o.coin,
                        side: o.side,
                        price: o.price,
                        usd: o.usd,
                        reduce_only: o.reduce_only,
                        is_trigger: o.is_trigger,
                        order_type: o.order_type.as_deref(),
                    });
                }
            }
        }

        positions.sort_by(|a, b| {
            b.notional_usd
                .total_cmp(&a.notional_usd)
                .then_with(|| a.wallet.cmp(b.wallet))
                .then_with(|| a.coin.cmp(b.coin))
        });
        positions.truncate(SNAPSHOT_MAX_POSITIONS);

        orders.sort_by(|a, b| {
            b.usd
                .total_cmp(&a.usd)
                .then_with(|| a.wallet.cmp(b.wallet))
                .then_with(|| a.coin.cmp(b.coin))
        });
        orders.truncate(SNAPSHOT_MAX_ORDERS);

        json!({
            "trackedWallets": self.wallets.len(),
            "updatedAt": self.updated_at,
            "hlp": self.hlp,
            "positions": positions,
            "orders": orders,
        })
    }
}

#[allow(clippy::too_many_arguments)]
fn build_position_event(
    addr: &str,
    prefix: &str,
    coin: &str,
    side: &str,
    action: &str,
    price: f64,
    entry_px: f64,
    liq_px: Option<f64>,
    qty: f64,
    usd: f64,
    at: i64,
) -> WhaleEventRow {
    let liq = liq_px
        .filter(|v| v.is_finite() && *v > 0.0)
        .map(|v| format!(" (liq {})", format_price(v, None)))
        .unwrap_or_default();
    let label = format!(
        "{prefix} {action} ${} @ {}{liq} · {}",
        format_turnover(usd),
        format_price(entry_px, None),
        short_wallet(addr)
    );
    let id = format!(
        "hlp:{}:{}:{}:{}:{}",
        coin,
        addr.get(2..10).unwrap_or(addr),
        if side == "buy" { 'b' } else { 's' },
        at / 1_000,
        usd.round() as i64
    );
    WhaleEventRow {
        id,
        at,
        coin: coin.to_string(),
        market: format!("hyperliquid-perp:{coin}USD"),
        venue: "hyperliquid-perp".to_string(),
        market_kind: "perp".to_string(),
        kind: "print".to_string(),
        side: side.to_string(),
        price,
        end_price: None,
        qty,
        usd,
        prints: None,
        label: Some(label),
        wallet: Some(addr.to_string()),
    }
}

// ---------------------------------------------------------------- Public Service

pub struct HyperliquidWhales {
    http: reqwest::Client,
    emit: Emitter,
    state: Mutex<TrackerState>,
}

impl HyperliquidWhales {
    pub fn start(doh: Arc<Doh>, emit: Emitter) -> Arc<Self> {
        let http = reqwest::Client::builder()
            .dns_resolver(doh.resolver())
            .timeout(INFO_TIMEOUT)
            .user_agent("tradoor-terminal/1.0")
            .build()
            .unwrap_or_default();
        let it = Arc::new(Self {
            http,
            emit,
            state: Mutex::new(TrackerState::new(now_ms())),
        });
        tokio::spawn(poll_loop(it.clone()));
        tracing::info!("hyperliquid whale wallet poller started");
        it
    }

    /// Observe live `TradeHub` prints and dynamically track wallets trading >= $100K on Hyperliquid.
    pub fn note_trade(&self, trade: &NormalizedTrade) {
        if trade.venue != Venue::HyperliquidPerp {
            return;
        }
        if !(trade.usd.is_finite() && trade.usd >= DYNAMIC_TRADE_MIN_USD) {
            return;
        }
        let at = if trade.at > 0 { trade.at } else { now_ms() };
        let Ok(mut state) = self.state.lock() else { return };
        if let Some(taker) = trade.taker_wallet.as_deref() {
            state.observe_wallet(taker, at);
        }
        if let Some(maker) = trade.maker_wallet.as_deref() {
            if trade.taker_wallet.as_deref() != Some(maker) {
                state.observe_wallet(maker, at);
            }
        }
    }

    /// JSON snapshot for `GET /api/whales/positions?coin=BTC`.
    pub fn snapshot(&self, coin: Option<&str>) -> Value {
        match self.state.lock() {
            Ok(state) => state.snapshot(coin),
            Err(_) => json!({
                "trackedWallets": 0,
                "updatedAt": 0,
                "hlp": Value::Null,
                "positions": [],
                "orders": [],
            }),
        }
    }

    async fn fetch_leaderboard(&self) -> Result<Vec<LeaderboardEntry>, FetchErr> {
        let res = self
            .http
            .get(LEADERBOARD_URL)
            .timeout(LEADERBOARD_TIMEOUT)
            .send()
            .await
            .map_err(|e| FetchErr::Other(e.to_string()))?;
        let status = res.status();
        if status == StatusCode::TOO_MANY_REQUESTS || status == StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS {
            return Err(FetchErr::Backoff(status));
        }
        if !status.is_success() {
            return Err(FetchErr::Other(format!("leaderboard HTTP {status}")));
        }
        let bytes = res.bytes().await.map_err(|e| FetchErr::Other(e.to_string()))?;
        parse_leaderboard(&bytes, LEADERBOARD_SEED_COUNT).map_err(|e| FetchErr::Other(e.to_string()))
    }

    async fn post_info(&self, body: &Value) -> Result<Value, FetchErr> {
        let res = self
            .http
            .post(INFO_URL)
            .header("content-type", "application/json")
            .body(body.to_string())
            .send()
            .await
            .map_err(|e| FetchErr::Other(e.to_string()))?;
        let status = res.status();
        if status == StatusCode::TOO_MANY_REQUESTS || status == StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS {
            return Err(FetchErr::Backoff(status));
        }
        if !status.is_success() {
            return Err(FetchErr::Other(format!("info HTTP {status}")));
        }
        let bytes = res.bytes().await.map_err(|e| FetchErr::Other(e.to_string()))?;
        serde_json::from_slice::<Value>(&bytes).map_err(|e| FetchErr::Other(e.to_string()))
    }
}

enum FetchErr {
    Backoff(StatusCode),
    Other(String),
}

async fn poll_loop(it: Arc<HyperliquidWhales>) {
    // Seed leaderboard and HLP summary on startup (best-effort, never blocks server startup).
    let mut last_leaderboard = Instant::now() - LEADERBOARD_REFRESH;
    let mut last_hlp = Instant::now() - HLP_REFRESH;

    loop {
        if last_leaderboard.elapsed() >= LEADERBOARD_REFRESH {
            last_leaderboard = Instant::now();
            match it.fetch_leaderboard().await {
                Ok(entries) => {
                    let count = entries.len();
                    if let Ok(mut state) = it.state.lock() {
                        state.apply_leaderboard(entries, now_ms());
                    }
                    tracing::debug!(seeded = count, "hyperliquid leaderboard seeded");
                }
                Err(FetchErr::Backoff(code)) => {
                    tracing::warn!(status = %code, "hyperliquid leaderboard rate-limited/geoblocked; backing off");
                    sleep(BACKOFF_INTERVAL).await;
                    continue;
                }
                Err(FetchErr::Other(err)) => {
                    tracing::warn!(error = %err, "hyperliquid leaderboard seed failed");
                }
            }
        }

        if last_hlp.elapsed() >= HLP_REFRESH {
            last_hlp = Instant::now();
            let req = json!({ "type": "vaultDetails", "vaultAddress": HLP_VAULT_ADDRESS });
            match it.post_info(&req).await {
                Ok(v) => {
                    if let Some(summary) = parse_vault_details(&v, now_ms()) {
                        if let Ok(mut state) = it.state.lock() {
                            state.apply_hlp(summary);
                        }
                    }
                }
                Err(FetchErr::Backoff(code)) => {
                    tracing::warn!(status = %code, "hyperliquid vaultDetails rate-limited/geoblocked; backing off");
                    sleep(BACKOFF_INTERVAL).await;
                    continue;
                }
                Err(FetchErr::Other(err)) => {
                    tracing::debug!(error = %err, "hyperliquid vaultDetails failed");
                }
            }
            sleep(POLL_INTERVAL).await;
            continue;
        }

        let job = it.state.lock().ok().and_then(|s| s.next_poll_job(now_ms()));
        match job {
            Some(PollJob::Clearinghouse(addr)) => {
                let req = json!({ "type": "clearinghouseState", "user": addr });
                match it.post_info(&req).await {
                    Ok(v) => {
                        let applied = it
                            .state
                            .lock()
                            .ok()
                            .and_then(|mut s| s.apply_clearinghouse_payload(&addr, &v, now_ms()));
                        match applied {
                            Some((account_value, total_ntl_pos, positions, emitted)) => {
                                tracing::debug!(
                                    wallet = %short_wallet(&addr),
                                    account_value,
                                    total_ntl_pos,
                                    positions,
                                    "polled hyperliquid clearinghouseState"
                                );
                                for ev in emitted {
                                    (it.emit)(ev);
                                }
                            }
                            None => {
                                tracing::debug!(
                                    wallet = %short_wallet(&addr),
                                    "ignoring null/malformed hyperliquid clearinghouseState payload"
                                );
                            }
                        }
                    }
                    Err(FetchErr::Backoff(code)) => {
                        tracing::warn!(status = %code, wallet = %short_wallet(&addr), "hyperliquid info rate-limited/geoblocked; backing off");
                        sleep(BACKOFF_INTERVAL).await;
                        continue;
                    }
                    Err(FetchErr::Other(err)) => {
                        tracing::debug!(error = %err, wallet = %short_wallet(&addr), "hyperliquid clearinghouseState failed");
                        // Advance last_polled_ms so one broken/empty address does not starve others.
                        if let Ok(mut s) = it.state.lock() {
                            if let Some(w) = s.wallets.get_mut(&addr) {
                                w.last_polled_ms = now_ms();
                            }
                        }
                    }
                }
            }
            Some(PollJob::OpenOrders(addr)) => {
                let req = json!({ "type": "frontendOpenOrders", "user": addr });
                match it.post_info(&req).await {
                    Ok(v) => {
                        let orders = parse_frontend_open_orders(&v, MIN_ORDER_USD);
                        if let Ok(mut s) = it.state.lock() {
                            s.apply_open_orders(&addr, orders, now_ms());
                        }
                    }
                    Err(FetchErr::Backoff(code)) => {
                        tracing::warn!(status = %code, wallet = %short_wallet(&addr), "hyperliquid frontendOpenOrders rate-limited/geoblocked; backing off");
                        sleep(BACKOFF_INTERVAL).await;
                        continue;
                    }
                    Err(FetchErr::Other(err)) => {
                        tracing::debug!(error = %err, wallet = %short_wallet(&addr), "hyperliquid frontendOpenOrders failed");
                        if let Ok(mut s) = it.state.lock() {
                            if let Some(w) = s.wallets.get_mut(&addr) {
                                w.last_orders_ms = now_ms();
                            }
                        }
                    }
                }
            }
            None => {}
        }

        sleep(POLL_INTERVAL).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wallet_addr(n: u32) -> String {
        format!("0x{n:040x}")
    }

    #[test]
    fn parses_clearinghouse_state_and_filters_below_50k() {
        let raw: Value = serde_json::from_str(
            r#"{
                "marginSummary": {
                    "accountValue": "29475821.50",
                    "totalNtlPos": "69273326.10",
                    "totalRawUsd": "12000000.00",
                    "totalMarginUsed": "1416852.85"
                },
                "assetPositions": [
                    {
                        "type": "oneWay",
                        "position": {
                            "coin": "BTC",
                            "szi": "-523.53389",
                            "leverage": { "type": "cross", "value": 20 },
                            "entryPx": "54346.7",
                            "positionValue": "28337057.10",
                            "unrealizedPnl": "115305.31",
                            "liquidationPx": "106516.41"
                        }
                    },
                    {
                        "type": "oneWay",
                        "position": {
                            "coin": "kPEPE",
                            "szi": "10000000",
                            "leverage": { "type": "isolated", "value": 5 },
                            "entryPx": "0.01",
                            "positionValue": "100000.0",
                            "unrealizedPnl": "-2500.0",
                            "liquidationPx": null
                        }
                    },
                    {
                        "type": "oneWay",
                        "position": {
                            "coin": "DOGE",
                            "szi": "10000",
                            "leverage": { "type": "cross", "value": 3 },
                            "entryPx": "0.20",
                            "positionValue": "2000.0",
                            "unrealizedPnl": "10.0",
                            "liquidationPx": "0.10"
                        }
                    }
                ]
            }"#,
        )
        .unwrap();

        let snap = parse_clearinghouse_state(&raw).expect("valid clearinghouse payload");
        assert!((snap.account_value - 29_475_821.50).abs() < 1e-6);
        assert!((snap.total_ntl_pos - 69_273_326.10).abs() < 1e-6);
        // Internal diff map keeps ALL open positions (including DOGE $2K) so trims below $50K don't false-close.
        assert_eq!(snap.positions.len(), 3, "internal diff map keeps sub-$50K open positions");
        assert!(snap.positions.contains_key("DOGE"));

        let btc = snap.positions.get("BTC").unwrap();
        assert!((btc.szi + 523.53389).abs() < 1e-6);
        assert!((btc.entry_px - 54_346.7).abs() < 1e-6);
        assert_eq!(btc.liquidation_px, Some(106_516.41));
        assert_eq!(btc.leverage, Some(20.0));
        assert!((btc.unrealized_pnl - 115_305.31).abs() < 1e-6);

        // kPEPE maps to canonical 1000PEPE and null liquidationPx stays None.
        let pepe = snap.positions.get("1000PEPE").unwrap();
        assert_eq!(pepe.liquidation_px, None);
        assert_eq!(pepe.leverage, Some(5.0));

        // Public snapshot() filters out positions below $50K (DOGE $2K excluded).
        let addr = wallet_addr(99);
        let mut state = TrackerState::new(1_000);
        state.observe_wallet(&addr, 1_000);
        state.apply_clearinghouse_state(&addr, snap, 2_000);
        let public = state.snapshot(None);
        let pub_positions = public["positions"].as_array().unwrap();
        assert_eq!(pub_positions.len(), 2, "DOGE ($2K) must be filtered out of public snapshot");
        assert!(pub_positions.iter().all(|p| p["coin"] != "DOGE"));
    }

    #[test]
    fn ignores_null_and_error_clearinghouse_payloads_without_false_closes() {
        let addr = "0x1234567890abcdef1234567890abcdef1234abcd";
        let mut state = TrackerState::new(1_000);
        state.observe_wallet(addr, 1_000);

        let initial = json!({
            "marginSummary": { "accountValue": "5000000", "totalNtlPos": "1000000" },
            "assetPositions": [{
                "type": "oneWay",
                "position": {
                    "coin": "BTC",
                    "szi": "10.0",
                    "entryPx": "100000.0",
                    "positionValue": "1000000.0",
                    "unrealizedPnl": "0.0"
                }
            }]
        });
        let (_, _, count, evs0) = state.apply_clearinghouse_payload(addr, &initial, 2_000).expect("valid baseline");
        assert_eq!(count, 1);
        assert!(evs0.is_empty());

        // Null, error object, empty object, null assetPositions, non-array assetPositions MUST all return None
        // and leave tracked positions intact (zero bogus "Closed Long" events!).
        let bad_payloads = [
            Value::Null,
            json!({ "error": "rate limit exceeded" }),
            json!({}),
            json!({ "marginSummary": { "accountValue": "0" }, "assetPositions": null }),
            json!({ "assetPositions": "unexpected" }),
            json!([]),
        ];
        for (i, bad) in bad_payloads.iter().enumerate() {
            assert!(parse_clearinghouse_state(bad).is_none(), "bad payload #{i} must return None");
            assert!(
                state.apply_clearinghouse_payload(addr, bad, 3_000 + i as i64 * 1_000).is_none(),
                "bad payload #{i} must skip diffing"
            );
            assert_eq!(
                state.wallets.get(addr).unwrap().positions.len(),
                1,
                "existing position must survive bad payload #{i}"
            );
        }

        // A valid response with an explicit empty `assetPositions: []` array DOES emit "Closed Long".
        let legitimate_close = json!({
            "marginSummary": { "accountValue": "5000000", "totalNtlPos": "0" },
            "assetPositions": []
        });
        let (_, _, count_close, evs_close) = state
            .apply_clearinghouse_payload(addr, &legitimate_close, 20_000)
            .expect("valid empty assetPositions");
        assert_eq!(count_close, 0);
        assert_eq!(evs_close.len(), 1);
        assert_eq!(evs_close[0].side, "sell");
        assert!(evs_close[0].label.as_deref().unwrap().contains("Closed Long"));
    }

    #[test]
    fn rejects_malformed_position_entry_without_false_close() {
        let addr = "0x1234567890abcdef1234567890abcdef1234ef00";
        let mut state = TrackerState::new(1_000);
        state.observe_wallet(addr, 1_000);

        let baseline = json!({
            "marginSummary": { "accountValue": "5000000", "totalNtlPos": "1000000" },
            "assetPositions": [{
                "type": "oneWay",
                "position": {
                    "coin": "BTC",
                    "szi": "10.0",
                    "entryPx": "100000.0",
                    "positionValue": "1000000.0",
                    "unrealizedPnl": "0.0"
                }
            }]
        });
        state.apply_clearinghouse_payload(addr, &baseline, 2_000).expect("valid baseline");

        let malformed_payloads = [
            // Missing `position` object
            json!({
                "marginSummary": { "accountValue": "5000000", "totalNtlPos": "1000000" },
                "assetPositions": [{ "type": "oneWay" }]
            }),
            // Missing `coin`
            json!({
                "marginSummary": { "accountValue": "5000000", "totalNtlPos": "1000000" },
                "assetPositions": [{ "type": "oneWay", "position": { "szi": "10.0", "entryPx": "100000.0" } }]
            }),
            // Empty `coin`
            json!({
                "marginSummary": { "accountValue": "5000000", "totalNtlPos": "1000000" },
                "assetPositions": [{ "type": "oneWay", "position": { "coin": "  ", "szi": "10.0", "entryPx": "100000.0" } }]
            }),
            // Unparseable `szi`
            json!({
                "marginSummary": { "accountValue": "5000000", "totalNtlPos": "1000000" },
                "assetPositions": [{ "type": "oneWay", "position": { "coin": "BTC", "szi": "bad", "entryPx": "100000.0" } }]
            }),
            // Missing `szi`
            json!({
                "marginSummary": { "accountValue": "5000000", "totalNtlPos": "1000000" },
                "assetPositions": [{ "type": "oneWay", "position": { "coin": "BTC", "entryPx": "100000.0" } }]
            }),
            // Non-zero `szi` with neither valid `positionValue` nor valid `entryPx`
            json!({
                "marginSummary": { "accountValue": "5000000", "totalNtlPos": "1000000" },
                "assetPositions": [{ "type": "oneWay", "position": { "coin": "BTC", "szi": "10.0" } }]
            }),
        ];

        for (i, payload) in malformed_payloads.iter().enumerate() {
            assert!(
                parse_clearinghouse_state(payload).is_none(),
                "malformed position payload #{i} must return None"
            );
            assert!(
                state.apply_clearinghouse_payload(addr, payload, 5_000 + i as i64 * 1_000).is_none(),
                "malformed payload #{i} must not diff or emit false close"
            );
            assert_eq!(
                state.wallets.get(addr).unwrap().positions.len(),
                1,
                "existing BTC position must remain intact after malformed payload #{i}"
            );
        }

        // Legitimate zero-size entry (`szi: "0"`) is still accepted and treated as no open position.
        let zero_szi = json!({
            "marginSummary": { "accountValue": "5000000", "totalNtlPos": "0" },
            "assetPositions": [{ "type": "oneWay", "position": { "coin": "BTC", "szi": "0" } }]
        });
        let snap = parse_clearinghouse_state(&zero_szi).expect("zero szi is valid");
        assert!(snap.positions.is_empty());
    }

    #[test]
    fn trim_from_300k_to_40k_emits_reduced_instead_of_false_closed() {
        let addr = "0xabcdef0123456789abcdef0123456789abcdef99";
        let mut state = TrackerState::new(1_000);
        state.observe_wallet(addr, 1_000);

        // Baseline: $300K BTC Long (3.0 BTC @ $100K) and $300K ETH Short (-100 ETH @ $3K).
        let baseline = json!({
            "marginSummary": { "accountValue": "2000000", "totalNtlPos": "600000" },
            "assetPositions": [
                {
                    "type": "oneWay",
                    "position": {
                        "coin": "BTC",
                        "szi": "3.0",
                        "entryPx": "100000.0",
                        "positionValue": "300000.0",
                        "unrealizedPnl": "0.0"
                    }
                },
                {
                    "type": "oneWay",
                    "position": {
                        "coin": "ETH",
                        "szi": "-100.0",
                        "entryPx": "3000.0",
                        "positionValue": "300000.0",
                        "unrealizedPnl": "0.0"
                    }
                }
            ]
        });
        let (_, _, _, evs0) = state.apply_clearinghouse_payload(addr, &baseline, 2_000).unwrap();
        assert!(evs0.is_empty());

        // Trim both from $300K down to $40K (< $50K snapshot threshold):
        // MUST emit "Reduced Long" (-$260K) and "Reduced Short" (-$260K), NEVER "Closed"!
        let trimmed = json!({
            "marginSummary": { "accountValue": "2000000", "totalNtlPos": "80000" },
            "assetPositions": [
                {
                    "type": "oneWay",
                    "position": {
                        "coin": "BTC",
                        "szi": "0.4",
                        "entryPx": "100000.0",
                        "positionValue": "40000.0",
                        "unrealizedPnl": "0.0"
                    }
                },
                {
                    "type": "oneWay",
                    "position": {
                        "coin": "ETH",
                        "szi": "-13.333333333333334",
                        "entryPx": "3000.0",
                        "positionValue": "40000.0",
                        "unrealizedPnl": "0.0"
                    }
                }
            ]
        });
        let (_, _, count1, evs1) = state.apply_clearinghouse_payload(addr, &trimmed, 5_000).unwrap();
        assert_eq!(count1, 2);
        assert_eq!(evs1.len(), 2);

        let btc_ev = &evs1[0];
        assert_eq!(btc_ev.coin, "BTC");
        assert_eq!(btc_ev.side, "sell");
        assert!((btc_ev.usd - 260_000.0).abs() < 1.0, "expected $260K delta, got {}", btc_ev.usd);
        let btc_lbl = btc_ev.label.as_deref().unwrap();
        assert!(btc_lbl.contains("Reduced Long"), "expected Reduced Long, got: {btc_lbl}");
        assert!(!btc_lbl.contains("Closed"), "must not emit Closed on trim: {btc_lbl}");

        let eth_ev = &evs1[1];
        assert_eq!(eth_ev.coin, "ETH");
        assert_eq!(eth_ev.side, "buy");
        assert!((eth_ev.usd - 260_000.0).abs() < 1.0, "expected $260K delta, got {}", eth_ev.usd);
        let eth_lbl = eth_ev.label.as_deref().unwrap();
        assert!(eth_lbl.contains("Reduced Short"), "expected Reduced Short, got: {eth_lbl}");
        assert!(!eth_lbl.contains("Closed"), "must not emit Closed on trim: {eth_lbl}");

        // Public snapshot hides both sub-$50K positions while internal diff map retains them.
        assert!(state.snapshot(None)["positions"].as_array().unwrap().is_empty());
        assert_eq!(state.wallets.get(addr).unwrap().positions.len(), 2);

        // Subsequent close of the remaining $40K positions emits nothing ($40K < $250K event threshold).
        let closed = json!({
            "marginSummary": { "accountValue": "2000000", "totalNtlPos": "0" },
            "assetPositions": []
        });
        let (_, _, _, evs2) = state.apply_clearinghouse_payload(addr, &closed, 8_000).unwrap();
        assert!(evs2.is_empty());
    }

    #[test]
    fn parses_frontend_open_orders_and_filters_small_and_spot() {
        let raw: Value = serde_json::from_str(
            r#"[
                {"coin":"ETH","side":"B","limitPx":"1600.0","sz":"300.0"},
                {"coin":"BTC","side":"A","limitPx":"85000.0","sz":"10.0","reduceOnly":true,"isTrigger":true,"triggerPx":"86500.0","orderType":"Take Profit Market"},
                {"coin":"SOL","side":"B","limitPx":"150.0","sz":"500.0"},
                {"coin":"@107","side":"B","limitPx":"500.0","sz":"1000.0"},
                {"coin":"PURR/USDC","side":"A","limitPx":"1.0","sz":"500000.0"}
            ]"#,
        )
        .unwrap();

        let orders = parse_frontend_open_orders(&raw, MIN_ORDER_USD);
        assert_eq!(orders.len(), 2);
        // Sorted by USD desc: BTC $865K trigger TP first, then ETH $480K limit.
        assert_eq!(orders[0].coin, "BTC");
        assert_eq!(orders[0].side, "sell");
        assert!((orders[0].price - 86_500.0).abs() < 1e-6);
        assert!((orders[0].usd - 865_000.0).abs() < 1e-6);
        assert!(orders[0].reduce_only && orders[0].is_trigger);
        assert_eq!(orders[0].order_type.as_deref(), Some("Take Profit Market"));
        assert_eq!(orders[1].coin, "ETH");
        assert_eq!(orders[1].side, "buy");
        assert!((orders[1].usd - 480_000.0).abs() < 1e-6);
        assert!(!orders[1].reduce_only && !orders[1].is_trigger);
    }

    #[test]
    fn parses_leaderboard_prefers_active_accounts_and_excludes_hlp() {
        let a_dormant = wallet_addr(1);
        let a_active_big = wallet_addr(2);
        let a_active_mid = wallet_addr(3);
        let payload = format!(
            r#"{{
                "leaderboardRows": [
                    {{"ethAddress":"{HLP_VAULT_ADDRESS}","accountValue":"999999999","displayName":"HLP","windowPerformances":[["day",{{"vlm":"1000000"}}]]}},
                    {{"ethAddress":"{a_dormant}","accountValue":"13000000000","displayName":null,"windowPerformances":[["day",{{"vlm":"0"}}]]}},
                    {{"ethAddress":"{a_active_mid}","accountValue":"40000000","displayName":"Whale Mid","windowPerformances":[["day",{{"vlm":"5000000"}}]]}},
                    {{"ethAddress":"{a_active_big}","accountValue":"85000000","displayName":null,"windowPerformances":[["day",{{"vlm":"1500000000"}}]]}}
                ]
            }}"#
        );

        let top2 = parse_leaderboard(payload.as_bytes(), 2).unwrap();
        assert_eq!(top2.len(), 2);
        assert_eq!(top2[0].address, a_active_big);
        assert_eq!(top2[1].address, a_active_mid);
        assert_eq!(top2[1].display_name.as_deref(), Some("Whale Mid"));

        // When asking for 3 slots and only 2 are active, passive fills the remaining slot.
        let top3 = parse_leaderboard(payload.as_bytes(), 3).unwrap();
        assert_eq!(top3.len(), 3);
        assert_eq!(top3[2].address, a_dormant);
    }

    #[test]
    fn parses_vault_details_hlp_summary() {
        let raw: Value = serde_json::from_str(
            r#"{
                "name": "Hyperliquidity Provider (HLP)",
                "vaultAddress": "0xdfc24b077bc1425ad1dea75bcb6f8158e10df303",
                "leader": "0x677d831aef5328190852e24f13c46cac05f984e7",
                "apr": 0.1168,
                "maxDistributable": 18102350.5,
                "isClosed": false,
                "relationship": {
                    "type": "parent",
                    "data": { "childAddresses": ["0x010461c14e146ac35fe42271bdc1134ee31c703a", "0x2e3d94f0562703b25c83308a05046ddaf9a8dd14"] }
                },
                "portfolio": [
                    ["day", { "accountValueHistory": [[1796225263985, "156446941.13"], [1796235627954, "156630635.89"]] }]
                ]
            }"#,
        )
        .unwrap();

        let hlp = parse_vault_details(&raw, 1_800_000_000_000).unwrap();
        assert_eq!(hlp.vault_address, HLP_VAULT_ADDRESS);
        assert_eq!(hlp.name, "Hyperliquidity Provider (HLP)");
        assert_eq!(hlp.account_value, Some(156_630_635.89));
        assert_eq!(hlp.apr, Some(0.1168));
        assert_eq!(hlp.child_count, 2);
        assert!(!hlp.is_closed);
    }

    #[test]
    fn detects_position_deltas_and_ignores_price_drift_and_small_changes() {
        let addr = "0x1234567890abcdef1234567890abcdef1234abcd";
        let mut state = TrackerState::new(1_000);
        state.observe_wallet(addr, 1_000);

        let pos = |coin: &str, szi: f64, entry: f64, mark: f64, liq: Option<f64>| WhalePosition {
            coin: coin.to_string(),
            szi,
            notional_usd: szi.abs() * mark,
            entry_px: entry,
            mark_px: mark,
            liquidation_px: liq,
            leverage: Some(20.0),
            unrealized_pnl: (mark - entry) * szi,
        };

        // Poll 1: baseline establishes existing ETH position without spamming historical alerts.
        let mut base_pos = HashMap::new();
        base_pos.insert("ETH".to_string(), pos("ETH", 1000.0, 2_000.0, 2_000.0, Some(1_500.0)));
        let evs0 = state.apply_clearinghouse_state(
            addr,
            ClearinghouseSnapshot { account_value: 10_000_000.0, total_ntl_pos: 2_000_000.0, positions: base_pos },
            2_000,
        );
        assert!(evs0.is_empty(), "baseline poll must not emit historical alerts");

        // Poll 2: ETH price moves 10% with identical `szi` (pure price drift) -> NO ETH event,
        // while brand new $2.4M BTC Long @ 84,120 (liq 76,500) DOES emit!
        let mut p2 = HashMap::new();
        p2.insert("ETH".to_string(), pos("ETH", 1000.0, 2_000.0, 2_200.0, Some(1_500.0)));
        p2.insert("BTC".to_string(), pos("BTC", 28.53067, 84_120.0, 84_120.0, Some(76_500.0)));
        let evs1 = state.apply_clearinghouse_state(
            addr,
            ClearinghouseSnapshot { account_value: 10_200_000.0, total_ntl_pos: 4_600_000.0, positions: p2 },
            5_000,
        );
        assert_eq!(evs1.len(), 1);
        let ev = &evs1[0];
        assert_eq!(ev.venue, "hyperliquid-perp");
        assert_eq!(ev.market, "hyperliquid-perp:BTCUSD");
        assert_eq!(ev.market_kind, "perp");
        assert_eq!(ev.kind, "print");
        assert_eq!(ev.side, "buy");
        assert_eq!(ev.wallet.as_deref(), Some(addr));
        let lbl = ev.label.as_deref().unwrap();
        assert!(lbl.starts_with("HL Whale Long $2.4M @ 84,120.00 (liq 76,500.00) · 0x1234…abcd"), "got: {lbl}");

        // Poll 3: small add (+1 BTC = $84K < $250K) -> no event.
        let mut p3 = HashMap::new();
        p3.insert("ETH".to_string(), pos("ETH", 1000.0, 2_000.0, 2_200.0, Some(1_500.0)));
        p3.insert("BTC".to_string(), pos("BTC", 29.53067, 84_120.0, 84_120.0, Some(76_500.0)));
        let evs2 = state.apply_clearinghouse_state(
            addr,
            ClearinghouseSnapshot { account_value: 10_200_000.0, total_ntl_pos: 4_684_000.0, positions: p3 },
            8_000,
        );
        assert!(evs2.is_empty());

        // Poll 4: add +5 BTC ($420K >= $250K) and close entire ETH long ($2.2M) -> 2 events!
        let mut p4 = HashMap::new();
        p4.insert("BTC".to_string(), pos("BTC", 34.53067, 84_200.0, 84_000.0, Some(77_000.0)));
        let evs3 = state.apply_clearinghouse_state(
            addr,
            ClearinghouseSnapshot { account_value: 10_200_000.0, total_ntl_pos: 2_900_576.0, positions: p4 },
            11_000,
        );
        assert_eq!(evs3.len(), 2);
        // Sorted by coin: BTC then ETH.
        assert_eq!(evs3[0].coin, "BTC");
        assert_eq!(evs3[0].side, "buy");
        assert!((evs3[0].usd - 420_000.0).abs() < 1.0);
        assert_eq!(evs3[1].coin, "ETH");
        assert_eq!(evs3[1].side, "sell");
        assert!(evs3[1].label.as_deref().unwrap().contains("Closed Long"));

        // Verify snapshot filtering & ordering.
        let btc_snap = state.snapshot(Some("btc"));
        assert_eq!(btc_snap["trackedWallets"], 2);
        assert_eq!(btc_snap["positions"].as_array().unwrap().len(), 1);
        assert_eq!(btc_snap["positions"][0]["coin"], "BTC");
        assert_eq!(btc_snap["positions"][0]["side"], "long");
        assert_eq!(btc_snap["positions"][0]["wallet"], addr);
        assert!(state.snapshot(Some("SOL"))["positions"].as_array().unwrap().is_empty());
    }

    #[test]
    fn enforces_24_wallet_cap_evicting_oldest_non_seeded_only() {
        let mut state = TrackerState::new(1_000);
        // Seed 12 leaderboard accounts (+ 1 pinned HLP Vault = 13 seeded wallets).
        let seeded: Vec<LeaderboardEntry> = (1..=12)
            .map(|i| LeaderboardEntry {
                address: wallet_addr(i),
                account_value: (100 - i) as f64 * 1_000_000.0,
                display_name: None,
                day_volume: 1_000_000.0,
            })
            .collect();
        state.apply_leaderboard(seeded, 1_000);
        assert_eq!(state.wallets.len(), 13);

        // Dynamically observe 15 wallets -> total capped at 24 (13 seeded + 11 newest dynamic).
        for i in 100..115 {
            state.observe_wallet(&wallet_addr(i), 2_000 + i64::from(i));
        }
        assert_eq!(state.wallets.len(), MAX_TRACKED_WALLETS);

        // All 13 seeded wallets (HLP + 1..=12) MUST survive eviction.
        assert!(state.wallets.contains_key(HLP_VAULT_ADDRESS));
        for i in 1..=12 {
            assert!(state.wallets.contains_key(&wallet_addr(i)), "seeded wallet {i} must not be evicted");
        }
        // Oldest 4 dynamic wallets (100..=103) were evicted; 104..=114 remain.
        for i in 100..104 {
            assert!(!state.wallets.contains_key(&wallet_addr(i)), "oldest dynamic wallet {i} should be evicted");
        }
        for i in 104..115 {
            assert!(state.wallets.contains_key(&wallet_addr(i)), "newer dynamic wallet {i} should stay");
        }

        // Touching wallet 104 makes it newest, so adding wallet 200 evicts wallet 105 instead!
        state.observe_wallet(&wallet_addr(104), 99_999);
        state.observe_wallet(&wallet_addr(200), 100_000);
        assert_eq!(state.wallets.len(), MAX_TRACKED_WALLETS);
        assert!(state.wallets.contains_key(&wallet_addr(104)));
        assert!(!state.wallets.contains_key(&wallet_addr(105)));
        assert!(state.wallets.contains_key(&wallet_addr(200)));
    }

    #[test]
    fn note_trade_only_tracks_hyperliquid_trades_at_least_100k() {
        let svc = HyperliquidWhales {
            http: reqwest::Client::new(),
            emit: Arc::new(|_| {}),
            state: Mutex::new(TrackerState::new(1_000)),
        };
        let taker = wallet_addr(501);
        let maker = wallet_addr(502);

        // Non-HL trade >= $100K is ignored.
        svc.note_trade(&NormalizedTrade {
            market: "binance-perp:BTCUSDT".into(),
            venue: Venue::BinancePerp,
            native: "BTCUSDT".into(),
            price: 80_000.0,
            qty: 2.0,
            usd: 160_000.0,
            buy: true,
            at: 2_000,
            lighter_id: None,
            taker_wallet: Some(taker.clone()),
            maker_wallet: Some(maker.clone()),
            order_key: None,
        });
        assert_eq!(svc.state.lock().unwrap().wallets.len(), 1, "only HLP seeded");

        // HL trade below $100K is ignored.
        svc.note_trade(&NormalizedTrade {
            market: "hyperliquid-perp:BTCUSD".into(),
            venue: Venue::HyperliquidPerp,
            native: "BTC".into(),
            price: 80_000.0,
            qty: 1.0,
            usd: 80_000.0,
            buy: true,
            at: 3_000,
            lighter_id: None,
            taker_wallet: Some(taker.clone()),
            maker_wallet: Some(maker.clone()),
            order_key: None,
        });
        assert_eq!(svc.state.lock().unwrap().wallets.len(), 1);

        // HL trade >= $100K tracks both taker and maker wallets.
        svc.note_trade(&NormalizedTrade {
            market: "hyperliquid-perp:BTCUSD".into(),
            venue: Venue::HyperliquidPerp,
            native: "BTC".into(),
            price: 80_000.0,
            qty: 2.0,
            usd: 160_000.0,
            buy: true,
            at: 4_000,
            lighter_id: None,
            taker_wallet: Some(taker.clone()),
            maker_wallet: Some(maker.clone()),
            order_key: None,
        });
        let st = svc.state.lock().unwrap();
        assert_eq!(st.wallets.len(), 3);
        assert!(st.wallets.contains_key(&taker));
        assert!(st.wallets.contains_key(&maker));
    }

    #[test]
    fn poll_scheduler_prioritizes_unpolled_then_top6_orders_then_stalest() {
        let mut state = TrackerState::new(1_000);
        // Seed 8 wallets with distinct account values (wallets 1..=8 have $8M down to $1M).
        let entries: Vec<LeaderboardEntry> = (1..=8)
            .map(|i| LeaderboardEntry {
                address: wallet_addr(i),
                account_value: (9 - i) as f64 * 1_000_000.0,
                display_name: None,
                day_volume: 500_000.0,
            })
            .collect();
        state.apply_leaderboard(entries, 1_000);

        // First unpolled job must pick wallet 1 (highest accountValue = $8M).
        assert_eq!(state.next_poll_job(2_000), Some(PollJob::Clearinghouse(wallet_addr(1))));

        // Mark all 9 wallets (HLP + 1..=8) polled at distinct timestamps.
        let mut ts = 10_000;
        let addrs: Vec<String> = state.wallets.keys().cloned().collect();
        for addr in addrs {
            ts += 1_000;
            let av = state.wallets.get(&addr).unwrap().account_value;
            state.apply_clearinghouse_state(
                &addr,
                ClearinghouseSnapshot { account_value: av, total_ntl_pos: 0.0, positions: HashMap::new() },
                ts,
            );
        }

        // Now all wallets have been polled once -> next 6 jobs must be OpenOrders for top 6 wallets (1..=6).
        let mut order_polled = HashSet::new();
        for step in 0..OPEN_ORDERS_TOP_WALLETS {
            let job = state.next_poll_job(30_000 + step as i64 * 3_000).unwrap();
            match job {
                PollJob::OpenOrders(addr) => {
                    assert!(order_polled.insert(addr.clone()), "duplicate open orders poll");
                    state.apply_open_orders(&addr, Vec::new(), 30_000 + step as i64 * 3_000);
                }
                other => panic!("expected OpenOrders for top-6 wallet, got {other:?}"),
            }
        }
        for i in 1..=6 {
            assert!(order_polled.contains(&wallet_addr(i)), "top-6 wallet {i} must poll open orders");
        }
        assert!(!order_polled.contains(&wallet_addr(7)), "wallet 7 outside top-6");
        assert!(!order_polled.contains(&wallet_addr(8)), "wallet 8 outside top-6");

        // Once top-6 orders are fresh (< 90s), scheduler returns to stalest Clearinghouse poll.
        assert!(matches!(state.next_poll_job(50_000), Some(PollJob::Clearinghouse(_))));
    }

    #[test]
    fn handles_side_flip_reduction_and_minimal_leaderboard_fixtures() {
        let addr = "0xabcdef0123456789abcdef0123456789abcdef01";
        let mut state = TrackerState::new(1_000);
        state.observe_wallet(addr, 1_000);

        let pos = |szi: f64, mark: f64| WhalePosition {
            coin: "SOL".to_string(),
            szi,
            notional_usd: szi.abs() * mark,
            entry_px: mark,
            mark_px: mark,
            liquidation_px: None,
            leverage: Some(10.0),
            unrealized_pnl: 0.0,
        };

        // Baseline: +5,000 SOL @ $100 = $500K long.
        state.apply_clearinghouse_state(
            addr,
            ClearinghouseSnapshot {
                account_value: 2_000_000.0,
                total_ntl_pos: 500_000.0,
                positions: HashMap::from([("SOL".to_string(), pos(5_000.0, 100.0))]),
            },
            2_000,
        );

        // Reduce by 3,000 SOL ($300K) to +2,000 SOL -> "Reduced Long", side = "sell".
        let red = state.apply_clearinghouse_state(
            addr,
            ClearinghouseSnapshot {
                account_value: 2_000_000.0,
                total_ntl_pos: 200_000.0,
                positions: HashMap::from([("SOL".to_string(), pos(2_000.0, 100.0))]),
            },
            5_000,
        );
        assert_eq!(red.len(), 1);
        assert_eq!(red[0].side, "sell");
        assert!(red[0].label.as_deref().unwrap().contains("Reduced Long"));

        // Flip from +2,000 SOL to -2,000 SOL (delta = 4,000 SOL = $400K) -> "Flipped Short", side = "sell".
        let flip = state.apply_clearinghouse_state(
            addr,
            ClearinghouseSnapshot {
                account_value: 2_000_000.0,
                total_ntl_pos: 200_000.0,
                positions: HashMap::from([("SOL".to_string(), pos(-2_000.0, 100.0))]),
            },
            8_000,
        );
        assert_eq!(flip.len(), 1);
        assert_eq!(flip[0].side, "sell");
        assert!((flip[0].usd - 400_000.0).abs() < 1.0);
        assert!(flip[0].label.as_deref().unwrap().contains("Flipped Short"));

        // Minimal leaderboard fixture (numeric accountValue, no windowPerformances, mixed case + invalid row).
        let minimal = format!(
            r#"{{"leaderboardRows":[
                {{"ethAddress":"invalid","accountValue":999999999}},
                {{"ethAddress":"{}","accountValue":1250000}},
                {{"ethAddress":"{}","accountValue":"2500000"}}
            ]}}"#,
            addr.to_ascii_uppercase(),
            wallet_addr(42)
        );
        let parsed = parse_leaderboard(minimal.as_bytes(), 12).unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].address, wallet_addr(42));
        assert_eq!(parsed[1].address, addr);
        assert_eq!(short_wallet(addr), "0xabcd…ef01");
        assert_eq!(canonical_coin("xyz:SP500"), "SP500");
        assert_eq!(canonical_coin("kPEPE"), "1000PEPE");
    }
}
