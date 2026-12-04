/**
 * Seconds built from trades, in a worker of their own: the engine worker
 * starts it with the first seconds chart, so the trade sockets and this code
 * cost nothing to anyone who never opens one, and a busy tape never takes a
 * moment from the charts' frames. Each market's trades are folded into
 * one-second bars here; the forming one goes to the engine at most ten times a
 * second, a closed one at once.
 */
import { listenPrints } from '../lib/orderflow';
import type { SocketState } from './streams';

const SECOND = 1_000;
/** A second's bar is closed this long after it ends with no trade of the next one: a print can arrive a moment late. */
const GRACE_MS = 600;
/** The forming bar goes to the engine no more often than this. */
const SEND_MS = 100;

/** `[time, open, high, low, close, volume, buy]` */
export type SecondBar = [number, number, number, number, number, number, number];
export type SecondsIn = { t: 'open' | 'close'; market: string };
export type SecondsOut = { t: 'bar'; market: string; bar: SecondBar; closed: boolean } | { t: 'state'; market: string; state: SocketState };

const post = (m: SecondsOut): void => self.postMessage(m);

class Builder {
  private bar: SecondBar | null = null;
  /** The newest second sent closed: a print older than it is too late for any bar. */
  private last = Number.NEGATIVE_INFINITY;
  private due: ReturnType<typeof setTimeout> | undefined;
  readonly off: () => void;

  constructor(private readonly market: string) {
    this.off = listenPrints(market, {
      print: (time, price, qty, buy) => this.print(time, price, qty, buy),
      state: (state) => post({ t: 'state', market, state }),
    });
  }

  private print(time: number, price: number, qty: number, buy: boolean): void {
    const at = time - (time % SECOND);
    let b = this.bar;
    if (at <= this.last || (b && at < b[0])) return;
    if (b && at > b[0]) {
      this.close();
      b = null;
    }
    if (!b) {
      this.bar = [at, price, price, price, price, qty, buy ? qty : 0];
    } else {
      if (price > b[2]) b[2] = price;
      if (price < b[3]) b[3] = price;
      b[4] = price;
      b[5] += qty;
      if (buy) b[6] += qty;
    }
    this.due ??= setTimeout(() => {
      this.due = undefined;
      if (this.bar) post({ t: 'bar', market: this.market, bar: this.bar, closed: false });
    }, SEND_MS);
  }

  /** The bar whose second is over, closed if no trade of the next one closed it. */
  tick(now: number): void {
    if (this.bar && now >= this.bar[0] + SECOND + GRACE_MS) this.close();
  }

  private close(): void {
    const b = this.bar;
    if (!b) return;
    clearTimeout(this.due);
    this.due = undefined;
    this.bar = null;
    this.last = b[0];
    post({ t: 'bar', market: this.market, bar: b, closed: true });
  }
}

const builders = new Map<string, Builder>();
let timer: ReturnType<typeof setInterval> | undefined;

self.onmessage = (e: MessageEvent<SecondsIn>) => {
  const { t, market } = e.data;
  if (t === 'open' && !builders.has(market)) builders.set(market, new Builder(market));
  if (t === 'close') {
    builders.get(market)?.off();
    builders.delete(market);
  }
  if (builders.size > 0) timer ??= setInterval(() => builders.forEach((b) => b.tick(Date.now())), 250);
  else {
    clearInterval(timer);
    timer = undefined;
  }
};
