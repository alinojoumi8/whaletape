/**
 * Lazy Whale Watcher live streaming hub (Track 1):
 *  - Cross-venue aggressive prints & multi-level sweeps across all reachable exchanges
 *    for a coin via prints-only `listenPrints()` (auto-respects `reach.ts` geoblock skipping).
 *  - Large liquidations via existing `holdTape()` (`liquidation-tape.ts`).
 *  - Active-market L2 Book resting whale walls, absorption & spoofing via shared `holdFlow()`.
 *  - IndexedDB ring hydration & cross-tab sync via `whale-store.ts`.
 *  - Optional rate-limited audio/desktop alerts via lazy `alert-ring.ts`.
 */
import { createSignal, type Accessor } from 'solid-js';
import { createStore } from 'solid-js/store';
import type { SocketState } from '../engine/streams';
import { catalog, json as apiJson, type Product } from './api';
import { coinOf } from './liquidation-venues';
import { holdTape, releaseTape, type TapeHit } from './liquidation-tape';
import { parseMarket, VENUES } from './markets';
import { holdFlow, listenPrints, releaseFlow } from './orderflow';
import { resolveOther } from './other-markets';
import { formatPrice, formatTurnover } from './format';
import { BookWhaleTracker, CAPTURE_MIN_USD, isNearDuplicate, SweepAggregator } from './whale-detector';
import { onRemoteWhales, persistWhales, readWhales } from './whale-store';
import { WHALE_KINDS, whaleVenueLabel, type HlWhaleSnapshot, type WhaleEvent, type WhaleKind } from './whale-types';

const MAX_IN_MEMORY = 2_500;
const MAX_SEEN_IDS = 6_000;
const MAX_SEEN_LIQ = 2_000;
const LINGER_MS = 5 * 60_000;
const MAX_COIN_VENUES = 14;
const ALERT_COOLDOWN_MS = 10_000;

/** Perpetual venues whose canonical Tradoor symbols are USD-quoted (`BTCUSD`) rather than USDT (`BTCUSDT`). */
const USD_QUOTED_PERP_VENUES: ReadonlySet<string> = new Set([
  'hyperliquid-perp',
  'lighter-perp',
  'kraken-perp',
  'deribit-perp',
  'bitstamp-perp',
]);

export interface CoinVenueInfo {
  venue: string;
  market: string;
  quoteVolume24h: number;
}

const [events, setEvents] = createSignal<WhaleEvent[]>([]);
const [venueStatus, setVenueStatus] = createStore<Record<string, SocketState>>({});
const [serverLive, setServerLive] = createSignal(false);
const seenIds = new Set<string>();
let hydrated = false;
let hydrating: Promise<void> | null = null;
let alertMinUsd = 0;
let lastAlertAt = 0;

/** All captured whale events (newest first). */
export const whaleEvents: Accessor<WhaleEvent[]> = events;
/** Live socket status by market id (`binance-perp:BTCUSDT`). */
export const whaleVenueStatus = venueStatus;
/** Whether the server 48h history / SSE stream is reachable and active. */
export const whaleServerLive: Accessor<boolean> = serverLive;

/** Set the global alert threshold for sound/desktop notifications (0 = muted). */
export function setWhaleAlertThreshold(minUsd: number): void {
  alertMinUsd = minUsd;
}

function maybeAlert(ev: WhaleEvent): void {
  if (alertMinUsd <= 0 || ev.usd < alertMinUsd) return;
  const now = Date.now();
  if (now - lastAlertAt < ALERT_COOLDOWN_MS) return;
  lastAlertAt = now;
  const sideText = ev.side === 'buy' ? 'BUY' : 'SELL';
  const title = `Whale ${ev.kind.toUpperCase()} · ${ev.coin} $${formatTurnover(ev.usd)}`;
  const body = `${sideText} on ${whaleVenueLabel(ev.venue)} @ ${formatPrice(ev.price)}`;
  void import('./alert-ring').then(({ ring }) => {
    ring(now, title, body, () => {});
  });
}

