/**
 * The order book heatmap: what rested in the book at each price, sampled every
 * few seconds while the chart shows it, drawn under the candles. Only real size
 * lights up, in a few clear bands; thin liquidity stays the chart's background.
 * Recorded in this browser from the moment it is switched on: the exchanges
 * keep no history of their books. Sampling the book is the page's; the rest
 * is worked out in Rust, in the heatmap's worker (crates/heatmap-wasm), whose
 * numbers here must match it.
 */

/** A sample of the book this often: a column of the heatmap. */
export const SAMPLE_MS = 3_000;
/** Columns kept a market: three hours of them. */
export const COLUMNS = (3 * 3_600_000) / SAMPLE_MS;
/** Price rows a column holds, centred on the price when it was taken. */
export const ROWS = 256;
/** The row the price is in: under it bids alone, over it asks alone (the book never crosses), in it both. */
export const MID = ROWS / 2;

/**
 * A row's height in price: a round step near 0.04% of the price, never finer
 * than the book's own tick. BTC at 60,000 reads in rows of 25.
 */
export function heatStep(price: number, tick = 0): number {
  if (!(price > 0)) return 0;
  const want = Math.max(price * 0.0004, tick);
  const pow = 10 ** Math.floor(Math.log10(want));
  const step = [1, 2, 2.5, 5, 10].map((m) => m * pow).find((s) => s >= want * 0.999) ?? 10 * pow;
  return tick > 0 ? Math.max(tick, Math.round(step / tick) * tick) : step;
}

export interface Column {
  /** The global row the first of `sizes` is: rows are `floor(price / step)`. */
  base: number;
  /** Size resting in each row, in coins, both sides of the book. */
  sizes: Float32Array;
  /** How much of row MID is bids: the rest of it is asks. */
  bid: number;
  /** Aggregated, the prices between which every book is summed: beyond, the first book alone. */
  reach?: [number, number];
}

type Levels = Iterable<[number, number]>;

/**
 * Books' levels summed into rows of `step`, the price `mid` in the middle row:
 * one book, or several — the same coin on other exchanges, aggregated. Sizes
 * are in coins, as each book is read (lib/orderflow turns contracts into coins).
 *
 * Exchanges send books of different depth: Binance's runs thousands of dollars
 * out, OKX's 400 levels some fifty. Where a book stops nothing is known, so the
 * others are summed only between the prices every one of them reaches, and the
 * first book — the chart's own — stands alone beyond. Summed further, rows near
 * the price would gather three books and those past it one, a bright band
 * following the price that is no liquidity at all.
 */
export function sample(books: readonly { bids: Levels; asks: Levels }[], step: number, mid: number): Column {
  const base = Math.floor(mid / step) - ROWS / 2;
  const sizes = new Float32Array(ROWS);
  // The prices every book reaches: the highest lowest bid, the lowest highest ask.
  let [lo, hi] = [-Infinity, Infinity];
  if (books.length > 1) {
    for (const book of books) {
      let [low, high] = [Infinity, -Infinity];
      for (const [price] of book.bids) if (price < low) low = price;
      for (const [price] of book.asks) if (price > high) high = price;
      [lo, hi] = [Math.max(lo, low), Math.min(hi, high)];
    }
  }
  let bid = 0;
  books.forEach((book, i) => {
    for (const side of [book.bids, book.asks]) {
      for (const [price, size] of side) {
        if (i > 0 && (price < lo || price > hi)) continue;
        const r = Math.floor(price / step) - base;
        if (r >= 0 && r < ROWS && size > 0) {
          sizes[r]! += size;
          if (r === MID && side === book.bids) bid += size;
        }
      }
    }
  });
  return books.length > 1 && lo < hi ? { base, sizes, bid, reach: [lo, hi] } : { base, sizes, bid };
}

/** Settings as stored on the chart: `key=value;…`, every key optional. */
export interface HeatSettings {
  colormap: string;
  /** The intensity range, in the unit shown: 0 for the one worked out from the book. */
  min: number;
  max: number;
  /** Bends the colours between the two: under 1 brings out the middle sizes. */
  gamma: number;
  opacity: number;
  /** HD a cell a row; SD four rows a cell, for higher timeframes. */
  resolution: 'hd' | 'sd';
  /** How much the worked-out range lights: `high` more, `low` only the biggest walls. */
  sensitivity: 'high' | 'med' | 'low';
  /** The heatmap, the book now against the right edge, or both. */
  show: 'heat' | 'profile' | 'both';
  /** The book's two sides: summed in the colormap, apart in bids' and asks' colours, or one alone. */
  sides: 'together' | 'apart' | 'bids' | 'asks';
  /** Each cell's size written in it, where it is big enough. */
  cellValues: boolean;
  /** Sizes short: 1.2K. */
  compact: boolean;
  /** Sizes in the quote currency rather than the coin. */
  quote: boolean;
  /** The magnifier on the cells under the pointer, and how many a side. */
  lens: boolean;
  lensGrid: 3 | 5;
  /** The range slider and settings on the chart. */
  toolbar: boolean;
  /** The latest column carried on to the right: off, to the edge, or so many bars. */
  extend: 'off' | 'viewport' | 'bars';
  extendBars: number;
  /** The book now's colours, asks and bids: empty follows the candles. */
  askColor: string;
  bidColor: string;
  /** Other exchanges' books of the same coin summed in, as venues (`bybit-perp,okx-spot`): empty is the chart's own alone. */
  exchanges: string;
}

