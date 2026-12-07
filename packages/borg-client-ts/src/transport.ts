// Transports deliver Borg Protocol v2 frames (16-byte header + Cap'n Proto payload) between a
// BorgClient and borgd. All of them share the Hello/Welcome negotiation in HandshakingTransport:
// the link only reports "online" after a valid Welcome. Implementations:
//   WebSocketTransport  browser/Bun/Node binary WebSocket (TLS via wss://), reconnect backoff with
//                       jitter, Ping/Pong liveness, DPoP auth hook, GrantCredit receive window.
//   NativeJsiTransport  React Native / Expo JSI TurboModule over native/borg_client (C owns the PQC
//                       channel, 4-lane mux, SQLite cache and route failover).
//   LoopbackTransport   in-memory, deterministic, fault-injecting transport for tests.
import * as P from "./proto.ts";
import { encodeMessage, FrameError, isDaemonToClientKind, packEnvelope, unpackEnvelope } from "./proto.ts";
import { BackpressureError, type OutboundFrame } from "./qos.ts";
import { isLinkTransitionAllowed, LINK_STATES, ROUTE_KINDS, type LinkState, type RouteKind } from "./types.ts";

export interface TransportFrame {
  readonly kind: number;
  readonly lane: number;
  readonly flags: number;
  readonly streamId: number;
  readonly seq: bigint;
  readonly payload: Uint8Array;
}

export interface LinkInfo {
  readonly state: LinkState;
  readonly prev: LinkState;
  readonly route?: RouteKind;
  readonly cause?: string;
}

export interface BorgTransport {
  readonly state: LinkState;
  readonly route: RouteKind | undefined;
  connect(): void;
  disconnect(): void;
  /** Sends one frame; only valid while online. */
  sendFrame(frame: OutboundFrame): void;
  onFrame(listener: (frame: TransportFrame) => void): () => void;
  onStateChange(listener: (info: LinkInfo) => void): () => void;
  /** Wi-Fi/LTE handoff, OS wake or app foreground. */
  notifyNetworkChanged(): void;
  /** Bytes handed to the transport but not yet written; the client stops pumping above its high-water mark. */
  bufferedAmount(): number;
}

export interface Clock {
  now(): number;
  setTimeout(fn: () => void, ms: number): unknown;
  clearTimeout(handle: unknown): void;
}

export const systemClock: Clock = {
  now: () => Date.now(),
  setTimeout: (fn, ms) => globalThis.setTimeout(fn, ms),
  clearTimeout: (h) => globalThis.clearTimeout(h as ReturnType<typeof setTimeout>),
};

export interface HelloOptions {
  readonly platform: number;
  readonly clientVersion: string;
  readonly renderCaps?: number;
  readonly deviceName?: string;
  /** Last event seq the client applied across sessions, for daemon-side resume. */
  readonly lastEventSeq?: () => bigint | undefined;
}

export class TransportError extends Error {
  constructor(readonly code: "not_online" | "protocol" | "closed", message: string) {
    super(message);
    this.name = "TransportError";
  }
}

const AUTH_ERRORS: ReadonlySet<number> = new Set([P.ErrorCode.unauthorized, P.ErrorCode.invalidToken]);

/** Shared listener plumbing, guarded link FSM and Hello/Welcome negotiation. */
export abstract class HandshakingTransport implements BorgTransport {
  private linkState: LinkState = "disconnected";
  protected currentRoute: RouteKind | undefined;
  private readonly frameListeners = new Set<(f: TransportFrame) => void>();
  private readonly stateListeners = new Set<(i: LinkInfo) => void>();
  protected resumeToken: Uint8Array | undefined;

  constructor(protected readonly hello: HelloOptions) {}

  get state(): LinkState {
    return this.linkState;
  }
  get route(): RouteKind | undefined {
    return this.currentRoute;
  }

