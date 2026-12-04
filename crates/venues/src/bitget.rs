//! Bitget spot and USDT-margined perpetuals. Bitget's names are already
//! `BTCUSDT`, so no native name is carried.

use std::collections::HashMap;

use serde_json::Value;

use tradoor_core::Interval;

use crate::catalog::{num, product, tradfi_class, unique, Product};
use crate::kline::OwnedKline;
use crate::{shape, Kind, Venue, VenueError};

pub const REST: &str = "https://api.bitget.com";

pub fn instruments_url(venue: Venue) -> String {
    match venue.kind() {
        Kind::Spot => format!("{REST}/api/v2/spot/public/symbols"),
        Kind::Perp => format!("{REST}/api/v2/mix/market/contracts?productType=usdt-futures"),
    }
}

pub fn tickers_url(venue: Venue) -> String {
    match venue.kind() {
        Kind::Spot => format!("{REST}/api/v2/spot/market/tickers"),
        Kind::Perp => format!("{REST}/api/v2/mix/market/tickers?productType=usdt-futures"),
    }
}

fn data(body: &str) -> Result<Vec<Value>, VenueError> {
    let v: Value = serde_json::from_str(body)?;
    if v["code"] != "00000" {
        return Err(VenueError::Api { code: v["code"].as_str().and_then(|c| c.parse().ok()).unwrap_or(-1), message: v["msg"].as_str().unwrap_or_default().to_string() });
    }
    v["data"].as_array().cloned().ok_or_else(|| shape("bitget data"))
}

/// Tradable markets. Bitget's `change24h` is a fraction.
pub fn parse_products(venue: Venue, instruments: &str, tickers: Option<&str>) -> Result<Vec<Product>, VenueError> {
    let stats: HashMap<String, Value> = match tickers {
        Some(t) => data(t)?.into_iter().filter_map(|r| Some((r["symbol"].as_str()?.to_string(), r))).collect(),
        None => HashMap::new(),
    };
    let perp = venue.kind() == Kind::Perp;
    let list = data(instruments)?
        .iter()
        .filter(|i| if perp { i["symbolStatus"] == "normal" && i["symbolType"] == "perpetual" } else { i["status"] == "online" })
        .filter_map(|i| {
            let symbol = i["symbol"].as_str()?;
            let decimals = if perp { i["pricePlace"].as_str() } else { i["pricePrecision"].as_str() }.and_then(|d| d.parse().ok());
            let t = stats.get(symbol);
            // Its stock tokens ("rSPY") report the stock's own turnover on its
            // exchange — twenty billion dollars a day — not what trades on
            // Bitget, and topped every list sorted by it. No figure beats that one.
            let stock = i["areaSymbol"] == "yes";
            let volume = t.and_then(|t| num(t.get("quoteVolume"))).filter(|_| !stock);
            let (base, quote) = (i["baseCoin"].as_str()?, i["quoteCoin"].as_str()?);
            let mut p = product(venue, base, quote, symbol, decimals, volume, t.and_then(|t| num(t.get("lastPr"))), t.and_then(|t| num(t.get("change24h"))).map(|c| c * 100.0))?;
            // Real-world assets: stocks, funds, metals. Spot's zone also holds a
            // few coins (PI, USDC/USD); its stocks are the `r…` and `pre…` tokens.
            let token = |b: &str| b.starts_with(['r', 'R']) || b.to_ascii_lowercase().starts_with("pre");
            p.class = ((stock && token(base)) || i["isRwa"] == "YES").then(|| tradfi_class(base, quote, "stock"));
            Some(p)
        })
        .collect();
    Ok(unique(list))
}

/// Bars one candle request returns at most.
pub const MAX_CANDLES: u32 = 200;

/// Bitget's name for a bar length, which spot and futures spell apart; it has no 2h.
pub fn granularity(venue: Venue, interval: Interval) -> Option<&'static str> {
    let perp = venue.kind() == Kind::Perp;
    Some(match interval {
        Interval::M1 => if perp { "1m" } else { "1min" },
        Interval::M5 => if perp { "5m" } else { "5min" },
        Interval::M15 => if perp { "15m" } else { "15min" },
        Interval::M30 => if perp { "30m" } else { "30min" },
        Interval::H1 => if perp { "1H" } else { "1h" },
        Interval::H4 => if perp { "4H" } else { "4h" },
        Interval::H6 => "6Hutc",
        Interval::H12 => "12Hutc",
        Interval::D1 => "1Dutc",
        Interval::W1 => "1Wutc",
        Interval::Mo1 => "1Mutc",
        Interval::H2 | Interval::S1 => return None,
    })
}

/// `limit` bars of `symbol` before `end`, or the latest. The latest come from
/// the live table: the history one has a bar a few seconds after it closes.
pub fn klines_url(venue: Venue, symbol: &str, interval: Interval, end: Option<i64>, limit: u32) -> Option<String> {
    let table = if end.is_some() { "history-candles" } else { "candles" };
    let path = if venue.kind() == Kind::Perp { format!("mix/market/{table}?productType=usdt-futures&") } else { format!("spot/market/{table}?") };
    let mut url = format!("{REST}/api/v2/{path}symbol={symbol}&granularity={}&limit={}", granularity(venue, interval)?, limit.min(MAX_CANDLES));
    if let Some(end) = end {
        url += &format!("&endTime={end}");
    }
    Some(url)
}

