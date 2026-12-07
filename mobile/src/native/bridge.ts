// Typed access to the JSI host object that mobile/modules/borg-native-client installs at
// globalThis.__borgNativeClient. libborg_client owns the handshake, outbox, PQC and SQLite cache;
// this file only configures it and wraps it in @borg/client's NativeBorgClient.
import { NativeBorgClient, NativeClientError, type BorgNativeBridge, type Clock } from "@borg/client";

export type Bytes = ArrayBuffer | Uint8Array;

/** One routes[] entry of configure(); `route` is the BorgRoute index (ROUTE_KINDS order). */
export interface BorgRouteConfig {
  readonly route: number;
  readonly url?: string;
  readonly host?: string;
  readonly port?: number;
  readonly sni?: string;
  readonly caFile?: string;
  readonly tls?: boolean;
  readonly websocket?: boolean;
  readonly path?: string;
  readonly enabled?: boolean;
}

export interface BorgNativeConfig {
  readonly dbPath?: string;
  readonly pairingUri?: string;
  readonly identityPrivate?: Bytes;
  /** Omit for first contact: hostId + rootPubkeySha256 from the pairing QR authenticate the host. */
  readonly serverIdentityPublic?: Bytes;
  /** 16-byte host id from the pairing QR. */
  readonly hostId?: Bytes;
  /** 32-byte SHA-256 of the host's pairing root key, from the pairing QR. */
  readonly rootPubkeySha256?: Bytes;
  readonly rootPublic?: Bytes;
  readonly serverCertSig?: Bytes;
  readonly psk?: Bytes;
  readonly clientVersion?: string;
  readonly deviceName?: string;
  readonly caFile?: string;
  readonly platform?: number;
  readonly suite?: number;
  readonly connectTimeoutMs?: number;
  readonly backoffBaseMs?: number;
  readonly backoffMaxMs?: number;
  readonly dpopTtlMs?: number;
  readonly renderCaps?: number;
  /** Base-10 u64. */
  readonly jitterSeed?: string;
  readonly relayHostIdHex?: string;
  readonly routes?: readonly BorgRouteConfig[];
}

/** decodePairingUri() result; psk is secret. */
export interface NativePairing {
  readonly version: number;
  readonly suite: number;
  readonly hostIdHex: string;
  readonly rootPubkeySha256Hex: string;
  readonly psk: ArrayBuffer;
  /** Base-10 u64. */
  readonly expiresMs: string;
  readonly relayUrl: string;
  readonly lanHint: string;
  readonly tailscaleHint: string;
  readonly hostLabel: string;
}

/** openPushWake() result (BorgPushWakePayload); u64s as base-10 strings, "" for no session. */
export interface NativePushWake {
  readonly version: number;
  readonly kind: number;
  readonly priority: number;
  readonly hostIdHex: string;
  readonly sessionIdHex: string;
  readonly seq: string;
  readonly approvalId: string;
  readonly createdMs: string;
}

/** generateIdentity() result; identityPrivate is keychain-only secret material. */
export interface NativeIdentity {
  readonly identityPrivate: ArrayBuffer;
  readonly identityPublic: ArrayBuffer;
  readonly deviceIdHex: string;
}

export interface BorgJsiGlobal extends BorgNativeBridge {
  configure(config: BorgNativeConfig): number;
  decodePairingUri(uri: string): NativePairing;
  openPushWake(psk: Bytes, deviceIdHex: string, blob: Bytes | string): NativePushWake;
  /** Fresh PQC device identity for `suite` (default 1) bound to deviceIdHex (random when omitted). */
  generateIdentity(suite?: number, deviceIdHex?: string): NativeIdentity;
}

/** OS integrations of the BorgNativeClient TurboModule (modules/borg-native-client NativeBorgNativeClient.ts). */
export interface NativeOsModule {
  /** Installs globalThis.__borgNativeClient (legacy bridge; bridgeless installs it automatically). */
  install(): boolean;
  /** Pairing PSK + device id for push-wake decryption while the app is killed; ("", "") clears them. */
  setPushWakeKeys(pskBase64: string, deviceIdHex: string): Promise<boolean>;
  updateStatusWidget(sessionTitle: string, turnState: number, activeSessions: number, pendingApprovals: number): void;
  updateLiveActivity(sessionIdHex: string, title: string, turnState: number, subagents: number, pendingApprovals: number): void;
  endLiveActivity(sessionIdHex: string): void;
}

const METHODS = [
  "configure",
  "start",
  "stop",
  "notifyNetworkChange",
  "setRoute",
  "enqueueCommand",
  "subscribe",
  "unsubscribe",
  "requestSnapshot",
  "cachedSessions",
  "cachedBlocks",
  "stats",
  "setListener",
  "decodePairingUri",
  "openPushWake",
  "generateIdentity",
] as const;

// Loaded lazily so headless tests (no react-native install) and web never evaluate it.
declare const require: (id: string) => unknown;

/** The BorgNativeClient TurboModule, or undefined (Expo Go, web, headless tests). */
export function getNativeOsModule(): NativeOsModule | undefined {
  try {
    const rn = require("react-native") as Pick<typeof import("react-native"), "TurboModuleRegistry">;
    return rn.TurboModuleRegistry.get<NativeOsModule>("BorgNativeClient") ?? undefined;
  } catch {
    return undefined;
  }
}

function jsiIn(scope: object): BorgJsiGlobal | undefined {
  const b = (scope as { __borgNativeClient?: unknown }).__borgNativeClient;
  if (typeof b !== "object" || b === null) return undefined;
  const o = b as Record<string, unknown>;
  return METHODS.every((m) => typeof o[m] === "function") ? (b as BorgJsiGlobal) : undefined;
}

/**
 * The installed JSI host object, installing it through the TurboModule first on legacy-bridge
 * builds; undefined in Expo Go, web and tests without a fake.
 */
export function getNativeBridge(scope: object = globalThis): BorgJsiGlobal | undefined {
  const b = jsiIn(scope);
  if (b) return b;
  try {
    getNativeOsModule()?.install();
  } catch {
    return undefined;
  }
  return jsiIn(scope);
}

export class NativeUnavailableError extends Error {
  constructor() {
    super("borg-native-client is not installed in this build (use a development build, not Expo Go)");
    this.name = "NativeUnavailableError";
  }
}

export function requireNativeBridge(scope?: object): BorgJsiGlobal {
  const b = getNativeBridge(scope);
  if (!b) throw new NativeUnavailableError();
  return b;
}

/**
 * Creates the engine and a NativeBorgClient over it. The constructor hydrates the store from the
 * SQLite cache synchronously, so the inbox and subscribed transcripts render before any network
 * I/O; call client.connect() afterwards to start the engine.
 */
export function configureAndCreateClient(config: BorgNativeConfig, bridge: BorgJsiGlobal = requireNativeBridge(), clock?: Clock): NativeBorgClient {
  const rc = bridge.configure(config);
  if (rc < 0) throw new NativeClientError(rc, "configure");
  return new NativeBorgClient(clock ? { bridge, clock } : { bridge });
}