function isValidEvent(raw: unknown): raw is WhaleEvent {
  if (!raw || typeof raw !== 'object') return false;
  const e = raw as Partial<WhaleEvent>;
  return (
    typeof e.id === 'string' &&
    e.id.length > 0 &&
    typeof e.at === 'number' &&
    Number.isFinite(e.at) &&
    typeof e.coin === 'string' &&
    typeof e.market === 'string' &&
    typeof e.venue === 'string' &&
    (e.marketKind === 'spot' || e.marketKind === 'perp' || e.marketKind === 'onchain') &&
    typeof e.kind === 'string' &&
    (WHALE_KINDS as readonly string[]).includes(e.kind as WhaleKind) &&
    (e.side === 'buy' || e.side === 'sell') &&
    typeof e.price === 'number' &&
    Number.isFinite(e.price) &&
    e.price > 0 &&
    typeof e.usd === 'number' &&
    Number.isFinite(e.usd) &&
    e.usd > 0 &&
    typeof e.qty === 'number' &&
    Number.isFinite(e.qty)
  );
}

function rememberSeenId(id: string): void {
  seenIds.add(id);
  if (seenIds.size > MAX_SEEN_IDS) {
    for (const old of seenIds) {
      seenIds.delete(old);
      if (seenIds.size <= MAX_SEEN_IDS) break;
    }
  }
}

function ingest(incoming: readonly WhaleEvent[], persist: boolean): void {
  const existing = events();
  const fresh: WhaleEvent[] = [];
  for (const ev of incoming) {
    if (seenIds.has(ev.id)) continue;
    let dup = false;
    for (const prev of existing) {
      if (Math.abs(prev.at - ev.at) > 15_000) {
        if (prev.at < ev.at - 15_000) break;
        continue;
      }
      if (isNearDuplicate(prev, ev)) {
        dup = true;
        break;
      }
    }
    if (!dup) {
      for (const prev of fresh) {
        if (isNearDuplicate(prev, ev)) {
          dup = true;
          break;
        }
      }
    }
    rememberSeenId(ev.id);
    if (!dup) fresh.push(ev);
  }
  if (fresh.length === 0) return;
  setEvents((prev) => {
    const merged = [...fresh, ...prev].sort((a, b) => b.at - a.at);
    if (merged.length > MAX_IN_MEMORY) {
      const dropped = merged.splice(MAX_IN_MEMORY);
      for (const d of dropped) seenIds.delete(d.id);
    }
    return merged;
  });
  if (persist) {
    persistWhales(fresh);
    for (const ev of fresh) maybeAlert(ev);
  }
}

onRemoteWhales((list) => ingest(list, false));

export function hydrateWhales(): Promise<void> {
  if (hydrated) return Promise.resolve();
  hydrating ??= readWhales()
    .then((rows) => {
      hydrated = true;
      ingest(rows, false);
    })
    .catch(() => {
      hydrated = true;
    });
  return hydrating;
}

/** Resolve the normalized coin symbol for any canonical Tradoor market id. */
export function whaleCoinOf(market: string, products?: readonly Product[]): string {
  const ref = parseMarket(market);
  if (!ref) return 'BTC';
  const prod = products?.find((p) => p.market === market);
  if (prod) return coinOf(prod.base).replace(/x10{2,}$/, '');
  const stripped = ref.symbol.replace(/(USDT|USDC|USD|PERP|-SWAP|-PERP|-USD|-USDT)$/i, '');
  return coinOf(stripped || ref.symbol).replace(/x10{2,}$/, '');
}

