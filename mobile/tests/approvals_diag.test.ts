import * as P from "@borg/client";
import { BorgEventType as E, bytesToHex, generateUuidV7, hexToBytes, Kind, Lane } from "@borg/client";
import { describe, expect, test } from "bun:test";
import { answerApproval, approvalQueue, ApprovalUnavailableError, formatCountdown } from "../src/models/approvals.ts";
import { diagnosticsModel, laneRows, reconnect, resyncAll, toggleRoute } from "../src/models/diagnostics.ts";
import { inboxCounts } from "../src/models/inbox.ts";
import { configureAndCreateClient } from "../src/native/bridge.ts";
import { cachedSession, FakeJsi, frames, md, sidHex } from "./fixtures.ts";

const NOW = 1_800_000_000_000;

function online() {
  const jsi = new FakeJsi();
  jsi.sessions = [cachedSession(1, "Alpha", 1000, true, 1), cachedSession(2, "Beta", 900, true, 1)];
  jsi.cache(1, 1, [md("x")]);
  const client = configureAndCreateClient({}, jsi);
  jsi.goOnline();
  const request = (s: number, token: Uint8Array, opts: Parameters<typeof frames.approval>[3] = {}) => {
    const id = generateUuidV7();
    jsi.frame(E.approvalRequested, Kind.ApprovalRequested, frames.approval(s, id, token, opts), { sessionIdHex: sidHex(s), approvalIdHex: bytesToHex(id) });
    return bytesToHex(id);
  };
  return { jsi, client, request };
}

describe("approvals", () => {
  test("queue: live by soonest expiry then risk, expired last, with countdowns", () => {
    const { client, request } = online();
    const t = new Uint8Array(16).fill(1);
    const late = request(1, t, { expiresAtMs: NOW + 600_000, risk: P.RiskLevel.critical });
    const soonLow = request(2, t, { expiresAtMs: NOW + 60_000, risk: P.RiskLevel.low });
    const soonHigh = request(1, t, { expiresAtMs: NOW + 60_000, risk: P.RiskLevel.high });
    const gone = request(2, t, { expiresAtMs: NOW - 1 });
    const q = approvalQueue(client.getSnapshot(), NOW);
    expect(q.map((a) => a.approvalId)).toEqual([soonHigh, soonLow, late, gone]);
    expect(q[0]).toMatchObject({ sessionTitle: "Alpha", riskLabel: "High", tone: "warn", countdown: "1m 00s left", expired: false });
    expect(q[3]).toMatchObject({ expired: true, countdown: "expired", sessionTitle: "Beta" });
    expect(formatCountdown(0, NOW)).toBe("no expiry");
    expect(inboxCounts(client.getSnapshot()).pendingApprovals).toBe(4);
  });

  test("truncated approval fields stay visible but cannot be answered", () => {
    const { client, request } = online();
    const token = new Uint8Array(48).fill(3);
    const id = request(1, token, { detail: "d".repeat(7997) });
    const q = approvalQueue(client.getSnapshot(), NOW);
    expect(q[0]!.approvalId).toBe(id);
    expect(q[0]!.blocked).toContain("truncated");
    expect(() => answerApproval(client, id, "approve", NOW)).toThrow(/truncated/);
  });

  test("echoes the exact 256-byte confirmationToken; refuses double, expired and unknown answers", () => {
    const { jsi, client, request } = online();
    const token = new Uint8Array(256).map((_, i) => (i * 151 + 7) & 0xff);
    const id = request(1, token, { expiresAtMs: NOW + 60_000 });
    const cmdId = answerApproval(client, id, "always", NOW, "fine");
    const sent = jsi.enqueued.at(-1)!;
    expect([sent.kind, sent.cmdId]).toEqual([Kind.ApproveAction, cmdId]);
    const msg = P.ApproveAction.decode(Lane.l0Control, sent.capnp);
    expect(msg.confirmationToken).toHaveLength(256);
    expect(bytesToHex(msg.confirmationToken)).toBe(bytesToHex(token));
    expect([bytesToHex(msg.approvalId), bytesToHex(msg.sessionId), msg.decision, msg.note]).toEqual([id, sidHex(1), P.ApprovalDecision.approveSession, "fine"]);
    expect(approvalQueue(client.getSnapshot(), NOW)[0]!.answering).toBeTrue();
    expect(() => answerApproval(client, id, "approve", NOW)).toThrow(ApprovalUnavailableError);

    jsi.frame(E.commandAck, Kind.CommandAck, frames.ack(hexToBytes(cmdId), P.AckStatus.accepted, 5n), { cmdIdHex: cmdId });
    expect(client.getSnapshot().approvals.size).toBe(0);
    expect(() => answerApproval(client, id, "approve", NOW)).toThrow(ApprovalUnavailableError);

    const old = request(2, token, { expiresAtMs: NOW - 5 });
    expect(() => answerApproval(client, old, "approve", NOW)).toThrow(ApprovalUnavailableError);
    const rej = request(2, token, { expiresAtMs: NOW + 5000 });
    answerApproval(client, rej, "reject", NOW);
    expect(P.ApproveAction.decode(Lane.l0Control, jsi.enqueued.at(-1)!.capnp).decision).toBe(P.ApprovalDecision.deny);
  });
});

