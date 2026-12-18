import { describe, expect, test } from "bun:test";
import { accountState, accountSummary, addKeyCall, addKeyKind, addKeyTitle, bankedResetSummary, defaultLaneId, expiryLabel, loginNameProblem, nextProfileName, nextStrategy, parseAccountsModel, parseBillingContext, parseSignInEvents, redeemCall, redeemOutcome, removalEligible, providerDraftProblem, providerModelIds, removeCall, removeProviderCall, saveCustomProviderCall, signInAccountName, signInLabel, signInStartCall, signInStartView, signInSupportsName, strategyCall, strategyLabel, switchBlocker, switchCall, usableReset } from "../src/models/accounts.ts";

const doc = {
  usage_pending: false,
  lanes: [
    {
      lane: "claude",
      label: "Claude",
      billing: "subscription",
      strategy: "manual",
      accounts: [
        { kind: "subscription", name: "default", active: true, status: "ready", usage: { windows: [{ label: "5-hour", used_percent: 17, resets_at_ms: 10 }], banked_count: 1, banked: [{ label: "Reset A", program: "cedar_ember", id: "grant-1", clears: ["5-hour"], usable_now: true, expires_at_ms: 1800000000000, resets_left: 2 }] } },
        { kind: "api_key", name: "$ANTHROPIC_API_KEY", active: false, env: true },
        { kind: "api_key", name: "work", active: false },
      ],
    },
    {
      lane: "opencode",
      label: "OpenCode Go",
      billing: "subscription",
      strategy: "manual",
      accounts: [
        { kind: "subscription", name: "$OPENCODE_GO_API_KEY", active: true, env: true, usage: { windows: [{ label: "Rolling", used_percent: 80 }] } },
        { kind: "subscription", name: "blue", active: false },
      ],
    },
  ],
  custom_providers: [{ id: "myco", name: "MyCo", base_url: "https://api.myco.dev/v1", keys: [{ name: "work", active: true, masked: "sk-...cdef" }, { name: "alt", active: false, masked: "sk-...9999" }] }],
};

