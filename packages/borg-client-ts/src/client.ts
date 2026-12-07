// BorgClient: the transport-driven client (WebSocket on web, loopback in tests). Commands become
// frames on the QoS scheduler; mutating commands also enter the offline outbox (keyed by UUIDv7
// clientCmdId) and are replayed verbatim after every reconnect until a CommandAck retires them.
// Sessions that fall into needs_resync (seq gap, ResyncRequired, broken snapshot) are
// re-requested automatically with SubscribeSession(wantSnapshot).
import { BorgClientBase, toIdBytes, toIdHex, type IdLike } from "./api.ts";
import * as P from "./proto.ts";
import { expectedLaneForKind } from "./proto.ts";
import { BackpressureError, QosScheduler, type OutboundFrame, type QosOptions } from "./qos.ts";
import type { ClientCacheStorage } from "./storage.ts";
import { systemClock, TransportError, type BorgTransport, type Clock, type LinkInfo, type TransportFrame } from "./transport.ts";
import type { OutboxEntry } from "./types.ts";

export interface BorgClientOptions {
  readonly transport: BorgTransport;
  readonly storage?: ClientCacheStorage;
  readonly clock?: Clock;
  readonly qos?: QosOptions;
  /** Stop handing frames to the transport above this many buffered bytes (default 256 KiB). */
  readonly highWaterBytes?: number;
  /** Cap on bytes held in the offline outbox (default 32 MiB). */
  readonly maxOutboxBytes?: number;
}

export class BorgClient extends BorgClientBase {
  readonly scheduler: QosScheduler;
  readonly transport: BorgTransport;
  private readonly storage: ClientCacheStorage | undefined;
  private readonly highWater: number;
  private readonly maxOutboxBytes: number;
  private readonly unsubs: (() => void)[] = [];
  /** Outbox cmdIds already handed to the scheduler on the current link. */
  private inFlight = new Set<string>();
  private pumpScheduled = false;
  private pumpTimer: unknown;
  private hydrated: Promise<void> | undefined;
  private saveTimer: unknown;
  private saved: { sessions: unknown; outbox: unknown } = { sessions: undefined, outbox: undefined };

  constructor(opts: BorgClientOptions) {
    super(opts.clock ?? systemClock);
    this.transport = opts.transport;
    this.storage = opts.storage;
    this.scheduler = new QosScheduler(opts.qos);
    this.highWater = opts.highWaterBytes ?? 256 * 1024;
    this.maxOutboxBytes = opts.maxOutboxBytes ?? 32 * 1024 * 1024;
    this.unsubs.push(
      this.transport.onStateChange((i) => this.onLink(i)),
      this.transport.onFrame((f) => this.onFrame(f)),
      this.store.subscribe(() => this.scheduleSave()),
    );
  }

  // ---- link ----

  /** Restores the cached outbox/sessions once, then starts the transport. */
  async connect(): Promise<void> {
    this.hydrated ??= this.hydrate();
    await this.hydrated;
    this.transport.connect();
  }

  disconnect(): void {
    this.transport.disconnect();
  }

  notifyNetworkChanged(): void {
    this.transport.notifyNetworkChanged();
  }

  /** Disconnects, flushes the cache and detaches every listener. */
  async dispose(): Promise<void> {
    this.transport.disconnect();
    for (const u of this.unsubs.splice(0)) u();
    if (this.pumpTimer !== undefined) this.clock.clearTimeout(this.pumpTimer);
    if (this.saveTimer !== undefined) this.clock.clearTimeout(this.saveTimer);
    await this.save();
  }

  get online(): boolean {
    return this.transport.state === "online";
  }

  // ---- sessions ----

  /** Subscribes persistently: (re)sent with wantSnapshot on every reconnect. */
  subscribeSession(sessionId: IdLike): void {
    const id = toIdHex(sessionId);
    this.store.dispatch({ type: "subscribe", sessionId: id });
    this.requestSnapshot(id);
  }

  unsubscribeSession(sessionId: IdLike): void {
    const id = toIdHex(sessionId);
    this.request(P.UnsubscribeSessionBuilder, P.Kind.UnsubscribeSession, (b) => void b.setSessionId(toIdBytes(id)));
    this.store.dispatch({ type: "unsubscribe", sessionId: id });
  }

  /** SubscribeSession(wantSnapshot) from the last applied seq; the session waits in snapshot_sync. */
  requestSnapshot(sessionId: IdLike): boolean {
    const id = toIdHex(sessionId);
    const last = this.getSnapshot().sessionViews.get(id)?.lastSeq ?? 0n;
    const sent = this.request(P.SubscribeSessionBuilder, P.Kind.SubscribeSession, (b) => {
      b.setSessionId(toIdBytes(id)).setWantSnapshot(true);
      if (last > 0n) b.setHasFromSeq(true).setFromSeq(last);
    });
    if (sent) this.store.dispatch({ type: "snapshotRequested", sessionId: id });
    return sent;
  }

