// Real-ABI harness for tests/native_bridge.test.ts: drives native/dist/lib/libborg_client.so
// through bun:ffi exactly as the React Native JSI module does (BorgClientEvent / BorgClientStats /
// BorgCachedSession / BorgCachedBlock read at their C offsets, u64 -> decimal string, ids -> hex),
// against an in-process borgd stand-in that runs the server side of the real borg_crypto 1-RTT
// PQC handshake and AEAD frames from the same library.
import { dlopen, ptr, toArrayBuffer } from "bun:ffi";
import type { BorgNativeBridge, BorgNativeCachedBlock, BorgNativeCachedSession, BorgNativeEvent, BorgNativeStats } from "../../src/native_client.ts";
import * as P from "../../src/proto.ts";
import { encodeMessage } from "../../src/proto.ts";
import { bytesToHex, hexToBytes } from "../../src/uuidv7.ts";

export const LIB = new URL("../../../../native/dist/lib/libborg_client.so", import.meta.url).pathname;

const p = "ptr", u64 = "u64", u32 = "u32", i32 = "i32", usize = "usize", u16 = "u16", u8 = "u8", v = "void";
const fn = (args: string[], returns = i32) => ({ args, returns });

function open() {
  return dlopen(LIB, {
    borg_client_new: fn([p, p]),
    borg_client_free: fn([p], v),
    borg_client_set_route: fn([p, u32, i32]),
    borg_client_start: fn([p, u64]),
    borg_client_stop: fn([p, u64]),
    borg_client_notify_network_change: fn([p, u64]),
    borg_client_transport_connected: fn([p, u64, u64]),
    borg_client_transport_recv: fn([p, u64, p, usize, u64]),
    borg_client_poll_transmit: fn([p, u64, p, usize, p]),
    borg_client_poll_event: fn([p, p]),
    borg_client_enqueue_command: fn([p, u32, p, p, usize, u64]),
    borg_client_outbox_count: fn([p, p]),
    borg_client_subscribe: fn([p, p, i32, u64, u64]),
    borg_client_unsubscribe: fn([p, p, u64]),
    borg_client_request_snapshot: fn([p, p, u64, u64]),
    borg_client_cached_sessions: fn([p, p, p]),
    borg_client_cached_blocks: fn([p, p, p, p, p]),
    borg_client_stats: fn([p, p]),
    borg_identity_generate: fn([u16, p, p]),
    borg_identity_serialize_private: fn([p, p, usize, p]),
    borg_identity_serialize_public: fn([p, p, usize, p]),
    borg_identity_deserialize_public: fn([p, usize, p]),
    borg_identity_free: fn([p], v),
    borg_psk_generate: fn([p]),
    borg_handshake_new_server: fn([p, p, p, p]),
    borg_handshake_server_respond: fn([p, p, usize, p, usize, p]),
    borg_handshake_server_finish: fn([p, p, usize, p]),
    borg_handshake_free: fn([p], v),
    borg_aead_seal: fn([p, u8, u8, u16, u8, p, usize, p, usize, p]),
    borg_aead_open: fn([p, p, usize, p, p, usize, p]),
    borg_aead_free: fn([p], v),
    borg_zstd_decompress: fn([p, usize, p, usize, p]),
  }).symbols;
}

let lib: ReturnType<typeof open> | undefined;
const L = () => (lib ??= open());

function ok(rc: number, what: string): void {
  if (rc !== 0) throw new Error(`${what} -> ${rc}`);
}
const outPtr = () => new BigUint64Array(1);
const deref = (a: BigUint64Array): number => Number(a[0]!);
/** Copies native memory (owned by the engine until its next call) into a JS ArrayBuffer. */
const copy = (at: number, len: number): ArrayBuffer => (len ? toArrayBuffer(at, 0, len).slice(0) : new ArrayBuffer(0));
const cstr = (s: string) => new TextEncoder().encode(s + "\0");
const ID_ZERO = "0".repeat(32);
const idHex = (b: Uint8Array, at: number): string => {
  const h = bytesToHex(b.subarray(at, at + 16));
  return h === ID_ZERO ? "" : h;
};

