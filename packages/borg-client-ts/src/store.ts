// Pure deterministic reducer over daemon frames and local intents, plus a
// useSyncExternalStore-compatible store. Every update replaces only the objects on the
// changed path, so selectors keyed on identity skip unaffected sessions while deltas stream.
import * as P from "./proto.ts";
import { bytesToHex } from "./uuidv7.ts";
import {
  isSyncTransitionAllowed,
  type ApprovalRequestView,
  type BlockEntry,
  type BlobDownloadView,
  type BorgClientSnapshot,
  type ClientCounters,
  type CommandResultStatus,
  type CommandResultView,
  type LinkState,
  type OutboxEntry,
  type ProtocolErrorView,
  type RenderBlockView,
  type RouteKind,
  type SessionSummaryView,
  type SessionViewState,
  type SubagentNodeView,
  type SyncState,
} from "./types.ts";

export type StoreAction =
  | { readonly type: "frame"; readonly kind: number; readonly lane: number; readonly payload: Uint8Array; readonly nowMs: number }
  | { readonly type: "link"; readonly link: LinkState; readonly route?: RouteKind }
  | { readonly type: "enqueue"; readonly entry: OutboxEntry }
  | { readonly type: "markSent"; readonly cmdIds: readonly string[] }
  /** Drops an entry the outbox refused. */
  | { readonly type: "dequeue"; readonly cmdId: string }
  | { readonly type: "subscribe"; readonly sessionId: string }
  | { readonly type: "unsubscribe"; readonly sessionId: string }
  /** A SubscribeSession(wantSnapshot) went out: the session now waits for a snapshot. */
  | { readonly type: "snapshotRequested"; readonly sessionId: string }
  | { readonly type: "hydrate"; readonly sessions: readonly SessionSummaryView[]; readonly outbox: readonly OutboxEntry[] }
  // ---- native/borg_client engine (NativeBorgClient): the engine already validated, ordered and
  // cached what these carry, so they are applied without the frame path's seq/sync gating.
  /** RenderBlockDelta / RenderBlockCommit the engine applied at its seq. */
  | { readonly type: "engineBlock"; readonly kind: number; readonly lane: number; readonly payload: Uint8Array }
  /** BORG_EV_SYNC_STATE: authoritative sync state and last applied seq. */
  | { readonly type: "syncState"; readonly sessionId: string; readonly sync: SyncState; readonly lastSeq: bigint }
  /** Blocks reloaded from the engine's SQLite cache (cold start, snapshot applied). */
  | { readonly type: "sessionBlocks"; readonly sessionId: string; readonly lastSeq: bigint; readonly blocks: readonly BlockEntry[] }
  | { readonly type: "stats"; readonly rttMs?: number; readonly counters: Partial<ClientCounters> }
  | { readonly type: "protocolError"; readonly error: ProtocolErrorView };

const MAX_RESULTS = 256;
const MAX_BLOB_BYTES = 64 * 1024 * 1024;

const ZERO_COUNTERS: ClientCounters = {
  deltasApplied: 0,
  deltasStale: 0,
  deltasRejected: 0,
  snapshotsApplied: 0,
  snapshotsRejected: 0,
  resyncs: 0,
  decodeErrors: 0,
};

export function initialSnapshot(): BorgClientSnapshot {
  return {
    link: "disconnected",
    sessions: new Map(),
    sessionViews: new Map(),
    approvals: new Map(),
    pendingOutbox: [],
    commandResults: new Map(),
    searches: new Map(),
    transcripts: new Map(),
    blobs: new Map(),
    counters: ZERO_COUNTERS,
  };
}

// ---- helpers ---------------------------------------------------------------------------------

function withEntry<K, V>(m: ReadonlyMap<K, V>, k: K, v: V, max = Infinity): ReadonlyMap<K, V> {
  const n = new Map(m);
  n.delete(k);
  n.set(k, v);
  while (n.size > max) n.delete(n.keys().next().value as K);
  return n;
}

function withoutEntry<K, V>(m: ReadonlyMap<K, V>, k: K): ReadonlyMap<K, V> {
  if (!m.has(k)) return m;
  const n = new Map(m);
  n.delete(k);
  return n;
}

function count(s: BorgClientSnapshot, key: keyof ClientCounters, by = 1): BorgClientSnapshot {
  return { ...s, counters: { ...s.counters, [key]: s.counters[key] + by } };
}

const hex = bytesToHex;
const optText = (has: boolean, v: string): string | undefined => (has ? v : undefined);

