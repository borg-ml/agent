// IndexedDB persistence (fake-indexeddb in Bun): the client cache round-trips bigint/Uint8Array
// values, survives a reopen and hydrates a BorgClient outbox; blocks, drafts and paired-host
// records persist; createWebStorage falls back to localStorage, then memory.
import { describe, expect, test } from "bun:test";
import { IDBFactory } from "fake-indexeddb";
import { BorgClient } from "../src/client.ts";
import * as P from "../src/proto.ts";
import { createWebStorage, IndexedDbStorageAdapter, MemoryStorage, WebLocalStorageAdapter, type PairedHostRecord } from "../src/storage.ts";
import { LoopbackTransport } from "../src/transport.ts";
import type { OutboxEntry } from "../src/types.ts";
import { sidHex } from "./helpers.ts";

const entry: OutboxEntry = { cmdId: "01".repeat(16), kind: P.Kind.SendPrompt, lane: 0, payload: new Uint8Array([1, 2, 3]), status: "queued", enqueuedAtMs: 5, sessionId: sidHex(1) };

describe("IndexedDbStorageAdapter", () => {
  test("client cache, blocks, drafts and paired hosts persist across reopen; clear keeps hosts", async () => {
    const factory = new IDBFactory();
    const a = new IndexedDbStorageAdapter(factory);
    expect(await a.load()).toBeUndefined();
    await a.save({ sessions: [], outbox: [entry] });
    await a.saveBlocks(sidHex(1), { lastSeq: 7n, blocks: [{ blockId: 1n, seq: 7n, committed: true, turnId: 2n, block: { kind: "markdown", text: "hi" } }] });
    await a.saveDraft(sidHex(1), "half a thought");
    const host: PairedHostRecord = {
      hostId: "ab".repeat(16),
      label: "laptop",
      relayUrl: "wss://relay.example",
      identityPrivate: new Uint8Array(88).fill(3),
      psk: new Uint8Array(32).fill(4),
      host: { rootPub: new Uint8Array(32).fill(5), serverPublic: new Uint8Array(2008).fill(6), certSig: new Uint8Array(17088).fill(7) },
      pairedAtMs: 1,
    };
    await a.saveHost(host);
    a.close();

    const b = new IndexedDbStorageAdapter(factory);
    expect(await b.load()).toEqual({ sessions: [], outbox: [entry] });
    expect((await b.loadBlocks(sidHex(1)))!.blocks[0]!.turnId).toBe(2n);
    expect(await b.loadDraft(sidHex(1))).toBe("half a thought");
    expect(await b.listHosts()).toEqual([host]);
    await b.saveDraft(sidHex(1), "");
    expect(await b.loadDraft(sidHex(1))).toBe("");
    await b.clear();
    expect(await b.load()).toBeUndefined();
    expect(await b.loadBlocks(sidHex(1))).toBeUndefined();
    expect(await b.loadHost(host.hostId)).toEqual(host);
    await b.deleteHost(host.hostId);
    expect(await b.listHosts()).toEqual([]);
  });

  test("a BorgClient replays its outbox from IndexedDB after a restart", async () => {
    const factory = new IDBFactory();
    const t1 = new LoopbackTransport();
    const c1 = new BorgClient({ transport: t1, storage: new IndexedDbStorageAdapter(factory) });
    t1.daemon.reachable = false;
    await c1.connect();
    const cmd = c1.sendPrompt(sidHex(1), "offline");
    await c1.dispose();

    const t2 = new LoopbackTransport();
    const c2 = new BorgClient({ transport: t2, storage: new IndexedDbStorageAdapter(factory) });
    await c2.connect();
    c2.flush();
    expect(t2.daemon.received.some((f) => f.kind === P.Kind.SendPrompt)).toBeTrue();
    expect(c2.getSnapshot().pendingOutbox.map((e) => e.cmdId)).toEqual([cmd]);
    await c2.dispose();
  });

  test("createWebStorage prefers IndexedDB, then localStorage, then memory", async () => {
    expect(await createWebStorage({ indexedDB: new IDBFactory() })).toBeInstanceOf(IndexedDbStorageAdapter);
    const refusing = { open: () => { throw new Error("SecurityError"); } } as unknown as IDBFactory;
    const kv = new Map<string, string>();
    const ls = { getItem: (k: string) => kv.get(k) ?? null, setItem: (k: string, v: string) => void kv.set(k, v), removeItem: (k: string) => void kv.delete(k) };
    expect(await createWebStorage({ indexedDB: refusing, localStorage: ls })).toBeInstanceOf(WebLocalStorageAdapter);
    expect(await createWebStorage({})).toBeInstanceOf(MemoryStorage);
  });
});
