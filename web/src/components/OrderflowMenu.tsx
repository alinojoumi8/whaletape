/**
 * Lazy toolbar popover for toggling synchronized microstructure sub-panes & price overlays
 * (LMF + Flowsurface parity).
 */
import { For } from 'solid-js';
import { useDismiss } from '../lib/dismiss';
import { ORDERFLOW_OVERLAY_IDS, ORDERFLOW_PANES, ORDERFLOW_SUBPANE_IDS, parseOfPanes, toggleOfPane, type OrderflowPaneId } from '../lib/microstructure';
import { patchPanel } from '../workspace/store';
import './orderflow-panes.css';

export default function OrderflowMenu(props: {
  panelId: string;
  ofPanes: string | undefined;
  anchor: { left: number; top: number };
  onClose(): void;
}) {
  useDismiss(() => true, () => props.onClose());
  const active = () => parseOfPanes(props.ofPanes);
  const toggle = (id: OrderflowPaneId) => patchPanel(props.panelId, { ofPanes: toggleOfPane(props.ofPanes, id) });

  const subpanes = ORDERFLOW_PANES.filter((p) => ORDERFLOW_SUBPANE_IDS.includes(p.id));
  const overlays = ORDERFLOW_PANES.filter((p) => ORDERFLOW_OVERLAY_IDS.includes(p.id));

  return (
    <div
      class="of-menu"
      style={{
        left: `${Math.max(8, Math.min(props.anchor.left, window.innerWidth - 280))}px`,
        top: `${Math.max(8, Math.min(props.anchor.top, window.innerHeight - 360))}px`,
      }}
      onPointerDown={(e) => e.stopPropagation()}
    >
      <div class="of-menu-head">Synchronized Sub-Panes</div>
      <For each={subpanes}>
        {(item) => {
          const on = () => active().includes(item.id);
          return (
            <button class="of-menu-item" classList={{ on: on() }} title={item.about} onClick={() => toggle(item.id)}>
              <span>{on() ? '✓ ' : ''}{item.name}</span>
              <span class="of-menu-where">{item.short}</span>
            </button>
          );
        }}
      </For>
      <div class="of-menu-head">Price Overlays</div>
      <For each={overlays}>
        {(item) => {
          const on = () => active().includes(item.id);
          return (
            <button class="of-menu-item" classList={{ on: on() }} title={item.about} onClick={() => toggle(item.id)}>
              <span>{on() ? '✓ ' : ''}{item.name}</span>
              <span class="of-menu-where">{item.short}</span>
            </button>
          );
        }}
      </For>
    </div>
  );
}
