//! Pure-Rust Orderbook Heatmap & Structural Levels PNG Renderer for Multimodal Vision Checks.
//!
//! Renders a crisp 512×288 RGBA PNG directly from Postgres 1-minute/3-second orderbook heatmap
//! columns (`heatmap_block`) overlaid with:
//! - 3-hour resting bid (teal→cyan-green) & ask (crimson→orange-gold) liquidity heatmap
//! - 2px continuous white 1-minute mid-price path + current mark marker
//! - Session Whale Buy VWAP (bright emerald solid), Sell VWAP (bright crimson solid)
//! - Nearest ±5% Short & Long Standing Liquidation Magnets (gold dashed)
//! - Built-in 5×7 pixel bitmap legend and right-edge price axis ticks
//!
//! Zero external image/font crates required (uses workspace `flate2` + CRC32).

use std::io::Write;

use axum::extract::{Query, State};
use axum::http::header;
use axum::response::{IntoResponse, Response};
use flate2::write::ZlibEncoder;
use flate2::Compression;
use serde::Deserialize;
use serde_json::Value;
use tradoor_codec::heat::{Column, MID, ROWS};

use crate::api::{ApiError, ApiResult, AppState};
use crate::heatmap::{self, Market};
use crate::whale_brief::build_coin_brief;
use crate::whales::valid_coin;

pub const IMG_W: usize = 512;
pub const IMG_H: usize = 288;
const TOP_BAR: usize = 20;
const BOTTOM_PAD: usize = 10;
const RIGHT_AXIS_W: usize = 74;
const PLOT_W: usize = IMG_W - RIGHT_AXIS_W;
const PLOT_H: usize = IMG_H - TOP_BAR - BOTTOM_PAD;

pub const VISUAL_LEGEND_TEXT: &str = "\
Image Legend (3-hour Binance Perp Orderbook Heatmap + Structural Levels):\n\
- X-axis: time left (oldest) to right (now). Y-axis: price (exact right-edge scale).\n\
- Heatmap cells: dark = thin book; bright cyan/green = heavy resting BID liquidity; bright orange/yellow = heavy resting ASK liquidity.\n\
- White 2px line: 1-minute mid-price trace ending at the bright right-edge mark dot.\n\
- Bright green horizontal line: Session Whale Buy VWAP. Bright red horizontal line: Session Whale Sell VWAP.\n\
- Gold dashed horizontal lines: Nearest standing ±5% Short (above) and Long (below) Liquidation Magnets.";

#[derive(Clone, Debug, Default)]
pub struct HeatmapOverlays {
    pub mark_price: Option<f64>,
    pub whale_buy_vwap: Option<f64>,
    pub whale_sell_vwap: Option<f64>,
    pub short_liq_magnet: Option<f64>,
    pub long_liq_magnet: Option<f64>,
}

impl HeatmapOverlays {
    pub fn from_brief(brief: &Value) -> Self {
        let mark_price = brief["price"].as_f64().filter(|p| p.is_finite() && *p > 0.0);
        let vwap = &brief["flow"]["whaleVwapSession"];
        let whale_buy_vwap = vwap["buyVwap"].as_f64().filter(|p| p.is_finite() && *p > 0.0);
        let whale_sell_vwap = vwap["sellVwap"].as_f64().filter(|p| p.is_finite() && *p > 0.0);

        let mut short_liq_magnet: Option<(f64, f64)> = None;
        let mut long_liq_magnet: Option<(f64, f64)> = None;
        if let Some(levels) = brief["confluence"]["keyLevels"].as_array() {
            for lvl in levels {
                let kind = lvl["kind"].as_str().unwrap_or("");
                let Some(px) = lvl["price"].as_f64().filter(|p| p.is_finite() && *p > 0.0) else { continue };
                let dist = lvl["distancePct"].as_f64().map(f64::abs).unwrap_or(99.0);
                if kind == "liq_cluster_short" && dist <= 5.5 && short_liq_magnet.is_none_or(|(_, d)| dist < d) {
                    short_liq_magnet = Some((px, dist));
                } else if kind == "liq_cluster_long" && dist <= 5.5 && long_liq_magnet.is_none_or(|(_, d)| dist < d) {
                    long_liq_magnet = Some((px, dist));
                }
            }
        }

        Self {
            mark_price,
            whale_buy_vwap,
            whale_sell_vwap,
            short_liq_magnet: short_liq_magnet.map(|(p, _)| p),
            long_liq_magnet: long_liq_magnet.map(|(p, _)| p),
        }
    }
}

