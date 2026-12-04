/**
 * Price alerts as TradingView lists them: every alert with its state — Active,
 * or Stopped once it has triggered — and a log of what fired. An alert is made
 * from the chart's price axis (the clock by the crosshair's price) or here,
 * where it may also be a rule on the chart's indicators (components/RuleAlertForm).
 */
import { createEffect, createMemo, createSignal, For, onCleanup, Show } from 'solid-js';
import { setOverlay } from '../app/ui';
import { lastPrice } from '../engine/client';
import { conditionLabel, CONDITIONS, onClose, rose } from '../lib/alert-rules';
import { RuleAlertForm, type RuleFormValue } from '../components/RuleAlertForm';
import { AccountCard } from '../components/Account';
import { pageOnly } from '../lib/rule-text';
import { ScriptAlertForm, type ScriptFormValue } from '../components/ScriptAlertForm';
import {
  alertState,
  clearAlertLog,
  clearAlerts,
  createAlert,
  createRuleAlert,
  createScriptAlert,
  editRuleAlert,
  deleteAlert,
  digitsFor,
  editAlert,
  loadAlerts,
  markLogSeen,
  openMarket,
  restartAlert,
  restartAllAlerts,
  titleOf,
  unread,
} from '../lib/alerts';
import { api, errorText, type Alert, type AlertCondition, type AlertKind, type AlertScript } from '../lib/api';
import { useDismiss } from '../lib/dismiss';
import { ExchangeLogo, exchangeOfVenue } from '../lib/exchanges';
import { formatPrice } from '../lib/format';
import { Icon } from '../lib/icons';
import { parseMarket, symbolOf } from '../lib/markets';
import { formatAlertTime } from '../lib/timezone';
import { toast } from '../lib/toasts';
import type { AlertSort, AlertsPanelState } from '../workspace/model';
import { marketOf, patchPanel, targetChart, timeframeOf } from '../workspace/store';
import { tl, tlf } from '../lib/i18n';
import { Tabs } from '../components/controls';

/** Whether the server weighs a rule alert: on all its markets, some, or none. */
/** Active indicator and script alerts the server leaves, whole or in part, to an open page. */
const pageWeighed = () => alertState.alerts.filter((a) => a.active && onClose(a.condition) && served(a) !== 'all').length;

const served = (a: Alert): 'all' | 'some' | 'none' => {
  if (!a.served) return 'none';
  if (!a.markets) return 'all';
  return (a.servedMarkets?.length ?? 0) >= a.markets.length ? 'all' : 'some';
};

const SORTS: { value: AlertSort; label: string }[] = [
  { value: 'newest', label: 'Newest first' },
  { value: 'symbol', label: 'By symbol' },
  { value: 'state', label: 'Active first' },
];

/** The alert being made or edited in the form: on a price, or on a rule over the chart's indicators. */
interface Form {
  id: number | null;
  kind: 'price' | 'rule' | 'script';
  market: string;
  condition: AlertCondition;
  price: string;
  message: string;
  /** The chart whose indicators a rule reads, and its timeframe. */
  chartId: string | null;
  timeframe: string;
  rule: string | null;
  repeat: boolean;
  markets: string[] | null;
  script: AlertScript | null;
}

const failed = (what: string) => (e: unknown) => toast({ tone: 'warn', title: what, body: errorText(e) });

function MarketTag(props: { market: string }) {
  return (
    <span class="al-market">
      <ExchangeLogo exchange={exchangeOfVenue(parseMarket(props.market)?.venue ?? 'binance')} size={12} />
      {symbolOf(props.market)}
    </span>
  );
}

/** Which way the price came to the level: green up, red down, nothing unknown. */
function Way(props: { condition: AlertKind; level: number; startPrice: number | null }) {
  const way = () => rose(props.condition, props.level, props.startPrice);
  return (
    <Show when={way() !== null}>
      <span class={way() ? 'bull' : 'bear'}>{way() ? '▲' : '▼'} </span>
    </Show>
  );
}

