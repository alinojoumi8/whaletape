/**
 * The order book heatmap on a chart: its canvas under the engine's, the book
 * sampled while any chart shows it, a strip of settings over the chart, and a
 * magnifier on the cells under the pointer. Loaded the first time a chart
 * switches it on; until then none of it costs a byte or a socket.
 */
import { createEffect, createMemo, createSignal, For, onCleanup, onMount, Show } from 'solid-js';
import { send } from '../engine/client';
import type { HeatHover, HeatIn, HeatLevels, HeatOut } from '../engine/heat-worker';
import { decimalsOf, formatPrice } from '../lib/format';
import { colormap, COLORMAPS, css, HEAT_DEFAULTS, heatStep, isLight, ramp as rampOf, readHeat, sample, SAMPLE_MS, short, sideStops, words, writeHeat, type HeatSettings } from '../lib/heatmap';
import { Icon } from '../lib/icons';
import { bestAsk, bestBid, holdFlow, releaseFlow } from '../lib/orderflow';
import { catalog, type Product } from '../lib/api';
import { useDismiss } from '../lib/dismiss';
import { parseMarket, venueLabel, VENUES, type Venue } from '../lib/markets';
import { resolveOther } from '../lib/other-markets';
import { CHART_THEME } from '../lib/theme';
import { recorderSettings } from '../lib/fp-settings';
import { doc, marketOf, patchPanel, timeframeOf } from '../workspace/store';
import type { ChartPanelState } from '../workspace/model';
import { tfMs } from '../lib/timeframes';
import { formatClock } from '../lib/timezone';
import { Segmented, Switch, Tabs } from './controls';

let worker: Worker | null = null;
const hovers = new Map<string, (cell: HeatHover | null) => void>();
const levelsOf = new Map<string, (levels: HeatLevels) => void>();

function heat(): Worker {
  if (worker) return worker;
  worker = new Worker(new URL('../engine/heat-worker.ts', import.meta.url), { type: 'module', name: 'tradoor-heatmap' });
  worker.onmessage = (e: MessageEvent<HeatOut>) => {
    const m = e.data;
    if (m.t === 'hover') hovers.get(m.id)?.(m.cell);
    else if (m.t === 'levels') levelsOf.get(m.id)?.(m.levels);
  };
  return worker;
}
const post = (m: HeatIn, transfer: Transferable[] = []) => heat().postMessage(m, transfer);

const STEPS = 'tradoor-heat-steps';

/** The markets the server records, and their rows' height: sampled here at the same, so both line up. */
let served: Promise<Map<string, number>> | null = null;
const servedSteps = () =>
  (served ??= fetch('/api/heatmap/markets')
    .then((r) => (r.ok ? r.json() : { markets: [] }))
    .then((b: { markets?: { market: string; step: number }[] }) => new Map((b.markets ?? []).map((m) => [m.market, m.step])))
    .catch(() => new Map()));

/** The rows' height a market was recorded at before, while it still suits the price; else `fresh`, kept for next time. */
function rowsOf(market: string, fresh: number): number {
  let steps: Record<string, number> = {};
  try {
    steps = JSON.parse(localStorage.getItem(STEPS) ?? '{}') ?? {};
  } catch {
    // None kept, or no storage.
  }
  const kept = steps[market];
  if (typeof kept === 'number' && kept >= fresh / 2 && kept <= fresh * 2) return kept;
  try {
    localStorage.setItem(STEPS, JSON.stringify({ ...steps, [market]: fresh }));
  } catch {
    // The step is kept for this page alone.
  }
  return fresh;
}

/**
 * A tape's books sampled every SAMPLE_MS for as long as a chart shows them:
 * the chart's own market first, then any others of the same coin summed in
 * (Aggregate). `key` names the tape: the market alone, or the markets joined.
 */
const recorders = new Map<string, { users: number; stop: () => void }>();

/** The tape a chart's markets make: its own market's name alone, or every one of them joined. */
export const tapeKey = (markets: readonly string[]): string => markets.join('+');

