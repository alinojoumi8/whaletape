//! Rule alerts (`tradoor_core::rules`) weighed here at each bar's close, so one
//! fires with no browser open. The page weighs them too while it is open; the
//! trigger is recorded once a bar however many tell it (`alerts::record_rule_trigger`).
//!
//! Nothing here follows a trade. A market's bars at one base interval are kept
//! in memory, read whole once over REST and then, a few seconds after each of
//! that interval's closes, topped up with the last three: one small request a
//! close, shared by every timeframe folded from that base and every alert on
//! it. At a timeframe's close its bars are folded, every study its rules read
//! is worked out once, and each rule is weighed on them.
//!
//! A script alert's script is run again over the bars at each close, under
//! its own step limit (`tradoor_frost_script::ALERT_STEPS`), and fires on its
//! alert(…) calls that held on the newest; the same script with the same
//! settings runs once a market and timeframe however many alerts ask. One
//! that errs or runs too long is stopped with why. Scripts count
//! `SCRIPT_WEIGHT` markets each. Rules and scripts are weighed here from
//! `RULE_MIN_MS` (15m) up; shorter ones run in the reader's page.
//!
//! What the server weighs is bounded: an account's alerts (a browser that has
//! not signed in keeps them in its page), on the exchanges whose history it
//! reads over REST (`SERVED`: Binance, Bybit, OKX, Bitget, BingX, Hyperliquid),
//! up to `QUOTA` markets an account, counted over its alerts oldest first: a
//! watchlist alert on 30 markets is 30. The rest run while a page is open, and
//! the alert list says which. Each market of a watchlist alert is weighed as an
//! alert of its own, and fires alone.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use anyhow::bail;
use tradoor_core::rules::Rule;
use tradoor_core::studies::{compute_study_with, StudyInputs};
use tradoor_core::timeframe::fold;
use tradoor_core::{Candle, ChartTimeframe, Interval};
use tradoor_store::now_ms;
use tradoor_venues::{binance, bingx, bitget, bybit, hyperliquid, okx, Exchange, MarketRef, Venue};

use crate::alerts;
use crate::dns::Doh;
use crate::signals::candles_of;
use crate::catalog::Catalog;
use crate::notify::Notifier;
use crate::telegram;

/// Markets an account's rule alerts have weighed here, a watchlist alert's
/// each counted; the rest run in its page.
pub const QUOTA: usize = 100;
/// The shortest timeframe a script alert is weighed on here, as for a rule.
pub const SCRIPT_MIN_MS: i64 = RULE_MIN_MS;
/// What a script alert's market counts for against `QUOTA`.
pub const SCRIPT_WEIGHT: usize = 5;
/// The shortest timeframe weighed here at all. Under it a series is read every
/// minute or few, at every exchange, for every market anyone follows: that is
/// the reader's own browser's work, which reads the exchanges itself, and an
/// alert under it runs while a tradoor page is open.
pub const RULE_MIN_MS: i64 = 15 * 60_000;
/// Bars of an alert's timeframe a rule is weighed over: as many as the page weighs.
const LOOKBACK: usize = 1000;
/// Base bars kept a market at most, for a timeframe folded from many.
const MAX_BASE: usize = 6000;
/// After a base bar closes, how long before it is read: the exchange's REST has it by then.
const SETTLE_MS: i64 = 3_000;
/// BingX sends a closed bar at once and goes on changing it for some seconds:
/// measured 2026-12-04, its futures bar moved 13 s after the close, its spot bar 6 s.
const BINGX_SETTLE_MS: i64 = 20_000;

/// How long after a close an exchange's bar is final.
fn settle(exchange: Exchange) -> i64 {
    if exchange == Exchange::Bingx { BINGX_SETTLE_MS } else { SETTLE_MS }
}

/// When it has not: asked again this soon, for this long after the close.
const AGAIN_MS: i64 = 5_000;
const LATE_MS: i64 = 60_000;
/// A bar that closed longer ago than this is not told: a restart does not wake old news.
const STALE_MS: i64 = 10 * 60_000;
/// After a failed read, how long before the next, doubling to at most `MAX_RETRY_MS`.
const RETRY_MS: i64 = 30_000;
const MAX_RETRY_MS: i64 = 30 * 60_000;
/// Markets and base intervals kept at once, whatever the alerts ask.
const MAX_SERIES: usize = 400;
/// Reads in flight at once: a watchlist's markets close together.
const READS_AT_ONCE: usize = 8;
const TICK: Duration = Duration::from_secs(2);
/// Request weight a minute these reads may spend at an exchange, well under
/// what it allows an address (Binance 2400 for futures, Bybit far more): the
/// recorder and the rest of the server read from the same address.
const WEIGHT_A_MIN: u32 = 600;

/// What these reads have spent at each exchange this minute, and until when an
/// exchange that said "too many" is left alone. One that is asked on after a
/// 429 bans the address (418), and that would stop far more than alerts.
#[derive(Default)]
struct Gate {
    spent: std::sync::Mutex<HashMap<Exchange, (i64, u32)>>,
    paused: std::sync::Mutex<HashMap<Exchange, i64>>,
    /// When the next request to each exchange may go: OKX counts twenty in two
    /// seconds, so a minute's budget spent in one burst is still refused.
    next: std::sync::Mutex<HashMap<Exchange, i64>>,
}

/// The least time between two requests to an exchange, in milliseconds.
fn gap(exchange: Exchange) -> i64 {
    match exchange {
        Exchange::Okx => 150,
        Exchange::Bitget => 100,
        Exchange::Bingx => 250,
        Exchange::Hyperliquid => 200,
        _ => 50,
    }
}

/// An exchange's own way of saying "too many" inside an answer that is otherwise fine.
fn slow_down(exchange: Exchange, code: i64) -> bool {
    matches!((exchange, code), (Exchange::Okx, 50011) | (Exchange::Bingx, 100410) | (Exchange::Bitget, 429) | (Exchange::Bybit, 10006))
}

impl Gate {
    /// Spend `weight` at the exchange now, if this minute has room and it is not paused.
    fn take(&self, exchange: Exchange, weight: u32, now: i64) -> bool {
        if self.paused.lock().unwrap_or_else(|e| e.into_inner()).get(&exchange).is_some_and(|&until| until > now) {
            return false;
        }
        let mut spent = self.spent.lock().unwrap_or_else(|e| e.into_inner());
        let minute = now.div_euclid(60_000);
        let (at, used) = spent.entry(exchange).or_insert((minute, 0));
        if *at != minute {
            (*at, *used) = (minute, 0);
        }
        if *used + weight > budget(exchange) {
            return false;
        }
        *used += weight;
        true
    }

