//! The order book heatmap's history: what rested in Binance's BTC, ETH and SOL
//! perpetuals' books at each price, sampled every three seconds, so a chart can show the
//! book from before it was opened (web/src/components/Heatmap.tsx draws it).
//!
//! The book is kept from Binance's REST snapshot and its changes on the
//! stream, lined up as Binance asks: a change names the one before it (`pu`),
//! and one missed means a new snapshot. Every three seconds the book is summed
//! into rows of its market's step around the price, a column of `ROWS` of them.
//!
//! Columns are stored in blocks, packed as `tradoor_codec::heat` writes them
//! and deflated: some sixty bytes a column, under two megabytes a day a market. Two
//! resolutions are kept: every column for a week, and a column a minute — the
//! book as it stood at the minute's close, so what was filled or pulled in it
//! is gone, as it was from the book — for a year. A reader is sent columns already folded to its chart's
//! width, never every three-second column of a month.

use std::collections::{BTreeMap, HashMap};
use std::io::{Read, Write};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::{Query, State};
use axum::http::header;
use axum::response::{IntoResponse, Response};
use axum::Json;
use flate2::read::DeflateDecoder;
use flate2::write::DeflateEncoder;
use flate2::Compression;
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::time::{sleep, sleep_until, Instant};
use tokio_tungstenite::tungstenite::Message;
use tradoor_codec::heat::{self, Column, MID, ROWS};
use tradoor_store::now_ms;

use crate::api::{ApiError, ApiResult, AppState};
use crate::dns::Doh;

/// The market recorded, and a row's height in dollars.
/// A market recorded: its name, Binance's symbol, and a row's height in price —
/// a round step near 0.04% of the price, as the page picks its own
/// (web/src/lib/heatmap.ts, heatStep), so the two line up.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Market {
    pub(crate) market: &'static str,
    pub(crate) symbol: &'static str,
    pub(crate) step: f64,
}

pub(crate) const MARKETS: [Market; 3] = [
    Market { market: "binance-perp:BTCUSDT", symbol: "BTCUSDT", step: 25.0 },
    Market { market: "binance-perp:ETHUSDT", symbol: "ETHUSDT", step: 1.0 },
    Market { market: "binance-perp:SOLUSDT", symbol: "SOLUSDT", step: 0.05 },
];

pub(crate) fn market_of(name: &str) -> Option<Market> {
    MARKETS.iter().copied().find(|m| m.market == name)
}

pub(crate) fn market_for_coin(coin: &str) -> Option<Market> {
    let target = format!("binance-perp:{}USDT", coin.trim().to_ascii_uppercase());
    market_of(&target)
}