function record(markets: readonly string[]): () => void {
  const key = tapeKey(markets);
  let r = recorders.get(key);
  if (!r) {
    const flows = markets.map((m) => holdFlow(m));
    let step = 0;
    let server: number | undefined;
    let ready = false;
    // The chart's own market's rows: an aggregated tape lies over its history, so it keeps the same.
    void servedSteps().then((m) => ((server = m.get(markets[0]!)), (ready = true)));
    const timer = setInterval(() => {
      if (!ready) return;
      const live = flows.filter((f) => f.state.book === 'live' && f.book.bids.size > 0 && f.book.asks.size > 0);
      if (live.length === 0) return;
      // The price from the chart's own book where it is live, else the first that is.
      const lead = live.includes(flows[0]!) ? flows[0]! : live[0]!;
      const mid = (bestBid(lead.book.bids) + bestAsk(lead.book.asks)) / 2;
      if (!(mid > 0)) return;
      // The rows' height is set by the first sample and kept, across reloads too: the columns kept from before line up only at the same rows.
      step ||= server ?? rowsOf(markets[0]!, heatStep(mid, lead.tick()));
      const now = Date.now();
      const { base, sizes, bid, reach } = sample(live.map((f) => f.book), step, mid);
      post({ t: 'col', market: key, time: now, step, mid, base, sizes, bid, reach }, [sizes.buffer]);
      // Aggregated, the chart's own market goes on being recorded too: back to it alone, nothing is missing.
      if (flows.length > 1 && live.includes(flows[0]!)) {
        const own = sample([flows[0]!.book], step, mid);
        post({ t: 'col', market: markets[0]!, time: now, step, mid, base: own.base, sizes: own.sizes, bid: own.bid }, [own.sizes.buffer]);
      }
    }, SAMPLE_MS);
    r = {
      users: 0,
      stop: () => {
        clearInterval(timer);
        // Let go of soon: with every exchange ticked, two dozen sockets kept five minutes is what slowed the page.
        for (const f of flows) releaseFlow(f, 10_000);
      },
    };
    recorders.set(key, r);
  }
  r.users += 1;
  return () => {
    if (--r.users > 0) return;
    r.stop();
    recorders.delete(key);
  };
}

/** A CSS colour as `#rrggbb`, whatever it was written as. */
function hex(color: string): string {
  const ctx = new OffscreenCanvas(1, 1).getContext('2d')!;
  ctx.fillStyle = color;
  const v = ctx.fillStyle;
  if (v.startsWith('#')) return v;
  const [r = 0, g = 0, b = 0] = v.match(/\d+/g)!.map(Number);
  return `#${[r, g, b].map((c) => c.toString(16).padStart(2, '0')).join('')}`;
}

export interface HeatmapProps {
  /** The engine slot this heatmap draws under. */
  sid: string;
  /** The chart's panel: its market, timeframe and the heatmap's settings, read and saved here. */
  panel: ChartPanelState;
  gl: HTMLCanvasElement;
  box: HTMLDivElement;
  /** Its settings open, under the toolbar's button. */
  menu: boolean;
  onMenu: (open: boolean) => void;
  /** A finger's crosshair, where the chart draws it: the lens follows it, as a mouse's pointer. */
  finger?: { x: number; y: number } | null;
}

/** A position on the slider, 0 to 1, for a size between the least and most held: sizes in a book run over orders of magnitude. */
const toPos = (v: number, lo: number, hi: number) => (lo > 0 && hi > lo && v > 0 ? Math.min(1, Math.max(0, Math.log(v / lo) / Math.log(hi / lo))) : 0);
const fromPos = (p: number, lo: number, hi: number) => lo * (hi / lo) ** p;