/** v2 truncates approval text fields without a flag; refuse to answer near the limits. */
const APPROVAL_TRUNCATED_NOTE = "This request may be truncated. Check the action independently before deciding.";
function approvalTruncated(title: string, detail: string, toolName: string | undefined): boolean {
  const bytes = (text: string): number => new TextEncoder().encode(text).length;
  return bytes(title) >= 247 || bytes(detail) >= 7997 || (toolName !== undefined && bytes(toolName) >= 117);
}

/** Drops undefined members so views satisfy exactOptionalPropertyTypes and stay JSON-clean. */
type Clean<T> = { [K in keyof T as undefined extends T[K] ? never : K]: T[K] } & {
  [K in keyof T as undefined extends T[K] ? K : never]?: Exclude<T[K], undefined>;
};
function clean<T extends object>(o: T): Clean<T> {
  for (const k of Object.keys(o) as (keyof T)[]) if (o[k] === undefined) delete o[k];
  return o as Clean<T>;
}

function subagentView(n: P.SubagentNode): SubagentNodeView {
  return clean({
    agentId: hex(n.agentId),
    parentId: n.hasParentId ? hex(n.parentId) : undefined,
    name: n.name,
    state: n.state,
    summary: optText(n.hasSummary, n.summary),
    model: optText(n.hasModel, n.model),
  }) as SubagentNodeView;
}

/** Converts a zero-copy RenderBlock reader into an owned view. Unknown variants become placeholders. */
export function renderBlockView(r: P.RenderBlock): RenderBlockView {
  const W = P.RenderBlockWhich;
  switch (r.which) {
    case W.markdown: {
      const m = r.markdown;
      return clean({ kind: "markdown", text: m.text, meta: optText(m.hasMeta, m.meta) }) as RenderBlockView;
    }
    case W.thinking: {
      const t = r.thinking;
      return clean({ kind: "thinking", text: t.text, collapsed: t.collapsed, durationMs: t.hasDurationMs ? t.durationMs : undefined }) as RenderBlockView;
    }
    case W.toolCallCard: {
      const t = r.toolCallCard;
      return clean({
        kind: "toolCallCard",
        callId: t.callId,
        toolName: t.toolName,
        status: t.status,
        summary: t.summary,
        inputPreview: optText(t.hasInputPreview, t.inputPreview),
        outputPreview: optText(t.hasOutputPreview, t.outputPreview),
        exitCode: t.hasExitCode ? t.exitCode : undefined,
        durationMs: t.hasDurationMs ? t.durationMs : undefined,
      }) as RenderBlockView;
    }
    case W.diffHunk: {
      const d = r.diffHunk;
      return clean({
        kind: "diffHunk",
        path: d.path,
        oldStart: d.oldStart,
        oldLines: d.oldLines,
        newStart: d.newStart,
        newLines: d.newLines,
        unified: d.unified,
        language: optText(d.hasLanguage, d.language),
      }) as RenderBlockView;
    }
    case W.imageRef: {
      const i = r.imageRef;
      return clean({
        kind: "imageRef",
        blobId: hex(i.blobId),
        mime: i.mime,
        width: i.width,
        height: i.height,
        byteLen: Number(i.byteLen),
        alt: optText(i.hasAlt, i.alt),
      }) as RenderBlockView;
    }
    case W.approvalCard: {
      const a = r.approvalCard;
      return clean({
        kind: "approvalCard",
        approvalId: hex(a.approvalId),
        title: a.title,
        detail: a.detail,
        risk: a.risk,
        toolName: optText(a.hasToolName, a.toolName),
        decision: a.hasDecision ? a.decision : undefined,
        expiresAtMs: a.hasExpiresAtMs ? Number(a.expiresAtMs) : undefined,
      }) as RenderBlockView;
    }
    case W.subagentTree:
      return { kind: "subagentTree", nodes: [...r.subagentTree.nodes].map(subagentView) };
    case W.undoCheckpoint: {
      const u = r.undoCheckpoint;
      return {
        kind: "undoCheckpoint",
        checkpointId: hex(u.checkpointId),
        label: u.label,
        createdAtMs: Number(u.createdAtMs),
        filesChanged: u.filesChanged,
        canRedo: u.canRedo,
      };
    }
    case W.dictationStatus: {
      const d = r.dictationStatus;
      return clean({ kind: "dictationStatus", state: d.state, elapsedMs: d.elapsedMs, partialText: optText(d.hasPartialText, d.partialText) }) as RenderBlockView;
    }
    case W.connectionHealth: {
      const c = r.connectionHealth;
      return clean({ kind: "connectionHealth", state: c.state, rttMs: c.rttMs, viaRelay: c.viaRelay, detail: optText(c.hasDetail, c.detail) }) as RenderBlockView;
    }
    case W.extensionWidget: {
      const e = r.extensionWidget;
      return {
        kind: "extensionWidget",
        extensionId: e.extensionId,
        widgetType: e.widgetType,
        version: e.version,
        contentType: e.contentType,
        payload: e.payload.slice(),
      };
    }
    case W.systemNotice: {
      const n = r.systemNotice;
      return clean({ kind: "systemNotice", level: n.level, text: n.text, code: optText(n.hasCode, n.code) }) as RenderBlockView;
    }
    default:
      return { kind: "unknown", discriminant: r.which };
  }
}

