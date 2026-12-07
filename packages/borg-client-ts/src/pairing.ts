// borg-pair://v2/ QR URI codec, byte-for-byte compatible with native/borg_push
// (borg_pair_encode_uri / borg_pair_decode_uri).
//
// URI = "borg-pair://v2/" + base64url(body || tag4), tag4 = SHA-256(body)[0..4].
// Body (LE): version u16 | suite u16 | host_id 16 | root_pubkey_sha256 32 | psk 32 |
//   expires_ms u64 | 4 x (len u8 | bytes): relay_url, lan_hint, tailscale_hint, host_label.
import { sha256 } from "./sha256.ts";

export const PAIR_VERSION = 2;
export const PAIR_URI_PREFIX = "borg-pair://v2/";
export const PAIR_URI_MIN_LEN = 149;
export const PAIR_URI_MAX_LEN = 911;
export const PAIR_SUITE_STANDARD = 0x0001;
export const PAIR_SUITE_HIGH = 0x0002;

const FIXED_LEN = 92;
const TAG_LEN = 4;

export interface PairInfo {
  readonly version: number;
  readonly suite: number;
  readonly hostId: Uint8Array; // 16
  readonly rootPubkeySha256: Uint8Array; // 32
  readonly psk: Uint8Array; // 32, secret
  readonly expiresMs: bigint; // unix ms, non-zero; caller enforces expiry
  readonly relayUrl: string;
  readonly lanHint: string;
  readonly tailscaleHint: string;
  readonly hostLabel: string;
}

/** Codes mirror BORG_PUSH_ERR_*: arg -1, suite -2, auth -4 (integrity tag), format -8. */
export class PairError extends Error {
  constructor(readonly code: "arg" | "suite" | "auth" | "format", message: string) {
    super(message);
    this.name = "PairError";
  }
}

// ---- strict unpadded base64url (RFC 4648 section 5) ----------------------------------------

const B64 = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

function b64val(c: number): number {
  if (c >= 65 && c <= 90) return c - 65;
  if (c >= 97 && c <= 122) return c - 71;
  if (c >= 48 && c <= 57) return c + 4;
  if (c === 45) return 62;
  if (c === 95) return 63;
  return -1;
}

export function base64UrlEncode(b: Uint8Array): string {
  let s = "";
  let i = 0;
  for (; i + 3 <= b.length; i += 3) {
    const v = (b[i]! << 16) | (b[i + 1]! << 8) | b[i + 2]!;
    s += B64[v >> 18]! + B64[(v >> 12) & 63]! + B64[(v >> 6) & 63]! + B64[v & 63]!;
  }
  const rem = b.length - i;
  if (rem === 1) {
    const v = b[i]! << 16;
    s += B64[v >> 18]! + B64[(v >> 12) & 63]!;
  } else if (rem === 2) {
    const v = (b[i]! << 16) | (b[i + 1]! << 8);
    s += B64[v >> 18]! + B64[(v >> 12) & 63]! + B64[(v >> 6) & 63]!;
  }
  return s;
}

/** Rejects padding, whitespace, foreign characters, impossible lengths and non-canonical trailing bits. */
export function base64UrlDecode(s: string): Uint8Array {
  const n = s.length;
  if (n % 4 === 1) throw new PairError("format", "invalid base64url length");
  const v = new Uint8Array(n);
  for (let i = 0; i < n; i++) {
    const x = b64val(s.charCodeAt(i));
    if (x < 0) throw new PairError("format", "invalid base64url character");
    v[i] = x;
  }
  const rem = n % 4;
  if ((rem === 2 && v[n - 1]! & 0x0f) || (rem === 3 && v[n - 1]! & 0x03))
    throw new PairError("format", "non-canonical base64url trailing bits");
  const out = new Uint8Array(Math.floor(n / 4) * 3 + (rem ? rem - 1 : 0));
  let o = 0;
  let i = 0;
  for (; i + 4 <= n; i += 4) {
    const x = (v[i]! << 18) | (v[i + 1]! << 12) | (v[i + 2]! << 6) | v[i + 3]!;
    out[o++] = x >> 16;
    out[o++] = (x >> 8) & 0xff;
    out[o++] = x & 0xff;
  }
  if (rem >= 2) {
    let x = (v[i]! << 18) | (v[i + 1]! << 12);
    if (rem === 3) x |= v[i + 2]! << 6;
    out[o++] = x >> 16;
    if (rem === 3) out[o++] = (x >> 8) & 0xff;
  }
  return out;
}

