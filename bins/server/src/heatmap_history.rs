//! The order book heatmap before tradoor recorded it: Binance's own daily
//! archive of its BTC, ETH and SOL perpetuals' depth (data.binance.vision, `bookDepth`),
//! drawn as bands behind the recorded columns (bins/server/src/heatmap.rs).
//!
//! The archive is coarse. About once a minute it gives the depth summed out
//! from the price to 0.2%, 1%, 2%, 3%, 4% and 5% each way, nothing finer. A
//! band's depth is the difference of two sums, spread evenly over its rows:
//! a column a minute that shows where the book was thick and where thin,
//! though not a wall at one price. The price is not given; the notional over
//! the depth within 0.2% of it is near enough, or within 1% in the files from
//! before Binance added the 0.2% band (January 2026's first weeks).
//!
//! Stored as columns a minute under a market of their own, so the recorded
//! columns are never written over, and sent only where none were recorded.
//! Newest first, from yesterday back to the first of January 2026 — the weeks
//! a reader looks at soonest come in soonest — a file at a time, five seconds
//! between, every market's day the archive has and this server has not yet read.

use std::collections::BTreeMap;
use std::io::Read;
use std::sync::Arc;
use std::time::Duration;

use sha2::{Digest, Sha256};
use tokio::time::sleep;
use tradoor_codec::heat::{self, Column, MID, ROWS};
use tradoor_core::time::{days_from_civil, iso_date, DAY};
use tradoor_store::now_ms;

use crate::dns::Doh;
use crate::heatmap::{pack, Market, MARKETS, MINUTE};

/// A market's bands, stored as the recorded market's name marked apart.
pub(crate) fn bands(market: &str) -> String {
    format!("{market}~bands")
}

const ARCHIVE: &str = "https://data.binance.vision/data/futures/um/daily/bookDepth/";
/// The pause between two of the archive's files: slow, so Binance never sees more than a reader's pace.
const PAUSE: Duration = Duration::from_secs(5);
/// The first day read.
const FROM: (i64, u32, u32) = (2026, 1, 1);
/// The archive's band edges, in percent from the price.
const EDGES: [f64; 6] = [0.2, 1.0, 2.0, 3.0, 4.0, 5.0];

pub fn start(pool: deadpool_postgres::Pool, doh: Arc<Doh>) {
    tokio::spawn(async move {
        let http = reqwest::Client::builder().dns_resolver(doh.resolver()).timeout(Duration::from_secs(60)).build().unwrap_or_default();
        // Clear of the server's own start, then a round every six hours; every hour while
        // yesterday is not in yet, as the archive puts each day up some hours after it ends.
        sleep(Duration::from_secs(90)).await;
        loop {
            if let Err(e) = round(&pool, &http).await {
                tracing::warn!(error = %e, "reading Binance's depth archive for the heatmap");
            }
            let yesterday = days_back(now_ms(), 0).next().unwrap_or(0);
            let mut held = true;
            for m in MARKETS {
                held &= have(&pool, m, yesterday).await.unwrap_or(false);
            }
            sleep(Duration::from_secs(if held { 6 * 3_600 } else { 3_600 })).await;
        }
    });
}

/// Every day from yesterday back to FROM not yet read, one file at a time: each
/// day every market's, so all of them come back towards January together.
async fn round(pool: &deadpool_postgres::Pool, http: &reqwest::Client) -> anyhow::Result<()> {
    let (y, mo, d) = FROM;
    let first = days_from_civil(y, mo, d) * DAY;
    let mut read = 0;
    for day in days_back(now_ms(), first) {
        for m in MARKETS {
            if have(pool, m, day).await? {
                continue;
            }
            match fetch(http, m, day).await {
                Ok(Some(columns)) => {
                    write(pool, m, &columns).await?;
                    read += 1;
                }
                // Not up yet, or never put up: tried again next round.
                Ok(None) => {}
                Err(e) => tracing::warn!(market = m.market, day = %iso_date(day), error = %e, "a day of Binance's depth archive"),
            }
            sleep(PAUSE).await;
        }
    }
    if read > 0 {
        tracing::info!(days = read, "heatmap bands read from Binance's depth archive");
    }
    Ok(())
}

/// The days to read, newest first: yesterday back to `first`, today being still under way.
fn days_back(now: i64, first: i64) -> impl Iterator<Item = i64> {
    let today = now.div_euclid(DAY) * DAY;
    (1..).map(move |n| today - n * DAY).take_while(move |&day| day >= first)
}

async fn have(pool: &deadpool_postgres::Pool, m: Market, day: i64) -> anyhow::Result<bool> {
    let row = pool
        .get()
        .await?
        .query_one("SELECT EXISTS (SELECT 1 FROM heatmap_block WHERE market = $1 AND res = $2 AND start >= $3 AND start < $4)", &[&bands(m.market), &(MINUTE.ms as i32), &day, &(day + DAY)])
        .await?;
    Ok(row.get(0))
}

