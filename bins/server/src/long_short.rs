//! Long/Short Account Ratio aggregated across OKX, Bybit, Bitget, and Binance Futures.
//!
//! Fetches public keyless REST endpoints concurrently through the server's DoH
//! resolver, normalizes each exchange into oldest-first points (tagging each
//! venue with its exact scope: `"top_trader"` vs `"all_accounts"`), computes a
//! consistent-venue timestamp-aligned composite mean, and caches pre-compressed
//! responses (`crate::liquidations::Answer`) for 60 seconds (bounded to 64 keys)
//! with singleflight deduplication per `(coin, period)` so clients never hammer
//! upstream exchanges.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Duration;

use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use serde::Serialize;
use serde_json::Value;

use crate::api::{ApiError, ApiResult};
use crate::dns::Doh;
use crate::liquidations::{now_ms, Answer};

/// How long one `(coin, period)` snapshot stays fresh in memory.
const CACHE_TTL: Duration = Duration::from_secs(60);
/// Upper bound on cached `(coin, period)` entries.
const MAX_CACHE_KEYS: usize = 64;
/// Upstream HTTP timeout per venue request.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(8);
/// Maximum number of points kept per venue series (oldest-first).
const MAX_POINTS: usize = 100;

/// Venue ratio scope tags returned in the JSON payload.
const SCOPE_TOP_TRADER: &str = "top_trader";
const SCOPE_ALL_ACCOUNTS: &str = "all_accounts";

/// Supported canonical periods for `GET /api/long-short`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Period {
    M5,
    M15,
    H1,
    H4,
    D1,
}

impl Period {
    fn parse(s: &str) -> Option<Self> {
        match s {
            "5m" => Some(Self::M5),
            "15m" => Some(Self::M15),
            "1h" => Some(Self::H1),
            "4h" => Some(Self::H4),
            "1d" => Some(Self::D1),
            _ => None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::M5 => "5m",
            Self::M15 => "15m",
            Self::H1 => "1h",
            Self::H4 => "4h",
            Self::D1 => "1d",
        }
    }

    fn step_ms(self) -> i64 {
        match self {
            Self::M5 => 5 * 60_000,
            Self::M15 => 15 * 60_000,
            Self::H1 => 3_600_000,
            Self::H4 => 4 * 3_600_000,
            Self::D1 => 86_400_000,
        }
    }

    /// OKX `long-short-account-ratio-contract-top-trader` period token.
    /// `1Dutc` aligns daily buckets to 00:00 UTC alongside Bybit, Bitget, and Binance.
    fn okx_top(self) -> &'static str {
        match self {
            Self::M5 => "5m",
            Self::M15 => "15m",
            Self::H1 => "1H",
            Self::H4 => "4H",
            Self::D1 => "1Dutc",
        }
    }

    /// OKX `long-short-account-ratio?ccy=` fallback only accepts `5m`, `1H`, `1D`.
    fn okx_ccy(self) -> &'static str {
        match self {
            Self::M5 | Self::M15 => "5m",
            Self::H1 | Self::H4 => "1H",
            Self::D1 => "1D",
        }
    }

    fn bybit(self) -> &'static str {
        match self {
            Self::M5 => "5min",
            Self::M15 => "15min",
            Self::H1 => "1h",
            Self::H4 => "4h",
            Self::D1 => "1d",
        }
    }

    /// Bitget v2 `account-long-short` requires `1Dutc` for daily buckets.
    fn bitget(self) -> &'static str {
        match self {
            Self::M5 => "5m",
            Self::M15 => "15m",
            Self::H1 => "1h",
            Self::H4 => "4h",
            Self::D1 => "1Dutc",
        }
    }

    fn binance(self) -> &'static str {
        self.as_str()
    }
}

/// One normalized Long/Short ratio point (oldest-first).
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
struct LongShortPoint {
    at: i64,
    long_ratio: f64,
    short_ratio: f64,
    ratio: f64,
}

/// Timestamp-aligned cross-venue mean ratio point.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
struct CompositePoint {
    at: i64,
    long_ratio: f64,
    short_ratio: f64,
    ratio: f64,
    venues: usize,
}

/// One exchange's fetch outcome and normalized series.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
struct VenueSeries {
    id: &'static str,
    label: &'static str,
    pub scope: &'static str,
    ok: bool,
    error: Option<String>,
    latest: Option<LongShortPoint>,
    points: Vec<LongShortPoint>,
}

/// Full response returned by `GET /api/long-short`.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
struct LongShortResponse {
    coin: String,
    period: String,
    now: i64,
    venues: Vec<VenueSeries>,
    composite: Vec<CompositePoint>,
}

/// Server-side cached multi-venue Top-Trader Long/Short ratio fetcher.
pub struct LongShort {
    http: reqwest::Client,
    cache: tokio::sync::Mutex<HashMap<(String, String), Answer>>,
    inflight: tokio::sync::Mutex<HashMap<(String, String), Arc<tokio::sync::Mutex<()>>>>,
}

