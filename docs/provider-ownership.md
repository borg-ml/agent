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

borgd resolves the actual session route in `borg/src/runtime/rt_daemon.grl`;
provider defaults alone are not a complete route inventory. Claude's
subscription transport is in `borg/src/providers/prov_anthropic.grl` and
Codex's in `borg/src/providers/prov_openai.grl`.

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
`agy acp --login`; sign-in and token handling stay in Google's CLI. Choose a
Gemini model in `/model`, or start borgd with `--provider gemini`. Borg does not import its
old Google OAuth files, switch named Google logins, or fall back to API keys.
If retiring an old Borg OAuth grant, revoke it in your Google account; Borg
leaves existing credential files untouched.

Borg uses `agy acp --sandbox` as an agent, not a raw model proxy. Chats and
subagents connected to the same `borgd` share one server for the same login and
launch flags. Full Access runs separately from Auto and Manual. Independent
daemons and custom `--acp-cmd` commands do not share stdio. Prewarming starts
the shared server without opening a conversation; `--no-warm-acp` defers startup
until the first request. Each chat has its own ACP session with a scoped Borg
MCP server, including `runtime_exec` (Python/Bun), the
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
an email on `/usage` and in native provider-usage cards. It's a display label,
not a verified Google identity;
update it if you switch accounts. Borg does not read Antigravity's credentials
or send the label to the provider.