  abstract connect(): void;
  abstract disconnect(): void;
  abstract notifyNetworkChanged(): void;
  abstract bufferedAmount(): number;
  /** Writes one frame to the underlying link (any state past dialing). */
  protected abstract writeFrame(frame: OutboundFrame): void;
  /** Drops the current link attempt and lets the implementation retry. */
  protected abstract linkFailed(cause: string): void;
  /** Stops retrying: credentials/version are not acceptable to the daemon. */
  protected abstract authFailed(cause: string): void;

  onFrame(listener: (f: TransportFrame) => void): () => void {
    this.frameListeners.add(listener);
    return () => void this.frameListeners.delete(listener);
  }

  onStateChange(listener: (i: LinkInfo) => void): () => void {
    this.stateListeners.add(listener);
    return () => void this.stateListeners.delete(listener);
  }

  sendFrame(frame: OutboundFrame): void {
    if (this.linkState !== "online") throw new TransportError("not_online", `cannot send while ${this.linkState}`);
    this.writeFrame(frame);
  }

  protected setState(to: LinkState, cause?: string): void {
    const prev = this.linkState;
    if (prev === to && to !== "dialing") return;
    if (!isLinkTransitionAllowed(prev, to)) throw new Error(`illegal link transition ${prev} -> ${to}`);
    this.linkState = to;
    const info: LinkInfo = { state: to, prev, ...(this.currentRoute ? { route: this.currentRoute } : {}), ...(cause ? { cause } : {}) };
    for (const l of [...this.stateListeners]) l(info);
  }

  /** Lower layer is up: send Hello and wait for Welcome. */
  protected beginHandshake(): void {
    this.setState("handshaking");
    const h = this.hello;
    const last = h.lastEventSeq?.();
    const token = this.resumeToken;
    const payload = encodeMessage(P.HelloBuilder, P.Kind.Hello, (b) => {
      b.setProtoMin(P.PROTO_VERSION).setProtoMax(P.PROTO_VERSION).setPlatform(h.platform).setClientVersion(h.clientVersion);
      b.setRenderCaps(h.renderCaps ?? 0);
      if (h.deviceName !== undefined) b.setDeviceName(h.deviceName);
      if (token) b.setResumeToken(token);
      if (last !== undefined) b.setHasLastEventSeq(true).setLastEventSeq(last);
    });
    this.writeFrame({ kind: P.Kind.Hello, lane: P.Lane.l0Control, payload });
  }

  /** Feeds one decoded inbound frame through negotiation and to listeners. */
  protected receive(f: TransportFrame): void {
    const state = this.linkState;
    if (state !== "handshaking" && state !== "online") return;
    if (P.MESSAGES.has(f.kind) && !isDaemonToClientKind(f.kind)) {
      this.linkFailed(`daemon sent client kind ${f.kind}`);
      return;
    }
    if (state === "handshaking") {
      if (f.kind === P.Kind.ProtocolError) {
        this.handleProtocolError(f);
        return;
      }
      if (f.kind !== P.Kind.Welcome) {
        this.linkFailed(`expected Welcome, got kind ${f.kind}`);
        return;
      }
      let w: P.Welcome;
      try {
        w = P.Welcome.decode(f.lane, f.payload);
      } catch (e) {
        this.linkFailed(`bad Welcome: ${(e as Error).message}`);
        return;
      }
      if (w.protoVersion !== P.PROTO_VERSION) {
        this.authFailed(`daemon speaks protocol ${w.protoVersion}`);
        return;
      }
      if (w.hasResumeToken) this.resumeToken = w.resumeToken.slice();
      this.onWelcome(w);
      this.emit(f);
      this.setState("online");
      return;
    }
    this.emit(f);
    if (f.kind === P.Kind.ProtocolError) this.handleProtocolError(f);
  }

