/**
 * Pure, deterministic Whale Watcher signal detectors and chart mark packer:
 *  - `SweepAggregator`: merges same-venue, same-side fills within 150–250ms into sweeps.
 *  - `BookWhaleTracker`: detects resting whale walls, wall absorption, and pulled spoofs from L2 Book state.
 *  - `clusterForChart`: filters, clusters higher-timeframe hits, and packs stride-6 Float64Array for Option A WebGL2.
 */
import { formatPrice, formatTurnover } from './format';
import { parseMarket } from './markets';
import {
  isStablecoinFlowFor,
  packWhaleFlags,
  shortWallet,
  type HlWhalePosition,
  type WhaleEvent,
  type WhaleKind,
  type WhaleSide,
} from './whale-types';

export const DEFAULT_SWEEP_WINDOW_MS = 220;
export const CAPTURE_MIN_USD = 25_000;
const MAX_CHART_MARKS = 900;

/**
 * Fuzzy deduplication between direct browser trade/book/liq streams and server
 * history/SSE events whose sweep flush boundaries can differ by a few hundred ms.
 */
export function isNearDuplicate(a: WhaleEvent, b: WhaleEvent): boolean {
  if (a.id === b.id) return true;
  if (a.market !== b.market || a.side !== b.side) return false;
  const sameKind =
    a.kind === b.kind ||
    ((a.kind === 'print' || a.kind === 'sweep') && (b.kind === 'print' || b.kind === 'sweep'));
  if (!sameKind) return false;
  const dt = Math.abs(a.at - b.at);
  if (a.kind === 'liquidation') {
    if (dt > 2_000) return false;
    const ratio = Math.max(a.usd, b.usd) / Math.max(1, Math.min(a.usd, b.usd));
    return ratio <= 1.05;
  }
  const isBook = a.kind === 'wall' || a.kind === 'absorption' || a.kind === 'spoof';
  if (dt > (isBook ? 15_000 : 1_500)) return false;
  const pDiff = Math.abs(a.price - b.price) / Math.max(a.price, b.price, 1e-9);
  if (pDiff > (isBook ? 0.002 : 0.001)) return false;
  const ratio = Math.max(a.usd, b.usd) / Math.max(1, Math.min(a.usd, b.usd));
  return ratio <= (isBook ? 1.35 : 1.2);
}

interface PendingSweep {
  market: string;
  venue: string;
  coin: string;
  marketKind: 'spot' | 'perp';
  side: WhaleSide;
  firstAt: number;
  lastAt: number;
  localAt: number;
  price: number;
  endPrice: number;
  qty: number;
  usd: number;
  prints: number;
}

export interface SweepOptions {
  windowMs?: number;
  minUsd?: number;
}

/**
 * Aggregates rapid same-venue, same-side trade prints within a 150–250ms window
 * into single aggressive prints or multi-level sweeps.
 */
export class SweepAggregator {
  private readonly open = new Map<string, PendingSweep>();
  private readonly windowMs: number;
  private readonly minUsd: number;
  private seq = 0;

  constructor(
    private readonly emit: (ev: WhaleEvent) => void,
    options?: SweepOptions,
  ) {
    this.windowMs = options?.windowMs ?? DEFAULT_SWEEP_WINDOW_MS;
    this.minUsd = options?.minUsd ?? CAPTURE_MIN_USD;
  }

  push(market: string, coin: string, time: number, price: number, qty: number, buy: boolean, localNow = Date.now()): void {
    if (!Number.isFinite(price) || price <= 0 || !Number.isFinite(qty) || qty <= 0) return;
    const ref = parseMarket(market);
    if (!ref || ref.venue === 'index') return;
    const side: WhaleSide = buy ? 'buy' : 'sell';
    const key = `${market}|${side}`;
    const usd = price * qty;
    const held = this.open.get(key);
    if (held) {
      const gap = Math.abs(time - held.lastAt);
      const span = Math.abs(time - held.firstAt);
      if (gap <= this.windowMs && span <= this.windowMs * 2.5) {
        held.qty += qty;
        held.usd += usd;
        held.endPrice = price;
        held.lastAt = Math.max(held.lastAt, time);
        held.localAt = localNow;
        held.prints += 1;
        return;
      }
      this.finish(key, held);
    }
    this.open.set(key, {
      market,
      venue: ref.venue,
      coin,
      marketKind: ref.venue.endsWith('-spot') ? 'spot' : 'perp',
      side,
      firstAt: time,
      lastAt: time,
      localAt: localNow,
      price,
      endPrice: price,
      qty,
      usd,
      prints: 1,
    });
  }

