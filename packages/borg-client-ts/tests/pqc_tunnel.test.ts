// Byte-level interop of src/pqc_tunnel.ts with native/borg_crypto (through bun:ffi): identity
// encodings and seed-derived keys, the SLH-DSA root certificate, the relay pairing ticket, DPoP in
// both directions, the 1-RTT handshake for every role pairing (TS client <-> C server, C client
// <-> TS server) with flags = 0 and flags = BORG_HS_FLAG_PAIRING, and AEAD frames both ways
// including key updates and zstd payloads. Skipped when no library is built or BORG_SKIP_NATIVE=1.
import { describe, expect, test } from "bun:test";
import { dlopen, ptr } from "bun:ffi";
import {
  AeadChannel,
  ClientHandshake,
  CryptoError,
  FRAME_FLAG_ZSTD,
  HS_FLAG_PAIRING,
  JtiCache,
  ServerHandshake,
  decompressFramePayload,
  generateIdentity,
  identityFromPrivate,
  identityFromPublic,
  pairRelayTicket,
  serializeIdentityPrivate,
  serializeIdentityPublic,
  signDpop,
  verifyDpop,
  verifyRootCert,
  type ClientPeer,
  type Identity,
} from "../src/pqc_tunnel.ts";
import { sha256 } from "../src/sha256.ts";

const root = new URL("../../../native/", import.meta.url).pathname;
const LIB = ["dist/lib/libborg_crypto.so", "borg_crypto/build/libborg_crypto.so", "dist/lib/libborg_client.so"]
  .map((p) => root + p)
  .find((p) => Bun.spawnSync(["test", "-f", p]).exitCode === 0);
const skip = !LIB || process.env.BORG_SKIP_NATIVE === "1";

const p = "ptr", i32 = "i32", u16 = "u16", u8 = "u8", u64 = "u64", usize = "usize", v = "void";
const fn = (args: string[], returns = i32) => ({ args, returns });
function open() {
  return dlopen(LIB!, {
    borg_identity_generate: fn([u16, p, p]),
    borg_identity_serialize_private: fn([p, p, usize, p]),
    borg_identity_serialize_public: fn([p, p, usize, p]),
    borg_identity_deserialize_private: fn([p, usize, p]),
    borg_identity_deserialize_public: fn([p, usize, p]),
    borg_identity_free: fn([p], v),
    borg_root_generate: fn([p]),
    borg_root_export_public: fn([p, p, usize, p]),
    borg_root_sign_cert: fn([p, p, usize, p, usize, p]),
    borg_root_verify_cert: fn([p, usize, p, usize, p, usize]),
    borg_root_free: fn([p], v),
    borg_pair_relay_ticket: fn([p, p, p]),
    borg_handshake_new_client: fn([u16, p, p, p, p]),
    borg_handshake_new_server: fn([p, p, p, p]),
    borg_handshake_new_client_pairing: fn([u16, p, p, p, p, p]),
    borg_handshake_new_server_pairing: fn([p, p, usize, p, usize, p, p]),
    borg_handshake_client_init: fn([p, p, usize, p]),
    borg_handshake_server_respond: fn([p, p, usize, p, usize, p]),
    borg_handshake_client_finish: fn([p, p, usize, p, usize, p, p]),
    borg_handshake_server_finish: fn([p, p, usize, p]),
    borg_handshake_export_paired_server: fn([p, p, usize, p, p, usize, p, p, usize, p]),
    borg_handshake_export_paired_client: fn([p, p, usize, p]),
    borg_handshake_free: fn([p], v),
    borg_aead_seal: fn([p, u8, u8, u16, u8, p, usize, p, usize, p]),
    borg_aead_open: fn([p, p, usize, p, p, usize, p]),
    borg_aead_rekey: fn([p]),
    borg_aead_free: fn([p], v),
    borg_dpop_sign: fn([p, p, u64, u64, p, p, usize, p]),
    borg_dpop_verify: fn([p, p, usize, p, u64, u64, p, p]),
    borg_jti_cache_new: fn([usize, p]),
    borg_jti_cache_free: fn([p], v),
    borg_zstd_compress: fn([p, usize, i32, p, usize, p]),
  }).symbols;
}
let lib: ReturnType<typeof open> | undefined;
const L = () => (lib ??= open());

