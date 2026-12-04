/**
 * The order book heatmap's worker: a canvas of its own under each chart that
 * shows one. Everything is worked out in Rust (crates/heatmap-wasm): the
 * samples held a market, the levels, each cell's colour, where the picture
 * lands on the chart, the book now and the magnifier's cells. Here are only
 * what Rust cannot reach: the canvases, the browser's database, the messages.
 *
 * A chart keeps the samples as a picture, a pixel a cell: a column is
 * coloured once, when it comes, and a frame is then a stretched copy of the
 * picture, however much is held. A chart's view comes straight from its
 * engine worker over a port after each frame it draws, and is drawn at once,
 * in step with it.
 */
import heatUrl from '../wasm/heatmap/heatmap.wasm?url';
import { COLUMNS, ROWS, SAMPLE_MS, short, type HeatSettings } from '../lib/heatmap';
import { deflate, HOUR_COLUMNS, inflate, loadHours, prune, saveHour } from './heat-store';

/** Rows of a chart's picture (HEIGHT in the Rust). */
const HEIGHT = ROWS * 2;
/** The time axis under the price pane, as the engine draws it. */
const TIME_AXIS = 22;

export type HeatIn =
  | { t: 'chart'; id: string; canvas: OffscreenCanvas; port: MessagePort }
  /** `lut`: the colormap, then bids' and asks' ramps, 256 colours each. */
  | { t: 'set'; id: string; market: string; settings: HeatSettings; lut: Uint32Array; colors: string[]; sides: [string, string]; bg: string; barMs: number; width: number; height: number; dpr: number }
  | { t: 'drop'; id: string }
  | { t: 'col'; market: string; time: number; step: number; mid: number; base: number; sizes: Float32Array; bid: number; reach?: [number, number] }
  | { t: 'hover'; id: string; x: number; y: number; grid: number }
  | { t: 'keep'; on: boolean; days: number };

export interface HeatHover {
  /** The columns shown, oldest first, and how long each covers. */
  times: number[];
  span: number;
  /** The rows' low prices, highest first, and their height. */
  prices: number[];
  step: number;
  /** `cells[row][column]`, sizes in the chart's unit, and their colours (-1: none; bids and asks apart, an ask's 256 on, in the asks' ramp). */
  cells: number[][];
  shades: number[][];
  /** The price when the middle column was taken. */
  mid: number;
}

/** The intensity range in use and the one worked out, and the least and most held, for the slider. */
export interface HeatLevels {
  min: number;
  max: number;
  autoMin: number;
  autoMax: number;
  least: number;
  most: number;
}

export type HeatOut = { t: 'hover'; id: string; cell: HeatHover | null } | { t: 'levels'; id: string; levels: HeatLevels };

interface Heat {
  memory: WebAssembly.Memory;
  heat_input(): number;
  heat_lut(): number;
  heat_scratch(): number;
  heat_out(): number;
  tape_new(ms: number): number;
  heat_bytes(len: number): number;
  heat_bytes_at(): number;
  tape_history_in(id: number, len: number, step: number): number;
  tape_free(id: number): void;
  tape_put(id: number, time: number, step: number, base: number, mid: number, bid: number): void;
  tape_newest(id: number): number;
  tape_oldest(id: number): number;
  tape_step(id: number): number;
  tape_pack(id: number, k0: number, n: number): number;
  tape_fine_in(id: number, len: number, step: number, over: number): number;
  chart_new(tape: number): number;
  chart_free(id: number): void;
  chart_tape(id: number, tape: number): void;
  chart_colormap(id: number): void;
  chart_set(id: number, min: number, max: number, gamma: number, usd: number, group: number, sensitivity: number, sides: number): void;
  chart_view(id: number, from: number, room: number, t0: number, tn: number, p0: number, p500: number, p1000: number, w: number, foot: number, barMs: number, extend: number): number;
  chart_live(id: number): number;
  chart_levels(id: number): void;
  chart_cell_ops(id: number, w: number, h: number): number;
  chart_rebuild(id: number): void;
  chart_sync(id: number): number;
  chart_heat_ops(id: number): number;
  chart_profile_ops(id: number): number;
  chart_clip(id: number): number;
  chart_hover(id: number, x: number, y: number, size: number): number;
}

