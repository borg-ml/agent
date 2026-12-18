// In-memory stand-in for globalThis.__borgNativeClient plus daemon frame builders.
import * as P from "@borg/client";
import { bytesToHex, decodePairingUri, encodeMessage as enc, encodePairingUri, type BorgNativeCachedBlock, type BorgNativeCachedSession, type BorgNativeEvent, type BorgNativeStats } from "@borg/client";
import type { BorgJsiGlobal, BorgNativeConfig, Bytes, NativeIdentity, NativeOsModule, NativePairing, NativePushWake } from "../src/native/bridge.ts";

export const sid = (n: number): Uint8Array => new Uint8Array(16).fill(n);
export const sidHex = (n: number): string => bytesToHex(sid(n));
export const buf = (u: Uint8Array): ArrayBuffer => u.slice().buffer;

export type BlockFill = (b: P.RenderBlockBuilder) => void;
export const md = (text: string): BlockFill => (b) => void b.initMarkdown().setText(text);

/** Standalone single-segment RenderBlock message, as the engine cache returns it. */
export function blockBytes(fill: BlockFill): ArrayBuffer {
  const b = new P.Builder();
  fill(new P.RenderBlockBuilder(b.root(1, 1)));
  const out = b.bytes().slice(0, b.used);
  const dv = new DataView(out.buffer);
  dv.setUint32(0, 0, true);
  dv.setUint32(4, (b.used - 8) / 8, true);
  return out.buffer;
}

export const frames = {
  welcome: () => enc(P.WelcomeBuilder, P.Kind.Welcome, (b) => void b.setProtoVersion(2).setServerVersion("test").setHostId(sid(9)).setHeartbeatMs(15000)),
  summary: (s: number, title: string, updatedAtMs: number, state = 0) =>
    enc(P.SessionSummaryBuilder, P.Kind.SessionSummary, (b) => void b.setSessionId(sid(s)).setTitle(title).setUpdatedAtMs(BigInt(updatedAtMs)).setState(state)),
  approval: (s: number, approvalId: Uint8Array, token: Uint8Array, opts: { expiresAtMs?: number; risk?: number; title?: string; detail?: string; toolName?: string } = {}) =>
    enc(P.ApprovalRequestedBuilder, P.Kind.ApprovalRequested, (b) => {
      void b
        .setSessionId(sid(s))
        .setApprovalId(approvalId)
        .setTurnId(3n)
        .setTitle(opts.title ?? "Run rm")
        .setDetail(opts.detail ?? "rm -rf build")
        .setRisk(opts.risk ?? P.RiskLevel.high)
        .setConfirmationToken(token)
        .setExpiresAtMs(BigInt(opts.expiresAtMs ?? 2_000_000_000_000));
      if (opts.toolName !== undefined) b.setToolName(opts.toolName);
    }),
  ack: (cmdId: Uint8Array, status: number, appliedSeq = 0n) => enc(P.CommandAckBuilder, P.Kind.CommandAck, (b) => void b.setClientCmdId(cmdId).setStatus(status).setAppliedSeq(appliedSeq)),
  turn: (s: number, turnId: bigint, state: number) => enc(P.TurnStateChangedBuilder, P.Kind.TurnStateChanged, (b) => void b.setSessionId(sid(s)).setTurnId(turnId).setState(state)),
};

export function ev(type: number, over: Partial<BorgNativeEvent> = {}): BorgNativeEvent {
  return {
    type,
    linkGen: "1",
    seq: "0",
    blockId: "0",
    turnId: "0",
    expiresAtMs: 0,
    daemonEpoch: "0",
    state: 0,
    prevState: 0,
    route: 255,
    status: 0,
    kind: 0,
    lane: 0,
    risk: 0,
    ackStatus: 0,
    hasErrorCode: false,
    errorCode: 0,
    heartbeatMs: 0,
    initialCredit: 0,
    ...over,
  };
}

export function cachedSession(n: number, title: string, updatedAtMs: number, subscribed: boolean, lastSeq = 0, state = 0): BorgNativeCachedSession {
  return {
    sessionIdHex: sidHex(n),
    summaryCapnp: buf(frames.summary(n, title, updatedAtMs, state)),
    updatedAtMs,
    lastAppliedSeq: String(lastSeq),
    syncState: 0,
    subscribed,
    turnState: state,
    unread: 0,
    pendingApprovals: 0,
    archived: false,
  };
}

