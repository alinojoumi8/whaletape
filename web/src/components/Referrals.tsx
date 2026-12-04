/**
 * About WhaleTape dialog: project overview, repository link, and AGPL-3.0
 * upstream attribution to Tradoor Terminal.
 */
import { Icon } from '../lib/icons';
import { tl } from '../lib/i18n';

export function ReferralDialog(props: { onClose(): void }) {
  return (
    <div class="backdrop" onPointerDown={() => props.onClose()}>
      <div
        class="dialog narrow ref"
        tabIndex={-1}
        ref={(el) => queueMicrotask(() => el.focus())}
        onPointerDown={(e) => e.stopPropagation()}
        onKeyDown={(e) => {
          if (e.key !== 'Escape') return;
          e.stopPropagation();
          props.onClose();
        }}
      >
        <header>
          <span class="title caps">{tl('About WhaleTape')}</span>
          <span class="spacer" />
          <button class="x" onClick={() => props.onClose()}>
            {tl('esc ✕')}
          </button>
        </header>
        <div class="ref-body">
          <div class="wt-about-hero">
            <img src="/whaletape-logo.png" width="56" height="56" alt="WhaleTape" />
            <div class="wt-about-title">
              <b>WhaleTape Terminal</b>
              <span>Open-source crypto orderflow &amp; whale-watching terminal</span>
            </div>
          </div>
          <p class="ref-intro">
            Multi-exchange tape &amp; orderbook whales, on-chain BTC/EVM exchange flows, Hyperliquid/GMX/Lighter/Drift perp DEX whales, TPO market profiles, aggregated open interest, long/short ratios and live liquidations — all in your browser.
          </p>
          <div class="ref-list">
            <a class="ref-row lead" href="https://github.com/alinojoumi8/whaletape" target="_blank" rel="noopener">
              <span class="who">
                <b>WhaleTape on GitHub</b>
                <span>Source code, issue tracker and self-hosting guide</span>
              </span>
              <span class="go">
                GitHub <Icon name="external" size={11} stroke={2} />
              </span>
            </a>
            <a class="ref-row" href="https://github.com/tradoor-terminal/tradoor" target="_blank" rel="noopener">
              <span class="who">
                <b>Built on Tradoor Terminal</b>
                <span>Upstream charting &amp; WebGPU/WASM engine (AGPL-3.0)</span>
              </span>
              <span class="go">
                Upstream <Icon name="external" size={11} stroke={2} />
              </span>
            </a>
          </div>
        </div>
        <footer>
          <span>Free &amp; open source · AGPL-3.0</span>
        </footer>
      </div>
    </div>
  );
}

export function ReferralCard() {
  return null;
}