struct Canvas {
    w: usize,
    h: usize,
    rgba: Vec<u8>,
}

impl Canvas {
    fn new(w: usize, h: usize, bg: [u8; 4]) -> Self {
        let mut rgba = Vec::with_capacity(w * h * 4);
        for _ in 0..(w * h) {
            rgba.extend_from_slice(&bg);
        }
        Self { w, h, rgba }
    }

    #[inline]
    fn set(&mut self, x: i32, y: i32, color: [u8; 4]) {
        if x < 0 || y < 0 || (x as usize) >= self.w || (y as usize) >= self.h {
            return;
        }
        let idx = ((y as usize) * self.w + (x as usize)) * 4;
        let a = f32::from(color[3]) / 255.0;
        if a >= 0.999 {
            self.rgba[idx..idx + 4].copy_from_slice(&color);
        } else if a > 0.0 {
            let inv = 1.0 - a;
            for c in 0..3 {
                self.rgba[idx + c] = (f32::from(color[c]) * a + f32::from(self.rgba[idx + c]) * inv).round().clamp(0.0, 255.0) as u8;
            }
            self.rgba[idx + 3] = 255;
        }
    }

    fn fill_rect(&mut self, x0: i32, y0: i32, x1: i32, y1: i32, color: [u8; 4]) {
        let xa = x0.max(0);
        let xb = x1.min(self.w as i32);
        let ya = y0.max(0);
        let yb = y1.min(self.h as i32);
        for y in ya..yb {
            for x in xa..xb {
                self.set(x, y, color);
            }
        }
    }

    fn hline(&mut self, x0: i32, x1: i32, y: i32, color: [u8; 4], dashed: bool) {
        for x in x0..x1 {
            if !dashed || ((x / 5) % 2 == 0) {
                self.set(x, y, color);
            }
        }
    }

    fn line_thick(&mut self, x0: i32, y0: i32, x1: i32, y1: i32, color: [u8; 4]) {
        let dx = (x1 - x0).abs();
        let dy = -(y1 - y0).abs();
        let sx = if x0 < x1 { 1 } else { -1 };
        let sy = if y0 < y1 { 1 } else { -1 };
        let mut err = dx + dy;
        let (mut x, mut y) = (x0, y0);
        loop {
            self.set(x, y, color);
            self.set(x, y + 1, color);
            if x == x1 && y == y1 {
                break;
            }
            let e2 = 2 * err;
            if e2 >= dy {
                err += dy;
                x += sx;
            }
            if e2 <= dx {
                err += dx;
                y += sy;
            }
        }
    }

    fn draw_text(&mut self, mut x: i32, y: i32, text: &str, color: [u8; 4]) {
        for ch in text.chars() {
            let glyph = glyph_5x7(ch.to_ascii_uppercase());
            for (row_idx, bits) in glyph.iter().enumerate() {
                for col_idx in 0..5 {
                    if (bits >> (4 - col_idx)) & 1 == 1 {
                        self.set(x + col_idx, y + row_idx as i32, color);
                    }
                }
            }
            x += 6;
        }
    }
}

