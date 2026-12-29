import { describe, expect, test } from "bun:test";
import { parseInvite } from "../guest/invite.ts";
import {
  base64UrlDecode,
  base64UrlEncode,
  decodePairingUri,
  encodePairingUri,
  PAIR_URI_MAX_LEN,
  PAIR_URI_MIN_LEN,
  PAIR_URI_PREFIX,
  PairError,
  type PairInfo,
} from "../src/pairing.ts";
import { sha256 } from "../src/sha256.ts";
import { bytesToHex } from "../src/uuidv7.ts";

const seq = (n: number, from: number) => new Uint8Array(n).map((_, i) => from + i);

// Same fixed vectors as tests/native/pair_vector.c; URIs produced by native/borg_push.
const FULL: PairInfo = {
  version: 2,
  suite: 2,
  hostId: seq(16, 0),
  rootPubkeySha256: seq(32, 0x20),
  psk: seq(32, 0x40),
  expiresMs: 1790000000123n,
  relayUrl: "https://relay.borg.example/v2",
  lanHint: "192.168.1.42:7443",
  tailscaleHint: "[fd7a:115c:a1e0::1]:7443",
  hostLabel: "Ana\u2019s MacBook \u{1F4BB}",
};
const MINIMAL: PairInfo = { ...FULL, suite: 1, relayUrl: "", lanHint: "", tailscaleHint: "", hostLabel: "" };
const NATIVE_FULL =
  "borg-pair://v2/AgACAAABAgMEBQYHCAkKCwwNDg8gISIjJCUmJygpKissLS4vMDEyMzQ1Njc4OTo7PD0-P0BBQkNERUZHSElKS0xNTk9QUVJTVFVWV1hZWltcXV5fe2xQxKABAAAdaHR0cHM6Ly9yZWxheS5ib3JnLmV4YW1wbGUvdjIRMTkyLjE2OC4xLjQyOjc0NDMYW2ZkN2E6MTE1YzphMWUwOjoxXTo3NDQzFEFuYeKAmXMgTWFjQm9vayDwn5K7O-SMGQ";
const NATIVE_MINIMAL =
  "borg-pair://v2/AgABAAABAgMEBQYHCAkKCwwNDg8gISIjJCUmJygpKissLS4vMDEyMzQ1Njc4OTo7PD0-P0BBQkNERUZHSElKS0xNTk9QUVJTVFVWV1hZWltcXV5fe2xQxKABAAAAAAAACmlvnw";

const flip = (uri: string, i: number) => uri.slice(0, i) + (uri[i] === "A" ? "B" : "A") + uri.slice(i + 1);
const code = (fn: () => unknown): string => {
  try {
    fn();
    return "ok";
  } catch (e) {
    return e instanceof PairError ? e.code : `other:${(e as Error).message}`;
  }
};

