/**
 * A chart's seconds, built from the market's trades as they stream. No exchange
 * keeps one-second bars for long — Binance spot alone serves them back, and its
 * markets read them like any other length (history.ts). The markets the server
 * records footprints of (BTC and ETH) it keeps a month of seconds for too
 * (bins/server/src/seconds.rs): those are read back first and the live ones
 * joined on. Anywhere else they start when a seconds chart first opens on the
 * market. Either way they are kept while any chart reads them and a quarter of
 * an hour after, so a 1s chart switched to 5s, or to 1m and back, keeps them.
 * The trades are read and folded in a worker of their own (seconds-worker),
 * started with the first seconds chart; this file too is fetched only then.
 */
import type { CandleSeries, Cols } from './history';
import type { SecondBar, SecondsIn, SecondsOut } from './seconds-worker';
import type { SocketState, StreamListener } from './streams';

const KEYS = ['time', 'open', 'high', 'low', 'close', 'volume', 'buy'] as const;
/** Seconds held per market at most: about two days. Past it the oldest go. */
const MAX_HELD = 172_800;
/** One page of the server's seconds: the hour it answers at most. */
const HOUR = 3_600_000;
/** The server writes its seconds down this often: the gap before the live ones is asked for again once it has. */
const SERVER_LAG_MS = 15_000;

const registry = new Map<string, TradeSeries>();
let worker: Worker | null = null;

function send(m: SecondsIn): void {
  if (!worker) {
    worker = new Worker(new URL('./seconds-worker.ts', import.meta.url), { type: 'module', name: 'tradoor-seconds' });
    worker.onmessage = (e: MessageEvent<SecondsOut>) => registry.get(e.data.market)?.hear(e.data);
  }
  worker.postMessage(m);
}

const make = (size: number): Cols => Object.fromEntries(KEYS.map((k) => [k, new Float64Array(size)])) as unknown as Cols;
const view = (store: Cols, from: number, to: number): Cols => Object.fromEntries(KEYS.map((k) => [k, store[k].subarray(from, to)])) as unknown as Cols;

export class TradeSeries implements CandleSeries {
  /** Nothing older to read: true once the server has no more, or does not record the market. */
  exhausted = false;
  readonly interval = '1s';
  readonly source = 'trades';
  /** Backing arrays the columns are views of, with room after them, so a second closing copies nothing. */
  private store = make(4_096);
  private held = 0;
  cols = view(this.store, 0, 0);
  private bar: SecondBar | null = null;
  /** The first second the stream closed: the server's own is taken up to it, the stream's from the next. */
  private firstLive = Number.POSITIVE_INFINITY;
  /** Where the server's pages have reached back to. */
  private back = Date.now();
  /** The server does not keep this market's seconds: nothing is asked of it again. */
  private unrecorded = false;
  private chain: Promise<unknown> = Promise.resolve();
  /** Counts the updates, standing in for a trade id: the newest kline always wins. */
  private seq = 0;
  private state: SocketState = 'connecting';
  private readonly changed = new Set<() => void>();
  private readonly lives = new Set<StreamListener>();
  private evict: ReturnType<typeof setTimeout> | undefined;

  constructor(private readonly market: string) {
    send({ t: 'open', market });
    // The seconds between the server's last write and the stream's first, once it has written them.
    setTimeout(() => void this.run(() => this.page(Date.now() - HOUR, Date.now())), SERVER_LAG_MS);
  }

  private hold<T>(set: Set<T>, item: T): () => void {
    clearTimeout(this.evict);
    set.add(item);
    return () => {
      set.delete(item);
      // Nobody reading: the trades stop a quarter of an hour on, unless a chart comes back.
      if (this.changed.size + this.lives.size === 0) {
        this.evict = setTimeout(() => {
          registry.delete(this.market);
          send({ t: 'close', market: this.market });
        }, 900_000);
      }
    };
  }

  subscribe(listener: () => void): () => void {
    return this.hold(this.changed, listener);
  }

  /** The forming second as a kline, each time trades move it, and the socket's state. */
  listen(listener: StreamListener): () => void {
    listener.state(this.state, false);
    if (this.bar) this.tell(listener, this.bar, false);
    return this.hold(this.lives, listener);
  }

  /** One server request at a time. */
  private run(task: () => Promise<unknown>): Promise<void> {
    const next = this.chain.then(task).catch(() => undefined);
    this.chain = next;
    return next.then(() => undefined);
  }

  /** At least `bars` seconds held, or all the server has: an hour at a time, a few at once. */
  ensure(bars: number): Promise<void> {
    return this.run(async () => {
      while (!this.exhausted && this.held < bars) {
        const hours = Math.min(4, Math.ceil((bars - this.held) / 3_600));
        const to = this.back;
        const got = await Promise.all(Array.from({ length: hours }, (_, i) => this.page(to - (i + 1) * HOUR, to - i * HOUR)));
        this.back = to - hours * HOUR;
        if (got.every((n) => n < 0)) this.exhausted = true;
      }
    });
  }

