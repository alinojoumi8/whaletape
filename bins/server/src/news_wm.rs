//! News Radar, step 1b: World Monitor, read over HTTP.
//!
//! World Monitor (a separate AGPL program, self-hosted) already gathers and
//! de-duplicates some ninety publishers and scores each article for source
//! credibility and corroboration. It is slow (its digest is cached for up to an
//! hour), so it is never the trigger here: it adds trust, breadth and macro
//! context to what the fast lane found. With no URL set nothing is asked, and
//! with it down the last good answer is kept.

use std::sync::RwLock;
use std::time::Duration;

use serde_json::{json, Value};
use tradoor_store::now_ms;

use crate::news_feeds::RawItem;
use crate::news_story::{clean_text, MAX_SNIPPET_CHARS, MAX_TITLE_CHARS};

const WM_TIMEOUT: Duration = Duration::from_secs(20);
/// Digest categories worth reading for markets; the rest is regional politics.
const FINANCE_VARIANT: &str = "finance";
const FULL_VARIANT_CATEGORIES: &[&str] = &["finance", "tech", "ai", "us", "gov", "energy", "commodities", "crisis"];

#[derive(Default)]
struct WmState {
    last_ok: i64,
    last_error: Option<String>,
    read_once: bool,
    context: Option<Value>,
    context_at: i64,
}

pub struct WorldMonitor {
    http: reqwest::Client,
    base: String,
    key: String,
    state: RwLock<WmState>,
}

/// The articles of one digest answer. `only` keeps the named categories; `None` keeps all.
pub fn parse_digest(val: &Value, only: Option<&[&str]>, baseline: bool) -> Vec<RawItem> {
    let Some(cats) = val["categories"].as_object() else { return Vec::new() };
    let mut out = Vec::new();
    for (name, cat) in cats {
        if only.is_some_and(|o| !o.contains(&name.as_str())) {
            continue;
        }
        let Some(items) = cat["items"].as_array() else { continue };
        for it in items {
            let title = clean_text(it["title"].as_str().unwrap_or(""), MAX_TITLE_CHARS);
            let source = clean_text(it["source"].as_str().unwrap_or(""), 80);
            if title.chars().count() < 12 || source.is_empty() {
                continue;
            }
            let published_at = it["publishedAt"].as_i64().filter(|t| *t > 0);
            out.push(RawItem {
                lane: "wm",
                source,
                title,
                url: it["link"].as_str().filter(|u| u.starts_with("http")).unwrap_or("").chars().take(1_000).collect(),
                snippet: clean_text(it["snippet"].as_str().unwrap_or(""), MAX_SNIPPET_CHARS),
                published_at,
                wm_credibility: it["credibilityScore"].as_i64().map(|v| v.clamp(0, 100) as i32),
                wm_corroboration: it["corroborationCount"].as_i64().map(|v| v.clamp(0, 10_000) as i32),
                wm_phase: it["storyMeta"]["phase"].as_str().map(|s| s.trim_start_matches("STORY_PHASE_").to_ascii_lowercase()),
                wm_threat_level: it["threat"]["level"].as_str().map(|s| s.trim_start_matches("THREAT_LEVEL_").to_ascii_lowercase()),
                baseline,
                ..RawItem::default()
            });
        }
    }
    out
}

/// A digest World Monitor itself marks stale or failed is not read.
pub fn digest_usable(val: &Value) -> bool {
    let cov = &val["coverage"];
    !cov["servedStale"].as_bool().unwrap_or(false) && cov["state"].as_str().is_none_or(|s| s != "failed")
}

