// Session transcript view-model: every RenderBlock kind -> a display model, the composer's
// mode (send vs steer), turn controls and offline outbox state.
import {
  ApprovalDecision,
  DictationState,
  expectedLaneForKind,
  Kind,
  SendPrompt,
  TurnState,
  type BlockEntry,
  type BorgClientApi,
  type BorgClientSnapshot,
  type IdLike,
  type SessionViewState,
  type SubagentNodeView,
  type UploadResult,
} from "@borg/client";
import { isActiveTurn } from "../native/live_activity.ts";
import {
  formatBytes,
  formatDuration,
  healthLabel,
  healthTone,
  noticeLabel,
  noticeTone,
  riskLabel,
  riskTone,
  toolStatusLabel,
  toolTone,
  turnStateLabel,
  type Tone,
} from "./labels.ts";

export type DiffLine = { readonly kind: "add" | "del" | "ctx" | "meta"; readonly text: string };
export type SubagentRow = { readonly agentId: string; readonly name: string; readonly depth: number; readonly stateLabel: string; readonly summary?: string; readonly model?: string };

interface Base {
  readonly key: string;
  readonly streaming: boolean;
}
export type BlockDisplay = Base &
  (
    | { readonly type: "markdown"; readonly text: string }
    | { readonly type: "thinking"; readonly text: string; readonly collapsed: boolean; readonly duration?: string }
    | {
        readonly type: "tool";
        readonly callId: string;
        readonly toolName: string;
        readonly statusLabel: string;
        readonly tone: Tone;
        readonly summary: string;
        readonly input?: string;
        readonly output?: string;
        readonly exitCode?: number;
        readonly duration?: string;
      }
    | { readonly type: "diff"; readonly path: string; readonly header: string; readonly lines: readonly DiffLine[]; readonly added: number; readonly removed: number; readonly language?: string }
    | { readonly type: "image"; readonly width: number; readonly height: number; readonly byteLen: number; readonly blobId: string; readonly mime: string; readonly aspectRatio: number; readonly size: string; readonly alt: string }
    | {
        readonly type: "approval";
        readonly approvalId: string;
        readonly title: string;
        readonly detail: string;
        readonly riskLabel: string;
        readonly tone: Tone;
        readonly toolName?: string;
        readonly decisionLabel?: string;
        readonly expiresAtMs?: number;
      }
    | { readonly type: "subagents"; readonly nodes: readonly SubagentRow[] }
    | { readonly type: "checkpoint"; readonly checkpointId: string; readonly label: string; readonly filesChanged: number; readonly createdAtMs: number; readonly canRedo: boolean }
    | { readonly type: "dictation"; readonly stateLabel: string; readonly elapsed: string; readonly partialText?: string; readonly live: boolean }
    | { readonly type: "health"; readonly stateLabel: string; readonly tone: Tone; readonly rtt: string; readonly viaRelay: boolean; readonly detail?: string }
    | { readonly type: "extension"; readonly extensionId: string; readonly widgetType: string; readonly version: number; readonly contentType: string; readonly size: string; readonly textPreview?: string }
    | { readonly type: "artifact"; readonly label: string; readonly text: string }
    | { readonly type: "goal"; readonly statusLabel: string; readonly tone: Tone; readonly objective: string }
    | { readonly type: "notice"; readonly levelLabel: string; readonly tone: Tone; readonly text: string; readonly code?: string }
    | { readonly type: "unknown"; readonly label: string }
  );

export function parseUnifiedDiff(unified: string): { lines: DiffLine[]; added: number; removed: number } {
  let added = 0;
  let removed = 0;
  const lines = unified.split("\n").map((text): DiffLine => {
    if (text.startsWith("+++") || text.startsWith("---") || text.startsWith("@@") || text.startsWith("\\")) return { kind: "meta", text };
    if (text.startsWith("+")) return added++, { kind: "add", text };
    if (text.startsWith("-")) return removed++, { kind: "del", text };
    return { kind: "ctx", text };
  });
  if (lines.at(-1)?.text === "") lines.pop();
  return { lines, added, removed };
}

