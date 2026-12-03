//! Track 2A — On-chain exchange inflows & outflows watcher (zero paid APIs):
//! - Static curated directory of verified public CEX hot/cold wallets across
//!   Bitcoin and EVM chains for Binance, Coinbase, Kraken, OKX, Bybit,
//!   Bitfinex, Gemini, Bitstamp, Robinhood, and Gate.
//! - Bitcoin watcher polling `mempool.space` (keyless, $0) via `Doh` DNS on a
//!   polite 30s cadence, detecting >= $1M CEX inflows/outflows and >= $10M
//!   unknown whale moves with UTXO change-output filtering and bounded txid dedup.
//! - EVM ERC-20 `Transfer` log watcher across Ethereum, Arbitrum, and Base
//!   using keyless public JSON-RPC failover pools via `Doh` DNS, tracking
//!   canonical USDT, USDC, WBTC, and WETH contracts with full 256-bit hex
//!   decoding and directional stablecoin vs. volatile-asset polarity.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::Mutex;
use tokio::time::sleep;
use tradoor_store::now_ms;

use crate::catalog::Catalog;
use crate::dns::Doh;
use crate::whales::WhaleEventRow;

/// Minimum USD notional for labeled CEX on-chain inflow/outflow events.
pub const MIN_CEX_FLOW_USD: f64 = 1_000_000.0;
/// Minimum USD notional for unlabeled Bitcoin whale-to-whale transfers.
pub const MIN_UNKNOWN_BTC_WHALE_USD: f64 = 10_000_000.0;
/// ERC-20 `Transfer(address,address,uint256)` keccak256 topic0.
pub const ERC20_TRANSFER_TOPIC: &str = "0xddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef";

const SATOSHIS_PER_BTC: f64 = 100_000_000.0;
const ZERO_EVM_ADDRESS: &str = "0x0000000000000000000000000000000000000000";
/// Sanity ceiling to guard against non-standard ERC-20 uint256 sentinel logs.
const MAX_PLAUSIBLE_USD: f64 = 1e14;
/// Minimum plausible Unix timestamp (seconds, ~2001) for validating RPC `blockTimestamp`.
const MIN_VALID_UNIX_SEC: i64 = 1_000_000_000;

const HTTP_TIMEOUT: Duration = Duration::from_secs(12);
const PRICE_TTL: Duration = Duration::from_secs(60);
const SEEN_CAPACITY: usize = 4_096;

const BTC_POLL_INTERVAL: Duration = Duration::from_secs(30);
const BTC_PAGE_SPACING: Duration = Duration::from_millis(60);
const BTC_BLOCK_TIME_BUDGET: Duration = Duration::from_secs(120);
const BTC_PAGE_MAX_RETRIES: u32 = 3;
const BTC_PAGE_RETRY_BASE: Duration = Duration::from_millis(500);
const BTC_MAX_BLOCKS_PER_TICK: u64 = 2;
const BTC_TXS_PER_PAGE: usize = 25;

/// Single external output accounting for >= 80% of total transaction inputs
/// when 2+ external outputs exist is treated as fresh wallet change.
const BTC_CHANGE_DOMINANCE_RATIO: f64 = 0.80;

const EVM_POLL_TIME_BUDGET: Duration = Duration::from_secs(12);
const EVM_MAX_CHUNKS_SAFETY_CAP: usize = 24;
const EVM_MAX_CATCHUP_LAG: u64 = 2_000;
const EVM_CHUNK_SPACING: Duration = Duration::from_millis(120);

const MEMPOOL_BASE: &str = "https://mempool.space/api";
const MEMPOOL_PRICES_URL: &str = "https://mempool.space/api/v1/prices";
const BINANCE_ETH_TICKER_URL: &str = "https://data-api.binance.vision/api/v3/ticker/price?symbol=ETHUSDT";
const BINANCE_BTC_TICKER_URL: &str = "https://data-api.binance.vision/api/v3/ticker/price?symbol=BTCUSDT";
const COINBASE_ETH_SPOT_URL: &str = "https://api.coinbase.com/v2/prices/ETH-USD/spot";

// ---------------------------------------------------------------- Static CEX Wallet Directory

/// Verified public Bitcoin exchange cold/hot addresses (exact Base58 or lowercase Bech32).
const BTC_CEX_WALLETS: &[(&str, &str)] = &[
    // Binance
    ("34xp4vRoCGJym3xR7yCVPFHoCNxv4Twseo", "Binance"),
    ("bc1qm34lsc65zpw79lxes69zkqmk6ee3ewf0j77s3h", "Binance"),
    ("3M219KR5vEneNb47ewrPfWyb5jQ2DjxRP6", "Binance"),
    ("3FHNBLobJnbCTFTVakh5TXmEneyf5PT61B", "Binance"),
    ("39884E3j6KZj82FK4vcCrkUvWYL5MQaS3v", "Binance"),
    ("3LYJfcfHPXYJreMsASk2jkn69LWEYKzexb", "Binance"),
    ("1NDyJtNTjmwk5xPNhjgAMu4HDHigtobu1s", "Binance"),
    // Coinbase
    ("1FzWLkAahHooV3kzTgyx6qsswXJ6sCXkSR", "Coinbase"),
    // Kraken
    ("bc1qnhmemsqfhycvp6g50v732h7wfwdt68el4ux5ttu8xwsrzngmxv0qr55aga", "Kraken"),
    ("bc1qa5aux0l2c3l99tpmd9c85770kqpksg3g6dxaw03jj6lphnwy4lqq68xfgc", "Kraken"),
    ("bc1q3gqqnn9hr0uachfk6rv3qhf3pp9z8a4z63ksc5qu0c2vvtykqd9qj3fyum", "Kraken"),
    ("bc1qplr053c80nzlqapuatfslyhmns6sfn32qzz3xkdn36jjryw8vsys8y7wlc", "Kraken"),
    ("bc1qqwf6hexnnswmj6yuhz5xyj20frtp8exv7mclck", "Kraken"),
    ("bc1q56p075cgup705urqy2w8hwggcf7h7k039afh0g", "Kraken"),
    ("14eQD1QQb8QFVG8YFwGz7skyzsvBLWLwJS", "Kraken"),
    // OKX
    ("1LnoZawVFFQihU8d8ntxLMpYheZUfyeVAK", "OKX"),
    ("1JQULE6yHr9UaitLr4wahTwJN7DaMX7W1Z", "OKX"),
    ("bc1quhruqrghgcca950rvhtrg7cpd7u8k6svpzgzmrjy8xyukacl5lkq0r8l2d", "OKX"),
    ("bc1qc3g2dx3fn9s27v92n555r2tzhkxhad2wc0wm0ahlgpmhsr325mpssz80s6", "OKX"),
    ("3KbDzhb8B5pUU7Wk1y26J8D4cxYLmxJsca", "OKX"),
    ("3A8tCFwWyHQey1npTAWYTtrjLPKLXpSpLd", "OKX"),
    // Bybit
    ("bc1q2qqqt87kh33s0er58akh7v9cwjgd83z5smh9rp", "Bybit"),
    ("bc1q9w4g79ndel72lygvwtqzem67z6uqv4yncvqjz3yn8my9swnwflxsutg4cx", "Bybit"),
    ("bc1qjysjfd9t9aspttpjqzv68k0ydpe7pvyd5vlyn37868473lell5tqkz456m", "Bybit"),
    ("1GrwDkr33gT6LuumniYjKEGjTLhsL5kmqC", "Bybit"),
    ("bc1qs5vdqkusz4v7qac8ynx0vt9jrekwuupx2fl5udp9jql3sr03z3gsr2mf0f", "Bybit"),
    // Bitfinex
    ("bc1qgdjqv0av3q56jvd82tkdjpy7gdp9ut8tlqmgrpmv24sq90ecnvqqjwvw97", "Bitfinex"),
    ("1Kr6QSydW9bFQG1mXiPNNu6WpJGmUa9i1g", "Bitfinex"),
    ("3JZq4atUahhuA9rLhXLMhhTo133J9rF97j", "Bitfinex"),
    // Gemini
    ("bc1quq29mutxkgxmjfdr7ayj3zd9ad0ld5mrhh89l2", "Gemini"),
    ("3Kzh9qAqVWQhEsfQz7zEQL1EuSx5tyNLNS", "Gemini"),
    ("3MgEAFWu1HKSnZ5ZsC8qf61ZW18xrP5pgd", "Gemini"),
    ("38UmuUqPCrFmQo4khkomQwZ4VbY2nZMJ67", "Gemini"),
    // Bitstamp
    ("3Nxwenay9Z8Lc9JBiywExpnEFiLp6Afp8v", "Bitstamp"),
    // Robinhood
    ("bc1ql49ydapnjafl5t2cp9zqpjwe6pdgmxy98859v2", "Robinhood"),
    ("bc1qprdf80adfz7aekh5nejjfrp3jksc8r929svpxk", "Robinhood"),
    ("bc1qmxcagqze2n4hr5rwflyfu35q90y22raxdgcp4p", "Robinhood"),
    ("1LQoWist8KkaUXSPKZHNvEyfrEkPHzSsCd", "Robinhood"),
    // Gate
    ("14kmvhQrWrNEHbrSKBySj4qHGjemDtS3SF", "Gate"),
    ("162bzZT2hJfv5Gm3ZmWfWfHJjCtMD6rHhw", "Gate"),
    ("1G47mSr3oANXMafVrR8UC4pzV7FEAzo3r9", "Gate"),
    ("3HroDXv8hmzKRtaSfBffRgedKpru8fgy6M", "Gate"),
    ("bc1pjkxsx5sr9g6y2psjv680l40kewhf8xpnal96k9cncxgst7806kzqwxq9n4", "Gate"),
];

/// Verified public EVM exchange hot/cold addresses (lowercase `0x`-prefixed hex).
const EVM_CEX_WALLETS: &[(&str, &str)] = &[
    // Binance
    ("0x28c6c06298d514db089934071355e5743bf21d60", "Binance"),
    ("0x21a31ee1afc51d94c2efccaa2092ad1028285549", "Binance"),
    ("0xdfd5293d8e347dfe59e90efd55b2956a1343963d", "Binance"),
    ("0xbe0eb53f46cd790cd13851d5eff43d12404d33e8", "Binance"),
    ("0x5a52e96bacdabb82fd05763e25335261b270efcb", "Binance"),
    ("0xf977814e90da44bfa03b6295a0616a897441acec", "Binance"),
    ("0xb38e8c17e38363af6ebdcb3dae12e0243582891d", "Binance"),
    // Coinbase
    ("0xa9d1e08c7793af67e9d92fe308d5697fb81d3e43", "Coinbase"),
    ("0x71660c4005ba85c37ccec55d0c4493e66fe775d3", "Coinbase"),
    ("0x503828976d22510aad0201ac7ec88293211d23da", "Coinbase"),
    ("0xb5d85cbf7cb3ee0d56b3bb207d5fc4b82f43f511", "Coinbase"),
    // Kraken
    ("0x267be1c1d684f78cb4f6a176c4911b741e4ffdc0", "Kraken"),
    ("0x2910543af39aba0cd09dbb2d50200b3e800a63d2", "Kraken"),
    ("0xf30ba13e4b04ce5dc4d254ae5fa95477800f0eb0", "Kraken"),
    ("0x8d05d9924fe935bd533a844271a1b2078eae6fcf", "Kraken"),
    // OKX
    ("0x6cc5f688a315f3dc28a7781717a9a798a59fda7b", "OKX"),
    ("0xa9ac43f5b5e38155a288d1a01d2cbc4478e14573", "OKX"),
    ("0x559432e18b281731c054cd703d4b49872be4ed53", "OKX"),
    ("0x5041ed759dd4afc3a72b8192c143f72f4724081a", "OKX"),
    ("0x03ae1a796dfe0400439211133d065bda774b9d3e", "OKX"),
    // Bybit
    ("0xf89d7b9c864f589bbf53a82105107622b35eaa40", "Bybit"),
    ("0x1db92e2eebc8e0c075a02bea49a2935bcd2dfcf4", "Bybit"),
    // Bitfinex
    ("0x77134cbc06cb00b66f4c7e623d5fdbf6777635ec", "Bitfinex"),
    ("0x742d35cc6634c0532925a3b844bc454e4438f44e", "Bitfinex"),
    ("0xc61b9bb3a7a0767e3179713f3a5c7a9aedce193c", "Bitfinex"),
    ("0x876eabf441b2ee5b5b0554fd502a8e0600950cfa", "Bitfinex"),
    ("0xe92d1a43df510f82c66382592a047d288f85226f", "Bitfinex"),
    // Gemini
    ("0xd24400ae8bfebb18ca49be86258a3c749cf46853", "Gemini"),
    ("0x61edcdf5bb737adffe5043706e7c5bb1f1a56eea", "Gemini"),
    ("0x07ee55aa48bb72dcc6e9d78256648910de513eca", "Gemini"),
    ("0xf51710015536957a01f32558402902a2d9c35d82", "Gemini"),
    ("0xafcd96e580138cfa2332c632e66308eacd45c5da", "Gemini"),
    // Bitstamp
    ("0x00bdb5699745f5b860228c8f939abf1b9ae374ed", "Bitstamp"),
    // Robinhood
    ("0x40b38765696e3d5d8d9d834d8aad4bb6e418e489", "Robinhood"),
    ("0x73af3bcf944a6559933396c1577b257e2054d935", "Robinhood"),
    // Gate
    ("0x0d0707963952f2fba59dd06f2b425ace40b492fe", "Gate"),
    ("0x1c4b70a3968436b9a0a9cf5205c787eb81bb558c", "Gate"),
    ("0xd793281182a0e3e023116004778f45c29fc14f19", "Gate"),
    ("0xc882b111a75c0c657fc507c04fbfcd2cc984f071", "Gate"),
];

fn btc_wallet_map() -> &'static HashMap<&'static str, &'static str> {
    static MAP: OnceLock<HashMap<&'static str, &'static str>> = OnceLock::new();
    MAP.get_or_init(|| BTC_CEX_WALLETS.iter().copied().collect())
}

fn evm_wallet_map() -> &'static HashMap<&'static str, &'static str> {
    static MAP: OnceLock<HashMap<&'static str, &'static str>> = OnceLock::new();
    MAP.get_or_init(|| EVM_CEX_WALLETS.iter().copied().collect())
}

/// Lookup a Bitcoin address in the curated CEX directory.
/// Base58 (`1...`/`3...`) addresses are matched case-sensitively; Bech32/Bech32m
/// (`bc1...`) addresses are matched case-insensitively per BIP-173/350.
pub fn lookup_btc_exchange(addr: &str) -> Option<&'static str> {
    let trimmed = addr.trim();
    if trimmed.is_empty() {
        return None;
    }
    let map = btc_wallet_map();
    if let Some(&ex) = map.get(trimmed) {
        return Some(ex);
    }
    if trimmed.len() >= 4 && trimmed[..3].eq_ignore_ascii_case("bc1") {
        let lower = trimmed.to_ascii_lowercase();
        return map.get(lower.as_str()).copied();
    }
    None
}

