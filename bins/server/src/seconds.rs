//! One-second bars of the markets the footprint recorder follows (BTC and ETH),
//! built from the same prints: no exchange keeps seconds for long, and a chart
//! of them in the browser otherwise starts empty at every load.
//!
//! A minute of them is one row: per second that traded, its offset in the
//! minute, then open, high, low and close as ten-thousandths of the price, and
//! the coins traded and bought, as varints. The minute still filling is written
//! again at each flush, so the newest seconds are at most a flush behind. A
//! month is kept.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Mutex;

use axum::extract::{Query, State};
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};
use tradoor_codec::varint;
use tradoor_store::now_ms;

use crate::api::{ApiError, ApiResult, AppState};

/// Prices as ten-thousandths: the finest tick of any market recorded.
const PRICE: f64 = 10_000.0;
/// Volumes as thousandths of a coin, as the footprint keeps them.
const SCALE: f64 = 1_000.0;
/// A month, as the footprint minutes are kept: some ten MB a day across the ten markets on a quiet one.
pub const KEPT_MS: i64 = 30 * 24 * 3_600_000;
/// Seconds one request may ask for: an hour.
const MAX_MS: i64 = 3_600_000;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Second {
    pub open: f64,
    pub high: f64,
    pub low: f64,
    pub close: f64,
    pub volume: f64,
    pub buy: f64,
}

/// Per market, the seconds of the minutes not yet written down for good.
#[derive(Default)]
pub struct Seconds {
    open: Mutex<HashMap<String, BTreeMap<i64, Second>>>,
    /// The minute still filling at the last write: a trade older than it is
    /// late for a minute written for good, and would overwrite it alone.
    floor: AtomicI64,
}

impl Seconds {
    /// One trade, at the exchange's time.
    pub fn add(&self, market: &str, at: i64, price: f64, qty: f64, buy: bool) {
        if !(price.is_finite() && price > 0.0 && qty.is_finite() && qty > 0.0) || at < self.floor.load(Ordering::Relaxed) {
            return;
        }
        let Ok(mut open) = self.open.lock() else { return };
        let second = at - at.rem_euclid(1_000);
        let bars = open.entry(market.to_string()).or_default();
        bars.entry(second)
            .and_modify(|s| {
                s.high = s.high.max(price);
                s.low = s.low.min(price);
                s.close = price;
                s.volume += qty;
                if buy {
                    s.buy += qty;
                }
            })
            .or_insert(Second { open: price, high: price, low: price, close: price, volume: qty, buy: if buy { qty } else { 0.0 } });
    }

    /// Every minute with seconds in it, packed: the finished ones let go of,
    /// the one still filling kept to be written again.
    pub fn take(&self, now: i64) -> Vec<(String, i64, Vec<u8>)> {
        let filling = now - now.rem_euclid(60_000);
        let Ok(mut open) = self.open.lock() else { return Vec::new() };
        self.floor.fetch_max(filling, Ordering::Relaxed);
        let mut out = Vec::new();
        for (market, bars) in open.iter_mut() {
            let mut minutes: BTreeMap<i64, Vec<(i64, Second)>> = BTreeMap::new();
            for (t, s) in bars.iter() {
                minutes.entry(t - t.rem_euclid(60_000)).or_default().push((*t, *s));
            }
            for (minute, seconds) in minutes {
                out.push((market.clone(), minute, pack(minute, &seconds)));
            }
            bars.retain(|t, _| *t >= filling);
        }
        out
    }
}

fn ticks(price: f64) -> i64 {
    (price * PRICE).round() as i64
}

pub fn pack(minute: i64, seconds: &[(i64, Second)]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(seconds.len() * 12);
    let mut last = 0;
    for (t, s) in seconds {
        let (o, h, l, c) = (ticks(s.open), ticks(s.high), ticks(s.low), ticks(s.close));
        varint::put_u(&mut bytes, ((t - minute) / 1_000) as u64);
        varint::put_i(&mut bytes, o - last);
        varint::put_u(&mut bytes, (h - o).max(0) as u64);
        varint::put_u(&mut bytes, (o - l).max(0) as u64);
        varint::put_i(&mut bytes, c - l);
        varint::put_u(&mut bytes, (s.volume * SCALE).round().max(0.0) as u64);
        varint::put_u(&mut bytes, (s.buy * SCALE).round().max(0.0) as u64);
        last = c;
    }
    bytes
}