const loading = WebAssembly.instantiateStreaming(fetch(heatUrl), {})
  .catch(async () => WebAssembly.instantiate(await (await fetch(heatUrl)).arrayBuffer(), {}))
  .then((m) => m.instance.exports as unknown as Heat);
let x: Heat | null = null;
/** Views of the module's memory, made afresh each time: one goes stale when the memory grows. */
const f64 = (ptr: number, n: number) => new Float64Array(x!.memory.buffer, ptr, n);
const say = (m: HeatOut) => (self as unknown as Worker).postMessage(m);
const sensitivity = { high: 0, med: 1, low: 2 } as const;
const sides = { together: 0, apart: 1, bids: 2, asks: 3 } as const;

/** The widths a chart's columns may be: the first at least a twentieth of its bar. */
const WIDTHS = [SAMPLE_MS, 15_000, 60_000, 300_000, 900_000, 3_600_000];
const widthFor = (barMs: number) => WIDTHS.find((w) => w >= barMs / 20) ?? WIDTHS[WIDTHS.length - 1]!;

/** The markets the server records, and their rows' height: their history comes from it. */
const served: Promise<Map<string, number>> = fetch('/api/heatmap/markets')
  .then((r) => (r.ok ? r.json() : { markets: [] }))
  .then((b: { markets?: { market: string; step: number }[] }) => new Map((b.markets ?? []).map((m) => [m.market, m.step])))
  .catch(() => new Map());

/** A market's tapes in the module, by `market|width`. */
const tapes = new Map<string, number>();
const key = (market: string, ms: number) => `${market}|${ms}`;
/** Settings, General: whether this browser keeps the heatmap it records, and for how many days. */
let keeping = { on: true, days: 7 };
const DAY_COLUMNS = 86_400_000 / SAMPLE_MS;
/** The 3 s tapes whose kept hours are in: an hour is saved only once they are, or it would be saved without them. */
const ready = new Set<number>();
/** Saves one after another, so an older one never lands over a newer. */
let saving: Promise<void> = Promise.resolve();

/** What this browser kept older than its days, gone. */
const tidy = () => void prune(Math.floor((Math.floor(Date.now() / SAMPLE_MS) - keeping.days * DAY_COLUMNS) / HOUR_COLUMNS));

/** Bytes into the module's buffer: room first, then the view, as making room can grow the memory and leave a view made before it on the old. */
function bytesIn(bytes: Uint8Array): void {
  const at = x!.heat_bytes(bytes.length);
  new Uint8Array(x!.memory.buffer, at, bytes.length).set(bytes);
}

/** A market's tape of columns `ms` wide, made with what this browser kept and what the server holds. */
function tapeOf(market: string, ms: number): number {
  const held = tapes.get(key(market, ms));
  if (held !== undefined) return held;
  const tape = x!.tape_new(ms);
  tapes.set(key(market, ms), tape);
  const now = Date.now();
  const nowK = Math.floor(now / SAMPLE_MS);
  const alive = () => tapes.get(key(market, ms)) === tape;
  const filled = () => {
    for (const c of charts.values()) if (c.tape === tape) c.rebuild();
  };
  // An aggregated tape (markets joined by `+`) shows its own market's history where it has none of its own.
  const own = market.split('+')[0]!;
  void (async () => {
    const since = Math.max(nowK - Math.round((COLUMNS * ms) / SAMPLE_MS) + 1, nowK - keeping.days * DAY_COLUMNS);
    // What this browser kept: the chart's own market's first, then this tape's own laid over it.
    for (const [name, over] of own === market ? ([[market, 0]] as const) : ([[own, 0], [market, 1]] as const)) {
      for (const hour of await loadHours(name, Math.floor(since / HOUR_COLUMNS))) {
        const bytes = await inflate(hour.data).catch(() => null);
        if (!alive()) return;
        if (!bytes) continue;
        bytesIn(bytes);
        x!.tape_fine_in(tape, bytes.length, hour.step, over);
      }
    }
    ready.add(tape);
    filled();
    // And what the server recorded of the chart's own market, folded to this width, behind both.
    const step = (await served).get(own);
    if (step === undefined || !alive()) return;
    const res = await fetch(`/api/heatmap?market=${encodeURIComponent(own)}&from=${now - COLUMNS * ms}&to=${now}&every=${ms}`).catch(() => null);
    if (!res?.ok || !res.body) return;
    const bytes = new Uint8Array(await new Response(res.body.pipeThrough(new DecompressionStream('deflate-raw'))).arrayBuffer().catch(() => new ArrayBuffer(0)));
    if (!alive() || bytes.length === 0) return;
    bytesIn(bytes);
    if (x!.tape_history_in(tape, bytes.length, step) > 0) filled();
  })();
  return tape;
}

