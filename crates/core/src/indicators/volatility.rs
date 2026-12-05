//! True Range, ATR, Bollinger Bands.

use super::series::{rma, sma, stdev};
use super::Series;
use crate::Candle;

/// `ta.tr(handle_na = true)`: the first bar has no previous close and uses
/// high − low, which is why ATR starts at index len−1.
pub fn true_range(candles: &[Candle]) -> Series {
    candles
        .iter()
        .enumerate()
        .map(|(i, c)| {
            Some(if i == 0 {
                c.high - c.low
            } else {
                let prev = candles[i - 1].close;
                (c.high - c.low).max((c.high - prev).abs()).max((c.low - prev).abs())
            })
        })
        .collect()
}

pub fn atr(candles: &[Candle], len: usize) -> Series {
    rma(&true_range(candles), len)
}

pub struct Bollinger {
    pub basis: Series,
    pub upper: Series,
    pub lower: Series,
}

pub fn bollinger(src: &[Option<f64>], len: usize, mult: f64) -> Bollinger {
    let basis = sma(src, len);
    let dev = stdev(src, len);
    let band = |sign: f64| -> Series {
        basis.iter().zip(&dev).map(|(b, d)| Some((*b)? + sign * mult * (*d)?)).collect()
    };
    Bollinger { upper: band(1.0), lower: band(-1.0), basis }
}

/// Statistical anomaly flags (`cur > mean + mult * stdev` over prior `len` valid
/// values, excluding the current bar itself; requires at least 12 valid prior bars).
pub fn anomalies(src: &[Option<f64>], len: usize, mult: f64) -> Vec<bool> {
    const MIN_WARMUP: usize = 12;
    let mut out = vec![false; src.len()];
    if len < MIN_WARMUP || src.len() <= MIN_WARMUP {
        return out;
    }
    for i in MIN_WARMUP..src.len() {
        let Some(cur) = src[i].filter(|v| v.is_finite()) else { continue };
        let start = i.saturating_sub(len);
        let (mut sum, mut n) = (0.0, 0usize);
        for v in src[start..i].iter().flatten().copied().filter(|v| v.is_finite()) {
            sum += v;
            n += 1;
        }
        if n < MIN_WARMUP {
            continue;
        }
        let mean = sum / n as f64;
        let var: f64 = src[start..i]
            .iter()
            .flatten()
            .copied()
            .filter(|v| v.is_finite())
            .map(|v| {
                let d = v - mean;
                d * d
            })
            .sum::<f64>()
            / n as f64;
        let sd = var.sqrt();
        if sd > 0.0 && cur > mean + mult * sd {
            out[i] = true;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn anomalies_flag_spikes_after_warmup_excluding_current_bar() {
        let mut vals: Series = (0..20).map(|i| Some(if i % 2 == 0 { 10.0 } else { 12.0 })).collect();
        vals.push(Some(25.0)); // clearly > mean(11) + 2*sd(1) = 13
        let flags = anomalies(&vals, 20, 2.0);
        assert!(flags[..20].iter().all(|f| !*f));
        assert!(flags[20]);
    }
}
