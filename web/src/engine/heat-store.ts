/**
 * The order book heatmap's recording, kept in this browser's own database
 * (IndexedDB) for as many days as Settings, General says footprints are kept,
 * so a reload or a chart opened again picks up where it left off — for any
 * coin, the server's recorded ones or not. An hour of 3 s columns a record,
 * keyed by market and hour, packed as the server packs its own (crates/codec
 * heat) and deflated: a megabyte or two a coin a day. Where the browser keeps
 * no database — a private window may not — nothing is kept and nothing breaks.
 */

/** 3 s columns an hour: a record's. */
export const HOUR_COLUMNS = 1_200;

export interface HourRecord {
  market: string;
  /** Its hour, of all time: `floor(column / HOUR_COLUMNS)`. */
  h: number;
  /** The rows' height in price the columns were sampled at. */
  step: number;
  /** The columns, packed and deflated. */
  data: Uint8Array;
}

let opened: Promise<IDBDatabase | null> | null = null;

function open(): Promise<IDBDatabase | null> {
  opened ??= new Promise((resolve) => {
    if (typeof indexedDB === 'undefined') return resolve(null);
    // Version 2: hours packed. The minutes of version 1, raw and three hours at most, are let go.
    const req = indexedDB.open('tradoor-heatmap', 2);
    req.onupgradeneeded = () => {
      const db = req.result;
      if (db.objectStoreNames.contains('chunks')) db.deleteObjectStore('chunks');
      db.createObjectStore('hours', { keyPath: ['market', 'h'] }).createIndex('h', 'h');
    };
    req.onsuccess = () => resolve(req.result);
    req.onerror = () => resolve(null);
    req.onblocked = () => resolve(null);
  });
  return opened;
}

const done = <T>(req: IDBRequest<T>): Promise<T> => new Promise((resolve, reject) => ((req.onsuccess = () => resolve(req.result)), (req.onerror = () => reject(req.error))));

/** A market's hours from hour `from` on, oldest first. */
export async function loadHours(market: string, from: number): Promise<HourRecord[]> {
  const db = await open();
  if (!db) return [];
  try {
    return (await done(db.transaction('hours').objectStore('hours').getAll(IDBKeyRange.bound([market, from], [market, Number.MAX_SAFE_INTEGER])))) as HourRecord[];
  } catch {
    return [];
  }
}

export async function saveHour(record: HourRecord): Promise<void> {
  const db = await open();
  try {
    await done(db!.transaction('hours', 'readwrite').objectStore('hours').put(record));
  } catch {
    // Full, or no database: the heatmap still shows what this page recorded.
  }
}

/** Every market's hours before hour `before`, gone. */
export async function prune(before: number): Promise<void> {
  const db = await open();
  try {
    const req = db!.transaction('hours', 'readwrite').objectStore('hours').index('h').openCursor(IDBKeyRange.upperBound(before, true));
    await new Promise<void>((resolve, reject) => {
      req.onsuccess = () => {
        const cursor = req.result;
        if (!cursor) return resolve();
        cursor.delete();
        cursor.continue();
      };
      req.onerror = () => reject(req.error);
    });
  } catch {
    // Nothing kept, nothing to prune.
  }
}

/** Bytes deflated or inflated, as the browser does it. */
export const deflate = async (bytes: Uint8Array): Promise<Uint8Array> => new Uint8Array(await new Response(new Blob([bytes as Uint8Array<ArrayBuffer>]).stream().pipeThrough(new CompressionStream('deflate-raw'))).arrayBuffer());
export const inflate = async (bytes: Uint8Array): Promise<Uint8Array> => new Uint8Array(await new Response(new Blob([bytes as Uint8Array<ArrayBuffer>]).stream().pipeThrough(new DecompressionStream('deflate-raw'))).arrayBuffer());

/** Every hour kept, gone: Settings' Delete all. */
export async function forgetHeat(): Promise<void> {
  const db = await open();
  try {
    await done(db!.transaction('hours', 'readwrite').objectStore('hours').clear());
  } catch {
    // Nothing kept.
  }
}