/// A day's file, checked against the checksum the archive publishes, as columns a minute; none where it is not up.
async fn fetch(http: &reqwest::Client, m: Market, day: i64) -> anyhow::Result<Option<Vec<Column>>> {
    let url = format!("{ARCHIVE}{0}/{0}-bookDepth-{1}.zip", m.symbol, iso_date(day));
    let res = http.get(&url).send().await?;
    if res.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    let zip = res.error_for_status()?.bytes().await?;
    let expected = http.get(format!("{url}.CHECKSUM")).send().await?.error_for_status()?.text().await?;
    let expected = expected.split_whitespace().next().unwrap_or_default().to_ascii_lowercase();
    let got: String = Sha256::digest(&zip).iter().map(|b| format!("{b:02x}")).collect();
    anyhow::ensure!(got == expected, "{url}: checksum {got} is not the {expected} published");
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(zip))?;
    let mut csv = String::new();
    archive.by_index(0)?.read_to_string(&mut csv)?;
    Ok(Some(columns(&csv, day, m.step)))
}

/// `HH:MM:SS` into ms past midnight.
fn clock(t: &str) -> Option<i64> {
    let mut parts = t.split(':').map(|p| p.parse::<i64>().ok());
    let (h, m, s) = (parts.next()??, parts.next()??, parts.next()??);
    Some(((h * 60 + m) * 60 + s) * 1_000)
}

/// The archive's rows, `2026-01-15 00:00:09,-5.00,4761.1,452485429.9`, as a column a
/// minute: the last snapshot in each, its bands spread over rows of STEP.
pub(crate) fn columns(csv: &str, day: i64, step: f64) -> Vec<Column> {
    // Snapshot time to percent (as hundredths) to depth and notional.
    let mut snaps: BTreeMap<i64, BTreeMap<i32, (f64, f64)>> = BTreeMap::new();
    for line in csv.lines() {
        let mut f = line.split(',');
        let (Some(stamp), Some(pct), Some(depth), Some(notional)) = (f.next(), f.next(), f.next(), f.next()) else { continue };
        let (Some(at), Ok(pct), Ok(depth), Ok(notional)) = (stamp.split(' ').nth(1).and_then(clock), pct.parse::<f64>(), depth.parse::<f64>(), notional.parse::<f64>()) else { continue };
        snaps.entry(day + at).or_default().insert((pct * 100.0).round() as i32, (depth, notional));
    }
    let mut out: BTreeMap<i64, Column> = BTreeMap::new();
    for (at, snap) in snaps {
        if let Some(c) = column(at.div_euclid(MINUTE.ms), &snap, step) {
            out.insert(c.k, c);
        }
    }
    out.into_values().collect()
}

/// One snapshot as a column: each band's depth spread evenly over the rows it spans.
fn column(k: i64, snap: &BTreeMap<i32, (f64, f64)>, step: f64) -> Option<Column> {
    let at = |pct: f64| snap.get(&((pct * 100.0).round() as i32)).copied();
    let inner = EDGES.iter().find_map(|&e| Some((at(-e)?, at(e)?)));
    let (inner_bid, inner_ask) = inner?;
    let mid = (inner_bid.1 + inner_ask.1) / (inner_bid.0 + inner_ask.0);
    if !(mid.is_finite() && mid > 0.0) {
        return None;
    }
    let base = (mid / step).floor() as i64 - (ROWS / 2) as i64;
    let mut sizes = [0f64; ROWS];
    // The row the price is in: how much of it the bid bands put there.
    let mut bid = 0.0;
    for side in [1.0, -1.0] {
        let mut inner = (0.0, 0.0);
        for edge in EDGES {
            // An edge the file does not give: the band runs on to the next one it does.
            let Some((depth, _)) = at(side * edge) else { continue };
            // The depth summed out to this edge, less to the edge before: what rests between them.
            let band = (depth - inner.1).max(0.0);
            let (near, far) = (mid * (1.0 + side * inner.0 / 100.0), mid * (1.0 + side * edge / 100.0));
            let (lo, hi) = (near.min(far), near.max(far));
            let per_dollar = band / (hi - lo);
            for (r, size) in sizes.iter_mut().enumerate() {
                let (row_lo, row_hi) = ((base + r as i64) as f64 * step, (base + r as i64 + 1) as f64 * step);
                let overlap = row_hi.min(hi) - row_lo.max(lo);
                if overlap > 0.0 {
                    *size += per_dollar * overlap;
                    if side < 0.0 && r == MID {
                        bid += per_dollar * overlap;
                    }
                }
            }
            inner = (edge, depth);
        }
    }
    Some(Column { k, base, q: sizes.iter().map(|s| heat::quantize(*s)).collect(), bid: heat::quantize(bid) })
}

