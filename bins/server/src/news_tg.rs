//! News Radar, step 1c: public Telegram channels, read from their web preview
//! (`https://t.me/s/<channel>`). No account, no API key and no login: these
//! are the pages Telegram shows to anyone with a browser. Crypto desks post
//! here first ("JUST IN: ..."), often minutes before an article exists.
//!
//! The list is `TRADOOR_NEWS_TG_CHANNELS` (comma-separated handles; `off` for
//! none); without it the built-in list is used. Every built-in channel had
//! posts within the last day when it was added. Posts are run through the
//! keyword prefilter here, so chatter never reaches the models.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use tradoor_core::time::{days_from_civil, DAY};
use tradoor_store::now_ms;

use crate::news_classify::passes_prefilter;
use crate::news_feeds::RawItem;
use crate::news_story::{clean_text, MAX_SNIPPET_CHARS, MAX_TITLE_CHARS};

const TG_TIMEOUT: Duration = Duration::from_secs(12);
const MAX_PAGE_BYTES: usize = 3 * 1024 * 1024;
const FAIL_LOG_EVERY_MS: i64 = 60 * 60_000;
/// Maximum number of channel previews fetched in parallel (avoids Telegram 429s).
const TG_MAX_CONCURRENCY: usize = 4;

pub const DEFAULT_CHANNELS: &[&str] = &[
    "WatcherGuru",
    "TreeNewsFeed",
    "cointelegraph",
    "CoinDeskGlobal",
    "wublockchainenglish",
    "binance_announcements",
    "unfolded",
    "BitcoinMagazineTelegram",
    "financialjuice",
    "marketfeed",
    "BWEnews",
    "SolidIntel",
    "TheHackerNews",
    "investigations",
];

/// One post as the preview page shows it.
#[derive(Clone, Debug, PartialEq)]
pub struct TgPost {
    pub id: String,
    pub text_lines: Vec<String>,
    pub at_ms: Option<i64>,
}

/// A Telegram handle: 5-32 letters, digits and underscores.
pub fn valid_handle(h: &str) -> bool {
    (5..=32).contains(&h.len()) && h.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

pub fn channel_list(raw: &str) -> Vec<String> {
    let raw = raw.trim();
    if raw.eq_ignore_ascii_case("off") || raw.eq_ignore_ascii_case("none") {
        return Vec::new();
    }
    if raw.is_empty() {
        return DEFAULT_CHANNELS.iter().map(|s| (*s).to_string()).collect();
    }
    let mut out: Vec<String> = Vec::new();
    for h in raw.split(',').map(|h| h.trim().trim_start_matches('@')) {
        if valid_handle(h) && !out.iter().any(|x| x.eq_ignore_ascii_case(h)) {
            out.push(h.to_string());
        } else if !h.is_empty() {
            tracing::warn!(handle = h, "TRADOOR_NEWS_TG_CHANNELS: not a channel handle, skipped");
        }
    }
    out
}

/// `2026-12-05T21:35:16+00:00` (any offset) as epoch milliseconds.
pub fn parse_datetime(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.len() < 19 || b[4] != b'-' || b[7] != b'-' || b[10] != b'T' {
        return None;
    }
    let num = |a: usize, z: usize| s.get(a..z)?.parse::<i64>().ok();
    let (y, mo, d, h, mi, se) = (num(0, 4)?, num(5, 7)?, num(8, 10)?, num(11, 13)?, num(14, 16)?, num(17, 19)?);
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) || h > 23 || mi > 59 || se > 60 {
        return None;
    }
    let mut ms = days_from_civil(y, mo as u32, d as u32) * DAY + ((h * 60 + mi) * 60 + se) * 1000;
    let tz = &s[19..];
    let tz = tz.trim_start_matches(|c: char| c == '.' || c.is_ascii_digit());
    if let Some(sign) = tz.chars().next().filter(|c| *c == '+' || *c == '-') {
        let oh = tz.get(1..3)?.parse::<i64>().ok()?;
        let om = tz.get(4..6).and_then(|m| m.parse::<i64>().ok()).unwrap_or(0);
        let off = (oh * 60 + om) * 60_000;
        ms -= if sign == '+' { off } else { -off };
    }
    Some(ms)
}

