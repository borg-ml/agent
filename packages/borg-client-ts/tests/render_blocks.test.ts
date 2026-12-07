import { expect, test } from "bun:test";
import * as P from "../src/proto.ts";
import { BorgStore } from "../src/store.ts";
import type { RenderBlockView } from "../src/types.ts";
import { bytesToHex } from "../src/uuidv7.ts";
import { F, md, type BlockFill, sidHex } from "./helpers.ts";

const id16 = new Uint8Array(16).fill(0x11);
const id32 = new Uint8Array(32).fill(0x22);

const cases: [BlockFill, RenderBlockView][] = [
  [md("# hi"), { kind: "markdown", text: "# hi" }],
  [(b) => void b.initThinking().setText("hmm").setCollapsed(true).setHasDurationMs(true).setDurationMs(1200), { kind: "thinking", text: "hmm", collapsed: true, durationMs: 1200 }],
  [
    (b) =>
      void b
        .initToolCallCard()
        .setCallId("c1")
        .setToolName("exec")
        .setStatus(P.ToolStatus.running)
        .setSummary("ls")
        .setInputPreview("ls -la")
        .setHasExitCode(true)
        .setExitCode(-1),
    { kind: "toolCallCard", callId: "c1", toolName: "exec", status: P.ToolStatus.running, summary: "ls", inputPreview: "ls -la", exitCode: -1 },
  ],
  [
    (b) => void b.initDiffHunk().setPath("a.ts").setOldStart(1).setOldLines(2).setNewStart(1).setNewLines(3).setUnified("@@").setLanguage("ts"),
    { kind: "diffHunk", path: "a.ts", oldStart: 1, oldLines: 2, newStart: 1, newLines: 3, unified: "@@", language: "ts" },
  ],
  [
    (b) => void b.initImageRef().setBlobId(id32).setMime("image/png").setWidth(640).setHeight(480).setByteLen(12345n),
    { kind: "imageRef", blobId: bytesToHex(id32), mime: "image/png", width: 640, height: 480, byteLen: 12345 },
  ],
  [
    (b) =>
      void b
        .initApprovalCard()
        .setApprovalId(id16)
        .setTitle("t")
        .setDetail("d")
        .setRisk(P.RiskLevel.critical)
        .setHasDecision(true)
        .setDecision(P.ApprovalDecision.deny)
        .setHasExpiresAtMs(true)
        .setExpiresAtMs(99n),
    { kind: "approvalCard", approvalId: bytesToHex(id16), title: "t", detail: "d", risk: P.RiskLevel.critical, decision: P.ApprovalDecision.deny, expiresAtMs: 99 },
  ],
  [
    (b) => {
      const l = b.initSubagentTree().initNodes(2);
      l.get(0).setAgentId(id16).setName("root").setState(P.TurnState.running);
      l.get(1).setAgentId(new Uint8Array(16).fill(3)).setParentId(id16).setName("child").setState(P.TurnState.idle).setModel("m");
    },
    {
      kind: "subagentTree",
      nodes: [
        { agentId: bytesToHex(id16), name: "root", state: P.TurnState.running },
        { agentId: "03".repeat(16), parentId: bytesToHex(id16), name: "child", state: P.TurnState.idle, model: "m" },
      ],
    },
  ],
  [
    (b) => void b.initUndoCheckpoint().setCheckpointId(id16).setLabel("before edit").setCreatedAtMs(5n).setFilesChanged(3).setCanRedo(true),
    { kind: "undoCheckpoint", checkpointId: bytesToHex(id16), label: "before edit", createdAtMs: 5, filesChanged: 3, canRedo: true },
  ],
  [
    (b) => void b.initDictationStatus().setState(P.DictationState.listening).setElapsedMs(700).setPartialText("hel"),
    { kind: "dictationStatus", state: P.DictationState.listening, elapsedMs: 700, partialText: "hel" },
  ],
  [
    (b) => void b.initConnectionHealth().setState(P.HealthState.degraded).setRttMs(80).setViaRelay(true),
    { kind: "connectionHealth", state: P.HealthState.degraded, rttMs: 80, viaRelay: true },
  ],
  [
    (b) => void b.initExtensionWidget().setExtensionId("x").setWidgetType("chart").setVersion(2).setContentType("application/json").setPayload(new Uint8Array([1, 2])),
    { kind: "extensionWidget", extensionId: "x", widgetType: "chart", version: 2, contentType: "application/json", payload: new Uint8Array([1, 2]) },
  ],
  [
    (b) => void b.initSystemNotice().setLevel(P.NoticeLevel.warning).setText("careful").setCode("W1"),
    { kind: "systemNotice", level: P.NoticeLevel.warning, text: "careful", code: "W1" },
  ],
  // A variant from a newer daemon (discriminant 42) must decode as a placeholder, not fail.
  [(b) => void b._s.setU16(0, 42), { kind: "unknown", discriminant: 42 }],
];

test("all 12 RenderBlock variants and unknown discriminants map to views", () => {
  const store = new BorgStore();
  const feed = (f: { kind: number; lane: number; payload: Uint8Array }) => store.dispatch({ type: "frame", ...f, nowMs: 0 });
  feed(F.snapshotBegin(1, 1, 0));
  feed(F.snapshotEnd(1, 1, 0n));
  cases.forEach(([fill], i) => feed(F.commit(1, BigInt(i + 1), BigInt(i + 1), 7n, fill)));
  const blocks = store.getSnapshot().sessionViews.get(sidHex(1))!.blocks;
  expect(blocks).toHaveLength(13);
  expect(new Set(blocks.map((b) => b.block.kind)).size).toBe(13);
  cases.forEach(([, want], i) => {
    expect(blocks[i]!.block).toEqual(want);
    expect(blocks[i]!.committed).toBeTrue();
    expect(blocks[i]!.turnId).toBe(7n);
  });
});
