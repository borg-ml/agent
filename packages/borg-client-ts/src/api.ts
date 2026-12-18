// The client surface shared by every transport. BorgClient (WebSocket / loopback, web) and
// NativeBorgClient (JSI over native/borg_client, mobile) both extend BorgClientBase, so every
// command is encoded by the same code and React bindings (web_adapter.ts) see one API.
import * as P from "./proto.ts";
import { encodeMessage, expectedLaneForKind } from "./proto.ts";
import { chunkBytes } from "./qos.ts";
import { sha256 } from "./sha256.ts";
import { BorgStore } from "./store.ts";
import type { Clock } from "./transport.ts";
import type { BorgClientSnapshot, OutboxEntry } from "./types.ts";
import { bytesToHex, generateUuidV7, hexToBytes } from "./uuidv7.ts";
import type { ExternalStoreSource } from "./web_adapter.ts";

export type IdLike = string | Uint8Array;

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

/** One `borg.control` reply (`{"ok":true,"result":…}` or `{"ok":false,"error":…}`). */
export interface ControlReply {
  readonly ok: boolean;
  readonly result?: unknown;
  readonly error?: string;
}

export interface ControlCallOptions {
  readonly sessionId?: IdLike;
  readonly timeoutMs?: number;
}

export const toIdBytes = (id: IdLike): Uint8Array => (typeof id === "string" ? hexToBytes(id) : id);
export const toIdHex = (id: IdLike): string => (typeof id === "string" ? bytesToHex(hexToBytes(id)) : bytesToHex(id));

/** Everything a web or React Native UI may call; implemented by BorgClient and NativeBorgClient. */
export interface BorgClientApi extends ExternalStoreSource<BorgClientSnapshot> {
  readonly store: BorgStore;
  /** True once Welcome arrived on the current link (non-mutating requests flow). */
  readonly online: boolean;
  connect(): Promise<void>;
  disconnect(): void;
  notifyNetworkChanged(): void;
  dispose(): Promise<void>;

  listSessions(opts?: { limit?: number; cursor?: bigint; includeArchived?: boolean; query?: string }): boolean;
  /** Returns the requestId keying snapshot.searches, or undefined while offline. */
  searchSessions(query: string, limit?: number): string | undefined;
  createSession(cwd: string, opts?: { title?: string; provider?: string; model?: string; effort?: string }): string;
  configureSession(sessionId: IdLike, opts: { provider?: string; model?: string; effort?: string; title?: string; archived?: boolean }): string;
  /** Persistent subscription, resumed on every reconnect. */
  subscribeSession(sessionId: IdLike): void;
  unsubscribeSession(sessionId: IdLike): void;
  /** Re-fetches a subscribed session (SubscribeSession wantSnapshot); false while offline. */
  requestSnapshot(sessionId: IdLike): boolean;
  focusSession(sessionId: IdLike): boolean;

  sendPrompt(sessionId: IdLike, text: string, attachments?: readonly IdLike[]): string;
  steerTurn(sessionId: IdLike, turnId: bigint, text: string): string;
  cancelTurn(sessionId: IdLike, turnId?: bigint): string;
  /** Answers an ApprovalRequested, echoing its confirmationToken byte-for-byte. */
  approveAction(approvalId: IdLike, decision?: number, note?: string): string;
  answerQuestion(sessionId: IdLike, questionId: IdLike, answer: string, choiceIndex?: number): string;
  provideSecret(sessionId: IdLike, requestId: IdLike, secret: Uint8Array | string, remember?: boolean): string;
  undoTo(sessionId: IdLike, checkpointId: IdLike): string;
  redoTo(sessionId: IdLike, checkpointId: IdLike): string;
  forkSession(sessionId: IdLike, opts?: { fromCheckpoint?: IdLike; title?: string }): string;
  spawnSubagent(sessionId: IdLike, taskName: string, prompt: string, opts?: { parentAgentId?: IdLike; model?: string }): string;
  controlGoal(sessionId: IdLike, action: number, objective?: string): string;
  updatePlan(sessionId: IdLike, expectedRevision: bigint, items: readonly PlanItemInput[]): string;

