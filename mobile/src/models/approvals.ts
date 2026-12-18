// Approval queue across sessions. Answers go through client.approveAction, which echoes the
// daemon-minted confirmationToken byte-for-byte; the UI never sees or rebuilds the token.
import { ApprovalDecision, type BorgClientApi, type BorgClientSnapshot } from "@borg/client";
import { formatDuration, riskLabel, riskTone, type Tone } from "./labels.ts";

export interface ApprovalItem {
  readonly approvalId: string;
  readonly sessionId: string;
  readonly sessionTitle: string;
  readonly title: string;
  readonly detail: string;
  readonly toolName?: string;
  readonly risk: number;
  readonly riskLabel: string;
  readonly tone: Tone;
  readonly expiresAtMs: number;
  readonly countdown: string;
  readonly expired: boolean;
  /** Request text may be truncated; review in the terminal and never answer here. */
  readonly blocked?: string;
  /** An ApproveAction for it is in the outbox. */
  readonly answering: boolean;
}

export type ApprovalChoice = "approve" | "reject" | "always";
export const CHOICE_DECISION: Readonly<Record<ApprovalChoice, number>> = {
  approve: ApprovalDecision.approveOnce,
  reject: ApprovalDecision.deny,
  always: ApprovalDecision.approveSession,
};

export function formatCountdown(expiresAtMs: number, nowMs: number): string {
  if (expiresAtMs <= 0) return "no expiry";
  const left = expiresAtMs - nowMs;
  return left <= 0 ? "expired" : `${formatDuration(left)} left`;
}

/** Live first (soonest expiry, then highest risk), expired last. */
export function approvalQueue(s: BorgClientSnapshot, nowMs: number): ApprovalItem[] {
  const items = [...s.approvals.values()].map((a): ApprovalItem => {
    const expired = a.expiresAtMs > 0 && a.expiresAtMs <= nowMs;
    return {
      approvalId: a.approvalId,
      sessionId: a.sessionId,
      sessionTitle: s.sessions.get(a.sessionId)?.title || "Untitled session",
      title: a.title,
      detail: a.detail,
      ...(a.toolName !== undefined ? { toolName: a.toolName } : {}),
      risk: a.risk,
      riskLabel: riskLabel(a.risk),
      tone: riskTone(a.risk),
      expiresAtMs: a.expiresAtMs,
      countdown: formatCountdown(a.expiresAtMs, nowMs),
      expired,
      ...(a.blocked ? { blocked: a.blocked } : {}),
      answering: a.answeringCmdId !== undefined,
    };
  });
  const due = (x: ApprovalItem) => (x.expiresAtMs > 0 ? x.expiresAtMs : Number.MAX_SAFE_INTEGER);
  return items.sort((a, b) => Number(a.expired) - Number(b.expired) || due(a) - due(b) || b.risk - a.risk || (a.approvalId < b.approvalId ? -1 : 1));
}

export class ApprovalUnavailableError extends Error {
  constructor(reason: string) {
    super(reason);
    this.name = "ApprovalUnavailableError";
  }
}

/** Answers one approval; refuses expired or already-answering ones. Returns the clientCmdId. */
export function answerApproval(client: BorgClientApi, approvalId: string, choice: ApprovalChoice, nowMs: number, note?: string): string {
  const a = client.getSnapshot().approvals.get(approvalId);
  if (!a) throw new ApprovalUnavailableError("This approval is no longer pending");
  if (a.answeringCmdId !== undefined) throw new ApprovalUnavailableError("An answer is already on its way");
  if (a.expiresAtMs > 0 && a.expiresAtMs <= nowMs) throw new ApprovalUnavailableError("This approval has expired");
  if (a.blocked) throw new ApprovalUnavailableError(a.blocked);
  return client.approveAction(approvalId, CHOICE_DECISION[choice], note);
}
