//! Permissionless on-chain perp DEX whale watchers (Track 2B):
//! - **Lighter (`lighter-perp`):** polls Lighter's keyless REST trades API
//!   (`https://mainnet.zklighter.elliot.ai/api/v1/trades`) for BTC, ETH, and SOL
//!   markets (both regular fills and `type=liquidation`) so whale prints and
//!   liquidations keep flowing with `lighter#<account_id>` attribution even if
//!   Lighter's WebSocket rejects connections.
//! - **GMX v2 (`gmx-perp`, Arbitrum + Avalanche):** polls GMX Synthetics
//!   Subsquid GraphQL endpoints (`gmx-synthetics-arbitrum:prod` and
//!   `gmx-synthetics-avalanche:prod`) for executed `tradeActions` >= `$50,000`
//!   (`PositionIncrease`, `PositionDecrease`, `Liquidation`) across BTC, ETH,
//!   and SOL pools, attributing trader `0x...` wallets.
//! - **Drift (`drift-perp`, Solana):** polls Drift's rebuilt keyless Data API
//!   (`https://data.velocity.exchange/market/{SOL,BTC,ETH}-PERP/trades` and
//!   `/stats/liquidations` — `data.api.drift.trade` stopped resolving after the
//!   April 2026 protocol migration while retaining the same OpenAPI schema and
//!   gzip-encoded JSON responses).

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Read;
use std::sync::Arc;
use std::time::Duration;

use flate2::read::GzDecoder;
use serde_json::{json, Value};
use tokio::time::sleep;
use tradoor_core::format::format_turnover;
use tradoor_store::now_ms;

use crate::dns::Doh;
use crate::whales::{WhaleEventRow, CAPTURE_MIN_USD};

// ---------------------------------------------------------------- Constants & Endpoints

const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_BACKOFF_SECS: u64 = 300;
const SEEN_CAP: usize = 4_096;
/// Drop events older than 30 minutes when emitting live into `Whales` so quiet
/// DEX markets do not broadcast days-old history on server startup.
const MAX_EVENT_AGE_MS: i64 = 30 * 60_000;

// Lighter (verified live via /api/v1/orderBookDetails & /api/v1/trades)
const LIGHTER_REST: &str = "https://mainnet.zklighter.elliot.ai/api/v1/trades";
const LIGHTER_POLL: Duration = Duration::from_secs(12);
const LIGHTER_STAGGER: Duration = Duration::from_millis(200);
const LIGHTER_MARKETS: [(u64, &str); 3] = [(1, "BTC"), (0, "ETH"), (2, "SOL")];

// GMX v2 Synthetics Subsquid (verified live on Arbitrum & Avalanche)
const GMX_POLL: Duration = Duration::from_secs(20);
const GMX_ARB_URL: &str = "https://gmx.squids.live/gmx-synthetics-arbitrum:prod/api/graphql";
const GMX_AVAX_URL: &str = "https://gmx.squids.live/gmx-synthetics-avalanche:prod/api/graphql";
/// `$50,000` scaled by GMX v2's `10^30` USD precision.
const GMX_MIN_USD_E30: &str = "50000000000000000000000000000000000";

#[derive(Clone, Copy, Debug)]
pub(crate) struct GmxMarket {
    /// Exact EIP-55 checksummed marketToken address (GMX Subsquid `marketAddress_in` is case-sensitive).
    pub address: &'static str,
    pub coin: &'static str,
    /// Index token decimals (`BTC = 8`, `ETH = 18`, `SOL = 9`).
    pub token_decimals: i32,
}

/// Verified active BTC/ETH/SOL GMX v2 markets on Arbitrum (`arbitrum-api.gmxinfra.io/markets/info`).
const GMX_ARB_MARKETS: [GmxMarket; 12] = [
    GmxMarket { address: "0x47c031236e19d024b42f8AE6780E44A573170703", coin: "BTC", token_decimals: 8 },
    GmxMarket { address: "0x7C11F78Ce78768518D743E81Fdfa2F860C6b9A77", coin: "BTC", token_decimals: 8 },
    GmxMarket { address: "0xd62068697bCc92AF253225676D618B0C9f17C663", coin: "BTC", token_decimals: 8 },
    GmxMarket { address: "0xe57B97F2f83F39E74Ec83f3e039FD370884784fF", coin: "BTC", token_decimals: 8 },
    GmxMarket { address: "0x70d95587d40A2caf56bd97485aB3Eec10Bee6336", coin: "ETH", token_decimals: 18 },
    GmxMarket { address: "0x450bb6774Dd8a756274E0ab4107953259d2ac541", coin: "ETH", token_decimals: 18 },
    GmxMarket { address: "0x0Cf1fb4d1FF67A3D8Ca92c9d6643F8F9be8e03E5", coin: "ETH", token_decimals: 18 },
    GmxMarket { address: "0x6f095F58e9Eb2c583A1828202712c03962491d7e", coin: "ETH", token_decimals: 18 },
    GmxMarket { address: "0x09400D9DB990D5ed3f35D7be61DfAEB900Af03C9", coin: "SOL", token_decimals: 9 },
    GmxMarket { address: "0xf22CFFA7B4174554FF9dBf7B5A8c01FaaDceA722", coin: "SOL", token_decimals: 9 },
    GmxMarket { address: "0xcf083d35AD306A042d4Fb312fCdd8228b52b82f8", coin: "SOL", token_decimals: 9 },
    GmxMarket { address: "0xfF63B0f938772e2b4fFD1A1b340Afe49616c95f2", coin: "SOL", token_decimals: 9 },
];

/// Verified active BTC/ETH/SOL GMX v2 markets on Avalanche (`avalanche-api.gmxinfra.io/markets/info`).
const GMX_AVAX_MARKETS: [GmxMarket; 5] = [
    GmxMarket { address: "0xFb02132333A79C8B5Bd0b64E3AbccA5f7fAf2937", coin: "BTC", token_decimals: 8 },
    GmxMarket { address: "0x3ce7BCDB37Bf587d1C17B930Fa0A7000A0648D12", coin: "BTC", token_decimals: 8 },
    GmxMarket { address: "0xB7e69749E3d2EDd90ea59A4932EFEa2D41E245d7", coin: "ETH", token_decimals: 18 },
    GmxMarket { address: "0x2A3Cf4ad7db715DF994393e4482D6f1e58a1b533", coin: "ETH", token_decimals: 18 },
    GmxMarket { address: "0xd2eFd1eA687CD78c41ac262B3Bc9B53889ff1F70", coin: "SOL", token_decimals: 9 },
];

// Drift / Velocity Solana perp Data API (verified live HTTP 200)
const DRIFT_REST: &str = "https://data.velocity.exchange";
const DRIFT_POLL: Duration = Duration::from_secs(20);
const DRIFT_STAGGER: Duration = Duration::from_millis(200);
const DRIFT_MARKETS: [(&str, &str); 3] = [("SOL-PERP", "SOL"), ("BTC-PERP", "BTC"), ("ETH-PERP", "ETH")];

// ---------------------------------------------------------------- Public Entrypoint

