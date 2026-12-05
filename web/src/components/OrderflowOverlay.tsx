/**
 * Lazy price-pane SVG overlay synced frame-for-frame to `ChartPanel`'s linear/log scale:
 *   - `depthbands`: LMF-style cumulative resting book envelopes ($10M / $50M / $100M scaled)
 *   - `absprofile`: LMF-style right-edge Absorption (buy/sell) & Forced Liquidation (long/short) price profiles
 *   - `oiprofile`:  LMF-style right-edge OI-by-Price profile (OI opened vs OI closed)
 *   - `liqlevels`:  LMF-style standing Long/Short liquidation cluster map (±25% around mark) + cumulative curves
 */
import { createEffect, createMemo, createSignal, For, onCleanup, Show } from 'solid-js';
import { formatTurnover } from '../lib/format';
import { coinFromMarket } from '../lib/long-short';
import {
  fetchDepthSeries,
  fetchLiqLevels,
  fetchPriceProfiles,
  projectTimeX,
  stepForTimeframe,
  type DepthSeriesResponse,
  type LiqLevelsResponse,
  type OrderflowPaneId,
  type PriceProfilesResponse,
  type SyncRange,
} from '../lib/microstructure';
import { priceToY } from '../lib/whale-detector';
import './orderflow-panes.css';

export interface OrderflowOverlayProps {
  market: string;
  timeframe: string;
  range: SyncRange | null;
  plot: { left: number; right: number; top: number; bottom: number; axisLeft: boolean };
  overlays: readonly OrderflowPaneId[];
}

const REFRESH_MS = 20_000;

