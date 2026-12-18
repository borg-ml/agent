// Accounts & usage model: parses the daemon's accounts JSON without secrets and decides which login
// can be selected. Mirrors the native desktop/TUI chooser rules.
import type { Tone } from "./labels.ts";

export type AccountKind = "subscription" | "api_key";

export interface UsageWindowRow {
  readonly label: string;
  readonly usedPercent: number;
  readonly resetsAtMs?: number;
}

export interface BankedResetRow {
  readonly label: string;
  readonly program: string;
  readonly id: string;
  readonly clears: readonly string[];
  readonly reason: string;
  readonly expiresAtMs?: number;
  readonly usableNow: boolean;
  readonly resetsLeft: number;
}

export interface ResetChoice {
  readonly label: string;
  readonly program: string;
  readonly id: string;
  readonly clears: readonly string[];
  readonly reason: string;
  readonly expiresAtMs?: number;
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
  readonly banked: readonly BankedResetRow[];
  readonly endpoint: string;
}

export interface AccountLane {
  readonly id: string;
  readonly label: string;
  readonly billing: string;
  readonly strategy: string;
  readonly custom: boolean;
  readonly providerId?: string;
  readonly baseUrl?: string;
  readonly apiFormat?: string;
  readonly accounts: readonly AccountRow[];
  readonly usageSummary: string;
  readonly usageDetail: string;
  readonly usageStale: boolean;
  readonly email: string;
}

export interface AccountsModel {
  readonly lanes: readonly AccountLane[];
  readonly usagePending: boolean;
  readonly error?: string;
}

const EMPTY: AccountsModel = { lanes: [], usagePending: false };
const isObj = (v: unknown): v is Record<string, unknown> => typeof v === "object" && v !== null && !Array.isArray(v);
const str = (o: Record<string, unknown>, k: string): string => (typeof o[k] === "string" ? (o[k] as string) : "");
const num = (o: Record<string, unknown>, k: string): number | undefined => (typeof o[k] === "number" && Number.isFinite(o[k]) ? (o[k] as number) : undefined);
const bool = (o: Record<string, unknown>, k: string): boolean => o[k] === true;
const arr = (o: Record<string, unknown>, k: string): unknown[] => (Array.isArray(o[k]) ? (o[k] as unknown[]) : []);

function parseWindows(usageRaw: Record<string, unknown> | undefined): UsageWindowRow[] {
  const windows: UsageWindowRow[] = [];
  if (!usageRaw) return windows;
  for (const w of arr(usageRaw, "windows")) {
    if (!isObj(w)) continue;
    const label = str(w, "label");
    if (!label) continue;
    const used = num(w, "used_percent") ?? 0;
    const reset = num(w, "resets_at_ms");
    windows.push({ label, usedPercent: Math.max(0, Math.min(100, used)), ...(reset !== undefined && reset > 0 ? { resetsAtMs: reset } : {}) });
  }
  return windows;
}