export interface Keys {
  readonly clientPriv: Uint8Array;
  readonly serverPub: Uint8Array;
  readonly psk: Uint8Array;
  readonly server: number; // BorgIdentity* (private)
  readonly clientPubId: number; // BorgIdentity* (public)
}

export function makeKeys(): Keys {
  const l = L();
  const gen = () => {
    const o = outPtr();
    ok(l.borg_identity_generate(1, null, ptr(o)), "identity_generate");
    return deref(o);
  };
  const ser = (id: number, priv: boolean) => {
    const out = new Uint8Array(4096);
    const n = outPtr();
    ok((priv ? l.borg_identity_serialize_private : l.borg_identity_serialize_public)(id, ptr(out), out.length, ptr(n)), "identity_serialize");
    return out.slice(0, deref(n));
  };
  const client = gen();
  const server = gen();
  const clientPriv = ser(client, true);
  const clientPub = ser(client, false);
  l.borg_identity_free(client);
  const pubOut = outPtr();
  ok(l.borg_identity_deserialize_public(ptr(clientPub), clientPub.length, ptr(pubOut)), "deserialize_public");
  const psk = new Uint8Array(32);
  ok(l.borg_psk_generate(ptr(psk)), "psk_generate");
  return { clientPriv, serverPub: ser(server, false), psk, server, clientPubId: deref(pubOut) };
}

// ---- borgd stand-in --------------------------------------------------------------------------

interface ModelBlock {
  seq: bigint;
  text: string;
}

/** Server side of one link: real handshake + AEAD, a one-session model, CommandAck per command. */
export class Daemon {
  readonly sid: Uint8Array;
  readonly blocks = new Map<bigint, ModelBlock>();
  seq = 0n;
  readonly received: { kind: number; payload: Uint8Array }[] = [];
  readonly executed = new Set<string>();
  holdAcks = false;
  onPing: (() => void) | undefined;
  private hs = 0;
  private ch = 0;
  private stage = 0;
  private rx = new Uint8Array(0);
  private out: Uint8Array[] = [];
  private snapshots = 0;
  private applied = 0n;

  constructor(
    private readonly keys: Keys,
    sid: Uint8Array,
  ) {
    this.sid = sid;
  }

  reset(): void {
    const l = L();
    if (this.hs) l.borg_handshake_free(this.hs);
    if (this.ch) l.borg_aead_free(this.ch);
    this.hs = this.ch = this.stage = 0;
    this.rx = new Uint8Array(0);
    this.out = [];
  }

  take(): Uint8Array | undefined {
    if (!this.out.length) return undefined;
    const all = new Uint8Array(this.out.reduce((n, b) => n + b.length, 0));
    let at = 0;
    for (const b of this.out.splice(0)) {
      all.set(b, at);
      at += b.length;
    }
    return all;
  }

  feed(bytes: Uint8Array): void {
    const l = L();
    const rx = new Uint8Array(this.rx.length + bytes.length);
    rx.set(this.rx);
    rx.set(bytes, this.rx.length);
    this.rx = rx;
    for (;;) {
      if (this.stage < 2) {
        if (this.rx.length < 2) return;
        const n = this.rx[0]! | (this.rx[1]! << 8);
        if (this.rx.length < 2 + n) return;
        const rec = this.rx.slice(2, 2 + n);
        this.rx = this.rx.slice(2 + n);
        if (this.stage === 0) {
          const hs = outPtr();
          ok(l.borg_handshake_new_server(this.keys.server, this.keys.clientPubId, ptr(this.keys.psk), ptr(hs)), "handshake_new_server");
          this.hs = deref(hs);
          const sh = new Uint8Array(8192 + 2);
          const shl = outPtr();
          ok(l.borg_handshake_server_respond(this.hs, ptr(rec), rec.length, ptr(sh, 2), sh.length - 2, ptr(shl)), "server_respond");
          const len = deref(shl);
          sh[0] = len & 0xff;
          sh[1] = len >> 8;
          this.out.push(sh.slice(0, len + 2));
          this.stage = 1;
        } else {
          const ch = outPtr();
          ok(l.borg_handshake_server_finish(this.hs, ptr(rec), rec.length, ptr(ch)), "server_finish");
          l.borg_handshake_free(this.hs);
          this.hs = 0;
          this.ch = deref(ch);
          this.stage = 2;
        }
        continue;
      }
      if (this.rx.length < 16) return;
      const n = (this.rx[4]! | (this.rx[5]! << 8)) + 32;
      if (this.rx.length < n) return;
      const wire = this.rx.slice(0, n);
      this.rx = this.rx.slice(n);
      const hdr = new Uint8Array(16);
      const pt = new Uint8Array(65536);
      const pl = outPtr();
      ok(l.borg_aead_open(this.ch, ptr(wire), wire.length, ptr(hdr), ptr(pt), pt.length, ptr(pl)), "aead_open");
      const [flags, lane, kind] = [hdr[12]!, hdr[13]!, hdr[14]!];
      let payload = pt.slice(0, deref(pl));
      if (flags & 1) {
        const z = new Uint8Array(65536);
        const zl = outPtr();
        ok(l.borg_zstd_decompress(ptr(payload), payload.length, ptr(z), z.length, ptr(zl)), "zstd_decompress");
        payload = z.slice(0, deref(zl));
      }
      P.decodeFrame(kind, lane, payload); // everything the engine sends is valid Cap'n Proto v2
      this.handle(kind, payload);
    }
  }

