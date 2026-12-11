# Provider ownership

## Boundary

Borg owns the agent loop, context policy, tool execution, permissions, steering,
cancellation, subagents and durable state across providers. Access adapters own
only model transport, authentication, account selection, entitlement reporting,
and the continuation/cache state needed for subscription UX. A provider-owned
conversation must not become authoritative over Borg's journal.

## Current routes

Claude and Codex use Borg's native harness over direct HTTP/SSE model
transports. None of these routes runs a Claude Code CLI, Codex CLI, app server, shared JavaScript
helper or upstream agent loop. Native model access also serves Anthropic, Kimi,
GLM, Qwen, OpenRouter, Vercel and configured OpenAI-compatible endpoints.
OpenCode Go models use the native route; other OpenCode routes, Grok Build and
Muse Code retain separate compatibility transports. Do not treat every OpenCode
credential as a Go subscription, or infer feature parity from catalog presence.

The runtime resolves the actual session route in
`crates/borg-agent-runtime/src/agent.rs`; provider defaults alone are not a
complete route inventory. Claude's subscription transport is in
`crates/borg-provider/src/provider/claude_native_client.rs` and Codex's in
`crates/borg-provider/src/provider/codex_model.rs`.

## Claude login

Run `borg login claude`, or `/login` in an idle Claude thread. Borg performs the
browser sign-in itself, normally using `~/.borg/claude`, separate from Claude
Code's rotating credentials. `BORG_CLAUDE_CONFIG_DIR` overrides the selected
directory. Borg persists that choice as `claude_subscription_config_dir` only
after successful sign-in;
abandoning login does not replace the working selection. Existing saved API
credentials are retained, not selected as a subscription fallback.

A frontend that can take pasted text (the TUI and `borg login`) starts a
paste-only login over SSH or on a Linux host without a display: the authorize
link redirects to Claude's code page, and the user pastes its `code#state`
back. Otherwise the loopback callback is used, and pasting the address the
browser landed on completes it too. Either path checks the login's state
before the code is exchanged.

Login occurs on the executing host. Remote credentials are not copied through
Borg Remote. Refresh and replay remain bound to the selected account; opaque
continuations cannot be reused under a different account. Missing entitlement
or authentication must surface explicitly, never silently switch billing.

## Google Antigravity

