//! Chart timeframes, exchange intervals, and folding one into the other.
//!
//! Boundaries must match TradingView exactly: all arithmetic is UTC, weeks start
//! on MONDAY, months on the 1st. Every chart timeframe maps to an exchange kline
//! interval, folded `group` bars at a time where the exchange has no native one.
//! Binance's native `3d` is deliberately NOT used: its buckets are anchored to the
//! epoch, so a 3-day bar would start on a different weekday from the 2-day bars
//! beside it. Folding every day multiple from `1d` with one anchoring rule is the
//! only way they agree with each other.

use crate::candle::Candle;
use crate::time::{civil, utc, DAY, FIRST_MONDAY_OFFSET, HOUR, MINUTE, SECOND, WEEK};

/// An interval an exchange publishes klines at.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Interval {
    /// No exchange keeps these for long: a chart's seconds are built from its
    /// trades as they stream (Binance spot alone serves them back).
    S1,
    M1,
    M5,
    M15,
    M30,
    H1,
    H2,
    H4,
    H6,
    H12,
    D1,
    W1,
    Mo1,
}

impl Interval {
    /// A stored partition names its interval by its place here: new ones go last.
    pub const ALL: [Interval; 13] = [
        Self::M1, Self::M5, Self::M15, Self::M30, Self::H1, Self::H2,
        Self::H4, Self::H6, Self::H12, Self::D1, Self::W1, Self::Mo1,
        Self::S1,
    ];

    /// Binance's spelling, which is also ours.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::S1 => "1s",
            Self::M1 => "1m",
            Self::M5 => "5m",
            Self::M15 => "15m",
            Self::M30 => "30m",
            Self::H1 => "1h",
            Self::H2 => "2h",
            Self::H4 => "4h",
            Self::H6 => "6h",
            Self::H12 => "12h",
            Self::D1 => "1d",
            Self::W1 => "1w",
            Self::Mo1 => "1M",
        }
    }

    /// Case-sensitive on purpose: `1m` and `1M` differ only in case, and one is
    /// 43,200 times the other.
    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|i| i.as_str() == s)
    }

    /// Bybit takes minutes as a number and the rest as a letter.
    pub fn bybit(self) -> &'static str {
        match self {
            Self::S1 => "1s",
            Self::M1 => "1",
            Self::M5 => "5",
            Self::M15 => "15",
            Self::M30 => "30",
            Self::H1 => "60",
            Self::H2 => "120",
            Self::H4 => "240",
            Self::H6 => "360",
            Self::H12 => "720",
            Self::D1 => "D",
            Self::W1 => "W",
            Self::Mo1 => "M",
        }
    }

    /// Length in milliseconds, or `None` for the month, which has no fixed one.
    pub fn ms(self) -> Option<i64> {
        Some(match self {
            Self::S1 => SECOND,
            Self::M1 => MINUTE,
            Self::M5 => 5 * MINUTE,
            Self::M15 => 15 * MINUTE,
            Self::M30 => 30 * MINUTE,
            Self::H1 => HOUR,
            Self::H2 => 2 * HOUR,
            Self::H4 => 4 * HOUR,
            Self::H6 => 6 * HOUR,
            Self::H12 => 12 * HOUR,
            Self::D1 => DAY,
            Self::W1 => WEEK,
            Self::Mo1 => return None,
        })
    }

    /// The start of the period `ts` belongs to.
    pub fn align(self, ts: i64) -> i64 {
        match self {
            Self::Mo1 => {
                let c = civil(ts);
                utc(c.year, i64::from(c.month0), 1)
            }
            Self::W1 => (ts - FIRST_MONDAY_OFFSET).div_euclid(WEEK) * WEEK + FIRST_MONDAY_OFFSET,
            fixed => {
                let ms = fixed.ms().expect("fixed interval");
                ts.div_euclid(ms) * ms
            }
        }
    }

    /// The instant the period that opened at `open_time` stops accepting trades.
    pub fn end(self, open_time: i64) -> i64 {
        match self {
            Self::Mo1 => {
                let c = civil(open_time);
                utc(c.year, i64::from(c.month0) + 1, 1)
            }
            fixed => open_time + fixed.ms().expect("fixed interval"),
        }
    }
}