/// The posts on one preview page, oldest first as Telegram lists them.
pub fn parse_preview(html: &str) -> Vec<TgPost> {
    let mut out = Vec::new();
    let marks: Vec<usize> = html.match_indices("data-post=\"").map(|(i, _)| i).collect();
    for (n, &start) in marks.iter().enumerate() {
        // Telegram service notices (e.g. "Channel pinned «...»") also carry `data-post` and
        // `tgme_widget_message_text`, with `service_message` on the enclosing `<div ...>` tag.
        let open_tag = html[..start].rfind('<').map_or("", |lt| &html[lt..start]);
        if open_tag.contains("service_message") {
            continue;
        }
        let end = marks.get(n + 1).copied().unwrap_or(html.len());
        let block = &html[start..end];
        let id_start = "data-post=\"".len();
        let Some(id_len) = block[id_start..].find('"') else { continue };
        let id = block[id_start..id_start + id_len].to_string();
        let Some(t0) = block.find("class=\"tgme_widget_message_text") else { continue };
        let Some(gt) = block[t0..].find('>') else { continue };
        let body_start = t0 + gt + 1;
        let Some(body_len) = block[body_start..].find("</div>") else { continue };
        let body = &block[body_start..body_start + body_len];
        let with_breaks = body.replace("<br/>", "\n").replace("<br>", "\n").replace("<br />", "\n");
        let text_lines: Vec<String> = with_breaks
            .split('\n')
            .map(|l| clean_text(l, MAX_SNIPPET_CHARS))
            .filter(|l| !l.is_empty() && !l.starts_with('@'))
            .collect();
        if text_lines.is_empty() {
            continue;
        }
        let at_ms = block.find("<time datetime=\"").and_then(|i| {
            let rest = &block[i + 16..];
            rest.find('"').and_then(|e| parse_datetime(&rest[..e]))
        });
        out.push(TgPost { id, text_lines, at_ms });
    }
    out
}

/// A post as an article: the first line is the headline, the rest the snippet.
pub fn post_to_item(handle: &str, post: &TgPost, baseline: bool) -> Option<RawItem> {
    let title: String = post.text_lines.first()?.chars().take(MAX_TITLE_CHARS).collect();
    if title.chars().count() < 12 {
        return None;
    }
    let snippet: String = post.text_lines[1..].join(" ").chars().take(MAX_SNIPPET_CHARS).collect();
    Some(RawItem {
        lane: "tg",
        source: format!("{handle} (Telegram)"),
        title,
        url: format!("https://t.me/{}", post.id),
        snippet,
        published_at: post.at_ms,
        baseline,
        ..RawItem::default()
    })
}

#[derive(Default)]
struct ChannelState {
    read_once: bool,
    last_ok: i64,
    last_fail_log: i64,
    last_error: Option<String>,
    posts_seen: u64,
    posts_kept: u64,
}

pub struct TgLane {
    http: reqwest::Client,
    channels: Vec<String>,
    state: Mutex<HashMap<String, ChannelState>>,
}

impl TgLane {
    pub fn new(http: reqwest::Client, channels: Vec<String>) -> Self {
        Self { http, channels, state: Mutex::new(HashMap::new()) }
    }

    pub fn channel_count(&self) -> usize {
        self.channels.len()
    }

    pub async fn poll(&self) -> Vec<RawItem> {
        let mut out = Vec::new();
        for chunk in self.channels.chunks(TG_MAX_CONCURRENCY) {
            let reads = chunk.iter().map(|c| self.read_one(c));
            out.extend(futures_util::future::join_all(reads).await.into_iter().flatten());
        }
        out
    }

