/**
 * One drawing's settings, in the tabs TradingView puts them under. Every change
 * shows on the chart at once; Ok saves it, Cancel puts the drawing back.
 */
import { StyleMenu } from './StyleMenu';
import { createEffect, createSignal, For, type JSX, on, onCleanup, onMount, Show } from 'solid-js';
import type { DrawingPoint } from '../engine/protocol';
import type { Drawing } from '../lib/api';
import {
  isPosition,
  KIND_NAMES,
  parseLevels,
  parseProfileLine,
  rememberSize,
  resetDefaultStyle,
  saveDefaultStyle,
  serializeLevels,
  serializeProfileLine,
  VISIBILITY_UNITS,
  withHidden,
  type Dash,
  type Level,
  type ProfileLine,
} from '../lib/drawing-options';
import { defaultStyle, factoryStyle, visibleOn, type Style } from '../lib/drawing-style';
import { useDismiss } from '../lib/dismiss';
import { ColorField } from './ColorField';
import { PositionTicket } from './PositionTicket';
import { tl } from '../lib/i18n';
import { Tabs } from './controls';

export interface DrawingPatch {
  style: Style;
  label: string | null;
  points: DrawingPoint[];
}

type Tab = 'inputs' | 'style' | 'text' | 'coordinates' | 'visibility';

const LINE_KINDS = new Set(['trendline', 'ray', 'horizontal', 'vertical', 'cross', 'path', 'brush', 'arc', 'curve', 'dcurve', 'fibtime', 'fibcircles', 'fibfan', 'gannfan']);
/** What reads the bars: inputs of their own, as the indicators have. */
const PROFILE_KINDS = new Set(['vprofile', 'avprofile']);
const STUDY_KINDS = new Set(['avwap', 'vprofile', 'avprofile']);
/** Closed shapes: a border and a background, as a zone has. */
/** Marks drawn in one colour. */
const MARK_KINDS = new Set(['barspattern', 'marker', 'markup', 'markdown', 'pricelabel', 'pricenote', 'pin', 'flag']);
const SHAPE_KINDS = new Set(['rotrect', 'disk', 'ellipse', 'triangle', 'regression', 'flat', 'disjoint', 'pitchfork', 'schiff', 'mschiff', 'gannbox']);

