import { assert, assertEquals } from 'jsr:@std/assert';
import {
  ABS_MAX_PX,
  ABS_MIN_PX,
  clusterAbsorptionSquares,
  computeAnomalies,
  parseOfPanes,
  projectTimeX,
  timeAtX,
  toggleOfPane,
} from './microstructure.ts';

Deno.test('computeAnomalies flags rolling mean + k*sigma without leaking current bar', () => {
  const vals = new Array(25).fill(10);
  vals[20] = 100; // massive spike on bar 20 (after warmup >= 12)
  const res = computeAnomalies(vals, 15, 2.0, 12);
  assertEquals(res.flag[10], 0, 'before warmup');
  assertEquals(res.flag[15], 0, 'flat baseline equals threshold');
  assertEquals(res.flag[20], 1, 'spike exceeds mean + 2*sd');
  assertEquals(res.flag[21], 0, 'bar after spike drops back under');
});

Deno.test('parseOfPanes and toggleOfPane validate and deduplicate orderflow pane ids', () => {
  assertEquals(parseOfPanes('nlns,depth,bogus,nlns,funding'), ['nlns', 'depth', 'funding']);
  assertEquals(toggleOfPane('nlns', 'depth'), 'nlns,depth');
  assertEquals(toggleOfPane('nlns,depth', 'nlns'), 'depth');
});

Deno.test('projectTimeX and timeAtX are exact inverses', () => {
  const from = 1_700_000_000_000;
  const to = from + 3_600_000;
  const x = projectTimeX(from + 900_000, from, to, 800);
  assertEquals(x, 200);
  assertEquals(timeAtX(x, from, to, 800), from + 900_000);
});

Deno.test('clusterAbsorptionSquares merges nearby same-side marks and scales area by sqrt(usd)', () => {
  const clusters = clusterAbsorptionSquares([
    { id: '1', side: 'buy', x: 100, y: 100, usd: 400_000, price: 90_000, at: 1, venue: 'binance-perp' },
    { id: '2', side: 'buy', x: 108, y: 105, usd: 100_000, price: 90_005, at: 2, venue: 'bybit-perp' },
    { id: '3', side: 'sell', x: 104, y: 102, usd: 125_000, price: 90_010, at: 3, venue: 'okx-perp' },
  ]);
  assertEquals(clusters.length, 2, 'nearby same-side merged; opposite side stayed separate');
  const buy = clusters.find((c) => c.side === 'buy')!;
  const sell = clusters.find((c) => c.side === 'sell')!;
  assertEquals(buy.usd, 500_000);
  assertEquals(buy.count, 2);
  assertEquals(buy.sizePx, ABS_MAX_PX);
  assert(sell.sizePx >= ABS_MIN_PX && sell.sizePx < buy.sizePx);
});