pub fn unpack(minute: i64, bytes: &[u8]) -> Vec<(i64, Second)> {
    let mut out = Vec::new();
    let mut r = varint::Reader::new(bytes);
    let mut last = 0;
    while !r.is_empty() {
        let (Some(at), Some(o), Some(h), Some(l), Some(c), Some(v), Some(b)) = (r.u(), r.i(), r.u(), r.u(), r.i(), r.u(), r.u()) else { break };
        let open = last + o;
        let low = open - l as i64;
        let close = low + c;
        last = close;
        let p = |x: i64| x as f64 / PRICE;
        out.push((minute + at as i64 * 1_000, Second { open: p(open), high: p(open + h as i64), low: p(low), close: p(close), volume: v as f64 / SCALE, buy: b as f64 / SCALE }));
    }
    out
}

/// Written down; what is older than a month is trimmed now and then (footprint::keep).
pub async fn flush(client: &deadpool_postgres::Object, rows: &[(String, i64, Vec<u8>)]) -> anyhow::Result<()> {
    for (market, minute, bytes) in rows {
        client
            .execute(
                "INSERT INTO second_bars (market, minute, bars) VALUES ($1, $2, $3) ON CONFLICT (market, minute) DO UPDATE SET bars = EXCLUDED.bars",
                &[market, minute, bytes],
            )
            .await?;
    }
    Ok(())
}

#[derive(Deserialize)]
pub struct Ask {
    market: String,
    from: i64,
    to: i64,
}

/// `GET /api/seconds?market=&from=&to=`: the seconds in that span, an hour at
/// most, as `[time, open, high, low, close, volume, bought]`, oldest first.
pub async fn bars(State(state): State<AppState>, Query(ask): Query<Ask>) -> ApiResult<Json<Value>> {
    if crate::footprint::tick_of(&ask.market).is_none() {
        return Err(ApiError::bad_request("this server does not record that market's seconds"));
    }
    if ask.to < ask.from || ask.to - ask.from > MAX_MS {
        return Err(ApiError::bad_request("ask for at most an hour of seconds at a time"));
    }
    let client = state.pool.get().await?;
    let rows = client
        .query(
            "SELECT minute, bars FROM second_bars WHERE market = $1 AND minute >= $2 AND minute <= $3 ORDER BY minute",
            &[&ask.market, &(ask.from - ask.from.rem_euclid(60_000)), &ask.to],
        )
        .await?;
    let bars: Vec<Value> = rows
        .iter()
        .flat_map(|r| unpack(r.get(0), r.get(1)))
        .filter(|(t, _)| (ask.from..=ask.to).contains(t))
        .map(|(t, s)| json!([t, s.open, s.high, s.low, s.close, s.volume, s.buy]))
        .collect();
    // The oldest second kept, so a chart knows when paging back is done.
    Ok(Json(json!({ "market": ask.market, "kept": now_ms() - KEPT_MS, "bars": bars })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_minute_of_seconds_packs_small_and_reads_back() {
        let it = Seconds::default();
        let m = 1_800_000_000_000 - 1_800_000_000_000 % 60_000;
        it.add("binance-perp:BTCUSDT", m + 200, 84_000.1, 0.5, true);
        it.add("binance-perp:BTCUSDT", m + 900, 83_999.7, 0.25, false);
        it.add("binance-perp:BTCUSDT", m + 1_100, 84_003.0, 1.5, true);
        it.add("binance-perp:BTCUSDT", m + 59_999, 84_001.25, 2.0, false);
        // The next minute, still filling: written, and kept.
        it.add("binance-perp:BTCUSDT", m + 61_000, 84_010.0, 1.0, true);

        let rows = it.take(m + 61_500);
        assert_eq!(rows.len(), 2);
        let (_, minute, bytes) = &rows[0];
        assert!(bytes.len() < 48, "three seconds in a few bytes each: {}", bytes.len());
        let read = unpack(*minute, bytes);
        assert_eq!(read.len(), 3);
        assert_eq!(read[0], (m, Second { open: 84_000.1, high: 84_000.1, low: 83_999.7, close: 83_999.7, volume: 0.75, buy: 0.5 }));
        assert_eq!(read[1].0, m + 1_000);
        assert_eq!(read[2], (m + 59_000, Second { open: 84_001.25, high: 84_001.25, low: 84_001.25, close: 84_001.25, volume: 2.0, buy: 0.0 }));

        let again = it.take(m + 61_800);
        assert_eq!(again.len(), 1, "only the minute still filling is left");
        assert_eq!(again[0].1, m + 60_000);
        assert!(it.take(m + 125_000).iter().all(|r| r.1 == m + 60_000) && it.take(m + 126_000).is_empty());
        it.add("binance-perp:BTCUSDT", m + 62_000, 1.0, 1.0, true);
        assert!(it.take(m + 127_000).is_empty(), "a late trade cannot overwrite a minute written for good");
    }
}