impl LongShort {
    pub fn new(doh: Arc<Doh>) -> Arc<Self> {
        let http = reqwest::Client::builder()
            .dns_resolver(doh.resolver())
            .timeout(REQUEST_TIMEOUT)
            .user_agent("tradoor/1.0")
            .build()
            .expect("building long-short HTTP client");
        Arc::new(Self {
            http,
            cache: tokio::sync::Mutex::new(HashMap::new()),
            inflight: tokio::sync::Mutex::new(HashMap::new()),
        })
    }

    /// Validates `(coin, period)` against syntax and the live catalog, serves a
    /// cached pre-compressed answer within `CACHE_TTL`, or fetches all 4 exchanges
    /// concurrently on cache miss.
    pub async fn fetch_cached(
        &self,
        coin: &str,
        period: &str,
        catalog: &crate::catalog::Catalog,
        headers: &HeaderMap,
    ) -> ApiResult<Response> {
        if !is_valid_coin(coin) {
            return Err(ApiError::bad_request("coin must be 1 to 20 uppercase letters or digits, like BTC"));
        }
        let Some(p) = Period::parse(period) else {
            return Err(ApiError::bad_request("period must be one of 5m, 15m, 1h, 4h, 1d"));
        };
        if !catalog.lists_coin(coin).await {
            return Err(ApiError::bad_request(format!("unlisted coin: {coin}")));
        }

        let key = (coin.to_string(), p.as_str().to_string());

        // Fast path: serve fresh cached snapshot without blocking other keys.
        if let Some(hit) = self.get_fresh(&key).await {
            return Ok(hit.send(headers));
        }

        // Singleflight per `(coin, period)` key so concurrent misses share one upstream round-trip.
        let gate = self.key_lock(&key).await;
        let _guard = gate.lock().await;

        if let Some(hit) = self.get_fresh(&key).await {
            return Ok(hit.send(headers));
        }

        let (okx, bybit, bitget, binance) = tokio::join!(
            fetch_okx(&self.http, coin, p),
            fetch_bybit(&self.http, coin, p),
            fetch_bitget(&self.http, coin, p),
            fetch_binance(&self.http, coin, p),
        );

        let payload = assemble_response(coin, p, now_ms(), vec![okx, bybit, bitget, binance]);
        let bytes = serde_json::to_vec(&payload).map_err(|e| anyhow::anyhow!("serializing long-short response: {e}"))?;
        let answer = Answer::new(bytes);

        {
            let mut cache = self.cache.lock().await;
            insert_bounded(&mut cache, key, answer.clone(), CACHE_TTL, MAX_CACHE_KEYS);
        }

        Ok(answer.send(headers))
    }

    /// Return the latest composite Long/Short ratio point for `(coin, period)`, reusing
    /// the 60s singleflight cache so brief/MCP callers never amplify upstream requests.
    pub async fn latest_composite(&self, coin: &str, period: &str, catalog: &crate::catalog::Catalog) -> Option<Value> {
        if !is_valid_coin(coin) {
            return None;
        }
        let p = Period::parse(period)?;
        if !catalog.lists_coin(coin).await {
            return None;
        }
        let key = (coin.to_string(), p.as_str().to_string());
        let answer = if let Some(hit) = self.get_fresh(&key).await {
            hit
        } else {
            let gate = self.key_lock(&key).await;
            let _guard = gate.lock().await;
            if let Some(hit) = self.get_fresh(&key).await {
                hit
            } else {
                let (okx, bybit, bitget, binance) = tokio::join!(
                    fetch_okx(&self.http, coin, p),
                    fetch_bybit(&self.http, coin, p),
                    fetch_bitget(&self.http, coin, p),
                    fetch_binance(&self.http, coin, p),
                );
                let payload = assemble_response(coin, p, now_ms(), vec![okx, bybit, bitget, binance]);
                let bytes = serde_json::to_vec(&payload).ok()?;
                let ans = Answer::new(bytes);
                let mut cache = self.cache.lock().await;
                insert_bounded(&mut cache, key, ans.clone(), CACHE_TTL, MAX_CACHE_KEYS);
                ans
            }
        };
        let parsed: Value = serde_json::from_slice(answer.plain_bytes()).ok()?;
        parsed.get("composite")?.as_array()?.last().cloned()
    }

    async fn get_fresh(&self, key: &(String, String)) -> Option<Answer> {
        let cache = self.cache.lock().await;
        cache.get(key).filter(|a| a.at.elapsed() < CACHE_TTL).cloned()
    }

    async fn key_lock(&self, key: &(String, String)) -> Arc<tokio::sync::Mutex<()>> {
        let mut map = self.inflight.lock().await;
        if map.len() > MAX_CACHE_KEYS {
            map.retain(|_, lock| Arc::strong_count(lock) > 1);
        }
        map.entry(key.clone()).or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))).clone()
    }
}

