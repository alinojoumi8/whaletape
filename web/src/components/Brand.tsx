/** WhaleTape's mark and wordmark: the desktop's top bar, and a phone's chart toolbar in its place. */
export function Brand() {
  return (
    <div class="brand">
      <img src="/whaletape-mark.png" width="22" height="22" alt="WhaleTape" />
      <span class="brand-name" aria-hidden="true">
        <b>WHALETAPE</b>
        <i>
          {[...'TERMINAL'].map((c) => (
            <span>{c}</span>
          ))}
        </i>
      </span>
    </div>
  );
}