const toBytes = (b: Bytes): Uint8Array => (b instanceof Uint8Array ? b : new Uint8Array(b));

/** Records every call in order; serves a mutable engine cache; seals push wakes to a psk+device. */
export class FakeJsi implements BorgJsiGlobal {
  readonly log: string[] = [];
  configs: BorgNativeConfig[] = [];
  configureRc = 0;
  sessions: BorgNativeCachedSession[] = [];
  blocks = new Map<string, { lastAppliedSeq: string; blocks: BorgNativeCachedBlock[] }>();
  listener: ((e: BorgNativeEvent) => void) | null = null;
  readonly enqueued: { kind: number; cmdId: string; capnp: Uint8Array }[] = [];
  readonly routes: [number, boolean][] = [];
  readonly snapshots: [string, string][] = [];
  /** generateIdentity() calls as [suite, deviceIdHex]. */
  readonly identities: [number, string][] = [];
  stat: BorgNativeStats = { framesTx: [0, 0, 0, 0], framesRx: [0, 0, 0, 0], bytesQueued: [0, 0, 0, 0], deltasApplied: 0, snapshotsApplied: 0, resyncs: 0, srttMs: 0, outboxCount: 0 };
  private readonly sealed = new Map<string, { psk: string; device: string; wake: NativePushWake }>();

  configure(config: BorgNativeConfig): number {
    this.log.push("configure");
    this.configs.push(config);
    return this.configureRc;
  }
  start(): void {
    this.log.push("start");
  }
  stop(): void {
    this.log.push("stop");
  }
  notifyNetworkChange(): void {
    this.log.push("network");
  }
  setRoute(route: number, enabled: boolean): number {
    this.routes.push([route, enabled]);
    return 0;
  }
  enqueueCommand(kind: number, cmdId: string, capnp: ArrayBuffer): number {
    this.enqueued.push({ kind, cmdId, capnp: new Uint8Array(capnp) });
    if (cmdId) this.stat = { ...this.stat, outboxCount: this.stat.outboxCount + 1 };
    return 0;
  }
  subscribe(id: string, wantSnapshot: boolean, fromSeq: string): number {
    this.log.push(`subscribe ${id} ${wantSnapshot} ${fromSeq}`);
    return 0;
  }
  unsubscribe(id: string): number {
    this.log.push(`unsubscribe ${id}`);
    return 0;
  }
  requestSnapshot(id: string, fromSeq: string): number {
    this.snapshots.push([id, fromSeq]);
    return 0;
  }
  cachedSessions(): readonly BorgNativeCachedSession[] {
    this.log.push("cachedSessions");
    return this.sessions;
  }
  cachedBlocks(id: string) {
    return this.blocks.get(id) ?? { lastAppliedSeq: "0", blocks: [] };
  }
  stats(): BorgNativeStats {
    return this.stat;
  }
  setListener(l: ((e: BorgNativeEvent) => void) | null): void {
    this.listener = l;
  }
  decodePairingUri(uri: string): NativePairing {
    const i = decodePairingUri(uri);
    return {
      version: i.version,
      suite: i.suite,
      hostIdHex: bytesToHex(i.hostId),
      rootPubkeySha256Hex: bytesToHex(i.rootPubkeySha256),
      psk: buf(i.psk),
      expiresMs: i.expiresMs.toString(),
      relayUrl: i.relayUrl,
      lanHint: i.lanHint,
      tailscaleHint: i.tailscaleHint,
      hostLabel: i.hostLabel,
    };
  }
  /** Distinct 88-byte private form per call, bound to the given (or a minted) device id. */
  generateIdentity(suite = 1, deviceIdHex?: string): NativeIdentity {
    const device = deviceIdHex ?? sidHex(0x40 + this.identities.length);
    this.identities.push([suite, device]);
    const n = this.identities.length;
    return { identityPrivate: buf(new Uint8Array(88).fill(n)), identityPublic: buf(new Uint8Array(64).fill(0x80 + n)), deviceIdHex: device };
  }
  /** Test side of borg_push_seal_wake: returns the opaque base64url blob. */
  seal(psk: Uint8Array, deviceIdHex: string, wake: NativePushWake): string {
    const blob = `blob${this.sealed.size}AAAA`;
    this.sealed.set(blob, { psk: bytesToHex(psk), device: deviceIdHex, wake });
    return blob;
  }
  openPushWake(psk: Bytes, deviceIdHex: string, blob: Bytes | string): NativePushWake {
    const key = typeof blob === "string" ? blob : new TextDecoder().decode(toBytes(blob));
    const s = this.sealed.get(key);
    if (!s || s.psk !== bytesToHex(toBytes(psk)) || s.device !== deviceIdHex) throw new Error("BorgNativeClient.openPushWake: authentication failed (-4)");
    return s.wake;
  }