function parseAccount(raw: unknown): AccountRow | undefined {
  if (!isObj(raw)) return undefined;
  const name = str(raw, "name");
  if (name.length === 0) return undefined;
  const rawKind = str(raw, "kind");
  const kind: AccountKind = rawKind === "api_key" || rawKind === "api-key" ? "api_key" : "subscription";
  const usageRaw = isObj(raw.usage) ? raw.usage : undefined;
  const windows = parseWindows(usageRaw);
  const banked: BankedResetRow[] = [];
  if (usageRaw) {
    for (const b of arr(usageRaw, "banked")) {
      if (!isObj(b)) continue;
      const clears: string[] = [];
      for (const c of arr(b, "clears")) if (typeof c === "string" && c.length > 0) clears.push(c);
      const expiresAtMs = num(b, "expires_at_ms");
      banked.push({
        label: str(b, "label") || str(b, "program") || "Banked reset",
        program: str(b, "program"),
        id: str(b, "id"),
        clears,
        reason: str(b, "reason"),
        ...(expiresAtMs !== undefined && expiresAtMs > 0 ? { expiresAtMs } : {}),
        usableNow: bool(b, "usable_now"),
        resetsLeft: Math.max(1, num(b, "resets_left") ?? 1),
      });
    }
  }
  const detail = (usageRaw ? str(usageRaw, "detail") : "") || str(raw, "detail");
  const staleError = str(raw, "stale_error") || (usageRaw ? str(usageRaw, "stale_error") : "");
  const bankedCount = usageRaw ? (num(usageRaw, "banked_count") ?? banked.length) : 0;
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
    bankedCount: bankedCount > 0 ? bankedCount : banked.length,
    banked,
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
      banked: [],
      endpoint,
    });
  }
  const label = str(raw, "name") || id;
  return {
    id: `custom:${id}`, label, billing: "api_key", strategy: "", custom: true, providerId: id,
    baseUrl: endpoint, apiFormat: str(raw, "api_format") || "openai", accounts,
    usageSummary: "", usageDetail: "", usageStale: false, email: "",
  };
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
    const usageRaw = isObj(raw.usage) ? raw.usage : undefined;
    const windows = parseWindows(usageRaw);
    const laneParts = windows.map((w) => `${w.label} ${remainingPercent(w)}% left`);
    const banked = usageRaw ? (num(usageRaw, "banked_count") ?? 0) : 0;
    if (banked > 0) laneParts.push(`${banked} banked reset${banked === 1 ? "" : "s"}`);
    const plan = usageRaw ? str(usageRaw, "plan") : "";
    const detail = usageRaw ? str(usageRaw, "detail") : "";
    let usageSummary = laneParts.join(" · ");
    if (!usageSummary && plan) usageSummary = `${plan} plan`;
    if (!usageSummary && detail) usageSummary = detail;
    if (usageRaw && !usageSummary) usageSummary = "No quota reported";
    const staleErr = (usageRaw ? str(usageRaw, "stale_error") : "") || str(raw, "stale_error");
    const usageDetail = detail && detail !== usageSummary
      ? (staleErr ? `${detail} · refresh failed: ${staleErr}` : detail)
      : (staleErr ? `refresh failed: ${staleErr}` : "");
    lanes.push({
      id,
      label: str(raw, "label") || id,
      billing: str(raw, "billing"),
      strategy: str(raw, "strategy"),
      custom: false,
      accounts,
      usageSummary,
      usageDetail,
      usageStale: staleErr.length > 0,
      email: str(raw, "email"),
    });
  }
  for (const raw of arr(result, "custom_providers")) {
    const lane = parseCustomLane(raw);
    if (lane) lanes.push(lane);
  }
  const error = str(result, "error");
  return { lanes, usagePending: bool(result, "usage_pending"), ...(error ? { error } : {}) };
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
  if (a.env) return { label: a.kind === "api_key" ? "Env API key" : "Env login", tone: "muted" };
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

export function expiryLabel(atMs: number, nowMs: number): string {
  if (atMs <= nowMs) return "expired";
  const secs = Math.floor((atMs - nowMs) / 1000);
  if (secs < 60) return "in <1m";
  const mins = Math.floor(secs / 60);
  if (mins < 60) return `in ${mins}m`;
  const hours = Math.floor(mins / 60);
  if (hours < 48) {
    const rem = mins % 60;
    return rem === 0 ? `in ${hours}h` : `in ${hours}h ${rem}m`;
  }
  const days = Math.floor(hours / 24);
  const remHours = hours % 24;
  return remHours === 0 ? `in ${days}d` : `in ${days}d ${remHours}h`;
}

export function bankedResetSummary(b: BankedResetRow, nowMs: number): string {
  const parts: string[] = [b.label];
  if (b.resetsLeft > 1) parts.push(`${b.resetsLeft} left`);
  if (b.clears.length > 0) parts.push(`clears ${b.clears.join(" + ")}`);
  if (b.expiresAtMs !== undefined) parts.push(`expires ${expiryLabel(b.expiresAtMs, nowMs)}`);
  parts.push(b.usableNow ? "usable now" : (b.reason || "not currently eligible"));
  return parts.join(" · ");
}

export function usableReset(account: AccountRow): ResetChoice | undefined {
  if (account.kind !== "subscription" || account.bankedCount <= 0) return undefined;
  if (account.banked.length === 0) {
    return { label: account.bankedCount === 1 ? "1 banked reset" : `${account.bankedCount} banked resets`, program: "", id: "", clears: [], reason: "" };
  }
  const first = account.banked.find((b) => b.usableNow);
  if (!first) return undefined;
  return {
    label: first.label,
    program: first.program,
    id: first.id,
    clears: first.clears,
    reason: first.reason,
    ...(first.expiresAtMs !== undefined ? { expiresAtMs: first.expiresAtMs } : {}),
  };
}