/** Parent-first tree order with depth. */
export function subagentRows(nodes: readonly SubagentNodeView[]): SubagentRow[] {
  const ids = new Set(nodes.map((n) => n.agentId));
  const children = new Map<string, SubagentNodeView[]>();
  for (const n of nodes) {
    const p = n.parentId && ids.has(n.parentId) ? n.parentId : "";
    children.set(p, [...(children.get(p) ?? []), n]);
  }
  const out: SubagentRow[] = [];
  const seen = new Set<string>();
  const walk = (parent: string, depth: number) => {
    for (const n of children.get(parent) ?? []) {
      if (seen.has(n.agentId)) continue;
      seen.add(n.agentId);
      out.push({
        agentId: n.agentId,
        name: n.name,
        depth,
        stateLabel: turnStateLabel(n.state),
        ...(n.summary !== undefined ? { summary: n.summary } : {}),
        ...(n.model !== undefined ? { model: n.model } : {}),
      });
      walk(n.agentId, depth + 1);
    }
  };
  walk("", 0);
  return out;
}

const DECISIONS: Readonly<Record<number, string>> = {
  [ApprovalDecision.approveOnce]: "Approved once",
  [ApprovalDecision.approveSession]: "Approved for session",
  [ApprovalDecision.deny]: "Rejected",
};
const PREVIEW_TEXT = /^(text\/|application\/(json|xml|yaml|toml))/;

