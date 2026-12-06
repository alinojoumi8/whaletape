//! News Radar, step 1d: direct real-time Hacker News lane (KAN-17).
//!
//! Hybrid architecture:
//! - Discovery: one Algolia `search_by_date` GET per poll (`created_at_i > now - 90m`,
//!   `points >= 15`), matching `FRESH_MS = 90m` while using ~0.8% of Algolia's
//!   10k req/hr quota and automatically excluding job posts.
//! - Trigger gate: excludes `Show/Ask/Launch/Tell HN`, tracks both lifetime
//!   velocity (`points / max(age_min, 2.0)`) and 10-minute sliding-window burst
//!   velocity (`Δpoints / Δmin`), and admits stories via either Path A
//!   (keyword-matched, 0-comment fast trigger) or Path B (keyword-bypass
//!   mega-velocity shock setting `bypass_prefilter = true`).
//! - Enrichment (triggered candidates only): fetches Firebase `item/{id}.json`
//!   plus top-3 HN-ranked `kids[]` to drop `dead`/`deleted`/non-story items or
//!   consensus-debunked hoaxes and inject top community comments into `snippet`.

use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::time::Duration;

use serde::Deserialize;
use serde_json::{json, Value};
use tradoor_store::now_ms;

use crate::news_classify::passes_prefilter;
use crate::news_feeds::RawItem;
use crate::news_story::{clean_text, MAX_SNIPPET_CHARS, MAX_TITLE_CHARS};

const ALGOLIA_SEARCH_URL: &str = "https://hn.algolia.com/api/v1/search_by_date";
const FIREBASE_ITEM_BASE: &str = "https://hacker-news.firebaseio.com/v0/item";
const ALGOLIA_TIMEOUT: Duration = Duration::from_secs(10);
const FIREBASE_TIMEOUT: Duration = Duration::from_secs(6);
const MAX_BODY_BYTES: usize = 1024 * 1024;
const FAIL_LOG_EVERY_MS: i64 = 60 * 60_000;

/// Aligns 1:1 with `FRESH_MS = 90m` in `news.rs`.
const WINDOW_SECS: i64 = 90 * 60;
/// Lower Algolia fetch floor so sub-threshold stories accumulate burst history.
const QUERY_MIN_POINTS: u32 = 15;
const BURST_WINDOW_SECS: i64 = 10 * 60;
/// Minimum interval between history samples for burst velocity (avoids 1-poll jitter).
const MIN_BURST_DT_SECS: i64 = 90;
const SEEN_TTL_MS: i64 = 6 * 60 * 60_000;
const TOP_COMMENTS_FETCH: usize = 3;
const MAX_COMMENT_CHARS: usize = 150;

pub const DEFAULT_MIN_POINTS: u32 = 20;
pub const DEFAULT_MIN_VEL: f64 = 1.5;
const DEFAULT_BURST_VEL: f64 = 3.0;
pub const DEFAULT_BYPASS_POINTS: u32 = 60;
pub const DEFAULT_BYPASS_VEL: f64 = 3.5;
const DEFAULT_BYPASS_BURST_VEL: f64 = 6.0;
const DEFAULT_BYPASS_COMMENTS: u32 = 10;

const EXCLUDED_PREFIXES: &[&str] = &["show hn", "ask hn", "launch hn", "tell hn"];

/// Unambiguous hoax/satire/debunk markers. Hard drop requires >=2 of top-3
/// HN-ranked comments to match (never drops on a single contrarian comment).
const DEBUNK_MARKERS: &[&str] = &[
    "april fools",
    "satire",
    "parody",
    "hoax",
    "debunked",
    "fake news",
    "editorialized",
    "completely false",
    "this is false",
    "this is fake",
    "proven false",
    "not true",
];