/** Resolve all reachable spot & perp markets for `market`'s coin across Tradoor's venues, sorted by 24h volume. */
export function coinMarkets(market: string, products: readonly Product[]): CoinVenueInfo[] {
  const out: CoinVenueInfo[] = [];
  const seen = new Set<string>();
  const byMarket = new Map(products.map((p) => [p.market, p]));
  for (const venue of VENUES) {
    if (venue === 'index') continue;
    const resolved = resolveOther(venue, market, products);
    if (!resolved || seen.has(resolved)) continue;
    seen.add(resolved);
    out.push({
      venue,
      market: resolved,
      quoteVolume24h: byMarket.get(resolved)?.quoteVolume24h ?? 0,
    });
  }
  // Always ensure the requested market itself is first if valid.
  const ownRef = parseMarket(market);
  if (ownRef && ownRef.venue !== 'index' && !seen.has(market)) {
    out.unshift({ venue: ownRef.venue, market, quoteVolume24h: Number.POSITIVE_INFINITY });
  }
  out.sort((a, b) => (a.market === market ? -1 : b.market === market ? 1 : b.quoteVolume24h - a.quoteVolume24h));
  return out.slice(0, MAX_COIN_VENUES);
}

// ---------------------------------------------------------------- Coin print + liq subscriptions

interface CoinWatcher {
  coin: string;
  anchorMarket: string;
  users: number;
  linger: ReturnType<typeof setTimeout> | undefined;
  venues: Accessor<CoinVenueInfo[]>;
  close(): void;
}

const coinWatchers = new Map<string, CoinWatcher>();

