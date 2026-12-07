import { BorgEventType as E, bytesToHex, generateUuidV7, Kind, TurnState } from "@borg/client";
import { describe, expect, test } from "bun:test";
import type { NativePushWake } from "../src/native/bridge.ts";
import { configureAndCreateClient } from "../src/native/bridge.ts";
import { compactTitle, deriveLiveActivity, syncNativeStatus, type LiveActivityState } from "../src/native/live_activity.ts";
import { openWake, syncPushWakeKeys, wakeAlert, wakeBlob, WakeKind, wakeRoute } from "../src/native/push_wake.ts";
import { cachedSession, FakeJsi, FakeOs, frames, md, PSK, sidHex } from "./fixtures.ts";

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
      activeSessions: 1,
      activeSession: { sessionId: sidHex(1), title: "Deploy fix pipeline for the ver\u2026", turnState: TurnState.running, turnLabel: "Running", subagents: 0 },
    });
    const json = JSON.stringify(la);
    for (const leak of [SECRET, "please use", "rm -rf", "5a5a5a"]) expect(json).not.toContain(leak);
    expect(compactTitle("short")).toBe("short");
  });

  test("OS widget / Live Activity calls follow the store, deduped, and end when the session finishes or the client goes away", () => {
    const jsi = new FakeJsi();
    jsi.sessions = [cachedSession(1, "Deploy", 3000, true, 1, TurnState.running), cachedSession(2, "Idle", 4000, false)];
    const client = configureAndCreateClient({}, jsi);
    const os = new FakeOs();
    let prev: LiveActivityState | undefined;
    const sync = () => {
      const next = deriveLiveActivity(client.getSnapshot());
      syncNativeStatus(os, prev, next);
      prev = next;
    };
    const unsubscribe = client.subscribe(sync);
    sync();
    expect(os.take()).toEqual([
      ["updateStatusWidget", "Deploy", TurnState.running, 1, 0],
      ["updateLiveActivity", sidHex(1), "Deploy", TurnState.running, 0, 0],
    ]);
    jsi.goOnline(4); // link / route / RTT changes are not widget or Live Activity fields
    sync();
    expect(os.take()).toEqual([]);

    jsi.frame(E.approvalRequested, Kind.ApprovalRequested, frames.approval(1, generateUuidV7(), new Uint8Array(64)), { sessionIdHex: sidHex(1) });
    jsi.frame(E.turnStateChanged, Kind.TurnStateChanged, frames.turn(1, 3n, TurnState.awaitingApproval), { sessionIdHex: sidHex(1) });
    expect(os.take()).toEqual([
      ["updateStatusWidget", "Deploy", TurnState.running, 1, 1],
      ["updateLiveActivity", sidHex(1), "Deploy", TurnState.running, 0, 1],
      ["updateStatusWidget", "Deploy", TurnState.awaitingApproval, 1, 1],
      ["updateLiveActivity", sidHex(1), "Deploy", TurnState.awaitingApproval, 0, 1],
    ]);

    jsi.frame(E.turnStateChanged, Kind.TurnStateChanged, frames.turn(1, 3n, TurnState.completed), { sessionIdHex: sidHex(1) });
    expect(os.take()).toEqual([
      ["updateStatusWidget", "", 0, 0, 1],
      ["endLiveActivity", sidHex(1)],
    ]);

    unsubscribe(); // unpair / unmount: the widget resets, an active Live Activity ends
    syncNativeStatus(os, prev, undefined);
    expect(os.take()).toEqual([["updateStatusWidget", "", 0, 0, 0]]);
    const active: LiveActivityState = {
      link: "online",
      outboxCount: 0,
      pendingApprovals: 0,
      unread: 0,
      activeSessions: 1,
      activeSession: { sessionId: sidHex(2), title: "Build", turnState: TurnState.running, turnLabel: "Running", subagents: 2 },
    };
    syncNativeStatus(os, active, undefined);
    expect(os.take()).toEqual([
      ["updateStatusWidget", "", 0, 0, 0],
      ["endLiveActivity", sidHex(2)],
    ]);
    syncNativeStatus(undefined, prev, undefined); // no OS module (Expo Go): no-op
  });

  test("pair hands the raw PSK (base64) + device id to background wake decryption; unpair clears them", async () => {
    const os = new FakeOs();
    await syncPushWakeKeys(os, { pskHex: bytesToHex(PSK), deviceIdHex: sidHex(3) });
    const [[, b64, device]] = os.take() as [[string, string, string]];
    expect([bytesToHex(Uint8Array.from(atob(b64), (c) => c.charCodeAt(0))), device]).toEqual([bytesToHex(PSK), sidHex(3)]);
    await syncPushWakeKeys(os, undefined);
    expect(os.take()).toEqual([["setPushWakeKeys", "", ""]]);
    os.keysResult = new Error("keychain locked");
    await syncPushWakeKeys(os, { pskHex: bytesToHex(PSK), deviceIdHex: sidHex(3) }); // best effort: never throws
    await syncPushWakeKeys(undefined, undefined);
  });
});