export default function OrderflowOverlay(props: OrderflowOverlayProps) {
  const coin = createMemo(() => coinFromMarket(props.market) ?? 'BTC');
  const stepMs = createMemo(() => stepForTimeframe(props.timeframe));
  const showBands = () => props.overlays.includes('depthbands');
  const showProfiles = () => props.overlays.includes('absprofile');
  const showOiProfile = () => props.overlays.includes('oiprofile');
  const showLiqLevels = () => props.overlays.includes('liqlevels');

  const [depth, setDepth] = createSignal<DepthSeriesResponse | null>(null);
  const [profiles, setProfiles] = createSignal<PriceProfilesResponse | null>(null);
  const [liqMap, setLiqMap] = createSignal<LiqLevelsResponse | null>(null);

  createEffect(() => {
    if (!showBands()) return setDepth(null);
    const c = coin();
    const step = stepMs();
    const r = props.range;
    let alive = true;
    let ac: AbortController | null = null;
    const load = () => {
      ac?.abort();
      ac = new AbortController();
      void fetchDepthSeries(c, step, r?.from, r?.to, ac.signal)
        .then((res) => alive && setDepth(res))
        .catch(() => {});
    };
    load();
    const t = setInterval(load, REFRESH_MS);
    onCleanup(() => {
      alive = false;
      clearInterval(t);
      ac?.abort();
    });
  });

  createEffect(() => {
    if (!showProfiles() && !showOiProfile()) return setProfiles(null);
    const c = coin();
    const r = props.range;
    if (!r || !(r.to > r.from)) return;
    let alive = true;
    let ac: AbortController | null = null;
    const load = () => {
      ac?.abort();
      ac = new AbortController();
      void fetchPriceProfiles(c, r.from, r.to, 60, ac.signal)
        .then((res) => alive && setProfiles(res))
        .catch(() => {});
    };
    const debounce = setTimeout(load, 250);
    const poll = setInterval(load, 30_000);
    onCleanup(() => {
      alive = false;
      clearTimeout(debounce);
      clearInterval(poll);
      ac?.abort();
    });
  });

  createEffect(() => {
    if (!showLiqLevels()) return setLiqMap(null);
    const c = coin();
    const mark = props.range?.p500;
    let alive = true;
    let ac: AbortController | null = null;
    const load = () => {
      ac?.abort();
      ac = new AbortController();
      void fetchLiqLevels(c, mark, 25, 80, ac.signal)
        .then((res) => alive && setLiqMap(res))
        .catch(() => {});
    };
    load();
    const poll = setInterval(load, 20_000);
    onCleanup(() => {
      alive = false;
      clearInterval(poll);
      ac?.abort();
    });
  });

  const pw = () => Math.max(0, props.plot.right - props.plot.left);
  const ph = () => Math.max(0, props.plot.bottom - props.plot.top);

  const yAt = (price: number): number | null => {
    const r = props.range;
    if (!r || r.p0 === undefined || r.p500 === undefined || r.p1000 === undefined) return null;
    const y = priceToY(price, r.p0, r.p500, r.p1000);
    if (y === null || !Number.isFinite(y)) return null;
    return y - props.plot.top;
  };

  // Build SVG polylines + shaded polygons for the 3 cumulative-depth envelopes.
  const bandShapes = createMemo(() => {
    const d = depth();
    const r = props.range;
    if (!showBands() || !d || !r || !(r.to > r.from) || pw() <= 20 || ph() <= 20) return [];
    const pts = d.points.filter((p) => p.t >= r.from - d.stepMs && p.t <= r.to + d.stepMs);
    if (pts.length < 2) return [];
    const out: { idx: number; label: string; askPath: string; bidPath: string; areaPath: string; lastAskY: number | null; lastBidY: number | null }[] = [];
    for (let idx = 0; idx < 3; idx++) {
      const asks: [number, number][] = [];
      const bids: [number, number][] = [];
      for (const p of pts) {
        const x = projectTimeX(p.t, r.from, r.to, pw());
        const [bp, ap] = p.envelopes[idx]!;
        if (ap > 0) {
          const y = yAt(ap);
          if (y !== null) asks.push([x, y]);
        }
        if (bp > 0) {
          const y = yAt(bp);
          if (y !== null) bids.push([x, y]);
        }
      }
      if (asks.length < 2 && bids.length < 2) continue;
      const toLine = (arr: [number, number][]) => arr.map(([x, y], i) => `${i === 0 ? 'M' : 'L'}${x.toFixed(1)},${y.toFixed(1)}`).join(' ');
      const areaPath =
        asks.length >= 2 && bids.length >= 2
          ? `${toLine(asks)} ${bids.slice().reverse().map(([x, y]) => `L${x.toFixed(1)},${y.toFixed(1)}`).join(' ')} Z`
          : '';
      out.push({
        idx,
        label: `$${formatTurnover(d.envelopeUsd[idx]!)}`,
        askPath: toLine(asks),
        bidPath: toLine(bids),
        areaPath,
        lastAskY: asks.length ? asks[asks.length - 1]![1] : null,
        lastBidY: bids.length ? bids[bids.length - 1]![1] : null,
      });
    }
    return out;
  });

  // Build right-edge horizontal bar profiles for Absorption, Liquidations, and OI-by-Price.
  const profileBars = createMemo(() => {
    const pr = profiles();
    if ((!showProfiles() && !showOiProfile()) || !pr || pw() <= 80 || ph() <= 20) return { abs: [], liq: [], oi: [] };
    const colW = Math.min(68, Math.max(26, pw() * 0.075));
    const mapBars = (bins: readonly { price: number; buyUsd: number; sellUsd: number }[], rightEdge: number) => {
      let maxTot = 1;
      for (const b of bins) maxTot = Math.max(maxTot, b.buyUsd + b.sellUsd);
      return bins
        .map((b) => {
          const y = yAt(b.price);
          if (y === null || y < -8 || y > ph() + 8) return null;
          const tot = b.buyUsd + b.sellUsd;
          const w = Math.max(2, (tot / maxTot) * colW);
          const buyW = tot > 0 ? (b.buyUsd / tot) * w : 0;
          const sellW = w - buyW;
          return { y, buyX: rightEdge - w, buyW, sellX: rightEdge - sellW, sellW, total: tot };
        })
        .filter((x): x is NonNullable<typeof x> => x !== null);
    };
    const absEdge = pw() - 2;
    const liqEdge = showProfiles() ? absEdge - colW - 6 : absEdge;
    const oiEdge = showProfiles() ? liqEdge - colW - 6 : absEdge;
    return {
      abs: showProfiles() ? mapBars(pr.absorption, absEdge) : [],
      liq: showProfiles() ? mapBars(pr.liquidations, liqEdge) : [],
      oi: showOiProfile() ? mapBars(pr.oi ?? [], oiEdge) : [],
    };
  });

  // Standing Liquidation Cluster Map (±25% around mark) + cumulative liquidation curves.
  const liqShapes = createMemo(() => {
    const lm = liqMap();
    if (!showLiqLevels() || !lm || lm.bins.length === 0 || pw() <= 80 || ph() <= 20) return { bars: [], longCurve: '', shortCurve: '' };
    const colW = Math.min(96, Math.max(36, pw() * 0.11));
    const rightEdge = pw() - 2;
    let maxBar = 1;
    let maxCum = 1;
    for (const b of lm.bins) {
      maxBar = Math.max(maxBar, b.longLiqUsd, b.shortLiqUsd);
      maxCum = Math.max(maxCum, b.cumLongUsd, b.cumShortUsd);
    }
    const bars: { y: number; w: number; x: number; isLong: boolean; hl: boolean }[] = [];
    const lPts: [number, number][] = [];
    const sPts: [number, number][] = [];
    for (const b of lm.bins) {
      const y = yAt(b.price);
      if (y === null || y < -8 || y > ph() + 8) continue;
      if (b.longLiqUsd > 0) {
        const w = Math.max(2, (b.longLiqUsd / maxBar) * colW);
        bars.push({ y, w, x: rightEdge - w, isLong: true, hl: b.hlTrackedUsd > 0 });
      }
      if (b.shortLiqUsd > 0) {
        const w = Math.max(2, (b.shortLiqUsd / maxBar) * colW);
        bars.push({ y, w, x: rightEdge - w, isLong: false, hl: b.hlTrackedUsd > 0 });
      }
      if (b.cumLongUsd > 0) lPts.push([rightEdge - (b.cumLongUsd / maxCum) * colW, y]);
      if (b.cumShortUsd > 0) sPts.push([rightEdge - (b.cumShortUsd / maxCum) * colW, y]);
    }
    const toPath = (pts: [number, number][]) => pts.map(([x, y], i) => `${i === 0 ? 'M' : 'L'}${x.toFixed(1)},${y.toFixed(1)}`).join(' ');
    return { bars, longCurve: lPts.length >= 2 ? toPath(lPts) : '', shortCurve: sPts.length >= 2 ? toPath(sPts) : '' };
  });

  return (
    <Show when={(showBands() || showProfiles() || showOiProfile() || showLiqLevels()) && pw() > 40 && ph() > 20}>
      <div
        class="of-overlay"
        style={{
          left: `${props.plot.left}px`,
          top: `${props.plot.top}px`,
          width: `${pw()}px`,
          height: `${ph()}px`,
        }}
      >
        <svg class="of-overlay-svg" width={pw()} height={ph()} viewBox={`0 0 ${pw()} ${ph()}`}>
          {/* Depth Bands envelopes */}
          <For each={bandShapes()}>
            {(b) => {
              const opacities = [0.06, 0.04, 0.025];
              const strokeOp = [0.65, 0.45, 0.28];
              return (
                <>
                  <Show when={b.areaPath}>
                    <path d={b.areaPath} fill={`rgba(148, 163, 184, ${opacities[b.idx]})`} />
                  </Show>
                  <Show when={b.askPath}>
                    <path d={b.askPath} fill="none" stroke="var(--bear)" stroke-opacity={strokeOp[b.idx]} stroke-width={b.idx === 0 ? 1.3 : 1} stroke-dasharray={b.idx === 0 ? undefined : '4 3'} />
                  </Show>
                  <Show when={b.bidPath}>
                    <path d={b.bidPath} fill="none" stroke="var(--bull)" stroke-opacity={strokeOp[b.idx]} stroke-width={b.idx === 0 ? 1.3 : 1} stroke-dasharray={b.idx === 0 ? undefined : '4 3'} />
                  </Show>
                  <Show when={b.lastAskY !== null && b.lastAskY! > 10 && b.lastAskY! < ph() - 10}>
                    <text x={pw() - 4} y={b.lastAskY! - 3} text-anchor="end" fill="var(--bear)" fill-opacity="0.8" font-size="9" font-family="var(--font)">
                      Ask {b.label}
                    </text>
                  </Show>
                  <Show when={b.lastBidY !== null && b.lastBidY! > 10 && b.lastBidY! < ph() - 10}>
                    <text x={pw() - 4} y={b.lastBidY! + 10} text-anchor="end" fill="var(--bull)" fill-opacity="0.8" font-size="9" font-family="var(--font)">
                      Bid {b.label}
                    </text>
                  </Show>
                </>
              );
            }}
          </For>

          {/* Right-edge Absorption profile (outermost right) */}
          <For each={profileBars().abs}>
            {(bar) => (
              <>
                <Show when={bar.buyW > 0.5}>
                  <rect x={bar.buyX} y={bar.y - 2.5} width={bar.buyW} height={5} fill="var(--bull)" fill-opacity="0.45" />
                </Show>
                <Show when={bar.sellW > 0.5}>
                  <rect x={bar.sellX} y={bar.y - 2.5} width={bar.sellW} height={5} fill="var(--bear)" fill-opacity="0.45" />
                </Show>
              </>
            )}
          </For>

          {/* Right-edge Liquidation profile (beside absorption) */}
          <For each={profileBars().liq}>
            {(bar) => (
              <>
                <Show when={bar.buyW > 0.5}>
                  <rect x={bar.buyX} y={bar.y - 2.5} width={bar.buyW} height={5} fill="#38bdf8" fill-opacity="0.42" />
                </Show>
                <Show when={bar.sellW > 0.5}>
                  <rect x={bar.sellX} y={bar.y - 2.5} width={bar.sellW} height={5} fill="#f59e0b" fill-opacity="0.42" />
                </Show>
              </>
            )}
          </For>

          {/* Right-edge OI-by-Price profile (OI Opened emerald vs OI Closed purple) */}
          <For each={profileBars().oi}>
            {(bar) => (
              <>
                <Show when={bar.buyW > 0.5}>
                  <rect x={bar.buyX} y={bar.y - 2.5} width={bar.buyW} height={5} fill="#10b981" fill-opacity="0.44" />
                </Show>
                <Show when={bar.sellW > 0.5}>
                  <rect x={bar.sellX} y={bar.y - 2.5} width={bar.sellW} height={5} fill="#a855f7" fill-opacity="0.44" />
                </Show>
              </>
            )}
          </For>

          {/* Standing Liquidation Cluster Map (±25%) + cumulative curves */}
          <For each={liqShapes().bars}>
            {(b) => (
              <rect
                x={b.x}
                y={b.y - 2}
                width={b.w}
                height={4}
                fill={b.isLong ? '#f59e0b' : '#22d3ee'}
                fill-opacity={b.hl ? '0.68' : '0.32'}
                stroke={b.hl ? '#fef08a' : undefined}
                stroke-width={b.hl ? '0.7' : undefined}
              />
            )}
          </For>
          <Show when={liqShapes().longCurve}>
            <path d={liqShapes().longCurve} fill="none" stroke="#f59e0b" stroke-width="1.2" stroke-dasharray="3 2" stroke-opacity="0.85" />
          </Show>
          <Show when={liqShapes().shortCurve}>
            <path d={liqShapes().shortCurve} fill="none" stroke="#22d3ee" stroke-width="1.2" stroke-dasharray="3 2" stroke-opacity="0.85" />
          </Show>
        </svg>
      </div>
    </Show>
  );
}