  older(): Promise<boolean> {
    const before = this.held;
    return this.ensure(this.held + 3_600).then(() => this.held > before);
  }

  async refreshTail(): Promise<void> {}

  /**
   * The server's seconds from `from` to `to`, merged in. Answers the count
   * read, or -1 when there are none that far back or the server does not
   * record this market — the chart pages back no further then.
   */
  private async page(from: number, to: number): Promise<number> {
    if (this.unrecorded) return -1;
    const res = await fetch(`/api/seconds?market=${encodeURIComponent(this.market)}&from=${Math.ceil(from) + 1}&to=${Math.floor(to)}`);
    if (res.status === 400) {
      this.unrecorded = this.exhausted = true;
      return -1;
    }
    if (!res.ok) throw new Error(`seconds answered ${res.status}`);
    const body = (await res.json()) as { kept: number; bars: number[][] };
    if (body.bars.length === 0) return to <= body.kept ? -1 : 0;
    this.merge(body.bars);
    return body.bars.length;
  }

  /** Rows of the server's, oldest first, merged with what is held: up to the stream's first second the server's win, after it the stream's. */
  private merge(rows: number[][]): void {
    const n = this.held;
    const mine = this.store;
    const out = make(Math.max(4_096, Math.ceil((n + rows.length) * 1.25) + 3_600));
    let [i, j, k] = [0, 0, 0];
    const put = (from: Cols | number[], at: number): void => {
      KEYS.forEach((key, c) => (out[key][k] = Array.isArray(from) ? from[c]! : from[key][at]!));
      k += 1;
    };
    while (i < n || j < rows.length) {
      const a = i < n ? mine.time[i]! : Infinity;
      const b = j < rows.length ? rows[j]![0]! : Infinity;
      // The server's seconds fill what the stream missed; past the newest held they are the stream's to give, whole.
      if (b < a) {
        if (b <= this.firstLive || a !== Infinity) put(rows[j]!, 0);
        j += 1;
      } else if (a < b) put(mine, i++);
      else {
        if (a <= this.firstLive) put(rows[j]!, 0);
        else put(mine, i);
        i += 1;
        j += 1;
      }
    }
    this.store = out;
    this.held = k;
    this.trim();
  }

  private tell(l: StreamListener, b: SecondBar, closed: boolean): void {
    l.message({ kind: 'kline', openTime: b[0], open: b[1], high: b[2], low: b[3], close: b[4], volume: b[5], buy: b[6], lastTradeId: this.seq, closed });
  }

  hear(m: SecondsOut): void {
    if (m.t === 'state') {
      this.state = m.state;
      for (const l of this.lives) l.state(m.state, false);
      return;
    }
    const b = m.bar;
    this.seq += 1;
    this.bar = m.closed ? null : b;
    for (const l of this.lives) this.tell(l, b, m.closed);
    if (!m.closed) return;
    if (this.firstLive === Infinity) this.firstLive = b[0];
    // A second the server's pages already brought: the stream's own wins, but for its first, which it heard only part of.
    const last = this.held > 0 ? this.store.time[this.held - 1]! : -Infinity;
    if (last > b[0] || (last === b[0] && b[0] === this.firstLive)) return;
    if (last === b[0]) this.held -= 1;
    if (this.held === this.store.time.length) {
      const grown = make(this.held * 2);
      for (const k of KEYS) grown[k].set(this.store[k]);
      this.store = grown;
    }
    KEYS.forEach((k, i) => (this.store[k][this.held] = b[i]!));
    this.held += 1;
    this.trim();
  }

  /** The columns anew, the oldest let go past MAX_HELD, and every chart told. */
  private trim(): void {
    if (this.held > MAX_HELD + 3_600) {
      const drop = this.held - MAX_HELD;
      for (const k of KEYS) this.store[k].copyWithin(0, drop, this.held);
      this.held = MAX_HELD;
      this.back = this.store.time[0]!;
      this.exhausted = false;
    }
    this.cols = view(this.store, 0, this.held);
    for (const l of [...this.changed]) l();
  }
}

/** The market's seconds, shared by every chart on it. */
export function openTrades(market: string): TradeSeries {
  let series = registry.get(market);
  if (!series) registry.set(market, (series = new TradeSeries(market)));
  return series;
}

// Bundled as a file of its own (worker.ts), which keeps no exports: the engine finds it here.
(self as unknown as { tradoorSeconds: typeof openTrades }).tradoorSeconds = openTrades;