#[derive(Clone, Debug)]
pub struct HnConfig {
    pub enabled: bool,
    pub min_points: u32,
    pub min_vel: f64,
    pub burst_vel: f64,
    pub bypass_points: u32,
    pub bypass_vel: f64,
    pub bypass_burst_vel: f64,
    pub bypass_comments: u32,
}

impl Default for HnConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            min_points: DEFAULT_MIN_POINTS,
            min_vel: DEFAULT_MIN_VEL,
            burst_vel: DEFAULT_BURST_VEL,
            bypass_points: DEFAULT_BYPASS_POINTS,
            bypass_vel: DEFAULT_BYPASS_VEL,
            bypass_burst_vel: DEFAULT_BYPASS_BURST_VEL,
            bypass_comments: DEFAULT_BYPASS_COMMENTS,
        }
    }
}

impl HnConfig {
    /// Parse HN lane configuration from env inputs (`TRADOOR_NEWS_HN*`).
    pub fn from_env(mode: &str, min_points: u32, min_vel: f64, bypass_points: u32, bypass_vel: f64) -> Self {
        let low = mode.trim().to_ascii_lowercase();
        let enabled = !matches!(low.as_str(), "off" | "disabled" | "none" | "false" | "0");
        let min_points = min_points.clamp(5, 500);
        let min_vel = if min_vel.is_finite() { min_vel.clamp(0.2, 50.0) } else { DEFAULT_MIN_VEL };
        let bypass_points = bypass_points.clamp(20, 1_000);
        let bypass_vel = if bypass_vel.is_finite() { bypass_vel.clamp(0.5, 100.0) } else { DEFAULT_BYPASS_VEL };
        Self {
            enabled,
            min_points,
            min_vel,
            burst_vel: (min_vel * 2.0).max(DEFAULT_BURST_VEL),
            bypass_points,
            bypass_vel,
            bypass_burst_vel: (bypass_vel * 1.7).max(DEFAULT_BYPASS_BURST_VEL),
            bypass_comments: DEFAULT_BYPASS_COMMENTS,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Default)]
struct AlgoliaResponse {
    #[serde(default)]
    hits: Vec<AlgoliaHit>,
}

#[derive(Clone, Debug, Deserialize, Default)]
struct AlgoliaHit {
    #[serde(default, rename = "objectID")]
    object_id: String,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    points: Option<i64>,
    #[serde(default)]
    num_comments: Option<i64>,
    #[serde(default)]
    created_at_i: Option<i64>,
    #[serde(default, rename = "_tags")]
    tags: Vec<String>,
    #[serde(default)]
    story_text: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Default)]
