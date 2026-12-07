// APNs/FCM wake handling. Pushes carry only an opaque 88-byte sealed envelope (base64url in the
// "borgWake" data field); libborg_push opens it with the pairing PSK. The resulting local alert
// and route never contain prompt, transcript or secret text.
import { hexToBytes } from "@borg/client";
import type { Bytes, BorgJsiGlobal, NativeOsModule, NativePushWake } from "./bridge.ts";
import { bytesToBase64, type HostSecrets } from "./pairing.ts";

/** BORG_WAKE_* (native/borg_push/borg_push.h). */
export const WakeKind = { approvalNeeded: 1, turnDone: 2, agentBlocked: 3, ping: 4 } as const;
export const WakePriority = { high: 0, normal: 1 } as const;

export const WAKE_DATA_KEY = "borgWake";

export interface WakeAlert {
  readonly title: string;
  readonly body: string;
  readonly timeSensitive: boolean;
}

export function openWake(bridge: BorgJsiGlobal, psk: Bytes, deviceIdHex: string, blob: Bytes | string): NativePushWake {
  return bridge.openPushWake(psk, deviceIdHex, blob);
}

/**
 * Hands the pairing PSK and device id to the OS module so the iOS notification service extension /
 * Android FCM service can open wakes while the app is killed; no secrets clears them (unpair).
 * Best effort: a failure leaves foreground wake handling intact.
 */
export async function syncPushWakeKeys(os: NativeOsModule | undefined, secrets: Pick<HostSecrets, "pskHex" | "deviceIdHex"> | undefined): Promise<void> {
  if (!os) return;
  let psk = "";
  if (secrets) {
    const raw = hexToBytes(secrets.pskHex);
    psk = bytesToBase64(raw);
    raw.fill(0);
  }
  try {
    await os.setPushWakeKeys(psk, secrets?.deviceIdHex ?? "");
  } catch {
    // older native build or keychain unavailable
  }
}

/** Notification data -> opaque wake blob, or undefined for non-Borg notifications. */
export function wakeBlob(data: { readonly [key: string]: unknown } | undefined): string | undefined {
  const v = data?.[WAKE_DATA_KEY];
  return typeof v === "string" && /^[A-Za-z0-9_-]+$/.test(v) ? v : undefined;
}

/** Where a wake should land: the approval queue focused on its session, or the session itself. */
export function wakeRoute(w: NativePushWake): string | undefined {
  const sid = w.sessionIdHex;
  switch (w.kind) {
    case WakeKind.approvalNeeded: {
      // The wake's approval id is a u64 sequence, not the 16-byte ApprovalRequested id: focus the session.
      return sid ? `/approvals?focus=${sid}` : "/approvals";
    }
    case WakeKind.turnDone:
    case WakeKind.agentBlocked:
      return sid ? `/session/${sid}` : "/";
    default:
      return undefined;
  }
}

/** Scrubbed local alert: fixed copy plus the user-chosen host label, nothing from the session. */
export function wakeAlert(w: NativePushWake, hostLabel = "your Borg host"): WakeAlert | undefined {
  const timeSensitive = w.priority === WakePriority.high;
  switch (w.kind) {
    case WakeKind.approvalNeeded:
      return { title: "Approval needed", body: `An agent on ${hostLabel} is waiting for your approval.`, timeSensitive };
    case WakeKind.turnDone:
      return { title: "Turn finished", body: `An agent on ${hostLabel} finished its turn.`, timeSensitive };
    case WakeKind.agentBlocked:
      return { title: "Agent needs input", body: `An agent on ${hostLabel} is blocked and needs you.`, timeSensitive };
    default:
      return undefined;
  }
}
