// Pluggable persistence for the offline outbox and cached session list on web. React Native
// uses native/borg_client's SQLite WAL cache instead (through NativeBorgClient).
import { base64UrlDecode, base64UrlEncode } from "./pairing.ts";
import type { PairedHost } from "./pqc_tunnel.ts";
import type { BlockEntry, OutboxEntry, SessionSummaryView } from "./types.ts";

export interface CachedClientState {
  readonly sessions: readonly SessionSummaryView[];
  readonly outbox: readonly OutboxEntry[];
}

export interface ClientCacheStorage {
  load(): Promise<CachedClientState | undefined>;
  save(state: CachedClientState): Promise<void>;
  clear(): Promise<void>;
}

const FORMAT = 1;

/** JSON with tagged bigint / Uint8Array values. */
export function serializeCache(state: CachedClientState): string {
  return JSON.stringify({ format: FORMAT, ...state }, (_k, v: unknown) => {
    if (typeof v === "bigint") return { $b: v.toString() };
    if (v instanceof Uint8Array) return { $u8: base64UrlEncode(v) };
    return v;
  });
}

export function deserializeCache(text: string): CachedClientState | undefined {
  const raw = JSON.parse(text, (_k, v: unknown) => {
    if (v && typeof v === "object") {
      const o = v as { $b?: unknown; $u8?: unknown };
      if (typeof o.$b === "string") return BigInt(o.$b);
      if (typeof o.$u8 === "string") return base64UrlDecode(o.$u8);
    }
    return v;
  }) as { format?: unknown; sessions?: unknown; outbox?: unknown };
  if (raw.format !== FORMAT || !Array.isArray(raw.sessions) || !Array.isArray(raw.outbox)) return undefined;
  return { sessions: raw.sessions as SessionSummaryView[], outbox: raw.outbox as OutboxEntry[] };
}

/** In-memory storage (tests, SSR, or opting out of persistence); round-trips through the same encoding. */
export class MemoryStorage implements ClientCacheStorage {
  private text: string | undefined;
  async load(): Promise<CachedClientState | undefined> {
    return this.text === undefined ? undefined : deserializeCache(this.text);
  }
  async save(state: CachedClientState): Promise<void> {
    this.text = serializeCache(state);
  }
  async clear(): Promise<void> {
    this.text = undefined;
  }
}

export interface KeyValueStore {
  getItem(key: string): string | null;
  setItem(key: string, value: string): void;
  removeItem(key: string): void;
}

/** window.localStorage (or any synchronous key-value store) adapter. */
export class WebLocalStorageAdapter implements ClientCacheStorage {
  private readonly kv: KeyValueStore;
  constructor(kv?: KeyValueStore, private readonly key = "borg.client.v1") {
    const ls = kv ?? (globalThis as { localStorage?: KeyValueStore }).localStorage;
    if (!ls) throw new Error("localStorage is unavailable");
    this.kv = ls;
  }
  async load(): Promise<CachedClientState | undefined> {
    const text = this.kv.getItem(this.key);
    if (text === null) return undefined;
    try {
      return deserializeCache(text);
    } catch {
      return undefined;
    }
  }
  async save(state: CachedClientState): Promise<void> {
    this.kv.setItem(this.key, serializeCache(state));
  }
  async clear(): Promise<void> {
    this.kv.removeItem(this.key);
  }
}

// ---- IndexedDB ------------------------------------------------------------------------------

/** Everything a browser needs to reconnect to a paired host on Day-2 (secret: identity and psk). */
export interface PairedHostRecord {
  /** Lowercase hex host id (the record key). */
  readonly hostId: string;
  readonly label: string;
  /** borg-relay base URL from the pairing QR ("" when the host is LAN-only). */
  readonly relayUrl: string;
  /** serializeIdentityPrivate(device identity). */
  readonly identityPrivate: Uint8Array;
  readonly psk: Uint8Array;
  readonly host: PairedHost;
  readonly pairedAtMs: number;
}

export interface CachedBlocks {
  readonly lastSeq: bigint;
  readonly blocks: readonly BlockEntry[];
}

const STORES = ["state", "blocks", "drafts", "hosts"] as const;
type StoreName = (typeof STORES)[number];

function request<T>(r: IDBRequest<T>): Promise<T> {
  return new Promise((resolve, reject) => {
    r.onsuccess = () => resolve(r.result);
    r.onerror = () => reject(r.error ?? new Error("IndexedDB request failed"));
  });
}

/**
 * IndexedDB persistence for the web app: the client cache (sessions + outbox, as
 * ClientCacheStorage) plus per-session render blocks, composer drafts and paired-host records.
 * Values are stored by structured clone (bigint and Uint8Array survive as-is).
 */
export class IndexedDbStorageAdapter implements ClientCacheStorage {
  private db: Promise<IDBDatabase> | undefined;
  private readonly factory: IDBFactory;

