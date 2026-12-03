/// <reference lib="deno.ns" />
import { assert, assertAlmostEquals, assertEquals } from 'jsr:@std/assert@1';
import {
  coinFromMarket,
  longShortScopeLabel,
  nearestLongShort,
  periodForTimeframe,
  projectLongShortX,
  sliceLongShort,
  timeAtLongShortX,
  type LongShortResponse,
} from './long-short.ts';

function sampleResponse(): LongShortResponse {
  const t0 = 1_796_310_000_000;
  const step = 300_000;
  return {
    coin: 'BTC',
    period: '5m',
    now: t0 + step * 5,
    venues: [
      {
        id: 'okx',
        label: 'OKX',
        scope: 'top_trader',
        ok: true,
        error: null,
        latest: { at: t0 + step * 4, longRatio: 0.72, shortRatio: 0.28, ratio: 0.72 / 0.28 },
        points: [
          { at: t0, longRatio: 0.55, shortRatio: 0.45, ratio: 0.55 / 0.45 },
          { at: t0 + step, longRatio: 0.60, shortRatio: 0.40, ratio: 1.5 },
          { at: t0 + step * 2, longRatio: 0.45, shortRatio: 0.55, ratio: 0.45 / 0.55 },
          { at: t0 + step * 3, longRatio: 0.65, shortRatio: 0.35, ratio: 0.65 / 0.35 },
          { at: t0 + step * 4, longRatio: 0.72, shortRatio: 0.28, ratio: 0.72 / 0.28 },
        ],
      },
      {
        id: 'bybit',
        label: 'Bybit',
        scope: 'all_accounts',
        ok: true,
        error: null,
        latest: { at: t0 + step * 4, longRatio: 0.80, shortRatio: 0.20, ratio: 4.0 },
        points: [
          { at: t0, longRatio: 0.50, shortRatio: 0.50, ratio: 1.0 },
          { at: t0 + step, longRatio: 0.58, shortRatio: 0.42, ratio: 0.58 / 0.42 },
          { at: t0 + step * 2, longRatio: 0.52, shortRatio: 0.48, ratio: 0.52 / 0.48 },
          { at: t0 + step * 3, longRatio: 0.75, shortRatio: 0.25, ratio: 3.0 },
          { at: t0 + step * 4, longRatio: 0.80, shortRatio: 0.20, ratio: 4.0 },
        ],
      },
      {
        id: 'bitget',
        label: 'Bitget',
        scope: 'all_accounts',
        ok: true,
        error: null,
        latest: { at: t0 + step * 4, longRatio: 0.78, shortRatio: 0.22, ratio: 0.78 / 0.22 },
        // Shorter history window: starts only at t0 + 3*step
        points: [
          { at: t0 + step * 3, longRatio: 0.76, shortRatio: 0.24, ratio: 0.76 / 0.24 },
          { at: t0 + step * 4, longRatio: 0.78, shortRatio: 0.22, ratio: 0.78 / 0.22 },
        ],
      },
      {
        id: 'binance',
        label: 'Binance',
        scope: 'top_trader',
        ok: false,
        error: 'geoblocked (HTTP 451)',
        latest: null,
        points: [],
      },
    ],
    composite: [
      { at: t0, longRatio: 0.525, shortRatio: 0.475, ratio: 0.525 / 0.475, venues: 2 },
      { at: t0 + step, longRatio: 0.59, shortRatio: 0.41, ratio: 0.59 / 0.41, venues: 2 },
      { at: t0 + step * 2, longRatio: 0.485, shortRatio: 0.515, ratio: 0.485 / 0.515, venues: 2 },
      { at: t0 + step * 3, longRatio: 0.72, shortRatio: 0.28, ratio: 0.72 / 0.28, venues: 3 },
      { at: t0 + step * 4, longRatio: 0.7667, shortRatio: 0.2333, ratio: 0.7667 / 0.2333, venues: 3 },
    ],
  };
}