/// Lookup an EVM address (checksummed or lowercase, with or without `0x`) in the curated CEX directory.
pub fn lookup_evm_exchange(addr: &str) -> Option<&'static str> {
    let norm = normalize_evm_address(addr)?;
    evm_wallet_map().get(norm.as_str()).copied()
}

fn normalize_evm_address(addr: &str) -> Option<String> {
    let trimmed = addr.trim();
    let hex = trimmed.strip_prefix("0x").or_else(|| trimmed.strip_prefix("0X")).unwrap_or(trimmed);
    if hex.len() != 40 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut out = String::with_capacity(42);
    out.push_str("0x");
    for b in hex.bytes() {
        out.push(b.to_ascii_lowercase() as char);
    }
    Some(out)
}

// ---------------------------------------------------------------- Canonical EVM Chains & Tokens

#[derive(Clone, Copy, Debug)]
pub struct TokenSpec {
    pub address: &'static str,
    pub symbol: &'static str,
    /// Normalized base coin emitted in `WhaleEventRow.coin` (`USDT`, `USDC`, `BTC`, `ETH`).
    pub coin: &'static str,
    pub decimals: u8,
    pub is_stable: bool,
}

#[derive(Clone, Copy, Debug)]
struct EvmChainSpec {
    name: &'static str,
    rpcs: &'static [&'static str],
    tokens: &'static [TokenSpec],
    max_blocks_per_req: u64,
    /// Safety lag behind `eth_blockNumber` to avoid load-balanced RPC replicas returning
    /// "block range extends beyond current head".
    confirm_lag: u64,
    poll_interval: Duration,
    startup_delay: Duration,
}

const ETHEREUM_TOKENS: &[TokenSpec] = &[
    TokenSpec { address: "0xdac17f958d2ee523a2206206994597c13d831ec7", symbol: "USDT", coin: "USDT", decimals: 6, is_stable: true },
    TokenSpec { address: "0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48", symbol: "USDC", coin: "USDC", decimals: 6, is_stable: true },
    TokenSpec { address: "0x2260fac5e5542a773aa44fbcfedf7c193bc2c599", symbol: "WBTC", coin: "BTC", decimals: 8, is_stable: false },
    TokenSpec { address: "0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2", symbol: "WETH", coin: "ETH", decimals: 18, is_stable: false },
];

const ARBITRUM_TOKENS: &[TokenSpec] = &[
    TokenSpec { address: "0xfd086bc7cd5c481dcc9c85ebe478a1c0b69fcbb9", symbol: "USDT", coin: "USDT", decimals: 6, is_stable: true },
    TokenSpec { address: "0xaf88d065e77c8cc2239327c5edb3a432268e5831", symbol: "USDC", coin: "USDC", decimals: 6, is_stable: true },
    TokenSpec { address: "0x2f2a2543b76a4166549f7aab2e75bef0aefc5b0f", symbol: "WBTC", coin: "BTC", decimals: 8, is_stable: false },
    TokenSpec { address: "0x82af49447d8a07e3bd95bd0d56f35241523fbab1", symbol: "WETH", coin: "ETH", decimals: 18, is_stable: false },
];

const BASE_TOKENS: &[TokenSpec] = &[
    TokenSpec { address: "0xfde4c96c8593536e31f229ea8f37b2ada2699bb2", symbol: "USDT", coin: "USDT", decimals: 6, is_stable: true },
    TokenSpec { address: "0x833589fcd6edb6e08f4c7c32d4f71b54bda02913", symbol: "USDC", coin: "USDC", decimals: 6, is_stable: true },
    TokenSpec { address: "0x0555e30da8f98308edb960aa94c0db47230d2b9c", symbol: "WBTC", coin: "BTC", decimals: 8, is_stable: false },
    TokenSpec { address: "0x4200000000000000000000000000000000000006", symbol: "WETH", coin: "ETH", decimals: 18, is_stable: false },
];

const EVM_CHAINS: &[EvmChainSpec] = &[
    EvmChainSpec {
        name: "ethereum",
        rpcs: &[
            "https://ethereum-rpc.publicnode.com",
            "https://1rpc.io/eth",
            "https://eth.llamarpc.com",
        ],
        tokens: ETHEREUM_TOKENS,
        max_blocks_per_req: 20,
        confirm_lag: 2,
        poll_interval: Duration::from_secs(24),
        startup_delay: Duration::from_secs(5),
    },
    EvmChainSpec {
        name: "arbitrum",
        rpcs: &[
            "https://arbitrum-one-rpc.publicnode.com",
            "https://arb1.arbitrum.io/rpc",
        ],
        tokens: ARBITRUM_TOKENS,
        max_blocks_per_req: 150,
        confirm_lag: 8,
        poll_interval: Duration::from_secs(25),
        startup_delay: Duration::from_secs(9),
    },
    EvmChainSpec {
        name: "base",
        rpcs: &[
            "https://base-rpc.publicnode.com",
            "https://mainnet.base.org",
        ],
        tokens: BASE_TOKENS,
        max_blocks_per_req: 60,
        confirm_lag: 30,
        poll_interval: Duration::from_secs(26),
        startup_delay: Duration::from_secs(13),
    },
];

// ---------------------------------------------------------------- Bounded Dedup Ring

struct SeenRing {
    cap: usize,
    order: VecDeque<String>,
    set: HashSet<String>,
}

impl SeenRing {
    fn new(cap: usize) -> Self {
        Self {
            cap: cap.max(1),
            order: VecDeque::with_capacity(cap.min(4_096)),
            set: HashSet::with_capacity(cap.min(4_096)),
        }
    }

    fn insert(&mut self, key: String) -> bool {
        if self.set.contains(&key) {
            return false;
        }
        if self.order.len() >= self.cap {
            if let Some(oldest) = self.order.pop_front() {
                self.set.remove(&oldest);
            }
        }
        self.set.insert(key.clone());
        self.order.push_back(key);
        true
    }
}

// ---------------------------------------------------------------- Price Oracle (Catalog + Fallbacks)

#[derive(Clone, Copy, Debug, Default)]
struct SpotPrices {
    btc_usd: f64,
    eth_usd: f64,
}

impl SpotPrices {
    fn price_for_coin(&self, coin: &str) -> Option<f64> {
        let p = match coin {
            "USDT" | "USDC" => 1.0,
            "BTC" => self.btc_usd,
            "ETH" => self.eth_usd,
            _ => return None,
        };
        (p.is_finite() && p > 0.0).then_some(p)
    }
}

struct PriceOracle {
    http: reqwest::Client,
    catalog: Arc<Catalog>,
    cached: Mutex<Option<(Instant, SpotPrices)>>,
}

impl PriceOracle {
    fn new(http: reqwest::Client, catalog: Arc<Catalog>) -> Self {
        Self { http, catalog, cached: Mutex::new(None) }
    }

    async fn prices(&self) -> SpotPrices {
        {
            let guard = self.cached.lock().await;
            if let Some((at, prices)) = *guard {
                if at.elapsed() < PRICE_TTL && prices.btc_usd > 0.0 && prices.eth_usd > 0.0 {
                    return prices;
                }
            }
        }

        let mut prices = self.read_from_catalog().await;
        if prices.btc_usd <= 0.0 {
            if let Some(p) = self.fetch_btc_fallback().await {
                prices.btc_usd = p;
            }
        }
        if prices.eth_usd <= 0.0 {
            if let Some(p) = self.fetch_eth_fallback().await {
                prices.eth_usd = p;
            }
        }

        let mut guard = self.cached.lock().await;
        if let Some((_, prev)) = *guard {
            if prices.btc_usd <= 0.0 {
                prices.btc_usd = prev.btc_usd;
            }
            if prices.eth_usd <= 0.0 {
                prices.eth_usd = prev.eth_usd;
            }
        }
        if prices.btc_usd > 0.0 || prices.eth_usd > 0.0 {
            *guard = Some((Instant::now(), prices));
        }
        prices
    }

    async fn read_from_catalog(&self) -> SpotPrices {
        let wire = self.catalog.wire().await;
        extract_prices_from_catalog_wire(&wire.json)
    }

    async fn fetch_btc_fallback(&self) -> Option<f64> {
        if let Ok(resp) = self.http.get(MEMPOOL_PRICES_URL).send().await {
            if resp.status().is_success() {
                if let Ok(bytes) = resp.bytes().await {
                    if let Ok(val) = serde_json::from_slice::<Value>(&bytes) {
                        if let Some(p) = val.get("USD").and_then(Value::as_f64).filter(|v| v.is_finite() && *v > 0.0) {
                            return Some(p);
                        }
                    }
                }
            }
        }
        self.fetch_binance_ticker(BINANCE_BTC_TICKER_URL).await
    }

    async fn fetch_eth_fallback(&self) -> Option<f64> {
        if let Some(p) = self.fetch_binance_ticker(BINANCE_ETH_TICKER_URL).await {
            return Some(p);
        }
        if let Ok(resp) = self.http.get(COINBASE_ETH_SPOT_URL).send().await {
            if resp.status().is_success() {
                if let Ok(bytes) = resp.bytes().await {
                    if let Ok(val) = serde_json::from_slice::<Value>(&bytes) {
                        if let Some(p) = val
                            .pointer("/data/amount")
                            .and_then(Value::as_str)
                            .and_then(|s| s.parse::<f64>().ok())
                            .filter(|v| v.is_finite() && *v > 0.0)
                        {
                            return Some(p);
                        }
                    }
                }
            }
        }
        None
    }

    async fn fetch_binance_ticker(&self, url: &str) -> Option<f64> {
        let resp = self.http.get(url).send().await.ok()?;
        if !resp.status().is_success() {
            return None;
        }
        let bytes = resp.bytes().await.ok()?;
        let val = serde_json::from_slice::<Value>(&bytes).ok()?;
        val.get("price")
            .and_then(Value::as_str)
            .and_then(|s| s.parse::<f64>().ok())
            .filter(|v| v.is_finite() && *v > 0.0)
    }
}

fn extract_prices_from_catalog_wire(raw: &[u8]) -> SpotPrices {
    let Ok(root) = serde_json::from_slice::<Value>(raw) else {
        return SpotPrices::default();
    };
    let Some(cols) = root.get("columns").and_then(Value::as_array) else {
        return SpotPrices::default();
    };
    let col_idx = |name: &str| cols.iter().position(|c| c.as_str() == Some(name));
    let (Some(i_base), Some(i_quote), Some(i_price)) = (col_idx("base"), col_idx("quote"), col_idx("lastPrice")) else {
        return SpotPrices::default();
    };
    let i_vol = col_idx("quoteVolume24h");
    let Some(markets) = root.get("markets").and_then(Value::as_object) else {
        return SpotPrices::default();
    };

    let mut best_btc: (f64, f64) = (-1.0, 0.0); // (vol, price)
    let mut best_eth: (f64, f64) = (-1.0, 0.0);

    for rows in markets.values() {
        let Some(arr) = rows.as_array() else { continue };
        for row in arr {
            let Some(cells) = row.as_array() else { continue };
            let Some(base) = cells.get(i_base).and_then(Value::as_str) else { continue };
            if base != "BTC" && base != "ETH" {
                continue;
            }
            let Some(quote) = cells.get(i_quote).and_then(Value::as_str) else { continue };
            if !matches!(quote, "USDT" | "USD" | "USDC") {
                continue;
            }
            let Some(price) = cells.get(i_price).and_then(Value::as_f64).filter(|p| p.is_finite() && *p > 0.0) else {
                continue;
            };
            let vol = i_vol.and_then(|i| cells.get(i)).and_then(Value::as_f64).unwrap_or(0.0);
            let slot = if base == "BTC" { &mut best_btc } else { &mut best_eth };
            if vol > slot.0 {
                *slot = (vol, price);
            }
        }
    }

    SpotPrices { btc_usd: best_btc.1, eth_usd: best_eth.1 }
}

// ---------------------------------------------------------------- Formatting Helpers