/// Validates a base coin token: 1..=20 uppercase ASCII letters or digits.
fn is_valid_coin(coin: &str) -> bool {
    (1..=20).contains(&coin.len()) && coin.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
}

/// Strips a leading power-of-ten multiplier (`1000PEPE` -> `PEPE`) while keeping
/// coins like `1INCH` intact.
fn strip_multiplier(coin: &str) -> &str {
    let digits = coin.bytes().take_while(u8::is_ascii_digit).count();
    let (prefix, rest) = coin.split_at(digits);
    if prefix.len() >= 3 && prefix.starts_with('1') && prefix[1..].bytes().all(|b| b == b'0') && !rest.is_empty() {
        rest
    } else {
        coin
    }
}

fn insert_bounded(cache: &mut HashMap<(String, String), Answer>, key: (String, String), value: Answer, ttl: Duration, max_keys: usize) {
    cache.retain(|_, v| v.at.elapsed() < ttl);
    if !cache.contains_key(&key) && cache.len() >= max_keys {
        if let Some(oldest_key) = cache.iter().min_by_key(|(_, v)| v.at).map(|(k, _)| k.clone()) {
            cache.remove(&oldest_key);
        }
    }
    cache.insert(key, value);
}

fn assemble_response(coin: &str, period: Period, now: i64, venues: Vec<VenueSeries>) -> LongShortResponse {
    let composite = build_composite(&venues, period.step_ms());
    LongShortResponse {
        coin: coin.to_string(),
        period: period.as_str().to_string(),
        now,
        venues,
        composite,
    }
}

// ---------------------------------------------------------------- HTTP fetchers

async fn fetch_json(http: &reqwest::Client, url: &str) -> Result<Value, String> {
    let res = http.get(url).send().await.map_err(|e| {
        if e.is_timeout() {
            "request timed out".to_string()
        } else {
            format!("network error: {e}")
        }
    })?;
    let status = res.status();
    if !status.is_success() {
        return Err(describe_http_error(status));
    }
    let body = res.text().await.map_err(|e| format!("reading body: {e}"))?;
    serde_json::from_str::<Value>(&body).map_err(|e| format!("invalid JSON: {e}"))
}

fn describe_http_error(status: StatusCode) -> String {
    match status.as_u16() {
        451 => "geoblocked (HTTP 451)".to_string(),
        403 => "geoblocked / forbidden (HTTP 403)".to_string(),
        429 => "rate limited (HTTP 429)".to_string(),
        code => format!("HTTP {code}"),
    }
}

fn venue_result(
    id: &'static str,
    label: &'static str,
    scope: &'static str,
    res: Result<Vec<LongShortPoint>, String>,
) -> VenueSeries {
    match res {
        Ok(points) if !points.is_empty() => VenueSeries {
            id,
            label,
            scope,
            ok: true,
            error: None,
            latest: points.last().cloned(),
            points,
        },
        Ok(_) => VenueSeries {
            id,
            label,
            scope,
            ok: false,
            error: Some("no data for symbol".to_string()),
            latest: None,
            points: Vec::new(),
        },
        Err(err) => VenueSeries {
            id,
            label,
            scope,
            ok: false,
            error: Some(err),
            latest: None,
            points: Vec::new(),
        },
    }
}

async fn fetch_okx(http: &reqwest::Client, coin: &str, period: Period) -> VenueSeries {
    let okx_coin = strip_multiplier(coin);
    let primary_url = format!(
        "https://www.okx.com/api/v5/rubik/stat/contracts/long-short-account-ratio-contract-top-trader?instId={okx_coin}-USDT-SWAP&period={}",
        period.okx_top()
    );
    let primary = match fetch_json(http, &primary_url).await {
        Ok(v) => parse_okx(&v),
        Err(e) => Err(e),
    };
    if let Ok(points) = &primary {
        if !points.is_empty() {
            return venue_result("okx", "OKX", SCOPE_TOP_TRADER, Ok(points.clone()));
        }
    }

    // Fallback to OKX currency-level account ratio when contract top-trader returns empty.
    let fallback_url = format!(
        "https://www.okx.com/api/v5/rubik/stat/contracts/long-short-account-ratio?ccy={okx_coin}&period={}",
        period.okx_ccy()
    );
    let fallback = match fetch_json(http, &fallback_url).await {
        Ok(v) => parse_okx(&v).map(|pts| downsample_for_period(pts, period)),
        Err(e) => Err(e),
    };
    match fallback {
        Ok(points) if !points.is_empty() => venue_result("okx", "OKX", SCOPE_ALL_ACCOUNTS, Ok(points)),
        Err(fb_err) => match primary {
            Err(prim_err) => venue_result("okx", "OKX", SCOPE_TOP_TRADER, Err(prim_err)),
            Ok(_) => venue_result("okx", "OKX", SCOPE_ALL_ACCOUNTS, Err(fb_err)),
        },
        Ok(_) => venue_result("okx", "OKX", SCOPE_TOP_TRADER, primary),
    }
}