  private handleProtocolError(f: TransportFrame): void {
    let e: P.ProtocolError;
    try {
      e = P.ProtocolError.decode(f.lane, f.payload);
    } catch {
      return;
    }
    if (this.linkState === "handshaking") this.emit(f);
    if (AUTH_ERRORS.has(e.code)) this.authFailed(`daemon: ${e.message || "unauthorized"}`);
    else if (e.fatal) this.linkFailed(`daemon fatal error ${e.code}: ${e.message}`);
  }

  /** Hook for per-link parameters from Welcome (heartbeat, credit window). */
  protected onWelcome(_w: P.Welcome): void {}

  private emit(f: TransportFrame): void {
    for (const l of [...this.frameListeners]) l(f);
  }
}

// ---- WebSocket ---------------------------------------------------------------------------------

/** The subset of the WHATWG WebSocket used here (browser, Bun, Node >= 22, React Native). */
export interface WebSocketLike {
  binaryType: string;
  readonly bufferedAmount: number;
  onopen: ((ev: unknown) => void) | null;
  onmessage: ((ev: { data: unknown }) => void) | null;
  onclose: ((ev: { code?: number; reason?: string }) => void) | null;
  onerror: ((ev: unknown) => void) | null;
  send(data: Uint8Array): void;
  close(code?: number, reason?: string): void;
}

export interface WebSocketAuth {
  readonly url?: string;
  readonly protocols?: readonly string[];
  /** Honoured by Bun/Node/React Native WebSocket constructors; browsers cannot set headers (use protocols or url). */
  readonly headers?: Readonly<Record<string, string>>;
}

export interface WebSocketTransportOptions {
  readonly url: string | (() => string | Promise<string>);
  readonly hello: HelloOptions;
  /** Called on every dial: mint a fresh DPoP proof / bearer token for this connection. */
  readonly auth?: (url: string) => WebSocketAuth | Promise<WebSocketAuth>;
  readonly route?: RouteKind;
  readonly webSocketFactory?: (url: string, protocols: readonly string[], headers: Readonly<Record<string, string>> | undefined) => WebSocketLike;
  readonly clock?: Clock;
  readonly random?: () => number;
  readonly backoffBaseMs?: number;
  readonly backoffMaxMs?: number;
  readonly connectTimeoutMs?: number;
  /** Ping interval; default Welcome.heartbeatMs. */
  readonly pingIntervalMs?: number;
  /** Link is dropped after this much silence; default max(12 s, 3 x heartbeat). */
  readonly staleTimeoutMs?: number;
  readonly probeTimeoutMs?: number;
  /** Receive window per lane 1..3 replenished with GrantCredit; default Welcome.initialCreditBytes or 256 KiB. */
  readonly receiveWindowBytes?: number;
}

/** WebSocket close codes treated as credential refusal (no retry). */
const AUTH_CLOSE_CODES: ReadonlySet<number> = new Set([1008, 4401, 4403]);

function defaultFactory(url: string, protocols: readonly string[], headers: Readonly<Record<string, string>> | undefined): WebSocketLike {
  const WS = (globalThis as { WebSocket?: new (url: string, opts?: unknown) => WebSocketLike }).WebSocket;
  if (!WS) throw new Error("no global WebSocket; pass webSocketFactory");
  if (headers && Object.keys(headers).length) return new WS(url, { headers, protocols: [...protocols] });
  return protocols.length ? new WS(url, [...protocols]) : new WS(url);
}

export class WebSocketTransport extends HandshakingTransport {
  private readonly opts: WebSocketTransportOptions;
  private readonly clock: Clock;
  private ws: WebSocketLike | undefined;
  private gen = 0;
  private attempt = 0;
  private txSeq = 0n;
  private rxSeq = 0n;
  private lastRxMs = 0;
  private heartbeatMs = 15000;
  private window = 256 * 1024;
  private readonly consumed = [0, 0, 0, 0];
  private timers = new Map<string, unknown>();
  private pingNonce = 0n;
  /** Last link failure, for diagnostics. */
  lastCause: string | undefined;

