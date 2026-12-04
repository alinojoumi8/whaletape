/**
 * A faint mark behind a chart: its exchange's logo and symbol, the timeframe
 * and exchange, and a line of the reader's own (Settings → General). Its own
 * chunk, loaded the first time a watermark is turned on.
 */
import { Show } from 'solid-js';
import { ExchangeLogo, exchangeOfVenue } from '../lib/exchanges';
import { isRatio, parseMarket, symbolOf, venueLabel } from '../lib/markets';
import { WATERMARK } from '../lib/theme';
import { tfLabel } from '../lib/timeframes';
import { doc } from '../workspace/store';

/** What the watermark can show, each on unless `parts` leaves it out. */
export const WATERMARK_PARTS = [
  { value: 'logo', label: 'Logo' },
  { value: 'symbol', label: 'Ticker' },
  { value: 'tf', label: 'Timeframe' },
  { value: 'exchange', label: 'Exchange' },
  { value: 'text', label: 'Your text' },
] as const;

export const WATERMARK_PLACES = [
  { value: 'mc', label: 'Centre' },
  { value: 'tc', label: 'Top' },
  { value: 'bc', label: 'Bottom' },
  { value: 'tl', label: 'Top left' },
  { value: 'tr', label: 'Top right' },
  { value: 'bl', label: 'Bottom left' },
  { value: 'br', label: 'Bottom right' },
] as const;

export default function Watermark(props: { market: string; timeframe: string; left: number; width: number; top: number; height: number }) {
  const has = (part: string) => (doc.theme[WATERMARK.parts] ?? 'logo,symbol,tf,exchange,text').split(',').includes(part);
  const sub = () => [has('tf') && tfLabel(props.timeframe), has('exchange') && venueLabel(props.market)].filter(Boolean).join(' · ');
  return (
    <div
      class={`watermark at-${doc.theme[WATERMARK.at] ?? 'mc'}`}
      style={{ left: `${props.left}px`, top: `${props.top}px`, width: `${props.width}px`, height: `${props.height}px`, color: doc.theme[WATERMARK.color], opacity: Number(doc.theme[WATERMARK.alpha] ?? 9) / 100 }}
    >
      <Show when={has('logo') || has('symbol')}>
        <div class="wm-main">
          <Show when={has('logo') && !isRatio(props.market)}>
            <ExchangeLogo exchange={exchangeOfVenue(parseMarket(props.market)?.venue ?? '')} size={44} />
          </Show>
          {has('symbol') ? symbolOf(props.market) : ''}
        </div>
      </Show>
      <Show when={sub()}>
        <div class="wm-sub">{sub()}</div>
      </Show>
      <Show when={has('text') && doc.theme[WATERMARK.text]}>{(text) => <div class="wm-sub">{text()}</div>}</Show>
    </div>
  );
}