export function blockDisplay(e: BlockEntry): BlockDisplay {
  const base = { key: e.blockId.toString(), streaming: !e.committed };
  const b = e.block;
  switch (b.kind) {
    case "markdown":
      return { ...base, type: "markdown", text: b.text };
    case "thinking":
      return { ...base, type: "thinking", text: b.text, collapsed: b.collapsed, ...(b.durationMs !== undefined ? { duration: formatDuration(b.durationMs) } : {}) };
    case "toolCallCard":
      return {
        ...base,
        type: "tool",
        callId: b.callId,
        toolName: b.toolName,
        statusLabel: toolStatusLabel(b.status),
        tone: toolTone(b.status),
        summary: b.summary,
        ...(b.inputPreview !== undefined ? { input: b.inputPreview } : {}),
        ...(b.outputPreview !== undefined ? { output: b.outputPreview } : {}),
        ...(b.exitCode !== undefined ? { exitCode: b.exitCode } : {}),
        ...(b.durationMs !== undefined ? { duration: formatDuration(b.durationMs) } : {}),
      };
    case "diffHunk": {
      const d = parseUnifiedDiff(b.unified);
      return {
        ...base,
        type: "diff",
        path: b.path,
        header: `@@ -${b.oldStart},${b.oldLines} +${b.newStart},${b.newLines} @@`,
        ...d,
        ...(b.language !== undefined ? { language: b.language } : {}),
      };
    }
    case "imageRef":
      return {
        ...base,
        type: "image",
        blobId: b.blobId,
        width: b.width,
        height: b.height,
        byteLen: b.byteLen,
        mime: b.mime,
        aspectRatio: b.width > 0 && b.height > 0 ? b.width / b.height : 1,
        size: `${b.width}\u00d7${b.height} \u00b7 ${formatBytes(b.byteLen)}`,
        alt: b.alt ?? "Image",
      };
    case "approvalCard":
      return {
        ...base,
        type: "approval",
        approvalId: b.approvalId,
        title: b.title,
        detail: b.detail,
        riskLabel: riskLabel(b.risk),
        tone: riskTone(b.risk),
        ...(b.toolName !== undefined ? { toolName: b.toolName } : {}),
        ...(b.decision !== undefined && DECISIONS[b.decision] ? { decisionLabel: DECISIONS[b.decision]! } : {}),
        ...(b.expiresAtMs !== undefined ? { expiresAtMs: b.expiresAtMs } : {}),
      };
    case "subagentTree":
      return { ...base, type: "subagents", nodes: subagentRows(b.nodes) };
    case "undoCheckpoint":
      return { ...base, type: "checkpoint", checkpointId: b.checkpointId, label: b.label, filesChanged: b.filesChanged, createdAtMs: b.createdAtMs, canRedo: b.canRedo };
    case "dictationStatus": {
      const live = b.state === DictationState.listening || b.state === DictationState.transcribing;
      const stateLabel = ["Idle", "Listening", "Transcribing", "Done", "Error"][b.state] ?? `State ${b.state}`;
      return { ...base, type: "dictation", stateLabel, elapsed: formatDuration(b.elapsedMs), live, ...(b.partialText !== undefined ? { partialText: b.partialText } : {}) };
    }
    case "connectionHealth":
      return { ...base, type: "health", stateLabel: healthLabel(b.state), tone: healthTone(b.state), rtt: `${b.rttMs} ms`, viaRelay: b.viaRelay, ...(b.detail !== undefined ? { detail: b.detail } : {}) };
    case "extensionWidget": {
      const textPreview = PREVIEW_TEXT.test(b.contentType) ? new TextDecoder("utf-8", { fatal: false }).decode(b.payload.subarray(0, 2048)) : undefined;
      return {
        ...base,
        type: "extension",
        extensionId: b.extensionId,
        widgetType: b.widgetType,
        version: b.version,
        contentType: b.contentType,
        size: formatBytes(b.payload.length),
        ...(textPreview !== undefined ? { textPreview } : {}),
      };
    }
    case "systemNotice":
      if (b.code === "goal") {
        const sep = b.text.indexOf(": ");
        let status = "active";
        let objective = b.text;
        if (sep >= 0) {
          const head = b.text.slice(0, sep);
          objective = b.text.slice(sep + 2);
          if (head.startsWith("Goal ")) status = head.slice(5).trim() || "active";
        }
        const statusLabel = status.charAt(0).toUpperCase() + status.slice(1);
        const tone: Tone = status === "paused" || status === "blocked" ? "warn" : status === "complete" || status === "cleared" ? "muted" : "ok";
        return { ...base, type: "goal", statusLabel, tone, objective };
      }
      switch (b.code) {
        case "cell.v1.python": return { ...base, type: "artifact", label: "Python", text: b.text };
        case "cell.v1.javascript": return { ...base, type: "artifact", label: "JavaScript", text: b.text };
        case "cell.v1.typescript": return { ...base, type: "artifact", label: "TypeScript", text: b.text };
        case "html.v1": return { ...base, type: "artifact", label: "HTML source", text: b.text };
        case "cell.result.v1": return { ...base, type: "artifact", label: "Cell output", text: b.text };
      }
      return { ...base, type: "notice", levelLabel: noticeLabel(b.level), tone: noticeTone(b.level), text: b.text, ...(b.code !== undefined ? { code: b.code } : {}) };
    default:
      return { ...base, type: "unknown", label: `Unsupported block (variant ${b.discriminant}); update Borg to view it.` };
  }
}

// ---- composer ------------------------------------------------------------------------------

export type ComposerMode =
  | { readonly kind: "prompt"; readonly canCancel: false }
  /** A turn is in flight: text steers it; L0 CancelTurn is available. */
  | { readonly kind: "steer"; readonly turnId: bigint; readonly canCancel: boolean };

export function composerMode(view: SessionViewState | undefined): ComposerMode {
  if (view?.turnId !== undefined && isActiveTurn(view.turnState)) return { kind: "steer", turnId: view.turnId, canCancel: view.turnState !== TurnState.cancelling };
  return { kind: "prompt", canCancel: false };
}

/** Sends a prompt when idle, steers the active turn otherwise; queued durably while offline. */
export function submitComposer(
  client: BorgClientApi,
  sessionId: string,
  view: SessionViewState | undefined,
  text: string,
  attachments: readonly IdLike[] = [],
): { readonly action: "sendPrompt" | "steerTurn"; readonly cmdId: string } | undefined {
  const t = text.trim();
  if (!t && attachments.length === 0) return undefined;
  const mode = composerMode(view);
  if (mode.kind === "steer" && attachments.length === 0) return { action: "steerTurn", cmdId: client.steerTurn(sessionId, mode.turnId, t) };
  return { action: "sendPrompt", cmdId: client.sendPrompt(sessionId, t, attachments) };
}

