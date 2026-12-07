import { describe, expect, test } from "bun:test";
import * as P from "../src/proto.ts";
import { BorgStore, selectConnectionBadge, selectPendingApprovals, selectSessionBlocks, selectSortedSessions } from "../src/store.ts";
import { bytesToHex, generateUuidV7 } from "../src/uuidv7.ts";
import { F, type Frame, md, sidHex } from "./helpers.ts";

function setup() {
  const store = new BorgStore();
  const feed = (...fs: Frame[]) => {
    for (const f of fs) store.dispatch({ type: "frame", ...f, nowMs: 1000 });
  };
  const view = (n = 1) => store.getSnapshot().sessionViews.get(sidHex(n))!;
  const text = (n = 1) => view(n).blocks.map((b) => (b.block.kind === "markdown" ? b.block.text : b.block.kind));
  return { store, feed, view, text };
}

describe("snapshot + deltas", () => {
  test("snapshot applies atomically, then appendText / replace / setToolStatus / commit", () => {
    const { store, feed, view, text } = setup();
    store.dispatch({ type: "subscribe", sessionId: sidHex(1) });
    store.dispatch({ type: "snapshotRequested", sessionId: sidHex(1) });
    feed(F.snapshotBegin(1, 5, 2), F.snapshotChunk(1, 5, 0, 1n, 3n, md("hello")));
    // Not visible until SnapshotEnd.
    expect(view().blocks).toHaveLength(0);
    expect(view().sync).toBe("snapshot_sync");
    feed(F.snapshotChunk(1, 5, 1, 2n, 4n, md("world")), F.snapshotEnd(1, 5, 4n));
    expect(view().sync).toBe("live");
    expect(view().lastSeq).toBe(4n);
    expect(text()).toEqual(["hello", "world"]);

    feed(F.append(1, 2n, 5n, "!"), F.append(1, 3n, 6n, "new"));
    expect(text()).toEqual(["hello", "world!", "new"]);
    expect(view().blocks[2]!.committed).toBeFalse();

    feed(
      F.replace(1, 4n, 7n, (b) => void b.initToolCallCard().setCallId("c").setToolName("exec").setStatus(P.ToolStatus.running).setSummary("s")),
      F.toolStatus(1, 4n, 8n, P.ToolStatus.succeeded),
      F.append(1, 4n, 9n, "out"),
    );
    const card = view().blocks[3]!.block;
    expect(card.kind === "toolCallCard" && card.status === P.ToolStatus.succeeded && card.outputPreview === "out").toBeTrue();

    feed(F.commit(1, 3n, 10n, 2n, md("new, final")));
    expect(view().blocks[2]!).toEqual({ blockId: 3n, seq: 10n, committed: true, turnId: 2n, block: { kind: "markdown", text: "new, final" } });
    expect(store.getSnapshot().counters.deltasApplied).toBe(6);
  });

  test("a broken snapshot (missing chunk) is rejected and leaves blocks untouched", () => {
    const { feed, view, text } = setup();
    feed(F.snapshotBegin(1, 1, 1), F.snapshotChunk(1, 1, 0, 1n, 1n, md("a")), F.snapshotEnd(1, 1, 1n));
    feed(F.snapshotBegin(1, 2, 3), F.snapshotChunk(1, 2, 0, 1n, 1n, md("x")), F.snapshotEnd(1, 2, 9n));
    expect(view().sync).toBe("needs_resync");
    expect(text()).toEqual(["a"]);
  });

  test("seq gap -> needs_resync; deltas during snapshot_sync rejected; snapshot recovers to live", () => {
    const { store, feed, view, text } = setup();
    feed(F.snapshotBegin(1, 1, 1), F.snapshotChunk(1, 1, 0, 1n, 1n, md("a")), F.snapshotEnd(1, 1, 1n));
    feed(F.append(1, 1n, 2n, "b"));
    feed(F.append(1, 1n, 4n, "LOST-GAP"));
    expect(view().sync).toBe("needs_resync");
    expect(text()).toEqual(["ab"]);
    expect(store.getSnapshot().counters.resyncs).toBe(1);

    store.dispatch({ type: "snapshotRequested", sessionId: sidHex(1) });
    expect(view().sync).toBe("snapshot_sync");
    feed(F.append(1, 1n, 3n, "during-sync"));
    expect(store.getSnapshot().counters.deltasRejected).toBe(1);

    feed(F.snapshotBegin(1, 2, 1), F.snapshotChunk(1, 2, 0, 1n, 4n, md("abcd")), F.snapshotEnd(1, 2, 4n));
    expect(view().sync).toBe("live");
    feed(F.append(1, 1n, 4n, "stale"), F.append(1, 1n, 5n, "e"));
    expect(text()).toEqual(["abcde"]);
    expect(store.getSnapshot().counters.deltasStale).toBe(1);
  });

  test("ResyncRequired without a session marks every subscribed session", () => {
    const { store, feed, view } = setup();
    for (const n of [1, 2]) {
      store.dispatch({ type: "subscribe", sessionId: sidHex(n) });
      feed(F.snapshotBegin(n, 1, 0), F.snapshotEnd(n, 1, 0n));
    }
    feed(F.resync());
    expect(view(1).sync).toBe("needs_resync");
    expect(view(2).sync).toBe("needs_resync");
  });

  test("link loss detaches sessions and requeues sent commands", () => {
    const { store, feed, view } = setup();
    feed(F.snapshotBegin(1, 1, 0), F.snapshotEnd(1, 1, 0n));
    store.dispatch({ type: "link", link: "online" });
    store.dispatch({ type: "enqueue", entry: { cmdId: "aa", kind: 4, lane: 1, payload: new Uint8Array(8), status: "queued", enqueuedAtMs: 0 } });
    store.dispatch({ type: "markSent", cmdIds: ["aa"] });
    expect(store.getSnapshot().pendingOutbox[0]!.status).toBe("sent");
    store.dispatch({ type: "link", link: "backoff" });
    expect(view().sync).toBe("detached");
    expect(store.getSnapshot().pendingOutbox[0]!.status).toBe("queued");
  });
});