Deno.test('periodForTimeframe maps chart timeframes monotonically onto L/S periods', () => {
  assertEquals(periodForTimeframe('1m'), '5m');
  assertEquals(periodForTimeframe('3m'), '5m');
  assertEquals(periodForTimeframe('5m'), '5m');
  assertEquals(periodForTimeframe('15m'), '15m');
  assertEquals(periodForTimeframe('30m'), '15m');
  assertEquals(periodForTimeframe('1h'), '1h');
  assertEquals(periodForTimeframe('2h'), '1h');
  assertEquals(periodForTimeframe('4h'), '4h');
  assertEquals(periodForTimeframe('6h'), '4h');
  assertEquals(periodForTimeframe('12h'), '4h');
  assertEquals(periodForTimeframe('1d'), '1d');
  assertEquals(periodForTimeframe('3d'), '1d');
  assertEquals(periodForTimeframe('1w'), '1d');
  assertEquals(periodForTimeframe('1M'), '1d');
  assertEquals(periodForTimeframe(''), '5m');
  assertEquals(periodForTimeframe('bad'), '5m');
});

Deno.test('coinFromMarket extracts base coin and ignores index markets', () => {
  assertEquals(coinFromMarket('binance-perp:BTCUSDT'), 'BTC');
  assertEquals(coinFromMarket('coinbase-spot:ETHUSD'), 'ETH');
  assertEquals(coinFromMarket('bybit-perp:1000PEPEUSDT'), '1000PEPE');
  assertEquals(coinFromMarket('kraken-perp:XBTUSD'), 'BTC');
  assertEquals(coinFromMarket('bybit-perp:SOLUSDT/binance-spot:BTCUSDT'), 'SOL');
  assertEquals(coinFromMarket('index:BTC_D'), '');
});

Deno.test('sliceLongShort returns full window when range is null and honors venue visibility in y-bounds', () => {
  const data = sampleResponse();
  const full = sliceLongShort(data, null);
  assertEquals(full.from, data.composite[0]!.at);
  assertEquals(full.to, data.composite[4]!.at);
  assertEquals(full.composite.length, 5);
  assertEquals(full.venues.okx?.length, 5);
  assertEquals(full.venues.binance?.length, 0);
  // Bounds must include 1.0 equilibrium and Bybit's 4.0 peak with padding
  assert(full.minRatio < 0.45 / 0.55);
  assert(full.maxRatio > 4.0);

  // Hiding Bybit tightens maxRatio because composite max is ~3.29
  const withoutBybit = sliceLongShort(data, null, new Set(['okx', 'bitget']));
  assertEquals(withoutBybit.venues.bybit?.length, 0);
  assert(withoutBybit.maxRatio < full.maxRatio);
});

Deno.test('sliceLongShort clips to visible chart range with edge neighbors and handles out-of-window ranges', () => {
  const data = sampleResponse();
  const t0 = data.composite[0]!.at;
  const step = 300_000;

  // Visible window covers t0+step .. t0+2*step -> includes interior + 1 neighbor on each side (t0 .. t0+3*step)
  const mid = sliceLongShort(data, { from: t0 + step, to: t0 + step * 2 });
  assertEquals(mid.from, t0 + step);
  assertEquals(mid.to, t0 + step * 2);
  assertEquals(mid.composite.map((p) => p.at), [t0, t0 + step, t0 + step * 2, t0 + step * 3]);
  // Y-bounds are driven by in-range points (0.45/0.55 .. 1.5), NOT by t0+3*step's 3.0 neighbor!
  assert(mid.minRatio < 1.0 && mid.maxRatio > 1.5 && mid.maxRatio < 2.2);

  // Seconds-precision range normalizes to ms
  const inSeconds = sliceLongShort(data, { from: (t0 + step) / 1000, to: (t0 + step * 2) / 1000 });
  assertEquals(inSeconds.from, t0 + step);
  assertEquals(inSeconds.to, t0 + step * 2);

  // Far-past window with zero overlap returns empty slices and safe default bounds around 1.0
  const past = sliceLongShort(data, { from: t0 - step * 20, to: t0 - step * 10 });
  assertEquals(past.composite.length, 0);
  assertEquals(past.venues.okx?.length, 0);
  assert(past.minRatio < 1.0 && past.maxRatio > 1.0);
});