  constructor(opts: WebSocketTransportOptions) {
    super(opts.hello);
    this.opts = opts;
    this.clock = opts.clock ?? systemClock;
    this.currentRoute = opts.route ?? "direct_lan";
  }

  connect(): void {
    if (this.state !== "disconnected") return;
    this.attempt = 0;
    void this.dial();
  }

  disconnect(): void {
    this.teardown();
    if (this.state !== "disconnected") this.setState("disconnected", "user");
  }

  notifyNetworkChanged(): void {
    const s = this.state;
    if (s === "backoff" || s === "dialing" || s === "handshaking") {
      this.teardown();
      this.attempt = 0;
      void this.dial();
    } else if (s === "online") {
      const sentAt = this.clock.now();
      this.ping();
      this.timer("probe", this.opts.probeTimeoutMs ?? 2500, () => {
        if (this.lastRxMs <= sentAt) this.linkFailed("network change probe timed out");
      });
    }
  }

  bufferedAmount(): number {
    return this.ws?.bufferedAmount ?? 0;
  }

  /** Sends a fresh DPoP token on the live link (TokenRefresh). */
  refreshToken(dpopToken: string): void {
    this.sendFrame({
      kind: P.Kind.TokenRefresh,
      lane: P.Lane.l0Control,
      payload: encodeMessage(P.TokenRefreshBuilder, P.Kind.TokenRefresh, (b) => void b.setDpopToken(dpopToken)),
    });
  }

  protected writeFrame(f: OutboundFrame): void {
    const ws = this.ws;
    if (!ws) throw new TransportError("closed", "no socket");
    const unit = packEnvelope({ kind: f.kind, lane: f.lane, payload: f.payload, seq: this.txSeq, flags: f.flags ?? 0, streamId: f.streamId ?? 0 });
    this.txSeq++;
    ws.send(unit);
  }

  protected override onWelcome(w: P.Welcome): void {
    this.clearTimer("connect");
    this.attempt = 0;
    this.heartbeatMs = this.opts.pingIntervalMs ?? (w.heartbeatMs || 15000);
    this.window = this.opts.receiveWindowBytes ?? (w.initialCreditBytes || 256 * 1024);
    this.consumed.fill(0);
    this.scheduleHeartbeat();
  }

  protected linkFailed(cause: string): void {
    this.lastCause = cause;
    const s = this.state;
    if (s === "disconnected" || s === "auth_blocked" || s === "backoff") return;
    this.teardown();
    const base = this.opts.backoffBaseMs ?? 500;
    const max = this.opts.backoffMaxMs ?? 30000;
    const exp = Math.min(max, base * 2 ** Math.min(this.attempt, 16));
    const delay = Math.round(exp * (0.5 + 0.5 * (this.opts.random ?? Math.random)()));
    this.attempt++;
    this.setState("backoff", cause);
    this.timer("retry", delay, () => void this.dial());
  }

  protected authFailed(cause: string): void {
    this.lastCause = cause;
    if (this.state === "disconnected" || this.state === "auth_blocked") return;
    this.teardown();
    this.setState("auth_blocked", cause);
  }