export const HEAT_DEFAULTS: HeatSettings = {
  colormap: 'ember',
  min: 0,
  max: 0,
  gamma: 1,
  opacity: 1,
  resolution: 'hd',
  sensitivity: 'med',
  show: 'both',
  sides: 'together',
  cellValues: true,
  compact: true,
  quote: true,
  lens: true,
  lensGrid: 3,
  toolbar: false,
  extend: 'off',
  extendBars: 10,
  askColor: '',
  bidColor: '',
  exchanges: '',
};

/** A colour as stored: hex or rgb(a), nothing that would break the `key=value;` list. */
const COLOUR = /^(#[0-9a-f]{3,8}|rgba?\([0-9., ]{5,40}\))$/i;

const num = (v: string, lo: number, hi: number): number | null => {
  const n = Number(v);
  return v !== '' && Number.isFinite(n) && n >= lo && n <= hi ? n : null;
};

export function readHeat(raw: string | undefined): HeatSettings {
  const s: HeatSettings = { ...HEAT_DEFAULTS };
  const one = <T extends string>(v: string, of: readonly T[]): T | null => (of.includes(v as T) ? (v as T) : null);
  for (const part of (raw ?? '').split(';')) {
    const [k = '', v = ''] = part.split('=');
    if (k === 'colormap' && v in COLORMAPS) s.colormap = v;
    else if (k === 'min' || k === 'max') s[k] = num(v, 0, 1e15) ?? 0;
    else if (k === 'gamma') s.gamma = num(v, 0.2, 5) ?? 1;
    else if (k === 'opacity') s.opacity = num(v, 0.1, 1) ?? 1;
    else if (k === 'resolution') s.resolution = one(v, ['hd', 'sd'] as const) ?? s.resolution;
    else if (k === 'sensitivity') s.sensitivity = one(v, ['high', 'med', 'low'] as const) ?? s.sensitivity;
    else if (k === 'show') s.show = one(v, ['heat', 'profile', 'both'] as const) ?? s.show;
    else if (k === 'sides') s.sides = one(v, ['together', 'apart', 'bids', 'asks'] as const) ?? s.sides;
    else if (k === 'extend') s.extend = one(v, ['off', 'viewport', 'bars'] as const) ?? s.extend;
    else if (k === 'extendBars') s.extendBars = Math.round(num(v, 1, 500) ?? s.extendBars);
    else if (k === 'lensGrid') s.lensGrid = v === '5' ? 5 : 3;
    else if (k === 'askColor' || k === 'bidColor') s[k] = COLOUR.test(v) ? v : '';
    // Every exchange may be chosen: no more than there are venues, each once.
    else if (k === 'exchanges') s.exchanges = [...new Set(v.split(',').filter((e) => /^[a-z]+-(spot|perp)$/.test(e)))].slice(0, 64).join(',');
    else if (k === 'cellValues' || k === 'compact' || k === 'quote' || k === 'lens' || k === 'toolbar') s[k] = v !== '0';
    // Before the intensity range: sizes in dollars or coins.
    else if (k === 'usd') s.quote = v !== '0';
  }
  return s;
}

export const writeHeat = (s: HeatSettings): string =>
  Object.entries(s)
    .map(([k, v]) => `${k}=${typeof v === 'boolean' ? (v ? 1 : 0) : v}`)
    .join(';');

/** Each colormap dark to bright, as stops: a dark start keeps the candles the brightest thing on the chart. */
export const COLORMAPS: Record<string, { name: string; stops: number[] }> = {
  ember: { name: 'Ember', stops: [0x3a1420, 0x7a2a22, 0xc2502a, 0xf08a2c, 0xffc94a, 0xfff2b0] },
  thermal: { name: 'Thermal', stops: [0x1a0b2e, 0x4b1670, 0x9c2a6e, 0xe0533a, 0xf9a826, 0xfffbd0] },
  magma: { name: 'Magma', stops: [0x120c26, 0x3b1260, 0x80256f, 0xc63e5c, 0xf8805a, 0xfcfdbf] },
  gold: { name: 'Gold', stops: [0x1c1708, 0x4a3a10, 0x8c6a14, 0xcf9e1f, 0xf5d050, 0xfff6c8] },
  ice: { name: 'Ice', stops: [0x10233f, 0x16486e, 0x1f7aa0, 0x34b1c9, 0x7fdfe6, 0xe6fbff] },
  ocean: { name: 'Ocean', stops: [0x0b1c2c, 0x0f3d4c, 0x116a64, 0x2a9d78, 0x7fd18c, 0xe8f9c8] },
  moss: { name: 'Moss', stops: [0x13261c, 0x1f4a2c, 0x2f7a3c, 0x55ad4a, 0xa6d85a, 0xf0fbb0] },
  mono: { name: 'Mono', stops: [0x222428, 0x3c4048, 0x5e646e, 0x8c929c, 0xc2c7ce, 0xffffff] },
};

/**
 * A colormap's 256 colours, `[r, g, b, a]` each, the faint end see-through so it
 * never buries a candle. On a light chart the faint end all but vanishes into the
 * white, and only the walls stand solid: a dark ramp half-opaque on white is mud.
 */
export function colormap(name: string, light = false): [number, number, number, number][] {
  return ramp((COLORMAPS[name] ?? COLORMAPS.ember!).stops, light);
}

/** A side's ramp from its colour (`#rrggbb`): dark and faint, to the colour, to near white for the walls. */
export function sideStops(hex: string): number[] {
  const v = Number.parseInt(hex.replace('#', '').slice(0, 6), 16) || 0;
  const at = (f: number, white: number) =>
    [16, 8, 0].reduce((w, sh) => {
      const c = (v >> sh) & 255;
      return w | (Math.round(Math.min(255, c * f + (255 - c * f) * white)) << sh);
    }, 0);
  return [at(0.22, 0), at(0.5, 0), at(0.8, 0), at(1, 0), at(1, 0.35), at(1, 0.75)];
}

/** Stops spread over 256 colours, `[r, g, b, a]` each. */
export function ramp(stops: readonly number[], light = false): [number, number, number, number][] {
  const ch = (c: number, s: number) => (c >> s) & 255;
  return Array.from({ length: 256 }, (_, i) => {
    const t = i / 255;
    const at = t * (stops.length - 1);
    const j = Math.min(stops.length - 2, Math.floor(at));
    const f = at - j;
    const [a, b] = [stops[j]!, stops[j + 1]!];
    const mix = (s: number) => Math.round(ch(a, s) + (ch(b, s) - ch(a, s)) * f);
    return [mix(16), mix(8), mix(0), Math.round(255 * (light ? 0.15 + 0.85 * t * t : 0.45 + 0.55 * t))];
  });
}

/** A colormap as ImageData words: bytes r, g, b, a in a little-endian word, backwards. */
export const lutWords = (name: string, light = false): Uint32Array => words(colormap(name, light));

/** Colours as ImageData words: bytes r, g, b, a in a little-endian word, backwards. */
export const words = (colours: [number, number, number, number][]): Uint32Array => Uint32Array.from(colours, ([r, g, b, a]) => ((a << 24) | (b << 16) | (g << 8) | r) >>> 0);

/** Whether a colour (`#rrggbb`) is a light one: a chart on it wants the heatmap's light colours. */
export function isLight(hex: string): boolean {
  const v = Number.parseInt(hex.replace('#', '').slice(0, 6), 16);
  if (!Number.isFinite(v)) return false;
  const [r, g, b] = [(v >> 16) & 255, (v >> 8) & 255, v & 255];
  return 0.2126 * r + 0.7152 * g + 0.0722 * b > 140;
}

export const css = ([r, g, b, a]: [number, number, number, number]): string => `rgba(${r},${g},${b},${(a / 255).toFixed(2)})`;

/** `12.3M`, `850K`, `4.2`: a size short enough for a cell. */
export function short(v: number): string {
  const a = Math.abs(v);
  if (a >= 1e9) return `${(v / 1e9).toFixed(a >= 1e10 ? 0 : 1)}B`;
  if (a >= 1e6) return `${(v / 1e6).toFixed(a >= 1e7 ? 0 : 1)}M`;
  if (a >= 1e3) return `${(v / 1e3).toFixed(a >= 1e4 ? 0 : 1)}K`;
  return a >= 10 ? v.toFixed(0) : a >= 1 ? v.toFixed(1) : v.toPrecision(2);
}
