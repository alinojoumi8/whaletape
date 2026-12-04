/**
 * The arithmetic of the page's sounds, apart from Web Audio so it can be
 * tested: what a stored setting reads as, how a size turns into loudness,
 * length and pitch, and the gate that keeps a burst from becoming a wall of
 * sound. No imports: the panels carry it, and the synth (lib/sounds) plays it.
 */

/** The ten sounds, by id. Their names and voices are lib/sounds'. */
export const SOUND_IDS = ['chime', 'double', 'bell', 'thud', 'rise', 'fall', 'click', 'coin', 'pop', 'alarm'] as const;
export type SoundId = (typeof SOUND_IDS)[number];

/** One place a sound plays: whether, which, and how loud (0 to 1). */
export interface SoundUse {
  on: boolean;
  sound: SoundId;
  volume: number;
}

/** A sound for things with a size: nothing below `minUsd`. */
export interface SizedUse extends SoundUse {
  minUsd: number;
}

export interface SoundPrefs {
  alerts: SoundUse;
  liquidations: SizedUse;
  trades: SizedUse;
  /** Sounds a second at most, alerts aside. */
  perSecond: number;
}

export const SOUND_MIN_USD = [1_000, 10_000, 50_000, 100_000, 250_000, 500_000, 1_000_000] as const;
export const PER_SECOND = [1, 2, 3, 4, 5, 6, 8, 10, 15, 20, 30] as const;

export const SOUND_DEFAULTS: SoundPrefs = {
  alerts: { on: true, sound: 'chime', volume: 0.6 },
  liquidations: { on: false, sound: 'thud', volume: 0.5, minUsd: 10_000 },
  trades: { on: false, sound: 'click', volume: 0.4, minUsd: 100_000 },
  perSecond: 4,
};

const isSound = (v: unknown): v is SoundId => SOUND_IDS.includes(v as SoundId);
const unit = (v: unknown, fallback: number): number => (typeof v === 'number' && v >= 0 && v <= 1 ? v : fallback);

function useOf(raw: unknown, base: SoundUse): SoundUse {
  const r = (raw && typeof raw === 'object' ? raw : {}) as Partial<SoundUse>;
  return { on: typeof r.on === 'boolean' ? r.on : base.on, sound: isSound(r.sound) ? r.sound : base.sound, volume: unit(r.volume, base.volume) };
}

function sizedOf(raw: unknown, base: SizedUse): SizedUse {
  const min = (raw as Partial<SizedUse> | null)?.minUsd;
  return { ...useOf(raw, base), minUsd: typeof min === 'number' && min > 0 && min <= 1e9 ? min : base.minUsd };
}

/** Stored settings as they read: anything missing or wrong is the default. */
export function readSoundPrefs(raw: unknown): SoundPrefs {
  const r = (raw && typeof raw === 'object' ? raw : {}) as Partial<Record<keyof SoundPrefs, unknown>>;
  const d = SOUND_DEFAULTS;
  return {
    alerts: useOf(r.alerts, d.alerts),
    liquidations: sizedOf(r.liquidations, d.liquidations),
    trades: sizedOf(r.trades, d.trades),
    perSecond: PER_SECOND.includes(r.perSecond as (typeof PER_SECOND)[number]) ? (r.perSecond as number) : d.perSecond,
  };
}

/** How far past its minimum a size is: 0 at it, 1 at a hundred times it, on a log scale. */
export function sizeReach(usd: number, minUsd: number): number {
  if (!(usd > 0) || !(minUsd > 0) || usd <= minUsd) return 0;
  return Math.min(1, Math.log10(usd / minUsd) / 2);
}

/** What a sound of a size plays as: `gain` and `length` multiply the voice, `pitch` its frequencies. */
export interface Shape {
  gain: number;
  length: number;
  pitch: number;
}

/** A liquidation: louder and longer the bigger, a long closed out a little lower than a short. */
export function liquidationShape(usd: number, minUsd: number, long: boolean): Shape {
  const r = sizeReach(usd, minUsd);
  return { gain: 0.45 + 0.55 * r, length: 1 + 1.2 * r, pitch: (long ? 0.89 : 1.12) * (1 - 0.15 * r) };
}

/** A trade: buys a fourth up, sells a fourth down; louder and a touch longer the bigger. */
export function tradeShape(usd: number, minUsd: number, buy: boolean): Shape {
  const r = sizeReach(usd, minUsd);
  return { gain: 0.4 + 0.6 * r, length: 1 + 0.5 * r, pitch: buy ? 1.335 : 0.749 };
}

/**
 * The gate for bursts. Sounds asked for within `batchMs` of each other wait
 * together; when the batch is let go, the biggest of them play, as many as the
 * last second leaves room for, and the rest are dropped. With no room left the
 * biggest still plays if it outweighs everything heard that second, so a large
 * hit late in a burst of small ones is not lost. A key heard once is
 * not heard again for a minute, so two panels on the same feed sound once.
 */
export class SoundGate<T> {
  private waiting: { item: T; weight: number }[] = [];
  private played: { at: number; weight: number }[] = [];
  private heard = new Map<string, number>();

  constructor(public perSecond: number, readonly batchMs = 60) {}

  /** Asks for a sound; false when its key was heard already. */
  offer(key: string, item: T, weight: number, now: number): boolean {
    if (this.heard.has(key)) return false;
    this.heard.set(key, now);
    if (this.heard.size > 4_000) for (const [k, t] of this.heard) if (now - t > 60_000) this.heard.delete(k);
    this.waiting.push({ item, weight });
    return true;
  }

  get pending(): boolean {
    return this.waiting.length > 0;
  }

  /** The batch let go: what plays now, biggest first. */
  take(now: number): T[] {
    this.played = this.played.filter((p) => now - p.at < 1_000);
    const room = Math.max(0, this.perSecond - this.played.length);
    const sorted = this.waiting.sort((a, b) => b.weight - a.weight);
    this.waiting = [];
    const top = sorted[0];
    const chosen = room > 0 ? sorted.slice(0, room) : top && this.played.every((p) => top.weight > p.weight) ? [top] : [];
    for (const c of chosen) this.played.push({ at: now, weight: c.weight });
    return chosen.map((c) => c.item);
  }
}
