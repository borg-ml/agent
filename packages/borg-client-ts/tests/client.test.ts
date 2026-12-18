import { describe, expect, test } from "bun:test";
import { BorgClient } from "../src/client.ts";
import * as P from "../src/proto.ts";
import { MemoryStorage } from "../src/storage.ts";
import { LoopbackTransport } from "../src/transport.ts";
import { bytesToHex, generateUuidV7 } from "../src/uuidv7.ts";
import { createSelectorBinding } from "../src/web_adapter.ts";
import { selectSessionBlocks } from "../src/store.ts";
import { F, FakeDaemon, sid, sidHex } from "./helpers.ts";

function rig(storage?: MemoryStorage) {
  const loop = new LoopbackTransport();
  const daemon = new FakeDaemon((f) => loop.daemon.send(f.kind, f.payload));
  loop.daemon.onFrame((f) => daemon.handle(f));
  const client = new BorgClient({ transport: loop, ...(storage ? { storage } : {}) });
  const snap = () => client.getSnapshot();
  const kinds = () => loop.daemon.received.map((f) => f.kind);
  return { loop, daemon, client, snap, kinds };
}

const tick = () => new Promise<void>((r) => setTimeout(r, 0));

describe("offline outbox", () => {
  test("queued offline, persisted, replayed after restart+reconnect; ack statuses retire entries", async () => {
    const storage = new MemoryStorage();
    const a = rig(storage);
    const c1 = a.client.sendPrompt(sid(1), "first");
    const c2 = a.client.cancelTurn(sid(1), 4n);
    expect(a.snap().pendingOutbox.map((e) => [e.cmdId, e.status])).toEqual([
      [c1, "queued"],
      [c2, "queued"],
    ]);
    await a.client.dispose(); // persists the outbox

    const b = rig(storage);
    await b.client.connect();
    expect(b.snap().link).toBe("online");
    await tick();
    // Replay order follows lane priority: L0 CancelTurn before L1 SendPrompt.
    expect(b.daemon.commandLog.map((c) => c.cmdId)).toEqual([c2, c1]);
    expect(b.snap().pendingOutbox).toHaveLength(0);
    expect(b.snap().commandResults.get(c1)!.status).toBe("accepted");

    // An ack lost with the link: the replay is answered as a duplicate with the original appliedSeq.
    const c3 = b.client.sendPrompt(sid(1), "again");
    b.loop.daemon.dropNextToClient = 1;
    await tick();
    const applied = b.daemon.acked.get(c3)!;
    expect(b.snap().pendingOutbox.map((e) => e.status)).toEqual(["sent"]);
    b.loop.daemon.disconnect();
    expect(b.snap().link).toBe("backoff");
    expect(b.snap().pendingOutbox.map((e) => e.status)).toEqual(["queued"]);
    b.client.notifyNetworkChanged();
    await tick();
    expect(b.snap().link).toBe("online");
    expect(b.daemon.commandLog.filter((c) => c.cmdId === c3)).toHaveLength(2);
    expect(b.snap().commandResults.get(c3)).toEqual({ cmdId: c3, kind: P.Kind.SendPrompt, status: "duplicate", appliedSeq: applied });
    expect(b.snap().pendingOutbox).toHaveLength(0);
  });
});

