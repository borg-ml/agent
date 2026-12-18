import * as P from "@borg/client";
import { BorgEventType as E, bytesToHex, cachedBlockEntries, hexToBytes, Kind, Lane, TurnState } from "@borg/client";
import { describe, expect, test } from "bun:test";
import { statusBanner } from "../src/models/inbox.ts";
import { blockDisplay, cancelActiveTurn, checkpointAction, composerMode, submitComposer, threadModel, uploadAttachment, type BlockDisplay } from "../src/models/thread.ts";
import { configureAndCreateClient } from "../src/native/bridge.ts";
import { blockBytes, cachedSession, FakeJsi, frames, md, sid, sidHex, type BlockFill } from "./fixtures.ts";

const ALL: [string, BlockFill][] = [
  ["markdown", md("**hi**")],
  ["thinking", (b) => void b.initThinking().setText("hmm").setCollapsed(true).setHasDurationMs(true).setDurationMs(65_000)],
  ["toolCallCard", (b) => void b.initToolCallCard().setCallId("c1").setToolName("exec").setStatus(P.ToolStatus.failed).setSummary("ls").setOutputPreview("boom").setHasExitCode(true).setExitCode(2)],
  ["diffHunk", (b) => void b.initDiffHunk().setPath("src/a.ts").setOldStart(1).setOldLines(2).setNewStart(1).setNewLines(2).setUnified("@@ -1,2 +1,2 @@\n-old\n+new\n ctx\n")],
  ["imageRef", (b) => void b.initImageRef().setBlobId(new Uint8Array(32).fill(4)).setMime("image/png").setWidth(800).setHeight(400).setByteLen(2048n)],
  ["approvalCard", (b) => void b.initApprovalCard().setApprovalId(sid(6)).setTitle("Write file").setDetail("/etc/hosts").setRisk(P.RiskLevel.critical).setHasDecision(true).setDecision(P.ApprovalDecision.deny)],
  [
    "subagentTree",
    (b) => {
      const n = b.initSubagentTree().initNodes(2);
      n.get(0).setAgentId(sid(1)).setName("root").setState(TurnState.running);
      n.get(1).setAgentId(sid(2)).setParentId(sid(1)).setName("child").setState(TurnState.completed);
    },
  ],
  ["undoCheckpoint", (b) => void b.initUndoCheckpoint().setCheckpointId(sid(7)).setLabel("before edit").setCreatedAtMs(1000n).setFilesChanged(3).setCanRedo(true)],
  ["dictationStatus", (b) => void b.initDictationStatus().setState(P.DictationState.listening).setElapsedMs(1500).setPartialText("hel")],
  ["connectionHealth", (b) => void b.initConnectionHealth().setState(P.HealthState.degraded).setRttMs(250).setViaRelay(true)],
  ["extensionWidget", (b) => void b.initExtensionWidget().setExtensionId("ext.chart").setWidgetType("table").setVersion(2).setContentType("application/json").setPayload(new TextEncoder().encode('{"a":1}'))],
  ["systemNotice", (b) => void b.initSystemNotice().setLevel(P.NoticeLevel.warning).setText("Quota low").setCode("Q1")],
];

function displays(): BlockDisplay[] {
  return cachedBlockEntries(ALL.map(([, f], i) => ({ blockId: String(i + 1), seq: String(i + 1), blockCapnp: blockBytes(f) }))).map(blockDisplay);
}

