/**
 * Price alerts: the list and log from the server, the actions on them, and the
 * watcher that fires them.
 *
 * The browser watches prices — it holds the exchanges' streams already — so an
 * alert fires the moment a chart sees it. One tab watches (the one holding the
 * `tradoor-alerts` lock); the others follow its changes over a BroadcastChannel,
 * so two tabs never fire one alert twice. The server watches too, for the alerts
 * nobody has open, and refuses a second trigger of one that already stopped —
 * which is why every tab reads the list again now and then, watching or not.
 *
 * Rule alerts (a rule over the built-in indicators) are weighed at each bar's
 * close by lib/rule-watch, loaded in the watching tab once one is active.
 */
import { createEffect, createRoot, createSignal } from 'solid-js';
import { createStore, produce } from 'solid-js/store';
import { api, catalog, errorText, type Alert, type AlertCondition, type AlertKind, type AlertLog, type AlertRule, type AlertScript, type AlertStyle, type Catalog } from './api';
import { alertTitle, fires, onClose, rose } from './alert-rules';
import { watchDay } from './day-feed';
import { formatPrice, priceDecimals } from './format';
import { readJson, writePref } from './prefs';
import { toast } from './toasts';
import { activate, addPanel, newPanel, tabsOf } from '../workspace/model';
import { doc, setPanelMarket, targetChart, update } from '../workspace/store';

interface State {
  alerts: Alert[];
  log: AlertLog[];
  loaded: boolean;
  error: string | null;
  /** Signed in with Telegram or Discord: only an account makes alerts. */
  account: boolean;
}

const [state, setState] = createStore<State>({ alerts: [], log: [], loaded: false, error: null, account: true });
export const alertState = state;

/** How often a tab reads the list again, for what fired elsewhere. */
const REFRESH_MS = 30_000;

const SEEN_KEY = 'tradoor:alerts-seen';
const readSeen = (): number => {
  try {
    return Number(localStorage.getItem(SEEN_KEY)) || 0;
  } catch {
    return 0;
  }
};
const [seen, setSeen] = createSignal(readSeen());

/** Log lines not looked at yet, for the badge. */
export const unread = (): number => state.log.filter((l) => l.time > seen()).length;

export function markLogSeen(): void {
  const newest = state.log.reduce((t, l) => Math.max(t, l.time), seen());
  setSeen(newest);
  try {
    localStorage.setItem(SEEN_KEY, String(newest));
  } catch {
    // A private window keeps it for the session only.
  }
}

const [products, setProducts] = createSignal<Catalog | null>(null);
/** Decimals a market's price is written with: the exchange's tick, else the price's own. */
export const digitsFor = (market: string, price: number): number => products()?.byMarket.get(market)?.priceDecimals ?? priceDecimals(price);
export const titleOf = (a: { market: string; condition: AlertKind; price: number; markets?: string[] | null } & AlertRule): string => alertTitle(a, digitsFor(a.market, a.price));

const channel = typeof BroadcastChannel === 'function' ? new BroadcastChannel('tradoor-alerts') : null;
/** Tells the other tabs the list changed. */
const changed = () => channel?.postMessage('changed');

export async function loadAlerts(): Promise<void> {
  try {
    const { alerts, log, account } = await api.alerts();
    setState({ alerts, log, loaded: true, error: null, account: account !== false });
  } catch (e) {
    setState({ loaded: true, error: errorText(e) });
  }
}

export function upsert(alert: Alert): void {
  setState(
    produce((s) => {
      const i = s.alerts.findIndex((a) => a.id === alert.id);
      if (i === -1) s.alerts.unshift(alert);
      else s.alerts[i] = alert;
    }),
  );
}

// ------------------------------------------------------------------ actions

/**
 * The style last given to an alert's line in this browser: the next alert is
 * drawn in it too, so a reader who likes theirs red need not say so each time.
 */