function appendText(b: RenderBlockView, text: string): RenderBlockView | undefined {
  switch (b.kind) {
    case "markdown":
    case "thinking":
    case "systemNotice":
      return { ...b, text: b.text + text };
    case "toolCallCard":
      return { ...b, outputPreview: (b.outputPreview ?? "") + text };
    case "dictationStatus":
      return { ...b, partialText: (b.partialText ?? "") + text };
    default:
      return undefined;
  }
}

function upsertBlock(blocks: readonly BlockEntry[], e: BlockEntry): readonly BlockEntry[] {
  for (let i = blocks.length - 1; i >= 0; i--) {
    const b = blocks[i]!;
    if (b.blockId === e.blockId) {
      const n = blocks.slice();
      n[i] = e;
      return n;
    }
    if (b.blockId < e.blockId) return [...blocks.slice(0, i + 1), e, ...blocks.slice(i + 1)];
  }
  return [e, ...blocks];
}

function findBlock(blocks: readonly BlockEntry[], id: bigint): BlockEntry | undefined {
  for (let i = blocks.length - 1; i >= 0; i--) if (blocks[i]!.blockId === id) return blocks[i];
  return undefined;
}

function newView(sessionId: string): SessionViewState {
  return { sessionId, subscribed: false, sync: "detached", lastSeq: 0n, blocks: [], subagents: [], resyncRequested: false };
}

/** Follows the native sync FSM (SYNC_NEXT in native/borg_client). */
function moveSync(v: SessionViewState, to: SyncState): SessionViewState {
  if (v.sync === to) return v;
  if (!isSyncTransitionAllowed(v.sync, to)) throw new Error(`illegal sync transition ${v.sync} -> ${to}`);
  const next: SessionViewState = { ...v, sync: to, resyncRequested: to === "snapshot_sync" ? v.resyncRequested : false };
  if (to !== "snapshot_sync") delete (next as { snapshot?: unknown }).snapshot;
  return next;
}

function putView(s: BorgClientSnapshot, v: SessionViewState): BorgClientSnapshot {
  return { ...s, sessionViews: withEntry(s.sessionViews, v.sessionId, v) };
}

function needsResync(s: BorgClientSnapshot, v: SessionViewState, rejectedSnapshot = false): BorgClientSnapshot {
  if (v.sync === "needs_resync" || v.sync === "detached") return s;
  let n = count(putView(s, moveSync(v, "needs_resync")), "resyncs");
  if (rejectedSnapshot) n = count(n, "snapshotsRejected");
  return n;
}

function retire(
  s: BorgClientSnapshot,
  cmdId: string,
  status: CommandResultStatus,
  extra: Partial<Omit<CommandResultView, "cmdId" | "status">>,
): BorgClientSnapshot {
  const entry = s.pendingOutbox.find((e) => e.cmdId === cmdId);
  let approvals = s.approvals;
  if (entry?.approvalId !== undefined) {
    const a = approvals.get(entry.approvalId);
    if (a && status !== "rejected") approvals = withoutEntry(approvals, entry.approvalId);
    else if (a) {
      const { answeringCmdId: _drop, ...rest } = a;
      approvals = withEntry(approvals, entry.approvalId, rest);
    }
  }
  const result = clean({ cmdId, kind: entry?.kind ?? 0, status, appliedSeq: 0n, ...extra }) as CommandResultView;
  return {
    ...s,
    approvals,
    pendingOutbox: entry ? s.pendingOutbox.filter((e) => e !== entry) : s.pendingOutbox,
    commandResults: withEntry(s.commandResults, cmdId, result, MAX_RESULTS),
  };
}

// ---- frames ----------------------------------------------------------------------------------

export function sessionSummaryView(m: P.SessionSummary): SessionSummaryView {
  return clean({
    sessionId: hex(m.sessionId),
    title: m.title,
    state: m.state,
    updatedAtMs: Number(m.updatedAtMs),
    unread: m.unread,
    pendingApprovals: m.pendingApprovals,
    archived: m.archived,
    preview: optText(m.hasPreview, m.preview),
    cwd: optText(m.hasCwd, m.cwd),
    model: optText(m.hasModel, m.model),
    needsAttention: m.needsAttention ? true : undefined,
    attentionReason: optText(m.hasAttentionReason, m.attentionReason),
    runningSubagents: m.runningSubagents,
    waitingSubagents: m.waitingSubagents,
  }) as SessionSummaryView;
}

