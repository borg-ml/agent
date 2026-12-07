// Pure-TypeScript port of native/borg_crypto's Remote v2 tunnel, byte-compatible with
// borg_crypto.c, net_tunnel.grl and libborg_client. It uses only audited @noble libraries and
// fzstd (no WASM, no eval, no native bindings), so it runs under a strict production CSP as well
// as in Bun and Node.
//
// Suite 0x0001 (BORG_SUITE_STANDARD): X25519MLKEM768 KEM (OpenSSL layout: ML-KEM-768 first, then
// X25519, for public key, ciphertext and shared secret), Ed25519 + ML-DSA-65 dual signatures, a
// 256-bit PSK, HKDF-SHA256 and ChaCha20-Poly1305. Pairing hosts are certified by an
// SLH-DSA-SHAKE-128f root.
//
// Wire units: handshake messages carry a LE16 length prefix; AEAD frames self-delimit through
// the payload_len of their 16-byte header. On a WebSocket each unit is one binary message.
import { chacha20poly1305 } from "@noble/ciphers/chacha.js";
import { ed25519, x25519 } from "@noble/curves/ed25519.js";
import { expand, extract } from "@noble/hashes/hkdf.js";
import { hmac } from "@noble/hashes/hmac.js";
import { sha256 } from "@noble/hashes/sha2.js";
import { randomBytes } from "@noble/hashes/utils.js";
import { ml_dsa65 } from "@noble/post-quantum/ml-dsa.js";
import { ml_kem768 } from "@noble/post-quantum/ml-kem.js";
import { slh_dsa_shake_128f } from "@noble/post-quantum/slh-dsa.js";
import { decompress } from "fzstd";
import { base64UrlDecode, base64UrlEncode } from "./pairing.ts";
import { FRAME_HEADER_LEN, type FrameHeader } from "./proto.ts";

export const SUITE_STANDARD = 0x0001;
export const HS_FLAG_PAIRING = 0x0001;
export const DEVICE_ID_LEN = 16;
export const PSK_LEN = 32;
export const ROOT_PUBLIC_KEY_LEN = 32;
export const ROOT_CERT_SIG_LEN = 17088;
export const IDENTITY_PRIVATE_LEN = 88;
export const IDENTITY_PUBLIC_LEN = 8 + 16 + 32 + 1952;
export const HANDSHAKE_MAX_MSG_LEN = 8192;
export const HANDSHAKE_MAX_PAIRING_MSG_LEN = 26624;
export const FRAME_OVERHEAD = 32;
export const FRAME_MAX_PAYLOAD = 65535;
export const FRAME_BULK_MAX_PAYLOAD = 4096;
export const FRAME_FLAG_ZSTD = 0x01;
export const FRAME_FLAG_FIN = 0x02;
export const REKEY_MAX_FRAMES = 2 ** 28;
export const REKEY_MAX_BYTES = 2 ** 30;
export const DPOP_MAX_LIFETIME_MS = 3_600_000;
export const DPOP_DEFAULT_SKEW_MS = 300_000;

const FLAG_KEY_UPDATE = 0x04;
const USER_FLAGS = FRAME_FLAG_ZSTD | FRAME_FLAG_FIN;
const LANE_BULK = 3;
const EPOCH_HARD_FRAMES = 2 ** 32;
const ED_PUB = 32;
const ED_SIG = 64;
const MLKEM_PUB = 1184;
const MLKEM_CT = 1088;
const KEM_PUB = MLKEM_PUB + 32;
const KEM_CT = MLKEM_CT + 32;
const PQ_PUB = 1952;
const PQ_SIG = 3309;
const SIGS = ED_SIG + PQ_SIG;
const HASH = 32;
const NONCE = 32;
const CH_FIXED = 4 + NONCE + DEVICE_ID_LEN;
const CH_LEN = CH_FIXED + KEM_PUB;
const PAIR_CH_LEN = CH_LEN + 2 + IDENTITY_PUBLIC_LEN + HASH;
const SH_PREFIX_LEN = 4 + NONCE + KEM_CT;
const PAIR_SH_PREFIX_LEN = SH_PREFIX_LEN + ROOT_PUBLIC_KEY_LEN + 2 + IDENTITY_PUBLIC_LEN + ROOT_CERT_SIG_LEN;
const CF_PREFIX_LEN = 4 + SIGS;
const CF_LEN = CF_PREFIX_LEN + HASH;
const DPOP_BODY_LEN = 68;
const DPOP_MAX_TOKEN_LEN = 6400;

export type CryptoErrorCode = "arg" | "suite" | "state" | "auth" | "replay" | "seq_gap" | "format" | "limit" | "expired" | "skew";

/** Mirrors BORG_CRYPTO_ERR_*. */
export class CryptoError extends Error {
  constructor(
    readonly code: CryptoErrorCode,
    message: string,
  ) {
    super(message);
    this.name = "CryptoError";
  }
}

const fail = (code: CryptoErrorCode, msg: string): never => {
  throw new CryptoError(code, msg);
};

// ---- bytes --------------------------------------------------------------------------------

const enc = new TextEncoder();
/** C string literal including its NUL (sizeof("label")). */
const cstr = (s: string): Uint8Array => concat(enc.encode(s), new Uint8Array(1));

