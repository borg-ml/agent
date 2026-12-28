// Immutable view types shared by every web and React Native renderer.
// Ids are lowercase hex strings (stable Map/React keys); seqs, block ids and turn ids are
// bigint (exact u64); timestamps are numbers (Unix ms fits in 2^53). Enum-valued fields keep
// the open numeric protocol values (P.TurnState, P.ToolStatus, ...) so newer daemons stay
// renderable.

export type LinkState = "disconnected" | "dialing" | "handshaking" | "online" | "backoff" | "auth_blocked";
export type RouteKind = "local_ipc" | "direct_lan" | "tailscale" | "ssh_tunnel" | "thin_relay";
export type SyncState = "detached" | "snapshot_sync" | "live" | "needs_resync";

/** Same index order as BorgLinkState / BorgRoute / BorgSyncState in native/borg_client. */
export const LINK_STATES: readonly LinkState[] = ["disconnected", "dialing", "handshaking", "online", "backoff", "auth_blocked"];
export const ROUTE_KINDS: readonly RouteKind[] = ["local_ipc", "direct_lan", "tailscale", "ssh_tunnel", "thin_relay"];
export const SYNC_STATES: readonly SyncState[] = ["detached", "snapshot_sync", "live", "needs_resync"];

// Mirrors LINK_NEXT / SYNC_NEXT in borg/src/client/borg_client.grl.
const LINK_NEXT: Readonly<Record<LinkState, readonly LinkState[]>> = {
  disconnected: ["dialing"],
  dialing: ["dialing", "handshaking", "backoff", "auth_blocked", "disconnected"],
  handshaking: ["dialing", "online", "backoff", "auth_blocked", "disconnected"],
  online: ["backoff", "auth_blocked", "disconnected"],
  backoff: ["dialing", "disconnected"],
  auth_blocked: ["disconnected"],
};
const SYNC_NEXT: Readonly<Record<SyncState, readonly SyncState[]>> = {
  detached: ["snapshot_sync", "live"],
  snapshot_sync: ["live", "needs_resync", "detached"],
  live: ["needs_resync", "snapshot_sync", "detached"],
  needs_resync: ["snapshot_sync", "detached"],
};

export function isLinkTransitionAllowed(from: LinkState, to: LinkState): boolean {
  return LINK_NEXT[from].includes(to);
}
export function isSyncTransitionAllowed(from: SyncState, to: SyncState): boolean {
  return SYNC_NEXT[from].includes(to);
}

// ---- RenderBlock ---------------------------------------------------------------------------

export interface SubagentNodeView {
  readonly agentId: string;
  readonly parentId?: string;
  readonly name: string;
  readonly state: number;
  readonly summary?: string;
  readonly model?: string;
}

export type RenderBlockView =
  | { readonly kind: "markdown"; readonly text: string; readonly meta?: string }
  | { readonly kind: "thinking"; readonly text: string; readonly collapsed: boolean; readonly durationMs?: number }
  | {
      readonly kind: "toolCallCard";
      readonly callId: string;
      readonly toolName: string;
      readonly status: number;
      readonly summary: string;
      readonly inputPreview?: string;
      readonly outputPreview?: string;
      readonly exitCode?: number;
      readonly durationMs?: number;
    }
  | {
      readonly kind: "diffHunk";
      readonly path: string;
      readonly oldStart: number;
      readonly oldLines: number;
      readonly newStart: number;
      readonly newLines: number;
      readonly unified: string;
      readonly language?: string;
    }
  | {
      readonly kind: "imageRef";
      readonly blobId: string;
      readonly mime: string;
      readonly width: number;
      readonly height: number;
      readonly byteLen: number;
      readonly alt?: string;
    }
  | {
      readonly kind: "approvalCard";
      readonly approvalId: string;
      readonly title: string;
      readonly detail: string;
      readonly risk: number;
      readonly toolName?: string;
      readonly decision?: number;
      readonly expiresAtMs?: number;
    }
  | { readonly kind: "subagentTree"; readonly nodes: readonly SubagentNodeView[] }
  | {
      readonly kind: "undoCheckpoint";
      readonly checkpointId: string;
      readonly label: string;
      readonly createdAtMs: number;
      readonly filesChanged: number;
      readonly canRedo: boolean;
    }
  | { readonly kind: "dictationStatus"; readonly state: number; readonly elapsedMs: number; readonly partialText?: string }
  | { readonly kind: "connectionHealth"; readonly state: number; readonly rttMs: number; readonly viaRelay: boolean; readonly detail?: string }
  | {
      readonly kind: "extensionWidget";
      readonly extensionId: string;
      readonly widgetType: string;
      readonly version: number;
      readonly contentType: string;
      readonly payload: Uint8Array;
    }
  | { readonly kind: "systemNotice"; readonly level: number; readonly text: string; readonly code?: string }
  | { readonly kind: "unknown"; readonly discriminant: number };

export type RenderBlockKind = RenderBlockView["kind"];

export interface BlockEntry {
  readonly blockId: bigint;
  readonly seq: bigint;
  /** false while the block is still streaming (deltas only), true after RenderBlockCommit or snapshot. */
  readonly committed: boolean;
  readonly turnId?: bigint;
  readonly block: RenderBlockView;
}

// ---- sessions, approvals, commands ----------------------------------------------------------

