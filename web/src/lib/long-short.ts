/**
 * Pure types, timeframe mapping, visible-range slicing, X-axis projection, y-scale bounds,
 * crosshair lookup, and API fetcher for the lazy Long/Short Ratio sub-pane.
 * Zero imports from worker.ts, WASM, or core app store so it splits cleanly into a lazy chunk.
 */

export type LongShortPeriod = '5m' | '15m' | '1h' | '4h' | '1d';

export const LONG_SHORT_PERIODS: readonly LongShortPeriod[] = ['5m', '15m', '1h', '4h', '1d'];

export type LongShortVenueId = 'okx' | 'bybit' | 'bitget' | 'binance';

export type LongShortScope = 'top_trader' | 'all_accounts';

export function longShortScopeLabel(scope?: LongShortScope): string | null {
  if (scope === 'top_trader') return 'Top traders';
  if (scope === 'all_accounts') return 'All accounts';
  return null;
}

export interface LongShortPoint {
  at: number;
  longRatio: number;
  shortRatio: number;
  ratio: number;
}

export interface CompositeLongShortPoint extends LongShortPoint {
  venues: number;
}

export interface LongShortVenue {
  id: LongShortVenueId | string;
  label: string;
  scope?: LongShortScope;
  ok: boolean;
  error: string | null;
  latest: LongShortPoint | null;
  points: LongShortPoint[];
}

export interface LongShortResponse {
  coin: string;
  period: LongShortPeriod;
  now: number;
  venues: LongShortVenue[];
  composite: CompositeLongShortPoint[];
}

export interface LongShortRange {
  from: number;
  to: number;
  /** Optional chart plot width (CSS px left of the price axis) for pixel-exact X alignment. */
  axisX?: number;
}

export interface SlicedLongShort {
  from: number;
  to: number;
  minRatio: number;
  maxRatio: number;
  composite: CompositeLongShortPoint[];
  venues: Record<string, LongShortPoint[]>;
}

export interface CrosshairVenueValue {
  id: string;
  label: string;
  ok: boolean;
  point: LongShortPoint | null;
}

export interface CrosshairReadout {
  at: number;
  composite: CompositeLongShortPoint | null;
  venues: CrosshairVenueValue[];
}

const PERIOD_STEP_MS: Record<LongShortPeriod, number> = {
  '5m': 5 * 60_000,
  '15m': 15 * 60_000,
  '1h': 3_600_000,
  '4h': 4 * 3_600_000,
  '1d': 86_400_000,
};

export function periodStepMs(period: LongShortPeriod): number {
  return PERIOD_STEP_MS[period];
}

/**
 * Maps any Tradoor chart timeframe (`1m`, `5m`, `15m`, `30m`, `1h`, `2h`, `4h`, `12h`, `1d`, `1w`, `1M`, ...)
 * onto the closest supported exchange Long/Short ratio period (`5m | 15m | 1h | 4h | 1d`).
 */
export function periodForTimeframe(tf: string): LongShortPeriod {
  const m = /^(\d+)([mhdwMHDW])$/.exec(tf.trim());
  if (!m) return '5m';
  const count = Number.parseInt(m[1]!, 10);
  if (!Number.isFinite(count) || count <= 0) return '5m';
  const unit = m[2]!;
  let minutes: number;
  switch (unit) {
    case 'm':
      minutes = count;
      break;
    case 'h':
    case 'H':
      minutes = count * 60;
      break;
    case 'd':
    case 'D':
      minutes = count * 1_440;
      break;
    case 'w':
    case 'W':
      minutes = count * 10_080;
      break;
    case 'M':
      minutes = count * 43_200;
      break;
    default:
      return '5m';
  }
  if (minutes <= 5) return '5m';
  if (minutes <= 30) return '15m';
  if (minutes <= 120) return '1h';
  if (minutes <= 720) return '4h';
  return '1d';
}

/**
 * Extracts an uppercase base coin token (`BTC`, `ETH`, `1000PEPE`) from a Tradoor market id
 * like `binance-perp:BTCUSDT`, `coinbase-spot:BTCUSD`, or a ratio market `a/b`.
 * Returns `''` for index series (`index:BTC_D`) which have no futures L/S ratio.
 */
export function coinFromMarket(market: string): string {
  const leg = market.split('/')[0]?.trim() ?? '';
  if (!leg) return '';
  const colon = leg.indexOf(':');
  const venue = colon >= 0 ? leg.slice(0, colon).toLowerCase() : '';
  if (venue === 'index') return '';
  const rawSymbol = (colon >= 0 ? leg.slice(colon + 1) : leg).toUpperCase();
  const stripped = rawSymbol.replace(/(USDT|USDC|USD|PERP|-SWAP|-PERP|-USDT|-USD)$/i, '');
  const clean = (stripped || rawSymbol).replace(/[^A-Z0-9]/g, '');
  if (!clean || clean.length > 20) return '';
  return clean === 'XBT' ? 'BTC' : clean;
}