Deno.test('nearestLongShort snaps crosshair timestamp and omits venues without coverage at that time', () => {
  const data = sampleResponse();
  const t0 = data.composite[0]!.at;
  const step = 300_000;

  // Hover near t0 + step (where OKX & Bybit exist, Bitget starts later, Binance is geoblocked)
  const hit = nearestLongShort(data, t0 + step + 60_000);
  assert(hit !== null);
  assertEquals(hit.at, t0 + step);
  assertAlmostEquals(hit.composite!.longRatio, 0.59, 1e-6);
  const byId = Object.fromEntries(hit.venues.map((v) => [v.id, v]));
  assertAlmostEquals(byId.okx!.point!.ratio, 1.5, 1e-6);
  assert(byId.bybit!.point !== null);
  assertEquals(byId.bitget!.point, null, 'Bitget has no point within 1 bar of t0+step');
  assertEquals(byId.binance!.point, null);

  // Hover near t0 + 4*step: OKX, Bybit, Bitget all match
  const latest = nearestLongShort(data, t0 + step * 4 + 10_000);
  assert(latest !== null);
  assertEquals(latest.at, t0 + step * 4);
  const latestById = Object.fromEntries(latest.venues.map((v) => [v.id, v]));
  assert(latestById.bitget!.point !== null);
  assertAlmostEquals(latestById.bybit!.point!.ratio, 4.0, 1e-6);

  // Respect explicit maxSnapMs
  assertEquals(nearestLongShort(data, t0 - step * 5, step), null);

  // Empty data returns null
  const empty: LongShortResponse = { coin: 'BTC', period: '5m', now: t0, venues: [], composite: [] };
  assertEquals(nearestLongShort(empty, t0), null);
});

Deno.test('projectLongShortX and timeAtLongShortX map strictly to visible chart range across pans and zooms', () => {
  const data = sampleResponse();
  const t0 = data.composite[0]!.at;
  const step = 300_000;
  const plotW = 800;

  // Chart visible window wider than data on the right (empty right margin) and shifted left:
  // points must map strictly to [range.from, range.to], never auto-fitting to data[0]..data[last].
  const range = { from: t0 - step, to: t0 + step * 7, axisX: plotW };
  const sl = sliceLongShort(data, range);
  assertEquals(sl.from, range.from);
  assertEquals(sl.to, range.to);
  assertEquals(sl.composite.length, 5);

  // t0 sits 1/8th across the 8-step visible window -> x = 100px
  assertAlmostEquals(projectLongShortX(t0, sl.from, sl.to, plotW), 100, 1e-6);
  // t0 + 4*step sits 5/8ths across -> x = 500px (leaving 300px empty right margin matching candles!)
  assertAlmostEquals(projectLongShortX(t0 + step * 4, sl.from, sl.to, plotW), 500, 1e-6);
  // Inverse pixel-to-time projection recovers exact timestamp
  assertAlmostEquals(timeAtLongShortX(500, sl.from, sl.to, plotW), t0 + step * 4, 1e-6);

  // Zoomed strictly between two adjacent L/S samples (t0 + 1.2*step .. t0 + 1.8*step):
  // slice preserves both bounding points so the connecting segment crosses [0, plotW].
  const zoomed = sliceLongShort(data, { from: t0 + step * 1.2, to: t0 + step * 1.8 });
  assertEquals(zoomed.from, t0 + step * 1.2);
  assertEquals(zoomed.to, t0 + step * 1.8);
  assertEquals(zoomed.composite.map((p) => p.at), [t0 + step, t0 + step * 2]);
  assert(projectLongShortX(t0 + step, zoomed.from, zoomed.to, plotW) < 0);
  assert(projectLongShortX(t0 + step * 2, zoomed.from, zoomed.to, plotW) > plotW);

  // Scope labels
  assertEquals(longShortScopeLabel('top_trader'), 'Top traders');
  assertEquals(longShortScopeLabel('all_accounts'), 'All accounts');
  assertEquals(longShortScopeLabel(undefined), null);
});
