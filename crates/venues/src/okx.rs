//! OKX spot and USDT/USDC-margined perpetual swaps.
//!
//! OKX names markets `BTC-USDT` and `BTC-USDT-SWAP`; here they are
//! `okx-spot:BTCUSDT` and `okx-perp:BTCUSDT`, with the OKX name as `native`.

use std::collections::HashMap;

use serde_json::Value;

use tradoor_core::Interval;

use crate::catalog::{change, num, product, tick_decimals, tradfi_class, unique, Product};
use crate::kline::OwnedKline;
use crate::{shape, Kind, Venue, VenueError};

pub const REST: &str = "https://www.okx.com";

fn inst_type(venue: Venue) -> &'static str {
    match venue.kind() {
        Kind::Spot => "SPOT",
        Kind::Perp => "SWAP",
    }
}

pub fn instruments_url(venue: Venue) -> String {
    format!("{REST}/api/v5/public/instruments?instType={}", inst_type(venue))
}

pub fn tickers_url(venue: Venue) -> String {
    format!("{REST}/api/v5/market/tickers?instType={}", inst_type(venue))
}

fn data(body: &str) -> Result<Vec<Value>, VenueError> {
    let v: Value = serde_json::from_str(body)?;
    if v["code"] != "0" {
        return Err(VenueError::Api { code: v["code"].as_str().and_then(|c| c.parse().ok()).unwrap_or(-1), message: v["msg"].as_str().unwrap_or_default().to_string() });
    }
    v["data"].as_array().cloned().ok_or_else(|| shape("okx data"))
}

/// Bars one candle request returns at most.
pub const MAX_CANDLES: u32 = 100;

/// OKX's name for a bar length: an hour and longer as UTC days have them.
pub fn bar(interval: Interval) -> Option<&'static str> {
    Some(match interval {
        Interval::M1 => "1m",
        Interval::M5 => "5m",
        Interval::M15 => "15m",
        Interval::M30 => "30m",
        Interval::H1 => "1H",
        Interval::H2 => "2H",
        Interval::H4 => "4H",
        Interval::H6 => "6Hutc",
        Interval::H12 => "12Hutc",
        Interval::D1 => "1Dutc",
        Interval::W1 => "1Wutc",
        Interval::Mo1 => "1Mutc",
        Interval::S1 => return None,
    })
}

/// `limit` bars of `native` (`BTC-USDT-SWAP`) up to `end`, or the latest. The
/// latest come from the live table: the history one has a bar a few seconds
/// after it closes.
pub fn klines_url(native: &str, interval: Interval, end: Option<i64>, limit: u32) -> Option<String> {
    let bar = bar(interval)?;
    Some(match end {
        Some(end) => format!("{REST}/api/v5/market/history-candles?instId={native}&bar={bar}&limit={}&after={}", limit.min(MAX_CANDLES), end + 1),
        None => format!("{REST}/api/v5/market/candles?instId={native}&bar={bar}&limit={}", limit.min(MAX_CANDLES)),
    })
}

/// Rows `[ts, o, h, l, c, vol, volCcy, volCcyQuote, confirm]`, newest first;
/// returned oldest first, without a bar OKX has not confirmed (the forming one,
/// or one that closed a moment ago). A swap's `vol` is in contracts, so its
/// coins are `volCcy`.
pub fn parse_klines(venue: Venue, body: &str) -> Result<Vec<OwnedKline>, VenueError> {
    let volume = if venue.kind() == Kind::Perp { 6 } else { 5 };
    let mut out = data(body)?
        .iter()
        .filter(|row| row[8].as_str() != Some("0"))
        .map(|row| {
            let a = row.as_array().filter(|a| a.len() >= 8).ok_or_else(|| shape("okx candle row"))?;
            let s = |i: usize| a[i].as_str().map(str::to_string).ok_or_else(|| shape(format!("okx candle field {i}")));
            Ok(OwnedKline { open_time: s(0)?.parse().map_err(|_| shape("okx candle time"))?, open: s(1)?, high: s(2)?, low: s(3)?, close: s(4)?, volume: s(volume)?, quote_volume: s(7).ok(), taker_buy_volume: None, trades: None })
        })
        .collect::<Result<Vec<_>, VenueError>>()?;
    out.sort_by_key(|k| k.open_time);
    Ok(out)
}

