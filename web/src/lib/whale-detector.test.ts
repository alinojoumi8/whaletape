/// <reference lib="deno.ns" />
import { assert, assertEquals } from 'jsr:@std/assert@1';
import { appendHlPositionLevels, BookWhaleTracker, clusterForChart, isNearDuplicate, SweepAggregator, type BookLike } from './whale-detector.ts';
import { clearWhales, flushWhales, persistWhales, readWhales } from './whale-store.ts';
import {
  ALL_WHALE_KINDS,
  hasExchangeLogo,
  packWhaleFlags,
  readChartWhales,
  readWhalePanel,
  shortWallet,
  whaleVenueLabel,
  writeChartWhales,
  writeWhalePanel,
  type HlWhalePosition,
  type WhaleEvent,
} from './whale-types.ts';

Deno.test('SweepAggregator merges same-venue same-side prints within 220ms into a sweep', () => {
  const out: WhaleEvent[] = [];
  const agg = new SweepAggregator((ev) => out.push(ev), { windowMs: 220, minUsd: 50_000 });

  agg.push('binance-perp:BTCUSDT', 'BTC', 10_000, 100_000, 0.3, true, 10_000);
  agg.push('binance-perp:BTCUSDT', 'BTC', 10_080, 100_010, 0.4, true, 10_080);
  agg.push('binance-perp:BTCUSDT', 'BTC', 10_150, 100_025, 0.5, true, 10_150);
  agg.flushExpired(10_250);
  assertEquals(out.length, 0, 'bucket stays open within sweep window');

  agg.flushExpired(10_400);
  assertEquals(out.length, 1);
  const ev = out[0]!;
  assertEquals(ev.kind, 'sweep');
  assertEquals(ev.side, 'buy');
  assertEquals(ev.prints, 3);
  assertEquals(ev.price, 100_000);
  assertEquals(ev.endPrice, 100_025);
  assert(Math.abs(ev.usd - (30_000 + 40_004 + 50_012.5)) < 1);
});

Deno.test('SweepAggregator emits single large print and drops sub-threshold noise', () => {
  const out: WhaleEvent[] = [];
  const agg = new SweepAggregator((ev) => out.push(ev), { windowMs: 200, minUsd: 50_000 });

  agg.push('coinbase-spot:BTCUSD', 'BTC', 1_000, 100_000, 0.1, true, 1_000);
  agg.push('coinbase-spot:BTCUSD', 'BTC', 2_000, 100_000, 0.8, false, 2_000);
  agg.flushAll();

  assertEquals(out.length, 1);
  assertEquals(out[0]!.kind, 'print');
  assertEquals(out[0]!.side, 'sell');
  assertEquals(out[0]!.marketKind, 'spot');
});

Deno.test('BookWhaleTracker detects resting wall, absorption, and spoof pull', () => {
  const out: WhaleEvent[] = [];
  const bids = new Map<number, number>([[99_900, 3.0], [99_990, 0.2]]);
  const asks = new Map<number, number>([[100_010, 0.2], [100_200, 2.5]]);
  let pullValue = 0;
  const book: BookLike = {
    bids,
    asks,
    pulled: () => pullValue,
    tick: () => 1,
  };
  const tracker = new BookWhaleTracker('binance-perp:BTCUSDT', 'BTC', {
    wallMinUsd: 150_000,
    dwellMs: 4_000,
    absorbMinUsd: 100_000,
  });

  tracker.sample(book, 0, (e) => out.push(e));
  assertEquals(out.length, 0);

  tracker.sample(book, 4_500, (e) => out.push(e));
  assertEquals(out.filter((e) => e.kind === 'wall').length, 2);

  tracker.notePrint(5_000, 99_900, 1.5, false);
  tracker.sample(book, 5_500, (e) => out.push(e));
  assert(out.some((e) => e.kind === 'absorption' && e.side === 'buy' && e.price === 99_900));

  asks.delete(100_200);
  pullValue = -2.5;
  tracker.sample(book, 6_500, (e) => out.push(e));
  assert(out.some((e) => e.kind === 'spoof' && e.side === 'sell' && e.price === 100_200));
});