/**
 * The hour a column falls in, kept every 15 s and once more when the next
 * hour starts: packed in Rust, deflated here. Not for the markets the server
 * records (it keeps their 3 s columns a week itself), nor when Settings say not.
 */
async function keep(market: string, tape: number, k: number, before: number): Promise<void> {
  if (!keeping.on || !ready.has(tape) || (await served).has(market)) return;
  const save = (h: number) => {
    const len = x!.tape_pack(tape, h * HOUR_COLUMNS, HOUR_COLUMNS);
    if (len === 0) return;
    const packed = new Uint8Array(x!.memory.buffer, x!.heat_bytes_at(), len).slice();
    const step = x!.tape_step(tape);
    saving = saving.then(async () => saveHour({ market, h, step, data: await deflate(packed) })).catch(() => {});
  };
  const h = Math.floor(k / HOUR_COLUMNS);
  if (before >= 0 && Math.floor(before / HOUR_COLUMNS) < h) save(Math.floor(before / HOUR_COLUMNS));
  if (k % 5 === 0 || k - before > 1) save(h);
}

class Chart {
  private readonly ctx: OffscreenCanvasRenderingContext2D;
  private readonly id: number;
  /** The picture: a pixel a cell, in a canvas, so a frame is a copy of it on the GPU. */
  private readonly pic = new OffscreenCanvas(COLUMNS, HEIGHT);
  private readonly pctx = this.pic.getContext('2d')!;
  /** The live column, drawn fresh every frame: the book as it stands. */
  private readonly live = new OffscreenCanvas(1, HEIGHT);
  private readonly lctx = this.live.getContext('2d')!;
  private levelsKey = '';
  /** The engine's last view, as numbers joined, and whether anything changed since the last frame drawn. */
  private viewKey = '';
  private stale = true;
  market = '';
  /** The tape it shows: the market's, at the width its timeframe wants. */
  tape = -1;
  private settings: HeatSettings | null = null;
  private css: string[] = [];
  /** Bids' colour and asks', for the book now. */
  private sides: [string, string] = ['#f45', '#3c9'];
  private bg = '#000';
  private barMs = 0;
  private width = 0;
  private height = 0;
  private dpr = 1;
  private view: number[] | null = null;
  private frame = 0;

  constructor(
    private readonly name: string,
    private readonly canvas: OffscreenCanvas,
    private readonly port: MessagePort,
  ) {
    this.ctx = canvas.getContext('2d')!;
    this.id = x!.chart_new(0);
    // Drawn at once, in step with the frame the chart just drew — but only where something moved:
    // a chart redrawn for a trade, its view the same, leaves the picture as it is.
    port.onmessage = (e: MessageEvent<number[]>) => {
      const key = e.data.join();
      if (key === this.viewKey && !this.stale) return;
      this.viewKey = key;
      this.view = e.data;
      cancelAnimationFrame(this.frame);
      this.frame = 0;
      this.paint();
    };
  }