fn format_grouped_int(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

fn format_qty(qty: f64) -> String {
    if !qty.is_finite() || qty <= 0.0 {
        return "0".to_string();
    }
    if qty >= 100.0 {
        format_grouped_int(qty.round() as u64)
    } else if qty >= 10.0 {
        let s = format!("{qty:.1}");
        s.strip_suffix(".0").unwrap_or(&s).to_string()
    } else {
        format!("{qty:.2}")
    }
}

fn format_usd_compact(usd: f64) -> String {
    if !usd.is_finite() || usd <= 0.0 {
        return "0".to_string();
    }
    let (scaled, suffix) = if usd >= 1e9 {
        (usd / 1e9, "B")
    } else if usd >= 1e6 {
        (usd / 1e6, "M")
    } else if usd >= 1e3 {
        (usd / 1e3, "K")
    } else {
        return format!("{:.0}", usd);
    };
    let s = if scaled >= 100.0 {
        format!("{scaled:.0}")
    } else {
        let raw = format!("{scaled:.1}");
        raw.strip_suffix(".0").unwrap_or(&raw).to_string()
    };
    format!("{s}{suffix}")
}

// ---------------------------------------------------------------- Bitcoin Parser & Classifier

#[derive(Clone, Debug, Deserialize)]
pub struct BtcTx {
    pub txid: String,
    #[serde(default)]
    pub vin: Vec<BtcVin>,
    #[serde(default)]
    pub vout: Vec<BtcVout>,
    #[serde(default)]
    pub status: Option<BtcStatus>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct BtcVin {
    #[serde(default)]
    pub is_coinbase: bool,
    #[serde(default)]
    pub prevout: Option<BtcPrevout>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct BtcPrevout {
    #[serde(default)]
    pub scriptpubkey_address: Option<String>,
    #[serde(default)]
    pub value: u64,
}

#[derive(Clone, Debug, Deserialize)]
pub struct BtcVout {
    #[serde(default)]
    pub scriptpubkey_address: Option<String>,
    #[serde(default)]
    pub value: u64,
}

#[derive(Clone, Debug, Deserialize)]
pub struct BtcStatus {
    #[serde(default)]
    pub block_time: Option<i64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum BtcAddrType {
    Bech32,
    Taproot,
    P2sh,
    P2pkh,
}

fn btc_addr_type(addr: &str) -> Option<BtcAddrType> {
    let b = addr.trim().as_bytes();
    if b.get(..4).is_some_and(|p| p.eq_ignore_ascii_case(b"bc1q")) {
        Some(BtcAddrType::Bech32)
    } else if b.get(..4).is_some_and(|p| p.eq_ignore_ascii_case(b"bc1p")) {
        Some(BtcAddrType::Taproot)
    } else if b.first() == Some(&b'3') {
        Some(BtcAddrType::P2sh)
    } else if b.first() == Some(&b'1') {
        Some(BtcAddrType::P2pkh)
    } else {
        None
    }
}

/// Clean round BTC amount: >= 0.1 BTC and an exact multiple of 0.01 BTC (1,000,000 sats).
fn is_round_btc_sats(sats: u64) -> bool {
    sats >= 10_000_000 && sats % 1_000_000 == 0
}

/// Non-round BTC amount carrying sub-0.001 BTC satoshi precision.
fn is_non_round_btc_sats(sats: u64) -> bool {
    sats % 100_000 != 0
}

/// When there are 2+ external (non-CEX, non-input-address) outputs, the single
/// largest output accounts for >= 80% of total transaction inputs, AND at least
/// one confirming change signal holds:
/// - (a) one of the smaller external outputs is a clean round BTC amount (>= 0.1 BTC,
///       multiple of 0.01 BTC) while the largest output is non-round (sub-0.001 BTC satoshis), OR
/// - (b) the largest output shares an address type prefix (`bc1q`, `bc1p`, `3`, `1`)
///       with the input address(es) while a smaller payout output has a different type,
/// treat that dominant output as fresh wallet change and exclude it from transferred volume.
/// Returns `(transferred_sats, largest_remaining_addr)`.
fn filter_external_change<'a>(
    external: &[(u64, Option<&'a str>)],
    total_input_sats: u64,
    input_addrs: &HashSet<&str>,
) -> (u64, Option<&'a str>) {
    let exclude_idx = if external.len() >= 2 && total_input_sats > 0 {
        let (max_idx, &(max_val, max_addr)) = external
            .iter()
            .enumerate()
            .max_by_key(|(_, (v, _))| *v)
            .expect("external has at least 2 outputs");
        let dominant = (max_val as f64) >= (total_input_sats as f64) * BTC_CHANGE_DOMINANCE_RATIO;
        if dominant {
            let round_payout_non_round_change = is_non_round_btc_sats(max_val)
                && external
                    .iter()
                    .enumerate()
                    .any(|(idx, &(val, _))| idx != max_idx && is_round_btc_sats(val));

            let input_types: HashSet<BtcAddrType> =
                input_addrs.iter().filter_map(|a| btc_addr_type(a)).collect();
            let same_type_change = max_addr.and_then(btc_addr_type).is_some_and(|max_ty| {
                input_types.contains(&max_ty)
                    && external.iter().enumerate().any(|(idx, &(_, addr_opt))| {
                        idx != max_idx
                            && addr_opt
                                .and_then(btc_addr_type)
                                .is_some_and(|other_ty| !input_types.contains(&other_ty))
                    })
            });

            if round_payout_non_round_change || same_type_change {
                Some(max_idx)
            } else {
                None
            }
        } else {
            None
        }
    } else {
        None
    };

    let mut total: u64 = 0;
    let mut largest: Option<(u64, &'a str)> = None;
    for (idx, &(val, addr_opt)) in external.iter().enumerate() {
        if exclude_idx == Some(idx) {
            continue;
        }
        total = total.saturating_add(val);
        if let Some(addr) = addr_opt {
            if largest.is_none_or(|(best, _)| val > best) {
                largest = Some((val, addr));
            }
        }
    }
    (total, largest.map(|(_, addr)| addr))
}

/// Classify a Bitcoin transaction into an on-chain `WhaleEventRow` if it represents:
/// - a >= `$1M` inflow to a labeled CEX (`side: "sell"`),
/// - a >= `$1M` outflow from a labeled CEX (`side: "buy"`), or
/// - a >= `$10M` non-self whale transfer (`side: "buy"`).
///
/// Coinbase transactions and CEX-to-CEX internal/shuffle transfers return `None`.
pub fn classify_btc_tx(tx: &BtcTx, btc_usd: f64, fallback_block_time_ms: i64) -> Option<WhaleEventRow> {
    if !(btc_usd.is_finite() && btc_usd > 0.0) || tx.txid.is_empty() {
        return None;
    }
    if tx.vin.is_empty() || tx.vout.is_empty() || tx.vin.iter().any(|v| v.is_coinbase) {
        return None;
    }

    let block_time_ms = tx
        .status
        .as_ref()
        .and_then(|s| s.block_time)
        .filter(|&ts| ts >= MIN_VALID_UNIX_SEC)
        .map(|ts| ts.saturating_mul(1_000))
        .unwrap_or(fallback_block_time_ms);

    let mut input_addrs: HashSet<&str> = HashSet::new();
    let mut in_cex_totals: HashMap<&'static str, (u64, &str)> = HashMap::new();
    let mut total_input_sats: u64 = 0;
    for vin in &tx.vin {
        let Some(prev) = vin.prevout.as_ref() else { continue };
        total_input_sats = total_input_sats.saturating_add(prev.value);
        let Some(addr) = prev.scriptpubkey_address.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
            continue;
        };
        input_addrs.insert(addr);
        if let Some(ex) = lookup_btc_exchange(addr) {
            let entry = in_cex_totals.entry(ex).or_insert((0, addr));
            entry.0 = entry.0.saturating_add(prev.value);
        }
    }

    // Group non-self outputs into destination CEX buckets and external non-CEX outputs.
    let mut out_cex_totals: HashMap<&'static str, (u64, &str)> = HashMap::new();
    let mut external_outputs: Vec<(u64, Option<&str>)> = Vec::new();
    let mut total_output_sats: u64 = 0;
    let mut has_explicit_self_change = false;

    for vout in &tx.vout {
        if vout.value == 0 {
            continue;
        }
        total_output_sats = total_output_sats.saturating_add(vout.value);
        let addr_opt = vout.scriptpubkey_address.as_deref().map(str::trim).filter(|s| !s.is_empty());
        if let Some(addr) = addr_opt {
            if let Some(ex) = lookup_btc_exchange(addr) {
                let entry = out_cex_totals.entry(ex).or_insert((0, addr));
                entry.0 = entry.0.saturating_add(vout.value);
                continue;
            }
            if input_addrs.contains(addr) {
                // Self-change back to an input address; exclude from transferred volume.
                has_explicit_self_change = true;
                continue;
            }
        }
        external_outputs.push((vout.value, addr_opt));
    }

    let effective_input_sats = if total_input_sats > 0 { total_input_sats } else { total_output_sats };

    // Case 1: Inputs include a labeled CEX -> outflow to external wallet, or skip internal CEX shuffle.
    // Exclude dominant fresh change outputs (>= 80% of inputs when 2+ external outputs exist)
    // so hot-wallet payouts with large unlabeled change don't falsely fire massive withdrawals.
    if let Some((&src_ex, &(_, src_addr))) = in_cex_totals.iter().max_by_key(|(_, (v, _))| *v) {
        let (outflow_sats, _) = filter_external_change(&external_outputs, effective_input_sats, &input_addrs);
        let btc_out = outflow_sats as f64 / SATOSHIS_PER_BTC;
        let usd_out = btc_out * btc_usd;
        if usd_out >= MIN_CEX_FLOW_USD && usd_out <= MAX_PLAUSIBLE_USD {
            return Some(WhaleEventRow {
                id: format!("btc:{}", tx.txid),
                at: block_time_ms,
                coin: "BTC".to_string(),
                market: "bitcoin:BTCUSD".to_string(),
                venue: "bitcoin".to_string(),
                market_kind: "onchain".to_string(),
                kind: "onchain_flow".to_string(),
                side: "buy".to_string(),
                price: btc_usd,
                end_price: None,
                qty: btc_out,
                usd: usd_out,
                prints: None,
                label: Some(format!("{} BTC ← {} (outflow)", format_qty(btc_out), src_ex)),
                wallet: Some(src_addr.to_string()),
            });
        }
        // Remaining outputs only go to same CEX or another CEX (internal consolidation / CEX-to-CEX shuffle)
        // or the non-change payout fell below MIN_CEX_FLOW_USD.
        return None;
    }

    // Case 2: Inputs are non-CEX, outputs include a labeled CEX -> exchange inflow (potential sell pressure).
    if let Some((&dst_ex, &(inflow_sats, dst_addr))) = out_cex_totals.iter().max_by_key(|(_, (v, _))| *v) {
        let btc_in = inflow_sats as f64 / SATOSHIS_PER_BTC;
        let usd_in = btc_in * btc_usd;
        if usd_in >= MIN_CEX_FLOW_USD && usd_in <= MAX_PLAUSIBLE_USD {
            return Some(WhaleEventRow {
                id: format!("btc:{}", tx.txid),
                at: block_time_ms,
                coin: "BTC".to_string(),
                market: "bitcoin:BTCUSD".to_string(),
                venue: "bitcoin".to_string(),
                market_kind: "onchain".to_string(),
                kind: "onchain_flow".to_string(),
                side: "sell".to_string(),
                price: btc_usd,
                end_price: None,
                qty: btc_in,
                usd: usd_in,
                prints: None,
                label: Some(format!("{} BTC → {} (inflow)", format_qty(btc_in), dst_ex)),
                wallet: Some(dst_addr.to_string()),
            });
        }
        return None;
    }

    // Case 3: Massive >= $10M unlabeled Bitcoin whale transfer (non-self outputs).
    // Exclude classic peel-chain change (>= 80% of inputs with 2+ external outputs),
    // and annotate single-output self-sweeps as estimated (may include change).
    let (move_sats, move_wallet) = filter_external_change(&external_outputs, effective_input_sats, &input_addrs);
    let btc_move = move_sats as f64 / SATOSHIS_PER_BTC;
    let usd_move = btc_move * btc_usd;
    if usd_move >= MIN_UNKNOWN_BTC_WHALE_USD && usd_move <= MAX_PLAUSIBLE_USD {
        let is_single_output_sweep = external_outputs.len() == 1 && !has_explicit_self_change;
        let label = if is_single_output_sweep {
            format!("{} BTC whale move (${}) · est. (incl. change)", format_qty(btc_move), format_usd_compact(usd_move))
        } else {
            format!("{} BTC whale move (${})", format_qty(btc_move), format_usd_compact(usd_move))
        };
        return Some(WhaleEventRow {
            id: format!("btc:{}", tx.txid),
            at: block_time_ms,
            coin: "BTC".to_string(),
            market: "bitcoin:BTCUSD".to_string(),
            venue: "bitcoin".to_string(),
            market_kind: "onchain".to_string(),
            kind: "onchain_flow".to_string(),
            side: "buy".to_string(),
            price: btc_usd,
            end_price: None,
            qty: btc_move,
            usd: usd_move,
            prints: None,
            label: Some(label),
            wallet: move_wallet.map(str::to_string),
        });
    }

    None
}

// ---------------------------------------------------------------- EVM Transfer Log Decoding & Classification

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EvmLog {
    pub address: String,
    #[serde(default)]
    pub topics: Vec<String>,
    #[serde(default)]
    pub data: String,
    #[serde(default)]
    pub block_number: Option<String>,
    #[serde(default)]
    pub block_timestamp: Option<String>,
    #[serde(default)]
    pub transaction_hash: Option<String>,
    #[serde(default)]
    pub log_index: Option<String>,
    #[serde(default)]
    pub removed: bool,
}

/// Parse an RPC hex integer (`0x...`) into `u64`.
pub fn parse_hex_u64(raw: &str) -> Option<u64> {
    let hex = raw.trim().strip_prefix("0x").or_else(|| raw.trim().strip_prefix("0X"))?;
    if hex.is_empty() || hex.len() > 16 {
        return None;
    }
    u64::from_str_radix(hex, 16).ok()
}

/// Extract a lowercase `0x`-prefixed 20-byte EVM address from a 32-byte ABI-encoded topic.
pub fn decode_topic_address(topic: &str) -> Option<String> {
    let hex = topic.trim().strip_prefix("0x").or_else(|| topic.trim().strip_prefix("0X"))?;
    if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let addr_hex = &hex[24..64];
    let mut out = String::with_capacity(42);
    out.push_str("0x");
    for b in addr_hex.bytes() {
        out.push(b.to_ascii_lowercase() as char);
    }
    Some(out)
}

/// Decode a hex-encoded ERC-20 `uint256` value (up to 64 hex nibbles) and scale by `10^-decimals`.
pub fn decode_hex_u256_scaled(hex_data: &str, decimals: u8) -> Option<f64> {
    let trimmed = hex_data.trim();
    let hex = trimmed.strip_prefix("0x").or_else(|| trimmed.strip_prefix("0X")).unwrap_or(trimmed);
    if hex.is_empty() || hex.len() > 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }

    let (hi, lo) = if hex.len() <= 32 {
        (0u128, u128::from_str_radix(hex, 16).ok()?)
    } else {
        let split = hex.len() - 32;
        let hi = u128::from_str_radix(&hex[..split], 16).ok()?;
        let lo = u128::from_str_radix(&hex[split..], 16).ok()?;
        (hi, lo)
    };

    if hi == 0 {
        if decimals == 0 {
            return Some(lo as f64);
        }
        if decimals <= 38 {
            let scale = 10u128.pow(u32::from(decimals));
            let whole = (lo / scale) as f64;
            let frac = (lo % scale) as f64 / (scale as f64);
            let out = whole + frac;
            return out.is_finite().then_some(out);
        }
    }

    let raw = (hi as f64) * 2f64.powi(128) + (lo as f64);
    let scaled = raw / 10f64.powi(i32::from(decimals));
    scaled.is_finite().then_some(scaled)
}

/// Extract a valid millisecond block timestamp from an `EvmLog` when the RPC populates `blockTimestamp`.
fn log_block_timestamp_ms(log: &EvmLog) -> Option<i64> {
    let raw = log.block_timestamp.as_deref()?;
    let secs = parse_hex_u64(raw)? as i64;
    (secs >= MIN_VALID_UNIX_SEC).then(|| secs.saturating_mul(1_000))
}

/// Decode and classify an ERC-20 `Transfer` log on `chain_name` against `tokens` and the CEX wallet directory.
///
/// Polarity rules:
/// - `USDT`/`USDC` → CEX inflow => `side: "buy"` (`+$42M USDT → Binance (inflow)`)
/// - `USDT`/`USDC` ← CEX outflow => `side: "sell"` (`$25M USDC ← Coinbase (outflow)`)
/// - `WBTC`/`WETH` → CEX inflow => `side: "sell"` (`450 WBTC → Binance (inflow)`)
/// - `WBTC`/`WETH` ← CEX outflow => `side: "buy"` (`4,500 WETH ← Kraken (outflow)`)
///
/// Internal same-exchange and CEX-to-CEX transfers are skipped (`None`).
pub fn classify_evm_transfer(
    chain_name: &str,
    tokens: &[TokenSpec],
    log: &EvmLog,
    unit_price_usd: impl Fn(&str) -> Option<f64>,
    block_timestamp_ms: i64,
) -> Option<WhaleEventRow> {
    if log.removed || log.topics.len() < 3 {
        return None;
    }
    if !log.topics[0].trim().eq_ignore_ascii_case(ERC20_TRANSFER_TOPIC) {
        return None;
    }

    let contract = normalize_evm_address(&log.address)?;
    let token = tokens.iter().find(|t| t.address == contract)?;
    let from = decode_topic_address(&log.topics[1])?;
    let to = decode_topic_address(&log.topics[2])?;

    let from_cex = lookup_evm_exchange(&from);
    let to_cex = lookup_evm_exchange(&to);

    // Must match a labeled CEX on exactly one side; skip non-CEX moves and CEX-to-CEX transfers.
    let (is_inflow, exchange, wallet) = match (from_cex, to_cex) {
        (None, Some(ex)) => {
            let w = if from != ZERO_EVM_ADDRESS { from } else { to };
            (true, ex, w)
        }
        (Some(ex), None) => {
            let w = if to != ZERO_EVM_ADDRESS { to } else { from };
            (false, ex, w)
        }
        _ => return None,
    };

    let qty = decode_hex_u256_scaled(&log.data, token.decimals)?;
    if !(qty.is_finite() && qty > 0.0) {
        return None;
    }
    let price = unit_price_usd(token.coin)?;
    if !(price.is_finite() && price > 0.0) {
        return None;
    }
    let usd = qty * price;
    if !(usd.is_finite() && usd >= MIN_CEX_FLOW_USD && usd <= MAX_PLAUSIBLE_USD) {
        return None;
    }

    let tx_hash = log.transaction_hash.as_deref()?.trim().to_ascii_lowercase();
    if tx_hash.is_empty() {
        return None;
    }
    let log_index = log.log_index.as_deref().and_then(parse_hex_u64).unwrap_or(0);

    let (side, label) = if token.is_stable {
        if is_inflow {
            ("buy", format!("+${} {} → {} (inflow)", format_usd_compact(usd), token.symbol, exchange))
        } else {
            ("sell", format!("${} {} ← {} (outflow)", format_usd_compact(usd), token.symbol, exchange))
        }
    } else if is_inflow {
        ("sell", format!("{} {} → {} (inflow)", format_qty(qty), token.symbol, exchange))
    } else {
        ("buy", format!("{} {} ← {} (outflow)", format_qty(qty), token.symbol, exchange))
    };

    let at = log_block_timestamp_ms(log).unwrap_or(block_timestamp_ms);

    Some(WhaleEventRow {
        id: format!("evm:{chain_name}:{tx_hash}:{log_index}"),
        at,
        coin: token.coin.to_string(),
        market: format!("{chain_name}:{}USD", token.coin),
        venue: chain_name.to_string(),
        market_kind: "onchain".to_string(),
        kind: "onchain_flow".to_string(),
        side: side.to_string(),
        price,
        end_price: None,
        qty,
        usd,
        prints: None,
        label: Some(label),
        wallet: Some(wallet),
    })
}

// ---------------------------------------------------------------- Public Entrypoint & Background Loops

/// Start the Track 2A on-chain exchange flow watchers (Bitcoin via `mempool.space` +
/// Ethereum/Arbitrum/Base ERC-20 `Transfer` logs via free public JSON-RPC failover pools).
pub fn start(doh: Arc<Doh>, catalog: Arc<Catalog>, emit: Arc<dyn Fn(WhaleEventRow) + Send + Sync>) {
    let http = match reqwest::Client::builder()
        .dns_resolver(doh.resolver())
        .user_agent(concat!("tradoor/", env!("CARGO_PKG_VERSION")))
        .timeout(HTTP_TIMEOUT)
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(error = %e, "failed to build on-chain watcher HTTP client");
            return;
        }
    };

    let oracle = Arc::new(PriceOracle::new(http.clone(), catalog));

    tokio::spawn(btc_watcher_loop(http.clone(), oracle.clone(), emit.clone()));
    for &chain in EVM_CHAINS {
        tokio::spawn(evm_watcher_loop(chain, http.clone(), oracle.clone(), emit.clone()));
    }
    tracing::info!("on-chain whale watchers started (bitcoin, ethereum, arbitrum, base)");
}

// ---------------------------------------------------------------- Bitcoin Mempool.space Poller

async fn btc_watcher_loop(
    http: reqwest::Client,
    oracle: Arc<PriceOracle>,
    emit: Arc<dyn Fn(WhaleEventRow) + Send + Sync>,
) {
    sleep(Duration::from_secs(3)).await;
    let mut last_height: Option<u64> = None;
    let mut seen = SeenRing::new(SEEN_CAPACITY);
    let mut consecutive_errors = 0u32;

    loop {
        match poll_btc_once(&http, &oracle, &emit, &mut last_height, &mut seen).await {
            Ok(()) => {
                consecutive_errors = 0;
                sleep(BTC_POLL_INTERVAL).await;
            }
            Err(e) => {
                consecutive_errors = consecutive_errors.saturating_add(1);
                let backoff = Duration::from_secs((30u64 * u64::from(consecutive_errors.min(4))).min(120));
                tracing::debug!(error = %e, backoff_secs = backoff.as_secs(), "btc mempool.space poll failed");
                sleep(backoff).await;
            }
        }
    }
}

#[derive(Debug)]
enum BtcPageFetch {
    Txs(Vec<BtcTx>),
    NotFound,
}

#[derive(Debug)]
enum BtcPageError {
    RateLimited(String),
    Transient(String),
}

impl std::fmt::Display for BtcPageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::RateLimited(msg) | Self::Transient(msg) => f.write_str(msg),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct BtcBlockScanStats {
    pages: usize,
    txs_scanned: usize,
    events_emitted: usize,
    budget_exhausted: bool,
}

async fn scan_btc_block_pages<F, Fut>(
    height: u64,
    btc_usd: f64,
    fallback_ms: i64,
    spacing: Duration,
    time_budget: Duration,
    max_retries: u32,
    retry_base: Duration,
    seen: &mut SeenRing,
    emit: &(dyn Fn(WhaleEventRow) + Sync),
    mut fetch_page: F,
) -> anyhow::Result<BtcBlockScanStats>
where
    F: FnMut(usize) -> Fut,
    Fut: std::future::Future<Output = Result<BtcPageFetch, BtcPageError>>,
{
    let started = Instant::now();
    let mut offset: usize = 0;
    let mut stats = BtcBlockScanStats::default();
    let attempts_allowed = max_retries.max(1);

    loop {
        if started.elapsed() >= time_budget {
            stats.budget_exhausted = true;
            tracing::warn!(
                height,
                pages = stats.pages,
                txs_scanned = stats.txs_scanned,
                events_emitted = stats.events_emitted,
                elapsed_ms = started.elapsed().as_millis() as u64,
                "BTC block scan hit time budget; stopping early"
            );
            break;
        }
        if stats.pages > 0 && !spacing.is_zero() {
            let remaining = time_budget.saturating_sub(started.elapsed());
            sleep(spacing.min(remaining)).await;
            if started.elapsed() >= time_budget {
                stats.budget_exhausted = true;
                break;
            }
        }

        let mut page_res: Option<BtcPageFetch> = None;
        let mut last_err: Option<BtcPageError> = None;
        for attempt in 0..attempts_allowed {
            if attempt > 0 {
                let delay = match &last_err {
                    Some(BtcPageError::RateLimited(_)) => retry_base.saturating_mul(4 * attempt),
                    _ => retry_base.saturating_mul(attempt),
                };
                let remaining = time_budget.saturating_sub(started.elapsed());
                if remaining.is_zero() {
                    stats.budget_exhausted = true;
                    break;
                }
                sleep(delay.min(remaining)).await;
                if started.elapsed() >= time_budget {
                    stats.budget_exhausted = true;
                    break;
                }
            }

            match fetch_page(offset).await {
                Ok(res) => {
                    page_res = Some(res);
                    break;
                }
                Err(err) => {
                    tracing::debug!(
                        height,
                        offset,
                        attempt = attempt + 1,
                        max_attempts = attempts_allowed,
                        error = %err,
                        "BTC block page fetch failed"
                    );
                    last_err = Some(err);
                }
            }
        }

        if stats.budget_exhausted {
            tracing::warn!(
                height,
                offset,
                pages = stats.pages,
                txs_scanned = stats.txs_scanned,
                events_emitted = stats.events_emitted,
                "BTC block scan time budget exhausted during page retries"
            );
            break;
        }

        let Some(outcome) = page_res else {
            let err_msg = last_err.map_or_else(|| "unknown page error".to_string(), |e| e.to_string());
            anyhow::bail!(
                "BTC block {height} failed at offset {offset} after {attempts_allowed} attempts (txs_scanned={}): {err_msg}",
                stats.txs_scanned
            );
        };

        match outcome {
            BtcPageFetch::NotFound => break,
            BtcPageFetch::Txs(txs) => {
                let count = txs.len();
                stats.pages += 1;
                stats.txs_scanned += count;
                for tx in &txs {
                    if let Some(ev) = classify_btc_tx(tx, btc_usd, fallback_ms) {
                        if seen.insert(ev.id.clone()) {
                            emit(ev);
                            stats.events_emitted += 1;
                        }
                    }
                }
                if count < BTC_TXS_PER_PAGE {
                    break;
                }
                let Some(next_offset) = offset.checked_add(BTC_TXS_PER_PAGE) else {
                    break;
                };
                offset = next_offset;
            }
        }
    }

    Ok(stats)
}

async fn fetch_btc_block_page(http: &reqwest::Client, hash: &str, offset: usize) -> Result<BtcPageFetch, BtcPageError> {
    let url = format!("{MEMPOOL_BASE}/block/{hash}/txs/{offset}");
    let resp = http
        .get(&url)
        .send()
        .await
        .map_err(|e| BtcPageError::Transient(format!("request {url}: {e}")))?;
    let status = resp.status();
    if status.as_u16() == 404 {
        return Ok(BtcPageFetch::NotFound);
    }
    if status.as_u16() == 429 {
        return Err(BtcPageError::RateLimited(format!("mempool.space returned HTTP 429 for {url}")));
    }
    if !status.is_success() {
        return Err(BtcPageError::Transient(format!("mempool.space returned HTTP {status} for {url}")));
    }
    let body = resp
        .bytes()
        .await
        .map_err(|e| BtcPageError::Transient(format!("reading {url}: {e}")))?;
    let txs: Vec<BtcTx> = serde_json::from_slice(&body)
        .map_err(|e| BtcPageError::Transient(format!("parsing {url}: {e}")))?;
    Ok(BtcPageFetch::Txs(txs))
}

async fn poll_btc_once(
    http: &reqwest::Client,
    oracle: &PriceOracle,
    emit: &Arc<dyn Fn(WhaleEventRow) + Send + Sync>,
    last_height: &mut Option<u64>,
    seen: &mut SeenRing,
) -> anyhow::Result<()> {
    let tip_text = http_get_text(http, &format!("{MEMPOOL_BASE}/blocks/tip/height")).await?;
    let tip: u64 = tip_text.trim().parse().map_err(|e| anyhow::anyhow!("bad BTC tip height {tip_text:?}: {e}"))?;

    let start_height = match *last_height {
        None => tip,
        Some(prev) if tip <= prev => return Ok(()),
        Some(prev) => (prev + 1).max(tip.saturating_sub(BTC_MAX_BLOCKS_PER_TICK - 1)),
    };

    let prices = oracle.prices().await;
    if !(prices.btc_usd.is_finite() && prices.btc_usd > 0.0) {
        tracing::debug!("skipping BTC block scan: BTC/USD price unavailable");
        return Ok(());
    }

    for h in start_height..=tip {
        let hash = http_get_text(http, &format!("{MEMPOOL_BASE}/block-height/{h}")).await?;
        let hash = hash.trim().to_string();
        if hash.len() != 64 {
            anyhow::bail!("unexpected BTC block hash for height {h}: {hash:?}");
        }

        let fallback_ms = now_ms();
        let stats = scan_btc_block_pages(
            h,
            prices.btc_usd,
            fallback_ms,
            BTC_PAGE_SPACING,
            BTC_BLOCK_TIME_BUDGET,
            BTC_PAGE_MAX_RETRIES,
            BTC_PAGE_RETRY_BASE,
            seen,
            emit.as_ref(),
            |offset| fetch_btc_block_page(http, &hash, offset),
        )
        .await?;

        tracing::info!(
            height = h,
            pages = stats.pages,
            txs_scanned = stats.txs_scanned,
            events_emitted = stats.events_emitted,
            budget_exhausted = stats.budget_exhausted,
            "scanned BTC block"
        );
        *last_height = Some(h);
    }

    Ok(())
}

async fn http_get_text(http: &reqwest::Client, url: &str) -> anyhow::Result<String> {
    let resp = http.get(url).send().await?;
    let status = resp.status();
    let text = resp.text().await?;
    if !status.is_success() {
        anyhow::bail!("GET {url} returned {status}: {}", text.chars().take(160).collect::<String>());
    }
    Ok(text)
}

// ---------------------------------------------------------------- EVM Public JSON-RPC Failover Poller

struct RpcPool {
    chain: &'static str,
    urls: &'static [&'static str],
    cursor: usize,
}

impl RpcPool {
    fn new(chain: &'static str, urls: &'static [&'static str]) -> Self {
        Self { chain, urls, cursor: 0 }
    }

    async fn call(&mut self, http: &reqwest::Client, method: &str, params: Value) -> anyhow::Result<Value> {
        let payload = serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": method,
            "params": params,
        }))?;

        let mut last_err = String::new();
        for step in 0..self.urls.len() {
            let idx = (self.cursor + step) % self.urls.len();
            let url = self.urls[idx];
            match rpc_post(http, url, &payload).await {
                Ok(result) => {
                    self.cursor = idx;
                    return Ok(result);
                }
                Err(e) => {
                    last_err = format!("{url}: {e}");
                }
            }
        }
        self.cursor = (self.cursor + 1) % self.urls.len();
        anyhow::bail!("all {} RPC endpoints failed for {method} ({last_err})", self.chain)
    }
}