/// A timeframe the chart can be read at: an exchange interval, `group` of its
/// bars at a time. The built-in ones are the constants; a reader's own (7m, 3h,
/// 5D…) is parsed from the same spelling, and only from lengths the stored
/// history can fold into (see `parse`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ChartTimeframe {
    interval: Interval,
    group: u32,
}

/// Where a chart timeframe's candles come from: an exchange interval, and how
/// many of those bars make one of ours.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Source {
    pub interval: Interval,
    pub group: u32,
}

const fn tf(interval: Interval, group: u32) -> ChartTimeframe {
    ChartTimeframe { interval, group }
}

// `Mo1`: `M1` is the minute, and the names stayed when this was an enum.
#[allow(non_upper_case_globals)]
impl ChartTimeframe {
    pub const S1: Self = tf(Interval::S1, 1);
    pub const S5: Self = tf(Interval::S1, 5);
    pub const S15: Self = tf(Interval::S1, 15);
    pub const S30: Self = tf(Interval::S1, 30);
    pub const M1: Self = tf(Interval::M1, 1);
    pub const M5: Self = tf(Interval::M5, 1);
    pub const M15: Self = tf(Interval::M15, 1);
    pub const M30: Self = tf(Interval::M30, 1);
    pub const H1: Self = tf(Interval::H1, 1);
    pub const H2: Self = tf(Interval::H2, 1);
    pub const H4: Self = tf(Interval::H4, 1);
    pub const H6: Self = tf(Interval::H6, 1);
    pub const H12: Self = tf(Interval::H12, 1);
    pub const D1: Self = tf(Interval::D1, 1);
    pub const D2: Self = tf(Interval::D1, 2);
    pub const D3: Self = tf(Interval::D1, 3);
    pub const W1: Self = tf(Interval::W1, 1);
    pub const W2: Self = tf(Interval::W1, 2);
    pub const Mo1: Self = tf(Interval::Mo1, 1);
    pub const Mo3: Self = tf(Interval::Mo1, 3);
    pub const Mo6: Self = tf(Interval::Mo1, 6);
    pub const Mo12: Self = tf(Interval::Mo1, 12);

    /// The built-in ones, shortest first.
    pub const ALL: [ChartTimeframe; 22] = [
        Self::S1, Self::S5, Self::S15, Self::S30,
        Self::M1, Self::M5, Self::M15, Self::M30,
        Self::H1, Self::H2, Self::H4, Self::H6, Self::H12,
        Self::D1, Self::D2, Self::D3,
        Self::W1, Self::W2,
        Self::Mo1, Self::Mo3, Self::Mo6, Self::Mo12,
    ];

    /// A count, 1 to 999,999, and a unit: `s`, `m`, `h`, `d`, `w` or `M`. A
    /// whole number of minutes is spelt in minutes, of hours in hours and of
    /// days in days, so each length has one spelling. Each is folded from the longest exchange interval that
    /// divides it, so `45m` reads 15-minute bars, `8h` 4-hour ones. A bar of a
    /// day or more counts from the epoch, weeks from a Monday, months from the
    /// year 0. `web/src/lib/timeframes.ts` checks the same rules.
    pub fn parse(s: &str) -> Option<Self> {
        let (&unit, digits) = s.as_bytes().split_last()?;
        if digits.is_empty() || digits.len() > 6 || digits[0] == b'0' || !digits.iter().all(u8::is_ascii_digit) {
            return None;
        }
        let n = digits.iter().fold(0, |n, d| n * 10 + u32::from(d - b'0'));
        use Interval::*;
        let (family, unit_ms): (&[Interval], i64) = match unit {
            b's' if n % 60 != 0 => (&[S1], SECOND),
            b'm' if n % 60 != 0 => (&[M30, M15, M5, M1], MINUTE),
            b'h' if n % 24 != 0 => (&[H12, H6, H4, H2, H1], HOUR),
            b'd' => (&[D1], DAY),
            b'w' => (&[W1], WEEK),
            b'M' => (&[Mo1], 0),
            _ => return None,
        };
        let len = i64::from(n) * unit_ms;
        let interval = family.iter().copied().find(|i| i.ms().is_none_or(|ms| len % ms == 0))?;
        Some(tf(interval, interval.ms().map_or(n, |ms| (len / ms) as u32)))
    }