  private async dial(): Promise<void> {
    const gen = ++this.gen;
    this.setState("dialing");
    this.timer("connect", this.opts.connectTimeoutMs ?? 10000, () => this.linkFailed("connect timeout"));
    let ws: WebSocketLike;
    try {
      const u = this.opts.url;
      let url = typeof u === "string" ? u : await u();
      const auth = this.opts.auth ? await this.opts.auth(url) : {};
      if (gen !== this.gen) return;
      url = auth.url ?? url;
      ws = (this.opts.webSocketFactory ?? defaultFactory)(url, auth.protocols ?? [], auth.headers);
    } catch (e) {
      if (gen === this.gen) this.linkFailed(`dial failed: ${(e as Error).message}`);
      return;
    }
    this.ws = ws;
    ws.binaryType = "arraybuffer";
    ws.onopen = () => {
      if (gen !== this.gen) return;
      this.txSeq = 0n;
      this.rxSeq = 0n;
      this.lastRxMs = this.clock.now();
      this.beginHandshake();
    };
    ws.onmessage = (ev) => {
      if (gen === this.gen) this.onMessage(ev.data);
    };
    ws.onclose = (ev) => {
      if (gen !== this.gen) return;
      if (ev.code !== undefined && AUTH_CLOSE_CODES.has(ev.code)) this.authFailed(`closed ${ev.code} ${ev.reason ?? ""}`.trim());
      else this.linkFailed(`closed ${ev.code ?? ""}`.trim());
    };
    ws.onerror = () => {
      if (gen === this.gen) this.linkFailed("socket error");
    };
  }

  private onMessage(data: unknown): void {
    let bytes: Uint8Array;
    if (data instanceof ArrayBuffer) bytes = new Uint8Array(data);
    else if (ArrayBuffer.isView(data)) bytes = new Uint8Array(data.buffer, data.byteOffset, data.byteLength);
    else return this.linkFailed("non-binary message");
    let env: P.Envelope;
    try {
      env = unpackEnvelope(bytes);
    } catch (e) {
      return this.linkFailed(`bad frame: ${(e as FrameError).message}`);
    }
    const h = env.header;
    if (h.seq !== this.rxSeq) return this.linkFailed(`frame seq ${h.seq}, expected ${this.rxSeq}`);
    this.rxSeq++;
    this.lastRxMs = this.clock.now();
    this.receive({ kind: h.kind, lane: h.lane, flags: h.flags, streamId: h.streamId, seq: h.seq, payload: env.payload });
    if (this.state === "online" && h.lane > 0) this.consume(h.lane, h.payloadLen);
  }

  /** Returns receive credit once half the window was consumed (applied by the time listeners return). */
  private consume(lane: number, n: number): void {
    this.consumed[lane]! += n;
    if (this.consumed[lane]! * 2 < this.window) return;
    const credit = this.consumed[lane]!;
    this.consumed[lane] = 0;
    this.writeFrame({
      kind: P.Kind.GrantCredit,
      lane: P.Lane.l0Control,
      payload: encodeMessage(P.GrantCreditBuilder, P.Kind.GrantCredit, (b) => void b.setLane(lane).setCreditBytes(credit).setCreditFrames(0)),
    });
  }

  private ping(): void {
    const nonce = ++this.pingNonce;
    const now = BigInt(Math.floor(this.clock.now()));
    this.writeFrame({
      kind: P.Kind.Ping,
      lane: P.Lane.l0Control,
      payload: encodeMessage(P.PingBuilder, P.Kind.Ping, (b) => void b.setNonce(nonce).setSentAtMs(now)),
    });
  }

  private scheduleHeartbeat(): void {
    const stale = this.opts.staleTimeoutMs ?? Math.max(12000, 3 * this.heartbeatMs);
    this.timer("heartbeat", this.heartbeatMs, () => {
      if (this.state !== "online") return;
      if (this.clock.now() - this.lastRxMs > stale) return this.linkFailed("link stale");
      try {
        this.ping();
      } catch (e) {
        return this.linkFailed(`ping failed: ${(e as Error).message}`);
      }
      this.scheduleHeartbeat();
    });
  }

  private timer(name: string, ms: number, fn: () => void): void {
    this.clearTimer(name);
    this.timers.set(
      name,
      this.clock.setTimeout(() => {
        this.timers.delete(name);
        fn();
      }, ms),
    );
  }

  private clearTimer(name: string): void {
    const h = this.timers.get(name);
    if (h !== undefined) this.clock.clearTimeout(h);
    this.timers.delete(name);
  }