/// Spawn polite background pollers for permissionless on-chain perp DEX whales
/// (Lighter, GMX v2 Arbitrum + Avalanche, and Drift/Velocity Solana).
pub fn start(doh: Arc<Doh>, emit: Arc<dyn Fn(WhaleEventRow) + Send + Sync>) {
    let http = reqwest::Client::builder()
        .dns_resolver(doh.resolver())
        .timeout(REQUEST_TIMEOUT)
        .user_agent("tradoor-server/1.0")
        .build()
        .unwrap_or_default();

    tokio::spawn(lighter_loop(http.clone(), emit.clone()));
    tokio::spawn(gmx_chain_loop(http.clone(), emit.clone(), "arb", GMX_ARB_URL, &GMX_ARB_MARKETS));
    tokio::spawn(gmx_chain_loop(http.clone(), emit.clone(), "avax", GMX_AVAX_URL, &GMX_AVAX_MARKETS));
    tokio::spawn(drift_loop(http, emit));
    tracing::info!("dex whale watchers started (lighter, gmx-v2 arb/avax, drift)");
}

// ---------------------------------------------------------------- Bounded Dedup & Helpers

/// Bounded FIFO deduplication ring so whale IDs stay deduplicated across polls
/// without unbounded memory growth.
pub(crate) struct SeenRing {
    cap: usize,
    set: HashSet<String>,
    order: VecDeque<String>,
}

impl SeenRing {
    pub(crate) fn new(cap: usize) -> Self {
        Self {
            cap: cap.max(1),
            set: HashSet::with_capacity(cap.min(4_096)),
            order: VecDeque::with_capacity(cap.min(4_096)),
        }
    }

    /// Returns `true` if `key` was not seen before and has now been recorded.
    pub(crate) fn insert(&mut self, key: String) -> bool {
        if self.set.contains(&key) {
            return false;
        }
        if self.order.len() >= self.cap {
            if let Some(old) = self.order.pop_front() {
                self.set.remove(&old);
            }
        }
        self.set.insert(key.clone());
        self.order.push_back(key);
        true
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.set.len()
    }
}

fn short_wallet(addr: &str) -> String {
    let a = addr.trim();
    if !a.is_ascii() || a.len() <= 10 {
        return a.to_string();
    }
    if a.starts_with("0x") || a.starts_with("0X") {
        format!("{}…{}", &a[..6], &a[a.len() - 4..])
    } else {
        format!("{}…{}", &a[..4], &a[a.len() - 4..])
    }
}

fn parse_num(v: &Value) -> Option<f64> {
    let n = v.as_f64().or_else(|| v.as_str()?.trim().parse::<f64>().ok())?;
    n.is_finite().then_some(n)
}

fn parse_scaled_decimal(v: &Value, decimals: i32) -> Option<f64> {
    let raw = parse_num(v)?;
    let scaled = raw / 10f64.powi(decimals);
    scaled.is_finite().then_some(scaled)
}

fn to_ms(ts: i64) -> i64 {
    if ts > 0 && ts < 10_000_000_000 {
        ts.saturating_mul(1_000)
    } else {
        ts
    }
}

fn backoff_duration(base: Duration, failures: u32) -> Duration {
    if failures == 0 {
        return base;
    }
    let shift = failures.min(4);
    let secs = base.as_secs().saturating_mul(1u64 << shift).min(MAX_BACKOFF_SECS);
    Duration::from_secs(secs)
}

/// Decode JSON from either plain or gzip-compressed HTTP response bytes.
/// Required because `data.velocity.exchange` sends gzip bodies even when
/// `Accept-Encoding: gzip` is not requested and `reqwest` is built without the
/// `gzip` feature.
pub(crate) fn decode_json_bytes(bytes: &[u8]) -> anyhow::Result<Value> {
    if bytes.len() >= 2 && bytes[0] == 0x1f && bytes[1] == 0x8b {
        let mut decoder = GzDecoder::new(bytes);
        let mut plain = Vec::with_capacity(bytes.len() * 2);
        decoder.read_to_end(&mut plain)?;
        Ok(serde_json::from_slice(&plain)?)
    } else {
        Ok(serde_json::from_slice(bytes)?)
    }
}

fn emit_recent(events: Vec<WhaleEventRow>, emit: &Arc<dyn Fn(WhaleEventRow) + Send + Sync>) {
    let cutoff = now_ms() - MAX_EVENT_AGE_MS;
    // APIs return newest first; emit oldest-first for chronological live delivery.
    for ev in events.into_iter().rev() {
        if ev.at >= cutoff {
            emit(ev);
        }
    }
}

fn log_upstream_err(venue: &'static str, failures: u32, err: &anyhow::Error) {
    if failures == 1 || failures % 10 == 0 {
        tracing::warn!(venue, failures, error = %err, "dex whale poll failed; backing off");
    } else {
        tracing::debug!(venue, failures, error = %err, "dex whale poll failed");
    }
}

// ---------------------------------------------------------------- Lighter (`lighter-perp`)

fn normalize_lighter_coin(sym: Option<&str>, fallback: &str) -> String {
    let Some(raw) = sym.map(str::trim).filter(|s| !s.is_empty()) else {
        return fallback.to_string();
    };
    let upper = raw.to_ascii_uppercase();
    let base = upper
        .strip_suffix("-PERP")
        .or_else(|| upper.strip_suffix("/USDC"))
        .or_else(|| upper.strip_suffix("-USDC"))
        .or_else(|| upper.strip_suffix("/USDT"))
        .or_else(|| upper.strip_suffix("-USDT"))
        .or_else(|| upper.strip_suffix("/USD"))
        .or_else(|| upper.strip_suffix("-USD"))
        .or_else(|| upper.strip_suffix("USDT"))
        .or_else(|| upper.strip_suffix("USDC"))
        .or_else(|| upper.strip_suffix("USD"))
        .filter(|s| !s.is_empty())
        .unwrap_or(&upper);
    base.to_string()
}

/// Parse Lighter `/api/v1/trades` response JSON into `WhaleEventRow`s (`>= min_usd`).
/// Returns `(events, max_trade_id_on_page, min_trade_id_on_page)`.
pub(crate) fn parse_lighter_trades(
    body: &Value,
    market_id: u64,
    fallback_coin: &str,
    min_usd: f64,
    seen: &mut SeenRing,
) -> (Vec<WhaleEventRow>, Option<i64>, Option<i64>) {
    let Some(list) = body.get("trades").and_then(Value::as_array) else {
        return (Vec::new(), None, None);
    };
    let mut events = Vec::new();
    let mut max_id: Option<i64> = None;
    let mut min_id: Option<i64> = None;

    for t in list {
        let Some(trade_id) = t
            .get("trade_id")
            .and_then(Value::as_i64)
            .or_else(|| t.get("trade_id_str").and_then(Value::as_str)?.parse::<i64>().ok())
        else {
            continue;
        };
        max_id = Some(max_id.map_or(trade_id, |m| m.max(trade_id)));
        min_id = Some(min_id.map_or(trade_id, |m| m.min(trade_id)));

        let Some(price) = t.get("price").and_then(parse_num) else { continue };
        let Some(qty) = t.get("size").and_then(parse_num) else { continue };
        if !(price > 0.0 && qty > 0.0) {
            continue;
        }
        let usd = t
            .get("usd_amount")
            .and_then(parse_num)
            .filter(|u| *u > 0.0)
            .unwrap_or(price * qty);
        if !(usd.is_finite() && usd >= min_usd) {
            continue;
        }
        let Some(is_maker_ask) = t.get("is_maker_ask").and_then(Value::as_bool) else {
            continue;
        };
        let Some(ts) = t.get("timestamp").and_then(Value::as_i64) else {
            continue;
        };

        let id = format!("lt:{market_id}:{trade_id}");
        if !seen.insert(id.clone()) {
            continue;
        }

        let coin = normalize_lighter_coin(t.get("market_symbol").and_then(Value::as_str), fallback_coin);
        let side = if is_maker_ask { "buy" } else { "sell" };
        // Maker on ask => taker bought (bid_account_id); maker on bid => taker sold (ask_account_id).
        let taker_acct = if is_maker_ask {
            t.get("bid_account_id").and_then(Value::as_u64)
        } else {
            t.get("ask_account_id").and_then(Value::as_u64)
        };
        let trade_type = t.get("type").and_then(Value::as_str).unwrap_or("trade");
        let kind = match trade_type {
            "liquidation" | "deleverage" => "liquidation",
            _ => "print",
        };

        let wallet = taker_acct.map(|acct| format!("lighter#{acct}"));
        let label = match (trade_type, taker_acct) {
            ("liquidation", Some(acct)) => {
                let pos = if is_maker_ask { "Short" } else { "Long" };
                format!("Lighter {pos} liquidated · acct #{acct}")
            }
            ("liquidation", None) => "Lighter liquidation".to_string(),
            ("deleverage", Some(acct)) => format!("Lighter deleverage · acct #{acct}"),
            ("deleverage", None) => "Lighter deleverage".to_string(),
            (_, Some(acct)) => format!("Lighter whale {side} · acct #{acct}"),
            (_, None) => format!("Lighter whale {side}"),
        };

        events.push(WhaleEventRow {
            id,
            at: to_ms(ts),
            market: format!("lighter-perp:{coin}USD"),
            coin,
            venue: "lighter-perp".to_string(),
            market_kind: "perp".to_string(),
            kind: kind.to_string(),
            side: side.to_string(),
            price,
            end_price: None,
            qty,
            usd,
            prints: None,
            label: Some(label),
            wallet,
        });
    }

    (events, max_id, min_id)
}

