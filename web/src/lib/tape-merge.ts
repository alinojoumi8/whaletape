/**
 * A tape of one coin on several exchanges: every trade of the chosen markets as
 * it prints, the exchange that printed it beside it. The trades come from the
 * sockets a DOM or tape on each market uses (listenPrints), trades alone, no
 * order book, so another exchange costs one subscription; a socket already open
 * for a chart or DOM there is shared. The last two thousand orders are kept in a
 * ring, and the last thousand of $10K or more apart: under 200 kB, whatever the
 * market's pace.
 * Loaded the first time a tape is set to merge exchanges.
 */
import { catalog, type Product } from './api';
import { coinOf } from './liquidation-venues';
import { parseMarket, VENUES, type Venue } from './markets';
import { listenPrints, type Group } from './orderflow';
import type { SocketState } from '../engine/streams';

/** Orders kept, across all the markets: a tape shows a few dozen rows. */
const CAP = 2_048;
/** Big orders kept apart, so a size filter reaches back minutes where every order would be seconds. */
const BIG_USD = 10_000;
const BIG_CAP = 1_024;
/** A trade older than this on arrival was traded before the socket was: some exchanges replay their last on subscribing. */
const STALE_MS = 10_000;

/** Venues a tape can merge: those whose trades carry a size (Lighter's reader carries none). */
export const MERGE_VENUES: readonly Venue[] = VENUES.filter((v) => v !== 'index' && v !== 'lighter-perp');

export interface MergedGroup extends Group {
  venue: Venue;
}

/**
 * Where `market`'s coin trades on each venue: its busiest pair in any of the
 * dollars; a spot venue's spot pair, a perpetual venue's perpetual.
 */
export function coinMarkets(market: string, products: readonly Product[]): Map<Venue, string> {
  const out = new Map<Venue, string>();
  const ref = parseMarket(market);
  const own = products.find((p) => p.market === market);
  if (!ref || !own) return out;
  const coin = coinOf(own.base);
  for (const venue of MERGE_VENUES) {
    if (venue === ref.venue) {
      out.set(venue, market);
      continue;
    }
    // Its busiest pair in any dollar: Coinbase's BTC trades in USD, its USDT pair is thin.
    let pick: Product | undefined;
    for (const p of products) {
      if (p.venue !== venue || coinOf(p.base) !== coin || !/^(USDT|USDC|USD)$/.test(p.quote)) continue;
      if (!pick || (p.quoteVolume24h ?? 0) > (pick.quoteVolume24h ?? 0)) pick = p;
    }
    if (pick) out.set(venue, pick.market);
  }
  return out;
}

export class TapeMerge {
  /** Bumped by every trade, so a panel draws only when something printed. */
  version = 0;
  readonly states = new Map<string, SocketState>();
  // Orders, not trades: a trade of the same exchange, time and side as the last
  // one adds to it, so a sweep of fifty levels takes one slot.
  private readonly time = new Float64Array(CAP);
  private readonly first = new Float64Array(CAP);
  private readonly last = new Float64Array(CAP);
  private readonly qty = new Float64Array(CAP);
  private readonly usd = new Float64Array(CAP);
  private readonly trades = new Uint32Array(CAP);
  private readonly buy = new Uint8Array(CAP);
  private readonly from = new Uint8Array(CAP);
  private count = 0;
  /** Orders of `BIG_USD` and more once done, with the number they had above. */
  private readonly big: (MergedGroup & { n: number })[] = [];
  private bigAt = 0;
  private readonly venues: Venue[] = [];
  private readonly offs: (() => void)[] = [];

  constructor(markets: readonly string[]) {
    for (const market of markets) {
      const venue = parseMarket(market)?.venue;
      if (!venue) continue;
      const index = this.venues.push(venue) - 1;
      this.states.set(market, 'connecting');
      this.offs.push(
        listenPrints(market, {
          print: (time, price, qty, buy) => {
            if (time < Date.now() - STALE_MS) return;
            this.add(index, time, price, qty, buy ? 1 : 0);
          },
          state: (state) => {
            this.states.set(market, state);
            this.version += 1;
          },
        }),
      );
    }
  }

  private add(venue: number, time: number, price: number, qty: number, buy: number): void {
    let i = (this.count - 1) % CAP;
    if (this.count === 0 || this.time[i] !== time || this.buy[i] !== buy || this.from[i] !== venue) {
      if (this.count > 0 && this.usd[i]! >= BIG_USD) {
        this.big[this.bigAt % BIG_CAP] = { ...this.order(i), n: this.count - 1 };
        this.bigAt += 1;
      }
      i = this.count % CAP;
      this.count += 1;
      this.time[i] = time;
      this.buy[i] = buy;
      this.from[i] = venue;
      this.first[i] = price;
      this.qty[i] = 0;
      this.usd[i] = 0;
      this.trades[i] = 0;
    }
    this.last[i] = price;
    this.qty[i] = this.qty[i]! + qty;
    this.usd[i] = this.usd[i]! + qty * price;
    this.trades[i] = this.trades[i]! + 1;
    this.version += 1;
  }

  private order(i: number): MergedGroup {
    return { time: this.time[i]!, buy: this.buy[i] === 1, venue: this.venues[this.from[i]!]!, qty: this.qty[i]!, usd: this.usd[i]!, from: this.first[i]!, to: this.last[i]!, trades: this.trades[i]! };
  }

  /** Newest first, up to `max` orders of at least `minUsd`; past the ring, the big ones kept apart. */
  groups(minUsd: number, max: number): MergedGroup[] {
    const out: MergedGroup[] = [];
    const stop = Math.max(0, this.count - CAP);
    for (let n = this.count - 1; n >= stop && out.length < max; n--) {
      const i = n % CAP;
      if (this.usd[i]! >= minUsd) out.push(this.order(i));
    }
    if (minUsd < BIG_USD) return out;
    for (let k = this.bigAt - 1; k >= Math.max(0, this.bigAt - BIG_CAP) && out.length < max; k--) {
      const g = this.big[k % BIG_CAP]!;
      if (g.n < stop && g.usd >= minUsd) out.push(g);
    }
    return out;
  }

  close(): void {
    for (const off of this.offs) off();
    this.offs.length = 0;
  }
}

/** The tape's markets: its own, and the coin's on each venue asked for that lists it. */
export async function mergeOf(market: string, venues: readonly string[]): Promise<TapeMerge> {
  const { products } = await catalog().catch(() => ({ products: [] as Product[] }));
  const found = coinMarkets(market, products);
  const own = parseMarket(market)?.venue;
  const markets = [market, ...venues.filter((v) => v !== own).flatMap((v) => found.get(v as Venue) ?? [])];
  return new TapeMerge(markets);
}