  private teardown(): void {
    this.gen++;
    for (const h of this.timers.values()) this.clock.clearTimeout(h);
    this.timers.clear();
    const ws = this.ws;
    this.ws = undefined;
    if (ws) {
      ws.onopen = ws.onmessage = ws.onclose = ws.onerror = null;
      try {
        ws.close(1000, "client");
      } catch {
        // already closed
      }
    }
  }
}

// ---- React Native / Expo JSI -------------------------------------------------------------------

/**
 * Contract of the JSI TurboModule wrapping native/borg_client. The C engine owns transport
 * dialing, the borg_crypto PQC channel, 4-lane mux, keepalive, credit and SQLite cache; this
 * side only exchanges application frames. Protocol v2 kinds travel as borg_client app kinds
 * (NATIVE_APP_KIND_BASE + kind) so the module stays a thin pass-through.
 */
export interface BorgNativeBridge {
  start(): void;
  stop(): void;
  notifyNetworkChange(): void;
  /** borg_client_send; returns a BORG_CLIENT_* status (0 ok, -6 busy, -2 wrong state). */
  send(lane: number, kind: number, streamId: number, payload: ArrayBuffer): number;
  /** Bytes queued in the native lanes (sum of BorgClientStats.bytes_queued). */
  queuedBytes(): number;
  setListener(listener: BorgNativeListener | null): void;
}

export interface BorgNativeListener {
  /** BORG_EV_LINK_STATE: BorgLinkState values and BorgRoute (255 = none). */
  onLinkState(state: number, prevState: number, route: number, status: number): void;
  /** borg_client_recv_app output (already decrypted/decompressed). */
  onAppFrame(lane: number, kind: number, streamId: number, flags: number, payload: ArrayBuffer): void;
}

export const NATIVE_APP_KIND_BASE = 128;
const NATIVE_ERR_STATE = -2;
const NATIVE_ERR_BUSY = -6;

export class NativeJsiTransport extends HandshakingTransport {
  private seq = 0n;
  private started = false;

  constructor(private readonly bridge: BorgNativeBridge, hello: HelloOptions) {
    super(hello);
  }

  connect(): void {
    if (this.started) return;
    this.started = true;
    this.bridge.setListener({
      onLinkState: (state, _prev, route) => this.onNativeState(state, route),
      onAppFrame: (lane, kind, streamId, flags, payload) => {
        if (kind < NATIVE_APP_KIND_BASE) return;
        this.receive({ kind: kind - NATIVE_APP_KIND_BASE, lane, flags, streamId, seq: this.seq++, payload: new Uint8Array(payload) });
      },
    });
    this.bridge.start();
  }

  disconnect(): void {
    if (!this.started) return;
    this.started = false;
    this.bridge.stop();
    this.bridge.setListener(null);
    if (this.state !== "disconnected") this.setState("disconnected", "user");
  }

  notifyNetworkChanged(): void {
    this.bridge.notifyNetworkChange();
  }

  bufferedAmount(): number {
    return this.bridge.queuedBytes();
  }

  protected writeFrame(f: OutboundFrame): void {
    const copy = f.payload.slice().buffer;
    const rc = this.bridge.send(f.lane, NATIVE_APP_KIND_BASE + f.kind, f.streamId ?? 0, copy);
    if (rc === NATIVE_ERR_BUSY) throw new BackpressureError(f.lane, this.bridge.queuedBytes(), 0);
    if (rc === NATIVE_ERR_STATE) throw new TransportError("not_online", "native link is not online");
    if (rc < 0) throw new TransportError("protocol", `native send failed (${rc})`);
  }

  protected linkFailed(_cause: string): void {
    // Make the engine drop and redial; its FSM reports the resulting states.
    this.bridge.stop();
    this.bridge.start();
  }

  protected authFailed(cause: string): void {
    this.bridge.stop();
    if (this.state !== "disconnected" && this.state !== "auth_blocked") this.setState("auth_blocked", cause);
  }