    async fn read_one(&self, handle: &str) -> Vec<RawItem> {
        let baseline = !self.state.lock().unwrap().get(handle).is_some_and(|s| s.read_once);
        let result: Result<Vec<TgPost>, String> = async {
            let resp = self.http.get(format!("https://t.me/s/{handle}")).timeout(TG_TIMEOUT).send().await.map_err(|e| e.without_url().to_string())?;
            if !resp.status().is_success() {
                return Err(format!("HTTP {}", resp.status().as_u16()));
            }
            let bytes = resp.bytes().await.map_err(|e| e.without_url().to_string())?;
            if bytes.len() > MAX_PAGE_BYTES {
                return Err(format!("page is {} bytes", bytes.len()));
            }
            let posts = parse_preview(&String::from_utf8_lossy(&bytes));
            if posts.is_empty() {
                return Err("no posts on the preview page (private, renamed, or preview off)".to_string());
            }
            Ok(posts)
        }
        .await;

        let now = now_ms();
        let mut st = self.state.lock().unwrap();
        let s = st.entry(handle.to_string()).or_default();
        match result {
            Ok(posts) => {
                s.read_once = true;
                s.last_ok = now;
                s.last_error = None;
                let items: Vec<RawItem> = posts
                    .iter()
                    .filter_map(|p| post_to_item(handle, p, baseline))
                    // Channels post chatter too; only market words reach a story.
                    .filter(|i| passes_prefilter(&i.title, &i.snippet, false))
                    .collect();
                s.posts_seen += posts.len() as u64;
                s.posts_kept += items.len() as u64;
                items
            }
            Err(e) => {
                if now - s.last_fail_log >= FAIL_LOG_EVERY_MS {
                    s.last_fail_log = now;
                    tracing::warn!(channel = handle, error = %e, "telegram channel not read");
                }
                s.last_error = Some(e);
                Vec::new()
            }
        }
    }

