// Labels and tones for the open numeric protocol enums (unknown values stay renderable).
import { HealthState, NoticeLevel, RiskLevel, ToolStatus, TurnState } from "@borg/client";

export type Tone = "ok" | "busy" | "warn" | "error" | "muted";

const name = (table: Readonly<Record<string, number>>, v: number, fallback: string): string => {
  for (const [k, n] of Object.entries(table)) if (n === v) return k;
  return `${fallback} ${v}`;
};
const words = (k: string): string => k.replace(/([A-Z])/g, " $1").replace(/^./, (c) => c.toUpperCase());

export const turnStateLabel = (s: number): string => words(name(TurnState, s, "state"));
export const toolStatusLabel = (s: number): string => words(name(ToolStatus, s, "status"));
export const riskLabel = (r: number): string => words(name(RiskLevel, r, "risk"));
export const healthLabel = (h: number): string => words(name(HealthState, h, "health"));
export const noticeLabel = (l: number): string => words(name(NoticeLevel, l, "level"));

export function toolTone(s: number): Tone {
  if (s === ToolStatus.running || s === ToolStatus.pending) return "busy";
  if (s === ToolStatus.succeeded) return "ok";
  if (s === ToolStatus.failed) return "error";
  return "muted";
}
export function riskTone(r: number): Tone {
  if (r >= RiskLevel.critical) return "error";
  if (r === RiskLevel.high) return "warn";
  if (r === RiskLevel.medium) return "busy";
  return "ok";
}
export function healthTone(h: number): Tone {
  return h === HealthState.connected ? "ok" : h === HealthState.offline ? "error" : "warn";
}
export function noticeTone(l: number): Tone {
  return l === NoticeLevel.error ? "error" : l === NoticeLevel.warning ? "warn" : "muted";
}

export function formatDuration(ms: number): string {
  if (ms < 1000) return `${Math.max(0, Math.round(ms))} ms`;
  const s = Math.round(ms / 1000);
  if (s < 60) return `${s}s`;
  const m = Math.floor(s / 60);
  return m < 60 ? `${m}m ${String(s % 60).padStart(2, "0")}s` : `${Math.floor(m / 60)}h ${String(m % 60).padStart(2, "0")}m`;
}

export function formatAgo(atMs: number, nowMs: number): string {
  const d = Math.max(0, nowMs - atMs);
  if (d < 45_000) return "now";
  if (d < 3_600_000) return `${Math.round(d / 60_000)}m`;
  if (d < 86_400_000) return `${Math.round(d / 3_600_000)}h`;
  return `${Math.round(d / 86_400_000)}d`;
}

export function formatBytes(n: number): string {
  if (n < 1024) return `${n} B`;
  if (n < 1024 * 1024) return `${(n / 1024).toFixed(1)} KB`;
  return `${(n / (1024 * 1024)).toFixed(1)} MB`;
}

export const shortId = (hex: string): string => hex.slice(0, 8);
