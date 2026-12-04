/**
 * The symbol picker: every market on every venue, searched locally from one
 * catalogue response. Opened by clicking a symbol or simply by typing; the
 * keystroke that opened it is already in the box.
 */
import { createEffect, createMemo, createResource, createSignal, For, on, onCleanup, onMount, Show } from 'solid-js';
import { call } from '../engine/client';
import { catalog, errorText, type Product } from '../lib/api';
import { lastOf, watchDay } from '../lib/day-feed';
import { formatPct, formatPrice, formatTurnover, priceDecimals } from '../lib/format';
import { ExchangeLogo, exchangeOfVenue, LIVE_EXCHANGES, type ExchangeId } from '../lib/exchanges';
import { isChartMarket, isMarket, ratioOf, symbolOf, venueLabel } from '../lib/markets';
import { CATEGORIES, inCategory, popularity, rank, type Category, type Kind, type Sort } from '../lib/symbol-rank';
import { tl, tlf } from '../lib/i18n';
import { Icon } from '../lib/icons';
import { Tabs } from './controls';

const EXCHANGE_IDS = LIVE_EXCHANGES.map((e) => e.id);

const SORTS: { id: Sort; label: string; tip: string }[] = [
  { id: 'popular', label: 'POPULAR', tip: 'The coins traded most across every exchange first' },
  { id: 'gainers', label: 'GAINERS', tip: 'Up most in 24 hours — dollar markets turning over a million or more, one per coin' },
  { id: 'losers', label: 'LOSERS', tip: 'Down most in 24 hours — dollar markets turning over a million or more, one per coin' },
];

/** A quote currency on its own: `BTC/USDT` is the pair being asked for, not BTC priced in USDT. */
const QUOTES = new Set(['USDT', 'USDC', 'USD', 'BUSD', 'FDUSD', 'TUSD', 'DAI', 'EUR']);

/**
 * `xpl bybit / btc binance spot`: each side searched on its own, its words
 * filtering only it, and the best of each made into one market priced in the
 * other. Null unless both sides find a market, and neither is a bare quote.
 */
/** How many of the first rows stream their price while the search is open. */
const LIVE_ROWS = 25;

/** A market this page streams (a watchlist's, a chart's day) shows its price live; the others, the catalogue's. */
const priceOf = (p: Product): number | null => {
  const last = lastOf(p.market);
  return last?.live ? last.close : p.lastPrice;
};

function ratio(products: readonly Product[], query: string): [Product, Product] | null {
  const sides = query.split('/');
  if (sides.length !== 2) return null;
  const pick = (side: string) => {
    const bare = side.trim().toUpperCase().replace(/^[A-Z]+:/, '').replace(/\.P$/, '');
    if (bare.length < 2 || QUOTES.has(bare)) return null;
    return rank(products, side, 'all', null, 'popular', popularity(products), EXCHANGE_IDS)[0] ?? null;
  };
  const a = pick(sides[0]!);
  const b = pick(sides[1]!);
  return a && b && a.market !== b.market ? [a, b] : null;
}

const lastRatio = ([a, b]: [Product, Product]): number | null => (a.lastPrice && b.lastPrice ? a.lastPrice / b.lastPrice : null);

/** Rows drawn at a time: more join as the list is scrolled near its end. */
const PAGE = 100;

/** How long a result stays highlighted before its candles are fetched. */
const WARM_MS = 200;