/// The few macro numbers worth a line in a brief, out of three World Monitor answers.
pub fn compact_context(fear_greed: &Value, prediction: &Value, cross: &Value) -> Value {
    let crypto_fg = fear_greed["sentiment"]["inputsJson"]
        .as_str()
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .and_then(|v| v["cryptoFg"].as_f64());
    let vix = fear_greed["volatility"]["inputsJson"]
        .as_str()
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .and_then(|v| v["vix"].as_f64());
    let markets: Vec<Value> = prediction["markets"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter(|m| {
                    let t = m["title"].as_str().unwrap_or("").to_ascii_lowercase();
                    ["bitcoin", "btc", "ethereum", "crypto", "fed ", "rate cut", "recession", "inflation", "tariff", "sec "].iter().any(|k| t.contains(k))
                })
                .take(6)
                .map(|m| json!({ "title": clean_text(m["title"].as_str().unwrap_or(""), 120), "yes": m["yesPrice"] }))
                .collect()
        })
        .unwrap_or_default();
    let signals: Vec<Value> = cross["signals"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter(|s| s["severityScore"].as_i64().unwrap_or(0) >= 4)
                .take(5)
                .map(|s| json!({ "summary": clean_text(s["summary"].as_str().unwrap_or(""), 140), "severity": s["severityScore"] }))
                .collect()
        })
        .unwrap_or_default();
    json!({
        "fearGreed": { "score": fear_greed["compositeScore"], "label": fear_greed["compositeLabel"], "crypto": crypto_fg, "vix": vix },
        "predictionMarkets": markets,
        "crossSourceSignals": signals,
    })
}

/// World Monitor's Bitcoin regime board: a verdict and seven signals (trend, liquidity, fear-greed, ...).
pub fn compact_btc_regime(v: &Value) -> Value {
    if v["unavailable"].as_bool().unwrap_or(false) || !v["signals"].is_object() {
        return Value::Null;
    }
    let s = &v["signals"];
    let status = |k: &str| s[k]["status"].as_str().map(|x| clean_text(x, 40));
    json!({
        "verdict": v["verdict"].as_str().map(|x| clean_text(x, 20)),
        "bullish": v["bullishCount"], "total": v["totalCount"],
        "trend": status("technicalTrend"), "momentum": status("priceMomentum"), "liquidity": status("liquidity"),
        "macro": status("macroRegime"), "flow": status("flowStructure"), "hashRate": status("hashRate"),
        "fearGreed": s["fearGreed"]["value"], "mayerMultiple": s["technicalTrend"]["mayerMultiple"],
        "sma200": s["technicalTrend"]["sma200"],
    })
}

/// Stablecoin peg health. A depeg is one of the few news events that moves all of crypto at once.
pub fn compact_stablecoins(v: &Value) -> Value {
    let Some(coins) = v["stablecoins"].as_array() else { return Value::Null };
    let off: Vec<Value> = coins
        .iter()
        .filter(|c| c["pegStatus"].as_str().is_some_and(|p| p != "ON PEG") || c["deviation"].as_f64().is_some_and(|d| d.abs() >= 0.5))
        .map(|c| json!({ "symbol": c["symbol"].as_str().map(|x| clean_text(x, 12)), "price": c["price"], "deviationPct": c["deviation"], "status": c["pegStatus"].as_str().map(|x| clean_text(x, 20)) }))
        .collect();
    json!({
        "health": v["summary"]["healthStatus"].as_str().map(|x| clean_text(x, 20)),
        "depegged": v["summary"]["depeggedCount"],
        "totalCapUsd": v["summary"]["totalMarketCap"],
        "offPeg": off,
    })
}

/// Spot Bitcoin ETF flows. World Monitor estimates them from volume and price direction,
/// so this is a proxy for the US session's mood, not issuer creation data.
pub fn compact_etf_flows(v: &Value) -> Value {
    if v["summary"].is_null() {
        return Value::Null;
    }
    json!({
        "netDirection": v["summary"]["netDirection"].as_str().map(|x| clean_text(x, 20)),
        "estFlowUsd": v["summary"]["totalEstFlow"],
        "inflowCount": v["summary"]["inflowCount"], "outflowCount": v["summary"]["outflowCount"],
        "at": v["timestamp"].as_str().map(|x| clean_text(x, 30)),
        "estimated": true,
    })
}

impl WorldMonitor {
    /// `None` when no URL is set: the lane is off and nothing is ever asked.
    pub fn new(http: reqwest::Client, base: &str, key: &str) -> Option<Self> {
        let base = base.trim().trim_end_matches('/').to_string();
        if base.is_empty() {
            return None;
        }
        if !(base.starts_with("http://") || base.starts_with("https://")) {
            tracing::warn!("TRADOOR_WM_URL is not an http(s) address; the World Monitor lane is off");
            return None;
        }
        Some(Self { http, base, key: key.trim().to_string(), state: RwLock::new(WmState::default()) })
    }