/// Load recent 1-minute orderbook heatmap columns for a supported coin (`BTC`, `ETH`, `SOL`),
/// blending stored 1-minute blocks with the latest 15 minutes of 3-second (`FINE`) blocks folded
/// to 1-minute resolution so the right edge stays live up to the last minute.
pub(crate) async fn load_recent_minute_columns(
    pool: &deadpool_postgres::Pool,
    coin: &str,
    minutes: i64,
) -> Option<(Market, Vec<Column>)> {
    let m = market_for_coin(coin)?;
    let mins = minutes.clamp(15, 720);
    let now = now_ms();
    let from = now - mins * MINUTE.ms;
    let fine_from = now - 15 * MINUTE.ms;
    let min_span = MINUTE.block * MINUTE.ms;
    let fine_span = FINE.block * FINE.ms;
    let (k0, k1) = (from.div_euclid(MINUTE.ms), now.div_euclid(MINUTE.ms));
    let (fk0, fk1) = (fine_from.div_euclid(FINE.ms), now.div_euclid(FINE.ms));

    let client = pool.get().await.ok()?;
    let bands = crate::heatmap_history::bands(m.market);
    let mut min_blobs: Vec<Vec<u8>> = Vec::new();
    for market_name in [m.market, bands.as_str()] {
        if let Ok(rows) = client
            .query(
                "SELECT data FROM heatmap_block WHERE market = $1 AND res = $2 AND start > $3 AND start <= $4 ORDER BY start",
                &[&market_name, &(MINUTE.ms as i32), &(from - min_span), &now],
            )
            .await
        {
            for r in rows {
                min_blobs.push(r.get::<_, Vec<u8>>(0));
            }
        }
    }
    let mut fine_blobs: Vec<Vec<u8>> = Vec::new();
    if let Ok(rows) = client
        .query(
            "SELECT data FROM heatmap_block WHERE market = $1 AND res = $2 AND start > $3 AND start <= $4 ORDER BY start",
            &[&m.market, &(FINE.ms as i32), &(fine_from - fine_span), &now],
        )
        .await
    {
        for r in rows {
            fine_blobs.push(r.get::<_, Vec<u8>>(0));
        }
    }
    drop(client);

    let step_ratio = MINUTE.ms / FINE.ms; // 20 fine columns per minute
    let cols = tokio::task::spawn_blocking(move || {
        let mut by_min: BTreeMap<i64, Column> = BTreeMap::new();
        for blob in &min_blobs {
            if let Some(decoded) = unpack(blob) {
                for c in decoded.into_iter().filter(|c| (k0..=k1).contains(&c.k)) {
                    by_min.entry(c.k).or_insert(c);
                }
            }
        }
        let mut fine_map: BTreeMap<i64, Column> = BTreeMap::new();
        for blob in &fine_blobs {
            if let Some(decoded) = unpack(blob) {
                for c in decoded.into_iter().filter(|c| (fk0..=fk1).contains(&c.k)) {
                    fine_map.entry(c.k).or_insert(c);
                }
            }
        }
        let fine_vec: Vec<Column> = fine_map.into_values().collect();
        for folded in heat::fold(&fine_vec, step_ratio) {
            if (k0..=k1).contains(&folded.k) {
                by_min.insert(folded.k, folded);
            }
        }
        by_min.into_values().collect::<Vec<Column>>()
    })
    .await
    .ok()?;

    (!cols.is_empty()).then_some((m, cols))
}
const STREAMS: [&str; 2] = ["wss://fstream.binance.com/public/ws", "wss://fstream.binance.com/ws"];
const SNAPSHOT: &str = "https://fapi.binance.com/fapi/v1/depth?limit=1000&symbol=";
/// A column this often.
const SAMPLE_MS: i64 = 3_000;
/// The two resolutions kept: a block's columns and how long each is kept.
const FINE: Res = Res { ms: SAMPLE_MS, block: 200, kept_ms: 7 * DAY };
pub(crate) const MINUTE: Res = Res { ms: 60_000, block: 360, kept_ms: 365 * DAY };
const DAY: i64 = 24 * 3_600_000;
/// The minute block being filled is written down this many flushes apart: it is six hours of
/// columns, and every write of it leaves Postgres an old copy to clean away.
const MINUTE_FLUSHES: u32 = 10;
/// Columns one reply may hold.
const MAX_COLUMNS: i64 = 4_000;
/// How often the blocks being filled are written down.
const FLUSH: Duration = Duration::from_secs(60);
/// Levels further than this share of the price are let go: no row reaches them.
const REACH: f64 = 0.06;
const RETRY_SECS: [u64; 5] = [1, 3, 5, 10, 30];
const SILENCE: Duration = Duration::from_secs(30);

#[derive(Clone, Copy)]
pub(crate) struct Res {
    /// A column's width.
    pub(crate) ms: i64,
    /// Columns a block.
    block: i64,
    kept_ms: i64,
}

impl Res {
    /// The block a column `k` falls in, as the time it starts.
    pub(crate) fn start(&self, k: i64) -> i64 {
        k.div_euclid(self.block) * self.block * self.ms
    }
}

/// One side of the book: price in hundredths of a dollar to size in coins.
type Side = BTreeMap<i64, f64>;