async fn fetch_bybit(http: &reqwest::Client, coin: &str, period: Period) -> VenueSeries {
    let url = format!(
        "https://api.bybit.com/v5/market/account-ratio?category=linear&symbol={coin}USDT&period={}&limit={MAX_POINTS}",
        period.bybit()
    );
    let res = match fetch_json(http, &url).await {
        Ok(v) => parse_bybit(&v),
        Err(e) => Err(e),
    };
    venue_result("bybit", "Bybit", SCOPE_ALL_ACCOUNTS, res)
}

async fn fetch_bitget(http: &reqwest::Client, coin: &str, period: Period) -> VenueSeries {
    let url = format!(
        "https://api.bitget.com/api/v2/mix/market/account-long-short?symbol={coin}USDT&productType=USDT-FUTURES&period={}",
        period.bitget()
    );
    let res = match fetch_json(http, &url).await {
        Ok(v) => parse_bitget(&v),
        Err(e) => Err(e),
    };
    venue_result("bitget", "Bitget", SCOPE_ALL_ACCOUNTS, res)
}

async fn fetch_binance(http: &reqwest::Client, coin: &str, period: Period) -> VenueSeries {
    let url = format!(
        "https://fapi.binance.com/futures/data/topLongShortAccountRatio?symbol={coin}USDT&period={}&limit={MAX_POINTS}",
        period.binance()
    );
    let res = match fetch_json(http, &url).await {
        Ok(v) => parse_binance(&v),
        Err(e) => Err(e),
    };
    venue_result("binance", "Binance", SCOPE_TOP_TRADER, res)
}

// ---------------------------------------------------------------- Parsers & normalization

fn num(v: &Value) -> Option<f64> {
    v.as_str().and_then(|s| s.parse().ok()).or_else(|| v.as_f64()).filter(|n: &f64| n.is_finite())
}

fn timestamp_ms(v: &Value) -> Option<i64> {
    let raw = v.as_str().and_then(|s| s.parse::<i64>().ok()).or_else(|| v.as_i64()).or_else(|| v.as_f64().map(|f| f as i64))?;
    if raw <= 0 {
        return None;
    }
    Some(if raw < 1_000_000_000_000 { raw * 1000 } else { raw })
}

fn point_from_ratio(at: i64, ratio: f64) -> Option<LongShortPoint> {
    if !ratio.is_finite() || ratio <= 0.0 {
        return None;
    }
    let long_ratio = ratio / (1.0 + ratio);
    let short_ratio = 1.0 / (1.0 + ratio);
    if !long_ratio.is_finite() || !short_ratio.is_finite() || short_ratio <= 0.0 {
        return None;
    }
    Some(LongShortPoint {
        at,
        long_ratio,
        short_ratio,
        ratio: long_ratio / short_ratio,
    })
}

fn point_from_sides(at: i64, long: f64, short: f64) -> Option<LongShortPoint> {
    if !long.is_finite() || !short.is_finite() || long < 0.0 || short <= 0.0 {
        return None;
    }
    let sum = long + short;
    if !sum.is_finite() || sum <= 0.0 {
        return None;
    }
    let long_ratio = long / sum;
    let short_ratio = short / sum;
    let ratio = long_ratio / short_ratio;
    if !ratio.is_finite() {
        return None;
    }
    Some(LongShortPoint { at, long_ratio, short_ratio, ratio })
}

/// Sorts points oldest-first, deduplicates timestamps (keeping the last seen),
/// and caps to the most recent `MAX_POINTS` points.
fn normalize_series(mut pts: Vec<LongShortPoint>) -> Vec<LongShortPoint> {
    pts.sort_by_key(|p| p.at);
    let mut deduped: Vec<LongShortPoint> = Vec::with_capacity(pts.len());
    for pt in pts {
        if let Some(last) = deduped.last_mut() {
            if last.at == pt.at {
                *last = pt;
                continue;
            }
        }
        deduped.push(pt);
    }
    if deduped.len() > MAX_POINTS {
        deduped.drain(..deduped.len() - MAX_POINTS);
    }
    deduped
}

fn downsample_for_period(pts: Vec<LongShortPoint>, period: Period) -> Vec<LongShortPoint> {
    if !matches!(period, Period::M15 | Period::H4) {
        return normalize_series(pts);
    }
    let step = period.step_ms();
    let aligned: Vec<LongShortPoint> = pts.iter().filter(|p| p.at.rem_euclid(step) == 0).cloned().collect();
    if aligned.is_empty() {
        normalize_series(pts)
    } else {
        normalize_series(aligned)
    }
}

/// Parses OKX `{"code":"0","data":[[ts, ratio], ...]}` (newest-first on wire).
fn parse_okx(v: &Value) -> Result<Vec<LongShortPoint>, String> {
    if v["code"].as_str() != Some("0") {
        let msg = v["msg"].as_str().filter(|s| !s.is_empty()).unwrap_or("OKX error");
        return Err(msg.to_string());
    }
    let rows = v["data"].as_array().ok_or_else(|| "missing OKX data array".to_string())?;
    let pts = rows
        .iter()
        .filter_map(|row| {
            let arr = row.as_array()?;
            let at = timestamp_ms(arr.first()?)?;
            let ratio = num(arr.get(1)?)?;
            point_from_ratio(at, ratio)
        })
        .collect();
    Ok(normalize_series(pts))
}

