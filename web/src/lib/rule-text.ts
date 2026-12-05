/**
 * The alert form's rows and the rule text they write (crates/core/src/rules.rs
 * reads it): `rsi:14/rsi crossing_down 30 & volume greater 2x20`. The rules
 * module is the judge of a rule; this only writes and splits it, and offers the
 * presets that fill the rows.
 */
import type { StudyMeta } from '../engine/protocol';
import { isTimeframe, tfMs } from './timeframes';

/**
 * The server weighs indicator and script alerts from this timeframe up
 * (rule_watch RULE_MIN_MS); shorter ones are weighed by each reader's own
 * browser, while a tradoor page is open.
 */
export const SERVER_MIN_MS = 15 * 60_000;

/** Whether an alert on this timeframe is weighed only while a tradoor page is open. */
export const pageOnly = (tf: string): boolean => isTimeframe(tf.trim()) && tfMs(tf.trim()) < SERVER_MIN_MS;

export const PAGE_ONLY_NOTE = 'Under 15m this alert is checked by this browser, not the server: it runs only while a tradoor tab is open, and stops when the last one closes.';

export type RuleOp =
  | 'crossing'
  | 'crossing_up'
  | 'crossing_down'
  | 'greater'
  | 'less'
  | 'entering'
  | 'exiting'
  | 'moving_up'
  | 'moving_down'
  | 'rising'
  | 'falling'
  | 'bull_div'
  | 'bear_div'
  | 'hidden_bull_div'
  | 'hidden_bear_div';

export const RULE_OPS: { value: RuleOp; label: string }[] = [
  { value: 'crossing', label: 'Crossing' },
  { value: 'crossing_up', label: 'Crossing Up' },
  { value: 'crossing_down', label: 'Crossing Down' },
  { value: 'greater', label: 'Greater Than' },
  { value: 'less', label: 'Less Than' },
  { value: 'entering', label: 'Entering Channel' },
  { value: 'exiting', label: 'Exiting Channel' },
  { value: 'moving_up', label: 'Moving Up %' },
  { value: 'moving_down', label: 'Moving Down %' },
  { value: 'rising', label: 'Rising' },
  { value: 'falling', label: 'Falling' },
  { value: 'bull_div', label: 'Bullish Divergence' },
  { value: 'bear_div', label: 'Bearish Divergence' },
  { value: 'hidden_bull_div', label: 'Hidden Bullish Divergence' },
  { value: 'hidden_bear_div', label: 'Hidden Bearish Divergence' },
];

/** What a crossing or a comparison is weighed against. */
export type Against = 'value' | 'line' | 'average';

/** One row as the form holds it: every field a string as typed, the op saying which are read. */
export interface RuleRow {
  /** A bar field (`close`) or a study's line (`rsi:14/rsi`). */
  left: string;
  op: RuleOp;
  against: Against;
  /** A comparison's number, or a move's percent. */
  value: string;
  /** The other line, for `against: 'line'`. */
  line: string;
  /** `times` × the average of `bars`; `bars` is also a move's window and a rise's count. */
  times: string;
  bars: string;
  /** A channel's bounds: numbers or lines. */
  lo: string;
  hi: string;
  /** A divergence's pivot sides and the most bars between two pivots. */
  pivotLeft: string;
  pivotRight: string;
  span: string;
}

export const isCompare = (op: RuleOp) => op === 'crossing' || op === 'crossing_up' || op === 'crossing_down' || op === 'greater' || op === 'less';
export const isChannel = (op: RuleOp) => op === 'entering' || op === 'exiting';
export const isMove = (op: RuleOp) => op === 'moving_up' || op === 'moving_down';
export const isRise = (op: RuleOp) => op === 'rising' || op === 'falling';
export const isDivergence = (op: RuleOp) => op.endsWith('_div');

export function newRow(left = 'close', op: RuleOp = 'crossing', patch: Partial<RuleRow> = {}): RuleRow {
  return { left, op, against: 'value', value: '', line: '', times: '2', bars: '20', lo: '30', hi: '70', pivotLeft: '5', pivotRight: '5', span: '60', ...patch };
}

const tidy = (s: string) => s.trim().replaceAll(',', '');

export function writeRow(r: RuleRow): string {
  const target = isCompare(r.op)
    ? r.against === 'line'
      ? r.line
      : r.against === 'average'
        ? `${tidy(r.times)}x${tidy(r.bars)}`
        : tidy(r.value)
    : isChannel(r.op)
      ? `${tidy(r.lo)}..${tidy(r.hi)}`
      : isMove(r.op)
        ? tidy(r.value)
        : isRise(r.op)
          ? tidy(r.bars)
          : `${tidy(r.pivotLeft)}:${tidy(r.pivotRight)}:${tidy(r.span)}`;
  return `${r.left} ${isMove(r.op) ? `${r.op}:${tidy(r.bars)}` : r.op} ${target}`;
}

