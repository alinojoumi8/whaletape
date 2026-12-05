/**
 * The built-in indicators written as formulas (crates/frost-script/sources, which
 * the formula crate's tests hold to the indicators' own numbers), and the new
 * formula's first text. Loaded with the editor and the settings dialog alone.
 */
import type { CommunityScript } from './api';
import type { Category } from './study-schema';
import adline from '../../../crates/frost-script/sources/adline.frost?raw';
import adx from '../../../crates/frost-script/sources/adx.frost?raw';
import aroon from '../../../crates/frost-script/sources/aroon.frost?raw';
import atr from '../../../crates/frost-script/sources/atr.frost?raw';
import avwap from '../../../crates/frost-script/sources/avwap.frost?raw';
import barpatterns from '../../../crates/frost-script/sources/barpatterns.frost?raw';
import bb from '../../../crates/frost-script/sources/bb.frost?raw';
import buyshare from '../../../crates/frost-script/sources/buyshare.frost?raw';
import cci from '../../../crates/frost-script/sources/cci.frost?raw';
import chaikinosc from '../../../crates/frost-script/sources/chaikinosc.frost?raw';
import cmf from '../../../crates/frost-script/sources/cmf.frost?raw';
import cvd from '../../../crates/frost-script/sources/cvd.frost?raw';
import cvdaggregated from '../../../crates/frost-script/sources/cvdaggregated.frost?raw';
import cvddiv from '../../../crates/frost-script/sources/cvddiv.frost?raw';
import donchian from '../../../crates/frost-script/sources/donchian.frost?raw';
import ema from '../../../crates/frost-script/sources/ema.frost?raw';
import flatopen from '../../../crates/frost-script/sources/flatopen.frost?raw';
import flowmarks from '../../../crates/frost-script/sources/flowmarks.frost?raw';
import ichimoku from '../../../crates/frost-script/sources/ichimoku.frost?raw';
import keltner from '../../../crates/frost-script/sources/keltner.frost?raw';
import keylevels from '../../../crates/frost-script/sources/keylevels.frost?raw';
import macd from '../../../crates/frost-script/sources/macd.frost?raw';
import mfi from '../../../crates/frost-script/sources/mfi.frost?raw';
import momentum from '../../../crates/frost-script/sources/momentum.frost?raw';
import moon from '../../../crates/frost-script/sources/moon.frost?raw';
import obv from '../../../crates/frost-script/sources/obv.frost?raw';
import pivots from '../../../crates/frost-script/sources/pivots.frost?raw';
import psar from '../../../crates/frost-script/sources/psar.frost?raw';
import ribbon from '../../../crates/frost-script/sources/ribbon.frost?raw';
import roc from '../../../crates/frost-script/sources/roc.frost?raw';
import rsi from '../../../crates/frost-script/sources/rsi.frost?raw';
import rsidiv from '../../../crates/frost-script/sources/rsidiv.frost?raw';
import rvwap from '../../../crates/frost-script/sources/rvwap.frost?raw';
import sessions from '../../../crates/frost-script/sources/sessions.frost?raw';
import sma from '../../../crates/frost-script/sources/sma.frost?raw';
import stochastic from '../../../crates/frost-script/sources/stochastic.frost?raw';
import stochheatmap from '../../../crates/frost-script/sources/stochheatmap.frost?raw';
import stochrsi from '../../../crates/frost-script/sources/stochrsi.frost?raw';
import strongweak from '../../../crates/frost-script/sources/strongweak.frost?raw';
import supertrend from '../../../crates/frost-script/sources/supertrend.frost?raw';
import swingmap from '../../../crates/frost-script/sources/swingmap.frost?raw';
import triplema from '../../../crates/frost-script/sources/triplema.frost?raw';
import trix from '../../../crates/frost-script/sources/trix.frost?raw';
import ultimateosc from '../../../crates/frost-script/sources/ultimateosc.frost?raw';
import volpivots from '../../../crates/frost-script/sources/volpivots.frost?raw';
import volume from '../../../crates/frost-script/sources/volume.frost?raw';
import volumedelta from '../../../crates/frost-script/sources/volumedelta.frost?raw';
import volumediv from '../../../crates/frost-script/sources/volumediv.frost?raw';
import vwap from '../../../crates/frost-script/sources/vwap.frost?raw';
import whaleflow from '../../../crates/frost-script/sources/whaleflow.frost?raw';
import whalevwap from '../../../crates/frost-script/sources/whalevwap.frost?raw';
import williamsr from '../../../crates/frost-script/sources/williamsr.frost?raw';

