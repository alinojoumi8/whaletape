/**
 * The current UTC day of a market, live: its daily candle from the exchange's
 * stream. What the watchlist and the values panel read change and volume from:
 * since 00:00 UTC, not over a rolling 24 hours.
 */
import { createStore, unwrap } from 'solid-js/store';
import { StreamHub, type StreamListener } from '../engine/streams';
import { parseMarket } from './markets';
import { nativeOf } from './native';
import { readPref, writePref } from './prefs';

export interface Day {
  openTime: number;
  open: number;
  high: number;
  low: number;
  close: number;
  volume: number;
}

/** Tickers are few and slow, so the page keeps its own sockets off the engine thread. */
const hub = new StreamHub();

const DAY_MS = 86_400_000;
const SAVE_KEY = 'days';
/** Saved days older than this are dropped: their close is no longer worth a glance. */
const KEPT_MS = 7 * DAY_MS;
/** Trades come in bursts: a market's figures are redrawn this often at most. Each redraw
 *  costs the page a style, a layout and a paint; a list of busy markets on a wild day
 *  added up to a hundred a second at 250. */
const TRADE_MS = 500;

function saved(): Record<string, Day> {
  try {
    const { days: kept } = JSON.parse(readPref(SAVE_KEY) ?? '{}') as { days?: Record<string, Day> };
    const now = Date.now();
    return kept ? Object.fromEntries(Object.entries(kept).filter(([, d]) => now - d.openTime < KEPT_MS)) : {};
  } catch {
    return {};
  }
}

/**
 * The last day seen for each market, kept for the page and the visit after it.
 * A panel that mounts afresh — a tab switched back to, the page reloaded — reads
 * these rather than showing dashes until the exchange's stream says something,
 * which on a quiet market is a long wait.
 */
const [days, setDays] = createStore<Record<string, Day>>(saved());
/** Markets whose day a stream has updated on this page; the others' are a visit's before. */
const streamed = new Set<string>();

// Kept for the reload that follows: the figures are there before any socket is.
for (const type of ['pagehide', 'visibilitychange']) addEventListener(type, () => writePref(SAVE_KEY, JSON.stringify({ at: Date.now(), days: unwrap(days) })));

/** Today's candle as last seen, here or on the visit before. */
export const dayOf = (market: string): Day | undefined => {
  const d = days[market];
  return d && Date.now() - d.openTime < DAY_MS ? d : undefined;
};

/** The last price seen, today's or not, and whether it came from a stream on this page rather than a visit before. */
export const lastOf = (market: string): { close: number; live: boolean } | undefined => (days[market] ? { close: days[market]!.close, live: streamed.has(market) } : undefined);

/**
 * Calls `onDay` with each update of today's candle; returns the unsubscribe.
 * `trades`: its price follows every trade too, where the exchange's candle
 * lags them. Binance's comes about once a second, at times five seconds late.
 */
export function watchDay(market: string, onDay: (day: Day) => void, trades = false): () => void {
  const ref = parseMarket(market);
  if (!ref) return () => {};
  const offs: (() => void)[] = [];
  let live = true;
  let latest = 0;
  let day: Day | undefined = dayOf(market);
  let tradeId = -1;
  let timer: ReturnType<typeof setTimeout> | undefined;
  const show = () => {
    clearTimeout(timer);
    timer = undefined;
    streamed.add(market);
    setDays(market, day!);
    onDay(day!);
  };
  const listener: StreamListener = {
    message: (msg) => {
      if (msg.kind === 'trade') {
        // Already told, or past the day held: the next candle starts that one.
        if (!day || msg.lastTradeId <= tradeId || msg.time - day.openTime >= DAY_MS) return;
        tradeId = msg.lastTradeId;
        day = { ...day, close: msg.price, high: Math.max(day.high, msg.price), low: Math.min(day.low, msg.price) };
        timer ??= setTimeout(show, TRADE_MS);
        return;
      }
      // A late update of yesterday's candle must not replace today's.
      if (msg.kind !== 'kline' || !(msg.open > 0) || msg.openTime < latest) return;
      latest = msg.openTime;
      // A candle the trades have overtaken: its volume, not its older price.
      const close = day && day.openTime === msg.openTime && msg.lastTradeId < tradeId ? day.close : msg.close;
      day = { openTime: msg.openTime, open: msg.open, high: Math.max(msg.high, close), low: Math.min(msg.low, close), close, volume: msg.volume };
      show();
    },
    state: () => {},
  };
  // The exchange's own name for it, which may take the catalogue to know.
  void nativeOf(market).then((symbol) => {
    if (!live) return;
    offs.push(hub.subscribe(ref.venue, { kind: 'kline', symbol, interval: '1d' }, listener));
    if (trades && ref.venue.startsWith('binance')) offs.push(hub.subscribe(ref.venue, { kind: 'trades', symbol }, listener));
  }, () => {});
  return () => {
    live = false;
    clearTimeout(timer);
    for (const off of offs) off();
  };
}
