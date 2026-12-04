/**
 * WhaleTape's mark over a live chart, bottom left of its price pane, where the
 * engine leaves it to the page (`set_page_mark`). Clicking opens About WhaleTape.
 * A PNG capture stamps the same mark in the same corner (`lib/capture-title`).
 */
import { setOverlay } from '../app/ui';
import { tl } from '../lib/i18n';

export function ChartMark(props: { x: number; y: number; paused: boolean }) {
  return (
    <button
      class="chart-mark"
      style={{ left: `${props.x}px`, top: `${props.y}px` }}
      aria-label={tl('About WhaleTape')}
      data-tip="WhaleTape · Open source on GitHub"
      onPointerDown={(e) => e.stopPropagation()}
      onClick={() => setOverlay({ kind: 'referrals' })}
    >
      <img class="wt-mark" src="/whaletape-mark.png" width="32" height="32" alt="" draggable={false} />
    </button>
  );
}
