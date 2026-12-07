// Link diagnostics: 4-lane QoS counters, SRTT, sync counters, route toggles, outbox and the
// reconnect / network-change / resync actions.
import { kindName, ROUTE_KINDS, type BorgClientSnapshot, type BorgNativeStats, type NativeBorgClient, type RouteKind } from "@borg/client";
import { ROUTE_LABELS } from "./inbox.ts";
import { formatAgo, formatBytes, shortId } from "./labels.ts";

export const LANE_NAMES = ["L0_CONTROL", "L1_INTERACTIVE", "L2_STATE", "L3_BULK"] as const;

export interface LaneRow {
  readonly lane: number;
  readonly name: (typeof LANE_NAMES)[number];
  readonly framesTx: number;
  readonly framesRx: number;
  readonly bytesQueued: number;
  readonly queued: string;
  /** Share of all frames (tx + rx) on this lane, 0..1. */
  readonly share: number;
}

export interface RouteRow {
  readonly route: RouteKind;
  readonly label: string;
  readonly enabled: boolean;
  readonly active: boolean;
}

export interface OutboxRow {
  readonly cmdId: string;
  readonly shortId: string;
  readonly kind: string;
  readonly lane: string;
  readonly status: "queued" | "sent";
  readonly age: string;
  readonly sessionId?: string;
}

export interface DiagnosticsModel {
  readonly link: string;
  readonly route?: string;
  readonly srtt: string;
  readonly lanes: readonly LaneRow[];
  readonly routes: readonly RouteRow[];
  readonly outbox: readonly OutboxRow[];
  readonly engineOutbox: number;
  readonly counters: readonly { readonly label: string; readonly value: number }[];
  readonly lastError?: string;
}

/** Routes the app configures and lets the user toggle (local IPC is desktop only). */
export const TOGGLEABLE_ROUTES: readonly RouteKind[] = ["direct_lan", "tailscale", "ssh_tunnel", "thin_relay"];

export function laneRows(st: BorgNativeStats | undefined): LaneRow[] {
  const tx = st?.framesTx ?? [0, 0, 0, 0];
  const rx = st?.framesRx ?? [0, 0, 0, 0];
  const q = st?.bytesQueued ?? [0, 0, 0, 0];
  const total = tx.reduce((a, b) => a + b, 0) + rx.reduce((a, b) => a + b, 0);
  return LANE_NAMES.map((name, lane) => ({
    lane,
    name,
    framesTx: tx[lane]!,
    framesRx: rx[lane]!,
    bytesQueued: q[lane]!,
    queued: formatBytes(q[lane]!),
    share: total > 0 ? (tx[lane]! + rx[lane]!) / total : 0,
  }));
}

export function diagnosticsModel(s: BorgClientSnapshot, st: BorgNativeStats | undefined, disabled: ReadonlySet<RouteKind>, nowMs: number): DiagnosticsModel {
  const srtt = st && st.srttMs > 0 ? st.srttMs : s.rttMs;
  return {
    link: s.link,
    ...(s.route ? { route: ROUTE_LABELS[s.route] } : {}),
    srtt: srtt !== undefined ? `${Math.round(srtt)} ms` : "\u2014",
    lanes: laneRows(st),
    routes: TOGGLEABLE_ROUTES.map((r) => ({ route: r, label: ROUTE_LABELS[r], enabled: !disabled.has(r), active: s.route === r && s.link === "online" })),
    outbox: s.pendingOutbox.map((e) => ({
      cmdId: e.cmdId,
      shortId: shortId(e.cmdId),
      kind: kindName(e.kind),
      lane: LANE_NAMES[e.lane] ?? `L${e.lane}`,
      status: e.status,
      age: formatAgo(e.enqueuedAtMs, nowMs),
      ...(e.sessionId ? { sessionId: e.sessionId } : {}),
    })),
    engineOutbox: st?.outboxCount ?? s.pendingOutbox.length,
    counters: [
      { label: "Snapshots", value: st?.snapshotsApplied ?? s.counters.snapshotsApplied },
      { label: "Deltas", value: st?.deltasApplied ?? s.counters.deltasApplied },
      { label: "Resyncs", value: st?.resyncs ?? s.counters.resyncs },
      { label: "Rejected deltas", value: s.counters.deltasRejected },
      { label: "Decode errors", value: s.counters.decodeErrors },
    ],
    ...(s.lastProtocolError ? { lastError: `${s.lastProtocolError.code}: ${s.lastProtocolError.message}` } : {}),
  };
}

/** Toggles a route in the engine and returns the new disabled set. */
export function toggleRoute(client: NativeBorgClient, disabled: ReadonlySet<RouteKind>, route: RouteKind, enabled: boolean): ReadonlySet<RouteKind> {
  if (!ROUTE_KINDS.includes(route)) throw new Error(`unknown route ${route}`);
  client.setRoute(route, enabled);
  const next = new Set(disabled);
  if (enabled) next.delete(route);
  else next.add(route);
  return next;
}

export async function reconnect(client: NativeBorgClient): Promise<void> {
  client.disconnect();
  await client.connect();
}

/** Re-fetches every subscribed session; returns how many requests went out. */
export function resyncAll(client: NativeBorgClient): number {
  let n = 0;
  for (const v of client.getSnapshot().sessionViews.values()) if (v.subscribed && client.requestSnapshot(v.sessionId)) n++;
  return n;
}