function concat(...parts: Uint8Array[]): Uint8Array {
  const out = new Uint8Array(parts.reduce((n, p) => n + p.length, 0));
  let o = 0;
  for (const p of parts) {
    out.set(p, o);
    o += p.length;
  }
  return out;
}

const le16 = (v: number): Uint8Array => new Uint8Array([v & 0xff, (v >> 8) & 0xff]);
const getLe16 = (b: Uint8Array, at: number): number => b[at]! | (b[at + 1]! << 8);
function le64(v: bigint): Uint8Array {
  const out = new Uint8Array(8);
  new DataView(out.buffer).setBigUint64(0, v, true);
  return out;
}
const getLe64 = (b: Uint8Array, at: number): bigint => new DataView(b.buffer, b.byteOffset + at, 8).getBigUint64(0, true);

/** Constant-time comparison. */
export function ctEqual(a: Uint8Array, b: Uint8Array): boolean {
  if (a.length !== b.length) return false;
  let d = 0;
  for (let i = 0; i < a.length; i++) d |= a[i]! ^ b[i]!;
  return d === 0;
}

/** SHA256(label NUL || parts...). */
function labelHash(label: string, ...parts: Uint8Array[]): Uint8Array {
  const h = sha256.create().update(cstr(label));
  for (const p of parts) h.update(p);
  return h.digest();
}

/** HKDF-Expand(prk, label || ctx) -> 32 bytes. */
const hkdfExpand = (prk: Uint8Array, label: string, ctx: Uint8Array = new Uint8Array(0)): Uint8Array => expand(sha256, prk, concat(enc.encode(label), ctx), HASH);
const hmac256 = (key: Uint8Array, data: Uint8Array): Uint8Array => hmac(sha256, key, data);
/** HMAC-SHA256(key, SHA256(label NUL || data)). */
const keyedDigest = (key: Uint8Array, label: string, data: Uint8Array): Uint8Array => hmac256(key, labelHash(label, data));

// ---- device identity ------------------------------------------------------------------------

/** Ed25519 + ML-DSA-65 operational identity bound to a 16-byte device id (BorgIdentity). */
export interface Identity {
  readonly suite: number;
  readonly deviceId: Uint8Array;
  readonly edPub: Uint8Array;
  readonly pqPub: Uint8Array;
  /** Private identities only: the 32-byte seeds (keychain material) and the expanded ML-DSA key. */
  readonly edSeed?: Uint8Array;
  readonly pqSeed?: Uint8Array;
  readonly pqSecret?: Uint8Array;
}

const ID_PUB_MAGIC = enc.encode("BGIP");
const ID_PRIV_MAGIC = enc.encode("BGIS");

function serHeader(magic: Uint8Array, suite: number): Uint8Array {
  return concat(magic, new Uint8Array([1, 0]), le16(suite));
}

function parseHeader(b: Uint8Array, magic: Uint8Array): number {
  if (b.length < 8 || !ctEqual(b.subarray(0, 4), magic) || b[4] !== 1 || b[5] !== 0) fail("format", "bad identity encoding");
  const suite = getLe16(b, 6);
  if (suite !== SUITE_STANDARD) fail("suite", `unsupported suite ${suite}`);
  return suite;
}

function identityFromSeeds(deviceId: Uint8Array, edSeed: Uint8Array, pqSeed: Uint8Array): Identity {
  const pq = ml_dsa65.keygen(pqSeed);
  return { suite: SUITE_STANDARD, deviceId: deviceId.slice(), edPub: ed25519.getPublicKey(edSeed), pqPub: pq.publicKey, edSeed: edSeed.slice(), pqSeed: pqSeed.slice(), pqSecret: pq.secretKey };
}

/** borg_identity_generate(BORG_SUITE_STANDARD, device_id): a random device id unless given. */
export function generateIdentity(deviceId: Uint8Array = randomBytes(DEVICE_ID_LEN)): Identity {
  if (deviceId.length !== DEVICE_ID_LEN) fail("arg", "device id must be 16 bytes");
  return identityFromSeeds(deviceId, randomBytes(32), randomBytes(32));
}

/** borg_identity_serialize_private: "BGIS" | 1 | 0 | suite LE16 | device_id | ed25519 seed | ML-DSA seed. Secret. */
export function serializeIdentityPrivate(id: Identity): Uint8Array {
  if (!id.edSeed || !id.pqSeed) fail("arg", "identity has no private key");
  return concat(serHeader(ID_PRIV_MAGIC, id.suite), id.deviceId, id.edSeed!, id.pqSeed!);
}

export function identityFromPrivate(b: Uint8Array): Identity {
  parseHeader(b, ID_PRIV_MAGIC);
  if (b.length !== IDENTITY_PRIVATE_LEN) fail("format", "bad private identity length");
  return identityFromSeeds(b.subarray(8, 24), b.subarray(24, 56), b.subarray(56, 88));
}

/** borg_identity_serialize_public: "BGIP" | 1 | 0 | suite LE16 | device_id | ed25519_pub | ml_dsa_pub. */
export function serializeIdentityPublic(id: Identity): Uint8Array {
  return concat(serHeader(ID_PUB_MAGIC, id.suite), id.deviceId, id.edPub, id.pqPub);
}

