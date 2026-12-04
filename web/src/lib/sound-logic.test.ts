/// <reference lib="deno.ns" />
import { assert, assertEquals } from 'jsr:@std/assert@1';
import { liquidationShape, readSoundPrefs, SOUND_DEFAULTS, SoundGate, sizeReach, tradeShape } from './sound-logic.ts';

Deno.test('stored sound settings read back, anything wrong as the default', () => {
  assertEquals(readSoundPrefs(null), SOUND_DEFAULTS);
  assertEquals(readSoundPrefs('junk'), SOUND_DEFAULTS);
  const p = readSoundPrefs({ alerts: { on: false, sound: 'bell', volume: 0.2 }, trades: { on: true, sound: 'nope', volume: 7, minUsd: -1 }, perSecond: 6 });
  assertEquals(p.alerts, { on: false, sound: 'bell', volume: 0.2 });
  assertEquals(p.trades, { ...SOUND_DEFAULTS.trades, on: true });
  assertEquals(p.liquidations, SOUND_DEFAULTS.liquidations);
  assertEquals(p.perSecond, 6);
  assertEquals(readSoundPrefs({ perSecond: 7 }).perSecond, SOUND_DEFAULTS.perSecond);
  assertEquals(readSoundPrefs({ perSecond: 30 }).perSecond, 30);
});

Deno.test('a size reaches from its minimum to a hundred times it', () => {
  assertEquals(sizeReach(5_000, 10_000), 0);
  assertEquals(sizeReach(10_000, 10_000), 0);
  assertEquals(sizeReach(100_000, 10_000), 0.5);
  assertEquals(sizeReach(1_000_000, 10_000), 1);
  assertEquals(sizeReach(1e12, 10_000), 1);
  assertEquals(sizeReach(NaN, 10_000), 0);
  assertEquals(sizeReach(1_000, 0), 0);
});

Deno.test('bigger liquidations play louder and longer, longs lower than shorts', () => {
  const small = liquidationShape(10_000, 10_000, true);
  const big = liquidationShape(1_000_000, 10_000, true);
  assert(big.gain > small.gain && big.length > small.length);
  assertEquals(big.gain, 1);
  assert(liquidationShape(10_000, 10_000, true).pitch < liquidationShape(10_000, 10_000, false).pitch);
});

Deno.test('buys play higher than sells, and bigger trades louder', () => {
  assert(tradeShape(100_000, 100_000, true).pitch > 1);
  assert(tradeShape(100_000, 100_000, false).pitch < 1);
  assert(tradeShape(5_000_000, 100_000, true).gain > tradeShape(200_000, 100_000, true).gain);
  assert(tradeShape(1e9, 100_000, false).gain <= 1);
});

Deno.test('a burst plays its biggest, as many as a second allows', () => {
  const gate = new SoundGate<string>(2);
  for (const [k, w] of [['a', 1], ['b', 5], ['c', 3], ['d', 4]] as const) gate.offer(k, k, w, 0);
  assert(gate.pending);
  assertEquals(gate.take(60), ['b', 'd']);
  assert(!gate.pending);
  // The second is full: smaller ones wait out, a bigger one than any heard still plays.
  gate.offer('e', 'e', 2, 100);
  assertEquals(gate.take(160), []);
  gate.offer('f', 'f', 9, 200);
  assertEquals(gate.take(260), ['f']);
  // A second on, room again.
  gate.offer('g', 'g', 1, 1_300);
  assertEquals(gate.take(1_360), ['g']);
});

Deno.test('a key is heard once, whichever panel offers it', () => {
  const gate = new SoundGate<string>(10);
  assert(gate.offer('btc|1|buy', 'x', 1, 0));
  assert(!gate.offer('btc|1|buy', 'y', 1, 10));
  assertEquals(gate.take(60), ['x']);
});
