// Compact, scrubbed state for the iOS Live Activity / Android AppWidget. It carries status only:
// session title (truncated), turn state, counts, link and RTT. Never block text, prompts,
// approval details, tokens or outbox payloads.
import { TurnState, type BorgClientSnapshot, type LinkState, type RouteKind } from "@borg/client";
import { turnStateLabel } from "../models/labels.ts";

export interface LiveActivityState {
  readonly link: LinkState;
  readonly route?: RouteKind;
  readonly srttMs?: number;
  readonly outboxCount: number;
  readonly pendingApprovals: number;
  readonly unread: number;
  readonly activeSession?: {
    readonly sessionId: string;
    readonly title: string;
    readonly turnState: number;
    readonly turnLabel: string;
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
  for (const sum of s.sessions.values()) {
    unread += sum.unread;
    const state = s.sessionViews.get(sum.sessionId)?.turnState ?? sum.state;
    if (isActiveTurn(state) && (!active || sum.updatedAtMs > active.at)) active = { id: sum.sessionId, state, at: sum.updatedAtMs };
  }
  const title = active ? s.sessions.get(active.id)?.title : undefined;
  return {
    link: s.link,
    ...(s.route ? { route: s.route } : {}),
    ...(s.rttMs !== undefined ? { srttMs: Math.round(s.rttMs) } : {}),
    outboxCount,
    pendingApprovals: s.approvals.size,
    unread,
    ...(active
      ? { activeSession: { sessionId: active.id, title: compactTitle(title || "Untitled session"), turnState: active.state, turnLabel: turnStateLabel(active.state) } }
      : {}),
  };
}