  send(kind: number, payload: Uint8Array): void {
    const lane = P.MESSAGES.get(kind)!.lane;
    const out = new Uint8Array(payload.length + 32);
    const n = outPtr();
    ok(L().borg_aead_seal(this.ch, lane, kind, 0, 0, ptr(payload), payload.length, ptr(out), out.length, ptr(n)), "aead_seal");
    this.out.push(out.slice(0, deref(n)));
  }

  // ---- model ----

  summary(title: string, updatedAtMs: number): void {
    this.send(P.Kind.SessionSummary, encodeMessage(P.SessionSummaryBuilder, P.Kind.SessionSummary, (b) => void b.setSessionId(this.sid).setTitle(title).setUpdatedAtMs(BigInt(updatedAtMs))));
  }

  /** Appends to a block (creating it); deliver=false simulates a lost frame. */
  append(blockId: bigint, text: string, deliver = true): void {
    const seq = ++this.seq;
    const prev = this.blocks.get(blockId);
    this.blocks.set(blockId, { seq, text: (prev?.text ?? "") + text });
    if (!deliver) return;
    this.send(
      P.Kind.RenderBlockDelta,
      encodeMessage(P.RenderBlockDeltaBuilder, P.Kind.RenderBlockDelta, (b) =>
        void b.setSessionId(this.sid).setBlockId(blockId).setSeq(seq).setOp(P.DeltaOp.appendText).setText(text),
      ),
    );
  }

  commit(blockId: bigint, text: string, turnId: bigint): void {
    const seq = ++this.seq;
    this.blocks.set(blockId, { seq, text });
    this.send(
      P.Kind.RenderBlockCommit,
      encodeMessage(P.RenderBlockCommitBuilder, P.Kind.RenderBlockCommit, (b) => {
        b.setSessionId(this.sid).setBlockId(blockId).setSeq(seq).setTurnId(turnId);
        b.initBlock().initMarkdown().setText(text);
      }),
    );
  }

  approval(approvalId: Uint8Array, token: Uint8Array): void {
    this.send(
      P.Kind.ApprovalRequested,
      encodeMessage(P.ApprovalRequestedBuilder, P.Kind.ApprovalRequested, (b) =>
        void b
          .setSessionId(this.sid)
          .setApprovalId(approvalId)
          .setTurnId(3n)
          .setTitle("Run rm")
          .setDetail("rm -rf build")
          .setRisk(P.RiskLevel.high)
          .setConfirmationToken(token)
          .setExpiresAtMs(2_000_000_000_000n),
      ),
    );
  }