struct FirebaseItem {
    #[serde(default, rename = "type")]
    kind: String,
    #[serde(default)]
    dead: bool,
    #[serde(default)]
    deleted: bool,
    #[serde(default)]
    descendants: u32,
    #[serde(default)]
    kids: Vec<u64>,
    #[serde(default)]
    text: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TriggerPath {
    Keyword,
    VelocityBypass,
}

#[derive(Clone, Debug)]
struct TriggeredCandidate {
    id: u64,
    title: String,
    url: Option<String>,
    story_text: String,
    points: u32,
    num_comments: u32,
    created_at_i: i64,
    age_min_raw: f64,
    v_avg: f64,
    v_burst: f64,
    path: TriggerPath,
    baseline: bool,
}

enum EnrichOutcome {
    Drop,
    Keep(Vec<String>),
}

#[derive(Default)]
struct HnState {
    read_once: bool,
    last_ok: i64,
    last_fail_log: i64,
    last_error: Option<String>,
    /// Story IDs that have already met trigger criteria (`id -> emitted_at_ms`).
    seen_ids: HashMap<u64, i64>,
    /// Sliding 10m `(timestamp_secs, points)` samples per active HN story ID.
    history: HashMap<u64, VecDeque<(i64, u32)>>,
    stories_seen: u64,
    stories_emitted: u64,
    dropped_skeptical: u64,
}

pub struct HnLane {
    http: reqwest::Client,
    cfg: HnConfig,
    state: Mutex<HnState>,
}

fn is_excluded_story(title: &str, tags: &[String]) -> bool {
    if tags.iter().any(|t| matches!(t.as_str(), "show_hn" | "ask_hn" | "job" | "poll")) {
        return true;
    }
    let low = title.trim().to_ascii_lowercase();
    EXCLUDED_PREFIXES.iter().any(|p| {
        low.strip_prefix(p).is_some_and(|rest| {
            rest.is_empty() || matches!(rest.chars().next(), Some(':' | ' ' | '-' | '–' | '—'))
        })
    })
}

fn compute_velocities(points: u32, created_at_i: i64, now_s: i64, samples: &VecDeque<(i64, u32)>) -> (f64, f64, f64) {
    let age_secs = (now_s - created_at_i).max(0);
    let age_min_raw = age_secs as f64 / 60.0;
    let age_min = age_min_raw.max(2.0);
    let v_avg = points as f64 / age_min;
    let mut v_burst = 0.0_f64;
    for &(t, p) in samples {
        let dt = now_s - t;
        if dt >= MIN_BURST_DT_SECS && dt <= BURST_WINDOW_SECS && points > p {
            let rate = (points - p) as f64 / (dt as f64 / 60.0);
            if rate > v_burst {
                v_burst = rate;
            }
        }
    }
    (age_min_raw, v_avg, v_burst)
}

#[allow(clippy::too_many_arguments)]
fn evaluate_trigger(
    title: &str,
    story_text: &str,
    points: u32,
    num_comments: u32,
    age_min_raw: f64,
    v_avg: f64,
    v_burst: f64,
    cfg: &HnConfig,
) -> Option<TriggerPath> {
    let cmt_vel = num_comments as f64 / age_min_raw.max(2.0);
    // Path B: keyword-bypass mega-velocity shock.
    let fast_bypass = points >= cfg.bypass_points
        && num_comments >= cfg.bypass_comments
        && (v_avg >= cfg.bypass_vel || v_burst >= cfg.bypass_burst_vel)
        && cmt_vel >= 0.5;
    let runaway_bypass = points >= 150 && num_comments >= 30 && v_avg >= 2.0;
    if fast_bypass || runaway_bypass {
        return Some(TriggerPath::VelocityBypass);
    }

    // Path A: keyword-matched fast trigger (0 comments needed on fast burst).
    if !passes_prefilter(title, story_text, false) {
        return None;
    }
    let fast_kw = points >= cfg.min_points && (v_avg >= cfg.min_vel || v_burst >= cfg.burst_vel);
    let steady_pts = cfg.min_points.saturating_add(15).max(35);
    let steady_vel = (cfg.min_vel * 0.5).max(0.75);
    let steady_kw = points >= steady_pts && num_comments >= 5 && v_avg >= steady_vel;
    if fast_kw || steady_kw {
        Some(TriggerPath::Keyword)
    } else {
        None
    }
}

fn is_debunked_by_comments(comments: &[String], total_comments: u32) -> bool {
    if total_comments < 5 || comments.len() < 2 {
        return false;
    }
    let hits = comments
        .iter()
        .filter(|c| {
            let low = c.to_ascii_lowercase();
            DEBUNK_MARKERS.iter().any(|m| low.contains(m))
        })
        .count();
    hits >= 2
}

fn extract_domain(url: Option<&str>) -> String {
    let Some(u) = url.filter(|u| u.starts_with("http")) else {
        return "news.ycombinator.com".to_string();
    };
    let rest = u.strip_prefix("https://").or_else(|| u.strip_prefix("http://")).unwrap_or(u);
    let host = rest.split('/').next().unwrap_or("").split(':').next().unwrap_or("");
    let host = host.strip_prefix("www.").unwrap_or(host);
    if host.is_empty() {
        "news.ycombinator.com".to_string()
    } else {
        host.to_string()
    }
}

fn format_velocity_note(cand: &TriggeredCandidate) -> String {
    let path = match cand.path {
        TriggerPath::Keyword => "keyword",
        TriggerPath::VelocityBypass => "velocity_bypass",
    };
    if cand.v_burst > 0.0 {
        format!(
            "HN {} pts in {:.0}m ({:.1} pts/m, burst {:.1}/m), {} comments [{}]",
            cand.points, cand.age_min_raw, cand.v_avg, cand.v_burst, cand.num_comments, path
        )
    } else {
        format!(
            "HN {} pts in {:.0}m ({:.1} pts/m), {} comments [{}]",
            cand.points, cand.age_min_raw, cand.v_avg, cand.num_comments, path
        )
    }
}

fn format_hn_snippet(cand: &TriggeredCandidate, domain: &str, top_comments: &[String]) -> String {
    let head = format!("HN {}pts/{}cmts ({:.1}/m, {domain})", cand.points, cand.num_comments, cand.v_avg);
    let full = if !top_comments.is_empty() {
        let joined: String = top_comments
            .iter()
            .enumerate()
            .map(|(i, c)| format!("[{}] {c}", i + 1))
            .collect::<Vec<_>>()
            .join(" | ");
        format!("{head} | Top comments: {joined}")
    } else if !cand.story_text.is_empty() {
        format!("{head} | {}", cand.story_text)
    } else {
        head
    };
    full.chars().take(MAX_SNIPPET_CHARS).collect()
}

fn build_raw_item(cand: &TriggeredCandidate, top_comments: &[String]) -> RawItem {
    let domain = extract_domain(cand.url.as_deref());
    let url = cand.url.clone().unwrap_or_else(|| format!("https://news.ycombinator.com/item?id={}", cand.id));
    let trigger_path = match cand.path {
        TriggerPath::Keyword => "keyword",
        TriggerPath::VelocityBypass => "velocity_bypass",
    };
    let snippet = format_hn_snippet(cand, &domain, top_comments);
    // Preserve Path A self-posts whose keyword match came from `story_text` once
    // `top_comments` replace `story_text` in `snippet`.
    let bypass_prefilter = cand.path == TriggerPath::VelocityBypass || !passes_prefilter(&cand.title, &snippet, false);
    RawItem {
        lane: "hn",
        source: "Hacker News".to_string(),
        title: cand.title.clone(),
        url,
        snippet,
        published_at: Some(cand.created_at_i * 1_000),
        baseline: cand.baseline,
        bypass_prefilter,
        velocity_note: Some(format_velocity_note(cand)),
        meta_json: Some(json!({
            "hnId": cand.id,
            "points": cand.points,
            "comments": cand.num_comments,
            "ageMin": (cand.age_min_raw * 10.0).round() / 10.0,
            "velocityPerMin": (cand.v_avg * 100.0).round() / 100.0,
            "burstPerMin": (cand.v_burst * 100.0).round() / 100.0,
            "triggerPath": trigger_path,
            "domain": domain,
            "topCommentsCount": top_comments.len(),
        })),
        ..RawItem::default()
    }
}

/// Process a batch of Algolia hits against lane state, returning only candidates
/// that crossed Path A or Path B.
///
/// Startup rule (`!st.read_once`): ONLY stories that already meet trigger
/// criteria are seeded into `seen_ids` (and marked `baseline: true`);
/// sub-threshold stories stay in `history` so a later breakout still fires.
fn process_hits(st: &mut HnState, cfg: &HnConfig, hits: Vec<AlgoliaHit>, now_ms: i64) -> Vec<TriggeredCandidate> {
    let now_s = now_ms / 1_000;
    let baseline = !st.read_once;
    st.seen_ids.retain(|_, &mut seen_at| now_ms - seen_at <= SEEN_TTL_MS);
    st.history.retain(|_, q| q.back().is_some_and(|(t, _)| now_s - *t <= WINDOW_SECS + BURST_WINDOW_SECS));
    st.stories_seen += hits.len() as u64;

    let mut out = Vec::new();
    for hit in hits {
        let Ok(id) = hit.object_id.parse::<u64>() else { continue };
        let title = clean_text(hit.title.as_deref().unwrap_or(""), MAX_TITLE_CHARS);
        if title.chars().count() < 12 || is_excluded_story(&title, &hit.tags) {
            continue;
        }
        let Some(created_at_i) = hit.created_at_i.filter(|&t| t > 0) else { continue };
        let age_secs = (now_s - created_at_i).max(0);
        if age_secs > WINDOW_SECS || st.seen_ids.contains_key(&id) {
            continue;
        }
        let points = hit.points.unwrap_or(0).max(0) as u32;
        let num_comments = hit.num_comments.unwrap_or(0).max(0) as u32;

        let samples = st.history.entry(id).or_default();
        let (age_min_raw, v_avg, v_burst) = compute_velocities(points, created_at_i, now_s, samples);
        if samples.back().is_none_or(|(t, _)| now_s - *t >= 30) {
            samples.push_back((now_s, points));
        }
        while samples.front().is_some_and(|(t, _)| now_s - *t > BURST_WINDOW_SECS) {
            samples.pop_front();
        }

        let story_text = clean_text(hit.story_text.as_deref().unwrap_or(""), MAX_SNIPPET_CHARS);
        let Some(path) = evaluate_trigger(&title, &story_text, points, num_comments, age_min_raw, v_avg, v_burst, cfg) else {
            continue;
        };

        st.seen_ids.insert(id, now_ms);
        out.push(TriggeredCandidate {
            id,
            title,
            url: hit.url.filter(|u| u.starts_with("http")),
            story_text,
            points,
            num_comments,
            created_at_i,
            age_min_raw,
            v_avg,
            v_burst,
            path,
            baseline,
        });
    }
    st.read_once = true;
    st.last_ok = now_ms;
    st.last_error = None;
    out
}

impl HnLane {
    pub fn new(http: reqwest::Client, cfg: HnConfig) -> Self {
        Self { http, cfg, state: Mutex::new(HnState::default()) }
    }