export function identityFromPublic(b: Uint8Array): Identity {
  const suite = parseHeader(b, ID_PUB_MAGIC);
  if (b.length !== IDENTITY_PUBLIC_LEN) fail("format", "bad public identity length");
  return { suite, deviceId: b.slice(8, 24), edPub: b.slice(24, 24 + ED_PUB), pqPub: b.slice(24 + ED_PUB) };
}

function dualSign(id: Identity, msg: Uint8Array): Uint8Array {
  if (!id.edSeed || !id.pqSecret) fail("arg", "identity has no private key");
  return concat(ed25519.sign(msg, id.edSeed!), ml_dsa65.sign(msg, id.pqSecret!));
}

/** Both signatures are always checked and both must pass. */
function dualVerify(id: Identity, msg: Uint8Array, sigs: Uint8Array): boolean {
  let ed = false;
  let pq = false;
  try {
    ed = ed25519.verify(sigs.subarray(0, ED_SIG), msg, id.edPub, { zip215: false });
  } catch {
    ed = false;
  }
  try {
    pq = ml_dsa65.verify(sigs.subarray(ED_SIG, SIGS), msg, id.pqPub);
  } catch {
    pq = false;
  }
  return ed && pq;
}

/** borg_root_verify_cert: SLH-DSA-SHAKE-128f over "borg-v2-root-cert" NUL || identity_pub. */
export function verifyRootCert(rootPub: Uint8Array, identityPub: Uint8Array, sig: Uint8Array): boolean {
  if (rootPub.length !== ROOT_PUBLIC_KEY_LEN || sig.length !== ROOT_CERT_SIG_LEN) return false;
  try {
    identityFromPublic(identityPub);
    return slh_dsa_shake_128f.verify(sig, concat(cstr("borg-v2-root-cert"), identityPub), rootPub);
  } catch {
    return false;
  }
}

/** Relay admission ticket for a not-yet-paired client (borg_pair_relay_ticket), 32 raw bytes. */
export function pairRelayTicket(hostId: Uint8Array, psk: Uint8Array): Uint8Array {
  if (hostId.length !== DEVICE_ID_LEN || psk.length !== PSK_LEN) fail("arg", "bad host id or psk");
  return keyedDigest(psk, "borg-v2-pair-relay-ticket", hostId);
}

// ---- hybrid KEM (OpenSSL X25519MLKEM768) -----------------------------------------------------

interface KemKeypair {
  readonly publicKey: Uint8Array;
  readonly mlkemSecret: Uint8Array;
  readonly x25519Secret: Uint8Array;
}

function kemKeygen(): KemKeypair {
  const m = ml_kem768.keygen();
  const xs = randomBytes(32);
  return { publicKey: concat(m.publicKey, x25519.getPublicKey(xs)), mlkemSecret: m.secretKey, x25519Secret: xs };
}

function kemEncapsulate(pub: Uint8Array): { cipherText: Uint8Array; sharedSecret: Uint8Array } {
  try {
    const m = ml_kem768.encapsulate(pub.subarray(0, MLKEM_PUB));
    const es = randomBytes(32);
    const ss = x25519.getSharedSecret(es, pub.subarray(MLKEM_PUB, KEM_PUB));
    return { cipherText: concat(m.cipherText, x25519.getPublicKey(es)), sharedSecret: concat(m.sharedSecret, ss) };
  } catch {
    return fail("format", "bad KEM public key");
  }
}

function kemDecapsulate(kp: KemKeypair, ct: Uint8Array): Uint8Array {
  try {
    return concat(ml_kem768.decapsulate(ct.subarray(0, MLKEM_CT), kp.mlkemSecret), x25519.getSharedSecret(kp.x25519Secret, ct.subarray(MLKEM_CT, KEM_CT)));
  } catch {
    return fail("auth", "KEM decapsulation failed");
  }
}

// ---- framed AEAD channel ------------------------------------------------------------------

/** flags holds user flags only (ZSTD | FIN); a key update the channel followed is keyUpdate. */
export interface OpenedFrameHeader extends FrameHeader {
  readonly keyUpdate: boolean;
}

export interface OpenedFrame {
  readonly header: OpenedFrameHeader;
  readonly payload: Uint8Array;
}

interface Direction {
  secret: Uint8Array;
  key: Uint8Array;
  epoch: number;
  nextSeq: bigint;
  epochFrames: number;
  epochBytes: number;
}

const direction = (secret: Uint8Array): Direction => ({ secret, key: hkdfExpand(secret, "borg-v2 key"), epoch: 0, nextSeq: 0n, epochFrames: 0, epochBytes: 0 });
const nextSecret = (s: Uint8Array): Uint8Array => hkdfExpand(s, "borg-v2 rekey");

function nonce(epoch: number, seq: bigint): Uint8Array {
  const n = new Uint8Array(12);
  const dv = new DataView(n.buffer);
  dv.setUint32(0, epoch, true);
  dv.setBigUint64(4, seq, true);
  return n;
}

