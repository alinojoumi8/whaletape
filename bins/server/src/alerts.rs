//! Price alerts, stored per browser id as drawings are. Two watchers report a
//! trigger here: the page, which holds the exchanges' streams already and so
//! fires the moment a chart sees it, and the server's own watcher in
//! `alert_watch`, which fires when no browser is open. The alert's state and
//! the log of what fired live here, so both follow the reader to any tab and
//! survive a reload.
//!
//! A rule alert (condition `rule`) is weighed on an indicator's lines at each
//! bar's close (`tradoor_core::rules`) by the page for now; the server keeps it,
//! takes its triggers once a bar, and tells Telegram.
//!
//! A script alert (condition `script`) is the same on a Frost Script's
//! `alert(…)` calls: the script's text and settings are kept as they were when
//! it was made, and its trigger carries the text its alert gave.
//!
//! A rule alert may name a watchlist (`markets`): the rule is weighed on each,
//! a trigger names its market, and an alert running once stops for that market
//! alone, then for good when every market has fired (`alert_fired`).

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};
use tradoor_core::rules::Rule;
use tradoor_core::ChartTimeframe;
use tradoor_store::now_ms;
use tradoor_venues::MarketRef;

use crate::api::{owner, ApiError, ApiResult, AppState};

pub const CONDITIONS: [&str; 5] = ["crossing", "crossing_up", "crossing_down", "greater", "less"];
/// Alerts one account keeps: indicator and script alerts, and price alerts.
pub const MAX_INDICATOR: i64 = 200;
pub const MAX_PRICE: i64 = 1000;
/// Log entries kept per browser, newest first.
const LOG_KEPT: i64 = 500;
const MAX_MESSAGE: usize = 280;
/// Markets one watchlist alert may name.
pub const MAX_MARKETS: usize = 50;

const COLUMNS: &str = "id, market, condition, price, message, active, created_at, triggered_at, trigger_price, start_price, style, rule, timeframe, repeat, last_bar, markets, script_name, source, inputs, error";
const LOG_COLUMNS: &str = "id, alert_id, market, condition, price, message, time, value, start_price, rule, timeframe, text";
/// What a script alert's trigger may say, from its alert(…) calls.
const MAX_FIRED_TEXT: usize = 400;

/// Whether an alert is weighed at bar closes, a rule's or a script's: fired once a bar.
pub fn on_close(condition: &str) -> bool {
    matches!(condition, "rule" | "script")
}

/// A rule's title, as the page and Telegram show it.
pub fn rule_title(rule: Option<&str>) -> Option<String> {
    rule.and_then(|r| Rule::parse(r).ok()).map(|r| r.describe())
}

/// An alert row's title: its rule's, or its script's name.
pub fn title_of(r: &tokio_postgres::Row) -> Option<String> {
    rule_title(r.get::<_, Option<String>>(11).as_deref()).or_else(|| r.get(16))
}

fn row_json(r: &tokio_postgres::Row) -> Value {
    json!({
        "id": r.get::<_, i64>(0), "market": r.get::<_, String>(1), "condition": r.get::<_, String>(2), "price": r.get::<_, f64>(3),
        "message": r.get::<_, Option<String>>(4), "active": r.get::<_, bool>(5), "createdAt": r.get::<_, i64>(6),
        "triggeredAt": r.get::<_, Option<i64>>(7), "triggerPrice": r.get::<_, Option<f64>>(8), "startPrice": r.get::<_, Option<f64>>(9),
        "style": r.get::<_, Value>(10), "rule": r.get::<_, Option<String>>(11), "title": title_of(r),
        "timeframe": r.get::<_, Option<String>>(12), "repeat": r.get::<_, bool>(13), "lastBar": r.get::<_, Option<i64>>(14),
        "markets": r.get::<_, Option<Vec<String>>>(15),
        "script": r.get::<_, Option<String>>(17).map(|source| json!({ "name": r.get::<_, Option<String>>(16), "source": source, "inputs": r.get::<_, Option<Vec<f64>>>(18).unwrap_or_default() })),
        "error": r.get::<_, Option<String>>(19),
    })
}

fn log_json(r: &tokio_postgres::Row) -> Value {
    json!({
        "id": r.get::<_, i64>(0), "alertId": r.get::<_, Option<i64>>(1), "market": r.get::<_, String>(2), "condition": r.get::<_, String>(3),
        "price": r.get::<_, f64>(4), "message": r.get::<_, Option<String>>(5), "time": r.get::<_, i64>(6), "value": r.get::<_, f64>(7),
        "startPrice": r.get::<_, Option<f64>>(8), "rule": r.get::<_, Option<String>>(9), "title": rule_title(r.get::<_, Option<String>>(9).as_deref()),
        "timeframe": r.get::<_, Option<String>>(10), "text": r.get::<_, Option<String>>(11),
    })
}

#[derive(Debug, PartialEq)]
pub struct AlertInput {
    pub market: String,
    pub condition: String,
    pub price: f64,
    pub message: Option<String>,
    /// What the market cost when the level was set, for which way it was reached.
    pub at_price: Option<f64>,
    /// How its line is drawn (see `style`); empty for the chart's default.
    pub style: Value,
    /// A rule alert's rule, normalised, and the timeframe it is weighed on.
    pub rule: Option<(String, String)>,
    /// Whether it keeps running after it fires: once per bar close.
    pub repeat: bool,
    /// A rule alert's watchlist, `market` its first; `None` for the market alone.
    pub markets: Option<Vec<String>>,
    /// A script alert's script: its name, text and settings. `rule` then holds no rule, only the timeframe.
    pub script: Option<ScriptInput>,
}

