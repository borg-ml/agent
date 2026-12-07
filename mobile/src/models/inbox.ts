// Session inbox: sorted/filtered rows, daemon search, counts and the link/outbox banner.
import { selectConnectionBadge, selectSortedSessions, type BorgClientApi, type BorgClientSnapshot, type RouteKind } from "@borg/client";
import { isActiveTurn } from "../native/live_activity.ts";
import { formatAgo, turnStateLabel, type Tone } from "./labels.ts";

export interface InboxRow {
  readonly sessionId: string;
  readonly title: string;
  readonly subtitle: string;
  readonly ago: string;
  readonly unread: number;
  readonly pendingApprovals: number;
  readonly archived: boolean;
  readonly active: boolean;
  readonly turnLabel: string;
  /** Queued (not yet acked) commands for this session. */
  readonly pendingCommands: number;
}

export interface InboxQuery {
  readonly query?: string;
  /** requestId returned by searchSessions; its daemon hits rank the rows once they arrive. */
  readonly searchRequestId?: string;
  readonly includeArchived?: boolean;
  readonly nowMs: number;
}

export function inboxRows(s: BorgClientSnapshot, q: InboxQuery): InboxRow[] {
  const needle = q.query?.trim().toLowerCase() ?? "";
  const pendingBySession = new Map<string, number>();
  for (const e of s.pendingOutbox) if (e.sessionId) pendingBySession.set(e.sessionId, (pendingBySession.get(e.sessionId) ?? 0) + 1);
  const approvalsBySession = new Map<string, number>();
  for (const a of s.approvals.values()) approvalsBySession.set(a.sessionId, (approvalsBySession.get(a.sessionId) ?? 0) + 1);

  let sessions = selectSortedSessions(s).filter((x) => q.includeArchived || !x.archived);
  const hits = q.searchRequestId ? s.searches.get(q.searchRequestId)?.hits : undefined;
  const snippets = new Map<string, string>();
  if (needle && hits) {
    const rank = new Map(hits.map((h, i) => [h.sessionId, i]));
    for (const h of hits) snippets.set(h.sessionId, h.snippet);
    sessions = sessions.filter((x) => rank.has(x.sessionId)).sort((a, b) => rank.get(a.sessionId)! - rank.get(b.sessionId)!);
  } else if (needle) {
    sessions = sessions.filter((x) => [x.title, x.preview, x.cwd, x.model].some((f) => f?.toLowerCase().includes(needle)));
  }
  return sessions.map((x) => {
    const state = s.sessionViews.get(x.sessionId)?.turnState ?? x.state;
    return {
      sessionId: x.sessionId,
      title: x.title || "Untitled session",
      subtitle: snippets.get(x.sessionId) ?? x.preview ?? x.cwd ?? "",
      ago: formatAgo(x.updatedAtMs, q.nowMs),
      unread: x.unread,
      pendingApprovals: Math.max(x.pendingApprovals, approvalsBySession.get(x.sessionId) ?? 0),
      archived: x.archived,
      active: isActiveTurn(state),
      turnLabel: turnStateLabel(state),
      pendingCommands: pendingBySession.get(x.sessionId) ?? 0,
    };
  });
}

/** Sends SearchSessions when online; offline the inbox filters the cached list locally. */
export function startSearch(client: BorgClientApi, query: string): string | undefined {
  const q = query.trim();
  return q ? client.searchSessions(q) : undefined;
}

export function inboxCounts(s: BorgClientSnapshot): { readonly sessions: number; readonly unread: number; readonly pendingApprovals: number } {
  let unread = 0;
  let summaryApprovals = 0;
  for (const x of s.sessions.values()) {
    if (x.archived) continue;
    unread += x.unread;
    summaryApprovals += x.pendingApprovals;
  }
  return { sessions: s.sessions.size, unread, pendingApprovals: Math.max(s.approvals.size, summaryApprovals) };
}

export interface StatusBanner {
  readonly tone: Tone;
  readonly label: string;
  readonly route?: RouteKind;
  readonly rtt?: string;
  readonly outbox: number;
  /** "2 queued" while offline commands wait for the link. */
  readonly outboxLabel?: string;
}

export const ROUTE_LABELS: Readonly<Record<RouteKind, string>> = {
  local_ipc: "Local",
  direct_lan: "LAN",
  tailscale: "Tailscale",
  ssh_tunnel: "SSH",
  thin_relay: "Relay",
};

export function statusBanner(s: BorgClientSnapshot, engineOutbox?: number): StatusBanner {
  const badge = selectConnectionBadge(s);
  const outbox = Math.max(engineOutbox ?? 0, s.pendingOutbox.length);
  const queued = s.pendingOutbox.filter((e) => e.status === "queued").length;
  return {
    tone: badge.tone,
    label: badge.label,
    ...(s.route ? { route: s.route } : {}),
    ...(s.link === "online" && s.rttMs !== undefined ? { rtt: `${Math.round(s.rttMs)} ms` } : {}),
    outbox,
    ...(outbox > 0 ? { outboxLabel: queued > 0 ? `${queued} queued` : `${outbox} sending` } : {}),
  };
}