function openCoinWatcher(coin: string, anchorMarket: string): CoinWatcher {
  const [venues, setVenues] = createSignal<CoinVenueInfo[]>([]);
  const offs: (() => void)[] = [];
  let closed = false;
  let catalogProducts: readonly Product[] = [];
  const liqMarketCache = new Map<string, string>();

  const agg = new SweepAggregator((ev) => ingest([ev], true), { minUsd: CAPTURE_MIN_USD });
  const flushTimer = setInterval(() => agg.flushExpired(), 140);
  offs.push(() => {
    clearInterval(flushTimer);
    agg.flushAll();
  });

  // 1) Cross-venue prints-only subscriptions across reachable spot & perp venues.
  void catalog()
    .then((c) => {
      catalogProducts = c.products;
      liqMarketCache.clear();
      return coinMarkets(anchorMarket, c.products);
    })
    .catch(() => {
      const ref = parseMarket(anchorMarket);
      return ref && ref.venue !== 'index' ? [{ venue: ref.venue, market: anchorMarket, quoteVolume24h: 0 }] : [];
    })
    .then((list) => {
      if (closed) return;
      setVenues(list);
      for (const item of list) liqMarketCache.set(item.venue, item.market);
      for (const item of list) {
        setVenueStatus(item.market, 'connecting');
        offs.push(
          listenPrints(item.market, {
            print: (time, price, qty, buy) => {
              // Server `whale_dex` is the single authoritative Lighter whale source (with `lighter#<id>` attribution) when SSE is live.
              if (item.venue !== 'lighter-perp' || !whaleServerLive()) {
                agg.push(item.market, coin, time, price, qty, buy);
              }
              // Forward active-market prints to any live BookWhaleTracker on that market.
              bookTrackers.get(item.market)?.tracker.notePrint(time, price, qty, buy);
            },
            state: (st) => setVenueStatus(item.market, st),
          }),
        );
      }
    });

  // 2) Cross-exchange big liquidations via existing liquidation-tape singleton.
  const tape = holdTape(anchorMarket);
  const seenLiq = new Set<string>();
  const resolveLiqMarket = (venue: string): string => {
    const cached = liqMarketCache.get(venue);
    if (cached) return cached;
    const fromVenues = venues().find((v) => v.venue === venue)?.market;
    if (fromVenues) {
      liqMarketCache.set(venue, fromVenues);
      return fromVenues;
    }
    if (catalogProducts.length > 0) {
      const resolved = resolveOther(venue, anchorMarket, catalogProducts);
      if (resolved) {
        liqMarketCache.set(venue, resolved);
        return resolved;
      }
    }
    const fallback = USD_QUOTED_PERP_VENUES.has(venue)
      ? `${venue}:${coin}USD`
      : tape.ticker.endsWith('USD') && !tape.ticker.endsWith('USDT') && !tape.ticker.endsWith('USDC')
        ? `${venue}:${coin}USDT`
        : `${venue}:${tape.ticker}`;
    if (catalogProducts.length > 0) liqMarketCache.set(venue, fallback);
    return fallback;
  };
  const syncLiqs = () => {
    const list: TapeHit[] = tape.hits();
    const fresh: WhaleEvent[] = [];
    for (const h of list) {
      if (h.usd < CAPTURE_MIN_USD) continue;
      if (h.venue === 'lighter-perp' && whaleServerLive()) continue;
      const id = `liq:${h.key}`;
      if (seenLiq.has(id)) continue;
      seenLiq.add(id);
      if (seenLiq.size > MAX_SEEN_LIQ) {
        for (const old of seenLiq) {
          seenLiq.delete(old);
          if (seenLiq.size <= MAX_SEEN_LIQ) break;
        }
      }
      fresh.push({
        id,
        at: h.time,
        coin,
        market: resolveLiqMarket(h.venue),
        venue: h.venue,
        marketKind: 'perp',
        kind: 'liquidation',
        side: h.long ? 'sell' : 'buy',
        price: h.price,
        usd: h.usd,
        qty: h.qty,
        label: h.long ? 'Long liquidated' : 'Short liquidated',
      });
    }
    if (fresh.length > 0) ingest(fresh, true);
  };
  syncLiqs();
  const liqTimer = setInterval(syncLiqs, 1_000);
  offs.push(() => {
    clearInterval(liqTimer);
    releaseTape(tape);
  });

  // 3) Server 48h history backfill (best-effort; silently skipped if standalone/offline).
  void apiJson<{ tracked?: boolean; events?: unknown[] }>(`/api/whales?coin=${encodeURIComponent(coin)}&limit=300`)
    .then((res) => {
      if (closed || !res.tracked) return;
      setServerLive(true);
      const valid = (res.events ?? []).filter(isValidEvent);
      if (valid.length > 0) ingest(valid, false);
    })
    .catch(() => {});

  // 4) Server live SSE stream (carries server-detected Binance L2 walls/spoofs & region-blocked venues).
  if (typeof EventSource !== 'undefined') {
    const es = new EventSource(`/api/whales/live?coin=${encodeURIComponent(coin)}`);
    es.addEventListener('open', () => {
      if (!closed) setServerLive(true);
    });
    es.addEventListener('whale', (e) => {
      if (closed) return;
      try {
        const parsed = JSON.parse((e as MessageEvent).data) as unknown;
        if (isValidEvent(parsed)) ingest([parsed], true);
      } catch {
        // ignore malformed frame
      }
    });
    offs.push(() => es.close());
  }

  return {
    coin,
    anchorMarket,
    users: 0,
    linger: undefined,
    venues,
    close: () => {
      closed = true;
      for (const off of offs.splice(0)) off();
    },
  };
}

/**
 * Hold cross-venue whale watching (prints, sweeps & big liquidations) for `market`'s coin.
 * Returns the resolved venue accessor and a release callback (with 5m linger on last user).
 */
export function holdWhaleCoin(market: string, coinHint?: string): { coin: string; venues: Accessor<CoinVenueInfo[]>; release(): void } {
  void hydrateWhales();
  const coin = coinHint || whaleCoinOf(market);
  let w = coinWatchers.get(coin);
  if (!w) {
    w = openCoinWatcher(coin, market);
    coinWatchers.set(coin, w);
  }
  clearTimeout(w.linger);
  w.users += 1;
  let released = false;
  return {
    coin,
    venues: w.venues,
    release: () => {
      if (released) return;
      released = true;
      const cur = coinWatchers.get(coin);
      if (!cur || cur !== w) return;
      cur.users = Math.max(0, cur.users - 1);
      if (cur.users > 0) return;
      cur.linger = setTimeout(() => {
        cur.close();
        coinWatchers.delete(coin);
      }, LINGER_MS);
    },
  };
}

