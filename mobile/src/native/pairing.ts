// Host pairing: borg-pair://v2/ decoding (checked by both @borg/client and libborg_push),
// the persisted host profile + secrets, and the engine route configuration built from it.
import { bytesToHex, decodePairingUri, hexToBytes, isPairingExpired, PAIR_SUITE_HIGH, PAIR_URI_PREFIX, ROUTE_KINDS, wipePairInfo, type RouteKind } from "@borg/client";
import type { BorgJsiGlobal, BorgNativeConfig, BorgRouteConfig } from "./bridge.ts";

/** Async key/value secret storage: expo-secure-store on device, MemorySecretStore in tests. */
export interface SecretStore {
  getItem(key: string): Promise<string | null>;
  setItem(key: string, value: string): Promise<void>;
  deleteItem(key: string): Promise<void>;
}

export class MemorySecretStore implements SecretStore {
  readonly items = new Map<string, string>();
  async getItem(key: string): Promise<string | null> {
    return this.items.get(key) ?? null;
  }
  async setItem(key: string, value: string): Promise<void> {
    this.items.set(key, value);
  }
  async deleteItem(key: string): Promise<void> {
    this.items.delete(key);
  }
}

/** Non-secret facts about the paired host, shown in the UI. */
export interface HostProfile {
  readonly hostIdHex: string;
  readonly hostLabel: string;
  readonly suite: number;
  readonly rootPubkeySha256Hex: string;
  readonly relayUrl: string;
  readonly lanHint: string;
  readonly tailscaleHint: string;
  readonly pairedAtMs: number;
}

export interface HostSecrets {
  readonly pskHex: string;
  /** This device's 16-byte id (push-wake envelopes are sealed to it). */
  readonly deviceIdHex: string;
}

export interface PairingPreview {
  readonly profile: HostProfile;
  /** Grouped root key fingerprint the user compares with the host's display. */
  readonly fingerprint: string;
  readonly suiteLabel: string;
  readonly expiresMs: number;
  readonly routes: readonly { readonly route: RouteKind; readonly endpoint: string }[];
}

export class PairingInputError extends Error {
  constructor(message: string) {
    super(message);
    this.name = "PairingInputError";
  }
}

const KEY_PROFILE = "borg.host.profile";
const KEY_PSK = "borg.host.psk";
const KEY_DEVICE = "borg.device.id";

/**
 * Accepts a raw borg-pair://v2/ URI, borg://pair?uri=<encoded URI>, or borg://pair?p=<payload>
 * (scanned or pasted, surrounding whitespace ignored) and returns the borg-pair URI.
 */
export function extractPairingUri(input: string): string {
  const s = input.trim();
  if (s.startsWith(PAIR_URI_PREFIX)) return s;
  const m = /^borg:\/\/pair\/?\?(.*)$/i.exec(s);
  if (m) {
    const q = new URLSearchParams(m[1]);
    const uri = q.get("uri");
    if (uri?.startsWith(PAIR_URI_PREFIX)) return uri;
    const p = q.get("p");
    if (p) return PAIR_URI_PREFIX + p;
  }
  throw new PairingInputError("Not a Borg pairing code");
}

export function formatFingerprint(hex: string, groups = 8): string {
  return (hex.slice(0, groups * 4).match(/.{4}/g) ?? []).join(" ");
}

export const suiteLabel = (suite: number): string => (suite === PAIR_SUITE_HIGH ? "X448MLKEM1024 + ML-DSA-87" : "X25519MLKEM768 + ML-DSA-65");

/** "host:port" / "[v6]:port" as libborg_client parses LAN and Tailscale hints. */
export function parseHostPort(hint: string): { host: string; port: number } | undefined {
  const m = /^(?:\[([0-9a-fA-F:.]+)\]|([^:\[\]]+)):(\d{1,5})$/.exec(hint);
  if (!m) return undefined;
  const port = Number(m[3]);
  if (port < 1 || port > 65535) return undefined;
  return { host: (m[1] ?? m[2])!, port };
}

const RELAY_SCHEMES = new Set(["wss", "https", "ws", "http", "tls", "tcp"]);
const routeIndex = (r: RouteKind): number => ROUTE_KINDS.indexOf(r);

/**
 * routes[] for configure(): direct LAN and Tailscale from host:port hints, the thin relay from
 * its URL (wss/https/ws/http WebSocket, tls/tcp raw stream). Unusable hints are skipped.
 */
