//! Multi-venue perpetual funding rate & mark/index premium aggregator.
//!
//! Fetches keyless public funding history concurrently across Hyperliquid,
//! Binance, Bybit, OKX, Bitget, and Deribit, normalizes every rate to an
//! 8-hour equivalent (so Hyperliquid & Deribit hourly rates align cleanly with
//! 8h venues, matching LiquidityMapperFast's `funding.ts`), computes a
//! timestamp-aligned composite mean, and caches pre-compressed answers for
//! 120 seconds with singleflight deduplication per coin.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Duration;

use axum::http::HeaderMap;
use axum::response::Response;
use serde::Serialize;
use serde_json::Value;

use crate::api::{ApiError, ApiResult};
use crate::dns::Doh;
use crate::liquidations::{now_ms, Answer};

const CACHE_TTL: Duration = Duration::from_secs(120);
const MAX_CACHE_KEYS: usize = 64;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(8);
const MAX_POINTS: usize = 200;
const HOUR_MS: i64 = 3_600_000;

/// One normalized funding observation (oldest-first).
/// `rate8h` is decimal per 8 hours (e.g., `0.0001` = `0.01% / 8h`).
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FundingPoint {
    pub at: i64,
    pub rate8h: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub premium8h: Option<f64>,
}

/// Timestamp-aligned cross-venue average funding point.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FundingCompositePoint {
    pub at: i64,
    pub rate8h: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub premium8h: Option<f64>,
    pub venues: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FundingVenueSeries {
    pub id: &'static str,
    pub label: &'static str,
    /// Native settlement cadence in hours (1, 4, or 8).
    pub interval_hours: u8,
    pub ok: bool,
    pub error: Option<String>,
    pub latest: Option<FundingPoint>,
    pub points: Vec<FundingPoint>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FundingResponse {
    pub coin: String,
    pub now: i64,
    /// Standard base interest rate per 8h (`0.0001` = 0.01%).
    pub base_rate8h: f64,
    /// Premium clamp band around base rate (`[-0.0004, +0.0006]`).
    pub clamp_band: [f64; 2],
    pub venues: Vec<FundingVenueSeries>,
    pub composite: Vec<FundingCompositePoint>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FundingVenueBrief {
    pub id: &'static str,
    pub rate8h: f64,
}

/// Compact cross-venue funding snapshot for AI confluence scoring, `/api/whales/brief`, MCP, and Telegram.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FundingSummary {
    /// Mean latest 8h-normalized funding rate across all responding venues (decimal, e.g. `0.0001` = `+0.01% / 8h`).
    pub rate8h: f64,
    /// Annualized percentage (`rate8h * 3 * 365 * 100`).
    pub annualized_pct: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub premium8h: Option<f64>,
    pub venues: usize,
    /// `"crowded_long" | "elevated_long" | "neutral" | "elevated_short" | "crowded_short"`
    pub regime: &'static str,
    pub per_venue: Vec<FundingVenueBrief>,
}

/// Classify 8h-normalized perpetual funding rate into positioning regimes.
pub fn classify_funding_regime(rate8h: f64) -> &'static str {
    if rate8h >= 0.0005 {
        "crowded_long"
    } else if rate8h >= 0.00025 {
        "elevated_long"
    } else if rate8h <= -0.0003 {
        "crowded_short"
    } else if rate8h <= -0.0001 {
        "elevated_short"
    } else {
        "neutral"
    }
}

/// Distill a full `FundingResponse` into a live cross-venue `FundingSummary` using each
/// responding venue's latest 8h-normalized observation (avoiding 1h-vs-8h settlement skew).
pub fn summarize_funding(resp: &FundingResponse) -> Option<FundingSummary> {
    let mut sum_r = 0.0;
    let mut n = 0usize;
    let mut sum_p = 0.0;
    let mut np = 0usize;
    let mut per_venue = Vec::new();
    for v in &resp.venues {
        if !v.ok {
            continue;
        }
        let Some(latest) = &v.latest else { continue };
        if !latest.rate8h.is_finite() {
            continue;
        }
        sum_r += latest.rate8h;
        n += 1;
        per_venue.push(FundingVenueBrief { id: v.id, rate8h: latest.rate8h });
        if let Some(p) = latest.premium8h.filter(|x| x.is_finite()) {
            sum_p += p;
            np += 1;
        }
    }
    if n == 0 {
        return None;
    }
    let rate8h = sum_r / (n as f64);
    Some(FundingSummary {
        rate8h,
        annualized_pct: rate8h * 3.0 * 365.0 * 100.0,
        premium8h: (np > 0).then(|| sum_p / (np as f64)),
        venues: n,
        regime: classify_funding_regime(rate8h),
        per_venue,
    })
}