type ViewMutation = (v: SessionViewState) => SessionViewState | undefined;

function deltaMutation(d: P.RenderBlockDelta): ViewMutation {
  const blockId = d.blockId;
  return (v) => {
    const prev = findBlock(v.blocks, blockId);
    let block: RenderBlockView | undefined;
    switch (d.op) {
      case P.DeltaOp.appendText:
        if (!d.hasText) return undefined;
        block = prev ? appendText(prev.block, d.text) : { kind: "markdown", text: d.text };
        break;
      case P.DeltaOp.replace:
        if (!d.hasBlock) return undefined;
        block = renderBlockView(d.block);
        break;
      case P.DeltaOp.setToolStatus:
        if (!d.hasToolStatus || prev?.block.kind !== "toolCallCard") return undefined;
        block = { ...prev.block, status: d.toolStatus };
        break;
      default:
        return v; // unknown op from a newer daemon: consume the seq, keep the block
    }
    if (!block) return undefined;
    const entry: BlockEntry = clean({ blockId, seq: d.seq, committed: false, turnId: prev?.turnId, block }) as BlockEntry;
    return { ...v, blocks: upsertBlock(v.blocks, entry) };
  };
}

function commitMutation(c: P.RenderBlockCommit): ViewMutation {
  return (v) => ({
    ...v,
    blocks: upsertBlock(v.blocks, { blockId: c.blockId, seq: c.seq, committed: true, turnId: c.turnId, block: renderBlockView(c.block) }),
  });
}

function applyBlockSeq(
  s: BorgClientSnapshot,
  sessionId: string,
  seq: bigint,
  mutate: (v: SessionViewState) => SessionViewState | undefined,
): BorgClientSnapshot {
  const v = s.sessionViews.get(sessionId);
  if (!v || v.sync !== "live") return count(s, "deltasRejected");
  if (seq <= v.lastSeq) return count(s, "deltasStale");
  if (seq !== v.lastSeq + 1n) return needsResync(s, v);
  const next = mutate(v);
  if (!next) return needsResync(s, v);
  return count(putView(s, { ...next, lastSeq: seq }), "deltasApplied");
}