    pub fn enabled(&self) -> bool {
        self.cfg.enabled
    }

    /// Poll Algolia for rising recent stories and enrich triggered candidates via Firebase.
    pub async fn poll(&self) -> Vec<RawItem> {
        if !self.enabled() {
            return Vec::new();
        }
        let now = now_ms();
        let cutoff = (now / 1_000) - WINDOW_SECS;
        let fetch_min_pts = self.cfg.min_points.min(QUERY_MIN_POINTS);
        let url = format!("{ALGOLIA_SEARCH_URL}?tags=story&numericFilters=created_at_i%3E{cutoff},points%3E={fetch_min_pts}&hitsPerPage=50");

        let fetched: Result<AlgoliaResponse, String> = async {
            let resp = self.http.get(&url).timeout(ALGOLIA_TIMEOUT).send().await.map_err(|e| e.without_url().to_string())?;
            if !resp.status().is_success() {
                return Err(format!("HTTP {}", resp.status().as_u16()));
            }
            let bytes = resp.bytes().await.map_err(|e| e.without_url().to_string())?;
            if bytes.len() > MAX_BODY_BYTES {
                return Err(format!("response is {} bytes", bytes.len()));
            }
            serde_json::from_slice::<AlgoliaResponse>(&bytes).map_err(|e| e.to_string())
        }
        .await;

        let candidates = match fetched {
            Ok(resp) => {
                let mut st = self.state.lock().unwrap();
                process_hits(&mut st, &self.cfg, resp.hits, now)
            }
            Err(e) => {
                let mut st = self.state.lock().unwrap();
                if now - st.last_fail_log >= FAIL_LOG_EVERY_MS {
                    st.last_fail_log = now;
                    tracing::warn!(error = %e, "hacker news lane not read");
                }
                st.last_error = Some(e);
                return Vec::new();
            }
        };

        if candidates.is_empty() {
            return Vec::new();
        }

        let enriched = futures_util::future::join_all(candidates.iter().map(|c| self.enrich_candidate(c))).await;
        let mut items = Vec::new();
        let mut dropped = 0u64;
        for (cand, outcome) in candidates.iter().zip(enriched) {
            match outcome {
                EnrichOutcome::Drop => dropped += 1,
                EnrichOutcome::Keep(comments) => items.push(build_raw_item(cand, &comments)),
            }
        }
        let mut st = self.state.lock().unwrap();
        st.stories_emitted += items.len() as u64;
        st.dropped_skeptical += dropped;
        items
    }