fn glyph_5x7(c: char) -> [u8; 7] {
    match c {
        '0' => [0b01110, 0b10001, 0b10011, 0b10101, 0b11001, 0b10001, 0b01110],
        '1' => [0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
        '2' => [0b01110, 0b10001, 0b00001, 0b00110, 0b01000, 0b10000, 0b11111],
        '3' => [0b11110, 0b00001, 0b00001, 0b01110, 0b00001, 0b00001, 0b11110],
        '4' => [0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010],
        '5' => [0b11111, 0b10000, 0b11110, 0b00001, 0b00001, 0b10001, 0b01110],
        '6' => [0b00110, 0b01000, 0b10000, 0b11110, 0b10001, 0b10001, 0b01110],
        '7' => [0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b01000, 0b01000],
        '8' => [0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110],
        '9' => [0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00010, 0b01100],
        'A' => [0b01110, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001],
        'B' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10001, 0b10001, 0b11110],
        'C' => [0b01110, 0b10001, 0b10000, 0b10000, 0b10000, 0b10001, 0b01110],
        'D' => [0b11100, 0b10010, 0b10001, 0b10001, 0b10001, 0b10010, 0b11100],
        'E' => [0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b11111],
        'F' => [0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b10000],
        'G' => [0b01110, 0b10001, 0b10000, 0b10111, 0b10001, 0b10001, 0b01111],
        'H' => [0b10001, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001],
        'I' => [0b01110, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
        'K' => [0b10001, 0b10010, 0b10100, 0b11000, 0b10100, 0b10010, 0b10001],
        'L' => [0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b11111],
        'M' => [0b10001, 0b11011, 0b10101, 0b10101, 0b10001, 0b10001, 0b10001],
        'N' => [0b10001, 0b11001, 0b10101, 0b10011, 0b10001, 0b10001, 0b10001],
        'O' => [0b01110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110],
        'P' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10000, 0b10000, 0b10000],
        'Q' => [0b01110, 0b10001, 0b10001, 0b10001, 0b10101, 0b10010, 0b01101],
        'R' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10100, 0b10010, 0b10001],
        'S' => [0b01111, 0b10000, 0b10000, 0b01110, 0b00001, 0b00001, 0b11110],
        'T' => [0b11111, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100],
        'U' => [0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110],
        'V' => [0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01010, 0b00100],
        'W' => [0b10001, 0b10001, 0b10001, 0b10101, 0b10101, 0b11011, 0b10001],
        'X' => [0b10001, 0b10001, 0b01010, 0b00100, 0b01010, 0b10001, 0b10001],
        'Y' => [0b10001, 0b10001, 0b01010, 0b00100, 0b00100, 0b00100, 0b00100],
        '.' => [0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b01100, 0b01100],
        ':' => [0b00000, 0b00100, 0b00100, 0b00000, 0b00100, 0b00100, 0b00000],
        '/' => [0b00001, 0b00010, 0b00010, 0b00100, 0b01000, 0b01000, 0b10000],
        '-' => [0b00000, 0b00000, 0b00000, 0b11111, 0b00000, 0b00000, 0b00000],
        '|' => [0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100],
        _ => [0; 7],
    }
}

fn bid_heat_color(t: f64) -> [u8; 4] {
    let t = t.clamp(0.0, 1.0);
    if t < 0.08 {
        return [0, 0, 0, 0];
    }
    if t < 0.5 {
        let u = (t - 0.08) / 0.42;
        [
            (10.0 + u * 16.0) as u8,
            (40.0 + u * 125.0) as u8,
            (65.0 + u * 115.0) as u8,
            (95.0 + u * 120.0) as u8,
        ]
    } else {
        let u = (t - 0.5) / 0.5;
        [
            (26.0 + u * 124.0) as u8,
            (165.0 + u * 90.0) as u8,
            (180.0 + u * 60.0) as u8,
            (215.0 + u * 40.0) as u8,
        ]
    }
}

fn ask_heat_color(t: f64) -> [u8; 4] {
    let t = t.clamp(0.0, 1.0);
    if t < 0.08 {
        return [0, 0, 0, 0];
    }
    if t < 0.5 {
        let u = (t - 0.08) / 0.42;
        [
            (95.0 + u * 125.0) as u8,
            (25.0 + u * 75.0) as u8,
            (30.0 + u * 15.0) as u8,
            (95.0 + u * 120.0) as u8,
        ]
    } else {
        let u = (t - 0.5) / 0.5;
        [
            (220.0 + u * 35.0) as u8,
            (100.0 + u * 135.0) as u8,
            (45.0 + u * 70.0) as u8,
            (215.0 + u * 40.0) as u8,
        ]
    }
}

fn fmt_axis_price(p: f64) -> String {
    if p >= 1000.0 {
        format!("{p:.0}")
    } else if p >= 100.0 {
        format!("{p:.1}")
    } else {
        format!("{p:.2}")
    }
}