const ok = (rc: number, what: string) => {
  if (rc !== 0) throw new Error(`${what} -> ${rc}`);
};
const handle = () => new BigUint64Array(1);
const deref = (h: BigUint64Array) => Number(h[0]!);
/** Calls f(out, cap, lenPtr) and returns the written bytes. */
function bytes(f: (out: number, cap: number, len: number) => number, what: string, cap = 32768): Uint8Array {
  const out = new Uint8Array(cap);
  const n = handle();
  ok(f(ptr(out), cap, ptr(n)), what);
  return out.slice(0, deref(n));
}

const C = {
  identity(): number {
    const h = handle();
    ok(L().borg_identity_generate(1, null, ptr(h)), "identity_generate");
    return deref(h);
  },
  fromPrivate(b: Uint8Array): number {
    const h = handle();
    ok(L().borg_identity_deserialize_private(ptr(b), b.length, ptr(h)), "deserialize_private");
    return deref(h);
  },
  fromPublic(b: Uint8Array): number {
    const h = handle();
    ok(L().borg_identity_deserialize_public(ptr(b), b.length, ptr(h)), "deserialize_public");
    return deref(h);
  },
  priv: (id: number) => bytes((o, c, n) => L().borg_identity_serialize_private(id, o, c, n), "serialize_private"),
  pub: (id: number) => bytes((o, c, n) => L().borg_identity_serialize_public(id, o, c, n), "serialize_public"),
};

/** A pairing root in C: public key and a certificate over `identityPub`. */
function rootCert(identityPub: Uint8Array): { rootPub: Uint8Array; certSig: Uint8Array } {
  const h = handle();
  ok(L().borg_root_generate(ptr(h)), "root_generate");
  const r = deref(h);
  const rootPub = bytes((o, c, n) => L().borg_root_export_public(r, o, c, n), "root_export_public");
  const certSig = bytes((o, c, n) => L().borg_root_sign_cert(r, ptr(identityPub), identityPub.length, o, c, n), "root_sign_cert");
  L().borg_root_free(r);
  return { rootPub, certSig };
}

class CChannel {
  constructor(readonly ch: number) {}
  seal(lane: number, kind: number, flags: number, payload: Uint8Array): Uint8Array {
    return bytes((o, c, n) => L().borg_aead_seal(this.ch, lane, kind, 9, flags, ptr(payload.length ? payload : new Uint8Array(1)), payload.length, o, c, n), "aead_seal", payload.length + 32);
  }
  open(wire: Uint8Array): { lane: number; kind: number; flags: number; seq: bigint; payload: Uint8Array } {
    const hdr = new Uint8Array(16);
    const pt = new Uint8Array(65536);
    const n = handle();
    ok(L().borg_aead_open(this.ch, ptr(wire), wire.length, ptr(hdr), ptr(pt), pt.length, ptr(n)), "aead_open");
    return { seq: new DataView(hdr.buffer).getBigUint64(0, true), flags: hdr[12]!, lane: hdr[13]!, kind: hdr[14]!, payload: pt.slice(0, deref(n)) };
  }
  rekey(): void {
    ok(L().borg_aead_rekey(this.ch), "aead_rekey");
  }
}

