//! News Radar, step 1e (Phase 2 / Pillar 5): Polymarket CLOB shock sensor &
//! macro/crypto odds context.
//!
//! Two-loop zero-auth architecture:
//! - Universe refresh every 15 minutes via Polymarket Gamma API across curated
//!   crypto, Fed, economy, geopolitics, cryptography, and BoJ tags (Gamma has a
//!   300s CloudFront cache, so it is used only for market discovery).
//! - Fast price polling every ~45–60s via a single batched Polymarket CLOB
//!   `POST /midpoints` request (`cf-cache-status: DYNAMIC`, up to 100 YES
//!   tokens in ~175 ms), maintaining a 65-minute in-memory ring buffer per token.
//!
//! Guardrails against false-positive shocks:
//! - Excludes spot-price ladders / binary price options (lagging BTC/ETH/SOL
//!   derivatives), sports/esports/tweets/GPU-rental fluff, markets expiring
//!   within 24h (expiry gamma), and any market with a non-empty
//!   `umaResolutionStatus` (prevents UMA oracle-dispute whip-saws).
//! - Requires minimum liquidity ($50k) & 24h volume ($25k), with a curated
//!   $25k-liquidity whitelist override for BoJ/ECB/RSA/ECDSA/secp256k1/quantum.
//! - Requires a >=12 pt jump in <=15m (>=8 pts for >=$500k liquidity markets),
//!   sustained across 2 consecutive polls, verified against live CLOB `/books`
//!   (`spread <= 3c` and >=$2,000 depth within 2c on the pushed side), with a
//!   4-hour cooldown per parent event.
//!
//! Emitted shocks flow into `news_story` / `news_event_eval` as `lane = "pm"`
//! in shadow-only mode (never opening paper trades directly), while
//! `context_lines()` feeds live macro/crypto odds into `decision_context` and
//! `ai_trader::build_sheet`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Mutex;
use std::time::Duration;

use serde::Deserialize;
use serde_json::{json, Value};
use tradoor_core::time::{days_from_civil, DAY};
use tradoor_store::now_ms;

use crate::news_feeds::RawItem;
use crate::news_story::{clean_text, MAX_SNIPPET_CHARS, MAX_TITLE_CHARS};
use crate::news_tg::parse_datetime;

const GAMMA_EVENTS_URL: &str = "https://gamma-api.polymarket.com/events";
const CLOB_MIDPOINTS_URL: &str = "https://clob.polymarket.com/midpoints";
const CLOB_BOOKS_URL: &str = "https://clob.polymarket.com/books";
const CLOB_HISTORY_URL: &str = "https://clob.polymarket.com/prices-history";

const GAMMA_TIMEOUT: Duration = Duration::from_secs(12);
const CLOB_TIMEOUT: Duration = Duration::from_secs(8);
const HISTORY_TIMEOUT: Duration = Duration::from_secs(6);
const MAX_GAMMA_BYTES: usize = 4 * 1024 * 1024;
const MAX_CLOB_BYTES: usize = 2 * 1024 * 1024;
const FAIL_LOG_EVERY_MS: i64 = 60 * 60_000;

const MINUTE_MS: i64 = 60_000;
const HOUR_MS: i64 = 60 * MINUTE_MS;
const UNIVERSE_REFRESH_MS: i64 = 15 * MINUTE_MS;
const UNIVERSE_RETRY_MS: i64 = 3 * MINUTE_MS;
/// 40s floor aligns cleanly with default `TRADOOR_NEWS_POLL_SECS=45` (avoids
/// timer-jitter double-skips) while throttling faster poll intervals.
const MIN_MIDPOINT_POLL_MS: i64 = 40_000;
/// Maximum gap between two polls to count as consecutive for the 2-poll guard.
const MAX_CONSECUTIVE_POLL_GAP_MS: i64 = 3 * MINUTE_MS;
const LOOKBACK_TARGET_MS: i64 = 15 * MINUTE_MS;
const LOOKBACK_MAX_MS: i64 = 18 * MINUTE_MS;
const LOOKBACK_MIN_MS: i64 = 3 * MINUTE_MS;
const HISTORY_KEEP_MS: i64 = 65 * MINUTE_MS;
const MIN_EXPIRY_MS: i64 = 24 * HOUR_MS;
const MAJOR_LIQ_USD: f64 = 500_000.0;
const WHITELIST_MIN_LIQ_USD: f64 = 25_000.0;
const DEPTH_BAND: f64 = 0.02;
const MAX_TRACKED_MARKETS: usize = 100;
const HYDRATE_TOP_N: usize = 15;
const HYDRATE_CONCURRENCY: usize = 5;
const GAMMA_CONCURRENCY: usize = 3;
const CONTEXT_LIMIT: usize = 5;
const MAX_UMA_SET: usize = 500;

const CURATED_TAGS: &[&str] = &["crypto", "fed", "economy", "geopolitics", "cryptography", "boj"];

const EXCLUDED_TAGS: &[&str] = &[
    "sports", "esports", "nfl", "nba", "mlb", "nhl", "soccer", "tennis", "ufc", "formula1", "f1",
    "dota-2", "counter-strike", "games", "pop-culture", "tweets-markets", "aliens", "entertainment", "awards",
];

const EXCLUDED_TEXT_PHRASES: &[&str] = &[
    // Spot-price ladders & binary price options (lagging spot derivatives)
    "what price will", "above $", "below $", "reach $", "hit $", "up or down", "dip to", "between $",
    "close above", "close below", "settle above", "settle below", "price of bitcoin", "price of ethereum",
    "price of solana",
    // Non-market / sports / pop-culture / GPU-rental noise
    "tweets", "truth social posts", "rental price", "aliens exist", "box office", "grammy", "oscar",
    "super bowl", "world cup", "nba ", "nfl ", "premier league", "champions league", "dota 2",
    "counter-strike", " vs. ", "spread:", "home value", "median home", "egg prices", "gas price",
];

const WHITELIST_PHRASES: &[&str] = &[
    "bank of japan", "boj", "ecb", "european central bank", "rsa-2048", "rsa-1024", "rsa ",
    "ecdsa", "secp256k1", "quantum", "sha-256", "sha256", "cryptograph", "satoshi",
];

const CONTEXT_SKIP_PHRASES: &[&str] = &[
    "next prime minister", "presidential election", "presidential nomination", "mayor of",
    "governor of", "senate race", "parliamentary election", "governing coalition", "by-election",
];

pub const DEFAULT_MIN_LIQ_USD: f64 = 50_000.0;
const DEFAULT_MIN_VOL24H_USD: f64 = 25_000.0;
pub const DEFAULT_JUMP_PTS: f64 = 12.0;
const DEFAULT_MAJOR_JUMP_PTS: f64 = 8.0;
const DEFAULT_MAX_SPREAD: f64 = 0.03;
const DEFAULT_MIN_BOOK_DEPTH_USD: f64 = 2_000.0;
const DEFAULT_COOLDOWN_MIN: u64 = 240;

#[derive(Clone, Debug)]
pub struct PmConfig {
    pub enabled: bool,
    pub min_liq_usd: f64,
    pub min_vol24h_usd: f64,
    pub jump_pts: f64,
    pub major_jump_pts: f64,
    pub max_spread: f64,
    pub min_book_depth_usd: f64,
    pub cooldown_min: u64,
}

impl Default for PmConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            min_liq_usd: DEFAULT_MIN_LIQ_USD,
            min_vol24h_usd: DEFAULT_MIN_VOL24H_USD,
            jump_pts: DEFAULT_JUMP_PTS,
            major_jump_pts: DEFAULT_MAJOR_JUMP_PTS,
            max_spread: DEFAULT_MAX_SPREAD,
            min_book_depth_usd: DEFAULT_MIN_BOOK_DEPTH_USD,
            cooldown_min: DEFAULT_COOLDOWN_MIN,
        }
    }
}

