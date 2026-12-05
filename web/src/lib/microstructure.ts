/**
 * Shared types, API clients, projection math, and anomaly highlights (`mean + k*sigma`)
 * for WhaleTape's synchronized microstructure sub-panes & chart overlays
 * (LiquidityMapperFast + Flowsurface indicator parity).
 */
import { tfMs } from './timeframes';

export type OrderflowPaneId =
  | 'nlns'
  | 'depth'
  | 'spread'
  | 'sizeflow'
  | 'funding'
  | 'tradecount'
  | 'baranalysis'
  | 'depthbands'
  | 'absprofile'
  | 'oiprofile'
  | 'liqlevels';

export interface OrderflowPaneMeta {
  id: OrderflowPaneId;
  name: string;
  short: string;
  where: 'own pane' | 'on price';
  keywords: string;
  about: string;
}

export const ORDERFLOW_PANES: readonly OrderflowPaneMeta[] = [
  {
    id: 'nlns',
    name: 'OI Attribution (NL/NS)',
    short: 'NL/NS',
    where: 'own pane',
    keywords: 'nlns nl ns open interest new longs new shorts closed positioning attribution lmf',
    about: 'Minute-by-minute per-venue ΔOI attributed to taker flow: New Longs and Shorts Closed above zero, New Shorts and Longs Closed below, with cumulative net positioning.',
  },
  {
    id: 'depth',
    name: 'Book Depth & Liquidity Tracker (LT)',
    short: 'Depth / LT',
    where: 'own pane',
    keywords: 'depth book imbalance liquidity tracker lt 10bp 50bp 250bp terraces orderbook lmf flowsurface',
    about: 'Historical ±0.5%, ±1.0% and ±2.5% resting bid/ask depth terraces plus exponentially distance-weighted Liquidity Tracker (10/50/250bp) lines and imbalance view.',
  },
  {
    id: 'spread',
    name: 'Bid-Ask Spread',
    short: 'Spread',
    where: 'own pane',
    keywords: 'spread bps ticks orderbook liquidity heatmap flowsurface',
    about: 'Live and historical top-of-book bid-ask spread over time in basis points, with sigma anomaly highlights.',
  },
  {
    id: 'sizeflow',
    name: 'Size-Tiered Flow (Whale vs Retail)',
    short: 'Size Flow',
    where: 'own pane',
    keywords: 'size flow history whale retail mid spot perp cvd cohorts dot rows lmf',
    about: 'Cumulative and per-bar taker flow split across Retail, Mid and Whale order sizes and Spot vs Perp markets, with 1m/5m/15m/60m buy/sell balance lamps.',
  },
  {
    id: 'funding',
    name: 'Funding Rate & Premium',
    short: 'Funding',
    where: 'own pane',
    keywords: 'funding rate premium basis perpetual hyperliquid binance bybit okx bitget deribit lmf',
    about: 'Multi-venue 8h-normalized perpetual funding rates and Hyperliquid premium across six exchanges, with the standard -0.04% to +0.06% base-rate clamp band.',
  },
  {
    id: 'tradecount',
    name: 'Order / Trade Count',
    short: 'Trades',
    where: 'own pane',
    keywords: 'trade count orders activity flowsurface histogram',
    about: 'Per-bar reconstructed market-order count across tracked venues with rolling mean + kσ anomaly highlights.',
  },
  {
    id: 'baranalysis',
    name: 'Bar Analysis Table',
    short: 'Bar Stats',
    where: 'own pane',
    keywords: 'bar analysis table stats buy sell total delta percent flowsurface lmf',
    about: 'Aligned per-bar Buy, Sell, Total, Delta and Delta% table strip under regular candlestick charts without switching to full footprint mode.',
  },
  {
    id: 'depthbands',
    name: 'Book Depth Bands',
    short: 'Depth Bands',
    where: 'on price',
    keywords: 'depth bands liquidity envelope askdepth biddepth book wall distance lmf',
    about: 'Shows how far $10M / $50M / $100M (coin-scaled) of resting asks above price and bids below price reach from the close. Wide bands mean a thin book.',
  },
  {
    id: 'absprofile',
    name: 'Absorption & Liquidation Profiles',
    short: 'Abs / Liq VP',
    where: 'on price',
    keywords: 'absorption profile liquidation profile price levels right edge passive iceberg lmf',
    about: 'Right-edge horizontal price profiles of passive iceberg absorption (buy vs sell) and forced liquidations (long vs short) over the visible chart range.',
  },
  {
    id: 'oiprofile',
    name: 'OI-by-Price Profile',
    short: 'OI Profile',
    where: 'on price',
    keywords: 'oi open interest price profile opened closed positioning right edge lmf',
    about: 'Right-edge horizontal profile showing where aggregated Open Interest was opened (green) vs closed (purple) across price levels in the visible range.',
  },
  {
    id: 'liqlevels',
    name: 'Standing Liquidation Map (±25%)',
    short: 'Liq Map',
    where: 'on price',
    keywords: 'liquidation map levels standing cluster hyperliquid leverage ladder heatmap lmf',
    about: 'Right-edge standing long/short liquidation cluster ladder (±25% around mark) combining live Hyperliquid whale liquidation prices and OI leverage-tier estimates.',
  },
];