/** Both channels carry frames both ways, across a key update each way and a zstd payload. */
function exchange(ts: AeadChannel, c: CChannel): void {
  const text = new TextEncoder().encode("borg ".repeat(400));
  for (let round = 0; round < 3; round++) {
    if (round === 1) {
      ts.rekey();
      c.rekey();
    }
    const up = ts.seal(1, 40 + round, 9, 0, text.subarray(round));
    const got = c.open(up);
    expect([got.lane, got.kind, got.seq]).toEqual([1, 40 + round, BigInt(round)]);
    expect(got.payload).toEqual(text.subarray(round));
    const down = c.seal(2, 50 + round, 0, text.subarray(0, 100 + round));
    const back = ts.open(down);
    expect([back.header.lane, back.header.kind, back.header.streamId, back.header.seq, back.header.keyUpdate]).toEqual([2, 50 + round, 9, BigInt(round), round === 1]);
    expect(back.payload).toEqual(text.subarray(0, 100 + round));
  }
  expect(ts.epochs).toEqual({ tx: 1, rx: 1 });
  const z = bytes((o, cap, n) => L().borg_zstd_compress(ptr(text), text.length, 3, o, cap, n), "zstd_compress");
  const zf = ts.open(c.seal(1, 60, FRAME_FLAG_ZSTD, z));
  expect(zf.header.flags).toBe(FRAME_FLAG_ZSTD);
  expect(decompressFramePayload(zf.payload)).toEqual(text);
  // Tampering, replay and gaps are refused without disturbing the channel.
  const good = c.seal(1, 61, 0, text.subarray(0, 10));
  const bad = good.slice();
  bad[20]! ^= 1;
  expect(() => ts.open(bad)).toThrow(CryptoError);
  expect(ts.open(good).header.kind).toBe(61);
  expect(() => ts.open(good)).toThrow(CryptoError);
}

function tsClientCServer(pairing: boolean): void {
  const server = C.identity();
  const serverPub = C.pub(server);
  const client = generateIdentity();
  const psk = crypto.getRandomValues(new Uint8Array(32));
  const hs = handle();
  let peer: ClientPeer;
  let cert: { rootPub: Uint8Array; certSig: Uint8Array } | undefined;
  if (pairing) {
    cert = rootCert(serverPub);
    ok(L().borg_handshake_new_server_pairing(server, ptr(cert.rootPub), 32, ptr(cert.certSig), cert.certSig.length, ptr(psk), ptr(hs)), "new_server_pairing");
    peer = { hostId: serverPub.slice(8, 24), rootPubkeySha256: sha256(cert.rootPub) };
  } else {
    const cpub = C.fromPublic(serializeIdentityPublic(client));
    ok(L().borg_handshake_new_server(server, cpub, ptr(psk), ptr(hs)), "new_server");
    L().borg_identity_free(cpub);
    peer = { server: identityFromPublic(serverPub) };
  }
  const tsHs = new ClientHandshake(client, psk, peer);
  const ch = tsHs.init();
  expect(ch[2]).toBe(pairing ? HS_FLAG_PAIRING : 0);
  const sh = bytes((o, c, n) => L().borg_handshake_server_respond(deref(hs), ptr(ch), ch.length, o, c, n), "server_respond");
  const fin = tsHs.finish(sh);
  const cch = handle();
  ok(L().borg_handshake_server_finish(deref(hs), ptr(fin.clientFinish), fin.clientFinish.length, ptr(cch)), "server_finish");
  if (pairing) {
    expect(fin.pairedHost).toEqual({ rootPub: cert!.rootPub, serverPublic: serverPub, certSig: cert!.certSig });
    expect(bytes((o, c, n) => L().borg_handshake_export_paired_client(deref(hs), o, c, n), "export_paired_client")).toEqual(serializeIdentityPublic(client));
  } else {
    expect(fin.pairedHost).toBeUndefined();
  }
  L().borg_handshake_free(deref(hs));
  exchange(fin.channel, new CChannel(deref(cch)));
  L().borg_aead_free(deref(cch));
  L().borg_identity_free(server);
}