const LAST_STYLE = 'alert-style';
function lastStyle(): AlertStyle | undefined {
  const s = readJson(LAST_STYLE);
  return s && typeof s === 'object' && !Array.isArray(s) ? (s as AlertStyle) : undefined;
}

export async function createAlert(market: string, condition: AlertCondition, price: number, message: string | null = null, atPrice?: number): Promise<Alert> {
  askNotifications();
  const { alert } = await api.createAlert({ market, condition, price, message, atPrice, style: lastStyle() });
  ensurePanel();
  upsert(alert);
  changed();
  return alert;
}

/** An alert on a rule over the built-in indicators, weighed on `timeframe`'s closed bars; on each of `markets` when given. */
export async function createRuleAlert(market: string, rule: string, timeframe: string, repeat: boolean, message: string | null = null, markets: string[] | null = null): Promise<Alert> {
  askNotifications();
  const { alert } = await api.createAlert({ market, rule, timeframe, repeat, message, markets });
  ensurePanel();
  upsert(alert);
  changed();
  return alert;
}

/** An alert on a script's alert(…) calls, weighed on `timeframe`'s closed bars; on each of `markets` when given. */
export async function createScriptAlert(market: string, script: AlertScript, timeframe: string, repeat: boolean, message: string | null = null, markets: string[] | null = null): Promise<Alert> {
  askNotifications();
  const { alert } = await api.createAlert({ market, script, timeframe, repeat, message, markets });
  ensurePanel();
  upsert(alert);
  changed();
  return alert;
}

export async function editRuleAlert(id: number, patch: { rule?: string; script?: AlertScript; timeframe?: string; repeat?: boolean; message?: string | null; markets?: string[] }): Promise<void> {
  const { alert } = await api.updateAlert(id, patch);
  upsert(alert);
  changed();
}

export async function editAlert(id: number, patch: { price?: number; condition?: AlertCondition; message?: string | null; atPrice?: number }): Promise<void> {
  const { alert } = await api.updateAlert(id, patch);
  upsert(alert);
  changed();
}

/** How its line is drawn; the alert itself is left as it was. */
export async function styleAlert(id: number, style: AlertStyle): Promise<void> {
  const { alert } = await api.updateAlert(id, { style });
  writePref(LAST_STYLE, JSON.stringify(alert.style ?? style));
  upsert(alert);
  changed();
}

export async function restartAlert(id: number): Promise<void> {
  const { alert } = await api.updateAlert(id, { active: true });
  upsert(alert);
  changed();
}

export async function stopAlert(id: number): Promise<void> {
  const { alert } = await api.updateAlert(id, { active: false });
  upsert(alert);
  changed();
}

export async function deleteAlert(id: number): Promise<void> {
  const before = state.alerts;
  setState('alerts', (list) => list.filter((a) => a.id !== id));
  try {
    await api.deleteAlert(id);
    changed();
  } catch (e) {
    setState('alerts', before);
    throw e;
  }
}

export async function clearAlerts(which: 'stopped' | 'active' | 'all'): Promise<void> {
  await api.clearAlerts(which);
  setState('alerts', (list) => list.filter((a) => (which === 'all' ? false : which === 'stopped' ? a.active : !a.active)));
  changed();
}

export async function restartAllAlerts(): Promise<void> {
  await api.restartAlerts();
  await loadAlerts();
  changed();
}

export async function clearAlertLog(): Promise<void> {
  await api.clearAlertLog();
  setState('log', []);
  changed();
}

/**
 * A layout made before alerts existed has nowhere to list them: the first
 * alert adds the panel, under the watchlist where there is one.
 */
function ensurePanel(): void {
  const panels = Object.values(doc.panels);
  if (panels.some((p) => p.type === 'alerts')) return;
  const beside = panels.find((p) => p.type === 'watchlist') ?? targetChart();
  update((d) => addPanel(d, newPanel('alerts'), beside ? (tabsOf(d.root, beside.id)?.id ?? null) : null, beside?.type === 'watchlist' ? 'bottom' : 'right'));
}