  set(m: Extract<HeatIn, { t: 'set' }>): void {
    const tape = tapeOf(m.market, widthFor(m.barMs));
    if (tape !== this.tape) {
      const was = this.market;
      // The three-second tape is the one kept in this browser: held while the market is shown.
      tapeOf(m.market, SAMPLE_MS);
      x!.chart_tape(this.id, tape);
      [this.market, this.tape] = [m.market, tape];
      letGo(was);
    }
    Object.assign(this, { market: m.market, settings: m.settings, bg: m.bg, barMs: m.barMs, width: m.width, height: m.height, dpr: m.dpr });
    new Uint32Array(x!.memory.buffer, x!.heat_lut(), 256 * 3).set(m.lut.subarray(0, 256 * 3));
    x!.chart_colormap(this.id);
    const s = m.settings;
    x!.chart_set(this.id, s.min, s.max, s.gamma, s.quote ? 1 : 0, s.resolution === 'sd' ? 4 : 1, sensitivity[s.sensitivity], sides[s.sides]);
    this.css = m.colors;
    this.sides = m.sides;
    this.draw();
  }

  rebuild(): void {
    x!.chart_rebuild(this.id);
    this.draw();
  }

  /** A frame at the next animation frame, however often it is asked for. */
  draw(): void {
    this.stale = true;
    this.frame ||= requestAnimationFrame(() => {
      this.frame = 0;
      this.paint();
    });
  }

  private paint(): void {
    this.stale = false;
    const { ctx, dpr } = this;
    const [w, h] = [Math.round(this.width * dpr), Math.round(this.height * dpr)];
    if (w < 1 || h < 1 || !this.settings) return;
    if (this.canvas.width !== w || this.canvas.height !== h) [this.canvas.width, this.canvas.height] = [w, h];
    ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
    ctx.fillStyle = this.bg;
    ctx.fillRect(0, 0, this.width, this.height);
    const v = this.view;
    const id = this.id;
    // The engine's numbers: the bar at x 0, the room past the newest, two bars' times, three prices, the plot's width, then the panes under it.
    const s = this.settings;
    const extend = s.extend === 'viewport' ? -1 : s.extend === 'bars' ? s.extendBars : 0;
    if (!v || !x!.chart_view(id, v[0]!, v[1]!, v[2]!, v[3]!, v[4]!, v[5]!, v[6]!, v[7]!, v[8] ?? this.height - TIME_AXIS, this.barMs, extend)) return;
    // The columns closed since the last frame, coloured into the picture; the live one, as the book stands.
    const pixels = (n: number) => new ImageData(new Uint8ClampedArray(x!.memory.buffer, x!.heat_scratch(), n * HEIGHT * 4), n, HEIGHT);
    for (;;) {
      const n = x!.chart_sync(id);
      const [at = 0, fresh] = f64(x!.heat_out(), 2);
      if (fresh) this.pctx.clearRect(0, 0, COLUMNS, HEIGHT);
      if (n === 0) break;
      this.pctx.putImageData(pixels(n), at, 0);
    }
    if (x!.chart_live(id)) this.lctx.putImageData(pixels(1), 0, 0);
    this.levels();
    x!.chart_clip(id);
    const [right, foot] = f64(x!.heat_out(), 2);
    ctx.save();
    ctx.beginPath();
    ctx.rect(0, 0, right!, foot!);
    ctx.clip();
    if (s.show !== 'profile') {
      ctx.imageSmoothingEnabled = false;
      ctx.globalAlpha = s.opacity;
      const n = x!.chart_heat_ops(id);
      const o = f64(x!.heat_out(), n * 8);
      for (let i = 0; i < n * 8; i += 8) {
        const live = o[i]! < 0;
        ctx.drawImage(live ? this.live : this.pic, live ? 0 : o[i]!, o[i + 1]!, o[i + 2]!, o[i + 3]!, o[i + 4]!, o[i + 5]!, o[i + 6]!, o[i + 7]!);
      }
      ctx.globalAlpha = 1;
      if (s.cellValues) this.values(s.compact);
    }
    if (s.show !== 'heat') this.book();
    this.reach();
    ctx.restore();
  }