/** BorgAeadChannel: one direction per peer, seq strictly monotonic, nonce = epoch LE32 || seq LE64. */
export class AeadChannel {
  private readonly tx: Direction;
  private readonly rx: Direction;
  private announceEpoch = false;
  private maxFrames = REKEY_MAX_FRAMES;
  private maxBytes = REKEY_MAX_BYTES;

  constructor(txSecret: Uint8Array, rxSecret: Uint8Array) {
    this.tx = direction(txSecret);
    this.rx = direction(rxSecret);
  }

  /** header (AAD) || ChaCha20-Poly1305(payload) || tag. flags may hold ZSTD | FIN. */
  seal(lane: number, kind: number, streamId: number, flags: number, payload: Uint8Array): Uint8Array {
    if (lane < 0 || lane > LANE_BULK || (flags & ~USER_FLAGS) !== 0 || kind < 0 || kind > 255 || streamId < 0 || streamId > 0xffff) fail("arg", "bad frame header");
    if (payload.length > FRAME_MAX_PAYLOAD || (lane === LANE_BULK && payload.length > FRAME_BULK_MAX_PAYLOAD)) fail("limit", "payload too large");
    const d = this.tx;
    if (d.epochFrames >= EPOCH_HARD_FRAMES) fail("limit", "epoch frame limit");
    const hdr = new Uint8Array(FRAME_HEADER_LEN);
    hdr[0] = (1 << 4) | flags | (this.announceEpoch ? FLAG_KEY_UPDATE : 0);
    hdr[1] = lane;
    hdr[2] = kind;
    hdr.set(le16(payload.length), 4);
    hdr.set(le16(streamId), 6);
    hdr.set(le64(d.nextSeq), 8);
    const ct = chacha20poly1305(d.key, nonce(d.epoch, d.nextSeq), hdr).encrypt(payload);
    d.nextSeq++;
    d.epochFrames++;
    d.epochBytes += payload.length;
    this.announceEpoch = false;
    return concat(hdr, ct);
  }

  /** Opens exactly one wire frame; on failure the channel is unchanged. Follows a peer key update. */
  open(wire: Uint8Array): OpenedFrame {
    if (wire.length < FRAME_OVERHEAD) fail("format", "short frame");
    const version = wire[0]! >> 4;
    const flags = wire[0]! & 0x0f;
    const lane = wire[1]!;
    const plen = getLe16(wire, 4);
    if (version !== 1 || (flags & ~(USER_FLAGS | FLAG_KEY_UPDATE)) !== 0 || wire[3] !== 0 || lane > LANE_BULK || wire.length !== plen + FRAME_OVERHEAD || (lane === LANE_BULK && plen > FRAME_BULK_MAX_PAYLOAD))
      fail("format", "malformed frame header");
    const d = this.rx;
    const seq = getLe64(wire, 8);
    if (seq < d.nextSeq) fail("replay", `frame seq ${seq} < ${d.nextSeq}`);
    if (seq > d.nextSeq) fail("seq_gap", `frame seq ${seq} > ${d.nextSeq}`);
    const aad = wire.subarray(0, FRAME_HEADER_LEN);
    const body = wire.subarray(FRAME_HEADER_LEN);
    const keyUpdate = (flags & FLAG_KEY_UPDATE) !== 0;
    let secret = d.secret;
    let key = d.key;
    let epoch = d.epoch;
    if (keyUpdate) {
      if (epoch === 0xffffffff) fail("limit", "epoch limit");
      secret = nextSecret(d.secret);
      key = hkdfExpand(secret, "borg-v2 key");
      epoch++;
    } else if (d.epochFrames >= EPOCH_HARD_FRAMES) {
      fail("limit", "epoch frame limit");
    }
    let payload: Uint8Array;
    try {
      payload = chacha20poly1305(key, nonce(epoch, seq), aad).decrypt(body);
    } catch {
      return fail("auth", "frame authentication failed");
    }
    if (keyUpdate) {
      d.secret = secret;
      d.key = key;
      d.epoch = epoch;
      d.epochFrames = 0;
      d.epochBytes = 0;
    }
    d.nextSeq++;
    d.epochFrames++;
    d.epochBytes += plen;
    return {
      header: { version, flags: flags & USER_FLAGS, lane, kind: wire[2]!, payloadLen: plen, streamId: getLe16(wire, 6), seq, keyUpdate },
      payload,
    };
  }

  /** True when the send direction reached the frame or byte budget of its epoch. */
  needsRekey(): boolean {
    return this.tx.epochFrames >= this.maxFrames || this.tx.epochBytes >= this.maxBytes;
  }

  /** Advances the send direction to the next epoch; the next sealed frame announces it. */
  rekey(): void {
    if (this.announceEpoch) return;
    const d = this.tx;
    if (d.epoch === 0xffffffff) fail("limit", "epoch limit");
    d.secret = nextSecret(d.secret);
    d.key = hkdfExpand(d.secret, "borg-v2 key");
    d.epoch++;
    d.epochFrames = 0;
    d.epochBytes = 0;
    this.announceEpoch = true;
  }

  /** Lowers the per-epoch rekey budget (0 = default). */
  setRekeyLimits(maxFrames: number, maxBytes: number): void {
    if (maxFrames > REKEY_MAX_FRAMES || maxBytes > REKEY_MAX_BYTES) fail("arg", "rekey limit above default");
    this.maxFrames = maxFrames || REKEY_MAX_FRAMES;
    this.maxBytes = maxBytes || REKEY_MAX_BYTES;
  }