// ---------------------------------------------------------------- Active-market L2 Book wall/absorption/spoof tracker

interface BookEntry {
  tracker: BookWhaleTracker;
  users: number;
  linger: ReturnType<typeof setTimeout> | undefined;
  close(): void;
}

const SERVER_BOOK_MARKETS: ReadonlySet<string> = new Set([
  'binance-perp:BTCUSDT',
  'binance-perp:ETHUSDT',
  'binance-perp:SOLUSDT',
]);

const bookTrackers = new Map<string, BookEntry>();

/**
 * Attach L2 Book whale-wall / absorption / spoof detection to one active market,
 * sharing the existing `holdFlow(market)` socket with DOM/Heatmap/Tape.
 */
export function holdWhaleBook(market: string, coinHint?: string): () => void {
  const ref = parseMarket(market);
  if (!ref || ref.venue === 'index') return () => {};
  let entry = bookTrackers.get(market);
  if (!entry) {
    const coin = coinHint || whaleCoinOf(market);
    const flow = holdFlow(market);
    const tracker = new BookWhaleTracker(market, coin);
    const timer = setInterval(() => {
      if (flow.state.book !== 'live') return;
      // Server BookWallTracker streams 1000-level Binance Perp BTC/ETH/SOL books over SSE.
      if (whaleServerLive() && SERVER_BOOK_MARKETS.has(market)) return;
      tracker.sample(flow.book, Date.now(), (ev) => ingest([ev], true));
    }, 1_000);
    entry = {
      tracker,
      users: 0,
      linger: undefined,
      close: () => {
        clearInterval(timer);
        releaseFlow(flow, 10_000);
      },
    };
    bookTrackers.set(market, entry);
  }
  clearTimeout(entry.linger);
  entry.users += 1;
  let released = false;
  return () => {
    if (released) return;
    released = true;
    const cur = bookTrackers.get(market);
    if (!cur || cur !== entry) return;
    cur.users = Math.max(0, cur.users - 1);
    if (cur.users > 0) return;
    cur.linger = setTimeout(() => {
      cur.close();
      bookTrackers.delete(market);
    }, 30_000);
  };
}

/**
 * Register external/add-on WhaleEvents (Track 2 on-chain flows, GMX/Lighter/Hyperliquid
 * whale plugins) directly into the unified WhaleEvent bus.
 */
export function publishWhaleEvents(list: readonly WhaleEvent[]): void {
  ingest(list, true);
}

export interface WhaleWatchEntry {
  coin: string;
  thresholdUsd: number;
  notify: boolean;
}

export interface WhaleWatchesState {
  telegramConfigured: boolean;
  telegramLinked: boolean;
  minThresholdUsd: number;
  cooldownMs: number;
  watches: WhaleWatchEntry[];
}

export function fetchWhaleWatches(): Promise<WhaleWatchesState> {
  return apiJson<WhaleWatchesState>('/api/whales/watch');
}

export function saveWhaleWatch(coin: string, thresholdUsd: number, notify: boolean): Promise<WhaleWatchEntry> {
  return apiJson<WhaleWatchEntry>(`/api/whales/watch/${encodeURIComponent(coin)}`, {
    method: 'PUT',
    body: { thresholdUsd, notify },
  });
}

export function fetchWhalePositions(coin?: string): Promise<HlWhaleSnapshot> {
  const qs = coin ? `?coin=${encodeURIComponent(coin)}` : '';
  return apiJson<HlWhaleSnapshot>(`/api/whales/positions${qs}`);
}