  flushExpired(localNow = Date.now()): void {
    for (const [key, b] of this.open) {
      if (localNow - b.localAt >= this.windowMs) this.finish(key, b);
    }
  }

  flushAll(): void {
    for (const [key, b] of [...this.open]) this.finish(key, b);
  }

  private finish(key: string, b: PendingSweep): void {
    this.open.delete(key);
    if (b.usd < this.minUsd) return;
    const moved = Math.abs(b.endPrice - b.price) > 0;
    const kind: WhaleKind = b.prints >= 2 && (moved || b.prints >= 3) ? 'sweep' : 'print';
    const id = `tr:${b.market}:${b.side[0]}:${b.firstAt}:${Math.round(b.usd)}:${b.prints}:${++this.seq}`;
    this.emit({
      id,
      at: b.firstAt,
      coin: b.coin,
      market: b.market,
      venue: b.venue,
      marketKind: b.marketKind,
      kind,
      side: b.side,
      price: b.price,
      endPrice: moved ? b.endPrice : undefined,
      usd: b.usd,
      qty: b.qty,
      prints: b.prints,
    });
  }
}

export interface BookLike {
  readonly bids: Map<number, number>;
  readonly asks: Map<number, number>;
  pulled(price: number, now: number): number;
  tick(): number;
}

interface TrackedWall {
  side: WhaleSide;
  price: number;
  peakUsd: number;
  lastUsd: number;
  lastQty: number;
  firstSeen: number;
  lastSeen: number;
  absorbedUsd: number;
  wallEmittedAt: number;
  absorbEmittedAt: number;
}

export interface BookWhaleOptions {
  /** Minimum resting notional to track a level as a whale wall (coin-aware default: BTC $500K, ETH $250K, others $150K). */
  wallMinUsd?: number;
  /** Minimum dwell time before announcing a resting whale wall (default 4s). */
  dwellMs?: number;
  /** Maximum distance from mid-price to monitor (default 2%). */
  reachPct?: number;
  /** Proximity to mid for spoof detection when a wall vanishes (default 0.35%). */
  spoofNearPct?: number;
  /** Minimum aggressive USD hitting a wall to trigger absorption (default $75K). */
  absorbMinUsd?: number;
}

const SPOOF_COOLDOWN_MS = 60_000;
const WALL_COOLDOWN_MS = 60_000;

function defaultWallMinUsd(coin: string): number {
  const c = coin.toUpperCase();
  if (c === 'BTC') return 500_000;
  if (c === 'ETH') return 250_000;
  return 150_000;
}

/**
 * Watches a live L2 `Book` and matching trade prints on one market to emit
 * discrete resting whale walls, absorption defenses, and pulled spoof events.
 */
export class BookWhaleTracker {
  private readonly walls = new Map<string, TrackedWall>();
  private readonly wallCooldown = new Map<string, number>();
  private readonly spoofCooldown = new Map<string, number>();
  /** Recent aggressive trade USD by price bucket (kept for 2.5s for fill vs spoof correlation). */
  private readonly recentFills: { at: number; price: number; usd: number; buy: boolean }[] = [];
  private readonly wallMinUsd: number;
  private readonly dwellMs: number;
  private readonly reachPct: number;
  private readonly spoofNearPct: number;
  private readonly absorbMinUsd: number;
  private readonly venue: string;
  private readonly marketKind: 'spot' | 'perp';
  private lastStep = 0;

