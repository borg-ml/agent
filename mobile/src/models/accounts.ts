// Accounts & usage model: parses the daemon's accounts JSON without secrets and decides which login
// can be selected. Mirrors the native desktop/TUI chooser rules.
import type { Tone } from "./labels.ts";

export type AccountKind = "subscription" | "api_key";

export interface UsageWindowRow {
  readonly label: string;
  readonly usedPercent: number;
  readonly resetsAtMs?: number;
}

export interface AccountRow {
  readonly kind: AccountKind;
  readonly name: string;
  readonly active: boolean;
  readonly env: boolean;
  readonly status: string;
  readonly readingUsage: boolean;
  readonly usage: boolean;
  readonly windows: readonly UsageWindowRow[];
  readonly plan: string;
  readonly detail: string;
  readonly staleError: string;
  readonly bankedCount: number;
  readonly endpoint: string;
}

export interface AccountLane {
  readonly id: string;
  readonly label: string;
  readonly billing: string;
  readonly strategy: string;
  readonly custom: boolean;
  readonly providerId?: string;
  readonly accounts: readonly AccountRow[];
}

export interface AccountsModel {
  readonly lanes: readonly AccountLane[];
  readonly usagePending: boolean;
}

const EMPTY: AccountsModel = { lanes: [], usagePending: false };
const isObj = (v: unknown): v is Record<string, unknown> => typeof v === "object" && v !== null && !Array.isArray(v);
const str = (o: Record<string, unknown>, k: string): string => (typeof o[k] === "string" ? (o[k] as string) : "");
const num = (o: Record<string, unknown>, k: string): number | undefined => (typeof o[k] === "number" && Number.isFinite(o[k]) ? (o[k] as number) : undefined);
const bool = (o: Record<string, unknown>, k: string): boolean => o[k] === true;
const arr = (o: Record<string, unknown>, k: string): unknown[] => (Array.isArray(o[k]) ? (o[k] as unknown[]) : []);

function parseAccount(raw: unknown): AccountRow | undefined {
  if (!isObj(raw)) return undefined;
  const name = str(raw, "name");
  if (name.length === 0) return undefined;
  const kind: AccountKind = str(raw, "kind") === "api_key" ? "api_key" : "subscription";
  const usageRaw = isObj(raw.usage) ? raw.usage : undefined;
  const windows: UsageWindowRow[] = [];
  if (usageRaw) {
    for (const w of arr(usageRaw, "windows")) {
      if (!isObj(w)) continue;
      const label = str(w, "label");
      if (!label) continue;
      const used = num(w, "used_percent") ?? 0;
      const reset = num(w, "resets_at_ms");
      windows.push({ label, usedPercent: Math.max(0, Math.min(100, used)), ...(reset !== undefined && reset > 0 ? { resetsAtMs: reset } : {}) });
    }
  }
  const detail = (usageRaw ? str(usageRaw, "detail") : "") || str(raw, "detail");
  const staleError = str(raw, "stale_error") || (usageRaw ? str(usageRaw, "stale_error") : "");
  return {
    kind,
    name,
    active: bool(raw, "active"),
    env: bool(raw, "env"),
    status: str(raw, "status"),
    readingUsage: bool(raw, "reading_usage"),
    usage: usageRaw !== undefined || bool(raw, "usage") || windows.length > 0,
    windows,
    plan: (usageRaw ? str(usageRaw, "plan") : "") || str(raw, "plan"),
    detail,
    staleError,
    bankedCount: usageRaw ? (num(usageRaw, "banked_count") ?? 0) : 0,
    endpoint: "",
  };
}

function parseCustomLane(raw: unknown): AccountLane | undefined {
  if (!isObj(raw)) return undefined;
  const id = str(raw, "id");
  if (!id) return undefined;
  const endpoint = str(raw, "base_url");
  const accounts: AccountRow[] = [];
  for (const k of arr(raw, "keys")) {
    if (!isObj(k)) continue;
    const name = str(k, "name");
    if (!name) continue;
    accounts.push({
      kind: "api_key",
      name,
      active: bool(k, "active"),
      env: false,
      status: "",
      readingUsage: false,
      usage: false,
      windows: [],
      plan: "",
      detail: "",
      staleError: "",
      bankedCount: 0,
      endpoint,
    });
  }
  const label = str(raw, "name") || id;
  return { id: `custom:${id}`, label, billing: "api_key", strategy: "", custom: true, providerId: id, accounts };
}

