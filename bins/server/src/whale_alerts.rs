//! Event-driven Confluence Alert Engine + In-App AI Microstructure Assistant API.
//!
//! 1. Background Confluence Scanner (`ConfluenceAlerts`):
//!    - Evaluates tracked coins every 60s via `whale_brief::build_coin_brief`.
//!    - Fires whenever `confluence.llmRecommended == true` (`anomalyCount >= 2` and
//!      `|score| >= 2` or `bias == "conflicted"`), gated by a per-coin cooldown
//!      (default 15m, bypassed immediately on directional bias flip or score jump >= 3).
//!    - Optionally enriches each alert with a crisp 3-line LLM read when `LlmClient`
//!      is configured; degrades cleanly to the deterministic confluence brief otherwise.
//!    - Dispatches via Tradoor's unified `Notifier` (Telegram + Discord + Web Push)
//!      to every owner watching that coin (`whale_watch.notify = TRUE`) and keeps the
//!      last 50 fired alerts in memory for `GET /api/whales/confluence-alerts`.
//! 2. In-App AI Microstructure Endpoints:
//!    - `GET  /api/whales/ai/status`
//!    - `POST /api/whales/ai/ask`
//!    - `GET  /api/whales/confluence-alerts`
//!    - `POST /api/whales/confluence-alerts/test`

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tradoor_core::format::format_price;
use tradoor_store::now_ms;

use crate::api::{owner, ApiError, ApiResult, AppState};
use crate::limits::{self, AI_ASK, AI_GLOBAL};
use crate::llm::{ChatTurn, LlmProvider};
use crate::telegram;
use crate::whale_brief::{build_coin_brief, build_confluence_scan, render_brief_markdown};
use crate::whales::valid_coin;

const SCAN_INTERVAL: Duration = Duration::from_secs(60);
const INITIAL_WARMUP: Duration = Duration::from_secs(20);
const DEFAULT_COOLDOWN_MIN: u64 = 15;
const MAX_RECENT_ALERTS: usize = 50;
const MAX_HISTORY_TURNS: usize = 8;
const MAX_TURN_CHARS: usize = 1200;
const MAX_QUESTION_CHARS: usize = 1000;

const ALERT_LLM_SYSTEM: &str = "\
You are a concise quantitative crypto orderflow analyst inside WhaleTape. \
Write a tight 3-bullet trader note (max 90 words total) based ONLY on the provided live microstructure brief. \
Bullet 1: dominant flow & OI regime. \
Bullet 2: primary squeeze, absorption, or trap risk. \
Bullet 3: concrete bullish/bearish invalidation price levels from the brief. \
Never invent numbers, news, or prices not present in the data. Plain text bullets starting with '• '.";

const CHAT_LLM_SYSTEM: &str = "\
You are WhaleTape AI, a quantitative crypto microstructure analyst embedded in a live trading terminal. \
You answer using ONLY the live microstructure brief (and optional multi-coin scan) provided with the user's question: \
TWAP slicers, Spot-vs-Perp whale/retail CVD + z-scores, Session Whale Buy/Sell VWAP, 9-venue OI NL/NS attribution, \
+/-0.5/1.0/2.5% orderbook depth imbalance percentiles, 10ms icebergs, 5ms cross-venue sweeps, Hyperliquid whale entries/liqs/orders, \
1h on-chain flows, 1h liquidations, and Cross-Venue L/S ratio. \
Rules:\n\
1. Be direct, crisp, and actionable. Use short markdown headings or bullets.\n\
2. Cite exact figures and price levels from the live data; never fabricate numbers or macro news.\n\
3. Explicitly call out conflicting signals (e.g., spot buying vs perp shorting, or [COVERAGE SHORT] depth warnings).\n\
4. Frame trade ideas as conditional scenarios with concrete invalidation levels — never give financial advice.";

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfluenceAlertRecord {
    pub id: String,
    pub at: i64,
    pub coin: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub price: Option<f64>,
    pub bias: String,
    pub score: i32,
    pub anomaly_count: usize,
    pub bullish_factors: Vec<String>,
    pub bearish_factors: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ai_summary: Option<String>,
    pub delivered_owners: usize,
}