describe("approvals", () => {
  test("truncated approval fields stay visible but cannot be approved", async () => {
    const { loop, client, snap } = rig();
    await client.connect();
    const approvalId = generateUuidV7();
    const id = bytesToHex(approvalId);
    const token = new Uint8Array(48).fill(7);
    for (const opts of [
      { title: "t".repeat(247) },
      { detail: "d".repeat(7997) },
      { toolName: "n".repeat(117) },
    ]) {
      const nextId = generateUuidV7();
      const frame = F.approval(1, nextId, token, opts);
      loop.daemon.send(frame.kind, frame.payload);
      await tick();
      const view = snap().approvals.get(bytesToHex(nextId));
      expect(view?.blocked).toContain("truncated");
      expect(() => client.approveAction(bytesToHex(nextId))).toThrow(/truncated/);
    }
    expect(loop.daemon.received.filter((f) => f.kind === P.Kind.ApproveAction)).toHaveLength(0);
    const complete = F.approval(1, approvalId, token, { detail: "d".repeat(7996) });
    loop.daemon.send(complete.kind, complete.payload);
    await tick();
    expect(snap().approvals.get(id)?.blocked).toBeUndefined();
  });

  test("approveAction echoes the exact confirmationToken; accepted clears, rejected keeps the approval", async () => {
    const { client, daemon, loop, snap } = rig();
    await client.connect();
    const { approvalId, token } = daemon.requestApproval(1);
    const id = bytesToHex(approvalId);
    expect(bytesToHex(snap().approvals.get(id)!.confirmationToken)).toBe(bytesToHex(token));

    // Daemon rotated the token: the echoed (old) token is rejected and the approval stays.
    daemon.tokens.set(id, new Uint8Array(48));
    const bad = client.approveAction(id, P.ApprovalDecision.approveOnce);
    await tick();
    expect(snap().commandResults.get(bad)!.status).toBe("rejected");
    expect(snap().approvals.has(id)).toBeTrue();

    daemon.tokens.set(id, token);
    const ok = client.approveAction(approvalId, P.ApprovalDecision.approveSession, "fine");
    await tick();
    const sent = loop.daemon.received.filter((f) => f.kind === P.Kind.ApproveAction).at(-1)!;
    const msg = P.ApproveAction.decode(sent.lane, sent.payload);
    expect(bytesToHex(msg.confirmationToken)).toBe(bytesToHex(token));
    expect(msg.decision).toBe(P.ApprovalDecision.approveSession);
    expect(snap().commandResults.get(ok)!.status).toBe("accepted");
    expect(snap().approvals.size).toBe(0);
    expect(() => client.approveAction(id)).toThrow();
  });
});

describe("automatic resync", () => {
  test("seq gap -> needs_resync -> SubscribeSession(wantSnapshot) -> live with the missed text", async () => {
    const { client, daemon, loop, snap, kinds } = rig();
    daemon.stream(1, 1n, "hello");
    await client.connect();
    client.subscribeSession(sidHex(1));
    await tick();
    const view = () => snap().sessionViews.get(sidHex(1))!;
    expect(view().sync).toBe("live");
    const blocks = createSelectorBinding(client, (s) => selectSessionBlocks(s, sidHex(1)));
    const before = blocks.getSnapshot();
    daemon.stream(1, 1n, " world");
    expect(blocks.getSnapshot()).not.toBe(before);
    daemon.stream(1, 1n, " LOST", false);
    const subscribesBefore = kinds().filter((k) => k === P.Kind.SubscribeSession).length;
    daemon.stream(1, 1n, "!");
    await tick();
    expect(kinds().filter((k) => k === P.Kind.SubscribeSession).length).toBe(subscribesBefore + 1);
    expect(view().sync).toBe("live");
    expect(snap().counters.resyncs).toBe(1);
    const b = view().blocks[0]!.block;
    expect(b.kind === "markdown" && b.text).toBe("hello world LOST!");
    // ResyncRequired from the daemon triggers the same recovery.
    const resync = F.resync(1);
    loop.daemon.send(resync.kind, resync.payload);
    await tick();
    expect(snap().counters.resyncs).toBe(2);
    expect(view().sync).toBe("live");
  });
});

describe("client QoS", () => {
  test("on a congested link, CancelTurn (L0) overtakes a queued L3 upload and L1 prompt", async () => {
    const { client, loop, daemon } = rig();
    await client.connect();
    await tick();
    loop.buffered = 10 * 1024 * 1024; // congested: nothing may be written yet
    const data = new Uint8Array(20_000).map((_, i) => i & 0xff);
    const up = client.uploadBlob(data, "application/octet-stream", "x.bin");
    const prompt = client.sendPrompt(sid(1), "go");
    const cancel = client.cancelTurn(sid(1));
    await tick();
    expect(loop.daemon.received.filter((f) => P.MESSAGES.get(f.kind)!.mutating)).toHaveLength(0);
    loop.buffered = 0;
    client.flush();
    const order = daemon.commandLog.map((c) => c.cmdId);
    expect(order[0]).toBe(cancel);
    expect(order[1]).toBe(prompt);
    expect(order.slice(2)).toEqual([...up.cmdIds]);
    const chunks = loop.daemon.received.filter((f) => f.kind === P.Kind.BlobChunkCmd);
    expect(chunks).toHaveLength(5);
    for (const c of chunks) expect(c.payload.length).toBeLessThanOrEqual(P.BULK_MAX_PAYLOAD);
    const joined = new Uint8Array(chunks.reduce((n, c) => n + P.BlobChunkCmd.decode(c.lane, c.payload).data.length, 0));
    for (const c of chunks) {
      const m = P.BlobChunkCmd.decode(c.lane, c.payload);
      joined.set(m.data, Number(m.offset));
    }
    expect(bytesToHex(joined)).toBe(bytesToHex(data));
  });
});