describe("structural sharing and selectors", () => {
  test("a streaming delta only replaces the touched session's objects", () => {
    const { store, feed } = setup();
    for (const n of [1, 2]) feed(F.snapshotBegin(n, 1, 1), F.snapshotChunk(n, 1, 0, 1n, 1n, md("x")), F.snapshotEnd(n, 1, 1n));
    feed(F.summary(1, "one", 10), F.summary(2, "two", 20));
    const before = store.getSnapshot();
    const sorted = selectSortedSessions(before);
    const blocks2 = selectSessionBlocks(before, sidHex(2));
    const firstBlock1 = selectSessionBlocks(before, sidHex(1))[0];
    let notified = 0;
    store.subscribe(() => notified++);
    feed(F.append(1, 2n, 2n, "streaming"));
    const after = store.getSnapshot();
    expect(notified).toBe(1);
    expect(after).not.toBe(before);
    expect(after.sessions).toBe(before.sessions);
    expect(selectSortedSessions(after)).toBe(sorted);
    expect(after.sessionViews.get(sidHex(2))).toBe(before.sessionViews.get(sidHex(2)));
    expect(selectSessionBlocks(after, sidHex(2))).toBe(blocks2);
    expect(selectSessionBlocks(after, sidHex(1))[0]).toBe(firstBlock1);
    expect(after.approvals).toBe(before.approvals);
    expect(selectSortedSessions(after).map((s) => s.title)).toEqual(["two", "one"]);
    // Older summaries never overwrite newer ones.
    feed(F.summary(2, "stale", 5));
    expect(store.getSnapshot().sessions.get(sidHex(2))!.title).toBe("two");
  });

  test("connection badge is identity-stable and reflects syncing", () => {
    const { store } = setup();
    const offline = selectConnectionBadge(store.getSnapshot());
    expect(offline.label).toBe("Offline");
    store.dispatch({ type: "link", link: "online" });
    store.dispatch({ type: "subscribe", sessionId: sidHex(1) });
    expect(selectConnectionBadge(store.getSnapshot()).label).toBe("Syncing");
    store.dispatch({ type: "link", link: "backoff" });
    store.dispatch({ type: "link", link: "disconnected" });
    expect(selectConnectionBadge(store.getSnapshot())).toBe(offline);
  });
});

describe("approvals and command acks", () => {
  test("ApprovalRequested keeps the exact token; accepted ack clears it, rejected keeps it", () => {
    const { store, feed } = setup();
    const approvalId = generateUuidV7();
    const token = new Uint8Array(200).map((_, i) => 255 - i);
    feed(F.approval(1, approvalId, token));
    const a = selectPendingApprovals(store.getSnapshot(), sidHex(1))[0]!;
    expect(bytesToHex(a.confirmationToken)).toBe(bytesToHex(token));
    expect(selectPendingApprovals(store.getSnapshot(), sidHex(2))).toHaveLength(0);

    const enqueue = (cmd: Uint8Array) =>
      store.dispatch({
        type: "enqueue",
        entry: { cmdId: bytesToHex(cmd), kind: P.Kind.ApproveAction, lane: 0, payload: new Uint8Array(8), status: "queued", enqueuedAtMs: 0, approvalId: a.approvalId },
      });
    const first = generateUuidV7();
    enqueue(first);
    expect(store.getSnapshot().approvals.get(a.approvalId)!.answeringCmdId).toBe(bytesToHex(first));
    feed(F.ack(first, P.AckStatus.rejected));
    expect(store.getSnapshot().approvals.get(a.approvalId)!.answeringCmdId).toBeUndefined();
    expect(store.getSnapshot().commandResults.get(bytesToHex(first))!.status).toBe("rejected");

    const second = generateUuidV7();
    enqueue(second);
    feed(F.ack(second, P.AckStatus.accepted, 42n));
    expect(store.getSnapshot().approvals.size).toBe(0);
    expect(store.getSnapshot().pendingOutbox).toHaveLength(0);
    expect(store.getSnapshot().commandResults.get(bytesToHex(second))).toEqual({
      cmdId: bytesToHex(second),
      kind: P.Kind.ApproveAction,
      status: "accepted",
      appliedSeq: 42n,
    });
  });

  test("BlobChunkEvt chunks reassemble out of order", () => {
    const { store, feed } = setup();
    const tid = generateUuidV7();
    const data = new Uint8Array(9000).map((_, i) => i % 251);
    const chunk = (off: number, len: number) => ({
      kind: P.Kind.BlobChunkEvt,
      lane: P.Lane.l3Bulk,
      payload: P.encodeMessage(P.BlobChunkEvtBuilder, P.Kind.BlobChunkEvt, (b) =>
        void b.setTransferId(tid).setOffset(BigInt(off)).setTotalLen(9000n).setData(data.subarray(off, off + len)),
      ),
    });
    feed(chunk(8000, 1000), chunk(0, 4000));
    expect(store.getSnapshot().blobs.get(bytesToHex(tid))!.data).toBeUndefined();
    feed(chunk(0, 4000), chunk(4000, 4000));
    const done = store.getSnapshot().blobs.get(bytesToHex(tid))!;
    expect(done.receivedLen).toBe(9000);
    expect(bytesToHex(done.data!)).toBe(bytesToHex(data));
  });
});