async fn fetch_json_get(http: &reqwest::Client, url: &str) -> anyhow::Result<Value> {
    let bytes = http.get(url).send().await?.error_for_status()?.bytes().await?;
    decode_json_bytes(&bytes)
}

async fn lighter_loop(http: reqwest::Client, emit: Arc<dyn Fn(WhaleEventRow) + Send + Sync>) {
    let mut seen = SeenRing::new(SEEN_CAP);
    let mut last_ids: HashMap<u64, i64> = HashMap::new();
    let mut failures: u32 = 0;
    let mut cycle: u64 = 0;

    loop {
        let mut cycle_ok = false;
        let mut last_err: Option<anyhow::Error> = None;

        for (idx, &(market_id, coin)) in LIGHTER_MARKETS.iter().enumerate() {
            if idx > 0 {
                sleep(LIGHTER_STAGGER).await;
            }
            let url = format!("{LIGHTER_REST}?market_id={market_id}&sort_by=timestamp&limit=100");
            match fetch_json_get(&http, &url).await {
                Ok(page1) => {
                    cycle_ok = true;
                    let prev_id = last_ids.get(&market_id).copied();
                    let (mut evs, max_id, min_id) = parse_lighter_trades(&page1, market_id, coin, CAPTURE_MIN_USD, &mut seen);

                    // Follow at most 1 cursor page if busy tape produced >100 trades since last poll.
                    if let (Some(prev), Some(oldest), Some(cursor)) = (
                        prev_id,
                        min_id,
                        page1.get("next_cursor").and_then(Value::as_str).filter(|c| !c.is_empty()),
                    ) {
                        if oldest > prev {
                            sleep(LIGHTER_STAGGER).await;
                            let url2 = format!("{url}&cursor={cursor}");
                            if let Ok(page2) = fetch_json_get(&http, &url2).await {
                                let (evs2, _, _) = parse_lighter_trades(&page2, market_id, coin, CAPTURE_MIN_USD, &mut seen);
                                evs.extend(evs2);
                            }
                        }
                    }

                    if let Some(m) = max_id {
                        last_ids.entry(market_id).and_modify(|v| *v = (*v).max(m)).or_insert(m);
                    }
                    emit_recent(evs, &emit);
                }
                Err(e) => {
                    last_err = Some(e);
                }
            }

            // Every 2nd cycle (~24s), also poll explicit liquidations so they are never drowned out.
            if cycle % 2 == 0 {
                sleep(LIGHTER_STAGGER).await;
                let liq_url = format!("{LIGHTER_REST}?market_id={market_id}&sort_by=timestamp&type=liquidation&limit=25");
                if let Ok(liq_page) = fetch_json_get(&http, &liq_url).await {
                    let (evs, _, _) = parse_lighter_trades(&liq_page, market_id, coin, CAPTURE_MIN_USD, &mut seen);
                    emit_recent(evs, &emit);
                }
            }
        }

        cycle = cycle.wrapping_add(1);
        if cycle_ok {
            failures = 0;
        } else if let Some(err) = last_err {
            failures = failures.saturating_add(1);
            log_upstream_err("lighter-perp", failures, &err);
        }

        sleep(backoff_duration(LIGHTER_POLL, failures)).await;
    }
}

// ---------------------------------------------------------------- GMX v2 (`gmx-perp`, Arbitrum + Avalanche)

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GmxActionKind {
    Increase,
    Decrease,
    Liquidation,
}

fn classify_gmx_order_type(order_type: i64) -> Option<GmxActionKind> {
    match order_type {
        // 2: MarketIncrease, 3: LimitIncrease, 8: StopIncrease
        2 | 3 | 8 => Some(GmxActionKind::Increase),
        // 4: MarketDecrease, 5: LimitDecrease, 6: StopLossDecrease
        4 | 5 | 6 => Some(GmxActionKind::Decrease),
        // 7: Liquidation
        7 => Some(GmxActionKind::Liquidation),
        _ => None,
    }
}

fn lookup_gmx_market<'a>(markets: &'a [GmxMarket], addr: &str) -> Option<&'a GmxMarket> {
    markets.iter().find(|m| m.address.eq_ignore_ascii_case(addr))
}

fn gmx_trade_actions_payload(markets: &[GmxMarket], limit: usize) -> Value {
    let addrs: Vec<String> = markets.iter().map(|m| format!("\"{}\"", m.address)).collect();
    let query = format!(
        "{{ tradeActions(limit: {limit}, orderBy: timestamp_DESC, where: {{ eventName_eq: \"OrderExecuted\", sizeDeltaUsd_gte: \"{GMX_MIN_USD_E30}\", marketAddress_in: [{}] }}) {{ id eventName orderType account marketAddress isLong sizeDeltaUsd sizeDeltaInTokens executionPrice timestamp transactionHash }} }}",
        addrs.join(",")
    );
    json!({ "query": query })
}

