/**
 * A reader's own coin's net taker flow on the exchanges the server reads BTC
 * and ETH on alone (bins/server/src/flow.rs, past its first eleven markets):
 * counted in this browser from the trades the DOM and tape sockets carry
 * (listenPrints) while the Flow panel is open, a minute at a time, and kept
 * in this browser's own database (IndexedDB) for a day, so a reload picks up
 * where it left off. No crossings and no Telegram for these: those are the
 * server's to send. Loaded the first time the panel shows a reader's coin.
 */
import type { FlowMarket } from './api';
import { catalog } from './api';
import { listenPrints } from './orderflow';

/** The exchanges, and the quote BTC is read in there: a coin is looked for in the same. */
const VENUES: readonly [string, string][] = [
  ['gate-spot', 'USDT'],
  ['gate-perp', 'USDT'],
  ['htx-spot', 'USDT'],
  ['htx-perp', 'USDT'],
  ['aster-perp', 'USDT'],
  ['bingx-spot', 'USDT'],
  ['bingx-perp', 'USDT'],
  ['blofin-perp', 'USDT'],
  ['bitunix-perp', 'USDT'],
  ['bitfinex-spot', 'USD'],
  ['bitfinex-perp', 'USDT'],
  ['deribit-perp', 'USD'],
  ['coinbase-spot', 'USD'],
  ['bitstamp-spot', 'USD'],
];

const MINUTE = 60_000;
const DAY = 86_400_000;
/** A trade older than this when it arrives was traded before the socket was. */
const STALE_MS = 10_000;
/** Written down this often, the markets that traded since. */
const SAVE_MS = 15_000;

/** One market's minutes, `minute → [bought, sold]` in dollars, and the last minute's trades. */
class Tally {
  minutes = new Map<number, [number, number]>();
  recent: [number, number][] = [];
  price = 0;
  dirty = false;

  add(at: number, price: number, usd: number, buy: boolean): void {
    const minute = at - (at % MINUTE);
    const m = this.minutes.get(minute) ?? [0, 0];
    m[buy ? 0 : 1] += usd;
    this.minutes.set(minute, m);
    this.recent.push([at, buy ? usd : -usd]);
    // Trimmed here as well as when read: a coin followed but not shown is read never, and kept
    // every trade on fourteen exchanges for as long as the page stayed open.
    while (this.recent[0]![0] < at - MINUTE) this.recent.shift();
    this.price = price;
    this.dirty = true;
  }

  /** Net flow over the last `span`, the minute under way with it. */
  net(span: number, now: number): number {
    let sum = 0;
    for (const [minute, [b, s]] of this.minutes) if (minute + MINUTE > now - span) sum += b - s;
    return sum;
  }

  /** The last sixty seconds, trade by trade, as the server weighs its own. */
  last(now: number): number {
    while (this.recent.length > 0 && this.recent[0]![0] < now - MINUTE) this.recent.shift();
    return this.recent.reduce((sum, [, v]) => sum + v, 0);
  }

  trim(now: number): void {
    for (const minute of this.minutes.keys()) if (minute < now - DAY - MINUTE) this.minutes.delete(minute);
  }
}

const tallies = new Map<string, Tally>();
/** Each coin's markets on these exchanges, as the catalogue lists them. */
const found = new Map<string, Promise<string[]>>();

function marketsOf(coin: string): Promise<string[]> {
  let list = found.get(coin);
  if (!list) {
    list = catalog()
      .then((c) => VENUES.flatMap(([venue, quote]) => [`${venue}:${coin}${quote}`, `${venue}:1000${coin}${quote}`].find((m) => c.byMarket.has(m)) ?? []))
      .catch(() => {
        found.delete(coin);
        return [];
      });
    found.set(coin, list);
  }
  return list;
}

// ------------------------------------------------------------------ kept