/// Render a 512×288 RGBA PNG showing 3h orderbook liquidity heatmap + price trace + Whale VWAPs + liq magnets.
pub fn render_heatmap_png(
    coin: &str,
    market: Market,
    columns: &[Column],
    overlays: &HeatmapOverlays,
) -> Vec<u8> {
    let mut canvas = Canvas::new(IMG_W, IMG_H, [11, 15, 23, 255]);
    let step = market.step;

    // 1. Determine tight vertical price bounds around the mid-price trace + nearby overlays.
    let mut p_min = f64::INFINITY;
    let mut p_max = f64::NEG_INFINITY;
    for c in columns {
        let mid = (c.base + MID as i64) as f64 * step;
        if mid.is_finite() && mid > 0.0 {
            p_min = p_min.min(mid);
            p_max = p_max.max(mid);
        }
    }
    let ref_mid = overlays
        .mark_price
        .or_else(|| columns.last().map(|c| (c.base + MID as i64) as f64 * step))
        .unwrap_or(1.0);
    if !p_min.is_finite() || !p_max.is_finite() {
        p_min = ref_mid * 0.985;
        p_max = ref_mid * 1.015;
    }
    // Include overlays only if within ±3.2% of ref_mid so outliers don't compress the heatmap.
    for opt in [
        overlays.mark_price,
        overlays.whale_buy_vwap,
        overlays.whale_sell_vwap,
        overlays.short_liq_magnet,
        overlays.long_liq_magnet,
    ] {
        if let Some(p) = opt {
            if ((p - ref_mid) / ref_mid).abs() <= 0.032 {
                p_min = p_min.min(p);
                p_max = p_max.max(p);
            }
        }
    }
    let min_span = (ref_mid * 0.014).max(step * 14.0);
    let raw_span = (p_max - p_min).max(min_span);
    let pad = raw_span * 0.22;
    p_min -= pad;
    p_max += pad;
    let span = (p_max - p_min).max(step * 4.0);

    let price_to_y = |price: f64| -> i32 {
        let frac = ((p_max - price) / span).clamp(0.0, 1.0);
        TOP_BAR as i32 + (frac * (PLOT_H as f64 - 1.0)).round() as i32
    };

    // 2. Compute 96th-percentile log size across visible rows for perceptual intensity normalization.
    let mut log_sizes: Vec<f64> = Vec::with_capacity(columns.len() * 48);
    for c in columns {
        for r in 0..ROWS {
            let p = (c.base + r as i64) as f64 * step;
            if p < p_min || p > p_max {
                continue;
            }
            let (b, a) = c.sides(r);
            let s = b.max(a);
            if s > 0.0 {
                log_sizes.push((1.0 + s).ln());
            }
        }
    }
    log_sizes.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let scale_max = if log_sizes.is_empty() {
        1.0
    } else {
        log_sizes[(log_sizes.len() * 96 / 100).min(log_sizes.len() - 1)].max(0.25)
    };

    // 3. Draw subtle horizontal gridlines & right-axis frame.
    canvas.fill_rect(PLOT_W as i32, TOP_BAR as i32, IMG_W as i32, IMG_H as i32, [15, 20, 31, 255]);
    canvas.hline(0, IMG_W as i32, TOP_BAR as i32 - 1, [35, 45, 64, 255], false);
    for i in 0..=4 {
        let frac = f64::from(i) / 4.0;
        let price = p_max - frac * span;
        let y = price_to_y(price);
        canvas.hline(0, PLOT_W as i32, y, [24, 31, 46, 255], true);
        canvas.draw_text(PLOT_W as i32 + 5, (y - 3).clamp(TOP_BAR as i32 + 1, IMG_H as i32 - 9), &fmt_axis_price(price), [145, 160, 185, 255]);
    }

    // 4. Draw orderbook heatmap columns.
    if !columns.is_empty() {
        let n = columns.len() as f64;
        for (idx, c) in columns.iter().enumerate() {
            let x0 = ((idx as f64 / n) * PLOT_W as f64).floor() as i32;
            let x1 = ((((idx + 1) as f64) / n) * PLOT_W as f64).ceil().max((x0 + 1) as f64) as i32;
            for r in 0..ROWS {
                let p_lo = (c.base + r as i64) as f64 * step;
                let p_hi = p_lo + step;
                if p_hi < p_min || p_lo > p_max {
                    continue;
                }
                let (bid, ask) = c.sides(r);
                if bid <= 0.0 && ask <= 0.0 {
                    continue;
                }
                let y0 = price_to_y(p_hi);
                let y1 = price_to_y(p_lo).max(y0 + 1);
                let (is_bid, sz) = if bid >= ask { (true, bid) } else { (false, ask) };
                let norm = ((1.0 + sz).ln() / scale_max).clamp(0.0, 1.0);
                let color = if is_bid { bid_heat_color(norm) } else { ask_heat_color(norm) };
                if color[3] > 0 {
                    canvas.fill_rect(x0, y0, x1, y1, color);
                }
            }
        }
    }

    // 5. Draw structural overlay lines (liq magnets + Session Whale Buy/Sell VWAPs).
    let draw_level = |canvas: &mut Canvas, p: f64, color: [u8; 4], tag: &str, dashed: bool| {
        if p < p_min || p > p_max {
            return;
        }
        let y = price_to_y(p);
        canvas.hline(0, PLOT_W as i32, y, color, dashed);
        if !dashed {
            canvas.hline(0, PLOT_W as i32, y + 1, [color[0], color[1], color[2], 140], false);
        }
        canvas.draw_text(4, (y - 9).clamp(TOP_BAR as i32 + 2, IMG_H as i32 - 12), tag, color);
    };
    if let Some(p) = overlays.short_liq_magnet {
        draw_level(&mut canvas, p, [255, 214, 64, 235], "SLIQ", true);
    }
    if let Some(p) = overlays.long_liq_magnet {
        draw_level(&mut canvas, p, [255, 214, 64, 235], "LLIQ", true);
    }
    if let Some(p) = overlays.whale_buy_vwap {
        draw_level(&mut canvas, p, [34, 245, 145, 255], "BVWAP", false);
    }
    if let Some(p) = overlays.whale_sell_vwap {
        draw_level(&mut canvas, p, [255, 72, 118, 255], "SVWAP", false);
    }

    // 6. Draw 2px crisp white mid-price trace + right-edge mark dot.
    if columns.len() >= 2 {
        let n = columns.len() as f64;
        let mut prev: Option<(i32, i32)> = None;
        for (idx, c) in columns.iter().enumerate() {
            let mid = (c.base + MID as i64) as f64 * step;
            let x = (((idx as f64 + 0.5) / n) * PLOT_W as f64).round() as i32;
            let y = price_to_y(mid);
            if let Some((px, py)) = prev {
                canvas.line_thick(px, py, x, y, [255, 255, 255, 255]);
            }
            prev = Some((x, y));
        }
        if let Some((lx, ly)) = prev {
            canvas.fill_rect(lx - 2, ly - 2, lx + 3, ly + 3, [255, 255, 255, 255]);
        }
    }

    // 7. Top legend strip.
    let header_txt = format!(
        "{} 3H HEAT | WHT:PX | GRN:BID/BV | ORG:ASK/SV | YEL:LIQ",
        coin.to_ascii_uppercase()
    );
    canvas.draw_text(6, 6, &header_txt, [215, 226, 242, 255]);

    encode_rgba_png(IMG_W as u32, IMG_H as u32, &canvas.rgba)
}