export const ORDERFLOW_SUBPANE_IDS: readonly OrderflowPaneId[] = ['nlns', 'depth', 'spread', 'sizeflow', 'funding', 'tradecount', 'baranalysis'];
export const ORDERFLOW_OVERLAY_IDS: readonly OrderflowPaneId[] = ['depthbands', 'absprofile', 'oiprofile', 'liqlevels'];
const VALID_OF_SET = new Set<string>(ORDERFLOW_PANES.map((p) => p.id));

export function parseOfPanes(raw: string | undefined): OrderflowPaneId[] {
  if (!raw) return [];
  const out: OrderflowPaneId[] = [];
  for (const part of raw.split(',')) {
    const id = part.trim();
    if (VALID_OF_SET.has(id) && !out.includes(id as OrderflowPaneId)) {
      out.push(id as OrderflowPaneId);
    }
  }
  return out;
}

export function toggleOfPane(raw: string | undefined, id: OrderflowPaneId): string {
  const cur = parseOfPanes(raw);
  const next = cur.includes(id) ? cur.filter((x) => x !== id) : [...cur, id];
  return next.join(',');
}

export function stepForTimeframe(timeframe: string): number {
  const ms = tfMs(timeframe);
  if (ms <= 60_000) return 60_000;
  if (ms <= 3 * 60_000) return 3 * 60_000;
  if (ms <= 5 * 60_000) return 5 * 60_000;
  if (ms <= 15 * 60_000) return 15 * 60_000;
  if (ms <= 30 * 60_000) return 30 * 60_000;
  if (ms <= 60 * 60_000) return 60 * 60_000;
  return 240 * 60_000;
}

// ---------------------------------------------------------------- Series Types

export interface SyncRange {
  from: number;
  to: number;
  axisX?: number;
  p0?: number;
  p500?: number;
  p1000?: number;
}

export interface NlNsSeriesPoint {
  t: number;
  newLongsUsd: number;
  newShortsUsd: number;
  longsClosedUsd: number;
  shortsClosedUsd: number;
  netOiChangeUsd: number;
  netPositionUsd: number;
  cumNetPositionUsd: number;
  takerBackedPct: number;
}

export interface NlNsSeriesResponse {
  coin: string;
  stepMs: number;
  venuesCovered: number;
  points: NlNsSeriesPoint[];
}

export interface DepthSeriesPoint {
  t: number;
  spreadBps: number;
  /** `[0.5%, 1.0%, 2.5%]` as `[bidUsd, askUsd, imbalance]` */
  bands: [[number, number, number], [number, number, number], [number, number, number]];
  /** `[10bp, 50bp, 250bp]` as `[bidUsd, askUsd, skew]` */
  lt: [[number, number, number], [number, number, number], [number, number, number]];
  /** `[$10M, $50M, $100M]` (scaled) as `[bidPrice, askPrice]` */
  envelopes: [[number, number], [number, number], [number, number]];
}