  emit(e: BorgNativeEvent): void {
    this.listener!(e);
  }
  cache(n: number, lastSeq: number, fills: BlockFill[]): void {
    this.blocks.set(sidHex(n), { lastAppliedSeq: String(lastSeq), blocks: fills.map((f, i) => ({ blockId: String(i + 1), seq: String(i + 1), blockCapnp: blockBytes(f) })) });
  }
  goOnline(route = 1): void {
    this.emit(ev(P.BorgEventType.linkState, { state: 1, prevState: 0, route }));
    this.emit(ev(P.BorgEventType.linkState, { state: 2, prevState: 1, route }));
    this.emit(ev(P.BorgEventType.linkState, { state: 3, prevState: 2, route }));
    this.emit(ev(P.BorgEventType.welcome, { kind: P.Kind.Welcome, capnp: buf(frames.welcome()) }));
  }
  /** Engine SYNC_STATE -> live at `seq` for a subscribed session. */
  live(n: number, seq: number): void {
    this.emit(ev(P.BorgEventType.syncState, { sessionIdHex: sidHex(n), state: 2, prevState: 0, seq: String(seq) }));
  }
  goOffline(): void {
    this.emit(ev(P.BorgEventType.linkState, { state: 4, prevState: 3, route: 255 }));
  }
  /** Daemon frame delivered through the engine (approval, ack, summary, turn state). */
  frame(type: number, kind: number, payload: Uint8Array, over: Partial<BorgNativeEvent> = {}): void {
    this.emit(ev(type, { kind, capnp: buf(payload), ...over }));
  }
}

/** Records the TurboModule's OS calls; setPushWakeKeys resolves to `keysResult` or rejects with it. */
export class FakeOs implements NativeOsModule {
  readonly calls: unknown[][] = [];
  keysResult: boolean | Error = true;
  install(): boolean {
    this.calls.push(["install"]);
    return true;
  }
  async setPushWakeKeys(pskBase64: string, deviceIdHex: string): Promise<boolean> {
    this.calls.push(["setPushWakeKeys", pskBase64, deviceIdHex]);
    if (this.keysResult instanceof Error) throw this.keysResult;
    return this.keysResult;
  }
  updateStatusWidget(...a: [string, number, number, number]): void {
    this.calls.push(["updateStatusWidget", ...a]);
  }
  updateLiveActivity(...a: [string, string, number, number, number]): void {
    this.calls.push(["updateLiveActivity", ...a]);
  }
  endLiveActivity(sessionIdHex: string): void {
    this.calls.push(["endLiveActivity", sessionIdHex]);
  }
  take(): unknown[][] {
    return this.calls.splice(0);
  }
}

export const PSK = new Uint8Array(32).map((_, i) => (i * 7 + 1) & 0xff);
export const ROOT = new Uint8Array(32).map((_, i) => (i * 13 + 5) & 0xff);

export function pairingUri(over: Partial<P.PairInfo> = {}): string {
  return encodePairingUri({
    version: 2,
    suite: P.PAIR_SUITE_STANDARD,
    hostId: sid(9),
    rootPubkeySha256: ROOT,
    psk: PSK,
    expiresMs: 4_000_000_000_000n,
    relayUrl: "wss://relay.borg.dev/v2/connect",
    lanHint: "192.168.1.20:7443",
    tailscaleHint: "[fd7a:115c:a1e0::1]:7443",
    hostLabel: "studio",
    ...over,
  });
}