  constructor(
    readonly market: string,
    readonly coin: string,
    options?: BookWhaleOptions,
  ) {
    const ref = parseMarket(market);
    this.venue = ref?.venue ?? 'binance-perp';
    this.marketKind = this.venue.endsWith('-spot') ? 'spot' : 'perp';
    this.wallMinUsd = options?.wallMinUsd ?? defaultWallMinUsd(coin);
    this.dwellMs = options?.dwellMs ?? 4_000;
    this.reachPct = options?.reachPct ?? 0.02;
    this.spoofNearPct = options?.spoofNearPct ?? 0.0035;
    this.absorbMinUsd = options?.absorbMinUsd ?? 75_000;
  }

  /** Record an aggressive fill on this market to correlate wall absorption vs spoofing. */
  notePrint(at: number, price: number, qty: number, buy: boolean): void {
    const usd = price * qty;
    if (!Number.isFinite(usd) || usd <= 0) return;
    this.recentFills.push({ at, price, usd, buy });
    if (this.recentFills.length > 1_200) this.recentFills.splice(0, this.recentFills.length - 800);
    // Credit opposing resting wall if price is at/adjacent to a tracked wall.
    // A sell print (buy === false) hits a resting BID wall (side === 'buy').
    const wallSide: WhaleSide = buy ? 'sell' : 'buy';
    for (const w of this.walls.values()) {
      if (w.side !== wallSide) continue;
      if (Math.abs(price - w.price) <= Math.max(w.price * 0.0003, this.lastStep, 1e-9)) {
        w.absorbedUsd += usd;
      }
    }
  }

