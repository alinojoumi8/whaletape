/**
 * A Frost Script run's alerts read from its text and numbers (crates/frost-script-wasm):
 * the bars each alert's mark hit, and what its alerts said on the newest bar.
 * Pure, for lib/script-check.
 */

/** How many decimals a price near `close` is written with: as the server guesses it (rule_watch decimals_of). */
export function decimalsOf(close: number): number {
  const c = Math.abs(close);
  return c >= 1000 ? 2 : c >= 10 ? 3 : c >= 1 ? 4 : c >= 0.01 ? 6 : 8;
}

/**
 * The bars an alert's marks hit, and what its alerts said on the newest bar, from
 * a run's text and numbers: each part takes its share of the numbers in order
 * (crates/frost-script-wasm), so the marks are found by walking them.
 */
export function readAlerts(meta: string, values: Float64Array, n: number): { hits: Set<number>; said: string[]; alerts: number } {
  const marks: Float64Array[] = [];
  const hits = new Set<number>();
  const said: string[] = [];
  let at = 0;
  let alerts = 0;
  for (const row of meta.split('\n')) {
    const f = row.split('\t');
    switch (f[0]) {
      case 'plot':
        at += n * (f[6] === '1' ? 2 : 1);
        break;
      case 'candles':
        at += n * (4 + [f[2], f[3], f[4]].filter((x) => x === '1').length);
        break;
      case 'mark':
        marks.push(values.subarray(at, at + n));
        at += n;
        break;
      case 'bg':
      case 'bars':
        at += n;
        break;
      case 'line':
      case 'box':
        at += 4;
        break;
      case 'label':
        at += 2;
        break;
      case 'alert': {
        alerts += 1;
        const m = marks[Number(f[1])];
        if (m) m.forEach((v, i) => v !== 0 && hits.add(i));
        if (f[2] === '1' && f[3]?.trim()) said.push(f[3].trim());
        else if (f[2] === '1') said.push('');
        break;
      }
    }
  }
  return { hits, said, alerts };
}