    async fn fetch_firebase_item(&self, id: u64) -> Option<FirebaseItem> {
        let resp = self.http.get(format!("{FIREBASE_ITEM_BASE}/{id}.json")).timeout(FIREBASE_TIMEOUT).send().await.ok()?;
        if !resp.status().is_success() {
            return None;
        }
        let bytes = resp.bytes().await.ok()?;
        if bytes.len() > MAX_BODY_BYTES {
            return None;
        }
        serde_json::from_slice::<FirebaseItem>(&bytes).ok()
    }

    /// Fetch authoritative Firebase item state and top-3 HN-ranked `kids[]`.
    /// Fails open on transient Firebase network errors so a breaking shock is not lost.
    async fn enrich_candidate(&self, cand: &TriggeredCandidate) -> EnrichOutcome {
        let Some(fb) = self.fetch_firebase_item(cand.id).await else {
            return EnrichOutcome::Keep(Vec::new());
        };
        if fb.dead || fb.deleted || (!fb.kind.is_empty() && fb.kind != "story") {
            return EnrichOutcome::Drop;
        }
        let kid_ids = &fb.kids[..fb.kids.len().min(TOP_COMMENTS_FETCH)];
        let kid_items = futures_util::future::join_all(kid_ids.iter().map(|&kid| self.fetch_firebase_item(kid))).await;
        let top_comments: Vec<String> = kid_items
            .into_iter()
            .flatten()
            .filter(|c| !c.dead && !c.deleted)
            .filter_map(|c| {
                let cleaned = clean_text(c.text.as_deref().unwrap_or(""), MAX_COMMENT_CHARS);
                (!cleaned.is_empty()).then_some(cleaned)
            })
            .collect();
        let total_comments = fb.descendants.max(cand.num_comments);
        if is_debunked_by_comments(&top_comments, total_comments) {
            return EnrichOutcome::Drop;
        }
        EnrichOutcome::Keep(top_comments)
    }