#[derive(Clone, Debug)]
pub struct CooldownEntry {
    pub at: i64,
    pub bias: String,
    pub score: i32,
}

pub struct ConfluenceAlerts {
    cooldown_ms: i64,
    recent: Mutex<VecDeque<ConfluenceAlertRecord>>,
    last_fired: Mutex<HashMap<String, CooldownEntry>>,
}

impl ConfluenceAlerts {
    pub fn new(cooldown_min: u64) -> Arc<Self> {
        let mins = cooldown_min.clamp(1, 240);
        Arc::new(Self {
            cooldown_ms: (mins as i64) * 60_000,
            recent: Mutex::new(VecDeque::with_capacity(MAX_RECENT_ALERTS)),
            last_fired: Mutex::new(HashMap::new()),
        })
    }

    pub fn cooldown_min(&self) -> u64 {
        (self.cooldown_ms / 60_000).max(1) as u64
    }

    pub fn recent(&self, coin: Option<&str>, limit: usize) -> Vec<ConfluenceAlertRecord> {
        let cap = limit.clamp(1, MAX_RECENT_ALERTS);
        let Ok(guard) = self.recent.lock() else { return Vec::new() };
        guard
            .iter()
            .filter(|r| coin.is_none_or(|c| r.coin.eq_ignore_ascii_case(c)))
            .take(cap)
            .cloned()
            .collect()
    }

    pub fn recent_count(&self) -> usize {
        self.recent.lock().map(|g| g.len()).unwrap_or(0)
    }

    fn record(&self, rec: ConfluenceAlertRecord) {
        if let Ok(mut guard) = self.recent.lock() {
            if guard.len() >= MAX_RECENT_ALERTS {
                guard.pop_back();
            }
            guard.push_front(rec);
        }
    }

    fn check_and_mark(&self, coin: &str, bias: &str, score: i32, anomaly_count: usize, now: i64) -> bool {
        let Ok(mut map) = self.last_fired.lock() else { return false };
        let prev = map.get(coin);
        if !should_fire_confluence(bias, score, anomaly_count, prev, now, self.cooldown_ms) {
            return false;
        }
        map.insert(coin.to_string(), CooldownEntry { at: now, bias: bias.to_string(), score });
        true
    }
}

/// Pure trigger & cooldown gate for event-driven confluence alerts.
pub fn should_fire_confluence(
    bias: &str,
    score: i32,
    anomaly_count: usize,
    prev: Option<&CooldownEntry>,
    now: i64,
    cooldown_ms: i64,
) -> bool {
    if anomaly_count < 2 {
        return false;
    }
    let actionable = score.abs() >= 2 || bias == "conflicted";
    if !actionable {
        return false;
    }
    let Some(last) = prev else {
        return true;
    };
    if now - last.at >= cooldown_ms {
        return true;
    }
    // Bypass cooldown immediately on directional flip or sharp conviction jump.
    let flipped = (last.bias == "bullish" && bias == "bearish")
        || (last.bias == "bearish" && bias == "bullish")
        || (last.bias != "conflicted" && bias == "conflicted");
    let strengthened = (score.abs() - last.score.abs()) >= 3 && bias == last.bias;
    flipped || strengthened
}

fn fmt_alert_price(p: f64) -> String {
    let a = p.abs();
    let d = if a >= 100.0 {
        2
    } else if a >= 1.0 {
        4
    } else if a >= 0.01 {
        5
    } else {
        6
    };
    format_price(p, Some(d))
}