/** Whether every field the row's condition reads is filled in. */
export function rowFilled(r: RuleRow): boolean {
  const set = (...v: string[]) => v.every((x) => x.trim() !== '');
  if (!set(r.left)) return false;
  if (isCompare(r.op)) return r.against === 'line' ? set(r.line) : r.against === 'average' ? set(r.times, r.bars) : set(r.value);
  if (isChannel(r.op)) return set(r.lo, r.hi);
  if (isMove(r.op)) return set(r.value, r.bars);
  if (isRise(r.op)) return set(r.bars);
  return set(r.pivotLeft, r.pivotRight, r.span);
}

export function writeRule(rows: RuleRow[], any: boolean): string {
  return rows.map(writeRow).join(any ? ' | ' : ' & ');
}

const NUMBER = /^-?\d+(\.\d+)?(e-?\d+)?$/i;

/** A rule's text back into rows, for editing it; null where it is not one this form writes. */
export function readRuleText(text: string): { rows: RuleRow[]; any: boolean } | null {
  const any = text.includes('|');
  const rows: RuleRow[] = [];
  for (const part of text.split(any ? '|' : '&')) {
    const [left, opToken, target, extra] = part.trim().split(/\s+/);
    if (!left || !opToken || target === undefined || extra !== undefined) return null;
    const [name, window] = opToken.split(':');
    const op = RULE_OPS.find((o) => o.value === name)?.value;
    if (!op) return null;
    const row = newRow(left, op);
    if (isCompare(op)) {
      const avg = /^([\d.]+)x(\d+)$/.exec(target);
      if (avg) Object.assign(row, { against: 'average', times: avg[1], bars: avg[2] });
      else if (NUMBER.test(target)) Object.assign(row, { against: 'value', value: target });
      else Object.assign(row, { against: 'line', line: target });
    } else if (isChannel(op)) {
      const [lo, hi] = target.split('..');
      Object.assign(row, { lo: lo ?? '', hi: hi ?? '' });
    } else if (isMove(op)) Object.assign(row, { value: target, bars: window ?? '' });
    else if (isRise(op)) row.bars = target;
    else {
      const [l, r, s] = target.split(':');
      Object.assign(row, { pivotLeft: l ?? '', pivotRight: r ?? '', span: s ?? '' });
    }
    rows.push(row);
  }
  return rows.length ? { rows, any: any && rows.length > 1 } : null;
}

/** A line a rule may read: its token and how the form names it. */
export interface RuleSource {
  value: string;
  label: string;
  /** The study it belongs to, null for a bar field. */
  study: string | null;
  /** One of the usual indicators, read though the chart does not draw it. */
  more?: boolean;
}

export const FIELDS: RuleSource[] = [
  { value: 'close', label: 'Close', study: null },
  { value: 'open', label: 'Open', study: null },
  { value: 'high', label: 'High', study: null },
  { value: 'low', label: 'Low', study: null },
  { value: 'volume', label: 'Volume', study: null },
  { value: 'quote', label: 'Quote Volume', study: null },
];

/** Studies whose lines are not the candles' alone, or that draw none: no rule reads them. */
const UNREAD = new Set(['formula', 'sessions', 'moon', 'vpvr', 'sessionvp', 'flow', 'oi']);

/** The lines of a chart's studies a rule may read. */
export function studySources(studies: StudyMeta[]): RuleSource[] {
  const out: RuleSource[] = [];
  for (const s of studies) {
    if (UNREAD.has(s.id.split(':')[0]!)) continue;
    for (const l of s.lines) {
      const key = l.id.startsWith(`${s.id}:`) ? l.id.slice(s.id.length + 1) : l.id;
      out.push({ value: `${s.id}/${key}`, label: s.lines.length === 1 ? s.label : `${s.label} · ${l.label}`, study: s.id });
    }
  }
  return out;
}

const NAMES: Record<string, string> = { ema: 'EMA', sma: 'SMA', rsi: 'RSI', vwap: 'VWAP', macd: 'MACD', bb: 'BB', stochrsi: 'Stoch RSI' };
const LINE_NAMES: Record<string, string> = { upper: 'Upper', basis: 'Basis', lower: 'Lower', macd: 'MACD', signal: 'Signal', histogram: 'Histogram', k: '%K', d: '%D' };

