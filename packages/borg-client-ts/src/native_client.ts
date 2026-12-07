// NativeBorgClient: the React Native / Expo client over a JSI module wrapping
// native/borg_client (borg_client.h). The C11 engine owns everything below the UI: route
// failover, the PQC 1-RTT channel, Hello/Welcome, the 4-lane mux and credit, the SQLite WAL
// cache, the durable command outbox and the per-session sync FSM. This side only
//   - hydrates BorgStore from the engine cache on construction (no network round trip),
//   - folds BorgClientEvents into BorgStore, and
//   - hands Cap'n Proto commands (encoded by BorgClientBase, shared with BorgClient) to
//     borg_client_enqueue_command, so there is no second outbox and no second handshake.
import { BorgClientBase, toIdHex, type IdLike } from "./api.ts";
import * as P from "./proto.ts";
import { expectedLaneForKind, kindName } from "./proto.ts";
import { renderBlockView, sessionSummaryView } from "./store.ts";
import { systemClock, type Clock } from "./transport.ts";
import { LINK_STATES, ROUTE_KINDS, SYNC_STATES, type BlockEntry, type RouteKind, type SessionSummaryView } from "./types.ts";
import type { OutboxEntry } from "./types.ts";

// ---- JSI contract (1-to-1 with borg_client.h) ------------------------------------------------
// u64 values cross JSI as base-10 strings; 16-byte ids as 32-char lowercase hex ("" when absent).

export interface BorgNativeCachedSession {
  readonly sessionIdHex: string;
  /** Validated SessionSummary Cap'n Proto message; absent before the first one. */
  readonly summaryCapnp?: ArrayBuffer;
  readonly updatedAtMs: number;
  readonly lastAppliedSeq: string;
  /** BorgSyncState 0..3. */
  readonly syncState: number;
  readonly subscribed: boolean;
  /** BorgTurnState. */
  readonly turnState: number;
  readonly unread: number;
  readonly pendingApprovals: number;
  readonly archived: boolean;
}

export interface BorgNativeCachedBlock {
  readonly blockId: string;
  readonly seq: string;
  /** Canonical single-segment RenderBlock Cap'n Proto message. */
  readonly blockCapnp: ArrayBuffer;
}

/** BorgClientEvent. */
export interface BorgNativeEvent {
  /** BorgEventType 1..20. */
  readonly type: number;
  readonly linkGen: string;
  readonly seq: string;
  readonly blockId: string;
  readonly turnId: string;
  readonly expiresAtMs: number;
  readonly daemonEpoch: string;
  readonly state: number;
  readonly prevState: number;
  /** BorgRoute 0..4, 255 = none. */
  readonly route: number;
  readonly status: number;
  /** BORG_KIND_* of capnp (or the offending frame kind). */
  readonly kind: number;
  readonly lane: number;
  readonly risk: number;
  readonly ackStatus: number;
  readonly hasErrorCode: boolean;
  readonly errorCode: number;
  readonly heartbeatMs: number;
  readonly initialCredit: number;
  readonly sessionIdHex?: string;
  readonly cmdIdHex?: string;
  readonly approvalIdHex?: string;
  readonly resultIdHex?: string;
  /** Validated framed Cap'n Proto message of `kind`. */
  readonly capnp?: ArrayBuffer;
}

/** BorgClientStats (per-lane arrays indexed by lane 0..3). */
export interface BorgNativeStats {
  readonly framesTx: readonly [number, number, number, number];
  readonly framesRx: readonly [number, number, number, number];
  readonly bytesQueued: readonly [number, number, number, number];
  readonly deltasApplied: number;
  readonly snapshotsApplied: number;
  readonly resyncs: number;
  readonly srttMs: number;
  /** borg_client_outbox_count. */
  readonly outboxCount: number;
}