function cClientTsServer(pairing: boolean): void {
  const server: Identity = generateIdentity();
  const serverPub = serializeIdentityPublic(server);
  const client = C.identity();
  const psk = crypto.getRandomValues(new Uint8Array(32));
  const hs = handle();
  let tsHs: ServerHandshake;
  let cert: { rootPub: Uint8Array; certSig: Uint8Array } | undefined;
  if (pairing) {
    cert = rootCert(serverPub);
    const rootSha = sha256(cert.rootPub);
    ok(L().borg_handshake_new_client_pairing(1, client, ptr(serverPub.slice(8, 24)), ptr(rootSha), ptr(psk), ptr(hs)), "new_client_pairing");
    tsHs = new ServerHandshake(server, psk, cert);
  } else {
    const spub = C.fromPublic(serverPub);
    ok(L().borg_handshake_new_client(1, client, spub, ptr(psk), ptr(hs)), "new_client");
    L().borg_identity_free(spub);
    tsHs = new ServerHandshake(server, psk, { client: identityFromPublic(C.pub(client)) });
  }
  const ch = bytes((o, c, n) => L().borg_handshake_client_init(deref(hs), o, c, n), "client_init");
  const sh = tsHs.respond(ch);
  const cch = handle();
  const cf = bytes((o, c, n) => L().borg_handshake_client_finish(deref(hs), ptr(sh), sh.length, o, c, n, ptr(cch)), "client_finish");
  const channel = tsHs.finish(cf);
  if (pairing) {
    expect(serializeIdentityPublic(tsHs.peer!)).toEqual(C.pub(client));
    const out = [new Uint8Array(32), new Uint8Array(4096), new Uint8Array(17088)];
    const lens = [handle(), handle(), handle()];
    ok(L().borg_handshake_export_paired_server(deref(hs), ptr(out[0]!), 32, ptr(lens[0]!), ptr(out[1]!), 4096, ptr(lens[1]!), ptr(out[2]!), 17088, ptr(lens[2]!)), "export_paired_server");
    expect(out[1]!.slice(0, deref(lens[1]!))).toEqual(serverPub);
  }
  L().borg_handshake_free(deref(hs));
  exchange(channel, new CChannel(deref(cch)));
  L().borg_aead_free(deref(cch));
  L().borg_identity_free(client);
}