#[derive(Debug, PartialEq)]
pub struct ScriptInput {
    pub name: String,
    pub source: String,
    pub inputs: Vec<f64>,
}

/// A script off the wire: `{name, source, inputs}`, checked to read and to have an `alert(…)`.
pub fn script_of(v: &Value) -> Result<ScriptInput, String> {
    let name = v.get("name").and_then(Value::as_str).map(str::trim).filter(|n| !n.is_empty() && n.chars().count() <= 60).ok_or("script.name must be its name")?;
    let source = v.get("source").and_then(Value::as_str).filter(|s| s.len() <= tradoor_frost_script::MAX_SOURCE).ok_or("script.source must be its text")?;
    let inputs: Vec<f64> = match v.get("inputs") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(list)) if list.len() <= tradoor_frost_script::MAX_INPUTS => list.iter().map(|x| x.as_f64().filter(|x| x.is_finite())).collect::<Option<_>>().ok_or("script.inputs must be numbers")?,
        _ => return Err("script.inputs must be its settings, numbers".into()),
    };
    let d = tradoor_frost_script::describe(source).map_err(|e| format!("script: {e}"))?;
    if d.alerts == 0 {
        return Err("script: it has no alert(condition, \"Text\") to be told of".into());
    }
    Ok(ScriptInput { name: name.to_string(), source: source.to_string(), inputs })
}

/// A watchlist off the wire: one to `MAX_MARKETS` markets, each once, in order.
/// `None` when it is not given.
pub fn markets_of(v: Option<&Value>) -> Result<Option<Vec<String>>, String> {
    let list = match v {
        None | Some(Value::Null) => return Ok(None),
        Some(Value::Array(list)) => list,
        _ => return Err("markets must be a list of venue:SYMBOL".into()),
    };
    let mut out: Vec<String> = Vec::new();
    for m in list {
        let m = m.as_str().and_then(MarketRef::parse).ok_or("markets must be a list of venue:SYMBOL")?.to_string();
        if !out.contains(&m) {
            out.push(m);
        }
    }
    match out.len() {
        0 => Err("markets must name at least one market".into()),
        n if n > MAX_MARKETS => Err(format!("a watchlist alert may name at most {MAX_MARKETS} markets")),
        _ => Ok(Some(out)),
    }
}

/// A rule and its timeframe off the wire, the rule written as it is keyed.
pub fn rule_of(rule: Option<&Value>, timeframe: Option<&Value>) -> Result<(String, String), String> {
    let text = rule.and_then(Value::as_str).filter(|r| r.len() <= 1000).ok_or("rule must be text")?;
    let parsed = Rule::parse(text).map_err(|e| format!("rule: {}: {}", e.what, e.token))?;
    let tf = timeframe.and_then(Value::as_str).and_then(ChartTimeframe::parse).ok_or("timeframe must be one a chart can show, such as 15m or 4h")?;
    Ok((parsed.to_text(), tf.name()))
}

/// Which way the price came to the level: `Some(true)` it rose to it, `Some(false)`
/// it fell, `None` when nothing says. The price when the alert was set decides
/// it; without that, the condition does, and a bare crossing says nothing.
pub fn rose(condition: &str, level: f64, start: Option<f64>) -> Option<bool> {
    match start {
        Some(start) if start < level => return Some(true),
        Some(start) if start > level => return Some(false),
        _ => {}
    }
    match condition {
        "greater" | "crossing_up" => Some(true),
        "less" | "crossing_down" => Some(false),
        _ => None,
    }
}

fn price(v: Option<&Value>) -> Result<f64, String> {
    v.and_then(Value::as_f64).filter(|p| p.is_finite() && *p > 0.0).ok_or_else(|| "price must be a positive number".to_string())
}

fn condition(v: Option<&Value>) -> Result<String, String> {
    v.and_then(Value::as_str).filter(|c| CONDITIONS.contains(c)).map(str::to_string).ok_or_else(|| format!("condition must be one of {}", CONDITIONS.join(", ")))
}

fn message(v: Option<&Value>) -> Result<Option<String>, String> {
    match v {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if s.trim().is_empty() => Ok(None),
        Some(Value::String(s)) if s.chars().count() <= MAX_MESSAGE => Ok(Some(s.trim().to_string())),
        _ => Err(format!("message must be text of at most {MAX_MESSAGE} characters")),
    }
}

/// How the alert's line is drawn: `{color?: "#rrggbb[aa]", dash?: "solid" |
/// "dashed" | "dotted", width?: 1–4}`. What is left out is the chart's default,
/// and nothing else is kept.
pub fn style(v: &Value) -> Result<Value, String> {
    let s = v.as_object().ok_or("style must be an object")?;
    let mut out = serde_json::Map::new();
    if let Some(c) = s.get("color").filter(|c| !c.is_null()) {
        let hex = c.as_str().and_then(|c| c.strip_prefix('#')).filter(|h| matches!(h.len(), 6 | 8) && h.bytes().all(|b| b.is_ascii_hexdigit()));
        let hex = hex.ok_or("style.color must be #rrggbb or #rrggbbaa")?;
        out.insert("color".into(), Value::String(format!("#{}", hex.to_ascii_lowercase())));
    }
    if let Some(d) = s.get("dash").filter(|d| !d.is_null()) {
        let dash = d.as_str().filter(|d| matches!(*d, "solid" | "dashed" | "dotted")).ok_or("style.dash must be solid, dashed or dotted")?;
        out.insert("dash".into(), Value::String(dash.into()));
    }
    if let Some(w) = s.get("width").filter(|w| !w.is_null()) {
        let width = w.as_f64().filter(|w| (1.0..=4.0).contains(w)).ok_or("style.width must be from 1 to 4")?;
        out.insert("width".into(), json!(width));
    }
    Ok(Value::Object(out))
}