/** Brings the alerts panel to the front, adding it where the layout has none. */
export function showAlertsPanel(): void {
  ensurePanel();
  update((d) => {
    const panel = Object.values(d.panels).find((p) => p.type === 'alerts');
    const tabs = panel && tabsOf(d.root, panel.id);
    if (panel && tabs) activate(d, tabs.id, panel.id);
  });
}

/** Shows a market on the chart in use. */
export function openMarket(market: string): void {
  const chart = targetChart();
  if (chart) setPanelMarket(chart.id, market);
}

// ------------------------------------------------------------------ firing

let asked = false;
/** Asked once, on a click that makes an alert: the browser allows asking only then. */
function askNotifications(): void {
  if (asked || typeof Notification === 'undefined' || Notification.permission !== 'default') return;
  asked = true;
  void Notification.requestPermission().catch(() => {});
}

export function announce(a: Alert, value: number, from: number | null): void {
  const title = titleOf(a);
  // Without the price it was set from, the price it came from says the way.
  const way = rose(a.condition, a.price, a.startPrice ?? from);
  const body = `${a.message ? `${a.message} · ` : ''}${onClose(a.condition) ? 'close' : 'price'} ${formatPrice(value, digitsFor(a.market, value))}`;
  toast({ tone: 'alert', title, body, way, action: () => openMarket(a.market) }, 30_000);
  // The sound set in Settings, and a notice from the system when the page is out of sight (lib/alert-ring).
  void import('./alert-ring').then((m) => m.ring(a.id, title, body, () => openMarket(a.market)));
}

const last = new Map<string, number>();
const firing = new Set<number>();

function onPrice(market: string, cur: number): void {
  const prev = last.get(market) ?? null;
  last.set(market, cur);
  for (const a of state.alerts) {
    if (onClose(a.condition)) continue;
    if (!a.active || a.market !== market || firing.has(a.id) || !fires(a.condition as AlertCondition, a.price, prev, cur)) continue;
    firing.add(a.id);
    upsert({ ...a, active: false, triggeredAt: Date.now(), triggerPrice: cur });
    announce(a, cur, prev);
    api.triggerAlert(a.id, cur, prev).then(recorded, () => {}).finally(() => firing.delete(a.id));
  }
}

/** A trigger the server took: the alert as it is now, and the log line it wrote. */
export function recorded({ alert, log }: { alert: Alert; log: AlertLog | null }): void {
  upsert(alert);
  if (log) setState('log', (list) => [log, ...list]);
  changed();
}

/** One stream per market with an active alert, while this tab is the one watching. */
function watch(): void {
  createRoot(() => {
    const subs = new Map<string, () => void>();
    createEffect(() => {
      if (state.alerts.some((a) => a.active && onClose(a.condition))) void import('./rule-watch').then((m) => m.watchRules());
    });
    createEffect(() => {
      const want = new Set(state.alerts.filter((a) => a.active && !onClose(a.condition)).map((a) => a.market));
      for (const [m, off] of subs) {
        if (!want.has(m)) {
          off();
          subs.delete(m);
          last.delete(m);
        }
      }
      for (const m of want) if (!subs.has(m)) subs.set(m, watchDay(m, (day) => onPrice(m, day.close)));
    });
  });
}

let started = false;

export function startAlerts(): void {
  if (started) return;
  started = true;
  catalog().then(setProducts, () => {});
  void loadAlerts();
  // Another tab fired, made or deleted one: read the list again.
  if (channel) channel.onmessage = () => void loadAlerts();
  if (navigator.locks) {
    // Held until the tab closes; the next tab in line then takes over watching.
    void navigator.locks.request('tradoor-alerts', () => {
      watch();
      return new Promise<void>(() => {});
    });
  } else {
    watch();
  }
  // Every tab catches up now and then: the server fires the alerts no tab is
  // watching, and a message from another tab can be missed.
  setInterval(() => void loadAlerts(), REFRESH_MS);
}