// ---------------------------------------------------------------- Minimal Zero-Dep RGBA PNG Encoder

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 };
        }
    }
    !crc
}

fn push_chunk(out: &mut Vec<u8>, tag: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    let start = out.len();
    out.extend_from_slice(tag);
    out.extend_from_slice(data);
    let checksum = crc32(&out[start..]);
    out.extend_from_slice(&checksum.to_be_bytes());
}

pub fn encode_rgba_png(w: u32, h: u32, rgba: &[u8]) -> Vec<u8> {
    let mut raw = Vec::with_capacity((w as usize * 4 + 1) * h as usize);
    let stride = w as usize * 4;
    for y in 0..h as usize {
        raw.push(0); // filter type 0 (None)
        raw.extend_from_slice(&rgba[y * stride..(y + 1) * stride]);
    }
    let mut z = ZlibEncoder::new(Vec::new(), Compression::fast());
    let _ = z.write_all(&raw);
    let compressed = z.finish().unwrap_or_default();

    let mut png = Vec::with_capacity(compressed.len() + 64);
    png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&w.to_be_bytes());
    ihdr.extend_from_slice(&h.to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]); // 8-bit RGBA
    push_chunk(&mut png, b"IHDR", &ihdr);
    push_chunk(&mut png, b"IDAT", &compressed);
    push_chunk(&mut png, b"IEND", &[]);
    png
}

