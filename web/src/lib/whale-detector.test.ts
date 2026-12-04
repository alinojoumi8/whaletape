/// <reference lib="deno.ns" />
import { assert, assertEquals } from 'jsr:@std/assert@1';
import {
  appendHlPositionLevels,
  appendWhaleVwapLevels,
  BookWhaleTracker,
  buildChartLevels,
  clusterForChart,
  hlOrderTag,
  isHlLevelConsumed,
  isNearDuplicate,
  layoutChartLevels,
  megaRippleUsd,
  packWhaleFlow,
  priceToY,
  SweepAggregator,
  type BookLike,
} from './whale-detector.ts';
import { clearWhales, flushWhales, persistWhales, readWhales } from './whale-store.ts';
import {
  ALL_WHALE_KINDS,
  hasExchangeLogo,
  KIND_CODE,
  KIND_SHORT,
  packWhaleFlags,
  readChartWhales,
  readWhalePanel,
  shortWallet,
  whaleVenueLabel,
  writeChartWhales,
  writeWhalePanel,
  type FlowContextSnapshot,
  type HlWhaleOrder,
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

Deno.test('BookWhaleTracker applies coin-aware defaults, deep-book bucketing + median cutoff, and 60s spoof cooldown', () => {
  // 1) Coin-aware default floors: BTC $500K, ETH $250K, SOL $150K.
  const runSmall = (market: string, coin: string, price: number, usd: number): WhaleEvent[] => {
    const out: WhaleEvent[] = [];
    const book: BookLike = {
      bids: new Map([[price - 1, usd / (price - 1)]]),
      asks: new Map([[price + 1, 10_000 / (price + 1)]]),
      pulled: () => 0,
      tick: () => 0.1,
    };
    const tr = new BookWhaleTracker(market, coin, { dwellMs: 4_000 });
    tr.sample(book, 0, (e) => out.push(e));
    tr.sample(book, 4_500, (e) => out.push(e));
    return out;
  };
  assertEquals(runSmall('binance-perp:BTCUSDT', 'BTC', 100_000, 350_000).length, 0, 'BTC ignores $350K under $500K default');
  assertEquals(runSmall('binance-perp:ETHUSDT', 'ETH', 3_000, 300_000).length, 1, 'ETH detects $300K over $250K default');
  assertEquals(runSmall('binance-perp:SOLUSDT', 'SOL', 200, 180_000).length, 1, 'SOL detects $180K over $150K default');

  // 2) Deep book (>12 levels, >=8 buckets): aggregates into $10 BTC buckets with 4x median cutoff.
  const bids = new Map<number, number>();
  const asks = new Map<number, number>();
  for (let i = 1; i <= 10; i++) {
    // 2 levels per $10 bucket = $200K per bucket -> median = $200K -> cutoff = max($500K, 4 * $200K) = $800K.
    bids.set(100_000 - i * 20, 1.0);
    bids.set(100_000 - i * 20 + 2, 1.0);
    asks.set(100_000 + i * 20, 1.0);
    asks.set(100_000 + i * 20 + 2, 1.0);
  }
  // Sub-cutoff $600K bucket should be ignored; $1.2M split across two adjacent ticks in one $10 bucket should trigger.
  bids.set(99_900, 6.0);
  asks.set(100_100, 6.0);
  asks.set(100_102, 6.0);
  let pullValue = 0;
  const deepBook: BookLike = { bids, asks, pulled: () => pullValue, tick: () => 0.1 };
  const out: WhaleEvent[] = [];
  const deepTracker = new BookWhaleTracker('binance-perp:BTCUSDT', 'BTC', { dwellMs: 4_000 });

  deepTracker.sample(deepBook, 1_000, (e) => out.push(e));
  deepTracker.sample(deepBook, 5_500, (e) => out.push(e));
  const walls = out.filter((e) => e.kind === 'wall');
  assertEquals(walls.length, 1, 'only the $1.2M aggregated ask bucket passes adaptive $800K cutoff');
  assertEquals(walls[0]!.side, 'sell');

  // 3) Pull the $1.2M bucket near mid -> 1st spoof emits; immediate repeat within 60s is suppressed; after 60s emits again.
  asks.delete(100_100);
  asks.delete(100_102);
  pullValue = -12;
  deepTracker.sample(deepBook, 6_500, (e) => out.push(e));
  assertEquals(out.filter((e) => e.kind === 'spoof').length, 1);

  // Flicker back and pull again 10s later (inside 60s spoofCooldown).
  asks.set(100_100, 6.0);
  asks.set(100_102, 6.0);
  pullValue = 0;
  deepTracker.sample(deepBook, 10_000, (e) => out.push(e));
  deepTracker.sample(deepBook, 13_000, (e) => out.push(e));
  asks.delete(100_100);
  asks.delete(100_102);
  pullValue = -12;
  deepTracker.sample(deepBook, 15_000, (e) => out.push(e));
  assertEquals(out.filter((e) => e.kind === 'spoof').length, 1, 'spoof cooldown suppresses repeat within 60s');

  // Re-appear and pull again >= 60s after first spoof (t=6_500 + 60_000 = 66_500).
  asks.set(100_100, 6.0);
  asks.set(100_102, 6.0);
  pullValue = 0;
  deepTracker.sample(deepBook, 65_000, (e) => out.push(e));
  deepTracker.sample(deepBook, 68_000, (e) => out.push(e));
  asks.delete(100_100);
  asks.delete(100_102);
  pullValue = -12;
  deepTracker.sample(deepBook, 69_000, (e) => out.push(e));
  assertEquals(out.filter((e) => e.kind === 'spoof').length, 2, 'spoof emits again after 60s cooldown');
});

Deno.test('packWhaleFlow buckets executed whales per minute and excludes walls/spoofs/onchain/future replay', () => {
  const m0 = 1_700_000_040_000; // aligns to 1_700_000_040_000 (exact minute)
  const mk = (id: string, at: number, kind: WhaleEvent['kind'], side: WhaleEvent['side'], usd: number, market = 'binance-perp:BTCUSDT', coin = 'BTC'): WhaleEvent => ({
    id, at, coin, market, venue: market.split(':')[0]!, marketKind: 'perp', kind, side, price: 90_000, usd, qty: usd / 90_000,
  });
  const events: WhaleEvent[] = [
    mk('1', m0 + 5_000, 'print', 'buy', 200_000),
    mk('2', m0 + 25_000, 'sweep', 'buy', 350_000, 'bybit-perp:BTCUSDT'),
    mk('3', m0 + 30_000, 'liquidation', 'sell', 150_000),
    mk('4', m0 + 35_000, 'wall', 'buy', 2_000_000), // resting wall excluded
    mk('5', m0 + 40_000, 'spoof', 'sell', 1_500_000), // spoof excluded
    mk('6', m0 + 45_000, 'onchain_flow', 'buy', 50_000_000), // on-chain transfer excluded
    mk('7', m0 + 70_000, 'absorption', 'sell', 400_000),
    mk('8', m0 + 130_000, 'print', 'buy', 500_000), // future past replayAt
  ];
  const flow = packWhaleFlow(events, { market: 'binance-perp:BTCUSDT', coin: 'BTC', scope: 'coin', minUsd: 100_000, replayAt: m0 + 120_000 });
  assertEquals([...flow], [m0, 550_000, 150_000, m0 + 60_000, 0, 400_000]);

  const mktOnly = packWhaleFlow(events, { market: 'binance-perp:BTCUSDT', coin: 'BTC', scope: 'market', minUsd: 100_000, replayAt: null });
  assertEquals([...mktOnly], [m0, 200_000, 150_000, m0 + 60_000, 0, 400_000, m0 + 120_000, 500_000, 0]);
});

Deno.test('clusterForChart packs live mega-whale ripple and reduced-motion flags cleanly', () => {
  const liveSince = 1_700_000_100_000;
  const mk = (id: string, at: number, kind: WhaleEvent['kind'], usd: number): WhaleEvent => ({
    id, at, coin: 'BTC', market: 'binance-perp:BTCUSDT', venue: 'binance-perp', marketKind: 'perp', kind, side: 'buy', price: 90_000, usd, qty: usd / 90_000,
  });
  assertEquals(megaRippleUsd('BTC', 100_000), 250_000);
  assertEquals(megaRippleUsd('SOL', 50_000), 150_000);

  const events = [
    mk('hist', liveSince - 20_000, 'sweep', 1_000_000), // historical -> no ripple
    mk('small', liveSince + 1_000, 'print', 120_000), // under mega floor -> no ripple
    mk('wall', liveSince + 2_000, 'wall', 2_000_000), // resting wall -> no ripple
    mk('mega', liveSince + 3_000, 'sweep', 500_000), // live mega sweep -> ripple!
  ];
  const baseOpts = { market: 'binance-perp:BTCUSDT', coin: 'BTC', scope: 'coin' as const, minUsd: 100_000, hiddenKinds: new Set<WhaleEvent['kind']>(), barMs: 60_000, replayAt: null, liveSince };

  const normal = clusterForChart(events, { ...baseOpts, ripples: true, reducedMotion: false });
  const bits = normal.items.map((it, i) => {
    const f = normal.flat[i * 6 + 4]! >>> 0;
    return [it.event.id, (f >>> 28) & 1, (f >>> 29) & 1];
  });
  assertEquals(bits, [
    ['hist', 0, 0],
    ['small', 0, 0],
    ['wall', 0, 0],
    ['mega', 1, 0],
  ]);

  const reduced = clusterForChart(events, { ...baseOpts, ripples: true, reducedMotion: true });
  const megaIdx = reduced.items.findIndex((it) => it.event.id === 'mega');
  const rf = reduced.flat[megaIdx * 6 + 4]! >>> 0;
  assertEquals([(rf >>> 28) & 1, (rf >>> 29) & 1], [1, 1], 'reduced motion sets both bit 28 and bit 29');

  const off = clusterForChart(events, { ...baseOpts, ripples: false, reducedMotion: false });
  assertEquals((off.flat[megaIdx * 6 + 4]! >>> 28) & 1, 0, 'ripples=false disables bit 28');

  // Chart settings persistence for ripples toggle.
  const cfg = readChartWhales('min=250000;rip=0');
  assertEquals(cfg.ripples, false);
  assert(writeChartWhales(cfg).includes('rip=0'));
  assertEquals(readChartWhales(undefined).ripples, true);
});

Deno.test('clusterForChart preserves past-candle marks inside visibleRange even past cap and snaps 3m+ clusters to candle open', () => {
  const t0 = 1_700_000_000_000; // base timestamp
  const pastOpen = Math.floor((t0 - 12 * 3_600_000) / (15 * 60_000)) * (15 * 60_000);
  const events: WhaleEvent[] = [
    // Two prints in a past 15m candle 12 hours ago:
    {
      id: 'past-1', at: pastOpen + 2 * 60_000, coin: 'BTC', market: 'binance-perp:BTCUSDT',
      venue: 'binance-perp', marketKind: 'perp', kind: 'print', side: 'buy', price: 88_000, usd: 400_000, qty: 4.5,
    },
    {
      id: 'past-2', at: pastOpen + 11 * 60_000, coin: 'BTC', market: 'bybit-perp:BTCUSDT',
      venue: 'bybit-perp', marketKind: 'perp', kind: 'sweep', side: 'buy', price: 88_200, usd: 600_000, qty: 6.8,
    },
  ];
  // Add 1,000 newer 1m events to exceed MAX_CHART_MARKS (900).
  for (let i = 0; i < 1_000; i++) {
    events.push({
      id: `new-${i}`, at: t0 + i * 2_000, coin: 'BTC', market: 'binance-perp:BTCUSDT',
      venue: 'binance-perp', marketKind: 'perp', kind: 'print', side: 'sell', price: 90_000, usd: 120_000, qty: 1.3,
    });
  }

  // On 1m chart panned back to `pastOpen`, visibleRange must retain both past-candle marks!
  const panned1m = clusterForChart(events, {
    market: 'binance-perp:BTCUSDT',
    coin: 'BTC',
    scope: 'coin',
    minUsd: 100_000,
    hiddenKinds: new Set(),
    barMs: 60_000,
    replayAt: null,
    visibleRange: { from: pastOpen - 30 * 60_000, to: pastOpen + 30 * 60_000 },
  });
  const ids = new Set(panned1m.items.map((it) => it.event.id));
  assert(ids.has('past-1') && ids.has('past-2'), 'panned visibleRange retains past-candle whales even with 1000 newer events');

  // On 15m chart, the two buys inside the same 15m candle merge into one $1M sweep snapped to `pastOpen`.
  const clustered15m = clusterForChart(events.slice(0, 2), {
    market: 'binance-perp:BTCUSDT',
    coin: 'BTC',
    scope: 'coin',
    minUsd: 100_000,
    hiddenKinds: new Set(),
    barMs: 15 * 60_000,
    replayAt: null,
  });
  assertEquals(clustered15m.items.length, 1);
  assertEquals(clustered15m.items[0]!.event.at, pastOpen);
  assertEquals(clustered15m.items[0]!.event.usd, 1_000_000);
  assertEquals(clustered15m.items[0]!.event.kind, 'sweep');

  // Server-bucketed multi-venue net-flow rows (`agg:`) keep balanced candles (< minUsd net)
  // without single-exchange icon clutter or historical ripple flashes.
  assertEquals(whaleVenueLabel('multi'), 'All Venues');
  assertEquals(hasExchangeLogo('multi'), false);
  const balancedBucket: WhaleEvent = {
    id: `agg:BTC:flow:${pastOpen}:900000`,
    at: pastOpen,
    coin: 'BTC',
    market: 'binance-perp:BTCUSDT',
    venue: 'multi',
    marketKind: 'perp',
    kind: 'sweep',
    side: 'buy',
    price: 88_100,
    usd: 25_000, // Net imbalance below $100k minUsd even though gross buy/sell were >= $100k
    qty: 0.28,
    prints: 14,
  };
  const bucketed = clusterForChart([balancedBucket], {
    market: 'binance-perp:BTCUSDT',
    coin: 'BTC',
    scope: 'coin',
    minUsd: 100_000,
    hiddenKinds: new Set(),
    barMs: 15 * 60_000,
    replayAt: null,
    liveSince: pastOpen - 1_000,
    ripples: true,
  });
  assertEquals(bucketed.items.length, 1, 'balanced SQL-bucketed candle is never dropped');
  assertEquals((bucketed.flat[4]! >> 4) & 0xff, 255, 'multi-venue bucket packs no single-exchange icon');
  assertEquals((bucketed.flat[4]! >>> 28) & 1, 0, 'SQL-bucketed agg row never fires live ripple');
});

Deno.test('Step 1: slicer kind packs cleanly without double-counting Frost flow, and HL open orders + live consumption work', () => {
  assertEquals(KIND_CODE.slicer, 3);
  assertEquals(KIND_SHORT.slicer, 'TWAP');

  const m0 = 1_700_000_040_000;
  const slicerEv: WhaleEvent = {
    id: 'twap:coinbase-spot:BTCUSDT:b:exact:1:2',
    at: m0 + 5_000,
    coin: 'BTC',
    market: 'coinbase-spot:BTCUSDT',
    venue: 'coinbase-spot',
    marketKind: 'spot',
    kind: 'slicer',
    side: 'buy',
    price: 95_000,
    usd: 850_000,
    qty: 8.95,
    prints: 72,
    label: 'TWAP buy (exact) · ~$11.8K every 5s · $141K/min · 94% dir (6m, $850K total)',
  };
  const clustered = clusterForChart([slicerEv], {
    market: 'coinbase-spot:BTCUSDT',
    coin: 'BTC',
    scope: 'coin',
    minUsd: 100_000,
    hiddenKinds: new Set(),
    barMs: 15 * 60_000,
    replayAt: null,
  });
  assertEquals(clustered.items.length, 1);
  assertEquals(clustered.flat[4]! & 0x7, 3);

  // Slicer summary events must NOT double-count into 1m Frost whale_buy/whale_sell columns.
  const flow = packWhaleFlow([slicerEv], {
    market: 'coinbase-spot:BTCUSDT',
    coin: 'BTC',
    scope: 'coin',
    minUsd: 100_000,
    replayAt: null,
  });
  assertEquals(flow.length, 0);

  // Hyperliquid open orders (TP / SL / LIMIT), single-whale concentration `◆`, and live excursion consumption.
  assertEquals(hlOrderTag({ orderType: 'Take Profit Market', isTrigger: true, reduceOnly: true }), 'TP');
  assertEquals(hlOrderTag({ orderType: 'Stop Market', isTrigger: true, reduceOnly: true }), 'SL');
  assertEquals(hlOrderTag({ reduceOnly: true }), 'REDUCE');
  assertEquals(hlOrderTag({}), 'LIMIT');
  assert(isHlLevelConsumed(90_000, true, { lo: 90_040, hi: 95_000 }), 'within 5bp below-mark margin counts as consumed');
  assert(!isHlLevelConsumed(90_000, true, { lo: 91_000, hi: 95_000 }));

  const positions: HlWhalePosition[] = [
    {
      wallet: '0x1111111111111111111111111111111111111111',
      label: 'AlphaWhale',
      coin: 'BTC',
      side: 'long',
      sizeCoins: 20,
      notionalUsd: 1_900_000,
      entryPx: 95_000,
      liquidationPx: 91_000,
      leverage: 10,
      unrealizedPnl: 120_000,
      accountValue: 5_000_000,
    },
    {
      wallet: '0x2222222222222222222222222222222222222222',
      label: 'SmallWhale',
      coin: 'BTC',
      side: 'long',
      sizeCoins: 5,
      notionalUsd: 475_000,
      entryPx: 94_800,
      liquidationPx: 91_050, // within 15bp of AlphaWhale's 91_000 liq -> AlphaWhale holds 80% of cluster
      leverage: 10,
      unrealizedPnl: 15_000,
      accountValue: 1_000_000,
    },
  ];
  const orders: HlWhaleOrder[] = [
    {
      wallet: '0x1111111111111111111111111111111111111111',
      label: 'AlphaWhale',
      coin: 'BTC',
      side: 'sell',
      price: 98_500,
      usd: 1_200_000,
      reduceOnly: true,
      isTrigger: true,
      orderType: 'Take Profit Market',
    },
    {
      wallet: '0x1111111111111111111111111111111111111111',
      label: 'AlphaWhale',
      coin: 'BTC',
      side: 'buy',
      price: 93_500,
      usd: 600_000,
    },
  ];

  // Unconsumed: both entry, liq (with ◆ 80% cluster tag), and both resting orders (TP + LIMIT) are plotted.
  const full = appendHlPositionLevels({ items: [], flat: new Float64Array(0) }, positions, {
    coin: 'BTC',
    minUsd: 100_000,
    anchorPrice: 95_500,
    orders,
    excursion: { lo: 94_500, hi: 96_000 },
  });
  const ids = full.items.map((x) => x.event.id);
  assert(ids.some((id) => id.startsWith('hl-order:tp:')), `expected HL TP order in ${ids}`);
  assert(ids.some((id) => id.startsWith('hl-order:limit:')), `expected HL LIMIT order in ${ids}`);
  const alphaLiq = full.items.find((x) => x.event.id === 'hl-liq:0x1111111111111111111111111111111111111111:BTC');
  assert(alphaLiq?.event.label?.includes('◆ 80% of cluster'), `expected concentration flag, got ${alphaLiq?.event.label}`);

  // Once price drops to 90_900, both long liqs (91_000/91_050) and the 93_500 buy limit are consumed and removed!
  const swept = appendHlPositionLevels({ items: [], flat: new Float64Array(0) }, positions, {
    coin: 'BTC',
    minUsd: 100_000,
    anchorPrice: 95_500,
    orders,
    excursion: { lo: 90_900, hi: 96_000 },
  });
  const sweptIds = swept.items.map((x) => x.event.id);
  assert(!sweptIds.some((id) => id.startsWith('hl-liq:')), 'swept long liquidations must disappear');
  assert(!sweptIds.some((id) => id.startsWith('hl-order:limit:')), 'swept buy limit order must disappear');
  assert(sweptIds.some((id) => id.startsWith('hl-order:tp:')), 'unreached 98,500 TP must remain');
});

Deno.test('Step 2: appendWhaleVwapLevels plots session Buy/Sell VWAP bands and vwap toggle persists cleanly', () => {
  const emptyTier = { buyUsd: 0, sellUsd: 0, netUsd: 0, totalUsd: 0, orders: 0, baselineSamples: 0 };
  const flow: FlowContextSnapshot = {
    coin: 'BTC',
    windowMin: 15,
    whaleCutoffUsd: 100_000,
    midCutoffUsd: 25_000,
    price: 95_000,
    recordedMinutes: 30,
    totalUsd: 50_000_000,
    whaleSharePct: 38.5,
    dominantWhaleShare: true,
    avgBuyUsd: 42_000,
    avgSellUsd: 18_000,
    sizeSkewLog2: 1.22,
    whaleVwapWindow: { buyVwap: 94_800, sellVwap: 95_200, buyDistPct: 0.21, sellDistPct: 0.21, buyUsd: 5_000_000, sellUsd: 4_000_000, buyCoins: 52.7, sellCoins: 42.0, seededFromDb: false },
    whaleVwapSession: { buyVwap: 94_000, sellVwap: 94_500, buyDistPct: 1.06, sellDistPct: -0.53, buyUsd: 42_000_000, sellUsd: 35_000_000, buyCoins: 446.8, sellCoins: 370.4, seededFromDb: true },
    tiers: { retailSpot: emptyTier, retailPerp: emptyTier, midSpot: emptyTier, midPerp: emptyTier, whaleSpot: emptyTier, whalePerp: emptyTier },
  };
  const out = appendWhaleVwapLevels({ items: [], flat: new Float64Array(0) }, flow, { coin: 'BTC', anchorPrice: 95_000 });
  assertEquals(out.items.length, 2);
  assertEquals(out.items[0]!.event.id, 'wh-vwap:buy:BTC');
  assert(out.items[0]!.event.label!.includes('+1.06% in profit'));
  assertEquals(out.items[1]!.event.id, 'wh-vwap:sell:BTC');
  assert(out.items[1]!.event.label!.includes('-0.53% underwater'));

  const cfg = readChartWhales('min=100000;vwap=0');
  assertEquals(cfg.vwap, false);
  assert(writeChartWhales(cfg).includes('vwap=0'));
  assertEquals(readChartWhales(undefined).vwap, true);
});

Deno.test('Chart level overlay: labeled VWAP/walls/HL lines, de-collision, excludeWalls, and HL opt-in default', () => {
  // HL lines default OFF so turning Whales on starts clean, and round-trip cleanly when opted in.
  assertEquals(readChartWhales(undefined).hlLevels, false);
  const hlOn = readChartWhales('hl=1');
  assertEquals(hlOn.hlLevels, true);
  assertEquals(writeChartWhales(hlOn), 'hl=1');
  assertEquals(readChartWhales('hl=0').hlLevels, false);

  // Linear + log priceToY mapping
  assertEquals(Math.round(priceToY(55_000, 60_000, 55_000, 50_000)!), 500);
  const logMid = Math.sqrt(100_000 * 10_000);
  assert(Math.abs(priceToY(logMid, 100_000, logMid, 10_000)! - 500) < 0.01);

  // excludeWalls keeps WASM free of unlabeled wall lines while keeping executed prints
  const wallEv: WhaleEvent = {
    id: 'w1',
    at: 1_700_000_000_000,
    coin: 'BTC',
    market: 'binance-perp:BTCUSDT',
    venue: 'binance-perp',
    marketKind: 'perp',
    kind: 'wall',
    side: 'buy',
    price: 50_200,
    usd: 4_200_000,
    qty: 83.6,
  };
  const printEv: WhaleEvent = {
    id: 'p1',
    at: 1_700_000_001_000,
    coin: 'BTC',
    market: 'binance-perp:BTCUSDT',
    venue: 'binance-perp',
    marketKind: 'perp',
    kind: 'print',
    side: 'buy',
    price: 50_500,
    usd: 300_000,
    qty: 5.9,
  };
  const wasmOnly = clusterForChart([wallEv, printEv], {
    market: 'binance-perp:BTCUSDT',
    coin: 'BTC',
    scope: 'coin',
    minUsd: 100_000,
    hiddenKinds: new Set(),
    barMs: 60_000,
    replayAt: null,
    excludeWalls: true,
  });
  assertEquals(wasmOnly.items.length, 1);
  assertEquals(wasmOnly.items[0]!.event.kind, 'print');

  const emptyTier = { buyUsd: 0, sellUsd: 0, netUsd: 0, totalUsd: 0, orders: 0, baselineSamples: 0 };
  const flow: FlowContextSnapshot = {
    coin: 'BTC',
    windowMin: 15,
    whaleCutoffUsd: 100_000,
    midCutoffUsd: 25_000,
    price: 50_500,
    recordedMinutes: 30,
    totalUsd: 50_000_000,
    whaleSharePct: 38.5,
    dominantWhaleShare: true,
    avgBuyUsd: 42_000,
    avgSellUsd: 18_000,
    sizeSkewLog2: 1.22,
    whaleVwapWindow: { buyVwap: 50_600, sellVwap: 50_620, buyDistPct: -0.2, sellDistPct: 0.24, buyUsd: 5_000_000, sellUsd: 4_000_000, buyCoins: 98, sellCoins: 79, seededFromDb: false },
    whaleVwapSession: { buyVwap: 50_600, sellVwap: 50_610, buyDistPct: -0.2, sellDistPct: 0.22, buyUsd: 42_000_000, sellUsd: 35_000_000, buyCoins: 830, sellCoins: 691, seededFromDb: true },
    tiers: { retailSpot: emptyTier, retailPerp: emptyTier, midSpot: emptyTier, midPerp: emptyTier, whaleSpot: emptyTier, whalePerp: emptyTier },
  };
  const levels = buildChartLevels({
    coin: 'BTC',
    market: 'binance-perp:BTCUSDT',
    scope: 'coin',
    minUsd: 100_000,
    anchorPrice: 50_500,
    priceDigits: 2,
    replayAt: null,
    events: [wallEv],
    showWalls: true,
    flow,
    showVwap: true,
    showHlLevels: false,
  });
  assertEquals(levels.map((l) => l.tag), ['W BUY VWAP', 'W SELL VWAP', 'BID WALL']);

  // layoutChartLevels de-collides closely spaced Buy/Sell VWAP pills by >= 18px
  const placed = layoutChartLevels(levels, (p) => priceToY(p, 52_000, 50_000, 48_000), 0, 500, 18);
  assertEquals(placed.length, 3);
  assert(placed[1]!.pillY - placed[0]!.pillY >= 18, `expected >= 18px gap, got ${placed[1]!.pillY - placed[0]!.pillY}`);
});