pub struct Funding {
    http: reqwest::Client,
    cache: tokio::sync::Mutex<HashMap<String, Answer>>,
    summary_cache: tokio::sync::Mutex<HashMap<String, (std::time::Instant, FundingSummary)>>,
    inflight: tokio::sync::Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

impl Funding {
    pub fn new(doh: Arc<Doh>) -> Arc<Self> {
        let http = reqwest::Client::builder()
            .dns_resolver(doh.resolver())
            .timeout(REQUEST_TIMEOUT)
            .user_agent("tradoor/1.0")
            .build()
            .expect("building funding HTTP client");
        Arc::new(Self {
            http,
            cache: tokio::sync::Mutex::new(HashMap::new()),
            summary_cache: tokio::sync::Mutex::new(HashMap::new()),
            inflight: tokio::sync::Mutex::new(HashMap::new()),
        })
    }

    /// Return a fresh cached funding summary without performing network I/O (used by fast multi-coin scans).
    pub async fn cached_summary(&self, coin: &str) -> Option<FundingSummary> {
        let cache = self.summary_cache.lock().await;
        cache.get(coin).filter(|(at, _)| at.elapsed() < CACHE_TTL).map(|(_, s)| s.clone())
    }

    /// Return the latest cross-venue funding summary for `coin`, using the shared 120s cache
    /// and singleflight deduplication so chart & AI/MCP callers never double-fetch.
    pub async fn latest_summary(&self, coin: &str, catalog: &crate::catalog::Catalog) -> Option<FundingSummary> {
        if !is_valid_coin(coin) || !catalog.lists_coin(coin).await {
            return None;
        }
        if let Some(s) = self.cached_summary(coin).await {
            return Some(s);
        }
        let (_, summary) = self.fetch_and_cache(coin).await.ok()?;
        summary
    }

    pub async fn fetch_cached(
        &self,
        coin: &str,
        catalog: &crate::catalog::Catalog,
        headers: &HeaderMap,
    ) -> ApiResult<Response> {
        if !is_valid_coin(coin) {
            return Err(ApiError::bad_request("coin must be 1 to 20 uppercase letters or digits, like BTC"));
        }
        if !catalog.lists_coin(coin).await {
            return Err(ApiError::bad_request(format!("unlisted coin: {coin}")));
        }

        if let Some(hit) = self.get_fresh(coin).await {
            return Ok(hit.send(headers));
        }
        let (answer, _) = self.fetch_and_cache(coin).await?;
        Ok(answer.send(headers))
    }

    async fn fetch_and_cache(&self, coin: &str) -> ApiResult<(Answer, Option<FundingSummary>)> {
        let key = coin.to_string();
        let gate = self.key_lock(&key).await;
        let _guard = gate.lock().await;
        if let Some(hit) = self.get_fresh(&key).await {
            let summary = self.cached_summary(&key).await;
            return Ok((hit, summary));
        }

        let now = now_ms();
        let (hl, binance, bybit, okx, bitget, deribit) = tokio::join!(
            fetch_hyperliquid(&self.http, coin, now),
            fetch_binance(&self.http, coin),
            fetch_bybit(&self.http, coin),
            fetch_okx(&self.http, coin),
            fetch_bitget(&self.http, coin),
            fetch_deribit(&self.http, coin, now),
        );

        let payload = assemble_response(coin, now, vec![hl, binance, bybit, okx, bitget, deribit]);
        let summary = summarize_funding(&payload);
        let bytes = serde_json::to_vec(&payload).map_err(|e| anyhow::anyhow!("serializing funding response: {e}"))?;
        let answer = Answer::new(bytes);

        {
            let mut cache = self.cache.lock().await;
            if cache.len() >= MAX_CACHE_KEYS {
                cache.retain(|_, v| v.at.elapsed() < CACHE_TTL);
                if cache.len() >= MAX_CACHE_KEYS {
                    if let Some(oldest) = cache.iter().min_by_key(|(_, v)| v.at).map(|(k, _)| k.clone()) {
                        cache.remove(&oldest);
                    }
                }
            }
            cache.insert(key.clone(), answer.clone());
        }
        if let Some(ref s) = summary {
            let mut sc = self.summary_cache.lock().await;
            if sc.len() >= MAX_CACHE_KEYS {
                sc.retain(|_, (at, _)| at.elapsed() < CACHE_TTL);
            }
            sc.insert(key, (std::time::Instant::now(), s.clone()));
        }

        Ok((answer, summary))
    }