function reduceFrame(s: BorgClientSnapshot, kind: number, lane: number, payload: Uint8Array, nowMs: number): BorgClientSnapshot {
  const K = P.Kind;
  switch (kind) {
    case K.Welcome: {
      const w = P.Welcome.decode(lane, payload);
      return {
        ...s,
        welcome: clean({
          protoVersion: w.protoVersion,
          serverVersion: w.serverVersion,
          hostId: hex(w.hostId),
          daemonEpoch: w.daemonEpoch,
          heartbeatMs: w.heartbeatMs,
          initialCreditBytes: w.initialCreditBytes,
          renderCaps: w.renderCaps,
          resumeToken: w.hasResumeToken ? w.resumeToken.slice() : undefined,
        }),
      };
    }
    case K.SessionSummary: {
      const view = sessionSummaryView(P.SessionSummary.decode(lane, payload));
      const prev = s.sessions.get(view.sessionId);
      if (prev && prev.updatedAtMs > view.updatedAtMs) return s;
      return { ...s, sessions: withEntry(s.sessions, view.sessionId, view) };
    }
    case K.RenderBlockDelta: {
      const d = P.RenderBlockDelta.decode(lane, payload);
      return applyBlockSeq(s, hex(d.sessionId), d.seq, deltaMutation(d));
    }
    case K.RenderBlockCommit: {
      const c = P.RenderBlockCommit.decode(lane, payload);
      return applyBlockSeq(s, hex(c.sessionId), c.seq, commitMutation(c));
    }
    case K.SnapshotBegin: {
      const b = P.SnapshotBegin.decode(lane, payload);
      const id = hex(b.sessionId);
      const v = moveSync(s.sessionViews.get(id) ?? newView(id), "snapshot_sync");
      return putView(s, { ...v, snapshot: { snapshotId: b.snapshotId, baseSeq: b.baseSeq, blockCount: b.blockCount, blocks: [] } });
    }
    case K.SnapshotChunk: {
      const c = P.SnapshotChunk.decode(lane, payload);
      const v = s.sessionViews.get(hex(c.sessionId));
      const snap = v?.snapshot;
      if (!v || !snap || snap.snapshotId !== c.snapshotId) return s;
      if (c.index !== snap.blocks.length || c.index >= snap.blockCount) return needsResync(s, v, true);
      const entry: BlockEntry = { blockId: c.blockId, seq: c.seq, committed: true, block: renderBlockView(c.block) };
      return putView(s, { ...v, snapshot: { ...snap, blocks: [...snap.blocks, entry] } });
    }
    case K.SnapshotEnd: {
      const e = P.SnapshotEnd.decode(lane, payload);
      const v = s.sessionViews.get(hex(e.sessionId));
      const snap = v?.snapshot;
      if (!v || !snap || snap.snapshotId !== e.snapshotId) return s;
      if (snap.blocks.length !== snap.blockCount || e.lastSeq < snap.baseSeq) return needsResync(s, v, true);
      let blocks: readonly BlockEntry[];
      if (snap.baseSeq === 0n) {
        blocks = [...snap.blocks].sort((a, b) => (a.blockId < b.blockId ? -1 : a.blockId > b.blockId ? 1 : 0));
      } else {
        if (snap.baseSeq !== v.lastSeq) return needsResync(s, v, true);
        blocks = v.blocks;
        for (const b of snap.blocks) blocks = upsertBlock(blocks, b);
      }
      const live = moveSync(v, "live");
      return count(putView(s, { ...live, blocks, lastSeq: e.lastSeq }), "snapshotsApplied");
    }
    case K.ResyncRequired: {
      const r = P.ResyncRequired.decode(lane, payload);
      if (r.hasSessionId) {
        const v = s.sessionViews.get(hex(r.sessionId));
        return v ? needsResync(s, v) : s;
      }
      let n = s;
      for (const v of s.sessionViews.values()) if (v.subscribed) n = needsResync(n, v);
      return n;
    }
    case K.ApprovalRequested: {
      const a = P.ApprovalRequested.decode(lane, payload);
      if (
        a.sessionId.length !== 16 ||
        a.approvalId.length !== 16 ||
        a.confirmationToken.length < 16 ||
        a.confirmationToken.length > 256 ||
        a.risk < P.RiskLevel.low ||
        a.risk > P.RiskLevel.critical ||
        a.title.length === 0 ||
        a.detail.length === 0
      ) {
        return count(s, "decodeErrors");
      }
      const toolName = optText(a.hasToolName, a.toolName);
      const blocked = approvalTruncated(a.title, a.detail, toolName) ? APPROVAL_TRUNCATED_NOTE : undefined;
      const view = clean({
        sessionId: hex(a.sessionId),
        approvalId: hex(a.approvalId),
        turnId: a.turnId,
        title: a.title,
        detail: a.detail,
        risk: a.risk,
        confirmationToken: a.confirmationToken.slice(),
        expiresAtMs: Number(a.expiresAtMs),
        toolName,
        blocked,
      }) as ApprovalRequestView;
      return { ...s, approvals: withEntry(s.approvals, view.approvalId, view) };
    }
    case K.TurnStateChanged: {
      const t = P.TurnStateChanged.decode(lane, payload);
      const id = hex(t.sessionId);
      const v = s.sessionViews.get(id) ?? newView(id);
      const nv = clean({ ...v, turnId: t.turnId, turnState: t.state, turnDetail: optText(t.hasDetail, t.detail) }) as SessionViewState;
      let n = putView(s, nv);
      const sum = s.sessions.get(id);
      if (sum && sum.state !== t.state) n = { ...n, sessions: withEntry(n.sessions, id, { ...sum, state: t.state }) };
      return n;
    }
    case K.SubagentTreeDelta: {
      const d = P.SubagentTreeDelta.decode(lane, payload);
      const id = hex(d.sessionId);
      const v = s.sessionViews.get(id) ?? newView(id);
      const removed = new Set<string>();
      for (let i = 0; i < d.removed.length; i++) removed.add(hex(d.removed.data(i)));
      const upserts = [...d.upserts].map(subagentView);
      const ids = new Set(upserts.map((u) => u.agentId));
      const nodes = v.subagents.filter((n) => !removed.has(n.agentId) && !ids.has(n.agentId));
      for (const u of upserts) {
        const at = v.subagents.findIndex((n) => n.agentId === u.agentId);
        if (at >= 0 && !removed.has(u.agentId)) nodes.splice(Math.min(at, nodes.length), 0, u);
        else if (!removed.has(u.agentId)) nodes.push(u);
      }
      return putView(s, { ...v, subagents: nodes });
    }
    case K.BlobChunkEvt: {
      const c = P.BlobChunkEvt.decode(lane, payload);
      const id = hex(c.transferId);
      const totalLen = Number(c.totalLen);
      const offset = Number(c.offset);
      const prev = s.blobs.get(id);
      if (prev?.data) return s;
      if (totalLen > MAX_BLOB_BYTES || offset + c.data.length > totalLen || (prev && prev.totalLen !== totalLen)) return count(s, "decodeErrors");
      if (prev?.chunks.some((x) => x.offset === offset)) return s;
      const chunks = [...(prev?.chunks ?? []), { offset, data: c.data.slice() }];
      const receivedLen = (prev?.receivedLen ?? 0) + c.data.length;
      let view: BlobDownloadView = { transferId: id, totalLen, receivedLen, chunks };
      if (receivedLen >= totalLen) {
        const data = new Uint8Array(totalLen);
        for (const x of chunks) data.set(x.data, x.offset);
        view = { transferId: id, totalLen, receivedLen, chunks: [], data };
      }
      // A new request has a fresh transfer ID, even for a previously viewed
      // image. Bound retained downloads across long-lived mobile sessions.
      const blobs = new Map(s.blobs);
      blobs.delete(id);
      blobs.set(id, view);
      let retained = 0;
      for (const blob of blobs.values()) retained += blob.receivedLen;
      for (const [key, blob] of blobs) {
        if (blobs.size <= 32 && retained <= MAX_BLOB_BYTES) break;
        if (key === id) break;
        blobs.delete(key);
        retained -= blob.receivedLen;
      }
      return { ...s, blobs };
    }
    case K.TranscriptResult: {
      const t = P.TranscriptResult.decode(lane, payload);
      const id = hex(t.clientCmdId);
      return {
        ...s,
        transcripts: withEntry(
          s.transcripts,
          id,
          clean({ cmdId: id, text: t.text, isFinal: t.isFinal, confidenceBp: t.confidenceBp, language: optText(t.hasLanguage, t.language) }),
          MAX_RESULTS,
        ),
      };
    }
    case K.CommandAck: {
      const a = P.CommandAck.decode(lane, payload);
      const status: CommandResultStatus =
        a.status === P.AckStatus.accepted ? "accepted" : a.status === P.AckStatus.duplicate ? "duplicate" : "rejected";
      return retire(s, hex(a.clientCmdId), status, {
        appliedSeq: a.appliedSeq,
        resultId: a.hasResultId ? hex(a.resultId) : undefined,
        errorCode: a.hasErrorCode ? a.errorCode : undefined,
        message: optText(a.hasMessage, a.message),
      } as Partial<CommandResultView>);
    }
    case K.PushWakeEvent: {
      const w = P.PushWakeEvent.decode(lane, payload);
      return {
        ...s,
        lastPushWake: clean({
          reason: w.reason,
          badge: w.badge,
          sessionId: w.hasSessionId ? hex(w.sessionId) : undefined,
          collapseKey: optText(w.hasCollapseKey, w.collapseKey),
          atMs: nowMs,
        }),
      };
    }
    case K.Pong: {
      const p = P.Pong.decode(lane, payload);
      const rtt = nowMs - Number(p.echoSentAtMs);
      return rtt >= 0 ? { ...s, rttMs: rtt } : s;
    }
    case K.ProtocolError: {
      const e = P.ProtocolError.decode(lane, payload);
      const cmd = e.hasClientCmdId ? hex(e.clientCmdId) : undefined;
      let n: BorgClientSnapshot = {
        ...s,
        lastProtocolError: clean({
          code: e.code,
          fatal: e.fatal,
          message: e.message,
          offendingKind: e.hasOffendingKind ? e.offendingKind : undefined,
          clientCmdId: cmd,
          atMs: nowMs,
        }),
      };
      if (cmd !== undefined) n = retire(n, cmd, "rejected", { errorCode: e.code, message: e.message });
      return n;
    }
    case K.SearchResults: {
      const r = P.SearchResults.decode(lane, payload);
      const id = hex(r.requestId);
      const hits = [...r.hits].map((h) => ({
        sessionId: hex(h.sessionId),
        title: h.title,
        snippet: h.snippet,
        updatedAtMs: Number(h.updatedAtMs),
        score: h.score,
      }));
      return { ...s, searches: withEntry(s.searches, id, { requestId: id, hits, total: r.total }, MAX_RESULTS) };
    }
    default:
      return s; // unknown or client->daemon kind: ignore (forward compatible)
  }
}