Install the official [Antigravity CLI](https://antigravity.google/docs/cli/), put
`agy` on the executing host's `PATH`, then run `borg login gemini`. This invokes
`agy acp --login`; sign-in and token handling stay in Google's CLI. Start with
`borg --provider gemini` (or `--provider antigravity`). Borg does not import its
old Google OAuth files, switch named Google logins, or fall back to API keys.
If retiring an old Borg OAuth grant, revoke it in your Google account; Borg
leaves existing credential files untouched.

Borg uses `agy acp --sandbox` as an agent, not a raw model proxy. Its session
gets the scoped Borg MCP server, including `runtime_exec` (Python/Bun), the
session's workspace and team tools, and authorized integrations via code mode.
In Borg Full Access, `agy` starts with `--dangerously-skip-permissions` to skip
Antigravity's extra prompts. In Auto and Manual, Borg omits that flag, selects
Antigravity's default review mode, and relays ACP permission prompts without granting persistent Antigravity
permissions. Antigravity's sandbox and its own tool policy still apply; use
Borg code mode for workspace work. Borg replays its journal at turn boundaries, including partial output after an
interrupt. A steer cancels the active ACP prompt and sends the new instruction
in the same Antigravity conversation after the old prompt stops. Resolve any
open Antigravity approval before steering. Quota is read from `agy usage --json`. Set
`BORG_ANTIGRAVITY_ACCOUNT_EMAIL` in the environment of the Borg client to show
an email on `/usage`. It's a display label, not a verified Google identity;
update it if you switch accounts. Borg does not read Antigravity's credentials
or send the label to the provider.

See [Google's Antigravity terms and FAQ](https://antigravity.google/docs/faq/).
Do not share or pool individual entitlements across users. Use a separately
configured Gemini API endpoint and credential for direct model access.

## Several subscription accounts

Claude and ChatGPT keep more than one login at a time. `borg login claude
--account work` (or `borg login codex --account work`) signs in to a new
persistent authority under `~/.borg/accounts/`, and the credential store maps
the name to that path in
`crates/borg-provider/src/subscription_accounts.rs`. Rotating tokens are never
copied: each login refreshes only its own authority.

Selecting an account writes the same key the adapter already reads
(`claude_subscription_config_dir` / `openai_subscription_auth_file`), so no
adapter keeps account state and no turn can silently change account while it
runs. A login connected before named accounts is adopted as `default` the first
time another login is named, so it stays visible and switchable.

Key-billed plans (OpenCode Go, the GLM and Qwen coding plans, Kimi Code) keep
their logins in the same store as a name -> key map
(`crates/borg-provider/src/key_accounts.rs`), with one selected name per lane,
and `api_key` resolves environment, then the selected login, then the single
legacy key. A login connected before named accounts is adopted as `default` the
first time another one is named.

### Automatic switching

borgd decides which login a turn spends (`balance_login` / `choose_login` in
`borg/src/runtime/rt_daemon.grl`). It runs once, before a turn's first request,
and selects the login for the provider, so other sessions' later requests spend
it too. A spent limit mid-turn (`usage_limit_reached`) moves the turn to another
login of the same provider before the `[models] fallback` chain, and the spent
login sits out until its reset. The policy is per provider (Settings ->
Providers, or `accounts.strategy`):

- **Soonest reset** (the default) spends the login whose remaining allowance
  expires first, so quota that would be lost at a reset is used before quota
  with a longer horizon. The horizon is the reset of the furthest window that
  still has quota, which is the weekly window where a provider reports one.
  Logins that expire together drain fullest-last.
- **Most headroom** moves to the login with the most quota left when the
  selected one is exhausted or at least 15 points behind it. The margin stops
  two similar logins from trading the selection every turn.
- **Manual** keeps the selected login until a human changes it.

Either automatic strategy ignores a login whose quota is unknown, and only
quota reads that already happened are used: a turn must not wait on a usage
probe to start. A provider that reports no reset times falls back to the
headroom order.

A lane that reports no quota (GLM, Kimi, Qwen) instead rotates to
the login that waited longest, so turns spread over the connected
subscriptions. The choice is always another login of the same provider; it
never moves to API-key billing, and no adapter keeps account state.

Usage is read per account and published with the provider capability snapshot:
`get_provider_capabilities`, the volatile provider appendix and `borg accounts`
all report each login's remaining windows and reset times. The provider's page in
Settings › Providers (humans), `select_provider_account` (agents) and
`borg accounts use` (scripts) change which login the next turn bills. Switching only chooses another login of the same provider; it never
moves a turn to API-key billing.

## Model and replay contract

Adapters normalize text, reasoning, complete tool calls, usage and errors.
Tool-input fragments may drive generation feedback before arguments are complete;
execution waits for a validated call. Usage and transport heartbeats are not
model progress. Cancellation must stop the addressed invocation without replaying
completed tool side effects or cancelling unrelated peers.

Native replay preserves signed thinking and encrypted Responses continuation
state. Context estimates charge known encrypted Responses reasoning overhead;
unrelated opaque signatures are not guessed. Provider-reported context is
authoritative where available. Catalog default, usable and maximum windows are
distinct: advertised maxima do not silently enlarge the selected window.

Compaction changes the model-facing projection, not the canonical journal.
See [Model context](model-context.md), [Provider parity](provider-parity.md), and
[Prompt cache posture](prompt-cache-posture.md). Subscription support must retain
login/recovery, model capabilities, streaming, cache behavior and usage visibility
without API-key substitution or an upstream agent loop.

## Tool execution policy

Every tool action starts synchronously and yields a background `watch_id` after
10 seconds if it is still running. `async: true` opts into immediate background
execution; `blocking: true` opts out of the automatic deadline. Setting both to
true is an error. `async: false` is equivalent to the default, not an unbounded
wait. These controls are shared across tools, including explicit waits, shell
commands, persistent runtimes, and external MCP calls; there is no eligibility
allowlist. Approval still gates execution.

Left-clicking a running foreground action yields it immediately, even when
`blocking: true`. This changes only where it is awaited: the same execution
continues without cancellation or restart. Background rows retain their running
state until their watcher completes, and later clicks inspect details instead
of toggling the execution back. Retrieve background results with `list_watchers`
and cancel only with `stop_watcher`.
