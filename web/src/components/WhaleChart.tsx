/**
 * Lazy chart bridge for Option A engine-native Whale Watcher marks:
 *  - Holds cross-venue prints/sweeps/liquidations (`holdWhaleCoin`) + optional L2 Book wall/spoof tracker (`holdWhaleBook`).
 *  - Clusters events for the chart's timeframe and pushes packed stride-6 `Float64Array` to `worker.ts` (`set_whales`).
 *  - Renders the hover inspection tooltip driven by Rust `Legend.whale` hit-testing.
 *  - Renders the chart's compact Whale overlay settings popover.
 */
import { createEffect, createMemo, createSignal, For, onCleanup, Show, untrack } from 'solid-js';
import { lastPrice, send } from '../engine/client';
import { digitsFor } from '../lib/alerts';
import { catalog } from '../lib/api';
import { useDismiss } from '../lib/dismiss';
import { ExchangeLogo, exchangeOfVenue } from '../lib/exchanges';
import { formatPrice, formatTurnover } from '../lib/format';
import { tl } from '../lib/i18n';
import { tfMs } from '../lib/timeframes';
import { formatClock } from '../lib/timezone';
import { appendHlPositionLevels, clusterForChart, packWhaleFlow, type ChartWhaleItem } from '../lib/whale-detector';
import {
  fetchWhalePositions,
  holdWhaleBook,
  holdWhaleCoin,
  loadWhaleRange,
  whaleBucketKey,
  whaleBuckets,
  whaleCoinOf,
  whaleEvents,
  whaleHistoryEvents,
  whaleHistoryLoading,
  whaleHistoryOldest,
} from '../lib/whale-kit';
import {
  ALL_WHALE_KINDS,
  hasExchangeLogo,
  KIND_LABEL,
  KIND_SHORT,
  readChartWhales,
  shortWallet,
  whaleVenueLabel,
  writeChartWhales,
  type ChartWhaleSettings,
  type HlWhalePosition,
  type HlWhaleSnapshot,
  type WhaleKind,
} from '../lib/whale-types';
import type { ChartPanelState } from '../workspace/model';
import { marketOf, patchPanel, timeframeOf } from '../workspace/store';
import './whales.css';

const MIN_PRESETS = [25_000, 50_000, 100_000, 250_000, 500_000, 1_000_000] as const;

function hlDisplayName(label: string | undefined, wallet: string): string {
  const short = shortWallet(wallet);
  const trimmed = (label ?? '').trim();
  if (!trimmed || trimmed === short || trimmed.startsWith('HL Whale ')) return short;
  return trimmed;
}

export interface WhaleChartProps {
  sid: string;
  panel: ChartPanelState;
  replayAt: number | null;
  hovered: { index: number; x: number; y: number } | null;
  /** Visible chart time range `[from, to]` (ms) from worker `viewPort` for past-candle history loading & clustering. */
  range?: { from: number; to: number; axisX?: number } | null;
  box: HTMLDivElement;
  menu: boolean;
  onMenu(open: boolean): void;
  /** Draw native whale marks, HL levels, and live ripples on the chart. */
  marks: boolean;
  /** Feed per-bar `whale_buy` / `whale_sell` USD series to Frost Script formulas. */
  script: boolean;
}