/// Rows `[ts, o, h, l, c, baseVolume, quoteVolume, …]`, returned oldest first.
pub fn parse_klines(body: &str) -> Result<Vec<OwnedKline>, VenueError> {
    let mut out = data(body)?
        .iter()
        .map(|row| {
            let a = row.as_array().filter(|a| a.len() >= 7).ok_or_else(|| shape("bitget candle row"))?;
            let s = |i: usize| a[i].as_str().map(str::to_string).ok_or_else(|| shape(format!("bitget candle field {i}")));
            Ok(OwnedKline { open_time: s(0)?.parse().map_err(|_| shape("bitget candle time"))?, open: s(1)?, high: s(2)?, low: s(3)?, close: s(4)?, volume: s(5)?, quote_volume: s(6).ok(), taker_buy_volume: None, trades: None })
        })
        .collect::<Result<Vec<_>, VenueError>>()?;
    out.sort_by_key(|k| k.open_time);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Captured 2026-09-23, trimmed.
    #[test]
    fn perpetuals_and_spot() {
        let contracts = r#"{"code":"00000","msg":"success","data":[
            {"symbol":"BTCUSDT","baseCoin":"BTC","quoteCoin":"USDT","pricePlace":"1","symbolType":"perpetual","symbolStatus":"normal"},
            {"symbol":"BTCUSDT0926","baseCoin":"BTC","quoteCoin":"USDT","pricePlace":"1","symbolType":"delivery","symbolStatus":"normal"}]}"#;
        let tickers = r#"{"code":"00000","data":[{"symbol":"BTCUSDT","lastPr":"86558.3","change24h":"0.01182","quoteVolume":"2681837768.8841"}]}"#;
        let p = parse_products(Venue::BitgetPerp, contracts, Some(tickers)).unwrap();
        assert_eq!(p.len(), 1);
        assert_eq!((p[0].market.as_str(), p[0].native.as_deref(), p[0].price_decimals), ("bitget-perp:BTCUSDT", None, Some(1)));
        assert!((p[0].change_pct.unwrap() - 1.182).abs() < 1e-9);
        let spot = r#"{"code":"00000","data":[{"symbol":"BTCUSDT","baseCoin":"BTC","quoteCoin":"USDT","pricePrecision":"2","status":"online"},{"symbol":"OLDUSDT","baseCoin":"OLD","quoteCoin":"USDT","pricePrecision":"2","status":"offline"}]}"#;
        assert_eq!(parse_products(Venue::BitgetSpot, spot, None).unwrap().len(), 1);
    }

    #[test]
    fn a_stock_token_has_no_turnover_of_its_own() {
        let spot = r#"{"code":"00000","data":[
            {"symbol":"RSPYUSDT","baseCoin":"rSPY","quoteCoin":"USDT","pricePrecision":"2","status":"online","areaSymbol":"yes"},
            {"symbol":"BTCUSDT","baseCoin":"BTC","quoteCoin":"USDT","pricePrecision":"2","status":"online","areaSymbol":"no"}]}"#;
        let tickers = r#"{"code":"00000","data":[
            {"symbol":"RSPYUSDT","lastPr":"773.17","change24h":"0.0077","quoteVolume":"20051277094.0366"},
            {"symbol":"BTCUSDT","lastPr":"82106.86","change24h":"0.01","quoteVolume":"316840328.28"}]}"#;
        let p = parse_products(Venue::BitgetSpot, spot, Some(tickers)).unwrap();
        let of = |s: &str| p.iter().find(|p| p.symbol == s).unwrap();
        assert_eq!(of("RSPYUSDT").quote_volume_24h, None, "the stock's own turnover is not Bitget's");
        assert_eq!(of("RSPYUSDT").last_price, Some(773.17));
        assert!(of("BTCUSDT").quote_volume_24h.is_some());
    }
    #[test]
    fn candles_read_with_spot_and_futures_names_apart() {
        let body = r#"{"code":"00000","msg":"success","requestTime":1796369773372,"data":[["1796368500000","51041.7","51468.3","51041.7","51374.2","815.1631","41772376.21725"],["1796367600000","51460.3","51460.3","50975.1","51041.7","2397.3053","122684795.64011"]]}"#;
        let k = parse_klines(body).unwrap();
        assert_eq!(k.iter().map(|k| k.open_time).collect::<Vec<_>>(), [1796367600000, 1796368500000]);
        assert_eq!((k[0].volume.as_str(), k[0].quote_volume.as_deref()), ("2397.3053", Some("122684795.64011")));
        assert!(matches!(parse_klines(r#"{"code":"40034","msg":"Parameter does not exist","data":null}"#), Err(VenueError::Api { code: 40034, .. })));
        assert_eq!([granularity(Venue::BitgetSpot, Interval::M15), granularity(Venue::BitgetPerp, Interval::H1), granularity(Venue::BitgetPerp, Interval::H2)], [Some("15min"), Some("1H"), None]);
        assert_eq!(klines_url(Venue::BitgetPerp, "BTCUSDT", Interval::H4, Some(5), 900).unwrap(), "https://api.bitget.com/api/v2/mix/market/history-candles?productType=usdt-futures&symbol=BTCUSDT&granularity=4H&limit=200&endTime=5");
        assert_eq!(klines_url(Venue::BitgetSpot, "BTCUSDT", Interval::H1, None, 3).unwrap(), "https://api.bitget.com/api/v2/spot/market/candles?symbol=BTCUSDT&granularity=1h&limit=3");
    }

}