  get epochs(): { tx: number; rx: number } {
    return { tx: this.tx.epoch, rx: this.rx.epoch };
  }
}

/** Decompresses a BORG_FRAME_FLAG_ZSTD payload, bounded by the 64 KiB frame limit. */
export function decompressFramePayload(payload: Uint8Array, max = FRAME_MAX_PAYLOAD): Uint8Array {
  let out: Uint8Array;
  try {
    out = decompress(payload);
  } catch {
    return fail("format", "bad zstd payload");
  }
  if (out.length > max) fail("limit", "zstd payload exceeds the frame limit");
  return out;
}

// ---- 1-RTT handshake ------------------------------------------------------------------------

/** Root-verified host credentials a pairing client learns (borg_handshake_export_paired_server). */
export interface PairedHost {
  readonly rootPub: Uint8Array;
  readonly serverPublic: Uint8Array;
  readonly certSig: Uint8Array;
}

interface KeySchedule {
  readonly th2: Uint8Array;
  readonly prk: Uint8Array;
  readonly sConfirm: Uint8Array;
}

function keySchedule(th2: Uint8Array, ss: Uint8Array, psk: Uint8Array): KeySchedule {
  const prk = extract(sha256, concat(ss, psk), th2);
  return { th2, prk, sConfirm: hmac256(hkdfExpand(prk, "borg-v2 s finished"), th2) };
}

const transcript1 = (clientId: Uint8Array, serverId: Uint8Array, ch: Uint8Array, shPrefix: Uint8Array): Uint8Array => labelHash("borg-v2-sh", clientId, serverId, ch, shPrefix);
const transcript2 = (th1: Uint8Array, sigs: Uint8Array): Uint8Array => labelHash("borg-v2-cf", th1, sigs);
const transcript3 = (ks: KeySchedule, cfPrefix: Uint8Array): Uint8Array => labelHash("borg-v2-fin", ks.th2, ks.sConfirm, cfPrefix);
const clientConfirm = (ks: KeySchedule, th3: Uint8Array): Uint8Array => hmac256(hkdfExpand(ks.prk, "borg-v2 c finished"), th3);

function makeChannel(ks: KeySchedule, th3: Uint8Array, client: boolean): AeadChannel {
  const c2s = hkdfExpand(ks.prk, "borg-v2 c2s traffic", th3);
  const s2c = hkdfExpand(ks.prk, "borg-v2 s2c traffic", th3);
  return client ? new AeadChannel(c2s, s2c) : new AeadChannel(s2c, c2s);
}

export interface ClientHelloInfo {
  readonly suite: number;
  readonly flags: number;
  readonly deviceId: Uint8Array;
}

/** borg_handshake_peek_client_hello_flags: stateless inspection so a server can pick keys. */
export function peekClientHello(msg: Uint8Array): ClientHelloInfo {
  if (msg.length < CH_FIXED) fail("format", "short ClientHello");
  const suite = getLe16(msg, 0);
  const flags = getLe16(msg, 2);
  if (suite !== SUITE_STANDARD) fail("suite", `unsupported suite ${suite}`);
  if (flags === 0) {
    if (msg.length !== CH_LEN) fail("format", "bad ClientHello length");
  } else if (flags === HS_FLAG_PAIRING) {
    if (msg.length !== PAIR_CH_LEN || getLe16(msg, CH_LEN) !== IDENTITY_PUBLIC_LEN) fail("format", "bad pairing ClientHello length");
  } else {
    fail("format", `bad ClientHello flags ${flags}`);
  }
  return { suite, flags, deviceId: msg.slice(4 + NONCE, CH_FIXED) };
}

/** borg_handshake_verify_pairing_hello: framing, pair_auth under psk, identity bound to the hello. Returns the client identity. */
export function verifyPairingHello(msg: Uint8Array, psk: Uint8Array): Identity {
  const info = peekClientHello(msg);
  if (info.flags !== HS_FLAG_PAIRING) fail("format", "not a pairing ClientHello");
  if (!ctEqual(keyedDigest(psk, "borg-v2-pair-auth", msg.subarray(0, msg.length - HASH)), msg.subarray(msg.length - HASH))) fail("auth", "pair_auth mismatch");
  let id: Identity;
  try {
    id = identityFromPublic(msg.subarray(CH_LEN + 2, CH_LEN + 2 + IDENTITY_PUBLIC_LEN));
  } catch {
    return fail("auth", "bad client identity");
  }
  if (id.suite !== info.suite || !ctEqual(id.deviceId, info.deviceId)) fail("auth", "client identity does not match the hello");
  return id;
}

export type ClientPeer =
  /** Day-2 (flags = 0): the root-verified host identity from an earlier pairing. */
  | { readonly server: Identity }
  /** First contact (flags = BORG_HS_FLAG_PAIRING) from a borg-pair://v2/ QR. */
  | { readonly hostId: Uint8Array; readonly rootPubkeySha256: Uint8Array };

export interface ClientFinishResult {
  readonly clientFinish: Uint8Array;
  readonly channel: AeadChannel;
  /** Pairing only: the certified host to persist for Day-2 reconnects. */
  readonly pairedHost?: PairedHost;
}