/// An alert off the wire; the error names the field and becomes the 400.
pub fn parse_body(body: &Value) -> Result<AlertInput, String> {
    let b = body.as_object().ok_or("body must be a JSON object")?;
    let market = b.get("market").and_then(Value::as_str).and_then(MarketRef::parse).ok_or("market must be venue:SYMBOL")?.to_string();
    let at_price = b.get("atPrice").and_then(Value::as_f64).filter(|p| p.is_finite() && *p > 0.0);
    let style = match b.get("style") {
        None | Some(Value::Null) => json!({}),
        Some(s) => style(s)?,
    };
    let repeat = b.get("repeat").and_then(Value::as_bool).unwrap_or(false);
    if let Some(script) = b.get("script") {
        let script = script_of(script)?;
        let timeframe = b.get("timeframe").and_then(Value::as_str).and_then(ChartTimeframe::parse).ok_or("timeframe must be one a chart can show, such as 15m or 4h")?.name();
        let (market, markets) = match markets_of(b.get("markets"))? {
            Some(list) => watchlist(list),
            None => (market, None),
        };
        return Ok(AlertInput { market, condition: "script".into(), price: 0.0, message: message(b.get("message"))?, at_price: None, style, rule: Some((String::new(), timeframe)), repeat, markets, script: Some(script) });
    }
    if b.contains_key("rule") {
        let rule = rule_of(b.get("rule"), b.get("timeframe"))?;
        let (market, markets) = match markets_of(b.get("markets"))? {
            Some(list) => watchlist(list),
            None => (market, None),
        };
        return Ok(AlertInput { market, condition: "rule".into(), price: 0.0, message: message(b.get("message"))?, at_price: None, style, rule: Some(rule), repeat, markets, script: None });
    }
    Ok(AlertInput { market, condition: condition(b.get("condition"))?, price: price(b.get("price"))?, message: message(b.get("message"))?, at_price, style, rule: None, repeat: false, markets: None, script: None })
}

pub async fn list(State(state): State<AppState>, headers: HeaderMap) -> ApiResult<Json<Value>> {
    let owner = owner(&headers)?;
    let client = state.pool.get().await?;
    let alerts = client.query(&format!("SELECT {COLUMNS} FROM alert WHERE owner = $1 ORDER BY id DESC"), &[&owner]).await?;
    let log = client
        .query(&format!("SELECT {LOG_COLUMNS} FROM alert_log WHERE owner = $1 ORDER BY time DESC, id DESC LIMIT $2"), &[&owner, &LOG_KEPT])
        .await?;
    // Which rule alerts the server weighs too (rule_watch): the rest only while a page is open.
    let account = client.query_opt("SELECT 1 FROM account WHERE owner = $1 LIMIT 1", &[&owner]).await?.is_some();
    let mut rules: Vec<crate::rule_watch::Asked> = alerts.iter().filter(|r| r.get::<_, bool>(5) && on_close(r.get(2))).map(crate::rule_watch::Asked::of).collect();
    rules.sort_unstable_by_key(|r| r.id);
    let served = crate::rule_watch::served(&rules, account);
    // A watchlist's markets that have fired, and the newest bar each fired on.
    let ids: Vec<i64> = alerts.iter().filter(|r| r.get::<_, Option<Vec<String>>>(15).is_some()).map(|r| r.get(0)).collect();
    let fired = if ids.is_empty() {
        Vec::new()
    } else {
        client.query("SELECT alert_id, market, max(bar) FROM alert_fired WHERE alert_id = ANY($1) GROUP BY alert_id, market", &[&ids]).await?
    };
    let list: Vec<Value> = alerts
        .iter()
        .map(|r| {
            let mut v = row_json(r);
            let id = r.get::<_, i64>(0);
            if on_close(r.get(2)) {
                let mine = served.get(&id);
                v["served"] = json!(mine.is_some());
                if v["markets"].is_array() {
                    v["servedMarkets"] = json!(mine.cloned().unwrap_or_default());
                    let bars: serde_json::Map<String, Value> = fired.iter().filter(|f| f.get::<_, i64>(0) == id).map(|f| (f.get::<_, String>(1), json!(f.get::<_, i64>(2)))).collect();
                    v["firedBars"] = Value::Object(bars);
                }
            }
            v
        })
        .collect();
    Ok(Json(json!({ "alerts": list, "log": log.iter().map(log_json).collect::<Vec<_>>(), "account": account })))
}

/// A list's first market, and the list when it names more than one.
fn watchlist(list: Vec<String>) -> (String, Option<Vec<String>>) {
    let first = list[0].clone();
    (first, (list.len() > 1).then_some(list))
}

/// The markets a rule alert row is weighed on: its watchlist, else its market.
pub fn markets(r: &tokio_postgres::Row) -> Vec<String> {
    r.get::<_, Option<Vec<String>>>(15).unwrap_or_else(|| vec![r.get(1)])
}