export function DrawingSettings(props: {
  drawing: Drawing;
  /** Where the chart has it now: dragged there while the dialog is open. */
  points(): DrawingPoint[] | undefined;
  /** The instrument's price decimals: one tick is 10^-precision. */
  precision: number;
  onPreview(patch: DrawingPatch): void;
  /** Saves the drawing; resolves once the server has it. */
  onCommit(patch: DrawingPatch): Promise<void> | void;
  onCancel(): void;
}) {
  const kind = props.drawing.kind;
  const original: DrawingPatch = { style: { ...props.drawing.style }, label: props.drawing.label, points: props.drawing.points.map((p) => ({ ...p })) };
  // A position saved with no `sizeBy` keeps to its risk: its size is not the factory's margin.
  const [style, setStyleState] = createSignal<Style>({ ...factoryStyle(kind), ...(isPosition(kind) ? { sizeBy: 'risk' } : {}), ...original.style });
  const [label, setLabelState] = createSignal<string | null>(original.label);
  const [points, setPointsState] = createSignal<DrawingPoint[]>(original.points);
  const tabs: Tab[] = isPosition(kind) ? ['inputs', 'style', 'visibility'] : STUDY_KINDS.has(kind) ? ['inputs', 'style', 'coordinates', 'visibility'] : kind === 'text' ? ['style', 'coordinates', 'visibility'] : ['style', 'text', 'coordinates', 'visibility'];
  const [tab, setTab] = createSignal<Tab>(tabs[0]!);
  const [templateMenu, setTemplateMenu] = createSignal<true | null>(null);
  useDismiss(templateMenu, () => setTemplateMenu(null));

  const patch = (): DrawingPatch => ({ style: style(), label: label(), points: points() });
  const preview = () => props.onPreview(patch());
  const setStyle = (next: Style) => {
    setStyleState(next);
    preview();
  };
  const set = (key: string, value: string | number | boolean) => setStyle({ ...style(), [key]: value });
  /** What is this drawing's and no template's: the study pane it stands in. */
  const own = (): Style => (style().pane ? { pane: style().pane! } : {});
  const merge = (values: Style) => setStyle({ ...style(), ...values });
  const setLabel = (value: string) => {
    setLabelState(value.trim() === '' ? null : value);
    preview();
  };
  const setPrice = (i: number, price: number) => {
    if (!Number.isFinite(price)) return;
    setPointsState((list) => list.map((p, j) => (j === i ? { ...p, price } : p)));
    preview();
  };
  const setTime = (i: number, time: number) => {
    if (!Number.isFinite(time)) return;
    setPointsState((list) => list.map((p, j) => (j === i ? { ...p, time } : p)));
    preview();
  };
  const str = (key: string, fallback = ''): string => {
    const v = style()[key];
    return v === undefined ? fallback : String(v);
  };
  const num = (key: string, fallback: number): number => {
    const v = Number(style()[key]);
    return Number.isFinite(v) ? v : fallback;
  };
  const flag = (key: string, fallback = false): boolean => {
    const v = style()[key];
    return v === undefined ? fallback : v === true || v === 1 || v === '1' || v === 'true';
  };

  // Dragged on the chart meanwhile: a change of its own, saved at once, which Cancel leaves be. The
  // dialog takes the new prices, and the chart, handed back the saved drawing, keeps what the
  // dialog has changed so far.
  createEffect(
    on(
      () => props.points(),
      (now) => {
        if (!now || now === points()) return;
        if (JSON.stringify(now) !== JSON.stringify(points())) original.points = now.map((p) => ({ ...p }));
        setPointsState(now);
        preview();
      },
      { defer: true },
    ),
  );

  const cancel = () => {
    props.onPreview(original);
    props.onCancel();
  };
  // A position's journal side, saved once the drawing is: its trade follows the drawing.
  let saveJournal: (() => Promise<void>) | undefined;
  const ok = () => {
    if (isPosition(kind)) rememberSize(style());
    const after = saveJournal;
    void Promise.resolve(props.onCommit(patch()))
      .then(() => after?.())
      .catch(() => {});
  };

  // Drag the dialog by its header, kept inside the window.
  const [pos, setPos] = createSignal<{ x: number; y: number } | null>(null);
  let panel!: HTMLDivElement;
  const startDrag = (e: PointerEvent) => {
    if ((e.target as HTMLElement).closest('button')) return;
    const r = panel.getBoundingClientRect();
    const parent = panel.offsetParent?.getBoundingClientRect() ?? { left: 0, top: 0 };
    const dx = e.clientX - r.left;
    const dy = e.clientY - r.top;
    const move = (ev: PointerEvent) => setPos({ x: ev.clientX - dx - parent.left, y: Math.max(0, ev.clientY - dy - parent.top) });
    const up = () => {
      removeEventListener('pointermove', move);
      removeEventListener('pointerup', up);
    };
    addEventListener('pointermove', move);
    addEventListener('pointerup', up);
  };

  onMount(() => {
    // The dialog keeps the keyboard: a letter typed here must not open the symbol search.
    const onKey = (e: KeyboardEvent) => {
      e.stopPropagation();
      if (e.key === 'Escape') cancel();
      else if (e.key === 'Enter' && !(e.target instanceof HTMLTextAreaElement)) {
        // A field's change lands as it loses focus: first, or Enter saves what was there before the typing.
        if (e.target instanceof HTMLInputElement || e.target instanceof HTMLSelectElement) e.target.blur();
        ok();
      }
    };
    panel.addEventListener('keydown', onKey);
    onCleanup(() => panel.removeEventListener('keydown', onKey));
    queueMicrotask(() => panel.focus());
  });

  return (
    <div
      ref={panel}
      classList={{ dsettings: true, wide: isPosition(kind) }}
      tabIndex={-1}
      style={pos() ? { left: `${pos()!.x}px`, top: `${pos()!.y}px`, right: 'auto' } : {}}
      onContextMenu={(e) => e.stopPropagation()}
      onWheel={(e) => e.stopPropagation()}
    >
      <header onPointerDown={startDrag}>
        <span class="title">{KIND_NAMES[kind] ?? kind}</span>
        <span class="spacer" />
        <button class="x" data-tip="Cancel (esc)" onClick={cancel}>
          ✕
        </button>
      </header>
      <Tabs items={tabs.map((t) => ({ id: t, label: t[0]!.toUpperCase() + t.slice(1) }))} value={tab()} onChange={setTab} />

      <div class="dbody">
        <Show when={tab() === 'inputs' && kind === 'avwap'}>
          <VwapInputs str={str} num={num} set={set} />
        </Show>
        <Show when={tab() === 'inputs' && PROFILE_KINDS.has(kind)}>
          <ProfileInputs kind={kind} str={str} num={num} flag={flag} set={set} />
        </Show>
        <Show when={tab() === 'inputs' && isPosition(kind)}>
          <PositionTicket
            drawingId={props.drawing.id}
            kind={kind}
            style={style()}
            points={points()}
            precision={props.precision}
            set={set}
            merge={merge}
            setPrice={setPrice}
            num={num}
            str={str}
            register={(save) => (saveJournal = save)}
          />
        </Show>

        <Show when={tab() === 'style'}>
          <Show when={isPosition(kind)}>
            <Row label="Lines">
              <ColorField value={str('color', '#9598a1')} onChange={(v) => set('color', v)} />
            </Row>
            <Row label="Stop color">
              <ColorField value={str('stopLine', '#f2364566')} onChange={(v) => set('stopLine', v)} />
              <ColorField value={str('stopFill', '#f236451a')} onChange={(v) => set('stopFill', v)} title={tl('Stop background')} />
            </Row>
            <Row label="Target color">
              <ColorField value={str('profitLine', '#d1d4dc')} onChange={(v) => set('profitLine', v)} />
              <ColorField value={str('profitFill', '#d1d4dc1a')} onChange={(v) => set('profitFill', v)} title={tl('Target background')} />
            </Row>
            <Row label="Text">
              <ColorField value={str('textColor', '#ffffff')} onChange={(v) => set('textColor', v)} />
              <SizeSelect value={num('textSize', 11)} onChange={(v) => set('textSize', v)} />
            </Row>
            <Check label="Compact stats mode" checked={flag('compact')} onChange={(v) => set('compact', v)} />
            <Check label="Always show stats" checked={flag('alwaysStats')} onChange={(v) => set('alwaysStats', v)} />
          </Show>

          <Show when={kind === 'callout' || kind === 'signpost' || kind === 'comment'}>
            <Row label="Box">
              <ColorField value={str('color', '#2962ff')} onChange={(v) => set('color', v)} />
            </Row>
          </Show>
          <Show when={kind === 'text' || kind === 'callout' || kind === 'signpost' || kind === 'comment'}>
            <Row label="Text">
              <ColorField value={str('textColor', '#2962ff')} onChange={(v) => set('textColor', v)} />
              <SizeSelect value={num('textSize', 14)} onChange={(v) => set('textSize', v)} />
            </Row>
            <textarea class="dtext" rows={4} value={label() ?? ''} onInput={(e) => setLabel(e.currentTarget.value)} />
            <Row label="Background">
              <input type="checkbox" checked={str('textBg') !== ''} onChange={(e) => set('textBg', e.currentTarget.checked ? '#2962ff33' : '')} />
              <Show when={str('textBg') !== ''}>
                <ColorField value={str('textBg')} onChange={(v) => set('textBg', v)} />
              </Show>
            </Row>
          </Show>

          <Show when={kind === 'channel' || kind === 'fib' || kind === 'fibext'}>
            <LevelsEditor
              kind={kind}
              raw={style().levels}
              mainColor={str('color', kind === 'channel' ? '#2962ff' : '#787b86')}
              onMainColor={(c) => set('color', c)}
              onChange={(levels) => set('levels', serializeLevels(levels))}
            />
            <Show when={kind === 'fib' || kind === 'fibext'}>
              <Row label="Trend line">
                <LineField color={str('color', '#787b86')} width={num('width', 1)} dash={str('dash', 'solid') as Dash} set={set} />
              </Row>
              <Check label="Labels" checked={flag('levelLabels', true)} onChange={(v) => set('levelLabels', v)} />
            </Show>
            <Show when={kind === 'channel'}>
              <Row label="Lines">
                <LineField color={str('color', '#2962ff')} width={num('width', 1)} dash={str('dash', 'solid') as Dash} set={set} />
              </Row>
            </Show>
            <ExtendRow flag={flag} set={set} />
            <Row label="Background">
              <input type="checkbox" checked={flag('fillOn', true)} onChange={(e) => set('fillOn', e.currentTarget.checked)} />
              <ColorField value={str('fill', '#2962ff1f')} onChange={(v) => set('fill', v)} />
            </Row>
          </Show>

          <Show when={kind === 'rect'}>
            <Row label="Border">
              <LineField color={str('color', '#9c27b0')} width={num('width', 1)} dash={str('dash', 'solid') as Dash} set={set} />
            </Row>
            <Row label="Background">
              <input type="checkbox" checked={flag('fillOn', true)} onChange={(e) => set('fillOn', e.currentTarget.checked)} />
              <ColorField value={str('fill', '#9c27b033')} onChange={(v) => set('fill', v)} />
            </Row>
            <Check label="Middle line" checked={flag('middle')} onChange={(v) => set('middle', v)} />
            <ExtendRow flag={flag} set={set} />
          </Show>

          <Show when={kind === 'avwap'}>
            <Row label="VWAP">
              <LineField color={str('color', '#ff9800')} width={num('width', 1.5)} dash={str('dash', 'solid') as Dash} set={set} />
            </Row>
            <For each={parseLevels(style().bands, 'avwap')}>
              {(band, i) => (
                <Row label={`Bands #${i() + 1}`}>
                  <ColorField value={band.color} onChange={(c) => set('bands', serializeLevels(parseLevels(style().bands, 'avwap').map((b, j) => (j === i() ? { ...b, color: c } : b))))} />
                  <DashSelect value={band.dash} onChange={(d) => set('bands', serializeLevels(parseLevels(style().bands, 'avwap').map((b, j) => (j === i() ? { ...b, dash: d } : b))))} />
                </Row>
              )}
            </For>
            <Row label="Background">
              <input type="checkbox" checked={flag('fillOn', true)} onChange={(e) => set('fillOn', e.currentTarget.checked)} />
              <ColorField value={str('fill', '#4caf500f')} onChange={(v) => set('fill', v)} />
            </Row>
          </Show>
          <Show when={PROFILE_KINDS.has(kind)}>
            <ProfileStyle kind={kind} str={str} num={num} flag={flag} set={set} />
          </Show>

          <Show when={MARK_KINDS.has(kind)}>
            <Row label="Color">
              <ColorField value={str('color', kind === 'markup' ? '#26a69a' : kind === 'markdown' ? '#ef5350' : '#2962ff')} onChange={(v) => set('color', v)} />
            </Row>
          </Show>
          <Show when={SHAPE_KINDS.has(kind)}>
            <Row label="Border">
              <LineField color={str('color', '#9c27b0')} width={num('width', 1)} dash={str('dash', 'solid') as Dash} set={set} />
            </Row>
            <Row label="Background">
              <input type="checkbox" checked={flag('fillOn', true)} onChange={(e) => set('fillOn', e.currentTarget.checked)} />
              <ColorField value={str('fill', '#9c27b033')} onChange={(v) => set('fill', v)} />
            </Row>
          </Show>

          <Show when={kind === 'measure'}>
            <Row label="Color">
              <ColorField value={str('color', '#2962ff')} onChange={(v) => set('color', v)} />
              <ColorField value={str('fill', '#2962ff33')} onChange={(v) => set('fill', v)} title={tl('Background')} />
            </Row>
          </Show>

          <Show when={LINE_KINDS.has(kind)}>
            <Row label="Line">
              <LineField color={str('color', '#2962ff')} width={num('width', 1.5)} dash={str('dash', 'solid') as Dash} set={set} />
              <Show when={kind === 'trendline'}>
                <ArrowToggle title={tl('Left end')} on={flag('leftArrow')} left onChange={(v) => set('leftArrow', v)} />
              </Show>
              <Show when={kind === 'trendline' || kind === 'path'}>
                <ArrowToggle title={tl('Right end')} on={flag('rightArrow')} onChange={(v) => set('rightArrow', v)} />
              </Show>
            </Row>
            <Show when={kind === 'trendline'}>
              <ExtendRow flag={flag} set={set} />
              <Check label="Middle point" checked={flag('middle')} onChange={(v) => set('middle', v)} />
            </Show>
            <Show when={kind === 'trendline' || kind === 'ray' || kind === 'horizontal' || kind === 'cross'}>
              <Check label="Price labels" checked={flag('priceLabels')} onChange={(v) => set('priceLabels', v)} />
            </Show>
            <Show when={kind === 'trendline'}>
              <div class="dsection">{tl('Info')}</div>
              <Check label="Stats — price change, percent and bars" checked={flag('stats')} onChange={(v) => set('stats', v)} />
              <Check label="Angle" checked={flag('angle')} onChange={(v) => set('angle', v)} />
            </Show>
          </Show>
        </Show>

        <Show when={tab() === 'text'}>
          <Row label="Text">
            <ColorField value={str('textColor', str('color', '#2962ff'))} onChange={(v) => set('textColor', v)} />
            <SizeSelect value={num('textSize', 11)} onChange={(v) => set('textSize', v)} />
          </Row>
          <textarea class="dtext" rows={3} placeholder={tl('Add text')} value={label() ?? ''} onInput={(e) => setLabel(e.currentTarget.value)} />
        </Show>

        <Show when={tab() === 'coordinates'}>
          <For each={points()}>
            {(p, i) => (
              <Row label={`#${i() + 1}`}>
                <input class="dinput num" type="number" step="any" data-tip="Price" value={Number(p.price.toFixed(props.precision))} onChange={(e) => setPrice(i(), Number(e.currentTarget.value))} />
                <input
                  class="dinput"
                  type="datetime-local"
                  data-tip="Time, UTC"
                  value={new Date(p.time).toISOString().slice(0, 16)}
                  onChange={(e) => setTime(i(), Date.parse(`${e.currentTarget.value}:00Z`))}
                />
              </Row>
            )}
          </For>
          <p class="dnote">{tl('Times are UTC.')}</p>
        </Show>

        <Show when={tab() === 'visibility'}>
          <p class="dnote">{tl('Show this drawing on timeframes in:')}</p>
          <For each={VISIBILITY_UNITS}>
            {(u) => <Check label={tl(u.label)} checked={visibleOn(style(), `1${u.unit}`)} onChange={(v) => setStyle(withHidden(style(), u.unit, !v))} />}
          </For>
        </Show>
      </div>

      <footer>
        <div class="dtemplate">
          <button class="dbtn" onClick={() => setTemplateMenu((v) => (v ? null : true))} onPointerDown={(e) => e.stopPropagation()}>
            {tl('Template ▾')}
          </button>
          <Show when={templateMenu()}>
            <div class="menu up" onPointerDown={(e) => e.stopPropagation()}>
              <button
                onClick={() => {
                  const { pane: _, ...kept } = style();
                  saveDefaultStyle(kind, kept);
                  setTemplateMenu(null);
                }}
              >
                {tl('Save as default')}
              </button>
              <button
                onClick={() => {
                  setStyle({ ...defaultStyle(kind), hideOn: style().hideOn ?? '', ...own() });
                  setTemplateMenu(null);
                }}
              >
                {tl('Apply default')}
              </button>
              <button
                onClick={() => {
                  resetDefaultStyle(kind);
                  setStyle({ ...factoryStyle(kind), ...own() });
                  setTemplateMenu(null);
                }}
              >
                {tl('Reset to factory')}
              </button>
              <hr />
              <StyleMenu kind={kind} style={style()} onApply={(s) => setStyle({ ...style(), ...s })} onDone={() => setTemplateMenu(null)} />
            </div>
          </Show>
        </div>
        <span class="spacer" />
        <button class="dbtn" onClick={cancel}>
          {tl('Cancel')}
        </button>
        <button class="dbtn primary" onClick={ok}>
          {tl('Ok')}
        </button>
      </footer>
    </div>
  );
}

