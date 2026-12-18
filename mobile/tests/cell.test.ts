import * as P from "@borg/client";
import { BorgEventType as E, Kind, bytesToHex, expectedLaneForKind, hexToBytes } from "@borg/client";
import { describe, expect, test } from "bun:test";
import {
  MAX_CELL_BYTES,
  USER_CELL_EXTENSION,
  cellReviewInvocation,
  cellRuntimeLabel,
  parseCellReview,
  remoteCellsAllowed,
  reviewCell,
  runCell,
  runningCellBlock,
  stopCell,
  validateCellSource,
} from "../src/models/cell.ts";
import type { BlockDisplay } from "../src/models/thread.ts";
import { configureAndCreateClient } from "../src/native/bridge.ts";
import { FakeJsi, frames, sid, sidHex } from "./fixtures.ts";

const TOKEN = "01234567-89ab-7cde-8f01-23456789abcd";

async function rejection(p: Promise<unknown>): Promise<string> {
  try {
    await p;
    return "";
  } catch (e) {
    return e instanceof Error ? e.message : String(e);
  }
}

function artifact(key: string, text: string, cellKind: "source" | "output" | "html" = "output"): BlockDisplay {
  return { key, type: "artifact", label: "Cell output", text, cellKind, streaming: false };
}

describe("live cells", () => {
  test("validates source and detects the running output block", () => {
    expect(cellRuntimeLabel("python")).toBe("Python");
    expect(cellRuntimeLabel("javascript")).toBe("JavaScript");
    expect(cellRuntimeLabel("typescript")).toBe("TypeScript");
    expect(validateCellSource("python", "   ")).toBe("Enter cell source first.");
    expect(validateCellSource("python", "x\0y")).toBe("Cell source contains a control character.");
    expect(validateCellSource("python", "x\x01y")).toBe("Cell source contains a control character.");
    expect(validateCellSource("python", "x\x7fy")).toBe("Cell source contains a control character.");
    expect(validateCellSource("python", "print(1)\n\tprint(2)\r\n")).toBeUndefined();
    expect(validateCellSource("python", "x".repeat(MAX_CELL_BYTES + 1))).toBe(`Cell source exceeds ${MAX_CELL_BYTES} bytes.`);
    expect(validateCellSource("python", "print(1)")).toBeUndefined();
    expect(remoteCellsAllowed({ allow_remote_cells: true })).toBe(true);
    expect(remoteCellsAllowed({ allow_remote_cells: false })).toBe(false);
    expect(remoteCellsAllowed({})).toBe(false);
    expect(remoteCellsAllowed(undefined)).toBe(false);
    const call = cellReviewInvocation("typescript", "const x = 1");
    expect(call.action).toBe("review.typescript");
    expect(new TextDecoder().decode(call.payload)).toBe("const x = 1");
    expect(runningCellBlock([
      artifact("1", "Completed \u00b7 python \u00b7 5 ms"),
      artifact("2", "Running \u00b7 python \u00b7 12 ms"),
      artifact("3", "Run again", "source"),
      artifact("4", "Completed \u00b7 python \u00b7 9 ms"),
    ])).toBe("2");
    expect(runningCellBlock([artifact("1", "Completed \u00b7 python \u00b7 5 ms")])).toBeUndefined();
  });

  test("parses only a matching review payload with a UUID token", () => {
    const token = TOKEN;
    const encode = (result: Record<string, unknown>, ok = true): Uint8Array =>
      new TextEncoder().encode(JSON.stringify({ ok, result }));
    expect(parseCellReview(encode({ token, code: "print(1)", cwd: "/work", runtime: "python" }), { runtime: "python", source: "print(1)" }))
      .toEqual({ token, code: "print(1)", cwd: "/work", runtime: "python" });
    expect(() => parseCellReview(encode({ token: "nope", code: "print(1)", cwd: "/work", runtime: "python" }), { runtime: "python", source: "print(1)" }))
      .toThrow("invalid cell review token");
    expect(() => parseCellReview(encode({ token, code: "print(2)", cwd: "/work", runtime: "python" }), { runtime: "python", source: "print(1)" }))
      .toThrow("different source");
    expect(() => parseCellReview(encode({ token, code: "print(1)", cwd: "/work", runtime: "javascript" }), { runtime: "python", source: "print(1)" }))
      .toThrow("different source");
    expect(() => parseCellReview(encode({}, false), { runtime: "python", source: "print(1)" })).toThrow("refused the cell review");
    expect(() => parseCellReview(new TextEncoder().encode("not json"), { runtime: "python", source: "print(1)" })).toThrow("unreadable cell review");
  });

  test("reviews, runs and rejects stop through real fake-JSI commands and acks", async () => {
    const jsi = new FakeJsi();
    const client = configureAndCreateClient({}, jsi);
    jsi.goOnline();
    expect(client.online).toBe(true);

    const reviewPromise = reviewCell(client, sidHex(1), "python", "print(2 + 2)");
    const reviewCmd = jsi.enqueued.at(-1)!;
    expect(reviewCmd.kind).toBe(Kind.InvokeExtension);
    const inv = P.InvokeExtension.decode(expectedLaneForKind(Kind.InvokeExtension)!, reviewCmd.capnp);
    expect(inv.extensionId).toBe(USER_CELL_EXTENSION);
    expect(inv.action).toBe("review.python");
    expect(inv.sessionId).toEqual(sid(1));
    expect(new TextDecoder().decode(inv.payload)).toBe("print(2 + 2)");

    const token = TOKEN;
    const reply = new TextEncoder().encode(JSON.stringify({ ok: true, result: { token, code: "print(2 + 2)", cwd: "/work", runtime: "python" } }));
    const chunk = P.encodeMessage(P.BlobChunkEvtBuilder, P.Kind.BlobChunkEvt, (b) =>
      void b
        .setTransferId(hexToBytes(reviewCmd.cmdId))
        .setOffset(0n)
        .setTotalLen(BigInt(reply.length))
        .setData(reply),
    );
    jsi.frame(E.blobChunk, Kind.BlobChunkEvt, chunk);
    const review = await reviewPromise;
    expect(review).toEqual({ token, code: "print(2 + 2)", cwd: "/work", runtime: "python" });

    const runPromise = runCell(client, sidHex(1), review);
    const runCmd = jsi.enqueued.at(-1)!;
    const runInv = P.InvokeExtension.decode(expectedLaneForKind(Kind.InvokeExtension)!, runCmd.capnp);
    expect(runInv.action).toBe("run");
    expect(new TextDecoder().decode(runInv.payload)).toBe(token);
    jsi.frame(E.commandAck, Kind.CommandAck, frames.ack(hexToBytes(runCmd.cmdId), P.AckStatus.accepted, 5n), { cmdIdHex: runCmd.cmdId });
    await runPromise;

    const stopPromise = stopCell(client, sidHex(1), "42");
    const stopCmd = jsi.enqueued.at(-1)!;
    const stopInv = P.InvokeExtension.decode(expectedLaneForKind(Kind.InvokeExtension)!, stopCmd.capnp);
    expect(stopInv.action).toBe("stop");
    expect(new TextDecoder().decode(stopInv.payload)).toBe("42");
    jsi.frame(E.commandAck, Kind.CommandAck, frames.ack(hexToBytes(stopCmd.cmdId), P.AckStatus.rejected, 0n), { cmdIdHex: stopCmd.cmdId });
    expect(await rejection(stopPromise)).toContain("refused the cell request");

    expect(await rejection(reviewCell(client, sidHex(1), "python", ""))).toContain("Enter cell source first.");
    jsi.goOffline();
    expect(await rejection(reviewCell(client, sidHex(1), "python", "print(1)"))).toContain("Connect to the host");
  });
});