pub async fn create(State(state): State<AppState>, headers: HeaderMap, Json(body): Json<Value>) -> ApiResult<(StatusCode, Json<Value>)> {
    let owner = owner(&headers)?;
    let input = parse_body(&body).map_err(ApiError::bad_request)?;
    let client = state.pool.get().await?;
    // Alerts are an account's: a signed-in reader is one person, and a script
    // making browser ids by the thousand cannot fill the table or the watchers.
    if client.query_opt("SELECT 1 FROM account WHERE owner = $1 LIMIT 1", &[&owner]).await?.is_none() {
        return Err(ApiError(StatusCode::FORBIDDEN, "sign in with Telegram or Discord to make alerts".into()));
    }
    let indicator = on_close(&input.condition);
    let held: i64 = client.query_one("SELECT count(*) FROM alert WHERE owner = $1 AND (condition IN ('rule', 'script')) = $2", &[&owner, &indicator]).await?.get(0);
    let (max, kind) = if indicator { (MAX_INDICATOR, "indicator and script") } else { (MAX_PRICE, "price") };
    if held >= max {
        return Err(ApiError::bad_request(format!("an account may keep at most {max} {kind} alerts; delete some first")));
    }
    let rule = input.rule.as_ref().map(|r| &r.0).filter(|r| !r.is_empty());
    let timeframe = input.rule.as_ref().map(|r| &r.1);
    let source = input.script.as_ref().map(|s| &s.source);
    let inputs = input.script.as_ref().map(|s| &s.inputs);
    let same = client
        .query_opt(
            "SELECT 1 FROM alert WHERE owner = $1 AND active AND market = $2 AND condition = $3 AND price = $4
               AND rule IS NOT DISTINCT FROM $5 AND timeframe IS NOT DISTINCT FROM $6 AND markets IS NOT DISTINCT FROM $7
               AND source IS NOT DISTINCT FROM $8 AND inputs IS NOT DISTINCT FROM $9 LIMIT 1",
            &[&owner, &input.market, &input.condition, &input.price, &rule, &timeframe, &input.markets, &source, &inputs],
        )
        .await?;
    if same.is_some() {
        return Err(ApiError(StatusCode::CONFLICT, "this alert is set already".into()));
    }
    let row = client
        .query_one(
            &format!("INSERT INTO alert (owner, market, condition, price, message, created_at, start_price, style, rule, timeframe, repeat, markets, script_name, source, inputs) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15) RETURNING {COLUMNS}"),
            &[
                &owner,
                &input.market,
                &input.condition,
                &input.price,
                &input.message,
                &now_ms(),
                &input.at_price,
                &input.style,
                &input.rule.as_ref().map(|r| &r.0).filter(|r| !r.is_empty()),
                &input.rule.as_ref().map(|r| &r.1),
                &input.repeat,
                &input.markets,
                &input.script.as_ref().map(|s| &s.name),
                &input.script.as_ref().map(|s| &s.source),
                &input.script.as_ref().map(|s| &s.inputs),
            ],
        )
        .await?;
    Ok((StatusCode::CREATED, Json(json!({ "alert": row_json(&row) }))))
}

/// Stop an alert at the price that met it and write its log line, returning
/// both rows. `None` when it had already stopped: only an active alert fires,
/// so a second watcher reporting the same cross is not a second trigger.
///
/// `approach` is the price before the one that met the level — for an alert
/// made before the price it was set from was kept, that is what says which way
/// the price came, and the log keeps it so the line reads right ever after.
pub async fn record_trigger(
    client: &tokio_postgres::Client,
    owner: &str,
    id: i64,
    value: f64,
    now: i64,
    approach: Option<f64>,
) -> Result<Option<(tokio_postgres::Row, tokio_postgres::Row)>, tokio_postgres::Error> {
    let fired = client
        .query_opt(&format!("UPDATE alert SET active = FALSE, triggered_at = $3, trigger_price = $4 WHERE id = $1 AND owner = $2 AND active RETURNING {COLUMNS}"), &[&id, &owner, &now, &value])
        .await?;
    let Some(fired) = fired else { return Ok(None) };
    let from = fired.get::<_, Option<f64>>(9).or(approach);
    let log = write_log(client, owner, id, &fired, None, value, now, from, None).await?;
    Ok(Some((fired, log)))
}

/// A rule alert's trigger on the bar opening at `bar`: taken once a bar, however
/// many watchers tell it, and stopping the alert unless it runs once per bar close.
///
/// A watchlist alert's trigger names its `market`: taken once a bar for that
/// market, and once only for a market of an alert running once; the alert
/// stops when its last market fires. `last_bar` stays the floor for all of
/// them, set when it is restarted.
pub async fn record_rule_trigger(
    client: &tokio_postgres::Client,
    owner: &str,
    id: i64,
    market: Option<&str>,
    value: f64,
    bar: i64,
    now: i64,
    text: Option<&str>,
) -> Result<Option<(tokio_postgres::Row, tokio_postgres::Row)>, tokio_postgres::Error> {
    if let Some(market) = market {
        let fired = client
            .query_opt(
                &format!(
                    "WITH a AS (
                         SELECT id, repeat FROM alert
                         WHERE id = $1 AND owner = $2 AND active AND condition IN ('rule', 'script') AND $6 = ANY(markets) AND (last_bar IS NULL OR last_bar < $5)
                         FOR UPDATE
                     ), took AS (
                         INSERT INTO alert_fired (alert_id, market, bar)
                         SELECT a.id, $6, $5 FROM a
                         WHERE NOT EXISTS (SELECT 1 FROM alert_fired f WHERE f.alert_id = a.id AND f.market = $6 AND (NOT a.repeat OR f.bar >= $5))
                         ON CONFLICT DO NOTHING RETURNING alert_id
                     )
                     UPDATE alert SET triggered_at = $3, trigger_price = $4,
                            active = repeat OR (SELECT count(DISTINCT market) FROM alert_fired WHERE alert_id = $1) + 1 < cardinality(markets)
                     WHERE id IN (SELECT alert_id FROM took) RETURNING {COLUMNS}"
                ),
                &[&id, &owner, &now, &value, &bar, &market],
            )
            .await?;
        let Some(fired) = fired else { return Ok(None) };
        let log = write_log(client, owner, id, &fired, Some(market), value, now, None, text).await?;
        return Ok(Some((fired, log)));
    }
    let fired = client
        .query_opt(
            &format!(
                "UPDATE alert SET active = repeat, triggered_at = $3, trigger_price = $4, last_bar = $5
                 WHERE id = $1 AND owner = $2 AND active AND condition IN ('rule', 'script') AND markets IS NULL AND (last_bar IS NULL OR last_bar < $5) RETURNING {COLUMNS}"
            ),
            &[&id, &owner, &now, &value, &bar],
        )
        .await?;
    let Some(fired) = fired else { return Ok(None) };
    let log = write_log(client, owner, id, &fired, None, value, now, None, text).await?;
    Ok(Some((fired, log)))
}

