// Shared fixtures: daemon frame builders and a small in-process fake borgd.
import * as P from "../src/proto.ts";
import { encodeMessage } from "../src/proto.ts";
import type { TransportFrame } from "../src/transport.ts";
import { bytesToHex, generateUuidV7, hexToBytes } from "../src/uuidv7.ts";

export const enc = encodeMessage;
export const sid = (n: number): Uint8Array => new Uint8Array(16).fill(n);
export const sidHex = (n: number): string => bytesToHex(sid(n));

export type BlockFill = (b: P.RenderBlockBuilder) => void;
export const md = (text: string): BlockFill => (b) => void b.initMarkdown().setText(text);

export interface Frame {
  readonly kind: number;
  readonly lane: number;
  readonly payload: Uint8Array;
}
const frame = (kind: number, payload: Uint8Array): Frame => ({ kind, lane: P.MESSAGES.get(kind)!.lane, payload });

export const F = {
  welcome: () =>
    frame(P.Kind.Welcome, enc(P.WelcomeBuilder, P.Kind.Welcome, (b) => void b.setProtoVersion(2).setServerVersion("test").setHostId(sid(9)).setHeartbeatMs(15000))),
  summary: (s: number, title: string, updatedAtMs: number, archived = false) =>
    frame(
      P.Kind.SessionSummary,
      enc(P.SessionSummaryBuilder, P.Kind.SessionSummary, (b) => void b.setSessionId(sid(s)).setTitle(title).setUpdatedAtMs(BigInt(updatedAtMs)).setArchived(archived)),
    ),
  snapshotBegin: (s: number, snapshotId: number, blockCount: number, baseSeq = 0n) =>
    frame(P.Kind.SnapshotBegin, enc(P.SnapshotBeginBuilder, P.Kind.SnapshotBegin, (b) => void b.setSessionId(sid(s)).setSnapshotId(snapshotId).setBlockCount(blockCount).setBaseSeq(baseSeq))),
  snapshotChunk: (s: number, snapshotId: number, index: number, blockId: bigint, seq: bigint, fill: BlockFill) =>
    frame(
      P.Kind.SnapshotChunk,
      enc(P.SnapshotChunkBuilder, P.Kind.SnapshotChunk, (b) => {
        b.setSessionId(sid(s)).setSnapshotId(snapshotId).setIndex(index).setBlockId(blockId).setSeq(seq);
        fill(b.initBlock());
      }),
    ),
  snapshotEnd: (s: number, snapshotId: number, lastSeq: bigint) =>
    frame(P.Kind.SnapshotEnd, enc(P.SnapshotEndBuilder, P.Kind.SnapshotEnd, (b) => void b.setSessionId(sid(s)).setSnapshotId(snapshotId).setLastSeq(lastSeq))),
  append: (s: number, blockId: bigint, seq: bigint, text: string) =>
    frame(
      P.Kind.RenderBlockDelta,
      enc(P.RenderBlockDeltaBuilder, P.Kind.RenderBlockDelta, (b) => void b.setSessionId(sid(s)).setBlockId(blockId).setSeq(seq).setOp(P.DeltaOp.appendText).setText(text)),
    ),
  replace: (s: number, blockId: bigint, seq: bigint, fill: BlockFill) =>
    frame(
      P.Kind.RenderBlockDelta,
      enc(P.RenderBlockDeltaBuilder, P.Kind.RenderBlockDelta, (b) => {
        b.setSessionId(sid(s)).setBlockId(blockId).setSeq(seq).setOp(P.DeltaOp.replace);
        fill(b.initBlock());
      }),
    ),
  toolStatus: (s: number, blockId: bigint, seq: bigint, status: number) =>
    frame(
      P.Kind.RenderBlockDelta,
      enc(P.RenderBlockDeltaBuilder, P.Kind.RenderBlockDelta, (b) =>
        void b.setSessionId(sid(s)).setBlockId(blockId).setSeq(seq).setOp(P.DeltaOp.setToolStatus).setHasToolStatus(true).setToolStatus(status),
      ),
    ),
  commit: (s: number, blockId: bigint, seq: bigint, turnId: bigint, fill: BlockFill) =>
    frame(
      P.Kind.RenderBlockCommit,
      enc(P.RenderBlockCommitBuilder, P.Kind.RenderBlockCommit, (b) => {
        b.setSessionId(sid(s)).setBlockId(blockId).setSeq(seq).setTurnId(turnId);
        fill(b.initBlock());
      }),
    ),
  resync: (s?: number) =>
    frame(
      P.Kind.ResyncRequired,
      enc(P.ResyncRequiredBuilder, P.Kind.ResyncRequired, (b) => {
        b.setReason(P.ResyncReason.bufferOverflow);
        if (s !== undefined) b.setSessionId(sid(s));
      }),
    ),
  approval: (
    s: number,
    approvalId: Uint8Array,
    token: Uint8Array,
    opts: { readonly expiresAtMs?: number; readonly title?: string; readonly detail?: string; readonly risk?: number; readonly toolName?: string } = {},
  ) =>
    frame(
      P.Kind.ApprovalRequested,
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
    ),
  ack: (cmdId: Uint8Array, status: number, appliedSeq = 0n) =>
    frame(P.Kind.CommandAck, enc(P.CommandAckBuilder, P.Kind.CommandAck, (b) => void b.setClientCmdId(cmdId).setStatus(status).setAppliedSeq(appliedSeq))),
};