  private snapshot(from: bigint): void {
    const id = ++this.snapshots;
    const newer = [...this.blocks.entries()].filter(([, b]) => b.seq > from).sort((a, b) => (a[0] < b[0] ? -1 : 1));
    this.send(P.Kind.SnapshotBegin, encodeMessage(P.SnapshotBeginBuilder, P.Kind.SnapshotBegin, (b) => void b.setSessionId(this.sid).setSnapshotId(id).setBlockCount(newer.length).setBaseSeq(from)));
    newer.forEach(([blockId, blk], i) =>
      this.send(
        P.Kind.SnapshotChunk,
        encodeMessage(P.SnapshotChunkBuilder, P.Kind.SnapshotChunk, (b) => {
          b.setSessionId(this.sid).setSnapshotId(id).setIndex(i).setBlockId(blockId).setSeq(blk.seq);
          b.initBlock().initMarkdown().setText(blk.text);
        }),
      ),
    );
    this.send(P.Kind.SnapshotEnd, encodeMessage(P.SnapshotEndBuilder, P.Kind.SnapshotEnd, (b) => void b.setSessionId(this.sid).setSnapshotId(id).setLastSeq(this.seq)));
  }

  private handle(kind: number, payload: Uint8Array): void {
    this.received.push({ kind, payload });
    const lane = P.MESSAGES.get(kind)!.lane;
    switch (kind) {
      case P.Kind.Hello:
        this.send(
          P.Kind.Welcome,
          encodeMessage(P.WelcomeBuilder, P.Kind.Welcome, (b) => {
            b.setProtoVersion(P.PROTO_VERSION).setServerVersion("borgd/ffi").setHostId(new Uint8Array(16).fill(7)).setDaemonEpoch(99n);
            b.setHeartbeatMs(15000).setInitialCreditBytes(262144).setResumeToken(new TextEncoder().encode("resume-me"));
          }),
        );
        return;
      case P.Kind.SubscribeSession: {
        const m = P.SubscribeSession.decode(lane, payload);
        if (m.wantSnapshot) this.snapshot(m.hasFromSeq ? m.fromSeq : 0n);
        return;
      }
      case P.Kind.Ping: {
        const m = P.Ping.decode(lane, payload);
        this.onPing?.();
        this.send(P.Kind.Pong, encodeMessage(P.PongBuilder, P.Kind.Pong, (b) => void b.setNonce(m.nonce).setEchoSentAtMs(m.sentAtMs).setServerTimeMs(0n)));
        return;
      }
    }
    if (!P.MESSAGES.get(kind)!.mutating || this.holdAcks) return;
    const cmdId = P.decodeFrame(kind, lane, payload).root().data_(0).slice();
    const dup = this.executed.has(bytesToHex(cmdId));
    this.executed.add(bytesToHex(cmdId));
    const applied = dup ? this.applied : ++this.applied;
    this.send(
      P.Kind.CommandAck,
      encodeMessage(P.CommandAckBuilder, P.Kind.CommandAck, (b) =>
        void b.setClientCmdId(cmdId).setStatus(dup ? P.AckStatus.duplicate : P.AckStatus.accepted).setAppliedSeq(applied),
      ),
    );
  }
}

// ---- the JSI module, over FFI ----------------------------------------------------------------

/**
 * BorgNativeBridge over a real BorgClient*. The host part (what the C++ module does with real
 * sockets) connects every DIAL to `daemon` and pumps bytes until both sides are idle.
 */
export class FfiBridge implements BorgNativeBridge {
  readonly c: number;
  /** Test clock offset added to Date.now() (the engine's now_ms). */
  skewMs = 0;
  /** Every converted event, in poll order. */
  readonly events: BorgNativeEvent[] = [];
  private listener: ((e: BorgNativeEvent) => void) | null = null;
  private gen: bigint | undefined;
  private readonly keep: unknown[];
  private readonly ev = new Uint8Array(184);
  private readonly unit = new Uint8Array(65567);

  constructor(
    keys: Keys,
    dbPath: string,
    readonly daemon: Daemon,
  ) {
    const db = cstr(dbPath);
    const version = cstr("ffi-test/2");
    const cfg = new Uint8Array(184);
    const dv = new DataView(cfg.buffer);
    const setPtr = (off: number, b: Uint8Array) => dv.setBigUint64(off, BigInt(ptr(b)), true);
    setPtr(0, db);
    setPtr(8, keys.clientPriv);
    dv.setBigUint64(16, BigInt(keys.clientPriv.length), true);
    setPtr(24, keys.serverPub);
    dv.setBigUint64(32, BigInt(keys.serverPub.length), true);
    setPtr(72, keys.psk);
    setPtr(88, version);
    dv.setBigUint64(104, 42n, true); // jitter_seed
    dv.setUint16(176, P.Platform.android, true);
    this.keep = [db, version, cfg];
    const out = outPtr();
    ok(L().borg_client_new(ptr(cfg), ptr(out)), "borg_client_new");
    this.c = deref(out);
  }