  /** Sample the live L2 book and emit newly confirmed walls, absorptions, or spoofs. */
  sample(book: BookLike, now: number, emit: (ev: WhaleEvent) => void): void {
    if (book.bids.size === 0 || book.asks.size === 0) return;
    let bestBid = 0;
    let bestAsk = Number.POSITIVE_INFINITY;
    for (const p of book.bids.keys()) if (p > bestBid) bestBid = p;
    for (const p of book.asks.keys()) if (p < bestAsk) bestAsk = p;
    if (!(bestBid > 0 && Number.isFinite(bestAsk) && bestAsk >= bestBid)) return;
    const mid = (bestBid + bestAsk) / 2;
    const maxDist = mid * this.reachPct;
    const tick = book.tick() || mid * 0.0001;

    // Trim old fill history (> 2.5s).
    const fillCutoff = now - 2_500;
    while (this.recentFills.length > 0 && this.recentFills[0]!.at < fillCutoff) this.recentFills.shift();

    // Aggregate deep books into price buckets and apply an adaptive median multiplier
    // so normal resting liquidity on deep majors doesn't spam walls/spoofs every second.
    const useBuckets = book.bids.size + book.asks.size > 12;
    const upperCoin = this.coin.toUpperCase();
    const step = useBuckets
      ? upperCoin === 'BTC'
        ? 10
        : upperCoin === 'ETH'
          ? 1
          : Math.max(tick, mid * 0.0005)
      : 0;
    this.lastStep = step;

    const buckets = new Map<string, { side: WhaleSide; price: number; qty: number; usd: number; wp: number; idTag: string }>();
    const collectSide = (levels: Map<number, number>, side: WhaleSide) => {
      for (const [price, qty] of levels) {
        if (!(qty > 0) || Math.abs(price - mid) > maxDist) continue;
        const usd = price * qty;
        if (useBuckets) {
          const b = Math.round(price / step);
          const key = `${side}:b${b}`;
          const cur = buckets.get(key);
          if (cur) {
            cur.usd += usd;
            cur.qty += qty;
            cur.wp += price * usd;
          } else {
            buckets.set(key, { side, price, qty, usd, wp: price * usd, idTag: String(b * step) });
          }
        } else {
          buckets.set(`${side}:${price}`, { side, price, qty, usd, wp: price * usd, idTag: String(price) });
        }
      }
    };
    collectSide(book.bids, 'buy');
    collectSide(book.asks, 'sell');

    let wallCutoff = this.wallMinUsd;
    if (buckets.size >= 8) {
      const sizes: number[] = [];
      for (const b of buckets.values()) sizes.push(b.usd);
      sizes.sort((a, b) => a - b);
      const medianBucketUsd = sizes[Math.floor(sizes.length / 2)]!;
      wallCutoff = Math.max(this.wallMinUsd, medianBucketUsd * 4);
    }

    const seen = new Set<string>();
    for (const [key, b] of buckets) {
      if (b.usd < wallCutoff) continue;
      const price = b.usd > 0 ? b.wp / b.usd : b.price;
      seen.add(key);
      let w = this.walls.get(key);
      if (!w) {
        w = {
          side: b.side,
          price,
          peakUsd: b.usd,
          lastUsd: b.usd,
          lastQty: b.qty,
          firstSeen: now,
          lastSeen: now,
          absorbedUsd: 0,
          wallEmittedAt: 0,
          absorbEmittedAt: 0,
        };
        this.walls.set(key, w);
      } else {
        w.price = price;
        w.peakUsd = Math.max(w.peakUsd, b.usd);
        w.lastUsd = b.usd;
        w.lastQty = b.qty;
        w.lastSeen = now;
      }
      const dwell = now - w.firstSeen;
      const lastWall = this.wallCooldown.get(key);
      const wallReady = (w.wallEmittedAt === 0 || now - w.wallEmittedAt >= WALL_COOLDOWN_MS) && (lastWall === undefined || now - lastWall >= WALL_COOLDOWN_MS);
      if (dwell >= this.dwellMs && wallReady) {
        w.wallEmittedAt = now;
        this.wallCooldown.set(key, now);
        emit({
          id: `wall:${this.market}:${b.side[0]}:${b.idTag}:${Math.floor(now / WALL_COOLDOWN_MS)}`,
          at: now,
          coin: this.coin,
          market: this.market,
          venue: this.venue,
          marketKind: this.marketKind,
          kind: 'wall',
          side: b.side,
          price,
          usd: b.usd,
          qty: b.qty,
          label: `${b.side === 'buy' ? 'Bid' : 'Ask'} wall resting ${Math.round(dwell / 1_000)}s`,
        });
      }
      // Absorption: heavy opposing fills hitting this wall while >= 40% of peak resting liquidity remains intact.
      if (
        w.absorbedUsd >= Math.max(this.absorbMinUsd, w.peakUsd * 0.45) &&
        b.usd >= w.peakUsd * 0.4 &&
        (w.absorbEmittedAt === 0 || now - w.absorbEmittedAt >= 30_000)
      ) {
        const absorbed = w.absorbedUsd;
        w.absorbEmittedAt = now;
        w.absorbedUsd = 0;
        emit({
          id: `abs:${this.market}:${b.side[0]}:${b.idTag}:${Math.floor(now / 30_000)}`,
          at: now,
          coin: this.coin,
          market: this.market,
          venue: this.venue,
          marketKind: this.marketKind,
          kind: 'absorption',
          side: b.side,
          price,
          usd: absorbed,
          qty: absorbed / price,
          label: `Absorbed $${formatTurnover(absorbed)} into $${formatTurnover(b.usd)} ${b.side === 'buy' ? 'bid' : 'ask'} wall`,
        });
      }
    }

    // Inspect previously tracked walls that shrank dramatically or disappeared -> check for spoofing / pull.
    const fillTol = Math.max(tick * 1.5, step);
    for (const [key, w] of [...this.walls]) {
      if (seen.has(key)) continue;
      const curBucket = buckets.get(key);
      const nowUsd = curBucket
        ? curBucket.usd
        : (w.side === 'buy' ? (book.bids.get(w.price) ?? 0) : (book.asks.get(w.price) ?? 0)) * w.price;
      const droppedUsd = w.peakUsd - nowUsd;
      const near = Math.abs(w.price - mid) <= mid * this.spoofNearPct;
      const lastSpoof = this.spoofCooldown.get(key);
      const spoofReady = lastSpoof === undefined || now - lastSpoof >= SPOOF_COOLDOWN_MS;
      if (spoofReady && nowUsd < w.peakUsd * 0.3 && droppedUsd >= wallCutoff * 0.7 && now - w.firstSeen >= 2_000 && near) {
        // Sum aggressive opposing fills at this level in the last 1.6s.
        const matchedUsd = this.recentFills
          .filter((f) => now - f.at <= 1_600 && (w.side === 'buy' ? !f.buy : f.buy) && Math.abs(f.price - w.price) <= Math.max(fillTol, w.price * 0.0002))
          .reduce((s, f) => s + f.usd, 0);
        const unfilledRatio = Math.max(0, Math.min(1, 1 - matchedUsd / droppedUsd));
        const pulledCoins = book.pulled(w.price, now);
        if (unfilledRatio >= 0.75 && (pulledCoins < 0 || matchedUsd < droppedUsd * 0.2)) {
          this.spoofCooldown.set(key, now);
          emit({
            id: `spoof:${this.market}:${w.side[0]}:${w.price}:${now}`,
            at: now,
            coin: this.coin,
            market: this.market,
            venue: this.venue,
            marketKind: this.marketKind,
            kind: 'spoof',
            side: w.side,
            price: w.price,
            usd: droppedUsd,
            qty: droppedUsd / w.price,
            label: `Pulled ${Math.round(unfilledRatio * 100)}% unfilled as price approached`,
          });
        }
      }
      if (nowUsd < wallCutoff * 0.5 || now - w.lastSeen > 15_000) {
        this.walls.delete(key);
      }
    }

    if (this.spoofCooldown.size > 400) {
      for (const [k, ts] of this.spoofCooldown) {
        if (now - ts >= SPOOF_COOLDOWN_MS) this.spoofCooldown.delete(k);
      }
    }
    if (this.wallCooldown.size > 400) {
      for (const [k, ts] of this.wallCooldown) {
        if (now - ts >= WALL_COOLDOWN_MS) this.wallCooldown.delete(k);
      }
    }
  }
}