    async fn get(&self, path: &str) -> Result<Value, String> {
        let mut req = self.http.get(format!("{}{path}", self.base)).timeout(WM_TIMEOUT);
        if !self.key.is_empty() {
            req = req.header("X-WorldMonitor-Key", &self.key);
        }
        let resp = req.send().await.map_err(|e| e.without_url().to_string())?;
        let status = resp.status();
        if !status.is_success() {
            return Err(format!("HTTP {}", status.as_u16()));
        }
        let bytes = resp.bytes().await.map_err(|e| e.without_url().to_string())?;
        serde_json::from_slice::<Value>(&bytes).map_err(|e| e.to_string())
    }

    /// The finance digest whole, and the market-relevant categories of the full one.
    pub async fn poll(&self) -> Vec<RawItem> {
        let baseline = !self.state.read().unwrap().read_once;
        let mut out = Vec::new();
        let mut error = None;
        for (variant, only) in [(FINANCE_VARIANT, None), ("full", Some(FULL_VARIANT_CATEGORIES))] {
            match self.get(&format!("/api/news/v1/list-feed-digest?variant={variant}&lang=en")).await {
                Ok(val) if digest_usable(&val) => out.extend(parse_digest(&val, only, baseline)),
                Ok(_) => error = Some(format!("{variant} digest is stale")),
                Err(e) => error = Some(format!("{variant} digest: {e}")),
            }
        }
        let mut st = self.state.write().unwrap();
        if out.is_empty() {
            let e = error.unwrap_or_else(|| "no items".to_string());
            if st.last_error.as_deref() != Some(e.as_str()) {
                tracing::warn!(error = %e, "World Monitor digest not read");
            }
            st.last_error = Some(e);
        } else {
            st.read_once = true;
            st.last_ok = now_ms();
            st.last_error = error;
        }
        out
    }

    /// Refresh the macro snapshot; a failed read keeps the one before it.
    pub async fn refresh_context(&self) {
        let (fg, pm, cs, ms, sc, etf) = tokio::join!(
            self.get("/api/market/v1/get-fear-greed-index"),
            self.get("/api/prediction/v1/list-prediction-markets"),
            self.get("/api/intelligence/v1/list-cross-source-signals"),
            self.get("/api/economic/v1/get-macro-signals"),
            self.get("/api/market/v1/list-stablecoin-markets"),
            self.get("/api/market/v1/list-etf-flows"),
        );
        if fg.is_err() && pm.is_err() && cs.is_err() && ms.is_err() && sc.is_err() && etf.is_err() {
            return;
        }
        let mut ctx = compact_context(&fg.unwrap_or(Value::Null), &pm.unwrap_or(Value::Null), &cs.unwrap_or(Value::Null));
        ctx["btcRegime"] = compact_btc_regime(&ms.unwrap_or(Value::Null));
        ctx["stablecoins"] = compact_stablecoins(&sc.unwrap_or(Value::Null));
        ctx["btcEtfFlows"] = compact_etf_flows(&etf.unwrap_or(Value::Null));
        let mut st = self.state.write().unwrap();
        st.context = Some(ctx);
        st.context_at = now_ms();
    }

    pub fn context(&self) -> Option<Value> {
        self.state.read().unwrap().context.clone()
    }