  /** Sends a Ping; Pong updates snapshot.rttMs. */
  ping(): boolean {
    const now = BigInt(Math.floor(this.clock.now()));
    return this.request(P.PingBuilder, P.Kind.Ping, (b) => void b.setNonce(now).setSentAtMs(now));
  }

  /** Synchronously hands every sendable frame to the transport (normally done on a microtask). */
  flush(): void {
    this.pump();
  }

  // ---- internals ----

  protected override reserveOutbox(lane: number, bytes: number): void {
    const used = this.outboxBytes();
    if (used + bytes > this.maxOutboxBytes) throw new BackpressureError(lane, used, this.maxOutboxBytes);
  }

  protected submitCommand(entry: OutboxEntry): void {
    this.store.dispatch({ type: "enqueue", entry });
    this.schedulePump();
  }

  protected sendRequest(kind: number, payload: Uint8Array): boolean {
    this.scheduler.enqueue({ kind, lane: expectedLaneForKind(kind)!, payload });
    this.schedulePump();
    return true;
  }

  private outboxBytes(): number {
    let n = 0;
    for (const e of this.getSnapshot().pendingOutbox) n += e.payload.length;
    return n;
  }

  private schedulePump(): void {
    if (this.pumpScheduled) return;
    this.pumpScheduled = true;
    queueMicrotask(() => {
      this.pumpScheduled = false;
      this.pump();
    });
  }

  /** Feeds outbox entries into the scheduler, then drains it in strict lane priority. */
  private pump(): void {
    if (!this.online) return;
    this.feedOutbox();
    const sent: string[] = [];
    try {
      while (this.online) {
        if (this.transport.bufferedAmount() > this.highWater) {
          if (this.pumpTimer === undefined)
            this.pumpTimer = this.clock.setTimeout(() => {
              this.pumpTimer = undefined;
              this.pump();
            }, 10);
          break;
        }
        const f: OutboundFrame | undefined = this.scheduler.next();
        if (!f) {
          if (!this.feedOutbox()) break;
          continue;
        }
        this.transport.sendFrame(f);
        if (f.cmdId !== undefined) sent.push(f.cmdId);
      }
    } catch (e) {
      if (!(e instanceof TransportError || e instanceof BackpressureError)) throw e;
    } finally {
      if (sent.length) this.store.dispatch({ type: "markSent", cmdIds: sent });
    }
  }

  /** Moves queued outbox entries (in order) into the scheduler while lanes have room. */
  private feedOutbox(): boolean {
    let fed = false;
    for (const e of this.getSnapshot().pendingOutbox) {
      if (e.status !== "queued" || this.inFlight.has(e.cmdId)) continue;
      if (!this.scheduler.canEnqueue(e.lane, e.payload.length)) break;
      this.scheduler.enqueue({ kind: e.kind, lane: e.lane, payload: e.payload, cmdId: e.cmdId });
      this.inFlight.add(e.cmdId);
      fed = true;
    }
    return fed;
  }

  private onLink(i: LinkInfo): void {
    if (i.state !== "online") {
      this.scheduler.clear();
      this.inFlight.clear();
    }
    this.store.dispatch({ type: "link", link: i.state, ...(i.route ? { route: i.route } : {}) });
    if (i.state === "online") {
      for (const v of this.getSnapshot().sessionViews.values()) if (v.subscribed) this.requestSnapshot(v.sessionId);
      this.schedulePump();
    }
  }

  private onFrame(f: TransportFrame): void {
    this.store.dispatch({ type: "frame", kind: f.kind, lane: f.lane, payload: f.payload, nowMs: this.clock.now() });
    if (!this.online) return;
    for (const v of this.getSnapshot().sessionViews.values()) {
      if (v.subscribed && v.sync === "needs_resync" && !v.resyncRequested) this.requestSnapshot(v.sessionId);
    }
  }

  private async hydrate(): Promise<void> {
    const cached = await this.storage?.load();
    if (cached) this.store.dispatch({ type: "hydrate", sessions: cached.sessions, outbox: cached.outbox });
    const s = this.getSnapshot();
    this.saved = { sessions: s.sessions, outbox: s.pendingOutbox };
  }

  private scheduleSave(): void {
    if (!this.storage || this.saveTimer !== undefined) return;
    const s = this.getSnapshot();
    if (s.sessions === this.saved.sessions && s.pendingOutbox === this.saved.outbox) return;
    this.saveTimer = this.clock.setTimeout(() => {
      this.saveTimer = undefined;
      void this.save();
    }, 50);
  }

  private async save(): Promise<void> {
    if (!this.storage) return;
    const s = this.getSnapshot();
    this.saved = { sessions: s.sessions, outbox: s.pendingOutbox };
    await this.storage.save({
      sessions: [...s.sessions.values()],
      // Bulk uploads are not persisted: they are large and restartable.
      outbox: s.pendingOutbox.filter((e) => e.lane !== P.Lane.l3Bulk),
    });
  }
}