/** clientCmdId of a mutating command payload (pointer 0 of every mutating root). */
export function cmdIdOf(kind: number, lane: number, payload: Uint8Array): Uint8Array {
  return P.decodeFrame(kind, lane, payload).root().data_(0).slice();
}

interface FakeSession {
  seq: bigint;
  readonly blocks: Map<bigint, { seq: bigint; text: string }>;
}

/**
 * Minimal borgd: answers SubscribeSession with a full snapshot, acks every mutating command
 * exactly once (replays get `duplicate` with the original appliedSeq), verifies approval
 * confirmation tokens, and streams markdown deltas that it also folds into its snapshot state.
 */
export class FakeDaemon {
  readonly sessions = new Map<string, FakeSession>();
  readonly acked = new Map<string, bigint>();
  readonly commandLog: { kind: number; cmdId: string }[] = [];
  readonly tokens = new Map<string, Uint8Array>();
  /** Holds mutating commands without acking (to simulate an ack lost to a disconnect). */
  holdAcks = false;
  private applied = 0n;
  private snapshotIds = 0;

  constructor(private readonly send: (f: Frame) => void) {}

  session(n: number): FakeSession {
    const k = sidHex(n);
    let s = this.sessions.get(k);
    if (!s) this.sessions.set(k, (s = { seq: 0n, blocks: new Map() }));
    return s;
  }

  /** Appends text to a markdown block, sends the delta, returns its seq. */
  stream(n: number, blockId: bigint, text: string, deliver = true): bigint {
    const s = this.session(n);
    const seq = ++s.seq;
    const prev = s.blocks.get(blockId);
    s.blocks.set(blockId, { seq, text: (prev?.text ?? "") + text });
    if (deliver) this.send(F.append(n, blockId, seq, text));
    return seq;
  }

  requestApproval(n: number): { approvalId: Uint8Array; token: Uint8Array } {
    const approvalId = generateUuidV7();
    const token = new Uint8Array(48).map((_, i) => (i * 37 + 11) & 0xff);
    this.tokens.set(bytesToHex(approvalId), token);
    this.send(F.approval(n, approvalId, token));
    return { approvalId, token };
  }

  handle(f: TransportFrame | Frame): void {
    if (f.kind === P.Kind.SubscribeSession) {
      const m = P.SubscribeSession.decode(f.lane, f.payload);
      const key = bytesToHex(m.sessionId);
      const n = hexToBytes(key)[0]!;
      const s = this.session(n);
      const id = ++this.snapshotIds;
      const blocks = [...s.blocks.entries()].sort((a, b) => (a[0] < b[0] ? -1 : 1));
      this.send(F.snapshotBegin(n, id, blocks.length));
      blocks.forEach(([blockId, b], i) => this.send(F.snapshotChunk(n, id, i, blockId, b.seq, md(b.text))));
      this.send(F.snapshotEnd(n, id, s.seq));
      return;
    }
    if (f.kind === P.Kind.Ping) {
      const p = P.Ping.decode(f.lane, f.payload);
      this.send({
        kind: P.Kind.Pong,
        lane: 0,
        payload: enc(P.PongBuilder, P.Kind.Pong, (b) => void b.setNonce(p.nonce).setEchoSentAtMs(p.sentAtMs).setServerTimeMs(0n)),
      });
      return;
    }
    const info = P.MESSAGES.get(f.kind);
    if (!info?.mutating) return;
    const cmdId = cmdIdOf(f.kind, f.lane, f.payload);
    const key = bytesToHex(cmdId);
    this.commandLog.push({ kind: f.kind, cmdId: key });
    if (this.holdAcks) return;
    const prior = this.acked.get(key);
    if (prior !== undefined) {
      this.send(F.ack(cmdId, P.AckStatus.duplicate, prior));
      return;
    }
    let status: number = P.AckStatus.accepted;
    if (f.kind === P.Kind.ApproveAction) {
      const a = P.ApproveAction.decode(f.lane, f.payload);
      const want = this.tokens.get(bytesToHex(a.approvalId));
      const got = a.confirmationToken;
      if (!want || want.length !== got.length || want.some((x, i) => x !== got[i])) status = P.AckStatus.rejected;
    }
    const seq = ++this.applied;
    if (status !== P.AckStatus.rejected) this.acked.set(key, seq);
    this.send(F.ack(cmdId, status, seq));
  }
}