type HsState = "new" | "sent" | "done" | "failed";

/** Client side of the handshake: init() -> ClientHello, finish(ServerHello) -> ClientFinish + channel. */
export class ClientHandshake {
  readonly pairing: boolean;
  private state: HsState = "new";
  private readonly serverId: Uint8Array;
  private server: Identity | undefined;
  private readonly rootSha: Uint8Array | undefined;
  private eph: KemKeypair | undefined;
  private hello: Uint8Array | undefined;

  constructor(
    private readonly self: Identity,
    private readonly psk: Uint8Array,
    peer: ClientPeer,
  ) {
    if (!self.edSeed || psk.length !== PSK_LEN) fail("arg", "need a private identity and a 32-byte psk");
    if (self.suite !== SUITE_STANDARD) fail("suite", "unsupported suite");
    if ("server" in peer) {
      if (peer.server.suite !== self.suite) fail("suite", "server suite mismatch");
      this.pairing = false;
      this.server = peer.server;
      this.serverId = peer.server.deviceId;
    } else {
      if (peer.hostId.length !== DEVICE_ID_LEN || peer.rootPubkeySha256.length !== HASH) fail("arg", "bad pairing parameters");
      this.pairing = true;
      this.serverId = peer.hostId.slice();
      this.rootSha = peer.rootPubkeySha256.slice();
    }
  }

  get flags(): number {
    return this.pairing ? HS_FLAG_PAIRING : 0;
  }

  init(): Uint8Array {
    if (this.state !== "new") fail("state", "ClientHello already sent");
    this.eph = kemKeygen();
    let ch = concat(le16(this.self.suite), le16(this.flags), randomBytes(NONCE), this.self.deviceId, this.eph.publicKey);
    if (this.pairing) {
      ch = concat(ch, le16(IDENTITY_PUBLIC_LEN), serializeIdentityPublic(this.self));
      ch = concat(ch, keyedDigest(this.psk, "borg-v2-pair-auth", ch));
    }
    this.hello = ch;
    this.state = "sent";
    return ch;
  }

  finish(sh: Uint8Array): ClientFinishResult {
    if (this.state !== "sent") fail("state", "finish before init");
    try {
      const r = this.finishInner(sh);
      this.state = "done";
      return r;
    } catch (e) {
      this.state = "failed";
      throw e;
    } finally {
      this.eph = undefined;
    }
  }

  private finishInner(sh: Uint8Array): ClientFinishResult {
    if (sh.length < 4) fail("format", "short ServerHello");
    if (getLe16(sh, 0) !== this.self.suite) fail("suite", "ServerHello suite mismatch (downgrade?)");
    const prefixLen = this.pairing ? PAIR_SH_PREFIX_LEN : SH_PREFIX_LEN;
    if (sh.length !== prefixLen + SIGS + HASH || getLe16(sh, 2) !== this.flags) fail("format", "bad ServerHello framing");
    let pairedHost: PairedHost | undefined;
    if (this.pairing) {
      const rootPub = sh.subarray(SH_PREFIX_LEN, SH_PREFIX_LEN + ROOT_PUBLIC_KEY_LEN);
      const lenAt = SH_PREFIX_LEN + ROOT_PUBLIC_KEY_LEN;
      if (getLe16(sh, lenAt) !== IDENTITY_PUBLIC_LEN) fail("format", "bad server identity length");
      const idPub = sh.subarray(lenAt + 2, lenAt + 2 + IDENTITY_PUBLIC_LEN);
      const cert = sh.subarray(lenAt + 2 + IDENTITY_PUBLIC_LEN, prefixLen);
      if (!ctEqual(sha256(rootPub), this.rootSha!)) fail("auth", "root key does not match the pairing QR");
      if (!verifyRootCert(rootPub, idPub, cert)) fail("auth", "host certificate verification failed");
      const server = identityFromPublic(idPub);
      if (server.suite !== this.self.suite || !ctEqual(server.deviceId, this.serverId)) fail("auth", "certified host id mismatch");
      this.server = server;
      pairedHost = { rootPub: rootPub.slice(), serverPublic: idPub.slice(), certSig: cert.slice() };
    }
    const sigs = sh.subarray(prefixLen, prefixLen + SIGS);
    const th1 = transcript1(this.self.deviceId, this.serverId, this.hello!, sh.subarray(0, prefixLen));
    if (!dualVerify(this.server!, th1, sigs)) fail("auth", "server signature verification failed");
    const ss = kemDecapsulate(this.eph!, sh.subarray(4 + NONCE, 4 + NONCE + KEM_CT));
    const ks = keySchedule(transcript2(th1, sigs), ss, this.psk);
    if (!ctEqual(sh.subarray(prefixLen + SIGS), ks.sConfirm)) fail("auth", "server confirmation mismatch (wrong PSK?)");
    const prefix = concat(new Uint8Array([this.flags, 0, 0, 0]), dualSign(this.self, ks.th2));
    const th3 = transcript3(ks, prefix);
    return { clientFinish: concat(prefix, clientConfirm(ks, th3)), channel: makeChannel(ks, th3, true), ...(pairedHost ? { pairedHost } : {}) };
  }
}

