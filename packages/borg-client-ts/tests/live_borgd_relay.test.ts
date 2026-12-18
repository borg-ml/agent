// Live wire E2E: the real borg-relay and borgd binaries (borg/build) with the mock Anthropic
// provider (tools/mock_providers/server.py). BorgClient + WebSocketTransport pair through the relay
// from a borg-pair://v2/ QR (pairing handshake, X-Borg-Pair-Ticket), create a session, stream a
// reply as RenderBlockDeltas, then come back on Day-2 from persisted credentials (flags = 0 handshake,
// DPoP admission) and replay a prompt queued while offline. Skipped when the binaries or python3 are
// missing, or BORG_SKIP_LIVE=1.
import { afterEach, describe, expect, test } from "bun:test";
import { BorgClient } from "../src/client.ts";
import { identityFromPrivate, serializeIdentityPrivate, type PairedHost } from "../src/pqc_tunnel.ts";
import * as P from "../src/proto.ts";
import { MemoryStorage } from "../src/storage.ts";
import { selectSessionBlocks } from "../src/store.ts";
import { tunnelFromPairingUri, WebSocketTransport } from "../src/transport.ts";
import { bytesToHex } from "../src/uuidv7.ts";

const repo = new URL("../../../", import.meta.url).pathname;
const BORGD = `${repo}borg/build/borgd`;
const RELAY = `${repo}borg/build/borg-relay`;
const MOCK = `${repo}tools/mock_providers/server.py`;
const exists = (p: string) => Bun.spawnSync(["test", "-e", p]).exitCode === 0;
const skip = process.env.BORG_SKIP_LIVE === "1" || ![BORGD, RELAY, MOCK].every(exists) || !Bun.which("python3");
const REPLY = "Hello from the Borg mock provider.";

const until = async (what: string, cond: () => boolean | Promise<boolean>, ms = 20000) => {
  const end = Date.now() + ms;
  while (!(await cond())) {
    if (Date.now() > end) throw new Error(`timed out waiting for ${what}`);
    await Bun.sleep(20);
  }
};

let cleanup: (() => void | Promise<void>)[] = [];
afterEach(async () => {
  for (const c of cleanup.splice(0).reverse()) await c();
});

/** Spawns a process with output in `<dir>/<name>.log` and returns that log reader. */
function spawn(dir: string, name: string, cmd: string[], env?: Record<string, string>): () => Promise<string> {
  const log = `${dir}/${name}.log`;
  const proc = Bun.spawn(cmd, { cwd: dir, stdin: "pipe", stdout: Bun.file(log), stderr: Bun.file(`${dir}/${name}.err`), ...(env ? { env } : {}) });
  cleanup.push(async () => {
    proc.kill();
    await proc.exited;
  });
  return async () => ((await Bun.file(log).exists()) ? Bun.file(log).text() : "");
}