    pub fn status(&self) -> Value {
        let st = self.state.read().unwrap();
        json!({ "enabled": true, "lastOk": st.last_ok, "error": st.last_error, "contextAt": st.context_at })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Value {
        json!({
            "categories": {
                "crypto": { "items": [{
                    "source": "Reuters Crypto",
                    "title": "Trump Media transfers $25 million to cover Blockchain.com margin call, source says - Reuters",
                    "link": "https://news.google.com/rss/articles/abc?oc=5",
                    "publishedAt": 1_796_470_893_000_i64,
                    "isAlert": false, "importanceScore": 37, "credibilityScore": 96, "corroborationCount": 4,
                    "storyMeta": { "firstSeen": 1_796_427_730_098_i64, "mentionCount": 50, "sourceCount": 4, "phase": "STORY_PHASE_SUSTAINED" },
                    "threat": { "level": "THREAT_LEVEL_LOW", "category": "economic", "confidence": 0.9, "source": "llm" },
                    "snippet": "Trump Media transfers $25 million &nbsp;&nbsp; Reuters", "tickers": []
                }, { "source": "", "title": "No source, dropped as untraceable", "publishedAt": 1 }] },
                "africa": { "items": [{ "source": "X", "title": "A regional story that markets ignore", "publishedAt": 5 }] }
            },
            "coverage": { "state": "complete", "servedStale": false }
        })
    }

    #[test]
    fn parses_the_fields_we_keep() {
        let items = parse_digest(&sample(), Some(&["crypto"]), false);
        assert_eq!(items.len(), 1);
        let i = &items[0];
        assert_eq!((i.lane, i.source.as_str()), ("wm", "Reuters Crypto"));
        assert_eq!(i.published_at, Some(1_796_470_893_000));
        assert_eq!((i.wm_credibility, i.wm_corroboration), (Some(96), Some(4)));
        assert_eq!(i.wm_phase.as_deref(), Some("sustained"));
        assert_eq!(i.wm_threat_level.as_deref(), Some("low"));
        assert_eq!(i.snippet, "Trump Media transfers $25 million Reuters");
    }

    #[test]
    fn no_filter_reads_every_category() {
        assert_eq!(parse_digest(&sample(), None, true).len(), 2);
    }

    #[test]
    fn stale_or_failed_digest_is_not_used() {
        assert!(digest_usable(&sample()));
        assert!(!digest_usable(&json!({ "coverage": { "servedStale": true } })));
        assert!(!digest_usable(&json!({ "coverage": { "state": "failed" } })));
    }

    #[test]
    fn context_is_compact() {
        let fg = json!({ "compositeScore": 54.3, "compositeLabel": "Neutral",
            "sentiment": { "inputsJson": "{\"cryptoFg\":9}" }, "volatility": { "inputsJson": "{\"vix\":21.67}" } });
        let pm = json!({ "markets": [{ "title": "Bitcoin above 50k by March?", "yesPrice": 0.31 }, { "title": "Netanyahu out?", "yesPrice": 0.8 }] });
        let cs = json!({ "signals": [{ "summary": "Unrest surge", "severityScore": 5 }, { "summary": "minor", "severityScore": 2 }] });
        let c = compact_context(&fg, &pm, &cs);
        assert_eq!(c["fearGreed"]["crypto"], 9.0);
        assert_eq!(c["predictionMarkets"].as_array().unwrap().len(), 1);
        assert_eq!(c["crossSourceSignals"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn btc_regime_stablecoins_and_etf_flows_are_compact() {
        let ms = json!({ "verdict": "CASH", "bullishCount": 1, "totalCount": 7, "unavailable": false, "signals": {
            "technicalTrend": { "status": "BEARISH", "mayerMultiple": 0.6, "sma200": 70857 },
            "liquidity": { "status": "NORMAL" }, "fearGreed": { "status": "Extreme Fear", "value": 9 }, "priceMomentum": { "status": "WEAK" } } });
        let r = compact_btc_regime(&ms);
        assert_eq!((r["verdict"].as_str(), r["trend"].as_str(), r["fearGreed"].as_i64()), (Some("CASH"), Some("BEARISH"), Some(9)));
        assert!(r["flow"].is_null());
        assert!(compact_btc_regime(&json!({ "unavailable": true })).is_null());

        let sc = json!({ "summary": { "healthStatus": "HEALTHY", "depeggedCount": 0, "totalMarketCap": 2.5e11 }, "stablecoins": [
            { "symbol": "USDT", "price": 0.9991, "deviation": 0.09, "pegStatus": "ON PEG" },
            { "symbol": "USDE", "price": 0.97, "deviation": -3.0, "pegStatus": "DEPEGGED" } ] });
        let s = compact_stablecoins(&sc);
        assert_eq!(s["offPeg"].as_array().unwrap().len(), 1);
        assert_eq!(s["offPeg"][0]["symbol"], "USDE");

        let etf = json!({ "timestamp": "2026-12-06T00:06:08Z", "summary": { "netDirection": "NET OUTFLOW", "totalEstFlow": -552865966, "inflowCount": 0, "outflowCount": 10 } });
        let e = compact_etf_flows(&etf);
        assert_eq!((e["netDirection"].as_str(), e["estimated"].as_bool()), (Some("NET OUTFLOW"), Some(true)));
        assert!(compact_etf_flows(&Value::Null).is_null());
    }

    #[test]
    fn off_without_a_url() {
        let http = reqwest::Client::new();
        assert!(WorldMonitor::new(http.clone(), "  ", "k").is_none());
        assert!(WorldMonitor::new(http, "ftp://x", "k").is_none());
    }
}