export type ServerPeer =
  /** Normal (flags = 0): the already-paired client identity. */
  | { readonly client: Identity }
  /** Pairing: the SLH-DSA root public key and its certificate over this server's identity. */
  | { readonly rootPub: Uint8Array; readonly certSig: Uint8Array };

/** Server side: respond(ClientHello) -> ServerHello, finish(ClientFinish) -> channel. */
export class ServerHandshake {
  readonly pairing: boolean;
  private state: HsState = "new";
  private client: Identity | undefined;
  private ks: KeySchedule | undefined;
  private readonly selfPub: Uint8Array;
  private readonly rootPub: Uint8Array | undefined;
  private readonly certSig: Uint8Array | undefined;

  constructor(
    private readonly self: Identity,
    private readonly psk: Uint8Array,
    peer: ServerPeer,
  ) {
    if (!self.edSeed || psk.length !== PSK_LEN) fail("arg", "need a private identity and a 32-byte psk");
    this.selfPub = serializeIdentityPublic(self);
    if ("client" in peer) {
      if (peer.client.suite !== self.suite) fail("suite", "client suite mismatch");
      this.pairing = false;
      this.client = peer.client;
    } else {
      if (!verifyRootCert(peer.rootPub, this.selfPub, peer.certSig)) fail("auth", "root certificate does not cover this identity");
      this.pairing = true;
      this.rootPub = peer.rootPub.slice();
      this.certSig = peer.certSig.slice();
    }
  }

  /** Pairing: the verified client identity (borg_handshake_export_paired_client). */
  get peer(): Identity | undefined {
    return this.client;
  }

  respond(ch: Uint8Array): Uint8Array {
    if (this.state !== "new") fail("state", "ServerHello already sent");
    try {
      const sh = this.respondInner(ch);
      this.state = "sent";
      return sh;
    } catch (e) {
      this.state = "failed";
      throw e;
    }
  }

  private respondInner(ch: Uint8Array): Uint8Array {
    if (ch.length < 2 || getLe16(ch, 0) !== this.self.suite) fail("suite", "ClientHello suite mismatch");
    if (this.pairing) {
      this.client = verifyPairingHello(ch, this.psk);
    } else {
      const info = peekClientHello(ch);
      if (info.flags !== 0) fail("format", "unexpected pairing ClientHello");
      if (!ctEqual(info.deviceId, this.client!.deviceId)) fail("auth", "unknown client device");
    }
    const kem = kemEncapsulate(ch.subarray(CH_FIXED, CH_FIXED + KEM_PUB));
    let prefix = concat(le16(this.self.suite), le16(this.pairing ? HS_FLAG_PAIRING : 0), randomBytes(NONCE), kem.cipherText);
    if (this.pairing) prefix = concat(prefix, this.rootPub!, le16(this.selfPub.length), this.selfPub, this.certSig!);
    const th1 = transcript1(this.client!.deviceId, this.self.deviceId, ch, prefix);
    const sigs = dualSign(this.self, th1);
    this.ks = keySchedule(transcript2(th1, sigs), kem.sharedSecret, this.psk);
    return concat(prefix, sigs, this.ks.sConfirm);
  }

  finish(cf: Uint8Array): AeadChannel {
    if (this.state !== "sent") fail("state", "finish before respond");
    try {
      const flags = this.pairing ? HS_FLAG_PAIRING : 0;
      if (cf.length !== CF_LEN || cf[0] !== flags || (cf[1]! | cf[2]! | cf[3]!) !== 0) fail("format", "bad ClientFinish framing");
      const ks = this.ks!;
      const sigOk = dualVerify(this.client!, ks.th2, cf.subarray(4, CF_PREFIX_LEN));
      const th3 = transcript3(ks, cf.subarray(0, CF_PREFIX_LEN));
      if (!sigOk || !ctEqual(clientConfirm(ks, th3), cf.subarray(CF_PREFIX_LEN))) fail("auth", "client finish verification failed");
      this.state = "done";
      return makeChannel(ks, th3, false);
    } catch (e) {
      this.state = "failed";
      throw e;
    } finally {
      this.ks = undefined;
    }
  }
}

// ---- stream units ---------------------------------------------------------------------------

/** LE16 length prefix for a handshake message. */
export function handshakeUnit(msg: Uint8Array): Uint8Array {
  if (msg.length === 0 || msg.length > 0xffff) fail("arg", "bad handshake message length");
  return concat(le16(msg.length), msg);
}

/** Reassembles units from a byte stream (raw TLS, or concatenated WebSocket binary messages). */
export class UnitReader {
  private buf: Uint8Array = new Uint8Array(0);

  push(bytes: Uint8Array): void {
    this.buf = this.buf.length ? concat(this.buf, bytes) : bytes.slice();
  }

  get pending(): number {
    return this.buf.length;
  }

  /** Next complete LE16-prefixed handshake message. */
  nextHandshake(maxLen: number): Uint8Array | undefined {
    if (this.buf.length < 2) return undefined;
    const n = getLe16(this.buf, 0);
    if (n === 0 || n > maxLen) fail("format", `handshake message length ${n}`);
    return this.take(2, n);
  }

