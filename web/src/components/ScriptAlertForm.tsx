/**
 * The alert form's Script mode: an alert on a Frost Script's alert(…) calls,
 * one of the scripts on the chart, with the settings it has there. The script's
 * text and settings are kept with the alert as they are when it is saved, so a
 * later edit of the script does not change an alert someone relies on.
 *
 * As the choice changes, the script is run over the market's last thousand bars
 * and the form says how often it would have fired (lib/script-check).
 */
import { createEffect, createMemo, createSignal, For, on, onCleanup, Show } from 'solid-js';
import type { AlertScript } from '../lib/api';
import { chartStudies } from '../lib/chart-studies';
import { formulaOf, isFormulaKind } from '../lib/formulas';
import { tl } from '../lib/i18n';
import type { ScriptCheck } from '../lib/script-check';
import { allTimeframes } from '../lib/timeframes';
import { PAGE_ONLY_NOTE, pageOnly } from '../lib/rule-text';
import { jumper, LookBack, MAX_MARKETS, watchlistChoices } from './RuleAlertForm';

export interface ScriptFormValue {
  script: AlertScript;
  timeframe: string;
  repeat: boolean;
  markets: string[] | null;
}

/** A script that tells: one with an alert(…) call. The server checks it properly. */
const tells = (source: string): boolean => /(^|[^\w.])alert\s*\(/m.test(source);

export function ScriptAlertForm(props: {
  market: string;
  chartId: string | null;
  timeframe: string;
  /** The edited alert's script. */
  script?: AlertScript | null;
  repeat?: boolean;
  markets?: string[] | null;
  onChange: (value: ScriptFormValue | null) => void;
}) {
  /** The chart's scripts with an alert(…), by their study id (`fx-id:settings`). */
  const offered = createMemo(() => {
    const list: { value: string; label: string; script: AlertScript }[] = [];
    if (props.script) list.push({ value: 'kept', label: `${props.script.name} (${tl('as saved')})`, script: props.script });
    for (const s of props.chartId ? chartStudies(props.chartId) : []) {
      const [kind, ...params] = s.id.split(':');
      if (!isFormulaKind(kind!)) continue;
      const f = formulaOf(kind!);
      if (!f || f.removed || !tells(f.source)) continue;
      list.push({ value: s.id, label: s.label, script: { name: f.name, source: f.source, inputs: params.map(Number) } });
    }
    return list;
  });
  const [chosen, setChosen] = createSignal(props.script ? 'kept' : '');
  const script = createMemo(() => offered().find((o) => o.value === chosen())?.script ?? offered()[0]?.script ?? null);
  const [timeframe, setTimeframe] = createSignal(props.timeframe);
  const [repeat, setRepeat] = createSignal(props.repeat ?? false);
  const choices = createMemo(() => {
    const list = watchlistChoices();
    if (props.markets) list.unshift({ value: 'kept', label: `Its ${props.markets.length} markets`, markets: props.markets });
    return list;
  });
  const [marketsChoice, setMarketsChoice] = createSignal(props.markets ? 'kept' : '');
  const markets = createMemo(() => choices().find((c) => c.value === marketsChoice())?.markets ?? null);
  const [look, setLook] = createSignal<{ result: ScriptCheck } | { error: string } | null>(null);

  createEffect(() => {
    const s = script();
    props.onChange(s ? { script: s, timeframe: timeframe().trim(), repeat: repeat(), markets: markets()?.slice(0, MAX_MARKETS) ?? null } : null);
  });

  // Run a moment after the last change, the answer to the latest change only.
  let asked = 0;
  createEffect(
    on([script, timeframe, () => props.market], ([s, tf, market]) => {
      const n = ++asked;
      if (!s) {
        setLook({ error: tl('Add a script with alert(condition, "Text") to this chart first.') });
        return;
      }
      const timer = setTimeout(() => {
        import('../lib/script-check')
          .then((m) => m.checkScript(s.source, s.inputs, market, tf.trim(), 1000))
          .then(
            (result) => n === asked && setLook({ result }),
            (e: unknown) => n === asked && setLook({ error: e instanceof Error ? e.message : String(e) }),
          );
      }, 350);
      onCleanup(() => clearTimeout(timer));
    }),
  );

  return (
    <div class="rl">
      <label>
        {tl('Script')}
        <select value={chosen() || (offered()[0]?.value ?? '')} onChange={(e) => setChosen(e.currentTarget.value)}>
          <For each={offered()}>{(o) => <option value={o.value}>{o.label}</option>}</For>
        </select>
      </label>
      <div class="rl-note">{tl('Told on a closed bar where one of its alert(…) calls holds, with what that call says. Kept as it is now: a later edit of the script does not change the alert.')}</div>
      <label>
        {tl('Timeframe')}
        <input list="sl-timeframes" value={timeframe()} onInput={(e) => setTimeframe(e.currentTarget.value)} />
        <datalist id="sl-timeframes">
          <For each={allTimeframes([])}>{(t) => <option value={t} />}</For>
        </datalist>
      </label>
      <Show when={pageOnly(timeframe())}>
        <div class="rl-note rl-page">{tl(PAGE_ONLY_NOTE)}</div>
      </Show>
      <label>
        {tl('Markets')}
        <select value={marketsChoice()} onChange={(e) => setMarketsChoice(e.currentTarget.value)}>
          <option value="">{tl('This market')}</option>
          <For each={choices()}>{(c) => <option value={c.value} selected={c.value === marketsChoice()}>{c.label}</option>}</For>
        </select>
      </label>
      <label>
        {tl('Trigger')}
        <select value={repeat() ? 'bar' : 'once'} onChange={(e) => setRepeat(e.currentTarget.value === 'bar')}>
          <option value="once">{tl('Only once')}</option>
          <option value="bar">{tl('Once per bar close')}</option>
        </select>
      </label>
      <LookBack look={look()} jump={jumper(() => props.chartId)} />
    </div>
  );
}