/// Parse GMX v2 Synthetics Subsquid `tradeActions` GraphQL response into `WhaleEventRow`s.
pub(crate) fn parse_gmx_trade_actions(
    body: &Value,
    chain: &str,
    markets: &[GmxMarket],
    min_usd: f64,
    seen: &mut SeenRing,
) -> Vec<WhaleEventRow> {
    let Some(list) = body.get("data").and_then(|d| d.get("tradeActions")).and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut events = Vec::new();

    for row in list {
        if row.get("eventName").and_then(Value::as_str) != Some("OrderExecuted") {
            continue;
        }
        let Some(order_type) = row.get("orderType").and_then(Value::as_i64) else {
            continue;
        };
        let Some(action) = classify_gmx_order_type(order_type) else {
            continue;
        };
        let Some(market_addr) = row.get("marketAddress").and_then(Value::as_str) else {
            continue;
        };
        let Some(market) = lookup_gmx_market(markets, market_addr) else {
            continue;
        };
        let Some(usd) = row.get("sizeDeltaUsd").and_then(|v| parse_scaled_decimal(v, 30)) else {
            continue;
        };
        if !(usd.is_finite() && usd >= min_usd) {
            continue;
        }
        let Some(price) = row
            .get("executionPrice")
            .and_then(|v| parse_scaled_decimal(v, 30 - market.token_decimals))
        else {
            continue;
        };
        if !(price.is_finite() && price > 0.0) {
            continue;
        }
        let qty = row
            .get("sizeDeltaInTokens")
            .and_then(|v| parse_scaled_decimal(v, market.token_decimals))
            .filter(|q| q.is_finite() && *q > 0.0)
            .unwrap_or(usd / price);
        let Some(is_long) = row.get("isLong").and_then(Value::as_bool) else {
            continue;
        };
        let Some(ts) = row.get("timestamp").and_then(Value::as_i64) else {
            continue;
        };
        let Some(raw_id) = row
            .get("id")
            .and_then(Value::as_str)
            .or_else(|| row.get("transactionHash").and_then(Value::as_str))
            .filter(|s| !s.is_empty())
        else {
            continue;
        };

        let id = format!("gmx:{chain}:{raw_id}");
        if !seen.insert(id.clone()) {
            continue;
        }

        let account = row
            .get("account")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_ascii_lowercase);
        let short = account.as_deref().map(short_wallet);

        let kind = match action {
            GmxActionKind::Liquidation => "liquidation",
            GmxActionKind::Increase | GmxActionKind::Decrease => "print",
        };
        // Opening long / closing short / short liquidated => buy pressure.
        // Opening short / closing long / long liquidated => sell pressure.
        let side = match (action, is_long) {
            (GmxActionKind::Increase, true)
            | (GmxActionKind::Decrease, false)
            | (GmxActionKind::Liquidation, false) => "buy",
            (GmxActionKind::Increase, false)
            | (GmxActionKind::Decrease, true)
            | (GmxActionKind::Liquidation, true) => "sell",
        };

        let dir_word = if is_long { "Long" } else { "Short" };
        let notional = format_turnover(usd);
        let suffix = short.as_deref().map(|s| format!(" · {s}")).unwrap_or_default();
        let label = match action {
            GmxActionKind::Increase => format!("GMX v2 {dir_word} +${notional}{suffix}"),
            GmxActionKind::Decrease => format!("GMX v2 Close {dir_word} -${notional}{suffix}"),
            GmxActionKind::Liquidation => format!("GMX v2 {dir_word} liquidated ${notional}{suffix}"),
        };

        events.push(WhaleEventRow {
            id,
            at: to_ms(ts),
            coin: market.coin.to_string(),
            market: format!("gmx-perp:{}USD", market.coin),
            venue: "gmx-perp".to_string(),
            market_kind: "perp".to_string(),
            kind: kind.to_string(),
            side: side.to_string(),
            price,
            end_price: None,
            qty,
            usd,
            prints: None,
            label: Some(label),
            wallet: account,
        });
    }

    events
}

async fn gmx_chain_loop(
    http: reqwest::Client,
    emit: Arc<dyn Fn(WhaleEventRow) + Send + Sync>,
    chain: &'static str,
    url: &'static str,
    markets: &'static [GmxMarket],
) {
    let mut seen = SeenRing::new(SEEN_CAP);
    let payload_body = gmx_trade_actions_payload(markets, 30).to_string();
    let mut failures: u32 = 0;

    loop {
        let res: anyhow::Result<Value> = async {
            let bytes = http
                .post(url)
                .header("content-type", "application/json")
                .body(payload_body.clone())
                .send()
                .await?
                .error_for_status()?
                .bytes()
                .await?;
            let body = decode_json_bytes(&bytes)?;
            if let Some(errs) = body.get("errors").and_then(Value::as_array).filter(|e| !e.is_empty()) {
                anyhow::bail!("gmx {chain} graphql error: {}", errs[0]);
            }
            Ok(body)
        }
        .await;

        match res {
            Ok(body) => {
                failures = 0;
                let evs = parse_gmx_trade_actions(&body, chain, markets, CAPTURE_MIN_USD, &mut seen);
                emit_recent(evs, &emit);
            }
            Err(e) => {
                failures = failures.saturating_add(1);
                log_upstream_err("gmx-perp", failures, &e);
            }
        }

        sleep(backoff_duration(GMX_POLL, failures)).await;
    }
}

// ---------------------------------------------------------------- Drift / Velocity (`drift-perp`, Solana)

fn drift_coin_of_symbol(sym: Option<&str>, fallback: &str) -> String {
    let raw = sym.map(str::trim).filter(|s| !s.is_empty()).unwrap_or(fallback);
    let upper = raw.to_ascii_uppercase();
    upper.strip_suffix("-PERP").unwrap_or(&upper).to_string()
}

fn drift_coin_of_market_index(idx: u64) -> Option<&'static str> {
    match idx {
        0 => Some("SOL"),
        1 => Some("BTC"),
        2 => Some("ETH"),
        _ => None,
    }
}

fn drift_event_id(coin: &str, fill_id: Option<&str>, tx_sig: Option<&str>, tx_sig_idx: i64) -> Option<String> {
    if let Some(fid) = fill_id.map(str::trim).filter(|s| !s.is_empty() && *s != "0") {
        return Some(format!("drift:{coin}:{fid}"));
    }
    let sig = tx_sig.map(str::trim).filter(|s| !s.is_empty())?;
    Some(format!("drift:{coin}:{sig}:{tx_sig_idx}"))
}

/// Parse Drift/Velocity `/market/{symbol}/trades` JSON response into `WhaleEventRow`s.
pub(crate) fn parse_drift_trades(
    body: &Value,
    fallback_coin: &str,
    min_usd: f64,
    seen: &mut SeenRing,
) -> Vec<WhaleEventRow> {
    let Some(records) = body.get("records").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut events = Vec::new();

    for r in records {
        let Some(qty) = r.get("baseAssetAmountFilled").and_then(parse_num).map(f64::abs) else {
            continue;
        };
        let quote = r.get("quoteAssetAmountFilled").and_then(parse_num).map(f64::abs).unwrap_or(0.0);
        let oracle = r.get("oraclePrice").and_then(parse_num).unwrap_or(0.0);
        let price = if qty > 0.0 && quote > 0.0 { quote / qty } else { oracle };
        let usd = if quote > 0.0 { quote } else { qty * price };
        if !(price.is_finite() && price > 0.0 && qty.is_finite() && qty > 0.0 && usd.is_finite() && usd >= min_usd) {
            continue;
        }
        let Some(ts) = r.get("ts").and_then(Value::as_i64) else {
            continue;
        };

        let taker = r.get("taker").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
        let taker_dir = r.get("takerOrderDirection").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
        let maker = r.get("maker").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
        let maker_dir = r.get("makerOrderDirection").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());

        let (wallet, dir) = match taker_dir {
            Some(d) => (taker.or(maker), Some(d)),
            None => (maker.or(taker), maker_dir),
        };
        let side = match dir {
            Some("long") => "buy",
            Some("short") => "sell",
            _ => continue,
        };

        let coin = drift_coin_of_symbol(r.get("symbol").and_then(Value::as_str), fallback_coin);
        let Some(id) = drift_event_id(
            &coin,
            r.get("fillRecordId").and_then(Value::as_str),
            r.get("txSig").and_then(Value::as_str),
            r.get("txSigIndex").and_then(Value::as_i64).unwrap_or(0),
        ) else {
            continue;
        };
        if !seen.insert(id.clone()) {
            continue;
        }

        let action = r.get("action").and_then(Value::as_str).unwrap_or("");
        let explanation = r.get("actionExplanation").and_then(Value::as_str).unwrap_or("");
        let is_liq = explanation.eq_ignore_ascii_case("liquidation") || action.eq_ignore_ascii_case("liquidation");
        let kind = if is_liq { "liquidation" } else { "print" };

        let suffix = wallet.map(|w| format!(" · {}", short_wallet(w))).unwrap_or_default();
        let label = if is_liq {
            let pos = if side == "sell" { "Long" } else { "Short" };
            format!("Drift {pos} liquidated{suffix}")
        } else {
            format!("Drift whale {side}{suffix}")
        };

        events.push(WhaleEventRow {
            id,
            at: to_ms(ts),
            market: format!("drift-perp:{coin}USD"),
            coin,
            venue: "drift-perp".to_string(),
            market_kind: "perp".to_string(),
            kind: kind.to_string(),
            side: side.to_string(),
            price,
            end_price: None,
            qty,
            usd,
            prints: None,
            label: Some(label),
            wallet: wallet.map(str::to_string),
        });
    }

    events
}