// ---- string fields ---------------------------------------------------------------------------

type FieldKind = "url" | "hint" | "label";
const FIELDS: readonly { key: "relayUrl" | "lanHint" | "tailscaleHint" | "hostLabel"; size: number; kind: FieldKind }[] = [
  { key: "relayUrl", size: 256, kind: "url" },
  { key: "lanHint", size: 128, kind: "hint" },
  { key: "tailscaleHint", size: 128, kind: "hint" },
  { key: "hostLabel", size: 64, kind: "label" },
];

/** Strict UTF-8 without NUL, C0, DEL or C1 controls (borg_push utf8_ok with allow_ctl = 0). */
function labelOk(s: Uint8Array): boolean {
  let i = 0;
  while (i < s.length) {
    const c = s[i]!;
    if (c < 0x80) {
      if (c < 0x20 || c === 0x7f) return false;
      i++;
      continue;
    }
    let need: number, cp: number, min: number;
    if ((c & 0xe0) === 0xc0) [need, cp, min] = [1, c & 0x1f, 0x80];
    else if ((c & 0xf0) === 0xe0) [need, cp, min] = [2, c & 0x0f, 0x800];
    else if ((c & 0xf8) === 0xf0) [need, cp, min] = [3, c & 0x07, 0x10000];
    else return false;
    if (s.length - i - 1 < need) return false;
    for (let k = 1; k <= need; k++) {
      const d = s[i + k]!;
      if ((d & 0xc0) !== 0x80) return false;
      cp = (cp << 6) | (d & 0x3f);
    }
    if (cp < min || cp > 0x10ffff || (cp >= 0xd800 && cp <= 0xdfff) || cp < 0xa0) return false;
    i += need + 1;
  }
  return true;
}

function fieldOk(b: Uint8Array, kind: FieldKind): boolean {
  if (kind === "label") return labelOk(b);
  for (const c of b) {
    if (kind === "url") {
      if (c < 0x21 || c > 0x7e) return false;
    } else if (
      !((c >= 48 && c <= 57) || (c >= 97 && c <= 122) || (c >= 65 && c <= 90) || c === 46 || c === 58 || c === 45 || c === 91 || c === 93)
    ) {
      return false;
    }
  }
  return true;
}

function utf8Encode(s: string): Uint8Array {
  // Lone surrogates would silently become U+FFFD; reject them instead.
  for (let i = 0; i < s.length; i++) {
    const c = s.charCodeAt(i);
    if (c >= 0xd800 && c <= 0xdbff) {
      const d = s.charCodeAt(i + 1);
      if (!(d >= 0xdc00 && d <= 0xdfff)) throw new PairError("arg", "lone surrogate in string field");
      i++;
    } else if (c >= 0xdc00 && c <= 0xdfff) {
      throw new PairError("arg", "lone surrogate in string field");
    }
  }
  return new TextEncoder().encode(s);
}

const suiteOk = (s: number): boolean => s === PAIR_SUITE_STANDARD || s === PAIR_SUITE_HIGH;

// ---- URI -----------------------------------------------------------------------------------