describe("RenderBlock view-models", () => {
  test("all 12 kinds map to display models", () => {
    const d = displays();
    expect(d.map((x) => x.type)).toEqual(["markdown", "thinking", "tool", "diff", "image", "approval", "subagents", "checkpoint", "dictation", "health", "extension", "notice"]);
    expect(d[0]).toMatchObject({ text: "**hi**", streaming: false, key: "1" });
    expect(d[1]).toMatchObject({ collapsed: true, duration: "1m 05s" });
    expect(d[2]).toMatchObject({ toolName: "exec", statusLabel: "Failed", tone: "error", output: "boom", exitCode: 2 });
    expect(d[3]).toMatchObject({ header: "@@ -1,2 +1,2 @@", added: 1, removed: 1 });
    expect(d[3]!.type === "diff" && d[3]!.lines.map((l) => l.kind)).toEqual(["meta", "del", "add", "ctx"]);
    expect(d[4]).toMatchObject({ aspectRatio: 2, size: "800\u00d7400 \u00b7 2.0 KB", alt: "Image" });
    expect(d[5]).toMatchObject({ approvalId: sidHex(6), riskLabel: "Critical", tone: "error", decisionLabel: "Rejected" });
    expect(d[6]!.type === "subagents" && d[6]!.nodes.map((n) => [n.name, n.depth, n.stateLabel])).toEqual([
      ["root", 0, "Running"],
      ["child", 1, "Completed"],
    ]);
    expect(d[7]).toMatchObject({ checkpointId: sidHex(7), label: "before edit", filesChanged: 3, canRedo: true });
    expect(d[8]).toMatchObject({ stateLabel: "Listening", live: true, partialText: "hel", elapsed: "2s" });
    expect(d[9]).toMatchObject({ stateLabel: "Degraded", tone: "warn", rtt: "250 ms", viaRelay: true });
    expect(d[10]).toMatchObject({ extensionId: "ext.chart", textPreview: '{"a":1}', size: "7 B" });
    expect(d[11]).toMatchObject({ levelLabel: "Warning", tone: "warn", text: "Quota low", code: "Q1" });
  });

  test("maps goal notices to status-labelled goal cards", () => {
    const cases = [
      ["Goal active: Keep the session alive", "Active", "ok", "Keep the session alive"],
      ["Goal paused: Waiting for review", "Paused", "warn", "Waiting for review"],
      ["Goal blocked: Needs a host", "Blocked", "warn", "Needs a host"],
      ["Goal complete: Shipped", "Complete", "muted", "Shipped"],
      ["Goal cleared: Replaced", "Cleared", "muted", "Replaced"],
      ["Goal active without separator", "Active", "ok", "Goal active without separator"],
    ] as const;
    for (let i = 0; i < cases.length; i++) {
      const [text, statusLabel, tone, objective] = cases[i]!;
      const [entry] = cachedBlockEntries([
        {
          blockId: String(100 + i),
          seq: String(100 + i),
          blockCapnp: blockBytes((b) => void b.initSystemNotice().setLevel(P.NoticeLevel.info).setText(text).setCode("goal")),
        },
      ]);
      expect(blockDisplay(entry!)).toMatchObject({ type: "goal", statusLabel, tone, objective });
    }
  });

  test("formats plan, team, peer and error notices instead of raw JSON or internal codes", () => {
    const cases: readonly [string, string, string | undefined, string][] = [
      ["plan", '{"items":[{"content":"One","status":"completed"},{"content":"Two","status":"in_progress"}]}', "Plan", "[x] One\n[~] Two"],
      ["team_message", "[team message from root]\nHello team", "Team · root", "Hello team"],
      ["peer_message", "[peer message from participant:abc]\r\nHi peer", "Peer · participant:abc", "Hi peer"],
      ["turn_failed", "Provider failed", "Turn failed", "Provider failed"],
    ];
    for (let i = 0; i < cases.length; i++) {
      const [code, text, title, formatted] = cases[i]!;
      const [entry] = cachedBlockEntries([
        {
          blockId: String(200 + i),
          seq: String(200 + i),
          blockCapnp: blockBytes((b) => void b.initSystemNotice().setLevel(P.NoticeLevel.info).setText(text).setCode(code)),
        },
      ]);
      const display = blockDisplay(entry!);
      expect(display).toMatchObject({ type: "notice", title, text: formatted });
    }
  });

  test("unknown variants render a placeholder", () => {
    const d = blockDisplay({ blockId: 9n, seq: 9n, committed: false, block: { kind: "unknown", discriminant: 42 } });
    expect(d).toMatchObject({ type: "unknown", key: "9", streaming: true });
    expect(d.type === "unknown" && d.label).toContain("42");
  });
});

function session(state: number = TurnState.idle) {
  const jsi = new FakeJsi();
  jsi.sessions = [cachedSession(1, "Work", 1000, true, 2)];
  jsi.cache(1, 2, [md("a"), (b) => void b.initUndoCheckpoint().setCheckpointId(sid(7)).setLabel("cp").setCreatedAtMs(1n).setFilesChanged(1).setCanRedo(false)]);
  const client = configureAndCreateClient({}, jsi);
  jsi.goOnline();
  if (state !== TurnState.idle) jsi.frame(E.turnStateChanged, Kind.TurnStateChanged, frames.turn(1, 11n, state), { sessionIdHex: sidHex(1) });
  return { jsi, client, view: () => client.getSnapshot().sessionViews.get(sidHex(1)) };
}