/** The built-in indicators' workings, by study kind or layer, as scripts: what their Source tab shows. */
export const SOURCES: Record<string, { name: string; source: string }> = {
  ribbon: { name: 'EMA 12/25 Ribbon', source: ribbon },
  volume: { name: 'Volume', source: volume },
  sma: { name: 'Simple Moving Average', source: sma },
  ema: { name: 'Exponential Moving Average', source: ema },
  bb: { name: 'Bollinger Bands', source: bb },
  keltner: { name: 'Keltner Channels', source: keltner },
  ichimoku: { name: 'Ichimoku Cloud', source: ichimoku },
  rsi: { name: 'Relative Strength Index', source: rsi },
  stochrsi: { name: 'Stochastic RSI', source: stochrsi },
  macd: { name: 'MACD', source: macd },
  atr: { name: 'Average True Range', source: atr },
  volumedelta: { name: 'Volume Delta', source: volumedelta },
  cvd: { name: 'Cumulative Volume Delta', source: cvd },
  vwap: { name: 'VWAP', source: vwap },
  avwap: { name: 'Anchored VWAP', source: avwap },
  keylevels: { name: 'Historical Key Levels', source: keylevels },
  swingmap: { name: 'Swing Structure Map', source: swingmap },
  sessions: { name: 'Trading Sessions', source: sessions },
  moon: { name: 'Moon Phases', source: moon },
  flow: { name: 'Net Taker Flow Marks', source: flowmarks },
};

/**
 * Built-in Frost Scripts offered beside native indicators in the picker (an id with a dot is never
 * one the server gives), including Flowsurface catalog & LiquidityMapperFast script parity.
 */
