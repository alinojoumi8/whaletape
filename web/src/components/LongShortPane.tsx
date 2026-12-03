/**
 * Lazy optional sub-pane: Long/Short Account Ratio across OKX, Bybit,
 * Bitget, and Binance Futures, synced to the chart's visible range (or full
 * fetched window when range is null). Self-contained with zero worker/WASM imports.
 */
import { createEffect, createMemo, createSignal, For, onCleanup, Show } from 'solid-js';
import {
  coinFromMarket,
  fetchLongShort,
  longShortScopeLabel,
  nearestLongShort,
  periodForTimeframe,
  projectLongShortX,
  sliceLongShort,
  timeAtLongShortX,
  type CrosshairReadout,
  type LongShortPeriod,
  type LongShortPoint,
  type LongShortRange,
  type LongShortResponse,
  type LongShortVenue,
} from '../lib/long-short';
import './long-short.css';

export interface LongShortPaneProps {
  market: string;
  timeframe: string;
  range?: LongShortRange | null;
  onClose: () => void;
}

const REFRESH_MS = 60_000;
const AXIS_W = 50;
const PAD_TOP = 8;
const PAD_BOT = 10;

const VENUE_COLORS: Record<string, string> = {
  okx: '#5ab6ff',
  bybit: '#ffc247',
  bitget: '#c58fff',
  binance: '#4ecdc4',
};

const DEFAULT_VENUES: readonly LongShortVenue[] = [
  { id: 'okx', label: 'OKX', ok: false, error: null, latest: null, points: [] },
  { id: 'bybit', label: 'Bybit', ok: false, error: null, latest: null, points: [] },
  { id: 'bitget', label: 'Bitget', ok: false, error: null, latest: null, points: [] },
  { id: 'binance', label: 'Binance', ok: false, error: null, latest: null, points: [] },
];

function venueColor(id: string): string {
  return VENUE_COLORS[id] ?? '#9aa4a0';
}

function formatRatio(r: number): string {
  if (!Number.isFinite(r)) return '—';
  return r >= 10 ? r.toFixed(1) : r.toFixed(2);
}

function formatPct(r: number): string {
  return `${(r * 100).toFixed(1)}%`;
}

function formatHoverTime(ms: number, period: LongShortPeriod): string {
  const d = new Date(ms);
  const pad = (n: number) => String(n).padStart(2, '0');
  const hhmm = `${pad(d.getHours())}:${pad(d.getMinutes())}`;
  if (period === '1d') return `${pad(d.getMonth() + 1)}-${pad(d.getDate())}`;
  if (period === '4h') return `${pad(d.getMonth() + 1)}-${pad(d.getDate())} ${hhmm}`;
  return hhmm;
}

function readPalette(el: Element) {
  const style = getComputedStyle(el);
  const v = (name: string, fallback: string) => style.getPropertyValue(name).trim() || fallback;
  return {
    bg: v('--bg', '#070907'),
    surface: v('--surface', '#0d100e'),
    surface2: v('--surface-2', '#141815'),
    border: v('--border', '#232823'),
    text: v('--text', '#dfe6e0'),
    muted: v('--muted', '#8f9890'),
    dim: v('--dim', '#636b64'),
    bull: v('--bull', '#aafd35'),
    bear: v('--bear', '#ff4d5f'),
    font: v('--font', 'ui-monospace, monospace'),
  };
}

