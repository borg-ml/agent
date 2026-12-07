// Compact, scrubbed state for the iOS Live Activity / Android AppWidget. It carries status only:
// session title (truncated), turn state, counts, link and RTT. Never block text, prompts,
// approval details, tokens or outbox payloads.
import { TurnState, type BorgClientSnapshot, type LinkState, type RouteKind } from "@borg/client";
import { turnStateLabel } from "../models/labels.ts";
import type { NativeOsModule } from "./bridge.ts";

export interface LiveActivityState {
  readonly link: LinkState;
  readonly route?: RouteKind;
  readonly srttMs?: number;
  readonly outboxCount: number;
  readonly pendingApprovals: number;
  readonly unread: number;
  /** Sessions with an active turn. */
  readonly activeSessions: number;
  /** The most recently updated active session. */
  readonly activeSession?: {
    readonly sessionId: string;
    readonly title: string;
    readonly turnState: number;
    readonly turnLabel: string;
    /** Subagents in its tree (subscribed sessions only). */
    readonly subagents: number;
  };
}

const ACTIVE: ReadonlySet<number> = new Set([TurnState.queued, TurnState.running, TurnState.awaitingApproval, TurnState.awaitingInput, TurnState.cancelling]);
export const isActiveTurn = (state: number | undefined): boolean => state !== undefined && ACTIVE.has(state);

/** Printable, single-line, at most `max` code points. */
export function compactTitle(s: string, max = 32): string {
  const t = s.replace(/[\u0000-\u001f\u007f-\u009f]+/g, " ").replace(/\s+/g, " ").trim();
  const cps = [...t];
  return cps.length <= max ? t : cps.slice(0, max - 1).join("") + "\u2026";
}

export function deriveLiveActivity(s: BorgClientSnapshot, outboxCount: number = s.pendingOutbox.length): LiveActivityState {
  let active: { id: string; state: number; at: number } | undefined;
  let unread = 0;
  let activeSessions = 0;
  for (const sum of s.sessions.values()) {
    unread += sum.unread;
    const state = s.sessionViews.get(sum.sessionId)?.turnState ?? sum.state;
    if (!isActiveTurn(state)) continue;
    activeSessions++;
    if (!active || sum.updatedAtMs > active.at) active = { id: sum.sessionId, state, at: sum.updatedAtMs };
  }
  const title = active ? s.sessions.get(active.id)?.title : undefined;
  return {
    link: s.link,
    ...(s.route ? { route: s.route } : {}),
    ...(s.rttMs !== undefined ? { srttMs: Math.round(s.rttMs) } : {}),
    outboxCount,
    pendingApprovals: s.approvals.size,
    unread,
    activeSessions,
    ...(active
      ? {
          activeSession: {
            sessionId: active.id,
            title: compactTitle(title || "Untitled session"),
            turnState: active.state,
            turnLabel: turnStateLabel(active.state),
            subagents: s.sessionViews.get(active.id)?.subagents.length ?? 0,
          },
        }
      : {}),
  };
}

const widgetArgs = (s: LiveActivityState | undefined): [string, number, number, number] => [s?.activeSession?.title ?? "", s?.activeSession?.turnState ?? 0, s?.activeSessions ?? 0, s?.pendingApprovals ?? 0];
const activityArgs = (s: LiveActivityState | undefined): [string, string, number, number, number] | undefined => {
  const a = s?.activeSession;
  return a && s ? [a.sessionId, a.title, a.turnState, a.subagents, s.pendingApprovals] : undefined;
};
const same = (a: readonly unknown[] | undefined, b: readonly unknown[] | undefined): boolean => a === b || (!!a && !!b && a.length === b.length && a.every((v, i) => v === b[i]));

/**
 * Pushes the home-screen widget and Live Activity from `prev` to `next` (undefined: unpaired /
 * unmounted), calling the OS module only for fields that changed. A replaced or finished active
 * session ends its Live Activity.
 */
export function syncNativeStatus(os: NativeOsModule | undefined, prev: LiveActivityState | undefined, next: LiveActivityState | undefined): void {
  if (!os) return;
  const w = widgetArgs(next);
  if (!same(widgetArgs(prev), w)) os.updateStatusWidget(...w);
  const before = activityArgs(prev);
  const after = activityArgs(next);
  if (same(before, after)) return;
  if (before && before[0] !== after?.[0]) os.endLiveActivity(before[0]);
  if (after) os.updateLiveActivity(...after);
}