impl PmConfig {
    /// Parse Polymarket lane configuration from env inputs (`TRADOOR_NEWS_PM*`).
    pub fn from_env(mode: &str, min_liq_usd: f64, jump_pts: f64) -> Self {
        let low = mode.trim().to_ascii_lowercase();
        let enabled = !matches!(low.as_str(), "off" | "disabled" | "none" | "false" | "0");
        let min_liq_usd = if min_liq_usd.is_finite() { min_liq_usd.clamp(5_000.0, 5_000_000.0) } else { DEFAULT_MIN_LIQ_USD };
        let min_vol24h_usd = (min_liq_usd * 0.5).clamp(5_000.0, DEFAULT_MIN_VOL24H_USD);
        let jump_pts = if jump_pts.is_finite() { jump_pts.clamp(3.0, 50.0) } else { DEFAULT_JUMP_PTS };
        let major_jump_pts = (jump_pts * (DEFAULT_MAJOR_JUMP_PTS / DEFAULT_JUMP_PTS)).clamp(3.0, jump_pts);
        Self {
            enabled,
            min_liq_usd,
            min_vol24h_usd,
            jump_pts,
            major_jump_pts,
            max_spread: DEFAULT_MAX_SPREAD,
            min_book_depth_usd: DEFAULT_MIN_BOOK_DEPTH_USD,
            cooldown_min: DEFAULT_COOLDOWN_MIN,
        }
    }
}

#[derive(Clone, Debug)]
struct TrackedMarket {
    token_id: String,
    market_id: String,
    event_id: String,
    event_slug: String,
    event_title: String,
    condition_id: String,
    question: String,
    liquidity_usd: f64,
    volume24h_usd: f64,
    gamma_price: Option<f64>,
    gamma_1h_change: Option<f64>,
}

impl TrackedMarket {
    fn event_key(&self) -> &str {
        if !self.event_id.is_empty() {
            &self.event_id
        } else if !self.event_slug.is_empty() {
            &self.event_slug
        } else {
            &self.condition_id
        }
    }
}