describe("composer", () => {
  test("idle sends a prompt; an active turn is steered and cancellable on L0", () => {
    const idle = session();
    expect(composerMode(idle.view())).toEqual({ kind: "prompt", canCancel: false });
    expect(submitComposer(idle.client, sidHex(1), idle.view(), "  hi  ")!.action).toBe("sendPrompt");
    expect(P.SendPrompt.decode(Lane.l1Focused, idle.jsi.enqueued.at(-1)!.capnp).text).toBe("hi");
    expect(cancelActiveTurn(idle.client, sidHex(1), idle.view())).toBeUndefined();
    expect(submitComposer(idle.client, sidHex(1), idle.view(), "   ")).toBeUndefined();

    const busy = session(TurnState.running);
    expect(composerMode(busy.view())).toEqual({ kind: "steer", turnId: 11n, canCancel: true });
    const r = submitComposer(busy.client, sidHex(1), busy.view(), "use tabs")!;
    expect(r.action).toBe("steerTurn");
    const steer = busy.jsi.enqueued.at(-1)!;
    expect([steer.kind, steer.cmdId]).toEqual([Kind.SteerTurn, r.cmdId]);
    expect(P.SteerTurn.decode(Lane.l0Control, steer.capnp).turnId).toBe(11n);
    const cancelId = cancelActiveTurn(busy.client, sidHex(1), busy.view())!;
    const cancel = busy.jsi.enqueued.at(-1)!;
    expect([cancel.kind, cancel.cmdId, P.expectedLaneForKind(Kind.CancelTurn)]).toEqual([Kind.CancelTurn, cancelId, Lane.l0Control]);
    expect(P.CancelTurn.decode(Lane.l0Control, cancel.capnp).turnId).toBe(11n);

    busy.jsi.frame(E.turnStateChanged, Kind.TurnStateChanged, frames.turn(1, 11n, TurnState.cancelling), { sessionIdHex: sidHex(1) });
    expect(composerMode(busy.view())).toEqual({ kind: "steer", turnId: 11n, canCancel: false });
    busy.jsi.frame(E.turnStateChanged, Kind.TurnStateChanged, frames.turn(1, 11n, TurnState.cancelled), { sessionIdHex: sidHex(1) });
    expect(composerMode(busy.view()).kind).toBe("prompt");
  });

  test("undo/redo target the checkpoint; attachments upload on L3 and ride SendPrompt by sha256", () => {
    const { jsi, client, view } = session(TurnState.running);
    const t = threadModel(client.getSnapshot(), sidHex(1));
    expect(t.latestCheckpoint).toEqual({ checkpointId: sidHex(7), canRedo: false });
    checkpointAction(client, sidHex(1), t.latestCheckpoint!.checkpointId, "undo");
    expect(bytesToHex(P.UndoTo.decode(P.expectedLaneForKind(Kind.UndoTo)!, jsi.enqueued.at(-1)!.capnp).checkpointId)).toBe(sidHex(7));
    checkpointAction(client, sidHex(1), sidHex(7), "redo");
    expect(jsi.enqueued.at(-1)!.kind).toBe(Kind.RedoTo);

    const up = uploadAttachment(client, new Uint8Array(9000).fill(1), "image/jpeg", "p.jpg");
    expect(up.cmdIds).toHaveLength(5);
    expect(jsi.enqueued.slice(-5).map((e) => P.expectedLaneForKind(e.kind))).toEqual([3, 3, 3, 3, 3]);
    // With attachments the composer always sends a new prompt (SteerTurn has no attachments).
    const r = submitComposer(client, sidHex(1), view(), "see photo", [up.sha256])!;
    expect(r.action).toBe("sendPrompt");
    const sp = P.SendPrompt.decode(Lane.l1Focused, jsi.enqueued.at(-1)!.capnp);
    expect(bytesToHex(sp.attachments.data(0))).toBe(up.sha256);
    expect(hexToBytes(up.sha256)).toHaveLength(32);
  });

  test("offline prompts queue in the outbox, show in the thread and banner, and drain on CommandAck after reconnect", () => {
    const { jsi, client } = session();
    jsi.goOffline();
    const cmdId = submitComposer(client, sidHex(1), undefined, "while offline")!.cmdId;
    let snap = client.getSnapshot();
    expect(threadModel(snap, sidHex(1))).toMatchObject({ offline: true, pending: [{ cmdId, text: "while offline", status: "queued" }] });
    expect(statusBanner(snap, jsi.stats().outboxCount)).toMatchObject({ label: "Reconnecting", outbox: 1, outboxLabel: "1 queued" });

    jsi.goOnline();
    jsi.live(1, 2);
    snap = client.getSnapshot();
    expect(threadModel(snap, sidHex(1)).pending).toEqual([{ cmdId, text: "while offline", status: "sent" }]);
    expect(statusBanner(snap).outboxLabel).toBe("1 sending");

    jsi.stat = { ...jsi.stat, outboxCount: 0 };
    jsi.frame(E.commandAck, Kind.CommandAck, frames.ack(hexToBytes(cmdId), P.AckStatus.accepted, 3n), { cmdIdHex: cmdId });
    snap = client.getSnapshot();
    expect(threadModel(snap, sidHex(1)).pending).toEqual([]);
    expect(statusBanner(snap, jsi.stats().outboxCount)).toMatchObject({ label: "Connected", outbox: 0 });
    expect(snap.commandResults.get(cmdId)!.status).toBe("accepted");
  });
});