export function redeemCall(lane: AccountLane, account: AccountRow): { readonly method: "usage.redeem_reset"; readonly params: { readonly lane: string; readonly account: string; readonly program?: string; readonly grant_id?: string; readonly credit_id?: string } } | undefined {
  if (lane.custom || (lane.id !== "claude" && lane.id !== "openai")) return undefined;
  const reset = usableReset(account);
  if (!reset) return undefined;
  const params: { lane: string; account: string; program?: string; grant_id?: string; credit_id?: string } = { lane: lane.id, account: account.name };
  if (reset.program) params.program = reset.program;
  if (reset.id) {
    if (lane.id === "openai") params.credit_id = reset.id;
    else params.grant_id = reset.id;
  }
  return { method: "usage.redeem_reset", params };
}

export function redeemOutcome(result: unknown): { readonly ok: boolean; readonly message: string } {
  const redeem = isObj(result) && isObj(result.redeem) ? result.redeem : undefined;
  if (!redeem) return { ok: false, message: "No banked reset result was returned." };
  const ok = bool(redeem, "ok");
  const message = str(redeem, "message") || (ok ? "Redeemed banked reset." : (str(redeem, "outcome") ? `Banked reset was not redeemed: ${str(redeem, "outcome")}` : "Banked reset was not redeemed."));
  return { ok, message };
}

export interface SignInView {
  readonly laneId: string;
  readonly label: string;
  readonly account: string;
  readonly status: string;
  readonly url?: string;
  readonly code?: string;
  readonly needsCode: boolean;
  readonly acceptsCode: boolean;
}

export interface SignInOutcome {
  readonly ok: boolean;
  readonly message: string;
}

export interface SignInUpdate {
  readonly view?: SignInView;
  readonly outcome?: SignInOutcome;
  readonly openedUrl?: string;
}

const SIGNIN_LANES = new Set(["claude", "openai", "google", "grok", "muse", "mistral-vibe"]);
const OAUTH_LANES = new Set(["claude", "openai"]);
const NAMED_LOGIN_LANES = new Set(["claude", "openai", "mistral-vibe"]);
const LOGIN_NAME_ERROR = "Login name must be 1–40 printable ASCII characters starting with a letter or digit; path separators, :*?\"<>| and the reserved name strategy are not allowed.";

export function loginNameProblem(raw: string): string | undefined {
  const name = raw.trim();
  if (!name) return undefined;
  if (name.length > 40 || name === "strategy") return LOGIN_NAME_ERROR;
  if (!/^[A-Za-z0-9]/.test(name)) return LOGIN_NAME_ERROR;
  if (name.endsWith(".") || name.includes("  ")) return LOGIN_NAME_ERROR;
  for (let i = 0; i < name.length; i++) {
    const code = name.charCodeAt(i);
    if (code < 32 || code > 126) return LOGIN_NAME_ERROR;
    if ('/\\:*?"<>|'.includes(name[i]!)) return LOGIN_NAME_ERROR;
  }
  return undefined;
}

export function signInSupportsName(lane: AccountLane): boolean {
  return !lane.custom && NAMED_LOGIN_LANES.has(lane.id);
}

/** The active login label from a session-scoped `settings.context` reply, if present. */
export function parseBillingContext(result: unknown): string | undefined {
  if (!isObj(result)) return undefined;
  const turn = str(result, "turn_billing").trim();
  const next = str(result, "next_billing").trim();
  const label = turn || next;
  if (!label || label.length > 96 || /[\u0000-\u001f\u007f]/.test(label)) return undefined;
  return label;
}

export function nextProfileName(names: readonly string[]): string {
  for (let n = 1; ; n++) {
    const candidate = `Profile ${n}`;
    if (!names.some((name) => name.toLowerCase() === candidate.toLowerCase())) return candidate;
  }
}

export function signInAccountName(lane: AccountLane): string {
  if (lane.custom || !NAMED_LOGIN_LANES.has(lane.id)) return "";
  if (!lane.accounts.some((a) => a.kind === "subscription")) return "";
  return nextProfileName(lane.accounts.filter((a) => !a.env).map((a) => a.name));
}

