import { describe, expect, test } from "bun:test";
import type { BorgClientApi } from "../src/api.ts";
import { BorgClient } from "../src/client.ts";
import {
  BorgEventType as E,
  NativeBorgClient,
  NativeClientError,
  type BorgNativeBridge,
  type BorgNativeCachedBlock,
  type BorgNativeCachedSession,
  type BorgNativeEvent,
  type BorgNativeStats,
} from "../src/native_client.ts";
import * as P from "../src/proto.ts";
import { selectSessionBlocks, selectSortedSessions } from "../src/store.ts";
import { LoopbackTransport } from "../src/transport.ts";
import { bytesToHex, generateUuidV7, hexToBytes } from "../src/uuidv7.ts";
import { createSelectorBinding } from "../src/web_adapter.ts";
import { enc, F, md, sid, sidHex, type BlockFill, type Frame } from "./helpers.ts";

/** Standalone single-segment RenderBlock message, as borg_client_cached_blocks returns it. */
function blockBytes(fill: BlockFill): ArrayBuffer {
  const b = new P.Builder();
  fill(new P.RenderBlockBuilder(b.root(1, 1)));
  const out = b.bytes().slice(0, b.used);
  const dv = new DataView(out.buffer);
  dv.setUint32(0, 0, true);
  dv.setUint32(4, (b.used - 8) / 8, true);
  return out.buffer;
}

const buf = (f: Frame): ArrayBuffer => f.payload.slice().buffer;

function ev(type: number, over: Partial<BorgNativeEvent> = {}): BorgNativeEvent {
  return {
    type,
    linkGen: "1",
    seq: "0",
    blockId: "0",
    turnId: "0",
    expiresAtMs: 0,
    daemonEpoch: "0",
    state: 0,
    prevState: 0,
    route: 255,
    status: 0,
    kind: 0,
    lane: 0,
    risk: 0,
    ackStatus: 0,
    hasErrorCode: false,
    errorCode: 0,
    heartbeatMs: 0,
    initialCredit: 0,
    ...over,
  };
}

/** In-memory stand-in for the JSI module: records calls, serves a mutable cache. */
class FakeBridge implements BorgNativeBridge {
  sessions: BorgNativeCachedSession[] = [];
  blocks = new Map<string, { lastAppliedSeq: string; blocks: BorgNativeCachedBlock[] }>();
  listener: ((e: BorgNativeEvent) => void) | null = null;
  readonly calls: string[] = [];
  readonly enqueued: { kind: number; cmdId: string; capnp: Uint8Array }[] = [];
  readonly subscribes: [string, boolean, string][] = [];
  readonly snapshots: [string, string][] = [];
  requestRc = 0;
  commandRc = 0;
  outbox = 0;
  srtt = 0;
  cachedBlockReads = 0;