#[derive(Default)]
pub(crate) struct Book {
    bids: Side,
    asks: Side,
    /// The last change applied, once the book is whole.
    last: Option<i64>,
    /// `last` is the snapshot's own id, no change yet applied after it: the next spans it rather than follows on.
    at_snapshot: bool,
}

fn cents(price: &str) -> Option<i64> {
    let p: f64 = price.parse().ok()?;
    (p.is_finite() && p > 0.0).then(|| (p * 100.0).round() as i64)
}

fn apply(side: &mut Side, levels: Option<&Value>) {
    for level in levels.and_then(Value::as_array).into_iter().flatten() {
        let (Some(price), Some(size)) = (level.get(0).and_then(Value::as_str).and_then(cents), level.get(1).and_then(Value::as_str).and_then(|s| s.parse::<f64>().ok())) else { continue };
        if size > 0.0 {
            side.insert(price, size);
        } else {
            side.remove(&price);
        }
    }
}

impl Book {
    /// The book from a snapshot, and the changes heard while it was asked for:
    /// those it already holds dropped, the rest applied if they follow on from it.
    pub(crate) fn snapshot(&mut self, body: &Value, buffered: &[Value]) -> bool {
        let Some(id) = body.get("lastUpdateId").and_then(Value::as_i64) else { return false };
        (self.bids, self.asks, self.last, self.at_snapshot) = (Side::new(), Side::new(), None, false);
        apply(&mut self.bids, body.get("bids"));
        apply(&mut self.asks, body.get("asks"));
        for change in buffered {
            let (Some(from), Some(to)) = (change.get("U").and_then(Value::as_i64), change.get("u").and_then(Value::as_i64)) else { continue };
            if to < id {
                continue;
            }
            // The first change kept spans the snapshot; every one after follows on from the one before.
            if self.last.is_none() {
                if from > id {
                    return false;
                }
                apply(&mut self.bids, change.get("b"));
                apply(&mut self.asks, change.get("a"));
                self.last = Some(to);
            } else if !self.change(change) {
                return false;
            }
        }
        if self.last.is_none() {
            (self.last, self.at_snapshot) = (Some(id), true);
        }
        true
    }

    /// A change from the stream: false when one was missed and the book is no longer whole.
    pub(crate) fn change(&mut self, change: &Value) -> bool {
        let Some(last) = self.last else { return false };
        let (Some(to), Some(prev)) = (change.get("u").and_then(Value::as_i64), change.get("pu").and_then(Value::as_i64)) else { return true };
        if to <= last {
            return true;
        }
        let from = change.get("U").and_then(Value::as_i64).unwrap_or(i64::MAX);
        if if self.at_snapshot { from > last + 1 } else { prev != last } {
            self.last = None;
            return false;
        }
        apply(&mut self.bids, change.get("b"));
        apply(&mut self.asks, change.get("a"));
        (self.last, self.at_snapshot) = (Some(to), false);
        true
    }

    pub(crate) fn mid(&self) -> Option<f64> {
        let (bid, ask) = (*self.bids.keys().next_back()?, *self.asks.keys().next()?);
        (bid < ask).then(|| (bid + ask) as f64 / 200.0)
    }

    pub(crate) fn is_ready(&self) -> bool {
        self.last.is_some()
    }

    pub(crate) fn bids(&self) -> &Side {
        &self.bids
    }

    pub(crate) fn asks(&self) -> &Side {
        &self.asks
    }

    pub(crate) fn trim_far(&mut self, mid: f64, reach: f64) {
        let (lo, hi) = (((mid * (1.0 - reach)) * 100.0) as i64, ((mid * (1.0 + reach)) * 100.0) as i64);
        self.bids.retain(|p, _| *p >= lo);
        self.asks.retain(|p, _| *p <= hi);
    }