/// Live markets, with the ticker table's last price and 24h change. A swap's
/// `volCcy24h` is in coins, a spot market's in the quote.
pub fn parse_products(venue: Venue, instruments: &str, tickers: Option<&str>) -> Result<Vec<Product>, VenueError> {
    let stats: HashMap<String, Value> = match tickers {
        Some(t) => data(t)?.into_iter().filter_map(|r| Some((r["instId"].as_str()?.to_string(), r))).collect(),
        None => HashMap::new(),
    };
    let perp = venue.kind() == Kind::Perp;
    let list = data(instruments)?
        .iter()
        .filter(|i| i["state"] == "live")
        .filter(|i| !perp || (i["ctType"] == "linear" && matches!(i["settleCcy"].as_str(), Some("USDT" | "USDC"))))
        .filter_map(|i| {
            let native = i["instId"].as_str()?;
            let (base, quote) = if perp { i["instFamily"].as_str()?.split_once('-')? } else { (i["baseCcy"].as_str()?, i["quoteCcy"].as_str()?) };
            let t = stats.get(native);
            let last = t.and_then(|t| num(t.get("last")));
            let volume = t.and_then(|t| num(t.get("volCcy24h"))).map(|v| if perp { v * last.unwrap_or(0.0) } else { v });
            let mut p = product(venue, base, quote, native, tick_decimals(i["tickSz"].as_str()), volume, last, change(t.and_then(|t| num(t.get("open24h"))), last))?;
            // 1 coins, 3 stocks and funds, 4 commodities, 5 currencies.
            let hint = match i["instCategory"].as_str() {
                Some("3") => Some("stock"),
                Some("4") => Some("commodity"),
                Some("5") => Some("forex"),
                _ => None,
            };
            p.class = hint.map(|h| tradfi_class(base, quote, h));
            Some(p)
        })
        .collect();
    Ok(unique(list))
}

#[cfg(test)]
mod tests {
    use super::*;

    // Captured 2026-09-23, trimmed.
    #[test]
    fn swaps_and_spot_are_named_by_coin_and_quote() {
        let swaps = r#"{"code":"0","data":[
            {"instId":"BTC-USDT-SWAP","ctType":"linear","ctVal":"0.01","settleCcy":"USDT","instFamily":"BTC-USDT","tickSz":"0.1","state":"live"},
            {"instId":"BTC-USD-SWAP","ctType":"inverse","ctVal":"100","settleCcy":"BTC","instFamily":"BTC-USD","tickSz":"0.1","state":"live"},
            {"instId":"NEW-USDT-SWAP","ctType":"linear","settleCcy":"USDT","instFamily":"NEW-USDT","tickSz":"0.001","state":"preopen"}],"msg":""}"#;
        let tickers = r#"{"code":"0","data":[{"instId":"BTC-USDT-SWAP","last":"86000","open24h":"85000","volCcy24h":"100"}],"msg":""}"#;
        let p = parse_products(Venue::OkxPerp, swaps, Some(tickers)).unwrap();
        assert_eq!(p.len(), 1, "inverse and pre-open swaps are left out");
        assert_eq!((p[0].market.as_str(), p[0].native.as_deref(), p[0].price_decimals), ("okx-perp:BTCUSDT", Some("BTC-USDT-SWAP"), Some(1)));
        assert_eq!(p[0].quote_volume_24h, Some(8_600_000.0), "a swap's volume is in coins");
        assert!((p[0].change_pct.unwrap() - 1.1765).abs() < 1e-3);

        let spot = r#"{"code":"0","data":[{"instId":"BTC-USDT","baseCcy":"BTC","quoteCcy":"USDT","tickSz":"0.1","state":"live"}],"msg":""}"#;
        let p = parse_products(Venue::OkxSpot, spot, None).unwrap();
        assert_eq!((p[0].market.as_str(), p[0].native.as_deref()), ("okx-spot:BTCUSDT", Some("BTC-USDT")));
        assert!(parse_products(Venue::OkxSpot, r#"{"code":"50011","msg":"Too Many Requests","data":[]}"#, None).is_err());
    }
    #[test]
    fn candles_come_back_oldest_first_with_a_swaps_coins() {
        let body = r#"{"code":"0","data":[["1796369400000","51365.7","51609.1","51305.2","51386.1","149797.16","1497.9716","77123398.32946","0"],["1796368500000","51035.9","51460.4","51035.9","51365.8","279489.54","2794.8954","143214032.69195","1"]],"msg":""}"#;
        let k = parse_klines(Venue::OkxPerp, body).unwrap();
        assert_eq!(k.iter().map(|k| k.open_time).collect::<Vec<_>>(), [1796368500000], "the unconfirmed bar is left out");
        assert_eq!((k[0].volume.as_str(), k[0].quote_volume.as_deref()), ("2794.8954", Some("143214032.69195")));
        assert_eq!(parse_klines(Venue::OkxSpot, body).unwrap()[0].volume, "279489.54");
        assert!(klines_url("BTC-USDT", Interval::M15, None, 3).unwrap().contains("/market/candles?"), "the latest from the live table");
        assert!(matches!(parse_klines(Venue::OkxSpot, r#"{"code":"51001","msg":"Instrument ID does not exist","data":[]}"#), Err(VenueError::Api { code: 51001, .. })));
        assert_eq!(klines_url("BTC-USDT-SWAP", Interval::H4, Some(99), 500).unwrap(), "https://www.okx.com/api/v5/market/history-candles?instId=BTC-USDT-SWAP&bar=4H&limit=100&after=100");
        assert_eq!(bar(Interval::S1), None);
    }

}