/// Parses Bybit `{"retCode":0,"result":{"list":[{"timestamp","buyRatio","sellRatio"}]}}` (newest-first on wire).
fn parse_bybit(v: &Value) -> Result<Vec<LongShortPoint>, String> {
    if v["retCode"].as_i64() != Some(0) {
        let msg = v["retMsg"].as_str().filter(|s| !s.is_empty()).unwrap_or("Bybit error");
        return Err(msg.to_string());
    }
    let rows = v["result"]["list"].as_array().ok_or_else(|| "missing Bybit result.list".to_string())?;
    let pts = rows
        .iter()
        .filter_map(|row| {
            let at = timestamp_ms(&row["timestamp"])?;
            let buy = num(&row["buyRatio"])?;
            let sell = num(&row["sellRatio"])?;
            point_from_sides(at, buy, sell)
        })
        .collect();
    Ok(normalize_series(pts))
}

/// Parses Bitget v2 `{"code":"00000","data":[{"ts","longAccountRatio","shortAccountRatio","longShortAccountRatio"}]}`.
fn parse_bitget(v: &Value) -> Result<Vec<LongShortPoint>, String> {
    if v["code"].as_str() != Some("00000") {
        let msg = v["msg"].as_str().filter(|s| !s.is_empty()).unwrap_or("Bitget error");
        return Err(msg.to_string());
    }
    let rows = v["data"].as_array().ok_or_else(|| "missing Bitget data array".to_string())?;
    let pts = rows
        .iter()
        .filter_map(|row| {
            let at = timestamp_ms(&row["ts"])?;
            if let (Some(l), Some(s)) = (num(&row["longAccountRatio"]), num(&row["shortAccountRatio"])) {
                if let Some(pt) = point_from_sides(at, l, s) {
                    return Some(pt);
                }
            }
            if let (Some(l), Some(s)) = (num(&row["longPositionRatio"]), num(&row["shortPositionRatio"])) {
                if let Some(pt) = point_from_sides(at, l, s) {
                    return Some(pt);
                }
            }
            let ratio = num(&row["longShortAccountRatio"]).or_else(|| num(&row["longShortPositionRatio"]))?;
            point_from_ratio(at, ratio)
        })
        .collect();
    Ok(normalize_series(pts))
}

/// Parses Binance Futures `[{"timestamp","longAccount","shortAccount","longShortRatio"}]`.
fn parse_binance(v: &Value) -> Result<Vec<LongShortPoint>, String> {
    if let Some(obj) = v.as_object() {
        let msg = obj.get("msg").and_then(Value::as_str).unwrap_or("Binance error");
        return Err(msg.to_string());
    }
    let rows = v.as_array().ok_or_else(|| "expected Binance array".to_string())?;
    let pts = rows
        .iter()
        .filter_map(|row| {
            let at = timestamp_ms(&row["timestamp"])?;
            if let (Some(l), Some(s)) = (num(&row["longAccount"]), num(&row["shortAccount"])) {
                if let Some(pt) = point_from_sides(at, l, s) {
                    return Some(pt);
                }
            }
            let ratio = num(&row["longShortRatio"])?;
            point_from_ratio(at, ratio)
        })
        .collect();
    Ok(normalize_series(pts))
}

fn align_ts(at: i64, step_ms: i64) -> i64 {
    if step_ms > 0 {
        at - at.rem_euclid(step_ms)
    } else {
        at
    }
}