  constructor(
    factory?: IDBFactory,
    private readonly name = "borg-client-v1",
  ) {
    const f = factory ?? (globalThis as { indexedDB?: IDBFactory }).indexedDB;
    if (!f) throw new Error("IndexedDB is unavailable");
    this.factory = f;
  }

  /** Opens (and on first use creates) the database; rejects when the browser refuses it. */
  open(): Promise<IDBDatabase> {
    this.db ??= new Promise<IDBDatabase>((resolve, reject) => {
      const r = this.factory.open(this.name, 1);
      r.onupgradeneeded = () => {
        for (const s of STORES) if (!r.result.objectStoreNames.contains(s)) r.result.createObjectStore(s);
      };
      r.onsuccess = () => resolve(r.result);
      r.onerror = () => reject(r.error ?? new Error("IndexedDB open failed"));
      r.onblocked = () => reject(new Error("IndexedDB open blocked"));
    }).catch((e: unknown) => {
      this.db = undefined;
      throw e;
    });
    return this.db;
  }

  close(): void {
    void this.db?.then((d) => d.close(), () => undefined);
    this.db = undefined;
  }

  private async run<T>(store: StoreName, mode: IDBTransactionMode, op: (s: IDBObjectStore) => IDBRequest<T>): Promise<T> {
    const tx = (await this.open()).transaction(store, mode);
    const done = new Promise<void>((resolve, reject) => {
      tx.oncomplete = () => resolve();
      tx.onerror = tx.onabort = () => reject(tx.error ?? new Error("IndexedDB transaction failed"));
    });
    const result = await request(op(tx.objectStore(store)));
    await done;
    return result;
  }

  private get<T>(store: StoreName, key: string): Promise<T | undefined> {
    return this.run(store, "readonly", (s) => s.get(key) as IDBRequest<T | undefined>);
  }

  private async put(store: StoreName, key: string, value: unknown): Promise<void> {
    await this.run(store, "readwrite", (s) => s.put(value, key));
  }

  private async del(store: StoreName, key: string): Promise<void> {
    await this.run(store, "readwrite", (s) => s.delete(key));
  }

  // ---- ClientCacheStorage ----

  async load(): Promise<CachedClientState | undefined> {
    const v = await this.get<CachedClientState & { format?: number }>("state", "client");
    return v?.format === FORMAT ? { sessions: v.sessions, outbox: v.outbox } : undefined;
  }

  async save(state: CachedClientState): Promise<void> {
    await this.put("state", "client", { format: FORMAT, sessions: state.sessions, outbox: state.outbox });
  }

  /** Clears the client cache, blocks and drafts; paired hosts stay (use deleteHost). */
  async clear(): Promise<void> {
    const db = await this.open();
    const stores: StoreName[] = ["state", "blocks", "drafts"];
    const tx = db.transaction(stores, "readwrite");
    for (const s of stores) tx.objectStore(s).clear();
    await new Promise<void>((resolve, reject) => {
      tx.oncomplete = () => resolve();
      tx.onerror = tx.onabort = () => reject(tx.error ?? new Error("IndexedDB clear failed"));
    });
  }

  // ---- render blocks, drafts, paired hosts ----

  loadBlocks(sessionId: string): Promise<CachedBlocks | undefined> {
    return this.get("blocks", sessionId);
  }
  saveBlocks(sessionId: string, blocks: CachedBlocks): Promise<void> {
    return this.put("blocks", sessionId, blocks);
  }
  deleteBlocks(sessionId: string): Promise<void> {
    return this.del("blocks", sessionId);
  }

  async loadDraft(sessionId: string): Promise<string> {
    return (await this.get<string>("drafts", sessionId)) ?? "";
  }
  /** An empty draft deletes the entry. */
  saveDraft(sessionId: string, text: string): Promise<void> {
    return text ? this.put("drafts", sessionId, text) : this.del("drafts", sessionId);
  }

  loadHost(hostId: string): Promise<PairedHostRecord | undefined> {
    return this.get("hosts", hostId);
  }
  saveHost(record: PairedHostRecord): Promise<void> {
    return this.put("hosts", record.hostId, record);
  }
  deleteHost(hostId: string): Promise<void> {
    return this.del("hosts", hostId);
  }
  listHosts(): Promise<PairedHostRecord[]> {
    return this.run("hosts", "readonly", (s) => s.getAll() as IDBRequest<PairedHostRecord[]>);
  }
}

/** Best available browser cache: IndexedDB, else localStorage, else memory (SSR, private modes). */
export async function createWebStorage(env: { indexedDB?: IDBFactory; localStorage?: KeyValueStore } = globalThis as object): Promise<ClientCacheStorage> {
  if (env.indexedDB) {
    const idb = new IndexedDbStorageAdapter(env.indexedDB);
    try {
      await idb.open();
      return idb;
    } catch {
      // Refused (private browsing, storage policy): fall through.
    }
  }
  if (env.localStorage) return new WebLocalStorageAdapter(env.localStorage);
  return new MemoryStorage();
}