describe("pqc_tunnel.ts <-> native borg_crypto", () => {
  test.skipIf(skip)("identity encodings and seed-derived keys match byte for byte", () => {
    const c = C.identity();
    const cPriv = C.priv(c);
    const fromC = identityFromPrivate(cPriv);
    expect(serializeIdentityPublic(fromC)).toEqual(C.pub(c));
    expect(serializeIdentityPrivate(fromC)).toEqual(cPriv);
    L().borg_identity_free(c);
    const t = generateIdentity();
    const back = C.fromPrivate(serializeIdentityPrivate(t));
    expect(C.pub(back)).toEqual(serializeIdentityPublic(t));
    expect(C.priv(back)).toEqual(serializeIdentityPrivate(t));
    L().borg_identity_free(back);
  });

  test.skipIf(skip)("SLH-DSA-SHAKE-128f root certificate and relay pairing ticket", () => {
    const id = serializeIdentityPublic(generateIdentity());
    const { rootPub, certSig } = rootCert(id);
    expect(verifyRootCert(rootPub, id, certSig)).toBeTrue();
    const tampered = id.slice();
    tampered[30]! ^= 1;
    expect(verifyRootCert(rootPub, tampered, certSig)).toBeFalse();
    const hostId = id.slice(8, 24);
    const psk = crypto.getRandomValues(new Uint8Array(32));
    const ticket = new Uint8Array(32);
    ok(L().borg_pair_relay_ticket(ptr(hostId), ptr(psk), ptr(ticket)), "pair_relay_ticket");
    expect(pairRelayTicket(hostId, psk)).toEqual(ticket);
  }, 30000);

  test.skipIf(skip)("borg-v2-dpop tokens verify in both directions, with replay protection", () => {
    const hostId = crypto.getRandomValues(new Uint8Array(16));
    const now = Date.now();
    const t = generateIdentity();
    const token = signDpop(t, hostId, now, now + 600_000);
    const tpub = C.fromPublic(serializeIdentityPublic(t));
    const cache = handle();
    ok(L().borg_jti_cache_new(64, ptr(cache)), "jti_cache_new");
    const tok = new TextEncoder().encode(token);
    const claims = new Uint8Array(64);
    ok(L().borg_dpop_verify(tpub, ptr(tok), tok.length, ptr(hostId), BigInt(now), 0n, deref(cache), ptr(claims)), "dpop_verify(ts token)");
    expect(claims.slice(16, 32)).toEqual(t.deviceId);
    expect(L().borg_dpop_verify(tpub, ptr(tok), tok.length, ptr(hostId), BigInt(now), 0n, deref(cache), ptr(claims))).toBe(-5);
    L().borg_jti_cache_free(deref(cache));
    L().borg_identity_free(tpub);

    const c = C.identity();
    const raw = bytes((o, cap, n) => L().borg_dpop_sign(c, ptr(hostId), BigInt(now), BigInt(now + 60_000), null, o, cap, n), "dpop_sign", 6401);
    const cToken = new TextDecoder().decode(raw);
    const signer = identityFromPublic(C.pub(c));
    const replay = new JtiCache();
    expect(verifyDpop(signer, cToken, hostId, now, replay).deviceId).toEqual(signer.deviceId);
    expect(() => verifyDpop(signer, cToken, hostId, now, replay)).toThrow(CryptoError);
    expect(() => verifyDpop(signer, cToken, new Uint8Array(16), now, new JtiCache())).toThrow(CryptoError);
    expect(() => verifyDpop(signer, cToken, hostId, now + 3_600_000, new JtiCache())).toThrow(CryptoError);
    L().borg_identity_free(c);
  });

  test.skipIf(skip)("Day-2 handshake (flags = 0): TS client <-> C server and C client <-> TS server", () => {
    tsClientCServer(false);
    cClientTsServer(false);
  }, 30000);

  test.skipIf(skip)("QR pairing handshake (flags = BORG_HS_FLAG_PAIRING): TS client <-> C server and C client <-> TS server", () => {
    tsClientCServer(true);
    cClientTsServer(true);
  }, 60000);

  test.skipIf(skip)("a wrong PSK or forged root fails closed", () => {
    const server = C.identity();
    const serverPub = C.pub(server);
    const client = generateIdentity();
    const psk = crypto.getRandomValues(new Uint8Array(32));
    const cpub = C.fromPublic(serializeIdentityPublic(client));
    const hs = handle();
    ok(L().borg_handshake_new_server(server, cpub, ptr(psk), ptr(hs)), "new_server");
    const ts = new ClientHandshake(client, new Uint8Array(32).fill(1), { server: identityFromPublic(serverPub) });
    const ch = ts.init();
    const sh = bytes((o, c, n) => L().borg_handshake_server_respond(deref(hs), ptr(ch), ch.length, o, c, n), "server_respond");
    expect(() => ts.finish(sh)).toThrow(CryptoError);
    L().borg_handshake_free(deref(hs));
    L().borg_identity_free(cpub);

    const pairHs = handle();
    const cert = rootCert(serverPub);
    ok(L().borg_handshake_new_server_pairing(server, ptr(cert.rootPub), 32, ptr(cert.certSig), cert.certSig.length, ptr(psk), ptr(pairHs)), "new_server_pairing");
    const pt = new ClientHandshake(client, psk, { hostId: serverPub.slice(8, 24), rootPubkeySha256: new Uint8Array(32) });
    const pch = pt.init();
    const psh = bytes((o, c, n) => L().borg_handshake_server_respond(deref(pairHs), ptr(pch), pch.length, o, c, n), "server_respond");
    let err: unknown;
    try {
      pt.finish(psh);
    } catch (e) {
      err = e;
    }
    expect((err as CryptoError).code).toBe("auth");
    L().borg_handshake_free(deref(pairHs));
    L().borg_identity_free(server);
  }, 30000);
});