async fn rpc_post(http: &reqwest::Client, url: &str, payload: &[u8]) -> anyhow::Result<Value> {
    let resp = http
        .post(url)
        .header("content-type", "application/json")
        .body(payload.to_vec())
        .send()
        .await?;
    let status = resp.status();
    let bytes = resp.bytes().await?;
    if !status.is_success() {
        let snippet = String::from_utf8_lossy(&bytes);
        anyhow::bail!("HTTP {status}: {}", snippet.chars().take(160).collect::<String>());
    }
    let parsed: Value = serde_json::from_slice(&bytes)?;
    if let Some(err) = parsed.get("error").filter(|v| !v.is_null()) {
        anyhow::bail!("RPC error: {err}");
    }
    parsed.get("result").cloned().ok_or_else(|| anyhow::anyhow!("missing JSON-RPC result"))
}

/// Compute the inclusive starting block for the next EVM log scan.
/// Returns `None` when `safe_tip` has not advanced past `last_block`.
/// Never skips blocks unless cold-starting (`last_block == None`) or
/// lagging by more than `EVM_MAX_CATCHUP_LAG` (2,000) blocks.
fn plan_evm_start_block(
    last_block: Option<u64>,
    safe_tip: u64,
    max_blocks_per_req: u64,
) -> Option<(u64, bool)> {
    let max_req = max_blocks_per_req.max(1);
    match last_block {
        None => {
            let start = safe_tip.saturating_sub(max_req.min(4).saturating_sub(1));
            Some((start, false))
        }
        Some(prev) if safe_tip <= prev => None,
        Some(prev) => {
            let lag = safe_tip - prev;
            if lag > EVM_MAX_CATCHUP_LAG {
                let start = safe_tip.saturating_sub(max_req.saturating_sub(1));
                Some((start, true))
            } else {
                Some((prev + 1, false))
            }
        }
    }
}