    pub fn status(&self) -> Value {
        let st = self.state.lock().unwrap();
        json!({
            "enabled": self.enabled(),
            "lastOk": st.last_ok,
            "error": st.last_error,
            "storiesSeen": st.stories_seen,
            "storiesEmitted": st.stories_emitted,
            "droppedSkeptical": st.dropped_skeptical,
            "trackedInHistory": st.history.len(),
            "minPoints": self.cfg.min_points,
            "minVel": self.cfg.min_vel,
            "bypassPoints": self.cfg.bypass_points,
            "bypassVel": self.cfg.bypass_vel,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hit(id: u64, title: &str, points: i64, comments: i64, created_at_i: i64) -> AlgoliaHit {
        AlgoliaHit {
            object_id: id.to_string(),
            title: Some(title.to_string()),
            url: Some("https://www.anthropic.com/news/joint-statement-cryptography".to_string()),
            points: Some(points),
            num_comments: Some(comments),
            created_at_i: Some(created_at_i),
            tags: vec!["story".to_string()],
            story_text: None,
        }
    }

    #[test]
    fn excludes_show_ask_launch_tell_and_job_tags() {
        assert!(is_excluded_story("Show HN: Open-source Bitcoin wallet analyzer", &["story".into()]));
        assert!(is_excluded_story("Ask HN: Is quantum computing breaking encryption?", &["story".into()]));
        assert!(is_excluded_story("Launch HN: Crypto custody startup", &["story".into()]));
        assert!(is_excluded_story("Tell HN: Thanks for the feedback", &["story".into()]));
        assert!(is_excluded_story("Some ordinary title here", &["story".into(), "show_hn".into()]));
        assert!(is_excluded_story("Hiring senior crypto engineer", &["job".into()]));
        assert!(!is_excluded_story("Joint statement from Anthropic and OpenAI on cryptography", &["story".into()]));
    }

    #[test]
    fn path_a_triggers_fast_on_zero_comments_and_ignores_slow_noise() {
        let cfg = HnConfig::default();
        let now_s = 1_796_580_000_i64;
        // Ground-truth Dec 5 shock: 22 pts in 3 minutes, only 1 comment -> triggers Path A immediately.
        let mut st = HnState { read_once: true, ..HnState::default() };
        let shock = hit(50_775_641, "Joint statement from Anthropic and OpenAI on recent advances in cryptography", 22, 1, now_s - 180);
        let cands = process_hits(&mut st, &cfg, vec![shock], now_s * 1_000);
        assert_eq!(cands.len(), 1);
        assert_eq!(cands[0].path, TriggerPath::Keyword);
        assert!(!cands[0].baseline);

        // Slow educational/clickbait story: 25 pts in 45 min (0.55/m), 3 comments -> does NOT trigger.
        let slow = hit(50_785_772, "How encryption keys work in practice for beginners", 25, 3, now_s - 45 * 60);
        assert!(process_hits(&mut st, &cfg, vec![slow], now_s * 1_000).is_empty());
    }

    #[test]
    fn path_b_mega_velocity_bypasses_keywords() {
        let cfg = HnConfig::default();
        let now_s = 1_796_580_000_i64;
        let mut st = HnState { read_once: true, ..HnState::default() };
        // Non-keyword headline surging to 75 pts and 14 comments in 10 minutes -> Path B bypass.
        let novel = hit(99_001, "Global undersea cable cuts isolate major financial clearing houses", 75, 14, now_s - 600);
        let cands = process_hits(&mut st, &cfg, vec![novel], now_s * 1_000);
        assert_eq!(cands.len(), 1);
        assert_eq!(cands[0].path, TriggerPath::VelocityBypass);
        let item = build_raw_item(&cands[0], &["Multiple landing stations confirmed down.".into()]);
        assert!(item.bypass_prefilter);
        assert_eq!(item.lane, "hn");
        assert!(item.velocity_note.as_deref().unwrap_or("").contains("velocity_bypass"));
        assert!(item.snippet.contains("Top comments: [1] Multiple landing stations"));
        assert_eq!(item.meta_json.as_ref().unwrap()["triggerPath"], "velocity_bypass");
    }

    #[test]
    fn startup_only_seeds_already_triggered_stories_and_tracks_subthreshold_breakouts() {
        let cfg = HnConfig::default();
        let t0 = 1_796_580_000_i64;
        let mut st = HnState::default(); // read_once == false

        // Story A: 50m old, 200 pts / 80 cmts -> already meets Path B on startup.
        let already_hot = hit(1001, "Global undersea cable cuts isolate major financial clearing houses", 200, 80, t0 - 50 * 60);
        // Story B: 45m old, 16 pts / 1 cmt -> sub-threshold on startup (must NOT enter seen_ids!).
        let sleeper = hit(1002, "Cryptography rumors are getting more specific", 16, 1, t0 - 45 * 60);

        let first = process_hits(&mut st, &cfg, vec![already_hot.clone(), sleeper], t0 * 1_000);
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].id, 1001);
        assert!(first[0].baseline);
        assert!(st.seen_ids.contains_key(&1001));
        assert!(!st.seen_ids.contains_key(&1002));
        assert!(st.history.contains_key(&1002));

        // 4 minutes later: sleeper jumps 16 -> 32 pts (v_avg=0.65 < 1.5, cmts=3 < 5, pure v_burst=4.0 >= 3.0) -> triggers!
        // already_hot stays suppressed by seen_ids.
        let t1 = t0 + 4 * 60;
        let sleeper_exploded = hit(1002, "Cryptography rumors are getting more specific", 32, 3, t0 - 45 * 60);
        let second = process_hits(&mut st, &cfg, vec![already_hot, sleeper_exploded], t1 * 1_000);
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].id, 1002);
        assert!(!second[0].baseline);
        assert!(second[0].v_avg < cfg.min_vel);
        assert!(second[0].v_burst >= cfg.burst_vel);
    }