    /// The book summed into rows of `step` around the price: a column, or none while it is not whole.
    fn column(&mut self, k: i64, step: f64) -> Option<Column> {
        self.last?;
        let mid = self.mid()?;
        let base = (mid / step).floor() as i64 - (ROWS / 2) as i64;
        let mut sizes = [0f64; ROWS];
        for (price, size) in self.bids.iter().chain(self.asks.iter()) {
            let r = (*price as f64 / 100.0 / step).floor() as i64 - base;
            if (0..ROWS as i64).contains(&r) {
                sizes[r as usize] += size;
            }
        }
        // The row the price is in holds the best bid and the best ask: how much of it is bids.
        let bid: f64 = self.bids.iter().filter(|(p, _)| (**p as f64 / 100.0 / step).floor() as i64 - base == MID as i64).map(|(_, s)| s).sum();
        // Far levels are let go: Binance changes them now and then, and nothing reads them.
        let (lo, hi) = (((mid * (1.0 - REACH)) * 100.0) as i64, ((mid * (1.0 + REACH)) * 100.0) as i64);
        self.bids.retain(|p, _| *p >= lo);
        self.asks.retain(|p, _| *p <= hi);
        Some(Column { k, base, q: sizes.iter().map(|s| heat::quantize(*s)).collect(), bid: heat::quantize(bid) })
    }
}

pub(crate) fn pack(columns: &[Column]) -> Vec<u8> {
    let mut z = DeflateEncoder::new(Vec::new(), Compression::best());
    let _ = z.write_all(&heat::encode(columns));
    z.finish().unwrap_or_default()
}

pub(crate) fn unpack(bytes: &[u8]) -> Option<Vec<Column>> {
    let mut raw = Vec::new();
    DeflateDecoder::new(bytes).read_to_end(&mut raw).ok()?;
    heat::decode(&raw)
}

/// The blocks being filled, a resolution each.
#[derive(Default)]
struct Open {
    fine: Vec<Column>,
    minute: Vec<Column>,
}

pub struct Heatmap {
    pool: deadpool_postgres::Pool,
    /// Each market's blocks being filled.
    open: Mutex<HashMap<&'static str, Open>>,
}

impl Heatmap {
    pub fn start(pool: deadpool_postgres::Pool, doh: Arc<Doh>) -> Arc<Self> {
        let it = Arc::new(Self { pool, open: Mutex::new(HashMap::new()) });
        let run = it.clone();
        tokio::spawn(async move {
            // The blocks a restart broke into, read back once: every write after is the whole block.
            for m in MARKETS {
                if let Err(e) = run.restore(m).await {
                    tracing::warn!(market = m.market, error = %e, "reading back the heatmap blocks being filled");
                }
            }
            tokio::spawn(keep(run.clone()));
            // A socket a market, each started a few seconds after the one before, its snapshot asked for once.
            for m in MARKETS {
                tokio::spawn(follow(run.clone(), doh.clone(), m));
                sleep(Duration::from_secs(5)).await;
            }
        });
        tracing::info!(markets = ?MARKETS.iter().map(|m| m.market).collect::<Vec<_>>(), "recording the order book heatmap");
        it
    }

    /// The blocks the time now falls in, as far as they were written before a restart.
    async fn restore(&self, m: Market) -> anyhow::Result<()> {
        let k = now_ms().div_euclid(SAMPLE_MS);
        let client = self.pool.get().await?;
        let mut held = Open::default();
        for (res, list, k) in [(FINE, &mut held.fine, k), (MINUTE, &mut held.minute, k * SAMPLE_MS / MINUTE.ms)] {
            let start = res.start(k);
            if let Some(row) = client.query_opt("SELECT data FROM heatmap_block WHERE market = $1 AND res = $2 AND start = $3", &[&m.market, &(res.ms as i32), &start]).await? {
                *list = unpack(row.get::<_, &[u8]>(0)).unwrap_or_default().into_iter().filter(|c| res.start(c.k) == start).collect();
            }
        }
        if let Ok(mut open) = self.open.lock() {
            open.insert(m.market, held);
        }
        Ok(())
    }