// ---- reducer ---------------------------------------------------------------------------------

export function reduce(s: BorgClientSnapshot, a: StoreAction): BorgClientSnapshot {
  switch (a.type) {
    case "frame":
      try {
        return reduceFrame(s, a.kind, a.lane, a.payload, a.nowMs);
      } catch (e) {
        if (e instanceof P.ProtoError) return count(s, "decodeErrors");
        throw e;
      }
    case "link": {
      if (s.link === a.link && s.route === a.route) return s;
      const n: BorgClientSnapshot = clean({ ...s, link: a.link, route: a.route });
      if (a.link === "online") return n;
      let views = s.sessionViews;
      for (const v of s.sessionViews.values()) if (v.sync !== "detached") views = withEntry(views, v.sessionId, moveSync(v, "detached"));
      const outbox = s.pendingOutbox.some((e) => e.status === "sent")
        ? s.pendingOutbox.map((e) => (e.status === "sent" ? { ...e, status: "queued" as const } : e))
        : s.pendingOutbox;
      return { ...n, sessionViews: views, pendingOutbox: outbox };
    }
    case "enqueue": {
      const e = a.entry;
      let approvals = s.approvals;
      const ap = e.approvalId !== undefined ? approvals.get(e.approvalId) : undefined;
      if (ap && e.approvalId !== undefined) approvals = withEntry(approvals, e.approvalId, { ...ap, answeringCmdId: e.cmdId });
      return { ...s, approvals, pendingOutbox: [...s.pendingOutbox, e] };
    }
    case "dequeue": {
      const e = s.pendingOutbox.find((x) => x.cmdId === a.cmdId);
      if (!e) return s;
      let approvals = s.approvals;
      const ap = e.approvalId !== undefined ? approvals.get(e.approvalId) : undefined;
      if (ap?.answeringCmdId === a.cmdId) {
        const { answeringCmdId: _drop, ...rest } = ap;
        approvals = withEntry(approvals, ap.approvalId, rest);
      }
      return { ...s, approvals, pendingOutbox: s.pendingOutbox.filter((x) => x !== e) };
    }
    case "markSent": {
      const ids = new Set(a.cmdIds);
      if (!s.pendingOutbox.some((e) => ids.has(e.cmdId) && e.status !== "sent")) return s;
      return { ...s, pendingOutbox: s.pendingOutbox.map((e) => (ids.has(e.cmdId) ? { ...e, status: "sent" as const } : e)) };
    }
    case "subscribe": {
      const v = s.sessionViews.get(a.sessionId) ?? newView(a.sessionId);
      return v.subscribed ? s : putView(s, { ...v, subscribed: true });
    }
    case "unsubscribe": {
      const v = s.sessionViews.get(a.sessionId);
      return v ? { ...s, sessionViews: withoutEntry(s.sessionViews, a.sessionId) } : s;
    }
    case "snapshotRequested": {
      const v = s.sessionViews.get(a.sessionId) ?? newView(a.sessionId);
      return putView(s, { ...moveSync(v, "snapshot_sync"), resyncRequested: true });
    }
    case "hydrate": {
      let sessions = s.sessions;
      for (const x of a.sessions) if (!sessions.has(x.sessionId)) sessions = withEntry(sessions, x.sessionId, x);
      const known = new Set(s.pendingOutbox.map((e) => e.cmdId));
      const restored = a.outbox.filter((e) => !known.has(e.cmdId)).map((e) => ({ ...e, status: "queued" as const }));
      return { ...s, sessions, pendingOutbox: [...restored, ...s.pendingOutbox] };
    }
    case "engineBlock":
      try {
        let id: string, seq: bigint, mutate: ViewMutation;
        if (a.kind === P.Kind.RenderBlockCommit) {
          const c = P.RenderBlockCommit.decode(a.lane, a.payload);
          [id, seq, mutate] = [hex(c.sessionId), c.seq, commitMutation(c)];
        } else {
          const d = P.RenderBlockDelta.decode(a.lane, a.payload);
          [id, seq, mutate] = [hex(d.sessionId), d.seq, deltaMutation(d)];
        }
        const next = mutate(s.sessionViews.get(id) ?? newView(id));
        return next ? putView(s, { ...next, lastSeq: seq }) : s;
      } catch (e) {
        if (e instanceof P.ProtoError) return count(s, "decodeErrors");
        throw e;
      }
    case "syncState": {
      const v = s.sessionViews.get(a.sessionId) ?? newView(a.sessionId);
      if (v.sync === a.sync && v.lastSeq === a.lastSeq) return s;
      const next: SessionViewState = {
        ...v,
        sync: a.sync,
        lastSeq: a.lastSeq,
        subscribed: v.subscribed || a.sync !== "detached",
        resyncRequested: a.sync === "snapshot_sync",
      };
      delete (next as { snapshot?: unknown }).snapshot;
      return putView(s, next);
    }
    case "sessionBlocks": {
      const v = s.sessionViews.get(a.sessionId) ?? newView(a.sessionId);
      return putView(s, { ...v, lastSeq: a.lastSeq, blocks: a.blocks });
    }
    case "stats": {
      const changed = (Object.keys(a.counters) as (keyof ClientCounters)[]).some((k) => a.counters[k] !== s.counters[k]);
      if (!changed && a.rttMs === s.rttMs) return s;
      return clean({ ...s, rttMs: a.rttMs, counters: changed ? { ...s.counters, ...a.counters } : s.counters });
    }
    case "protocolError":
      return { ...s, lastProtocolError: a.error };
  }
}