#[derive(Clone, Debug)]
struct ShockCandidate {
    market: TrackedMarket,
    from_p: f64,
    to_p: f64,
    delta: f64,
    window_min: i64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct BookCheck {
    spread: f64,
    depth_usd: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BookReject {
    Spread,
    Depth,
}

#[derive(Default)]
struct PmState {
    markets: Vec<TrackedMarket>,
    history: HashMap<String, VecDeque<(i64, f64)>>,
    /// `(direction: +1 | -1, consecutive_poll_streak, last_seen_ms)` per `token_id`.
    pending_dir: HashMap<String, (i8, u8, i64)>,
    /// Last emitted shock timestamp per parent `event_key`.
    event_cooldowns: HashMap<String, i64>,
    uma_suppressed_ids: HashSet<String>,
    last_universe_attempt: i64,
    last_universe_ok: i64,
    last_poll_attempt: i64,
    last_poll_ok: i64,
    last_fail_log: i64,
    last_error: Option<String>,
    shocks_emitted: u64,
    suppressed_spread: u64,
    suppressed_depth: u64,
    suppressed_cooldown: u64,
}

pub struct PmLane {
    http: reqwest::Client,
    cfg: PmConfig,
    state: Mutex<PmState>,
}

#[derive(Deserialize)]
struct GammaTag {
    #[serde(default)]
    slug: Option<String>,
}

#[derive(Deserialize)]
struct GammaEvent {
    #[serde(default)]
    id: Option<Value>,
    #[serde(default)]
    slug: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    active: Option<bool>,
    #[serde(default)]
    closed: Option<bool>,
    #[serde(default, rename = "endDate")]
    end_date: Option<String>,
    #[serde(default)]
    tags: Option<Vec<GammaTag>>,
    #[serde(default)]
    markets: Option<Vec<GammaMarket>>,
}

#[derive(Deserialize)]
struct GammaMarket {
    #[serde(default)]
    id: Option<Value>,
    #[serde(default)]
    question: Option<String>,
    #[serde(default, rename = "conditionId")]
    condition_id: Option<String>,
    #[serde(default, rename = "clobTokenIds")]
    clob_token_ids: Option<Value>,
    #[serde(default)]
    outcomes: Option<Value>,
    #[serde(default, rename = "outcomePrices")]
    outcome_prices: Option<Value>,
    #[serde(default, rename = "liquidityNum")]
    liquidity_num: Option<Value>,
    #[serde(default)]
    liquidity: Option<Value>,
    #[serde(default, rename = "volume24hr")]
    volume_24hr: Option<Value>,
    #[serde(default, rename = "oneHourPriceChange")]
    one_hour_price_change: Option<Value>,
    #[serde(default, rename = "endDate")]
    end_date: Option<String>,
    #[serde(default, rename = "endDateIso")]
    end_date_iso: Option<String>,
    #[serde(default, rename = "umaResolutionStatus")]
    uma_resolution_status: Option<String>,
    #[serde(default)]
    active: Option<bool>,
    #[serde(default)]
    closed: Option<bool>,
    #[serde(default, rename = "acceptingOrders")]
    accepting_orders: Option<bool>,
    #[serde(default, rename = "enableOrderBook")]
    enable_order_book: Option<bool>,
}

#[derive(Deserialize)]
struct ClobLevel {
    price: String,
    size: String,
}

#[derive(Deserialize)]
struct ClobBook {
    #[serde(default)]
    asset_id: String,
    #[serde(default)]
    bids: Option<Vec<ClobLevel>>,
    #[serde(default)]
    asks: Option<Vec<ClobLevel>>,
}

#[derive(Deserialize)]
struct PriceHistoryResp {
    #[serde(default)]
    history: Option<Vec<PricePoint>>,
}

#[derive(Deserialize)]
struct PricePoint {
    t: i64,
    p: f64,
}

fn value_as_string(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.trim().to_string(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

fn value_as_f64(v: Option<&Value>) -> Option<f64> {
    let x = match v? {
        Value::Number(n) => n.as_f64()?,
        Value::String(s) => s.trim().parse::<f64>().ok()?,
        _ => return None,
    };
    x.is_finite().then_some(x)
}

/// Polymarket Gamma encodes arrays like `clobTokenIds` and `outcomes` either as
/// a JSON-stringified array (`"[\"a\",\"b\"]"`) or as a native JSON array.
fn value_as_string_list(v: Option<&Value>) -> Vec<String> {
    match v {
        Some(Value::Array(arr)) => arr.iter().filter_map(|x| x.as_str().map(str::to_string)).collect(),
        Some(Value::String(s)) => serde_json::from_str::<Vec<String>>(s).unwrap_or_default(),
        _ => Vec::new(),
    }
}

/// Parse ISO-8601 timestamp (`2026-12-09T23:59:00Z`) or date-only (`2026-12-09`,
/// treated as 23:59:59 UTC of that date) to epoch milliseconds.
fn parse_iso_ts_ms(s: &str) -> Option<i64> {
    let s = s.trim();
    if let Some(ms) = parse_datetime(s) {
        return Some(ms);
    }
    let b = s.as_bytes();
    if b.len() >= 10 && b[4] == b'-' && b[7] == b'-' {
        let y = s.get(0..4)?.parse::<i64>().ok()?;
        let mo = s.get(5..7)?.parse::<u32>().ok()?;
        let d = s.get(8..10)?.parse::<u32>().ok()?;
        if (1..=12).contains(&mo) && (1..=31).contains(&d) {
            return Some(days_from_civil(y, mo, d) * DAY + DAY - 1_000);
        }
    }
    None
}

fn is_excluded_market(question: &str, event_title: &str, tag_slugs: &[String]) -> bool {
    if tag_slugs.iter().any(|t| EXCLUDED_TAGS.contains(&t.as_str())) {
        return true;
    }
    let text = format!(" {} {} ", question.to_ascii_lowercase(), event_title.to_ascii_lowercase());
    EXCLUDED_TEXT_PHRASES.iter().any(|p| text.contains(p))
}

fn is_whitelisted_macro_or_sec(question: &str, event_title: &str) -> bool {
    let text = format!(" {} {} ", question.to_ascii_lowercase(), event_title.to_ascii_lowercase());
    WHITELIST_PHRASES.iter().any(|p| text.contains(p))
}

fn is_context_worthy(m: &TrackedMarket) -> bool {
    let text = format!("{} {}", m.question.to_ascii_lowercase(), m.event_title.to_ascii_lowercase());
    !CONTEXT_SKIP_PHRASES.iter().any(|p| text.contains(p))
}

/// Filter Gamma events into the deduplicated top-N tracked YES markets,
/// returning `(markets, newly_seen_uma_ids)`.
fn filter_gamma_events(events: &[GammaEvent], cfg: &PmConfig, now: i64) -> (Vec<TrackedMarket>, Vec<String>) {
    let mut by_token: HashMap<String, TrackedMarket> = HashMap::new();
    let mut uma_ids: Vec<String> = Vec::new();
    let min_end = now + MIN_EXPIRY_MS;

    for ev in events {
        if ev.active == Some(false) || ev.closed == Some(true) {
            continue;
        }
        let event_id = value_as_string(ev.id.as_ref());
        let event_slug = ev.slug.clone().unwrap_or_default();
        let event_title = clean_text(ev.title.as_deref().unwrap_or(""), 180);
        let tag_slugs: Vec<String> = ev
            .tags
            .as_deref()
            .unwrap_or(&[])
            .iter()
            .filter_map(|t| t.slug.as_deref().map(str::to_ascii_lowercase))
            .collect();

        for m in ev.markets.as_deref().unwrap_or(&[]) {
            if m.active == Some(false) || m.closed == Some(true) || m.accepting_orders == Some(false) || m.enable_order_book == Some(false) {
                continue;
            }
            let market_id = value_as_string(m.id.as_ref());
            if m.uma_resolution_status.as_deref().is_some_and(|s| !s.trim().is_empty()) {
                if !market_id.is_empty() {
                    uma_ids.push(market_id);
                }
                continue;
            }
            let question = clean_text(m.question.as_deref().unwrap_or(""), 220);
            if question.chars().count() < 10 || is_excluded_market(&question, &event_title, &tag_slugs) {
                continue;
            }
            let end_ms = m
                .end_date
                .as_deref()
                .and_then(parse_iso_ts_ms)
                .or_else(|| m.end_date_iso.as_deref().and_then(parse_iso_ts_ms))
                .or_else(|| ev.end_date.as_deref().and_then(parse_iso_ts_ms));
            if !end_ms.is_some_and(|t| t > min_end) {
                continue;
            }

            let liq = value_as_f64(m.liquidity_num.as_ref()).or_else(|| value_as_f64(m.liquidity.as_ref())).unwrap_or(0.0);
            let vol24 = value_as_f64(m.volume_24hr.as_ref()).unwrap_or(0.0);
            let whitelisted = is_whitelisted_macro_or_sec(&question, &event_title);
            let passes_liq = (liq >= cfg.min_liq_usd && vol24 >= cfg.min_vol24h_usd) || (whitelisted && liq >= WHITELIST_MIN_LIQ_USD);
            if !passes_liq {
                continue;
            }

            let outcomes = value_as_string_list(m.outcomes.as_ref());
            if !outcomes.is_empty() && (outcomes.len() != 2 || !outcomes[0].eq_ignore_ascii_case("yes")) {
                continue;
            }
            let tokens = value_as_string_list(m.clob_token_ids.as_ref());
            let Some(yes_token) = tokens.first().filter(|t| !t.is_empty()).cloned() else { continue };
            let gamma_price = value_as_string_list(m.outcome_prices.as_ref())
                .first()
                .and_then(|s| s.parse::<f64>().ok())
                .filter(|p| p.is_finite() && (0.0..=1.0).contains(p));
            let gamma_1h_change = value_as_f64(m.one_hour_price_change.as_ref());

            let candidate = TrackedMarket {
                token_id: yes_token.clone(),
                market_id,
                event_id: event_id.clone(),
                event_slug: event_slug.clone(),
                event_title: event_title.clone(),
                condition_id: m.condition_id.clone().unwrap_or_default(),
                question,
                liquidity_usd: liq,
                volume24h_usd: vol24,
                gamma_price,
                gamma_1h_change,
            };
            by_token
                .entry(yes_token)
                .and_modify(|cur| {
                    if candidate.liquidity_usd > cur.liquidity_usd {
                        *cur = candidate.clone();
                    }
                })
                .or_insert(candidate);
        }
    }

    let mut out: Vec<TrackedMarket> = by_token.into_values().collect();
    out.sort_by(|a, b| b.liquidity_usd.total_cmp(&a.liquidity_usd).then_with(|| a.token_id.cmp(&b.token_id)));
    out.truncate(MAX_TRACKED_MARKETS);
    (out, uma_ids)
}

/// Find `p_{t-15m}` (closest sample to 15m ago in `15m..=18m`), or the oldest
/// sample aged `3m..=15m` while the ring buffer is warming up.
fn lookback_sample(history: &VecDeque<(i64, f64)>, now: i64) -> Option<(i64, f64)> {
    let mut best_full: Option<(i64, i64, f64)> = None;
    let mut oldest_warm: Option<(i64, f64)> = None;
    for &(ts, p) in history {
        let age = now - ts;
        if (LOOKBACK_TARGET_MS..=LOOKBACK_MAX_MS).contains(&age) {
            let err = (age - LOOKBACK_TARGET_MS).abs();
            if best_full.is_none_or(|(b_err, _, _)| err < b_err) {
                best_full = Some((err, ts, p));
            }
        } else if (LOOKBACK_MIN_MS..LOOKBACK_TARGET_MS).contains(&age) && oldest_warm.is_none_or(|(ots, _)| ts < ots) {
            oldest_warm = Some((ts, p));
        }
    }
    best_full.map(|(_, ts, p)| (ts, p)).or(oldest_warm)
}

/// 1-hour probability delta in percentage points from the live ring buffer
/// (when >=45m of history is recorded), falling back to Gamma's 1h change.
fn one_hour_delta_pts(history: Option<&VecDeque<(i64, f64)>>, now: i64, gamma_1h: Option<f64>) -> Option<f64> {
    if let Some(h) = history {
        if let Some(&(_, latest)) = h.back() {
            let target = now - HOUR_MS;
            let best = h
                .iter()
                .filter(|&&(ts, _)| now - ts >= 45 * MINUTE_MS)
                .min_by_key(|&&(ts, _)| (ts - target).abs());
            if let Some(&(_, prev)) = best {
                return Some((latest - prev) * 100.0);
            }
        }
    }
    gamma_1h.map(|d| d * 100.0)
}

/// Deterministic crypto direction polarity hint for recurring macro and
/// cryptography/security series. Returns `None` for ambiguous/novel markets so
/// `news_classify` infers direction from the full question and delta.
fn polarity_hint(question: &str, event_title: &str, delta_pts: f64) -> Option<&'static str> {
    let text = format!(" {} {} ", question.to_ascii_lowercase(), event_title.to_ascii_lowercase());
    let yes_up_is_bullish = if (text.contains("fed") || text.contains("fomc") || text.contains("interest rate"))
        && (text.contains("increase") || text.contains("hike") || text.contains("no rate cuts"))
    {
        false
    } else if (text.contains("fed") || text.contains("fomc") || text.contains("interest rate"))
        && (text.contains("decrease") || text.contains("rate cut") || text.contains("cut rates"))
    {
        true
    } else if (text.contains("bank of japan") || text.contains("boj") || text.contains("ecb") || text.contains("european central bank"))
        && (text.contains("hike") || text.contains("increase") || text.contains("raise"))
    {
        false
    } else if (text.contains("bank of japan") || text.contains("boj") || text.contains("ecb") || text.contains("european central bank"))
        && (text.contains("cut") || text.contains("decrease"))
    {
        true
    } else if (text.contains("cpi") || text.contains("inflation")) && (text.contains("above") || text.contains("rise") || text.contains("surge") || text.contains("exceed")) {
        false
    } else if text.contains("recession") {
        false
    } else if text.contains("satoshi move")
        || text.contains("rsa-2048")
        || text.contains("rsa-1024")
        || text.contains("ecdsa")
        || text.contains("secp256k1")
        || text.contains("quantum breaks bitcoin")
        || text.contains("replace sha-256")
    {
        false
    } else if text.contains("clarity act") || text.contains("strategic bitcoin reserve") || text.contains("etf approv") || text.contains("spot etf") {
        true
    } else if text.contains("ceasefire") || text.contains("peace deal") {
        true
    } else if text.contains("invade") || text.contains("military action") || text.contains("war with") {
        false
    } else {
        return None;
    };

    let bullish = if delta_pts >= 0.0 { yes_up_is_bullish } else { !yes_up_is_bullish };
    Some(if bullish { "bullish" } else { "bearish" })
}

/// Verify live CLOB spread and pushed-side orderbook depth within `DEPTH_BAND`
/// (2c) of best bid/ask. Bids are valued at exact USDC committed (`p * size`);
/// asks are valued conservatively at `min(p, 1 - p) * size` so both buyer-lift
/// USDC and seller NO-side collateral clear `min_book_depth_usd`.
fn evaluate_book(book: &ClobBook, delta: f64, cfg: &PmConfig) -> Result<BookCheck, BookReject> {
    let parse = |levels: &[ClobLevel]| -> Vec<(f64, f64)> {
        levels
            .iter()
            .filter_map(|l| {
                let p = l.price.parse::<f64>().ok()?;
                let s = l.size.parse::<f64>().ok()?;
                (p.is_finite() && s.is_finite() && (0.0..=1.0).contains(&p) && s > 0.0).then_some((p, s))
            })
            .collect()
    };
    let bids = parse(book.bids.as_deref().unwrap_or(&[]));
    let asks = parse(book.asks.as_deref().unwrap_or(&[]));
    let Some(best_bid) = bids.iter().map(|&(p, _)| p).reduce(f64::max) else {
        return Err(BookReject::Spread);
    };
    let Some(best_ask) = asks.iter().map(|&(p, _)| p).reduce(f64::min) else {
        return Err(BookReject::Spread);
    };
    let spread = best_ask - best_bid;
    if spread < 0.0 || spread > cfg.max_spread + 1e-9 {
        return Err(BookReject::Spread);
    }
    let depth_usd = if delta >= 0.0 {
        let floor = best_bid - DEPTH_BAND - 1e-9;
        bids.iter().filter(|&&(p, _)| p >= floor).map(|&(p, s)| p * s).sum::<f64>()
    } else {
        let ceil = best_ask + DEPTH_BAND + 1e-9;
        asks.iter().filter(|&&(p, _)| p <= ceil).map(|&(p, s)| p.min(1.0 - p) * s).sum::<f64>()
    };
    if depth_usd < cfg.min_book_depth_usd {
        return Err(BookReject::Depth);
    }
    Ok(BookCheck { spread, depth_usd })
}

/// Apply a batch of fresh CLOB midpoints to `PmState`, enforcing the 15m jump
/// threshold (8 pts for >=$500k liquidity, 12 pts otherwise), 2-poll sustained
/// direction streak, and 4h per-event cooldown. Returns at most one candidate
/// per parent event (largest `|delta|`).
fn evaluate_midpoint_updates(st: &mut PmState, mids: &HashMap<String, f64>, cfg: &PmConfig, now: i64) -> Vec<ShockCandidate> {
    let cooldown_ms = (cfg.cooldown_min as i64) * MINUTE_MS;
    let mut raw_candidates: Vec<ShockCandidate> = Vec::new();
    let markets = st.markets.clone();

    for m in markets {
        let Some(mid) = mids.get(&m.token_id).copied().filter(|p| p.is_finite() && (0.0..=1.0).contains(p)) else { continue };
        let hist = st.history.entry(m.token_id.clone()).or_default();
        let baseline = lookback_sample(hist, now);
        hist.push_back((now, mid));
        while hist.front().is_some_and(|&(ts, _)| now - ts > HISTORY_KEEP_MS) {
            hist.pop_front();
        }

        let Some((ref_ts, from_p)) = baseline else { continue };
        let delta = mid - from_p;
        let need = if m.liquidity_usd >= MAJOR_LIQ_USD { cfg.major_jump_pts / 100.0 } else { cfg.jump_pts / 100.0 };
        let dir: i8 = if delta >= need - 1e-9 {
            1
        } else if delta <= -need + 1e-9 {
            -1
        } else {
            0
        };
        if dir == 0 {
            st.pending_dir.remove(&m.token_id);
            continue;
        }
        let streak = match st.pending_dir.get(&m.token_id).copied() {
            Some((prev_dir, n, last_ts)) if prev_dir == dir && now - last_ts <= MAX_CONSECUTIVE_POLL_GAP_MS => n.saturating_add(1),
            _ => 1,
        };
        st.pending_dir.insert(m.token_id.clone(), (dir, streak, now));
        if streak < 2 {
            continue;
        }
        if st.event_cooldowns.get(m.event_key()).is_some_and(|&t| now - t < cooldown_ms) {
            st.suppressed_cooldown += 1;
            st.pending_dir.remove(&m.token_id);
            continue;
        }
        let window_min = ((now - ref_ts) / MINUTE_MS).max(1);
        raw_candidates.push(ShockCandidate { market: m, from_p, to_p: mid, delta, window_min });
    }

    // Keep only the strongest moving leg per parent event in a single poll so
    // complementary outcomes (e.g. Fed Hold vs Hike) do not double-fire.
    raw_candidates.sort_by(|a, b| b.delta.abs().total_cmp(&a.delta.abs()));
    let mut seen_events: HashSet<String> = HashSet::new();
    let mut out = Vec::new();
    for c in raw_candidates {
        if seen_events.insert(c.market.event_key().to_string()) {
            out.push(c);
        } else {
            st.suppressed_cooldown += 1;
            st.pending_dir.remove(&c.market.token_id);
        }
    }
    // Prune expired cooldowns so the map stays bounded.
    st.event_cooldowns.retain(|_, &mut t| now - t < cooldown_ms * 2);
    out
}

fn build_shock_item(c: &ShockCandidate, book: &BookCheck, now: i64) -> RawItem {
    let delta_pts = c.delta * 100.0;
    let polarity = polarity_hint(&c.market.question, &c.market.event_title, delta_pts);
    let title: String = format!(
        "Polymarket shock: '{}' moved {:.0}% -> {:.0}% ({:+.0} pts in {}m, ${:.0}k liq)",
        c.market.question,
        c.from_p * 100.0,
        c.to_p * 100.0,
        delta_pts,
        c.window_min,
        c.market.liquidity_usd / 1_000.0,
    )
    .chars()
    .take(MAX_TITLE_CHARS)
    .collect();
    let url = if !c.market.event_slug.is_empty() {
        format!("https://polymarket.com/event/{}", c.market.event_slug)
    } else {
        "https://polymarket.com".to_string()
    };
    let mut snippet_parts = vec![
        format!("Event: {}", c.market.event_title),
        format!(
            "CLOB 24h vol ${:.0}k, liquidity ${:.0}k, spread {:.1}c, pushed-side depth ${:.0}",
            c.market.volume24h_usd / 1_000.0,
            c.market.liquidity_usd / 1_000.0,
            book.spread * 100.0,
            book.depth_usd
        ),
    ];
    if let Some(hint) = polarity {
        snippet_parts.push(format!("Crypto polarity hint: {hint} (YES odds {:+.1} pts)", delta_pts));
    }
    let snippet: String = snippet_parts.join(" | ").chars().take(MAX_SNIPPET_CHARS).collect();
    let velocity_note = format!(
        "Polymarket CLOB shock {:+.1} pts in {}m (2-poll sustained, spread {:.1}c, depth ${:.0}, 24h vol ${:.0}k)",
        delta_pts,
        c.window_min,
        book.spread * 100.0,
        book.depth_usd,
        c.market.volume24h_usd / 1_000.0
    );
    let meta_json = json!({
        "marketId": c.market.market_id,
        "eventId": c.market.event_id,
        "question": c.market.question,
        "fromP": (c.from_p * 10_000.0).round() / 10_000.0,
        "toP": (c.to_p * 10_000.0).round() / 10_000.0,
        "deltaPts": (delta_pts * 10.0).round() / 10.0,
        "windowMin": c.window_min,
        "liquidityUsd": c.market.liquidity_usd.round(),
        "volume24hUsd": c.market.volume24h_usd.round(),
        "spread": (book.spread * 10_000.0).round() / 10_000.0,
        "depthUsd": book.depth_usd.round(),
        "polarityHint": polarity,
    });
    RawItem {
        lane: "pm",
        source: "Polymarket (PM)".to_string(),
        title,
        url,
        snippet,
        published_at: Some(now),
        baseline: false,
        bypass_prefilter: true,
        velocity_note: Some(velocity_note),
        meta_json: Some(meta_json),
        ..RawItem::default()
    }
}

fn fmt_usd_short(usd: f64) -> String {
    if usd >= 1_000_000.0 {
        format!("${:.2}M", usd / 1_000_000.0)
    } else {
        format!("${:.0}k", usd / 1_000.0)
    }
}

fn format_context_lines(markets: &[TrackedMarket], history: &HashMap<String, VecDeque<(i64, f64)>>, now: i64) -> Vec<String> {
    // Pick at most one representative market per event (preferring contested
    // 2%..98% odds so extreme 0.1% tails don't shadow the active Fed/BoJ leg).
    let mut by_event: HashMap<&str, (&TrackedMarket, f64)> = HashMap::new();
    for m in markets.iter().filter(|m| is_context_worthy(m)) {
        let Some(p) = history.get(&m.token_id).and_then(|h| h.back().map(|&(_, px)| px)).or(m.gamma_price) else {
            continue;
        };
        let key = m.event_key();
        let contested = (0.02..=0.98).contains(&p);
        by_event
            .entry(key)
            .and_modify(|(cur, cur_p)| {
                let cur_contested = (0.02..=0.98).contains(cur_p);
                let replace = (contested && !cur_contested) || (contested == cur_contested && m.liquidity_usd > cur.liquidity_usd);
                if replace {
                    *cur = m;
                    *cur_p = p;
                }
            })
            .or_insert((m, p));
    }

    let mut ranked: Vec<(&TrackedMarket, f64)> = by_event.into_values().collect();
    ranked.sort_by(|(a, _), (b, _)| b.liquidity_usd.total_cmp(&a.liquidity_usd));
    ranked
        .into_iter()
        .take(CONTEXT_LIMIT)
        .map(|(m, p)| {
            let delta = one_hour_delta_pts(history.get(&m.token_id), now, m.gamma_1h_change);
            let q: String = m.question.chars().take(90).collect();
            let liq = fmt_usd_short(m.liquidity_usd);
            match delta {
                Some(d) if d.abs() >= 0.05 => format!("{q}: {:.0}% ({:+.1} pts 1h, {liq} liq)", p * 100.0, d),
                _ => format!("{q}: {:.0}% ({liq} liq)", p * 100.0),
            }
        })
        .collect()
}

impl PmLane {
    pub fn new(http: reqwest::Client, cfg: PmConfig) -> Self {
        Self { http, cfg, state: Mutex::new(PmState::default()) }
    }

    #[allow(dead_code)]
    pub fn enabled(&self) -> bool {
        self.cfg.enabled
    }

    /// Two-loop poll: refresh Gamma universe every 15m, poll CLOB midpoints
    /// every ~45–60s, and verify live `/books` before emitting any shock item.
    pub async fn poll(&self) -> Vec<RawItem> {
        if !self.cfg.enabled {
            return Vec::new();
        }
        let now = now_ms();
        let need_universe = {
            let st = self.state.lock().unwrap();
            let empty_retry = st.markets.is_empty() && now - st.last_universe_attempt >= UNIVERSE_RETRY_MS;
            st.last_universe_attempt == 0 || now - st.last_universe_attempt >= UNIVERSE_REFRESH_MS || empty_retry
        };
        if need_universe {
            self.refresh_universe(now).await;
        }

        let token_ids: Vec<String> = {
            let mut st = self.state.lock().unwrap();
            if st.markets.is_empty() {
                return Vec::new();
            }
            if st.last_poll_attempt != 0 && now - st.last_poll_attempt < MIN_MIDPOINT_POLL_MS {
                return Vec::new();
            }
            st.last_poll_attempt = now;
            st.markets.iter().map(|m| m.token_id.clone()).collect()
        };

        let mids = match self.fetch_midpoints(&token_ids).await {
            Ok(m) => m,
            Err(e) => {
                self.record_error(now, format!("clob midpoints: {e}"));
                return Vec::new();
            }
        };

        let candidates = {
            let mut st = self.state.lock().unwrap();
            st.last_poll_ok = now;
            st.last_error = None;
            evaluate_midpoint_updates(&mut st, &mids, &self.cfg, now)
        };
        if candidates.is_empty() {
            return Vec::new();
        }

        let cand_tokens: Vec<String> = candidates.iter().map(|c| c.market.token_id.clone()).collect();
        let books = match self.fetch_books(&cand_tokens).await {
            Ok(b) => b,
            Err(e) => {
                self.record_error(now, format!("clob books: {e}"));
                return Vec::new();
            }
        };

        let mut out = Vec::new();
        let mut st = self.state.lock().unwrap();
        for c in candidates {
            let Some(book) = books.get(&c.market.token_id) else {
                st.suppressed_spread += 1;
                st.pending_dir.remove(&c.market.token_id);
                continue;
            };
            match evaluate_book(book, c.delta, &self.cfg) {
                Ok(check) => {
                    st.event_cooldowns.insert(c.market.event_key().to_string(), now);
                    st.pending_dir.remove(&c.market.token_id);
                    st.shocks_emitted += 1;
                    tracing::info!(
                        market = %c.market.question,
                        delta_pts = format!("{:+.1}", c.delta * 100.0),
                        window_min = c.window_min,
                        spread_c = format!("{:.1}", check.spread * 100.0),
                        depth_usd = format!("{:.0}", check.depth_usd),
                        "polymarket shock triggered"
                    );
                    out.push(build_shock_item(&c, &check, now));
                }
                Err(BookReject::Spread) => {
                    st.suppressed_spread += 1;
                    st.pending_dir.remove(&c.market.token_id);
                }
                Err(BookReject::Depth) => {
                    st.suppressed_depth += 1;
                    st.pending_dir.remove(&c.market.token_id);
                }
            }
        }
        out
    }

    async fn refresh_universe(&self, now: i64) {
        self.state.lock().unwrap().last_universe_attempt = now;
        let mut all_events: Vec<GammaEvent> = Vec::new();
        let mut ok_tags = 0usize;
        let mut first_err: Option<String> = None;

        for chunk in CURATED_TAGS.chunks(GAMMA_CONCURRENCY) {
            let futs = chunk.iter().map(|tag| self.fetch_gamma_tag(tag));
            for res in futures_util::future::join_all(futs).await {
                match res {
                    Ok(evs) => {
                        ok_tags += 1;
                        all_events.extend(evs);
                    }
                    Err(e) => {
                        if first_err.is_none() {
                            first_err = Some(e);
                        }
                    }
                }
            }
        }

        if ok_tags == 0 {
            self.record_error(now, format!("gamma universe: {}", first_err.unwrap_or_else(|| "no tags loaded".into())));
            return;
        }

        let (markets, uma_ids) = filter_gamma_events(&all_events, &self.cfg, now);
        let hydrate_ids: Vec<String> = {
            let mut st = self.state.lock().unwrap();
            let active_tokens: HashSet<&str> = markets.iter().map(|m| m.token_id.as_str()).collect();
            st.history.retain(|k, _| active_tokens.contains(k.as_str()));
            st.pending_dir.retain(|k, _| active_tokens.contains(k.as_str()));
            for id in uma_ids {
                if st.uma_suppressed_ids.len() < MAX_UMA_SET {
                    st.uma_suppressed_ids.insert(id);
                }
            }
            let to_hydrate: Vec<String> = markets
                .iter()
                .take(HYDRATE_TOP_N)
                .filter(|m| st.history.get(&m.token_id).is_none_or(VecDeque::is_empty))
                .map(|m| m.token_id.clone())
                .collect();
            st.markets = markets;
            st.last_universe_ok = now;
            st.last_error = None;
            to_hydrate
        };

        // Best-effort cold-start 1h history hydration for top liquid markets.
        for chunk in hydrate_ids.chunks(HYDRATE_CONCURRENCY) {
            let futs = chunk.iter().map(|tid| self.fetch_price_history(tid));
            let results = futures_util::future::join_all(futs).await;
            let mut st = self.state.lock().unwrap();
            for (tid, res) in chunk.iter().zip(results) {
                if let Ok(pts) = res {
                    let hist = st.history.entry(tid.clone()).or_default();
                    if hist.is_empty() {
                        for (ts_ms, p) in pts {
                            if now - ts_ms <= HISTORY_KEEP_MS && ts_ms <= now {
                                hist.push_back((ts_ms, p));
                            }
                        }
                    }
                }
            }
        }
    }

    async fn fetch_gamma_tag(&self, tag: &str) -> Result<Vec<GammaEvent>, String> {
        let url = format!("{GAMMA_EVENTS_URL}?active=true&closed=false&tag_slug={tag}&order=volume24hr&ascending=false&limit=50");
        let resp = self
            .http
            .get(url)
            .header("accept", "application/json")
            .timeout(GAMMA_TIMEOUT)
            .send()
            .await
            .map_err(|e| e.without_url().to_string())?;
        if !resp.status().is_success() {
            return Err(format!("HTTP {} for tag {tag}", resp.status().as_u16()));
        }
        let bytes = resp.bytes().await.map_err(|e| e.without_url().to_string())?;
        if bytes.len() > MAX_GAMMA_BYTES {
            return Err(format!("gamma response {} bytes for tag {tag}", bytes.len()));
        }
        serde_json::from_slice(&bytes).map_err(|e| format!("gamma json ({tag}): {e}"))
    }

    async fn fetch_midpoints(&self, token_ids: &[String]) -> Result<HashMap<String, f64>, String> {
        let body = Value::Array(token_ids.iter().map(|t| json!({ "token_id": t })).collect()).to_string();
        let resp = self
            .http
            .post(CLOB_MIDPOINTS_URL)
            .header("accept", "application/json")
            .header("content-type", "application/json")
            .body(body)
            .timeout(CLOB_TIMEOUT)
            .send()
            .await
            .map_err(|e| e.without_url().to_string())?;
        if !resp.status().is_success() {
            return Err(format!("HTTP {}", resp.status().as_u16()));
        }
        let bytes = resp.bytes().await.map_err(|e| e.without_url().to_string())?;
        if bytes.len() > MAX_CLOB_BYTES {
            return Err(format!("midpoints response {} bytes", bytes.len()));
        }
        let raw: HashMap<String, String> = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
        let mut out = HashMap::with_capacity(raw.len());
        for (k, v) in raw {
            if let Ok(p) = v.parse::<f64>() {
                if p.is_finite() && (0.0..=1.0).contains(&p) {
                    out.insert(k, p);
                }
            }
        }
        Ok(out)
    }

    async fn fetch_books(&self, token_ids: &[String]) -> Result<HashMap<String, ClobBook>, String> {
        let body = Value::Array(token_ids.iter().map(|t| json!({ "token_id": t })).collect()).to_string();
        let resp = self
            .http
            .post(CLOB_BOOKS_URL)
            .header("accept", "application/json")
            .header("content-type", "application/json")
            .body(body)
            .timeout(CLOB_TIMEOUT)
            .send()
            .await
            .map_err(|e| e.without_url().to_string())?;
        if !resp.status().is_success() {
            return Err(format!("HTTP {}", resp.status().as_u16()));
        }
        let bytes = resp.bytes().await.map_err(|e| e.without_url().to_string())?;
        if bytes.len() > MAX_CLOB_BYTES {
            return Err(format!("books response {} bytes", bytes.len()));
        }
        let books: Vec<ClobBook> = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
        Ok(books.into_iter().map(|b| (b.asset_id.clone(), b)).collect())
    }

    async fn fetch_price_history(&self, token_id: &str) -> Result<Vec<(i64, f64)>, String> {
        let url = format!("{CLOB_HISTORY_URL}?market={token_id}&interval=1h&fidelity=1");
        let resp = self
            .http
            .get(url)
            .header("accept", "application/json")
            .timeout(HISTORY_TIMEOUT)
            .send()
            .await
            .map_err(|e| e.without_url().to_string())?;
        if !resp.status().is_success() {
            return Err(format!("HTTP {}", resp.status().as_u16()));
        }
        let bytes = resp.bytes().await.map_err(|e| e.without_url().to_string())?;
        if bytes.len() > MAX_CLOB_BYTES {
            return Err(format!("history response {} bytes", bytes.len()));
        }
        let parsed: PriceHistoryResp = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
        let mut pts: Vec<(i64, f64)> = parsed
            .history
            .unwrap_or_default()
            .into_iter()
            .filter(|pt| pt.p.is_finite() && (0.0..=1.0).contains(&pt.p))
            .map(|pt| (pt.t * 1_000, pt.p))
            .collect();
        pts.sort_by_key(|&(t, _)| t);
        Ok(pts)
    }

    fn record_error(&self, now: i64, err: String) {
        let mut st = self.state.lock().unwrap();
        if now - st.last_fail_log >= FAIL_LOG_EVERY_MS {
            st.last_fail_log = now;
            tracing::warn!(error = %err, "polymarket lane error");
        }
        st.last_error = Some(err);
    }

    /// Up to 5 highest-liquidity tracked crypto/macro/security markets with
    /// live odds, 1h delta (when available), and liquidity for `decision_context`
    /// and `ai_trader::build_sheet`.
    pub fn context_lines(&self) -> Vec<String> {
        if !self.cfg.enabled {
            return Vec::new();
        }
        let st = self.state.lock().unwrap();
        format_context_lines(&st.markets, &st.history, now_ms())
    }

    /// Lane health & suppression counters for `GET /api/news/status`.
    pub fn status(&self) -> Value {
        let st = self.state.lock().unwrap();
        json!({
            "enabled": self.cfg.enabled,
            "trackedMarkets": st.markets.len(),
            "lastUniverseOk": st.last_universe_ok,
            "lastPollOk": st.last_poll_ok,
            "shocksEmitted": st.shocks_emitted,
            "suppressed": {
                "spread": st.suppressed_spread,
                "depth": st.suppressed_depth,
                "cooldown": st.suppressed_cooldown,
                "uma": st.uma_suppressed_ids.len(),
            },
            "error": st.last_error,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE_NOW: i64 = 1_796_580_000_000; // 2026-12-06T18:00:00Z

    fn mk_gamma_market(
        id: &str,
        tok: &str,
        question: &str,
        liq: f64,
        vol24: f64,
        end_date: &str,
        uma: Option<&str>,
    ) -> GammaMarket {
        GammaMarket {
            id: Some(json!(id)),
            question: Some(question.into()),
            condition_id: Some(format!("cond-{id}")),
            clob_token_ids: Some(json!(format!("[\"{tok}\",\"{tok}-no\"]"))),
            outcomes: Some(json!("[\"Yes\",\"No\"]")),
            outcome_prices: Some(json!("[\"0.35\",\"0.65\"]")),
            liquidity_num: Some(json!(liq)),
            liquidity: None,
            volume_24hr: Some(json!(vol24)),
            one_hour_price_change: Some(json!(0.02)),
            end_date: Some(end_date.into()),
            end_date_iso: None,
            uma_resolution_status: uma.map(String::from),
            active: Some(true),
            closed: Some(false),
            accepting_orders: Some(true),
            enable_order_book: Some(true),
        }
    }

    fn mk_gamma_event(id: &str, slug: &str, title: &str, tags: &[&str], markets: Vec<GammaMarket>) -> GammaEvent {
        GammaEvent {
            id: Some(json!(id)),
            slug: Some(slug.into()),
            title: Some(title.into()),
            active: Some(true),
            closed: Some(false),
            end_date: Some("2026-12-31T23:59:00Z".into()),
            tags: Some(tags.iter().map(|s| GammaTag { slug: Some((*s).into()) }).collect()),
            markets: Some(markets),
        }
    }

    fn mk_tracked(id: &str, event_id: &str, question: &str, event_title: &str, liq: f64) -> TrackedMarket {
        TrackedMarket {
            token_id: format!("tok-{id}"),
            market_id: id.into(),
            event_id: event_id.into(),
            event_slug: format!("ev-{event_id}"),
            event_title: event_title.into(),
            condition_id: format!("cond-{id}"),
            question: question.into(),
            liquidity_usd: liq,
            volume24h_usd: 150_000.0,
            gamma_price: Some(0.30),
            gamma_1h_change: Some(0.01),
        }
    }

    #[test]
    fn filters_spot_ladders_uma_short_expiry_illiquid_and_keeps_whitelisted() {
        let cfg = PmConfig::default();
        let events = vec![
            // Spot-price ladder -> excluded
            mk_gamma_event(
                "e1",
                "btc-price",
                "What price will Bitcoin hit in December?",
                &["crypto"],
                vec![mk_gamma_market("m1", "t1", "Will Bitcoin reach $48,000 in December?", 200_000.0, 200_000.0, "2026-12-31T23:59:00Z", None)],
            ),
            // UMA disputed -> excluded & counted in uma_ids
            mk_gamma_event(
                "e2",
                "satoshi-2026",
                "Will Satoshi move any Bitcoin by...?",
                &["crypto", "cryptography"],
                vec![mk_gamma_market("m2", "t2", "Will Satoshi move any Bitcoin in 2026?", 400_000.0, 6_000_000.0, "2026-12-31T23:59:00Z", Some("disputed"))],
            ),
            // Expiring < 24h -> excluded (BASE_NOW is 2026-12-06T18:00Z)
            mk_gamma_event(
                "e3",
                "ceasefire-dec7",
                "Israel x Iran ceasefire",
                &["geopolitics"],
                vec![mk_gamma_market("m3", "t3", "Israel x Iran ceasefire continues through Dec 7?", 100_000.0, 100_000.0, "2026-12-07T06:00:00Z", None)],
            ),
            // Sports tag -> excluded
            mk_gamma_event(
                "e4",
                "nfl-game",
                "Jaguars vs. Bears",
                &["sports", "nfl"],
                vec![mk_gamma_market("m4", "t4", "Will the Jaguars win on Dec 10?", 500_000.0, 1_000_000.0, "2026-12-11T00:00:00Z", None)],
            ),
            // Illiquid non-whitelisted -> excluded
            mk_gamma_event(
                "e5",
                "colombia-cb",
                "Central Bank of Colombia",
                &["economy"],
                vec![mk_gamma_market("m5", "t5", "Will the Central Bank of Colombia cut rates?", 30_000.0, 5_000.0, "2026-12-31T23:59:00Z", None)],
            ),
            // Whitelisted BoJ ($30k liq, low $4k vol24) -> KEPT via whitelist override
            mk_gamma_event(
                "e6",
                "boj-dec",
                "Bank of Japan Decision in December?",
                &["boj"],
                vec![mk_gamma_market("m6", "t6", "Will Bank of Japan hike 25bps in December?", 30_000.0, 4_000.0, "2026-12-19T00:00:00Z", None)],
            ),
            // Whitelisted RSA-2048 ($150k liq, $8k vol24) -> KEPT via whitelist override
            mk_gamma_event(
                "e7",
                "rsa-2048",
                "Will the RSA-2048 challenge number be factored by...?",
                &["cryptography"],
                vec![mk_gamma_market("m7", "t7", "Will the RSA-2048 challenge number be factored by March 2027?", 150_000.0, 8_000.0, "2027-03-31T23:59:00Z", None)],
            ),
            // Standard liquid Fed market -> KEPT
            mk_gamma_event(
                "e8",
                "fed-dec",
                "Fed Decision in December?",
                &["fed"],
                vec![mk_gamma_market("m8", "t8", "Will the Fed increase interest rates by 25 bps after the December 2026 meeting?", 1_200_000.0, 800_000.0, "2026-12-10T04:59:00Z", None)],
            ),
        ];

        let (kept, uma_ids) = filter_gamma_events(&events, &cfg, BASE_NOW);
        assert_eq!(uma_ids, vec!["m2"]);
        let ids: Vec<&str> = kept.iter().map(|m| m.market_id.as_str()).collect();
        assert_eq!(ids, vec!["m8", "m7", "m6"]);
    }

    #[test]
    fn requires_two_consecutive_polls_and_applies_major_8pt_threshold_and_4h_cooldown() {
        let cfg = PmConfig::default();
        let mut st = PmState::default();
        // Major liquid market ($800k -> 8 pt threshold) & standard market ($120k -> 12 pt threshold)
        st.markets = vec![
            mk_tracked("fed1", "ev-fed", "Will the Fed hike 25 bps in December?", "Fed Decision", 800_000.0),
            mk_tracked("fed2", "ev-fed", "Will the Fed hold rates in December?", "Fed Decision", 700_000.0),
            mk_tracked("cla1", "ev-cla", "Clarity Act signed into law in 2026?", "Clarity Act", 120_000.0),
        ];
        // Seed baseline 10m ago
        let t0 = BASE_NOW - 10 * MINUTE_MS;
        st.history.insert("tok-fed1".into(), VecDeque::from([(t0, 0.20)]));
        st.history.insert("tok-fed2".into(), VecDeque::from([(t0, 0.78)]));
        st.history.insert("tok-cla1".into(), VecDeque::from([(t0, 0.30)]));

        // Poll 1: fed1 +9 pts (>=8pt major), fed2 -9.5 pts (>=8pt major, same event), cla1 +10 pts (<12pt standard)
        let mids1 = HashMap::from([("tok-fed1".into(), 0.29), ("tok-fed2".into(), 0.685), ("tok-cla1".into(), 0.40)]);
        let c1 = evaluate_midpoint_updates(&mut st, &mids1, &cfg, BASE_NOW);
        assert!(c1.is_empty(), "single poll must not fire before 2-poll confirmation");

        // Poll 2 (+60s): sustained move; same-event dedup picks largest |delta| (fed2 at -9.5 pts)
        let t2 = BASE_NOW + MINUTE_MS;
        let mids2 = HashMap::from([("tok-fed1".into(), 0.29), ("tok-fed2".into(), 0.685), ("tok-cla1".into(), 0.43)]);
        let c2 = evaluate_midpoint_updates(&mut st, &mids2, &cfg, t2);
        assert_eq!(c2.len(), 1);
        assert_eq!(c2[0].market.market_id, "fed2");
        assert_eq!(st.suppressed_cooldown, 1, "second leg of same event suppressed");

        // Record cooldown on ev-fed; Poll 3 (+2m) must be suppressed by 4h cooldown,
        // while cla1 (which only first crossed 12pt on Poll 2) now fires on its 2nd poll!
        st.event_cooldowns.insert("ev-fed".into(), t2);
        let t3 = BASE_NOW + 2 * MINUTE_MS;
        let mids3 = HashMap::from([("tok-fed1".into(), 0.31), ("tok-fed2".into(), 0.66), ("tok-cla1".into(), 0.44)]);
        let c3 = evaluate_midpoint_updates(&mut st, &mids3, &cfg, t3);
        assert_eq!(c3.len(), 1);
        assert_eq!(c3[0].market.market_id, "cla1");

        // After 4h+1m, ev-fed cooldown expires (re-seed baseline so move is fresh)
        let t4 = t2 + 241 * MINUTE_MS;
        st.history.insert("tok-fed1".into(), VecDeque::from([(t4 - 10 * MINUTE_MS, 0.30)]));
        let mids4 = HashMap::from([("tok-fed1".into(), 0.40)]);
        assert!(evaluate_midpoint_updates(&mut st, &mids4, &cfg, t4).is_empty());
        let c5 = evaluate_midpoint_updates(&mut st, &mids4, &cfg, t4 + MINUTE_MS);
        assert_eq!(c5.len(), 1);
        assert_eq!(c5[0].market.market_id, "fed1");
    }

    #[test]
    fn book_check_enforces_spread_and_pushed_side_depth_across_unsorted_levels() {
        let cfg = PmConfig::default();
        // Wide spread (5c > 3c) -> rejected as Spread
        let wide = ClobBook {
            asset_id: "t1".into(),
            bids: Some(vec![ClobLevel { price: "0.40".into(), size: "20000".into() }]),
            asks: Some(vec![ClobLevel { price: "0.45".into(), size: "20000".into() }]),
        };
        assert_eq!(evaluate_book(&wide, 0.15, &cfg), Err(BookReject::Spread));

        // Tight spread with penny-jumper ($20 at 0.50) in front of deep wall ($5k at 0.49) -> PASS on UP jump
        let deep_up = ClobBook {
            asset_id: "t1".into(),
            bids: Some(vec![
                ClobLevel { price: "0.45".into(), size: "50000".into() },
                ClobLevel { price: "0.49".into(), size: "10000".into() }, // $4,900 inside 2c band
                ClobLevel { price: "0.50".into(), size: "40".into() },    // $20 penny-jumper
            ]),
            asks: Some(vec![
                ClobLevel { price: "0.99".into(), size: "100000".into() },
                ClobLevel { price: "0.51".into(), size: "1000".into() }, // best ask = 0.51 (spread = 1c)
            ]),
        };
        let ok = evaluate_book(&deep_up, 0.14, &cfg).unwrap();
        assert!((ok.spread - 0.01).abs() < 1e-9);
        assert!(ok.depth_usd > 4_900.0);

        // Same book on DOWN jump: ask depth within 2c is only 0.49 * 1000 = $490 < $2,000 -> rejected as Depth
        assert_eq!(evaluate_book(&deep_up, -0.14, &cfg), Err(BookReject::Depth));
    }

    #[test]
    fn builds_raw_item_with_polarity_hint_and_clean_context_lines() {
        let m_fed = mk_tracked("m1", "ev-fed", "Will the Fed increase interest rates by 25 bps in December?", "Fed Decision in December?", 1_250_000.0);
        let mut m_fed_tail = mk_tracked("m1b", "ev-fed", "Will the Fed decrease interest rates by 50+ bps in December?", "Fed Decision in December?", 1_400_000.0);
        m_fed_tail.gamma_price = Some(0.002); // extreme tail should lose to contested 30% leg in same event
        let m_fr = mk_tracked("m2", "ev-fr", "Will Marine Le Pen win the 2027 French presidential election?", "Next French Presidential Election", 900_000.0);
        let m_cla = mk_tracked("m3", "ev-cla", "Clarity Act (H.R.3633) signed into law in 2026?", "Clarity Act", 278_000.0);

        let mut hist: HashMap<String, VecDeque<(i64, f64)>> = HashMap::new();
        hist.insert("tok-m1".into(), VecDeque::from([(BASE_NOW - HOUR_MS, 0.25), (BASE_NOW, 0.37)]));

        let lines = format_context_lines(&[m_fed_tail, m_fed.clone(), m_fr, m_cla], &hist, BASE_NOW);
        assert_eq!(lines.len(), 2, "French election skipped and Fed event deduped to 1 line: {lines:?}");
        assert!(lines[0].contains("increase interest rates by 25 bps"));
        assert!(lines[0].contains("37% (+12.0 pts 1h, $1.25M liq)"));
        assert!(lines[1].contains("Clarity Act"));

        let cand = ShockCandidate { market: m_fed, from_p: 0.25, to_p: 0.37, delta: 0.12, window_min: 12 };
        let item = build_shock_item(&cand, &BookCheck { spread: 0.01, depth_usd: 8_500.0 }, BASE_NOW);
        assert_eq!(item.lane, "pm");
        assert_eq!(item.source, "Polymarket (PM)");
        assert!(item.bypass_prefilter);
        assert!(!item.baseline);
        assert!(item.title.starts_with("Polymarket shock: 'Will the Fed increase interest rates by 25 bps in December?' moved 25% -> 37% (+12 pts in 12m, $1250k liq)"));
        assert!(item.snippet.contains("Crypto polarity hint: bearish"));
        assert_eq!(item.meta_json.as_ref().unwrap()["polarityHint"], "bearish");
        assert_eq!(item.meta_json.as_ref().unwrap()["deltaPts"], 12.0);
        assert_eq!(polarity_hint("Clarity Act signed into law?", "Clarity Act", 14.0), Some("bullish"));
        assert_eq!(polarity_hint("Will the RSA-2048 challenge number be factored?", "RSA-2048", 15.0), Some("bearish"));
        assert_eq!(polarity_hint("Will the RSA-2048 challenge number be factored?", "RSA-2048", -15.0), Some("bullish"));
    }

    #[test]
    fn config_from_env_parses_off_and_clamps_bounds() {
        let off = PmConfig::from_env("off", 50_000.0, 12.0);
        assert!(!off.enabled);
        let on = PmConfig::from_env("on", 50_000.0, 12.0);
        assert!(on.enabled);
        assert_eq!(on.min_liq_usd, 50_000.0);
        assert_eq!(on.min_vol24h_usd, 25_000.0);
        assert_eq!(on.jump_pts, 12.0);
        assert!((on.major_jump_pts - 8.0).abs() < 1e-9);
    }
}