/** The JSI host object. Methods returning number return a BorgNativeStatus. */
export interface BorgNativeBridge {
  start(): void;
  stop(): void;
  notifyNetworkChange(): void;
  setRoute(route: number, enabled: boolean): number;
  enqueueCommand(kind: number, clientCmdIdHex: string, capnp: ArrayBuffer): number;
  subscribe(sessionIdHex: string, wantSnapshot: boolean, fromSeq: string): number;
  unsubscribe(sessionIdHex: string): number;
  requestSnapshot(sessionIdHex: string, fromSeq: string): number;
  cachedSessions(): readonly BorgNativeCachedSession[];
  cachedBlocks(sessionIdHex: string): { readonly lastAppliedSeq: string; readonly blocks: readonly BorgNativeCachedBlock[] };
  stats(): BorgNativeStats;
  setListener(listener: ((event: BorgNativeEvent) => void) | null): void;
}

/** BorgEventType. */
export const BorgEventType = {
  linkState: 1,
  dial: 2,
  closeTransport: 3,
  syncState: 4,
  welcome: 5,
  sessionSummary: 6,
  renderBlockDelta: 7,
  renderBlockCommit: 8,
  snapshotApplied: 9,
  deltaRejected: 10,
  resyncRequired: 11,
  commandAck: 12,
  approvalRequested: 13,
  turnStateChanged: 14,
  subagentTreeDelta: 15,
  blobChunk: 16,
  transcriptResult: 17,
  pushWake: 18,
  protocolError: 19,
  searchResults: 20,
} as const;

/** BORG_CLIENT_* status codes. */
export const BorgNativeStatus = {
  ok: 0,
  idle: 1,
  errArg: -1,
  errState: -2,
  errStaleGen: -3,
  errBuffer: -4,
  errNoMem: -5,
  errBusy: -6,
  errAuth: -7,
  errProtocol: -8,
  errCrypto: -9,
  errDb: -10,
  errLimit: -11,
  errNotFound: -12,
} as const;

export class NativeClientError extends Error {
  constructor(
    readonly status: number,
    op: string,
  ) {
    super(`borg_client ${op} failed with status ${status}`);
    this.name = "NativeClientError";
  }
}

export interface NativeBorgClientOptions {
  readonly bridge: BorgNativeBridge;
  readonly clock?: Clock;
}

const S = BorgNativeStatus;
const T = BorgEventType;

function exactBuffer(b: Uint8Array): ArrayBuffer {
  return b.byteOffset === 0 && b.byteLength === b.buffer.byteLength ? (b.buffer as ArrayBuffer) : (b.slice().buffer as ArrayBuffer);
}

/** Decodes the engine's cached RenderBlocks into committed BlockEntries (block_id order kept). */
export function cachedBlockEntries(blocks: readonly BorgNativeCachedBlock[]): BlockEntry[] {
  return blocks.flatMap((b) => {
    try {
      const block = renderBlockView(new P.RenderBlock(P.Message.parse(new Uint8Array(b.blockCapnp)).root()));
      return [{ blockId: BigInt(b.blockId), seq: BigInt(b.seq), committed: true, block }];
    } catch (e) {
      if (e instanceof P.ProtoError) return [];
      throw e;
    }
  });
}

export class NativeBorgClient extends BorgClientBase {
  readonly bridge: BorgNativeBridge;
  private route: RouteKind | undefined;

  /** Hydrates the store from the engine cache synchronously, then listens for engine events. */
  constructor(opts: NativeBorgClientOptions) {
    super(opts.clock ?? systemClock);
    this.bridge = opts.bridge;
    this.hydrate();
    this.bridge.setListener(this.onEvent);
  }

  get online(): boolean {
    return this.getSnapshot().link === "online";
  }

  async connect(): Promise<void> {
    this.bridge.start();
  }

  disconnect(): void {
    this.bridge.stop();
  }

  notifyNetworkChanged(): void {
    this.bridge.notifyNetworkChange();
  }

  async dispose(): Promise<void> {
    this.bridge.stop();
    this.bridge.setListener(null);
  }