    /// A column into the blocks being filled; a block finished is handed back to be written.
    fn add(&self, m: Market, column: Column) -> Vec<(Res, Vec<Column>)> {
        let Ok(mut open) = self.open.lock() else { return Vec::new() };
        let Open { fine, minute } = open.entry(m.market).or_default();
        let mut done = Vec::new();
        let minute_k = column.k * SAMPLE_MS / MINUTE.ms;
        for (res, list, c) in [(FINE, fine, column.clone()), (MINUTE, minute, Column { k: minute_k, ..column })] {
            if list.first().is_some_and(|f| res.start(f.k) != res.start(c.k)) {
                done.push((res, std::mem::take(list)));
            }
            match list.last_mut() {
                // The same minute again: the book as it stands now.
                Some(last) if last.k == c.k => *last = c,
                _ => list.push(c),
            }
        }
        done
    }

    /// Flush open fine and minute heatmap blocks to Postgres on graceful shutdown.
    pub async fn flush(&self) {
        let open: Vec<(Market, Res, Vec<Column>)> = match self.open.lock() {
            Ok(o) => MARKETS
                .iter()
                .filter_map(|&m| o.get(m.market).map(|entry| [(m, FINE, entry.fine.clone()), (m, MINUTE, entry.minute.clone())]))
                .flatten()
                .collect(),
            Err(_) => return,
        };
        for (m, res, block) in open {
            if let Err(e) = write(&self.pool, m, res, &block).await {
                tracing::warn!(market = m.market, error = %e, "flushing heatmap columns on shutdown");
            }
        }
    }
}

async fn follow(it: Arc<Heatmap>, doh: Arc<Doh>, m: Market) {
    let http = reqwest::Client::builder().dns_resolver(doh.resolver()).timeout(Duration::from_secs(15)).build().unwrap_or_default();
    let (mut attempt, mut at) = (0usize, 0usize);
    loop {
        let url = STREAMS[at % STREAMS.len()];
        match session(&it, &doh, &http, url, m).await {
            Ok(()) => attempt = 0,
            Err(e) => {
                tracing::warn!(market = m.market, url, error = %e, "heatmap book lost");
                sleep(Duration::from_secs(RETRY_SECS[attempt.min(RETRY_SECS.len() - 1)])).await;
                (attempt, at) = (attempt + 1, at + 1);
            }
        }
    }
}

async fn session(it: &Arc<Heatmap>, doh: &Doh, http: &reqwest::Client, url: &str, m: Market) -> anyhow::Result<()> {
    let mut ws = tokio::time::timeout(Duration::from_secs(15), doh.connect_ws(url)).await.map_err(|_| anyhow::anyhow!("connecting timed out"))??;
    ws.send(Message::text(format!("{{\"method\":\"SUBSCRIBE\",\"params\":[\"{}@depth@500ms\"],\"id\":1}}", m.symbol.to_lowercase()))).await?;
    let mut book = Book::default();
    let mut buffered: Vec<Value> = Vec::new();
    // The snapshot is asked for a moment after the stream starts, so no change between the two is missed.
    let mut asking = Some(Box::pin(async {
        sleep(Duration::from_millis(1_500)).await;
        let body = http.get(format!("{SNAPSHOT}{}", m.symbol)).send().await?.error_for_status()?.bytes().await?;
        anyhow::Ok(serde_json::from_slice::<Value>(&body)?)
    }));
    let mut heard = Instant::now();
    let mut tick = tokio::time::interval(Duration::from_millis(SAMPLE_MS as u64));
    loop {
        tokio::select! {
            frame = ws.next() => {
                let Some(frame) = frame else { return Ok(()) };
                heard = Instant::now();
                let text = match frame? {
                    Message::Text(text) => text,
                    Message::Ping(p) => { ws.send(Message::Pong(p)).await?; continue }
                    Message::Close(_) => return Ok(()),
                    _ => continue,
                };
                let Ok(change) = serde_json::from_str::<Value>(&text) else { continue };
                if change.get("e").and_then(Value::as_str) != Some("depthUpdate") {
                    continue;
                }
                if book.last.is_some() {
                    if !book.change(&change) {
                        anyhow::bail!("a change was missed");
                    }
                } else {
                    buffered.push(change);
                }
            }
            got = async { asking.as_mut().unwrap().await }, if asking.is_some() => {
                asking = None;
                if !book.snapshot(&got?, &buffered) {
                    anyhow::bail!("the snapshot and the stream do not line up");
                }
                buffered.clear();
                tracing::info!(market = m.market, "heatmap book whole");
            }
            _ = tick.tick() => {
                let now = now_ms();
                if let Some(column) = book.column(now.div_euclid(SAMPLE_MS), m.step) {
                    for (res, block) in it.add(m, column) {
                        if let Err(e) = write(&it.pool, m, res, &block).await {
                            tracing::warn!(error = %e, "writing heatmap columns");
                        }
                    }
                }
            }
            () = sleep_until(heard + SILENCE) => anyhow::bail!("nothing heard for {} seconds", SILENCE.as_secs()),
        }
    }
}