export interface SessionSummaryView {
  readonly sessionId: string;
  readonly title: string;
  readonly state: number;
  readonly updatedAtMs: number;
  readonly unread: number;
  readonly pendingApprovals: number;
  readonly archived: boolean;
  readonly preview?: string;
  readonly cwd?: string;
  readonly model?: string;
  readonly needsAttention?: boolean;
  readonly attentionReason?: string;
  readonly runningSubagents?: number;
  readonly waitingSubagents?: number;
}

export interface ApprovalRequestView {
  readonly sessionId: string;
  readonly approvalId: string;
  readonly turnId: bigint;
  readonly title: string;
  readonly detail: string;
  readonly risk: number;
  /** Opaque daemon-minted bytes; ApproveAction must echo them verbatim. */
  readonly confirmationToken: Uint8Array;
  readonly expiresAtMs: number;
  readonly toolName?: string;
  /**
   * Present when the daemon's wire fields may have been truncated. Such a request is
   * visible for review but must never be answered from this client.
   */
  readonly blocked?: string;
  /** clientCmdId of an ApproveAction in flight for this approval. */
  readonly answeringCmdId?: string;
}

export type OutboxStatus = "queued" | "sent";
export type CommandResultStatus = "accepted" | "duplicate" | "rejected";

export interface OutboxEntry {
  readonly cmdId: string;
  readonly kind: number;
  readonly lane: number;
  readonly payload: Uint8Array;
  readonly status: OutboxStatus;
  readonly enqueuedAtMs: number;
  readonly sessionId?: string;
  readonly approvalId?: string;
}

export interface CommandResultView {
  readonly cmdId: string;
  readonly kind: number;
  readonly status: CommandResultStatus;
  readonly appliedSeq: bigint;
  readonly resultId?: string;
  readonly errorCode?: number;
  readonly message?: string;
}

export interface SearchHitView {
  readonly sessionId: string;
  readonly title: string;
  readonly snippet: string;
  readonly updatedAtMs: number;
  readonly score: number;
}

export interface SearchResultsView {
  readonly requestId: string;
  readonly hits: readonly SearchHitView[];
  readonly total: number;
}

export interface TranscriptView {
  readonly cmdId: string;
  readonly text: string;
  readonly isFinal: boolean;
  readonly confidenceBp: number;
  readonly language?: string;
}

export interface BlobDownloadView {
  readonly transferId: string;
  readonly totalLen: number;
  readonly receivedLen: number;
  /** Received chunks (copied), kept until reassembly. */
  readonly chunks: readonly { readonly offset: number; readonly data: Uint8Array }[];
  /** Set once every byte arrived. */
  readonly data?: Uint8Array;
}

export interface SnapshotProgress {
  readonly snapshotId: number;
  readonly baseSeq: bigint;
  readonly blockCount: number;
  readonly blocks: readonly BlockEntry[];
}

export interface SessionViewState {
  readonly sessionId: string;
  readonly subscribed: boolean;
  readonly sync: SyncState;
  readonly lastSeq: bigint;
  /** Ascending by blockId. */
  readonly blocks: readonly BlockEntry[];
  readonly turnId?: bigint;
  readonly turnState?: number;
  readonly turnDetail?: string;
  readonly subagents: readonly SubagentNodeView[];
  readonly snapshot?: SnapshotProgress;
  /** SubscribeSession(wantSnapshot) sent for the current needs_resync episode. */
  readonly resyncRequested: boolean;
}

export interface WelcomeView {
  readonly protoVersion: number;
  readonly serverVersion: string;
  readonly hostId: string;
  readonly daemonEpoch: bigint;
  readonly heartbeatMs: number;
  readonly initialCreditBytes: number;
  readonly renderCaps: number;
  readonly resumeToken?: Uint8Array;
}

export interface PushWakeView {
  readonly reason: number;
  readonly badge: number;
  readonly sessionId?: string;
  readonly collapseKey?: string;
  readonly atMs: number;
}

export interface ProtocolErrorView {
  readonly code: number;
  readonly fatal: boolean;
  readonly message: string;
  readonly offendingKind?: number;
  readonly clientCmdId?: string;
  readonly atMs: number;
}

export interface ClientCounters {
  readonly deltasApplied: number;
  readonly deltasStale: number;
  readonly deltasRejected: number;
  readonly snapshotsApplied: number;
  readonly snapshotsRejected: number;
  readonly resyncs: number;
  readonly decodeErrors: number;
}

export interface BorgClientSnapshot {
  readonly link: LinkState;
  readonly route?: RouteKind;
  readonly welcome?: WelcomeView;
  readonly rttMs?: number;
  readonly sessions: ReadonlyMap<string, SessionSummaryView>;
  readonly sessionViews: ReadonlyMap<string, SessionViewState>;
  readonly approvals: ReadonlyMap<string, ApprovalRequestView>;
  /** Mutating commands awaiting CommandAck, in enqueue order. */
  readonly pendingOutbox: readonly OutboxEntry[];
  readonly commandResults: ReadonlyMap<string, CommandResultView>;
  readonly searches: ReadonlyMap<string, SearchResultsView>;
  readonly transcripts: ReadonlyMap<string, TranscriptView>;
  readonly blobs: ReadonlyMap<string, BlobDownloadView>;
  readonly lastPushWake?: PushWakeView;
  readonly lastProtocolError?: ProtocolErrorView;
  readonly counters: ClientCounters;
}
