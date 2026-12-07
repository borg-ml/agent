import { describe, expect, test } from "bun:test";
import * as P from "../src/proto.ts";
import {
  decodeFrameHeader,
  encodeFrameHeader,
  expectedLaneForKind,
  FRAME_HEADER_LEN,
  FrameError,
  isMutatingKind,
  packEnvelope,
  unpackEnvelope,
} from "../src/proto.ts";
import { bytesToHex, generateUuidV7, hexToBytes, isUuidV7, uuidToString, uuidV7Timestamp } from "../src/uuidv7.ts";

const UNION_NONE = 65535;

/** Fills every non-optional pointer field so the codec's schema validation passes. */
function fill(s: P.StructBuilder, desc: P.StructDesc): void {
  for (const f of desc.fields) {
    if (f.flags & 1) continue;
    if (f.disc !== UNION_NONE && f.disc !== 0) continue;
    if (f.kind === 1) s.setText(f.slot, "x");
    else if (f.kind === 2) {
      const n = f.fixedLen || f.minLen;
      if (n) s.setData(f.slot, f.flags & 2 ? generateUuidV7() : new Uint8Array(n).fill(0xab));
    } else if (f.kind === 3 && f.sub) fill(s.initStruct(f.slot, f.sub.dataWords, f.sub.ptrCount), f.sub);
  }
}

function minimal(kind: number): Uint8Array {
  const desc = P.MESSAGES.get(kind)!.desc;
  const b = new P.Builder();
  fill(b.root(desc.dataWords, desc.ptrCount), desc);
  return b.finish(kind).slice();
}

describe("BorgFrameHeader", () => {
  test("matches borg_crypto byte layout exactly", () => {
    const h = encodeFrameHeader({ version: 1, flags: 0x02, lane: 3, kind: 17, payloadLen: 0x0fed, streamId: 0xbeef, seq: 0x0102030405060708n });
    expect(bytesToHex(h)).toBe("1203" + "11" + "00" + "ed0f" + "efbe" + "0807060504030201");
    expect(decodeFrameHeader(h)).toEqual({ version: 1, flags: 2, lane: 3, kind: 17, payloadLen: 0x0fed, streamId: 0xbeef, seq: 0x0102030405060708n });
  });

  test("rejects bad version, reserved byte, lane and size", () => {
    const ok = encodeFrameHeader({ version: 1, flags: 0, lane: 0, kind: 1, payloadLen: 8, streamId: 0, seq: 0n });
    const bad = (i: number, v: number) => {
      const c = ok.slice();
      c[i] = v;
      return c;
    };
    expect(() => decodeFrameHeader(bad(0, 0x20))).toThrow(FrameError);
    expect(() => decodeFrameHeader(bad(3, 1))).toThrow(FrameError);
    expect(() => decodeFrameHeader(bad(1, 4))).toThrow(FrameError);
    expect(() => decodeFrameHeader(ok.subarray(0, 15))).toThrow(FrameError);
    const bulk = encodeFrameHeader({ version: 1, flags: 0, lane: 3, kind: 17, payloadLen: 4096, streamId: 0, seq: 0n });
    bulk[4] = 0x01; // 4097
    bulk[5] = 0x10;
    expect(() => decodeFrameHeader(bulk)).toThrow(FrameError);
    expect(() => encodeFrameHeader({ version: 1, flags: 0, lane: 3, kind: 17, payloadLen: 4097, streamId: 0, seq: 0n })).toThrow(FrameError);
    expect(() => encodeFrameHeader({ version: 1, flags: 0, lane: 1, kind: 4, payloadLen: 65536, streamId: 0, seq: 0n })).toThrow(FrameError);
  });
});