describe("SHA-256 and base64url", () => {
  test("SHA-256 known answers", () => {
    const t = (s: string) => bytesToHex(sha256(new TextEncoder().encode(s)));
    expect(t("")).toBe("e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
    expect(t("abc")).toBe("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    expect(t("abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq")).toBe("248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1");
    expect(bytesToHex(sha256(new Uint8Array(1_000_000).fill(0x61)))).toBe("cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0");
  });

  test("strict unpadded base64url (borg_push test vectors)", () => {
    for (let n = 0; n < 40; n++) {
      const b = seq(n, 200);
      const s = base64UrlEncode(b);
      expect(/[+/=]/.test(s)).toBeFalse();
      expect(bytesToHex(base64UrlDecode(s))).toBe(bytesToHex(b));
    }
    for (const bad of ["QQ==", "Q+", "QR", "QUJDR", "QU I", " QUI", "QUI\n"]) expect(code(() => base64UrlDecode(bad))).toBe("format");
    expect(new TextDecoder().decode(base64UrlDecode("QUI"))).toBe("AB");
  });
});

test("guest links bind one canonical session and mode to the serving WSS authority", () => {
  const host = "relay.example:7443";
  const link = (relayUrl: string) => "#v=1&session=01945000-0000-7000-8000-0123456789ab&mode=view&invite=" +
    encodeURIComponent(encodePairingUri({ ...MINIMAL, relayUrl }));
  const good = link(`wss://${host}`);
  expect(parseInvite(good, host)).toMatchObject({ chat: false, session: "019450000000700080000123456789ab" });
  expect(parseInvite(good.replace("mode=view", "mode=chat"), host)?.chat).toBeTrue();
  for (const bad of [good + "&mode=chat", good.replace("-7000-", ""), good.replace("v=1", "v=2"),
    link(`ws://${host}`), link("wss://relay.example"), link(`wss://other@${host}`), link(`wss://${host}/other`),
    link(`wss://${host}?secret`), link("wss://elsewhere.example:7443")]) {
    expect(parseInvite(bad, host)).toBeUndefined();
  }
});

describe("borg-pair://v2/ URI", () => {
  test("byte-for-byte identical to native/borg_push golden vectors", () => {
    expect(encodePairingUri(FULL)).toBe(NATIVE_FULL);
    expect(encodePairingUri(MINIMAL)).toBe(NATIVE_MINIMAL);
    expect(NATIVE_MINIMAL.length).toBe(PAIR_URI_MIN_LEN);
    expect(decodePairingUri(NATIVE_FULL)).toEqual(FULL);
    expect(decodePairingUri(NATIVE_MINIMAL)).toEqual(MINIMAL);
  });

  test("max-size fields hit the native max URI length", () => {
    const max = { ...FULL, relayUrl: "u".repeat(255), lanHint: "1".repeat(127), tailscaleHint: "2".repeat(127), hostLabel: "L".repeat(63) };
    const uri = encodePairingUri(max);
    expect(uri.length).toBe(PAIR_URI_MAX_LEN);
    expect(decodePairingUri(uri)).toEqual(max);
    expect(code(() => encodePairingUri({ ...max, hostLabel: "L".repeat(64) }))).toBe("arg");
  });

  test("encode-side validation mirrors borg_pair_encode_uri", () => {
    expect(code(() => encodePairingUri({ ...FULL, hostLabel: "line\nbreak" }))).toBe("arg");
    expect(code(() => encodePairingUri({ ...FULL, hostLabel: "c1\u0085" }))).toBe("arg");
    expect(code(() => encodePairingUri({ ...FULL, hostLabel: "bad\uD800" }))).toBe("arg");
    expect(code(() => encodePairingUri({ ...FULL, lanHint: "1.2.3.4:80/x" }))).toBe("arg");
    expect(code(() => encodePairingUri({ ...FULL, relayUrl: "https://a b" }))).toBe("arg");
    expect(code(() => encodePairingUri({ ...FULL, suite: 0 }))).toBe("suite");
    expect(code(() => encodePairingUri({ ...FULL, version: 1 }))).toBe("arg");
    expect(code(() => encodePairingUri({ ...FULL, expiresMs: 0n }))).toBe("arg");
  });

  test("tamper, truncation, trailing data, bad scheme and bad base64url are rejected", () => {
    const pre = PAIR_URI_PREFIX.length;
    for (let i = pre; i < NATIVE_FULL.length; i++) expect(code(() => decodePairingUri(flip(NATIVE_FULL, i)))).not.toBe("ok");
    // Flipping a body character with canonical bits intact fails the integrity tag specifically.
    expect(code(() => decodePairingUri(flip(NATIVE_FULL, pre + 40)))).toBe("auth");
    for (let len = 0; len < NATIVE_FULL.length; len++) expect(code(() => decodePairingUri(NATIVE_FULL.slice(0, len)))).not.toBe("ok");
    expect(code(() => decodePairingUri(NATIVE_FULL + "AAAA"))).not.toBe("ok");
    expect(code(() => decodePairingUri(NATIVE_FULL.replace("v2/", "v3/")))).toBe("format");
    expect(code(() => decodePairingUri("https://x"))).toBe("format");
    expect(code(() => decodePairingUri(NATIVE_FULL.slice(0, -1) + "="))).toBe("format");
    expect(code(() => decodePairingUri(NATIVE_FULL.slice(0, 60) + "+" + NATIVE_FULL.slice(61)))).toBe("format");
    expect(code(() => decodePairingUri(NATIVE_FULL.slice(0, 60) + " " + NATIVE_FULL.slice(61)))).toBe("format");
    expect(code(() => decodePairingUri(PAIR_URI_PREFIX + "A".repeat(PAIR_URI_MAX_LEN)))).toBe("format");
  });
});

// Live cross-check: compile native/borg_push from source with a tiny driver and exchange URIs.
const cc = Bun.which("cc");
describe("native borg_push interop", () => {
  test.skipIf(!cc || process.env.BORG_SKIP_NATIVE === "1")(
    "native encodes the fixed vectors identically and decodes TS-encoded URIs",
    () => {
      const root = new URL("../../../", import.meta.url).pathname;
      const bin = `${new URL(".", import.meta.url).pathname}native/.pair_vector_${Date.now()}`;
      const build = Bun.spawnSync([cc!, "-std=c11", "-O1", `-I${root}native/borg_push`, `${root}packages/borg-client-ts/tests/native/pair_vector.c`, `${root}native/borg_push/borg_push.c`, "-lcrypto", "-o", bin]);
      expect(new TextDecoder().decode(build.stderr)).toBe("");
      expect(build.exitCode).toBe(0);
      try {
        const run = (...args: string[]) => new TextDecoder().decode(Bun.spawnSync([bin, ...args]).stdout).trimEnd().split("\n");
        expect(run("encode")).toEqual([encodePairingUri(FULL), encodePairingUri(MINIMAL)]);
        const info: PairInfo = {
          version: 2,
          suite: 1,
          hostId: crypto.getRandomValues(new Uint8Array(16)),
          rootPubkeySha256: crypto.getRandomValues(new Uint8Array(32)),
          psk: crypto.getRandomValues(new Uint8Array(32)),
          expiresMs: 1_800_000_000_000n,
          relayUrl: "wss://relay.example/x?y=1",
          lanHint: "10.0.0.2:7443",
          tailscaleHint: "",
          hostLabel: "studio \u00e9\u4e2d",
        };
        const uri = encodePairingUri(info);
        expect(run("decode", uri)).toEqual([
          "0",
          "2",
          "1",
          bytesToHex(info.hostId),
          bytesToHex(info.rootPubkeySha256),
          bytesToHex(info.psk),
          "1800000000000",
          info.relayUrl,
          info.lanHint,
          "",
          info.hostLabel,
        ]);
        expect(run("decode", flip(uri, PAIR_URI_PREFIX.length + 40))[0]).toBe("-4");
      } finally {
        Bun.spawnSync(["rm", "-f", bin]);
      }
    },
    30_000,
  );
});