  uploadBlob(data: Uint8Array, mime: string, name?: string): UploadResult;
  /** Returns the transferId keying snapshot.blobs, or undefined while offline. */
  requestBlob(blobId: IdLike, opts?: { offset?: bigint; maxLen?: bigint }): string | undefined;
  transcribeAudio(audioBlobId: IdLike, mime: string, opts?: { sessionId?: IdLike; language?: string }): string;
  captureInject(sessionId: IdLike, kind: number, opts?: { blobId?: IdLike; text?: string; caption?: string }): string;
  invokeExtension(extensionId: string, action: string, payload: Uint8Array, sessionId?: IdLike): string;
  /** Calls `borg.control` and resolves its JSON reply; rejects on timeout, malformed reply,
   *  or daemon command rejection. The reply is never inferred from another command. */
  callControl(method: string, params?: Record<string, unknown>, opts?: ControlCallOptions): Promise<ControlReply>;
  registerPushToken(provider: number, token: Uint8Array | string, appId: string, sandbox?: boolean): string;
}

type CmdBuilder = { setClientCmdId(v: Uint8Array): unknown };

/** Shared command encoding; subclasses decide how commands and requests reach the daemon. */
export abstract class BorgClientBase implements BorgClientApi {
  readonly store = new BorgStore();

  constructor(protected readonly clock: Clock) {}

  readonly getSnapshot = (): BorgClientSnapshot => this.store.getSnapshot();
  readonly subscribe = (listener: () => void): (() => void) => this.store.subscribe(listener);

  abstract get online(): boolean;
  abstract connect(): Promise<void>;
  abstract disconnect(): void;
  abstract notifyNetworkChanged(): void;
  abstract dispose(): Promise<void>;
  abstract subscribeSession(sessionId: IdLike): void;
  abstract unsubscribeSession(sessionId: IdLike): void;
  abstract requestSnapshot(sessionId: IdLike): boolean;

  /** Hands a mutating command (already in OutboxEntry form) to the durable outbox. */
  protected abstract submitCommand(entry: OutboxEntry): void;
  /** Sends a non-mutating request now; false when the link is not ready. */
  protected abstract sendRequest(kind: number, payload: Uint8Array): boolean;
  /** Throws BackpressureError when `bytes` more on `lane` would overflow the outbox. */
  protected reserveOutbox(_lane: number, _bytes: number): void {}

  // ---- sessions ----

  listSessions(opts: { limit?: number; cursor?: bigint; includeArchived?: boolean; query?: string } = {}): boolean {
    return this.request(P.ListSessionsBuilder, P.Kind.ListSessions, (b) => {
      b.setLimit(opts.limit ?? 50).setCursor(opts.cursor ?? 0n).setIncludeArchived(opts.includeArchived ?? false);
      if (opts.query !== undefined) b.setQuery(opts.query);
    });
  }