fn is_range_limit_error(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    (lower.contains("range")
        && (lower.contains("block")
            || lower.contains("limit")
            || lower.contains("exceed")
            || lower.contains("max")
            || lower.contains("large")
            || lower.contains("wide")
            || lower.contains("too")))
        || lower.contains("response size exceeded")
        || lower.contains("query returned more")
        || lower.contains("too many results")
        || lower.contains("log limit")
        || lower.contains("logs matched")
        || lower.contains("exceed maximum")
        || lower.contains("exceeds max")
        || lower.contains("limit exceeded")
        || lower.contains("payload too large")
        || lower.contains("http 413")
        || lower.contains("-32005")
}

trait EvmLogFetcher {
    fn get_logs(
        &mut self,
        from_block: u64,
        to_block: u64,
    ) -> impl std::future::Future<Output = anyhow::Result<Vec<EvmLog>>>;
}

struct RpcLogFetcher<'a> {
    http: &'a reqwest::Client,
    rpcs: &'a mut RpcPool,
    addresses: &'a [&'static str],
}

impl EvmLogFetcher for RpcLogFetcher<'_> {
    async fn get_logs(&mut self, from_block: u64, to_block: u64) -> anyhow::Result<Vec<EvmLog>> {
        let filter = json!([{
            "fromBlock": format!("0x{from_block:x}"),
            "toBlock": format!("0x{to_block:x}"),
            "address": self.addresses,
            "topics": [ERC20_TRANSFER_TOPIC],
        }]);
        let logs_val = self.rpcs.call(self.http, "eth_getLogs", filter).await?;
        let parsed: Vec<EvmLog> = serde_json::from_value(logs_val)?;
        Ok(parsed)
    }
}

async fn fetch_evm_log_chunks<F: EvmLogFetcher>(
    chain_name: &'static str,
    safe_tip: u64,
    max_blocks_per_req: u64,
    time_budget: Duration,
    max_chunks_cap: usize,
    chunk_spacing: Duration,
    last_block: &mut Option<u64>,
    active_chunk_size: &mut u64,
    fetcher: &mut F,
) -> anyhow::Result<Vec<EvmLog>> {
    let Some((mut next_from, skipped)) = plan_evm_start_block(*last_block, safe_tip, max_blocks_per_req) else {
        return Ok(Vec::new());
    };
    if skipped {
        tracing::warn!(
            chain = chain_name,
            prev_block = last_block.unwrap_or(0),
            safe_tip,
            resume_from = next_from,
            "EVM watcher fell more than {EVM_MAX_CATCHUP_LAG} blocks behind; skipping forward"
        );
    }

    let started = Instant::now();
    let max_req = max_blocks_per_req.max(1);
    let mut span = (*active_chunk_size).clamp(1, max_req);
    let mut all_logs = Vec::new();
    let mut chunks_done = 0usize;
    let mut hit_range_limit = false;

    while next_from <= safe_tip && chunks_done < max_chunks_cap {
        if chunks_done > 0 {
            if started.elapsed() >= time_budget {
                break;
            }
            if !chunk_spacing.is_zero() {
                let remaining = time_budget.saturating_sub(started.elapsed());
                if remaining.is_zero() {
                    break;
                }
                sleep(chunk_spacing.min(remaining)).await;
                if started.elapsed() >= time_budget {
                    break;
                }
            }
        }

        let (chunk_to, chunk_logs) = loop {
            let to_block = safe_tip.min(next_from.saturating_add(span - 1));
            match fetcher.get_logs(next_from, to_block).await {
                Ok(logs) => break (to_block, logs),
                Err(err) => {
                    let err_text = err.to_string();
                    if span > 1 && to_block > next_from && is_range_limit_error(&err_text) {
                        let attempted = to_block - next_from + 1;
                        span = (attempted / 2).max(1);
                        *active_chunk_size = span;
                        hit_range_limit = true;
                        tracing::debug!(
                            chain = chain_name,
                            from = next_from,
                            attempted_span = attempted,
                            new_span = span,
                            error = %err,
                            "EVM eth_getLogs range rejected; halving chunk size"
                        );
                        if chunks_done > 0 && started.elapsed() >= time_budget {
                            return Ok(all_logs);
                        }
                        continue;
                    }
                    if chunks_done > 0 {
                        tracing::debug!(
                            chain = chain_name,
                            chunks_done,
                            last_block = last_block.unwrap_or(0),
                            safe_tip,
                            error = %err,
                            "EVM catch-up chunk failed after partial progress"
                        );
                        return Ok(all_logs);
                    }
                    return Err(err);
                }
            }
        };

        all_logs.extend(chunk_logs);
        *last_block = Some(chunk_to);
        next_from = chunk_to.saturating_add(1);
        chunks_done += 1;
    }

    // Gently recover chunk size back toward `max_blocks_per_req` after a clean poll.
    if !hit_range_limit && chunks_done > 0 && *active_chunk_size < max_req {
        let grown = (*active_chunk_size).saturating_add((*active_chunk_size / 2).max(1)).min(max_req);
        *active_chunk_size = grown;
    }

    Ok(all_logs)
}

async fn evm_watcher_loop(
    chain: EvmChainSpec,
    http: reqwest::Client,
    oracle: Arc<PriceOracle>,
    emit: Arc<dyn Fn(WhaleEventRow) + Send + Sync>,
) {
    sleep(chain.startup_delay).await;
    let mut rpcs = RpcPool::new(chain.name, chain.rpcs);
    let mut last_block: Option<u64> = None;
    let mut active_chunk_size = chain.max_blocks_per_req.max(1);
    let mut seen = SeenRing::new(SEEN_CAPACITY);
    let mut consecutive_errors = 0u32;

    loop {
        match poll_evm_once(
            chain,
            &http,
            &mut rpcs,
            &oracle,
            &emit,
            &mut last_block,
            &mut active_chunk_size,
            &mut seen,
        )
        .await
        {
            Ok(()) => {
                consecutive_errors = 0;
                sleep(chain.poll_interval).await;
            }
            Err(e) => {
                consecutive_errors = consecutive_errors.saturating_add(1);
                let backoff = Duration::from_secs(
                    chain.poll_interval.as_secs().saturating_mul(u64::from(consecutive_errors.min(4))).min(120),
                );
                tracing::debug!(chain = chain.name, error = %e, backoff_secs = backoff.as_secs(), "evm on-chain poll failed");
                sleep(backoff).await;
            }
        }
    }
}

async fn poll_evm_once(
    chain: EvmChainSpec,
    http: &reqwest::Client,
    rpcs: &mut RpcPool,
    oracle: &PriceOracle,
    emit: &Arc<dyn Fn(WhaleEventRow) + Send + Sync>,
    last_block: &mut Option<u64>,
    active_chunk_size: &mut u64,
    seen: &mut SeenRing,
) -> anyhow::Result<()> {
    let tip_val = rpcs.call(http, "eth_blockNumber", json!([])).await?;
    let tip_hex = tip_val.as_str().ok_or_else(|| anyhow::anyhow!("eth_blockNumber not a string"))?;
    let tip = parse_hex_u64(tip_hex).ok_or_else(|| anyhow::anyhow!("invalid eth_blockNumber {tip_hex:?}"))?;
    let safe_tip = tip.saturating_sub(chain.confirm_lag);

    let addresses: Vec<&'static str> = chain.tokens.iter().map(|t| t.address).collect();
    let logs = {
        let mut fetcher = RpcLogFetcher {
            http,
            rpcs,
            addresses: &addresses,
        };
        fetch_evm_log_chunks(
            chain.name,
            safe_tip,
            chain.max_blocks_per_req,
            EVM_POLL_TIME_BUDGET,
            EVM_MAX_CHUNKS_SAFETY_CAP,
            EVM_CHUNK_SPACING,
            last_block,
            active_chunk_size,
            &mut fetcher,
        )
        .await?
    };

    if logs.is_empty() {
        return Ok(());
    }

    let prices = oracle.prices().await;
    let fallback_now = now_ms();
    let mut block_ts_cache: HashMap<u64, i64> = HashMap::new();

    for log in &logs {
        // Quick classify first using inline blockTimestamp or placeholder, then resolve missing blockTimestamp lazily.
        let Some(mut ev) = classify_evm_transfer(chain.name, chain.tokens, log, |coin| prices.price_for_coin(coin), fallback_now)
        else {
            continue;
        };

        if log_block_timestamp_ms(log).is_none() {
            if let Some(bn) = log.block_number.as_deref().and_then(parse_hex_u64) {
                let ts_ms = if let Some(&cached) = block_ts_cache.get(&bn) {
                    cached
                } else {
                    let resolved = fetch_block_timestamp_ms(http, rpcs, bn).await.unwrap_or(fallback_now);
                    block_ts_cache.insert(bn, resolved);
                    resolved
                };
                ev.at = ts_ms;
            }
        }

        if seen.insert(ev.id.clone()) {
            emit(ev);
        }
    }

    Ok(())
}

async fn fetch_block_timestamp_ms(http: &reqwest::Client, rpcs: &mut RpcPool, block_num: u64) -> Option<i64> {
    let val = rpcs.call(http, "eth_getBlockByNumber", json!([format!("0x{block_num:x}"), false])).await.ok()?;
    let ts_hex = val.get("timestamp")?.as_str()?;
    let secs = parse_hex_u64(ts_hex)? as i64;
    (secs >= MIN_VALID_UNIX_SEC).then(|| secs.saturating_mul(1_000))
}

// ---------------------------------------------------------------- Unit Tests

#[cfg(test)]
mod tests {
    use super::*;

    fn pad_topic_addr(addr: &str) -> String {
        let hex = addr.strip_prefix("0x").unwrap_or(addr);
        format!("0x000000000000000000000000{}", hex.to_ascii_lowercase())
    }

    fn u128_to_data_hex(val: u128) -> String {
        format!("0x{val:064x}")
    }

    #[test]
    fn cex_wallet_lookup_covers_all_ten_exchanges_btc_and_evm() {
        // Bitcoin lookups (all 10 exchanges + bech32 case-insensitivity)
        assert_eq!(lookup_btc_exchange("34xp4vRoCGJym3xR7yCVPFHoCNxv4Twseo"), Some("Binance"));
        assert_eq!(lookup_btc_exchange("BC1QM34LSC65ZPW79LXES69ZKQMK6EE3EWF0J77S3H"), Some("Binance"));
        assert_eq!(lookup_btc_exchange("1FzWLkAahHooV3kzTgyx6qsswXJ6sCXkSR"), Some("Coinbase"));
        assert_eq!(lookup_btc_exchange("bc1qnhmemsqfhycvp6g50v732h7wfwdt68el4ux5ttu8xwsrzngmxv0qr55aga"), Some("Kraken"));
        assert_eq!(lookup_btc_exchange("1LnoZawVFFQihU8d8ntxLMpYheZUfyeVAK"), Some("OKX"));
        assert_eq!(lookup_btc_exchange("bc1q2qqqt87kh33s0er58akh7v9cwjgd83z5smh9rp"), Some("Bybit"));
        assert_eq!(lookup_btc_exchange("bc1qgdjqv0av3q56jvd82tkdjpy7gdp9ut8tlqmgrpmv24sq90ecnvqqjwvw97"), Some("Bitfinex"));
        assert_eq!(lookup_btc_exchange("3Kzh9qAqVWQhEsfQz7zEQL1EuSx5tyNLNS"), Some("Gemini"));
        assert_eq!(lookup_btc_exchange("3Nxwenay9Z8Lc9JBiywExpnEFiLp6Afp8v"), Some("Bitstamp"));
        assert_eq!(lookup_btc_exchange("bc1ql49ydapnjafl5t2cp9zqpjwe6pdgmxy98859v2"), Some("Robinhood"));
        assert_eq!(lookup_btc_exchange("14kmvhQrWrNEHbrSKBySj4qHGjemDtS3SF"), Some("Gate"));
        assert_eq!(lookup_btc_exchange("bc1qunknownaddress00000000000000000000000000"), None);

        // EVM lookups (all 10 exchanges + mixed checksummed hex)
        assert_eq!(lookup_evm_exchange("0x28C6c06298d514Db089934071355E5743bf21d60"), Some("Binance"));
        assert_eq!(lookup_evm_exchange("0xa9D1e08C7793af67e9d92fe308d5697fb81d3e43"), Some("Coinbase"));
        assert_eq!(lookup_evm_exchange("0x267be1c1d684f78cb4f6a176c4911b741e4ffdc0"), Some("Kraken"));
        assert_eq!(lookup_evm_exchange("0x6cc5f688a315f3dc28a7781717a9a798a59fda7b"), Some("OKX"));
        assert_eq!(lookup_evm_exchange("0xf89d7b9c864f589bbF53a82105107622B35EaA40"), Some("Bybit"));
        assert_eq!(lookup_evm_exchange("0x742d35Cc6634C0532925a3b844Bc454e4438f44e"), Some("Bitfinex"));
        assert_eq!(lookup_evm_exchange("0xd24400ae8BfEBb18cA49Be86258a3C749cf46853"), Some("Gemini"));
        assert_eq!(lookup_evm_exchange("0x00bdb5699745f5b860228c8f939abf1b9ae374ed"), Some("Bitstamp"));
        assert_eq!(lookup_evm_exchange("0x40B38765696e3d5d8d9d834D8AaD4bB6e418E489"), Some("Robinhood"));
        assert_eq!(lookup_evm_exchange("0x0d0707963952f2fba59dd06f2b425ace40b492fe"), Some("Gate"));
        assert_eq!(lookup_evm_exchange("0x1111111111111111111111111111111111111111"), None);
    }