export function AlertsPanel(props: { panel: AlertsPanelState }) {
  const id = props.panel.id;
  const [query, setQuery] = createSignal('');
  const [searching, setSearching] = createSignal(false);
  const [menu, setMenu] = createSignal(false);
  const [form, setForm] = createSignal<Form | null>(null);
  useDismiss(menu, () => setMenu(false));

  const tab = () => props.panel.tab;
  const setTab = (t: 'alerts' | 'log') => {
    patchPanel(id, { tab: t });
    if (t === 'log') markLogSeen();
  };
  // A log shown is a log read.
  createEffect(() => {
    if (tab() === 'log' && alertState.log.length) markLogSeen();
  });

  const matches = (market: string, text: string) => {
    const q = query().trim().toUpperCase();
    return !q || market.toUpperCase().includes(q) || text.toUpperCase().includes(q);
  };

  const alerts = createMemo(() => {
    const list = alertState.alerts.filter((a) => matches(a.market, a.message ?? ''));
    const sort = props.panel.sort;
    return [...list].sort((a, b) => {
      if (sort === 'symbol') return symbolOf(a.market).localeCompare(symbolOf(b.market)) || b.id - a.id;
      if (sort === 'state') return Number(b.active) - Number(a.active) || b.id - a.id;
      return b.id - a.id;
    });
  });
  const log = createMemo(() => alertState.log.filter((l) => matches(l.market, l.message ?? '')));
  const stopped = () => alertState.alerts.filter((a) => !a.active).length;

  // The bot is set up on this server but this browser never linked a chat, so
  // everything that fires goes nowhere: the panel says so rather than keeping
  // the quiet to itself.
  const [telegramMissing, setTelegramMissing] = createSignal(false);
  const readTelegram = async () => {
    try {
      const [telegram, discord] = await Promise.all([api.telegram(), api.discord()]);
      const reached = telegram.chats.some((c) => !c.muted) || discord.users.some((u) => !u.muted);
      setTelegramMissing((telegram.enabled || discord.enabled) && !reached);
    } catch {
      setTelegramMissing(false);
    }
  };
  void readTelegram();
  const telegramTimer = setInterval(() => void readTelegram(), 60_000);
  onCleanup(() => clearInterval(telegramTimer));

  /** A new alert on the chart in use, at its last price. */
  const newAlert = () => {
    const chart = targetChart();
    if (!chart) return;
    const market = marketOf(chart);
    const p = lastPrice(chart.id);
    const price = p && p.market === market ? formatPrice(p.price, digitsFor(market, p.price)).replaceAll(',', '') : '';
    setForm({ id: null, kind: 'price', market, condition: 'crossing', price, message: '', chartId: chart.id, timeframe: timeframeOf(chart), rule: null, repeat: false, markets: null, script: null });
  };
  const edit = (a: Alert) => {
    const chart = targetChart();
    const chartId = chart && marketOf(chart) === a.market ? chart.id : null;
    if (onClose(a.condition)) setForm({ id: a.id, kind: a.condition === 'script' ? 'script' : 'rule', market: a.market, condition: 'crossing', price: '', message: a.message ?? '', chartId, timeframe: a.timeframe ?? '1h', rule: a.rule ?? null, repeat: !!a.repeat, markets: a.markets ?? null, script: a.script ?? null });
    else setForm({ id: a.id, kind: 'price', market: a.market, condition: a.condition as AlertCondition, price: String(a.price), message: a.message ?? '', chartId, timeframe: chart ? timeframeOf(chart) : '1h', rule: null, repeat: false, markets: null, script: null });
  };
  /** What the rule form last wrote, null while it writes nothing. */
  const [ruleValue, setRuleValue] = createSignal<RuleFormValue | null>(null);
  const [scriptValue, setScriptValue] = createSignal<ScriptFormValue | null>(null);

  /** What the market costs now, which says which way a level is reached. */
  const marketPrice = (market: string): number | undefined => {
    const chart = targetChart();
    const p = chart && lastPrice(chart.id);
    return p && p.market === market && Number.isFinite(p.price) ? p.price : undefined;
  };

  const saveRule = async (f: Form) => {
    const v = ruleValue();
    if (!v) {
      toast({ tone: 'warn', title: 'Give the rule a condition' });
      return;
    }
    const message = f.message.trim() || null;
    try {
      if (f.id === null) await createRuleAlert(f.market, v.rule, v.timeframe, v.repeat, message, v.markets);
      else await editRuleAlert(f.id, { rule: v.rule, timeframe: v.timeframe, repeat: v.repeat, message, ...((v.markets ?? []).join() !== (f.markets ?? []).join() ? { markets: v.markets ?? [f.market] } : {}) });
      setForm(null);
    } catch (e) {
      failed(f.id === null ? 'Alert not created' : 'Alert not saved')(e);
    }
  };

  const saveScript = async (f: Form) => {
    const v = scriptValue();
    if (!v) {
      toast({ tone: 'warn', title: 'Choose a script with an alert' });
      return;
    }
    const message = f.message.trim() || null;
    const same = (a: AlertScript, b: AlertScript | null) => !!b && a.source === b.source && a.inputs.join() === b.inputs.join();
    try {
      if (f.id === null) await createScriptAlert(f.market, v.script, v.timeframe, v.repeat, message, v.markets);
      else
        await editRuleAlert(f.id, {
          timeframe: v.timeframe,
          repeat: v.repeat,
          message,
          ...(same(v.script, f.script) ? {} : { script: v.script }),
          ...((v.markets ?? []).join() !== (f.markets ?? []).join() ? { markets: v.markets ?? [f.market] } : {}),
        });
      setForm(null);
    } catch (e) {
      failed(f.id === null ? 'Alert not created' : 'Alert not saved')(e);
    }
  };

  const save = async () => {
    const f = form();
    if (!f) return;
    if (f.kind === 'rule') return saveRule(f);
    if (f.kind === 'script') return saveScript(f);
    const price = Number(f.price.replaceAll(',', ''));
    if (!(price > 0)) {
      toast({ tone: 'warn', title: 'Enter a price above zero' });
      return;
    }
    const atPrice = marketPrice(f.market);
    try {
      if (f.id === null) await createAlert(f.market, f.condition, price, f.message.trim() || null, atPrice);
      else await editAlert(f.id, { condition: f.condition, price, message: f.message.trim() || null, atPrice });
      setForm(null);
    } catch (e) {
      failed(f.id === null ? 'Alert not created' : 'Alert not saved')(e);
    }
  };

  const run = (f: () => Promise<void>, what: string) => () => {
    setMenu(false);
    f().catch(failed(what));
  };
  const triggered = (n: number) => `${n} triggered alert${n === 1 ? '' : 's'}`;
  const entries = (n: number) => `${n} log ${n === 1 ? 'entry' : 'entries'}`;
  const restartTriggered = run(restartAllAlerts, 'Alerts not restarted');
  const deleteTriggered = () => {
    if (confirm(`Delete ${triggered(stopped())}?`)) run(() => clearAlerts('stopped'), 'Alerts not deleted')();
    else setMenu(false);
  };
  const clearLog = () => {
    if (confirm(`Clear ${entries(alertState.log.length)}?`)) run(clearAlertLog, 'Log not cleared')();
    else setMenu(false);
  };

  return (
    <div class="panelcol al">
      <Tabs
        class="al-tabs"
        items={[
          { id: 'alerts', label: tl('Alerts') },
          {
            id: 'log',
            label: (
              <>
                {tl('Log')}
                <Show when={unread() > 0}>
                  <span class="al-badge">{unread()}</span>
                </Show>
              </>
            ),
          },
        ]}
        value={tab()}
        onChange={setTab}
      />
      <Show when={telegramMissing()}>
        <button class="al-notice" onClick={() => setOverlay({ kind: 'settings' })}>
          {tl('▲ Alerts are not reaching your phone — nothing is connected and turned on. Connect Telegram or Discord in Settings.')}
        </button>
      </Show>
      <Show when={tab() === 'alerts' && pageWeighed() > 0}>
        <div class="al-notice al-page-note">
          {pageWeighed() === 1 ? tl('1 alert is') : `${pageWeighed()} ${tl('alerts are')}`} {tl('checked by this browser (under 15m, or past the server’s share): keep a tradoor tab open, or they stop.')}
        </div>
      </Show>
      <div class="toolbar">
        <Show when={tab() === 'alerts'}>
          <button class="iconbtn" data-tip="Create an alert on the chart's market" onClick={newAlert}>
            <Icon name="alarm" size={14} />
          </button>
        </Show>
        <Show when={searching()} fallback={<span class="spacer" />}>
          <input class="al-search" placeholder={tl('Search')} value={query()} ref={(el) => setTimeout(() => el.focus())} onInput={(e) => setQuery(e.currentTarget.value)} onKeyDown={(e) => e.key === 'Escape' && (setQuery(''), setSearching(false))} />
        </Show>
        <button class="iconbtn" classList={{ on: searching() }} data-tip="Search" onClick={() => (setSearching(!searching()), setQuery(''))}>
          <Icon name="search" size={13} />
        </button>
        <Show when={tab() === 'alerts'}>
          <button
            class="iconbtn"
            data-tip={tlf('Sort: {0}', SORTS.find((s) => s.value === props.panel.sort)?.label)}
            onClick={() => patchPanel(id, { sort: SORTS[(SORTS.findIndex((s) => s.value === props.panel.sort) + 1) % SORTS.length]!.value })}
          >
            <Icon name="sort" size={13} />
          </button>
        </Show>
        <span class="al-more">
          <button class="iconbtn" data-tip="More" onClick={() => setMenu(!menu())}>
            <Icon name="more" size={14} stroke={3} />
          </button>
          <Show when={menu()}>
            <div class="menu" style={{ right: '0', top: '24px' }} onPointerDown={(e) => e.stopPropagation()}>
              <button disabled={!stopped()} onClick={restartTriggered}>
                {tl('Restart all triggered')}
              </button>
              <button disabled={!stopped()} onClick={deleteTriggered}>
                {tl('Delete all triggered')}
              </button>
              <button disabled={!alertState.log.length} onClick={clearLog}>
                {tl('Clear log')}
              </button>
              <hr />
              <button
                disabled={!alertState.alerts.length}
                onClick={() => {
                  if (!confirm(`Delete all ${alertState.alerts.length} alerts?`)) return;
                  run(() => clearAlerts('all'), 'Alerts not deleted')();
                }}
              >
                {tl('Delete all alerts')}
              </button>
            </div>
          </Show>
        </span>
      </div>

      {/* The log's clean-up in sight rather than only under the menu. */}
      <Show when={tab() === 'log' && alertState.log.length > 0}>
        <div class="al-bulk">
          <span>{alertState.log.length === 1 ? tl('1 entry') : tlf('{0} entries', alertState.log.length)}</span>
          <button class="del" onClick={clearLog}>
            <Icon name="trash" size={12} />
            <span>{tl('Clear log')}</span>
          </button>
        </div>
      </Show>

      <Show when={form()}>
        {(f) => (
          <form
            class="al-form"
            onSubmit={(e) => {
              e.preventDefault();
              void save();
            }}
          >
            <div class="al-form-title">
              {f().id === null ? tl('New alert') : tl('Edit alert')} · <MarketTag market={f().market} />
              <Show when={f().id === null}>
                <span class="al-kind">
                  <button type="button" classList={{ on: f().kind === 'price' }} onClick={() => setForm({ ...f(), kind: 'price' })}>
                    {tl('Price')}
                  </button>
                  <button type="button" classList={{ on: f().kind === 'rule' }} onClick={() => setForm({ ...f(), kind: 'rule' })}>
                    {tl('Indicator')}
                  </button>
                  <button type="button" classList={{ on: f().kind === 'script' }} onClick={() => setForm({ ...f(), kind: 'script' })}>
                    {tl('Script')}
                  </button>
                </span>
              </Show>
            </div>
            <Show
              when={f().kind !== 'price'}
              fallback={
                <>
                  <label>
                    {tl('Condition')}
                    <select value={f().condition} onChange={(e) => setForm({ ...f(), condition: e.currentTarget.value as AlertCondition })}>
                      <For each={CONDITIONS}>{(c) => <option value={c.value}>{tl(c.label)}</option>}</For>
                    </select>
                  </label>
                  <label>
                    {tl('Price')}
                    <input inputmode="decimal" value={f().price} onInput={(e) => setForm({ ...f(), price: e.currentTarget.value })} />
                  </label>
                </>
              }
            >
              {/* Started afresh for each alert: the rows are its own, read once. */}
              <Show when={`${f().id} ${f().kind}`} keyed>
                <Show
                  when={f().kind === 'script'}
                  fallback={<RuleAlertForm market={f().market} chartId={f().chartId} timeframe={f().timeframe} rule={f().rule} repeat={f().repeat} markets={f().markets} onChange={setRuleValue} />}
                >
                  <ScriptAlertForm market={f().market} chartId={f().chartId} timeframe={f().timeframe} script={f().script} repeat={f().repeat} markets={f().markets} onChange={setScriptValue} />
                </Show>
              </Show>
            </Show>
            <label>
              {tl('Message')}
              <input placeholder={tl('Optional')} maxLength={280} value={f().message} onInput={(e) => setForm({ ...f(), message: e.currentTarget.value })} />
            </label>
            <Show when={f().id === null && !alertState.account}>
              <div class="rl-note rl-page">{tl('Alerts are kept for an account: sign in with Telegram or Discord to make one.')}</div>
              <AccountCard onSignedIn={() => void loadAlerts()} />
            </Show>
            <div class="al-form-actions">
              <button type="button" class="tb" onClick={() => setForm(null)}>
                {tl('Cancel')}
              </button>
              <button type="submit" class="tb on" disabled={f().id === null && !alertState.account}>
                {f().id === null ? tl('Create') : tl('Save')}
              </button>
            </div>
          </form>
        )}
      </Show>

      <div class="scroll">
        <Show when={tab() === 'alerts'}>
          <For each={alerts()} fallback={<div class="empty">{alertState.error ? `▲ ${alertState.error}` : query() ? tl('No alert matches.') : tl('No alerts. Hover the chart’s price axis and click the clock, or use the clock above.')}</div>}>
            {(a) => (
              <div class="al-row" classList={{ stopped: !a.active }} onClick={() => openMarket(a.market)}>
                <div class="al-title">
                  <Way condition={a.condition} level={a.price} startPrice={a.startPrice} />
                  {titleOf(a)}
                </div>
                <Show when={a.message}>
                  <div class="al-message">{a.message}</div>
                </Show>
                <Show when={!a.active && a.error}>
                  <div class="al-message rl-error">▲ {a.error}</div>
                </Show>
                <div class="al-sub">
                  <MarketTag market={a.market} />
                  <span class="dim">•</span>
                  <Show when={a.active} fallback={<span class="al-state stopped" data-tip={a.error ?? undefined}>{a.error ? tl('Stopped — Error') : tl('Stopped — Triggered')}</span>}>
                    <span class="al-state active">{tl('Active')}</span>
                  </Show>
                  <Show when={!a.active && a.triggeredAt}>
                    <span class="dim">• {formatAlertTime(a.triggeredAt!)}</span>
                  </Show>
                  <Show when={a.markets}>
                    {(list) => (
                      <span class="dim" data-tip={list().map(symbolOf).join(', ')}>
                        • {a.firedBars ? Object.keys(a.firedBars).length : 0}/{list().length} {tl('fired')}
                      </span>
                    )}
                  </Show>
                  <Show when={a.active && onClose(a.condition)}>
                    <span
                      classList={{ dim: served(a) !== 'none', 'al-page': served(a) === 'none' }}
                      data-tip={
                        served(a) === 'all'
                          ? 'The server weighs it at each close too: it fires with no page open'
                          : served(a) === 'some'
                            ? 'The server weighs its markets on Binance, Bybit, OKX, Bitget, BingX and Hyperliquid; the rest only while a tradoor page is open'
                            : pageOnly(a.timeframe ?? '')
                              ? 'Under 15m: checked by this browser only, while a tradoor tab is open. It stops when the last one closes.'
                              : 'Weighed only while a tradoor page is open: the server weighs a signed-in account’s first 100 markets, from 15m up, on Binance, Bybit, OKX, Bitget, BingX and Hyperliquid'
                      }
                    >
                      • {served(a) === 'all' ? tl('Server') : served(a) === 'some' ? tl('Server, part') : tl('Page only')}
                    </span>
                  </Show>
                </div>
                <div class="al-actions" onClick={(e) => e.stopPropagation()}>
                  <Show when={!a.active}>
                    <button data-tip="Restart" aria-label={tl('Restart')} onClick={() => restartAlert(a.id).catch(failed('Alert not restarted'))}>
                      <Icon name="reset" size={13} />
                    </button>
                  </Show>
                  <button data-tip="Edit" aria-label={tl('Edit')} onClick={() => edit(a)}>
                    <Icon name="pencil" size={13} />
                  </button>
                  <button class="del" data-tip="Delete" aria-label={tl('Delete')} onClick={() => deleteAlert(a.id).catch(failed('Alert not deleted'))}>
                    <Icon name="trash" size={13} />
                  </button>
                </div>
              </div>
            )}
          </For>
        </Show>
        <Show when={tab() === 'log'}>
          <For each={log()} fallback={<div class="empty">{tl('Nothing has triggered yet.')}</div>}>
            {(l) => (
              <div class="al-row" onClick={() => openMarket(l.market)}>
                <div class="al-title">
                  <Way condition={l.condition} level={l.price} startPrice={l.startPrice} />
                  {titleOf(l)}
                </div>
                <Show when={l.text}>
                  <div class="al-message">{l.text}</div>
                </Show>
                <Show when={l.message}>
                  <div class="al-message">{l.message}</div>
                </Show>
                <div class="al-sub">
                  <MarketTag market={l.market} />
                  <span class="dim">•</span>
                  <span>
                    {onClose(l.condition) ? tl('Close') : `${conditionLabel(l.condition)} ${tl('at')}`} {formatPrice(l.value, digitsFor(l.market, l.value))}
                  </span>
                  <span class="dim">• {formatAlertTime(l.time)}</span>
                </div>
              </div>
            )}
          </For>
        </Show>
      </div>
    </div>
  );
}