/// Format a crisp Telegram / Discord / Web Push confluence alert message.
pub fn format_confluence_alert_text(
    coin: &str,
    price: Option<f64>,
    bias: &str,
    score: i32,
    anomaly_count: usize,
    bull_factors: &[String],
    bear_factors: &[String],
    ai_summary: Option<&str>,
    at: i64,
    utc_offset: i32,
    is_test: bool,
) -> String {
    let icon = match bias {
        "bullish" => "🟢",
        "bearish" => "🔴",
        "conflicted" => "⚡",
        _ => "⚪",
    };
    let prefix = if is_test { "[TEST] " } else { "" };
    let px = price.map_or_else(|| "n/a".to_string(), fmt_alert_price);
    let mut lines = vec![format!(
        "{prefix}{icon} WhaleTape Confluence — {coin} · {} ({score:+}, {anomaly_count} signals)",
        bias.to_uppercase()
    )];
    lines.push(format!("Mark: {px} · {}", telegram::stamp(at, utc_offset)));
    if !bull_factors.is_empty() {
        lines.push(String::new());
        lines.push("Bullish:".into());
        for f in bull_factors.iter().take(4) {
            lines.push(format!("+ {f}"));
        }
    }
    if !bear_factors.is_empty() {
        lines.push(String::new());
        lines.push("Bearish:".into());
        for f in bear_factors.iter().take(4) {
            lines.push(format!("- {f}"));
        }
    }
    if let Some(ai) = ai_summary.map(str::trim).filter(|s| !s.is_empty()) {
        lines.push(String::new());
        lines.push("AI Read:".into());
        lines.push(ai.to_string());
    }
    lines.join("\n")
}

/// Spawn the background event-driven confluence scanner task.
pub fn start(state: AppState) {
    tokio::spawn(async move {
        let mut shutdown = state.shutdown.clone();
        // Let live trade/book streams warm up before scanning.
        tokio::select! {
            () = tokio::time::sleep(INITIAL_WARMUP) => {}
            _ = shutdown.changed() => return,
        }
        let mut ticker = tokio::time::interval(SCAN_INTERVAL);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = ticker.tick() => {
                    if let Err(e) = scan_once(&state).await {
                        tracing::debug!(error = %e, "confluence alert scan tick");
                    }
                }
                _ = shutdown.changed() => {
                    if *shutdown.borrow() {
                        break;
                    }
                }
            }
        }
    });
}

async fn watched_owners_by_coin(pool: &deadpool_postgres::Pool) -> HashMap<String, Vec<String>> {
    let mut out: HashMap<String, Vec<String>> = HashMap::new();
    let Ok(client) = pool.get().await else { return out };
    let Ok(rows) = client
        .query("SELECT owner, coin FROM whale_watch WHERE notify = TRUE", &[])
        .await
    else {
        return out;
    };
    for r in rows {
        let owner: String = r.get(0);
        let coin: String = r.get(1);
        out.entry(coin).or_default().push(owner);
    }
    out
}