    /// Wait for this exchange's next turn, and take it.
    async fn turn(&self, exchange: Exchange) {
        let wait = {
            let mut next = self.next.lock().unwrap_or_else(|e| e.into_inner());
            let now = now_ms();
            let at = next.get(&exchange).copied().unwrap_or(0).max(now);
            next.insert(exchange, at + gap(exchange));
            at - now
        };
        if wait > 0 {
            tokio::time::sleep(Duration::from_millis(wait as u64)).await;
        }
    }

    fn pause(&self, exchange: Exchange, until: i64) {
        let mut paused = self.paused.lock().unwrap_or_else(|e| e.into_inner());
        let held = paused.entry(exchange).or_insert(until);
        *held = (*held).max(until);
    }
}

/// What an exchange counts a candle request of `limit` bars as: Binance by its
/// size, Hyperliquid 20 and one more for each 60 bars, the others one.
fn weight(exchange: Exchange, limit: u32) -> u32 {
    match (exchange, limit) {
        (Exchange::Binance, ..100) => 1,
        (Exchange::Binance, 100..500) => 2,
        (Exchange::Binance, 500..=1000) => 5,
        (Exchange::Binance, _) => 10,
        (Exchange::Hyperliquid, n) => 20 + n / 60,
        _ => 1,
    }
}

/// What these reads may spend a minute at an exchange: about half what it
/// allows an address, Binance's and Hyperliquid's in weight, the others' in requests.
fn budget(exchange: Exchange) -> u32 {
    match exchange {
        Exchange::Okx | Exchange::Bitget | Exchange::Bingx => 300,
        _ => WEIGHT_A_MIN,
    }
}
const REFRESH_MS: i64 = 15_000;

#[derive(Clone, Debug, PartialEq)]
pub struct Watched {
    pub id: i64,
    pub owner: String,
    /// The market weighed: the alert's, or one of its watchlist's.
    pub market: String,
    /// Whether it is one market of a watchlist alert, fired by its market.
    pub watchlist: bool,
    /// A rule alert's rule; empty for a script alert.
    pub rule: String,
    /// A script alert's script: its name, text and settings.
    pub script: Option<Script>,
    pub timeframe: String,
    pub created_at: i64,
    pub last_bar: Option<i64>,
}

/// The exchanges whose history the server reads for alerts; the rest run in the page.
pub const SERVED: [Exchange; 6] = [Exchange::Binance, Exchange::Bybit, Exchange::Okx, Exchange::Bitget, Exchange::Bingx, Exchange::Hyperliquid];

/// Whether the server reads this market's history.
pub fn readable(market: &str) -> bool {
    MarketRef::parse(market).is_some_and(|m| SERVED.contains(&m.venue.exchange()))
}

/// Whether the venue serves bars of this length over REST.
fn serves(venue: Venue, interval: Interval) -> bool {
    match venue.exchange() {
        Exchange::Binance | Exchange::Bybit => true,
        Exchange::Okx => okx::bar(interval).is_some(),
        Exchange::Bitget => bitget::granularity(venue, interval).is_some(),
        Exchange::Bingx => bingx::serves(venue, interval),
        Exchange::Hyperliquid => hyperliquid::candle_interval(interval).is_some(),
        _ => false,
    }
}

/// The bars a timeframe is folded from at this venue: its own source, else the
/// longest shorter one the venue has that fits a whole number of times (Bitget's
/// 2h from 1h, BingX spot's day from 4h, Hyperliquid's week from days).
pub fn base_for(venue: Venue, tf: ChartTimeframe) -> Option<Interval> {
    let own = tf.source().interval;
    if serves(venue, own) {
        return Some(own);
    }
    let length = tf.approx_ms();
    let shorter = [Interval::D1, Interval::H12, Interval::H6, Interval::H4, Interval::H2, Interval::H1, Interval::M30, Interval::M15, Interval::M5, Interval::M1];
    // A month is no whole number of anything shorter but days.
    let fits = |i: Interval| i.ms().is_some_and(|ms| ms < own.ms().unwrap_or(i64::MAX) && (own == Interval::Mo1 && i == Interval::D1 || length % ms == 0));
    shorter.into_iter().find(|&i| fits(i) && serves(venue, i))
}

