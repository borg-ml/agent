import { BorgEventType as E, bytesToHex, Kind, NativeClientError, selectSessionBlocks, TurnState } from "@borg/client";
import { describe, expect, test } from "bun:test";
import { inboxRows, statusBanner } from "../src/models/inbox.ts";
import { configureAndCreateClient, getNativeBridge, NativeUnavailableError, requireNativeBridge } from "../src/native/bridge.ts";
import { deepLinkRoute, parseDeepLink } from "../src/native/deep_links.ts";
import { buildNativeConfig, buildRoutes, decodePairing, extractPairingUri, forgetHost, loadHost, MemorySecretStore, PairingInputError, saveHost } from "../src/native/pairing.ts";
import { cachedSession, FakeJsi, frames, md, pairingUri, PSK, ROOT, sidHex } from "./fixtures.ts";

const ID = { clientVersion: "borg-mobile/test", deviceName: "Borg test" };

describe("bridge + cold start", () => {
  test("availability check requires every JSI method", () => {
    expect(getNativeBridge({})).toBeUndefined();
    expect(getNativeBridge({ __borgNativeClient: { start() {} } })).toBeUndefined();
    const fake = new FakeJsi();
    expect(getNativeBridge({ __borgNativeClient: fake })).toBe(fake);
    expect(() => requireNativeBridge({})).toThrow(NativeUnavailableError);
  });

  test("hydrates the inbox and subscribed transcript from the SQLite cache before any network event", () => {
    const jsi = new FakeJsi();
    jsi.sessions = [cachedSession(1, "Refactor parser", 2000, true, 2, TurnState.running), cachedSession(2, "Docs", 1000, false)];
    jsi.cache(1, 2, [md("hello"), md("world")]);
    const client = configureAndCreateClient({ psk: PSK }, jsi);

    expect(jsi.log.slice(0, 2)).toEqual(["configure", "cachedSessions"]);
    expect(jsi.log).not.toContain("start");
    const snap = client.getSnapshot();
    expect(snap.link).toBe("disconnected");
    expect(inboxRows(snap, { nowMs: 3000 }).map((r) => [r.title, r.active])).toEqual([
      ["Refactor parser", true],
      ["Docs", false],
    ]);
    expect(selectSessionBlocks(snap, sidHex(1)).map((b) => (b.block.kind === "markdown" ? b.block.text : ""))).toEqual(["hello", "world"]);
    expect(statusBanner(snap)).toMatchObject({ tone: "warn", label: "Offline", outbox: 0 });

    void client.connect();
    expect(jsi.log.at(-1)).toBe("start");
    jsi.goOnline(2);
    expect(statusBanner(client.getSnapshot()).label).toBe("Syncing");
    jsi.live(1, 2);
    expect(statusBanner(client.getSnapshot())).toMatchObject({ label: "Connected", route: "tailscale" });
  });

  test("configure failure surfaces the engine status", () => {
    const jsi = new FakeJsi();
    jsi.configureRc = -7;
    expect(() => configureAndCreateClient({}, jsi)).toThrow(NativeClientError);
  });
});