    #[test]
    fn path_a_self_post_sets_bypass_when_top_comments_replace_story_text() {
        let cfg = HnConfig::default();
        let now_s = 1_796_580_000_i64;
        let mut st = HnState { read_once: true, ..HnState::default() };
        // Title has no keyword, but self-post story_text mentions bitcoin/cryptography -> Path A triggers.
        let mut self_post = hit(88_001, "Independent audit notes from today's research session", 25, 4, now_s - 300);
        self_post.url = None;
        self_post.story_text = Some("We reproduced a critical Bitcoin private key recovery attack.".to_string());

        let cands = process_hits(&mut st, &cfg, vec![self_post], now_s * 1_000);
        assert_eq!(cands.len(), 1);
        assert_eq!(cands[0].path, TriggerPath::Keyword);

        // When top comments replace story_text in snippet, bypass_prefilter flips true so news.rs won't drop it.
        let item_with_comments = build_raw_item(&cands[0], &["Reproduced locally on two machines.".to_string()]);
        assert!(item_with_comments.bypass_prefilter);
        assert_eq!(item_with_comments.url, "https://news.ycombinator.com/item?id=88001");

        // Normal Path A story whose keyword is in title keeps bypass_prefilter == false.
        let title_kw = hit(88_002, "Joint statement from Anthropic and OpenAI on cryptography", 25, 4, now_s - 300);
        let cands2 = process_hits(&mut st, &cfg, vec![title_kw], now_s * 1_000);
        let item_title_kw = build_raw_item(&cands2[0], &["Reproduced locally.".to_string()]);
        assert!(!item_title_kw.bypass_prefilter);
    }