// ---- store -----------------------------------------------------------------------------------

export class BorgStore {
  private state: BorgClientSnapshot;
  private readonly listeners = new Set<() => void>();

  constructor(initial: BorgClientSnapshot = initialSnapshot()) {
    this.state = initial;
  }

  readonly getSnapshot = (): BorgClientSnapshot => this.state;

  readonly subscribe = (listener: () => void): (() => void) => {
    this.listeners.add(listener);
    return () => {
      this.listeners.delete(listener);
    };
  };

  dispatch(action: StoreAction): BorgClientSnapshot {
    const next = reduce(this.state, action);
    if (next !== this.state) {
      this.state = next;
      for (const l of [...this.listeners]) l();
    }
    return next;
  }
}

// ---- selectors (memoized on input identity) ------------------------------------------------

const sortedSessionsCache = new WeakMap<ReadonlyMap<string, SessionSummaryView>, readonly SessionSummaryView[]>();
const approvalsCache = new WeakMap<ReadonlyMap<string, ApprovalRequestView>, Map<string, readonly ApprovalRequestView[]>>();
const EMPTY_BLOCKS: readonly BlockEntry[] = Object.freeze([]);

/** Most recently updated first; archived sessions last. */
export function selectSortedSessions(s: BorgClientSnapshot): readonly SessionSummaryView[] {
  let out = sortedSessionsCache.get(s.sessions);
  if (!out) {
    out = [...s.sessions.values()].sort(
      (a, b) => Number(a.archived) - Number(b.archived) || b.updatedAtMs - a.updatedAtMs || (a.sessionId < b.sessionId ? -1 : 1),
    );
    sortedSessionsCache.set(s.sessions, out);
  }
  return out;
}