let opened: Promise<IDBDatabase | null> | null = null;
function db(): Promise<IDBDatabase | null> {
  opened ??= new Promise((resolve) => {
    if (typeof indexedDB === 'undefined') return resolve(null);
    const req = indexedDB.open('tradoor-flow', 1);
    req.onupgradeneeded = () => req.result.createObjectStore('days', { keyPath: 'market' });
    req.onsuccess = () => resolve(req.result);
    req.onerror = () => resolve(null);
    req.onblocked = () => resolve(null);
  });
  return opened;
}

interface Day {
  market: string;
  price: number;
  /** `[minute, bought, sold]`, a day's worth. */
  minutes: [number, number, number][];
}

async function load(market: string, tally: Tally): Promise<void> {
  const d = await db();
  if (!d) return;
  const day = await new Promise<Day | undefined>((resolve) => {
    const req = d.transaction('days').objectStore('days').get(market);
    req.onsuccess = () => resolve(req.result as Day | undefined);
    req.onerror = () => resolve(undefined);
  });
  const since = Date.now() - DAY - MINUTE;
  for (const [minute, b, s] of day?.minutes ?? []) {
    if (minute < since) continue;
    // What streamed in while it was read came after the copy kept: the two add up.
    const m = tally.minutes.get(minute) ?? [0, 0];
    tally.minutes.set(minute, [m[0] + b, m[1] + s]);
  }
  tally.price ||= day?.price ?? 0;
}

async function save(): Promise<void> {
  const d = await db();
  const now = Date.now();
  const due = [...tallies].filter(([, t]) => t.dirty);
  if (!d || due.length === 0) return;
  const store = d.transaction('days', 'readwrite').objectStore('days');
  for (const [market, t] of due) {
    t.dirty = false;
    t.trim(now);
    store.put({ market, price: t.price, minutes: [...t.minutes].map(([m, [b, s]]) => [m, b, s]) } satisfies Day);
  }
}

// ------------------------------------------------------------------ watched

const listening = new Map<string, () => void>();
let saver: ReturnType<typeof setInterval> | undefined;

/** Count these coins on these exchanges until the returned call; the coins of the last call are the ones kept. */
export function watch(coins: readonly string[]): () => void {
  let stopped = false;
  void Promise.all(coins.map(marketsOf)).then((lists) => {
    if (stopped) return;
    const wanted = new Set(lists.flat());
    for (const [market, off] of listening) {
      if (!wanted.has(market)) {
        off();
        listening.delete(market);
      }
    }
    for (const market of wanted) {
      if (listening.has(market)) continue;
      let tally = tallies.get(market);
      if (!tally) {
        tally = new Tally();
        tallies.set(market, tally);
        void load(market, tally);
      }
      const t = tally;
      listening.set(
        market,
        listenPrints(market, {
          // Some exchanges replay their last trades to a new subscription (Bitfinex): counted again, a reload doubled them.
          print: (time, price, qty, buy) => {
            const now = Date.now();
            if (time >= now - STALE_MS) t.add(now, price, price * qty, buy);
          },
          state: () => undefined,
        }),
      );
    }
    saver ??= setInterval(() => void save(), SAVE_MS);
  });
  return () => {
    stopped = true;
    void save();
    for (const off of listening.values()) off();
    listening.clear();
    clearInterval(saver);
    saver = undefined;
  };
}

/** The coin's rows for the panel, as the server's are shaped; none until its markets are found. */
export function rows(coin: string, now = Date.now()): FlowMarket[] {
  const out: FlowMarket[] = [];
  for (const [venue, quote] of VENUES) {
    const market = [`${venue}:${coin}${quote}`, `${venue}:1000${coin}${quote}`].find((m) => tallies.has(m));
    const t = market ? tallies.get(market)! : null;
    if (!market || !t) continue;
    const net = (h: number) => t.net(h * 3_600_000, now);
    out.push({ market, price: t.price, minute: t.last(now), m5: t.net(5 * MINUTE, now), m15: t.net(15 * MINUTE, now), h1: net(1), h4: net(4), h12: net(12), day: net(24), thresholdUsd: 0, notify: false });
  }
  return out;
}
