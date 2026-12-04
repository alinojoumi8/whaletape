/// <reference lib="deno.ns" />
import { assertEquals } from 'jsr:@std/assert@1';
import { colormap, HEAT_DEFAULTS, heatStep, isLight, lutWords, MID, ramp, readHeat, ROWS, sample, short, sideStops, writeHeat } from './heatmap.ts';

Deno.test('rows are a round step near 0.04% of the price, never finer than a tick', () => {
  assertEquals(heatStep(60_000), 25);
  assertEquals(heatStep(3_000), 2);
  assertEquals(heatStep(0.5), 0.0002);
  assertEquals(heatStep(60_000, 50), 50);
  assertEquals(heatStep(0), 0);
});

Deno.test('a sample sums both sides into rows around the price', () => {
  const c = sample([{ bids: [[59_990, 1], [59_980, 2], [10_000, 9]], asks: [[60_010, 3], [60_020, 1]] }], 25, 60_000);
  assertEquals(c.base, 2_400 - ROWS / 2);
  assertEquals(c.sizes[2_399 - c.base], 3);
  assertEquals(c.sizes[2_400 - c.base], 4);
  assertEquals([...c.sizes].reduce((a, b) => a + b, 0), 7);
  // The price's row, 60,000 to 60,025, holds asks alone here; 59,990 is the row under it.
  assertEquals([MID, c.bid], [2_400 - c.base, 0]);
  // Bid and ask both in the price's row: how much of it is bids.
  const both = sample([{ bids: [[60_000, 2], [59_990, 1]], asks: [[60_010, 3]] }], 25, 60_005);
  assertEquals([both.sizes[MID], both.bid], [5, 2]);
});

Deno.test("a side's ramp runs dark to its colour to near white", () => {
  const stops = sideStops('#20c060');
  assertEquals(stops[3], 0x20c060);
  assertEquals(stops[0]! < 0x101010 * 4, true);
  const r = ramp(stops);
  assertEquals(r.length, 256);
  assertEquals(r[255]!.slice(0, 3).every((c) => c > 190), true);
});

Deno.test('aggregated books sum into the same rows, only where every book reaches', () => {
  const c = sample([{ bids: [[59_990, 1]], asks: [[60_010, 3]] }, { bids: [[59_995, 2]], asks: [[60_030, 5]] }], 25, 60_000);
  // The first book stops at 60,010: the second's 60,030 is past where both reach.
  assertEquals([c.sizes[2_399 - c.base], c.sizes[2_400 - c.base], c.sizes[2_401 - c.base]], [3, 3, 0]);
  assertEquals(c.reach, [59_995, 60_010]);
  // A shallow book stops at 60,010: its level past that is left out, the chart's own counts everywhere.
  const shallow = sample([{ bids: [[59_000, 4], [59_990, 1]], asks: [[60_010, 3], [61_000, 6]] }, { bids: [[59_950, 2], [59_990, 1]], asks: [[60_010, 1]] }], 25, 60_000);
  assertEquals(shallow.reach, [59_950, 60_010]);
  assertEquals([shallow.sizes[2_360 - shallow.base], shallow.sizes[2_399 - shallow.base], shallow.sizes[2_400 - shallow.base], shallow.sizes[2_440 - shallow.base]], [4, 2, 4, 6]);
  // One book alone: no reach to mark.
  assertEquals(sample([{ bids: [[59_990, 1]], asks: [[60_010, 3]] }], 25, 60_000).reach, undefined);
});

Deno.test('settings read back what was written, and ignore what they do not know', () => {
  const s = { ...HEAT_DEFAULTS, sides: 'apart' as const, colormap: 'ice', min: 120_000, max: 4e6, gamma: 0.6, resolution: 'sd' as const, lensGrid: 5 as const, quote: false, extend: 'bars' as const, extendBars: 25, askColor: '#00ff88', bidColor: 'rgba(255,0,0,0.8)', exchanges: 'bybit-perp,okx-spot' };
  assertEquals(readHeat(writeHeat(s)), s);
  const odd = readHeat('colormap=nope;sides=both;show=x;bogus=1;gamma=99;min=-5;lensGrid=4;usd=0;askColor=url(x);exchanges=bybit-perp,../x,okx-spot');
  assertEquals(odd.sides, 'together');
  assertEquals([odd.colormap, odd.show, odd.gamma, odd.min, odd.lensGrid, odd.quote, odd.askColor, odd.exchanges], ['ember', 'both', 1, 0, 3, false, '', 'bybit-perp,okx-spot']);
});

Deno.test('every exchange can be chosen at once', () => {
  const all = Array.from({ length: 30 }, (_, i) => `x${String.fromCharCode(97 + (i % 26))}${i >= 26 ? 'z' : ''}-${i % 2 ? 'spot' : 'perp'}`);
  assertEquals(readHeat(writeHeat({ ...HEAT_DEFAULTS, exchanges: [...all, all[0]].join(',') })).exchanges.split(',').length, 30);
});

Deno.test('a light chart takes colours whose faint end all but vanishes', () => {
  const [dark, light] = [colormap('ember'), colormap('ember', true)];
  assertEquals(light[0]![3]! < dark[0]![3]!, true);
  assertEquals(light[255]![3], 255);
  assertEquals([isLight('#ffffff'), isLight('#f0f3fa'), isLight('#0f0f0f'), isLight('#131722'), isLight('nope')], [true, true, false, false, false]);
});

Deno.test('a colormap runs dark and faint to bright and solid', () => {
  const c = colormap('ember');
  assertEquals(c.length, 256);
  assertEquals(colormap('nope'), c);
  const light = ([r, g, b]: number[]) => r! + g! + b!;
  assertEquals(light(c[0]!) < light(c[255]!), true);
  assertEquals([c[0]![3], c[255]![3]], [115, 255]);
  // ImageData words: red in the lowest byte.
  assertEquals(lutWords('ember')[255]! & 255, c[255]![0]);
});

Deno.test('sizes are short', () => {
  assertEquals(short(12_345_678), '12M');
  assertEquals(short(1_234_567), '1.2M');
  assertEquals(short(850_000), '850K');
  assertEquals(short(4.21), '4.2');
  assertEquals(short(0.0123), '0.012');
});