Deno.test('clusterForChart clusters higher-TF hits, deduplicates walls, gates replay, and packs Float64Array', () => {
  const base: WhaleEvent[] = [
    { id: '1', at: 3_600_000, coin: 'BTC', market: 'binance-perp:BTCUSDT', venue: 'binance-perp', marketKind: 'perp', kind: 'print', side: 'buy', price: 100_000, usd: 150_000, qty: 1.5, prints: 1 },
    { id: '2', at: 3_660_000, coin: 'BTC', market: 'coinbase-spot:BTCUSD', venue: 'coinbase-spot', marketKind: 'spot', kind: 'sweep', side: 'buy', price: 100_100, endPrice: 100_200, usd: 350_000, qty: 3.5, prints: 4 },
    { id: '3', at: 3_700_000, coin: 'BTC', market: 'binance-perp:BTCUSDT', venue: 'binance-perp', marketKind: 'perp', kind: 'wall', side: 'buy', price: 99_500, usd: 500_000, qty: 5.0 },
    { id: '4', at: 3_760_000, coin: 'BTC', market: 'binance-perp:BTCUSDT', venue: 'binance-perp', marketKind: 'perp', kind: 'wall', side: 'buy', price: 99_500, usd: 520_000, qty: 5.2 },
    { id: '5', at: 9_000_000, coin: 'BTC', market: 'binance-perp:BTCUSDT', venue: 'binance-perp', marketKind: 'perp', kind: 'print', side: 'sell', price: 101_000, usd: 400_000, qty: 4.0, prints: 1 },
  ];

  const { items, flat } = clusterForChart(base, {
    market: 'binance-perp:BTCUSDT',
    coin: 'BTC',
    scope: 'coin',
    minUsd: 100_000,
    hiddenKinds: new Set(),
    barMs: 3_600_000,
    replayAt: 5_000_000,
  });

  assertEquals(items.length, 2);
  const cluster = items.find((it) => it.events.length === 2);
  assert(cluster !== undefined);
  assertEquals(cluster.event.kind, 'sweep');
  assertEquals(cluster.event.usd, 500_000);
  const wall = items.find((it) => it.event.kind === 'wall');
  assertEquals(wall?.event.usd, 520_000);
  assertEquals(flat.length, items.length * 6);
  assertEquals(flat[5], 0);
  assertEquals(flat[11], 1);
});

Deno.test('whale settings roundtrip, flag bit-packing, and memory store persistence', async () => {
  const s = readChartWhales('min=250000;scope=market;walls=0;hide=spoof,wall');
  assertEquals(s.minUsd, 250_000);
  assertEquals(s.scope, 'market');
  assertEquals(s.walls, false);
  assertEquals([...s.hiddenKinds].sort(), ['spoof', 'wall']);
  assertEquals(writeChartWhales(s), 'min=250000;scope=market;walls=0;hide=spoof,wall');

  const p = readWhalePanel('min=500000;scope=watchlist;side=buy;mk=perp;alert=1000000;hk=spoof;hv=gate-perp');
  assertEquals(p.minUsd, 500_000);
  assertEquals(p.scope, 'watchlist');
  assertEquals(p.side, 'buy');
  assertEquals(p.marketKind, 'perp');
  assertEquals(p.alertUsd, 1_000_000);
  assertEquals(writeWhalePanel(p), 'min=500000;scope=watchlist;side=buy;mk=perp;alert=1000000;hk=spoof;hv=gate-perp');

  const flags = packWhaleFlags('sweep', 'buy', 'bybit-perp', 7);
  assertEquals(flags & 0x7, 1);
  assertEquals((flags >> 3) & 1, 1);
  assertEquals((flags >> 4) & 0xff, 1);
  assertEquals((flags >> 12) & 0xffff, 7);

  await clearWhales();
  const now = Date.now();
  persistWhales([
    { id: 'st-1', at: now, coin: 'ETH', market: 'coinbase-spot:ETHUSD', venue: 'coinbase-spot', marketKind: 'spot', kind: 'print', side: 'buy', price: 3_000, usd: 120_000, qty: 40 },
  ]);
  await flushWhales();
  const rows = await readWhales('ETH', now - 10_000);
  assertEquals(rows.length, 1);
  assertEquals(rows[0]!.id, 'st-1');
  await clearWhales();
});

Deno.test('isNearDuplicate suppresses client vs server sweep/liquidation double-emission', () => {
  const clientSweep: WhaleEvent = {
    id: 'tr:binance-perp:BTCUSDT:b:10000:120000:3:1',
    at: 10_000,
    coin: 'BTC',
    market: 'binance-perp:BTCUSDT',
    venue: 'binance-perp',
    marketKind: 'perp',
    kind: 'sweep',
    side: 'buy',
    price: 90_000,
    endPrice: 90_010,
    usd: 120_000,
    qty: 1.33,
    prints: 3,
  };
  const serverSweep: WhaleEvent = {
    ...clientSweep,
    id: 'sw:binance-perp:BTCUSDT:b:10050:3:121500',
    at: 10_210,
    usd: 121_500,
  };
  const differentPrint: WhaleEvent = {
    ...clientSweep,
    id: 'sw:binance-perp:BTCUSDT:b:15000:1:250000',
    at: 15_000,
    usd: 250_000,
  };
  const otherVenue: WhaleEvent = {
    ...serverSweep,
    id: 'sw:bybit-perp:BTCUSDT:b:10050:3:121500',
    market: 'bybit-perp:BTCUSDT',
    venue: 'bybit-perp',
  };
  assert(isNearDuplicate(clientSweep, serverSweep), 'same sweep within 1.5s and 20% USD matches');
  assert(!isNearDuplicate(clientSweep, differentPrint), 'later distinct sweep is kept');
  assert(!isNearDuplicate(clientSweep, otherVenue), 'different venue is kept');
});

