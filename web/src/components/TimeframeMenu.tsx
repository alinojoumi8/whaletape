import { createSignal, For, Show } from 'solid-js';
import { Icon } from '../lib/icons';
import { allTimeframes, TIMEFRAMES, tfGroup, tfLabel, tfName } from '../lib/timeframes';
import { timeframeError, UNITS } from '../lib/timeframe-input';
import { customTimeframesOf, MAX_CUSTOM_TIMEFRAMES } from '../workspace/model';
import { doc, toggleFavoriteTimeframe, update } from '../workspace/store';
import { tl, tlf } from '../lib/i18n';

const BUILT_IN = new Map(TIMEFRAMES.map((t) => [t.value, t]));

/** A timeframe of the reader's own into every chart's menu, or out of it and the bar. */
function setCustomTimeframe(timeframe: string, on: boolean): void {
  update((d) => {
    d.customTimeframes = customTimeframesOf(on ? [...d.customTimeframes, timeframe] : d.customTimeframes.filter((tf) => tf !== timeframe));
    if (!on) d.timeframes = d.timeframes.filter((tf) => tf !== timeframe);
  });
}

/**
 * Every timeframe, built in and the reader's own, a column each of seconds, minutes,
 * hours, days, weeks and months, with a star to keep one in the chart's bar
 * and a row to add one of their own. Loaded the first time it opens.
 */
export function TimeframeMenu(props: { current: string; up: boolean; left: number; fit(el: HTMLElement): void; onPick(tf: string): void }) {
  const [count, setCount] = createSignal('');
  const [unit, setUnit] = createSignal('m');
  const [tried, setTried] = createSignal(false);
  const own = () => doc.customTimeframes;
  const all = () => allTimeframes(own());
  const value = () => `${Number(count())}${unit()}`;
  const error = () => {
    if (count().trim() === '') return tried() ? 'Type how many' : null;
    const why = timeframeError(Number(count()), unit());
    if (why) return why;
    if (all().includes(value())) return tlf('{0} is in the list', tfLabel(value()));
    return own().length >= MAX_CUSTOM_TIMEFRAMES ? tlf('Up to {0} custom timeframes', MAX_CUSTOM_TIMEFRAMES) : null;
  };
  const add = () => {
    setTried(true);
    if (count().trim() === '' || error()) return;
    const tf = value();
    setCustomTimeframe(tf, true);
    setCount('');
    setTried(false);
    props.onPick(tf);
  };
  return (
    <div class="menu tf-menu" classList={{ up: props.up }} ref={props.fit} style={props.up ? { left: `${props.left}px`, bottom: '40px' } : { left: `${props.left}px`, top: '25px' }} onPointerDown={(e) => e.stopPropagation()}>
      <For each={[0, 1, 2, 3, 4, 5]}>
        {(group) => (
          <div class="group">
            <For each={all().filter((tf) => tfGroup(tf) === group)}>
              {(tf) => {
                const favorite = () => doc.timeframes.includes(tf);
                const built = BUILT_IN.get(tf);
                return (
                  <span class="tf-pick" classList={{ own: !built }}>
                    <button
                      class="num"
                      classList={{ cur: tf === props.current }}
                      data-tip={!built ? tlf('{0} — custom', tfName(tf)) : tfGroup(tf) === 0 ? tlf('{0} — built from live trades', built.name) : built.live ? built.name : tlf('{0} — folded from shorter bars; closed bars only', built.name)}
                      onClick={() => props.onPick(tf)}
                    >
                      {tl(tfLabel(tf))}
                    </button>
                    {/* A favourite is a button in the chart's bar; the menu stays open to star more. */}
                    <button
                      class="fav"
                      classList={{ on: favorite() }}
                      aria-pressed={favorite()}
                      aria-label={tlf('Favourite: {0}', tfName(tf))}
                      data-tip={favorite() ? 'In the bar — click to take it out' : 'Add to the bar'}
                      onClick={() => toggleFavoriteTimeframe(tf)}
                    >
                      <Icon name="star" size={9} stroke={2} fill={favorite()} />
                    </button>
                    <Show when={!built}>
                      <button class="fav drop" aria-label={tlf('Remove {0}', tfName(tf))} data-tip="Remove from the list" onClick={() => setCustomTimeframe(tf, false)}>
                        <Icon name="close" size={8} stroke={2.4} />
                      </button>
                    </Show>
                  </span>
                );
              }}
            </For>
          </div>
        )}
      </For>
      <form
        class="group tf-add"
        onSubmit={(e) => {
          e.preventDefault();
          add();
        }}
      >
        <input class="num" type="number" inputmode="numeric" min="1" step="1" placeholder={tl('Custom')} aria-label={tl('How many')} value={count()} onInput={(e) => setCount(e.currentTarget.value)} />
        <select aria-label={tl('Unit')} value={unit()} onChange={(e) => setUnit(e.currentTarget.value)}>
          <For each={UNITS}>{(u) => <option value={u.unit}>{tl(u.name)}</option>}</For>
        </select>
        <button type="submit" class="add" data-tip="Add a custom timeframe to every chart's list">
          <Icon name="plus" size={10} stroke={2.4} />
          {tl('Add')}
        </button>
        <Show when={error()}>{(why) => <span class="why">{why()}</span>}</Show>
      </form>
    </div>
  );
}
