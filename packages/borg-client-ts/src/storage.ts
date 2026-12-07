// Pluggable persistence for the offline outbox and cached session list on web. React Native
// uses native/borg_client's SQLite WAL cache instead (through NativeJsiTransport).
import { base64UrlDecode, base64UrlEncode } from "./pairing.ts";
import type { OutboxEntry, SessionSummaryView } from "./types.ts";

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