async fn scan_once(state: &AppState) -> anyhow::Result<()> {
    let mut coins: Vec<String> = state
        .whales
        .as_ref()
        .map(|w| w.tracked_coins())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| vec!["BTC".into(), "ETH".into(), "SOL".into()]);
    let watchers = watched_owners_by_coin(&state.work).await;
    for c in watchers.keys() {
        if !coins.iter().any(|x| x == c) {
            coins.push(c.clone());
        }
    }

    for coin in coins {
        let brief = build_coin_brief(state, &coin, 15, false).await;
        let conf = &brief["confluence"];
        let bias = conf["bias"].as_str().unwrap_or("neutral");
        let score = conf["score"].as_i64().unwrap_or(0) as i32;
        let anomaly_count = conf["anomalyCount"].as_u64().unwrap_or(0) as usize;
        let now = now_ms();

        if !state.confluence_alerts.check_and_mark(&coin, bias, score, anomaly_count, now) {
            continue;
        }

        let bull: Vec<String> = conf["bullishFactors"]
            .as_array()
            .map(|a| a.iter().filter_map(Value::as_str).map(String::from).collect())
            .unwrap_or_default();
        let bear: Vec<String> = conf["bearishFactors"]
            .as_array()
            .map(|a| a.iter().filter_map(Value::as_str).map(String::from).collect())
            .unwrap_or_default();
        let price = brief["price"].as_f64();

        // Enrich with a short LLM interpretation when any provider is configured (auto-failover enabled).
        let ai_summary = if state.llm.is_configured() {
            let md = render_brief_markdown(&brief);
            let turns = [ChatTurn { role: "user".into(), content: md }];
            match state.llm.complete(None, ALERT_LLM_SYSTEM, &turns, 240).await {
                Ok((_, _, text)) => Some(text),
                Err(e) => {
                    tracing::warn!(coin = %coin, error = %e, "llm confluence alert summary failed; sending deterministic alert");
                    None
                }
            }
        } else {
            None
        };

        let recipients = watchers.get(&coin).cloned().unwrap_or_default();
        let mut delivered = 0usize;
        if let Some(notify) = &state.notify {
            for own in &recipients {
                let c_ref = coin.clone();
                let b_str = bias.to_string();
                let bull_c = bull.clone();
                let bear_c = bear.clone();
                let ai_c = ai_summary.clone();
                notify
                    .send_to_owner(own, move |offset| {
                        format_confluence_alert_text(
                            &c_ref,
                            price,
                            &b_str,
                            score,
                            anomaly_count,
                            &bull_c,
                            &bear_c,
                            ai_c.as_deref(),
                            now,
                            offset,
                            false,
                        )
                    })
                    .await;
                delivered += 1;
            }
        }

        tracing::info!(
            coin = %coin,
            bias,
            score,
            anomalies = anomaly_count,
            delivered,
            ai = ai_summary.is_some(),
            "confluence alert triggered"
        );
        state.confluence_alerts.record(ConfluenceAlertRecord {
            id: format!("conf:{coin}:{now}"),
            at: now,
            coin,
            price,
            bias: bias.to_string(),
            score,
            anomaly_count,
            bullish_factors: bull,
            bearish_factors: bear,
            ai_summary,
            delivered_owners: delivered,
        });
    }
    Ok(())
}

// ---------------------------------------------------------------- HTTP Handlers

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecentAlertsParams {
    pub coin: Option<String>,
    pub limit: Option<usize>,
}

/// `GET /api/whales/confluence-alerts?coin=BTC&limit=20`
pub async fn get_confluence_alerts(
    State(state): State<AppState>,
    Query(p): Query<RecentAlertsParams>,
) -> ApiResult<Json<Value>> {
    let coin = p.coin.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(str::to_ascii_uppercase);
    if let Some(c) = coin.as_deref() {
        if !valid_coin(c) {
            return Err(ApiError::bad_request("invalid coin"));
        }
    }
    let alerts = state.confluence_alerts.recent(coin.as_deref(), p.limit.unwrap_or(20));
    Ok(Json(json!({
        "now": now_ms(),
        "cooldownMin": state.confluence_alerts.cooldown_min(),
        "alerts": alerts,
    })))
}