export function SymbolSearch(props: {
  initial: string;
  title?: string;
  current?: string;
  ratios?: boolean;
  /** The chart's timeframe, whose candles a highlighted result has fetched before it is chosen. */
  timeframe?: string;
  /** The exchange it opens filtered to. */
  exchange?: string;
  onSelect(market: string): void;
  onClose(): void;
}) {
  const [query, setQuery] = createSignal(props.initial);
  const [kind, setKind] = createSignal<Kind>('all');
  const [exchange, setExchange] = createSignal<ExchangeId | null>(props.exchange && EXCHANGE_IDS.includes(props.exchange as ExchangeId) ? (props.exchange as ExchangeId) : null);
  const [sort, setSort] = createSignal<Sort>('popular');
  const [category, setCategory] = createSignal<Category>('all');
  const [venuesOpen, setVenuesOpen] = createSignal(false);
  const [shown, setShown] = createSignal(PAGE);
  const [cursor, setCursor] = createSignal(0);
  // What the page holds at once, then the server's latest prices once they come (lib/catalog-wire).
  const [markets, { mutate }] = createResource(() => catalog());
  void catalog(true).then((c) => markets.latest !== c && mutate(c), () => {});
  const products = () => (markets.state === 'ready' ? markets()!.products : []);
  const pop = createMemo(() => popularity(products()));
  const rows = createMemo(() => rank(products(), query(), kind(), exchange(), sort(), pop(), EXCHANGE_IDS, category()));
  /** The groups the catalogue has markets in: a group with none is no tab. */
  const categories = createMemo(() => CATEGORIES.filter((c) => c.id === 'all' || products().some((p) => inCategory(p, c.id))));
  /** Each exchange's markets in the group and kind picked: an exchange with none is greyed out. */
  const counts = createMemo(() => {
    const out = new Map<string, number>();
    for (const p of products()) {
      if ((kind() !== 'all' && p.kind !== kind()) || !inCategory(p, category())) continue;
      const id = exchangeOfVenue(p.venue).id;
      out.set(id, (out.get(id) ?? 0) + 1);
    }
    return out;
  });
  const picked = () => LIVE_EXCHANGES.find((x) => x.id === exchange());
  /** The rows drawn: a page or more of every match. */
  const visible = createMemo(() => rows().slice(0, shown()));
  // The first rows' prices stream while the search is open, a moment after the list settles
  // (typing churns it); the catalogue's are minutes old. One socket per exchange carries them.
  const live = new Map<string, () => void>();
  let settle: ReturnType<typeof setTimeout> | undefined;
  createEffect(
    on(
      () => visible().slice(0, LIVE_ROWS).map((p) => p.market).join(),
      (list) => {
        clearTimeout(settle);
        settle = setTimeout(() => {
          const want = new Set(list.split(','));
          for (const [m, off] of live) if (!want.has(m)) (off(), live.delete(m));
          for (const m of want) if (m && !live.has(m)) live.set(m, watchDay(m, () => {}));
        }, 300);
      },
    ),
  );
  onCleanup(() => {
    clearTimeout(settle);
    for (const off of live.values()) off();
  });
  const more = () => rows().length > shown();
  const onScroll = () => {
    if (more() && list.scrollTop + list.clientHeight > list.scrollHeight - 400) setShown((s) => s + PAGE);
  };
  /** The ratio the query spells, first in the list when there is one. */
  const pair = createMemo(() => (props.ratios ? ratio(products(), query()) : null));
  const first = () => (pair() ? 1 : 0);
  const typed = () => {
    const q = query().trim();
    return (props.ratios ? isChartMarket(q) : isMarket(q)) ? q : null;
  };
  const pick = (i: number) => {
    const p = pair();
    if (p && i === 0) return ratioOf(p[0].market, p[1].market);
    return rows()[i - first()]?.market ?? null;
  };

  let input!: HTMLInputElement;
  let list!: HTMLDivElement;
  onMount(() => {
    input.focus();
    // Caret at the end, never select-all: the next keystroke must extend the query.
    input.setSelectionRange(input.value.length, input.value.length);
  });
  createEffect(
    on(
      [query, kind, exchange, sort, category],
      () => {
        setCursor(0);
        setShown(PAGE);
        list.scrollTop = 0;
      },
      { defer: true },
    ),
  );
  createEffect(() => {
    cursor();
    list.querySelector('[data-cur]')?.scrollIntoView({ block: 'nearest' });
  });
  // The highlighted result, once it has stayed a moment, is fetched before it
  // is chosen — as a watchlist row under the pointer is — so Enter finds its
  // candles waiting.
  const warmed = new Set<string>();
  let warmTimer: ReturnType<typeof setTimeout> | undefined;
  createEffect(() => {
    const market = pick(cursor());
    const timeframe = props.timeframe;
    clearTimeout(warmTimer);
    if (!market || !timeframe || market === props.current || warmed.has(market)) return;
    warmTimer = setTimeout(() => {
      warmed.add(market);
      void call('prefetch', { market, timeframe }).catch(() => warmed.delete(market));
    }, WARM_MS);
  });
  onCleanup(() => clearTimeout(warmTimer));

  const onKeyDown = (e: KeyboardEvent) => {
    const n = visible().length + first();
    if (e.key === 'ArrowDown' || e.key === 'ArrowUp') {
      e.preventDefault();
      // Down past the last row drawn draws the next page, not a wrap to the top.
      if (e.key === 'ArrowDown' && cursor() === n - 1 && more()) {
        setShown((s) => s + PAGE);
        setCursor(n);
      } else if (n > 0) setCursor((c) => (c + (e.key === 'ArrowDown' ? 1 : -1) + n) % n);
    } else if (e.key === 'Enter') {
      e.preventDefault();
      const market = pick(cursor()) ?? typed();
      if (market) props.onSelect(market);
    } else if (e.key === 'Escape') {
      e.preventDefault();
      e.stopPropagation();
      if (venuesOpen()) setVenuesOpen(false);
      else props.onClose();
    } else if (e.key === 'Tab') {
      e.preventDefault();
      setKind((k) => (k === 'all' ? 'perp' : k === 'perp' ? 'spot' : 'all'));
    }
  };

  const unavailable = () => (markets.state === 'ready' ? markets()!.venues.filter((v) => v.count === 0).map((v) => v.label) : []);

  return (
    <div class="backdrop" onPointerDown={() => props.onClose()}>
      <div class="dialog" onPointerDown={(e) => e.stopPropagation()} onKeyDown={onKeyDown}>
        <header>
          <span class="title caps">{props.title ?? tl('Symbol')}</span>
          <input
            ref={input}
            class="q"
            value={query()}
            onInput={(e) => setQuery(e.currentTarget.value)}
            placeholder={props.ratios ? tl('ticker — BTC, sol perp, bybit btc… or a ratio: xpl bybit / btc binance') : tl('ticker — BTC, ETHUSDT, sol perp, bybit btc…')}
            spellcheck={false}
            autocomplete="off"
          />
          <div class="chips">
            <For each={['all', 'perp', 'spot'] as const}>
              {(k) => (
                <button classList={{ on: kind() === k }} onClick={() => setKind(k)}>
                  {k.toUpperCase()}
                </button>
              )}
            </For>
            <span class="sep-v" />
            <For each={SORTS}>
              {(o) => (
                <button classList={{ on: sort() === o.id }} data-tip={o.tip} onClick={() => setSort(o.id)}>
                  {tl(o.label)}
                </button>
              )}
            </For>
          </div>
          <button class="x" onClick={() => props.onClose()}>
            {tl('esc ✕')}
          </button>
        </header>
        <nav class="ss-groups">
          <Tabs class="ss-tabs" items={categories().map((c) => ({ id: c.id, label: tl(c.label) }))} value={category()} onChange={setCategory} />
          <button class="ss-venue" classList={{ on: venuesOpen(), picked: !!picked() }} aria-expanded={venuesOpen()} aria-label={picked()?.name ?? tl('All exchanges')} onClick={() => setVenuesOpen((o) => !o)}>
            <Show when={picked()} fallback={<Icon name="filter" size={13} />}>
              {(x) => <ExchangeLogo exchange={x()} size={15} />}
            </Show>
            <span>{picked()?.name ?? tl('All exchanges')}</span>
            <Icon name="chevron" size={10} />
          </button>
        </nav>
        <Show when={venuesOpen()}>
          <div class="ss-venues">
            <button classList={{ on: !exchange() }} onClick={() => (setExchange(null), setVenuesOpen(false))}>
              <span class="ss-all">∗</span>
              <span class="grow">{tl('All exchanges')}</span>
            </button>
            <For each={LIVE_EXCHANGES}>
              {(x) => (
                <button classList={{ on: exchange() === x.id, none: !counts().get(x.id) }} onClick={() => (setExchange((e) => (e === x.id ? null : x.id)), setVenuesOpen(false))}>
                  <ExchangeLogo exchange={x} size={18} />
                  <span class="grow">{x.name}</span>
                  <span class="dim num">{counts().get(x.id) ?? 0}</span>
                </button>
              )}
            </For>
          </div>
        </Show>
        <div ref={list} class="list" onScroll={onScroll}>
          <Show when={markets.state !== 'errored'} fallback={<div class="empty warn">{tl('▲ The market list is unavailable:')} {errorText(markets.error)}. A market typed as venue:SYMBOL — binance-perp:BTCUSDT — still opens with Enter.</div>}>
            <Show when={markets.state === 'ready'} fallback={<div class="empty">{tl('Loading markets from every venue…')}</div>}>
              <Show when={pair()}>
                {(p) => (
                  <div class="row ratio" classList={{ cur: cursor() === 0 }} data-cur={cursor() === 0 ? '' : undefined} onMouseMove={() => setCursor(0)} onClick={() => props.onSelect(ratioOf(p()[0].market, p()[1].market))}>
                    <span class="sym">
                      {p()[0].symbol} / {p()[1].symbol}
                    </span>
                    <span class="dim grow">
                      {venueLabel(p()[0].market)} / {venueLabel(p()[1].market)}
                    </span>
                    <span class="venue" style={{ 'min-width': '84px' }}>
                      <ExchangeLogo exchange={exchangeOfVenue(p()[0].venue)} size={13} />
                      <span class="dim">/</span>
                      <ExchangeLogo exchange={exchangeOfVenue(p()[1].venue)} size={13} />
                    </span>
                    <span class="badge">RATIO</span>
                    <span class="col num muted">{formatPrice(lastRatio(p()), priceDecimals(lastRatio(p()) ?? 0))}</span>
                    <span class="col s" />
                    <span class="col s" />
                  </div>
                )}
              </Show>
              <Show when={rows().length > 0 || pair()} fallback={<div class="empty">{tl('Nothing matches “')}{query()}”.</div>}>
                <For each={visible()}>
                  {(p, i) => (
                    <div class="row" classList={{ cur: i() + first() === cursor() }} data-cur={i() + first() === cursor() ? '' : undefined} onMouseMove={() => setCursor(i() + first())} onClick={() => props.onSelect(p.market)}>
                      <span class="sym">{symbolOf(p.market)}</span>
                      <span class="dim grow">
                        {p.name ?? `${p.base}/${p.quote}`}
                        <Show when={p.market === props.current}>
                          <span class="primary"> {tl('· on screen')}</span>
                        </Show>
                      </span>
                      <span class="venue" style={{ 'min-width': '84px' }}>
                        <ExchangeLogo exchange={exchangeOfVenue(p.venue)} size={13} />
                        <span class="venue-name">{exchangeOfVenue(p.venue).name}</span>
                      </span>
                      <span class="badge" classList={{ bull: p.kind === 'perp' }}>
                        {p.kind.toUpperCase()}
                      </span>
                      <span class="col num muted">{formatPrice(priceOf(p), p.priceDecimals ?? priceDecimals(priceOf(p)))}</span>
                      <span class="col s num" classList={{ bull: (p.changePct ?? 0) > 0, bear: (p.changePct ?? 0) < 0 }}>
                        {formatPct(p.changePct)}
                      </span>
                      <span class="col s num dim">{formatTurnover(p.quoteVolume24h)}</span>
                    </div>
                  )}
                </For>
              </Show>
            </Show>
          </Show>
        </div>
        <footer>
          <span>
            {rows().length} {tl('of')} {products().length} {tl('markets')}
            {more() ? tlf(' · {0} shown, scroll for more', visible().length) : ''}
            {unavailable().length > 0 ? tlf(' · {0} unavailable', unavailable().join(', ')) : ''}
          </span>
          <span>{tl('↑↓ move · ↵ open · tab perp/spot · esc close')}</span>
        </footer>
      </div>
    </div>
  );
}
