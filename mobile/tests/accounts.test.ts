import { describe, expect, test } from "bun:test";
import { accountState, accountSummary, defaultLaneId, nextStrategy, parseAccountsModel, removeCall, strategyCall, strategyLabel, switchBlocker, switchCall } from "../src/models/accounts.ts";

const doc = {
  usage_pending: false,
  lanes: [
    {
      lane: "claude",
      label: "Claude",
      billing: "subscription",
      strategy: "manual",
      accounts: [
        { kind: "subscription", name: "default", active: true, status: "ready", usage: { windows: [{ label: "5-hour", used_percent: 17, resets_at_ms: 10 }], banked_count: 1 } },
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
  });

  test("reports remaining quota, statuses and summaries", () => {
    const m = parseAccountsModel(doc);
    const c = m.lanes[0]!.accounts[0]!;
    expect(accountSummary(c)).toBe("5-hour 83% left · 1 banked reset");
    expect(accountState(c)).toEqual({ label: "Active", tone: "ok" });
    const env = m.lanes[0]!.accounts[1]!;
    expect(accountState(env)).toEqual({ label: "Env login", tone: "muted" });
    expect(accountSummary(m.lanes[0]!.accounts[2]!)).toBe("API key · pay per use");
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

  test("builds removal calls for saved built-in and custom logins but not environment logins", () => {
    const m = parseAccountsModel(doc);
    const claude = m.lanes[0]!;
    expect(removeCall(claude, claude.accounts[0]!)).toEqual({ method: "accounts.remove", params: { lane: "claude", kind: "subscription", account: "default" } });
    expect(removeCall(claude, claude.accounts[1]!)).toBeUndefined();
    const custom = m.lanes[2]!;
    expect(removeCall(custom, custom.accounts[1]!)).toEqual({ method: "accounts.custom_key.remove", params: { provider_id: "myco", name: "alt" } });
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