    #[test]
    fn debunk_check_requires_two_of_top_three_comments() {
        let one_skeptic = vec![
            "This headline is editorialized, read the actual paper.".to_string(),
            "Independent verification confirms the vulnerability is real.".to_string(),
            "Both labs confirmed this in their joint release.".to_string(),
        ];
        assert!(!is_debunked_by_comments(&one_skeptic, 20));

        let two_debunks = vec![
            "Confirmed April Fools joke from the author.".to_string(),
            "Total hoax, the repo is empty satire.".to_string(),
            "Funny read though.".to_string(),
        ];
        assert!(is_debunked_by_comments(&two_debunks, 20));
        // Too few total comments -> do not hard-drop early.
        assert!(!is_debunked_by_comments(&two_debunks, 3));
    }

    #[test]
    fn config_from_env_handles_disable_and_clamps() {
        assert!(!HnConfig::from_env("off", 20, 1.5, 60, 3.5).enabled);
        let c = HnConfig::from_env("on", 20, 1.5, 60, 3.5);
        assert!(c.enabled);
        assert_eq!((c.min_points, c.bypass_points), (20, 60));
        assert_eq!(extract_domain(Some("https://www.openai.com/index/post")), "openai.com");
        assert_eq!(extract_domain(None), "news.ycombinator.com");
    }
}