  private onNativeState(state: number, route: number): void {
    const native = LINK_STATES[state];
    if (!native) return;
    const r = ROUTE_KINDS[route];
    if (r) this.currentRoute = r;
    if (native === "online") {
      // Encrypted channel is up; Borg Protocol v2 still needs Hello/Welcome.
      this.seq = 0n;
      if (this.state === "dialing" || this.state === "handshaking") this.beginHandshake();
      return;
    }
    this.follow(native);
  }

  /** Follows the authoritative native FSM along allowed edges (online is reported by Welcome). */
  private follow(to: LinkState): void {
    const cur = this.state;
    if (cur === to) return;
    if (isLinkTransitionAllowed(cur, to)) return this.setState(to);
    for (const via of ["backoff", "dialing"] as const) {
      if (isLinkTransitionAllowed(cur, via) && isLinkTransitionAllowed(via, to)) {
        this.setState(via);
        return this.setState(to);
      }
    }
  }
}

// ---- Loopback ----------------------------------------------------------------------------------

export interface LoopbackOptions {
  readonly hello?: HelloOptions;
  /** 0 = deliver synchronously in a re-entrancy-safe queue; > 0 = via clock timers. */
  readonly latencyMs?: number;
  /** Probability of silently dropping each frame (both directions), from a seeded PRNG. */
  readonly dropRate?: number;
  readonly seed?: number;
  readonly clock?: Clock;
  readonly route?: RouteKind;
  /** Auto-answer Hello with Welcome (default true). */
  readonly autoWelcome?: boolean;
  readonly initialCreditBytes?: number;
}

type DaemonHandler = (frame: TransportFrame, daemon: LoopbackDaemon) => void;

/** Daemon end of a LoopbackTransport: inspect client frames and inject daemon frames. */
export class LoopbackDaemon {
  readonly received: TransportFrame[] = [];
  /** When false, dials fail and the client stays in backoff. */
  reachable = true;
  dropNextToClient = 0;
  dropNextToDaemon = 0;
  private handlers = new Set<DaemonHandler>();
  /** @internal */ seqToClient = 0n;

  constructor(private readonly t: LoopbackTransport) {}

  onFrame(handler: DaemonHandler): () => void {
    this.handlers.add(handler);
    return () => void this.handlers.delete(handler);
  }

  /** Sends a daemon->client frame on the kind's lane. */
  send(kind: number, payload: Uint8Array, flags = 0): void {
    this.t.deliverToClient(kind, payload, flags);
  }

  /** Simulates the link dropping (client goes to backoff). */
  disconnect(): void {
    this.t.dropLink("daemon disconnect");
  }

  /** @internal */ handle(f: TransportFrame): void {
    this.received.push(f);
    for (const h of [...this.handlers]) h(f, this);
  }
}

