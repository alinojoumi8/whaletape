/**
 * When a price alert fires, and how it is named — TradingView's conditions and
 * wording: `ETHFIUSDT.P Crossing 0.6223`.
 */
import type { AlertCondition, AlertKind, AlertRule } from './api';
import { formatPrice } from './format';
import { isPerp, symbolOf } from './markets';

export const CONDITIONS: { value: AlertCondition; label: string }[] = [
  { value: 'crossing', label: 'Crossing' },
  { value: 'crossing_up', label: 'Crossing Up' },
  { value: 'crossing_down', label: 'Crossing Down' },
  { value: 'greater', label: 'Greater Than' },
  { value: 'less', label: 'Less Than' },
];

export const conditionLabel = (c: AlertKind): string => (c === 'rule' ? 'Rule' : c === 'script' ? 'Script' : (CONDITIONS.find((x) => x.value === c)?.label ?? c));

/** Whether an alert is weighed at bar closes, a rule's or a script's, rather than on a price. */
export const onClose = (c: AlertKind): boolean => c === 'rule' || c === 'script';

/**
 * Whether a move from `prev` to `cur` fires an alert at `level`. A cross needs
 * a price on each side, so the first price seen (`prev` null) only arms it;
 * reaching the level exactly counts, as TradingView counts it.
 */
export function fires(condition: AlertCondition, level: number, prev: number | null, cur: number): boolean {
  switch (condition) {
    case 'greater':
      return cur > level;
    case 'less':
      return cur < level;
    case 'crossing_up':
      return prev !== null && prev < level && cur >= level;
    case 'crossing_down':
      return prev !== null && prev > level && cur <= level;
    case 'crossing':
      return prev !== null && ((prev < level && cur >= level) || (prev > level && cur <= level));
  }
}

/**
 * Which way the price came to the level: true it rose to it, false it fell,
 * null when nothing says. The price the level was set from decides it — set it
 * above the market and reaching it is a rise — and without that the condition
 * does, leaving a bare crossing with nothing to say.
 */
export function rose(condition: AlertKind, level: number, startPrice: number | null): boolean | null {
  if (onClose(condition)) return null;
  if (startPrice !== null && startPrice !== level) return startPrice < level;
  if (condition === 'greater' || condition === 'crossing_up') return true;
  if (condition === 'less' || condition === 'crossing_down') return false;
  return null;
}

/** A market as TradingView names it: `BTCUSDT.P` for a perpetual. */
export const tvName = (market: string): string => (isPerp(market) ? `${symbolOf(market)}.P` : symbolOf(market));

/** `BTCUSDT.P Crossing 75000`; a rule alert `BTCUSDT.P 4h · RSI 14 Crossing Down 30`, one on a watchlist `12 markets 4h · …`. */
export function alertTitle(a: { market: string; condition: AlertKind; price: number; markets?: string[] | null } & AlertRule, digits?: number): string {
  if (onClose(a.condition)) return `${a.markets ? `${a.markets.length} markets` : tvName(a.market)} ${a.timeframe ?? ''} · ${a.title ?? a.rule ?? ''}`;
  return `${tvName(a.market)} ${conditionLabel(a.condition)} ${formatPrice(a.price, digits)}`;
}