  /** Next complete AEAD frame (header + ciphertext + tag). */
  nextFrame(): Uint8Array | undefined {
    if (this.buf.length < FRAME_HEADER_LEN) return undefined;
    return this.take(0, getLe16(this.buf, 4) + FRAME_OVERHEAD);
  }

  private take(skip: number, n: number): Uint8Array | undefined {
    if (this.buf.length < skip + n) return undefined;
    const out = this.buf.slice(skip, skip + n);
    this.buf = this.buf.subarray(skip + n);
    return out;
  }
}

// ---- relay DPoP tokens ----------------------------------------------------------------------

const DPOP_LABEL = cstr("borg-v2-dpop");

/**
 * borg_dpop_sign: base64url(ver 1 | 0 | suite LE16 | device_id | host_id | iat_ms LE64 | exp_ms LE64
 * | jti 16 | Ed25519 sig | ML-DSA sig), both signatures over "borg-v2-dpop" NUL || the 68-byte body.
 */
export function signDpop(id: Identity, hostId: Uint8Array, iatMs: number, expMs: number, jti: Uint8Array = randomBytes(16)): string {
  if (hostId.length !== DEVICE_ID_LEN || jti.length !== 16) fail("arg", "bad host id or jti");
  if (!(expMs > iatMs) || expMs - iatMs > DPOP_MAX_LIFETIME_MS || iatMs < 0) fail("arg", "bad DPoP lifetime");
  const body = concat(new Uint8Array([1, 0]), le16(id.suite), id.deviceId, hostId, le64(BigInt(Math.floor(iatMs))), le64(BigInt(Math.floor(expMs))), jti);
  return base64UrlEncode(concat(body, dualSign(id, concat(DPOP_LABEL, body))));
}

export interface DpopClaims {
  readonly suite: number;
  readonly deviceId: Uint8Array;
  readonly hostId: Uint8Array;
  readonly iatMs: bigint;
  readonly expMs: bigint;
  readonly jti: Uint8Array;
}

function dpopDecode(token: string): Uint8Array {
  if (token.length > DPOP_MAX_TOKEN_LEN) fail("format", "DPoP token too long");
  let raw: Uint8Array;
  try {
    raw = base64UrlDecode(token);
  } catch {
    return fail("format", "DPoP token is not base64url");
  }
  if (raw.length < DPOP_BODY_LEN || raw[0] !== 1 || raw[1] !== 0) fail("format", "bad DPoP token");
  return raw;
}

/** borg_dpop_peek_device_id: unauthenticated signer lookup. */
export function peekDpopDeviceId(token: string): Uint8Array {
  return dpopDecode(token).slice(4, 20);
}

/** Replay set of live jtis (BorgJtiCache). */
export class JtiCache {
  private readonly seen = new Map<string, bigint>();
  constructor(private readonly maxEntries = 65536) {}

  /** Records jti until expiresMs; throws replay when it is already live. */
  checkInsert(jti: Uint8Array, expiresMs: bigint, nowMs: bigint): void {
    const k = base64UrlEncode(jti);
    const old = this.seen.get(k);
    if (old !== undefined && old >= nowMs) fail("replay", "DPoP jti replayed");
    if (old === undefined && this.seen.size >= this.maxEntries) {
      for (const [j, exp] of this.seen) if (exp < nowMs) this.seen.delete(j);
      if (this.seen.size >= this.maxEntries) fail("limit", "jti cache full");
    }
    this.seen.set(k, expiresMs);
  }
}

/** borg_dpop_verify: format, suite, bindings, time window, both signatures, then the replay set. */
export function verifyDpop(signer: Identity, token: string, hostId: Uint8Array, nowMs: number, replay: JtiCache, maxSkewMs = DPOP_DEFAULT_SKEW_MS): DpopClaims {
  const raw = dpopDecode(token);
  const suite = getLe16(raw, 2);
  const iat = getLe64(raw, 36);
  const exp = getLe64(raw, 44);
  const now = BigInt(Math.floor(nowMs));
  const skew = BigInt(maxSkewMs);
  if (suite !== SUITE_STANDARD || suite !== signer.suite) fail("suite", "DPoP suite mismatch");
  if (raw.length !== DPOP_BODY_LEN + SIGS) fail("format", "bad DPoP length");
  if (!ctEqual(raw.subarray(4, 20), signer.deviceId) || !ctEqual(raw.subarray(20, 36), hostId)) fail("auth", "DPoP device/host binding mismatch");
  if (exp <= iat || exp - iat > BigInt(DPOP_MAX_LIFETIME_MS)) fail("format", "bad DPoP lifetime");
  if (iat > now + skew) fail("skew", "DPoP issued in the future");
  if (now > exp + skew) fail("expired", "DPoP expired");
  const body = raw.subarray(0, DPOP_BODY_LEN);
  if (!dualVerify(signer, concat(DPOP_LABEL, body), raw.subarray(DPOP_BODY_LEN))) fail("auth", "DPoP signature verification failed");
  replay.checkInsert(raw.subarray(52, 68), exp + skew, now);
  return { suite, deviceId: raw.slice(4, 20), hostId: raw.slice(20, 36), iatMs: iat, expMs: exp, jti: raw.slice(52, 68) };
}