export function signInLabel(lane: AccountLane): string {
  if (OAUTH_LANES.has(lane.id)) return "Add subscription";
  if (lane.accounts.some((a) => a.kind === "subscription")) return "Sign in again";
  return "Sign in";
}

export function signInStartCall(lane: AccountLane, requestedName = ""): { readonly method: "login.start"; readonly params: { readonly lane: string; readonly account?: string } } | undefined {
  if (lane.custom || !SIGNIN_LANES.has(lane.id)) return undefined;
  const typed = signInSupportsName(lane) ? requestedName.trim() : "";
  if (typed && loginNameProblem(typed)) return undefined;
  const account = typed || signInAccountName(lane);
  return { method: "login.start", params: { lane: lane.id, ...(account ? { account } : {}) } };
}

export function signInStartView(lane: AccountLane, requestedName = ""): SignInView {
  const typed = signInSupportsName(lane) ? requestedName.trim() : "";
  return {
    laneId: lane.id,
    label: lane.label,
    account: (typed && !loginNameProblem(typed) ? typed : signInAccountName(lane)),
    status: "Starting browser sign-in…",
    needsCode: false,
    acceptsCode: false,
  };
}

export function parseSignInEvents(view: SignInView, result: unknown): SignInUpdate {
  let next: SignInView = view;
  if (!isObj(result)) return { view: next };
  let openedUrl: string | undefined;
  for (const raw of arr(result, "events")) {
    if (!isObj(raw)) continue;
    const type = str(raw, "type");
    if (type === "succeeded") {
      const account = str(raw, "account") || next.account;
      return { outcome: { ok: true, message: `Signed in to ${next.label}${account ? ` as ${account}` : ""}.` } };
    }
    if (type === "failed") {
      const why = str(raw, "error") || str(raw, "text");
      return { outcome: { ok: false, message: why ? `Sign-in failed: ${why}` : "Sign-in failed." } };
    }
    if (type === "cancelled") return { outcome: { ok: true, message: "Sign-in cancelled." } };
    const line = str(raw, "text");
    const url = str(raw, "url");
    const code = str(raw, "code");
    if (line) next = { ...next, status: line };
    if (url) {
      if (url !== next.url && /^https?:\/\//.test(url)) openedUrl = url;
      next = { ...next, url };
    }
    if (code) next = { ...next, code };
    if (raw.accepts_code === true || type === "need_code") next = { ...next, acceptsCode: true };
    if (type === "need_code") next = { ...next, needsCode: true };
  }
  if (result.active === false) return { view: next, outcome: { ok: false, message: "The sign-in ended." } };
  return { view: next, ...(openedUrl ? { openedUrl } : {}) };
}

export type KeyKind = "api_key" | "subscription";

export function addKeyKind(lane: AccountLane): KeyKind | undefined {
  if (lane.custom) return "api_key";
  if (["claude", "openai", "openrouter", "vercel"].includes(lane.id)) return "api_key";
  if (["opencode", "glm", "kimi", "qwen", "mistral-vibe"].includes(lane.id)) return "subscription";
  return undefined;
}

export function addKeyTitle(lane: AccountLane): string | undefined {
  const kind = addKeyKind(lane);
  if (!kind) return undefined;
  return `Add ${lane.label} ${kind === "api_key" ? "API key" : "subscription key"}`;
}

export function addKeyCall(
  lane: AccountLane,
  nameInput: string,
  keyInput: string,
): {
  readonly method: "accounts.add_key" | "accounts.custom_key.add";
  readonly params: Record<string, string>;
  readonly account: string;
} | undefined {
  const kind = addKeyKind(lane);
  const apiKey = keyInput.trim();
  if (!kind || !apiKey) return undefined;
  const typed = nameInput.trim();
  if (typed && loginNameProblem(typed)) return undefined;
  const account = typed || nextProfileName(lane.accounts.filter((a) => !a.env).map((a) => a.name));
  if (lane.custom) {
    if (!lane.providerId) return undefined;
    return { method: "accounts.custom_key.add", params: { provider_id: lane.providerId, name: account, api_key: apiKey }, account };
  }
  return { method: "accounts.add_key", params: { lane: lane.id, kind, account, api_key: apiKey }, account };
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

export function removalEligible(lane: AccountLane, account: AccountRow): boolean {
  if (account.env) return false;
  if (lane.custom || addKeyKind(lane) === account.kind) return true;
  return lane.accounts.filter((a) => a.kind === account.kind).length > 1;
}

export function removeCall(lane: AccountLane, account: AccountRow): { readonly method: "accounts.remove" | "accounts.custom_key.remove"; readonly params: { readonly lane?: string; readonly kind?: AccountKind; readonly provider_id?: string; readonly account?: string; readonly name?: string } } | undefined {
  if (!removalEligible(lane, account)) return undefined;
  if (lane.custom) return lane.providerId ? { method: "accounts.custom_key.remove", params: { provider_id: lane.providerId, name: account.name } } : undefined;
  return { method: "accounts.remove", params: { lane: lane.id, kind: account.kind, account: account.name } };
}

export type ProviderApiFormat = "openai" | "anthropic";

export interface ProviderDraftInput {
  readonly original?: string;
  readonly id: string;
  readonly name: string;
  readonly baseUrl: string;
  readonly apiFormat: ProviderApiFormat;
  readonly apiKey: string;
  readonly keyName: string;
  readonly models: string;
  /** Opt-in for edits: clear existing saved keys before applying this draft. */
  readonly clearAuth?: boolean;
}

export interface ProviderSaveCall {
  readonly method: "accounts.custom_provider.save";
  readonly params: Record<string, unknown>;
  readonly id: string;
  readonly label: string;
}

export function providerModelIds(input: string): string[] {
  const out: string[] = [];
  for (const raw of input.split(/[\n,]+/)) {
    const id = raw.trim();
    if (id && !out.includes(id)) out.push(id);
  }
  return out;
}

export function providerDraftProblem(draft: ProviderDraftInput): string | undefined {
  const id = draft.id.trim().toLowerCase();
  if (!/^[a-z0-9_-]{1,40}$/.test(id)) return "Provider ID must be 1–40 lowercase letters, digits, hyphens or underscores.";
  const url = draft.baseUrl.trim();
  if (!/^https?:\/\/\S+$/.test(url) || /[\u0000-\u001f\u007f]/.test(url)) return "Base URL must start with lowercase http:// or https:// and contain no spaces or control characters.";
  if (draft.apiFormat !== "openai" && draft.apiFormat !== "anthropic") return "API format must be openai or anthropic.";
  if (/[\u0000-\u001f\u007f]/.test(draft.name)) return "Display name cannot contain control characters.";
  const key = draft.apiKey.trim();
  if (key) {
    if (/[\u0000-\u001f\u007f]/.test(key)) return "API key cannot contain control characters.";
    const keyName = draft.keyName.trim();
    if (keyName) {
      if (keyName.startsWith("used_")) return "Key name cannot start with used_.";
      const problem = loginNameProblem(keyName);
      if (problem) return problem;
    }
  }
  const original = draft.original?.trim().toLowerCase();
  if (!original) {
    for (const model of providerModelIds(draft.models)) {
      if (/[\u0000-\u001f\u007f]/.test(model)) return "Model IDs cannot contain control characters.";
    }
  }
  return undefined;
}

export function saveCustomProviderCall(draft: ProviderDraftInput): ProviderSaveCall | undefined {
  if (providerDraftProblem(draft)) return undefined;
  const id = draft.id.trim().toLowerCase();
  const label = draft.name.trim() || id;
  const params: Record<string, unknown> = {
    id,
    name: label,
    base_url: draft.baseUrl.trim(),
    api_format: draft.apiFormat,
  };
  const original = draft.original?.trim().toLowerCase();
  if (original) {
    params.original = original;
  } else {
    const models = providerModelIds(draft.models);
    if (models.length > 0) params.models = models.map((m) => ({ id: m }));
  }
  if (original && draft.clearAuth) params.replace_auth = true;
  const key = draft.apiKey.trim();
  if (key) {
    params.api_key = key;
    const keyName = draft.keyName.trim();
    if (keyName) params.key_name = keyName;
  }
  return { method: "accounts.custom_provider.save", params, id, label };
}

export function removeProviderCall(lane: AccountLane): { readonly method: "accounts.custom_provider.remove"; readonly params: { readonly id: string } } | undefined {
  if (!lane.custom || !lane.providerId) return undefined;
  return { method: "accounts.custom_provider.remove", params: { id: lane.providerId } };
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