export const BUILT_IN: Record<string, { name: string; about: string; keywords: string; where: string; category?: Category }> = {
  // Flow & Positioning
  'tradoor.cvdaggregated': {
    name: 'CVD Aggregated',
    where: 'under candles',
    category: 'Flow and positioning',
    about: 'One coin’s cumulative volume delta on each exchange you tick, a line each, and their total, under the candles or in its own pane: perpetuals, spot or both, in coins or dollars.',
    keywords: 'cvd cumulative volume delta exchanges aggregate aggregated combined multi exchange screener perp spot binance bybit okx coinbase frost script',
  },
  'tradoor.cvddiv': {
    name: 'CVD + Auto Divergences',
    where: 'own pane',
    category: 'Flow and positioning',
    about: 'Cumulative Volume Delta with automatic pivot-confirmed bullish and bearish price-vs-CVD divergence segments (LMF style).',
    keywords: 'cvd delta divergence bull bear pivot orderflow lmf frost script',
  },
  'tradoor.flowmarks': {
    name: 'Net Taker Flow Marks',
    where: 'on candles',
    category: 'Flow and positioning',
    about: 'Bars whose net taker flow in dollars ran past a size, marked where they closed, the dot larger each time the flow doubles it.',
    keywords: 'flow net taker marks delta buyers sellers orderflow aggressor big minute dots frost script',
  },
  'tradoor.obv': {
    name: 'On-Balance Volume',
    where: 'own pane',
    category: 'Flow and positioning',
    about: 'A bar’s volume added when it closes up and taken away when it closes down, kept as a running total, with an SMA or EMA of it.',
    keywords: 'obv on balance volume flow accumulation distribution frost script',
  },
  'tradoor.whaleflow': {
    name: 'Whale Flow & Signals',
    where: 'own pane',
    category: 'Flow and positioning',
    about: 'Per-bar net executed whale USD (whale_buy minus whale_sell) across tracked venues, cumulative whale delta, and surge markers.',
    keywords: 'whale whales flow buy sell net cvd surge alert signal imbalance orderflow frost script',
  },
  'tradoor.volumediv': {
    name: 'Volume + Candle/Delta Divergence',
    where: 'own pane',
    category: 'Flow and positioning',
    about: 'Volume histogram colored by taker flow with amber alerts when candle direction conflicts with taker delta and 2σ anomaly caps (Flowsurface + LMF Highlights).',
    keywords: 'volume delta divergence conflict anomaly sigma highlights flowsurface lmf',
  },
  'tradoor.adline': {
    name: 'Accumulation / Distribution',
    where: 'own pane',
    category: 'Flow and positioning',
    about: 'Cumulative close-location-value weighted volume line with optional EMA (Flowsurface catalog).',
    keywords: 'ad accumulation distribution clv volume flowsurface',
  },
  'tradoor.cmf': {
    name: 'Chaikin Money Flow (CMF)',
    where: 'own pane',
    category: 'Flow and positioning',
    about: 'Money-flow volume ratio over the chosen window, measuring buying vs selling pressure (Flowsurface catalog).',
    keywords: 'cmf chaikin money flow buying selling pressure flowsurface',
  },
  'tradoor.chaikinosc': {
    name: 'Chaikin Oscillator',
    where: 'own pane',
    category: 'Flow and positioning',
    about: 'Fast EMA minus slow EMA of the Accumulation/Distribution line (Flowsurface catalog).',
    keywords: 'chaikin oscillator ad momentum volume flowsurface',
  },

  // Trend & Averages
  'tradoor.supertrend': {
    name: 'SuperTrend',
    where: 'on price',
    category: 'Trend and averages',
    about: 'ATR-based trailing stop line that flips trend direction on close crosses with Buy/Sell turn marks (Flowsurface catalog).',
    keywords: 'supertrend atr trailing stop trend flip flowsurface',
  },
  'tradoor.psar': {
    name: 'Parabolic SAR',
    where: 'on price',
    category: 'Trend and averages',
    about: 'Trailing stop-and-reverse dots that accelerate as a trend extends (Flowsurface catalog).',
    keywords: 'psar parabolic sar stop reverse trend dots flowsurface',
  },
  'tradoor.triplema': {
    name: 'Triple Moving Averages',
    where: 'on price',
    category: 'Trend and averages',
    about: 'Fast, medium, and slow EMA or SMA lines drawn together on price (Flowsurface bundled).',
    keywords: 'moving averages ma ema sma triple fast medium slow flowsurface',
  },

  // Volatility
  'tradoor.donchian': {
    name: 'Donchian Channels',
    where: 'on price',
    category: 'Volatility',
    about: 'Highest high, lowest low, and midpoint envelope over the chosen lookback (Flowsurface catalog).',
    keywords: 'donchian channel breakout high low envelope volatility flowsurface',
  },

  // VWAP
  'tradoor.rvwap': {
    name: 'Rolling VWAP (RVWAP)',
    where: 'on price',
    category: 'VWAP',
    about: 'Sliding-window VWAP that never resets, with optional ±1σ and ±2σ standard deviation bands (LMF style).',
    keywords: 'rvwap rolling vwap bands deviation sliding window lmf',
  },

  // Momentum
  'tradoor.rsidiv': {
    name: 'RSI + Auto Divergences',
    where: 'own pane',
    category: 'Momentum',
    about: 'Wilder RSI with Signal SMA and automatic Regular & Hidden bullish/bearish divergence segments (Flowsurface bundled).',
    keywords: 'rsi divergence regular hidden bull bear signal oscillator flowsurface',
  },
  'tradoor.adx': {
    name: 'ADX / DMI',
    where: 'own pane',
    category: 'Momentum',
    about: 'Average Directional Index with +DI and -DI measuring trend strength and direction (Flowsurface catalog).',
    keywords: 'adx dmi directional movement index trend strength +di -di flowsurface',
  },
  'tradoor.stochastic': {
    name: 'Stochastic Oscillator',
    where: 'own pane',
    category: 'Momentum',
    about: 'Classic %K and %D oscillator comparing close to the recent high-low range (Flowsurface catalog).',
    keywords: 'stochastic %k %d oscillator overbought oversold flowsurface',
  },
  'tradoor.cci': {
    name: 'Commodity Channel Index (CCI)',
    where: 'own pane',
    category: 'Momentum',
    about: 'Typical price distance from its SMA scaled by mean deviation with ±100 guides (Flowsurface catalog).',
    keywords: 'cci commodity channel index oscillator cyclical flowsurface',
  },
  'tradoor.mfi': {
    name: 'Money Flow Index (MFI)',
    where: 'own pane',
    category: 'Momentum',
    about: 'Volume-weighted RSI bounded 0–100 with 80/20 overbought/oversold guides (Flowsurface catalog).',
    keywords: 'mfi money flow index volume rsi oscillator flowsurface',
  },
  'tradoor.williamsr': {
    name: 'Williams %R',
    where: 'own pane',
    category: 'Momentum',
    about: 'Momentum oscillator measuring close relative to the lookback high on a -100 to 0 scale (Flowsurface catalog).',
    keywords: 'williams %r williamsr overbought oversold oscillator flowsurface',
  },
  'tradoor.aroon': {
    name: 'Aroon',
    where: 'own pane',
    category: 'Momentum',
    about: 'Aroon Up and Down measuring how recently the period high and low printed (Flowsurface catalog).',
    keywords: 'aroon up down trend oscillator flowsurface',
  },
  'tradoor.momentum': {
    name: 'Momentum',
    where: 'own pane',
    category: 'Momentum',
    about: 'Raw price difference close minus close N bars ago around a zero baseline (Flowsurface catalog).',
    keywords: 'momentum mom change oscillator flowsurface',
  },
  'tradoor.roc': {
    name: 'Rate of Change (ROC)',
    where: 'own pane',
    category: 'Momentum',
    about: 'Percentage price change over the chosen lookback period (Flowsurface catalog).',
    keywords: 'roc rate of change percent momentum oscillator flowsurface',
  },
  'tradoor.trix': {
    name: 'TRIX',
    where: 'own pane',
    category: 'Momentum',
    about: '1-bar percentage rate of change of a triple-smoothed EMA with signal line (Flowsurface catalog).',
    keywords: 'trix triple ema momentum oscillator signal flowsurface',
  },
  'tradoor.ultimateosc': {
    name: 'Ultimate Oscillator',
    where: 'own pane',
    category: 'Momentum',
    about: 'Multi-horizon (7/14/28) buying-pressure oscillator reducing single-period whipsaws (Flowsurface catalog).',
    keywords: 'ultimate oscillator uo buying pressure multi timeframe flowsurface',
  },

  // Levels & Structure
  'tradoor.pivots': {
    name: 'Standard Pivot Points',
    where: 'on price',
    category: 'Levels and structure',
    about: 'Classic floor-trader Pivot Point (PP), R1–R3 and S1–S3 anchored to the prior Day, Week, or Month (Flowsurface catalog).',
    keywords: 'pivot points pp r1 r2 r3 s1 s2 s3 support resistance floor flowsurface',
  },
  'tradoor.flatopen': {
    name: 'Flat Open Zones',
    where: 'on price',
    category: 'Levels and structure',
    about: 'Highlights open-drive candles with minimal or no tail as support/resistance boxes until price mitigates them (Flowsurface catalog).',
    keywords: 'flat open zones open drive marubozu support resistance boxes orderflow flowsurface',
  },
  'tradoor.volpivots': {
    name: 'Volume Pivot Zones',
    where: 'on price',
    category: 'Levels and structure',
    about: 'Marks local highest-volume bars as bullish/bearish support and resistance boxes until wick or close mitigation (Flowsurface catalog).',
    keywords: 'volume pivot zones high volume node support resistance boxes orderflow flowsurface',
  },
  'tradoor.barpatterns': {
    name: 'Bar Patterns (IN/OUT/BO/FAIL/REJ)',
    where: 'on price',
    category: 'Levels and structure',
    about: 'Marks inside bars, outside bars, inside-bar breakouts, failed breaks, and long-wick rejections (LMF script).',
    keywords: 'bar patterns inside outside breakout failed break rejection wick price action lmf',
  },
  'tradoor.whalevwap': {
    name: 'Whale & Buyer/Seller Split VWAP',
    where: 'on price',
    category: 'VWAP',
    about: 'Separate session or weekly VWAPs weighted by aggressive buyers vs sellers, or exclusively by executed whale buy vs whale sell USD (LMF VWAP).',
    keywords: 'whale vwap buyer seller split taker aggressive orderflow lmf',
  },
  'tradoor.stochheatmap': {
    name: 'Stochastic Heat Map (16-Row)',
    where: 'own pane',
    category: 'Momentum',
    about: 'Sixteen smoothed stochastic oscillators (lengths 4 to 210) rendered as color-coded heatmap rows with their consensus average line and optional candle coloring (LMF starter).',
    keywords: 'stochastic heatmap multi length oscillator ribbon bands lmf',
  },
  'tradoor.strongweak': {
    name: 'Strong & Weak Highs / Lows',
    where: 'on price',
    category: 'Levels and structure',
    about: 'Confirmed swing highs and lows classified as Strong (broke prior opposing swing) or Weak (unbroken sweep target), dynamically promoted on breaks until tested (LMF starter).',
    keywords: 'strong weak highs lows swing structure liquidity sweep untested mitigated lmf',
  },
  'tradoor.buyshare': {
    name: 'Taker Buy Share (%)',
    where: 'own pane',
    category: 'Flow and positioning',
    about: 'Percentage of bar volume executed by aggressive market buyers oscillating around 50% with EMA trend smoothing (LMF example).',
    keywords: 'buy share taker percentage aggressive flow ratio lmf',
  },
};