export interface ChartWhaleItem {
  /** Representative event (or merged summary for higher-TF clusters). */
  event: WhaleEvent;
  /** Constituent events when clustered on higher timeframes (`length >= 1`). */
  events: WhaleEvent[];
}

export interface ClusterOptions {
  market: string;
  coin: string;
  scope: 'market' | 'coin';
  minUsd: number;
  hiddenKinds: ReadonlySet<WhaleKind>;
  barMs: number;
  replayAt: number | null;
  /** Current chart price used to anchor USDT/USDC stablecoin on-chain pins on BTC/ETH charts. */
  anchorPrice?: number;
  /** Wall-clock ms when the chart opened this coin; only newer mega-whales trigger live ripples. */
  liveSince?: number;
  /** Enable 60fps mega-whale shockwave ripples on the feed overlay. */
  ripples?: boolean;
  /** Honor `prefers-reduced-motion: reduce` with a static opacity pulse. */
  reducedMotion?: boolean;
  /** Optional visible chart time range `[from, to]` (ms) so past-candle marks are never sliced away. */
  visibleRange?: { from: number; to: number } | null;
}

/** Coin-aware USD floor for triggering a live mega-whale chart ripple. */
export function megaRippleUsd(coin: string, minUsd: number): number {
  const base = coin === 'BTC' ? 250_000 : coin === 'ETH' ? 200_000 : 150_000;
  return Math.max(base, minUsd * 2.5);
}

/**
 * Bucket executed whale flow (`print`, `sweep`, `absorption`, `liquidation`) into
 * sorted 1-minute `[minTime, buyUsd, sellUsd, ...]` triples for Frost Script's
 * `whale_buy` and `whale_sell` columns. Works cleanly on every chart timeframe.
 */