/// Parse Drift/Velocity `/stats/liquidations` JSON response for `liquidatePerp`
/// events on SOL/BTC/ETH, sharing `fillRecordId` dedup keys with `parse_drift_trades`.
pub(crate) fn parse_drift_liquidations(body: &Value, min_usd: f64, seen: &mut SeenRing) -> Vec<WhaleEventRow> {
    let Some(records) = body.get("records").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut events = Vec::new();

    for r in records {
        if r.get("liquidationType").and_then(Value::as_str) != Some("liquidatePerp") {
            continue;
        }
        let Some(market_idx) = r.get("liquidatePerp_marketIndex").and_then(Value::as_u64) else {
            continue;
        };
        let Some(coin) = drift_coin_of_market_index(market_idx) else {
            continue;
        };
        let Some(base_signed) = r.get("liquidatePerp_baseAssetAmount").and_then(parse_num) else {
            continue;
        };
        if !(base_signed.is_finite() && base_signed != 0.0) {
            continue;
        }
        let qty = base_signed.abs();
        let quote = r
            .get("liquidatePerp_quoteAssetAmount")
            .and_then(parse_num)
            .map(f64::abs)
            .unwrap_or(0.0);
        let oracle = r.get("liquidatePerp_oraclePrice").and_then(parse_num).unwrap_or(0.0);
        let price = if oracle > 0.0 {
            oracle
        } else if qty > 0.0 {
            quote / qty
        } else {
            0.0
        };
        let usd = if quote > 0.0 { quote } else { qty * price };
        if !(price.is_finite() && price > 0.0 && usd.is_finite() && usd >= min_usd) {
            continue;
        }
        let Some(ts) = r.get("ts").and_then(Value::as_i64) else {
            continue;
        };

        let Some(id) = drift_event_id(
            coin,
            r.get("liquidatePerp_fillRecordId").and_then(Value::as_str),
            r.get("txSig").and_then(Value::as_str),
            r.get("txSigIndex").and_then(Value::as_i64).unwrap_or(0),
        ) else {
            continue;
        };
        if !seen.insert(id.clone()) {
            continue;
        }

        // Negative base delta => long position reduced (forced sell); positive => short covered (forced buy).
        let side = if base_signed < 0.0 { "sell" } else { "buy" };
        let pos = if side == "sell" { "Long" } else { "Short" };
        let wallet = r.get("user").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
        let suffix = wallet.map(|w| format!(" · {}", short_wallet(w))).unwrap_or_default();

        events.push(WhaleEventRow {
            id,
            at: to_ms(ts),
            coin: coin.to_string(),
            market: format!("drift-perp:{coin}USD"),
            venue: "drift-perp".to_string(),
            market_kind: "perp".to_string(),
            kind: "liquidation".to_string(),
            side: side.to_string(),
            price,
            end_price: None,
            qty,
            usd,
            prints: None,
            label: Some(format!("Drift {pos} liquidated{suffix}")),
            wallet: wallet.map(str::to_string),
        });
    }

    events
}

async fn drift_loop(http: reqwest::Client, emit: Arc<dyn Fn(WhaleEventRow) + Send + Sync>) {
    let mut seen = SeenRing::new(SEEN_CAP);
    let mut failures: u32 = 0;

    loop {
        let mut cycle_ok = false;
        let mut last_err: Option<anyhow::Error> = None;

        for (idx, &(symbol, coin)) in DRIFT_MARKETS.iter().enumerate() {
            if idx > 0 {
                sleep(DRIFT_STAGGER).await;
            }
            let url = format!("{DRIFT_REST}/market/{symbol}/trades?limit=50");
            match fetch_json_get(&http, &url).await {
                Ok(body) => {
                    cycle_ok = true;
                    let evs = parse_drift_trades(&body, coin, CAPTURE_MIN_USD, &mut seen);
                    emit_recent(evs, &emit);
                }
                Err(e) => {
                    last_err = Some(e);
                }
            }
        }

        sleep(DRIFT_STAGGER).await;
        let liq_url = format!("{DRIFT_REST}/stats/liquidations");
        match fetch_json_get(&http, &liq_url).await {
            Ok(body) => {
                cycle_ok = true;
                let evs = parse_drift_liquidations(&body, CAPTURE_MIN_USD, &mut seen);
                emit_recent(evs, &emit);
            }
            Err(e) => {
                last_err = Some(e);
            }
        }

        if cycle_ok {
            failures = 0;
        } else if let Some(err) = last_err {
            failures = failures.saturating_add(1);
            log_upstream_err("drift-perp", failures, &err);
        }

        sleep(backoff_duration(DRIFT_POLL, failures)).await;
    }
}

// ---------------------------------------------------------------- Unit Tests

#[cfg(test)]
mod tests {
    use std::io::Write;

    use flate2::write::GzEncoder;
    use flate2::Compression;
    use serde_json::json;

    use super::*;