// ---------------------------------------------------------------- anchored VWAP and volume profiles

type Read = { str(key: string, fallback?: string): string; num(key: string, fallback: number): number; set(key: string, v: string | number | boolean): void };
type ReadFlags = Read & { flag(key: string, fallback?: boolean): boolean };

/** What of each bar a VWAP averages, numbered as the engine and the VWAP study read it. */
const SOURCES = ['(H + L + C)/3', 'Open', 'High', 'Low', 'Close', '(H + L)/2', '(O + H + L + C)/4', '(H + L + C + C)/4'];

function VwapInputs(props: Read) {
  const bands = () => parseLevels(props.str('bands') || undefined, 'avwap');
  const update = (i: number, patch: Partial<Level>) => props.set('bands', serializeLevels(bands().map((b, j) => (j === i ? { ...b, ...patch } : b))));
  return (
    <>
      <div class="dsection">{tl('Bands settings')}</div>
      <Row label="Bands calculation">
        <select class="dinput" value={props.str('bandMode', 'sd')} onChange={(e) => props.set('bandMode', e.currentTarget.value)}>
          <option value="sd">{tl('Standard deviation')}</option>
          <option value="pct">{tl('Percentage')}</option>
        </select>
      </Row>
      <For each={bands()}>
        {(band, i) => (
          <div class="drow">
            <label class="dcheck dlabel">
              <input type="checkbox" checked={band.on} onChange={(e) => update(i(), { on: e.currentTarget.checked })} />
              {tl('Bands multiplier')} #{i() + 1}
            </label>
            <div class="dctl">
              <input
                class="dinput narrow"
                type="number"
                step="any"
                min="0"
                value={band.value}
                onChange={(e) => {
                  const v = Number(e.currentTarget.value);
                  if (Number.isFinite(v) && v >= 0) update(i(), { value: v });
                }}
              />
            </div>
          </div>
        )}
      </For>
      <Row label="Source">
        <select class="dinput" value={props.str('source', '0')} onChange={(e) => props.set('source', Number(e.currentTarget.value))}>
          <For each={SOURCES}>{(s, i) => <option value={i()}>{s}</option>}</For>
        </select>
      </Row>
      <p class="dnote">{tl('Bands at standard deviations of price around the VWAP, or at a percent of it, as the VWAP indicator draws them.')}</p>
    </>
  );
}