export function packWhaleFlow(
  all: readonly WhaleEvent[],
  opts: { market: string; coin: string; scope: 'market' | 'coin'; minUsd: number; replayAt: number | null },
): Float64Array {
  const buckets = new Map<number, [number, number]>();
  for (const ev of all) {
    if (ev.at <= 1 || !Number.isFinite(ev.usd) || ev.usd < opts.minUsd) continue;
    if (ev.kind === 'wall' || ev.kind === 'spoof' || ev.kind === 'onchain_flow') continue;
    if (opts.scope === 'market') {
      if (ev.market !== opts.market) continue;
    } else if (ev.coin !== opts.coin) {
      continue;
    }
    if (opts.replayAt !== null && ev.at >= opts.replayAt) continue;
    const minTime = Math.floor(ev.at / 60_000) * 60_000;
    let pair = buckets.get(minTime);
    if (!pair) {
      pair = [0, 0];
      buckets.set(minTime, pair);
    }
    if (ev.side === 'buy') pair[0] += ev.usd;
    else pair[1] += ev.usd;
  }
  if (buckets.size === 0) return new Float64Array(0);
  const times = [...buckets.keys()].sort((a, b) => a - b);
  const out = new Float64Array(times.length * 3);
  for (let i = 0; i < times.length; i++) {
    const t = times[i]!;
    const [b, s] = buckets.get(t)!;
    const o = i * 3;
    out[o] = t;
    out[o + 1] = b;
    out[o + 2] = s;
  }
  return out;
}

/**
 * Filter events for one chart, cluster dense prints/sweeps/liquidations on higher
 * timeframes (`×N · $X.XM`), deduplicate resting walls by level, and pack the flat
 * stride-6 Float64Array consumed by `ChartEngine::set_whales`.
 */