    // Captured 2026-12-03 from https://mainnet.zklighter.elliot.ai/api/v1/trades
    #[test]
    fn lighter_parses_whale_trade_liquidation_threshold_and_dedup() {
        let body = json!({
            "code": 200,
            "trades": [
                {
                    "trade_id": 43024798686i64,
                    "trade_id_str": "43024798686",
                    "type": "trade",
                    "market_id": 1,
                    "market_symbol": "BTC",
                    "market_kind": "perps",
                    "size": "2.18814",
                    "price": "54307.8",
                    "usd_amount": "118833.069492",
                    "ask_account_id": 281474976487200u64,
                    "bid_account_id": 768864u64,
                    "is_maker_ask": true,
                    "timestamp": 1796312058892i64
                },
                {
                    "trade_id": 43024800199i64,
                    "trade_id_str": "43024800199",
                    "type": "liquidation",
                    "market_id": 1,
                    "market_symbol": "BTC",
                    "market_kind": "perps",
                    "size": "1.50000",
                    "price": "54412.5",
                    "usd_amount": "81618.75",
                    "ask_account_id": 281474976483193u64,
                    "bid_account_id": 281474976585773u64,
                    "is_maker_ask": false,
                    "timestamp": 1796312072799i64
                },
                {
                    "trade_id": 43024795895i64,
                    "type": "trade",
                    "market_id": 1,
                    "market_symbol": "BTC",
                    "size": "0.00050",
                    "price": "54062.5",
                    "usd_amount": "27.031250",
                    "ask_account_id": 281474976425661u64,
                    "bid_account_id": 773644u64,
                    "is_maker_ask": true,
                    "timestamp": 1796312034478i64
                }
            ]
        });

        let mut seen = SeenRing::new(128);
        let (evs, max_id, min_id) = parse_lighter_trades(&body, 1, "BTC", CAPTURE_MIN_USD, &mut seen);
        assert_eq!(max_id, Some(43024800199));
        assert_eq!(min_id, Some(43024795895));
        assert_eq!(evs.len(), 2, "sub-$50K trade must be filtered out");

        // Trade 1: maker is ask => taker bought (bid_account_id = 768864).
        let t0 = &evs[0];
        assert_eq!(t0.id, "lt:1:43024798686");
        assert_eq!(t0.venue, "lighter-perp");
        assert_eq!(t0.market, "lighter-perp:BTCUSD");
        assert_eq!(t0.market_kind, "perp");
        assert_eq!(t0.coin, "BTC");
        assert_eq!(t0.kind, "print");
        assert_eq!(t0.side, "buy");
        assert_eq!(t0.wallet.as_deref(), Some("lighter#768864"));
        assert_eq!(t0.label.as_deref(), Some("Lighter whale buy · acct #768864"));
        assert!((t0.usd - 118_833.069492).abs() < 0.01);

        // Trade 2: liquidation with is_maker_ask=false => taker sold (long liquidated, ask_account_id).
        let t1 = &evs[1];
        assert_eq!(t1.id, "lt:1:43024800199");
        assert_eq!(t1.kind, "liquidation");
        assert_eq!(t1.side, "sell");
        assert_eq!(t1.wallet.as_deref(), Some("lighter#281474976483193"));
        assert_eq!(t1.label.as_deref(), Some("Lighter Long liquidated · acct #281474976483193"));

        // Re-parsing identical payload must deduplicate both events.
        let (dup, _, _) = parse_lighter_trades(&body, 1, "BTC", CAPTURE_MIN_USD, &mut seen);
        assert!(dup.is_empty());
    }

    #[test]
    fn lighter_emits_canonical_catalog_market_ids_for_btc_eth_sol_trades_and_liquidations() {
        let mut seen = SeenRing::new(128);
        let cases = [
            (1u64, "BTC", Some("BTC"), "lighter-perp:BTCUSD"),
            (0u64, "ETH", Some("ETH"), "lighter-perp:ETHUSD"),
            (2u64, "SOL", Some("SOL"), "lighter-perp:SOLUSD"),
            // Defensive normalization if upstream ever suffixes a quote or -PERP
            (1u64, "BTC", Some("BTC-USD"), "lighter-perp:BTCUSD"),
            (0u64, "ETH", Some("ETHUSDT"), "lighter-perp:ETHUSD"),
            (2u64, "SOL", None, "lighter-perp:SOLUSD"),
        ];

        for (idx, &(market_id, fallback_coin, sym, expected_market)) in cases.iter().enumerate() {
            let base_id = 900_000_i64 + (idx as i64) * 10;
            let mut trade = json!({
                "trade_id": base_id,
                "type": "trade",
                "market_id": market_id,
                "size": "100.0",
                "price": "1000.0",
                "usd_amount": "100000.0",
                "ask_account_id": 1001u64,
                "bid_account_id": 2002u64,
                "is_maker_ask": true,
                "timestamp": 1796312058892i64
            });
            let mut liq = json!({
                "trade_id": base_id + 1,
                "type": "liquidation",
                "market_id": market_id,
                "size": "100.0",
                "price": "1000.0",
                "usd_amount": "100000.0",
                "ask_account_id": 3003u64,
                "bid_account_id": 4004u64,
                "is_maker_ask": false,
                "timestamp": 1796312059892i64
            });
            if let Some(s) = sym {
                trade["market_symbol"] = json!(s);
                liq["market_symbol"] = json!(s);
            }
            let body = json!({ "code": 200, "trades": [trade, liq] });
            let (evs, _, _) = parse_lighter_trades(&body, market_id, fallback_coin, CAPTURE_MIN_USD, &mut seen);
            assert_eq!(evs.len(), 2);
            assert_eq!(evs[0].kind, "print");
            assert_eq!(evs[0].market, expected_market);
            assert_eq!(evs[0].coin, fallback_coin);
            assert_eq!(evs[1].kind, "liquidation");
            assert_eq!(evs[1].market, expected_market);
            assert_eq!(evs[1].coin, fallback_coin);
        }
    }