/// `GET /api/whales/ai/status` — reports configured LLM & notification readiness (never exposes secrets).
pub async fn get_ai_status(State(state): State<AppState>, headers: HeaderMap) -> ApiResult<Json<Value>> {
    let own = owner(&headers).ok();
    let (telegram_linked, notify_linked) = match (own.as_deref(), &state.telegram, &state.notify) {
        (Some(o), tg, notify) => {
            let tg_ok = match tg {
                Some(t) => t.chats(o).await.map(|c| c.iter().any(|x| !x.muted)).unwrap_or(false),
                None => false,
            };
            let any_ok = match notify {
                Some(n) => n.linked(o).await.unwrap_or(false),
                None => false,
            };
            (tg_ok, any_ok)
        }
        _ => (false, false),
    };
    let def = state.llm.default_config();
    Ok(Json(json!({
        "llmConfigured": state.llm.is_configured(),
        "provider": def.map(|c| c.provider.as_str()),
        "model": def.map(|c| c.model.as_str()),
        "providers": state.llm.provider_statuses(),
        "telegramConfigured": state.telegram.is_some(),
        "telegramBot": state.telegram.as_ref().and_then(|t| t.bot()),
        "telegramLinked": telegram_linked,
        "discordConfigured": state.discord.is_some(),
        "pushConfigured": state.push.is_some(),
        "notifyLinked": notify_linked,
        "confluenceAlertsActive": true,
        "cooldownMin": state.confluence_alerts.cooldown_min(),
        "recentAlertCount": state.confluence_alerts.recent_count(),
    })))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TestAlertBody {
    pub coin: Option<String>,
    pub window_min: Option<i64>,
    pub provider: Option<String>,
}

/// `POST /api/whales/confluence-alerts/test` — sends a real `[TEST]` confluence brief to the caller's linked channels.
pub async fn post_test_confluence_alert(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<TestAlertBody>,
) -> ApiResult<Json<Value>> {
    let own = owner(&headers)?;
    let key = limits::client(&headers).unwrap_or_else(|| own.clone());
    if !state.limits.take(AI_ASK, &key) {
        return Err(ApiError(StatusCode::TOO_MANY_REQUESTS, "too many test alerts — wait a moment".into()));
    }
    let coin = body.coin.as_deref().unwrap_or("BTC").trim().to_ascii_uppercase();
    if !valid_coin(&coin) {
        return Err(ApiError::bad_request("invalid coin"));
    }
    let w_min = body.window_min.unwrap_or(15).clamp(1, 1_440);
    let brief = build_coin_brief(&state, &coin, w_min, true).await;
    let conf = &brief["confluence"];
    let bias = conf["bias"].as_str().unwrap_or("neutral").to_string();
    let score = conf["score"].as_i64().unwrap_or(0) as i32;
    let anomaly_count = conf["anomalyCount"].as_u64().unwrap_or(0) as usize;
    let price = brief["price"].as_f64();
    let bull: Vec<String> = conf["bullishFactors"].as_array().map(|a| a.iter().filter_map(Value::as_str).map(String::from).collect()).unwrap_or_default();
    let bear: Vec<String> = conf["bearishFactors"].as_array().map(|a| a.iter().filter_map(Value::as_str).map(String::from).collect()).unwrap_or_default();
    let now = now_ms();

    let preferred = body.provider.as_deref().and_then(LlmProvider::parse);
    let ai_summary = if state.llm.is_configured() {
        let md = render_brief_markdown(&brief);
        state
            .llm
            .complete(preferred, ALERT_LLM_SYSTEM, &[ChatTurn { role: "user".into(), content: md }], 220)
            .await
            .ok()
            .map(|(_, _, text)| text)
    } else {
        None
    };

    let preview = format_confluence_alert_text(
        &coin,
        price,
        &bias,
        score,
        anomaly_count,
        &bull,
        &bear,
        ai_summary.as_deref(),
        now,
        0,
        true,
    );

    let mut delivered = false;
    if let Some(notify) = &state.notify {
        if notify.linked(&own).await.unwrap_or(false) {
            let c_ref = coin.clone();
            let b_ref = bias.clone();
            let bull_c = bull.clone();
            let bear_c = bear.clone();
            let ai_c = ai_summary.clone();
            notify
                .send_to_owner(&own, move |offset| {
                    format_confluence_alert_text(
                        &c_ref,
                        price,
                        &b_ref,
                        score,
                        anomaly_count,
                        &bull_c,
                        &bear_c,
                        ai_c.as_deref(),
                        now,
                        offset,
                        true,
                    )
                })
                .await;
            delivered = true;
        }
    }

    Ok(Json(json!({
        "delivered": delivered,
        "coin": coin,
        "bias": bias,
        "score": score,
        "anomalyCount": anomaly_count,
        "aiIncluded": ai_summary.is_some(),
        "preview": preview,
    })))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AskAiBody {
    pub coin: Option<String>,
    pub window_min: Option<i64>,
    pub question: String,
    pub provider: Option<String>,
    pub include_scan: Option<bool>,
    #[serde(default)]
    pub history: Vec<ChatTurn>,
}

pub fn sanitize_history(raw: &[ChatTurn]) -> Vec<ChatTurn> {
    let start = raw.len().saturating_sub(MAX_HISTORY_TURNS);
    raw[start..]
        .iter()
        .filter_map(|t| {
            let role = match t.role.trim() {
                "user" => "user",
                "assistant" => "assistant",
                _ => return None,
            };
            let trimmed = t.content.trim();
            if trimmed.is_empty() {
                return None;
            }
            let content: String = trimmed.chars().take(MAX_TURN_CHARS).collect();
            Some(ChatTurn { role: role.to_string(), content })
        })
        .collect()
}

/// `POST /api/whales/ai/ask` — Grounded live microstructure Q&A for the in-app AI drawer.
pub async fn post_ai_ask(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<AskAiBody>,
) -> ApiResult<Json<Value>> {
    let coin = body.coin.as_deref().unwrap_or("BTC").trim().to_ascii_uppercase();
    if !valid_coin(&coin) {
        return Err(ApiError::bad_request("invalid coin"));
    }
    let question_trimmed = body.question.trim();
    if question_trimmed.is_empty() {
        return Err(ApiError::bad_request("question is required"));
    }
    let question: String = question_trimmed.chars().take(MAX_QUESTION_CHARS).collect();
    let w_min = body.window_min.unwrap_or(15).clamp(1, 1_440);

    let client_key = limits::client(&headers).unwrap_or_else(|| "local".to_string());
    if !state.limits.take(AI_ASK, &client_key) || !state.limits.take(AI_GLOBAL, "global") {
        return Err(ApiError(StatusCode::TOO_MANY_REQUESTS, "AI rate limit reached — please wait a few seconds".into()));
    }

    let want_scan = body.include_scan.unwrap_or(false)
        || question.to_ascii_lowercase().contains("scan")
        || question.to_ascii_lowercase().contains("all coins");

    let brief = build_coin_brief(&state, &coin, w_min, true).await;
    let brief_md = render_brief_markdown(&brief);
    let conf = &brief["confluence"];
    let bias = conf["bias"].as_str().unwrap_or("neutral");
    let score = conf["score"].as_i64().unwrap_or(0);
    let anomaly_count = conf["anomalyCount"].as_u64().unwrap_or(0);
    let price = brief["price"].as_f64();

    let preferred = body
        .provider
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"))
        .map(|s| LlmProvider::parse(s).ok_or_else(|| ApiError::bad_request("unknown LLM provider")))
        .transpose()?;

    if !state.llm.is_configured() || preferred.is_some_and(|p| state.llm.get(p).is_none()) {
        let hint = match preferred {
            Some(p) => format!(
                "{} API key is not configured yet. Add its key to .env (or deploy/.env) and restart, or pick another configured provider.",
                p.label()
            ),
            None => "Add ANTHROPIC_API_KEY, OPENAI_API_KEY, OPENROUTER_API_KEY, or VENICE_API_KEY in .env (or deploy/.env) and restart to enable live AI chat, or copy the live brief below into any LLM.".to_string(),
        };
        return Ok(Json(json!({
            "configured": false,
            "coin": coin,
            "windowMin": w_min,
            "price": price,
            "bias": bias,
            "score": score,
            "anomalyCount": anomaly_count,
            "provider": preferred.map(LlmProvider::as_str),
            "model": null,
            "answer": null,
            "briefMarkdown": brief_md,
            "hint": hint,
        })));
    }

    let mut context_block = brief_md.clone();
    if want_scan {
        let scan = build_confluence_scan(&state, w_min).await;
        if let Some(arr) = scan["coins"].as_array() {
            context_block.push_str("\n## Multi-Coin Confluence Scan\n");
            for row in arr.iter().take(10) {
                context_block.push_str(&format!(
                    "- **{}**: `{}` (score `{:+}`, `{}` signals, regime `{}`)\n",
                    row["coin"].as_str().unwrap_or("?"),
                    row["bias"].as_str().unwrap_or("neutral").to_uppercase(),
                    row["score"].as_i64().unwrap_or(0),
                    row["anomalyCount"].as_u64().unwrap_or(0),
                    row["regime"].as_str().unwrap_or("mixed"),
                ));
            }
        }
    }

    let mut turns = sanitize_history(&body.history);
    turns.push(ChatTurn {
        role: "user".into(),
        content: format!(
            "Live WhaleTape Context:\n{context_block}\n\nTrader Question: {question}"
        ),
    });

    let (used_provider, used_model, answer) = state.llm.complete(preferred, CHAT_LLM_SYSTEM, &turns, 700).await.map_err(|e| {
        tracing::warn!(coin = %coin, error = %e, "in-app AI ask failed");
        ApiError(StatusCode::BAD_GATEWAY, format!("LLM request failed: {e}"))
    })?;

    Ok(Json(json!({
        "configured": true,
        "coin": coin,
        "windowMin": w_min,
        "price": price,
        "bias": bias,
        "score": score,
        "anomalyCount": anomaly_count,
        "provider": used_provider.as_str(),
        "model": used_model,
        "answer": answer,
        "briefMarkdown": brief_md,
    })))
}

pub fn default_cooldown_min() -> u64 {
    DEFAULT_COOLDOWN_MIN
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn confluence_gate_enforces_cooldown_and_allows_flip_or_conviction_jump() {
        let cd = 15 * 60_000;
        let t0 = 1_700_000_000_000;
        // Neutral / weak signal does not fire.
        assert!(!should_fire_confluence("neutral", 1, 1, None, t0, cd));
        assert!(!should_fire_confluence("neutral", 1, 2, None, t0, cd));
        // Strong bullish or conflicted with >= 2 signals fires.
        assert!(should_fire_confluence("bullish", 3, 2, None, t0, cd));
        assert!(should_fire_confluence("conflicted", 0, 4, None, t0, cd));

        let prev = CooldownEntry { at: t0, bias: "bullish".into(), score: 3 };
        // Inside cooldown with same bias/score -> suppressed.
        assert!(!should_fire_confluence("bullish", 4, 3, Some(&prev), t0 + 5 * 60_000, cd));
        // Inside cooldown with sharp conviction jump (+3) -> bypasses cooldown!
        assert!(should_fire_confluence("bullish", 6, 4, Some(&prev), t0 + 5 * 60_000, cd));
        // Inside cooldown with directional flip (bullish -> bearish) -> bypasses cooldown!
        assert!(should_fire_confluence("bearish", -3, 2, Some(&prev), t0 + 5 * 60_000, cd));
        // Past cooldown -> fires again.
        assert!(should_fire_confluence("bullish", 3, 2, Some(&prev), t0 + 16 * 60_000, cd));
    }

    #[test]
    fn formats_alert_text_and_sanitizes_chat_history() {
        let txt = format_confluence_alert_text(
            "BTC",
            Some(51_250.5),
            "bullish",
            5,
            3,
            &["Active TWAP buy on coinbase-spot".into()],
            &[],
            Some("• Spot buyers in control.\n• Short squeeze risk above 52k.\n• Invalidation below 50,800."),
            1_700_000_000_000,
            0,
            true,
        );
        assert!(txt.starts_with("[TEST] 🟢 WhaleTape Confluence — BTC · BULLISH (+5, 3 signals)"));
        assert!(txt.contains("51,250.50"));
        assert!(txt.contains("AI Read:"));

        let raw: Vec<ChatTurn> = (0..12)
            .map(|i| ChatTurn { role: if i % 2 == 0 { "user" } else { "assistant" }.into(), content: format!("msg {i}") })
            .collect();
        let clean = sanitize_history(&raw);
        assert_eq!(clean.len(), MAX_HISTORY_TURNS);
        assert_eq!(clean[0].content, "msg 4");
    }
}