Deno.test('Track 2: stablecoin onchain_flow anchors on BTC/ETH charts, HL levels append cleanly, and wallet/venue helpers format accurately', () => {
  assert(ALL_WHALE_KINDS.includes('onchain_flow'));
  assertEquals(shortWallet('0x1234567890abcdef1234567890abcdef1234abcd'), '0x1234…abcd');
  assertEquals(shortWallet('lighter#4821'), 'lighter#4821');
  assertEquals(whaleVenueLabel('gmx-perp'), 'GMX v2 Perp');
  assertEquals(whaleVenueLabel('drift-perp'), 'Drift Perp');
  assertEquals(whaleVenueLabel('ethereum'), 'Ethereum');
  assertEquals(hasExchangeLogo('hyperliquid-perp'), true);
  assertEquals(hasExchangeLogo('gmx-perp'), false);
  assertEquals(hasExchangeLogo('bitcoin'), false);

  // Unknown DEX venues pack mark = 255 rather than falling back to Binance (0).
  const gmxFlags = packWhaleFlags('print', 'buy', 'gmx-perp', 1);
  assertEquals((gmxFlags >> 4) & 0xff, 255);

  const usdtFlow: WhaleEvent = {
    id: 'evm:ethereum:0xabc:0',
    at: 1_800_000_000_000,
    coin: 'USDT',
    market: 'ethereum:USDTUSD',
    venue: 'ethereum',
    marketKind: 'onchain',
    kind: 'onchain_flow',
    side: 'buy',
    price: 1.0,
    usd: 25_000_000,
    qty: 25_000_000,
    wallet: '0x28c6c06298d514db089934071355e5743bf21d60',
    label: '+$25M USDT → Binance (inflow)',
  };

  const btcPacked = clusterForChart([usdtFlow], {
    market: 'binance-perp:BTCUSDT',
    coin: 'BTC',
    scope: 'coin',
    minUsd: 100_000,
    hiddenKinds: new Set(),
    barMs: 3_600_000,
    replayAt: null,
    anchorPrice: 92_000,
  });
  assertEquals(btcPacked.items.length, 1);
  assertEquals(btcPacked.items[0]!.event.price, 1.0, 'event preserves original stablecoin price');
  assertEquals(btcPacked.flat[1], 92_000, 'packed chart mark anchors to BTC price');

  // SOL coin scope should NOT include USDT stablecoin flows.
  const solPacked = clusterForChart([usdtFlow], {
    market: 'binance-perp:SOLUSDT',
    coin: 'SOL',
    scope: 'coin',
    minUsd: 100_000,
    hiddenKinds: new Set(),
    barMs: 3_600_000,
    replayAt: null,
    anchorPrice: 180,
  });
  assertEquals(solPacked.items.length, 0);

  const pos: HlWhalePosition = {
    wallet: '0xdfc24b077bc1425ad1dea75bcb6f8158e10df303',
    label: 'HLP Vault',
    coin: 'BTC',
    side: 'long',
    sizeCoins: 30,
    notionalUsd: 2_760_000,
    entryPx: 91_500,
    liquidationPx: 79_000,
    leverage: 5,
    unrealizedPnl: 15_000,
    accountValue: 50_000_000,
  };
  const withHl = appendHlPositionLevels(btcPacked, [pos], { coin: 'BTC', minUsd: 100_000, anchorPrice: 92_000 });
  assertEquals(withHl.items.length, 3, '1 onchain flow + 1 HL entry + 1 HL liq');
  assertEquals(withHl.items[1]!.event.id, 'hl-entry:0xdfc24b077bc1425ad1dea75bcb6f8158e10df303:BTC');
  assertEquals(withHl.items[2]!.event.id, 'hl-liq:0xdfc24b077bc1425ad1dea75bcb6f8158e10df303:BTC');
  assertEquals(withHl.flat[17], 2, 'appended flat index matches items index');
});