    async fn get_fresh(&self, key: &str) -> Option<Answer> {
        let cache = self.cache.lock().await;
        cache.get(key).filter(|a| a.at.elapsed() < CACHE_TTL).cloned()
    }

    async fn key_lock(&self, key: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut map = self.inflight.lock().await;
        if map.len() > MAX_CACHE_KEYS {
            map.retain(|_, lock| Arc::strong_count(lock) > 1);
        }
        map.entry(key.to_string()).or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))).clone()
    }
}

fn is_valid_coin(coin: &str) -> bool {
    (1..=20).contains(&coin.len()) && coin.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
}

fn parse_f64(v: &Value) -> Option<f64> {
    v.as_f64()
        .or_else(|| v.as_str().and_then(|s| s.trim().parse::<f64>().ok()))
        .filter(|x| x.is_finite())
}

fn parse_i64(v: &Value) -> Option<i64> {
    v.as_i64()
        .or_else(|| v.as_u64().and_then(|u| i64::try_from(u).ok()))
        .or_else(|| v.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
}

/// Infer native settlement interval (hours) from consecutive timestamps, defaulting to `default_hours`.
pub fn infer_interval_hours(points: &[(i64, f64)], default_hours: u8) -> u8 {
    if points.len() < 2 {
        return default_hours;
    }
    let mut diffs: Vec<i64> = points
        .windows(2)
        .map(|w| w[1].0 - w[0].0)
        .filter(|&d| d >= HOUR_MS / 2 && d <= 24 * HOUR_MS)
        .collect();
    if diffs.is_empty() {
        return default_hours;
    }
    diffs.sort_unstable();
    let median = diffs[diffs.len() / 2];
    let hours = ((median as f64) / (HOUR_MS as f64)).round() as i64;
    match hours {
        1 => 1,
        2 => 2,
        4 => 4,
        8 => 8,
        _ => default_hours,
    }
}

/// Scale a raw per-interval funding rate into its 8-hour equivalent.
pub fn normalize_to_8h(raw_rate: f64, interval_hours: u8) -> f64 {
    let h = f64::from(interval_hours.max(1));
    raw_rate * (8.0 / h)
}

fn dedupe_and_cap(mut pts: Vec<FundingPoint>) -> Vec<FundingPoint> {
    pts.sort_by_key(|p| p.at);
    pts.dedup_by_key(|p| p.at);
    if pts.len() > MAX_POINTS {
        let drop_n = pts.len() - MAX_POINTS;
        pts.drain(..drop_n);
    }
    pts
}

fn err_series(id: &'static str, label: &'static str, interval_hours: u8, msg: String) -> FundingVenueSeries {
    FundingVenueSeries {
        id,
        label,
        interval_hours,
        ok: false,
        error: Some(msg),
        latest: None,
        points: Vec::new(),
    }
}

async fn read_json(res: reqwest::Response) -> Result<Value, String> {
    let bytes = res.bytes().await.map_err(|e| e.to_string())?;
    serde_json::from_slice(&bytes).map_err(|e| e.to_string())
}

async fn fetch_hyperliquid(http: &reqwest::Client, coin: &str, now: i64) -> FundingVenueSeries {
    let start_time = now - 7 * 24 * HOUR_MS;
    let body = serde_json::json!({
        "type": "fundingHistory",
        "coin": coin,
        "startTime": start_time,
    })
    .to_string();
    let res = match http
        .post("https://api.hyperliquid.xyz/info")
        .header(axum::http::header::CONTENT_TYPE, "application/json")
        .body(body)
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => return err_series("hyperliquid", "Hyperliquid", 1, e.to_string()),
    };
    let val: Value = match read_json(res).await {
        Ok(v) => v,
        Err(e) => return err_series("hyperliquid", "Hyperliquid", 1, e),
    };
    let Some(arr) = val.as_array() else {
        return err_series("hyperliquid", "Hyperliquid", 1, "unexpected payload".into());
    };
    let pts = dedupe_and_cap(
        arr.iter()
            .filter_map(|item| {
                let at = parse_i64(&item["time"])?;
                let raw = parse_f64(&item["fundingRate"])?;
                let prem = parse_f64(&item["premium"]).map(|p| p * 8.0);
                Some(FundingPoint { at, rate8h: normalize_to_8h(raw, 1), premium8h: prem })
            })
            .collect(),
    );
    let latest = pts.last().cloned();
    FundingVenueSeries { id: "hyperliquid", label: "Hyperliquid", interval_hours: 1, ok: !pts.is_empty(), error: None, latest, points: pts }
}