export const SCRIPTS: Record<string, string> = {
  'tradoor.cvdaggregated': cvdaggregated,
  'tradoor.cvddiv': cvddiv,
  'tradoor.flowmarks': flowmarks,
  'tradoor.obv': obv,
  'tradoor.whaleflow': whaleflow,
  'tradoor.volumediv': volumediv,
  'tradoor.adline': adline,
  'tradoor.cmf': cmf,
  'tradoor.chaikinosc': chaikinosc,
  'tradoor.supertrend': supertrend,
  'tradoor.psar': psar,
  'tradoor.triplema': triplema,
  'tradoor.donchian': donchian,
  'tradoor.rvwap': rvwap,
  'tradoor.rsidiv': rsidiv,
  'tradoor.adx': adx,
  'tradoor.stochastic': stochastic,
  'tradoor.cci': cci,
  'tradoor.mfi': mfi,
  'tradoor.williamsr': williamsr,
  'tradoor.aroon': aroon,
  'tradoor.momentum': momentum,
  'tradoor.roc': roc,
  'tradoor.trix': trix,
  'tradoor.ultimateosc': ultimateosc,
  'tradoor.pivots': pivots,
  'tradoor.flatopen': flatopen,
  'tradoor.volpivots': volpivots,
  'tradoor.barpatterns': barpatterns,
  'tradoor.whalevwap': whalevwap,
  'tradoor.stochheatmap': stochheatmap,
  'tradoor.strongweak': strongweak,
  'tradoor.buyshare': buyshare,
};