function toMs(ts: number): number {
  return ts > 0 && ts < 1e11 ? ts * 1000 : ts;
}

function lowerBound<T extends LongShortPoint>(pts: readonly T[], target: number): number {
  let lo = 0;
  let hi = pts.length;
  while (lo < hi) {
    const mid = (lo + hi) >>> 1;
    if (pts[mid]!.at < target) lo = mid + 1;
    else hi = mid;
  }
  return lo;
}

function upperBound<T extends LongShortPoint>(pts: readonly T[], target: number): number {
  let lo = 0;
  let hi = pts.length;
  while (lo < hi) {
    const mid = (lo + hi) >>> 1;
    if (pts[mid]!.at <= target) lo = mid + 1;
    else hi = mid;
  }
  return lo - 1;
}

function sliceSeries<T extends LongShortPoint>(pts: readonly T[], from: number, to: number): T[] {
  if (pts.length === 0) return [];
  const first = lowerBound(pts, from);
  const last = upperBound(pts, to);
  if (first <= last) {
    const start = Math.max(0, first - 1);
    const end = Math.min(pts.length - 1, last + 1);
    return pts.slice(start, end + 1);
  }
  // If the visible window sits strictly between two consecutive points, include both so the segment crosses the viewport.
  if (last >= 0 && first < pts.length) {
    return [pts[last]!, pts[first]!];
  }
  return [];
}

function computeBounds(
  composite: readonly CompositeLongShortPoint[],
  venues: Record<string, LongShortPoint[]>,
  from: number,
  to: number,
): { minRatio: number; maxRatio: number } {
  let minIn = Number.POSITIVE_INFINITY;
  let maxIn = Number.NEGATIVE_INFINITY;
  let minAll = Number.POSITIVE_INFINITY;
  let maxAll = Number.NEGATIVE_INFINITY;

  const visit = (pts: readonly LongShortPoint[]) => {
    for (const p of pts) {
      if (!Number.isFinite(p.ratio)) continue;
      if (p.ratio < minAll) minAll = p.ratio;
      if (p.ratio > maxAll) maxAll = p.ratio;
      if (p.at >= from && p.at <= to) {
        if (p.ratio < minIn) minIn = p.ratio;
        if (p.ratio > maxIn) maxIn = p.ratio;
      }
    }
  };

  visit(composite);
  for (const pts of Object.values(venues)) visit(pts);

  const hasIn = Number.isFinite(minIn) && Number.isFinite(maxIn);
  const hasAny = Number.isFinite(minAll) && Number.isFinite(maxAll);
  if (!hasIn && !hasAny) {
    return { minRatio: 0.75, maxRatio: 1.25 };
  }

  // Always include 1.0 equilibrium in y-scale bounds.
  const rawMin = Math.min(1.0, hasIn ? minIn : minAll);
  const rawMax = Math.max(1.0, hasIn ? maxIn : maxAll);
  const span = rawMax - rawMin;
  const pad = span < 0.05 ? 0.12 : Math.max(0.06, span * 0.14);
  return {
    minRatio: Math.max(0.05, rawMin - pad),
    maxRatio: rawMax + pad,
  };
}

/**
 * Slices composite & enabled venue series to the chart's visible `[from, to]` range
 * (or the full fetched window when `range` is null/undefined) and computes y-scale bounds
 * that always frame the `1.0` equilibrium line.
 */
export function sliceLongShort(
  data: LongShortResponse,
  range?: LongShortRange | null,
  visibleVenues?: ReadonlySet<string> | null,
): SlicedLongShort {
  const isVisible = (id: string) => (visibleVenues ? visibleVenues.has(id) : true);
  const hasRange = !!range && Number.isFinite(range.from) && Number.isFinite(range.to) && range.to > range.from;

  let from: number;
  let to: number;
  let composite: CompositeLongShortPoint[];
  const venues: Record<string, LongShortPoint[]> = {};

  if (hasRange) {
    from = toMs(range!.from);
    to = toMs(range!.to);
    composite = sliceSeries(data.composite, from, to);
    for (const v of data.venues) {
      venues[v.id] = v.ok && isVisible(v.id) ? sliceSeries(v.points, from, to) : [];
    }
  } else {
    composite = data.composite.slice();
    let minAt = Number.POSITIVE_INFINITY;
    let maxAt = Number.NEGATIVE_INFINITY;
    const scan = (pts: readonly LongShortPoint[]) => {
      if (pts.length === 0) return;
      const first = pts[0]!.at;
      const last = pts[pts.length - 1]!.at;
      if (first < minAt) minAt = first;
      if (last > maxAt) maxAt = last;
    };
    scan(composite);
    for (const v of data.venues) {
      const pts = v.ok && isVisible(v.id) ? v.points.slice() : [];
      venues[v.id] = pts;
      scan(pts);
    }
    const step = periodStepMs(data.period);
    if (!Number.isFinite(minAt) || !Number.isFinite(maxAt)) {
      to = data.now || Date.now();
      from = to - step * 30;
    } else if (minAt === maxAt) {
      from = minAt - step;
      to = maxAt + step;
    } else {
      from = minAt;
      to = maxAt;
    }
  }

  const { minRatio, maxRatio } = computeBounds(composite, venues, from, to);
  return { from, to, minRatio, maxRatio, composite, venues };
}