    pub fn status(&self) -> serde_json::Value {
        let st = self.state.lock().unwrap();
        let channels: Vec<serde_json::Value> = self
            .channels
            .iter()
            .map(|c| {
                let s = st.get(c);
                serde_json::json!({
                    "channel": c,
                    "lastOk": s.map_or(0, |s| s.last_ok),
                    "error": s.and_then(|s| s.last_error.clone()),
                    "postsSeen": s.map_or(0, |s| s.posts_seen),
                    "postsKept": s.map_or(0, |s| s.posts_kept),
                })
            })
            .collect();
        serde_json::json!({ "channels": channels })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAGE: &str = r#"<div class="tgme_widget_message_wrap js-widget_message_wrap"><div class="tgme_widget_message js-widget_message" data-post="WatcherGuru/16596" data-view="x">
      <div class="tgme_widget_message_text js-message_text" dir="auto"><b>JUST IN:</b> Spot Bitcoin ETFs record over &#036;1,250,000,000 worth of net &#036;BTC outflows in the past 48 hours.<br/><br/><a href="https://t.me/WatcherGuru" target="_blank">@WatcherGuru</a></div>
      <a class="tgme_widget_message_date" href="https://t.me/WatcherGuru/16596"><time datetime="2026-12-05T18:46:25+00:00" class="time">18:46</time></a></div></div>
    <div class="tgme_widget_message_wrap js-widget_message_wrap"><div class="tgme_widget_message js-widget_message" data-post="WatcherGuru/16597" data-view="y">
      <div class="tgme_widget_message_photo_wrap"></div>
      <a class="tgme_widget_message_date"><time datetime="2026-12-05T19:00:00+00:00">19:00</time></a></div></div>
    <div class="tgme_widget_message_wrap"><div class="tgme_widget_message" data-post="WatcherGuru/16598">
      <div class="tgme_widget_message_text js-message_text" dir="auto"><b>JUST IN:</b> Over &#036;9,000,000,000 liquidated from the crypto market this week.<br/><br/>Longs: &#036;6.9 billion<br/>Shorts: &#036;2.2 billion<br/><tg-emoji emoji-id="1"><i class="emoji"><b>❗</b></i></tg-emoji><a href="https://watcherguru.com/alert/c9">watcherguru.com/alert/c9</a></div>
      <time datetime="2026-12-05T21:35:16+00:00">21:35</time></div></div>"#;

    #[test]
    fn parses_posts_and_skips_photo_only_ones() {
        let posts = parse_preview(PAGE);
        assert_eq!(posts.len(), 2);
        assert_eq!(posts[0].id, "WatcherGuru/16596");
        assert_eq!(posts[0].text_lines, vec!["JUST IN: Spot Bitcoin ETFs record over $1,250,000,000 worth of net $BTC outflows in the past 48 hours."]);
        assert_eq!(posts[0].at_ms, Some(1_796_496_385_000));
        assert_eq!(posts[1].text_lines[1], "Longs: $6.9 billion");
    }

    #[test]
    fn post_becomes_an_article() {
        let posts = parse_preview(PAGE);
        let item = post_to_item("WatcherGuru", &posts[1], false).unwrap();
        assert_eq!((item.lane, item.source.as_str()), ("tg", "WatcherGuru (Telegram)"));
        assert_eq!(item.title, "JUST IN: Over $9,000,000,000 liquidated from the crypto market this week.");
        assert!(item.snippet.starts_with("Longs: $6.9 billion Shorts: $2.2 billion"));
        assert_eq!(item.url, "https://t.me/WatcherGuru/16598");
        assert!(passes_prefilter(&item.title, &item.snippet, false));
    }

    #[test]
    fn datetimes_with_offsets() {
        assert_eq!(parse_datetime("2026-12-05T18:46:25+00:00"), Some(1_796_496_385_000));
        assert_eq!(parse_datetime("2026-12-05T20:46:25+02:00"), Some(1_796_496_385_000));
        assert_eq!(parse_datetime("2026-12-05T13:46:25-05:00"), Some(1_796_496_385_000));
        assert_eq!(parse_datetime("2026-12-05T18:46:25Z"), Some(1_796_496_385_000));
        assert_eq!(parse_datetime("yesterday"), None);
        assert_eq!(parse_datetime("2026-13-05T18:46:25+00:00"), None);
    }

    #[test]
    fn channel_list_rules() {
        assert_eq!(channel_list("").len(), DEFAULT_CHANNELS.len());
        assert!(channel_list("off").is_empty());
        assert_eq!(channel_list("@WatcherGuru, bad handle!, watcherguru, tree"), vec!["WatcherGuru"]);
    }

    #[test]
    fn skips_service_message_pinned_notices_but_keeps_regular_posts() {
        let html = r#"<div class="tgme_widget_message_wrap js-widget_message_wrap"><div class="tgme_widget_message text_not_supported_wrap service_message user-color-11 js-widget_message" data-post="solidintel/7079" data-view="e">
          <div class="tgme_widget_message_text js-message_text" dir="auto">Solid Intel pinned « INTEL: ETHEREUM FOUNDATION WARNS BN254 »</div>
          <time datetime="2026-12-06T14:50:10+00:00">14:50</time></div></div>
        <div class="tgme_widget_message_wrap js-widget_message_wrap"><div class="tgme_widget_message js-widget_message" data-post="solidintel/7080" data-view="f">
          <div class="tgme_widget_message_text js-message_text" dir="auto">INTEL: ETHEREUM FOUNDATION WARNS BN254 CRYPTOGRAPHY IS INSECURE (pinned in official blog)</div>
          <time datetime="2026-12-06T14:51:00+00:00">14:51</time></div></div>"#;
        let posts = parse_preview(html);
        assert_eq!(posts.len(), 1);
        assert_eq!(posts[0].id, "solidintel/7080");
        assert!(posts[0].text_lines[0].contains("BN254 CRYPTOGRAPHY IS INSECURE"));
    }

    #[test]
    fn default_channels_are_valid_unique_and_include_phase1_wires() {
        assert_eq!(DEFAULT_CHANNELS.len(), 14);
        let mut lower: Vec<String> = Vec::with_capacity(DEFAULT_CHANNELS.len());
        for &h in DEFAULT_CHANNELS {
            assert!(valid_handle(h), "invalid default handle: {h}");
            let lc = h.to_ascii_lowercase();
            assert!(!lower.contains(&lc), "duplicate default handle: {h}");
            lower.push(lc);
        }
        for required in ["BWEnews", "SolidIntel", "TheHackerNews", "investigations"] {
            assert!(DEFAULT_CHANNELS.contains(&required), "missing Phase 1 channel: {required}");
        }
        assert!(!lower.contains(&"zachxbt".to_string()), "ZachXBT is an alias of investigations and must not be duplicated");
    }
}