  start(): void {
    this.calls.push("start");
  }
  stop(): void {
    this.calls.push("stop");
  }
  notifyNetworkChange(): void {
    this.calls.push("network");
  }
  setRoute(route: number, enabled: boolean): number {
    this.calls.push(`route ${route} ${enabled}`);
    return 0;
  }
  enqueueCommand(kind: number, cmdId: string, capnp: ArrayBuffer): number {
    const mutating = P.MESSAGES.get(kind)!.mutating;
    const rc = mutating ? this.commandRc : this.requestRc;
    if (rc < 0) return rc;
    this.enqueued.push({ kind, cmdId, capnp: new Uint8Array(capnp) });
    if (mutating) this.outbox++;
    return 0;
  }
  subscribe(id: string, wantSnapshot: boolean, fromSeq: string): number {
    this.subscribes.push([id, wantSnapshot, fromSeq]);
    return 0;
  }
  unsubscribe(id: string): number {
    this.calls.push(`unsubscribe ${id}`);
    return 0;
  }
  requestSnapshot(id: string, fromSeq: string): number {
    this.snapshots.push([id, fromSeq]);
    return this.requestRc;
  }
  cachedSessions(): readonly BorgNativeCachedSession[] {
    return this.sessions;
  }
  cachedBlocks(id: string) {
    this.cachedBlockReads++;
    return this.blocks.get(id) ?? { lastAppliedSeq: "0", blocks: [] };
  }
  stats(): BorgNativeStats {
    return {
      framesTx: [0, 0, 0, 0],
      framesRx: [0, 0, 0, 0],
      bytesQueued: [0, 0, 0, 0],
      deltasApplied: 0,
      snapshotsApplied: 0,
      resyncs: 0,
      srttMs: this.srtt,
      outboxCount: this.outbox,
    };
  }
  setListener(l: ((e: BorgNativeEvent) => void) | null): void {
    this.listener = l;
  }
  emit(e: BorgNativeEvent): void {
    this.listener!(e);
  }
  cache(n: number, lastSeq: number, texts: string[]): void {
    this.blocks.set(sidHex(n), {
      lastAppliedSeq: String(lastSeq),
      blocks: texts.map((t, i) => ({ blockId: String(i + 1), seq: String(i + 1), blockCapnp: blockBytes(md(t)) })),
    });
  }
  /** Engine ONLINE + Welcome. */
  goOnline(): void {
    this.emit(ev(E.linkState, { state: 1, prevState: 0, route: 2 }));
    this.emit(ev(E.linkState, { state: 2, prevState: 1, route: 2 }));
    this.emit(ev(E.linkState, { state: 3, prevState: 2, route: 2 }));
    this.emit(ev(E.welcome, { kind: P.Kind.Welcome, capnp: buf(F.welcome()), heartbeatMs: 15000 }));
  }
}

function cachedSession(n: number, title: string, updatedAtMs: number, subscribed: boolean, lastSeq = 0): BorgNativeCachedSession {
  return {
    sessionIdHex: sidHex(n),
    summaryCapnp: buf(F.summary(n, title, updatedAtMs)),
    updatedAtMs,
    lastAppliedSeq: String(lastSeq),
    syncState: 0,
    subscribed,
    turnState: 0,
    unread: 0,
    pendingApprovals: 0,
    archived: false,
  };
}

const text = (c: NativeBorgClient, n: number): string[] =>
  selectSessionBlocks(c.getSnapshot(), sidHex(n)).map((b) => (b.block.kind === "markdown" ? b.block.text : b.block.kind));

function coldClient(): { bridge: FakeBridge; client: NativeBorgClient } {
  const bridge = new FakeBridge();
  bridge.sessions = [cachedSession(1, "subscribed", 2000, true, 2), cachedSession(2, "browsed", 1000, false)];
  bridge.cache(1, 2, ["hello", "world"]);
  return { bridge, client: new NativeBorgClient({ bridge }) };
}