/// A day's columns into the minute blocks they fall in.
async fn write(pool: &deadpool_postgres::Pool, m: Market, columns: &[Column]) -> anyhow::Result<()> {
    let mut blocks: BTreeMap<i64, Vec<Column>> = BTreeMap::new();
    for c in columns {
        blocks.entry(MINUTE.start(c.k)).or_default().push(c.clone());
    }
    let client = pool.get().await?;
    for (start, block) in blocks {
        client
            .execute(
                "INSERT INTO heatmap_block (market, res, start, step, data) VALUES ($1, $2, $3, $4, $5)
                 ON CONFLICT (market, res, start) DO UPDATE SET step = EXCLUDED.step, data = EXCLUDED.data",
                &[&bands(m.market), &(MINUTE.ms as i32), &start, &m.step, &pack(&block)],
            )
            .await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const STEP: f64 = 25.0;

    #[test]
    fn a_snapshot_becomes_bands_of_rows() {
        let day = days_from_civil(2026, 1, 15) * DAY;
        // Price 60,000: 10 coins within 0.2% each way, 50 more out to 1% on the bids, 30 on the asks.
        let mut csv = String::from("timestamp,percentage,depth,notional\n");
        for (pct, depth) in [(-5.0f64, 400.0f64), (-4.0, 300.0), (-3.0, 200.0), (-2.0, 100.0), (-1.0, 60.0), (-0.2, 10.0), (0.2, 10.0), (1.0, 40.0), (2.0, 90.0), (3.0, 150.0), (4.0, 250.0), (5.0, 300.0)] {
            let notional = depth * 60_000.0 * (1.0 + pct / 200.0) * if pct.abs() < 0.5 { 1.0 / (1.0 + pct / 200.0) } else { 1.0 };
            csv.push_str(&format!("2026-01-15 00:00:09,{pct:.2},{depth},{notional}\n"));
        }
        // A later snapshot in the same minute stands for it.
        let cols = columns(&csv, day, STEP);
        assert_eq!(cols.len(), 1);
        let c = &cols[0];
        assert_eq!(c.k, day / 60_000);
        assert_eq!(c.base, 2_400 - 128);
        let size = |price: f64| heat::size_of(c.q[((price / STEP).floor() as i64 - c.base) as usize]);
        // Within 0.2% ($120) ten coins over $120: about two a $25 row.
        assert!((size(60_050.0) - 10.0 / 120.0 * 25.0).abs() < 0.1, "{}", size(60_050.0));
        // From 0.2% to 1% on the bids, fifty coins over $480.
        assert!((size(59_600.0) - 50.0 / 480.0 * 25.0).abs() < 0.1, "{}", size(59_600.0));
        // Every coin within the rows is there, give or take the log scale's rounding.
        let total: f64 = c.q.iter().map(|q| heat::size_of(*q)).sum();
        assert!(total > 600.0 && total < 760.0, "{total}");
    }

    #[test]
    fn a_file_without_the_fifth_of_a_percent_band_reads_from_one_percent() {
        let mut csv = String::new();
        for (pct, depth) in [(-5, 400.0), (-4, 300.0), (-3, 200.0), (-2, 100.0), (-1, 60.0), (1, 40.0), (2, 90.0), (3, 150.0), (4, 250.0), (5, 300.0)] {
            csv.push_str(&format!("2026-01-01 00:00:09,{pct},{depth},{}\n", depth * 60_000.0));
        }
        let cols = columns(&csv, 0, STEP);
        assert_eq!(cols.len(), 1);
        // Within 1% on the bids, sixty coins over $600.
        let c = &cols[0];
        let size = heat::size_of(c.q[((59_800.0 / STEP).floor() as i64 - c.base) as usize]);
        assert!((size - 60.0 / 600.0 * 25.0).abs() < 0.1, "{size}");
    }

    #[test]
    fn the_days_are_read_newest_first() {
        let first = days_from_civil(2026, 1, 1) * DAY;
        let now = days_from_civil(2026, 1, 4) * DAY + 3_600_000;
        let days: Vec<String> = days_back(now, first).map(iso_date).collect();
        assert_eq!(days, ["2026-01-03", "2026-01-02", "2026-01-01"]);
        assert_eq!(days_back(first, first).count(), 0, "nothing before the first day");
    }

    #[test]
    fn a_snapshot_without_the_inner_bands_is_passed_over() {
        assert!(columns("2026-01-15 00:00:09,1.00,40,2400000\n", 0, STEP).is_empty());
        assert_eq!(clock("12:34:56"), Some(45_296_000));
        assert_eq!(clock("12:34"), None);
    }
}
