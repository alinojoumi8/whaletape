/**
 * Alert rules weighed in the page, by a module of Rust of their own
 * (crates/rules-wasm): the rules and the studies they read, loaded only for a
 * reader with a rule alert or the alert form open, so no chart waits for them.
 * The bars are the chart worker's (`marketBars`): closed ones, any market, any
 * timeframe, from the history every chart reads.
 */
import rulesUrl from '../wasm/rules/rules.wasm?url';
import { call } from '../engine/client';

interface Rules {
  memory: WebAssembly.Memory;
  rl_alloc(len: number): number;
  rl_free(ptr: number, len: number): void;
  rl_check(rule: number, ruleLen: number, bars: number, n: number): number;
  rl_fired(): number;
  rl_text(which: number): number;
  rl_text_len(which: number): number;
}

let module: Promise<Rules> | null = null;
const loaded = (): Promise<Rules> =>
  (module ??= WebAssembly.instantiateStreaming(fetch(rulesUrl), {})
    .catch(async () => WebAssembly.instantiate(await (await fetch(rulesUrl)).arrayBuffer(), {}))
    .then((m) => m.instance.exports as unknown as Rules)
    .catch((e) => {
      module = null;
      throw e;
    }));

/** A rule read: as it is keyed, and what a reader is told it is. */
export interface RuleRead {
  text: string;
  title: string;
}

export interface RuleCheck extends RuleRead {
  /** Open times of the bars it fired on, oldest first. */
  fired: number[];
  /** The newest closed bar's open time and close, null with no bars. */
  closed: number | null;
  close: number | null;
  barMs: number;
  /** Bars weighed. */
  bars: number;
  /** The oldest bar weighed. */
  from: number | null;
}

type Columns = { time: Float64Array; open: Float64Array; high: Float64Array; low: Float64Array; close: Float64Array; volume: Float64Array; buy?: Float64Array };

const text = (x: Rules, which: number): string => new TextDecoder().decode(new Uint8Array(x.memory.buffer, x.rl_text(which), x.rl_text_len(which)));

/** The rule over the bars, whole, with no wait inside: two checks never mix. Thrown: why the rule does not read. */
function weigh(x: Rules, rule: string, bars: Columns): RuleRead & { fired: number[] } {
  const n = bars.time.length;
  const ruleBytes = new TextEncoder().encode(rule);
  const r = x.rl_alloc(ruleBytes.length);
  new Uint8Array(x.memory.buffer, r, ruleBytes.length).set(ruleBytes);
  const size = n * 7 * 8;
  const b = x.rl_alloc(size);
  const f = new Float64Array(x.memory.buffer, b, n * 7);
  const cols = [bars.time, bars.open, bars.high, bars.low, bars.close, bars.volume];
  cols.forEach((c, k) => f.set(c, k * n));
  if (bars.buy) f.set(bars.buy, 6 * n);
  else f.fill(-1, 6 * n);
  const count = x.rl_check(r, ruleBytes.length, b, n);
  x.rl_free(r, ruleBytes.length);
  x.rl_free(b, size);
  if (count < 0) throw new Error(text(x, 2));
  return { text: text(x, 0), title: text(x, 1), fired: [...new Float64Array(x.memory.buffer, x.rl_fired(), count)] };
}

const none: Columns = { time: new Float64Array(), open: new Float64Array(), high: new Float64Array(), low: new Float64Array(), close: new Float64Array(), volume: new Float64Array() };

/** Whether a rule reads, without bars: as it is keyed and its title. Thrown: why not. */
export async function readRule(rule: string): Promise<RuleRead> {
  const { text, title } = weigh(await loaded(), rule, none);
  return { text, title };
}

/** A rule over a market's last `bars` closed bars at a timeframe. */
export async function checkRule(rule: string, market: string, timeframe: string, bars = 1000): Promise<RuleCheck> {
  const [x, k] = await Promise.all([loaded(), call('marketBars', { market, timeframe, bars })]);
  const out = weigh(x, rule, k);
  const n = k.time.length;
  return { ...out, closed: n ? k.time[n - 1]! : null, close: n ? k.close[n - 1]! : null, barMs: k.barMs, bars: n, from: n ? k.time[0]! : null };
}