async fn fetch_binance(http: &reqwest::Client, coin: &str) -> FundingVenueSeries {
    let symbol = format!("{coin}USDT");
    let url = format!("https://fapi.binance.com/fapi/v1/fundingRate?symbol={symbol}&limit=100");
    let res = match http.get(&url).send().await {
        Ok(r) => r,
        Err(e) => return err_series("binance", "Binance", 8, e.to_string()),
    };
    let val: Value = match read_json(res).await {
        Ok(v) => v,
        Err(e) => return err_series("binance", "Binance", 8, e),
    };
    let Some(arr) = val.as_array() else {
        return err_series("binance", "Binance", 8, "unlisted".into());
    };
    let mut raw_pts: Vec<(i64, f64)> = arr
        .iter()
        .filter_map(|item| Some((parse_i64(&item["fundingTime"])?, parse_f64(&item["fundingRate"])?)))
        .collect();
    raw_pts.sort_by_key(|p| p.0);
    let ih = infer_interval_hours(&raw_pts, 8);
    let pts = dedupe_and_cap(
        raw_pts
            .into_iter()
            .map(|(at, r)| FundingPoint { at, rate8h: normalize_to_8h(r, ih), premium8h: None })
            .collect(),
    );
    let latest = pts.last().cloned();
    FundingVenueSeries { id: "binance", label: "Binance", interval_hours: ih, ok: !pts.is_empty(), error: None, latest, points: pts }
}

async fn fetch_bybit(http: &reqwest::Client, coin: &str) -> FundingVenueSeries {
    let symbol = format!("{coin}USDT");
    let url = format!("https://api.bybit.com/v5/market/funding/history?category=linear&symbol={symbol}&limit=100");
    let res = match http.get(&url).send().await {
        Ok(r) => r,
        Err(e) => return err_series("bybit", "Bybit", 8, e.to_string()),
    };
    let val: Value = match read_json(res).await {
        Ok(v) => v,
        Err(e) => return err_series("bybit", "Bybit", 8, e),
    };
    let Some(arr) = val.pointer("/result/list").and_then(Value::as_array) else {
        return err_series("bybit", "Bybit", 8, "unlisted".into());
    };
    let mut raw_pts: Vec<(i64, f64)> = arr
        .iter()
        .filter_map(|item| Some((parse_i64(&item["fundingRateTimestamp"])?, parse_f64(&item["fundingRate"])?)))
        .collect();
    raw_pts.sort_by_key(|p| p.0);
    let ih = infer_interval_hours(&raw_pts, 8);
    let pts = dedupe_and_cap(
        raw_pts
            .into_iter()
            .map(|(at, r)| FundingPoint { at, rate8h: normalize_to_8h(r, ih), premium8h: None })
            .collect(),
    );
    let latest = pts.last().cloned();
    FundingVenueSeries { id: "bybit", label: "Bybit", interval_hours: ih, ok: !pts.is_empty(), error: None, latest, points: pts }
}

