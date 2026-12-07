// Real loopback WebSocket server (Bun.serve) <-> WebSocketTransport <-> BorgClient.
import { afterEach, expect, test } from "bun:test";
import { slh_dsa_shake_128f } from "@noble/post-quantum/slh-dsa.js";
import { BorgClient } from "../src/client.ts";
import {
  generateIdentity,
  handshakeUnit,
  JtiCache,
  pairRelayTicket,
  peekClientHello,
  serializeIdentityPublic,
  ServerHandshake,
  UnitReader,
  verifyDpop,
  type AeadChannel,
  type Identity,
  type PairedHost,
} from "../src/pqc_tunnel.ts";
import * as P from "../src/proto.ts";
import { packEnvelope, unpackEnvelope } from "../src/proto.ts";
import { sha256 } from "../src/sha256.ts";
import { relayClientUrl, WebSocketTransport } from "../src/transport.ts";
import { bytesToHex } from "../src/uuidv7.ts";
import { FakeDaemon, F, sid, sidHex, type Frame } from "./helpers.ts";

interface Conn {
  ws: BunServerWebSocket;
  seq: bigint;
  rx: bigint;
}

function startDaemon() {
  const conns: Conn[] = [];
  const authHeaders: (string | null)[] = [];
  const received: number[] = [];
  let current: Conn | undefined;
  const sendTo = (c: Conn, f: Frame) => c.ws.send(packEnvelope({ kind: f.kind, payload: f.payload, seq: c.seq++ }));
  const daemon = new FakeDaemon((f) => {
    if (current) sendTo(current, f);
  });
  const server = Bun.serve({
    port: 0,
    hostname: "127.0.0.1",
    fetch(req, srv) {
      authHeaders.push(req.headers.get("authorization"));
      return srv.upgrade(req, { data: {} }) ? undefined : new Response("no", { status: 400 });
    },
    websocket: {
      open(ws) {
        current = { ws, seq: 0n, rx: 0n };
        conns.push(current);
      },
      message(ws, msg) {
        const c = conns.find((x) => x.ws === ws)!;
        const env = unpackEnvelope(msg as Uint8Array);
        if (env.header.seq !== c.rx++) throw new Error("client seq gap");
        received.push(env.header.kind);
        if (env.header.kind === P.Kind.Hello) {
          const h = P.Hello.decode(env.header.lane, env.payload);
          if (h.protoMin > 2 || h.protoMax < 2) throw new Error("bad hello");
          sendTo(c, F.welcome());
          return;
        }
        daemon.handle({ kind: env.header.kind, lane: env.header.lane, payload: env.payload });
      },
    },
  });
  return { server, daemon, conns, authHeaders, received, url: `ws://127.0.0.1:${server.port}/v2` };
}

const until = async (cond: () => boolean, ms = 3000) => {
  const end = Date.now() + ms;
  while (!cond()) {
    if (Date.now() > end) throw new Error("timed out");
    await Bun.sleep(5);
  }
};

let cleanup: (() => void)[] = [];
afterEach(() => {
  for (const c of cleanup.splice(0)) c();
});