/** How the form names a study's line it has no chart label for: `ema:34/ema` is "EMA 34". */
export function sourceLabel(token: string): string {
  const [study = '', key = ''] = token.split('/');
  const [kind = '', ...params] = study.split(':');
  const name = NAMES[kind];
  if (!name || !key) return token;
  const head = [name, ...params].join(' ');
  return LINE_NAMES[key] ? `${head} · ${LINE_NAMES[key]}` : head;
}

/** The usual indicators at their usual settings, offered though the chart does not draw them. */
const MORE = ['ema:21/ema', 'sma:50/sma', 'vwap/vwap', 'rsi:14/rsi', 'macd:12:26:9/macd', 'macd:12:26:9/signal', 'macd:12:26:9/histogram', 'bb:20:2/upper', 'bb:20:2/basis', 'bb:20:2/lower', 'stochrsi:14:14:3:3/k', 'stochrsi:14:14:3:3/d'];

/** The usual indicators' lines the chart's own do not already give. */
export function moreSources(chart: RuleSource[]): RuleSource[] {
  return MORE.filter((t) => !chart.some((s) => s.value === t)).map((t) => ({ value: t, label: sourceLabel(t), study: t.split('/')[0]!, more: true }));
}

const LENGTHED = /^(ema|sma|rsi|bb):(\d+)/;

/** A line's length where a reader may type it (EMA, SMA, RSI, BB), else null. */
export const lengthOf = (token: string): string | null => LENGTHED.exec(token)?.[2] ?? null;

/** The line at another length: `ema:21/ema` at 34 is `ema:34/ema`. */
export const withLength = (token: string, n: string): string => token.replace(LENGTHED, (_, kind: string) => `${kind}:${n}`);

export interface RulePreset {
  label: string;
  rows: RuleRow[];
  any?: boolean;
}

const line = (sources: RuleSource[], study: string, key: string) => sources.find((s) => s.value === `${study}/${key}`)?.value;