describe("Cap'n Proto v2 frames", () => {
  test("every message kind round-trips through envelope, plain and packed decoding", () => {
    expect(P.MESSAGES.size).toBe(49);
    for (const [kind, info] of P.MESSAGES) {
      const payload = minimal(kind);
      const unit = packEnvelope({ kind, payload, seq: BigInt(kind) });
      const env = unpackEnvelope(unit);
      expect(env.header.kind).toBe(kind);
      expect(env.header.lane).toBe(info.lane);
      expect(env.header.seq).toBe(BigInt(kind));
      expect(bytesToHex(env.payload)).toBe(bytesToHex(payload));
      expect(P.decodeFrame(kind, info.lane, env.payload).bytes[0]!.length).toBe(payload.length - 8);
      const packed = P.pack(payload);
      expect(bytesToHex(P.unpack(packed))).toBe(bytesToHex(payload));
      P.decodeFramePacked(kind, info.lane, packed);
      expect(isMutatingKind(kind)).toBe(info.mutating);
    }
  });

  test("lane is enforced per kind on send and receive", () => {
    const payload = minimal(P.Kind.CancelTurn);
    expect(expectedLaneForKind(P.Kind.CancelTurn)).toBe(P.Lane.l0Control);
    expect(() => packEnvelope({ kind: P.Kind.CancelTurn, payload, seq: 0n, lane: P.Lane.l3Bulk })).toThrow(FrameError);
    const unit = packEnvelope({ kind: P.Kind.CancelTurn, payload, seq: 0n });
    unit[1] = P.Lane.l1Focused;
    expect(() => unpackEnvelope(unit)).toThrow(FrameError);
    expect(() => P.decodeFrame(P.Kind.CancelTurn, P.Lane.l1Focused, payload)).toThrow(P.ProtoError);
    // Length mismatch between header and unit.
    const short = packEnvelope({ kind: P.Kind.CancelTurn, payload, seq: 0n }).subarray(0, FRAME_HEADER_LEN + payload.length - 1);
    expect(() => unpackEnvelope(short)).toThrow(FrameError);
  });

  test("L3_BULK payloads are capped at 4096 bytes", () => {
    const chunk = (n: number) =>
      P.encodeMessage(P.BlobChunkCmdBuilder, P.Kind.BlobChunkCmd, (b) => void b.setClientCmdId(generateUuidV7()).setTransferId(new Uint8Array(16)).setData(new Uint8Array(n)));
    const max = chunk(4000);
    expect(max.length).toBeLessThanOrEqual(P.BULK_MAX_PAYLOAD);
    packEnvelope({ kind: P.Kind.BlobChunkCmd, payload: max, seq: 0n });
    expect(() => chunk(4001)).toThrow(P.ProtoError);
    const oversized = new Uint8Array(4097);
    expect(() => packEnvelope({ kind: P.Kind.BlobChunkCmd, payload: oversized, seq: 0n })).toThrow(FrameError);
    expect(() => P.frameCheck(P.Kind.BlobChunkCmd, P.Lane.l3Bulk, 4097)).toThrow(P.ProtoError);
  });
});

describe("UUIDv7", () => {
  test("RFC 9562 layout, embedded time and strict monotonicity", () => {
    const now = Date.now() + 3_600_000; // ahead of ids minted by earlier tests (the generator never goes back)
    const ids = Array.from({ length: 5000 }, () => generateUuidV7(now));
    for (const id of ids) expect(isUuidV7(id)).toBeTrue();
    expect(uuidV7Timestamp(ids[0]!)).toBe(now);
    for (let i = 1; i < ids.length; i++) expect(bytesToHex(ids[i]!) > bytesToHex(ids[i - 1]!)).toBeTrue();
    expect(uuidToString(ids[0]!)).toMatch(/^[0-9a-f]{8}-[0-9a-f]{4}-7[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/);
    expect(bytesToHex(hexToBytes(uuidToString(ids[0]!)))).toBe(bytesToHex(ids[0]!));
    expect(isUuidV7(new Uint8Array(16))).toBeFalse();
  });
});