    // Captured 2026-12-03 from GMX Synthetics Subsquid (Arbitrum + Avalanche)
    #[test]
    fn gmx_parses_arbitrum_and_avalanche_increase_decrease_liquidation_and_decimals() {
        let arb_body = json!({
            "data": {
                "tradeActions": [
                    {
                        "id": "0x0f38eebb8b2d38942465e13920ae620c78d74052911e2ad05a6c0b7f78725ab2:88",
                        "eventName": "OrderExecuted",
                        "orderType": 2,
                        "account": "0xcef23Bfd91809E2c674b7256c94B6141bF285ad4",
                        "marketAddress": "0x47c031236e19d024b42f8AE6780E44A573170703",
                        "isLong": false,
                        "sizeDeltaUsd": "377077230830000000000000000000000000",
                        "sizeDeltaInTokens": "704959910",
                        "executionPrice": "534836506946852173559017349",
                        "timestamp": 1796311545i64,
                        "transactionHash": "0x0f38eebb8b2d38942465e13920ae620c78d74052911e2ad05a6c0b7f78725ab2"
                    },
                    {
                        "id": "0x972cd81688df8f12354a940e1646a8288e9856fa9454b703fe085891f6606f14:198",
                        "eventName": "OrderExecuted",
                        "orderType": 4,
                        "account": "0xF109Ef13a567CF7662DaB15F34d77e4488573fF9",
                        "marketAddress": "0x450bb6774Dd8a756274E0ab4107953259d2ac541",
                        "isLong": false,
                        "sizeDeltaUsd": "333217228617674445073137684126209160",
                        "sizeDeltaInTokens": "208598262424087925999",
                        "executionPrice": "1597411333850091",
                        "timestamp": 1796311112i64,
                        "transactionHash": "0x972cd81688df8f12354a940e1646a8288e9856fa9454b703fe085891f6606f14"
                    },
                    {
                        "id": "0xswap:1",
                        "eventName": "OrderExecuted",
                        "orderType": 0,
                        "account": "0x4bFB9aea6D8EeB336Ba9391F9567B330BBFD3698",
                        "marketAddress": "0x47c031236e19d024b42f8AE6780E44A573170703",
                        "isLong": false,
                        "sizeDeltaUsd": "999999000000000000000000000000000000",
                        "sizeDeltaInTokens": "100000000",
                        "executionPrice": "534836506946852173559017349",
                        "timestamp": 1796311100i64
                    },
                    {
                        "id": "0xcreated:2",
                        "eventName": "OrderCreated",
                        "orderType": 2,
                        "account": "0x4bFB9aea6D8EeB336Ba9391F9567B330BBFD3698",
                        "marketAddress": "0x47c031236e19d024b42f8AE6780E44A573170703",
                        "isLong": true,
                        "sizeDeltaUsd": "999999000000000000000000000000000000",
                        "sizeDeltaInTokens": null,
                        "executionPrice": null,
                        "timestamp": 1796311090i64
                    }
                ]
            }
        });

        let mut seen = SeenRing::new(128);
        let arb_evs = parse_gmx_trade_actions(&arb_body, "arb", &GMX_ARB_MARKETS, CAPTURE_MIN_USD, &mut seen);
        assert_eq!(arb_evs.len(), 2, "swaps and OrderCreated must be ignored");

        // BTC Short increase ($377K, 8 decimals).
        let btc = &arb_evs[0];
        assert_eq!(btc.venue, "gmx-perp");
        assert_eq!(btc.market, "gmx-perp:BTCUSD");
        assert_eq!(btc.coin, "BTC");
        assert_eq!(btc.kind, "print");
        assert_eq!(btc.side, "sell");
        assert!((btc.usd - 377_077.23).abs() < 1.0);
        assert!((btc.price - 53_483.65).abs() < 1.0);
        assert!((btc.qty - 7.0495991).abs() < 0.001);
        assert_eq!(btc.at, 1_796_311_545_000);
        assert_eq!(btc.wallet.as_deref(), Some("0xcef23bfd91809e2c674b7256c94b6141bf285ad4"));
        assert_eq!(btc.label.as_deref(), Some("GMX v2 Short +$377K · 0xcef2…5ad4"));

        // ETH Short decrease (closing short = buy pressure, 18 decimals).
        let eth = &arb_evs[1];
        assert_eq!(eth.coin, "ETH");
        assert_eq!(eth.market, "gmx-perp:ETHUSD");
        assert_eq!(eth.kind, "print");
        assert_eq!(eth.side, "buy");
        assert!((eth.usd - 333_217.23).abs() < 1.0);
        assert!((eth.price - 1_597.41).abs() < 0.5);
        assert!((eth.qty - 208.598).abs() < 0.01);
        assert_eq!(eth.label.as_deref(), Some("GMX v2 Close Short -$333K · 0xf109…3ff9"));

        // Avalanche SOL long increase (9 decimals) + BTC long liquidation (orderType 7).
        let avax_body = json!({
            "data": {
                "tradeActions": [
                    {
                        "id": "0xacd8b9a2:23",
                        "eventName": "OrderExecuted",
                        "orderType": 2,
                        "account": "0x96E0ACb28f48f1775dec407Ea45DeB3e9065b131",
                        "marketAddress": "0xd2eFd1eA687CD78c41ac262B3Bc9B53889ff1F70",
                        "isLong": true,
                        "sizeDeltaUsd": "100499674870553730899158930762500000",
                        "sizeDeltaInTokens": "1524457260172",
                        "executionPrice": "65935555001375807733610",
                        "timestamp": 1796310136i64
                    },
                    {
                        "id": "0xc61220a7:44",
                        "eventName": "OrderExecuted",
                        "orderType": 7,
                        "account": "0xd8c81d904DB874C5F1aF72099C237012ae6800EC",
                        "marketAddress": "0xFb02132333A79C8B5Bd0b64E3AbccA5f7fAf2937",
                        "isLong": true,
                        "sizeDeltaUsd": "60782196320993000000000000000000000",
                        "sizeDeltaInTokens": "103453526",
                        "executionPrice": "512348212836557833375211042",
                        "timestamp": 1796300073i64
                    }
                ]
            }
        });
        let avax_evs = parse_gmx_trade_actions(&avax_body, "avax", &GMX_AVAX_MARKETS, CAPTURE_MIN_USD, &mut seen);
        assert_eq!(avax_evs.len(), 2);

        let sol = &avax_evs[0];
        assert_eq!(sol.coin, "SOL");
        assert_eq!(sol.market, "gmx-perp:SOLUSD");
        assert_eq!(sol.side, "buy");
        assert!((sol.usd - 100_499.67).abs() < 1.0);
        assert!((sol.price - 65.9355).abs() < 0.01);
        assert!((sol.qty - 1_524.457).abs() < 0.01);
        assert_eq!(sol.label.as_deref(), Some("GMX v2 Long +$100K · 0x96e0…b131"));

        let liq = &avax_evs[1];
        assert_eq!(liq.coin, "BTC");
        assert_eq!(liq.kind, "liquidation");
        assert_eq!(liq.side, "sell", "long liquidated is forced sell");
        assert!((liq.usd - 60_782.20).abs() < 1.0);
        assert!((liq.price - 51_234.82).abs() < 1.0);
        assert_eq!(liq.label.as_deref(), Some("GMX v2 Long liquidated $61K · 0xd8c8…00ec"));

        // Deduplication on repeat poll.
        assert!(parse_gmx_trade_actions(&avax_body, "avax", &GMX_AVAX_MARKETS, CAPTURE_MIN_USD, &mut seen).is_empty());
    }