/** One of them, as the Community gives a script; not found, as it says so. */
export function builtIn(id: string): CommunityScript & { source: string } {
  const b = BUILT_IN[id];
  if (!b) throw Object.assign(new Error('no such script'), { status: 404 });
  return { id, name: b.name, source: SCRIPTS[id]!, about: b.about, preview: null, username: 'tradoor', updated: 0, created: 0 };
}

/** The built-ins a script cannot be written for, and why: each reads what a script is not given. */
export const UNWRITTEN: Record<string, string> = {
  liquidations: 'It reads the liquidations the exchanges report as they happen. A script is given the chart’s candles alone.',
  vpvr: 'It reads the bars on screen, which change as you scroll and zoom. A script works out each bar from the bars before it.',
  sessionvp: 'It builds recurring session profiles and naked POCs across visible sessions directly in the chart renderer.',
  vwaplevels: 'It reads hourly and daily bars the chart loads beside its own, back to the start of last year, so a minute chart has the year’s levels. A script is given the chart’s own bars alone.',
  oi: 'It reads open interest from the exchanges, beside the candles. A script is given the candles alone.',
};

/** To start from in the editor: the built-ins, and the catalog scripts. */
export const EXAMPLES: { name: string; source: string }[] = [
  { name: 'SuperTrend', source: supertrend },
  { name: 'RSI + Auto Divergences', source: rsidiv },
  { name: 'CVD + Auto Divergences', source: cvddiv },
  { name: 'Whale Flow & Signals', source: whaleflow },
  { name: 'Rolling VWAP', source: rvwap },
  { name: 'Whale & Buyer/Seller Split VWAP', source: whalevwap },
  { name: 'Stochastic Heat Map', source: stochheatmap },
  { name: 'Strong & Weak Highs / Lows', source: strongweak },
  { name: 'Taker Buy Share %', source: buyshare },
  { name: 'Flat Open Zones', source: flatopen },
  { name: 'Volume Pivot Zones', source: volpivots },
  ...Object.values(SOURCES),
  { name: 'CVD Aggregated', source: cvdaggregated },
  { name: 'On-Balance Volume', source: obv },
  { name: 'ADX / DMI', source: adx },
  { name: 'Stochastic Oscillator', source: stochastic },
  { name: 'Donchian Channels', source: donchian },
  { name: 'Parabolic SAR', source: psar },
  { name: 'Standard Pivot Points', source: pivots },
];

export const NEW_FORMULA = `// My indicator
// Lines that start with // are notes. Each line below is worked out on every bar.
input length = 20 min 2 max 500 "Length"
average = ema(close, length)
plot(average, "Average", blue)
mark(crossover(close, average), "Up", below, green)
`;