  now(): bigint {
    return BigInt(Date.now() + this.skewMs);
  }

  free(): void {
    L().borg_client_free(this.c);
  }

  // ---- BorgNativeBridge ----

  start(): void {
    this.run(L().borg_client_start(this.c, this.now()));
  }
  stop(): void {
    this.run(L().borg_client_stop(this.c, this.now()));
  }
  notifyNetworkChange(): void {
    this.run(L().borg_client_notify_network_change(this.c, this.now()));
  }
  setRoute(route: number, enabled: boolean): number {
    return this.run(L().borg_client_set_route(this.c, route, enabled ? 1 : 0));
  }
  enqueueCommand(kind: number, clientCmdIdHex: string, capnp: ArrayBuffer): number {
    const id = clientCmdIdHex ? hexToBytes(clientCmdIdHex) : null;
    const bytes = new Uint8Array(capnp);
    return this.run(L().borg_client_enqueue_command(this.c, kind, id && ptr(id), ptr(bytes), bytes.length, this.now()));
  }
  subscribe(sessionIdHex: string, wantSnapshot: boolean, fromSeq: string): number {
    return this.run(L().borg_client_subscribe(this.c, ptr(hexToBytes(sessionIdHex)), wantSnapshot ? 1 : 0, BigInt(fromSeq), this.now()));
  }
  unsubscribe(sessionIdHex: string): number {
    return this.run(L().borg_client_unsubscribe(this.c, ptr(hexToBytes(sessionIdHex)), this.now()));
  }
  requestSnapshot(sessionIdHex: string, fromSeq: string): number {
    return this.run(L().borg_client_request_snapshot(this.c, ptr(hexToBytes(sessionIdHex)), BigInt(fromSeq), this.now()));
  }

  cachedSessions(): readonly BorgNativeCachedSession[] {
    const arr = outPtr();
    const count = outPtr();
    ok(L().borg_client_cached_sessions(this.c, ptr(arr), ptr(count)), "cached_sessions");
    const n = deref(count);
    if (!n) return [];
    const raw = new Uint8Array(copy(deref(arr), n * 72));
    const dv = new DataView(raw.buffer);
    const out: BorgNativeCachedSession[] = [];
    for (let i = 0; i < n; i++) {
      const o = i * 72;
      const sumPtr = Number(dv.getBigUint64(o, true));
      const sumLen = Number(dv.getBigUint64(o + 8, true));
      out.push({
        sessionIdHex: bytesToHex(raw.subarray(o + 56, o + 72)),
        ...(sumPtr ? { summaryCapnp: copy(sumPtr, sumLen) } : {}),
        updatedAtMs: Number(dv.getBigUint64(o + 16, true)),
        lastAppliedSeq: dv.getBigUint64(o + 24, true).toString(),
        syncState: dv.getUint32(o + 32, true),
        subscribed: dv.getUint32(o + 36, true) !== 0,
        turnState: dv.getUint32(o + 40, true),
        unread: dv.getUint32(o + 44, true),
        pendingApprovals: dv.getUint32(o + 48, true),
        archived: dv.getUint32(o + 52, true) !== 0,
      });
    }
    return out;
  }

  cachedBlocks(sessionIdHex: string): { readonly lastAppliedSeq: string; readonly blocks: readonly BorgNativeCachedBlock[] } {
    const arr = outPtr();
    const count = outPtr();
    const last = outPtr();
    const rc = L().borg_client_cached_blocks(this.c, ptr(hexToBytes(sessionIdHex)), ptr(arr), ptr(count), ptr(last));
    if (rc === -12) return { lastAppliedSeq: "0", blocks: [] };
    ok(rc, "cached_blocks");
    const n = deref(count);
    const blocks: BorgNativeCachedBlock[] = [];
    if (n) {
      const dv = new DataView(copy(deref(arr), n * 32));
      for (let i = 0; i < n; i++) {
        const o = i * 32;
        blocks.push({
          blockCapnp: copy(Number(dv.getBigUint64(o, true)), Number(dv.getBigUint64(o + 8, true))),
          blockId: dv.getBigUint64(o + 16, true).toString(),
          seq: dv.getBigUint64(o + 24, true).toString(),
        });
      }
    }
    return { lastAppliedSeq: last[0]!.toString(), blocks };
  }