/** L0 CancelTurn for the active turn; undefined when nothing is running. */
export function cancelActiveTurn(client: BorgClientApi, sessionId: string, view: SessionViewState | undefined): string | undefined {
  const mode = composerMode(view);
  return mode.kind === "steer" && mode.canCancel ? client.cancelTurn(sessionId, mode.turnId) : undefined;
}

export function checkpointAction(client: BorgClientApi, sessionId: string, checkpointId: string, action: "undo" | "redo"): string {
  return action === "undo" ? client.undoTo(sessionId, checkpointId) : client.redoTo(sessionId, checkpointId);
}

/** Uploads bytes on L3; the returned sha256 is the 32-byte attachment id SendPrompt carries. */
export function uploadAttachment(client: BorgClientApi, data: Uint8Array, mime: string, name?: string): UploadResult {
  return client.uploadBlob(data, mime, name);
}

// ---- thread ----------------------------------------------------------------------------------

export interface PendingPrompt {
  readonly cmdId: string;
  readonly text: string;
  readonly status: "queued" | "sent";
}

export interface ThreadModel {
  readonly sessionId: string;
  readonly title: string;
  readonly subtitle: string;
  readonly turnLabel: string;
  readonly mode: ComposerMode;
  readonly sync: SessionViewState["sync"];
  readonly offline: boolean;
  readonly blocks: readonly BlockDisplay[];
  /** The user's own prompts still in the outbox (echoed until the daemon commits them). */
  readonly pending: readonly PendingPrompt[];
  readonly pendingApprovals: number;
  readonly subagents: readonly SubagentRow[];
  readonly latestCheckpoint?: { readonly checkpointId: string; readonly canRedo: boolean };
}

const displayCache = new WeakMap<BlockEntry, BlockDisplay>();
const cachedDisplay = (e: BlockEntry): BlockDisplay => {
  let d = displayCache.get(e);
  if (!d) displayCache.set(e, (d = blockDisplay(e)));
  return d;
};

export function promptText(payload: Uint8Array): string {
  return SendPrompt.decode(expectedLaneForKind(Kind.SendPrompt)!, payload).text;
}

export function threadModel(s: BorgClientSnapshot, sessionId: string): ThreadModel {
  const sum = s.sessions.get(sessionId);
  const view = s.sessionViews.get(sessionId);
  const blocks = (view?.blocks ?? []).map(cachedDisplay);
  const pending = s.pendingOutbox
    .filter((e) => e.sessionId === sessionId && e.kind === Kind.SendPrompt)
    .map((e) => ({ cmdId: e.cmdId, text: promptText(e.payload), status: e.status }));
  let latestCheckpoint: ThreadModel["latestCheckpoint"];
  for (let i = blocks.length - 1; i >= 0 && !latestCheckpoint; i--) {
    const b = blocks[i]!;
    if (b.type === "checkpoint") latestCheckpoint = { checkpointId: b.checkpointId, canRedo: b.canRedo };
  }
  let pendingApprovals = 0;
  for (const a of s.approvals.values()) if (a.sessionId === sessionId) pendingApprovals++;
  const state = view?.turnState ?? sum?.state ?? TurnState.idle;
  return {
    sessionId,
    title: sum?.title || "Untitled session",
    subtitle: [sum?.model, sum?.cwd].filter(Boolean).join(" \u00b7 "),
    turnLabel: view?.turnDetail ? `${turnStateLabel(state)}: ${view.turnDetail}` : turnStateLabel(state),
    mode: composerMode(view),
    sync: view?.sync ?? "detached",
    offline: s.link !== "online",
    blocks,
    pending,
    pendingApprovals,
    subagents: subagentRows(view?.subagents ?? []),
    ...(latestCheckpoint ? { latestCheckpoint } : {}),
  };
}
