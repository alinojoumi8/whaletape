import { assertEquals } from 'jsr:@std/assert@1';
import { coinMarkets, TapeMerge } from './tape-merge.ts';
import type { Product } from './api.ts';

const add = (m: TapeMerge, venue: number, time: number, price: number, qty: number, buy: number) => (m as unknown as { add(...a: number[]): void }).add(venue, time, price, qty, buy);

Deno.test('a sweep is one order as it arrives; the filter judges the order', () => {
  const m = new TapeMerge([]);
  (m as unknown as { venues: string[] }).venues.push('binance-perp', 'bitunix-perp');
  add(m, 0, 1000, 100, 1, 1);
  add(m, 0, 1000, 101, 2, 1);
  add(m, 1, 1000, 100, 5, 0);
  add(m, 0, 1001, 99, 1, 0);
  assertEquals(m.groups(0, 10).map((g) => [g.venue, g.buy, g.qty, g.usd, g.from, g.to, g.trades]), [
    ['binance-perp', false, 1, 99, 99, 99, 1],
    ['bitunix-perp', false, 5, 500, 100, 100, 1],
    ['binance-perp', true, 3, 302, 100, 101, 2],
  ]);
  assertEquals(m.groups(300, 10).length, 2);
});

Deno.test('each exchange gives its busiest pair in a dollar', () => {
  const p = (market: string, quote: string, vol: number) => ({ market, venue: market.split(':')[0], base: 'BTC', quote, symbol: market.split(':')[1], kind: market.includes('perp') ? 'perp' : 'spot', quoteVolume24h: vol }) as unknown as Product;
  const list = [p('binance-perp:BTCUSDT', 'USDT', 9), p('coinbase-spot:BTCUSDT', 'USDT', 1), p('coinbase-spot:BTCUSD', 'USD', 5), p('coinbase-spot:BTCEUR', 'EUR', 50)];
  const found = coinMarkets('binance-perp:BTCUSDT', list);
  assertEquals([found.get('binance-perp'), found.get('coinbase-spot'), found.get('bybit-perp')], ['binance-perp:BTCUSDT', 'coinbase-spot:BTCUSD', undefined]);
});

Deno.test('big orders outlive the ring, each once', () => {
  const m = new TapeMerge([]);
  (m as unknown as { venues: string[] }).venues.push('binance-perp');
  add(m, 0, 1, 100, 500, 1);
  for (let t = 2; t < 5_000; t++) add(m, 0, t, 100, 1, t % 2);
  const big = m.groups(10_000, 10);
  assertEquals(big.map((g) => [g.time, g.usd]), [[1, 50_000]]);
  assertEquals(m.groups(0, 3).length, 3);
});