export interface DepthSeriesResponse {
  coin: string;
  market: string;
  stepMs: number;
  bandBps: [number, number, number];
  ltHalfLivesBp: [number, number, number];
  envelopeUsd: [number, number, number];
  points: DepthSeriesPoint[];
}

export interface FlowDotRow {
  label: string;
  buyUsd: number;
  sellUsd: number;
  buyShare: number;
  recordedMins: number;
  windowMins: number;
}

export interface SizeFlowSeriesPoint {
  t: number;
  retailSpot: number;
  retailPerp: number;
  midSpot: number;
  midPerp: number;
  whaleSpot: number;
  whalePerp: number;
  cumRetailSpot: number;
  cumRetailPerp: number;
  cumMidSpot: number;
  cumMidPerp: number;
  cumWhaleSpot: number;
  cumWhalePerp: number;
  buyUsd: number;
  sellUsd: number;
  orders: number;
}

export interface SizeFlowSeriesResponse {
  coin: string;
  stepMs: number;
  midCutoffUsd: number;
  whaleCutoffUsd: number;
  dotRows: FlowDotRow[];
  sizeDots: FlowDotRow[];
  points: SizeFlowSeriesPoint[];
}

export interface VenueFlowPoint {
  t: number;
  spotCvd: number;
  perpCvd: number;
}

export interface VenueFlowRow {
  id: string;
  label: string;
  grossUsd: number;
  spotNetUsd: number;
  perpNetUsd: number;
  hasSpot: boolean;
  hasPerp: boolean;
  stale5m: boolean;
  points: VenueFlowPoint[];
}

export interface VenueFlowSeriesResponse {
  coin: string;
  windowMin: number;
  now: number;
  dotRows: FlowDotRow[];
  sizeDots: FlowDotRow[];
  aggregate: VenueFlowRow | null;
  venues: VenueFlowRow[];
}

export interface FundingPoint {
  at: number;
  rate8h: number;
  premium8h?: number;
}

export interface FundingCompositePoint {
  at: number;
  rate8h: number;
  premium8h?: number;
  venues: number;
}

export interface FundingVenueSeries {
  id: string;
  label: string;
  intervalHours: number;
  ok: boolean;
  error: string | null;
  latest: FundingPoint | null;
  points: FundingPoint[];
}

export interface FundingResponse {
  coin: string;
  now: number;
  baseRate8h: number;
  clampBand: [number, number];
  venues: FundingVenueSeries[];
  composite: FundingCompositePoint[];
}

export interface PriceProfileBin {
  price: number;
  buyUsd: number;
  sellUsd: number;
}

export interface PriceProfilesResponse {
  coin: string;
  from: number;
  to: number;
  step: number;
  absorption: PriceProfileBin[];
  liquidations: PriceProfileBin[];
  oi: PriceProfileBin[];
}

export interface LiqLevelBin {
  price: number;
  longLiqUsd: number;
  shortLiqUsd: number;
  cumLongUsd: number;
  cumShortUsd: number;
  hlTrackedUsd: number;
}

export interface LiqLevelsResponse {
  coin: string;
  mark: number;
  reachPct: number;
  step: number;
  hlPositionsCount: number;
  longTotalUsd: number;
  shortTotalUsd: number;
  bins: LiqLevelBin[];
}

// ---------------------------------------------------------------- API Clients

async function getJson<T>(url: string, signal?: AbortSignal): Promise<T> {
  const res = await fetch(url, { signal });
  if (!res.ok) {
    let msg = `HTTP ${res.status}`;
    try {
      const b = (await res.json()) as { error?: string };
      if (b?.error) msg = b.error;
    } catch {
      // ignore
    }
    throw new Error(msg);
  }
  return (await res.json()) as T;
}

export function fetchNlNsSeries(coin: string, stepMs: number, from?: number, to?: number, signal?: AbortSignal): Promise<NlNsSeriesResponse> {
  const qs = new URLSearchParams({ coin, step: String(stepMs) });
  if (from !== undefined && Number.isFinite(from)) qs.set('from', String(Math.floor(from)));
  if (to !== undefined && Number.isFinite(to)) qs.set('to', String(Math.ceil(to)));
  return getJson(`/api/whales/series/nlns?${qs}`, signal);
}