  searchSessions(query: string, limit = 20): string | undefined {
    const requestId = generateUuidV7(this.clock.now());
    const ok = this.request(P.SearchSessionsBuilder, P.Kind.SearchSessions, (b) => void b.setRequestId(requestId).setQuery(query).setLimit(limit));
    return ok ? bytesToHex(requestId) : undefined;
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

  configureSession(
    sessionId: IdLike,
    opts: { provider?: string; model?: string; effort?: string; title?: string; archived?: boolean },
  ): string {
    return this.command(P.ConfigureSessionBuilder, P.Kind.ConfigureSession, { sessionId }, (b) => {
      b.setSessionId(toIdBytes(sessionId));
      if (opts.provider !== undefined) b.setProvider(opts.provider);
      if (opts.model !== undefined) b.setModel(opts.model);
      if (opts.effort !== undefined) b.setEffort(opts.effort);
      if (opts.title !== undefined) b.setTitle(opts.title);
      if (opts.archived !== undefined) b.setHasArchived(true).setArchived(opts.archived);
    });
  }

  focusSession(sessionId: IdLike): boolean {
    return this.request(P.FocusSessionBuilder, P.Kind.FocusSession, (b) => void b.setSessionId(toIdBytes(sessionId)));
  }

  // ---- turns ----

  sendPrompt(sessionId: IdLike, text: string, attachments: readonly IdLike[] = []): string {
    return this.command(P.SendPromptBuilder, P.Kind.SendPrompt, { sessionId }, (b) => {
      b.setSessionId(toIdBytes(sessionId)).setText(text);
      const l = b.initAttachments(attachments.length);
      attachments.forEach((a, i) => l.setData(i, toIdBytes(a)));
    });
  }

  steerTurn(sessionId: IdLike, turnId: bigint, text: string): string {
    return this.command(P.SteerTurnBuilder, P.Kind.SteerTurn, { sessionId }, (b) => void b.setSessionId(toIdBytes(sessionId)).setTurnId(turnId).setText(text));
  }

  cancelTurn(sessionId: IdLike, turnId?: bigint): string {
    return this.command(P.CancelTurnBuilder, P.Kind.CancelTurn, { sessionId }, (b) => {
      b.setSessionId(toIdBytes(sessionId));
      if (turnId !== undefined) b.setHasTurnId(true).setTurnId(turnId);
    });
  }

  approveAction(approvalId: IdLike, decision: number = P.ApprovalDecision.approveOnce, note?: string): string {
    const id = toIdHex(approvalId);
    const a = this.getSnapshot().approvals.get(id);
    if (!a) throw new Error(`no pending approval ${id}`);
    if (a.blocked) throw new Error(a.blocked);
    return this.command(P.ApproveActionBuilder, P.Kind.ApproveAction, { sessionId: a.sessionId, approvalId: id }, (b) => {
      b.setSessionId(toIdBytes(a.sessionId)).setApprovalId(toIdBytes(id)).setDecision(decision).setConfirmationToken(a.confirmationToken);
      if (note !== undefined) b.setNote(note);
    });
  }

  answerQuestion(sessionId: IdLike, questionId: IdLike, answer: string, choiceIndex?: number): string {
    return this.command(P.AnswerQuestionBuilder, P.Kind.AnswerQuestion, { sessionId }, (b) => {
      b.setSessionId(toIdBytes(sessionId)).setQuestionId(toIdBytes(questionId)).setAnswer(answer);
      if (choiceIndex !== undefined) b.setHasChoiceIndex(true).setChoiceIndex(choiceIndex);
    });
  }

  provideSecret(sessionId: IdLike, requestId: IdLike, secret: Uint8Array | string, remember = false): string {
    const bytes = typeof secret === "string" ? new TextEncoder().encode(secret) : secret;
    return this.command(P.ProvideSecretBuilder, P.Kind.ProvideSecret, { sessionId }, (b) =>
      void b.setSessionId(toIdBytes(sessionId)).setRequestId(toIdBytes(requestId)).setSecret(bytes).setRemember(remember),
    );
  }

  undoTo(sessionId: IdLike, checkpointId: IdLike): string {
    return this.command(P.UndoToBuilder, P.Kind.UndoTo, { sessionId }, (b) => void b.setSessionId(toIdBytes(sessionId)).setCheckpointId(toIdBytes(checkpointId)));
  }

  redoTo(sessionId: IdLike, checkpointId: IdLike): string {
    return this.command(P.RedoToBuilder, P.Kind.RedoTo, { sessionId }, (b) => void b.setSessionId(toIdBytes(sessionId)).setCheckpointId(toIdBytes(checkpointId)));
  }

  forkSession(sessionId: IdLike, opts: { fromCheckpoint?: IdLike; title?: string } = {}): string {
    return this.command(P.ForkSessionBuilder, P.Kind.ForkSession, { sessionId }, (b) => {
      b.setSessionId(toIdBytes(sessionId));
      if (opts.fromCheckpoint !== undefined) b.setFromCheckpoint(toIdBytes(opts.fromCheckpoint));
      if (opts.title !== undefined) b.setTitle(opts.title);
    });
  }

  spawnSubagent(sessionId: IdLike, taskName: string, prompt: string, opts: { parentAgentId?: IdLike; model?: string } = {}): string {
    return this.command(P.SpawnSubagentBuilder, P.Kind.SpawnSubagent, { sessionId }, (b) => {
      b.setSessionId(toIdBytes(sessionId)).setTaskName(taskName).setPrompt(prompt);
      if (opts.parentAgentId !== undefined) b.setParentAgentId(toIdBytes(opts.parentAgentId));
      if (opts.model !== undefined) b.setModel(opts.model);
    });
  }

  controlGoal(sessionId: IdLike, action: number, objective?: string): string {
    return this.command(P.ControlGoalBuilder, P.Kind.ControlGoal, { sessionId }, (b) => {
      b.setSessionId(toIdBytes(sessionId)).setAction(action);
      if (objective !== undefined) b.setObjective(objective);
    });
  }

  updatePlan(sessionId: IdLike, expectedRevision: bigint, items: readonly PlanItemInput[]): string {
    return this.command(P.UpdatePlanBuilder, P.Kind.UpdatePlan, { sessionId }, (b) => {
      b.setSessionId(toIdBytes(sessionId)).setExpectedRevision(expectedRevision);
      const l = b.initItems(items.length);
      items.forEach((it, i) => {
        l.get(i).setItemId(it.itemId !== undefined ? toIdBytes(it.itemId) : generateUuidV7(this.clock.now())).setContent(it.content).setStatus(it.status);
      });
    });
  }

  // ---- blobs, media, extensions, push ----

  /** StartBlobUpload, <= 4000 B BlobChunkCmd frames on L3_BULK, FinishBlobUpload. */
  uploadBlob(data: Uint8Array, mime: string, name?: string): UploadResult {
    const transferId = generateUuidV7(this.clock.now());
    const digest = sha256(data);
    const chunks = chunkBytes(data);
    this.reserveOutbox(P.Lane.l3Bulk, chunks.length * 4096 + 1024);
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

  requestBlob(blobId: IdLike, opts: { offset?: bigint; maxLen?: bigint } = {}): string | undefined {
    const transferId = generateUuidV7(this.clock.now());
    const ok = this.request(P.RequestBlobBuilder, P.Kind.RequestBlob, (b) => {
      b.setTransferId(transferId).setBlobId(toIdBytes(blobId)).setOffset(opts.offset ?? 0n);
      if (opts.maxLen !== undefined) b.setHasMaxLen(true).setMaxLen(opts.maxLen);
    });
    return ok ? bytesToHex(transferId) : undefined;
  }

  /** Transcripts arrive in snapshot.transcripts keyed by the returned cmdId. */
  transcribeAudio(audioBlobId: IdLike, mime: string, opts: { sessionId?: IdLike; language?: string } = {}): string {
    return this.command(P.TranscribeAudioBuilder, P.Kind.TranscribeAudio, opts.sessionId !== undefined ? { sessionId: opts.sessionId } : {}, (b) => {
      b.setAudioBlobId(toIdBytes(audioBlobId)).setMime(mime);
      if (opts.sessionId !== undefined) b.setSessionId(toIdBytes(opts.sessionId));
      if (opts.language !== undefined) b.setLanguage(opts.language);
    });
  }

  captureInject(sessionId: IdLike, kind: number, opts: { blobId?: IdLike; text?: string; caption?: string } = {}): string {
    return this.command(P.CaptureInjectBuilder, P.Kind.CaptureInject, { sessionId }, (b) => {
      b.setSessionId(toIdBytes(sessionId)).setKind(kind);
      if (opts.blobId !== undefined) b.setBlobId(toIdBytes(opts.blobId));
      if (opts.text !== undefined) b.setText(opts.text);
      if (opts.caption !== undefined) b.setCaption(opts.caption);
    });
  }

  invokeExtension(extensionId: string, action: string, payload: Uint8Array, sessionId?: IdLike): string {
    return this.command(P.InvokeExtensionBuilder, P.Kind.InvokeExtension, sessionId !== undefined ? { sessionId } : {}, (b) => {
      b.setExtensionId(extensionId).setAction(action).setPayload(payload);
      if (sessionId !== undefined) b.setSessionId(toIdBytes(sessionId));
    });
  }

  callControl(method: string, params: Record<string, unknown> = {}, opts: ControlCallOptions = {}): Promise<ControlReply> {
    return new Promise<ControlReply>((resolve, reject) => {
      let cmdId: string;
      try {
        const payload = new TextEncoder().encode(JSON.stringify(params));
        cmdId = this.invokeExtension("borg.control", method, payload, opts.sessionId);
      } catch (error) {
        reject(error);
        return;
      }
      let settled = false;
      let timer: unknown;
      let unsubscribe: (() => void) | undefined;
      const finish = (fn: () => void): void => {
        if (settled) return;
        settled = true;
        if (timer !== undefined) this.clock.clearTimeout(timer);
        unsubscribe?.();
        fn();
      };
      const check = (): void => {
        const snap = this.store.getSnapshot();
        const result = snap.commandResults.get(cmdId);
        if (result?.status === "rejected") {
          finish(() => resolve({ ok: false, error: result.message || "borgd rejected the request" }));
          return;
        }
        const blob = snap.blobs.get(cmdId);
        if (!blob?.data) return;
        let reply: ControlReply;
        try {
          reply = JSON.parse(new TextDecoder().decode(blob.data)) as ControlReply;
          if (typeof reply !== "object" || reply === null || typeof reply.ok !== "boolean") throw new Error("bad reply");
        } catch {
          finish(() => reject(new Error(`${method}: malformed borg.control reply`)));
          return;
        }
        finish(() => resolve(reply));
      };
      const timeoutMs = opts.timeoutMs ?? 15000;
      unsubscribe = this.subscribe(check);
      timer = this.clock.setTimeout(
        () => finish(() => reject(new Error(`${method}: timed out waiting for borgd`))),
        timeoutMs,
      );
      check();
    });
  }

  registerPushToken(provider: number, token: Uint8Array | string, appId: string, sandbox = false): string {
    const bytes = typeof token === "string" ? new TextEncoder().encode(token) : token;
    return this.command(P.RegisterPushTokenBuilder, P.Kind.RegisterPushToken, {}, (b) => void b.setProvider(provider).setToken(bytes).setAppId(appId).setSandbox(sandbox));
  }

  // ---- internals ----

  /** Mutating command: fresh UUIDv7 clientCmdId, encoded once, then submitted to the outbox. */
  protected command<B extends CmdBuilder>(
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
    const lane = expectedLaneForKind(kind)!;
    this.reserveOutbox(lane, payload.length);
    this.submitCommand({
      cmdId: bytesToHex(cmdId),
      kind,
      lane,
      payload,
      status: "queued",
      enqueuedAtMs: this.clock.now(),
      ...(meta.sessionId !== undefined ? { sessionId: toIdHex(meta.sessionId) } : {}),
      ...(meta.approvalId !== undefined ? { approvalId: meta.approvalId } : {}),
    });
    return bytesToHex(cmdId);
  }

  protected request<B>(ctor: { initRoot(b: P.Builder): B }, kind: number, fill: (b: B) => void): boolean {
    if (!this.online) return false;
    return this.sendRequest(kind, encodeMessage(ctor, kind, fill));
  }
}