/// A block written down whole: the recorder holds all of it (see `restore`).
async fn write(pool: &deadpool_postgres::Pool, m: Market, res: Res, columns: &[Column]) -> anyhow::Result<()> {
    let Some(first) = columns.first() else { return Ok(()) };
    let start = res.start(first.k);
    pool.get()
        .await?
        .execute(
            "INSERT INTO heatmap_block (market, res, start, step, data) VALUES ($1, $2, $3, $4, $5)
             ON CONFLICT (market, res, start) DO UPDATE SET step = EXCLUDED.step, data = EXCLUDED.data",
            &[&m.market, &(res.ms as i32), &start, &m.step, &pack(columns)],
        )
        .await?;
    Ok(())
}

/// The blocks being filled written down — the fine one every minute, the minute one every
/// ten — and what is past keeping trimmed every hour.
async fn keep(it: Arc<Heatmap>) {
    let mut trimmed = Instant::now();
    let mut flushes = 0u32;
    loop {
        sleep(FLUSH).await;
        flushes += 1;
        let minutes = flushes.is_multiple_of(MINUTE_FLUSHES);
        let open: Vec<(Market, Res, Vec<Column>)> = match it.open.lock() {
            Ok(o) => MARKETS
                .iter()
                .filter_map(|m| Some((*m, o.get(m.market)?)))
                .flat_map(|(m, o)| [Some((m, FINE, o.fine.clone())), minutes.then(|| (m, MINUTE, o.minute.clone()))].into_iter().flatten())
                .collect(),
            Err(_) => continue,
        };
        for (m, res, block) in open {
            if let Err(e) = write(&it.pool, m, res, &block).await {
                tracing::warn!(error = %e, "writing heatmap columns");
            }
        }
        if trimmed.elapsed() >= Duration::from_secs(3_600) {
            trimmed = Instant::now();
            for res in [FINE, MINUTE] {
                let before = now_ms() - res.kept_ms;
                let trim = async { it.pool.get().await?.execute("DELETE FROM heatmap_block WHERE res = $1 AND start < $2", &[&(res.ms as i32), &before]).await.map_err(anyhow::Error::from) };
                if let Err(e) = trim.await {
                    tracing::warn!(error = %e, "trimming heatmap columns");
                }
            }
        }
    }
}

/// `GET /api/heatmap/markets`: what this server records, at what row height, and for how long.
pub async fn recorded() -> Json<Value> {
    Json(json!({ "markets": MARKETS.iter().map(|m| json!({ "market": m.market, "step": m.step })).collect::<Vec<_>>(), "sampleMs": SAMPLE_MS, "keptDays": MINUTE.kept_ms / DAY }))
}

