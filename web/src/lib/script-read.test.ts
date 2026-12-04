/// <reference lib="deno.ns" />
import { assertEquals } from 'jsr:@std/assert@1';
import { decimalsOf, readAlerts } from './script-read.ts';

Deno.test('an alert’s bars are its mark’s, found past every part before it', () => {
  const n = 3;
  const meta = ['pane\t0', 'plot\tline\t-\t15\t0\t0\t1\tRSI', 'candles\t0\t1\t0\t0\tC', 'mark\t0\t1\t\tBuy', 'label\t1\t0\t0\t1\t0\tHi', 'mark\t1\t4288151807\t', 'alert\t1\t1\tUp 61,204', 'alert\t0\t0\t'].join('\n');
  // plot: values and colours; candles: four and a body colour; a mark; a label's point; the alert's mark.
  const values = new Float64Array([...[1, 2, 3, 0, 0, 0], ...new Array(15).fill(0), ...[1, 0, 0], ...[5, 5], ...[0, 1, 1]]);
  const r = readAlerts(meta, values, n);
  assertEquals([...r.hits].sort(), [0, 1, 2], 'both alerts’ marks, the first on the Buy mark');
  assertEquals(r.said, ['Up 61,204']);
  assertEquals(r.alerts, 2);
  assertEquals(readAlerts('pane\t0', new Float64Array(), 0).alerts, 0);
});

Deno.test('a price’s decimals are guessed as the server guesses them', () => {
  assertEquals([decimalsOf(84000), decimalsOf(42.1), decimalsOf(1.2), decimalsOf(0.05), decimalsOf(0.00002)], [2, 3, 4, 6, 8]);
});