    // Captured 2026-12-03 from https://data.velocity.exchange (Drift Data API schema)
    #[test]
    fn drift_parses_trades_maker_fallback_and_cross_dedups_liquidations() {
        let trades_body = json!({
            "success": true,
            "records": [
                {
                    "ts": 1796294343i64,
                    "txSig": "2kqThmzwzMLgPzp4QMfGAktyhrW37nx3suNHiNSzZjjant63wLRZZNLigEgSKZHXA7psypTwCh4pftwLJXR7DfBd",
                    "txSigIndex": 5,
                    "baseAssetAmountFilled": "1.500000000",
                    "quoteAssetAmountFilled": "79762.889700",
                    "oraclePrice": "53175.259799",
                    "action": "fill",
                    "actionExplanation": "orderFilledWithMatch",
                    "fillRecordId": "3345",
                    "taker": "9q2vvRqdLpERF2wTJLyRy4yu6CiihR4RGCeNzeyTCkm8",
                    "takerOrderDirection": "long",
                    "maker": "H6JKgKwUaMmGo9XcynpVqTg8ABcTJVtD3qRmSWRMMpt4",
                    "makerOrderDirection": "short",
                    "symbol": "BTC-PERP"
                },
                {
                    "ts": 1796299333i64,
                    "txSig": "2trRCP58MsoepDsokGrYj1ijXDa6TtV97m12ztQz5BmTbDB9J4dTLqiBCjWbLpPS42ynqyePcfVx7zFPL9PZG413",
                    "txSigIndex": 0,
                    "baseAssetAmountFilled": "1000.000000000",
                    "quoteAssetAmountFilled": "63646.000000",
                    "oraclePrice": "63.959378",
                    "action": "fill",
                    "actionExplanation": "orderFilledWithAmm",
                    "fillRecordId": "44874",
                    "taker": "",
                    "takerOrderDirection": "",
                    "maker": "48bCa1vEDeeGnBHi6FS1T9ZnMCy1AbV7J66QmdAqB3ct",
                    "makerOrderDirection": "short",
                    "symbol": "SOL-PERP"
                },
                {
                    "ts": 1796299880i64,
                    "txSig": "64MqSPmXLB7CUDqnUZfeKTaaYTJmkhwiQsypwq3vYkLRa4XBFAZyEGTrBhwYoU46Rfo8hrGYHw91Fen1pf1mhDsC",
                    "txSigIndex": 2,
                    "baseAssetAmountFilled": "2.000000000",
                    "quoteAssetAmountFilled": "103335.877220",
                    "oraclePrice": "51667.938610",
                    "action": "fill",
                    "actionExplanation": "liquidation",
                    "fillRecordId": "3352",
                    "taker": "HwnzoqnDYfB4trusf8LrTVTyNjBbm3MgDdbptchWHhdT",
                    "takerOrderDirection": "short",
                    "maker": "nepwMRnYubB4pp1MjTp21spAZfTBvt1yDXCL5hf44in",
                    "makerOrderDirection": "long",
                    "symbol": "BTC-PERP"
                },
                {
                    "ts": 1796311357i64,
                    "txSig": "5QfLgF4SAXGH2YniJqxDEdxLPUGWMHqkx5atpPjAsZ4nVj9jy5SfyamS9tz4KRvuEjA2rtJNtDh2xLy81mn31nQw",
                    "txSigIndex": 0,
                    "baseAssetAmountFilled": "0.160000000",
                    "quoteAssetAmountFilled": "10.702355",
                    "oraclePrice": "67.176339",
                    "action": "fill",
                    "actionExplanation": "orderFilledWithAmm",
                    "fillRecordId": "44906",
                    "taker": "FKysaA1yxUNDeQYwzrsTCVHAJwm5rcDUaxpGEhXUUirW",
                    "takerOrderDirection": "short",
                    "maker": "",
                    "makerOrderDirection": "",
                    "symbol": "SOL-PERP"
                }
            ]
        });

        let mut seen = SeenRing::new(128);
        let evs = parse_drift_trades(&trades_body, "BTC", CAPTURE_MIN_USD, &mut seen);
        assert_eq!(evs.len(), 3, "tiny $10.70 fill must be filtered out");

        // Regular taker long fill.
        assert_eq!(evs[0].id, "drift:BTC:3345");
        assert_eq!(evs[0].venue, "drift-perp");
        assert_eq!(evs[0].market, "drift-perp:BTCUSD");
        assert_eq!(evs[0].kind, "print");
        assert_eq!(evs[0].side, "buy");
        assert_eq!(evs[0].wallet.as_deref(), Some("9q2vvRqdLpERF2wTJLyRy4yu6CiihR4RGCeNzeyTCkm8"));
        assert_eq!(evs[0].label.as_deref(), Some("Drift whale buy · 9q2v…Ckm8"));

        // AMM fill with empty taker => falls back cleanly to maker wallet & direction.
        assert_eq!(evs[1].id, "drift:SOL:44874");
        assert_eq!(evs[1].coin, "SOL");
        assert_eq!(evs[1].market, "drift-perp:SOLUSD");
        assert_eq!(evs[1].side, "sell");
        assert_eq!(evs[1].wallet.as_deref(), Some("48bCa1vEDeeGnBHi6FS1T9ZnMCy1AbV7J66QmdAqB3ct"));

        // Trade-stream liquidation.
        assert_eq!(evs[2].id, "drift:BTC:3352");
        assert_eq!(evs[2].kind, "liquidation");
        assert_eq!(evs[2].side, "sell");
        assert_eq!(evs[2].wallet.as_deref(), Some("HwnzoqnDYfB4trusf8LrTVTyNjBbm3MgDdbptchWHhdT"));
        assert_eq!(evs[2].label.as_deref(), Some("Drift Long liquidated · Hwnz…HhdT"));

        // `/stats/liquidations` returning the same fillRecordId ("3352") must be deduplicated,
        // while a new ETH short liquidation (positive baseAssetAmount) must be emitted as buy!
        let liqs_body = json!({
            "success": true,
            "records": [
                {
                    "ts": 1796299880i64,
                    "txSig": "64MqSPmXLB7CUDqnUZfeKTaaYTJmkhwiQsypwq3vYkLRa4XBFAZyEGTrBhwYoU46Rfo8hrGYHw91Fen1pf1mhDsC",
                    "txSigIndex": 3,
                    "liquidationType": "liquidatePerp",
                    "user": "HwnzoqnDYfB4trusf8LrTVTyNjBbm3MgDdbptchWHhdT",
                    "liquidatePerp_marketIndex": 1,
                    "liquidatePerp_oraclePrice": "51667.938610",
                    "liquidatePerp_baseAssetAmount": "-2.000000000",
                    "liquidatePerp_quoteAssetAmount": "103335.877220",
                    "liquidatePerp_fillRecordId": "3352"
                },
                {
                    "ts": 1796300059i64,
                    "txSig": "3uFgiJosxr6CH6uvmEfR34yQsK49z75WRAgYAFfCc4a8G88xCUuQo76tPVxn4FaXr5FuFow2bpH9vn6nM1MLpvoW",
                    "txSigIndex": 2,
                    "liquidationType": "liquidateSpot",
                    "user": "FvgYM5DSy16EiQ9AXgr2BgmdCSYGSkyrZvUEW7z4gwSo"
                },
                {
                    "ts": 1796300100i64,
                    "txSig": "EthShortLiqTxSig11111111111111111111111111111111111111111111111111111111111111111111111",
                    "txSigIndex": 1,
                    "liquidationType": "liquidatePerp",
                    "user": "FMwsA6peMyCjngxFHDDjxWT1k4SkqCkCWcEttgn5M9MC",
                    "liquidatePerp_marketIndex": 2,
                    "liquidatePerp_oraclePrice": "1600.00",
                    "liquidatePerp_baseAssetAmount": "50.000000000",
                    "liquidatePerp_quoteAssetAmount": "80000.000000",
                    "liquidatePerp_fillRecordId": "9105"
                }
            ]
        });

        let liq_evs = parse_drift_liquidations(&liqs_body, CAPTURE_MIN_USD, &mut seen);
        assert_eq!(liq_evs.len(), 1, "dup fill 3352 and liquidateSpot must be skipped");
        assert_eq!(liq_evs[0].id, "drift:ETH:9105");
        assert_eq!(liq_evs[0].coin, "ETH");
        assert_eq!(liq_evs[0].market, "drift-perp:ETHUSD");
        assert_eq!(liq_evs[0].kind, "liquidation");
        assert_eq!(liq_evs[0].side, "buy", "positive base delta means short liquidated => buy");
        assert_eq!(liq_evs[0].wallet.as_deref(), Some("FMwsA6peMyCjngxFHDDjxWT1k4SkqCkCWcEttgn5M9MC"));
        assert_eq!(liq_evs[0].label.as_deref(), Some("Drift Short liquidated · FMws…M9MC"));
    }

    #[test]
    fn decode_json_bytes_handles_plain_and_gzip() {
        let raw = br#"{"success":true,"records":[{"ts":1796311357}]}"#;
        let plain = decode_json_bytes(raw).expect("plain json");
        assert_eq!(plain["success"], true);

        let mut enc = GzEncoder::new(Vec::new(), Compression::default());
        enc.write_all(raw).unwrap();
        let gz = enc.finish().unwrap();
        let decoded = decode_json_bytes(&gz).expect("gzip json");
        assert_eq!(decoded, plain);
    }

    #[test]
    fn seen_ring_evicts_oldest_at_capacity() {
        let mut ring = SeenRing::new(2);
        assert!(ring.insert("a".into()));
        assert!(!ring.insert("a".into()));
        assert!(ring.insert("b".into()));
        assert_eq!(ring.len(), 2);
        assert!(ring.insert("c".into()));
        assert_eq!(ring.len(), 2);
        // "a" was evicted so it can be inserted again, while "b" and "c" remain.
        assert!(!ring.insert("c".into()));
        assert!(ring.insert("a".into()));
    }
}
