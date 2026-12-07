// Strict-priority 4-lane outbound scheduler, mirroring native/borg_client:
// L0_CONTROL > L1_FOCUSED > L2_BG_SUMMARY > L3_BULK. A lower lane is served only when every
// higher lane is empty or credit-blocked. Lanes 1..3 spend byte credit (unlimited unless the
// peer advertised a window); L0 is never credit-limited. Queue caps give backpressure.
import { BULK_MAX_PAYLOAD, Lane, MAX_FRAME_PAYLOAD } from "./proto.ts";
import { FrameError, expectedLaneForKind, kindName } from "./proto.ts";

export const LANE_COUNT = 4;
/** Payload budget of one BlobChunkCmd/BlobChunkEvt data field. */
export const BULK_CHUNK_DATA = 4000;
/** Same defaults as BorgClientConfig.lane_queue_cap: 64 KiB / 1 MiB / 1 MiB / 16 MiB. */
export const DEFAULT_QUEUE_CAP: readonly number[] = [64 * 1024, 1024 * 1024, 1024 * 1024, 16 * 1024 * 1024];

export interface OutboundFrame {
  readonly kind: number;
  readonly lane: number;
  readonly payload: Uint8Array;
  readonly flags?: number;
  readonly streamId?: number;
  /** clientCmdId (hex) of a mutating command, for outbox bookkeeping. */
  readonly cmdId?: string;
}

export class BackpressureError extends Error {
  constructor(readonly lane: number, readonly queuedBytes: number, readonly capBytes: number) {
    super(`lane ${lane} queue full (${queuedBytes} + frame > ${capBytes} B)`);
    this.name = "BackpressureError";
  }
}

export interface QosOptions {
  readonly queueCapBytes?: readonly number[];
  /** Initial send credit for lanes 1..3; Infinity (default) = not credit-limited. */
  readonly initialCreditBytes?: number;
}

export class QosScheduler {
  private readonly queues: OutboundFrame[][] = [[], [], [], []];
  private readonly heads = [0, 0, 0, 0];
  private readonly bytes = [0, 0, 0, 0];
  private readonly credit: number[];
  private readonly caps: readonly number[];

  constructor(opts: QosOptions = {}) {
    this.caps = opts.queueCapBytes ?? DEFAULT_QUEUE_CAP;
    const c = opts.initialCreditBytes ?? Infinity;
    this.credit = [Infinity, c, c, c];
  }

  /** Validates lane/size and queues; throws FrameError or BackpressureError. */
  enqueue(f: OutboundFrame): void {
    const expected = expectedLaneForKind(f.kind);
    if (expected === undefined) throw new FrameError("kind", `unknown kind ${f.kind}`);
    if (f.lane !== expected) throw new FrameError("lane", `${kindName(f.kind)} must use lane ${expected}, not ${f.lane}`);
    const n = f.payload.length;
    if (n > MAX_FRAME_PAYLOAD) throw new FrameError("limit", `payload ${n} B exceeds ${MAX_FRAME_PAYLOAD}`);
    if (f.lane === Lane.l3Bulk && n > BULK_MAX_PAYLOAD) throw new FrameError("limit", `L3_BULK payload ${n} B exceeds ${BULK_MAX_PAYLOAD}`);
    const cap = this.caps[f.lane] ?? Infinity;
    if (this.bytes[f.lane]! + n > cap) throw new BackpressureError(f.lane, this.bytes[f.lane]!, cap);
    this.queues[f.lane]!.push(f);
    this.bytes[f.lane]! += n;
  }

  /** Whether `bytes` more would fit on `lane` right now. */
  canEnqueue(lane: number, bytes: number): boolean {
    return this.bytes[lane]! + bytes <= (this.caps[lane] ?? Infinity);
  }

  /** Adds peer-granted send credit (GrantCredit semantics). */
  grantCredit(lane: number, bytes: number): void {
    if (lane > 0 && lane < LANE_COUNT) this.credit[lane] = this.credit[lane]! + bytes;
  }

  setCredit(lane: number, bytes: number): void {
    if (lane > 0 && lane < LANE_COUNT) this.credit[lane] = bytes;
  }

  creditOf(lane: number): number {
    return this.credit[lane] ?? 0;
  }

  /** Highest-priority sendable frame, or undefined when every lane is empty or credit-blocked. */
  next(): OutboundFrame | undefined {
    for (let lane = 0; lane < LANE_COUNT; lane++) {
      const q = this.queues[lane]!;
      const h = this.heads[lane]!;
      const f = q[h];
      if (!f) continue;
      if (f.payload.length > this.credit[lane]!) continue;
      this.credit[lane]! -= f.payload.length;
      this.bytes[lane]! -= f.payload.length;
      q[h] = undefined as unknown as OutboundFrame;
      if (h + 1 === q.length) {
        q.length = 0;
        this.heads[lane] = 0;
      } else {
        this.heads[lane] = h + 1;
        if (h + 1 > 1024) {
          q.splice(0, h + 1);
          this.heads[lane] = 0;
        }
      }
      return f;
    }
    return undefined;
  }

  queuedBytes(lane: number): number {
    return this.bytes[lane] ?? 0;
  }

  queuedFrames(lane?: number): number {
    if (lane !== undefined) return this.queues[lane]!.length - this.heads[lane]!;
    let n = 0;
    for (let l = 0; l < LANE_COUNT; l++) n += this.queues[l]!.length - this.heads[l]!;
    return n;
  }

  /** Drops everything queued (link lost); returns the dropped frames in priority order. */
  clear(): OutboundFrame[] {
    const out: OutboundFrame[] = [];
    for (let l = 0; l < LANE_COUNT; l++) {
      out.push(...this.queues[l]!.slice(this.heads[l]!));
      this.queues[l]!.length = 0;
      this.heads[l] = 0;
      this.bytes[l] = 0;
    }
    return out;
  }
}

/** Splits data into BlobChunkCmd-sized pieces (<= 4000 B, so each frame stays <= 4096 B). */
export function chunkBytes(data: Uint8Array, size: number = BULK_CHUNK_DATA): Uint8Array[] {
  if (size <= 0 || size > BULK_CHUNK_DATA) throw new RangeError(`chunk size must be 1..${BULK_CHUNK_DATA}`);
  const out: Uint8Array[] = [];
  for (let o = 0; o < data.length; o += size) out.push(data.subarray(o, Math.min(data.length, o + size)));
  return out;
}