test("end-to-end over a real WebSocket: stream, mid-stream disconnect, backoff reconnect, snapshot recovery, outbox replay", async () => {
  const d = startDaemon();
  let token = 0;
  const transport = new WebSocketTransport({
    url: d.url,
    hello: { platform: P.Platform.web, clientVersion: "test" },
    auth: () => ({ headers: { authorization: `DPoP token-${++token}` } }),
    backoffBaseMs: 20,
    backoffMaxMs: 50,
    random: () => 0.5,
  });
  const client = new BorgClient({ transport });
  cleanup.push(() => void client.dispose(), () => d.server.stop(true));
  const links: string[] = [];
  transport.onStateChange((i) => links.push(i.state));
  const view = () => client.getSnapshot().sessionViews.get(sidHex(1));
  const text = () => {
    const b = view()?.blocks[0]?.block;
    return b?.kind === "markdown" ? b.text : undefined;
  };

  d.daemon.stream(1, 1n, "Hello");
  await client.connect();
  await until(() => client.getSnapshot().link === "online");
  expect(client.getSnapshot().welcome!.serverVersion).toBe("test");
  expect(d.authHeaders[0]).toBe("DPoP token-1");
  client.subscribeSession(sid(1));
  await until(() => view()?.sync === "live" && text() === "Hello");

  d.daemon.stream(1, 1n, ", wor");
  await until(() => text() === "Hello, wor");

  // Mid-stream disconnect: the daemon keeps producing while the client is away.
  d.conns.at(-1)!.ws.close(1011, "restart");
  await until(() => client.getSnapshot().link === "backoff");
  expect(view()!.sync).toBe("detached");
  d.daemon.stream(1, 1n, "ld");
  d.daemon.stream(1, 1n, "!");
  const cmd = client.sendPrompt(sid(1), "queued while offline");
  expect(client.getSnapshot().pendingOutbox[0]!.status).toBe("queued");

  await until(() => client.getSnapshot().link === "online");
  expect(links).toEqual(["dialing", "handshaking", "online", "backoff", "dialing", "handshaking", "online"]);
  expect(d.authHeaders[1]).toBe("DPoP token-2");
  await until(() => view()?.sync === "live" && text() === "Hello, world!" && client.getSnapshot().commandResults.has(cmd));
  expect(client.getSnapshot().commandResults.get(cmd)!.status).toBe("accepted");
  expect(client.getSnapshot().pendingOutbox).toHaveLength(0);

  // Live streaming continues on the new link; a lost delta self-heals through resync.
  d.daemon.stream(1, 1n, " A", false);
  d.daemon.stream(1, 1n, " B");
  await until(() => text() === "Hello, world! A B" && view()!.sync === "live");
  expect(client.getSnapshot().counters.resyncs).toBe(1);

  // Ping/Pong RTT.
  client.ping();
  await until(() => client.getSnapshot().rttMs !== undefined);
  expect(client.getSnapshot().rttMs!).toBeLessThan(1000);
}, 15_000);

test("refused credentials (close 4401) park the link in auth_blocked without retrying", async () => {
  const server = Bun.serve({
    port: 0,
    hostname: "127.0.0.1",
    fetch(req, srv) {
      return srv.upgrade(req) ? undefined : new Response("no", { status: 400 });
    },
    websocket: {
      open(ws) {
        ws.close(4401, "bad token");
      },
      message() {},
    },
  });
  const transport = new WebSocketTransport({ url: `ws://127.0.0.1:${server.port}`, hello: { platform: P.Platform.web, clientVersion: "t" }, backoffBaseMs: 10 });
  cleanup.push(() => transport.disconnect(), () => server.stop(true));
  transport.connect();
  await until(() => transport.state === "auth_blocked");
  await Bun.sleep(60);
  expect(transport.state).toBe("auth_blocked");
  transport.disconnect();
  expect(transport.state).toBe("disconnected");
});