    /// The spelling `parse` reads: `15s`, `7m`, `3h`, `1d`, `2w`, `3M`.
    pub fn name(self) -> String {
        let (count, unit) = match self.interval {
            Interval::D1 => (self.group, 'd'),
            Interval::W1 => (self.group, 'w'),
            Interval::Mo1 => (self.group, 'M'),
            fixed => {
                let len = fixed.ms().expect("fixed interval") * i64::from(self.group);
                if len % HOUR == 0 {
                    ((len / HOUR) as u32, 'h')
                } else if len % MINUTE == 0 {
                    ((len / MINUTE) as u32, 'm')
                } else {
                    ((len / SECOND) as u32, 's')
                }
            }
        };
        let mut out = vec![unit];
        let mut rest = count;
        while rest > 0 {
            out.push(char::from(b'0' + (rest % 10) as u8));
            rest /= 10;
        }
        out.iter().rev().collect()
    }

    pub fn source(self) -> Source {
        Source { interval: self.interval, group: self.group }
    }

    /// About how long a bar lasts, a month as thirty days.
    pub fn approx_ms(self) -> i64 {
        self.interval.ms().unwrap_or(30 * DAY) * i64::from(self.group)
    }

    /// The kline stream that carries this timeframe's forming bar: its own, or
    /// for a folded one — the exchange publishes nothing shaped like it — the
    /// days its history is kept at, combined into the bar as they stream.
    pub fn live_interval(self) -> Interval {
        if self.group == 1 { self.interval } else { self.history_base() }
    }

    /// The resolution stored history is kept at for this timeframe. Everything
    /// else is folded from it, so a week built from stored days lands on the same
    /// Monday boundary as the exchange's own weekly kline.
    pub fn history_base(self) -> Interval {
        match self.interval {
            Interval::S1 => Interval::S1,
            Interval::M1 | Interval::M5 | Interval::M15 | Interval::M30 => Interval::M1,
            Interval::H1 | Interval::H2 | Interval::H4 | Interval::H6 | Interval::H12 => Interval::H1,
            _ => Interval::D1,
        }
    }

    /// The start of the period `ts` belongs to. Anchored to the calendar, never to
    /// the data: a 2-day bar must not shift when the window scrolls. A bar shorter
    /// than a day starts over at each UTC midnight, so a 7m day ends on a 5m bar.
    pub fn align(self, ts: i64) -> i64 {
        let group = i64::from(self.group);
        match self.interval {
            Interval::Mo1 => {
                let c = civil(ts);
                let months = c.year * 12 + i64::from(c.month0);
                let start = months.div_euclid(group) * group;
                utc(start.div_euclid(12), start.rem_euclid(12), 1)
            }
            Interval::W1 => {
                let weeks = (ts - FIRST_MONDAY_OFFSET).div_euclid(WEEK);
                weeks.div_euclid(group) * group * WEEK + FIRST_MONDAY_OFFSET
            }
            fixed => {
                let ms = fixed.ms().expect("fixed interval") * group;
                let from = if ms < DAY { ts.div_euclid(DAY) * DAY } else { 0 };
                from + (ts - from).div_euclid(ms) * ms
            }
        }
    }