async fn fetch_okx(http: &reqwest::Client, coin: &str) -> FundingVenueSeries {
    let inst = format!("{coin}-USDT-SWAP");
    let url = format!("https://www.okx.com/api/v5/public/funding-rate-history?instId={inst}&limit=100");
    let res = match http.get(&url).send().await {
        Ok(r) => r,
        Err(e) => return err_series("okx", "OKX", 8, e.to_string()),
    };
    let val: Value = match read_json(res).await {
        Ok(v) => v,
        Err(e) => return err_series("okx", "OKX", 8, e),
    };
    let Some(arr) = val.get("data").and_then(Value::as_array) else {
        return err_series("okx", "OKX", 8, "unlisted".into());
    };
    let mut raw_pts: Vec<(i64, f64)> = arr
        .iter()
        .filter_map(|item| {
            let at = parse_i64(&item["fundingTime"])?;
            let r = parse_f64(&item["realizedRate"]).or_else(|| parse_f64(&item["fundingRate"]))?;
            Some((at, r))
        })
        .collect();
    raw_pts.sort_by_key(|p| p.0);
    let ih = infer_interval_hours(&raw_pts, 8);
    let pts = dedupe_and_cap(
        raw_pts
            .into_iter()
            .map(|(at, r)| FundingPoint { at, rate8h: normalize_to_8h(r, ih), premium8h: None })
            .collect(),
    );
    let latest = pts.last().cloned();
    FundingVenueSeries { id: "okx", label: "OKX", interval_hours: ih, ok: !pts.is_empty(), error: None, latest, points: pts }
}

async fn fetch_bitget(http: &reqwest::Client, coin: &str) -> FundingVenueSeries {
    let symbol = format!("{coin}USDT");
    let url = format!("https://api.bitget.com/api/v2/mix/market/history-fund-rate?symbol={symbol}&productType=USDT-FUTURES&pageSize=100");
    let res = match http.get(&url).send().await {
        Ok(r) => r,
        Err(e) => return err_series("bitget", "Bitget", 8, e.to_string()),
    };
    let val: Value = match read_json(res).await {
        Ok(v) => v,
        Err(e) => return err_series("bitget", "Bitget", 8, e),
    };
    let Some(arr) = val.get("data").and_then(Value::as_array) else {
        return err_series("bitget", "Bitget", 8, "unlisted".into());
    };
    let mut raw_pts: Vec<(i64, f64)> = arr
        .iter()
        .filter_map(|item| Some((parse_i64(&item["fundingTime"])?, parse_f64(&item["fundingRate"])?)))
        .collect();
    raw_pts.sort_by_key(|p| p.0);
    let ih = infer_interval_hours(&raw_pts, 8);
    let pts = dedupe_and_cap(
        raw_pts
            .into_iter()
            .map(|(at, r)| FundingPoint { at, rate8h: normalize_to_8h(r, ih), premium8h: None })
            .collect(),
    );
    let latest = pts.last().cloned();
    FundingVenueSeries { id: "bitget", label: "Bitget", interval_hours: ih, ok: !pts.is_empty(), error: None, latest, points: pts }
}

async fn fetch_deribit(http: &reqwest::Client, coin: &str, now: i64) -> FundingVenueSeries {
    if !matches!(coin, "BTC" | "ETH" | "SOL" | "XRP" | "MATIC" | "BNB" | "PAXG") {
        return err_series("deribit", "Deribit", 1, "unlisted".into());
    }
    let inst = format!("{coin}-PERPETUAL");
    let start = now - 7 * 24 * HOUR_MS;
    let url = format!(
        "https://www.deribit.com/api/v2/public/get_funding_rate_history?instrument_name={inst}&start_timestamp={start}&end_timestamp={now}"
    );
    let res = match http.get(&url).send().await {
        Ok(r) => r,
        Err(e) => return err_series("deribit", "Deribit", 1, e.to_string()),
    };
    let val: Value = match read_json(res).await {
        Ok(v) => v,
        Err(e) => return err_series("deribit", "Deribit", 1, e),
    };
    let Some(arr) = val.get("result").and_then(Value::as_array) else {
        return err_series("deribit", "Deribit", 1, "unlisted".into());
    };
    let pts = dedupe_and_cap(
        arr.iter()
            .filter_map(|item| {
                let at = parse_i64(&item["timestamp"])?;
                let raw = parse_f64(&item["interest_1h"])?;
                Some(FundingPoint { at, rate8h: normalize_to_8h(raw, 1), premium8h: None })
            })
            .collect(),
    );
    let latest = pts.last().cloned();
    FundingVenueSeries { id: "deribit", label: "Deribit", interval_hours: 1, ok: !pts.is_empty(), error: None, latest, points: pts }
}