export function fetchDepthSeries(coin: string, stepMs: number, from?: number, to?: number, signal?: AbortSignal): Promise<DepthSeriesResponse> {
  const qs = new URLSearchParams({ coin, step: String(stepMs) });
  if (from !== undefined && Number.isFinite(from)) qs.set('from', String(Math.floor(from)));
  if (to !== undefined && Number.isFinite(to)) qs.set('to', String(Math.ceil(to)));
  return getJson(`/api/whales/series/depth?${qs}`, signal);
}

export function fetchSizeFlowSeries(coin: string, stepMs: number, from?: number, to?: number, signal?: AbortSignal): Promise<SizeFlowSeriesResponse> {
  const qs = new URLSearchParams({ coin, step: String(stepMs) });
  if (from !== undefined && Number.isFinite(from)) qs.set('from', String(Math.floor(from)));
  if (to !== undefined && Number.isFinite(to)) qs.set('to', String(Math.ceil(to)));
  return getJson(`/api/whales/series/size-flow?${qs}`, signal);
}

export function fetchVenueFlowSeries(coin: string, windowMin = 60, signal?: AbortSignal): Promise<VenueFlowSeriesResponse> {
  const qs = new URLSearchParams({ coin, windowMin: String(windowMin) });
  return getJson(`/api/whales/series/venue-flow?${qs}`, signal);
}

export function fetchFundingRates(coin: string, signal?: AbortSignal): Promise<FundingResponse> {
  return getJson(`/api/funding?coin=${encodeURIComponent(coin)}`, signal);
}

export function fetchLiqLevels(coin: string, mark?: number, reachPct = 25, bins = 80, signal?: AbortSignal): Promise<LiqLevelsResponse> {
  const qs = new URLSearchParams({ coin, reachPct: String(reachPct), bins: String(bins) });
  if (mark !== undefined && Number.isFinite(mark) && mark > 0) qs.set('mark', String(mark));
  return getJson(`/api/whales/liq-levels?${qs}`, signal);
}

export function fetchPriceProfiles(coin: string, from: number, to: number, bins = 60, signal?: AbortSignal): Promise<PriceProfilesResponse> {
  const qs = new URLSearchParams({
    coin,
    from: String(Math.floor(from)),
    to: String(Math.ceil(to)),
    bins: String(bins),
  });
  return getJson(`/api/whales/profiles?${qs}`, signal);
}

// ---------------------------------------------------------------- Highlights (mean + k*sigma)

export interface AnomalyResult {
  threshold: Float64Array;
  sigma: Float64Array;
  flag: Uint8Array;
}

/**
 * LiquidityMapperFast `anomaly.ts` rule: a bar stands out when it exceeds `mean + mult * sd`
 * of the `length` preceding bars (never raising its own threshold; warmup >= 12 finite bars).
 */
export function computeAnomalies(values: ArrayLike<number>, length = 72, mult = 2.0, warmup = 12): AnomalyResult {
  const n = values.length;
  const threshold = new Float64Array(n).fill(Number.NaN);
  const sigma = new Float64Array(n).fill(Number.NaN);
  const flag = new Uint8Array(n);
  for (let i = 0; i < n; i++) {
    const start = Math.max(0, i - length);
    let count = 0;
    let sum = 0;
    for (let j = start; j < i; j++) {
      const v = values[j]!;
      if (Number.isFinite(v)) {
        sum += v;
        count++;
      }
    }
    if (count < warmup) continue;
    const mean = sum / count;
    let sq = 0;
    for (let j = start; j < i; j++) {
      const v = values[j]!;
      if (Number.isFinite(v)) sq += (v - mean) * (v - mean);
    }
    const sd = Math.sqrt(sq / count);
    const thr = mean + mult * sd;
    threshold[i] = thr;
    const cur = values[i]!;
    if (!Number.isFinite(cur)) continue;
    sigma[i] = sd > 0 ? (cur - mean) / sd : 0;
    if (cur > thr) flag[i] = 1;
  }
  return { threshold, sigma, flag };
}

