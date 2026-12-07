// BorgClient: one controller shared by web and React Native. Commands become frames on the
// QoS scheduler; mutating commands also enter the offline outbox (keyed by UUIDv7 clientCmdId)
// and are replayed verbatim after every reconnect until a CommandAck retires them. Sessions
// that fall into needs_resync (seq gap, ResyncRequired, broken snapshot) are re-requested
// automatically with SubscribeSession(wantSnapshot).
import * as P from "./proto.ts";
import { encodeMessage, expectedLaneForKind } from "./proto.ts";
import { BackpressureError, chunkBytes, QosScheduler, type OutboundFrame, type QosOptions } from "./qos.ts";
import { sha256 } from "./sha256.ts";
import type { ClientCacheStorage } from "./storage.ts";
import { BorgStore } from "./store.ts";
import { systemClock, TransportError, type BorgTransport, type Clock, type LinkInfo, type TransportFrame } from "./transport.ts";
import type { BorgClientSnapshot, OutboxEntry } from "./types.ts";
import { bytesToHex, generateUuidV7, hexToBytes } from "./uuidv7.ts";

export type IdLike = string | Uint8Array;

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

export interface UploadResult {
  readonly transferId: string;
  readonly sha256: string;
  readonly cmdIds: readonly string[];
}

export interface PlanItemInput {
  readonly itemId?: IdLike;
  readonly content: string;
  readonly status: number;
}

const toBytes = (id: IdLike): Uint8Array => (typeof id === "string" ? hexToBytes(id) : id);
const toHex = (id: IdLike): string => (typeof id === "string" ? bytesToHex(hexToBytes(id)) : bytesToHex(id));

type CmdBuilder = { setClientCmdId(v: Uint8Array): unknown };

