//! Bitunix perpetuals, USDT and USDC margined. Bitunix names a market as this
//! app does, `BTCUSDT`; sizes are coins. Its REST answers no page, so a chart's
//! bars come through the server's relay; its socket takes a page.

use std::collections::HashMap;

use serde_json::Value;

use crate::catalog::{change, num, product, unique, Product};
use crate::{shape, Venue, VenueError};

pub const REST: &str = "https://fapi.bitunix.com";

pub fn pairs_url() -> String {
    format!("{REST}/api/v1/futures/market/trading_pairs")
}

pub fn tickers_url() -> String {
    format!("{REST}/api/v1/futures/market/tickers")
}

fn data(body: &str) -> Result<Vec<Value>, VenueError> {
    let v: Value = serde_json::from_str(body)?;
    if v["code"] != 0 {
        return Err(VenueError::Api { code: v["code"].as_i64().unwrap_or(-1), message: v["msg"].as_str().unwrap_or_default().to_string() });
    }
    v["data"].as_array().cloned().ok_or_else(|| shape("bitunix data"))
}

/// Open perpetuals in the dollar's stablecoins, with the ticker table's last
/// price, 24h change and turnover (`quoteVol`). `quotePrecision` is the price's decimals.
pub fn parse_perps(pairs: &str, tickers: Option<&str>) -> Result<Vec<Product>, VenueError> {
    let stats: HashMap<String, Value> = match tickers {
        Some(t) => data(t)?.into_iter().filter_map(|r| Some((r["symbol"].as_str()?.to_string(), r))).collect(),
        None => HashMap::new(),
    };
    let list = data(pairs)?
        .iter()
        .filter(|i| i["symbolStatus"] == "OPEN" && matches!(i["quote"].as_str(), Some("USDT" | "USDC")))
        .filter_map(|i| {
            let native = i["symbol"].as_str()?;
            let (base, quote) = (i["base"].as_str()?, i["quote"].as_str()?);
            let t = stats.get(native);
            let last = t.and_then(|t| num(t.get("lastPrice")));
            let decimals = i["quotePrecision"].as_u64().and_then(|d| u8::try_from(d).ok());
            product(Venue::BitunixPerp, base, quote, native, decimals, t.and_then(|t| num(t.get("quoteVol"))), last, change(t.and_then(|t| num(t.get("open"))), last))
        })
        .collect();
    Ok(unique(list))
}

#[cfg(test)]
mod tests {
    use super::*;

    // Captured 2026-12-02, trimmed.
    #[test]
    fn perps_keep_open_dollar_contracts() {
        let pairs = r#"{"code":0,"data":[
            {"symbol":"BTCUSDT","base":"BTC","quote":"USDT","basePrecision":4,"quotePrecision":1,"symbolStatus":"OPEN"},
            {"symbol":"BTCUSDC","base":"BTC","quote":"USDC","basePrecision":4,"quotePrecision":1,"symbolStatus":"OPEN"},
            {"symbol":"BTCUSD","base":"BTC","quote":"USD","basePrecision":0,"quotePrecision":1,"symbolStatus":"OPEN"},
            {"symbol":"NEWUSDT","base":"NEW","quote":"USDT","basePrecision":0,"quotePrecision":5,"symbolStatus":"PREVIEW"}],"msg":"Success"}"#;
        let tickers = r#"{"code":0,"data":[{"symbol":"BTCUSDT","markPrice":"59852.2","lastPrice":"59846.8","open":"60641.7","last":"59833.5","quoteVol":"2053879628.48889","baseVol":"34095.8614","high":"61294.5","low":"59480.6"}],"msg":"Success"}"#;
        let p = parse_perps(pairs, Some(tickers)).unwrap();
        assert_eq!(p.iter().map(|p| p.market.as_str()).collect::<Vec<_>>(), ["bitunix-perp:BTCUSDT", "bitunix-perp:BTCUSDC"], "the coin-margined one and the one not yet trading stay out");
        assert_eq!((p[0].native.as_deref(), p[0].price_decimals, p[0].last_price, p[0].quote_volume_24h), (None, Some(1), Some(59846.8), Some(2053879628.48889)));
        assert!((p[0].change_pct.unwrap() + 1.311).abs() < 1e-3);
        assert!(parse_perps(r#"{"code":500,"msg":"busy"}"#, None).is_err());
    }
}
