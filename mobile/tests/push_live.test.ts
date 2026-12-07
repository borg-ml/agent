import { BorgEventType as E, generateUuidV7, Kind, TurnState } from "@borg/client";
import { describe, expect, test } from "bun:test";
import type { NativePushWake } from "../src/native/bridge.ts";
import { configureAndCreateClient } from "../src/native/bridge.ts";
import { compactTitle, deriveLiveActivity } from "../src/native/live_activity.ts";
import { openWake, wakeAlert, wakeBlob, WakeKind, wakeRoute } from "../src/native/push_wake.ts";
import { cachedSession, FakeJsi, frames, md, PSK, sidHex } from "./fixtures.ts";

const wake = (kind: number, sessionIdHex = sidHex(5), approvalId = "0"): NativePushWake => ({
  version: 1,
  kind,
  priority: 0,
  hostIdHex: sidHex(9),
  sessionIdHex,
  seq: "42",
  approvalId,
  createdMs: "1700000000000",
});

describe("push wake", () => {
  test("opens only envelopes sealed to this psk + device, then routes by kind", () => {
    const jsi = new FakeJsi();
    const device = sidHex(3);
    const blob = jsi.seal(PSK, device, wake(WakeKind.approvalNeeded, sidHex(5), "77"));
    expect(wakeBlob({ borgWake: blob })).toBe(blob);
    expect(wakeBlob({ borgWake: "not base64url!" })).toBeUndefined();
    expect(wakeBlob({ other: 1 })).toBeUndefined();
    const opened = openWake(jsi, PSK, device, blob);
    expect(wakeRoute(opened)).toBe(`/approvals?focus=${sidHex(5)}`);
    expect(() => openWake(jsi, new Uint8Array(32), device, blob)).toThrow();
    expect(() => openWake(jsi, PSK, sidHex(4), blob)).toThrow();

    expect(wakeRoute(wake(WakeKind.turnDone))).toBe(`/session/${sidHex(5)}`);
    expect(wakeRoute(wake(WakeKind.agentBlocked, ""))).toBe("/");
    expect(wakeRoute(wake(WakeKind.approvalNeeded, ""))).toBe("/approvals");
    expect(wakeRoute(wake(WakeKind.ping))).toBeUndefined();
    expect(wakeAlert(wake(WakeKind.ping))).toBeUndefined();
  });

  test("local alerts use fixed copy and the host label only", () => {
    for (const k of [WakeKind.approvalNeeded, WakeKind.turnDone, WakeKind.agentBlocked]) {
      const a = wakeAlert({ ...wake(k), priority: k === WakeKind.approvalNeeded ? 0 : 1 }, "studio")!;
      expect(a.body).toContain("studio");
      expect(a.timeSensitive).toBe(k === WakeKind.approvalNeeded);
      expect(JSON.stringify(a)).not.toContain(sidHex(9));
    }
  });
});

describe("live activity / widget snapshot", () => {
  test("is compact and never leaks prompts, block text, approval details or tokens", () => {
    const SECRET = "sk-live-TOPSECRET";
    const jsi = new FakeJsi();
    jsi.sessions = [cachedSession(1, "Deploy\nfix \u0007 pipeline for the very long project name", 3000, true, 1, TurnState.running), cachedSession(2, "Idle", 4000, false)];
    jsi.cache(1, 1, [md(`model output with ${SECRET}`)]);
    const client = configureAndCreateClient({}, jsi);
    client.sendPrompt(sidHex(1), `please use ${SECRET}`);
    jsi.goOnline(4);
    jsi.stat = { ...jsi.stat, srttMs: 37.6 };
    const token = new Uint8Array(64).fill(0x5a);
    jsi.frame(E.approvalRequested, Kind.ApprovalRequested, frames.approval(1, generateUuidV7(), token, { detail: `cat ${SECRET}` }), { sessionIdHex: sidHex(1) });

    const la = deriveLiveActivity(client.getSnapshot(), jsi.stats().outboxCount);
    expect(la).toEqual({
      link: "online",
      route: "thin_relay",
      srttMs: 38,
      outboxCount: 1,
      pendingApprovals: 1,
      unread: 0,
      activeSession: { sessionId: sidHex(1), title: "Deploy fix pipeline for the ver\u2026", turnState: TurnState.running, turnLabel: "Running" },
    });
    const json = JSON.stringify(la);
    for (const leak of [SECRET, "please use", "rm -rf", "5a5a5a"]) expect(json).not.toContain(leak);
    expect(compactTitle("short")).toBe("short");
  });
});