/** Ready rows for the chart's studies, then for price and volume. */
export function presets(studies: StudyMeta[]): RulePreset[] {
  const sources = studySources(studies);
  const out: RulePreset[] = [];
  const averages: RuleSource[] = [];
  for (const s of studies) {
    const kind = s.id.split(':')[0]!;
    const name = s.label;
    if (kind === 'rsi' && line(sources, s.id, 'rsi')) {
      const rsi = `${s.id}/rsi`;
      out.push(
        { label: `${name} enters oversold (below 30)`, rows: [newRow(rsi, 'crossing_down', { value: '30' })] },
        { label: `${name} enters overbought (above 70)`, rows: [newRow(rsi, 'crossing_up', { value: '70' })] },
        { label: `${name} leaves oversold`, rows: [newRow(rsi, 'crossing_up', { value: '30' })] },
        { label: `${name} leaves overbought`, rows: [newRow(rsi, 'crossing_down', { value: '70' })] },
        { label: `${name} bullish divergence`, rows: [newRow(rsi, 'bull_div')] },
        { label: `${name} bearish divergence`, rows: [newRow(rsi, 'bear_div')] },
      );
    }
    if ((kind === 'ema' || kind === 'sma') && line(sources, s.id, kind)) {
      const avg = `${s.id}/${kind}`;
      averages.push({ value: avg, label: name, study: s.id });
      out.push({ label: `Price crosses above ${name}`, rows: [newRow('close', 'crossing_up', { against: 'line', line: avg })] }, { label: `Price crosses below ${name}`, rows: [newRow('close', 'crossing_down', { against: 'line', line: avg })] });
    }
    if (kind === 'macd' && line(sources, s.id, 'macd')) {
      out.push(
        { label: `${name}: MACD crosses above Signal`, rows: [newRow(`${s.id}/macd`, 'crossing_up', { against: 'line', line: `${s.id}/signal` })] },
        { label: `${name}: MACD crosses below Signal`, rows: [newRow(`${s.id}/macd`, 'crossing_down', { against: 'line', line: `${s.id}/signal` })] },
        { label: `${name}: Histogram turns positive`, rows: [newRow(`${s.id}/histogram`, 'crossing_up', { value: '0' })] },
        { label: `${name}: Histogram turns negative`, rows: [newRow(`${s.id}/histogram`, 'crossing_down', { value: '0' })] },
        { label: `${name} bullish divergence`, rows: [newRow(`${s.id}/histogram`, 'bull_div')] },
      );
    }
    if (kind === 'bb' && line(sources, s.id, 'upper')) {
      out.push(
        { label: `Close above ${name} upper`, rows: [newRow('close', 'crossing_up', { against: 'line', line: `${s.id}/upper` })] },
        { label: `Close below ${name} lower`, rows: [newRow('close', 'crossing_down', { against: 'line', line: `${s.id}/lower` })] },
        { label: `Close back inside ${name}`, rows: [newRow('close', 'entering', { lo: `${s.id}/lower`, hi: `${s.id}/upper` })] },
      );
    }
    if (kind === 'stochrsi' && line(sources, s.id, 'k')) {
      out.push(
        { label: `${name}: %K crosses above %D`, rows: [newRow(`${s.id}/k`, 'crossing_up', { against: 'line', line: `${s.id}/d` })] },
        { label: `${name}: %K crosses below %D`, rows: [newRow(`${s.id}/k`, 'crossing_down', { against: 'line', line: `${s.id}/d` })] },
        { label: `${name}: %K above 80`, rows: [newRow(`${s.id}/k`, 'crossing_up', { value: '80' })] },
        { label: `${name}: %K below 20`, rows: [newRow(`${s.id}/k`, 'crossing_down', { value: '20' })] },
      );
    }
  }
  // Every pair of averages on the chart, the shorter crossing the longer.
  const length = (s: RuleSource) => Number(s.value.split('/')[0]!.split(':')[1]) || 0;
  const sorted = [...averages].sort((a, b) => length(a) - length(b));
  for (let i = 0; i < sorted.length; i++) {
    for (let j = i + 1; j < sorted.length; j++) {
      const [fast, slow] = [sorted[i]!, sorted[j]!];
      out.push(
        { label: `${fast.label} crosses above ${slow.label}`, rows: [newRow(fast.value, 'crossing_up', { against: 'line', line: slow.value })] },
        { label: `${fast.label} crosses below ${slow.label}`, rows: [newRow(fast.value, 'crossing_down', { against: 'line', line: slow.value })] },
      );
    }
  }
  // The usual ones, though the chart draws none of them: what a reader asks for first.
  const against = (left: string, op: RuleOp, other: string) => [newRow(left, op, { against: 'line', line: other })];
  const usual: RulePreset[] = [
    { label: 'Price crosses above VWAP', rows: against('close', 'crossing_up', 'vwap/vwap') },
    { label: 'Price crosses below VWAP', rows: against('close', 'crossing_down', 'vwap/vwap') },
    { label: 'Price crosses above EMA 200', rows: against('close', 'crossing_up', 'ema:200/ema') },
    { label: 'Price crosses below EMA 200', rows: against('close', 'crossing_down', 'ema:200/ema') },
    { label: 'EMA 9 crosses above EMA 21', rows: against('ema:9/ema', 'crossing_up', 'ema:21/ema') },
    { label: 'EMA 9 crosses below EMA 21', rows: against('ema:9/ema', 'crossing_down', 'ema:21/ema') },
    { label: 'Golden cross (SMA 50 above SMA 200)', rows: against('sma:50/sma', 'crossing_up', 'sma:200/sma') },
    { label: 'Death cross (SMA 50 below SMA 200)', rows: against('sma:50/sma', 'crossing_down', 'sma:200/sma') },
    { label: 'MACD crosses above Signal', rows: against('macd:12:26:9/macd', 'crossing_up', 'macd:12:26:9/signal') },
    { label: 'MACD crosses below Signal', rows: against('macd:12:26:9/macd', 'crossing_down', 'macd:12:26:9/signal') },
    { label: 'RSI 14 enters oversold (below 30)', rows: [newRow('rsi:14/rsi', 'crossing_down', { value: '30' })] },
    { label: 'RSI 14 enters overbought (above 70)', rows: [newRow('rsi:14/rsi', 'crossing_up', { value: '70' })] },
    { label: 'Stoch RSI: %K crosses above %D', rows: against('stochrsi:14:14:3:3/k', 'crossing_up', 'stochrsi:14:14:3:3/d') },
    { label: 'Stoch RSI: %K crosses below %D', rows: against('stochrsi:14:14:3:3/k', 'crossing_down', 'stochrsi:14:14:3:3/d') },
  ];
  const have = new Set(out.map((p) => writeRule(p.rows, !!p.any)));
  for (const p of usual) if (!have.has(writeRule(p.rows, false))) out.push(p);
  out.push(
    { label: 'Volume spike (over 2× its 20-bar average)', rows: [newRow('volume', 'greater', { against: 'average', times: '2', bars: '20' })] },
    { label: 'Price up 5% within 12 bars', rows: [newRow('close', 'moving_up', { value: '5', bars: '12' })] },
    { label: 'Price down 5% within 12 bars', rows: [newRow('close', 'moving_down', { value: '5', bars: '12' })] },
  );
  return out;
}