See [Google's Antigravity terms and FAQ](https://antigravity.google/docs/faq/).
Do not share or pool individual entitlements across users. Use a separately
configured Gemini API endpoint and credential for direct model access.

## Several subscription accounts

Claude and ChatGPT keep more than one login at a time. **Add subscription** on
the provider's page in Settings › Providers, with a login name, signs in to a
new persistent authority under `~/.borg/accounts/`, and the credential store
maps the name to that path (`borg/src/providers/prov_auth.grl`). Rotating
tokens are never copied: each login refreshes only its own authority.

Selecting an account writes the same key the adapter already reads
(`claude_subscription_config_dir` / `openai_subscription_auth_file`), so no
adapter keeps account state and no turn can silently change account while it
runs.

Key-billed plans (OpenCode Go, the GLM and Qwen coding plans, Kimi Code) keep
their logins in the same store as a name -> key map, with one selected name per
lane (`default` when none is selected); a turn's key resolves from the
environment, then the selected login.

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

A lane that reports no quota (GLM, Kimi, Qwen and Mistral Vibe) instead rotates
to the login that waited longest, so turns spread over the connected
subscriptions. Automatic rotation stays on subscription logins of the same
provider, never moves to API-key billing, and no adapter keeps account state.

Usage is read per account; **Settings › Providers**, the terminal `/usage`
command, the native **Accounts and usage** overlay, and the mobile
**Accounts & usage** screen report each login's remaining windows or plan,
reset times, and errors. Explicitly selecting a login changes which account
the next turn bills; on lanes with both kinds, selecting a saved API key or an
environment `$NAME` key also changes the billing kind. Running turns stay on
their starting login, key and custom endpoint.

## Where accounts are managed

- **CLI and scripts:** `borg login PROVIDER` starts that provider's connection
  flow (browser sign-in or key prompt); `borg login PROVIDER --api-key` starts
  the saved-key prompt (even on Claude/ChatGPT), and `--account NAME` names a
  browser sign-in for Claude/ChatGPT/Mistral Vibe or the saved key login.
  `borg login codex --auth-file PATH` (or `openai`) selects an existing
  ChatGPT `auth.json` in place after validating its tokens and account id;
  relative paths resolve against the calling shell before the daemon receives
  them, tokens are never copied, a differing `BORG_OPENAI_AUTH_FILE` override is
  refused, and the canonical path plus subscription billing mode persist in
  the credential store. Missing/invalid names are rejected before opening the
  TUI. `borg accounts [--json]` lists connected built-in and
  custom-provider logins with billing, active/environment markers, quota and
  errors. `borg accounts use|remove <provider> <account>` selects or disconnects
  a login (built-in aliases or custom provider id/name; `--kind api_key` or
  `--kind subscription` disambiguates a shared name, and custom providers
  accept `api_key` only). Host environment logins cannot be removed. `borg accounts strategy
  <provider> manual|headroom|drain` changes switching, `borg accounts refresh
  [provider]` reads quota, and `borg accounts reset <provider> [account]`
  previews banked resets unless `--confirm` is passed. A dry-run preview names
  the next usable reset and prints the exact `--id … --confirm` command; an
  explicit unusable or unknown `--id` is refused. All commands call the
  local daemon's account RPCs; `--json` prints the daemon result.
- **Terminal:** `/login` opens **Settings › Providers**; each provider page adds,
  switches, replaces and removes named keys or subscription logins, and shows
  per-login quota. Custom-provider forms choose OpenAI or Anthropic API format
  in the draft, preserve existing model thinking/limits on edits, list the
  selected format, and stage a replacement API key after Clear authentication
  so Save provider applies the clear and key atomically. `/usage` reports the selected login, and `/usage <provider>
  <account>` reads another named login's limits without switching selection.
- **Native desktop (`borg ui`):** **Accounts and usage** from the Ctrl+Shift+P
  action palette lists built-in and custom-provider logins, quota and refresh
  state without leaving the chat. Enter switches the highlighted login and S
  cycles the provider's Manual / Most headroom / Soonest reset switching policy
  through `accounts.switch` / `accounts.custom_key.switch` / `accounts.strategy`.
  Delete removes a saved login after a second Delete confirmation through
  `accounts.remove` / `accounts.custom_key.remove`; the only remaining OAuth
  subscription login is refused, while key-backed logins stay removable. On a
  custom provider, X twice removes the provider definition and its keys
  through `accounts.custom_provider.remove`. A usable Claude or
  ChatGPT/Codex banked reset is previewed with U and redeemed by a second U
  through `usage.redeem_reset` (irreversible); the selected login detail also
  lists each banked reset's remaining count, cleared windows, expiry and
  unavailable reason. `A` starts browser sign-in through `login.start` /
  `login.poll` / `login.cancel` / `login.code` on subscription lanes, showing
  status, link, device code and an accepted-code field in the overlay while
  existing logins keep working until the new approval succeeds. Claude,
  ChatGPT and Mistral Vibe first offer an optional login-name draft whose blank
  default is the next `Profile N`; the same daemon name rule is checked before starting and
  the draft returns with the error if the host refuses it. `K` opens a masked key dialog that saves through
  `accounts.add_key` / `accounts.custom_key.add` and defaults a blank name to
  the next `Profile N`. `P` adds a custom provider through
  `accounts.custom_provider.save` (validated ID, optional name and model IDs,
  base URL, OpenAI/Anthropic format, optional key/key name); `E` edits a
  custom provider's ID, name, URL or format while preserving its model
  metadata and keys when the key is blank. An opt-in `Clear saved keys` toggle
  can remove saved keys on save (or replace them with a new key). Left/Right
  still switches providers with no logins.
  Published cells can be edited with F5, reviewed with Ctrl+Enter, run once by
  a second F5, and stopped with Ctrl+Shift+.; paired remote clients require the
  host opt-in `borg up --remote-cells` (default off).
- **Mobile (`borg/phone/`):** **Accounts & usage** from the inbox header reads the
  same `accounts.list` / `usage.fetch` daemon state, switches through
  `accounts.switch` / `accounts.custom_key.switch`, offers the same
  switching-policy cycle through `accounts.strategy`, removes saved logins
  after a native confirmation through `accounts.remove` /
  `accounts.custom_key.remove` (environment logins and an OAuth provider's only
  remaining subscription login are not offered for removal), adds a custom
  provider definition through `accounts.custom_provider.save` (ID, optional
  name and comma/newline model IDs, base URL, OpenAI or Anthropic format, and
  optional key/key name) and edits its ID, name, URL or format while preserving
  existing model settings and keys unless the explicit `Clear saved keys`
  option is selected on save, removes a custom provider definition after
  confirmation through `accounts.custom_provider.remove`, previews/confirms
  usable banked-reset
  redemption through `usage.redeem_reset`, shows each banked reset's
  remaining count, cleared windows, expiry and unavailable reason beneath its
  login, shows lane-level provider usage such as Gemini/Gemini CLI quota and
  stale refresh errors, starts subscription sign-in through `login.start` /
  `login.poll` / `login.cancel` / `login.code` with status, link, device code,
  accepted-code entry, open-link and cancel controls and an optional login-name
  field for Claude/ChatGPT/Mistral Vibe (blank keeps the `Profile N` default;
  invalid names are explained before starting), and saves a masked name/key form through
  `accounts.add_key` / `accounts.custom_key.add`. The session header also
  reports the active billing login from session-scoped `settings.context`
  (`turn_billing` while a turn runs, otherwise `next_billing`), refreshing on
  focus and during turns and hiding the badge if the host cannot report it. The
  approval queue mirrors the desktop/TUI truncation guard: requests at the wire
  limits (title 247 B, tool 117 B, detail 7997 B) stay visible with “Review
  blocked” and no decision buttons, and long untruncated details expand for
  full review. The TUI likewise refuses truncated requests and pages long
  approval details before a decision. A
  background usage refresh never blocks account actions; an action retires
  the refresh loop and the next view reads the updated daemon state. Published
  Python/JavaScript/TypeScript cell source and outputs render in the mobile
  transcript with show-all controls; editing, explicit review, run, rerun and
  stop use the same one-shot `borg.user_cell` host authority as desktop when
  the host opts in with `borg up --remote-cells` (default off).
- **Other hosts:** all account writes go through Borg daemon RPCs, so the TUI
  `/login`, CLI/remote clients and native UIs share one credential store and
  selection. A host or workflow without a native account screen uses the TUI
  **Settings › Providers** or `/login`; there is no separate web account UI.

Environment logins are read-only host inputs: `$<ENV_VAR>` API-key logins and
the OAuth authority overrides `BORG_CLAUDE_CONFIG_DIR` /
`BORG_OPENAI_AUTH_FILE` appear active, cannot be removed, and refuse switching
to a saved login of the same pinned kind. An environment key can still be
selected to change billing kind while it is set.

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
See [Provider parity](provider-parity.md) and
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