function NumberField(props: { value: number; min: number; max: number; step?: number; onChange(v: number): void }) {
  return (
    <input
      class="dinput narrow"
      type="number"
      min={props.min}
      max={props.max}
      step={props.step ?? 1}
      value={props.value}
      onChange={(e) => {
        const v = Number(e.currentTarget.value);
        if (Number.isFinite(v)) props.onChange(Math.min(props.max, Math.max(props.min, v)));
        e.currentTarget.value = String(Math.min(props.max, Math.max(props.min, Number.isFinite(v) ? v : props.value)));
      }}
    />
  );
}

function ProfileInputs(props: ReadFlags & { kind: string }) {
  return (
    <>
      <Row label="Rows layout">
        <select class="dinput" value={props.str('rowsBy', 'rows')} onChange={(e) => props.set('rowsBy', e.currentTarget.value)}>
          <option value="rows">{tl('Number of rows')}</option>
          <option value="ticks">{tl('Ticks per row')}</option>
        </select>
      </Row>
      <Row label="Row size">
        <NumberField value={props.num('rows', 24)} min={1} max={1000} onChange={(v) => props.set('rows', Math.round(v))} />
      </Row>
      <p class="dnote">{tl('More rows make thinner bars, so low volume nodes stand out. Up to 1000.')}</p>
      <Row label="Volume">
        <select class="dinput" value={props.str('volume', 'updown')} onChange={(e) => props.set('volume', e.currentTarget.value)}>
          <option value="updown">{tl('Buy/Sell')}</option>
          <option value="total">{tl('Total')}</option>
          <option value="delta">{tl('Delta')}</option>
        </select>
      </Row>
      <p class="dnote">{tl('Buying and selling from the exchange’s taker flow; where it gives none, from where each bar closed in its range. Delta is the buying less the selling.')}</p>
      <Row label="Value area volume">
        <NumberField value={props.num('valueArea', 70)} min={1} max={100} onChange={(v) => props.set('valueArea', v)} />
      </Row>
      <Check label="Extend right" checked={props.flag('extendRight')} onChange={(v) => props.set('extendRight', v)} />
    </>
  );
}

