/**
 * Rule and script alerts watched by the page: each is weighed when a bar of its timeframe
 * closes, never on a trade, on the bars every chart reads (lib/rule-check).
 * Loaded by lib/alerts only in the tab that watches, and only once an active
 * rule alert exists.
 *
 * A bar that closed before the alert was made is never told, and one that
 * closed before this tab was watching only if it closed a moment ago: the page
 * was not there to see it. The server records a bar's
 * trigger once however many tabs tell it (`last_bar`).
 *
 * A watchlist alert is weighed on each of its markets the server does not
 * weigh, and a market that has fired an alert running once is done. Few
 * markets are read at once, so a long list does not stall the charts.
 *
 * Closing the watching tab asks first while it weighs an alert nothing else
 * will: one under 15m, or one the server leaves to the page, with no other
 * tradoor tab in line to take the watch over.
 */
import { alertState, announce, recorded, upsert } from './alerts';
import { onClose } from './alert-rules';
import { checkRule } from './rule-check';
import { api, type Alert } from './api';

/** Bars weighed: enough for a long average to settle as the chart's has. */
const LOOKBACK = 1000;
/** After a bar's close, how long before it is weighed: the exchange's closing trades reach the history by then. */
const SETTLE_MS = 4_000;
/** The bar due is not in the history yet: asked again this soon, for a few minutes. */
const RETRY_MS = 5_000;
const RETRY_FOR_MS = 5 * 60_000;
/** Then, or after a failure, once a minute. */
const SLOW_MS = 60_000;
/** A bar that closed longer ago than this, on the first look, was not seen by this page. */
const FRESH_MS = 2 * 60_000;
/** Markets weighed at once. */
const AT_ONCE = 3;

interface Watch {
  key: string;
  /** The newest closed bar seen, null before the first look. */
  closed: number | null;
  /** When the next bar is due closed. */
  expected: number;
  due: number;
  busy: boolean;
}

/** By alert id and market. */
const watches = new Map<string, Watch>();
let inFlight = 0;
let started = false;

export function watchRules(): void {
  if (started) return;
  started = true;
  setInterval(tick, 1000);
  tick();
  setInterval(() => void lookForOthers(), 5_000);
  void lookForOthers();
  addEventListener('beforeunload', (e) => {
    if (othersInLine || !alertState.alerts.some(leftToPage)) return;
    // The browser shows its own words; the alert list says which alerts and why.
    e.preventDefault();
    e.returnValue = true;
  });
}

/** Whether another tradoor tab waits for the watch, and would go on with it. */
let othersInLine = false;

async function lookForOthers(): Promise<void> {
  if (!navigator.locks?.query) return;
  const held = await navigator.locks.query().catch(() => null);
  othersInLine = !!held?.pending?.some((l) => l.name === 'tradoor-alerts');
}

/** An active alert that stops when the last tradoor tab closes: the server weighs none or only part of it. */
export function leftToPage(a: Alert): boolean {
  if (!a.active || !onClose(a.condition) || !(a.rule || a.script) || !a.timeframe) return false;
  return a.markets ? pageMarkets(a).length > 0 : !a.served;
}

/** The markets this page weighs an alert on: a watchlist's that are left to it, or the alert's own. */
export function pageMarkets(a: Alert): string[] {
  if (!a.markets) return [a.market];
  const served = new Set(a.servedMarkets ?? []);
  return a.markets.filter((m) => !served.has(m) && (a.repeat || a.firedBars?.[m] === undefined));
}

/** The newest bar a market of the alert fired on, which a trigger must be after. */
const lastBarOf = (a: Alert, market: string): number => Math.max(a.lastBar ?? -Infinity, a.firedBars?.[market] ?? -Infinity);

function tick(): void {
  const now = Date.now();
  const active = alertState.alerts.filter((a) => a.active && onClose(a.condition) && (a.rule || a.script) && a.timeframe);
  const wanted = new Map<string, [Alert, string]>();
  for (const a of active) for (const m of pageMarkets(a)) wanted.set(`${a.id} ${m}`, [a, m]);
  for (const id of watches.keys()) if (!wanted.has(id)) watches.delete(id);
  for (const [id, [a, market]] of wanted) {
    const key = `${a.timeframe} ${a.rule ?? ''} ${a.script?.source ?? ''} ${a.script?.inputs.join() ?? ''}`;
    let w = watches.get(id);
    if (!w || w.key !== key) {
      w = { key, closed: null, expected: 0, due: 0, busy: false };
      watches.set(id, w);
    }
    if (w.busy || now < w.due) continue;
    if (inFlight >= AT_ONCE) break;
    inFlight += 1;
    w.busy = true;
    const held = w;
    void look(a, market, held).finally(() => {
      held.busy = false;
      inFlight -= 1;
    });
  }
}

async function look(a: Alert, market: string, w: Watch): Promise<void> {
  try {
    // A script's module is loaded only for a script alert.
    const r = a.script
      ? await import('./script-check').then((m) => m.checkScript(a.script!.source, a.script!.inputs, market, a.timeframe!, LOOKBACK))
      : { ...(await checkRule(a.rule!, market, a.timeframe!, LOOKBACK)), said: null };
    const now = Date.now();
    if (r.closed === null || r.close === null) {
      w.due = now + SLOW_MS;
      return;
    }
    if (w.closed === null || r.closed > w.closed) {
      const closedAt = r.closed + r.barMs;
      // A bar that closed before the alert was made is not its to tell.
      const seen = closedAt > a.createdAt && (w.closed !== null || now - closedAt < FRESH_MS);
      if (seen && r.fired.at(-1) === r.closed && lastBarOf(a, market) < r.closed) ruleFired(a, r.close, r.closed, market, r.said);
      w.closed = r.closed;
      w.expected = closedAt + r.barMs;
      w.due = w.expected + SETTLE_MS;
    } else {
      w.due = now + (now < w.expected + RETRY_FOR_MS ? RETRY_MS : SLOW_MS);
    }
  } catch {
    w.due = Date.now() + SLOW_MS;
  }
}

const firing = new Set<string>();

/**
 * A rule alert fired on the bar opening at `bar`: told, and recorded once for
 * that bar; it stays active when it runs once per bar close. A watchlist alert
 * fires for `market`, and stops when its last market has.
 */
function ruleFired(a: Alert, close: number, bar: number, market: string, said: string | null): void {
  const key = `${a.id} ${market}`;
  if (firing.has(key)) return;
  firing.add(key);
  if (a.markets) {
    const firedBars = { ...a.firedBars, [market]: bar };
    const active = !!a.repeat || a.markets.some((m) => firedBars[m] === undefined);
    upsert({ ...a, active, triggeredAt: Date.now(), triggerPrice: close, firedBars });
  } else {
    upsert({ ...a, active: !!a.repeat, triggeredAt: Date.now(), triggerPrice: close, lastBar: bar });
  }
  announce({ ...a, market, markets: null, message: [said, a.message].filter((t) => t).join(' · ') || null }, close, null);
  api
    .triggerAlert(a.id, close, null, bar, a.markets ? market : undefined, said || null)
    .then(recorded, () => {})
    .finally(() => firing.delete(key));
}