  /** The book now against the right edge: each cell a bar as long as its size in the heatmap's colours, and the depth summed out from the price, asks upward and bids downward, in the bull and bear colours. */
  private book(): void {
    const n = x!.chart_profile_ops(this.id);
    if (n === 0) return;
    const o = f64(x!.heat_out(), n * 7);
    const { ctx } = this;
    // Each bar in the heatmap's colour for its size: a wall stands out as it does on the heatmap.
    for (let i = 0; i < n * 7; i += 7) {
      ctx.fillStyle = this.css[o[i + 6]!]!;
      ctx.fillRect(o[i]!, o[i + 1]!, o[i + 2]!, o[i + 3]!);
    }
    // The depth summed out from the price: a curve through each cell's middle, from the right edge at the
    // price outward, shaded under — asks upward from the lowest, bids downward from the highest.
    const w = this.view?.[7] ?? 0;
    ctx.lineWidth = 1.25;
    ctx.lineJoin = 'round';
    for (const side of [1, 0]) {
      const at: number[] = [];
      for (let i = 0; i < n * 7; i += 7) if (o[i + 4] === side) at.push(i);
      if (side === 0) at.reverse();
      if (at.length === 0) continue;
      const first = at[0]!;
      const start = side === 1 ? o[first + 1]! + o[first + 3]! : o[first + 1]!;
      const curve = new Path2D();
      curve.moveTo(w, start);
      for (const i of at) curve.lineTo(o[i + 5]!, o[i + 1]! + o[i + 3]! / 2);
      const last = at[at.length - 1]!;
      const end = o[last + 1]! + o[last + 3]! / 2;
      const area = new Path2D(curve);
      area.lineTo(w, end);
      area.closePath();
      ctx.fillStyle = this.sides[side]!;
      ctx.globalAlpha = 0.22;
      ctx.fill(area);
      ctx.strokeStyle = this.sides[side]!;
      ctx.globalAlpha = 0.9;
      ctx.stroke(curve);
    }
    ctx.globalAlpha = 1;
  }

  /** Aggregated: where the summing stops, two short dashed lines at the right edge — past them, the chart's own book alone. */
  private reach(): void {
    const r = reaches.get(this.market);
    const v = this.view;
    if (!r || !v) return;
    const [p0, p500, p1000, w] = [v[4]!, v[5]!, v[6]!, v[7]!];
    const log = p0 > 0 && p1000 > 0 && Math.abs(p500 - (p0 + p1000) / 2) > Math.abs(p0 - p1000) * 1e-4;
    const f = (p: number) => (log ? Math.log(p) : p);
    const y = (p: number) => ((f(p0) - f(p)) / (f(p0) - f(p1000))) * 1000;
    const { ctx } = this;
    ctx.save();
    ctx.setLineDash([3, 3]);
    ctx.lineWidth = 1;
    ctx.strokeStyle = 'rgba(200,200,200,0.55)';
    ctx.beginPath();
    for (const p of r) {
      const at = Math.round(y(p)) + 0.5;
      ctx.moveTo(w - Math.min(140, w * 0.25), at);
      ctx.lineTo(w, at);
    }
    ctx.stroke();
    ctx.restore();
  }

  /** Each cell's size written in it, where the cells are drawn big enough to hold it. */
  private values(compact: boolean): void {
    const n = x!.chart_cell_ops(this.id, compact ? 30 : 44, 11);
    if (n === 0) return;
    const o = f64(x!.heat_out(), n * 6);
    const { ctx } = this;
    ctx.font = '10px ui-monospace, monospace';
    ctx.textAlign = 'center';
    ctx.textBaseline = 'middle';
    for (let i = 0; i < n * 6; i += 6) {
      const shade = o[i + 5]!;
      // Dark figures on the bright end of the colormap, light ones on the rest.
      ctx.fillStyle = shade > 170 ? '#111' : shade >= 0 ? '#eee' : '#8889';
      ctx.fillText(compact ? short(o[i + 4]!) : Math.round(o[i + 4]!).toLocaleString('en-US'), o[i]! + o[i + 2]! / 2, o[i + 1]! + o[i + 3]! / 2);
    }
  }