export default function LongShortPane(props: LongShortPaneProps) {
  const coin = createMemo(() => coinFromMarket(props.market));
  const period = createMemo(() => periodForTimeframe(props.timeframe));

  const [data, setData] = createSignal<LongShortResponse | null>(null);
  const [loading, setLoading] = createSignal(false);
  const [error, setError] = createSignal<string | null>(null);
  const [hidden, setHidden] = createSignal<ReadonlySet<string>>(new Set());
  const [hover, setHover] = createSignal<{ readout: CrosshairReadout; x: number } | null>(null);
  const [boxSize, setBoxSize] = createSignal<{ width: number; height: number; padLeft: number; chartWidth: number }>({
    width: 0,
    height: 92,
    padLeft: 0,
    chartWidth: 0,
  });
  const [themeTick, setThemeTick] = createSignal(0);
  const [retryTick, setRetryTick] = createSignal(0);

  let wrapEl: HTMLDivElement | undefined;
  let canvasEl: HTMLCanvasElement | undefined;

  const visibleVenues = createMemo(() => {
    const h = hidden();
    const list = data()?.venues ?? DEFAULT_VENUES;
    const set = new Set<string>();
    for (const v of list) {
      if (!h.has(v.id)) set.add(v.id);
    }
    return set;
  });

  const toggleVenue = (id: string) => {
    setHidden((prev) => {
      const next = new Set(prev);
      if (next.has(id)) next.delete(id);
      else next.add(id);
      return next;
    });
  };

  // Fetch on coin/period change and refresh every 60s; abort stale requests and clean up timers on unmount.
  createEffect(() => {
    const c = coin();
    const p = period();
    retryTick(); // explicit retry trigger
    setHover(null);
    if (!c) {
      setData(null);
      setLoading(false);
      setError(null);
      return;
    }

    let alive = true;
    let controller: AbortController | null = null;
    setData(null);
    setError(null);
    setLoading(true);

    const load = (initial: boolean) => {
      controller?.abort();
      controller = new AbortController();
      if (initial) setLoading(true);
      void fetchLongShort(c, p, controller.signal)
        .then((res) => {
          if (!alive) return;
          setData(res);
          setError(null);
          setLoading(false);
        })
        .catch((err: unknown) => {
          if (!alive) return;
          if (err instanceof DOMException && err.name === 'AbortError') return;
          const msg = err instanceof Error ? err.message : 'failed to load L/S ratio';
          setError(msg);
          setLoading(false);
        });
    };

    load(true);
    const timer = setInterval(() => load(false), REFRESH_MS);
    onCleanup(() => {
      alive = false;
      clearInterval(timer);
      controller?.abort();
    });
  });

  // Track canvas container size (and sibling chart canvasbox offset for pixel-exact X alignment)
  // plus root theme attribute mutations (dark/light theme switches).
  createEffect(() => {
    const wrap = wrapEl;
    if (!wrap) return;
    const chartBox = wrap.closest('.chartcol')?.querySelector('.canvasbox');
    const measure = () => {
      const wr = wrap.getBoundingClientRect();
      const cr = chartBox?.getBoundingClientRect();
      const padLeft = cr ? Math.max(0, Math.round(cr.left - wr.left)) : 0;
      const chartWidth = cr ? Math.round(cr.width) : wrap.clientWidth;
      setBoxSize({ width: wrap.clientWidth, height: wrap.clientHeight, padLeft, chartWidth });
    };
    measure();
    const ro = new ResizeObserver(measure);
    ro.observe(wrap);
    if (chartBox) ro.observe(chartBox);
    const mo = new MutationObserver(() => setThemeTick((n) => n + 1));
    mo.observe(document.documentElement, { attributes: true, attributeFilter: ['style', 'class', 'data-bold'] });
    onCleanup(() => {
      ro.disconnect();
      mo.disconnect();
    });
  });

  /** Horizontal geometry aligning the L/S plot strictly to the candle plot above it. */
  const plotGeom = createMemo(() => {
    const { width, padLeft, chartWidth } = boxSize();
    const avail = Math.max(1, (chartWidth > 0 ? Math.min(chartWidth, width - padLeft) : width - padLeft));
    const axisX = props.range?.axisX;
    const plotW =
      axisX !== undefined && Number.isFinite(axisX) && axisX > 0 && axisX < avail
        ? Math.round(axisX)
        : Math.max(1, avail - AXIS_W);
    const axisLeft = padLeft + plotW;
    const axisW = Math.max(AXIS_W, Math.min(width - axisLeft, avail - plotW));
    return { plotLeft: padLeft, plotW, axisLeft, axisW };
  });

  const sliced = createMemo(() => {
    const d = data();
    if (!d) return null;
    return sliceLongShort(d, props.range ?? null, visibleVenues());
  });

  const venuesList = createMemo(() => data()?.venues ?? DEFAULT_VENUES);

  const activeComposite = createMemo(() => {
    const h = hover();
    if (h?.readout.composite) return h.readout.composite;
    const comp = data()?.composite;
    return comp && comp.length > 0 ? comp[comp.length - 1]! : null;
  });

  const activeVenuePoint = (venue: LongShortVenue): LongShortPoint | null => {
    const h = hover();
    if (h) {
      const matched = h.readout.venues.find((v) => v.id === venue.id);
      return matched?.point ?? null;
    }
    return venue.latest;
  };

  // DPR-aware 2D canvas rendering
  createEffect(() => {
    themeTick();
    const canvas = canvasEl;
    const wrap = wrapEl;
    const { width, height } = boxSize();
    const { plotLeft, plotW, axisLeft, axisW } = plotGeom();
    const sl = sliced();
    const d = data();
    const h = hover();
    const vis = visibleVenues();

    if (!canvas || !wrap || width <= 0 || height <= 0) return;

    const dpr = window.devicePixelRatio || 1;
    const pxW = Math.max(1, Math.round(width * dpr));
    const pxH = Math.max(1, Math.round(height * dpr));
    if (canvas.width !== pxW || canvas.height !== pxH) {
      canvas.width = pxW;
      canvas.height = pxH;
    }

    const ctx = canvas.getContext('2d');
    if (!ctx) return;

    const pal = readPalette(wrap);
    ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
    ctx.fillStyle = pal.surface;
    ctx.fillRect(0, 0, width, height);

    const plotH = Math.max(1, height - PAD_TOP - PAD_BOT);

    // Optional left rail divider + right axis divider aligned to candle chart
    ctx.strokeStyle = pal.border;
    ctx.lineWidth = 1;
    if (plotLeft > 0) {
      ctx.beginPath();
      ctx.moveTo(Math.floor(plotLeft) + 0.5, 0);
      ctx.lineTo(Math.floor(plotLeft) + 0.5, height);
      ctx.stroke();
    }
    ctx.beginPath();
    ctx.moveTo(Math.floor(axisLeft) + 0.5, 0);
    ctx.lineTo(Math.floor(axisLeft) + 0.5, height);
    ctx.stroke();

    if (!sl || !d) return;

    const { from, to, minRatio, maxRatio, composite, venues } = sl;
    const spanR = Math.max(1e-6, maxRatio - minRatio);
    const xOf = (at: number) => plotLeft + projectLongShortX(at, from, to, plotW);
    const yOf = (r: number) => PAD_TOP + ((maxRatio - r) / spanR) * plotH;
    const yEq = yOf(1.0);

    // Subtle horizontal grid + right-axis tick labels
    ctx.font = `10px ${pal.font}`;
    ctx.textAlign = 'left';
    ctx.textBaseline = 'middle';
    const ticks = [maxRatio, (maxRatio + minRatio) / 2, minRatio];
    for (const tick of ticks) {
      const y = Math.round(yOf(tick)) + 0.5;
      if (Math.abs(y - yEq) < 12) continue;
      ctx.strokeStyle = pal.border;
      ctx.globalAlpha = 0.45;
      ctx.beginPath();
      ctx.moveTo(plotLeft, y);
      ctx.lineTo(axisLeft, y);
      ctx.stroke();
      ctx.globalAlpha = 0.75;
      ctx.fillStyle = pal.dim;
      ctx.fillText(formatRatio(tick), axisLeft + 6, y);
    }
    ctx.globalAlpha = 1;

    // 1.0 equilibrium dashed line
    const yEqPx = Math.round(yEq) + 0.5;
    ctx.save();
    ctx.strokeStyle = pal.muted;
    ctx.globalAlpha = 0.6;
    ctx.setLineDash([4, 3]);
    ctx.beginPath();
    ctx.moveTo(plotLeft, yEqPx);
    ctx.lineTo(axisLeft, yEqPx);
    ctx.stroke();
    ctx.restore();
    ctx.fillStyle = pal.muted;
    ctx.fillText('1.00', axisLeft + 6, yEqPx);

    // Clip curves to plot area
    ctx.save();
    ctx.beginPath();
    ctx.rect(plotLeft, 0, plotW, height);
    ctx.clip();

    // Composite shaded area + dual-regime stroke around 1.0 equilibrium
    if (composite.length >= 2) {
      const traceCompositeLine = () => {
        ctx.beginPath();
        for (let i = 0; i < composite.length; i++) {
          const pt = composite[i]!;
          const x = xOf(pt.at);
          const y = yOf(pt.ratio);
          if (i === 0) ctx.moveTo(x, y);
          else ctx.lineTo(x, y);
        }
      };
      const traceCompositeArea = () => {
        const first = composite[0]!;
        const last = composite[composite.length - 1]!;
        ctx.beginPath();
        ctx.moveTo(xOf(first.at), yEq);
        for (const pt of composite) {
          ctx.lineTo(xOf(pt.at), yOf(pt.ratio));
        }
        ctx.lineTo(xOf(last.at), yEq);
        ctx.closePath();
      };

      // Above 1.0 (bull / net long bias)
      ctx.save();
      ctx.beginPath();
      ctx.rect(plotLeft, 0, plotW, Math.max(0, Math.min(height, yEq)));
      ctx.clip();
      traceCompositeArea();
      ctx.fillStyle = pal.bull;
      ctx.globalAlpha = 0.16;
      ctx.fill();
      traceCompositeLine();
      ctx.strokeStyle = pal.bull;
      ctx.globalAlpha = 0.95;
      ctx.lineWidth = 1.75;
      ctx.stroke();
      ctx.restore();

      // Below 1.0 (bear / net short bias)
      ctx.save();
      ctx.beginPath();
      ctx.rect(plotLeft, Math.max(0, yEq), plotW, Math.max(0, height - yEq));
      ctx.clip();
      traceCompositeArea();
      ctx.fillStyle = pal.bear;
      ctx.globalAlpha = 0.16;
      ctx.fill();
      traceCompositeLine();
      ctx.strokeStyle = pal.bear;
      ctx.globalAlpha = 0.95;
      ctx.lineWidth = 1.75;
      ctx.stroke();
      ctx.restore();
    } else if (composite.length === 1) {
      const pt = composite[0]!;
      ctx.fillStyle = pt.ratio >= 1 ? pal.bull : pal.bear;
      ctx.beginPath();
      ctx.arc(xOf(pt.at), yOf(pt.ratio), 2.5, 0, Math.PI * 2);
      ctx.fill();
    }

    // Per-venue thin curves
    for (const v of d.venues) {
      if (!v.ok || !vis.has(v.id)) continue;
      const pts = venues[v.id];
      if (!pts || pts.length === 0) continue;
      const color = venueColor(v.id);
      ctx.strokeStyle = color;
      ctx.fillStyle = color;
      ctx.lineWidth = 1.15;
      ctx.globalAlpha = 0.82;
      if (pts.length === 1) {
        ctx.beginPath();
        ctx.arc(xOf(pts[0]!.at), yOf(pts[0]!.ratio), 2, 0, Math.PI * 2);
        ctx.fill();
      } else {
        ctx.beginPath();
        for (let i = 0; i < pts.length; i++) {
          const pt = pts[i]!;
          const x = xOf(pt.at);
          const y = yOf(pt.ratio);
          if (i === 0) ctx.moveTo(x, y);
          else ctx.lineTo(x, y);
        }
        ctx.stroke();
      }
    }
    ctx.globalAlpha = 1;

    // Hover crosshair + snapped curve markers
    if (h) {
      const hx = Math.round(xOf(h.readout.at)) + 0.5;
      if (hx >= plotLeft && hx <= axisLeft) {
        ctx.save();
        ctx.strokeStyle = pal.muted;
        ctx.globalAlpha = 0.65;
        ctx.lineWidth = 1;
        ctx.setLineDash([2, 2]);
        ctx.beginPath();
        ctx.moveTo(hx, 0);
        ctx.lineTo(hx, height);
        ctx.stroke();

        if (h.readout.composite) {
          const hy = Math.round(yOf(h.readout.composite.ratio)) + 0.5;
          ctx.beginPath();
          ctx.moveTo(plotLeft, hy);
          ctx.lineTo(axisLeft, hy);
          ctx.stroke();
        }
        ctx.restore();

        for (const v of h.readout.venues) {
          if (!v.point || !vis.has(v.id)) continue;
          ctx.fillStyle = venueColor(v.id);
          ctx.beginPath();
          ctx.arc(hx, yOf(v.point.ratio), 2.5, 0, Math.PI * 2);
          ctx.fill();
        }
        if (h.readout.composite) {
          const cy = yOf(h.readout.composite.ratio);
          ctx.fillStyle = h.readout.composite.ratio >= 1 ? pal.bull : pal.bear;
          ctx.strokeStyle = pal.surface;
          ctx.lineWidth = 1.5;
          ctx.beginPath();
          ctx.arc(hx, cy, 3.3, 0, Math.PI * 2);
          ctx.fill();
          ctx.stroke();
        }
      }
    }

    ctx.restore();

    // Right-axis active value badge (hovered or latest composite)
    const badgePt = h?.readout.composite ?? (composite.length > 0 ? composite[composite.length - 1]! : null);
    if (badgePt) {
      const rawY = yOf(badgePt.ratio);
      const by = Math.max(9, Math.min(height - 9, rawY));
      const tagColor = badgePt.ratio >= 1 ? pal.bull : pal.bear;
      ctx.fillStyle = tagColor;
      ctx.fillRect(axisLeft + 2, Math.round(by - 7), Math.max(AXIS_W - 4, axisW - 4), 14);
      ctx.fillStyle = pal.bg;
      ctx.font = `600 10px ${pal.font}`;
      ctx.textAlign = 'left';
      ctx.textBaseline = 'middle';
      ctx.fillText(formatRatio(badgePt.ratio), axisLeft + 6, Math.round(by) + 0.5);
    }
  });

  const onPointerMove = (e: PointerEvent) => {
    const d = data();
    const sl = sliced();
    const wrap = wrapEl;
    if (!d || !sl || !wrap) return;
    const rect = wrap.getBoundingClientRect();
    const { plotLeft, plotW } = plotGeom();
    const x = e.clientX - rect.left - plotLeft;
    if (x < 0 || x > plotW) {
      setHover(null);
      return;
    }
    const targetAt = timeAtLongShortX(x, sl.from, sl.to, plotW);
    const readout = nearestLongShort(d, targetAt);
    if (!readout) {
      setHover(null);
      return;
    }
    setHover({ readout, x });
  };

  const hasPlottedData = createMemo(() => {
    const sl = sliced();
    if (!sl) return false;
    if (sl.composite.length > 0) return true;
    return Object.values(sl.venues).some((pts) => pts.length > 0);
  });

  const tipSide = createMemo(() => {
    const h = hover();
    const { plotW } = plotGeom();
    if (!h) return 'left';
    return h.x > plotW * 0.55 ? 'left' : 'right';
  });

  return (
    <section class="ls-pane" aria-label="Long/Short Ratio">
      <header class="ls-head">
        <span class="ls-title">Long/Short Ratio</span>
        <Show when={coin()}>
          <span class="ls-meta">
            {coin()} · {period()}
          </span>
        </Show>

        <Show when={activeComposite()}>
          {(comp) => (
            <span class="ls-pill" classList={{ bull: comp().ratio >= 1, bear: comp().ratio < 1 }}>
              <span class="ls-pill-ratio">{formatRatio(comp().ratio)}</span>
              <span class="ls-pill-split">
                {formatPct(comp().longRatio)} L / {formatPct(comp().shortRatio)} S
              </span>
            </span>
          )}
        </Show>

        <div class="ls-venues">
          <For each={venuesList()}>
            {(v) => {
              const isOff = () => hidden().has(v.id);
              const pt = () => activeVenuePoint(v);
              const isGeo = () => !v.ok && !!v.error && /451|403|geo/i.test(v.error);
              const tip = () => {
                const scope = longShortScopeLabel(v.scope);
                const scopeTag = scope ? ` (${scope})` : '';
                if (!v.ok) return `${v.label}${scopeTag}: ${v.error ?? 'unavailable'}`;
                return `${v.label}${scopeTag} — ${isOff() ? 'click to show' : 'click to hide'}`;
              };
              return (
                <button
                  type="button"
                  class="ls-vbtn"
                  classList={{ off: v.ok && isOff(), unavail: !v.ok }}
                  data-tip={tip()}
                  onClick={() => {
                    if (v.ok) toggleVenue(v.id);
                  }}
                >
                  <span
                    class="ls-vdot"
                    classList={{ geoblock: isGeo(), down: !v.ok && !isGeo() }}
                    style={{ background: v.ok ? venueColor(v.id) : undefined }}
                  />
                  <span>{v.label}</span>
                  <Show when={v.ok && pt()}>
                    {(p) => <span class="ls-vval">{formatRatio(p().ratio)}</span>}
                  </Show>
                </button>
              );
            }}
          </For>
        </div>

        <span class="spacer" />
        <button type="button" class="ls-close" aria-label="Close Long/Short Ratio pane" data-tip="Close" onClick={() => props.onClose()}>
          ×
        </button>
      </header>

      <div
        class="ls-canvas-wrap"
        ref={wrapEl}
        onPointerMove={onPointerMove}
        onPointerLeave={() => setHover(null)}
      >
        <canvas class="ls-canvas" ref={canvasEl} />

        <Show when={hover()}>
          {(h) => (
            <div
              class="ls-tip"
              style={
                tipSide() === 'left'
                  ? { left: `${plotGeom().plotLeft + 6}px` }
                  : { right: `${Math.max(AXIS_W, boxSize().width - plotGeom().axisLeft) + 6}px` }
              }
            >
              <span class="ls-tip-time">{formatHoverTime(h().readout.at, period())}</span>
              <Show when={h().readout.composite}>
                {(c) => (
                  <span class="ls-tip-item">
                    <span class={c().ratio >= 1 ? 'bull' : 'bear'}>{formatRatio(c().ratio)}</span>
                    <span class="muted">
                      ({formatPct(c().longRatio)} L)
                    </span>
                  </span>
                )}
              </Show>
              <For each={h().readout.venues.filter((v) => v.point !== null && visibleVenues().has(v.id))}>
                {(v) => (
                  <span class="ls-tip-item">
                    <span class="ls-tip-swatch" style={{ background: venueColor(v.id) }} />
                    <span class="muted">{v.label}</span>
                    <span>{formatRatio(v.point!.ratio)}</span>
                  </span>
                )}
              </For>
            </div>
          )}
        </Show>

        <Show when={!coin()}>
          <div class="ls-status">Long/Short Ratio is unavailable for index markets</div>
        </Show>
        <Show when={coin() && loading() && !data()}>
          <div class="ls-status">Loading Long/Short Ratio…</div>
        </Show>
        <Show when={coin() && !loading() && error() && !data()}>
          <div class="ls-status error">
            <span>{error()}</span>
            <button type="button" class="ls-retry" onClick={() => setRetryTick((n) => n + 1)}>
              Retry
            </button>
          </div>
        </Show>
        <Show when={coin() && !loading() && data() && !hasPlottedData()}>
          <div class="ls-status">
            {props.range ? 'No L/S data in visible chart range' : 'No L/S data available for this symbol'}
          </div>
        </Show>
      </div>
    </section>
  );
}