#[derive(Deserialize)]
pub struct Ask {
    market: String,
    from: i64,
    to: i64,
    /// A column's width in the reply, a whole number of three-second columns.
    every: i64,
}

/// `GET /api/heatmap?market=&from=&to=&every=`: the columns in that span, each
/// `every` wide, packed as `tradoor_codec::heat` writes them and deflated; the
/// rows' height in `x-heat-step`.
pub async fn columns(State(state): State<AppState>, Query(ask): Query<Ask>) -> ApiResult<Response> {
    let Some(m) = market_of(&ask.market) else {
        return Err(ApiError::bad_request("this server does not record that market's book"));
    };
    if ask.every < SAMPLE_MS || ask.every % SAMPLE_MS != 0 || ask.to < ask.from || (ask.to - ask.from) / ask.every > MAX_COLUMNS {
        return Err(ApiError::bad_request(format!("ask for at most {MAX_COLUMNS} columns, each a whole number of {SAMPLE_MS} ms")));
    }
    // Minutes where a reply's column is a minute or more; else every column.
    let res = if ask.every % MINUTE.ms == 0 { MINUTE } else { FINE };
    let span = res.block * res.ms;
    let client = state.pool.get().await?;
    let (k0, k1) = (ask.from.div_euclid(res.ms), ask.to.div_euclid(res.ms));
    // What was recorded, and at minutes the bands of Binance's archive behind it, where nothing was.
    let bands = crate::heatmap_history::bands(m.market);
    let markets: Vec<&str> = if res.ms == MINUTE.ms { vec![m.market, &bands] } else { vec![m.market] };
    let mut raw_blocks: Vec<Vec<u8>> = Vec::new();
    for market in &markets {
        let rows = client
            .query(
                "SELECT data FROM heatmap_block WHERE market = $1 AND res = $2 AND start > $3 AND start <= $4 ORDER BY start",
                &[market, &(res.ms as i32), &(ask.from - span), &ask.to],
            )
            .await?;
        for r in rows {
            raw_blocks.push(r.get::<_, Vec<u8>>(0));
        }
    }
    drop(client);
    let step_cols = ask.every / res.ms;
    let body = tokio::task::spawn_blocking(move || {
        let mut held: BTreeMap<i64, Column> = BTreeMap::new();
        for blob in &raw_blocks {
            if let Some(cols) = unpack(blob) {
                for c in cols.into_iter().filter(|c| (k0..=k1).contains(&c.k)) {
                    held.entry(c.k).or_insert(c);
                }
            }
        }
        let held: Vec<Column> = held.into_values().collect();
        pack(&heat::fold(&held, step_cols))
    })
    .await
    .map_err(|e| anyhow::anyhow!("heatmap fold join error: {e}"))?;
    Ok(([(header::CONTENT_TYPE, "application/octet-stream"), (header::HeaderName::from_static("x-heat-step"), m.step.to_string().as_str()), (header::CACHE_CONTROL, "no-store")], body).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn levels(rows: &[(&str, &str)]) -> Value {
        Value::Array(rows.iter().map(|(p, q)| json!([p, q])).collect())
    }

    #[test]
    fn a_book_lines_up_its_snapshot_and_changes_and_samples_into_rows() {
        let mut book = Book::default();
        let snapshot = json!({ "lastUpdateId": 100, "bids": levels(&[("60000.0", "2"), ("59990.5", "1")]), "asks": levels(&[("60010.0", "3")]) });
        // Heard while the snapshot was asked for: one it holds, one spanning it, one after.
        let buffered = vec![
            json!({ "e": "depthUpdate", "U": 90, "u": 95, "pu": 89, "b": [], "a": [] }),
            json!({ "e": "depthUpdate", "U": 96, "u": 104, "pu": 95, "b": levels(&[("59990.5", "0")]), "a": [] }),
            json!({ "e": "depthUpdate", "U": 105, "u": 110, "pu": 104, "b": [], "a": levels(&[("60030.0", "40")]) }),
        ];
        assert!(book.snapshot(&snapshot, &buffered));
        assert_eq!(book.last, Some(110));
        assert!(!book.bids.contains_key(&5_999_050), "a level emptied by a change is gone");
        // On the stream: one following on, then one after a gap.
        assert!(book.change(&json!({ "e": "depthUpdate", "U": 111, "u": 112, "pu": 110, "b": levels(&[("60000.0", "5")]), "a": [] })));
        assert!(!book.change(&json!({ "e": "depthUpdate", "U": 120, "u": 121, "pu": 118, "b": [], "a": [] })));
        assert_eq!(book.column(1, 25.0), None, "a book with a change missed is not sampled");

        assert!(book.snapshot(&json!({ "lastUpdateId": 200, "bids": levels(&[("60000.0", "5")]), "asks": levels(&[("60010.0", "3"), ("60030.0", "40")]) }), &[]));
        let c = book.column(7, 25.0).unwrap();
        assert_eq!((c.k, c.base), (7, 2_400 - 128));
        assert!((heat::size_of(c.q[128]) - 8.0).abs() < 0.2, "$60,000 to $60,025: five bid and three ask");
        assert!((c.sides(128).0 - 5.0).abs() < 0.15, "five of them bids");
        assert!((heat::size_of(c.q[129]) - 40.0).abs() < 1.0);
        // A snapshot newer than every change heard: the next one spans it.
        let mut newer = Book::default();
        assert!(newer.snapshot(&json!({ "lastUpdateId": 300, "bids": levels(&[("60000.0", "1")]), "asks": levels(&[("60010.0", "1")]) }), &[json!({ "e": "depthUpdate", "U": 280, "u": 290, "pu": 279, "b": [], "a": [] })]));
        assert!(newer.change(&json!({ "e": "depthUpdate", "U": 295, "u": 305, "pu": 290, "b": [], "a": [] })));
        assert!(newer.change(&json!({ "e": "depthUpdate", "U": 306, "u": 310, "pu": 305, "b": [], "a": [] })));
        assert!(!Book { last: Some(300), at_snapshot: true, ..Book::default() }.change(&json!({ "e": "depthUpdate", "U": 302, "u": 305, "pu": 301, "b": [], "a": [] })));
        // A snapshot the changes skip past does not line up.
        let mut other = Book::default();
        assert!(!other.snapshot(&snapshot, &[json!({ "e": "depthUpdate", "U": 103, "u": 104, "pu": 102, "b": [], "a": [] })]));
    }

    #[test]
    fn columns_fill_blocks_at_both_resolutions() {
        let it = Heatmap {
            pool: deadpool_postgres::Config { url: Some("postgres://nobody@127.0.0.1:1/none".into()), ..Default::default() }.create_pool(Some(deadpool_postgres::Runtime::Tokio1), tokio_postgres::NoTls).unwrap(),
            open: Mutex::new(HashMap::new()),
        };
        let column = |k: i64, size: f64| Column { k, base: 2_272, q: vec![heat::quantize(size); ROWS], bid: 0 };
        // A block of the fine columns is 200 of them; the next one starts another.
        let first = FINE.block * 1_000;
        for k in first..first + FINE.block {
            assert!(it.add(MARKETS[0], column(k, 1.0)).is_empty());
        }
        let done = it.add(MARKETS[0], column(first + FINE.block, 1.0));
        assert_eq!(done.len(), 1);
        assert_eq!(done[0].1.len(), FINE.block as usize);
        let open = it.open.lock().unwrap();
        // Twenty three-second columns a minute, folded: ten minutes and the start of the next.
        assert_eq!(open[MARKETS[0].market].minute.len(), 11);
        let packed = pack(&done[0].1);
        assert_eq!(unpack(&packed).unwrap(), done[0].1);
        assert!(packed.len() < 600, "two hundred columns that never change pack small: {}", packed.len());
    }
}