export default function WhaleChart(props: WhaleChartProps) {
  const market = () => marketOf(props.panel);
  const timeframe = () => timeframeOf(props.panel);
  const [coin, setCoin] = createSignal(whaleCoinOf(market()));
  const [liveSince, setLiveSince] = createSignal(Date.now());
  const [reducedMotion, setReducedMotion] = createSignal(
    typeof window !== 'undefined' && typeof window.matchMedia === 'function' ? window.matchMedia('(prefers-reduced-motion: reduce)').matches : false,
  );
  const [hlSnap, setHlSnap] = createSignal<HlWhaleSnapshot | null>(null);
  const [hlOpen, setHlOpen] = createSignal(false);
  const settings = createMemo(() => readChartWhales(props.panel.whalesSettings));
  useDismiss(() => props.menu, () => props.onMenu(false));
  useDismiss(hlOpen, () => setHlOpen(false));

  // React to OS reduced-motion preference changes live without reload.
  createEffect(() => {
    if (typeof window === 'undefined' || typeof window.matchMedia !== 'function') return;
    const mq = window.matchMedia('(prefers-reduced-motion: reduce)');
    const onChange = () => setReducedMotion(mq.matches);
    onChange();
    mq.addEventListener('change', onChange);
    onCleanup(() => mq.removeEventListener('change', onChange));
  });

  // Resolve exact normalized coin from catalog and reset live-ripple cutoff whenever market changes.
  createEffect(() => {
    const m = market();
    setLiveSince(Date.now());
    setCoin(whaleCoinOf(m));
    let active = true;
    void catalog().then((c) => {
      if (active) setCoin(whaleCoinOf(m, c.products));
    });
    onCleanup(() => {
      active = false;
    });
  });

  // Subscribe to cross-venue prints/sweeps/liquidations for this coin.
  createEffect(() => {
    const held = holdWhaleCoin(market(), coin());
    onCleanup(() => held.release());
  });

  // Optionally attach L2 Book wall/absorption/spoof detection on the chart's own market.
  createEffect(() => {
    if (!props.marks || !settings().walls) return;
    onCleanup(holdWhaleBook(market(), coin()));
  });

  // Best-effort poll of tracked Hyperliquid whale positions (every 45s while whale overlay is enabled).
  createEffect(() => {
    const c = coin();
    if (!props.marks || !settings().hlLevels) {
      setHlSnap(null);
      return;
    }
    let alive = true;
    const load = () => {
      void fetchWhalePositions(c)
        .then((snap) => {
          if (alive && snap && Array.isArray(snap.positions)) setHlSnap(snap);
        })
        .catch(() => {});
    };
    load();
    const poll = setInterval(load, 45_000);
    onCleanup(() => {
      alive = false;
      clearInterval(poll);
    });
  });

  const coinHlPositions = createMemo((): HlWhalePosition[] => {
    const snap = hlSnap();
    if (!snap) return [];
    const c = coin();
    const min = Math.max(settings().minUsd, 50_000);
    return snap.positions.filter((p) => p.coin === c && p.notionalUsd >= min && p.entryPx > 0);
  });

  const barMs = () => tfMs(timeframe());
  const bucketKey = createMemo(() => whaleBucketKey(settings().scope, market(), coin(), settings().minUsd, barMs()));

  // Load past-candle SQL-bucketed whale history whenever range, coin, market, scope, timeframe, or minUsd changes.
  createEffect(() => {
    const r = props.range;
    const c = coin();
    const m = market();
    const s = settings();
    const bms = barMs();
    if (!r || !Number.isFinite(r.from) || !Number.isFinite(r.to) || r.to <= r.from) return;
    const handle = setTimeout(() => {
      void loadWhaleRange({
        coin: c,
        market: m,
        scope: s.scope,
        minUsd: s.minUsd,
        from: r.from,
        to: r.to,
        barMs: bms,
      });
    }, 200);
    onCleanup(() => clearTimeout(handle));
  });

  // Merge authoritative server-bucketed past-candle aggregates with live events strictly after
  // `snapshotAt` (plus any live candle/kind not yet flushed to SQL) so zero marks blink on rollover.
  const allEvents = createMemo(() => {
    const live = whaleEvents();
    const bucketed = whaleBuckets[bucketKey()];
    if (bucketed && bucketed.events.length > 0) {
      const snapAt = bucketed.snapshotAt;
      const bms = Math.max(60_000, barMs());
      const merged = [...bucketed.events];
      const seen = new Set<string>();
      const coveredBuckets = new Set<string>();
      const bucketTag = (e: { at: number; kind: string }) =>
        `${Math.floor(e.at / bms) * bms}:${e.kind === 'print' || e.kind === 'sweep' ? 'flow' : e.kind}`;
      for (const e of merged) {
        seen.add(e.id);
        coveredBuckets.add(bucketTag(e));
      }
      for (const e of live) {
        if (seen.has(e.id)) continue;
        if (e.at > snapAt || !coveredBuckets.has(bucketTag(e))) {
          seen.add(e.id);
          merged.push(e);
        }
      }
      return merged;
    }
    const hist = whaleHistoryEvents();
    if (hist.length === 0) return live;
    if (live.length === 0) return hist;
    const seen = new Set<string>();
    const merged = [];
    for (const e of live) {
      seen.add(e.id);
      merged.push(e);
    }
    for (const e of hist) {
      if (!seen.has(e.id)) {
        seen.add(e.id);
        merged.push(e);
      }
    }
    return merged;
  });

  const packed = createMemo((): { items: ChartWhaleItem[]; flat: Float64Array } => {
    if (!props.marks) return { items: [], flat: new Float64Array(0) };
    const s = settings();
    // Read last price untracked so 30 Hz quote ticks never trigger full re-clustering or starve worker pushes.
    const anchorPrice = untrack(() => lastPrice(props.panel.id)?.price);
    const base = clusterForChart(allEvents(), {
      market: market(),
      coin: coin(),
      scope: s.scope,
      minUsd: s.minUsd,
      hiddenKinds: s.hiddenKinds,
      barMs: tfMs(timeframe()),
      replayAt: props.replayAt,
      anchorPrice,
      liveSince: liveSince(),
      ripples: s.ripples,
      reducedMotion: reducedMotion(),
      visibleRange: props.range ?? null,
    });
    if (!s.hlLevels || props.replayAt !== null) return base;
    const pos = coinHlPositions();
    if (pos.length === 0) return base;
    return appendHlPositionLevels(base, pos, { coin: coin(), minUsd: s.minUsd, anchorPrice });
  });

  const scriptFlow = createMemo((): Float64Array | undefined => {
    if (!props.script) return undefined;
    const s = settings();
    return packWhaleFlow(allEvents(), {
      market: market(),
      coin: coin(),
      scope: s.scope,
      minUsd: s.minUsd,
      replayAt: props.replayAt,
    });
  });

  // Leading + trailing throttle (<= 80ms) so live volatility never starves worker pushes on TF switch or candle rollover.
  let timer: ReturnType<typeof setTimeout> | undefined;
  let lastSentAt = 0;
  let pendingPush: { flat: Float64Array; flow: Float64Array | undefined; clearFlow: boolean } | null = null;
  let hadFlow = false;
  const flushPush = () => {
    const p = pendingPush;
    if (!p) return;
    pendingPush = null;
    lastSentAt = Date.now();
    send({ t: 'whales', id: props.sid, flat: p.flat, ...(p.flow !== undefined ? { flow: p.flow } : p.clearFlow ? { flow: new Float64Array(0) } : {}) });
  };
  createEffect(() => {
    const flat = packed().flat;
    const flow = scriptFlow();
    const clearFlow = flow === undefined && hadFlow;
    if (flow !== undefined) hadFlow = true;
    else if (clearFlow) hadFlow = false;
    pendingPush = { flat, flow, clearFlow };
    const elapsed = Date.now() - lastSentAt;
    if (timer === undefined) {
      if (elapsed >= 80) {
        flushPush();
      } else {
        timer = setTimeout(() => {
          timer = undefined;
          flushPush();
        }, 80 - elapsed);
      }
    }
  });

  onCleanup(() => {
    clearTimeout(timer);
    send({ t: 'whales', id: props.sid, flat: new Float64Array(0), flow: new Float64Array(0) });
  });

  const hoveredItem = createMemo(() => {
    if (!props.marks) return null;
    const h = props.hovered;
    if (!h) return null;
    const item = packed().items[h.index];
    return item ? { item, x: h.x, y: h.y } : null;
  });

  const updateSettings = (patch: Partial<ChartWhaleSettings>) => {
    const cur = settings();
    const next: ChartWhaleSettings = {
      minUsd: patch.minUsd ?? cur.minUsd,
      scope: patch.scope ?? cur.scope,
      walls: patch.walls ?? cur.walls,
      hlLevels: patch.hlLevels ?? cur.hlLevels,
      ripples: patch.ripples ?? cur.ripples,
      hiddenKinds: patch.hiddenKinds ?? cur.hiddenKinds,
    };
    patchPanel(props.panel.id, { whalesSettings: writeChartWhales(next) });
  };

  const toggleKind = (kind: WhaleKind) => {
    const next = new Set(settings().hiddenKinds);
    if (next.has(kind)) next.delete(kind);
    else next.add(kind);
    updateSettings({ hiddenKinds: next });
  };

  const digits = (price: number) => digitsFor(market(), price);

  return (
    <>
      <Show when={!hlOpen() && !props.menu ? hoveredItem() : null}>
        {(h) => {
          const ev = () => h().item.event;
          const list = () => h().item.events;
          const bull = () => ev().side === 'buy';
          const left = () => `${Math.max(6, Math.min(h().x + 14, (props.box?.clientWidth ?? 400) - 260))}px`;
          const top = () => `${Math.max(6, Math.min(h().y - 24, (props.box?.clientHeight ?? 300) - 180))}px`;
          const badgeText = () => {
            const id = ev().id;
            if (id.startsWith('hl-entry:')) return 'HL ENTRY';
            if (id.startsWith('hl-liq:')) return 'HL LIQ';
            return `${KIND_SHORT[ev().kind]}${list().length > 1 ? ` ×${list().length}` : (ev().prints ?? 1) > 1 ? ` ×${ev().prints}` : ''}`;
          };
          return (
            <div class="wh-tip" classList={{ bull: bull(), bear: !bull() }} style={{ left: left(), top: top() }}>
              <div class="wh-tip-head">
                <span class={`wh-badge k-${ev().kind}`} classList={{ bull: bull(), bear: !bull() }}>
                  {badgeText()}
                </span>
                <span class="dim">{bull() ? tl('BUY') : tl('SELL')}</span>
                <span class="wh-tip-usd num">${formatTurnover(ev().usd)}</span>
              </div>
              <div class="wh-tip-grid">
                <span class="dim">{tl('Venue')}</span>
                <span class="v">
                  <Show when={hasExchangeLogo(ev().venue)}>
                    <ExchangeLogo exchange={exchangeOfVenue(ev().venue)} size={11} />
                  </Show>
                  {list().length > 1 ? `${new Set(list().map((e) => e.venue)).size} venues` : whaleVenueLabel(ev().venue)}
                </span>
                <span class="dim">{tl('Price')}</span>
                <span class="v num">
                  {formatPrice(ev().price, digits(ev().price))}
                  <Show when={ev().endPrice !== undefined && ev().endPrice !== ev().price}>
                    {' → '}
                    {formatPrice(ev().endPrice!, digits(ev().endPrice!))}
                  </Show>
                </span>
                <span class="dim">{tl('Size')}</span>
                <span class="v num">
                  {formatTurnover(ev().qty)} {ev().coin}
                </span>
                <Show when={ev().wallet}>
                  {(w) => (
                    <>
                      <span class="dim">{tl('Wallet')}</span>
                      <span class="v num wh-wallet" title={w()}>
                        {shortWallet(w())}
                      </span>
                    </>
                  )}
                </Show>
                <span class="dim">{tl('Time')}</span>
                <span class="v num">{ev().at <= 1 ? tl('Live HL') : formatClock(ev().at)}</span>
              </div>
              <Show when={ev().label}>{(lbl) => <div class="wh-tip-note">{lbl()}</div>}</Show>
              <Show when={list().length > 1}>
                <div class="wh-tip-list">
                  <For each={[...list()].sort((a, b) => b.usd - a.usd).slice(0, 4)}>
                    {(sub) => (
                      <div class="wh-tip-row">
                        <Show when={hasExchangeLogo(sub.venue)}>
                          <ExchangeLogo exchange={exchangeOfVenue(sub.venue)} size={10} />
                        </Show>
                        <span class="dim">{whaleVenueLabel(sub.venue)}</span>
                        <span class="num">${formatTurnover(sub.usd)}</span>
                      </div>
                    )}
                  </For>
                  <Show when={list().length > 4}>
                    <div class="dim">+{list().length - 4} more fills in cluster</div>
                  </Show>
                </div>
              </Show>
            </div>
          );
        }}
      </Show>

      <Show when={props.marks && settings().hlLevels && props.replayAt === null && coinHlPositions().length > 0}>
        <div class="wh-hl-anchor" onPointerDown={(e) => e.stopPropagation()}>
          <button
            class="wh-hl-chip"
            classList={{ on: hlOpen() }}
            data-tip="Tracked Hyperliquid whale entry & liquidation levels"
            onClick={() => setHlOpen((v) => !v)}
          >
            <span>HL</span>
            <span class="num">{coinHlPositions().length}</span>
          </button>
          <Show when={hlOpen()}>
            <div class="wh-hl-pop">
              <div class="wh-menu-row">
                <strong>HL Whales · {coin()}</strong>
                <span class="wh-hl-sec num">{hlSnap()?.trackedWallets ?? 0} wallets</span>
              </div>
              <div class="wh-hl-list">
                <For each={coinHlPositions().slice(0, 6)}>
                  {(p) => {
                    const isLong = p.side === 'long';
                    const pnlPos = p.unrealizedPnl >= 0;
                    const name = hlDisplayName(p.label, p.wallet);
                    return (
                      <div class="wh-hl-item">
                        <div class="wh-hl-top">
                          <span class="wh-badge" classList={{ bull: isLong, bear: !isLong }}>
                            {isLong ? 'L' : 'S'} {p.leverage != null && p.leverage > 0 ? `${p.leverage.toFixed(0)}x` : ''}
                          </span>
                          <span class="wh-wallet" title={p.wallet}>
                            {name}
                          </span>
                          <span class="num" style={{ 'margin-left': 'auto', 'font-weight': '600' }}>
                            ${formatTurnover(p.notionalUsd)}
                          </span>
                        </div>
                        <div class="wh-hl-sub num">
                          <span class="wh-hl-sec">E {formatPrice(p.entryPx, digits(p.entryPx))}</span>
                          <Show when={p.liquidationPx !== null && p.liquidationPx > 0}>
                            <span class="wh-hl-sec">· Liq {formatPrice(p.liquidationPx!, digits(p.liquidationPx!))}</span>
                          </Show>
                          <span classList={{ bull: pnlPos, bear: !pnlPos }} style={{ 'margin-left': 'auto' }}>
                            {pnlPos ? '+' : '-'}${formatTurnover(Math.abs(p.unrealizedPnl))}
                          </span>
                        </div>
                      </div>
                    );
                  }}
                </For>
              </div>
            </div>
          </Show>
        </div>
      </Show>

      <Show when={props.menu}>
        <div class="wh-menu" onPointerDown={(e) => e.stopPropagation()}>
          <div class="wh-menu-row">
            <strong>{tl('Whale Watcher')}</strong>
            <button
              class="tb"
              onClick={() => {
                props.onMenu(false);
                patchPanel(props.panel.id, { whales: false });
              }}
            >
              {tl('Hide')}
            </button>
          </div>
          <div class="wh-menu-row">
            <span class="dim">{tl('Min size')}</span>
            <select value={settings().minUsd} onChange={(e) => updateSettings({ minUsd: Number(e.currentTarget.value) })}>
              <For each={MIN_PRESETS}>{(v) => <option value={v}>≥ ${formatTurnover(v)}</option>}</For>
            </select>
          </div>
          <div class="wh-menu-row">
            <span class="dim">{tl('Scope')}</span>
            <span class="wh-seg">
              <button classList={{ on: settings().scope === 'coin' }} onClick={() => updateSettings({ scope: 'coin' })}>
                {coin()} all
              </button>
              <button classList={{ on: settings().scope === 'market' }} onClick={() => updateSettings({ scope: 'market' })}>
                {tl('Market')}
              </button>
            </span>
          </div>
          <div class="wh-kinds">
            <For each={ALL_WHALE_KINDS}>
              {(k) => (
                <label class="wh-check">
                  <input type="checkbox" checked={!settings().hiddenKinds.has(k)} onChange={() => toggleKind(k)} />
                  <span>{tl(KIND_LABEL[k])}</span>
                </label>
              )}
            </For>
          </div>
          <label class="wh-check">
            <input type="checkbox" checked={settings().walls} onChange={(e) => updateSettings({ walls: e.currentTarget.checked })} />
            <span>{tl('Track L2 book walls & spoofs')}</span>
          </label>
          <label class="wh-check">
            <input type="checkbox" checked={settings().hlLevels} onChange={(e) => updateSettings({ hlLevels: e.currentTarget.checked })} />
            <span>{tl('Hyperliquid whale entry & liq levels')}</span>
          </label>
          <label class="wh-check">
            <input type="checkbox" checked={settings().ripples} onChange={(e) => updateSettings({ ripples: e.currentTarget.checked })} />
            <span>{tl('Live mega-whale ripples')}</span>
          </label>
          <div class="dim" style={{ 'font-size': '.6rem' }}>
            {packed().items.length} marks plotted ({coin()})
            <Show when={whaleHistoryLoading()}> · {tl('loading history…')}</Show>
            <Show when={!whaleHistoryLoading() && whaleHistoryOldest[coin()]}>
              {(oldest) => <> · {tl('since')} {formatClock(oldest())}</>}
            </Show>
          </div>
        </div>
      </Show>
    </>
  );
}