export function Heatmap(own: HeatmapProps) {
  const id = own.sid;
  // What the chart panel used to hand over, read here: the chart's own startup carries none of it.
  const props = {
    get market() {
      return marketOf(own.panel);
    },
    get barMs() {
      return tfMs(timeframeOf(own.panel));
    },
    get background() {
      return doc.theme.background ?? CHART_THEME.find((t) => t.name === 'background')?.value ?? '#0f0f0f';
    },
    get settings() {
      return own.panel.heatSettings;
    },
    get gl() {
      return own.gl;
    },
    get box() {
      return own.box;
    },
    get menu() {
      return own.menu;
    },
    onMenu: (open: boolean) => own.onMenu(open),
    onSettings: (heatSettings: string) => patchPanel(own.panel.id, { heatSettings }),
    onClose: () => {
      own.onMenu(false);
      patchPanel(own.panel.id, { heat: false });
    },
  };
  const canvas = document.createElement('canvas');
  canvas.className = 'heatcanvas';
  const settings = () => readHeat(props.settings);
  const change = (patch: Partial<HeatSettings>) => props.onSettings(writeHeat({ ...settings(), ...patch }));
  const [size, setSize] = createSignal({ width: 0, height: 0, dpr: devicePixelRatio });
  const [cell, setCell] = createSignal<{ h: HeatHover; x: number; y: number; finger?: boolean } | null>(null);
  const open = () => props.menu;
  const setOpen = (v: boolean | ((was: boolean) => boolean)) => props.onMenu(typeof v === 'function' ? v(open()) : v);
  /** Where the settings open: under the toolbar's Heatmap button, else (from the quick toolbar) atop the chart. */
  const anchor = () => {
    const b = props.box.closest('.chartcol')?.querySelector('.heat-btn')?.getBoundingClientRect();
    const r = props.box.getBoundingClientRect();
    return b && b.width > 0 ? { left: b.left, top: b.bottom + 4 } : { left: r.left + r.width / 2 - 160, top: r.top + 60 };
  };
  const [tab, setTab] = createSignal<'general' | 'interaction' | 'aggregate'>('general');
  const [levels, setLevels] = createSignal<HeatLevels | null>(null);
  useDismiss(open, () => setOpen(false));

  onMount(() => {
    props.box.insertBefore(canvas, props.gl);
    const offscreen = canvas.transferControlToOffscreen();
    const channel = new MessageChannel();
    post({ t: 'chart', id, canvas: offscreen, port: channel.port2 }, [offscreen, channel.port2]);
    send({ t: 'heat', id, port: channel.port1, bg: `${hex(props.background)}00` }, [channel.port1]);
    const observer = new ResizeObserver(() => {
      const r = props.box.getBoundingClientRect();
      setSize({ width: r.width, height: r.height, dpr: devicePixelRatio });
    });
    observer.observe(props.box);
    levelsOf.set(id, setLevels);

    // The magnifier: asked of the worker once a frame at most, as the pointer moves.
    let at: { x: number; y: number; finger?: boolean } | null = null;
    let frame = 0;
    hovers.set(id, (h) => setCell(h && at ? { h, ...at } : null));
    const move = (e: PointerEvent) => {
      if (e.pointerType === 'touch' || !settings().lens) return;
      const r = props.box.getBoundingClientRect();
      at = { x: e.clientX - r.left, y: e.clientY - r.top };
      frame ||= requestAnimationFrame(() => {
        frame = 0;
        if (at) post({ t: 'hover', id, x: at.x, y: at.y, grid: settings().lensGrid });
      });
    };
    const leave = (e: PointerEvent) => {
      // A finger lifted can leave its crosshair standing: the lens goes with the crosshair, below.
      if (e.pointerType === 'touch') return;
      at = null;
      setCell(null);
    };
    // A finger's crosshair (a hold, then a drag) asks for the lens as the mouse does.
    let fingered = false;
    createEffect(() => {
      const f = own.finger;
      if (f && settings().lens) {
        fingered = true;
        at = { x: f.x, y: f.y, finger: true };
        frame ||= requestAnimationFrame(() => {
          frame = 0;
          if (at) post({ t: 'hover', id, x: at.x, y: at.y, grid: settings().lensGrid });
        });
      } else if (fingered) {
        fingered = false;
        at = null;
        setCell(null);
      }
    });
    props.box.addEventListener('pointermove', move, { passive: true });
    props.box.addEventListener('pointerleave', leave);
    onCleanup(() => {
      observer.disconnect();
      cancelAnimationFrame(frame);
      props.box.removeEventListener('pointermove', move);
      props.box.removeEventListener('pointerleave', leave);
      hovers.delete(id);
      levelsOf.delete(id);
    });
  });

  // The other exchanges' markets of this coin, as the catalogue lists them, for Aggregate.
  const [products, setProducts] = createSignal<readonly Product[]>([]);
  void catalog().then((c) => setProducts(c.products), () => undefined);
  /** Every venue with a book, and the chart's coin's market there, where it is listed. */
  const listed = createMemo(() => {
    const own = parseMarket(props.market)?.venue;
    return VENUES.filter((v) => v !== 'index').map((venue) => ({ venue, market: venue === own ? props.market : resolveOther(venue, props.market, products()) })).flatMap((v) => (v.market === null ? [] : [{ venue: v.venue as Venue, market: v.market }]));
  });
  const chosen = () => new Set(settings().exchanges.split(',').filter(Boolean));
  /** The books summed: the chart's own, then the others chosen, as the catalogue names them. */
  const markets = createMemo(
    () => [props.market, ...listed().filter((v) => v.market !== props.market && chosen().has(v.venue)).map((v) => v.market)],
    undefined,
    { equals: (a, b) => a.join() === b.join() },
  );
  const toggle = (venues: readonly string[], on: boolean) => {
    const next = chosen();
    for (const v of venues) if (on) next.add(v); else next.delete(v);
    change({ exchanges: [...next].join(',') });
  };
  // Kept in this browser as long as Settings, General keeps footprints.
  createEffect(() => post({ t: 'keep', ...recorderSettings() }));
  createEffect(() => onCleanup(record(markets())));
  // The background is the heatmap's to paint under a see-through chart; a theme change reaches both.
  createEffect(() => send({ t: 'heat', id, bg: `${hex(props.background)}00` }));
  /** A light chart takes the heatmap's light colours: the faint end fades into the white. */
  const light = () => isLight(hex(props.background));
  const colors = () => colormap(settings().colormap, light());
  /** The candles' colours, as the chart's theme has them now. */
  const candle = (name: 'bull' | 'bear') => doc.theme[name] ?? CHART_THEME.find((t) => t.name === name)?.value ?? (name === 'bull' ? '#a4c588' : '#d97161');
  /** The book now's colours, bids then asks: the candles' unless chosen. */
  const sides = (): [string, string] => [settings().bidColor || candle('bear'), settings().askColor || candle('bull')];
  /** Bids' and asks' ramps, for the two sides apart: dark to their colour to near white. */
  const sideColors = createMemo(() => sides().map((c) => rampOf(sideStops(hex(c)), light())));
  /** The colormap, then bids' and asks' ramps, 256 each, as the worker takes them. */
  const lut = () => words([...colors(), ...sideColors()[0]!, ...sideColors()[1]!]);
  createEffect(() => post({ t: 'set', id, market: tapeKey(markets()), settings: settings(), lut: lut(), colors: colors().map(css), sides: sides(), bg: props.background, barMs: props.barMs, ...size() }));
  createEffect(() => {
    if (!settings().lens) setCell(null);
  });

  onCleanup(() => {
    send({ t: 'heat', id, port: null, bg: props.background });
    post({ t: 'drop', id });
    canvas.remove();
  });

  const unit = (v: number) => {
    const s = settings();
    const n = s.compact ? short(v) : Math.round(v).toLocaleString('en-US');
    return s.quote ? `$${n}` : n;
  };
  const ramp = () => `linear-gradient(90deg, ${colors().filter((_, i) => i % 32 === 0 || i === 255).map(css).join(', ')})`;

  /** The slider's ends: the least and most held, widened to the range in use. */
  const span = () => {
    const l = levels();
    if (!l || !(l.most > 0)) return null;
    const lo = Math.max(l.least, l.most / 1e4, 1e-9);
    return { lo: Math.min(lo, l.min || lo), hi: Math.max(l.most, l.max) };
  };
  const drag = (which: 'min' | 'max') => (e: PointerEvent) => {
    const track = (e.currentTarget as HTMLElement).parentElement!;
    const sp = span();
    if (!sp) return;
    e.preventDefault();
    const moveTo = (ev: PointerEvent) => {
      const r = track.getBoundingClientRect();
      const p = Math.min(1, Math.max(0, (ev.clientX - r.left) / r.width));
      const v = fromPos(p, sp.lo, sp.hi);
      const l = levels()!;
      const other = which === 'min' ? l.max : l.min;
      // A handle never passes the other.
      const ok = which === 'min' ? Math.min(v, other * 0.98) : Math.max(v, other * 1.02);
      change({ [which]: Number(ok.toPrecision(3)) });
    };
    const up = () => {
      removeEventListener('pointermove', moveTo);
      removeEventListener('pointerup', up);
    };
    addEventListener('pointermove', moveTo);
    addEventListener('pointerup', up);
    moveTo(e);
  };
  const resetRange = () => change({ min: 0, max: 0, gamma: HEAT_DEFAULTS.gamma });


  const Slider = () => (
    <Show when={span()} fallback={<span class="heat-ramp wide" style={{ background: ramp() }} />}>
      {(sp) => (
        <span class="heat-slider" data-tip="The intensity range: below the left handle stays background, the right handle reaches the brightest colour. Drag either; Reset gives the range worked out from the book">
          <span class="heat-track" style={{ background: ramp() }}>
            <i class="heat-handle" style={{ left: `${toPos(levels()!.min, sp().lo, sp().hi) * 100}%` }} onPointerDown={drag('min')} />
            <i class="heat-handle" style={{ left: `${toPos(levels()!.max, sp().lo, sp().hi) * 100}%` }} onPointerDown={drag('max')} />
          </span>
        </span>
      )}
    </Show>
  );

  const Choice = <T extends string | number | boolean>(p: { label: string; value: T; options: readonly (readonly [T, string])[]; set: (v: T) => void; tip?: string }) => (
    <div class="heat-row" data-tip={p.tip}>
      <span class="dim">{p.label}</span>
      <Segmented label={p.label} items={p.options.map(([id, label]) => ({ id, label }))} value={p.value} onChange={p.set} />
    </div>
  );
  const onOff = [
    [true, 'On'],
    [false, 'Off'],
  ] as const;

  return (
    <>
      <Show when={settings().toolbar}>
        <div class="heatbar" onPointerDown={(e) => e.stopPropagation()}>
          <b>Heatmap</b>
          <Slider />
          <button class="iconbtn" aria-label="Reset intensity range" data-tip="Reset intensity range" onClick={resetRange}>
            <Icon name="reset" size={12} />
          </button>
          <button class="iconbtn" classList={{ on: open() }} aria-label="Heatmap settings" data-tip="Heatmap settings" onClick={() => setOpen((v) => !v)}>
            <Icon name="settings" size={13} />
          </button>
        </div>
      </Show>
        <Show when={props.menu && anchor()}>
          {(at) => (
          <div class="heatmenu" style={{ left: `${Math.max(8, Math.min(at().left, innerWidth - 328))}px`, top: `${at().top}px` }} onPointerDown={(e) => e.stopPropagation()}>
            <div class="heat-row heat-head">
              <b>Heatmap</b>
              <Switch on label="Turn the heatmap off" onChange={() => props.onClose()} />
              <button class="iconbtn heat-x" aria-label="Close the settings" onClick={() => setOpen(false)}>
                <Icon name="close" size={12} />
              </button>
            </div>
            <div class="heat-row">
              <Tabs
                class="heat-tabs"
                items={[
                  { id: 'general', label: 'General' },
                  { id: 'interaction', label: 'Interaction' },
                  { id: 'aggregate', label: `Aggregate${markets().length > 1 ? ` ${markets().length}` : ''}` },
                ]}
                value={tab()}
                onChange={setTab}
              />
            </div>
            <Show when={tab() === 'general'}>
              <Choice label="Resolution" value={settings().resolution} options={[['hd', 'HD'], ['sd', 'SD']] as const} set={(resolution) => change({ resolution })} tip="HD: a cell a row of the book, for lower timeframes. SD: four rows a cell, for higher ones" />
              <div class="heat-row heat-maps">
                <span class="dim">Colormap</span>
                <For each={Object.entries(COLORMAPS)}>
                  {([key, c]) => (
                    <button
                      class="heat-swatch"
                      classList={{ on: settings().colormap === key }}
                      data-tip={c.name}
                      style={{ background: `linear-gradient(90deg, ${colormap(key).filter((_, i) => i % 51 === 0).map(css).join(', ')})` }}
                      onClick={() => change({ colormap: key })}
                    />
                  )}
                </For>
              </div>
              <div class="heat-row">
                <span class="dim">Intensity</span>
                <Slider />
              </div>
              <div class="heat-row">
                <span class="dim">Minimum</span>
                <input class="heat-num" type="number" min="0" placeholder={levels() ? unit(levels()!.autoMin) : 'auto'} value={settings().min || ''} onChange={(e) => change({ min: Math.max(0, Number(e.currentTarget.value) || 0) })} />
              </div>
              <div class="heat-row">
                <span class="dim">Maximum</span>
                <input class="heat-num" type="number" min="0" placeholder={levels() ? unit(levels()!.autoMax) : 'auto'} value={settings().max || ''} onChange={(e) => change({ max: Math.max(0, Number(e.currentTarget.value) || 0) })} />
              </div>
              <Choice label="Auto range" value={settings().sensitivity} options={[['high', 'More'], ['med', 'Some'], ['low', 'Walls']] as const} set={(sensitivity) => change({ sensitivity })} tip="How much lights up where the range is left to the book: used while Minimum or Maximum is empty" />
              <div class="heat-row">
                <span class="dim">Gamma</span>
                <input type="range" min="0.2" max="3" step="0.05" value={settings().gamma} onInput={(e) => change({ gamma: Number(e.currentTarget.value) })} />
                <span class="num">{settings().gamma.toFixed(2)}</span>
              </div>
              <div class="heat-row">
                <span class="dim">Opacity</span>
                <input type="range" min="0.1" max="1" step="0.05" value={settings().opacity} onInput={(e) => change({ opacity: Number(e.currentTarget.value) })} />
                <span class="num">{Math.round(settings().opacity * 100)}%</span>
              </div>
              <Choice label="Draw" value={settings().show} options={[['heat', 'Heatmap'], ['profile', 'Book now'], ['both', 'Both']] as const} set={(show) => change({ show })} />
              <Choice
                label="Book sides"
                value={settings().sides}
                options={[['together', 'Together'], ['apart', 'Apart'], ['bids', 'Bids'], ['asks', 'Asks']] as const}
                set={(sides) => change({ sides })}
                tip="Together: bids and asks summed in the colormap. Apart: bids and asks in their own colours. Bids or Asks: that side alone"
              />
              <div class="heat-row" data-tip="The book now's bids and asks: the candles' colours, following the theme, unless chosen here">
                <span class="dim">Book colours</span>
                <label class="heat-colour" data-tip="Bids' colour">
                  <input type="color" value={hex(sides()[0])} onInput={(e) => change({ bidColor: e.currentTarget.value })} />
                  <span class="dim">Bids</span>
                </label>
                <label class="heat-colour" data-tip="Asks' colour">
                  <input type="color" value={hex(sides()[1])} onInput={(e) => change({ askColor: e.currentTarget.value })} />
                  <span class="dim">Asks</span>
                </label>
                <Show when={settings().askColor || settings().bidColor}>
                  <button class="tb" data-tip="Back to the candles' colours" onClick={() => change({ askColor: '', bidColor: '' })}>
                    Candles
                  </button>
                </Show>
              </div>
              <button class="tb heat-reset" onClick={resetRange}>
                Reset intensity range
              </button>
            </Show>
            <Show when={tab() === 'interaction'}>
              <Choice label="Cell values" value={settings().cellValues} options={onOff} set={(cellValues) => change({ cellValues })} tip="Each cell's size written in it, where it is drawn big enough" />
              <Choice label="Compact" value={settings().compact} options={onOff} set={(compact) => change({ compact })} tip="Sizes short: 1.2K" />
              <Choice label="Quote values" value={settings().quote} options={onOff} set={(quote) => change({ quote })} tip="Sizes in the quote currency rather than the coin" />
              <Choice label="Zoom tooltip" value={settings().lens} options={onOff} set={(lens) => change({ lens })} tip="A magnifier on the cells under the pointer" />
              <Choice label="Lens grid" value={settings().lensGrid} options={[[3, '3×3'], [5, '5×5']] as const} set={(lensGrid) => change({ lensGrid })} />
              <Choice label="Quick toolbar" value={settings().toolbar} options={onOff} set={(toolbar) => change({ toolbar })} tip="The intensity slider and these settings on the chart" />
              <Choice label="Extend latest" value={settings().extend} options={[['off', 'Off'], ['viewport', 'Viewport'], ['bars', 'Fixed bars']] as const} set={(extend) => change({ extend })} tip="The latest column carried on to the right as it updates: to the chart's edge, or so many bars" />
              <Show when={settings().extend === 'bars'}>
                <div class="heat-row">
                  <span class="dim">Extension bars</span>
                  <input class="heat-num" type="number" min="1" max="500" value={settings().extendBars} onChange={(e) => change({ extendBars: Math.min(500, Math.max(1, Math.round(Number(e.currentTarget.value) || 1))) })} />
                </div>
              </Show>
            </Show>
            <Show when={tab() === 'aggregate'}>
              <p class="dim heat-note">The same coin's book on other exchanges, summed into each row. Recorded from when it is chosen: the history kept is the chart's own market's.</p>
              <For each={[['Futures', 'perp'], ['Spot', 'spot']] as const}>
                {([title, kind]) => {
                  const venues = () => listed().filter((v) => v.venue.endsWith(kind));
                  const others = () => venues().filter((v) => v.market !== props.market).map((v) => v.venue);
                  const all = () => others().length > 0 && others().every((v) => chosen().has(v));
                  return (
                    <Show when={venues().length > 0}>
                      <div class="heat-row heat-group">
                        <b>{title}</b>
                        <button class="tb" classList={{ on: all() }} disabled={others().length === 0} onClick={() => toggle(others(), !all())}>
                          All
                        </button>
                      </div>
                      <div class="heat-venues">
                        <For each={venues()}>
                          {(v) => {
                            const own = () => v.market === props.market;
                            return (
                              <label class="heat-venue" classList={{ on: own() || chosen().has(v.venue) }}>
                                <input type="checkbox" checked={own() || chosen().has(v.venue)} disabled={own()} onChange={(e) => toggle([v.venue], e.currentTarget.checked)} />
                                <span>{venueLabel(v.market)}</span>
                                <Show when={own()}>
                                  <span class="dim">current</span>
                                </Show>
                              </label>
                            );
                          }}
                        </For>
                      </div>
                    </Show>
                  );
                }}
              </For>
            </Show>
          </div>
          )}
        </Show>
      <Show when={cell()}>
        {(c) => {
          const h = () => c().h;
          const n = () => h().times.length;
          const width = () => (n() === 5 ? 340 : 252);
          const left = () => Math.min(c().x + 16, props.box.clientWidth - width() - 8);
          const tall = () => (n() === 5 ? 230 : 176);
          // Under a finger it opens above it, where the hand does not cover it.
          const top = () => Math.max(4, Math.min(c().finger && c().y - tall() - 40 >= 4 ? c().y - tall() - 40 : c().y + (c().finger ? 40 : 16), props.box.clientHeight - tall()));
          const mid = () => Math.floor(n() / 2);
          const away = () => (h().mid > 0 ? ((h().prices[mid()]! + h().step / 2) / h().mid - 1) * 100 : 0);
          const digits = () => decimalsOf(h().step);
          return (
            <div class="heat-lens" style={{ left: `${left()}px`, top: `${top()}px`, width: `${width()}px` }}>
              <div class="heat-lens-head">
                <b>{formatClock(h().times[mid()]!).slice(0, 8)}</b>
                <span class="dim">
                  {formatPrice(h().prices[mid()]!, digits())} – {formatPrice(h().prices[mid()]! + h().step, digits())} · {h().span >= 60_000 ? `${Math.round(h().span / 60_000)} min` : `${h().span / 1000} s`} a column
                </span>
              </div>
              <div class="heat-grid" style={{ 'grid-template-columns': `auto repeat(${n()}, 1fr)` }}>
                <span />
                <For each={h().times}>{(t, i) => <span class="dim" classList={{ mid: i() === mid() }}>{formatClock(t).slice(0, h().span >= 60_000 ? 5 : 8)}</span>}</For>
                <For each={h().cells}>
                  {(row, r) => (
                    <>
                      <span class="dim price">{formatPrice(h().prices[r()]!, digits())}</span>
                      <For each={row}>
                        {(v, i) => {
                          const shade = h().shades[r()]![i()]!;
                          // Apart, a bid's colour is from the bids' ramp and an ask's (256 on) from the asks'.
                          const apart = settings().sides === 'apart';
                          const s = shade % 256;
                          const colour = shade < 0 ? undefined : css((apart ? sideColors()[shade >= 256 ? 1 : 0]! : colors())[s]!);
                          return (
                            <span class="heat-cell" classList={{ mid: r() === mid() && i() === mid(), lit: s > 170 }} style={{ background: colour }}>
                              {v > 0 ? unit(v) : '·'}
                            </span>
                          );
                        }}
                      </For>
                    </>
                  )}
                </For>
              </div>
              <div class="heat-lens-foot">
                <span class="dim">Resting here</span>
                <b>{h().cells[mid()]![mid()]! > 0 ? unit(h().cells[mid()]![mid()]!) : 'none'}</b>
                <span class="dim">From the price</span>
                <b classList={{ up: away() > 0, down: away() < 0 }}>
                  {away() > 0 ? '+' : ''}
                  {away().toFixed(2)}%
                </b>
              </div>
            </div>
          );
        }}
      </Show>
    </>
  );
}
