/** The price scale's own menu, on a right-click over it: reset, auto, upside down, which side, regular or logarithmic. */
import { tl } from '../lib/i18n';
import type { ChartPanelState } from '../workspace/model';

export default function ScaleMenu(props: { panel: ChartPanelState; auto: boolean; autoScale(): void; pick(patch: Partial<ChartPanelState>): void; close(): void }) {
  const pick = (patch: Partial<ChartPanelState>) => {
    props.pick(patch);
    props.close();
  };
  const fit = () => {
    if (!props.auto) props.autoScale();
    props.close();
  };
  return (
    <>
      <button
        onClick={() => {
          props.autoScale();
          props.close();
        }}
      >
        {tl('Reset price scale')}
        <span class="dim">Alt+R</span>
      </button>
      <hr />
      <button classList={{ cur: props.auto }} onClick={fit}>
        {tl('Auto')}
        <span class="dim">{props.auto ? '✓' : tl('fits the bars')}</span>
      </button>
      <button classList={{ cur: !!props.panel.invert }} onClick={() => pick({ invert: !props.panel.invert })}>
        {tl('Invert scale')}
        <span class="dim">{props.panel.invert ? '✓ ' : ''}Alt+I</span>
      </button>
      <hr />
      <button onClick={() => pick({ axisLeft: !props.panel.axisLeft || undefined })}>{props.panel.axisLeft ? tl('Move scale to right') : tl('Move scale to left')}</button>
      <hr />
      <button classList={{ cur: !props.panel.log }} onClick={() => pick({ log: false })}>
        {tl('Regular')}
        <span class="dim">{props.panel.log ? '' : '✓'}</span>
      </button>
      <button classList={{ cur: props.panel.log }} onClick={() => pick({ log: true })}>
        {tl('Logarithmic')}
        <span class="dim">{props.panel.log ? '✓' : ''}</span>
      </button>
    </>
  );
}