function ProfileStyle(props: ReadFlags & { kind: string }) {
  const main = () => props.str('color', '#2962ff');
  const line = (key: string, fallback: ProfileLine) => parseProfileLine(props.str(key) || undefined, fallback);
  const lines: { key: string; label: string; fallback: () => ProfileLine }[] = [
    { key: 'vah', label: 'VAH', fallback: () => ({ on: false, color: main(), width: 1, dash: 'solid' }) },
    { key: 'val', label: 'VAL', fallback: () => ({ on: false, color: main(), width: 1, dash: 'solid' }) },
    { key: 'poc', label: 'POC', fallback: () => ({ on: true, color: main(), width: 1, dash: 'solid' }) },
    { key: 'devPoc', label: 'Developing POC', fallback: () => ({ on: false, color: main(), width: 1, dash: 'solid' }) },
    { key: 'devVa', label: 'Developing VA', fallback: () => ({ on: false, color: main(), width: 1, dash: 'solid' }) },
  ];
  const setLine = (key: string, fallback: ProfileLine, patch: Partial<ProfileLine>) => props.set(key, serializeProfileLine({ ...line(key, fallback), ...patch }));
  return (
    <>
      <Check label="Volume profile" checked={props.flag('profileOn', true)} onChange={(v) => props.set('profileOn', v)} />
      <Row label="Values">
        <input type="checkbox" checked={props.flag('values')} onChange={(e) => props.set('values', e.currentTarget.checked)} />
        <ColorField value={props.str('valuesColor', '#9598a1')} onChange={(v) => props.set('valuesColor', v)} />
      </Row>
      <Row label="Width (% of the box)">
        <NumberField value={props.num('profileWidth', 30)} min={1} max={100} onChange={(v) => props.set('profileWidth', v)} />
      </Row>
      <Row label="Placement">
        <select class="dinput narrow" value={props.str('placement', props.kind === 'avprofile' ? 'right' : 'left')} onChange={(e) => props.set('placement', e.currentTarget.value)}>
          <option value="left">{tl('Left')}</option>
          <option value="right">{tl('Right')}</option>
        </select>
      </Row>
      <Row label="Buy volume">
        <ColorField value={props.str('upColor', '#a4c5885a')} onChange={(v) => props.set('upColor', v)} />
      </Row>
      <Row label="Sell volume">
        <ColorField value={props.str('downColor', '#d971615a')} onChange={(v) => props.set('downColor', v)} />
      </Row>
      <Row label="Value area buy">
        <ColorField value={props.str('vaUpColor', '#a4c588be')} onChange={(v) => props.set('vaUpColor', v)} />
      </Row>
      <Row label="Value area sell">
        <ColorField value={props.str('vaDownColor', '#d97161be')} onChange={(v) => props.set('vaDownColor', v)} />
      </Row>
      <For each={lines}>
        {(l) => (
          <div class="drow">
            <label class="dcheck dlabel">
              <input type="checkbox" checked={line(l.key, l.fallback()).on} onChange={(e) => setLine(l.key, l.fallback(), { on: e.currentTarget.checked })} />
              {tl(l.label)}
            </label>
            <div class="dctl">
              <ColorField value={line(l.key, l.fallback()).color} onChange={(c) => setLine(l.key, l.fallback(), { color: c })} />
              <select class="dinput narrow" data-tip="Thickness" value={String(line(l.key, l.fallback()).width)} onChange={(e) => setLine(l.key, l.fallback(), { width: Number(e.currentTarget.value) })}>
                <For each={[1, 2, 3, 4]}>{(w) => <option value={w}>{w}{tl('px')}</option>}</For>
              </select>
              <DashSelect value={line(l.key, l.fallback()).dash} onChange={(d) => setLine(l.key, l.fallback(), { dash: d })} />
            </div>
          </div>
        )}
      </For>
      <Row label="Histogram box">
        <ColorField value={props.str('boxColor', `${main().slice(0, 7)}0e`)} onChange={(v) => props.set('boxColor', v)} />
      </Row>
      <Check label="Labels on price scale" checked={props.flag('scaleLabels', props.kind === 'avprofile')} onChange={(v) => props.set('scaleLabels', v)} />
    </>
  );
}