/** Deterministic encoder. The URI embeds the PSK: treat it as a secret. */
export function encodePairingUri(info: PairInfo): string {
  if (info.version !== PAIR_VERSION || info.expiresMs <= 0n || info.expiresMs >= 1n << 64n)
    throw new PairError("arg", "version must be 2 and expiresMs a non-zero u64");
  if (!suiteOk(info.suite)) throw new PairError("suite", `unsupported suite ${info.suite}`);
  if (info.hostId.length !== 16 || info.rootPubkeySha256.length !== 32 || info.psk.length !== 32)
    throw new PairError("arg", "hostId/rootPubkeySha256/psk have wrong length");
  const strs = FIELDS.map((f) => {
    const b = utf8Encode(info[f.key]);
    if (b.length >= f.size || !fieldOk(b, f.kind)) throw new PairError("arg", `invalid ${f.key}`);
    return b;
  });
  const bodyLen = FIXED_LEN + strs.reduce((n, b) => n + 1 + b.length, 0);
  const bin = new Uint8Array(bodyLen + TAG_LEN);
  const dv = new DataView(bin.buffer);
  dv.setUint16(0, info.version, true);
  dv.setUint16(2, info.suite, true);
  bin.set(info.hostId, 4);
  bin.set(info.rootPubkeySha256, 20);
  bin.set(info.psk, 52);
  dv.setBigUint64(84, info.expiresMs, true);
  let o = FIXED_LEN;
  for (const b of strs) {
    bin[o++] = b.length;
    bin.set(b, o);
    o += b.length;
  }
  bin.set(sha256(bin.subarray(0, bodyLen)).subarray(0, TAG_LEN), bodyLen);
  const uri = PAIR_URI_PREFIX + base64UrlEncode(bin);
  bin.fill(0);
  return uri;
}

/** Strict synchronous parser; throws PairError (auth = integrity tag mismatch). */
export function decodePairingUri(uri: string): PairInfo {
  if (uri.length < PAIR_URI_MIN_LEN || uri.length > PAIR_URI_MAX_LEN) throw new PairError("format", "bad pairing URI length");
  if (!uri.startsWith(PAIR_URI_PREFIX)) throw new PairError("format", "not a borg-pair://v2/ URI");
  let bin: Uint8Array;
  try {
    bin = base64UrlDecode(uri.slice(PAIR_URI_PREFIX.length));
  } catch {
    throw new PairError("format", "invalid base64url payload");
  }
  try {
    if (bin.length < FIXED_LEN + 4 + TAG_LEN) throw new PairError("format", "pairing payload too short");
    const body = bin.length - TAG_LEN;
    const tag = sha256(bin.subarray(0, body));
    let diff = 0;
    for (let i = 0; i < TAG_LEN; i++) diff |= tag[i]! ^ bin[body + i]!;
    if (diff !== 0) throw new PairError("auth", "pairing URI integrity tag mismatch");
    const dv = new DataView(bin.buffer, bin.byteOffset, bin.byteLength);
    const version = dv.getUint16(0, true);
    if (version !== PAIR_VERSION) throw new PairError("format", `unsupported pairing version ${version}`);
    const suite = dv.getUint16(2, true);
    if (!suiteOk(suite)) throw new PairError("suite", `unsupported suite ${suite}`);
    const expiresMs = dv.getBigUint64(84, true);
    if (expiresMs === 0n) throw new PairError("format", "expiresMs is zero");
    const strs: string[] = [];
    let o = FIXED_LEN;
    for (const f of FIELDS) {
      if (o >= body) throw new PairError("format", "truncated string fields");
      const len = bin[o++]!;
      if (len >= f.size || len > body - o) throw new PairError("format", `${f.key} too long`);
      const b = bin.subarray(o, o + len);
      if (!fieldOk(b, f.kind)) throw new PairError("format", `invalid ${f.key}`);
      strs.push(new TextDecoder().decode(b));
      o += len;
    }
    if (o !== body) throw new PairError("format", "trailing bytes in pairing payload");
    return {
      version,
      suite,
      hostId: bin.slice(4, 20),
      rootPubkeySha256: bin.slice(20, 52),
      psk: bin.slice(52, 84),
      expiresMs,
      relayUrl: strs[0]!,
      lanHint: strs[1]!,
      tailscaleHint: strs[2]!,
      hostLabel: strs[3]!,
    };
  } finally {
    bin.fill(0);
  }
}

export function isPairingExpired(info: PairInfo, nowMs: number = Date.now()): boolean {
  return BigInt(Math.floor(nowMs)) >= info.expiresMs;
}

/** Best-effort wipe of the secret material in a decoded PairInfo. */
export function wipePairInfo(info: PairInfo): void {
  info.psk.fill(0);
  info.hostId.fill(0);
  info.rootPubkeySha256.fill(0);
}
