/**
 * Client-side IndexedDB ring persistence for Whale Watcher events (`tradoor-whales`),
 * mirroring `fp-store.ts` with `navigator.locks` + `BroadcastChannel` cross-tab sync
 * and an automatic in-memory fallback when IndexedDB is unavailable.
 */
import type { WhaleEvent } from './whale-types';

const DB_NAME = 'tradoor-whales';
const STORE = 'events';
const MAX_EVENTS = 15_000;
const RETENTION_MS = 7 * 24 * 60 * 60_000;
const FLUSH_MS = 750;
const BATCH_LIMIT = 24;

let opened: Promise<IDBDatabase | null> | null = null;
const memory = new Map<string, WhaleEvent>();

function openDb(): Promise<IDBDatabase | null> {
  opened ??= new Promise((resolve) => {
    if (typeof indexedDB === 'undefined') return resolve(null);
    try {
      const req = indexedDB.open(DB_NAME, 1);
      req.onupgradeneeded = () => {
        const db = req.result;
        if (!db.objectStoreNames.contains(STORE)) {
          const store = db.createObjectStore(STORE, { keyPath: 'id' });
          store.createIndex('at', 'at');
          store.createIndex('coin', 'coin');
        }
      };
      req.onsuccess = () => resolve(req.result);
      req.onerror = () => resolve(null);
      req.onblocked = () => resolve(null);
    } catch {
      resolve(null);
    }
  });
  return opened;
}

const done = <T>(req: IDBRequest<T>): Promise<T> =>
  new Promise((resolve, reject) => {
    req.onsuccess = () => resolve(req.result);
    req.onerror = () => reject(req.error);
  });

const finished = (tx: IDBTransaction): Promise<void> =>
  new Promise((resolve, reject) => {
    tx.oncomplete = () => resolve();
    tx.onerror = () => reject(tx.error);
    tx.onabort = () => reject(tx.error);
  });

const withLock = <T>(run: () => Promise<T>): Promise<T> =>
  typeof navigator !== 'undefined' && navigator.locks ? navigator.locks.request('tradoor-whales-db', run) : run();

// Cross-tab event broadcast so other tabs stay in sync without polling IDB.
const channel = typeof BroadcastChannel === 'function' ? new BroadcastChannel('tradoor-whales') : null;
const remoteListeners = new Set<(events: WhaleEvent[]) => void>();

if (channel) {
  channel.onmessage = (e: MessageEvent<{ events?: WhaleEvent[] }>) => {
    const list = e.data?.events;
    if (!Array.isArray(list) || list.length === 0) return;
    for (const cb of remoteListeners) cb(list);
  };
}

export function onRemoteWhales(cb: (events: WhaleEvent[]) => void): () => void {
  remoteListeners.add(cb);
  return () => remoteListeners.delete(cb);
}

/** Read stored whale events within the retention window (newest first), optionally scoped to one coin. */
export async function readWhales(coin?: string, since = Date.now() - RETENTION_MS): Promise<WhaleEvent[]> {
  const db = await openDb();
  let rows: WhaleEvent[];
  if (!db) {
    rows = [...memory.values()].filter((e) => e.at >= since && (!coin || e.coin === coin));
  } else {
    try {
      const tx = db.transaction(STORE);
      const store = tx.objectStore(STORE);
      rows = coin
        ? ((await done(store.index('coin').getAll(coin))) as WhaleEvent[]).filter((e) => e.at >= since)
        : ((await done(store.index('at').getAll(IDBKeyRange.lowerBound(since)))) as WhaleEvent[]);
    } catch {
      rows = [];
    }
  }
  return rows.sort((a, b) => b.at - a.at).slice(0, MAX_EVENTS);
}

let pending: WhaleEvent[] = [];
let flushTimer: ReturnType<typeof setTimeout> | undefined;
let writesSincePrune = 0;

/** Queue events for batched IndexedDB persistence and cross-tab broadcast. */
export function persistWhales(events: readonly WhaleEvent[]): void {
  if (events.length === 0) return;
  pending.push(...events);
  try {
    channel?.postMessage({ events: [...events] });
  } catch {
    // Ignore detached channel errors.
  }
  if (pending.length >= BATCH_LIMIT) {
    clearTimeout(flushTimer);
    flushTimer = undefined;
    void flushWhales();
  } else if (!flushTimer) {
    flushTimer = setTimeout(() => {
      flushTimer = undefined;
      void flushWhales();
    }, FLUSH_MS);
  }
}

export async function flushWhales(): Promise<void> {
  if (pending.length === 0) return;
  const batch = pending.splice(0);
  await withLock(async () => {
    const db = await openDb();
    if (!db) {
      for (const e of batch) memory.set(e.id, e);
      if (memory.size > MAX_EVENTS) {
        const sorted = [...memory.values()].sort((a, b) => b.at - a.at).slice(0, MAX_EVENTS);
        memory.clear();
        for (const e of sorted) memory.set(e.id, e);
      }
      return;
    }
    try {
      const tx = db.transaction(STORE, 'readwrite');
      const store = tx.objectStore(STORE);
      for (const e of batch) store.put(e);
      await finished(tx);
      writesSincePrune += batch.length;
      if (writesSincePrune >= 200) {
        writesSincePrune = 0;
        await pruneUnlocked(db);
      }
    } catch {
      // Quota or private-mode error: keep events live in memory.
    }
  });
}

async function pruneUnlocked(db: IDBDatabase): Promise<void> {
  const cutoff = Date.now() - RETENTION_MS;
  const tx = db.transaction(STORE, 'readwrite');
  const idx = tx.objectStore(STORE).index('at');
  // 1) Delete anything older than retention window.
  await new Promise<void>((resolve) => {
    const cursor = idx.openCursor(IDBKeyRange.upperBound(cutoff, true));
    cursor.onsuccess = () => {
      const c = cursor.result;
      if (!c) return resolve();
      c.delete();
      c.continue();
    };
    cursor.onerror = () => resolve();
  });
  // 2) Trim oldest beyond ring cap.
  const total = await done(tx.objectStore(STORE).count());
  if (total > MAX_EVENTS) {
    let drop = total - MAX_EVENTS;
    await new Promise<void>((resolve) => {
      const cursor = idx.openCursor();
      cursor.onsuccess = () => {
        const c = cursor.result;
        if (!c || drop <= 0) return resolve();
        c.delete();
        drop -= 1;
        c.continue();
      };
      cursor.onerror = () => resolve();
    });
  }
  await finished(tx);
}

export async function clearWhales(): Promise<void> {
  pending = [];
  memory.clear();
  await withLock(async () => {
    const db = await openDb();
    if (!db) return;
    try {
      const tx = db.transaction(STORE, 'readwrite');
      tx.objectStore(STORE).clear();
      await finished(tx);
    } catch {
      // Ignore storage clear errors.
    }
  });
}