// ---------------------------------------------------------------- pieces

function Row(props: { label: string; children: JSX.Element }) {
  return (
    <div class="drow">
      <span class="dlabel">{tl(props.label)}</span>
      <div class="dctl">{props.children}</div>
    </div>
  );
}

function Check(props: { label: string; checked: boolean; onChange(v: boolean): void }) {
  return (
    <label class="dcheck">
      <input type="checkbox" checked={props.checked} onChange={(e) => props.onChange(e.currentTarget.checked)} />
      {tl(props.label)}
    </label>
  );
}

function SizeSelect(props: { value: number; onChange(v: number): void }) {
  return (
    <select class="dinput narrow" value={String(props.value)} onChange={(e) => props.onChange(Number(e.currentTarget.value))}>
      <For each={[8, 10, 11, 12, 14, 16, 20, 24, 28, 32, 40]}>{(s) => <option value={s}>{s}</option>}</For>
    </select>
  );
}

function ExtendRow(props: { flag(key: string, fallback?: boolean): boolean; set(key: string, v: boolean): void }) {
  const value = () => (props.flag('extendLeft') ? (props.flag('extendRight') ? 'both' : 'left') : props.flag('extendRight') ? 'right' : 'none');
  return (
    <Row label="Extend">
      <select
        class="dinput"
        value={value()}
        onChange={(e) => {
          const v = e.currentTarget.value;
          props.set('extendLeft', v === 'left' || v === 'both');
          props.set('extendRight', v === 'right' || v === 'both');
        }}
      >
        <option value="none">{tl('Don\'t extend')}</option>
        <option value="left">{tl('Extend left')}</option>
        <option value="right">{tl('Extend right')}</option>
        <option value="both">{tl('Extend both')}</option>
      </select>
    </Row>
  );
}