// ---------------------------------------------------------------- Canvas Projection & Theme Helpers

export function projectTimeX(t: number, from: number, to: number, width: number): number {
  const span = to - from;
  if (!(span > 0) || !(width > 0)) return 0;
  return ((t - from) / span) * width;
}

export function timeAtX(x: number, from: number, to: number, width: number): number {
  if (!(width > 0)) return from;
  return from + (x / width) * (to - from);
}

export interface SubpanePalette {
  bg: string;
  surface: string;
  surface2: string;
  border: string;
  text: string;
  muted: string;
  dim: string;
  bull: string;
  bear: string;
  warn: string;
  font: string;
  light: boolean;
}

export function colorLuminance(color: string): number | null {
  const c = color.trim();
  const hex = /^#([0-9a-f]{3}|[0-9a-f]{6})$/i.exec(c);
  if (hex) {
    const raw = hex[1]!;
    const r = raw.length === 3 ? parseInt(raw[0]! + raw[0]!, 16) : parseInt(raw.slice(0, 2), 16);
    const g = raw.length === 3 ? parseInt(raw[1]! + raw[1]!, 16) : parseInt(raw.slice(2, 4), 16);
    const b = raw.length === 3 ? parseInt(raw[2]! + raw[2]!, 16) : parseInt(raw.slice(4, 6), 16);
    return (0.299 * r + 0.587 * g + 0.114 * b) / 255;
  }
  const rgb = /^rgba?\(\s*([\d.]+)[,\s]+([\d.]+)[,\s]+([\d.]+)/i.exec(c);
  if (rgb) {
    const r = Number(rgb[1]);
    const g = Number(rgb[2]);
    const b = Number(rgb[3]);
    if (Number.isFinite(r) && Number.isFinite(g) && Number.isFinite(b)) return (0.299 * r + 0.587 * g + 0.114 * b) / 255;
  }
  return null;
}

// ---------------------------------------------------------------- Absorption Square Clustering (LMF absorption.ts)

export interface AbsorptionSquareInput {
  id: string;
  side: 'buy' | 'sell';
  x: number;
  y: number;
  usd: number;
  price: number;
  at: number;
  venue: string;
}

export interface AbsorptionSquareCluster {
  side: 'buy' | 'sell';
  x: number;
  y: number;
  usd: number;
  sizePx: number;
  count: number;
  lead: AbsorptionSquareInput;
}

export const ABS_MIN_PX = 7;
export const ABS_MAX_PX = 20;
export const ABS_NEAR_PX = 12;

/**
 * Area-scaled square size (`sqrt(usd / maxUsd)` clamped to `[ABS_MIN_PX, ABS_MAX_PX]`)
 * and proximity merging (`ABS_NEAR_PX` per side, largest first), matching LMF `absorption.ts`.
 */
export function clusterAbsorptionSquares(
  inputs: readonly AbsorptionSquareInput[],
  minUsd = 0,
): AbsorptionSquareCluster[] {
  const filtered = inputs.filter((m) => m.usd >= minUsd && Number.isFinite(m.x) && Number.isFinite(m.y));
  if (filtered.length === 0) return [];
  filtered.sort((a, b) => b.usd - a.usd);
  const clusters: { side: 'buy' | 'sell'; x: number; y: number; usd: number; count: number; lead: AbsorptionSquareInput }[] = [];
  for (const m of filtered) {
    let joined = false;
    for (const c of clusters) {
      if (c.side === m.side && Math.abs(c.x - m.x) <= ABS_NEAR_PX && Math.abs(c.y - m.y) <= ABS_NEAR_PX) {
        c.usd += m.usd;
        c.count += 1;
        joined = true;
        break;
      }
    }
    if (!joined) {
      clusters.push({ side: m.side, x: m.x, y: m.y, usd: m.usd, count: 1, lead: m });
    }
  }
  const largest = Math.max(...clusters.map((c) => c.usd), 1);
  return clusters.map((c) => ({
    ...c,
    sizePx: Math.max(ABS_MIN_PX, Math.round(ABS_MAX_PX * Math.sqrt(Math.min(1, c.usd / largest)))),
  }));
}