  stats(): BorgNativeStats {
    const raw = new BigUint64Array(25);
    ok(L().borg_client_stats(this.c, ptr(raw)), "stats");
    const count = new Uint32Array(1);
    ok(L().borg_client_outbox_count(this.c, ptr(count)), "outbox_count");
    const lanes = (at: number) => [0, 1, 2, 3].map((i) => Number(raw[at + i]!)) as unknown as readonly [number, number, number, number];
    return {
      framesTx: lanes(0),
      framesRx: lanes(4),
      bytesQueued: lanes(8),
      deltasApplied: Number(raw[16]!),
      snapshotsApplied: Number(raw[19]!),
      resyncs: Number(raw[21]!),
      srttMs: Number(raw[24]!),
      outboxCount: count[0]!,
    };
  }

  setListener(listener: ((event: BorgNativeEvent) => void) | null): void {
    this.listener = listener;
  }

  // ---- host loop ----

  /** Socket readiness: delivers whatever the daemon wrote. */
  pump(): void {
    this.run(0);
  }

  /** Drains events and wire units on both sides until nothing moves; returns rc unchanged. */
  private run(rc: number): number {
    const l = L();
    for (let progress = true; progress; ) {
      progress = false;
      while (l.borg_client_poll_event(this.c, ptr(this.ev)) === 0) {
        progress = true;
        const e = this.readEvent();
        if (e.type === 2) {
          // BORG_EV_DIAL: "connect" the route to the in-process daemon.
          this.gen = BigInt(e.linkGen);
          this.daemon.reset();
          ok(l.borg_client_transport_connected(this.c, this.gen, this.now()), "transport_connected");
        } else if (e.type === 3) {
          this.gen = undefined;
          this.daemon.reset();
        }
        this.events.push(e);
        this.listener?.(e);
      }
      const n = outPtr();
      while (this.gen !== undefined && l.borg_client_poll_transmit(this.c, this.now(), ptr(this.unit), this.unit.length, ptr(n)) === 0) {
        progress = true;
        this.daemon.feed(this.unit.slice(0, deref(n)));
      }
      const back = this.daemon.take();
      if (back && this.gen !== undefined) {
        progress = true;
        l.borg_client_transport_recv(this.c, this.gen, ptr(back), back.length, this.now());
      }
    }
    return rc;
  }

  /** BorgClientEvent -> BorgNativeEvent, the conversion the JSI module performs. */
  private readEvent(): BorgNativeEvent {
    const b = this.ev;
    const dv = new DataView(b.buffer);
    const u64s = (o: number) => dv.getBigUint64(o, true).toString();
    const capnpPtr = Number(dv.getBigUint64(48, true));
    const capnpLen = Number(dv.getBigUint64(56, true));
    const ids = { sessionIdHex: idHex(b, 120), cmdIdHex: idHex(b, 136), approvalIdHex: idHex(b, 152), resultIdHex: idHex(b, 168) };
    return {
      type: dv.getUint32(64, true),
      linkGen: u64s(0),
      seq: u64s(8),
      blockId: u64s(16),
      turnId: u64s(24),
      expiresAtMs: Number(dv.getBigUint64(32, true)),
      daemonEpoch: u64s(40),
      state: dv.getUint32(68, true),
      prevState: dv.getUint32(72, true),
      route: dv.getUint32(76, true),
      status: dv.getInt32(80, true),
      kind: dv.getUint32(84, true),
      lane: dv.getUint32(88, true),
      risk: dv.getUint32(92, true),
      ackStatus: dv.getUint32(96, true),
      hasErrorCode: dv.getUint32(100, true) !== 0,
      errorCode: dv.getUint32(104, true),
      heartbeatMs: dv.getUint32(108, true),
      initialCredit: dv.getUint32(112, true),
      ...Object.fromEntries(Object.entries(ids).filter(([, h]) => h !== "")),
      ...(capnpPtr ? { capnp: copy(capnpPtr, capnpLen) } : {}),
    };
  }
}