/// The most bars one request returns.
fn page_of(venue: Venue) -> u32 {
    match venue.exchange() {
        Exchange::Binance => binance::max_klines(venue),
        Exchange::Okx => okx::MAX_CANDLES,
        Exchange::Bitget => bitget::MAX_CANDLES,
        Exchange::Bingx => bingx::max_candles(venue),
        Exchange::Hyperliquid => 1500,
        _ => 1000,
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Script {
    pub name: String,
    pub source: String,
    pub inputs: Vec<f64>,
}

/// An active alert weighed at closes, as the quota sees it.
#[derive(Clone, Debug, PartialEq)]
pub struct Asked {
    pub id: i64,
    pub markets: Vec<String>,
    pub script: bool,
    pub timeframe: String,
}

impl Asked {
    /// From an alert row (`alerts::COLUMNS`).
    pub fn of(r: &tokio_postgres::Row) -> Self {
        Self { id: r.get(0), markets: alerts::markets(r), script: r.get::<_, String>(2) == "script", timeframe: r.get::<_, Option<String>>(12).unwrap_or_default() }
    }
}

/// Which markets of one owner's active alerts weighed at closes, oldest first,
/// the server weighs: none unless they are an account; then each alert's
/// markets it reads while they fit in `QUOTA`, a script's counted
/// `SCRIPT_WEIGHT` each and only from `SCRIPT_MIN_MS` up. An alert whose
/// markets do not all fit is left to the page whole, and a later, smaller one
/// may fit.
pub fn served(alerts: &[Asked], account: bool) -> HashMap<i64, Vec<String>> {
    let mut out = HashMap::new();
    if !account {
        return out;
    }
    let mut used = 0;
    for a in alerts {
        let shortest = if a.script { SCRIPT_MIN_MS } else { RULE_MIN_MS };
        if !ChartTimeframe::parse(&a.timeframe).is_some_and(|tf| tf.approx_ms() >= shortest) {
            continue;
        }
        let mine: Vec<String> = a.markets.iter().filter(|m| readable(m)).cloned().collect();
        let cost = mine.len() * if a.script { SCRIPT_WEIGHT } else { 1 };
        if mine.is_empty() || used + cost > QUOTA {
            continue;
        }
        used += cost;
        out.insert(a.id, mine);
    }
    out
}

/// A market's bars at one base interval, oldest first.
#[derive(Default)]
struct Series {
    bars: Vec<Candle>,
    /// How many the alerts on it need.
    need: usize,
    /// Read whole for `need`: from then on only topped up. A market with less
    /// history than asked is not read whole again at every close.
    warmed: usize,
    /// When it is next read.
    due: i64,
    /// Reads failed in a row: a market the exchange does not know is asked
    /// again ever more rarely, not every half minute for good.
    failures: u32,
}

/// How long after a failed read the next: a read held back by the minute's
/// weight goes at the next minute, a refused one waits longer each time.
fn retry_after(failures: u32, held_back: bool, now: i64) -> i64 {
    if held_back {
        return (now.div_euclid(60_000) + 1) * 60_000 + 500;
    }
    now + (RETRY_MS << failures.min(6)).min(MAX_RETRY_MS)
}

/// The base interval's own timeframe, for when its bars close.
fn base_frame(interval: Interval) -> ChartTimeframe {
    ChartTimeframe::parse(interval.as_str()).expect("every interval is a timeframe")
}

/// Bars at `base` needed for `LOOKBACK` bars of `tf`.
fn base_need(tf: ChartTimeframe, base: Interval) -> usize {
    let per = (tf.approx_ms() / base.ms().unwrap_or(tf.approx_ms()).max(1)).max(1) as usize;
    (LOOKBACK * per + per).min(MAX_BASE)
}

/// Whether `bars` hold the bar of `frame` that closed last before `now`.
fn has_closed(bars: &[Candle], frame: ChartTimeframe, now: i64) -> bool {
    let just_closed = frame.align(frame.align(now) - 1);
    bars.last().is_some_and(|b| b.open_time >= just_closed)
}

/// `fresh` laid over `bars` by open time: a bar read again replaces the one held.
fn merge(bars: &mut Vec<Candle>, fresh: Vec<Candle>, keep: usize) {
    for c in fresh {
        match bars.binary_search_by_key(&c.open_time, |b| b.open_time) {
            Ok(i) => bars[i] = c,
            Err(i) => bars.insert(i, c),
        }
    }
    if bars.len() > keep {
        bars.drain(..bars.len() - keep);
    }
}

pub fn start(pool: deadpool_postgres::Pool, doh: &Arc<Doh>, catalog: Arc<Catalog>, notify: Option<Arc<Notifier>>) {
    let http = reqwest::Client::builder().dns_resolver(doh.resolver()).timeout(Duration::from_secs(20)).build().unwrap_or_default();
    tokio::spawn(run(pool, http, catalog, notify));
}

async fn read(pool: &deadpool_postgres::Pool) -> anyhow::Result<Vec<Watched>> {
    let client = pool.get().await?;
    let rows = client
        .query(
            "SELECT a.id, a.owner, a.market, a.rule, a.timeframe, a.created_at, a.last_bar, a.markets, a.repeat, a.condition, a.script_name, a.source, a.inputs FROM alert a
             WHERE a.active AND a.timeframe IS NOT NULL
               AND ((a.condition = 'rule' AND a.rule IS NOT NULL) OR (a.condition = 'script' AND a.source IS NOT NULL))
               AND EXISTS (SELECT 1 FROM account c WHERE c.owner = a.owner)
             ORDER BY a.owner, a.id",
            &[],
        )
        .await?;
    // A watchlist market's newest firing: a bar not after it is not weighed, and
    // a market of an alert running once that has fired is done.
    let fired = client
        .query(
            "SELECT f.alert_id, f.market, max(f.bar) FROM alert_fired f JOIN alert a ON a.id = f.alert_id WHERE a.active AND a.markets IS NOT NULL GROUP BY f.alert_id, f.market",
            &[],
        )
        .await?;
    let fired: HashMap<(i64, String), i64> = fired.iter().map(|r| ((r.get(0), r.get(1)), r.get(2))).collect();
    let mut by_owner: HashMap<String, Vec<Asked>> = HashMap::new();
    for r in &rows {
        let markets: Vec<String> = r.get::<_, Option<Vec<String>>>(7).unwrap_or_else(|| vec![r.get(2)]);
        by_owner.entry(r.get(1)).or_default().push(Asked { id: r.get(0), markets, script: r.get::<_, String>(9) == "script", timeframe: r.get(4) });
    }
    let keep: HashMap<i64, Vec<String>> = by_owner.values().flat_map(|list| served(list, true)).collect();
    let mut out = Vec::new();
    for r in &rows {
        let id: i64 = r.get(0);
        let Some(markets) = keep.get(&id) else { continue };
        let watchlist = r.get::<_, Option<Vec<String>>>(7).is_some();
        let repeat: bool = r.get(8);
        for market in markets {
            let done = fired.get(&(id, market.clone())).copied();
            if watchlist && !repeat && done.is_some() {
                continue;
            }
            out.push(Watched {
                id,
                owner: r.get(1),
                market: market.clone(),
                watchlist,
                rule: r.get::<_, Option<String>>(3).unwrap_or_default(),
                script: r.get::<_, Option<String>>(11).map(|source| Script { name: r.get::<_, Option<String>>(10).unwrap_or_default(), source, inputs: r.get::<_, Option<Vec<f64>>>(12).unwrap_or_default() }),
                timeframe: r.get(4),
                created_at: r.get(5),
                last_bar: r.get::<_, Option<i64>>(6).max(done),
            });
        }
    }
    Ok(out)
}

/// A market's bars at `interval`, `limit` of them ending at `end` (or now), oldest first.
async fn fetch(http: &reqwest::Client, gate: &Gate, market: &MarketRef, native: &str, interval: Interval, end: Option<i64>, limit: u32) -> anyhow::Result<Vec<Candle>> {
    let (venue, exchange) = (market.venue, market.venue.exchange());
    let limit = limit.min(page_of(venue));
    if !gate.take(exchange, weight(exchange, limit), now_ms()) {
        bail!("waiting: this minute's reads at {} are spent, or it asked to wait", venue.id());
    }
    let until = end.unwrap_or_else(now_ms);
    let lacks = || anyhow::anyhow!("{} has no {} bars", venue.id(), interval.as_str());
    let (url, post) = match exchange {
        Exchange::Binance => (binance::klines_url(binance::default_rest(venue), market, interval, None, end, limit), None),
        Exchange::Bybit => (bybit::klines_url(bybit::REST, market, interval, None, end, limit), None),
        Exchange::Okx => (okx::klines_url(native, interval, end, limit).ok_or_else(lacks)?, None),
        Exchange::Bitget => (bitget::klines_url(venue, native, interval, end, limit).ok_or_else(lacks)?, None),
        Exchange::Bingx => (bingx::klines_url(venue, native, interval, until, limit).ok_or_else(lacks)?, None),
        Exchange::Hyperliquid => (hyperliquid::INFO.to_string(), Some(hyperliquid::candles_body(native, interval, until, limit).ok_or_else(lacks)?)),
        _ => bail!("{} history is not read here", venue.id()),
    };
    gate.turn(exchange).await;
    let resp = match post {
        Some(body) => http.post(&url).header("content-type", "application/json").body(body).send().await?,
        None => http.get(&url).send().await?,
    };
    let status = resp.status();
    if status.as_u16() == 429 || status.as_u16() == 418 {
        // Waited out as the exchange says, longer after a ban.
        let said = resp.headers().get("retry-after").and_then(|v| v.to_str().ok()).and_then(|v| v.parse::<i64>().ok()).unwrap_or(60);
        let wait = if status.as_u16() == 418 { said.max(300) } else { said.max(30) };
        gate.pause(exchange, now_ms() + wait.min(3600) * 1000);
        tracing::warn!(exchange = market.venue.id(), status = status.as_u16(), wait, "an exchange asks rule alerts to wait");
    }
    let body = resp.text().await?;
    if !status.is_success() {
        bail!("{status} from {url}");
    }
    let parsed = match exchange {
        Exchange::Binance => binance::parse_klines(&body),
        Exchange::Bybit => bybit::parse_klines(&body),
        Exchange::Okx => okx::parse_klines(venue, &body),
        Exchange::Bitget => bitget::parse_klines(&body),
        Exchange::Bingx => bingx::parse_klines(&body),
        _ => hyperliquid::parse_klines(&body),
    };
    if let Err(tradoor_venues::VenueError::Api { code, .. }) = &parsed {
        if slow_down(exchange, *code) {
            gate.pause(exchange, now_ms() + 60_000);
            tracing::warn!(exchange = venue.id(), code, "an exchange asks rule alerts to wait");
        }
    }
    let klines = parsed?;
    let (mut candles, taker) = candles_of(&klines)?;
    if let Some(taker) = taker {
        for (c, t) in candles.iter_mut().zip(taker) {
            c.taker_buy = Some(t);
        }
    }
    Ok(candles)
}

/// The series read whole when it holds too few, else its last three bars.
async fn top_up(http: &reqwest::Client, gate: &Gate, market: &str, native: &str, interval: Interval, series: &mut Series) -> anyhow::Result<()> {
    let m = MarketRef::parse(market).ok_or_else(|| anyhow::anyhow!("{market} is not a market"))?;
    if series.warmed >= series.need {
        let fresh = fetch(http, gate, &m, native, interval, None, 3).await?;
        merge(&mut series.bars, fresh, series.need);
        return Ok(());
    }
    let page = page_of(m.venue);
    let mut bars = fetch(http, gate, &m, native, interval, None, page).await?;
    // Back a page at a time, while the exchange has more.
    while bars.len() < series.need {
        let Some(oldest) = bars.first().map(|c| c.open_time) else { break };
        let older = fetch(http, gate, &m, native, interval, Some(oldest - 1), page).await?;
        if older.is_empty() {
            break;
        }
        let n = older.len();
        merge(&mut bars, older, usize::MAX);
        if n < page as usize {
            break;
        }
    }
    let keep = series.need;
    series.bars.clear();
    merge(&mut series.bars, bars, keep);
    series.warmed = keep;
    Ok(())
}

/// How many decimals a price near `close` is written with, for a script's `price(x)` and `tick`.
fn decimals_of(close: f64) -> u8 {
    match close.abs() {
        c if c >= 1000.0 => 2,
        c if c >= 10.0 => 3,
        c if c >= 1.0 => 4,
        c if c >= 0.01 => 6,
        _ => 8,
    }
}

/// What a script run on `bars` says of its newest bar: the texts of the
/// alert(…) calls that held there, a line each (`Some` though empty when they
/// give none), `None` where none held, or why it could not run.
pub fn run_script(bars: &[Candle], script: &Script) -> Result<Option<String>, String> {
    let col = |f: fn(&Candle) -> f64| bars.iter().map(f).collect::<Vec<f64>>();
    let (time, open, high, low, close, volume) = (col(|c| c.open_time as f64), col(|c| c.open), col(|c| c.high), col(|c| c.low), col(|c| c.close), col(|c| c.volume));
    let buy = col(|c| c.taker_buy.unwrap_or(-1.0));
    let decimals = decimals_of(close.last().copied().unwrap_or(1.0));
    let given = tradoor_frost_script::Bars { time: &time, open: &open, high: &high, low: &low, close: &close, volume: &volume, buy: &buy, whale_buy: &[], whale_sell: &[], others: &[] };
    let out = tradoor_frost_script::run_alerts(&script.source, &script.inputs, &given, decimals, tradoor_frost_script::ALERT_STEPS).map_err(|e| e.to_string())?;
    let held: Vec<String> = out.alerts.into_iter().filter_map(|a| a.text).collect();
    Ok((!held.is_empty()).then(|| held.iter().map(|t| t.trim()).filter(|t| !t.is_empty()).collect::<Vec<_>>().join("\n")))
}

/// Each script run on the newest closed bar of `bars`, the same script with the
/// same settings once: by id, what it said (see `run_script`).
pub fn weigh_scripts(bars: &[Candle], scripts: &[(i64, Script)]) -> Vec<(i64, Result<Option<String>, String>)> {
    let mut runs: Vec<(&Script, Result<Option<String>, String>)> = Vec::new();
    scripts
        .iter()
        .map(|(id, s)| {
            let got = match runs.iter().find(|(r, _)| r.source == s.source && r.inputs == s.inputs) {
                Some((_, got)) => got.clone(),
                None => {
                    let got = run_script(bars, s);
                    runs.push((s, got.clone()));
                    got
                }
            };
            (*id, got)
        })
        .collect()
}

/// Each rule weighed on the newest closed bar of `bars`, the studies they read
/// worked out once: the ids that fired.
pub fn weigh(bars: &[Candle], rules: &[(i64, String)]) -> Vec<i64> {
    // Equal rules, however many readers hold one, are weighed once.
    let mut texts: Vec<&str> = rules.iter().map(|(_, r)| r.as_str()).collect();
    texts.sort_unstable();
    texts.dedup();
    let parsed: Vec<(&str, Rule)> = texts.into_iter().filter_map(|t| Rule::parse(t).ok().map(|r| (t, r))).collect();
    let mut specs = Vec::new();
    for (_, rule) in &parsed {
        for spec in rule.studies() {
            if !specs.contains(&spec) {
                specs.push(spec);
            }
        }
    }
    let studies: Vec<_> = specs.iter().map(|s| compute_study_with(s, bars, &StudyInputs::default())).collect();
    let held: Vec<&str> = parsed.iter().filter(|(_, rule)| rule.evaluate(bars, &studies).is_ok_and(|f| f.last() == Some(&true))).map(|(t, _)| *t).collect();
    rules.iter().filter(|(_, r)| held.contains(&r.as_str())).map(|(id, _)| *id).collect()
}

async fn run(pool: deadpool_postgres::Pool, http: reqwest::Client, catalog: Arc<Catalog>, notify: Option<Arc<Notifier>>) {
    // A moment after a start for the database.
    tokio::time::sleep(Duration::from_secs(10)).await;
    let mut alerts: Vec<Watched> = Vec::new();
    let mut read_at = 0;
    let mut series: HashMap<(String, Interval), Series> = HashMap::new();
    // The newest closed bar weighed, a market and timeframe.
    let mut weighed: HashMap<(String, String), i64> = HashMap::new();
    let gate = Gate::default();
    let mut natives: HashMap<String, String> = HashMap::new();
    let mut over_cap = 0;
    loop {
        let now = now_ms();
        if now - read_at >= REFRESH_MS {
            match read(&pool).await {
                Ok(list) => {
                    if list.len() != alerts.len() {
                        tracing::info!(alerts = list.len(), "weighing rule alerts");
                    }
                    alerts = list;
                    read_at = now;
                }
                Err(e) => tracing::warn!(error = %e, "reading rule alerts"),
            }
        }

        // The series the alerts need, each as deep as its deepest timeframe asks.
        // Past `MAX_SERIES`, the ones most alerts ask for are kept, the same ones every time.
        let mut need: HashMap<(String, Interval), (usize, usize)> = HashMap::new();
        for a in &alerts {
            let Some(tf) = ChartTimeframe::parse(&a.timeframe) else { continue };
            let Some(base) = MarketRef::parse(&a.market).and_then(|m| base_for(m.venue, tf)) else { continue };
            let n = need.entry((a.market.clone(), base)).or_default();
            (n.0, n.1) = (n.0.max(base_need(tf, base)), n.1 + 1);
        }
        let mut need: Vec<((String, Interval), (usize, usize))> = need.into_iter().collect();
        need.sort_unstable_by(|(ka, (_, a)), (kb, (_, b))| b.cmp(a).then_with(|| (&ka.0, ka.1.as_str()).cmp(&(&kb.0, kb.1.as_str()))));
        if need.len() > MAX_SERIES && need.len() != over_cap {
            tracing::warn!(series = need.len(), kept = MAX_SERIES, "more markets than rule alerts read here; the least asked are left to the page");
        }
        over_cap = need.len();
        need.truncate(MAX_SERIES);
        series.retain(|k, _| need.iter().any(|(n, _)| n == k));
        weighed.retain(|(m, tf), _| alerts.iter().any(|a| &a.market == m && &a.timeframe == tf));
        for (key, (n, _)) in need {
            series.entry(key).or_default().need = n;
        }

        // Read what is due, a few at once, then weigh the timeframes on what was read.
        let mut read_now: Vec<(String, Interval)> = Vec::new();
        // Top-ups first, small and due at a close; a series read whole waits its turn.
        let mut due: Vec<(bool, (String, Interval))> = series.iter().filter(|(_, s)| s.due <= now).map(|(k, s)| (s.warmed < s.need, k.clone())).collect();
        due.sort_unstable_by_key(|(whole, _)| *whole);
        let due: Vec<(String, Interval)> = due.into_iter().map(|(_, k)| k).collect();
        for batch in due.chunks(READS_AT_ONCE) {
            let mut taken: Vec<((String, Interval), Series)> = batch.iter().map(|k| (k.clone(), series.remove(k).unwrap_or_default())).collect();
            // Each market in its exchange's own name: `BTC-USDT-SWAP`, `BTC`.
            for ((market, _), _) in &taken {
                if !natives.contains_key(market) {
                    if let Some(m) = MarketRef::parse(market) {
                        let theirs = catalog.native_names(m.venue, std::slice::from_ref(&m.symbol)).await;
                        natives.insert(market.clone(), theirs.get(&m.symbol).cloned().unwrap_or(m.symbol));
                    }
                }
            }
            let results = futures_util::future::join_all(taken.iter_mut().map(|((market, interval), s)| {
                let native = natives.get(market).map_or(market.as_str(), String::as_str);
                top_up(&http, &gate, market, native, *interval, s)
            }))
            .await;
            for (((market, interval), mut s), result) in taken.into_iter().zip(results) {
                match result {
                    Ok(()) => {
                        s.failures = 0;
                        let frame = base_frame(interval);
                        let now = now_ms();
                        let forming = frame.align(now);
                        // The bar that just closed is not in the exchange's answer yet:
                        // asked again shortly, rather than weighed on what it had before.
                        if !has_closed(&s.bars, frame, now) && now - forming < LATE_MS {
                            s.due = now + AGAIN_MS;
                        } else {
                            s.due = frame.end(forming) + MarketRef::parse(&market).map_or(SETTLE_MS, |m| settle(m.venue.exchange()));
                            read_now.push((market.clone(), interval));
                        }
                    }
                    Err(e) => {
                        let held_back = e.to_string().starts_with("waiting");
                        if !held_back {
                            s.failures += 1;
                            tracing::warn!(market = %market, interval = interval.as_str(), failures = s.failures, error = %e, "reading bars for rule alerts");
                        }
                        s.due = retry_after(s.failures, held_back, now);
                    }
                }
                series.insert((market, interval), s);
            }
        }

        let mut told: HashMap<String, Vec<telegram::RuleFired>> = HashMap::new();
        for (market, interval) in read_now {
            let Some(s) = series.get(&(market.clone(), interval)) else { continue };
            let mut frames: Vec<&str> = alerts.iter().filter(|a| a.market == market && ChartTimeframe::parse(&a.timeframe).zip(MarketRef::parse(&market)).and_then(|(t, m)| base_for(m.venue, t)) == Some(interval)).map(|a| a.timeframe.as_str()).collect();
            frames.sort_unstable();
            frames.dedup();
            for name in frames {
                let Some(tf) = ChartTimeframe::parse(name) else { continue };
                let now = now_ms();
                let mut closed = fold(&s.bars, tf, now);
                let Some(last) = closed.last().copied() else { continue };
                let key = (market.clone(), name.to_string());
                if weighed.get(&key).is_some_and(|&t| t >= last.open_time) {
                    continue;
                }
                weighed.insert(key, last.open_time);
                let closed_at = tf.end(last.open_time);
                if now - closed_at > STALE_MS {
                    continue;
                }
                if closed.len() > LOOKBACK {
                    closed.drain(..closed.len() - LOOKBACK);
                }
                let due: Vec<&Watched> = alerts.iter().filter(|a| a.market == market && a.timeframe == name && a.created_at < closed_at && a.last_bar.is_none_or(|b| b < last.open_time)).collect();
                let rules: Vec<(i64, String)> = due.iter().filter(|a| a.script.is_none()).map(|a| (a.id, a.rule.clone())).collect();
                let scripts: Vec<(i64, Script)> = due.iter().filter_map(|a| a.script.clone().map(|s| (a.id, s))).collect();
                if rules.is_empty() && scripts.is_empty() {
                    continue;
                }
                let (fired, ran) = match tokio::task::spawn_blocking(move || (weigh(&closed, &rules), weigh_scripts(&closed, &scripts))).await {
                    Ok(f) => f,
                    Err(e) => {
                        tracing::warn!(error = %e, "weighing rule alerts");
                        continue;
                    }
                };
                let mut fired: Vec<(i64, Option<String>)> = fired.into_iter().map(|id| (id, None)).collect();
                for (id, got) in ran {
                    match got {
                        Ok(Some(text)) => fired.push((id, Some(text))),
                        Ok(None) => {}
                        Err(why) => {
                            tracing::info!(alert = id, market = %market, error = %why, "script alert stopped");
                            if let Ok(client) = pool.get().await {
                                let _ = alerts::record_error(&client, id, &why).await;
                            }
                            read_at = 0;
                        }
                    }
                }
                for (id, text) in fired {
                    let Some(a) = alerts.iter().find(|a| a.id == id && a.market == market) else { continue };
                    let text = text.filter(|t| !t.is_empty());
                    match record(&pool, a, last.close, last.open_time, text.as_deref()).await {
                        Ok(Some(row)) => {
                            tracing::info!(alert = id, market = %market, timeframe = name, "rule alert fired");
                            told.entry(a.owner.clone()).or_default().push(telegram::RuleFired {
                                market: market.clone(),
                                title: a.script.as_ref().map_or_else(|| alerts::rule_title(Some(&a.rule)).unwrap_or_default(), |s| s.name.clone()),
                                timeframe: name.to_string(),
                                close: last.close,
                                message: telegram::joined(text.as_deref(), row.get::<_, Option<String>>(4).as_deref()),
                            });
                        }
                        Ok(None) => {}
                        Err(e) => tracing::warn!(alert = id, error = %e, "recording a rule alert"),
                    }
                }
            }
        }
        if !told.is_empty() {
            // Taken again at once: a fired alert may have stopped, or moved its last bar.
            read_at = 0;
        }
        if let Some(t) = notify.as_ref() {
            let at = now_ms();
            for (owner, fired) in told {
                t.send_to_owner(&owner, |offset| telegram::rule_batch_text(&fired, at, offset)).await;
            }
        }
        tokio::time::sleep(TICK).await;
    }
}

async fn record(pool: &deadpool_postgres::Pool, a: &Watched, close: f64, bar: i64, text: Option<&str>) -> anyhow::Result<Option<tokio_postgres::Row>> {
    let client = pool.get().await?;
    let market = a.watchlist.then_some(a.market.as_str());
    Ok(alerts::record_rule_trigger(&client, &a.owner, a.id, market, close, bar, now_ms(), text).await?.map(|(row, _)| row))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_account_has_its_oldest_markets_read_here_weighed() {
        let one = |m: &str| vec![m.to_string()];
        let many = |n: usize| (0..n).map(|i| format!("binance-perp:C{i}USDT")).collect::<Vec<_>>();
        let asked = |id: i64, markets: Vec<String>| Asked { id, markets, script: false, timeframe: "1h".into() };
        let mut list: Vec<Asked> = (1..=QUOTA as i64 + 5).map(|i| asked(i, one(if i == 2 { "kraken-spot:BTCUSD" } else { "binance-perp:BTCUSDT" }))).collect();
        let got = served(&list, true);
        assert_eq!(got.len(), QUOTA);
        assert!(!got.contains_key(&2), "kraken's history is the page's to read");
        assert!(got.contains_key(&(QUOTA as i64 + 1)) && !got.contains_key(&(QUOTA as i64 + 2)), "the oldest on markets read here");
        assert!(served(&list, false).is_empty(), "a browser that has not signed in keeps them in its page");

        // A watchlist counts its markets, those read here only.
        list.truncate(3);
        let mut mixed = many(QUOTA - 3);
        mixed.push("kraken-perp:BTCUSD".into());
        list.push(asked(4, mixed));
        list.push(asked(5, many(2)));
        list.push(asked(6, one("binance-perp:ETHUSDT")));
        let got = served(&list, true);
        assert_eq!(got[&4].len(), QUOTA - 3, "kraken's market is left to the page");
        assert!(!got.contains_key(&5), "two more markets do not fit");
        assert!(got.contains_key(&6), "one more does");

        // A script counts twice, and only from 5m up.
        let script = |id: i64, n: usize, tf: &str| Asked { id, markets: many(n), script: true, timeframe: tf.into() };
        let got = served(&[script(1, 3, "5m"), script(2, QUOTA / SCRIPT_WEIGHT, "15m"), script(3, 1, "4h"), asked(4, one("binance-perp:BTCUSDT"))], true);
        assert!(!got.contains_key(&1), "a 5m script runs in the page");
        assert_eq!(got[&2].len(), QUOTA / SCRIPT_WEIGHT);
        assert!(!got.contains_key(&3) && !got.contains_key(&4), "the quota is spent");
        let got = served(&[asked(1, one("binance-spot:BTCUSDT")), Asked { timeframe: "5m".into(), ..asked(2, one("binance-spot:BTCUSDT")) }], true);
        assert!(got.contains_key(&1) && !got.contains_key(&2), "under 15m is the page's alone");
        assert!(readable("bybit-spot:ETHUSDT") && readable("binance-spot:ETHUSDT") && !readable("kraken-perp:BTCUSD"));
    }

    #[tokio::test]
    async fn requests_to_one_exchange_are_spaced_and_others_go_at_once() {
        let gate = Gate::default();
        let t = std::time::Instant::now();
        for _ in 0..4 {
            gate.turn(Exchange::Okx).await;
        }
        let okx = t.elapsed().as_millis() as i64;
        assert!(okx >= 3 * gap(Exchange::Okx) - 5, "four to OKX take three gaps: {okx} ms");
        let t = std::time::Instant::now();
        gate.turn(Exchange::Bitget).await;
        assert!(t.elapsed().as_millis() < 20, "another exchange waits for none of them");
        assert!(slow_down(Exchange::Bingx, 100410) && slow_down(Exchange::Okx, 50011) && !slow_down(Exchange::Okx, 51001));
    }

    #[test]
    fn reads_keep_to_a_minutes_weight_and_wait_when_asked() {
        let gate = Gate::default();
        let t = 1_000 * 60_000;
        assert!((0..WEIGHT_A_MIN).all(|_| gate.take(Exchange::Binance, 1, t)));
        assert!(!gate.take(Exchange::Binance, 1, t + 1), "the minute is spent");
        assert!(gate.take(Exchange::Bybit, 1, t + 1), "another exchange has its own");
        assert!(gate.take(Exchange::Binance, 5, t + 60_000), "a new minute");
        gate.pause(Exchange::Binance, t + 200_000);
        assert!(!gate.take(Exchange::Binance, 1, t + 120_000) && gate.take(Exchange::Binance, 1, t + 200_001));
        assert_eq!(retry_after(0, true, t + 5_000), t + 60_500, "held back: the next minute");
        assert_eq!([1, 2, 3, 20].map(|f| retry_after(f, false, t) - t), [60_000, 120_000, 240_000, MAX_RETRY_MS], "refused: longer each time");
        assert_eq!([weight(Exchange::Binance, 3), weight(Exchange::Binance, 1000), weight(Exchange::Binance, 1500), weight(Exchange::Bybit, 1000)], [1, 5, 10, 1]);
    }

    #[test]
    fn a_close_is_weighed_only_once_its_bar_is_in() {
        let bar = |t: i64| Candle { open_time: t, open: 1.0, high: 1.0, low: 1.0, close: 1.0, volume: 1.0, quote_volume: None, taker_buy: None };
        let h1 = base_frame(Interval::H1);
        let now = 10 * 3_600_000 + 5_000;
        assert!(!has_closed(&[bar(8 * 3_600_000)], h1, now), "the 9:00 bar is not in yet");
        assert!(has_closed(&[bar(8 * 3_600_000), bar(9 * 3_600_000)], h1, now));
        assert!(has_closed(&[bar(9 * 3_600_000), bar(10 * 3_600_000)], h1, now), "the forming bar after it");
    }

    #[test]
    fn bars_read_again_replace_those_held() {
        let bar = |t: i64, c: f64| Candle { open_time: t, open: c, high: c, low: c, close: c, volume: 1.0, quote_volume: None, taker_buy: None };
        let mut bars = vec![bar(1, 1.0), bar(2, 2.0), bar(3, 3.0)];
        merge(&mut bars, vec![bar(3, 3.5), bar(4, 4.0)], 3);
        assert_eq!(bars.iter().map(|b| (b.open_time, b.close)).collect::<Vec<_>>(), [(2, 2.0), (3, 3.5), (4, 4.0)]);
    }

    #[test]
    fn a_timeframe_folded_from_many_asks_for_as_many_base_bars() {
        let need = |tf: &str| {
            let tf = ChartTimeframe::parse(tf).unwrap();
            base_need(tf, tf.source().interval)
        };
        assert_eq!(need("1h"), LOOKBACK + 1);
        assert_eq!(need("3h"), 3 * LOOKBACK + 3);
        assert_eq!(need("7m"), MAX_BASE);
        // A timeframe an exchange has no bars of is folded from shorter ones it has.
        let base = |venue: Venue, tf: &str| base_for(venue, ChartTimeframe::parse(tf).unwrap());
        assert_eq!(base(Venue::BitgetPerp, "2h"), Some(Interval::H1));
        assert_eq!(base(Venue::BingxSpot, "1d"), Some(Interval::H4));
        assert_eq!(base(Venue::HyperliquidPerp, "1w"), Some(Interval::D1));
        assert_eq!(base(Venue::HyperliquidPerp, "6h"), Some(Interval::H2));
        assert_eq!(base(Venue::OkxPerp, "4h"), Some(Interval::H4));
        assert_eq!(base(Venue::BinancePerp, "1M"), Some(Interval::Mo1));
        assert!(readable("okx-perp:BTCUSDT") && readable("hyperliquid-perp:BTCUSD") && readable("bingx-spot:BTCUSDT") && !readable("kraken-spot:BTCUSD"));
    }

    #[test]
    fn each_rule_is_weighed_on_the_newest_closed_bar() {
        let closes = [10.0, 12.0, 9.0, 8.0, 11.0];
        let bars: Vec<Candle> = closes.iter().enumerate().map(|(i, &c)| Candle { open_time: i as i64, open: c, high: c, low: c, close: c, volume: 1.0, quote_volume: None, taker_buy: None }).collect();
        let rules = vec![(1, "close crossing_up 10".to_string()), (2, "close less 9".to_string()), (3, "nonsense".to_string()), (4, "close greater 10.5 & rsi:2/rsi greater 0".to_string())];
        assert_eq!(weigh(&bars, &rules), [1, 4]);
    }

    #[test]
    fn a_script_alert_says_what_its_alerts_held_on_the_newest_bar_and_why_it_cannot_run() {
        let bars: Vec<Candle> = [10.0, 12.0, 9.0, 8.0, 11.0].iter().enumerate().map(|(i, &c)| Candle { open_time: i as i64 * 60_000, open: c, high: c, low: c, close: c, volume: 1.0, quote_volume: None, taker_buy: None }).collect();
        let script = |source: &str| Script { name: "S".into(), source: source.into(), inputs: vec![] };
        assert_eq!(run_script(&bars, &script("alert(close > close[1], \"Up \" + str(close))\nalert(close > 100, \"Never\")")), Ok(Some("Up 11".into())));
        assert_eq!(run_script(&bars, &script("alert(close < close[1], \"Down\")")), Ok(None), "it held before, not on the newest");
        assert_eq!(run_script(&bars, &script("alert(close > 0)")), Ok(Some(String::new())), "held, with no text");
        assert!(run_script(&bars, &script("alert(close(\"okx-spot\") > 0)")).unwrap_err().contains("its own market"));
        let heavy = script("s = 0\nfor i = 0 to 9999 {\n  for j = 0 to 999 {\n    s = s + j\n  }\n}\nalert(s > 0)");
        assert!(run_script(&bars, &heavy).unwrap_err().contains("too long"));
        let same = weigh_scripts(&bars, &[(1, script("alert(close > 10)")), (2, script("alert(close > 10)")), (3, script("alert(close > 99)"))]);
        assert_eq!(same, [(1, Ok(Some(String::new()))), (2, Ok(Some(String::new()))), (3, Ok(None))]);
    }

    /// Timings for the load estimate: `cargo test --release -p tradoor-server -- --ignored --nocapture cost_of`.
    #[test]
    #[ignore]
    fn cost_of_a_close() {
        use std::time::Instant;
        let mut x = 50_000.0_f64;
        let mut seed = 7u64;
        let bars: Vec<Candle> = (0..LOOKBACK as i64)
            .map(|i| {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                let r = ((seed >> 33) as f64 / (1u64 << 31) as f64) - 0.5;
                let o = x;
                x *= 1.0 + r * 0.01;
                Candle { open_time: i * 3_600_000, open: o, high: o.max(x) * 1.002, low: o.min(x) * 0.998, close: x, volume: 100.0 + r.abs() * 900.0, quote_volume: None, taker_buy: None }
            })
            .collect();
        let time = |what: &str, n: u32, f: &mut dyn FnMut()| {
            f();
            let t = Instant::now();
            for _ in 0..n {
                f();
            }
            println!("{what}: {:.3} ms", t.elapsed().as_secs_f64() * 1000.0 / f64::from(n));
        };
        let usual = ["rsi:14/rsi crossing_down 30", "stochrsi/k crossing_up stochrsi/d", "ema:9/ema crossing_up ema:21/ema", "sma:50/sma crossing_up sma:200/sma", "close crossing_up vwap/vwap", "macd:12:26:9/macd crossing_up macd:12:26:9/signal", "close crossing_up bb:20:2/upper", "volume greater 2x20", "rsi:14/rsi bull_div 5:5:60", "close moving_up:12 5"];
        let one = vec![(1, usual[0].to_string())];
        time("1 rule", 200, &mut || drop(weigh(&bars, &one)));
        let ten_same: Vec<(i64, String)> = (0..10).map(|i| (i, usual[1].to_string())).collect();
        time("10 users, the same rule", 200, &mut || drop(weigh(&bars, &ten_same)));
        let mix: Vec<(i64, String)> = usual.iter().enumerate().map(|(i, r)| (i as i64, r.to_string())).collect();
        time("10 different usual rules", 200, &mut || drop(weigh(&bars, &mix)));
        let many: Vec<(i64, String)> = (0..500).map(|i| (i, format!("ema:{}/ema crossing_up ema:{}/ema & rsi:{}/rsi less 40", 5 + i % 100, 110 + i % 90, 5 + i % 40))).collect();
        time("500 rules, each its own lengths", 5, &mut || drop(weigh(&bars, &many)));
        let script = |src: &str| vec![(1, Script { name: "s".into(), source: src.into(), inputs: vec![] })];
        let usual_script = script("fast = ema(close, 9)\nslow = ema(close, 21)\nr = rsi(close, 14)\nplot(fast, \"Fast\")\nalert(crossover(fast, slow) and r < 60, \"Up \" + str(close))");
        time("usual script", 50, &mut || drop(weigh_scripts(&bars, &usual_script)));
        let heavy = script("s = 0\nfor i = 0 to 9999 {\n  for j = 0 to 999 {\n    s = s + j\n  }\n}\nalert(s > 0)");
        let got = weigh_scripts(&bars, &heavy);
        println!("heaviest script: {:?}", got[0].1.as_ref().map(|_| "ran").map_err(|e| e.chars().take(60).collect::<String>()));
        time("heaviest script (to its step limit)", 5, &mut || drop(weigh_scripts(&bars, &heavy)));
    }

    /// 5000 readers' alerts held and one close where every series closes at
    /// once: `cargo test --release -p tradoor-server -- --ignored --nocapture a_close_for`.
    #[test]
    #[ignore]
    fn a_close_for_five_thousand_readers() {
        use std::time::Instant;
        let rss = || std::fs::read_to_string("/proc/self/status").ok().and_then(|s| s.lines().find(|l| l.starts_with("VmRSS")).and_then(|l| l.split_whitespace().nth(1)?.parse::<f64>().ok())).unwrap_or(0.0) / 1024.0;
        let start = rss();
        let mut seed = 11u64;
        let mut next = move || {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (seed >> 33) as f64 / (1u64 << 31) as f64
        };
        // MAX_SERIES markets × base intervals, LOOKBACK + 1 bars each.
        let series: Vec<Vec<Candle>> = (0..MAX_SERIES)
            .map(|_| {
                let mut x = 100.0 + next() * 1000.0;
                (0..=LOOKBACK as i64)
                    .map(|i| {
                        let o = x;
                        x *= 1.0 + (next() - 0.5) * 0.01;
                        Candle { open_time: i * 60_000, open: o, high: o.max(x) * 1.001, low: o.min(x) * 0.999, close: x, volume: 10.0 + next() * 90.0, quote_volume: Some(1.0), taker_buy: Some(5.0) }
                    })
                    .collect()
            })
            .collect();
        let held_series = rss() - start;
        let usual = ["rsi:14/rsi crossing_down 30", "rsi:14/rsi crossing_up 70", "stochrsi/k crossing_up stochrsi/d", "ema:9/ema crossing_up ema:21/ema", "sma:50/sma crossing_up sma:200/sma", "close crossing_up vwap/vwap", "macd:12:26:9/macd crossing_up macd:12:26:9/signal", "volume greater 2x20", "close crossing_up ema:200/ema", "rsi:14/rsi bull_div 5:5:60"];
        // 35 000 rule alerts and 10 000 watchlist markets over the series, 500 scripts.
        let before = rss();
        let alerts: Vec<Watched> = (0..45_000)
            .map(|i| {
                let lengths = if next() < 0.3 { format!("ema:{}/ema crossing_up ema:21/ema", [5, 8, 10, 12, 13, 20][i % 6]) } else { usual[i % usual.len()].to_string() };
                Watched { id: i as i64, owner: format!("loadtest-{:05}", i / 9), market: format!("binance-perp:C{}USDT", i % MAX_SERIES), watchlist: false, rule: lengths, script: None, timeframe: "1m".into(), created_at: 0, last_bar: None }
            })
            .collect();
        let held_alerts = rss() - before;
        let script = Script { name: "Cross".into(), source: "fast = ema(close, 9)\nslow = ema(close, 21)\nalert(crossover(fast, slow), \"Up \" + str(close))".into(), inputs: vec![] };
        let t = Instant::now();
        let mut fired = 0;
        let mut peak = 0.0_f64;
        for (k, bars) in series.iter().enumerate() {
            let market = format!("binance-perp:C{k}USDT");
            let rules: Vec<(i64, String)> = alerts.iter().filter(|a| a.market == market).map(|a| (a.id, a.rule.clone())).collect();
            let scripts: Vec<(i64, Script)> = (0..if k < 250 { 2 } else { 0 }).map(|j| (j, script.clone())).collect();
            fired += weigh(bars, &rules).len();
            fired += weigh_scripts(bars, &scripts).iter().filter(|(_, r)| matches!(r, Ok(Some(_)))).count();
            peak = peak.max(rss());
        }
        println!("series held: {held_series:.1} MB, alerts held: {held_alerts:.1} MB");
        println!("one close of all {MAX_SERIES} series, {} alerts: {:.0} ms, {fired} fired, peak RSS {:.1} MB above start", alerts.len(), t.elapsed().as_secs_f64() * 1000.0, peak - start);
    }
}