function ArrowToggle(props: { title: string; on: boolean; left?: boolean; onChange(v: boolean): void }) {
  return (
    <button class="dbtn icon" classList={{ on: props.on }} data-tip={`${props.title}: ${props.on ? 'arrow' : 'normal'}`} onClick={() => props.onChange(!props.on)}>
      {props.left ? (props.on ? '←—' : '○—') : props.on ? '—→' : '—○'}
    </button>
  );
}

function LineField(props: { color: string; width: number; dash: Dash; set(key: string, v: string | number): void }) {
  return (
    <>
      <ColorField value={props.color} onChange={(v) => props.set('color', v)} />
      <select class="dinput narrow" data-tip="Thickness" value={String(props.width)} onChange={(e) => props.set('width', Number(e.currentTarget.value))}>
        <For each={[1, 1.5, 2, 3, 4, 6, 8]}>{(w) => <option value={w}>{w}{tl('px')}</option>}</For>
      </select>
      <DashSelect value={props.dash} onChange={(v) => props.set('dash', v)} />
    </>
  );
}

function DashSelect(props: { value: Dash; onChange(v: Dash): void }) {
  return (
    <select class="dinput narrow" data-tip="Line style" value={props.value} onChange={(e) => props.onChange(e.currentTarget.value as Dash)}>
      <option value="solid">───</option>
      <option value="dashed">- - -</option>
      <option value="dotted">·····</option>
    </select>
  );
}