describe("accounts model", () => {
  test("parses lanes and custom keys without secrets", () => {
    const m = parseAccountsModel(doc);
    expect(m.lanes.map((l) => l.id)).toEqual(["claude", "opencode", "custom:myco"]);
    expect(m.lanes[0]!.accounts.map((a) => a.name)).toEqual(["default", "$ANTHROPIC_API_KEY", "work"]);
    expect(m.lanes[2]!.accounts.map((a) => [a.name, a.active])).toEqual([["work", true], ["alt", false]]);
    expect(JSON.stringify(m)).not.toContain("masked");
    expect(JSON.stringify(m)).not.toContain("sk-");
    expect(defaultLaneId(m)).toBe("claude");
    const legacy = parseAccountsModel({ lanes: [{ lane: "openai", label: "ChatGPT", billing: "api_key", strategy: "manual", accounts: [{ kind: "api-key", name: "work", active: false }] }] }).lanes[0]!;
    expect(legacy.accounts[0]!.kind).toBe("api_key");
    expect(switchCall(legacy, legacy.accounts[0]!)).toEqual({ method: "accounts.switch", params: { lane: "openai", kind: "api_key", account: "work" } });
    expect(accountSummary(legacy.accounts[0]!)).toBe("API key · pay per use");
    expect(parseAccountsModel({ lanes: [], error: "credential store is unreadable" }).error).toBe("credential store is unreadable");
    expect(parseAccountsModel({ lanes: [], error: "" }).error).toBeUndefined();
  });

  test("reports remaining quota, statuses and summaries", () => {
    const m = parseAccountsModel(doc);
    const c = m.lanes[0]!.accounts[0]!;
    expect(accountSummary(c)).toBe("5-hour 83% left · 1 banked reset");
    expect(accountState(c)).toEqual({ label: "Active", tone: "ok" });
    const env = m.lanes[0]!.accounts[1]!;
    expect(accountState(env)).toEqual({ label: "Env API key", tone: "muted" });
    expect(accountSummary(m.lanes[0]!.accounts[2]!)).toBe("API key · pay per use");
    const envSub = m.lanes[1]!.accounts[0]!;
    expect(accountState(envSub)).toEqual({ label: "Env active", tone: "warn" });
    expect(accountState({ ...envSub, active: false })).toEqual({ label: "Env login", tone: "muted" });
  });

  test("cycles automatic switching strategy and skips custom providers", () => {
    expect(nextStrategy("manual")).toBe("headroom");
    expect(nextStrategy("headroom")).toBe("drain");
    expect(nextStrategy("drain")).toBe("manual");
    expect(nextStrategy("")).toBeUndefined();
    expect(strategyLabel("drain")).toBe("Soonest reset");
    const m = parseAccountsModel(doc);
    expect(strategyCall(m.lanes[0]!)).toEqual({ method: "accounts.strategy", params: { lane: "claude", strategy: "headroom" } });
    expect(strategyCall(m.lanes[2]!)).toBeUndefined();
  });

  test("builds removal calls for saved built-in and custom logins but not environment or last OAuth logins", () => {
    const m = parseAccountsModel(doc);
    const claude = m.lanes[0]!;
    expect(removalEligible(claude, claude.accounts[0]!)).toBe(false);
    expect(removeCall(claude, claude.accounts[0]!)).toBeUndefined();
    expect(removeCall(claude, claude.accounts[1]!)).toBeUndefined();
    expect(removeCall(claude, claude.accounts[2]!)).toEqual({ method: "accounts.remove", params: { lane: "claude", kind: "api_key", account: "work" } });
    const two = parseAccountsModel({ lanes: [{ lane: "claude", label: "Claude", billing: "subscription", strategy: "manual", accounts: [{ kind: "subscription", name: "one", active: true }, { kind: "subscription", name: "two", active: false }] }] }).lanes[0]!;
    expect(removeCall(two, two.accounts[0]!)).toEqual({ method: "accounts.remove", params: { lane: "claude", kind: "subscription", account: "one" } });
    const opencode = m.lanes[1]!;
    expect(removeCall(opencode, opencode.accounts[0]!)).toBeUndefined();
    expect(removeCall(opencode, opencode.accounts[1]!)).toEqual({ method: "accounts.remove", params: { lane: "opencode", kind: "subscription", account: "blue" } });
    const custom = m.lanes[2]!;
    expect(removeCall(custom, custom.accounts[1]!)).toEqual({ method: "accounts.custom_key.remove", params: { provider_id: "myco", name: "alt" } });
  });

  test("plans banked reset redemption only for Claude/ChatGPT subscriptions with a usable reset", () => {
    const m = parseAccountsModel(doc);
    const claude = m.lanes[0]!;
    const account = claude.accounts[0]!;
    expect(account.bankedCount).toBe(1);
    expect(account.banked[0]).toEqual({ label: "Reset A", program: "cedar_ember", id: "grant-1", clears: ["5-hour"], reason: "", expiresAtMs: 1800000000000, usableNow: true, resetsLeft: 2 });
    expect(usableReset(account)).toEqual({ label: "Reset A", program: "cedar_ember", id: "grant-1", clears: ["5-hour"], reason: "", expiresAtMs: 1800000000000 });
    expect(redeemCall(claude, account)).toEqual({ method: "usage.redeem_reset", params: { lane: "claude", account: "default", program: "cedar_ember", grant_id: "grant-1" } });
    expect(expiryLabel(1800000000000, 1800000000000 - (2 * 86400 + 3 * 3600) * 1000)).toBe("in 2d 3h");
    expect(expiryLabel(1000, 1000)).toBe("expired");
    expect(bankedResetSummary(account.banked[0]!, 1800000000000 - (2 * 86400 + 3 * 3600) * 1000)).toBe("Reset A · 2 left · clears 5-hour · expires in 2d 3h · usable now");
    const custom = m.lanes[2]!;
    expect(redeemCall(custom, custom.accounts[0]!)).toBeUndefined();
    const codex = parseAccountsModel({
      lanes: [
        {
          lane: "openai",
          label: "ChatGPT",
          billing: "subscription",
          strategy: "manual",
          accounts: [
            { kind: "subscription", name: "work", active: true, usage: { banked_count: 1, banked: [{ label: "Full reset", program: "codex_credit", id: "credit-9", clears: ["5-hour", "Weekly"], usable_now: true }] } },
            { kind: "subscription", name: "waiting", active: false, usage: { banked_count: 1, banked: [{ label: "Queued", program: "codex_credit", id: "credit-10", usable_now: false, reason: "queued" }] } },
          ],
        },
      ],
    });
    const chatgpt = codex.lanes[0]!;
    expect(redeemCall(chatgpt, chatgpt.accounts[0]!)).toEqual({ method: "usage.redeem_reset", params: { lane: "openai", account: "work", program: "codex_credit", credit_id: "credit-9" } });
    expect(redeemCall(chatgpt, chatgpt.accounts[1]!)).toBeUndefined();
    expect(bankedResetSummary(chatgpt.accounts[1]!.banked[0]!, 0)).toBe("Queued · queued");
    expect(redeemOutcome({ redeem: { ok: true, message: "Reset applied." } })).toEqual({ ok: true, message: "Reset applied." });
    expect(redeemOutcome({ redeem: { ok: false, outcome: "ineligible" } })).toEqual({ ok: false, message: "Banked reset was not redeemed: ineligible" });
  });

  test("parses the active billing login from session context", () => {
    expect(parseBillingContext({ turn_billing: "Claude sub · work", next_billing: "Claude sub · other" })).toBe("Claude sub · work");
    expect(parseBillingContext({ next_billing: " API key · team " })).toBe("API key · team");
    expect(parseBillingContext({ turn_billing: "  ", next_billing: "Codex sub · home" })).toBe("Codex sub · home");
    expect(parseBillingContext({ next_billing: "line\nbreak" })).toBeUndefined();
    expect(parseBillingContext({ next_billing: "x".repeat(97) })).toBeUndefined();
    expect(parseBillingContext({})).toBeUndefined();
    expect(parseBillingContext(undefined)).toBeUndefined();
  });

  test("plans subscription sign-in with Profile names and parses daemon login events", () => {
    const m = parseAccountsModel(doc);
    const claude = m.lanes[0]!;
    expect(signInSupportsName(claude)).toBe(true);
    expect(signInStartCall(claude)).toEqual({ method: "login.start", params: { lane: "claude", account: "Profile 1" } });
    expect(signInStartCall(claude, " work ")).toEqual({ method: "login.start", params: { lane: "claude", account: "work" } });
    expect(signInStartCall(claude, "strategy")).toBeUndefined();
    expect(signInStartCall(claude, "a/b")).toBeUndefined();
    expect(signInStartView(claude, "work")).toMatchObject({ account: "work" });
    expect(signInStartCall(claude, "bad\nname")).toBeUndefined();
    expect(loginNameProblem("")).toBeUndefined();
    expect(loginNameProblem("  Work 2  ")).toBeUndefined();
    expect(loginNameProblem("strategy")).toBeDefined();
    expect(loginNameProblem("1team")).toBeUndefined();
    expect(loginNameProblem("-team")).toBeDefined();
    expect(loginNameProblem("a  b")).toBeDefined();
    expect(loginNameProblem("team.")).toBeDefined();
    expect(loginNameProblem("x".repeat(41))).toBeDefined();
    expect(signInLabel(claude)).toBe("Add subscription");
    expect(nextProfileName(["default", "profile 1"])).toBe("Profile 2");
    const openai = parseAccountsModel({ lanes: [{ lane: "openai", label: "ChatGPT", billing: "api_key", strategy: "manual", accounts: [{ kind: "api_key", name: "work", active: true }] }] }).lanes[0]!;
    expect(signInAccountName(openai)).toBe("");
    expect(signInStartCall(openai)).toEqual({ method: "login.start", params: { lane: "openai" } });
    expect(signInStartCall(openai, "team")).toEqual({ method: "login.start", params: { lane: "openai", account: "team" } });
    const google = parseAccountsModel({ lanes: [{ lane: "google", label: "Gemini", billing: "subscription", strategy: "manual", accounts: [] }] }).lanes[0]!;
    expect(signInSupportsName(google)).toBe(false);
    expect(signInStartCall(google, "team")).toEqual({ method: "login.start", params: { lane: "google" } });
    const vibe = parseAccountsModel({ lanes: [{ lane: "mistral-vibe", label: "Mistral Vibe", billing: "subscription", strategy: "manual", accounts: [{ kind: "subscription", name: "default", active: true }] }] }).lanes[0]!;
    expect(signInSupportsName(vibe)).toBe(true);
    expect(signInAccountName(vibe)).toBe("Profile 1");
    expect(signInStartCall(vibe)).toEqual({ method: "login.start", params: { lane: "mistral-vibe", account: "Profile 1" } });
    expect(signInStartCall(vibe, "work")).toEqual({ method: "login.start", params: { lane: "mistral-vibe", account: "work" } });
    expect(signInLabel(vibe)).toBe("Add subscription");
    expect(signInLabel(openai)).toBe("Add subscription");
    const opencode = m.lanes[1]!;
    expect(signInStartCall(opencode)).toBeUndefined();

    const initial = signInStartView(claude);
    expect(initial.acceptsCode).toBe(false);
    const opened = parseSignInEvents(initial, { events: [{ type: "url", text: "Open the link", url: "https://claude.ai/oauth", code: "ABCD-1234", accepts_code: true }] });
    expect(opened.openedUrl).toBe("https://claude.ai/oauth");
    expect(opened.view).toMatchObject({ status: "Open the link", url: "https://claude.ai/oauth", code: "ABCD-1234", needsCode: false, acceptsCode: true });
    const need = parseSignInEvents(opened.view!, { events: [{ type: "need_code", text: "Paste code" }] });
    expect(need.view?.needsCode).toBe(true);
    expect(need.view?.acceptsCode).toBe(true);
    const rejected = parseSignInEvents(need.view!, { events: [{ type: "url", text: "Paste rejected", url: "https://claude.ai/oauth", accepts_code: true }] });
    expect(rejected.outcome).toBeUndefined();
    expect(rejected.view).toMatchObject({ status: "Paste rejected", acceptsCode: true, needsCode: true });
    expect(parseSignInEvents(need.view!, { active: true, events: [] }).openedUrl).toBeUndefined();
    expect(parseSignInEvents(need.view!, { events: [{ type: "succeeded", account: "Profile 1" }] }).outcome).toEqual({ ok: true, message: "Signed in to Claude as Profile 1." });
    expect(parseSignInEvents(need.view!, { events: [{ type: "failed", error: "expired" }] }).outcome).toEqual({ ok: false, message: "Sign-in failed: expired" });
    expect(parseSignInEvents(need.view!, { active: false, events: [] }).outcome).toEqual({ ok: false, message: "The sign-in ended." });
    expect(parseSignInEvents(need.view!, { events: [{ type: "cancelled" }] }).outcome).toEqual({ ok: true, message: "Sign-in cancelled." });
  });

  test("plans adding saved keys with next free Profile names and rejects sign-in-only lanes", () => {
    const m = parseAccountsModel(doc);
    const claude = m.lanes[0]!;
    expect(addKeyKind(claude)).toBe("api_key");
    expect(addKeyTitle(claude)).toBe("Add Claude API key");
    expect(addKeyCall(claude, "", "  sk-ant-new  ")).toEqual({ method: "accounts.add_key", params: { lane: "claude", kind: "api_key", account: "Profile 1", api_key: "sk-ant-new" }, account: "Profile 1" });
    expect(addKeyCall(claude, "Team Work", "sk-ant-new")).toMatchObject({ params: { account: "Team Work" } });
    expect(addKeyCall(claude, "Team Work", "   ")).toBeUndefined();
    expect(addKeyCall(claude, "bad/name", "sk-ant-new")).toBeUndefined();
    expect(addKeyCall(claude, "strategy", "sk-ant-new")).toBeUndefined();
    expect(addKeyCall(claude, "Team 2", "sk-ant-new")).toMatchObject({ params: { account: "Team 2" } });
    const opencode = m.lanes[1]!;
    expect(addKeyKind(opencode)).toBe("subscription");
    expect(addKeyCall(opencode, "", "oc-key")).toEqual({ method: "accounts.add_key", params: { lane: "opencode", kind: "subscription", account: "Profile 1", api_key: "oc-key" }, account: "Profile 1" });
    const custom = m.lanes[2]!;
    expect(addKeyCall(custom, "alt2", "sk-custom")).toEqual({ method: "accounts.custom_key.add", params: { provider_id: "myco", name: "alt2", api_key: "sk-custom" }, account: "alt2" });
    expect(removeProviderCall(custom)).toEqual({ method: "accounts.custom_provider.remove", params: { id: "myco" } });
    expect(custom).toMatchObject({ baseUrl: "https://api.myco.dev/v1", apiFormat: "openai" });
    const draft = { id: " Local ", name: "Local", baseUrl: "http://127.0.0.1:11434/v1", apiFormat: "openai" as const, apiKey: "sk-local", keyName: "main", models: "qwen3, qwen3, \n second-model " };
    expect(providerModelIds(draft.models)).toEqual(["qwen3", "second-model"]);
    expect(providerDraftProblem(draft)).toBeUndefined();
    expect(saveCustomProviderCall(draft)).toEqual({
      method: "accounts.custom_provider.save", id: "local", label: "Local",
      params: { id: "local", name: "Local", base_url: "http://127.0.0.1:11434/v1", api_format: "openai", models: [{ id: "qwen3" }, { id: "second-model" }], api_key: "sk-local", key_name: "main" },
    });
    expect(saveCustomProviderCall({ ...draft, original: "local", id: "local2", name: "", apiKey: "", keyName: "ignored", models: "changed" })).toEqual({
      method: "accounts.custom_provider.save", id: "local2", label: "local2",
      params: { id: "local2", original: "local", name: "local2", base_url: "http://127.0.0.1:11434/v1", api_format: "openai" },
    });
    expect(saveCustomProviderCall({ ...draft, original: "local", id: "local", name: "", apiKey: "", keyName: "", models: "", clearAuth: true })).toEqual({
      method: "accounts.custom_provider.save", id: "local", label: "local",
      params: { id: "local", original: "local", name: "local", base_url: "http://127.0.0.1:11434/v1", api_format: "openai", replace_auth: true },
    });
    expect(saveCustomProviderCall({ ...draft, original: "local", id: "local", name: "", apiKey: "sk-new", keyName: "main", models: "", clearAuth: true })).toMatchObject({
      params: { original: "local", replace_auth: true, api_key: "sk-new", key_name: "main" },
    });
    expect(saveCustomProviderCall({ ...draft, clearAuth: true })?.params.replace_auth).toBeUndefined();
    expect(providerDraftProblem({ ...draft, id: "big boss" })).toContain("Provider ID");
    expect(providerDraftProblem({ ...draft, baseUrl: "ftp://bad" })).toContain("Base URL");
    expect(providerDraftProblem({ ...draft, baseUrl: "https://bad url/v1" })).toContain("Base URL");
    expect(providerDraftProblem({ ...draft, baseUrl: "HTTPS://api.example/v1" })).toContain("Base URL");
    expect(providerDraftProblem({ ...draft, baseUrl: "https://api.example/v1\u0000" })).toContain("Base URL");
    expect(providerDraftProblem({ ...draft, keyName: "used_old" })).toContain("used_");
    expect(providerDraftProblem({ ...draft, keyName: "team one", apiKey: "" })).toBeUndefined();
    expect(providerDraftProblem({ ...draft, name: "bad\nname" })).toContain("Display name");
    expect(saveCustomProviderCall({ ...draft, id: "" })).toBeUndefined();
    expect(removeProviderCall(claude)).toBeUndefined();
    const gemini = parseAccountsModel({ lanes: [{ lane: "google", label: "Gemini", billing: "subscription", strategy: "manual", accounts: [] }] }).lanes[0]!;
    expect(addKeyKind(gemini)).toBeUndefined();
    expect(addKeyTitle(gemini)).toBeUndefined();
    expect(addKeyCall(gemini, "x", "y")).toBeUndefined();
  });

  test("parses and reports lane-level provider usage such as Gemini", () => {
    const google = parseAccountsModel({
      lanes: [
        {
          lane: "google", label: "Gemini", billing: "subscription", strategy: "manual", accounts: [],
          usage: { windows: [{ label: "Weekly", used_percent: 73 }], plan: "Google AI", detail: "agy quota" },
          stale_error: "timeout", email: "person@example.test",
        },
      ],
    }).lanes[0]!;
    expect(google.accounts).toEqual([]);
    expect(google.usageSummary).toBe("Weekly 27% left");
    expect(google.usageDetail).toBe("agy quota · refresh failed: timeout");
    expect(google.usageStale).toBe(true);
    expect(google.email).toBe("person@example.test");
    const planOnly = parseAccountsModel({
      lanes: [{ lane: "google", label: "Gemini", billing: "subscription", strategy: "manual", accounts: [], usage: { plan: "Pro" } }],
    }).lanes[0]!;
    expect(planOnly.usageSummary).toBe("Pro plan");
    expect(planOnly.usageDetail).toBe("");
    expect(planOnly.usageStale).toBe(false);
    const custom = parseAccountsModel(doc).lanes[2]!;
    expect(custom.usageSummary).toBe("");
    expect(custom.usageStale).toBe(false);
    expect(custom.email).toBe("");
  });

  test("blocks saved keys pinched by an environment login but allows selecting the environment login", () => {
    const m = parseAccountsModel(doc);
    const claude = m.lanes[0]!;
    expect(switchBlocker(claude, claude.accounts[0]!)).toBe("Already active for new turns.");
    expect(switchBlocker(claude, claude.accounts[1]!)).toBeUndefined();
    expect(switchBlocker(claude, claude.accounts[2]!)).toContain("ANTHROPIC_API_KEY overrides saved API keys");
    expect(switchCall(claude, claude.accounts[1]!)).toEqual({ method: "accounts.switch", params: { lane: "claude", kind: "api_key", account: "$ANTHROPIC_API_KEY" } });
    const custom = m.lanes[2]!;
    expect(accountSummary(custom.accounts[1]!)).toBe("API key · pay per use");
    expect(custom.accounts[1]!.endpoint).toBe("https://api.myco.dev/v1");
    expect(switchBlocker(custom, custom.accounts[1]!)).toBeUndefined();
    expect(switchCall(custom, custom.accounts[1]!)).toEqual({ method: "accounts.custom_key.switch", params: { provider_id: "myco", name: "alt" } });
  });
});