/// Build the live 3-hour heatmap PNG for `coin` (supported for `BTC`, `ETH`, `SOL`).
pub async fn build_coin_heatmap_png(
    state: &AppState,
    coin: &str,
    brief: &Value,
    minutes: i64,
) -> Option<(Vec<u8>, usize)> {
    let (market, cols) = heatmap::load_recent_minute_columns(&state.work, coin, minutes).await?;
    if cols.len() < 4 {
        return None;
    }
    let overlays = HeatmapOverlays::from_brief(brief);
    let coin_owned = coin.to_ascii_uppercase();
    let count = cols.len();
    let png = tokio::task::spawn_blocking(move || render_heatmap_png(&coin_owned, market, &cols, &overlays))
        .await
        .ok()?;
    Some((png, count))
}

// ---------------------------------------------------------------- HTTP Endpoint

#[derive(Deserialize)]
pub struct HeatmapPngQuery {
    pub coin: Option<String>,
    pub minutes: Option<i64>,
}

/// `GET /api/whales/visual/heatmap.png?coin=BTC&minutes=180` — live rendered 3h heatmap PNG.
pub async fn get_heatmap_png(
    State(state): State<AppState>,
    Query(q): Query<HeatmapPngQuery>,
) -> ApiResult<Response> {
    let coin = q
        .coin
        .as_deref()
        .unwrap_or("BTC")
        .trim()
        .to_ascii_uppercase();
    if !valid_coin(&coin) {
        return Err(ApiError::bad_request("invalid coin"));
    }
    if heatmap::market_for_coin(&coin).is_none() {
        return Err(ApiError::bad_request("heatmap vision is currently recorded for BTC, ETH, and SOL"));
    }
    let minutes = q.minutes.unwrap_or(180).clamp(15, 720);
    let brief = build_coin_brief(&state, &coin, 15, false).await;
    let Some((png, _)) = build_coin_heatmap_png(&state, &coin, &brief, minutes).await else {
        return Err(ApiError::not_found("not enough heatmap history recorded for this coin yet"));
    };
    Ok((
        [
            (header::CONTENT_TYPE, "image/png"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        png,
    )
        .into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tradoor_codec::heat;

    #[test]
    fn encodes_valid_png_and_renders_heatmap_with_overlays() {
        let market = Market { market: "binance-perp:BTCUSDT", symbol: "BTCUSDT", step: 25.0 };
        let mut cols = Vec::new();
        for i in 0..30i64 {
            let mut q = vec![0u32; ROWS];
            // Thick resting bid shelf 4 rows below mid and ask shelf 5 rows above mid.
            q[MID - 4] = heat::quantize(180.0);
            q[MID + 5] = heat::quantize(220.0);
            let base = (68_000.0 / 25.0) as i64 - MID as i64 + (i % 4) - 2;
            cols.push(Column { k: 1000 + i, base, q, bid: heat::quantize(12.0) });
        }
        let brief = json!({
            "price": 68_050.0,
            "flow": { "whaleVwapSession": { "buyVwap": 67_900.0, "sellVwap": 68_200.0 } },
            "confluence": {
                "keyLevels": [
                    { "kind": "liq_cluster_short", "price": 68_600.0, "distancePct": 0.8 },
                    { "kind": "liq_cluster_long", "price": 67_500.0, "distancePct": -0.8 }
                ]
            }
        });
        let ov = HeatmapOverlays::from_brief(&brief);
        assert_eq!(ov.whale_buy_vwap, Some(67_900.0));
        assert_eq!(ov.short_liq_magnet, Some(68_600.0));

        let png = render_heatmap_png("BTC", market, &cols, &ov);
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
        assert!(png.ends_with(b"IEND\xae\x42\x60\x82"));
        assert!(png.len() > 1_000, "rendered heatmap png should contain real compressed pixel data");
    }
}