export function clusterForChart(all: readonly WhaleEvent[], opts: ClusterOptions): { items: ChartWhaleItem[]; flat: Float64Array } {
  const filtered: WhaleEvent[] = [];
  for (const ev of all) {
    if (opts.scope === 'market') {
      if (ev.market !== opts.market) continue;
    } else if (ev.coin !== opts.coin && !isStablecoinFlowFor(ev, opts.coin)) {
      continue;
    }
    if (ev.usd < opts.minUsd && !ev.id.startsWith('agg:')) continue;
    if (opts.hiddenKinds.has(ev.kind)) continue;
    if (opts.replayAt !== null && ev.at >= opts.replayAt) continue;
    filtered.push(ev);
  }
  if (filtered.length === 0) return { items: [], flat: new Float64Array(0) };

  // Oldest first for deterministic bucketing and engine binary search.
  filtered.sort((a, b) => a.at - b.at);

  // Deduplicate resting wall bands to latest snapshot per (side, price) so bands don't stack.
  const latestWall = new Map<string, WhaleEvent>();
  const nonWalls: WhaleEvent[] = [];
  for (const ev of filtered) {
    if (ev.kind === 'wall') {
      latestWall.set(`${ev.side}:${ev.price}`, ev);
    } else {
      nonWalls.push(ev);
    }
  }

  const items: ChartWhaleItem[] = [];
  const barCluster = opts.barMs >= 3 * 60_000;

  if (!barCluster) {
    for (const ev of nonWalls) items.push({ event: ev, events: [ev] });
  } else {
    const clusters = new Map<string, { bucketStart: number; list: WhaleEvent[] }>();
    const standalone: WhaleEvent[] = [];
    for (const ev of nonWalls) {
      if (ev.kind === 'print' || ev.kind === 'sweep' || ev.kind === 'liquidation') {
        const group = ev.kind === 'liquidation' ? 'liq' : 'flow';
        const bucket = Math.floor(ev.at / opts.barMs);
        const key = `${group}:${ev.side}:${bucket}`;
        const cur = clusters.get(key);
        if (cur) cur.list.push(ev);
        else clusters.set(key, { bucketStart: bucket * opts.barMs, list: [ev] });
      } else {
        standalone.push(ev);
      }
    }
    for (const ev of standalone) items.push({ event: ev, events: [ev] });
    for (const { bucketStart, list: group } of clusters.values()) {
      if (group.length === 1) {
        items.push({ event: group[0]!, events: group });
        continue;
      }
      let usd = 0;
      let qty = 0;
      let vwapNum = 0;
      let prints = 0;
      let hasSweep = false;
      let biggest = group[0]!;
      let minP = Number.POSITIVE_INFINITY;
      let maxP = 0;
      for (const e of group) {
        usd += e.usd;
        qty += e.qty;
        vwapNum += e.price * e.usd;
        prints += e.prints ?? 1;
        if (e.kind === 'sweep') hasSweep = true;
        if (e.usd > biggest.usd) biggest = e;
        minP = Math.min(minP, e.price, e.endPrice ?? e.price);
        maxP = Math.max(maxP, e.price, e.endPrice ?? e.price);
      }
      const rep: WhaleEvent = {
        ...biggest,
        // Snap clustered higher-TF marks to candle open so Buy/Sell bubbles sit squarely on their candle.
        at: bucketStart,
        kind: biggest.kind === 'liquidation' ? 'liquidation' : hasSweep ? 'sweep' : 'print',
        price: usd > 0 ? vwapNum / usd : biggest.price,
        endPrice: hasSweep && maxP > minP ? (biggest.side === 'buy' ? maxP : minP) : undefined,
        usd,
        qty,
        prints,
      };
      items.push({ event: rep, events: group });
    }
  }

  const wallItems: ChartWhaleItem[] = [];
  for (const w of latestWall.values()) wallItems.push({ event: w, events: [w] });

  let capped: ChartWhaleItem[];
  const range = opts.visibleRange;
  const nonWallCap = Math.max(64, MAX_CHART_MARKS - wallItems.length);
  if (range && Number.isFinite(range.from) && Number.isFinite(range.to) && range.to > range.from && items.length > nonWallCap) {
    const pad = Math.max(opts.barMs * 10, 15 * 60_000);
    const lo = range.from - pad;
    const hi = range.to + pad;
    const inView: ChartWhaleItem[] = [];
    const outside: ChartWhaleItem[] = [];
    for (const item of items) {
      if (item.event.at >= lo && item.event.at <= hi) inView.push(item);
      else outside.push(item);
    }
    let kept: ChartWhaleItem[];
    if (inView.length >= nonWallCap) {
      // Keep the most significant whales across the entire visible range instead of dropping older candles.
      kept = inView.sort((a, b) => b.event.usd - a.event.usd).slice(0, nonWallCap);
    } else {
      const center = (range.from + range.to) / 2;
      outside.sort((a, b) => Math.abs(a.event.at - center) - Math.abs(b.event.at - center));
      kept = [...inView, ...outside.slice(0, nonWallCap - inView.length)];
    }
    capped = [...kept, ...wallItems].sort((a, b) => a.event.at - b.event.at);
  } else {
    const combined = [...items, ...wallItems].sort((a, b) => a.event.at - b.event.at);
    capped = combined.length > MAX_CHART_MARKS ? combined.slice(combined.length - MAX_CHART_MARKS) : combined;
  }

  const flat = new Float64Array(capped.length * 6);
  const allowRipple = opts.ripples !== false && opts.replayAt === null && opts.liveSince !== undefined;
  const megaFloor = allowRipple ? megaRippleUsd(opts.coin, opts.minUsd) : Infinity;
  const rippleCutoff = (opts.liveSince ?? Infinity) - 3_000;
  const reduced = opts.reducedMotion === true;
  for (let i = 0; i < capped.length; i++) {
    const { event: e, events } = capped[i]!;
    const count = events.length > 1 ? Math.max(events.length, e.prints ?? events.length) : e.prints ?? 1;
    const o = i * 6;
    const plotPrice = isStablecoinFlowFor(e, opts.coin) && opts.anchorPrice && opts.anchorPrice > 0 ? opts.anchorPrice : e.price;
    const ripple = allowRipple && !e.id.startsWith('agg:') && e.at >= rippleCutoff && e.at > 1 && e.kind !== 'wall' && e.kind !== 'spoof' && e.usd >= megaFloor;
    flat[o] = e.at;
    flat[o + 1] = plotPrice;
    flat[o + 2] = e.endPrice ?? 0;
    flat[o + 3] = e.usd;
    flat[o + 4] = packWhaleFlags(e.kind, e.side, e.venue, count, ripple, reduced);
    flat[o + 5] = i;
  }
  return { items: capped, flat };
}

