// RFC 9562 UUIDv7: 48-bit Unix ms | ver 7 | 12-bit rand_a | variant 0b10 | 62-bit rand_b.
// rand_a is a per-process counter seeded randomly each millisecond (RFC 9562 section 6.2,
// method 1), so ids from one client are strictly increasing even within a millisecond.
// Uses Web Crypto getRandomValues (browsers, Bun, Node >= 19, React Native with a
// getRandomValues polyfill such as react-native-get-random-values or expo-crypto).

let lastMs = -1;
let counter = 0;

export function randomBytes(n: number): Uint8Array {
  const c = (globalThis as { crypto?: { getRandomValues?<T extends ArrayBufferView>(a: T): T } }).crypto;
  if (!c?.getRandomValues) throw new Error("crypto.getRandomValues is unavailable; install a getRandomValues polyfill");
  return c.getRandomValues(new Uint8Array(n));
}

export function generateUuidV7(nowMs: number = Date.now()): Uint8Array {
  const b = randomBytes(16);
  let ms = Math.max(Math.floor(nowMs), lastMs);
  if (ms === lastMs) {
    counter++;
    if (counter > 0xfff) {
      ms++;
      counter = ((b[6]! << 8) | b[7]!) & 0x7ff;
    }
  } else {
    counter = ((b[6]! << 8) | b[7]!) & 0x7ff;
  }
  lastMs = ms;
  let t = ms;
  for (let i = 5; i >= 0; i--) {
    b[i] = t % 256;
    t = Math.floor(t / 256);
  }
  b[6] = 0x70 | (counter >> 8);
  b[7] = counter & 0xff;
  b[8] = 0x80 | (b[8]! & 0x3f);
  return b;
}

export function isUuidV7(b: Uint8Array): boolean {
  return b.length === 16 && b[6]! >> 4 === 7 && (b[8]! & 0xc0) === 0x80;
}

/** Unix ms embedded in a UUIDv7. */
export function uuidV7Timestamp(b: Uint8Array): number {
  let t = 0;
  for (let i = 0; i < 6; i++) t = t * 256 + b[i]!;
  return t;
}

export function bytesToHex(b: Uint8Array): string {
  let s = "";
  for (const x of b) s += (x < 16 ? "0" : "") + x.toString(16);
  return s;
}

export function hexToBytes(hex: string): Uint8Array {
  const h = hex.replace(/-/g, "");
  if (h.length % 2 !== 0 || !/^[0-9a-fA-F]*$/.test(h)) throw new Error("invalid hex");
  const out = new Uint8Array(h.length / 2);
  for (let i = 0; i < out.length; i++) out[i] = parseInt(h.slice(2 * i, 2 * i + 2), 16);
  return out;
}

/** Canonical 8-4-4-4-12 form. */
export function uuidToString(b: Uint8Array): string {
  const h = bytesToHex(b);
  return `${h.slice(0, 8)}-${h.slice(8, 12)}-${h.slice(12, 16)}-${h.slice(16, 20)}-${h.slice(20)}`;
}
