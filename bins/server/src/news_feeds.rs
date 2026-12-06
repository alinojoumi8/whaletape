//! News Radar, step 1a: the fast lane. A short list of RSS and Atom feeds read
//! directly, each on its own conditional request, so a headline is here within
//! about a minute of the publisher listing it.
//!
//! The list is data: `TRADOOR_NEWS_FEEDS` names a JSON file of
//! `[{"name": "...", "url": "..."}]`; without it the built-in list is used.
//! Every built-in address answered 200 with items when it was added.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

use serde::Deserialize;
use tradoor_store::now_ms;

use crate::news_story::{clean_text, MAX_SNIPPET_CHARS, MAX_TITLE_CHARS};

const FEED_TIMEOUT: Duration = Duration::from_secs(12);
/// The largest feed body read; the rest is a broken or hostile feed.
const MAX_FEED_BYTES: usize = 2 * 1024 * 1024;
/// A failing feed is logged at most this often.
const FAIL_LOG_EVERY_MS: i64 = 60 * 60_000;
/// Newest items taken from one feed in one read.
const ITEMS_PER_READ: usize = 40;

const DEFAULT_FEEDS: &[(&str, &str)] = &[
    ("Cointelegraph", "https://cointelegraph.com/rss"),
    ("The Block", "https://www.theblock.co/rss.xml"),
    ("Decrypt", "https://decrypt.co/feed"),
    ("Bitcoin Magazine", "https://bitcoinmagazine.com/feed"),
    ("CryptoSlate", "https://cryptoslate.com/feed/"),
    ("Blockworks", "https://blockworks.co/feed"),
    ("DL News", "https://www.dlnews.com/arc/outboundfeeds/rss/"),
    ("Crypto Briefing", "https://cryptobriefing.com/feed/"),
    ("Federal Reserve", "https://www.federalreserve.gov/feeds/press_all.xml"),
    ("SEC", "https://www.sec.gov/news/pressreleases.rss"),
    ("CNBC Finance", "https://www.cnbc.com/id/10000664/device/rss/rss.html"),
];

/// One article as either lane found it, before it is stored.
#[derive(Clone, Debug, Default)]
pub struct RawItem {
    pub lane: &'static str,
    pub source: String,
    pub title: String,
    pub url: String,
    pub snippet: String,
    pub published_at: Option<i64>,
    pub wm_credibility: Option<i32>,
    pub wm_corroboration: Option<i32>,
    pub wm_phase: Option<String>,
    pub wm_threat_level: Option<String>,
    /// From the first read of a source after a start: old news, not an event.
    pub baseline: bool,
}

#[derive(Clone, Debug, Deserialize)]
pub struct FeedSpec {
    pub name: String,
    pub url: String,
}

#[derive(Default)]
struct FeedState {
    etag: Option<String>,
    last_modified: Option<String>,
    read_once: bool,
    last_ok: i64,
    last_fail_log: i64,
    last_error: Option<String>,
}

pub struct FastLane {
    http: reqwest::Client,
    feeds: Vec<FeedSpec>,
    state: Mutex<HashMap<String, FeedState>>,
}

/// The feed list: the file when it reads as one, the built-in list otherwise.
pub fn load_feed_list(path: &str) -> Vec<FeedSpec> {
    let path = path.trim();
    if !path.is_empty() {
        match std::fs::read_to_string(Path::new(path)).map_err(|e| e.to_string()).and_then(|s| serde_json::from_str::<Vec<FeedSpec>>(&s).map_err(|e| e.to_string())) {
            Ok(list) => {
                let list: Vec<FeedSpec> = list.into_iter().filter(|f| !f.name.trim().is_empty() && f.url.starts_with("http")).collect();
                if !list.is_empty() {
                    return list;
                }
                tracing::warn!(path, "news feed list is empty; using the built-in list");
            }
            Err(e) => tracing::warn!(path, error = %e, "news feed list not read; using the built-in list"),
        }
    }
    DEFAULT_FEEDS.iter().map(|(n, u)| FeedSpec { name: (*n).to_string(), url: (*u).to_string() }).collect()
}

/// Parse an RSS or Atom body into items, newest first.
pub fn parse_feed(source: &str, body: &[u8], baseline: bool) -> Vec<RawItem> {
    let Ok(feed) = feed_rs::parser::parse(body) else { return Vec::new() };
    let mut out: Vec<RawItem> = feed
        .entries
        .into_iter()
        .filter_map(|e| {
            let title = clean_text(&e.title.map(|t| t.content).unwrap_or_default(), MAX_TITLE_CHARS);
            if title.chars().count() < 12 {
                return None;
            }
            let url = e.links.first().map(|l| l.href.clone()).filter(|u| u.starts_with("http")).unwrap_or_default();
            let snippet = clean_text(&e.summary.map(|s| s.content).unwrap_or_default(), MAX_SNIPPET_CHARS);
            let published_at = e.published.or(e.updated).map(|d| d.timestamp().as_millisecond());
            Some(RawItem { lane: "fast", source: source.to_string(), title, url, snippet, published_at, baseline, ..RawItem::default() })
        })
        .collect();
    out.sort_by_key(|i| std::cmp::Reverse(i.published_at.unwrap_or(0)));
    out.truncate(ITEMS_PER_READ);
    out
}