export function buildRoutes(profile: Pick<HostProfile, "lanHint" | "tailscaleHint" | "relayUrl">, disabled: ReadonlySet<RouteKind> = new Set()): BorgRouteConfig[] {
  const out: BorgRouteConfig[] = [];
  const hostPort = (kind: RouteKind, hint: string) => {
    const hp = hint ? parseHostPort(hint) : undefined;
    if (hp) out.push({ route: routeIndex(kind), host: hp.host, port: hp.port, tls: true, enabled: !disabled.has(kind) });
  };
  hostPort("direct_lan", profile.lanHint);
  hostPort("tailscale", profile.tailscaleHint);
  const scheme = /^([a-z]+):\/\//i.exec(profile.relayUrl)?.[1]?.toLowerCase();
  if (scheme && RELAY_SCHEMES.has(scheme)) out.push({ route: routeIndex("thin_relay"), url: profile.relayUrl, enabled: !disabled.has("thin_relay") });
  return out;
}

export interface ClientIdentity {
  readonly clientVersion: string;
  readonly deviceName: string;
  readonly dbPath?: string;
}

/** The engine config for a paired host (same path on first pairing and every cold start). */
export function buildNativeConfig(profile: HostProfile, secrets: HostSecrets, id: ClientIdentity, disabled?: ReadonlySet<RouteKind>): BorgNativeConfig {
  return {
    psk: hexToBytes(secrets.pskHex),
    relayHostIdHex: profile.hostIdHex,
    suite: profile.suite,
    clientVersion: id.clientVersion,
    deviceName: id.deviceName,
    ...(id.dbPath !== undefined ? { dbPath: id.dbPath } : {}),
    routes: buildRoutes(profile, disabled),
  };
}

/**
 * Decodes a pairing code. @borg/client validates it (integrity tag, suite, fields, expiry); when
 * the native module is present libborg_push must agree on host id and root key hash.
 */
export function decodePairing(input: string, bridge?: BorgJsiGlobal, nowMs: number = Date.now()): { preview: PairingPreview; secrets: { pskHex: string } } {
  const uri = extractPairingUri(input);
  const info = decodePairingUri(uri);
  try {
    if (isPairingExpired(info, nowMs)) throw new PairingInputError("This pairing code has expired; generate a new one on the host");
    const hostIdHex = bytesToHex(info.hostId);
    const rootHex = bytesToHex(info.rootPubkeySha256);
    if (bridge) {
      const n = bridge.decodePairingUri(uri);
      new Uint8Array(n.psk).fill(0);
      if (n.hostIdHex !== hostIdHex || n.rootPubkeySha256Hex !== rootHex) throw new PairingInputError("Native pairing decoder disagrees; refusing to pair");
    }
    const profile: HostProfile = {
      hostIdHex,
      hostLabel: info.hostLabel || "Borg host",
      suite: info.suite,
      rootPubkeySha256Hex: rootHex,
      relayUrl: info.relayUrl,
      lanHint: info.lanHint,
      tailscaleHint: info.tailscaleHint,
      pairedAtMs: nowMs,
    };
    const routes = [
      ...(info.lanHint ? [{ route: "direct_lan" as const, endpoint: info.lanHint }] : []),
      ...(info.tailscaleHint ? [{ route: "tailscale" as const, endpoint: info.tailscaleHint }] : []),
      ...(info.relayUrl ? [{ route: "thin_relay" as const, endpoint: info.relayUrl }] : []),
    ];
    return {
      preview: { profile, fingerprint: formatFingerprint(rootHex), suiteLabel: suiteLabel(info.suite), expiresMs: Number(info.expiresMs), routes },
      secrets: { pskHex: bytesToHex(info.psk) },
    };
  } finally {
    wipePairInfo(info);
  }
}

export async function loadHost(store: SecretStore): Promise<{ profile: HostProfile; secrets: HostSecrets } | undefined> {
  const [p, psk, device] = await Promise.all([store.getItem(KEY_PROFILE), store.getItem(KEY_PSK), store.getItem(KEY_DEVICE)]);
  if (!p || !psk || !device) return undefined;
  return { profile: JSON.parse(p) as HostProfile, secrets: { pskHex: psk, deviceIdHex: device } };
}

/** Persists the paired host; the device id is created once and survives re-pairing. */
export async function saveHost(store: SecretStore, profile: HostProfile, pskHex: string, newDeviceId: () => Uint8Array): Promise<HostSecrets> {
  let device = await store.getItem(KEY_DEVICE);
  if (!device) {
    device = bytesToHex(newDeviceId());
    await store.setItem(KEY_DEVICE, device);
  }
  await store.setItem(KEY_PSK, pskHex);
  await store.setItem(KEY_PROFILE, JSON.stringify(profile));
  return { pskHex, deviceIdHex: device };
}

export async function forgetHost(store: SecretStore): Promise<void> {
  await Promise.all([store.deleteItem(KEY_PROFILE), store.deleteItem(KEY_PSK)]);
}