/**
 * Append tracked Hyperliquid whale entry & liquidation horizontal level bands onto an
 * existing `clusterForChart` result without touching core engine/WASM bundles.
 */
export function appendHlPositionLevels(
  packed: { items: ChartWhaleItem[]; flat: Float64Array },
  positions: readonly HlWhalePosition[],
  opts: { coin: string; minUsd: number; anchorPrice?: number; maxPositions?: number },
): { items: ChartWhaleItem[]; flat: Float64Array } {
  const maxPos = opts.maxPositions ?? 4;
  const minFloor = Math.max(opts.minUsd, 50_000);
  const top = positions
    .filter((p) => p.coin === opts.coin && p.notionalUsd >= minFloor && p.entryPx > 0)
    .sort((a, b) => b.notionalUsd - a.notionalUsd)
    .slice(0, maxPos);
  if (top.length === 0) return packed;

  const extra: ChartWhaleItem[] = [];
  for (const pos of top) {
    const short = shortWallet(pos.wallet);
    const who = pos.label && pos.label !== short && !pos.label.startsWith('HL Whale ') ? pos.label : short;
    const dir = pos.side === 'long' ? 'Long' : 'Short';
    const pnlSign = pos.unrealizedPnl >= 0 ? '+' : '-';
    const pnlStr = `${pnlSign}$${formatTurnover(Math.abs(pos.unrealizedPnl))}`;
    const levStr = pos.leverage != null && pos.leverage > 0 ? `${pos.leverage.toFixed(1)}x` : '';
    const entryEv: WhaleEvent = {
      id: `hl-entry:${pos.wallet}:${pos.coin}`,
      at: 1,
      coin: pos.coin,
      market: `hyperliquid-perp:${pos.coin}USD`,
      venue: 'hyperliquid-perp',
      marketKind: 'perp',
      kind: 'wall',
      side: pos.side === 'long' ? 'buy' : 'sell',
      price: pos.entryPx,
      usd: pos.notionalUsd,
      qty: Math.abs(pos.sizeCoins),
      wallet: pos.wallet,
      label: `HL ${dir} Entry · ${who}${levStr ? ` · ${levStr}` : ''} · uPnL ${pnlStr}`,
    };
    extra.push({ event: entryEv, events: [entryEv] });

    const refPx = opts.anchorPrice && opts.anchorPrice > 0 ? opts.anchorPrice : pos.entryPx;
    if (
      pos.liquidationPx !== null &&
      Number.isFinite(pos.liquidationPx) &&
      pos.liquidationPx > 0 &&
      Math.abs(pos.liquidationPx - refPx) / refPx <= 0.35
    ) {
      const liqEv: WhaleEvent = {
        id: `hl-liq:${pos.wallet}:${pos.coin}`,
        at: 1,
        coin: pos.coin,
        market: `hyperliquid-perp:${pos.coin}USD`,
        venue: 'hyperliquid-perp',
        marketKind: 'perp',
        kind: 'wall',
        side: pos.side === 'long' ? 'sell' : 'buy',
        price: pos.liquidationPx,
        usd: pos.notionalUsd,
        qty: Math.abs(pos.sizeCoins),
        wallet: pos.wallet,
        label: `HL ${dir} Liq · ${who} · Entry ${formatPrice(pos.entryPx)}${levStr ? ` · ${levStr}` : ''}`,
      };
      extra.push({ event: liqEv, events: [liqEv] });
    }
  }

  const baseLen = packed.items.length;
  const items = [...packed.items, ...extra];
  const flat = new Float64Array(items.length * 6);
  flat.set(packed.flat);
  for (let i = 0; i < extra.length; i++) {
    const idx = baseLen + i;
    const e = extra[i]!.event;
    const o = idx * 6;
    flat[o] = e.at;
    flat[o + 1] = e.price;
    flat[o + 2] = 0;
    flat[o + 3] = e.usd;
    flat[o + 4] = packWhaleFlags('wall', e.side, e.venue, 1);
    flat[o + 5] = idx;
  }
  return { items, flat };
}
