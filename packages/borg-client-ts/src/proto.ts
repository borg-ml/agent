// Borg Protocol v2 codec re-export plus the 16-byte BorgFrameHeader of native/borg_crypto.
//
// Header layout (borg_crypto.c borg_aead_seal), little-endian:
//   byte 0     : version << 4 | flags (BORG_FRAME_VERSION = 1; flags ZSTD 0x01, FIN 0x02)
//   byte 1     : lane 0..3          byte 2: kind          byte 3: reserved (0)
//   bytes 4..5 : payload_len LE16   bytes 6..7: stream_id LE16
//   bytes 8..15: seq LE64, strictly monotonic per direction
import * as P from "../../../proto/gen/ts/borg_proto.ts";

export * from "../../../proto/gen/ts/borg_proto.ts";

export const FRAME_HEADER_LEN = 16;
export const FRAME_VERSION = 1;
export const FrameFlag = { zstd: 0x01, fin: 0x02 } as const;

export interface FrameHeader {
  readonly version: number;
  readonly flags: number;
  readonly lane: number;
  readonly kind: number;
  readonly payloadLen: number;
  readonly streamId: number;
  readonly seq: bigint;
}

export class FrameError extends Error {
  constructor(readonly code: "format" | "lane" | "limit" | "kind", message: string) {
    super(message);
    this.name = "FrameError";
  }
}

const U64_MAX = (1n << 64n) - 1n;

/** Lane a kind must travel on, or undefined for a kind this build does not know. */
export function expectedLaneForKind(kind: number): number | undefined {
  return P.MESSAGES.get(kind)?.lane;
}

export function isMutatingKind(kind: number): boolean {
  return P.MESSAGES.get(kind)?.mutating ?? false;
}

export function isDaemonToClientKind(kind: number): boolean {
  return P.MESSAGES.get(kind)?.direction === P.Direction.daemonToClient;
}

export function kindName(kind: number): string {
  return P.MESSAGES.get(kind)?.name ?? `Unknown(${kind})`;
}

function checkSize(lane: number, payloadLen: number): void {
  if (!Number.isInteger(payloadLen) || payloadLen < 0 || payloadLen > P.MAX_FRAME_PAYLOAD)
    throw new FrameError("limit", `payload ${payloadLen} B exceeds ${P.MAX_FRAME_PAYLOAD}`);
  if (lane === P.Lane.l3Bulk && payloadLen > P.BULK_MAX_PAYLOAD)
    throw new FrameError("limit", `L3_BULK payload ${payloadLen} B exceeds ${P.BULK_MAX_PAYLOAD}`);
}

export function encodeFrameHeader(h: FrameHeader, out: Uint8Array = new Uint8Array(FRAME_HEADER_LEN)): Uint8Array {
  if (out.length < FRAME_HEADER_LEN) throw new FrameError("format", "header buffer too small");
  if (!Number.isInteger(h.version) || h.version < 1 || h.version > 15) throw new FrameError("format", "bad version");
  if (!Number.isInteger(h.flags) || h.flags < 0 || h.flags > 15) throw new FrameError("format", "bad flags");
  if (!Number.isInteger(h.lane) || h.lane < 0 || h.lane > 3) throw new FrameError("lane", `bad lane ${h.lane}`);
  if (!Number.isInteger(h.kind) || h.kind < 0 || h.kind > 255) throw new FrameError("kind", `bad kind ${h.kind}`);
  if (!Number.isInteger(h.streamId) || h.streamId < 0 || h.streamId > 0xffff) throw new FrameError("format", "bad stream id");
  if (h.seq < 0n || h.seq > U64_MAX) throw new FrameError("format", "bad seq");
  checkSize(h.lane, h.payloadLen);
  const dv = new DataView(out.buffer, out.byteOffset, FRAME_HEADER_LEN);
  dv.setUint8(0, (h.version << 4) | h.flags);
  dv.setUint8(1, h.lane);
  dv.setUint8(2, h.kind);
  dv.setUint8(3, 0);
  dv.setUint16(4, h.payloadLen, true);
  dv.setUint16(6, h.streamId, true);
  dv.setBigUint64(8, h.seq, true);
  return out;
}

export function decodeFrameHeader(bytes: Uint8Array): FrameHeader {
  if (bytes.length < FRAME_HEADER_LEN) throw new FrameError("format", "truncated header");
  const dv = new DataView(bytes.buffer, bytes.byteOffset, FRAME_HEADER_LEN);
  const b0 = dv.getUint8(0);
  const h: FrameHeader = {
    version: b0 >> 4,
    flags: b0 & 0x0f,
    lane: dv.getUint8(1),
    kind: dv.getUint8(2),
    payloadLen: dv.getUint16(4, true),
    streamId: dv.getUint16(6, true),
    seq: dv.getBigUint64(8, true),
  };
  if (h.version !== FRAME_VERSION) throw new FrameError("format", `unsupported frame version ${h.version}`);
  if (dv.getUint8(3) !== 0) throw new FrameError("format", "reserved byte must be 0");
  if (h.lane > 3) throw new FrameError("lane", `bad lane ${h.lane}`);
  checkSize(h.lane, h.payloadLen);
  return h;
}

export interface Envelope {
  readonly header: FrameHeader;
  readonly payload: Uint8Array;
}

export interface EnvelopeInit {
  readonly kind: number;
  readonly payload: Uint8Array;
  readonly seq: bigint;
  readonly lane?: number;
  readonly flags?: number;
  readonly streamId?: number;
}

/** Header + Cap'n Proto payload as one unit (one WebSocket binary message). Lane is enforced per kind. */
export function packEnvelope(e: EnvelopeInit): Uint8Array {
  const expected = expectedLaneForKind(e.kind);
  if (expected === undefined) throw new FrameError("kind", `unknown kind ${e.kind}`);
  const lane = e.lane ?? expected;
  if (lane !== expected) throw new FrameError("lane", `${kindName(e.kind)} must use lane ${expected}, not ${lane}`);
  const out = new Uint8Array(FRAME_HEADER_LEN + e.payload.length);
  encodeFrameHeader(
    { version: FRAME_VERSION, flags: e.flags ?? 0, lane, kind: e.kind, payloadLen: e.payload.length, streamId: e.streamId ?? 0, seq: e.seq },
    out,
  );
  out.set(e.payload, FRAME_HEADER_LEN);
  return out;
}

/** Splits a unit into header and (borrowed) payload. Known kinds must be on their lane; unknown kinds pass for forward compatibility. */
export function unpackEnvelope(bytes: Uint8Array): Envelope {
  const header = decodeFrameHeader(bytes);
  if (bytes.length !== FRAME_HEADER_LEN + header.payloadLen)
    throw new FrameError("format", `unit is ${bytes.length} B, header says ${FRAME_HEADER_LEN + header.payloadLen}`);
  const expected = expectedLaneForKind(header.kind);
  if (expected !== undefined && expected !== header.lane)
    throw new FrameError("lane", `${kindName(header.kind)} arrived on lane ${header.lane}, expected ${expected}`);
  return { header, payload: bytes.subarray(FRAME_HEADER_LEN) };
}

/** Builds one message and returns an owned copy of its Cap'n Proto bytes (validated by the codec). */
export function encodeMessage<B>(ctor: { initRoot(b: P.Builder): B }, kind: number, fill: (root: B) => void): Uint8Array {
  const b = new P.Builder();
  fill(ctor.initRoot(b));
  return b.finish(kind).slice();
}