/// A script alert the server stopped, and why: it erred, or took too long.
pub async fn record_error(client: &tokio_postgres::Client, id: i64, error: &str) -> Result<(), tokio_postgres::Error> {
    let error: String = error.chars().take(300).collect();
    client.execute("UPDATE alert SET active = FALSE, error = $2 WHERE id = $1 AND active", &[&id, &error]).await?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn write_log(client: &tokio_postgres::Client, owner: &str, id: i64, fired: &tokio_postgres::Row, market: Option<&str>, value: f64, now: i64, from: Option<f64>, text: Option<&str>) -> Result<tokio_postgres::Row, tokio_postgres::Error> {
    let log = client
        .query_one(
            &format!(
                "INSERT INTO alert_log (owner, alert_id, market, condition, price, message, time, value, start_price, rule, timeframe, text) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, COALESCE($10, $13), $11, $12)
                 RETURNING {LOG_COLUMNS}"
            ),
            &[&owner, &id, &market.map_or_else(|| fired.get::<_, String>(1), str::to_string), &fired.get::<_, String>(2), &fired.get::<_, f64>(3), &fired.get::<_, Option<String>>(4), &now, &value, &from, &fired.get::<_, Option<String>>(11), &fired.get::<_, Option<String>>(12), &text, &fired.get::<_, Option<String>>(16)],
        )
        .await?;
    client
        .execute("DELETE FROM alert_log WHERE owner = $1 AND id NOT IN (SELECT id FROM alert_log WHERE owner = $1 ORDER BY time DESC, id DESC LIMIT $2)", &[&owner, &LOG_KEPT])
        .await?;
    Ok(log)
}

/// Edit, restart or trigger one alert:
/// `{price?, condition?, message?}` edits it (and restarts it, as TradingView does);
/// `{style}` restyles its line and leaves it as it was;
/// `{active: true}` restarts a stopped one; `{triggered: {value}}` records a trigger
/// — the alert stops and the log gains a line. A rule alert's trigger names its
/// bar (`{triggered: {value, bar}}`), a watchlist alert's its market too
/// (`{triggered: {value, bar, market}}`), and `{rule, timeframe?, repeat?, markets?}` edits it.
pub async fn update(State(state): State<AppState>, headers: HeaderMap, Path(id): Path<i64>, Json(body): Json<Value>) -> ApiResult<Json<Value>> {
    let owner = owner(&headers)?;
    let b = body.as_object().ok_or_else(|| ApiError::bad_request("body must be a JSON object"))?;
    let client = state.pool.get().await?;
    let row = client.query_opt(&format!("SELECT {COLUMNS} FROM alert WHERE id = $1 AND owner = $2"), &[&id, &owner]).await?;
    let row = row.ok_or_else(|| ApiError::not_found(format!("alert {id} not found")))?;

    if let Some(t) = b.get("triggered") {
        let value = t.get("value").and_then(Value::as_f64).filter(|v| v.is_finite()).ok_or_else(|| ApiError::bad_request("triggered.value must be the price that fired it"))?;
        // The price before the one that met it, when the page knows it.
        let approach = t.get("from").and_then(Value::as_f64).filter(|p| p.is_finite() && *p > 0.0);
        let now = now_ms();
        let is_rule = on_close(row.get(2));
        let text: Option<String> = t.get("text").and_then(Value::as_str).map(|s| s.chars().take(MAX_FIRED_TEXT).collect()).filter(|s: &String| !s.trim().is_empty());
        let watchlist = row.get::<_, Option<Vec<String>>>(15).is_some();
        let market = if watchlist {
            Some(t.get("market").and_then(Value::as_str).ok_or_else(|| ApiError::bad_request("triggered.market must be the watchlist's market it fired on"))?)
        } else {
            None
        };
        let recorded = if is_rule {
            let bar = t.get("bar").and_then(Value::as_i64).ok_or_else(|| ApiError::bad_request("triggered.bar must be the open time of the bar it fired on"))?;
            record_rule_trigger(&client, &owner, id, market, value, bar, now, text.as_deref()).await?
        } else {
            record_trigger(&client, &owner, id, value, now, approach).await?
        };
        let Some((fired, log)) = recorded else {
            return Ok(Json(json!({ "alert": row_json(&row), "log": null })));
        };
        let market = market.map_or_else(|| fired.get::<_, String>(1), str::to_string);
        crate::telegram::notify_fired(state.notify.as_ref(), &owner, &fired, &market, value, now, approach, text.as_deref()).await;
        return Ok(Json(json!({ "alert": row_json(&fired), "log": log_json(&log) })));
    }

    if on_close(row.get(2)) {
        return update_rule(&client, &owner, id, &row, b).await;
    }
    let new_price = match b.get("price") {
        Some(v) => price(Some(v)).map_err(ApiError::bad_request)?,
        None => row.get(3),
    };
    let new_condition = match b.get("condition") {
        Some(v) => condition(Some(v)).map_err(ApiError::bad_request)?,
        None => row.get(2),
    };
    let new_message = match b.get("message") {
        Some(v) => message(Some(v)).map_err(ApiError::bad_request)?,
        None => row.get(4),
    };
    let new_style = match b.get("style") {
        Some(v) => style(v).map_err(ApiError::bad_request)?,
        None => row.get(10),
    };
    let restart = b.get("active") == Some(&Value::Bool(true)) || b.contains_key("price") || b.contains_key("condition");
    let stop = b.get("active") == Some(&Value::Bool(false));
    let active = if stop { false } else { restart || row.get::<_, bool>(5) };
    // A level moved is a level set afresh: the price it was moved from is the
    // one that says which way it is reached.
    let start = b.get("atPrice").and_then(Value::as_f64).filter(|p| p.is_finite() && *p > 0.0).or_else(|| row.get(9));
    let updated = client
        .query_one(
            &format!(
                "UPDATE alert SET price = $3, condition = $4, message = $5, active = $6, start_price = $8, style = $9,
                        triggered_at = CASE WHEN $7 THEN NULL ELSE triggered_at END,
                        trigger_price = CASE WHEN $7 THEN NULL ELSE trigger_price END
                 WHERE id = $1 AND owner = $2 RETURNING {COLUMNS}"
            ),
            &[&id, &owner, &new_price, &new_condition, &new_message, &active, &restart, &start, &new_style],
        )
        .await?;
    Ok(Json(json!({ "alert": row_json(&updated) })))
}

/// A rule alert edited: its rule, timeframe, trigger, message or style. A new
/// rule or timeframe is a rule set afresh, so it starts again.
async fn update_rule(client: &tokio_postgres::Client, owner: &str, id: i64, row: &tokio_postgres::Row, b: &serde_json::Map<String, Value>) -> ApiResult<Json<Value>> {
    if b.contains_key("price") || b.contains_key("condition") {
        return Err(ApiError::bad_request("a rule alert has no price or condition; edit its rule"));
    }
    let is_script = row.get::<_, String>(2) == "script";
    if is_script && b.contains_key("rule") {
        return Err(ApiError::bad_request("a script alert has no rule; edit its script"));
    }
    let script = match b.get("script") {
        Some(v) if is_script => Some(script_of(v).map_err(ApiError::bad_request)?),
        Some(_) => return Err(ApiError::bad_request("a rule alert has no script; edit its rule")),
        None => None,
    };
    let (rule, timeframe) = if is_script {
        let timeframe = match b.get("timeframe") {
            Some(v) => v.as_str().and_then(ChartTimeframe::parse).ok_or_else(|| ApiError::bad_request("timeframe must be one a chart can show, such as 15m or 4h"))?.name(),
            None => row.get::<_, Option<String>>(12).unwrap_or_default(),
        };
        (None, timeframe)
    } else if b.contains_key("rule") || b.contains_key("timeframe") {
        let rule = b.get("rule").cloned().unwrap_or_else(|| json!(row.get::<_, Option<String>>(11)));
        let timeframe = b.get("timeframe").cloned().unwrap_or_else(|| json!(row.get::<_, Option<String>>(12)));
        let (rule, timeframe) = rule_of(Some(&rule), Some(&timeframe)).map_err(ApiError::bad_request)?;
        (Some(rule), timeframe)
    } else {
        (row.get::<_, Option<String>>(11), row.get::<_, Option<String>>(12).unwrap_or_default())
    };
    let new_message = match b.get("message") {
        Some(v) => message(Some(v)).map_err(ApiError::bad_request)?,
        None => row.get(4),
    };
    let new_style = match b.get("style") {
        Some(v) => style(v).map_err(ApiError::bad_request)?,
        None => row.get(10),
    };
    let repeat = b.get("repeat").and_then(Value::as_bool).unwrap_or_else(|| row.get(13));
    let (market, markets) = match markets_of(b.get("markets")).map_err(ApiError::bad_request)? {
        Some(list) => watchlist(list),
        None => (row.get(1), row.get(15)),
    };
    let restart = b.get("active") == Some(&Value::Bool(true)) || b.contains_key("rule") || b.contains_key("timeframe") || b.contains_key("markets") || script.is_some();
    if restart {
        rearm(client, &[id]).await?;
    }
    let stop = b.get("active") == Some(&Value::Bool(false));
    let active = if stop { false } else { restart || row.get::<_, bool>(5) };
    let updated = client
        .query_one(
            &format!(
                "UPDATE alert SET rule = $3, timeframe = $4, repeat = $5, message = $6, style = $7, active = $8, markets = $10, market = $11,
                        script_name = COALESCE($12, script_name), source = COALESCE($13, source), inputs = COALESCE($14, inputs),
                        error = CASE WHEN $8 THEN NULL ELSE error END,
                        triggered_at = CASE WHEN $9 THEN NULL ELSE triggered_at END,
                        trigger_price = CASE WHEN $9 THEN NULL ELSE trigger_price END
                 WHERE id = $1 AND owner = $2 RETURNING {COLUMNS}"
            ),
            &[
                &id,
                &owner,
                &rule,
                &timeframe,
                &repeat,
                &new_message,
                &new_style,
                &active,
                &restart,
                &markets,
                &market,
                &script.as_ref().map(|s| &s.name),
                &script.as_ref().map(|s| &s.source),
                &script.as_ref().map(|s| &s.inputs),
            ],
        )
        .await?;
    Ok(Json(json!({ "alert": row_json(&updated) })))
}

/// Watchlist alerts started again: each market may fire anew, but not on a bar
/// one has fired on already, which becomes the floor (`last_bar`) for all.
async fn rearm(client: &tokio_postgres::Client, ids: &[i64]) -> Result<(), tokio_postgres::Error> {
    client
        .execute(
            "UPDATE alert a SET last_bar = GREATEST(a.last_bar, f.bar) FROM (SELECT alert_id, max(bar) AS bar FROM alert_fired WHERE alert_id = ANY($1) GROUP BY alert_id) f WHERE a.id = f.alert_id",
            &[&ids],
        )
        .await?;
    client.execute("DELETE FROM alert_fired WHERE alert_id = ANY($1)", &[&ids]).await?;
    Ok(())
}

pub async fn delete_one(State(state): State<AppState>, headers: HeaderMap, Path(id): Path<i64>) -> ApiResult<StatusCode> {
    let owner = owner(&headers)?;
    let client = state.pool.get().await?;
    let n = client.execute("DELETE FROM alert WHERE id = $1 AND owner = $2", &[&id, &owner]).await?;
    if n == 0 {
        return Err(ApiError::not_found(format!("alert {id} not found")));
    }
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
pub struct Which {
    /// `stopped` (the default), `active` or `all`.
    which: Option<String>,
}

/// Deletes many at once: every stopped alert, every active one, or all.
pub async fn clear(State(state): State<AppState>, headers: HeaderMap, Query(q): Query<Which>) -> ApiResult<Json<Value>> {
    let owner = owner(&headers)?;
    let filter = match q.which.as_deref().unwrap_or("stopped") {
        "stopped" => "AND NOT active",
        "active" => "AND active",
        "all" => "",
        other => return Err(ApiError::bad_request(format!("which is stopped, active or all, not '{other}'"))),
    };
    let client = state.pool.get().await?;
    let n = client.execute(&format!("DELETE FROM alert WHERE owner = $1 {filter}"), &[&owner]).await?;
    Ok(Json(json!({ "deleted": n })))
}

/// Restarts every stopped alert.
pub async fn restart_all(State(state): State<AppState>, headers: HeaderMap) -> ApiResult<Json<Value>> {
    let owner = owner(&headers)?;
    let client = state.pool.get().await?;
    let ids: Vec<i64> = client.query("SELECT id FROM alert WHERE owner = $1 AND NOT active AND markets IS NOT NULL", &[&owner]).await?.iter().map(|r| r.get(0)).collect();
    if !ids.is_empty() {
        rearm(&client, &ids).await?;
    }
    let n = client.execute("UPDATE alert SET active = TRUE, triggered_at = NULL, trigger_price = NULL, error = NULL WHERE owner = $1 AND NOT active", &[&owner]).await?;
    Ok(Json(json!({ "restarted": n })))
}

pub async fn clear_log(State(state): State<AppState>, headers: HeaderMap) -> ApiResult<StatusCode> {
    let owner = owner(&headers)?;
    let client = state.pool.get().await?;
    client.execute("DELETE FROM alert_log WHERE owner = $1", &[&owner]).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_level_set_above_the_price_rises_to_it_and_one_below_falls() {
        assert_eq!(rose("crossing", 100.0, Some(90.0)), Some(true), "set above and reached");
        assert_eq!(rose("crossing", 100.0, Some(110.0)), Some(false), "set below and reached");
        assert_eq!(rose("crossing", 100.0, None), None, "a bare crossing with nothing to compare");
        assert_eq!(rose("greater", 100.0, None), Some(true), "the condition says it without help");
        assert_eq!(rose("less", 100.0, None), Some(false));
        assert_eq!(rose("less", 100.0, Some(90.0)), Some(true), "the price it was set from wins");
    }

    #[test]
    fn a_style_keeps_what_draws_a_line_and_refuses_the_rest() {
        let ok = style(&json!({ "color": "#F23645CC", "dash": "dotted", "width": 2, "extra": "dropped" })).unwrap();
        assert_eq!(ok, json!({ "color": "#f23645cc", "dash": "dotted", "width": 2.0 }), "lower-cased, and only the known keys");
        assert_eq!(style(&json!({})).unwrap(), json!({}), "empty is the chart's default");
        assert_eq!(style(&json!({ "color": null })).unwrap(), json!({}), "a null clears a setting");
        assert!(style(&json!({ "color": "red" })).is_err(), "colours are hex");
        assert!(style(&json!({ "color": "#12345" })).is_err());
        assert!(style(&json!({ "dash": "wavy" })).is_err());
        assert!(style(&json!({ "width": 9 })).is_err(), "no wider than four");
        assert!(style(&json!("solid")).is_err(), "an object, not a word");
    }

    #[test]
    fn a_rule_alert_keeps_its_rule_as_it_is_keyed() {
        let body = json!({ "market": "binance-perp:BTCUSDT", "rule": "volume greater 2x20 & rsi/rsi crossing_down 30", "timeframe": "4h", "repeat": true, "condition": "ignored", "price": "ignored" });
        let ok = parse_body(&body).unwrap();
        assert_eq!(ok.condition, "rule");
        assert_eq!(ok.rule, Some(("rsi:14/rsi crossing_down 30 & volume greater 2x20".into(), "4h".into())));
        assert!(ok.repeat);
        assert_eq!(rule_title(ok.rule.as_ref().map(|r| r.0.as_str())).as_deref(), Some("RSI 14 Crossing Down 30 and Volume Greater Than 2× average of 20"));
        let bad = |rule: &str, tf: &str| parse_body(&json!({ "market": "binance-perp:BTCUSDT", "rule": rule, "timeframe": tf })).unwrap_err();
        assert!(bad("rsi:14/rsi above 30", "1h").contains("rule"));
        assert!(bad("rsi:14/rsi less 30", "nope").contains("timeframe"));
        assert!(bad("rsi:14/rsi less 30", "").contains("timeframe"));
    }

    #[test]
    fn a_script_alert_keeps_its_script_as_it_was_and_needs_an_alert_in_it() {
        let body = |script: Value, tf: &str| parse_body(&json!({ "market": "binance-perp:BTCUSDT", "script": script, "timeframe": tf, "repeat": true }));
        let ok = body(json!({ "name": " Turns ", "source": "input n = 14\nalert(rsi(close, n) < 30, \"RSI \" + str(rsi(close, n)))", "inputs": [9] }), "15m").unwrap();
        assert_eq!((ok.condition.as_str(), ok.rule.as_ref().map(|r| r.1.as_str()), ok.repeat), ("script", Some("15m"), true));
        assert_eq!(ok.script, Some(ScriptInput { name: "Turns".into(), source: "input n = 14\nalert(rsi(close, n) < 30, \"RSI \" + str(rsi(close, n)))".into(), inputs: vec![9.0] }));
        assert!(body(json!({ "name": "P", "source": "plot(close, \"C\")" }), "1h").unwrap_err().contains("no alert"));
        assert!(body(json!({ "name": "P", "source": "alert(foo)" }), "1h").unwrap_err().contains("script: line 1"));
        assert!(body(json!({ "name": "P", "source": "alert(close > 0)", "inputs": ["x"] }), "1h").unwrap_err().contains("inputs"));
        assert!(body(json!({ "name": "", "source": "alert(close > 0)" }), "1h").unwrap_err().contains("name"));
        assert!(body(json!({ "name": "P", "source": "alert(close > 0)" }), "soon").unwrap_err().contains("timeframe"));
        assert_eq!(crate::telegram::joined(Some(" RSI 28 "), Some("buy")), Some("RSI 28\nbuy".into()));
        assert_eq!(crate::telegram::joined(Some(""), None), None);
    }

    #[test]
    fn a_watchlist_alert_names_its_markets_once_each_the_first_its_market() {
        let body = |markets: Value| parse_body(&json!({ "market": "binance-perp:BTCUSDT", "rule": "close greater 1", "timeframe": "1h", "markets": markets }));
        let ok = body(json!(["bybit-perp:SOLUSDT", "binance-perp:ETHUSDT", "bybit-perp:SOLUSDT"])).unwrap();
        assert_eq!(ok.markets, Some(vec!["bybit-perp:SOLUSDT".to_string(), "binance-perp:ETHUSDT".to_string()]));
        assert_eq!(ok.market, "bybit-perp:SOLUSDT");
        let one = body(json!(["binance-perp:ETHUSDT"])).unwrap();
        assert_eq!((one.market.as_str(), one.markets), ("binance-perp:ETHUSDT", None), "one market is the market alone");
        assert!(body(json!([])).unwrap_err().contains("at least one"));
        assert!(body(json!(["nowhere"])).unwrap_err().contains("venue:SYMBOL"));
        let many: Vec<String> = (0..=MAX_MARKETS).map(|i| format!("binance-perp:C{i}USDT")).collect();
        assert!(body(json!(many)).unwrap_err().contains("at most"));
    }

    #[test]
    fn an_alert_needs_a_market_a_condition_and_a_price() {
        let ok = parse_body(&json!({ "market": "binance-perp:BTCUSDT", "condition": "crossing", "price": 75547.8, "message": "  " })).unwrap();
        assert_eq!(ok, AlertInput { market: "binance-perp:BTCUSDT".into(), condition: "crossing".into(), price: 75547.8, message: None, at_price: None, style: json!({}), rule: None, repeat: false, markets: None, script: None });
        let styled = parse_body(&json!({ "market": "binance-perp:BTCUSDT", "condition": "crossing", "price": 1, "style": { "color": "#F23645", "width": 2 } })).unwrap();
        assert_eq!(styled.style, json!({ "color": "#f23645", "width": 2.0 }), "made in the style last used");
        assert!(parse_body(&json!({ "market": "binance-perp:BTCUSDT", "condition": "crossing", "price": 1, "style": { "dash": "wavy" } })).unwrap_err().contains("dash"));
        let placed = parse_body(&json!({ "market": "binance-perp:BTCUSDT", "condition": "crossing", "price": 80000, "atPrice": 83000 })).unwrap();
        assert_eq!(placed.at_price, Some(83_000.0), "the price it was set from");
        assert_eq!(parse_body(&json!({ "market": "binance-perp:BTCUSDT", "condition": "crossing", "price": 1, "atPrice": 0 })).unwrap().at_price, None);
        assert!(parse_body(&json!({ "market": "nowhere", "condition": "crossing", "price": 1 })).unwrap_err().contains("market"));
        assert!(parse_body(&json!({ "market": "binance-perp:BTCUSDT", "condition": "above", "price": 1 })).unwrap_err().contains("condition"));
        assert!(parse_body(&json!({ "market": "binance-perp:BTCUSDT", "condition": "less", "price": -1 })).unwrap_err().contains("price"));
        assert!(parse_body(&json!({ "market": "binance-perp:BTCUSDT", "condition": "less", "price": 1, "message": "x".repeat(300) })).unwrap_err().contains("message"));
    }
}