function closestPoint<T extends LongShortPoint>(pts: readonly T[], target: number): T | null {
  if (pts.length === 0) return null;
  const idx = lowerBound(pts, target);
  if (idx <= 0) return pts[0]!;
  if (idx >= pts.length) return pts[pts.length - 1]!;
  const before = pts[idx - 1]!;
  const after = pts[idx]!;
  return Math.abs(after.at - target) < Math.abs(before.at - target) ? after : before;
}

/**
 * Finds the nearest composite & per-venue L/S readings for a hovered timestamp.
 * Venues whose data does not cover the snapped timestamp (within `maxSnapMs ?? periodStepMs`)
 * report `point: null` rather than returning an out-of-window point.
 */
export function nearestLongShort(
  data: LongShortResponse,
  targetAt: number,
  maxSnapMs?: number,
): CrosshairReadout | null {
  if (!Number.isFinite(targetAt)) return null;
  const targetMs = toMs(targetAt);
  const step = periodStepMs(data.period);
  const venueTolerance = maxSnapMs ?? step;

  let composite = closestPoint(data.composite, targetMs);
  if (composite && maxSnapMs !== undefined && Math.abs(composite.at - targetMs) > maxSnapMs) {
    composite = null;
  }

  let anchorAt: number | null = composite ? composite.at : null;
  if (anchorAt === null) {
    let bestDist = Number.POSITIVE_INFINITY;
    for (const v of data.venues) {
      if (!v.ok || v.points.length === 0) continue;
      const pt = closestPoint(v.points, targetMs);
      if (!pt) continue;
      const dist = Math.abs(pt.at - targetMs);
      if (maxSnapMs !== undefined && dist > maxSnapMs) continue;
      if (dist < bestDist) {
        bestDist = dist;
        anchorAt = pt.at;
      }
    }
  }
  if (anchorAt === null) return null;

  const venues: CrosshairVenueValue[] = data.venues.map((v) => {
    if (!v.ok || v.points.length === 0) {
      return { id: v.id, label: v.label, ok: v.ok, point: null };
    }
    const pt = closestPoint(v.points, anchorAt);
    const matched = pt && Math.abs(pt.at - anchorAt) <= venueTolerance ? pt : null;
    return { id: v.id, label: v.label, ok: v.ok, point: matched };
  });

  return { at: anchorAt, composite, venues };
}

/** Projects a timestamp (ms) linearly onto `[0, plotWidth]` for the visible `[from, to]` window. */
export function projectLongShortX(at: number, from: number, to: number, plotWidth: number): number {
  const span = to - from;
  if (!(span > 0) || !(plotWidth > 0)) return 0;
  return ((at - from) / span) * plotWidth;
}

/** Maps a plot-area pixel `x` in `[0, plotWidth]` back to a timestamp (ms) in `[from, to]`. */
export function timeAtLongShortX(x: number, from: number, to: number, plotWidth: number): number {
  if (!(plotWidth > 0) || !(to > from)) return from;
  return from + (x / plotWidth) * (to - from);
}

/** Fetches cached multi-venue Long/Short ratios from `/api/long-short`. */
export async function fetchLongShort(
  coin: string,
  period: LongShortPeriod,
  signal?: AbortSignal,
): Promise<LongShortResponse> {
  const url = `/api/long-short?coin=${encodeURIComponent(coin)}&period=${encodeURIComponent(period)}`;
  const res = await fetch(url, {
    method: 'GET',
    headers: { accept: 'application/json' },
    signal,
  });
  let body: unknown = null;
  try {
    body = await res.json();
  } catch {
    throw new Error(res.ok ? 'invalid L/S JSON response' : `L/S request failed (${res.status})`);
  }
  if (!res.ok) {
    const msg = (body as { error?: unknown } | null)?.error;
    throw new Error(typeof msg === 'string' ? msg : `L/S request failed (${res.status})`);
  }
  return body as LongShortResponse;
}