  /** Marks a route usable (endpoint known/reachable) or not. */
  setRoute(route: RouteKind, enabled: boolean): void {
    const rc = this.bridge.setRoute(ROUTE_KINDS.indexOf(route), enabled);
    if (rc < 0) throw new NativeClientError(rc, "set_route");
  }

  /** Live engine counters, including the durable outbox size. */
  nativeStats(): BorgNativeStats {
    return this.bridge.stats();
  }

  // ---- sessions ----

  /** Renders the cached blocks at once, then resumes LIVE from the cached seq (or asks for a snapshot). */
  subscribeSession(sessionId: IdLike): void {
    const id = toIdHex(sessionId);
    const v = this.getSnapshot().sessionViews.get(id);
    if (v?.subscribed && v.sync !== "detached") return;
    const lastSeq = this.loadBlocks(id);
    this.store.dispatch({ type: "subscribe", sessionId: id });
    const rc = this.bridge.subscribe(id, lastSeq === 0n, lastSeq.toString());
    if (rc < 0 && rc !== S.errState) throw new NativeClientError(rc, "subscribe");
  }

  unsubscribeSession(sessionId: IdLike): void {
    const id = toIdHex(sessionId);
    const rc = this.bridge.unsubscribe(id);
    if (rc < 0 && rc !== S.errNotFound) throw new NativeClientError(rc, "unsubscribe");
    this.store.dispatch({ type: "unsubscribe", sessionId: id });
  }

  requestSnapshot(sessionId: IdLike): boolean {
    const id = toIdHex(sessionId);
    const last = this.getSnapshot().sessionViews.get(id)?.lastSeq ?? 0n;
    const rc = this.bridge.requestSnapshot(id, last.toString());
    if (rc < 0 && rc !== S.errState && rc !== S.errBusy) throw new NativeClientError(rc, "request_snapshot");
    return rc === S.ok;
  }

  // ---- commands ----

  protected submitCommand(entry: OutboxEntry): void {
    // Recorded first: a synchronous bridge may deliver the CommandAck before enqueueCommand returns.
    this.store.dispatch({ type: "enqueue", entry: this.online ? { ...entry, status: "sent" } : entry });
    const rc = this.bridge.enqueueCommand(entry.kind, entry.cmdId, exactBuffer(entry.payload));
    if (rc < 0) {
      this.store.dispatch({ type: "dequeue", cmdId: entry.cmdId });
      throw new NativeClientError(rc, `enqueue_command(${kindName(entry.kind)})`);
    }
  }

  protected sendRequest(kind: number, payload: Uint8Array): boolean {
    const rc = this.bridge.enqueueCommand(kind, "", exactBuffer(payload));
    if (rc < 0 && rc !== S.errState && rc !== S.errBusy) throw new NativeClientError(rc, `enqueue_command(${kindName(kind)})`);
    return rc === S.ok;
  }

  // ---- engine -> store ----

  private hydrate(): void {
    const sessions: SessionSummaryView[] = [];
    for (const c of this.bridge.cachedSessions()) {
      if (c.summaryCapnp) {
        try {
          sessions.push(sessionSummaryView(P.SessionSummary.decode(expectedLaneForKind(P.Kind.SessionSummary)!, new Uint8Array(c.summaryCapnp))));
        } catch (e) {
          if (!(e instanceof P.ProtoError)) throw e;
        }
      }
      if (!c.subscribed) continue;
      this.loadBlocks(c.sessionIdHex);
      this.store.dispatch({ type: "subscribe", sessionId: c.sessionIdHex });
    }
    this.store.dispatch({ type: "hydrate", sessions, outbox: [] });
  }

  /** Replaces a session's blocks with the engine cache; returns its last applied seq. */
  private loadBlocks(sessionId: string): bigint {
    const c = this.bridge.cachedBlocks(sessionId);
    const lastSeq = BigInt(c.lastAppliedSeq);
    this.store.dispatch({ type: "sessionBlocks", sessionId, lastSeq, blocks: cachedBlockEntries(c.blocks) });
    return lastSeq;
  }