export function selectSessionView(s: BorgClientSnapshot, sessionId: string): SessionViewState | undefined {
  return s.sessionViews.get(sessionId);
}

export function selectSessionBlocks(s: BorgClientSnapshot, sessionId: string): readonly BlockEntry[] {
  return s.sessionViews.get(sessionId)?.blocks ?? EMPTY_BLOCKS;
}

/** Pending approvals (optionally of one session), soonest expiry first. */
export function selectPendingApprovals(s: BorgClientSnapshot, sessionId?: string): readonly ApprovalRequestView[] {
  let bySession = approvalsCache.get(s.approvals);
  if (!bySession) {
    bySession = new Map();
    approvalsCache.set(s.approvals, bySession);
  }
  const key = sessionId ?? "*";
  let out = bySession.get(key);
  if (!out) {
    out = [...s.approvals.values()]
      .filter((a) => sessionId === undefined || a.sessionId === sessionId)
      .sort((a, b) => a.expiresAtMs - b.expiresAtMs);
    bySession.set(key, out);
  }
  return out;
}

export type ConnectionBadge = { readonly tone: "ok" | "busy" | "warn" | "error"; readonly label: string };
const BADGES: Readonly<Record<LinkState | "syncing", ConnectionBadge>> = Object.freeze({
  online: Object.freeze({ tone: "ok", label: "Connected" }),
  syncing: Object.freeze({ tone: "busy", label: "Syncing" }),
  dialing: Object.freeze({ tone: "busy", label: "Connecting" }),
  handshaking: Object.freeze({ tone: "busy", label: "Connecting" }),
  backoff: Object.freeze({ tone: "warn", label: "Reconnecting" }),
  disconnected: Object.freeze({ tone: "warn", label: "Offline" }),
  auth_blocked: Object.freeze({ tone: "error", label: "Re-pair required" }),
} as const);

/** Stable (identity-preserving) badge for the connection indicator. */
export function selectConnectionBadge(s: BorgClientSnapshot): ConnectionBadge {
  if (s.link === "online") {
    for (const v of s.sessionViews.values()) if (v.subscribed && v.sync !== "live") return BADGES.syncing;
  }
  return BADGES[s.link];
}
