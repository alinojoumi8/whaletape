/**
 * Which sounds play, kept in this browser: the few lines a panel needs to
 * know whether to load the synth (lib/sounds) at all.
 */
import { createSignal } from 'solid-js';
import { readJson, writePref } from './prefs';
import { readSoundPrefs, type SoundPrefs } from './sound-logic';

const KEY = 'sounds';

const [prefs, setPrefsSignal] = createSignal<SoundPrefs>(readSoundPrefs(readJson(KEY)));
export const soundPrefs = prefs;

/** One place's settings changed, the rest kept. */
export function setSoundPrefs(patch: Partial<SoundPrefs>): void {
  const next = { ...prefs(), ...patch };
  setPrefsSignal(next);
  writePref(KEY, JSON.stringify(next));
}
