/**
 * Ranked Multi-Exchange Spot-vs-Perp Flow Column panel (LMF `panes/cvd-pane.ts`).
 *
 * Shows live 1m/5m/15m/60m taker & Retail/Mid/Whale LED dot-lamp strips above
 * an aggregate ALL VENUES row and per-exchange Spot (blue) vs Perp (amber)
 * cumulative delta sparklines ranked by gross traded USD.
 */
import '../components/orderflow-panes.css';
import { createEffect, createMemo, createSignal, For, onCleanup, Show } from 'solid-js';
import { formatTurnover } from '../lib/format';
import { parseMarket } from '../lib/markets';
import { fetchVenueFlowSeries, type FlowDotRow, type VenueFlowRow, type VenueFlowSeriesResponse } from '../lib/microstructure';
import type { FlowColumnPanelState } from '../workspace/model';
import { marketOf, patchPanel } from '../workspace/store';

const WINDOWS = [
  { min: 15, label: '15m' },
  { min: 60, label: '1h' },
  { min: 240, label: '4h' },
  { min: 1440, label: '24h' },
] as const;

const SIDES = [
  { id: 'both', label: 'Both' },
  { id: 'spot', label: 'Spot' },
  { id: 'perp', label: 'Perp' },
] as const;

const POLL_MS = 10_000;
const LAMPS = 7;

function coinFromMarket(market: string): string {
  const sym = (parseMarket(market)?.symbol ?? market).toUpperCase();
  const base = sym.replace(/(USDT|USDC|USD|PERP|-USD|-USDT)$/, '');
  return /^[A-Z0-9]{1,16}$/.test(base) ? base : 'BTC';
}

function signedUsd(v: number): string {
  if (!Number.isFinite(v) || Math.abs(v) < 1) return '$0';
  return `${v < 0 ? '-' : '+'}$${formatTurnover(Math.abs(v))}`;
}

function DotStrip(props: { rows: readonly FlowDotRow[] }) {
  return (
    <Show when={props.rows.length > 0}>
      <div class="of-dots-strip">
        <For each={props.rows}>
          {(row) => {
            const total = () => row.buyUsd + row.sellUsd;
            const bull = () => row.buyShare >= 0.5;
            const lit = () => {
              if (total() <= 0) return 0;
              const strength = Math.abs(row.buyShare - 0.5) * 2;
              return Math.min(LAMPS, Math.max(1, Math.round(strength * LAMPS)));
            };
            const partial = () => row.recordedMins < row.windowMins;
            const tip = () =>
              `${row.label}: Buy $${formatTurnover(row.buyUsd)} · Sell $${formatTurnover(row.sellUsd)} (${Math.round(row.buyShare * 100)}% buy)${partial() ? ` · ${row.recordedMins}/${row.windowMins}m recorded` : ''}`;
            return (
              <span class="of-dot-group" data-tip={tip()}>
                <span class="of-dot-lbl">{row.label}</span>
                <span class="of-lamps">
                  <For each={Array.from({ length: LAMPS }, (_, i) => i)}>
                    {(i) => (
                      <span
                        class="of-lamp"
                        classList={{
                          bull: i < lit() && bull(),
                          bear: i < lit() && !bull(),
                          dim: partial() && i < lit(),
                        }}
                      />
                    )}
                  </For>
                </span>
              </span>
            );
          }}
        </For>
      </div>
    </Show>
  );
}

function Sparkline(props: { row: VenueFlowRow; side: 'both' | 'spot' | 'perp' }) {
  const geom = createMemo(() => {
    const pts = props.row.points;
    if (pts.length < 2) return null;
    const showSpot = props.side !== 'perp' && props.row.hasSpot;
    const showPerp = props.side !== 'spot' && props.row.hasPerp;
    if (!showSpot && !showPerp) return null;
    let lo = 0;
    let hi = 0;
    for (const p of pts) {
      if (showSpot) {
        if (p.spotCvd < lo) lo = p.spotCvd;
        if (p.spotCvd > hi) hi = p.spotCvd;
      }
      if (showPerp) {
        if (p.perpCvd < lo) lo = p.perpCvd;
        if (p.perpCvd > hi) hi = p.perpCvd;
      }
    }
    const span = hi - lo || 1;
    const W = 180;
    const H = 36;
    const pad = 3;
    const toX = (i: number) => (i / (pts.length - 1)) * W;
    const toY = (v: number) => pad + (1 - (v - lo) / span) * (H - pad * 2);
    const build = (pick: (p: { spotCvd: number; perpCvd: number }) => number) =>
      pts.map((p, i) => `${i === 0 ? 'M' : 'L'}${toX(i).toFixed(1)},${toY(pick(p)).toFixed(1)}`).join(' ');
    const last = pts[pts.length - 1]!;
    return {
      zeroY: toY(0),
      spotPath: showSpot ? build((p) => p.spotCvd) : '',
      perpPath: showPerp ? build((p) => p.perpCvd) : '',
      spotLastY: showSpot ? toY(last.spotCvd) : null,
      perpLastY: showPerp ? toY(last.perpCvd) : null,
    };
  });

  return (
    <Show when={geom()} fallback={<div class="fcol-spark" />}>
      {(g) => (
        <svg class="fcol-spark" viewBox="0 0 180 36" preserveAspectRatio="none">
          <line x1="0" x2="180" y1={g().zeroY} y2={g().zeroY} stroke="currentColor" stroke-opacity="0.18" stroke-dasharray="2,2" />
          <Show when={g().spotPath}>
            <path d={g().spotPath} fill="none" stroke="#38bdf8" stroke-width="1.5" />
          </Show>
          <Show when={g().perpPath}>
            <path d={g().perpPath} fill="none" stroke="#f59e0b" stroke-width="1.5" />
          </Show>
          <Show when={g().spotLastY !== null}>
            <circle cx="178" cy={g().spotLastY!} r="2.2" fill="#38bdf8" />
          </Show>
          <Show when={g().perpLastY !== null}>
            <circle cx="178" cy={g().perpLastY!} r="2.2" fill="#f59e0b" />
          </Show>
        </svg>
      )}
    </Show>
  );
}