function mulberry32(seed: number): () => number {
  let a = seed >>> 0;
  return () => {
    a = (a + 0x6d2b79f5) >>> 0;
    let t = a;
    t = Math.imul(t ^ (t >>> 15), t | 1);
    t ^= t + Math.imul(t ^ (t >>> 7), t | 61);
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
}

export class LoopbackTransport extends HandshakingTransport {
  readonly daemon: LoopbackDaemon;
  private readonly opts: LoopbackOptions;
  private readonly clock: Clock;
  private readonly rand: () => number;
  private gen = 0;
  private queue: (() => void)[] = [];
  private draining = false;
  private seqToDaemon = 0n;
  /** Simulated unsent bytes, for pump tests. */
  buffered = 0;

  constructor(opts: LoopbackOptions = {}) {
    super(opts.hello ?? { platform: P.Platform.unknown, clientVersion: "loopback" });
    this.opts = opts;
    this.clock = opts.clock ?? systemClock;
    this.rand = mulberry32(opts.seed ?? 1);
    this.currentRoute = opts.route ?? "local_ipc";
    this.daemon = new LoopbackDaemon(this);
  }

  connect(): void {
    if (this.state !== "disconnected") return;
    this.dial();
  }

  disconnect(): void {
    this.gen++;
    this.queue = [];
    if (this.state !== "disconnected") this.setState("disconnected", "user");
  }

  notifyNetworkChanged(): void {
    if (this.state === "backoff" || this.state === "dialing" || this.state === "handshaking") this.dial();
  }

  bufferedAmount(): number {
    return this.buffered;
  }

  /** Runs every pending delivery now (for latency 0 this is a no-op outside nested calls). */
  flush(): void {
    this.drain();
  }

  protected writeFrame(f: OutboundFrame): void {
    const gen = this.gen;
    if (this.shouldDrop("toDaemon")) return;
    const frame: TransportFrame = { kind: f.kind, lane: f.lane, flags: f.flags ?? 0, streamId: f.streamId ?? 0, seq: this.seqToDaemon++, payload: f.payload.slice() };
    this.schedule(() => {
      if (gen !== this.gen) return;
      if (f.kind === P.Kind.Hello && (this.opts.autoWelcome ?? true)) this.autoWelcome();
      this.daemon.handle(frame);
    });
  }

  protected linkFailed(cause: string): void {
    this.dropLink(cause);
  }

  protected authFailed(cause: string): void {
    this.gen++;
    this.queue = [];
    if (this.state !== "disconnected" && this.state !== "auth_blocked") this.setState("auth_blocked", cause);
  }

  /** @internal */ dropLink(cause: string): void {
    const s = this.state;
    if (s === "disconnected" || s === "auth_blocked" || s === "backoff") return;
    this.gen++;
    this.queue = [];
    this.setState("backoff", cause);
  }

  /** @internal */ deliverToClient(kind: number, payload: Uint8Array, flags: number): void {
    const gen = this.gen;
    if (this.shouldDrop("toClient")) return;
    const lane = P.MESSAGES.get(kind)?.lane ?? P.Lane.l0Control;
    const frame: TransportFrame = { kind, lane, flags, streamId: 0, seq: this.daemon.seqToClient++, payload: payload.slice() };
    this.schedule(() => {
      if (gen === this.gen) this.receive(frame);
    });
  }

  private dial(): void {
    this.gen++;
    this.queue = [];
    this.seqToDaemon = 0n;
    this.daemon.seqToClient = 0n;
    this.setState("dialing");
    if (!this.daemon.reachable) {
      this.setState("backoff", "unreachable");
      return;
    }
    this.beginHandshake();
  }

  private autoWelcome(): void {
    this.daemon.send(
      P.Kind.Welcome,
      encodeMessage(P.WelcomeBuilder, P.Kind.Welcome, (b) => {
        b.setProtoVersion(P.PROTO_VERSION).setServerVersion("loopback").setHostId(new Uint8Array(16).fill(7));
        b.setHeartbeatMs(15000).setInitialCreditBytes(this.opts.initialCreditBytes ?? 256 * 1024);
      }),
    );
  }

  private shouldDrop(dir: "toClient" | "toDaemon"): boolean {
    if (dir === "toClient" && this.daemon.dropNextToClient > 0) {
      this.daemon.dropNextToClient--;
      return true;
    }
    if (dir === "toDaemon" && this.daemon.dropNextToDaemon > 0) {
      this.daemon.dropNextToDaemon--;
      return true;
    }
    const rate = this.opts.dropRate ?? 0;
    return rate > 0 && this.rand() < rate;
  }

  private schedule(fn: () => void): void {
    const latency = this.opts.latencyMs ?? 0;
    if (latency > 0) {
      this.clock.setTimeout(fn, latency);
      return;
    }
    this.queue.push(fn);
    this.drain();
  }

  private drain(): void {
    if (this.draining) return;
    this.draining = true;
    try {
      for (let fn = this.queue.shift(); fn; fn = this.queue.shift()) fn();
    } finally {
      this.draining = false;
    }
  }
}
