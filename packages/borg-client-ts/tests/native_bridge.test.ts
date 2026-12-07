// Real ABI parity: NativeBorgClient on top of a real C11 BorgClient* (libborg_client.so via
// bun:ffi), talking real PQC 1-RTT + AEAD frames to an in-process borgd, across a restart that
// must cold-start from the SQLite WAL cache. Skipped when the library is not built
// (./native/build_all.sh dist) or BORG_SKIP_NATIVE=1.
import { describe, expect, test } from "bun:test";
import { BorgEventType as E, NativeBorgClient } from "../src/native_client.ts";
import * as P from "../src/proto.ts";
import { selectSessionBlocks } from "../src/store.ts";
import { bytesToHex, generateUuidV7 } from "../src/uuidv7.ts";
import { Daemon, FfiBridge, LIB, makeKeys } from "./native/ffi_engine.ts";

const have = Bun.spawnSync(["test", "-f", LIB]).exitCode === 0;

describe("NativeBorgClient over libborg_client.so", () => {
  test.skipIf(!have || process.env.BORG_SKIP_NATIVE === "1")(
    "cold-start cache, PQC loopback, snapshot, deltas, exact token echo, CommandAck, durable outbox, resume and resync",
    async () => {
      const dir = new TextDecoder().decode(Bun.spawnSync(["mktemp", "-d"]).stdout).trim();
      const db = `${dir}/client.db`;
      const keys = makeKeys();
      const sid = generateUuidV7();
      const s1 = bytesToHex(sid);
      const daemon = new Daemon(keys, sid);
      const texts = (c: NativeBorgClient) => selectSessionBlocks(c.getSnapshot(), s1).map((b) => (b.block.kind === "markdown" ? b.block.text : b.block.kind));
      try {
        // ---- first run: empty cache ----
        const b1 = new FfiBridge(keys, db, daemon);
        const c1 = new NativeBorgClient({ bridge: b1 });
        expect(c1.getSnapshot().sessions.size).toBe(0);
        c1.setRoute("direct_lan", true);
        await c1.connect();
        expect(c1.getSnapshot()).toMatchObject({ link: "online", route: "direct_lan" });
        expect(c1.getSnapshot().welcome).toMatchObject({ serverVersion: "borgd/ffi", daemonEpoch: 99n, heartbeatMs: 15000 });
        // The engine itself sent exactly one Hello: no JS handshake on top of the native one.
        expect(daemon.received.filter((f) => f.kind === P.Kind.Hello)).toHaveLength(1);

        daemon.blocks.set(1n, { seq: 1n, text: "hello" });
        daemon.blocks.set(2n, { seq: 2n, text: "world" });
        daemon.seq = 2n;
        daemon.summary("ffi session", 1000);
        b1.pump();
        c1.subscribeSession(s1); // uncached: SubscribeSession{wantSnapshot}
        expect(c1.getSnapshot().sessions.get(s1)!.title).toBe("ffi session");
        const sub1 = P.SubscribeSession.decode(0, daemon.received.filter((f) => f.kind === P.Kind.SubscribeSession).at(-1)!.payload);
        expect(sub1.wantSnapshot).toBeTrue();
        expect(texts(c1)).toEqual(["hello", "world"]);
        expect(c1.getSnapshot().sessionViews.get(s1)).toMatchObject({ sync: "live", lastSeq: 2n });

        daemon.append(2n, " again");
        daemon.commit(3n, "done", 7n);
        b1.pump();
        daemon.onPing = () => void (b1.skewMs += 30); // the probe Pong arrives 30 ms later
        c1.notifyNetworkChanged();
        expect(texts(c1)).toEqual(["hello", "world again", "done"]);
        expect(c1.getSnapshot().sessionViews.get(s1)!.blocks.at(-1)).toMatchObject({ blockId: 3n, seq: 4n, turnId: 7n, committed: true });
        expect(c1.getSnapshot().counters).toMatchObject({ deltasApplied: 2, snapshotsApplied: 1 });

        const approvalId = generateUuidV7();
        const token = new Uint8Array(256).map((_, i) => (i * 131 + 7) & 0xff);
        daemon.approval(approvalId, token);
        b1.pump();
        const aid = bytesToHex(approvalId);
        expect(b1.events.at(-1)).toMatchObject({ type: E.approvalRequested, approvalIdHex: aid, sessionIdHex: s1, turnId: "3", risk: P.RiskLevel.high });
        expect(bytesToHex(c1.getSnapshot().approvals.get(aid)!.confirmationToken)).toBe(bytesToHex(token));
        expect(c1.getSnapshot().rttMs).toBeGreaterThanOrEqual(30); // engine srtt, refreshed with the next event
        const approve = c1.approveAction(aid, P.ApprovalDecision.approveOnce);
        const sent = daemon.received.filter((f) => f.kind === P.Kind.ApproveAction).at(-1)!;
        expect(bytesToHex(P.ApproveAction.decode(0, sent.payload).confirmationToken)).toBe(bytesToHex(token));
        expect(b1.events.filter((e) => e.type === E.commandAck).at(-1)).toMatchObject({ cmdIdHex: approve, ackStatus: P.AckStatus.accepted });
        expect(c1.getSnapshot().commandResults.get(approve)!.status).toBe("accepted");
        expect(c1.getSnapshot().approvals.size).toBe(0);

        // A command the daemon never acks stays in the engine's durable SQLite outbox.
        daemon.holdAcks = true;
        const prompt = c1.sendPrompt(s1, "survive the restart");
        expect(c1.nativeStats().outboxCount).toBe(1);
        await c1.dispose();
        b1.free();

        // ---- second run: cold start from the SQLite WAL cache, before any network ----
        daemon.holdAcks = false;
        const b2 = new FfiBridge(keys, db, daemon);
        const t0 = performance.now();
        const c2 = new NativeBorgClient({ bridge: b2 });
        const hydrateMs = performance.now() - t0;
        expect(c2.getSnapshot().sessions.get(s1)!.title).toBe("ffi session");
        expect(texts(c2)).toEqual(["hello", "world again", "done"]);
        expect(c2.getSnapshot().sessionViews.get(s1)).toMatchObject({ subscribed: true, sync: "detached", lastSeq: 4n });
        expect(c2.nativeStats().outboxCount).toBe(1);
        expect(hydrateMs).toBeLessThan(50);

        const helloCount = daemon.received.filter((f) => f.kind === P.Kind.Hello).length;
        c2.setRoute("direct_lan", true);
        await c2.connect();
        expect(c2.online).toBeTrue();
        // Resumed LIVE from the cached seq without a snapshot; the outbox was replayed and acked.
        const sub2 = P.SubscribeSession.decode(0, daemon.received.filter((f) => f.kind === P.Kind.SubscribeSession).at(-1)!.payload);
        expect([sub2.wantSnapshot, sub2.fromSeq]).toEqual([false, 4n]);
        expect(daemon.received.filter((f) => f.kind === P.Kind.Hello).length).toBe(helloCount + 1);
        expect(c2.getSnapshot().sessionViews.get(s1)!.sync).toBe("live");
        expect(c2.getSnapshot().commandResults.get(prompt)!.status).toBe("accepted");
        expect(c2.nativeStats().outboxCount).toBe(0);

        daemon.append(3n, "!");
        b2.pump();
        expect(texts(c2)).toEqual(["hello", "world again", "done!"]);

        // Seq gap: the engine resyncs by itself and the view reloads the cache atomically.
        daemon.append(1n, " lost", false);
        daemon.append(2n, " later");
        b2.pump();
        const v = c2.getSnapshot().sessionViews.get(s1)!;
        expect(v).toMatchObject({ sync: "live", lastSeq: 7n });
        expect(texts(c2)).toEqual(["hello lost", "world again later", "done!"]);
        expect(c2.getSnapshot().counters.resyncs).toBe(1);
        expect(b2.events.some((e) => e.type === E.resyncRequired && e.sessionIdHex === s1)).toBeTrue();
        await c2.dispose();
        b2.free();
      } finally {
        Bun.spawnSync(["rm", "-rf", dir]);
      }
    },
    30000,
  );
});