export function parseAccountsModel(result: unknown): AccountsModel {
  if (!isObj(result)) return EMPTY;
  const lanes: AccountLane[] = [];
  for (const raw of arr(result, "lanes")) {
    if (!isObj(raw)) continue;
    const id = str(raw, "lane");
    if (!id) continue;
    const accounts: AccountRow[] = [];
    for (const a of arr(raw, "accounts")) {
      const row = parseAccount(a);
      if (row) accounts.push(row);
    }
    lanes.push({
      id,
      label: str(raw, "label") || id,
      billing: str(raw, "billing"),
      strategy: str(raw, "strategy"),
      custom: false,
      accounts,
    });
  }
  for (const raw of arr(result, "custom_providers")) {
    const lane = parseCustomLane(raw);
    if (lane) lanes.push(lane);
  }
  return { lanes, usagePending: bool(result, "usage_pending") };
}

/** Remaining percentage in a window, clamped to 0..100. */
export function remainingPercent(w: UsageWindowRow): number {
  return Math.max(0, Math.min(100, 100 - w.usedPercent));
}

export function accountSummary(a: AccountRow): string {
  if (a.windows.length > 0) {
    const parts = a.windows.map((w) => `${w.label} ${remainingPercent(w)}% left`);
    if (a.bankedCount > 0) parts.push(`${a.bankedCount} banked reset${a.bankedCount === 1 ? "" : "s"}`);
    return parts.join(" · ");
  }
  if (a.readingUsage) return "Checking usage…";
  if (a.detail) return a.detail;
  if (a.plan) return `${a.plan} plan`;
  if (a.kind === "api_key") return "API key · pay per use";
  if (a.status && a.status !== "ready" && a.status !== "ok") return a.status;
  return "No usage reported";
}

export function accountState(a: AccountRow): { readonly label: string; readonly tone: Tone } {
  if (a.active && a.env) return { label: "Env active", tone: "warn" };
  if (a.active) return { label: "Active", tone: "ok" };
  if (a.env) return { label: "Env login", tone: "muted" };
  if (a.staleError) return { label: a.windows.length > 0 ? "Stale" : "Error", tone: "warn" };
  if (a.status && a.status !== "ready" && a.status !== "ok") return { label: a.status, tone: "warn" };
  return { label: a.kind === "api_key" ? "Saved API key" : "Saved sub", tone: "muted" };
}

export function strategyLabel(strategy: string): string {
  if (strategy === "manual") return "Manual switching";
  if (strategy === "headroom") return "Most headroom";
  if (strategy === "drain") return "Soonest reset";
  return "";
}

export function nextStrategy(strategy: string): "manual" | "headroom" | "drain" | undefined {
  if (strategy === "manual") return "headroom";
  if (strategy === "headroom") return "drain";
  if (strategy === "drain") return "manual";
  return undefined;
}

export function strategyCall(lane: AccountLane): { readonly method: "accounts.strategy"; readonly params: { readonly lane: string; readonly strategy: string } } | undefined {
  if (lane.custom || !lane.id) return undefined;
  const strategy = nextStrategy(lane.strategy);
  if (!strategy) return undefined;
  return { method: "accounts.strategy", params: { lane: lane.id, strategy } };
}

/** Why selecting this login is refused, or undefined when it may be selected. */
export function switchBlocker(lane: AccountLane, account: AccountRow): string | undefined {
  if (account.active) return "Already active for new turns.";
  if (!account.env && !lane.custom) {
    const pin = lane.accounts.find((a) => a.env && a.kind === account.kind);
    if (pin) return `${pin.name} overrides saved ${account.kind === "api_key" ? "API keys" : "subscription keys"}. Unset it on the host to switch.`;
  }
  return undefined;
}

export function removeCall(lane: AccountLane, account: AccountRow): { readonly method: "accounts.remove" | "accounts.custom_key.remove"; readonly params: { readonly lane?: string; readonly kind?: AccountKind; readonly provider_id?: string; readonly account?: string; readonly name?: string } } | undefined {
  if (account.env) return undefined;
  if (lane.custom) return lane.providerId ? { method: "accounts.custom_key.remove", params: { provider_id: lane.providerId, name: account.name } } : undefined;
  return { method: "accounts.remove", params: { lane: lane.id, kind: account.kind, account: account.name } };
}

export function switchCall(lane: AccountLane, account: AccountRow): { readonly method: string; readonly params: Record<string, unknown> } | undefined {
  if (account.active) return undefined;
  if (lane.custom) return lane.providerId ? { method: "accounts.custom_key.switch", params: { provider_id: lane.providerId, name: account.name } } : undefined;
  return { method: "accounts.switch", params: { lane: lane.id, kind: account.kind, account: account.name } };
}

/** Default lane: the first with an active login, else the first reported lane. */
export function defaultLaneId(m: AccountsModel): string | undefined {
  for (const lane of m.lanes) if (lane.accounts.some((a) => a.active)) return lane.id;
  return m.lanes[0]?.id;
}