  /** The intensity range to the page, for its slider, when it changed. */
  private levels(): void {
    x!.chart_levels(this.id);
    const [min = 0, max = 0, autoMin = 0, autoMax = 0, least = 0, most = 0] = f64(x!.heat_out(), 6);
    const levels = { min, max, autoMin, autoMax, least, most };
    const key = JSON.stringify(levels);
    if (key === this.levelsKey) return;
    this.levelsKey = key;
    say({ t: 'levels', id: this.name, levels });
  }

  hover(px: number, py: number, size: number): HeatHover | null {
    if (!this.settings || !x!.chart_hover(this.id, px, py, size)) return null;
    const n = size >= 5 ? 5 : 3;
    const o = Array.from(f64(x!.heat_out(), 3 * n * n + 2 * n + 3));
    const grid = (from: number) => Array.from({ length: n }, (_, r) => o.slice(from + r * n, from + r * n + n));
    return { times: o.slice(0, n), span: o[n]!, prices: o.slice(n + 1, 2 * n + 1), step: o[2 * n + 1]!, cells: grid(2 * n + 2), shades: grid(2 * n + 2 + n * n), mid: o[2 * n + 2 + 2 * n * n]! };
  }

  close(): void {
    cancelAnimationFrame(this.frame);
    this.port.close();
    x!.chart_free(this.id);
    // The picture's memory given back now, not whenever it is collected.
    this.pic.width = this.pic.height = this.live.width = this.live.height = 0;
  }
}

const charts = new Map<string, Chart>();
/** Aggregated, the prices between which every book is summed now, by tape. */
const reaches = new Map<string, [number, number]>();

/** Tapes no chart shows let go, their memory for the next: a market's all once none shows it, else the widths none uses. */
function letGo(market: string): void {
  const shown = [...charts.values()].filter((c) => c.market === market);
  for (const [k, tape] of tapes) {
    if (!k.startsWith(`${market}|`)) continue;
    if (shown.length > 0 && (k === key(market, SAMPLE_MS) || shown.some((c) => c.tape === tape))) continue;
    x!.tape_free(tape);
    ready.delete(tape);
    tapes.delete(k);
  }
}

function handle(m: HeatIn): void {
  if (m.t === 'chart') charts.set(m.id, new Chart(m.id, m.canvas, m.port));
  else if (m.t === 'drop') {
    charts.get(m.id)?.close();
    charts.delete(m.id);
    for (const market of new Set([...tapes.keys()].map((k) => k.slice(0, k.lastIndexOf('|'))))) letGo(market);
  } else if (m.t === 'set') charts.get(m.id)?.set(m);
  else if (m.t === 'col') {
    const fine = tapeOf(m.market, SAMPLE_MS);
    const before = x!.tape_newest(fine);
    new Float32Array(x!.memory.buffer, x!.heat_input(), ROWS).set(m.sizes.subarray(0, ROWS));
    // Into every width of it shown: a wider column takes the most at each price.
    for (const [k, tape] of tapes) if (k.startsWith(`${m.market}|`)) x!.tape_put(tape, m.time, m.step, m.base, m.mid, m.bid);
    void keep(m.market, fine, Math.floor(m.time / SAMPLE_MS), before);
    if (m.reach) reaches.set(m.market, m.reach);
    else reaches.delete(m.market);
    for (const c of charts.values()) if (c.market === m.market) c.draw();
  } else if (m.t === 'keep') {
    keeping = { on: m.on, days: m.days };
    tidy();
  } else if (m.t === 'hover') say({ t: 'hover', id: m.id, cell: charts.get(m.id)?.hover(m.x, m.y, m.grid) ?? null });
}

// Messages wait for the module, in the order they came.
const queue: HeatIn[] = [];
self.onmessage = (e: MessageEvent<HeatIn>) => {
  if (x) handle(e.data);
  else queue.push(e.data);
};
void loading.then((heat) => {
  x = heat;
  for (const m of queue.splice(0)) handle(m);
});