/// Computes a timestamp-aligned cross-venue mean series (oldest-first).
/// Each venue contributes at most one reading per aligned bucket.
///
/// To avoid artificial step jumps at the left/right edges when shorter-window
/// venues (e.g. Bitget's 30-point window vs. OKX/Bybit/Binance's 100-point window)
/// cover fewer buckets, whenever `max_simultaneous_venues >= 2` only buckets where
/// `count == max_simultaneous_venues` are emitted so the venue set stays consistent.
fn build_composite(venues: &[VenueSeries], step_ms: i64) -> Vec<CompositePoint> {
    let mut buckets: BTreeMap<i64, HashMap<&'static str, (f64, f64)>> = BTreeMap::new();
    for venue in venues {
        if !venue.ok || venue.points.is_empty() {
            continue;
        }
        for pt in &venue.points {
            let bucket = align_ts(pt.at, step_ms);
            buckets.entry(bucket).or_default().insert(venue.id, (pt.long_ratio, pt.short_ratio));
        }
    }

    let max_simultaneous_venues = buckets.values().map(HashMap::len).max().unwrap_or(0);
    let required_venues = if max_simultaneous_venues >= 2 {
        max_simultaneous_venues
    } else {
        1
    };

    buckets
        .into_iter()
        .filter_map(|(at, per_venue)| {
            let count = per_venue.len();
            if count < required_venues {
                return None;
            }
            let n = count as f64;
            let mean_long = per_venue.values().map(|(l, _)| *l).sum::<f64>() / n;
            let mean_short = per_venue.values().map(|(_, s)| *s).sum::<f64>() / n;
            let norm = point_from_sides(at, mean_long, mean_short)?;
            Some(CompositePoint {
                at,
                long_ratio: norm.long_ratio,
                short_ratio: norm.short_ratio,
                ratio: norm.ratio,
                venues: count,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn approx(a: f64, b: f64, eps: f64) {
        assert!((a - b).abs() <= eps, "expected {a} ≈ {b} (eps={eps})");
    }

    #[test]
    fn validates_coin_multiplier_and_period_mappings() {
        assert!(is_valid_coin("BTC"));
        assert!(is_valid_coin("1000PEPE"));
        assert!(is_valid_coin("1INCH"));
        assert!(!is_valid_coin(""));
        assert!(!is_valid_coin("btc"));
        assert!(!is_valid_coin("BTC-USDT"));
        assert!(!is_valid_coin("ABCDEFGHIJKLMNOPQRSTU")); // 21 chars

        assert_eq!(strip_multiplier("BTC"), "BTC");
        assert_eq!(strip_multiplier("1000PEPE"), "PEPE");
        assert_eq!(strip_multiplier("10000SATS"), "SATS");
        assert_eq!(strip_multiplier("1INCH"), "1INCH");

        let cases = [
            ("5m", Period::M5, "5m", "5m", "5min", "5m", "5m", 300_000),
            ("15m", Period::M15, "15m", "5m", "15min", "15m", "15m", 900_000),
            ("1h", Period::H1, "1H", "1H", "1h", "1h", "1h", 3_600_000),
            ("4h", Period::H4, "4H", "1H", "4h", "4h", "4h", 14_400_000),
            ("1d", Period::D1, "1Dutc", "1D", "1d", "1Dutc", "1d", 86_400_000),
        ];
        for (raw, expected, okx_top, okx_ccy, bybit, bitget, binance, step) in cases {
            let p = Period::parse(raw).expect("valid period");
            assert_eq!(p, expected);
            assert_eq!(p.as_str(), raw);
            assert_eq!(p.okx_top(), okx_top);
            assert_eq!(p.okx_ccy(), okx_ccy);
            assert_eq!(p.bybit(), bybit);
            assert_eq!(p.bitget(), bitget);
            assert_eq!(p.binance(), binance);
            assert_eq!(p.step_ms(), step);
        }
        assert!(Period::parse("2h").is_none());
        assert!(Period::parse("1D").is_none());
    }

    #[test]
    fn parses_okx_newest_first_into_oldest_first_normalized_points() {
        let raw = json!({
            "code": "0",
            "msg": "",
            "data": [
                ["1796311800000", "3.0"],
                ["1796311500000", "1.0"],
                ["1796311200000", "0.25"]
            ]
        });
        let pts = parse_okx(&raw).expect("valid OKX payload");
        assert_eq!(pts.len(), 3);
        assert_eq!(pts[0].at, 1_796_311_200_000);
        approx(pts[0].long_ratio, 0.20, 1e-9);
        approx(pts[0].short_ratio, 0.80, 1e-9);
        approx(pts[0].ratio, 0.25, 1e-9);

        assert_eq!(pts[1].at, 1_796_311_500_000);
        approx(pts[1].long_ratio, 0.50, 1e-9);
        approx(pts[1].short_ratio, 0.50, 1e-9);
        approx(pts[1].ratio, 1.0, 1e-9);

        assert_eq!(pts[2].at, 1_796_311_800_000);
        approx(pts[2].long_ratio, 0.75, 1e-9);
        approx(pts[2].short_ratio, 0.25, 1e-9);
        approx(pts[2].ratio, 3.0, 1e-9);

        let err = parse_okx(&json!({ "code": "51000", "msg": "Parameter error", "data": [] })).unwrap_err();
        assert_eq!(err, "Parameter error");
    }

    #[test]
    fn parses_bybit_account_ratio_payload() {
        let raw = json!({
            "retCode": 0,
            "retMsg": "OK",
            "result": {
                "list": [
                    { "symbol": "BTCUSDT", "buyRatio": "0.75", "sellRatio": "0.25", "timestamp": "1796311800000" },
                    { "symbol": "BTCUSDT", "buyRatio": "0.60", "sellRatio": "0.40", "timestamp": "1796311500000" }
                ]
            }
        });
        let pts = parse_bybit(&raw).expect("valid Bybit payload");
        assert_eq!(pts.len(), 2);
        assert_eq!(pts[0].at, 1_796_311_500_000);
        approx(pts[0].long_ratio, 0.60, 1e-9);
        approx(pts[0].short_ratio, 0.40, 1e-9);
        approx(pts[0].ratio, 1.5, 1e-9);

        assert_eq!(pts[1].at, 1_796_311_800_000);
        approx(pts[1].ratio, 3.0, 1e-9);

        let err = parse_bybit(&json!({ "retCode": 10001, "retMsg": "symbol invalid", "result": {} })).unwrap_err();
        assert_eq!(err, "symbol invalid");
    }

    #[test]
    fn parses_bitget_account_long_short_payload() {
        let raw = json!({
            "code": "00000",
            "msg": "success",
            "data": [
                { "longAccountRatio": "0.80", "shortAccountRatio": "0.20", "longShortAccountRatio": "4.0", "ts": "1796311500000" },
                { "longShortAccountRatio": "1.5", "ts": "1796311800000" }
            ]
        });
        let pts = parse_bitget(&raw).expect("valid Bitget payload");
        assert_eq!(pts.len(), 2);
        assert_eq!(pts[0].at, 1_796_311_500_000);
        approx(pts[0].long_ratio, 0.80, 1e-9);
        approx(pts[0].short_ratio, 0.20, 1e-9);
        approx(pts[0].ratio, 4.0, 1e-9);

        assert_eq!(pts[1].at, 1_796_311_800_000);
        approx(pts[1].long_ratio, 0.60, 1e-9);
        approx(pts[1].short_ratio, 0.40, 1e-9);
        approx(pts[1].ratio, 1.5, 1e-9);

        let err = parse_bitget(&json!({ "code": "40034", "msg": "Parameter does not exist", "data": [] })).unwrap_err();
        assert_eq!(err, "Parameter does not exist");
    }

    #[test]
    fn parses_binance_futures_payload_and_error_object() {
        let raw = json!([
            { "symbol": "BTCUSDT", "longAccount": "0.8430", "shortAccount": "0.1570", "longShortRatio": "5.3694", "timestamp": 1_796_311_500_000_i64 },
            { "symbol": "BTCUSDT", "longAccount": "0.5000", "shortAccount": "0.5000", "longShortRatio": "1.0000", "timestamp": 1_796_311_800_000_i64 }
        ]);
        let pts = parse_binance(&raw).expect("valid Binance payload");
        assert_eq!(pts.len(), 2);
        assert_eq!(pts[0].at, 1_796_311_500_000);
        approx(pts[0].long_ratio, 0.843, 1e-9);
        approx(pts[0].short_ratio, 0.157, 1e-9);
        approx(pts[0].ratio, 0.843 / 0.157, 1e-9);

        assert_eq!(pts[1].at, 1_796_311_800_000);
        approx(pts[1].ratio, 1.0, 1e-9);

        let err = parse_binance(&json!({ "code": -1121, "msg": "Invalid symbol." })).unwrap_err();
        assert_eq!(err, "Invalid symbol.");
    }

    #[test]
    fn builds_aligned_composite_and_survives_binance_geoblock() {
        let t1 = 1_796_311_500_000_i64;
        let t2 = 1_796_311_800_000_i64;

        let okx = venue_result(
            "okx",
            "OKX",
            SCOPE_TOP_TRADER,
            Ok(vec![
                point_from_sides(t1, 0.60, 0.40).unwrap(),
                point_from_sides(t2, 0.70, 0.30).unwrap(),
            ]),
        );
        let bybit = venue_result(
            "bybit",
            "Bybit",
            SCOPE_ALL_ACCOUNTS,
            Ok(vec![
                point_from_sides(t1, 0.80, 0.20).unwrap(),
                point_from_sides(t2, 0.50, 0.50).unwrap(),
            ]),
        );
        // Bitget only has t2 (partial window overlap)
        let bitget = venue_result("bitget", "Bitget", SCOPE_ALL_ACCOUNTS, Ok(vec![point_from_sides(t2, 0.90, 0.10).unwrap()]));
        // Binance returns HTTP 451 geoblock without breaking the other 3 venues
        let binance = venue_result(
            "binance",
            "Binance",
            SCOPE_TOP_TRADER,
            Err(describe_http_error(StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS)),
        );

        assert_eq!(binance.ok, false);
        assert_eq!(binance.error.as_deref(), Some("geoblocked (HTTP 451)"));
        assert!(binance.latest.is_none());
        assert!(binance.points.is_empty());

        let resp = assemble_response("BTC", Period::M5, t2 + 1000, vec![okx, bybit, bitget, binance]);
        assert_eq!(resp.coin, "BTC");
        assert_eq!(resp.period, "5m");
        assert_eq!(resp.venues.len(), 4);
        // Consistent-venue composite emits ONLY buckets where all 3 responding venues overlap (t2),
        // skipping partial-edge bucket t1 (2 venues) to prevent step jumps.
        assert_eq!(resp.composite.len(), 1);

        // At t2: OKX (0.70) + Bybit (0.50) + Bitget (0.90) => mean 0.70 / 0.30 across 3 venues
        assert_eq!(resp.composite[0].at, t2);
        assert_eq!(resp.composite[0].venues, 3);
        approx(resp.composite[0].long_ratio, 0.70, 1e-9);
        approx(resp.composite[0].short_ratio, 0.30, 1e-9);
        approx(resp.composite[0].ratio, 0.70 / 0.30, 1e-9);

        // Verify JSON contract matches required wire keys including `scope`
        let v = serde_json::to_value(&resp).expect("serialize response");
        assert_eq!(v["coin"], "BTC");
        assert_eq!(v["period"], "5m");
        assert!(v["now"].is_i64());
        assert_eq!(v["venues"][0]["scope"], "top_trader");
        assert_eq!(v["venues"][1]["scope"], "all_accounts");
        assert_eq!(v["venues"][2]["scope"], "all_accounts");
        assert_eq!(v["venues"][3]["id"], "binance");
        assert_eq!(v["venues"][3]["scope"], "top_trader");
        assert_eq!(v["venues"][3]["ok"], false);
        assert!(v["venues"][3]["latest"].is_null());
        assert_eq!(v["composite"][0]["venues"], 3);
    }

    #[test]
    fn composite_excludes_edge_truncation_buckets_to_prevent_step_jumps() {
        let step = Period::M5.step_ms();
        let base = 1_796_310_000_000_i64; // exact 5m UTC boundary
        assert_eq!(base % step, 0);

        // OKX, Bybit, Binance cover 100 buckets (0..100) all steady at 0.50 long.
        // Bitget only returns the latest 30 buckets (70..100) steady at 0.90 long.
        let full_series = |long: f64| -> Vec<LongShortPoint> {
            (0..100)
                .map(|i| point_from_sides(base + i * step, long, 1.0 - long).unwrap())
                .collect()
        };
        let short_series = |long: f64| -> Vec<LongShortPoint> {
            (70..100)
                .map(|i| point_from_sides(base + i * step, long, 1.0 - long).unwrap())
                .collect()
        };

        let venues = vec![
            venue_result("okx", "OKX", SCOPE_TOP_TRADER, Ok(full_series(0.50))),
            venue_result("bybit", "Bybit", SCOPE_ALL_ACCOUNTS, Ok(full_series(0.50))),
            venue_result("bitget", "Bitget", SCOPE_ALL_ACCOUNTS, Ok(short_series(0.90))),
            venue_result("binance", "Binance", SCOPE_TOP_TRADER, Ok(full_series(0.50))),
        ];

        let composite = build_composite(&venues, step);
        assert_eq!(composite.len(), 30, "only the 30 buckets covered by all 4 venues should be emitted");
        assert_eq!(composite.first().unwrap().at, base + 70 * step);
        assert_eq!(composite.last().unwrap().at, base + 99 * step);

        // Mean of (0.50, 0.50, 0.90, 0.50) = 0.60 across every single point — zero step jump!
        for pt in &composite {
            assert_eq!(pt.venues, 4);
            approx(pt.long_ratio, 0.60, 1e-9);
            approx(pt.short_ratio, 0.40, 1e-9);
        }

        // Single-venue fallback still produces a composite line when only 1 venue responds.
        let solo = vec![
            venue_result("okx", "OKX", SCOPE_ALL_ACCOUNTS, Ok(short_series(0.65))),
            venue_result("bybit", "Bybit", SCOPE_ALL_ACCOUNTS, Err("timeout".into())),
        ];
        let solo_comp = build_composite(&solo, step);
        assert_eq!(solo_comp.len(), 30);
        assert!(solo_comp.iter().all(|p| p.venues == 1));
    }

    #[test]
    fn aligns_daily_off_grid_fallback_timestamps_into_utc_composite_buckets() {
        let utc_day = 1_796_256_000_000_i64; // 00:00 UTC
        let okx_utc8 = utc_day + 16 * 3_600_000; // 16:00 UTC (same UTC day)

        let okx = venue_result("okx", "OKX", SCOPE_ALL_ACCOUNTS, Ok(vec![point_from_sides(okx_utc8, 0.80, 0.20).unwrap()]));
        let bybit = venue_result("bybit", "Bybit", SCOPE_ALL_ACCOUNTS, Ok(vec![point_from_sides(utc_day, 0.60, 0.40).unwrap()]));
        let composite = build_composite(&[okx, bybit], Period::D1.step_ms());
        assert_eq!(composite.len(), 1);
        assert_eq!(composite[0].at, utc_day);
        assert_eq!(composite[0].venues, 2);
        approx(composite[0].long_ratio, 0.70, 1e-9);
    }

    #[test]
    fn cache_eviction_stays_bounded_to_max_keys() {
        let mut cache = HashMap::new();
        for i in 0..70 {
            let key = (format!("COIN{i}"), "5m".to_string());
            insert_bounded(&mut cache, key, Answer::new(b"{}".to_vec()), CACHE_TTL, MAX_CACHE_KEYS);
        }
        assert_eq!(cache.len(), MAX_CACHE_KEYS);
    }
}