    #[test]
    fn btc_tx_classifies_inflow_outflow_change_skip_and_unknown_whale() {
        let btc_usd = 60_000.0;
        let block_sec = 1_750_000_000i64;
        let fallback_ms = 1_750_000_999_000i64;

        // 1. Inflow: 950 BTC from unknown whale -> Coinbase (plus 50 BTC self-change).
        let inflow_tx = BtcTx {
            txid: "aaa111".into(),
            vin: vec![BtcVin {
                is_coinbase: false,
                prevout: Some(BtcPrevout {
                    scriptpubkey_address: Some("bc1qwhale000000000000000000000000000000001".into()),
                    value: 1_000 * 100_000_000,
                }),
            }],
            vout: vec![
                BtcVout {
                    scriptpubkey_address: Some("1FzWLkAahHooV3kzTgyx6qsswXJ6sCXkSR".into()),
                    value: 950 * 100_000_000,
                },
                BtcVout {
                    scriptpubkey_address: Some("bc1qwhale000000000000000000000000000000001".into()),
                    value: 50 * 100_000_000,
                },
            ],
            status: Some(BtcStatus { block_time: Some(block_sec) }),
        };
        let ev = classify_btc_tx(&inflow_tx, btc_usd, fallback_ms).expect("inflow event");
        assert_eq!(ev.id, "btc:aaa111");
        assert_eq!(ev.at, block_sec * 1_000);
        assert_eq!(ev.coin, "BTC");
        assert_eq!(ev.market, "bitcoin:BTCUSD");
        assert_eq!(ev.venue, "bitcoin");
        assert_eq!(ev.market_kind, "onchain");
        assert_eq!(ev.kind, "onchain_flow");
        assert_eq!(ev.side, "sell");
        assert!((ev.qty - 950.0).abs() < 1e-6);
        assert!((ev.usd - 57_000_000.0).abs() < 1.0);
        assert_eq!(ev.label.as_deref(), Some("950 BTC → Coinbase (inflow)"));
        assert_eq!(ev.wallet.as_deref(), Some("1FzWLkAahHooV3kzTgyx6qsswXJ6sCXkSR"));

        // 2. Outflow: Kraken sends 1,200 BTC to external cold wallet + 5,000 BTC change back to Kraken.
        let outflow_tx = BtcTx {
            txid: "bbb222".into(),
            vin: vec![BtcVin {
                is_coinbase: false,
                prevout: Some(BtcPrevout {
                    scriptpubkey_address: Some("bc1qnhmemsqfhycvp6g50v732h7wfwdt68el4ux5ttu8xwsrzngmxv0qr55aga".into()),
                    value: 6_200 * 100_000_000,
                }),
            }],
            vout: vec![
                BtcVout {
                    scriptpubkey_address: Some("bc1qexternalbuyer0000000000000000000000002".into()),
                    value: 1_200 * 100_000_000,
                },
                BtcVout {
                    scriptpubkey_address: Some("bc1qa5aux0l2c3l99tpmd9c85770kqpksg3g6dxaw03jj6lphnwy4lqq68xfgc".into()),
                    value: 5_000 * 100_000_000,
                },
            ],
            status: Some(BtcStatus { block_time: Some(block_sec) }),
        };
        let ev2 = classify_btc_tx(&outflow_tx, btc_usd, fallback_ms).expect("outflow event");
        assert_eq!(ev2.side, "buy");
        assert!((ev2.qty - 1_200.0).abs() < 1e-6);
        assert_eq!(ev2.label.as_deref(), Some("1,200 BTC ← Kraken (outflow)"));

        // 3. Internal CEX-to-CEX shuffle (Binance hot -> Binance cold) and cross-CEX (Binance -> Coinbase): skipped!
        let internal_tx = BtcTx {
            txid: "ccc333".into(),
            vin: vec![BtcVin {
                is_coinbase: false,
                prevout: Some(BtcPrevout {
                    scriptpubkey_address: Some("bc1qm34lsc65zpw79lxes69zkqmk6ee3ewf0j77s3h".into()),
                    value: 2_000 * 100_000_000,
                }),
            }],
            vout: vec![BtcVout {
                scriptpubkey_address: Some("34xp4vRoCGJym3xR7yCVPFHoCNxv4Twseo".into()),
                value: 2_000 * 100_000_000,
            }],
            status: Some(BtcStatus { block_time: Some(block_sec) }),
        };
        assert!(classify_btc_tx(&internal_tx, btc_usd, fallback_ms).is_none(), "internal CEX shuffle skipped");

        let cross_cex_tx = BtcTx {
            txid: "ccc334".into(),
            vin: internal_tx.vin.clone(),
            vout: vec![BtcVout {
                scriptpubkey_address: Some("1FzWLkAahHooV3kzTgyx6qsswXJ6sCXkSR".into()),
                value: 500 * 100_000_000,
            }],
            status: Some(BtcStatus { block_time: Some(block_sec) }),
        };
        assert!(classify_btc_tx(&cross_cex_tx, btc_usd, fallback_ms).is_none(), "cross-CEX transfer skipped");

        // 3b. Coinbase tx is always skipped even if output matches a CEX.
        let coinbase_tx = BtcTx {
            txid: "cb0001".into(),
            vin: vec![BtcVin { is_coinbase: true, prevout: None }],
            vout: vec![BtcVout {
                scriptpubkey_address: Some("34xp4vRoCGJym3xR7yCVPFHoCNxv4Twseo".into()),
                value: 500 * 100_000_000,
            }],
            status: Some(BtcStatus { block_time: Some(block_sec) }),
        };
        assert!(classify_btc_tx(&coinbase_tx, btc_usd, fallback_ms).is_none(), "coinbase skipped");

        // 4. Massive >= $10M unknown whale transfer (250 BTC = $15M) is emitted; sub-$10M unknown move is skipped.
        let big_whale_tx = BtcTx {
            txid: "ddd444".into(),
            vin: vec![BtcVin {
                is_coinbase: false,
                prevout: Some(BtcPrevout {
                    scriptpubkey_address: Some("bc1qwhalesrc00000000000000000000000000001".into()),
                    value: 260 * 100_000_000,
                }),
            }],
            vout: vec![
                BtcVout {
                    scriptpubkey_address: Some("bc1qwhaledst00000000000000000000000000002".into()),
                    value: 250 * 100_000_000,
                },
                BtcVout {
                    scriptpubkey_address: Some("bc1qwhalesrc00000000000000000000000000001".into()),
                    value: 10 * 100_000_000,
                },
            ],
            status: Some(BtcStatus { block_time: Some(block_sec) }),
        };
        let ev3 = classify_btc_tx(&big_whale_tx, btc_usd, fallback_ms).expect("massive unknown whale");
        assert!((ev3.qty - 250.0).abs() < 1e-6);
        assert!((ev3.usd - 15_000_000.0).abs() < 1.0);
        assert_eq!(ev3.wallet.as_deref(), Some("bc1qwhaledst00000000000000000000000000002"));

        let small_whale_tx = BtcTx {
            txid: "eee555".into(),
            vin: big_whale_tx.vin.clone(),
            vout: vec![BtcVout {
                scriptpubkey_address: Some("bc1qwhaledst00000000000000000000000000002".into()),
                value: 100 * 100_000_000, // $6M < $10M threshold for unknown moves
            }],
            status: Some(BtcStatus { block_time: Some(block_sec) }),
        };
        assert!(classify_btc_tx(&small_whale_tx, btc_usd, fallback_ms).is_none());
    }

    #[test]
    fn evm_u256_hex_decoding_handles_6_8_18_decimals_and_large_values() {
        // 6 decimals (USDT/USDC): 42,000,000.50 USDT
        let usdt_raw = 42_000_000_500_000u128;
        let usdt = decode_hex_u256_scaled(&u128_to_data_hex(usdt_raw), 6).unwrap();
        assert!((usdt - 42_000_000.5).abs() < 1e-6);

        // 8 decimals (WBTC): 450.25 WBTC
        let wbtc_raw = 45_025_000_000u128;
        let wbtc = decode_hex_u256_scaled(&u128_to_data_hex(wbtc_raw), 8).unwrap();
        assert!((wbtc - 450.25).abs() < 1e-8);

        // 18 decimals (WETH): 4,500.125 WETH
        let weth_raw: u128 = 4_500u128 * 1_000_000_000_000_000_000u128 + 125_000_000_000_000_000u128;
        let weth = decode_hex_u256_scaled(&u128_to_data_hex(weth_raw), 18).unwrap();
        assert!((weth - 4_500.125).abs() < 1e-6);

        // > 128-bit hex value doesn't fail or overflow (2^128 wei / 1e18 = ~3.402823e20)
        let huge = decode_hex_u256_scaled("0x0000000000000000000000000000000100000000000000000000000000000000", 18).unwrap();
        assert!((huge - (2f64.powi(128) / 1e18)).abs() / huge < 1e-12);

        // Invalid / empty inputs rejected cleanly
        assert!(decode_hex_u256_scaled("0x", 6).is_none());
        assert!(decode_hex_u256_scaled("0xzz", 6).is_none());
    }

    #[test]
    fn evm_transfer_polarity_stablecoins_vs_assets_and_internal_skip() {
        let whale = "0x1111111111111111111111111111111111111111";
        let binance_hot = "0x28c6c06298d514db089934071355e5743bf21d60";
        let binance_cold = "0xbe0eb53f46cd790cd13851d5eff43d12404d33e8";
        let coinbase = "0xa9d1e08c7793af67e9d92fe308d5697fb81d3e43";
        let kraken = "0x267be1c1d684f78cb4f6a176c4911b741e4ffdc0";

        let prices = |coin: &str| match coin {
            "USDT" | "USDC" => Some(1.0),
            "BTC" => Some(60_000.0),
            "ETH" => Some(2_500.0),
            _ => None,
        };
        let fallback_ms = 1_750_000_000_000i64;

        // 1. USDT -> Binance (inflow) => side: "buy" (fresh buying power)
        let usdt_inflow = EvmLog {
            address: "0xdAC17F958D2ee523a2206206994597C13D831ec7".into(),
            topics: vec![ERC20_TRANSFER_TOPIC.into(), pad_topic_addr(whale), pad_topic_addr(binance_hot)],
            data: u128_to_data_hex(42_000_000 * 1_000_000),
            block_number: Some("0x1952108".into()),
            block_timestamp: Some("0x68500000".into()),
            transaction_hash: Some("0xAbCd01".into()),
            log_index: Some("0xa".into()),
            removed: false,
        };
        let ev1 = classify_evm_transfer("ethereum", ETHEREUM_TOKENS, &usdt_inflow, prices, fallback_ms).unwrap();
        assert_eq!(ev1.id, "evm:ethereum:0xabcd01:10");
        assert_eq!(ev1.side, "buy");
        assert_eq!(ev1.coin, "USDT");
        assert_eq!(ev1.market, "ethereum:USDTUSD");
        assert_eq!(ev1.venue, "ethereum");
        assert_eq!(ev1.market_kind, "onchain");
        assert_eq!(ev1.kind, "onchain_flow");
        assert_eq!(ev1.label.as_deref(), Some("+$42M USDT → Binance (inflow)"));
        assert_eq!(ev1.wallet.as_deref(), Some(whale));
        assert_eq!(ev1.at, 0x68500000i64 * 1_000);

        // 2. USDC <- Coinbase (outflow) => side: "sell"
        let usdc_outflow = EvmLog {
            address: "0x833589fcd6edb6e08f4c7c32d4f71b54bda02913".into(),
            topics: vec![ERC20_TRANSFER_TOPIC.into(), pad_topic_addr(coinbase), pad_topic_addr(whale)],
            data: u128_to_data_hex(25_000_000 * 1_000_000),
            block_number: Some("0x3e91bb0".into()),
            block_timestamp: Some("0x0".into()), // Zero timestamp must fall back!
            transaction_hash: Some("0xdead02".into()),
            log_index: Some("0x2".into()),
            removed: false,
        };
        let ev2 = classify_evm_transfer("base", BASE_TOKENS, &usdc_outflow, prices, fallback_ms).unwrap();
        assert_eq!(ev2.side, "sell");
        assert_eq!(ev2.coin, "USDC");
        assert_eq!(ev2.market, "base:USDCUSD");
        assert_eq!(ev2.venue, "base");
        assert_eq!(ev2.at, fallback_ms, "0x0 blockTimestamp must fall back cleanly");
        assert_eq!(ev2.label.as_deref(), Some("$25M USDC ← Coinbase (outflow)"));

        // 3. WBTC -> Binance (inflow) => side: "sell", coin: "BTC"
        let wbtc_inflow = EvmLog {
            address: "0x2260fac5e5542a773aa44fbcfedf7c193bc2c599".into(),
            topics: vec![ERC20_TRANSFER_TOPIC.into(), pad_topic_addr(whale), pad_topic_addr(binance_hot)],
            data: u128_to_data_hex(450 * 100_000_000),
            block_number: Some("0x1952109".into()),
            block_timestamp: Some("0x68500010".into()),
            transaction_hash: Some("0xbeef03".into()),
            log_index: Some("0x0".into()),
            removed: false,
        };
        let ev3 = classify_evm_transfer("ethereum", ETHEREUM_TOKENS, &wbtc_inflow, prices, fallback_ms).unwrap();
        assert_eq!(ev3.side, "sell");
        assert_eq!(ev3.coin, "BTC");
        assert_eq!(ev3.market, "ethereum:BTCUSD");
        assert_eq!(ev3.label.as_deref(), Some("450 WBTC → Binance (inflow)"));

        // 4. WETH <- Kraken (outflow) => side: "buy", coin: "ETH"
        let weth_outflow = EvmLog {
            address: "0x82af49447d8a07e3bd95bd0d56f35241523fbab1".into(),
            topics: vec![ERC20_TRANSFER_TOPIC.into(), pad_topic_addr(kraken), pad_topic_addr(whale)],
            data: u128_to_data_hex(4_500u128 * 1_000_000_000_000_000_000u128),
            block_number: Some("0x1f944c86".into()),
            block_timestamp: Some("0x68500020".into()),
            transaction_hash: Some("0xcafe04".into()),
            log_index: Some("0x14".into()),
            removed: false,
        };
        let ev4 = classify_evm_transfer("arbitrum", ARBITRUM_TOKENS, &weth_outflow, prices, fallback_ms).unwrap();
        assert_eq!(ev4.side, "buy");
        assert_eq!(ev4.coin, "ETH");
        assert_eq!(ev4.market, "arbitrum:ETHUSD");
        assert_eq!(ev4.id, "evm:arbitrum:0xcafe04:20");
        assert_eq!(ev4.label.as_deref(), Some("4,500 WETH ← Kraken (outflow)"));

        // 5. Internal Binance -> Binance transfer MUST be skipped!
        let internal_same = EvmLog {
            address: "0xdac17f958d2ee523a2206206994597c13d831ec7".into(),
            topics: vec![ERC20_TRANSFER_TOPIC.into(), pad_topic_addr(binance_hot), pad_topic_addr(binance_cold)],
            data: u128_to_data_hex(100_000_000 * 1_000_000),
            block_number: Some("0x1952109".into()),
            block_timestamp: Some("0x68500020".into()),
            transaction_hash: Some("0xskip05".into()),
            log_index: Some("0x1".into()),
            removed: false,
        };
        assert!(classify_evm_transfer("ethereum", ETHEREUM_TOKENS, &internal_same, prices, fallback_ms).is_none());

        // 6. Cross-CEX Binance -> Coinbase transfer skipped (net-zero CEX shuffle).
        let cross_cex = EvmLog {
            topics: vec![ERC20_TRANSFER_TOPIC.into(), pad_topic_addr(binance_hot), pad_topic_addr(coinbase)],
            ..internal_same.clone()
        };
        assert!(classify_evm_transfer("ethereum", ETHEREUM_TOKENS, &cross_cex, prices, fallback_ms).is_none());

        // 7. Sub-$1M transfer skipped.
        let small = EvmLog {
            data: u128_to_data_hex(999_999 * 1_000_000),
            ..usdt_inflow.clone()
        };
        assert!(classify_evm_transfer("ethereum", ETHEREUM_TOKENS, &small, prices, fallback_ms).is_none());

        // 8. Reorged (`removed: true`) log skipped.
        let removed_log = EvmLog { removed: true, ..usdt_inflow.clone() };
        assert!(classify_evm_transfer("ethereum", ETHEREUM_TOKENS, &removed_log, prices, fallback_ms).is_none());

        // 9. Mint from zero address into CEX uses the CEX address as `wallet` (not 0x000...000).
        let mint_to_cex = EvmLog {
            topics: vec![ERC20_TRANSFER_TOPIC.into(), pad_topic_addr(ZERO_EVM_ADDRESS), pad_topic_addr(binance_hot)],
            ..usdt_inflow.clone()
        };
        let ev_mint = classify_evm_transfer("ethereum", ETHEREUM_TOKENS, &mint_to_cex, prices, fallback_ms).unwrap();
        assert_eq!(ev_mint.wallet.as_deref(), Some(binance_hot));
    }