describe("pairing", () => {
  test("decodes raw, borg://pair?uri= and borg://pair?p= codes identically, agreeing with the native decoder", () => {
    const uri = pairingUri();
    const forms = [uri, `  ${uri}\n`, `borg://pair?uri=${encodeURIComponent(uri)}`, `borg://pair?p=${uri.slice("borg-pair://v2/".length)}`];
    for (const f of forms) {
      const { preview, secrets } = decodePairing(f, new FakeJsi(), 1000);
      expect(secrets.pskHex).toBe(bytesToHex(PSK));
      expect(preview.profile).toMatchObject({ hostIdHex: sidHex(9), hostLabel: "studio", rootPubkeySha256Hex: bytesToHex(ROOT), pairedAtMs: 1000 });
      expect(preview.fingerprint).toBe(bytesToHex(ROOT).slice(0, 32).match(/.{4}/g)!.join(" "));
      expect(preview.routes.map((r) => r.route)).toEqual(["direct_lan", "tailscale", "thin_relay"]);
      expect(JSON.stringify(preview)).not.toContain(bytesToHex(PSK));
    }
  });

  test("rejects expired, tampered and foreign codes, and a native/JS decoder disagreement", () => {
    expect(() => decodePairing(pairingUri({ expiresMs: 500n }), undefined, 1000)).toThrow(PairingInputError);
    const uri = pairingUri();
    const tampered = uri.slice(0, 40) + (uri[40] === "A" ? "B" : "A") + uri.slice(41);
    expect(() => decodePairing(tampered)).toThrow();
    expect(() => extractPairingUri("https://example.com")).toThrow(PairingInputError);
    const lying = new FakeJsi();
    lying.decodePairingUri = (u) => ({ ...FakeJsi.prototype.decodePairingUri.call(lying, u), hostIdHex: sidHex(7) });
    expect(() => decodePairing(uri, lying)).toThrow(PairingInputError);
  });

  test("configure() gets psk, relay host id, suite and LAN / Tailscale / relay routes in BorgRoute order", () => {
    const { preview, secrets } = decodePairing(pairingUri());
    const cfg = buildNativeConfig(preview.profile, { pskHex: secrets.pskHex, deviceIdHex: sidHex(3) }, ID, new Set(["tailscale"]));
    expect(bytesToHex(cfg.psk as Uint8Array)).toBe(bytesToHex(PSK));
    expect(cfg).toMatchObject({ relayHostIdHex: sidHex(9), suite: 1, clientVersion: "borg-mobile/test", deviceName: "Borg test" });
    expect(cfg.routes).toEqual([
      { route: 1, host: "192.168.1.20", port: 7443, tls: true, enabled: true },
      { route: 2, host: "fd7a:115c:a1e0::1", port: 7443, tls: true, enabled: false },
      { route: 4, url: "wss://relay.borg.dev/v2/connect", enabled: true },
    ]);
    const jsi = new FakeJsi();
    configureAndCreateClient(cfg, jsi);
    expect(jsi.configs[0]).toBe(cfg);
    expect(buildRoutes({ lanHint: "nope", tailscaleHint: "", relayUrl: "quic://relay:443" })).toEqual([]);
    expect(buildRoutes({ lanHint: "host:0", tailscaleHint: "h:70000", relayUrl: "tls://relay.example:8443" })).toEqual([{ route: 4, url: "tls://relay.example:8443", enabled: true }]);
  });

  test("secret store round trip keeps the device id across re-pairing", async () => {
    const store = new MemorySecretStore();
    expect(await loadHost(store)).toBeUndefined();
    const { preview, secrets } = decodePairing(pairingUri());
    let minted = 0;
    const mint = () => (minted++, new Uint8Array(16).fill(0xab));
    const s1 = await saveHost(store, preview.profile, secrets.pskHex, mint);
    expect((await loadHost(store))!.secrets).toEqual(s1);
    await forgetHost(store);
    expect(await loadHost(store)).toBeUndefined();
    const s2 = await saveHost(store, preview.profile, secrets.pskHex, mint);
    expect([minted, s2.deviceIdHex]).toEqual([1, s1.deviceIdHex]);
  });
});

describe("deep links", () => {
  test("parses every borg:// link and rejects malformed ones", () => {
    const uri = pairingUri();
    const id = "0123456789abcdef0123456789ABCDEF";
    const cases: [string, string | undefined][] = [
      [`borg://pair?uri=${encodeURIComponent(uri)}`, `/pair?uri=${encodeURIComponent(uri)}`],
      [uri, `/pair?uri=${encodeURIComponent(uri)}`],
      [`borg://session/${id}`, `/session/${id.toLowerCase()}`],
      [`borg://approval/${id}/`, `/approvals?approval=${id.toLowerCase()}`],
      ["borg://diagnostics", "/diagnostics"],
      ["borg://session/xyz", undefined],
      ["borg://approval/", undefined],
      ["borg://pair?uri=https://evil", undefined],
      ["borg://diagnostics/extra", undefined],
      ["https://borg.dev/session/" + id, undefined],
      ["borg://unknown", undefined],
    ];
    for (const [url, route] of cases) {
      const link = parseDeepLink(url);
      expect(link ? deepLinkRoute(link) : undefined).toBe(route);
    }
  });
});

describe("engine events reach the inbox", () => {
  test("session summaries from the engine update rows live", () => {
    const jsi = new FakeJsi();
    const client = configureAndCreateClient({}, jsi);
    jsi.goOnline();
    jsi.frame(E.sessionSummary, Kind.SessionSummary, frames.summary(4, "Live one", 5000), { sessionIdHex: sidHex(4) });
    expect(inboxRows(client.getSnapshot(), { nowMs: 5000 }).map((r) => r.title)).toEqual(["Live one"]);
  });
});