export class BorgClient {
  readonly store = new BorgStore();
  readonly scheduler: QosScheduler;
  readonly transport: BorgTransport;
  private readonly storage: ClientCacheStorage | undefined;
  private readonly clock: Clock;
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
    this.transport = opts.transport;
    this.storage = opts.storage;
    this.clock = opts.clock ?? systemClock;
    this.scheduler = new QosScheduler(opts.qos);
    this.highWater = opts.highWaterBytes ?? 256 * 1024;
    this.maxOutboxBytes = opts.maxOutboxBytes ?? 32 * 1024 * 1024;
    this.unsubs.push(
      this.transport.onStateChange((i) => this.onLink(i)),
      this.transport.onFrame((f) => this.onFrame(f)),
      this.store.subscribe(() => this.scheduleSave()),
    );
  }

  // ---- store access (useSyncExternalStore-compatible) ----

  readonly getSnapshot = (): BorgClientSnapshot => this.store.getSnapshot();
  readonly subscribe = (listener: () => void): (() => void) => this.store.subscribe(listener);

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

  listSessions(opts: { limit?: number; cursor?: bigint; includeArchived?: boolean; query?: string } = {}): boolean {
    return this.request(P.ListSessionsBuilder, P.Kind.ListSessions, (b) => {
      b.setLimit(opts.limit ?? 50).setCursor(opts.cursor ?? 0n).setIncludeArchived(opts.includeArchived ?? false);
      if (opts.query !== undefined) b.setQuery(opts.query);
    });
  }

  createSession(cwd: string, opts: { title?: string; provider?: string; model?: string; effort?: string } = {}): string {
    return this.command(P.CreateSessionBuilder, P.Kind.CreateSession, {}, (b) => {
      b.setCwd(cwd);
      if (opts.title !== undefined) b.setTitle(opts.title);
      if (opts.provider !== undefined) b.setProvider(opts.provider);
      if (opts.model !== undefined) b.setModel(opts.model);
      if (opts.effort !== undefined) b.setEffort(opts.effort);
    });
  }

  /** Subscribes persistently: (re)sent with wantSnapshot on every reconnect. */
  subscribeSession(sessionId: IdLike): void {
    const id = toHex(sessionId);
    this.store.dispatch({ type: "subscribe", sessionId: id });
    this.requestSnapshot(id);
  }

  unsubscribeSession(sessionId: IdLike): void {
    const id = toHex(sessionId);
    this.request(P.UnsubscribeSessionBuilder, P.Kind.UnsubscribeSession, (b) => void b.setSessionId(toBytes(id)));
    this.store.dispatch({ type: "unsubscribe", sessionId: id });
  }

  focusSession(sessionId: IdLike): boolean {
    return this.request(P.FocusSessionBuilder, P.Kind.FocusSession, (b) => void b.setSessionId(toBytes(sessionId)));
  }

  /** SubscribeSession(wantSnapshot) from the last applied seq; the session waits in snapshot_sync. */
  requestSnapshot(sessionId: IdLike): boolean {
    const id = toHex(sessionId);
    if (!this.online) return false;
    const last = this.getSnapshot().sessionViews.get(id)?.lastSeq ?? 0n;
    const sent = this.request(P.SubscribeSessionBuilder, P.Kind.SubscribeSession, (b) => {
      b.setSessionId(toBytes(id)).setWantSnapshot(true);
      if (last > 0n) b.setHasFromSeq(true).setFromSeq(last);
    });
    if (sent) this.store.dispatch({ type: "snapshotRequested", sessionId: id });
    return sent;
  }

  configureSession(
    sessionId: IdLike,
    opts: { provider?: string; model?: string; effort?: string; title?: string; archived?: boolean },
  ): string {
    return this.command(P.ConfigureSessionBuilder, P.Kind.ConfigureSession, { sessionId }, (b) => {
      b.setSessionId(toBytes(sessionId));
      if (opts.provider !== undefined) b.setProvider(opts.provider);
      if (opts.model !== undefined) b.setModel(opts.model);
      if (opts.effort !== undefined) b.setEffort(opts.effort);
      if (opts.title !== undefined) b.setTitle(opts.title);
      if (opts.archived !== undefined) b.setHasArchived(true).setArchived(opts.archived);
    });
  }

  /** Returns the requestId keying snapshot.searches, or undefined while offline. */
  searchSessions(query: string, limit = 20): string | undefined {
    const requestId = generateUuidV7(this.clock.now());
    const ok = this.request(P.SearchSessionsBuilder, P.Kind.SearchSessions, (b) => void b.setRequestId(requestId).setQuery(query).setLimit(limit));
    return ok ? bytesToHex(requestId) : undefined;
  }

  // ---- turns ----

  sendPrompt(sessionId: IdLike, text: string, attachments: readonly IdLike[] = []): string {
    return this.command(P.SendPromptBuilder, P.Kind.SendPrompt, { sessionId }, (b) => {
      b.setSessionId(toBytes(sessionId)).setText(text);
      const l = b.initAttachments(attachments.length);
      attachments.forEach((a, i) => l.setData(i, toBytes(a)));
    });
  }

  steerTurn(sessionId: IdLike, turnId: bigint, text: string): string {
    return this.command(P.SteerTurnBuilder, P.Kind.SteerTurn, { sessionId }, (b) => void b.setSessionId(toBytes(sessionId)).setTurnId(turnId).setText(text));
  }

  cancelTurn(sessionId: IdLike, turnId?: bigint): string {
    return this.command(P.CancelTurnBuilder, P.Kind.CancelTurn, { sessionId }, (b) => {
      b.setSessionId(toBytes(sessionId));
      if (turnId !== undefined) b.setHasTurnId(true).setTurnId(turnId);
    });
  }

  /** Answers an ApprovalRequested, echoing its confirmationToken byte-for-byte. */
  approveAction(approvalId: IdLike, decision: number = P.ApprovalDecision.approveOnce, note?: string): string {
    const id = toHex(approvalId);
    const a = this.getSnapshot().approvals.get(id);
    if (!a) throw new Error(`no pending approval ${id}`);
    return this.command(P.ApproveActionBuilder, P.Kind.ApproveAction, { sessionId: a.sessionId, approvalId: id }, (b) => {
      b.setSessionId(toBytes(a.sessionId)).setApprovalId(toBytes(id)).setDecision(decision).setConfirmationToken(a.confirmationToken);
      if (note !== undefined) b.setNote(note);
    });
  }

  answerQuestion(sessionId: IdLike, questionId: IdLike, answer: string, choiceIndex?: number): string {
    return this.command(P.AnswerQuestionBuilder, P.Kind.AnswerQuestion, { sessionId }, (b) => {
      b.setSessionId(toBytes(sessionId)).setQuestionId(toBytes(questionId)).setAnswer(answer);
      if (choiceIndex !== undefined) b.setHasChoiceIndex(true).setChoiceIndex(choiceIndex);
    });
  }

  undoTurn(sessionId: IdLike, checkpointId: IdLike): string {
    return this.command(P.UndoToBuilder, P.Kind.UndoTo, { sessionId }, (b) => void b.setSessionId(toBytes(sessionId)).setCheckpointId(toBytes(checkpointId)));
  }

  redoTurn(sessionId: IdLike, checkpointId: IdLike): string {
    return this.command(P.RedoToBuilder, P.Kind.RedoTo, { sessionId }, (b) => void b.setSessionId(toBytes(sessionId)).setCheckpointId(toBytes(checkpointId)));
  }

  forkSession(sessionId: IdLike, opts: { fromCheckpoint?: IdLike; title?: string } = {}): string {
    return this.command(P.ForkSessionBuilder, P.Kind.ForkSession, { sessionId }, (b) => {
      b.setSessionId(toBytes(sessionId));
      if (opts.fromCheckpoint !== undefined) b.setFromCheckpoint(toBytes(opts.fromCheckpoint));
      if (opts.title !== undefined) b.setTitle(opts.title);
    });
  }

  spawnSubagent(sessionId: IdLike, taskName: string, prompt: string, opts: { parentAgentId?: IdLike; model?: string } = {}): string {
    return this.command(P.SpawnSubagentBuilder, P.Kind.SpawnSubagent, { sessionId }, (b) => {
      b.setSessionId(toBytes(sessionId)).setTaskName(taskName).setPrompt(prompt);
      if (opts.parentAgentId !== undefined) b.setParentAgentId(toBytes(opts.parentAgentId));
      if (opts.model !== undefined) b.setModel(opts.model);
    });
  }

  controlGoal(sessionId: IdLike, action: number, objective?: string): string {
    return this.command(P.ControlGoalBuilder, P.Kind.ControlGoal, { sessionId }, (b) => {
      b.setSessionId(toBytes(sessionId)).setAction(action);
      if (objective !== undefined) b.setObjective(objective);
    });
  }

  updatePlan(sessionId: IdLike, expectedRevision: bigint, items: readonly PlanItemInput[]): string {
    return this.command(P.UpdatePlanBuilder, P.Kind.UpdatePlan, { sessionId }, (b) => {
      b.setSessionId(toBytes(sessionId)).setExpectedRevision(expectedRevision);
      const l = b.initItems(items.length);
      items.forEach((it, i) => {
        l.get(i).setItemId(it.itemId !== undefined ? toBytes(it.itemId) : generateUuidV7(this.clock.now())).setContent(it.content).setStatus(it.status);
      });
    });
  }

  // ---- blobs, media, extensions, push ----

  /** StartBlobUpload, <= 4000 B BlobChunkCmd frames on L3_BULK, FinishBlobUpload. */
  uploadBlob(data: Uint8Array, mime: string, name?: string): UploadResult {
    const transferId = generateUuidV7(this.clock.now());
    const digest = sha256(data);
    const chunks = chunkBytes(data);
    const bulkBytes = chunks.length * 4096 + 1024;
    if (this.outboxBytes() + bulkBytes > this.maxOutboxBytes) throw new BackpressureError(P.Lane.l3Bulk, this.outboxBytes(), this.maxOutboxBytes);
    const cmdIds = [
      this.command(P.StartBlobUploadBuilder, P.Kind.StartBlobUpload, {}, (b) => {
        b.setTransferId(transferId).setTotalLen(BigInt(data.length)).setSha256(digest).setMime(mime);
        if (name !== undefined) b.setName(name);
      }),
    ];
    let offset = 0;
    for (const c of chunks) {
      const at = BigInt(offset);
      cmdIds.push(this.command(P.BlobChunkCmdBuilder, P.Kind.BlobChunkCmd, {}, (b) => void b.setTransferId(transferId).setOffset(at).setData(c)));
      offset += c.length;
    }
    cmdIds.push(this.command(P.FinishBlobUploadBuilder, P.Kind.FinishBlobUpload, {}, (b) => void b.setTransferId(transferId)));
    return { transferId: bytesToHex(transferId), sha256: bytesToHex(digest), cmdIds };
  }

  /** Returns the transferId keying snapshot.blobs, or undefined while offline. */
  requestBlob(blobId: IdLike, opts: { offset?: bigint; maxLen?: bigint } = {}): string | undefined {
    const transferId = generateUuidV7(this.clock.now());
    const ok = this.request(P.RequestBlobBuilder, P.Kind.RequestBlob, (b) => {
      b.setTransferId(transferId).setBlobId(toBytes(blobId)).setOffset(opts.offset ?? 0n);
      if (opts.maxLen !== undefined) b.setHasMaxLen(true).setMaxLen(opts.maxLen);
    });
    return ok ? bytesToHex(transferId) : undefined;
  }

  /** Transcripts arrive in snapshot.transcripts keyed by the returned cmdId. */
  transcribeAudio(audioBlobId: IdLike, mime: string, opts: { sessionId?: IdLike; language?: string } = {}): string {
    return this.command(P.TranscribeAudioBuilder, P.Kind.TranscribeAudio, opts.sessionId !== undefined ? { sessionId: opts.sessionId } : {}, (b) => {
      b.setAudioBlobId(toBytes(audioBlobId)).setMime(mime);
      if (opts.sessionId !== undefined) b.setSessionId(toBytes(opts.sessionId));
      if (opts.language !== undefined) b.setLanguage(opts.language);
    });
  }

  captureInject(sessionId: IdLike, kind: number, opts: { blobId?: IdLike; text?: string; caption?: string } = {}): string {
    return this.command(P.CaptureInjectBuilder, P.Kind.CaptureInject, { sessionId }, (b) => {
      b.setSessionId(toBytes(sessionId)).setKind(kind);
      if (opts.blobId !== undefined) b.setBlobId(toBytes(opts.blobId));
      if (opts.text !== undefined) b.setText(opts.text);
      if (opts.caption !== undefined) b.setCaption(opts.caption);
    });
  }

  invokeExtension(extensionId: string, action: string, payload: Uint8Array, sessionId?: IdLike): string {
    return this.command(P.InvokeExtensionBuilder, P.Kind.InvokeExtension, sessionId !== undefined ? { sessionId } : {}, (b) => {
      b.setExtensionId(extensionId).setAction(action).setPayload(payload);
      if (sessionId !== undefined) b.setSessionId(toBytes(sessionId));
    });
  }

  registerPushToken(provider: number, token: Uint8Array | string, appId: string, sandbox = false): string {
    const bytes = typeof token === "string" ? new TextEncoder().encode(token) : token;
    return this.command(P.RegisterPushTokenBuilder, P.Kind.RegisterPushToken, {}, (b) => void b.setProvider(provider).setToken(bytes).setAppId(appId).setSandbox(sandbox));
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

  private command<B extends CmdBuilder>(
    ctor: { initRoot(b: P.Builder): B },
    kind: number,
    meta: { sessionId?: IdLike; approvalId?: string },
    fill: (b: B) => void,
  ): string {
    const cmdId = generateUuidV7(this.clock.now());
    const payload = encodeMessage(ctor, kind, (b) => {
      b.setClientCmdId(cmdId);
      fill(b);
    });
    if (this.outboxBytes() + payload.length > this.maxOutboxBytes) throw new BackpressureError(expectedLaneForKind(kind)!, this.outboxBytes(), this.maxOutboxBytes);
    const entry: OutboxEntry = {
      cmdId: bytesToHex(cmdId),
      kind,
      lane: expectedLaneForKind(kind)!,
      payload,
      status: "queued",
      enqueuedAtMs: this.clock.now(),
      ...(meta.sessionId !== undefined ? { sessionId: toHex(meta.sessionId) } : {}),
      ...(meta.approvalId !== undefined ? { approvalId: meta.approvalId } : {}),
    };
    this.store.dispatch({ type: "enqueue", entry });
    this.schedulePump();
    return entry.cmdId;
  }

  /** Non-mutating request: only meaningful online (subscriptions are replayed separately). */
  private request<B>(ctor: { initRoot(b: P.Builder): B }, kind: number, fill: (b: B) => void): boolean {
    if (!this.online) return false;
    const payload = encodeMessage(ctor, kind, fill);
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