test("PQC tunnel with browser subprotocol auth: QR pairing (borg-ticket), then Day-2 flags = 0 (borg-dpop)", async () => {
  // A relay-shaped endpoint running the server side of the tunnel in TypeScript.
  const host = generateIdentity();
  const hostPub = serializeIdentityPublic(host);
  const root = slh_dsa_shake_128f.keygen();
  const certSig = slh_dsa_shake_128f.sign(new Uint8Array([...new TextEncoder().encode("borg-v2-root-cert"), 0, ...hostPub]), root.secretKey);
  const psk = crypto.getRandomValues(new Uint8Array(32));
  const offered: string[][] = [];
  const flags: number[] = [];
  let clientIdentity: Identity | undefined;
  interface Link {
    ws: BunServerWebSocket;
    reader: UnitReader;
    hs?: ServerHandshake;
    ch?: AeadChannel;
  }
  const links = new Map<BunServerWebSocket, Link>();
  let current: Link | undefined;
  const sendTo = (l: Link, f: Frame) => l.ws.send(l.ch!.seal(f.lane, f.kind, 0, 0, f.payload));
  const daemon = new FakeDaemon((f) => current?.ch && sendTo(current, f));
  const replay = new JtiCache();
  const server = Bun.serve({
    port: 0,
    hostname: "127.0.0.1",
    fetch(req, srv) {
      const protos = (req.headers.get("sec-websocket-protocol") ?? "").split(",").map((s) => s.trim());
      offered.push(protos);
      const dpop = protos.find((p) => p.startsWith("borg-dpop."))?.slice(10);
      const ticket = protos.find((p) => p.startsWith("borg-ticket."))?.slice(12);
      const admitted = dpop
        ? !!clientIdentity && !!verifyDpop(clientIdentity, dpop, host.deviceId, Date.now(), replay)
        : ticket === bytesToHex(pairRelayTicket(host.deviceId, psk));
      if (!protos.includes("borg-v2") || !admitted) return new Response("refused", { status: 403 });
      return srv.upgrade(req, { headers: { "Sec-WebSocket-Protocol": "borg-v2" } }) ? undefined : new Response("no", { status: 400 });
    },
    websocket: {
      open(ws) {
        links.set(ws, (current = { ws, reader: new UnitReader() }));
      },
      message(ws, msg) {
        const l = links.get(ws)!;
        l.reader.push(msg as Uint8Array);
        for (;;) {
          if (!l.ch) {
            const m = l.reader.nextHandshake(26624);
            if (!m) return;
            if (!l.hs) {
              const info = peekClientHello(m);
              flags.push(info.flags);
              l.hs = info.flags ? new ServerHandshake(host, psk, { rootPub: root.publicKey, certSig }) : new ServerHandshake(host, psk, { client: clientIdentity! });
              ws.send(handshakeUnit(l.hs.respond(m)));
            } else {
              l.ch = l.hs.finish(m);
              clientIdentity ??= l.hs.peer;
            }
            continue;
          }
          const wire = l.reader.nextFrame();
          if (!wire) return;
          const { header: h, payload } = l.ch.open(wire);
          if (h.kind === P.Kind.Hello) sendTo(l, F.welcome());
          else daemon.handle({ kind: h.kind, lane: h.lane, payload });
        }
      },
    },
  });
  let paired: PairedHost | undefined;
  const transport = new WebSocketTransport({
    url: relayClientUrl(`http://127.0.0.1:${server.port}/`, host.deviceId),
    hello: { platform: P.Platform.web, clientVersion: "test" },
    tunnel: { identity: generateIdentity(), psk, hostId: host.deviceId, rootPubkeySha256: sha256(root.publicKey), relayAuth: "protocols", onPaired: (h) => void (paired = h) },
    backoffBaseMs: 20,
    backoffMaxMs: 50,
    random: () => 0.5,
  });
  const client = new BorgClient({ transport });
  cleanup.push(() => void client.dispose(), () => server.stop(true));
  const text = () => {
    const b = client.getSnapshot().sessionViews.get(sidHex(1))?.blocks[0]?.block;
    return b?.kind === "markdown" ? b.text : undefined;
  };

  daemon.stream(1, 1n, "Hello");
  await client.connect();
  await until(() => client.getSnapshot().link === "online");
  expect(offered[0]).toEqual(["borg-v2", `borg-ticket.${bytesToHex(pairRelayTicket(host.deviceId, psk))}`]);
  expect(paired).toEqual({ rootPub: root.publicKey, serverPublic: hostPub, certSig });
  expect(transport.pairedHost).toBe(paired);
  client.subscribeSession(sid(1));
  await until(() => text() === "Hello");

  // The host drops the link: the client comes back with DPoP and the normal handshake.
  current!.ws.close(1011, "restart");
  await until(() => client.getSnapshot().link === "backoff");
  daemon.stream(1, 1n, ", tunnel");
  await until(() => client.getSnapshot().link === "online" && text() === "Hello, tunnel");
  expect(offered[1]![0]).toBe("borg-v2");
  expect(offered[1]![1]!.startsWith("borg-dpop.")).toBeTrue();
  expect(flags).toEqual([1, 0]);
}, 15_000);