describe("live borgd + borg-relay", () => {
  test.skipIf(skip)(
    "QR pairing through borg-relay, streamed reply, Day-2 DPoP reconnect replays an offline prompt",
    async () => {
      const dir = new TextDecoder().decode(Bun.spawnSync(["mktemp", "-d", "/tmp/borg-client-live-XXXXXX"]).stdout).trim();
      cleanup.push(() => void Bun.spawnSync(["rm", "-rf", dir]));
      Bun.spawnSync(["mkdir", "-p", `${dir}/ws`, `${dir}/home`, `${dir}/run`]);

      const mockLog = spawn(dir, "mock", ["python3", MOCK, "--port", "0", "--watch-stdin"]);
      let mockUrl = "";
      await until("mock provider", async () => !!(mockUrl = /"url":\s*"([^"]+)"/.exec(await mockLog())?.[1] ?? ""));
      const relayLog = spawn(dir, "relay", [RELAY, "--listen", "127.0.0.1:0", "--no-tls"]);
      let port = "";
      await until("borg-relay", async () => !!(port = /listening on port (\d+)/.exec(await relayLog())?.[1] ?? ""));
      const relay = `ws://127.0.0.1:${port}`;
      const sock = `${dir}/run/borgd.sock`;
      const home = `${dir}/home`;
      spawn(
        dir,
        "borgd",
        [BORGD, "start", "--data-dir", `${dir}/data`, "--config-dir", `${dir}/cfg`, "--socket", sock, "--relay", relay, "--provider", "claude", "--model", "mock-model", "--provider-base", mockUrl, "--workspace", `${dir}/ws`, "--no-local-provision"],
        { PATH: process.env.PATH ?? "/usr/bin:/bin", HOME: home, BORG_HOME: `${home}/.borg`, CLAUDE_CONFIG_DIR: `${home}/.claude`, XDG_RUNTIME_DIR: `${dir}/run`, ANTHROPIC_API_KEY: "sk-ant-api-test" },
      );
      const health = async () => (await fetch(`http://127.0.0.1:${port}/healthz`)).json() as Promise<{ hosts: number; clients: number }>;
      await until("borgd registered at the relay", async () => (await health()).hosts === 1);

      // ---- Day 1: scan the QR ----
      const paired = Bun.spawnSync([BORGD, "pair", "--socket", sock, "--json"]);
      const { uri } = JSON.parse(new TextDecoder().decode(paired.stdout)) as { uri: string };
      expect(uri.startsWith("borg-pair://v2/")).toBeTrue();
      const first = tunnelFromPairingUri(uri);
      expect(first.url).toBe(`${relay}/ws/client/${bytesToHex(first.info.hostId)}`);
      let saved: { identity: Uint8Array; psk: Uint8Array; hostId: Uint8Array; host: PairedHost } | undefined;
      const t1 = new WebSocketTransport({
        url: first.url!,
        hello: { platform: P.Platform.web, clientVersion: "live-e2e" },
        tunnel: { ...first.tunnel, onPaired: (host) => void (saved = { identity: serializeIdentityPrivate(first.tunnel.identity), psk: first.tunnel.psk.slice(), hostId: first.tunnel.hostId.slice(), host }) },
        backoffBaseMs: 50,
        backoffMaxMs: 200,
      });
      const storage = new MemoryStorage();
      const c1 = new BorgClient({ transport: t1, storage });
      cleanup.push(() => c1.dispose());
      await c1.connect();
      await until("paired and online", () => c1.online);
      expect(saved).toBeDefined();
      expect(c1.getSnapshot().welcome!.serverVersion).toMatch(/^borgd\//);
      expect(c1.getSnapshot().route).toBe("thin_relay");

      const listed = await c1.callControl("accounts.list", {});
      expect(listed.ok).toBeTrue();
      expect(((listed.result as { lanes?: unknown[] }).lanes ?? []).length).toBe(12);

      const create = c1.createSession(`${dir}/ws`, { title: "live e2e", provider: "claude", model: "mock-model" });
      await until("CreateSession ack", () => c1.getSnapshot().commandResults.get(create)?.resultId !== undefined);
      expect(c1.getSnapshot().commandResults.get(create)!.status).toBe("accepted");
      const sid = c1.getSnapshot().commandResults.get(create)!.resultId!;
      c1.subscribeSession(sid);
      const texts = (c: BorgClient) => selectSessionBlocks(c.getSnapshot(), sid).map((b) => (b.block.kind === "markdown" ? b.block.text : ""));
      c1.sendPrompt(sid, "say hello");
      await until("streamed reply", () => texts(c1).some((t) => t.includes(REPLY)));
      expect(c1.getSnapshot().counters.deltasApplied).toBeGreaterThan(0);
      const replies = texts(c1).filter((t) => t.includes(REPLY)).length;

      // ---- offline: the prompt waits in the persisted outbox ----
      c1.disconnect();
      const offline = c1.sendPrompt(sid, "queued while offline");
      expect(c1.getSnapshot().pendingOutbox.map((e) => e.cmdId)).toContain(offline);
      await c1.dispose();

      // ---- Day 2: cold start from persisted credentials, flags = 0 + DPoP ----
      const t2 = new WebSocketTransport({
        url: first.url!,
        hello: { platform: P.Platform.web, clientVersion: "live-e2e" },
        tunnel: { identity: identityFromPrivate(saved!.identity), psk: saved!.psk, hostId: saved!.hostId, pairedHost: saved!.host },
      });
      const c2 = new BorgClient({ transport: t2, storage });
      cleanup.push(() => c2.dispose());
      await c2.connect();
      await until("Day-2 online", () => c2.online);
      c2.subscribeSession(sid);
      await until("offline prompt acked", () => c2.getSnapshot().commandResults.get(offline)?.status === "accepted");
      expect(c2.getSnapshot().pendingOutbox).toHaveLength(0);
      await until("second reply", () => texts(c2).filter((t) => t.includes(REPLY)).length > replies);
      expect((await health()).clients).toBe(1);
    },
    90_000,
  );
});