    /// The instant a period stops accepting trades — the next period's start.
    pub fn end(self, open_time: i64) -> i64 {
        let group = i64::from(self.group);
        match self.interval {
            Interval::Mo1 => {
                let c = civil(open_time);
                utc(c.year, i64::from(c.month0) + group, 1)
            }
            Interval::W1 => open_time + group * WEEK,
            fixed => {
                let ms = fixed.ms().expect("fixed interval") * group;
                if ms < DAY { (open_time + ms).min(open_time.div_euclid(DAY) * DAY + DAY) } else { open_time + ms }
            }
        }
    }
}

impl PartialOrd for ChartTimeframe {
    fn partial_cmp(&self, other: &Self) -> Option<core::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// Shorter first; 7D before W, which lasts as long.
impl Ord for ChartTimeframe {
    fn cmp(&self, other: &Self) -> core::cmp::Ordering {
        (self.approx_ms(), self.interval).cmp(&(other.approx_ms(), other.interval))
    }
}

/// Fold candles at `tf.source().interval` (or any finer base whose boundaries
/// nest inside it) into `tf`, oldest first.
///
/// The last bucket is dropped unless it has CLOSED as of `now`: the forming bar
/// is drawn from the live stream, and a bucket assembled from stale REST klines
/// would sit under it arguing. A bucket missing bars inside it is kept — a gap in
/// the tape is not a reason to hide the period.
pub fn fold(source: &[Candle], tf: ChartTimeframe, now: i64) -> Vec<Candle> {
    let mut out: Vec<Candle> = Vec::new();
    for candle in source {
        let start = tf.align(candle.open_time);
        let quote = candle.quote_volume.unwrap_or(candle.volume * candle.close);
        match out.last_mut() {
            Some(bucket) if bucket.open_time == start => {
                bucket.high = bucket.high.max(candle.high);
                bucket.low = bucket.low.min(candle.low);
                bucket.close = candle.close;
                bucket.volume += candle.volume;
                bucket.quote_volume = Some(bucket.quote_volume.unwrap_or(0.0) + quote);
                // A bar's buyers are known only if every bar in it says.
                bucket.taker_buy = bucket.taker_buy.zip(candle.taker_buy).map(|(a, b)| a + b);
            }
            _ => out.push(Candle {
                open_time: start,
                open: candle.open,
                high: candle.high,
                low: candle.low,
                close: candle.close,
                volume: candle.volume,
                quote_volume: Some(quote),
                taker_buy: candle.taker_buy,
            }),
        }
    }
    while out.last().is_some_and(|c| tf.end(c.open_time) > now) {
        out.pop();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_folded_bars_buyers_are_known_only_if_every_bar_in_it_says() {
        let day = 86_400_000;
        let bar = |d: i64, taker_buy| Candle { open_time: d * day, open: 1.0, high: 1.0, low: 1.0, close: 1.0, volume: 10.0, quote_volume: None, taker_buy };
        let folded = fold(&[bar(0, Some(3.0)), bar(1, Some(4.0)), bar(2, Some(5.0)), bar(3, None)], ChartTimeframe::D2, 10 * day);
        assert_eq!(folded.iter().map(|c| c.taker_buy).collect::<Vec<_>>(), [Some(7.0), None]);
    }
    use crate::time::{iso_minute, parse_iso, weekday};

    fn t(s: &str) -> i64 {
        parse_iso(s).unwrap()
    }

    fn daily(days: &[&str]) -> Vec<Candle> {
        days.iter()
            .enumerate()
            .map(|(i, d)| {
                let i = i as f64;
                Candle { open_time: t(d), open: i, high: i + 1.0, low: i - 1.0, close: i, volume: 1.0, quote_volume: None, taker_buy: None }
            })
            .collect()
    }

    #[test]
    fn hours_anchor_to_the_epoch() {
        assert_eq!(iso_minute(ChartTimeframe::H2.align(t("2026-09-12T13:59:00Z"))), "2026-09-12 12:00");
        assert_eq!(iso_minute(ChartTimeframe::H2.align(t("2026-09-12T14:00:00Z"))), "2026-09-12 14:00");
    }

    #[test]
    fn day_multiples_count_whole_days_from_the_epoch() {
        let a = ChartTimeframe::D2.align(t("2026-09-10T00:00:00Z"));
        let b = ChartTimeframe::D2.align(t("2026-09-11T23:59:59Z"));
        assert_eq!(a, b);
        assert_eq!(a, t("2026-09-10"));
    }

    #[test]
    fn week_multiples_stay_on_monday() {
        assert_eq!(weekday(ChartTimeframe::W2.align(t("2026-09-12"))), 1);
        assert_eq!(weekday(ChartTimeframe::W1.align(t("2026-09-13T23:00Z"))), 1);
    }

    #[test]
    fn month_multiples_land_on_quarters_halves_and_years() {
        assert_eq!(ChartTimeframe::Mo3.align(t("2026-05-17")), t("2026-04-01"));
        assert_eq!(ChartTimeframe::Mo6.align(t("2026-05-17")), t("2026-01-01"));
        assert_eq!(ChartTimeframe::Mo12.align(t("2026-12-31T23:59:59Z")), t("2026-01-01"));
    }

    #[test]
    fn ends_are_read_off_the_calendar() {
        assert_eq!(ChartTimeframe::D2.end(t("2026-09-10")), t("2026-09-12"));
        assert_eq!(ChartTimeframe::Mo3.end(t("2026-01-01")), t("2026-04-01"));
        assert_eq!(Interval::Mo1.end(t("2026-08-01")), t("2026-09-01"));
    }

    #[test]
    fn folds_pairs_taking_first_open_last_close_and_extremes() {
        let out = fold(&daily(&["2026-09-10", "2026-09-11", "2026-09-12", "2026-09-13"]), ChartTimeframe::D2, t("2026-09-15"));
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].open_time, t("2026-09-10"));
        assert_eq!((out[0].open, out[0].close, out[0].high, out[0].low, out[0].volume), (0.0, 1.0, 2.0, -1.0, 2.0));
    }