export function FlowColumnPanel(props: { panel: FlowColumnPanelState }) {
  const [data, setData] = createSignal<VenueFlowSeriesResponse | null>(null);
  const [loading, setLoading] = createSignal(true);
  const [err, setErr] = createSignal<string | null>(null);

  const coin = () => coinFromMarket(marketOf(props.panel));
  const windowMin = () => props.panel.windowMin ?? 60;
  const side = (): 'both' | 'spot' | 'perp' => props.panel.side ?? 'both';

  createEffect(() => {
    const c = coin();
    const w = windowMin();
    let cancelled = false;
    let seq = 0;

    const load = async () => {
      const id = ++seq;
      try {
        const next = await fetchVenueFlowSeries(c, w);
        if (cancelled || id !== seq) return;
        setData(next);
        setErr(null);
      } catch (e) {
        if (!cancelled && id === seq) setErr(e instanceof Error ? e.message : 'Failed to load flow');
      } finally {
        if (!cancelled && id === seq) setLoading(false);
      }
    };

    setLoading(true);
    void load();
    const timer = setInterval(() => void load(), POLL_MS);
    onCleanup(() => {
      cancelled = true;
      clearInterval(timer);
    });
  });

  const rows = createMemo(() => {
    const d = data();
    if (!d) return [];
    const s = side();
    return d.venues.filter((v) => (s === 'spot' ? v.hasSpot : s === 'perp' ? v.hasPerp : v.hasSpot || v.hasPerp));
  });

  return (
    <div class="fcol-panel">
      <div class="fcol-head">
        <strong>{coin()}</strong>
        <span style={{ color: 'var(--dim)' }}>Spot vs Perp CVD</span>
        <span style={{ 'margin-left': 'auto', display: 'inline-flex', gap: '3px' }}>
          <For each={SIDES}>
            {(s) => (
              <button
                type="button"
                class="of-pill"
                classList={{ on: side() === s.id }}
                onClick={() => patchPanel(props.panel.id, { side: s.id })}
              >
                {s.label}
              </button>
            )}
          </For>
        </span>
        <span style={{ display: 'inline-flex', gap: '3px' }}>
          <For each={WINDOWS}>
            {(w) => (
              <button
                type="button"
                class="of-pill"
                classList={{ on: windowMin() === w.min }}
                onClick={() => patchPanel(props.panel.id, { windowMin: w.min })}
              >
                {w.label}
              </button>
            )}
          </For>
        </span>
      </div>

      <Show when={data()}>
        {(d) => (
          <>
            <DotStrip rows={d().dotRows} />
            <DotStrip rows={d().sizeDots} />
          </>
        )}
      </Show>

      <div class="fcol-list">
        <Show when={data()?.aggregate}>
          {(agg) => (
            <div class="fcol-row agg">
              <div class="fcol-meta">
                <div class="fcol-name">
                  <span>ALL VENUES</span>
                </div>
                <div class="fcol-vals">
                  <Show when={side() !== 'perp' && agg().hasSpot}>
                    <span class="fcol-spot">S {signedUsd(agg().spotNetUsd)}</span>
                  </Show>
                  <Show when={side() !== 'spot' && agg().hasPerp}>
                    <span class="fcol-perp">P {signedUsd(agg().perpNetUsd)}</span>
                  </Show>
                </div>
              </div>
              <Sparkline row={agg()} side={side()} />
            </div>
          )}
        </Show>

        <For each={rows()}>
          {(row) => (
            <div class="fcol-row">
              <div class="fcol-meta">
                <div class="fcol-name" data-tip={`${row.label} · Gross $${formatTurnover(row.grossUsd)}`}>
                  <span>{row.label}</span>
                  <Show when={row.stale5m}>
                    <span class="fcol-stale" data-tip="No whale/taker orders recorded in the last 5 minutes">
                      !5m
                    </span>
                  </Show>
                </div>
                <div class="fcol-vals">
                  <Show when={side() !== 'perp' && row.hasSpot}>
                    <span class="fcol-spot">S {signedUsd(row.spotNetUsd)}</span>
                  </Show>
                  <Show when={side() !== 'spot' && row.hasPerp}>
                    <span class="fcol-perp">P {signedUsd(row.perpNetUsd)}</span>
                  </Show>
                </div>
              </div>
              <Sparkline row={row} side={side()} />
            </div>
          )}
        </For>

        <Show when={!loading() && rows().length === 0}>
          <div style={{ padding: '20px 10px', color: 'var(--dim)', 'text-align': 'center' }}>
            {err() ?? `Waiting for ${coin()} venue flow…`}
          </div>
        </Show>
      </div>
    </div>
  );
}

export default FlowColumnPanel;