/// Assemble normalized multi-venue response with hour-aligned composite averages.
pub fn assemble_response(coin: &str, now: i64, venues: Vec<FundingVenueSeries>) -> FundingResponse {
    // Group observations by rounded hour so 1h and 8h venues align cleanly on shared timestamps.
    let mut by_hour: BTreeMap<i64, (f64, usize, f64, usize)> = BTreeMap::new();
    for v in &venues {
        if !v.ok {
            continue;
        }
        for p in &v.points {
            let bucket = ((p.at + HOUR_MS / 2) / HOUR_MS) * HOUR_MS;
            let e = by_hour.entry(bucket).or_insert((0.0, 0, 0.0, 0));
            e.0 += p.rate8h;
            e.1 += 1;
            if let Some(prem) = p.premium8h {
                e.2 += prem;
                e.3 += 1;
            }
        }
    }
    let mut composite: Vec<FundingCompositePoint> = by_hour
        .into_iter()
        .filter(|(_, (_, n, _, _))| *n > 0)
        .map(|(at, (sum_r, n, sum_p, np))| FundingCompositePoint {
            at,
            rate8h: sum_r / (n as f64),
            premium8h: (np > 0).then(|| sum_p / (np as f64)),
            venues: n,
        })
        .collect();
    if composite.len() > MAX_POINTS {
        let drop_n = composite.len() - MAX_POINTS;
        composite.drain(..drop_n);
    }

    FundingResponse {
        coin: coin.to_string(),
        now,
        base_rate8h: 0.0001,
        clamp_band: [-0.0004, 0.0006],
        venues,
        composite,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const EIGHT_HOURS_MS: i64 = 8 * HOUR_MS;

    #[test]
    fn funding_8h_normalization_and_interval_inference() {
        assert!((normalize_to_8h(0.0000125, 1) - 0.0001).abs() < 1e-12);
        assert!((normalize_to_8h(0.00005, 4) - 0.0001).abs() < 1e-12);
        assert!((normalize_to_8h(0.0001, 8) - 0.0001).abs() < 1e-12);

        let pts_4h = vec![(0, 0.0001), (4 * HOUR_MS, 0.0001), (8 * HOUR_MS, 0.0001)];
        assert_eq!(infer_interval_hours(&pts_4h, 8), 4);
        let pts_8h = vec![(0, 0.0001), (EIGHT_HOURS_MS, 0.0001)];
        assert_eq!(infer_interval_hours(&pts_8h, 1), 8);
    }

    #[test]
    fn assemble_response_builds_hour_aligned_composite() {
        let t0 = 1_700_000_000_000i64 - (1_700_000_000_000i64 % EIGHT_HOURS_MS);
        let v1 = FundingVenueSeries {
            id: "hyperliquid",
            label: "Hyperliquid",
            interval_hours: 1,
            ok: true,
            error: None,
            latest: Some(FundingPoint { at: t0, rate8h: 0.0002, premium8h: Some(0.0003) }),
            points: vec![FundingPoint { at: t0, rate8h: 0.0002, premium8h: Some(0.0003) }],
        };
        let v2 = FundingVenueSeries {
            id: "binance",
            label: "Binance",
            interval_hours: 8,
            ok: true,
            error: None,
            latest: Some(FundingPoint { at: t0 + 120, rate8h: 0.0004, premium8h: None }),
            points: vec![FundingPoint { at: t0 + 120, rate8h: 0.0004, premium8h: None }],
        };
        let resp = assemble_response("BTC", t0 + 1_000, vec![v1, v2]);
        assert_eq!(resp.composite.len(), 1);
        assert_eq!(resp.composite[0].venues, 2);
        assert!((resp.composite[0].rate8h - 0.0003).abs() < 1e-12);
        assert!((resp.composite[0].premium8h.unwrap() - 0.0003).abs() < 1e-12);

        let summary = summarize_funding(&resp).expect("summary");
        assert_eq!(summary.venues, 2);
        assert!((summary.rate8h - 0.0003).abs() < 1e-12);
        assert_eq!(summary.regime, "elevated_long");
        assert_eq!(classify_funding_regime(0.00055), "crowded_long");
        assert_eq!(classify_funding_regime(-0.00035), "crowded_short");
        assert_eq!(classify_funding_regime(0.0001), "neutral");
    }
}