    #[test]
    fn raw_mempool_and_rpc_json_payloads_deserialize_and_classify() {
        let btc_json = r#"{
            "txid": "f4184fc596403b9d638783cf57adfe4c75c605f6356fbc91338530e9831e9e16",
            "version": 2,
            "locktime": 0,
            "vin": [{
                "is_coinbase": false,
                "prevout": {
                    "scriptpubkey_address": "bc1qexternal0000000000000000000000000000001",
                    "value": 5000000000
                }
            }],
            "vout": [{
                "scriptpubkey_address": "34xp4vRoCGJym3xR7yCVPFHoCNxv4Twseo",
                "value": 4999900000
            }],
            "status": {
                "confirmed": true,
                "block_height": 978635,
                "block_time": 1796311686
            }
        }"#;
        let tx: BtcTx = serde_json::from_str(btc_json).expect("parse mempool tx JSON");
        let ev = classify_btc_tx(&tx, 53_735.0, 0).expect("classify BTC inflow");
        assert_eq!(ev.side, "sell");
        assert_eq!(ev.at, 1_796_311_686_000);
        assert!(ev.label.as_deref().unwrap().contains("Binance (inflow)"));

        let rpc_log_json = r#"{
            "address": "0xdac17f958d2ee523a2206206994597c13d831ec7",
            "topics": [
                "0xddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef",
                "0x00000000000000000000000095b2367fafb016547b2296382016cabe27433695",
                "0x00000000000000000000000028c6c06298d514db089934071355e5743bf21d60"
            ],
            "data": "0x000000000000000000000000000000000000000000000000000002e90edd0000",
            "blockNumber": "0x1952108",
            "transactionHash": "0xf9a5d6f59257a68b6e3c5352f935b70b68087e54a749613665611b6ac7baee77",
            "logIndex": "0x15",
            "removed": false,
            "blockTimestamp": "0x6b118bcf"
        }"#;
        let log: EvmLog = serde_json::from_str(rpc_log_json).expect("parse eth_getLogs JSON");
        let ev2 = classify_evm_transfer("ethereum", ETHEREUM_TOKENS, &log, |_| Some(1.0), 0).expect("classify USDT inflow");
        assert_eq!(ev2.id, "evm:ethereum:0xf9a5d6f59257a68b6e3c5352f935b70b68087e54a749613665611b6ac7baee77:21");
        assert_eq!(ev2.side, "buy");
        assert!((ev2.usd - 3_200_000.0).abs() < 1.0);
        assert_eq!(ev2.at, 0x6b118bcfi64 * 1_000);
    }

    #[test]
    fn seen_ring_deduplicates_and_evicts_oldest() {
        let mut ring = SeenRing::new(2);
        assert!(ring.insert("a".into()));
        assert!(!ring.insert("a".into()));
        assert!(ring.insert("b".into()));
        assert!(ring.insert("c".into()));
        assert!(ring.insert("a".into()), "a was evicted after reaching capacity 2");
        assert!(!ring.insert("c".into()));
    }

    #[test]
    fn catalog_wire_price_extraction_picks_highest_volume_btc_and_eth() {
        let sample = json!({
            "columns": ["symbol", "base", "quote", "priceDecimals", "quoteVolume24h", "lastPrice"],
            "markets": {
                "kraken-spot": [
                    ["BTCUSD", "BTC", "USD", 1, 50_000_000.0, 59_900.0],
                    ["ETHUSD", "ETH", "USD", 2, 20_000_000.0, 2_490.0]
                ],
                "binance-perp": [
                    ["BTCUSDT", "BTC", "USDT", 1, 9_500_000_000.0, 60_123.5],
                    ["ETHUSDT", "ETH", "USDT", 2, 4_200_000_000.0, 2_510.25]
                ]
            }
        });
        let raw = serde_json::to_vec(&sample).unwrap();
        let prices = extract_prices_from_catalog_wire(&raw);
        assert_eq!(prices.btc_usd, 60_123.5);
        assert_eq!(prices.eth_usd, 2_510.25);
    }

    #[test]
    fn btc_change_output_filtering_blocks_false_outflows_and_peel_chains() {
        let btc_usd = 60_000.0;
        let block_sec = 1_750_000_000i64;

        // 1. CEX hot-wallet small round payout (5.0 BTC = $300K) + non-round change (94.99871234 BTC = 95%)
        // MUST exclude the change output and NOT fire a bogus whale outflow!
        let hot_wallet_small_payout = BtcTx {
            txid: "chg001".into(),
            vin: vec![BtcVin {
                is_coinbase: false,
                prevout: Some(BtcPrevout {
                    scriptpubkey_address: Some("bc1qm34lsc65zpw79lxes69zkqmk6ee3ewf0j77s3h".into()), // Binance
                    value: 100 * 100_000_000,
                }),
            }],
            vout: vec![
                BtcVout {
                    scriptpubkey_address: Some("bc1quserwithdrawal000000000000000000000001".into()),
                    value: 5 * 100_000_000, // clean 5.0 BTC round payout
                },
                BtcVout {
                    scriptpubkey_address: Some("bc1qfreshbinancechange00000000000000000002".into()),
                    value: 9_499_871_234, // 94.99871234 BTC non-round change (>= 80% of 100 BTC)
                },
            ],
            status: Some(BtcStatus { block_time: Some(block_sec) }),
        };
        assert!(
            classify_btc_tx(&hot_wallet_small_payout, btc_usd, 0).is_none(),
            "100 BTC input -> 5.0 BTC round payout + 94.99871234 BTC non-round change must exclude change"
        );
        // Verify filter_external_change directly leaves only the 5.0 BTC payout.
        let ext_100 = [
            (5 * 100_000_000u64, Some("bc1quserwithdrawal000000000000000000000001")),
            (9_499_871_234u64, Some("bc1qfreshbinancechange00000000000000000002")),
        ];
        let in_100 = HashSet::from(["bc1qm34lsc65zpw79lxes69zkqmk6ee3ewf0j77s3h"]);
        let (kept_sats, kept_addr) = filter_external_change(&ext_100, 100 * 100_000_000, &in_100);
        assert_eq!(kept_sats, 5 * 100_000_000);
        assert_eq!(kept_addr, Some("bc1quserwithdrawal000000000000000000000001"));

        // 2. Real 500 BTC withdrawal out of 600 BTC input + 100 BTC change (both round, same bc1q type):
        // MUST NOT be hidden or dropped just because 500/600 = 83.3% >= 80%!
        let real_500_withdrawal = BtcTx {
            txid: "chg_real500".into(),
            vin: vec![BtcVin {
                is_coinbase: false,
                prevout: Some(BtcPrevout {
                    scriptpubkey_address: Some("bc1qm34lsc65zpw79lxes69zkqmk6ee3ewf0j77s3h".into()), // Binance
                    value: 600 * 100_000_000,
                }),
            }],
            vout: vec![
                BtcVout {
                    scriptpubkey_address: Some("bc1qrealwhalewithdrawal0000000000000000001".into()),
                    value: 500 * 100_000_000, // 500.0 BTC round real withdrawal (83.3%)
                },
                BtcVout {
                    scriptpubkey_address: Some("bc1qotherexternal0000000000000000000000002".into()),
                    value: 100 * 100_000_000, // 100.0 BTC round
                },
            ],
            status: Some(BtcStatus { block_time: Some(block_sec) }),
        };
        let ev_real = classify_btc_tx(&real_500_withdrawal, btc_usd, 0).expect("500 BTC real withdrawal must not be hidden");
        assert_eq!(ev_real.side, "buy");
        assert!(ev_real.qty >= 500.0, "500 BTC withdrawal must not be dropped as change, got {}", ev_real.qty);

        // Same 600 -> 500 + 100 pattern for an unknown whale move: previously 500 BTC was dropped
        // leaving 100 BTC ($6M < $10M) which hid the entire $30M+ whale transfer!
        let real_500_unknown = BtcTx {
            txid: "chg_real500_unk".into(),
            vin: vec![BtcVin {
                is_coinbase: false,
                prevout: Some(BtcPrevout {
                    scriptpubkey_address: Some("bc1qwhalesrc000000000000000000000000000001".into()),
                    value: 600 * 100_000_000,
                }),
            }],
            vout: vec![
                BtcVout {
                    scriptpubkey_address: Some("bc1qrealwhaledst00000000000000000000000002".into()),
                    value: 500 * 100_000_000,
                },
                BtcVout {
                    scriptpubkey_address: Some("bc1qwhalecohort000000000000000000000000003".into()),
                    value: 100 * 100_000_000,
                },
            ],
            status: Some(BtcStatus { block_time: Some(block_sec) }),
        };
        let ev_unk500 = classify_btc_tx(&real_500_unknown, btc_usd, 0).expect("500 BTC unknown whale must not be hidden");
        assert!(ev_unk500.qty >= 500.0);
        assert_eq!(ev_unk500.wallet.as_deref(), Some("bc1qrealwhaledst00000000000000000000000002"));

        // 2b. Address-type confirming signal (b): bc1q input -> P2SH (3...) smaller payout + bc1q dominant change
        // excludes the dominant change output even if amounts are clean.
        let addr_type_change = BtcTx {
            txid: "chg_addrtype".into(),
            vin: vec![BtcVin {
                is_coinbase: false,
                prevout: Some(BtcPrevout {
                    scriptpubkey_address: Some("bc1qm34lsc65zpw79lxes69zkqmk6ee3ewf0j77s3h".into()), // Binance (bc1q)
                    value: 1_000 * 100_000_000,
                }),
            }],
            vout: vec![
                BtcVout {
                    scriptpubkey_address: Some("3P2SHExternalRecipient0000000000000000001".into()), // P2SH (different type)
                    value: 25 * 100_000_000, // 25 BTC = $1.5M
                },
                BtcVout {
                    scriptpubkey_address: Some("bc1qfreshbinancechange00000000000000000009".into()), // bc1q (same as input)
                    value: 975 * 100_000_000,
                },
            ],
            status: Some(BtcStatus { block_time: Some(block_sec) }),
        };
        let ev_addr = classify_btc_tx(&addr_type_change, btc_usd, 0).expect("25 BTC payout after type-matched change exclusion");
        assert!((ev_addr.qty - 25.0).abs() < 1e-6);
        assert_eq!(ev_addr.label.as_deref(), Some("25 BTC ← Binance (outflow)"));

        // 3. CEX hot-wallet whale payout (30 BTC = $1.8M) + non-round fresh change (969.99854321 BTC = 97%)
        // MUST exclude the change and report ONLY the 30 BTC actual withdrawal!
        let hot_wallet_whale_payout = BtcTx {
            txid: "chg002".into(),
            vin: vec![BtcVin {
                is_coinbase: false,
                prevout: Some(BtcPrevout {
                    scriptpubkey_address: Some("bc1qm34lsc65zpw79lxes69zkqmk6ee3ewf0j77s3h".into()),
                    value: 1_000 * 100_000_000,
                }),
            }],
            vout: vec![
                BtcVout {
                    scriptpubkey_address: Some("bc1qwhalewithdrawal00000000000000000000001".into()),
                    value: 30 * 100_000_000,
                },
                BtcVout {
                    scriptpubkey_address: Some("bc1qfreshbinancechange00000000000000000003".into()),
                    value: 96_999_854_321, // 969.99854321 BTC (>= 80%, non-round satoshis)
                },
            ],
            status: Some(BtcStatus { block_time: Some(block_sec) }),
        };
        let ev_out = classify_btc_tx(&hot_wallet_whale_payout, btc_usd, 0).expect("30 BTC whale outflow");
        assert_eq!(ev_out.side, "buy");
        assert!((ev_out.qty - 30.0).abs() < 1e-6);
        assert!((ev_out.usd - 1_800_000.0).abs() < 1.0);
        assert_eq!(ev_out.label.as_deref(), Some("30 BTC ← Binance (outflow)"));

        // 4. Unknown peel-chain: 1,000 BTC UTXO pays 5 BTC ($300K) + 994.99871234 BTC non-round change -> skipped!
        let peel_chain_small = BtcTx {
            txid: "chg003".into(),
            vin: vec![BtcVin {
                is_coinbase: false,
                prevout: Some(BtcPrevout {
                    scriptpubkey_address: Some("bc1qpeelsrc0000000000000000000000000000001".into()),
                    value: 1_000 * 100_000_000,
                }),
            }],
            vout: vec![
                BtcVout {
                    scriptpubkey_address: Some("bc1qpeelpay0000000000000000000000000000002".into()),
                    value: 5 * 100_000_000,
                },
                BtcVout {
                    scriptpubkey_address: Some("bc1qpeelchg0000000000000000000000000000003".into()),
                    value: 99_499_871_234,
                },
            ],
            status: Some(BtcStatus { block_time: Some(block_sec) }),
        };
        assert!(
            classify_btc_tx(&peel_chain_small, btc_usd, 0).is_none(),
            "peel-chain dominant change must be excluded"
        );

        // 5. Unknown peel-chain with huge actual payment (250 BTC = $15M) + 1,749.99873210 BTC non-round change (87.5%)
        // -> emits 250 BTC payment to actual recipient, NOT 2,000 BTC!
        let peel_chain_whale = BtcTx {
            txid: "chg004".into(),
            vin: vec![BtcVin {
                is_coinbase: false,
                prevout: Some(BtcPrevout {
                    scriptpubkey_address: Some("bc1qpeelsrc0000000000000000000000000000001".into()),
                    value: 2_000 * 100_000_000,
                }),
            }],
            vout: vec![
                BtcVout {
                    scriptpubkey_address: Some("bc1qrealrecipient0000000000000000000000004".into()),
                    value: 250 * 100_000_000,
                },
                BtcVout {
                    scriptpubkey_address: Some("bc1qpeelchg0000000000000000000000000000005".into()),
                    value: 174_999_873_210,
                },
            ],
            status: Some(BtcStatus { block_time: Some(block_sec) }),
        };
        let ev_peel = classify_btc_tx(&peel_chain_whale, btc_usd, 0).expect("250 BTC peel payment");
        assert!((ev_peel.qty - 250.0).abs() < 1e-6);
        assert_eq!(ev_peel.wallet.as_deref(), Some("bc1qrealrecipient0000000000000000000000004"));
        assert!(!ev_peel.label.as_deref().unwrap().contains("incl. change"));

        // 6. Unknown single-output self-sweep (500 BTC -> 1 fresh output) is annotated "est. (incl. change)".
        let single_sweep = BtcTx {
            txid: "chg005".into(),
            vin: vec![BtcVin {
                is_coinbase: false,
                prevout: Some(BtcPrevout {
                    scriptpubkey_address: Some("bc1qsweepsrc000000000000000000000000000001".into()),
                    value: 500 * 100_000_000,
                }),
            }],
            vout: vec![BtcVout {
                scriptpubkey_address: Some("bc1qsweepdst000000000000000000000000000002".into()),
                value: 49_999_000_000,
            }],
            status: Some(BtcStatus { block_time: Some(block_sec) }),
        };
        let ev_sweep = classify_btc_tx(&single_sweep, btc_usd, 0).expect("single sweep event");
        assert!(
            ev_sweep.label.as_deref().unwrap().contains("est. (incl. change)"),
            "got label: {:?}",
            ev_sweep.label
        );
    }

    fn dummy_small_btc_tx(id: usize) -> BtcTx {
        BtcTx {
            txid: format!("tx_{id:06}"),
            vin: vec![BtcVin {
                is_coinbase: false,
                prevout: Some(BtcPrevout {
                    scriptpubkey_address: Some("bc1qsmallsrc000000000000000000000000000001".into()),
                    value: 100_000,
                }),
            }],
            vout: vec![BtcVout {
                scriptpubkey_address: Some("bc1qsmalldst000000000000000000000000000002".into()),
                value: 99_000,
            }],
            status: Some(BtcStatus { block_time: Some(1_750_000_000) }),
        }
    }

    #[tokio::test]
    async fn btc_block_paging_scans_full_block_past_8_pages_and_retries_transient_error() {
        let whale_tx = BtcTx {
            txid: "deep_page_whale".into(),
            vin: vec![BtcVin {
                is_coinbase: false,
                prevout: Some(BtcPrevout {
                    scriptpubkey_address: Some("bc1qwhalesrc000000000000000000000000000099".into()),
                    value: 100 * 100_000_000,
                }),
            }],
            vout: vec![BtcVout {
                scriptpubkey_address: Some("34xp4vRoCGJym3xR7yCVPFHoCNxv4Twseo".into()), // Binance
                value: 100 * 100_000_000,
            }],
            status: Some(BtcStatus { block_time: Some(1_750_000_000) }),
        };

        // 12 pages total: 11 full pages of 25 txs + 1 final page of 10 txs (285 txs > old 200-tx cap).
        // Whale tx sits on page 11 (offset 275), and page 5 (offset 125) fails once transiently.
        let mut seen = SeenRing::new(128);
        let emitted: std::sync::Mutex<Vec<WhaleEventRow>> = std::sync::Mutex::new(Vec::new());
        let mut page5_failed_once = false;
        let mut offsets_seen = Vec::new();

        let stats = scan_btc_block_pages(
            900_000,
            60_000.0,
            1_750_000_000_000,
            Duration::ZERO,
            Duration::from_secs(30),
            3,
            Duration::from_millis(1),
            &mut seen,
            &|ev| emitted.lock().unwrap().push(ev),
            |offset| {
                let fail_this = if offset == 125 && !page5_failed_once {
                    page5_failed_once = true;
                    true
                } else {
                    false
                };
                offsets_seen.push(offset);
                let whale_clone = whale_tx.clone();
                async move {
                    if fail_this {
                        return Err(BtcPageError::Transient("502 bad gateway".into()));
                    }
                    if offset < 275 {
                        Ok(BtcPageFetch::Txs((0..BTC_TXS_PER_PAGE).map(|i| dummy_small_btc_tx(offset + i)).collect()))
                    } else if offset == 275 {
                        let mut last: Vec<BtcTx> = (0..9).map(|i| dummy_small_btc_tx(offset + i)).collect();
                        last.push(whale_clone);
                        Ok(BtcPageFetch::Txs(last))
                    } else {
                        Ok(BtcPageFetch::NotFound)
                    }
                }
            },
        )
        .await
        .expect("full block scan succeeds");

        assert_eq!(stats.pages, 12);
        assert_eq!(stats.txs_scanned, 285);
        assert_eq!(stats.events_emitted, 1);
        assert!(!stats.budget_exhausted);
        let evs = emitted.lock().unwrap();
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].id, "btc:deep_page_whale");
    }

    #[tokio::test]
    async fn btc_block_paging_handles_404_persistent_error_and_budget() {
        let mut seen = SeenRing::new(64);

        // 1. Exact multiple of 25 terminates cleanly on 404.
        let stats_404 = scan_btc_block_pages(
            900_001,
            60_000.0,
            0,
            Duration::ZERO,
            Duration::from_secs(10),
            2,
            Duration::from_millis(1),
            &mut seen,
            &|_| {},
            |offset| async move {
                if offset < 50 {
                    Ok(BtcPageFetch::Txs((0..BTC_TXS_PER_PAGE).map(|i| dummy_small_btc_tx(offset + i)).collect()))
                } else {
                    Ok(BtcPageFetch::NotFound)
                }
            },
        )
        .await
        .expect("404 ends scan");
        assert_eq!(stats_404.pages, 2);
        assert_eq!(stats_404.txs_scanned, 50);

        // 2. Persistent page error fails cleanly after bounded retries without spinning forever.
        let mut attempts = 0usize;
        let err = scan_btc_block_pages(
            900_002,
            60_000.0,
            0,
            Duration::ZERO,
            Duration::from_secs(10),
            3,
            Duration::from_millis(1),
            &mut seen,
            &|_| {},
            |_offset| {
                attempts += 1;
                async { Err(BtcPageError::Transient("timeout".into())) }
            },
        )
        .await
        .unwrap_err();
        assert_eq!(attempts, 3);
        assert!(err.to_string().contains("after 3 attempts"));

        // 3. Zero time budget stops immediately without spinning.
        let stats_budget = scan_btc_block_pages(
            900_003,
            60_000.0,
            0,
            Duration::ZERO,
            Duration::ZERO,
            3,
            Duration::from_millis(1),
            &mut seen,
            &|_| {},
            |_offset| async { Ok(BtcPageFetch::NotFound) },
        )
        .await
        .expect("budget stops cleanly");
        assert!(stats_budget.budget_exhausted);
        assert_eq!(stats_budget.pages, 0);
    }

    struct MockEvmFetcher {
        max_allowed_span: u64,
        requests: Vec<(u64, u64)>,
    }

    impl EvmLogFetcher for MockEvmFetcher {
        async fn get_logs(&mut self, from_block: u64, to_block: u64) -> anyhow::Result<Vec<EvmLog>> {
            self.requests.push((from_block, to_block));
            let span = to_block - from_block + 1;
            if span > self.max_allowed_span {
                anyhow::bail!("RPC error: block range is too wide (max {})", self.max_allowed_span);
            }
            Ok(Vec::new())
        }
    }

    #[tokio::test]
    async fn evm_catchup_never_skips_blocks_and_only_skips_past_2000_lag() {
        // Verify Arbitrum, Base, and Ethereum configured capacities easily cover their block rates.
        let eth = EVM_CHAINS.iter().find(|c| c.name == "ethereum").unwrap();
        let arb = EVM_CHAINS.iter().find(|c| c.name == "arbitrum").unwrap();
        let base = EVM_CHAINS.iter().find(|c| c.name == "base").unwrap();
        assert!(arb.max_blocks_per_req >= 150);
        assert!(base.max_blocks_per_req >= 30);
        assert!(eth.max_blocks_per_req >= 10);

        // 1. Arbitrum normal 25s poll (~100 blocks) completes in 1 chunk with zero skips.
        let mut last_block = Some(1_000);
        let mut chunk_size = arb.max_blocks_per_req;
        let mut mock = MockEvmFetcher { max_allowed_span: 500, requests: Vec::new() };
        fetch_evm_log_chunks(
            "arbitrum",
            1_100,
            arb.max_blocks_per_req,
            EVM_POLL_TIME_BUDGET,
            EVM_MAX_CHUNKS_SAFETY_CAP,
            Duration::ZERO,
            &mut last_block,
            &mut chunk_size,
            &mut mock,
        )
        .await
        .unwrap();
        assert_eq!(mock.requests, vec![(1_001, 1_100)]);
        assert_eq!(last_block, Some(1_100));

        // 2. Arbitrum 500-block lag catches up completely in 4 contiguous chunks with zero gaps.
        mock.requests.clear();
        fetch_evm_log_chunks(
            "arbitrum",
            1_600,
            arb.max_blocks_per_req,
            EVM_POLL_TIME_BUDGET,
            EVM_MAX_CHUNKS_SAFETY_CAP,
            Duration::ZERO,
            &mut last_block,
            &mut chunk_size,
            &mut mock,
        )
        .await
        .unwrap();
        assert_eq!(
            mock.requests,
            vec![(1_101, 1_250), (1_251, 1_400), (1_401, 1_550), (1_551, 1_600)]
        );
        assert_eq!(last_block, Some(1_600));

        // 3. Exactly 2,000 blocks behind does NOT skip; 2,001 blocks behind DOES skip forward.
        assert_eq!(plan_evm_start_block(Some(1_000), 3_000, 150), Some((1_001, false)));
        assert_eq!(plan_evm_start_block(Some(1_000), 3_001, 150), Some((2_852, true)));

        // 4. Base (~13 blocks/26s) and Ethereum (~2 blocks/24s) catch up cleanly across outages.
        let mut base_last = Some(5_000);
        let mut base_chunk = base.max_blocks_per_req;
        let mut base_mock = MockEvmFetcher { max_allowed_span: 500, requests: Vec::new() };
        fetch_evm_log_chunks(
            "base",
            5_150,
            base.max_blocks_per_req,
            EVM_POLL_TIME_BUDGET,
            EVM_MAX_CHUNKS_SAFETY_CAP,
            Duration::ZERO,
            &mut base_last,
            &mut base_chunk,
            &mut base_mock,
        )
        .await
        .unwrap();
        assert_eq!(base_mock.requests, vec![(5_001, 5_060), (5_061, 5_120), (5_121, 5_150)]);
        assert_eq!(base_last, Some(5_150));

        let mut eth_last = Some(9_000);
        let mut eth_chunk = eth.max_blocks_per_req;
        let mut eth_mock = MockEvmFetcher { max_allowed_span: 500, requests: Vec::new() };
        fetch_evm_log_chunks(
            "ethereum",
            9_045,
            eth.max_blocks_per_req,
            EVM_POLL_TIME_BUDGET,
            EVM_MAX_CHUNKS_SAFETY_CAP,
            Duration::ZERO,
            &mut eth_last,
            &mut eth_chunk,
            &mut eth_mock,
        )
        .await
        .unwrap();
        assert_eq!(eth_mock.requests, vec![(9_001, 9_020), (9_021, 9_040), (9_041, 9_045)]);
        assert_eq!(eth_last, Some(9_045));
    }

    #[tokio::test]
    async fn evm_catchup_halves_range_on_rpc_limit_without_skipping_blocks() {
        let mut last_block = Some(10_000);
        let mut chunk_size = 150;
        // RPC rejects any range > 30 blocks; time-budgeted catch-up (cap 24) still catches up
        // 250 Arbitrum blocks completely within a single poll!
        let mut mock = MockEvmFetcher { max_allowed_span: 30, requests: Vec::new() };

        fetch_evm_log_chunks(
            "arbitrum",
            10_250,
            150,
            EVM_POLL_TIME_BUDGET,
            EVM_MAX_CHUNKS_SAFETY_CAP,
            Duration::ZERO,
            &mut last_block,
            &mut chunk_size,
            &mut mock,
        )
        .await
        .unwrap();

        // Halves 150 (fail) -> 75 (fail) -> 37 (fail) -> 18 (ok!), then completes all 250 blocks in 14 chunks!
        assert_eq!(chunk_size, 18);
        assert_eq!(last_block, Some(10_250));
        assert_eq!(mock.requests[0], (10_001, 10_150));
        assert_eq!(mock.requests[1], (10_001, 10_075));
        assert_eq!(mock.requests[2], (10_001, 10_037));
        assert_eq!(mock.requests[3], (10_001, 10_018));
        assert_eq!(*mock.requests.last().unwrap(), (10_235, 10_250));

        // Exhausted time budget stops after partial progress with zero gaps, and a subsequent clean
        // poll picks up at last_block + 1 and gently grows active_chunk_size back toward max.
        let mut last_b = Some(20_000);
        let mut chunk_b = 30;
        let mut mock_b = MockEvmFetcher { max_allowed_span: 150, requests: Vec::new() };
        fetch_evm_log_chunks(
            "arbitrum",
            20_200,
            150,
            Duration::ZERO,
            EVM_MAX_CHUNKS_SAFETY_CAP,
            Duration::ZERO,
            &mut last_b,
            &mut chunk_b,
            &mut mock_b,
        )
        .await
        .unwrap();
        assert_eq!(mock_b.requests, vec![(20_001, 20_030)]);
        assert_eq!(last_b, Some(20_030));
        assert!(chunk_b > 30, "chunk_size should step back up after clean poll, got {chunk_b}");

        mock_b.requests.clear();
        fetch_evm_log_chunks(
            "arbitrum",
            20_200,
            150,
            EVM_POLL_TIME_BUDGET,
            EVM_MAX_CHUNKS_SAFETY_CAP,
            Duration::ZERO,
            &mut last_b,
            &mut chunk_b,
            &mut mock_b,
        )
        .await
        .unwrap();
        assert_eq!(last_b, Some(20_200));
        assert_eq!(mock_b.requests.first().unwrap().0, 20_031);
    }
}