    #[test]
    fn the_forming_bucket_is_dropped() {
        let out = fold(&daily(&["2026-09-10", "2026-09-11", "2026-09-12"]), ChartTimeframe::D2, t("2026-09-13T10:00Z"));
        assert_eq!(out.len(), 1);
        let out = fold(&daily(&["2026-09-10", "2026-09-11", "2026-09-12"]), ChartTimeframe::D1, t("2026-09-12T10:00Z"));
        assert_eq!(out.len(), 2);
    }

    #[test]
    fn a_bucket_missing_bars_is_kept_once_closed() {
        let out = fold(&daily(&["2026-09-10", "2026-09-13"]), ChartTimeframe::D2, t("2026-09-20"));
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].volume, 1.0);
    }

    #[test]
    fn weekly_folded_from_days_matches_monday_boundaries() {
        let days: Vec<String> = (0..14).map(|i| crate::time::iso_date(t("2026-08-31") + i * DAY)).collect();
        let refs: Vec<&str> = days.iter().map(String::as_str).collect();
        let out = fold(&daily(&refs), ChartTimeframe::W1, t("2026-09-20"));
        assert_eq!(out.iter().map(|c| c.open_time).collect::<Vec<_>>(), vec![t("2026-08-31"), t("2026-09-07")]);
    }

    #[test]
    fn minutes_and_months_are_different_timeframes() {
        assert_ne!(ChartTimeframe::M1.source(), ChartTimeframe::Mo1.source());
        assert_eq!(ChartTimeframe::parse("1M"), Some(ChartTimeframe::Mo1));
        assert_eq!(ChartTimeframe::Mo12.source().group, 12);
        assert_eq!(ChartTimeframe::D3.live_interval(), Interval::D1);
        assert_eq!(ChartTimeframe::W1.live_interval(), Interval::W1);
        assert_eq!(ChartTimeframe::W2.live_interval(), Interval::D1, "built from the days its history is kept at, not from weeks");
        assert_eq!(ChartTimeframe::Mo3.live_interval(), Interval::D1);
    }

    #[test]
    fn the_built_in_ones_read_back_from_their_names() {
        for tf in ChartTimeframe::ALL {
            assert_eq!(ChartTimeframe::parse(&tf.name()), Some(tf), "{}", tf.name());
        }
        assert!(ChartTimeframe::ALL.windows(2).all(|w| w[0] < w[1]), "shortest first");
    }

    #[test]
    fn a_readers_own_is_folded_from_the_longest_interval_that_divides_it() {
        let src = |s: &str| ChartTimeframe::parse(s).map(|tf| (tf.source().interval, tf.source().group));
        assert_eq!(src("7m"), Some((Interval::M1, 7)));
        assert_eq!(src("10m"), Some((Interval::M5, 2)));
        assert_eq!(src("45m"), Some((Interval::M15, 3)));
        assert_eq!(src("90m"), Some((Interval::M30, 3)));
        assert_eq!(src("3h"), Some((Interval::H1, 3)));
        assert_eq!(src("8h"), Some((Interval::H4, 2)));
        assert_eq!(src("5d"), Some((Interval::D1, 5)));
        assert_eq!(src("3w"), Some((Interval::W1, 3)));
        assert_eq!(src("2M"), Some((Interval::Mo1, 2)));
        assert_eq!(ChartTimeframe::parse("2h"), Some(ChartTimeframe::H2), "the built-in, not one of hours");
        assert_eq!(ChartTimeframe::parse("12M"), Some(ChartTimeframe::Mo12));
        for s in ["90m", "7m", "690m", "23h", "18M", "365d", "52w", "24M", "105m", "1000m", "36h", "500d", "999999M"] {
            assert_eq!(ChartTimeframe::parse(s).map(ChartTimeframe::name).as_deref(), Some(s));
        }
    }

    #[test]
    fn lengths_spelt_another_way_or_out_of_reach_are_refused() {
        for s in ["", "m", "M", "0m", "07m", "60m", "120m", "1440m", "24h", "48h", "1000000M", "7x", "7 m", "-7m", "1.5h", "7é"] {
            assert_eq!(ChartTimeframe::parse(s), None, "{s}");
        }
    }

    #[test]
    fn seconds_fold_from_one_second_bars_and_a_minute_is_spelt_in_minutes() {
        let src = |s: &str| ChartTimeframe::parse(s).map(|tf| (tf.source().interval, tf.source().group));
        assert_eq!(src("1s"), Some((Interval::S1, 1)));
        assert_eq!(src("2s"), Some((Interval::S1, 2)));
        assert_eq!(src("45s"), Some((Interval::S1, 45)));
        assert_eq!(src("90s"), Some((Interval::S1, 90)));
        for s in ["60s", "120s", "3600s", "0s", "05s"] {
            assert_eq!(ChartTimeframe::parse(s), None, "{s}");
        }
        for s in ["1s", "2s", "10s", "30s", "45s", "90s"] {
            assert_eq!(ChartTimeframe::parse(s).map(ChartTimeframe::name).as_deref(), Some(s));
        }
        assert_eq!(ChartTimeframe::S30.history_base(), Interval::S1);
        assert_eq!(ChartTimeframe::S30.live_interval(), Interval::S1);
        assert!(ChartTimeframe::S30 < ChartTimeframe::M1);
        assert_eq!(ChartTimeframe::S5.align(t("2026-09-12T13:59:58Z") + 500), t("2026-09-12T13:59:55Z"));
        assert_eq!(ChartTimeframe::S5.end(t("2026-09-12T13:59:55Z")), t("2026-09-12T14:00:00Z"));
    }

    #[test]
    fn stored_interval_codes_stay_where_they_were() {
        assert_eq!(Interval::ALL[0], Interval::M1);
        assert_eq!(Interval::ALL[11], Interval::Mo1);
        assert_eq!(Interval::parse("1s"), Some(Interval::S1));
    }

    #[test]
    fn a_bar_shorter_than_a_day_starts_over_at_midnight() {
        let m7 = ChartTimeframe::parse("7m").unwrap();
        // 1440 = 205 × 7 + 5: the day's last bar is five minutes long.
        assert_eq!(m7.align(t("2026-09-12T23:58:00Z")), t("2026-09-12T23:55:00Z"));
        assert_eq!(m7.end(t("2026-09-12T23:55:00Z")), t("2026-09-13"));
        assert_eq!(m7.align(t("2026-09-13T00:06:59Z")), t("2026-09-13"));
        assert_eq!(m7.align(t("2026-09-13T00:07:00Z")), t("2026-09-13T00:07:00Z"));
        let h5 = ChartTimeframe::parse("5h").unwrap();
        assert_eq!(h5.align(t("2026-09-13T21:00Z")), t("2026-09-13T20:00Z"));
        assert_eq!(h5.end(t("2026-09-13T20:00Z")), t("2026-09-14"));
        let d5 = ChartTimeframe::parse("5d").unwrap();
        assert_eq!(d5.end(d5.align(t("2026-09-13"))) - d5.align(t("2026-09-13")), 5 * DAY);
    }

    #[test]
    fn a_readers_own_folds_from_its_source() {
        let m7 = ChartTimeframe::parse("7m").unwrap();
        let bars: Vec<Candle> = (0..20)
            .map(|i| Candle { open_time: t("2026-09-13") + i * MINUTE, open: 1.0, high: 1.0 + i as f64, low: 1.0, close: 1.0, volume: 1.0, quote_volume: None, taker_buy: None })
            .collect();
        let out = fold(&bars, m7, t("2026-09-14"));
        assert_eq!(out.iter().map(|c| (c.open_time - t("2026-09-13")) / MINUTE).collect::<Vec<_>>(), [0, 7, 14]);
        assert_eq!(out.iter().map(|c| c.volume).collect::<Vec<_>>(), [7.0, 7.0, 6.0]);
        assert_eq!(out[1].high, 14.0);
    }

    #[test]
    fn a_bar_of_a_day_or_more_counts_from_the_epoch_however_long() {
        let h36 = ChartTimeframe::parse("36h").unwrap();
        assert_eq!((h36.source().interval, h36.source().group), (Interval::H12, 3));
        assert_eq!(h36.align(t("2026-09-13T10:00Z")) % (36 * HOUR), 0);
        let m120 = ChartTimeframe::parse("120M").unwrap();
        assert_eq!(m120.align(t("2026-09-13")), t("2020-01-01"));
        assert_eq!(m120.end(t("2020-01-01")), t("2030-01-01"));
        let far = ChartTimeframe::parse("999999M").unwrap();
        let start = far.align(t("2026-09-13"));
        assert!(start <= t("2026-09-13") && far.end(start) > t("2026-09-13"));
        assert_eq!(weekday(ChartTimeframe::parse("999999w").unwrap().align(t("2026-09-13"))), 1);
        assert!(ChartTimeframe::parse("999999m").unwrap() < ChartTimeframe::parse("999999w").unwrap());
    }

    #[test]
    fn seven_days_come_before_the_week_they_last_as_long_as() {
        let d7 = ChartTimeframe::parse("7d").unwrap();
        assert!(ChartTimeframe::D3 < d7 && d7 < ChartTimeframe::W1);
        assert!(ChartTimeframe::parse("90m").unwrap() > ChartTimeframe::H1);
    }

    #[test]
    fn the_countdown_boundary_is_the_period_now_is_in() {
        let now = t("2026-09-13T14:37:12Z");
        assert_eq!(ChartTimeframe::H4.end(ChartTimeframe::H4.align(now)), t("2026-09-13T16:00Z"));
        let now = t("2026-09-13T06:00Z");
        assert_eq!(ChartTimeframe::D2.end(ChartTimeframe::D2.align(now)), t("2026-09-14"));
        assert_eq!(ChartTimeframe::Mo1.end(ChartTimeframe::Mo1.align(t("2026-02-10"))), t("2026-03-01"));
    }
}