function LevelsEditor(props: { kind: string; raw: unknown; mainColor: string; onMainColor(c: string): void; onChange(levels: Level[]): void }) {
  const levels = () => parseLevels(props.raw, props.kind);
  const update = (i: number, patch: Partial<Level>) => props.onChange(levels().map((l, j) => (j === i ? { ...l, ...patch } : l)));
  // A channel's own two lines are always drawn.
  const fixed = (l: Level) => props.kind === 'channel' && (l.value === 0 || l.value === 1);
  return (
    <div class="dlevels">
      <For each={levels()}>
        {(l, i) => (
          <div class="dlevel" classList={{ off: !l.on && !fixed(l) }}>
            <span class="cb">
              <Show when={!fixed(l)}>
                <input type="checkbox" checked={l.on} onChange={(e) => update(i(), { on: e.currentTarget.checked })} />
              </Show>
            </span>
            <input
              class="dinput num"
              type="number"
              step="any"
              value={l.value}
              disabled={fixed(l)}
              onChange={(e) => {
                const v = Number(e.currentTarget.value);
                if (Number.isFinite(v)) update(i(), { value: v });
              }}
            />
            {/* A channel's own lines take the drawing's colour. */}
            <ColorField value={fixed(l) ? props.mainColor : l.color || props.mainColor} onChange={(c) => (fixed(l) ? props.onMainColor(c) : update(i(), { color: c }))} />
            <DashSelect value={l.dash} onChange={(d) => update(i(), { dash: d })} />
          </div>
        )}
      </For>
    </div>
  );
}
