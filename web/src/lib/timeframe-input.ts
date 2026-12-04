/** Checking a timeframe of the reader's own as it is typed: loaded with the timeframe menu. */

export const UNITS: readonly { unit: string; name: string }[] = [
  { unit: 's', name: 'seconds' },
  { unit: 'm', name: 'minutes' },
  { unit: 'h', name: 'hours' },
  { unit: 'd', name: 'days' },
  { unit: 'w', name: 'weeks' },
  { unit: 'M', name: 'months' },
];

/** The longest count: past it the calendar's arithmetic would run out. */
export const MAX_COUNT = 999_999;

/**
 * Why `count` of `unit` cannot be a timeframe, or null if it can. The same
 * rules as the engine's `ChartTimeframe::parse`: one spelling each.
 */
export function timeframeError(count: number, unit: string): string | null {
  if (!UNITS.some((u) => u.unit === unit)) return 'Pick a unit';
  if (!Number.isInteger(count) || count < 1) return 'A whole number, 1 or more';
  if (count > MAX_COUNT) return 'Up to 999,999';
  if (unit === 's' && count % 60 === 0) return `${count / 60}m: whole minutes go in minutes`;
  if (unit === 'm' && count % 60 === 0) return `${count / 60}h: whole hours go in hours`;
  if (unit === 'h' && count % 24 === 0) return `${count / 24}D: whole days go in days`;
  return null;
}