describe("diagnostics", () => {
  test("4-lane QoS breakdown, SRTT, counters and outbox", () => {
    const { jsi, client } = online();
    client.sendPrompt(sidHex(1), "x");
    jsi.stat = { framesTx: [10, 20, 0, 10], framesRx: [10, 30, 20, 0], bytesQueued: [0, 2048, 0, 5_000_000], deltasApplied: 7, snapshotsApplied: 2, resyncs: 1, srttMs: 41.4, outboxCount: 1 };
    const m = diagnosticsModel(client.getSnapshot(), jsi.stats(), new Set(["ssh_tunnel"]), NOW);
    expect(m.lanes.map((l) => [l.name, l.framesTx, l.framesRx, l.queued, l.share])).toEqual([
      ["L0_CONTROL", 10, 10, "0 B", 0.2],
      ["L1_INTERACTIVE", 20, 30, "2.0 KB", 0.5],
      ["L2_STATE", 0, 20, "0 B", 0.2],
      ["L3_BULK", 10, 0, "4.8 MB", 0.1],
    ]);
    expect(m).toMatchObject({ link: "online", route: "LAN", srtt: "41 ms", engineOutbox: 1 });
    expect(m.routes.map((r) => [r.route, r.enabled, r.active])).toEqual([
      ["direct_lan", true, true],
      ["tailscale", true, false],
      ["ssh_tunnel", false, false],
      ["thin_relay", true, false],
    ]);
    expect(m.outbox.map((o) => [o.kind, o.lane, o.status])).toEqual([["SendPrompt", "L1_INTERACTIVE", "sent"]]);
    expect(m.counters.slice(0, 3).map((c) => c.value)).toEqual([2, 7, 1]);
    expect(laneRows(undefined).every((l) => l.share === 0)).toBeTrue();
  });

  test("route toggles, reconnect, network change and resync reach the engine", async () => {
    const { jsi, client } = online();
    let disabled = toggleRoute(client, new Set(), "thin_relay", false);
    expect([...disabled]).toEqual(["thin_relay"]);
    disabled = toggleRoute(client, disabled, "thin_relay", true);
    expect(disabled.size).toBe(0);
    expect(jsi.routes).toEqual([
      [4, false],
      [4, true],
    ]);
    jsi.log.length = 0;
    await reconnect(client);
    client.notifyNetworkChanged();
    expect(jsi.log).toEqual(["stop", "start", "network"]);
    expect(resyncAll(client)).toBe(2);
    expect(jsi.snapshots.map(([id]) => id).sort()).toEqual([sidHex(1), sidHex(2)]);
  });
});