  private frame(kind: number, capnp: ArrayBuffer | undefined): void {
    const lane = expectedLaneForKind(kind);
    if (capnp === undefined || lane === undefined) return;
    this.store.dispatch({ type: "frame", kind, lane, payload: new Uint8Array(capnp), nowMs: this.clock.now() });
  }

  private readonly onEvent = (ev: BorgNativeEvent): void => {
    const sid = ev.sessionIdHex ?? "";
    switch (ev.type) {
      case T.linkState: {
        const link = LINK_STATES[ev.state];
        if (!link) break;
        this.route = ROUTE_KINDS[ev.route];
        // BorgClientSnapshot.link is "online" once commands flow, i.e. after Welcome.
        this.store.dispatch({ type: "link", link: link === "online" ? "handshaking" : link, ...(this.route ? { route: this.route } : {}) });
        break;
      }
      case T.welcome: {
        this.frame(P.Kind.Welcome, ev.capnp);
        this.store.dispatch({ type: "link", link: "online", ...(this.route ? { route: this.route } : {}) });
        this.store.dispatch({ type: "markSent", cmdIds: this.getSnapshot().pendingOutbox.map((e) => e.cmdId) });
        break;
      }
      case T.syncState: {
        const sync = SYNC_STATES[ev.state];
        if (!sync || !sid) break;
        const lastSeq = BigInt(ev.seq);
        // Resumed LIVE without a snapshot: make sure the view shows exactly the cached blocks.
        if (sync === "live" && ev.prevState !== 1 && this.getSnapshot().sessionViews.get(sid)?.lastSeq !== lastSeq) this.loadBlocks(sid);
        this.store.dispatch({ type: "syncState", sessionId: sid, sync, lastSeq });
        break;
      }
      case T.renderBlockDelta:
      case T.renderBlockCommit: {
        const lane = expectedLaneForKind(ev.kind);
        if (ev.capnp && lane !== undefined) this.store.dispatch({ type: "engineBlock", kind: ev.kind, lane, payload: new Uint8Array(ev.capnp) });
        // The engine applied it to its cache; if this view could not follow, re-read the cache.
        if (this.getSnapshot().sessionViews.get(sid)?.lastSeq !== BigInt(ev.seq)) this.loadBlocks(sid);
        break;
      }
      case T.snapshotApplied:
        this.loadBlocks(sid);
        break;
      case T.deltaRejected:
        this.store.dispatch({ type: "stats", ...this.rtt(), counters: { deltasRejected: this.getSnapshot().counters.deltasRejected + 1 } });
        break;
      case T.protocolError:
        if (ev.capnp) this.frame(P.Kind.ProtocolError, ev.capnp);
        else
          this.store.dispatch({
            type: "protocolError",
            error: {
              code: ev.status,
              fatal: true,
              message: `local violation: ${kindName(ev.kind)} on lane ${ev.lane} (status ${ev.status})`,
              offendingKind: ev.kind,
              atMs: this.clock.now(),
            },
          });
        break;
      case T.sessionSummary:
      case T.commandAck:
      case T.approvalRequested:
      case T.turnStateChanged:
      case T.subagentTreeDelta:
      case T.blobChunk:
      case T.transcriptResult:
      case T.pushWake:
      case T.searchResults:
        this.frame(ev.kind, ev.capnp);
        break;
      default:
        // DIAL / CLOSE_TRANSPORT belong to the native host; RESYNC_REQUIRED is followed by
        // SYNC_STATE and an engine-sent SubscribeSession.
        break;
    }
    this.syncStats();
  };

  private rtt(): { rttMs?: number } {
    const r = this.getSnapshot().rttMs;
    return r === undefined ? {} : { rttMs: r };
  }

  private syncStats(): void {
    const st = this.bridge.stats();
    this.store.dispatch({
      type: "stats",
      ...(st.srttMs > 0 ? { rttMs: st.srttMs } : {}),
      counters: { deltasApplied: st.deltasApplied, snapshotsApplied: st.snapshotsApplied, resyncs: st.resyncs },
    });
  }
}