impl FastLane {
    pub fn new(http: reqwest::Client, feeds: Vec<FeedSpec>) -> Self {
        Self { http, feeds, state: Mutex::new(HashMap::new()) }
    }

    pub fn feed_count(&self) -> usize {
        self.feeds.len()
    }

    /// Read every feed at once; one slow or dead feed costs the others nothing.
    pub async fn poll(&self) -> Vec<RawItem> {
        let reads = self.feeds.iter().map(|f| self.read_one(f));
        futures_util::future::join_all(reads).await.into_iter().flatten().collect()
    }

    async fn read_one(&self, feed: &FeedSpec) -> Vec<RawItem> {
        let (etag, modified, baseline) = {
            let st = self.state.lock().unwrap();
            let s = st.get(&feed.name);
            (s.and_then(|s| s.etag.clone()), s.and_then(|s| s.last_modified.clone()), !s.is_some_and(|s| s.read_once))
        };
        let mut req = self.http.get(&feed.url).timeout(FEED_TIMEOUT);
        if let Some(e) = &etag {
            req = req.header("if-none-match", e);
        }
        if let Some(m) = &modified {
            req = req.header("if-modified-since", m);
        }
        let result: Result<Vec<RawItem>, String> = async {
            let resp = req.send().await.map_err(|e| e.without_url().to_string())?;
            let status = resp.status();
            if status.as_u16() == 304 {
                return Ok(Vec::new());
            }
            if !status.is_success() {
                return Err(format!("HTTP {}", status.as_u16()));
            }
            let header = |name: &str| resp.headers().get(name).and_then(|v| v.to_str().ok()).map(String::from);
            let (new_etag, new_modified) = (header("etag"), header("last-modified"));
            let bytes = resp.bytes().await.map_err(|e| e.without_url().to_string())?;
            if bytes.len() > MAX_FEED_BYTES {
                return Err(format!("feed is {} bytes", bytes.len()));
            }
            let items = parse_feed(&feed.name, &bytes, baseline);
            if items.is_empty() {
                return Err("no items parsed".to_string());
            }
            let mut st = self.state.lock().unwrap();
            let s = st.entry(feed.name.clone()).or_default();
            s.etag = new_etag;
            s.last_modified = new_modified;
            Ok(items)
        }
        .await;

        let now = now_ms();
        let mut st = self.state.lock().unwrap();
        let s = st.entry(feed.name.clone()).or_default();
        match result {
            Ok(items) => {
                s.read_once = true;
                s.last_ok = now;
                s.last_error = None;
                items
            }
            Err(e) => {
                if now - s.last_fail_log >= FAIL_LOG_EVERY_MS {
                    s.last_fail_log = now;
                    tracing::warn!(feed = %feed.name, error = %e, "news feed not read");
                }
                s.last_error = Some(e);
                Vec::new()
            }
        }
    }

    /// Each feed's health, for the status endpoint.
    pub fn status(&self) -> serde_json::Value {
        let st = self.state.lock().unwrap();
        let feeds: Vec<serde_json::Value> = self
            .feeds
            .iter()
            .map(|f| {
                let s = st.get(&f.name);
                serde_json::json!({
                    "name": f.name,
                    "lastOk": s.map_or(0, |s| s.last_ok),
                    "error": s.and_then(|s| s.last_error.clone()),
                })
            })
            .collect();
        serde_json::json!({ "feeds": feeds })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RSS: &str = r#"<?xml version="1.0"?><rss version="2.0"><channel><title>T</title>
      <item><title>Bitcoin falls 6% after AI lab reports encryption flaws</title><link>https://example.com/a</link>
        <pubDate>Sat, 05 Dec 2026 20:00:00 GMT</pubDate><description>&lt;p&gt;Traders &amp;amp; funds sold.&lt;/p&gt;</description></item>
      <item><title>Too short</title><link>https://example.com/b</link></item>
      <item><title>Federal Reserve announces new liquidity facility for banks</title><link>https://example.com/c</link>
        <pubDate>Sat, 05 Dec 2026 21:00:00 GMT</pubDate></item>
    </channel></rss>"#;

    #[test]
    fn parses_rss_newest_first_and_drops_short_titles() {
        let items = parse_feed("Test", RSS.as_bytes(), false);
        assert_eq!(items.len(), 2);
        assert!(items[0].title.starts_with("Federal Reserve"));
        assert_eq!(items[1].url, "https://example.com/a");
        assert_eq!(items[1].snippet, "Traders & funds sold.");
        assert_eq!(items[1].published_at, Some(1_796_500_800_000));
        assert_eq!(items[0].lane, "fast");
    }

    #[test]
    fn bad_xml_is_no_items() {
        assert!(parse_feed("Test", b"not xml", false).is_empty());
    }

    #[test]
    fn built_in_list_when_no_file() {
        assert_eq!(load_feed_list("").len(), DEFAULT_FEEDS.len());
        assert_eq!(load_feed_list("/nonexistent/feeds.json").len(), DEFAULT_FEEDS.len());
    }
}
