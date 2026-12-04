//! Alert rules (`tradoor_core::rules`) weighed over a market's closed bars, in
//! the page, for its rule alerts and the alert form's look back
//! (web/src/lib/rule-check.ts).
//!
//! A module of its own rather than part of the chart engine: the rules and the
//! studies they read weigh some eight kilobytes the engine would make every
//! chart wait for, and only a reader with a rule alert needs them. Like the
//! footprint and Frost Script modules, it imports nothing: bytes in, numbers out.
//!
//! ```text
//! rl_alloc(len) -> ptr            room for `len` bytes, then
//! rl_check(rule, rule_len, bars, n) -> fired
//!                                 the rule's text (UTF-8) over `n` bars given as seven
//!                                 columns of `n` numbers: time, open, high, low, close,
//!                                 volume, bought (-1 where not known); how many bars it
//!                                 fired on, -1 when the rule does not read
//! rl_fired() -> ptr               those bars' open times
//! rl_text(which) -> ptr           0 the rule as it is keyed, 1 its title, 2 why it did
//! rl_text_len(which) -> len       not read
//! rl_free(ptr, len)
//! ```
use std::cell::RefCell;

use tradoor_core::rules::Rule;
use tradoor_core::Candle;

thread_local! {
    static FIRED: RefCell<Vec<f64>> = const { RefCell::new(Vec::new()) };
    static TEXT: RefCell<[String; 3]> = const { RefCell::new([String::new(), String::new(), String::new()]) };
}

/// The rule over the bars: the open times it fired on, or why it does not read.
pub fn check(rule: &str, bars: &[Candle]) -> Result<(Rule, Vec<f64>), String> {
    let failed = |e: tradoor_core::rules::RuleError| format!("{}: {}", e.what, e.token);
    let rule = Rule::parse(rule).map_err(failed)?;
    let studies = rule.compute(bars, &Default::default());
    let fired = rule.evaluate(bars, &studies).map_err(failed)?.iter().zip(bars).filter(|(f, _)| **f).map(|(_, c)| c.open_time as f64).collect();
    Ok((rule, fired))
}

/// Bars off seven columns of `n`.
pub fn bars_of(f: &[f64], n: usize) -> Vec<Candle> {
    let col = |k: usize, i: usize| f[k * n + i];
    (0..n)
        .map(|i| {
            let bought = col(6, i);
            Candle {
                open_time: col(0, i) as i64,
                open: col(1, i),
                high: col(2, i),
                low: col(3, i),
                close: col(4, i),
                volume: col(5, i),
                quote_volume: None,
                taker_buy: (bought >= 0.0).then_some(bought),
            }
        })
        .collect()
}

/// Room for `len` bytes, on an eight-byte boundary; freed with `rl_free`.
#[unsafe(no_mangle)]
pub extern "C" fn rl_alloc(len: usize) -> *mut u8 {
    let mut v = Vec::<f64>::with_capacity(len.div_ceil(8).max(1));
    let p = v.as_mut_ptr();
    std::mem::forget(v);
    p.cast()
}

/// # Safety
/// `ptr` came from `rl_alloc(len)` and is freed once.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rl_free(ptr: *mut u8, len: usize) {
    if !ptr.is_null() {
        drop(unsafe { Vec::<f64>::from_raw_parts(ptr.cast(), 0, len.div_ceil(8).max(1)) });
    }
}

/// # Safety
/// `rule` holds `rule_len` bytes and `bars` seven times `n` numbers, both from `rl_alloc`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rl_check(rule: *const u8, rule_len: usize, bars: *const f64, n: usize) -> i32 {
    let rule = std::str::from_utf8(unsafe { std::slice::from_raw_parts(rule, rule_len) }).unwrap_or("");
    let f = if n == 0 { &[][..] } else { unsafe { std::slice::from_raw_parts(bars, n * 7) } };
    match check(rule, &bars_of(f, n)) {
        Ok((rule, fired)) => {
            let count = fired.len() as i32;
            TEXT.with_borrow_mut(|t| *t = [rule.to_text(), rule.describe(), String::new()]);
            FIRED.with_borrow_mut(|o| *o = fired);
            count
        }
        Err(why) => {
            TEXT.with_borrow_mut(|t| *t = [String::new(), String::new(), why]);
            FIRED.with_borrow_mut(Vec::clear);
            -1
        }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn rl_fired() -> *const f64 {
    FIRED.with_borrow(|o| o.as_ptr())
}

#[unsafe(no_mangle)]
pub extern "C" fn rl_text(which: usize) -> *const u8 {
    TEXT.with_borrow(|t| t.get(which).map_or(std::ptr::null(), |s| s.as_ptr()))
}

#[unsafe(no_mangle)]
pub extern "C" fn rl_text_len(which: usize) -> usize {
    TEXT.with_borrow(|t| t.get(which).map_or(0, String::len))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_bars_off_seven_columns() {
        let f = [1.0, 2.0, 10.0, 11.0, 12.0, 13.0, 9.0, 10.0, 11.0, 12.0, 5.0, 6.0, -1.0, 3.0];
        let bars = bars_of(&f, 2);
        assert_eq!(bars[1], Candle { open_time: 2, open: 11.0, high: 13.0, low: 10.0, close: 12.0, volume: 6.0, quote_volume: None, taker_buy: Some(3.0) });
        assert_eq!(bars[0].taker_buy, None);
    }

    #[test]
    fn fires_at_bar_open_times_or_says_why_not() {
        let closes = [11.0, 12.0, 9.0, 8.0, 11.0];
        let mut f = Vec::new();
        for k in 0..7 {
            f.extend(closes.iter().enumerate().map(|(i, c)| match k {
                0 => 1000.0 * i as f64,
                5 => 1.0,
                6 => -1.0,
                _ => *c,
            }));
        }
        let (rule, fired) = check("close  crossing_down 10", &bars_of(&f, 5)).unwrap();
        assert_eq!(fired, [2000.0]);
        assert_eq!(rule.to_text(), "close crossing_down 10");
        assert!(check("close above 10", &bars_of(&f, 5)).unwrap_err().starts_with("not a condition"));
    }
}
