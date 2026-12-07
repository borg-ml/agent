// Typed access to global.__borgNativeClient, the C++ JSI host over native/borg_client. The
// BorgNative* types mirror the shared BorgNativeBridge contract of packages/borg-client-ts: u64
// values are base-10 strings, 16-byte ids 32-char lowercase hex.
import NativeBorgNativeClient from "./NativeBorgNativeClient";

export interface BorgNativeCachedSession {
  readonly sessionIdHex: string;
  readonly summaryCapnp?: ArrayBuffer;
  readonly updatedAtMs: number;
  readonly lastAppliedSeq: string;
  readonly syncState: number;
  readonly subscribed: boolean;
  readonly turnState: number;
  readonly unread: number;
  readonly pendingApprovals: number;
  readonly archived: boolean;
}

export interface BorgNativeCachedBlock {
  readonly blockId: string;
  readonly seq: string;
  readonly blockCapnp: ArrayBuffer;
}

export interface BorgNativeEvent {
  readonly type: number;
  readonly linkGen: string;
  readonly seq: string;
  readonly blockId: string;
  readonly turnId: string;
  readonly expiresAtMs: number;
  readonly daemonEpoch: string;
  readonly state: number;
  readonly prevState: number;
  readonly route: number;
  readonly status: number;
  readonly kind: number;
  readonly lane: number;
  readonly risk: number;
  readonly ackStatus: number;
  readonly hasErrorCode: boolean;
  readonly errorCode: number;
  readonly heartbeatMs: number;
  readonly initialCredit: number;
  readonly sessionIdHex?: string;
  readonly cmdIdHex?: string;
  readonly approvalIdHex?: string;
  readonly resultIdHex?: string;
  readonly capnp?: ArrayBuffer;
}

export interface BorgNativeStats {
  readonly framesTx: readonly [number, number, number, number];
  readonly framesRx: readonly [number, number, number, number];
  readonly bytesQueued: readonly [number, number, number, number];
  readonly deltasApplied: number;
  readonly snapshotsApplied: number;
  readonly resyncs: number;
  readonly srttMs: number;
  readonly outboxCount: number;
}

export interface BorgNativeBridge {
  start(): void;
  stop(): void;
  notifyNetworkChange(): void;
  setRoute(route: number, enabled: boolean): number;
  enqueueCommand(kind: number, clientCmdIdHex: string, capnp: ArrayBuffer): number;
  subscribe(sessionIdHex: string, wantSnapshot: boolean, fromSeq: string): number;
  unsubscribe(sessionIdHex: string): number;
  requestSnapshot(sessionIdHex: string, fromSeq: string): number;
  cachedSessions(): readonly BorgNativeCachedSession[];
  cachedBlocks(sessionIdHex: string): { readonly lastAppliedSeq: string; readonly blocks: readonly BorgNativeCachedBlock[] };
  stats(): BorgNativeStats;
  setListener(listener: ((event: BorgNativeEvent) => void) | null): void;
}

export interface BorgNativeRoute {
  readonly route: number; // BorgRoute: 1 direct_lan, 2 tailscale, 4 thin_relay
  readonly url?: string; // wss:// https:// ws:// http:// (WebSocket) or tls:// tcp:// (raw stream)
  readonly host?: string;
  readonly port?: number;
  readonly sni?: string;
  readonly caFile?: string; // pinned PEM trust anchors
  readonly tls?: boolean;
  readonly websocket?: boolean;
  readonly path?: string;
  readonly enabled?: boolean;
}

export interface BorgNativeConfig {
  readonly identityPrivate: ArrayBuffer;
  /** Omit for first contact: hostId + rootPubkeySha256 from the pairing QR authenticate the host. */
  readonly serverIdentityPublic?: ArrayBuffer;
  readonly hostId?: ArrayBuffer | Uint8Array; // 16 bytes
  readonly rootPubkeySha256?: ArrayBuffer | Uint8Array; // 32 bytes
  readonly rootPublic?: ArrayBuffer; // must match the pairing payload's root key hash
  readonly serverCertSig?: ArrayBuffer;
  readonly pairingUri?: string; // borg-pair://v2/...: psk, relay host id, route hints
  readonly psk?: ArrayBuffer;
  readonly relayHostIdHex?: string;
  readonly dbPath?: string; // default: app support / no-backup dir
  readonly caFile?: string;
  readonly clientVersion?: string;
  readonly deviceName?: string;
  readonly platform?: number;
  readonly suite?: number;
  readonly connectTimeoutMs?: number;
  readonly backoffBaseMs?: number;
  readonly backoffMaxMs?: number;
  readonly dpopTtlMs?: number;
  readonly renderCaps?: number;
  readonly jitterSeed?: string;
  readonly routes?: readonly BorgNativeRoute[];
}

export interface BorgPairingPayload {
  readonly version: number;
  readonly suite: number;
  readonly hostIdHex: string;
  readonly rootPubkeySha256Hex: string;
  readonly psk: ArrayBuffer;
  readonly expiresMs: string;
  readonly relayUrl: string;
  readonly lanHint: string;
  readonly tailscaleHint: string;
  readonly hostLabel: string;
}

export interface BorgPushWake {
  readonly version: number;
  readonly kind: number; // 1 approval_needed, 2 turn_done, 3 agent_blocked, 4 ping
  readonly priority: number;
  readonly hostIdHex: string;
  readonly sessionIdHex: string;
  readonly seq: string;
  readonly approvalId: string;
  readonly createdMs: string;
}

export interface BorgNativeClient extends BorgNativeBridge {
  /** Creates (or replaces) the engine; returns a BORG_CLIENT_* / BORG_PUSH_* status. */
  configure(config: BorgNativeConfig): number;
  /** Throws on a malformed or tampered URI. */
  decodePairingUri(uri: string): BorgPairingPayload;
  /** Throws unless the envelope authenticates. blob: 88-byte envelope or its 118-char base64url. */
  openPushWake(psk: ArrayBuffer, deviceIdHex: string, blob: ArrayBuffer | string): BorgPushWake;
  /**
   * Fresh PQC device identity (suite 1 standard / 2 high, default 1) bound to deviceIdHex, or to a
   * random device id when omitted. identityPrivate is keychain material for configure().
   */
  generateIdentity(suite?: number, deviceIdHex?: string): BorgIdentity;
}

export interface BorgIdentity {
  readonly identityPrivate: ArrayBuffer;
  readonly identityPublic: ArrayBuffer;
  readonly deviceIdHex: string;
}

declare global {
  // eslint-disable-next-line no-var
  var __borgNativeClient: BorgNativeClient | undefined;
}

export function getBorgNativeClient(): BorgNativeClient {
  if (!globalThis.__borgNativeClient && !NativeBorgNativeClient.install()) {
    throw new Error("BorgNativeClient: JSI install failed");
  }
  const client = globalThis.__borgNativeClient;
  if (!client) throw new Error("BorgNativeClient: global.__borgNativeClient missing after install");
  return client;
}

export { NativeBorgNativeClient };