describe("NativeBorgClient", () => {
  test("cold start renders the SQLite cache before any network, then resumes LIVE without a snapshot", async () => {
    const { bridge, client } = coldClient();
    const s = client.getSnapshot();
    expect(selectSortedSessions(s).map((x) => x.title)).toEqual(["subscribed", "browsed"]);
    expect(text(client, 1)).toEqual(["hello", "world"]);
    expect(s.sessionViews.get(sidHex(1))).toMatchObject({ subscribed: true, sync: "detached", lastSeq: 2n });
    expect(s.sessionViews.has(sidHex(2))).toBeFalse(); // unsubscribed sessions load lazily
    expect(bridge.calls).toEqual([]);

    await client.connect();
    expect(bridge.calls).toEqual(["start"]);
    bridge.emit(ev(E.linkState, { state: 1, prevState: 0, route: 2 }));
    bridge.emit(ev(E.linkState, { state: 2, prevState: 1, route: 2 }));
    bridge.emit(ev(E.linkState, { state: 3, prevState: 2, route: 2 }));
    expect(client.getSnapshot().link).toBe("handshaking"); // channel up, Welcome pending
    expect(client.online).toBeFalse();
    bridge.emit(ev(E.welcome, { kind: P.Kind.Welcome, capnp: buf(F.welcome()) }));
    expect(client.getSnapshot()).toMatchObject({ link: "online", route: "tailscale" });
    expect(client.getSnapshot().welcome!.serverVersion).toBe("test");

    const reads = bridge.cachedBlockReads;
    bridge.emit(ev(E.syncState, { sessionIdHex: sidHex(1), state: 2, prevState: 0, seq: "2" }));
    expect(client.getSnapshot().sessionViews.get(sidHex(1))!.sync).toBe("live");
    expect(bridge.cachedBlockReads).toBe(reads);

    // Engine link loss detaches; LIVE resumes again after the next Welcome.
    bridge.emit(ev(E.syncState, { sessionIdHex: sidHex(1), state: 0, prevState: 2, seq: "2" }));
    bridge.emit(ev(E.linkState, { state: 4, prevState: 3, route: 2 }));
    expect(client.getSnapshot().link).toBe("backoff");
    expect(client.getSnapshot().sessionViews.get(sidHex(1))!.sync).toBe("detached");
    await client.dispose();
    expect(bridge.calls.at(-1)).toBe("stop");
    expect(bridge.listener).toBe(null);
  });

  test("subscribe resumes from the cached seq, asks for a snapshot when uncached, and requestSnapshot passes the seq", () => {
    const { bridge, client } = coldClient();
    bridge.goOnline();
    bridge.cache(2, 7, ["cached two"]);
    client.subscribeSession(sidHex(2));
    expect(text(client, 2)).toEqual(["cached two"]); // rendered before the daemon answers
    client.subscribeSession(sid(3));
    expect(bridge.subscribes).toEqual([
      [sidHex(2), false, "7"],
      [sidHex(3), true, "0"],
    ]);
    bridge.emit(ev(E.syncState, { sessionIdHex: sidHex(2), state: 2, prevState: 0, seq: "7" }));
    client.subscribeSession(sidHex(2)); // already live: no second SubscribeSession
    expect(bridge.subscribes).toHaveLength(2);

    expect(client.requestSnapshot(sidHex(2))).toBeTrue();
    expect(bridge.snapshots).toEqual([[sidHex(2), "7"]]);
    bridge.requestRc = -2;
    expect(client.requestSnapshot(sidHex(2))).toBeFalse();

    client.unsubscribeSession(sidHex(2));
    expect(bridge.calls).toContain(`unsubscribe ${sidHex(2)}`);
    expect(client.getSnapshot().sessionViews.has(sidHex(2))).toBeFalse();
  });

  test("engine deltas, commits and an atomic snapshot reload from the cache", () => {
    const { bridge, client } = coldClient();
    bridge.goOnline();
    const s1 = sidHex(1);
    bridge.emit(ev(E.syncState, { sessionIdHex: s1, state: 2, prevState: 0, seq: "2" }));
    const blocks = createSelectorBinding(client, (s) => selectSessionBlocks(s, s1));
    const before = blocks.getSnapshot();

    bridge.emit(ev(E.renderBlockDelta, { sessionIdHex: s1, kind: P.Kind.RenderBlockDelta, seq: "3", blockId: "2", capnp: buf(F.append(1, 2n, 3n, "!")) }));
    expect(text(client, 1)).toEqual(["hello", "world!"]);
    expect(blocks.getSnapshot()).not.toBe(before);
    bridge.emit(ev(E.renderBlockCommit, { sessionIdHex: s1, kind: P.Kind.RenderBlockCommit, seq: "4", blockId: "3", turnId: "9", capnp: buf(F.commit(1, 3n, 4n, 9n, md("done"))) }));
    const committed = client.getSnapshot().sessionViews.get(s1)!.blocks.at(-1)!;
    expect(committed).toMatchObject({ blockId: 3n, seq: 4n, committed: true, turnId: 9n });
    expect(client.getSnapshot().sessionViews.get(s1)!.lastSeq).toBe(4n);

    // A delta this view cannot fold (tool status on markdown) re-reads the engine's cache.
    bridge.cache(1, 5, ["hello", "world!", "done", "from cache"]);
    bridge.emit(ev(E.renderBlockDelta, { sessionIdHex: s1, kind: P.Kind.RenderBlockDelta, seq: "5", blockId: "1", capnp: buf(F.toolStatus(1, 1n, 5n, 2)) }));
    expect(text(client, 1)).toEqual(["hello", "world!", "done", "from cache"]);

    // Explicit snapshot: live -> snapshot_sync -> live, blocks swapped in one store update.
    bridge.emit(ev(E.syncState, { sessionIdHex: s1, state: 1, prevState: 2, seq: "5" }));
    expect(client.getSnapshot().sessionViews.get(s1)!.sync).toBe("snapshot_sync");
    bridge.cache(1, 12, ["replaced"]);
    bridge.emit(ev(E.syncState, { sessionIdHex: s1, state: 2, prevState: 1, seq: "12" }));
    let notified = 0;
    const unsub = client.subscribe(() => notified++);
    bridge.emit(ev(E.snapshotApplied, { sessionIdHex: s1, seq: "12", blockId: "1" }));
    unsub();
    expect(notified).toBe(1);
    expect(text(client, 1)).toEqual(["replaced"]);
    expect(client.getSnapshot().sessionViews.get(s1)).toMatchObject({ sync: "live", lastSeq: 12n });
  });

  test("approvals echo the exact confirmationToken through enqueueCommand; CommandAck retires it; stats are reflected", () => {
    const { bridge, client } = coldClient();
    bridge.goOnline();
    const approvalId = generateUuidV7();
    const token = new Uint8Array(200).map((_, i) => (i * 97 + 3) & 0xff);
    const id = bytesToHex(approvalId);
    bridge.emit(ev(E.approvalRequested, { kind: P.Kind.ApprovalRequested, sessionIdHex: sidHex(1), approvalIdHex: id, capnp: buf(F.approval(1, approvalId, token)) }));
    expect(bytesToHex(client.getSnapshot().approvals.get(id)!.confirmationToken)).toBe(bytesToHex(token));

    const cmdId = client.approveAction(id, P.ApprovalDecision.approveSession, "ok");
    const sent = bridge.enqueued.at(-1)!;
    expect([sent.kind, sent.cmdId]).toEqual([P.Kind.ApproveAction, cmdId]);
    const msg = P.ApproveAction.decode(P.Lane.l0Control, sent.capnp);
    expect(bytesToHex(msg.clientCmdId)).toBe(cmdId);
    expect(bytesToHex(msg.confirmationToken)).toBe(bytesToHex(token));
    expect(client.getSnapshot().approvals.get(id)!.answeringCmdId).toBe(cmdId);
    expect(client.getSnapshot().pendingOutbox.map((e) => [e.cmdId, e.status])).toEqual([[cmdId, "sent"]]);
    expect(client.nativeStats().outboxCount).toBe(1);

    bridge.outbox = 0;
    bridge.srtt = 42;
    const ack = F.ack(hexToBytes(cmdId), P.AckStatus.accepted, 17n);
    bridge.emit(ev(E.commandAck, { kind: P.Kind.CommandAck, cmdIdHex: cmdId, ackStatus: 0, seq: "17", capnp: buf(ack) }));
    const s = client.getSnapshot();
    expect(s.approvals.size).toBe(0);
    expect(s.pendingOutbox).toHaveLength(0);
    expect(s.commandResults.get(cmdId)).toEqual({ cmdId, kind: P.Kind.ApproveAction, status: "accepted", appliedSeq: 17n });
    expect(s.rttMs).toBe(42);
  });

  test("callControl resolves the matching reply blob and reports daemon rejection", async () => {
    const { bridge, client } = coldClient();
    await client.connect();
    bridge.goOnline();
    const pending = client.callControl("accounts.list", { compare: true }, { timeoutMs: 2000 });
    const sent = bridge.enqueued[bridge.enqueued.length - 1]!;
    expect(sent.kind).toBe(P.Kind.InvokeExtension);
    expect(sent.cmdId).not.toBe("");
    const reply = new TextEncoder().encode(JSON.stringify({ ok: true, result: { lanes: [], custom_providers: [] } }));
    const chunk = P.encodeMessage(P.BlobChunkEvtBuilder, P.Kind.BlobChunkEvt, (b) =>
      void b
        .setTransferId(hexToBytes(sent.cmdId))
        .setOffset(0n)
        .setTotalLen(BigInt(reply.length))
        .setData(reply),
    );
    bridge.emit(ev(E.blobChunk, { kind: P.Kind.BlobChunkEvt, capnp: chunk.slice().buffer }));
    const result = await pending;
    expect(result.ok).toBeTrue();
    expect(result.result).toEqual({ lanes: [], custom_providers: [] });

    const refused = client.callControl("accounts.switch", { lane: "opencode", account: "missing" }, { timeoutMs: 2000 });
    const second = bridge.enqueued[bridge.enqueued.length - 1]!;
    expect(second.cmdId).not.toBe(sent.cmdId);
    const ack = F.ack(hexToBytes(second.cmdId), P.AckStatus.rejected, 0n);
    bridge.emit(ev(E.commandAck, { kind: P.Kind.CommandAck, cmdIdHex: second.cmdId, ackStatus: 2, capnp: ack.payload.slice().buffer }));
    expect(await refused).toEqual({ ok: false, error: "borgd rejected the request" });
  });

  test("every command reaches enqueueCommand once, as validated Cap'n Proto; offline requests return false", () => {
    const { bridge, client } = coldClient();
    const s1 = sidHex(1);
    // Offline: mutating commands still enter the engine's durable outbox, as "queued".
    const prompt = client.sendPrompt(s1, "hi");
    expect(client.getSnapshot().pendingOutbox[0]!.status).toBe("queued");
    bridge.requestRc = -2;
    expect(client.listSessions()).toBeFalse();
    expect(client.searchSessions("x")).toBeUndefined();
    bridge.goOnline();
    expect(client.getSnapshot().pendingOutbox[0]!.status).toBe("sent");
    bridge.requestRc = 0;
    const cmds = [
      prompt,
      client.steerTurn(s1, 3n, "steer"),
      client.cancelTurn(s1),
      client.answerQuestion(s1, generateUuidV7(), "yes", 1),
      client.provideSecret(s1, generateUuidV7(), "hunter2", true),
      client.undoTo(s1, generateUuidV7()),
      client.redoTo(s1, generateUuidV7()),
      client.forkSession(s1, { title: "fork" }),
      client.spawnSubagent(s1, "t", "p"),
      client.controlGoal(s1, 1, "goal"),
      client.updatePlan(s1, 2n, [{ content: "a", status: 0 }]),
      client.createSession("/tmp"),
      client.configureSession(s1, { archived: true }),
      client.registerPushToken(1, "tok", "app"),
      client.transcribeAudio(new Uint8Array(32).fill(1), "audio/ogg"),
      client.captureInject(s1, 1, { text: "t" }),
      client.invokeExtension("ext", "go", new Uint8Array([1])),
      ...client.uploadBlob(new Uint8Array(5000), "application/octet-stream").cmdIds,
    ];
    expect(client.listSessions()).toBeTrue();
    expect(client.searchSessions("x")).toBeDefined();
    expect(client.focusSession(s1)).toBeTrue();
    const mutating = bridge.enqueued.filter((e) => e.cmdId !== "");
    expect(mutating.map((e) => e.cmdId)).toEqual(cmds);
    for (const e of bridge.enqueued) {
      const m = P.decodeFrame(e.kind, P.MESSAGES.get(e.kind)!.lane, e.capnp);
      if (e.cmdId) expect(bytesToHex(m.root().data_(0))).toBe(e.cmdId);
      expect(P.MESSAGES.get(e.kind)!.mutating).toBe(e.cmdId !== "");
    }
    expect(bridge.enqueued.filter((e) => e.cmdId === "").map((e) => e.kind)).toEqual([P.Kind.ListSessions, P.Kind.SearchSessions, P.Kind.FocusSession]);
    bridge.commandRc = -10;
    const pending = client.getSnapshot().pendingOutbox.length;
    expect(() => client.sendPrompt(s1, "x")).toThrow(NativeClientError);
    expect(client.getSnapshot().pendingOutbox).toHaveLength(pending);
  });

  test("daemon events map onto the same store views as the web client", () => {
    const { bridge, client } = coldClient();
    bridge.goOnline();
    const s1 = sidHex(1);
    const send = (type: number, kind: number, payload: Uint8Array, over: Partial<BorgNativeEvent> = {}) =>
      bridge.emit(ev(type, { kind, capnp: payload.slice().buffer, ...over }));
    send(E.turnStateChanged, P.Kind.TurnStateChanged, enc(P.TurnStateChangedBuilder, P.Kind.TurnStateChanged, (b) => void b.setSessionId(sid(1)).setTurnId(5n).setState(P.TurnState.running)), { sessionIdHex: s1 });
    send(
      E.subagentTreeDelta,
      P.Kind.SubagentTreeDelta,
      enc(P.SubagentTreeDeltaBuilder, P.Kind.SubagentTreeDelta, (b) => {
        b.setSessionId(sid(1));
        b.initUpserts(1).get(0).setAgentId(sid(8)).setName("child").setState(1);
      }),
      { sessionIdHex: s1 },
    );
    send(E.sessionSummary, P.Kind.SessionSummary, F.summary(1, "renamed", 3000).payload, { sessionIdHex: s1 });
    const req = generateUuidV7();
    send(
      E.searchResults,
      P.Kind.SearchResults,
      enc(P.SearchResultsBuilder, P.Kind.SearchResults, (b) => {
        b.setRequestId(req).setTotal(1);
        b.initHits(1).get(0).setSessionId(sid(1)).setTitle("t").setSnippet("s").setScore(1);
      }),
    );
    const tcmd = generateUuidV7();
    send(E.transcriptResult, P.Kind.TranscriptResult, enc(P.TranscriptResultBuilder, P.Kind.TranscriptResult, (b) => void b.setClientCmdId(tcmd).setText("spoken").setIsFinal(true)));
    send(E.pushWake, P.Kind.PushWakeEvent, enc(P.PushWakeEventBuilder, P.Kind.PushWakeEvent, (b) => void b.setReason(1).setBadge(2).setSessionId(sid(1))), { sessionIdHex: s1 });
    send(E.protocolError, P.Kind.ProtocolError, enc(P.ProtocolErrorBuilder, P.Kind.ProtocolError, (b) => void b.setCode(P.ErrorCode.unauthorized).setFatal(false).setMessage("nope")), { hasErrorCode: true, errorCode: P.ErrorCode.unauthorized });
    const s = client.getSnapshot();
    const v = s.sessionViews.get(s1)!;
    expect([v.turnId, v.turnState]).toEqual([5n, P.TurnState.running]);
    expect(v.subagents.map((n) => n.name)).toEqual(["child"]);
    expect(s.sessions.get(s1)!.title).toBe("renamed");
    expect(s.searches.get(bytesToHex(req))!.hits[0]!.title).toBe("t");
    expect(s.transcripts.get(bytesToHex(tcmd))!.text).toBe("spoken");
    expect(s.lastPushWake).toMatchObject({ reason: 1, badge: 2, sessionId: s1 });
    expect(s.lastProtocolError).toMatchObject({ code: P.ErrorCode.unauthorized, message: "nope" });

    // A local violation (no capnp) is still surfaced.
    bridge.emit(ev(E.protocolError, { status: -8, kind: P.Kind.RenderBlockDelta, lane: 2 }));
    expect(client.getSnapshot().lastProtocolError).toMatchObject({ code: -8, fatal: true, offendingKind: P.Kind.RenderBlockDelta });
    bridge.emit(ev(E.deltaRejected, { sessionIdHex: sidHex(3), seq: "1", state: 0 }));
    expect(client.getSnapshot().counters.deltasRejected).toBe(1);
  });

  test("BorgClient and NativeBorgClient share one API for React bindings", () => {
    const clients: BorgClientApi[] = [new BorgClient({ transport: new LoopbackTransport() }), coldClient().client];
    for (const c of clients) {
      const b = createSelectorBinding(c, selectSortedSessions);
      expect(b.getSnapshot()).toBe(b.getSnapshot());
      expect(c.online).toBeFalse();
    }
  });
});
