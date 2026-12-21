# Borg — Providers & Tools Wire Contract

Status: spec of the provider and tool wire behaviour implemented in `borg/src` (Grail), `native/` and
`borg/src/display/`. Code comments cite its section numbers (`providers_tools_contract.md §6.4`);
keep them stable.

Global invariants:

* No silent billing fallback. A subscription login that is expired or cannot be refreshed is an explicit
  error, never an API-key turn. API-key billing is used only when it is selected
  (`claude_auth_mode` / `openai_auth_mode` = `api-key`) or when no subscription login exists; mode
  `subscription` forbids it (`borg/src/providers/prov_auth.grl`).
* Never copy a rotating refresh token. Select an *authority* (file/dir) and refresh it in place under
  its lock. New Borg logins are written to Borg-owned authorities, never to Claude Code's directory.
* A rotated grant is written (compare-and-swap under the lock) before the new access token is used.
* Secrets have no serializer and are never journaled.
* Credential files are written atomically (temp file in same dir → `fsync` → rename → dir `fsync`) with mode `0600`
  in a `0700` dir.

---

## 0. Credential discovery

### 0.1 Borg home and the shared credential store

| Item | Value |
|---|---|
| Borg home | `$BORG_HOME` if non-empty, else `$HOME/.borg` |
| Key/value store | `<borg_home>/credentials.json` — flat JSON object `{string: string}` (other members are preserved) |
| Store lock | `<borg_home>/credentials.lock` (exclusive file lock around read-modify-write) |
| Mode | file `0600` |

Keys in `credentials.json`:

| Key | Meaning |
|---|---|
| `<registry>_account_<name>` | named key; API-key registries `anthropic_key`, `openai_key`, `openrouter`, `vercel`; plan-key registries `opencode` (Go), `glm`, `kimi`, `qwen`, `mistral_vibe` |
| `<registry>_account` | selected key name (absent ⇒ `default`) |
| `custom_provider_<id>_key_<name>` | named key of a `[custom_providers.<id>]` entry |
| `opencode_api_key` | OpenCode Zen key (after env `OPENCODE_API_KEY`) |
| `active_subscription` | active coding plan `glm` / `kimi` / `qwen` (env `BORG_SUBSCRIPTION` wins) |
| `openai_auth_mode` | `subscription` \| `api-key` (absent = the ChatGPT login if any, else an API key; unknown value is an error) |
| `claude_auth_mode` | `subscription` \| `api-key` (absent = the Claude login if any, else an API key) |
| `claude_subscription_config_dir` | selected Claude authority dir (env `BORG_CLAUDE_CONFIG_DIR` wins) |
| `openai_subscription_auth_file` | selected ChatGPT `auth.json` (env `BORG_OPENAI_AUTH_FILE` wins) |
| `claude_account_<name>`, `openai_account_<name>` | named login → authority path |
| `<lane>_account_strategy` | account switching policy (reserved name `strategy`) |

API-key resolution order: env var → selected named key `<registry>_account_<selected>`. Env names:
`ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, `OPENROUTER_API_KEY`, `VERCEL_AI_GATEWAY_API_KEY`, `OPENCODE_GO_API_KEY`,
`ZAI_API_KEY` (GLM), `KIMI_API_KEY`, `BAILIAN_CODING_PLAN_API_KEY` (Qwen), `BORG_MISTRAL_VIBE_KEY`. Mistral (non-Vibe)
reads `MISTRAL_API_KEY` only.

An environment key is a separate login named `$<ENV_VAR>`, not the saved selection. `accounts.list` marks it
`"env":true`; it is active when its kind bills turns (otherwise inactive, so selecting it can change from a
subscription to that API-key kind). Switching to a saved key of that kind fails with `env_override` and leaves the
stored selection untouched; switching to the environment login itself is allowed. Unset the variable to switch to a
saved key. Usage reads can name either a saved key or `$<ENV_VAR>` exactly: saved OpenCode Go keys resolve their own
credential for `/usage` and automatic comparison without changing the selection; turns stay bound to the credential
they started with. The OAuth authority overrides `BORG_CLAUDE_CONFIG_DIR` / `BORG_OPENAI_AUTH_FILE` work the same way:
when the pinned path is not one of the named logins, `accounts.list` includes an active `env:true` login named
`$BORG_CLAUDE_CONFIG_DIR` / `$BORG_OPENAI_AUTH_FILE`, and resolved credentials, usage entries and billing labels use
that name. This also applies with no named logins when the pinned path is not ordinary discovery
(`default_claude_dir()` / `default_openai_file()`). With no named logins, a pin naming the ordinary default path
keeps the `default` login identity; with named logins present it is still an environment login. Selecting that pinned login is allowed without writing the stored selection (for example to
return from API-key billing to subscription); selecting a saved login still fails `env_override`, and the
environment login cannot be removed. When the pinned path matches a saved login, that saved login is shown active with `env:true` (and is refused for removal while pinned); other saved logins of that kind are marked environment-overridden and switching to them fails `env_override`. The no-quota coding-plan lanes (GLM, Kimi, Qwen) and Mistral Vibe also resolve and record an
explicitly named login (active or inactive saved/env) for a report; an absent or unconnected name is refused and
nothing is written. Concurrent usage comparison fetches each
Claude, ChatGPT, OpenCode Go and Mistral Vibe login's own limits/plan (Mistral via the whoami endpoint).

Every keyed add, replace, remove and switch validates the requested login name against the same rules
(`strategy`, `used_` and path-unsafe names refused); switching also accepts the exact `$NAME` environment login
while that override is active and refuses an absent or made-up one without touching the credential store.

No-quota lanes (GLM, Kimi, Qwen and Mistral Vibe) rotate under automatic strategies by the least recently
selected login; a turn never waits for a quota probe to choose.

A running turn is bound to its starting login across tool results, retries and compaction: Claude, ChatGPT and
OpenCode Go bind the authority/key identity from §0.2, and keyed chat lanes (GLM, Kimi, Qwen, OpenRouter, Vercel,
Mistral Vibe) plus custom providers bind their scope (`<registry>` or `custom:<id>`), account name and key digest.
A custom provider also keeps its starting `base_url` and `api_format` for that turn while its configuration is
edited. Another session switching selection never moves a running turn; a replaced or removed key fails that turn
("The login for this turn changed. Check /login and retry.") instead of spending another login. `settings.context`
reports this running turn's `turn_billing` label as `<provider label> · <account>`. While idle with
`billing:true`, `settings.context` returns `next_billing` in the same form for the selected Claude/ChatGPT/OpenCode Go
login, coding-plan or API-key lane login, and custom-provider active key (`<name> · <key name>`).
Quota-exhaustion failover verifies that the bound login still matches the current selection before marking it spent;
an older turn's 429 cannot mark a newly selected key spent or retry on another key.

Removing the last saved API key on a lane with explicit API-key billing clears `claude_auth_mode` / `openai_auth_mode`
(back to discovery of the connected subscription), unless an environment key of that registry currently overrides
saved keys and keeps that billing kind selected. Removing the last saved key on the active coding plan moves
`active_subscription` to another connected plan (`glm` / `kimi` / `qwen`) or clears it, unless an environment key of
that plan remains. Removing the only saved key of either kind always clears its stored selection even if that
selection had become stale. Selecting a different saved key while several remain keeps the mode and moves the
selection to the next key.

### 0.2 Subscription authorities and multi-account

| Provider | Authority discovery order |
|---|---|
| Claude | (1) `BORG_CLAUDE_CONFIG_DIR` / stored `claude_subscription_config_dir`; (2) `$CLAUDE_SECURESTORAGE_CONFIG_DIR`; (3) `$CLAUDE_CONFIG_DIR`; (4) `~/.claude` (first non-empty). Lock paths use the canonicalized dir (locks follow the symlink target). |
| Claude Borg-owned login | a new login goes to `<borg_home>/accounts/claude/<name>/`, else the selected authority, else `<borg_home>/claude` |
| ChatGPT | (1) `BORG_OPENAI_AUTH_FILE` / stored `openai_subscription_auth_file`; (2) `<borg_home>/openai-subscription.json` if exists; (3) `${CODEX_HOME:-~/.codex}/auth.json` if it has an object `tokens`; (4) else (2) as the target for a new login |
| Named accounts | `<borg_home>/accounts/claude/<name>/` (dir) and `<borg_home>/accounts/openai/<name>/auth.json`; name: 1–40 printable ASCII, starts alnum, no `/\:*?"<>|`, no trailing space/`.`, no double space |
| Switching | `select_account(lane, name)` rewrites the *selection key* (`claude_subscription_config_dir` / `openai_subscription_auth_file`) — the next turn reads it; `default` clears it; an env override makes switching refuse |
| Legacy | a host with no named accounts reports its single login as `default` |
| Codex API key | `${CODEX_HOME:-~/.codex}/auth.json` → `OPENAI_API_KEY` field (after the OpenAI key registry) |
| OpenCode | `$OPENCODE_AUTH_CONTENT` (inline JSON) else `${XDG_DATA_HOME:-~/.local/share}/opencode/auth.json`; Go key at `["opencode-go"]["key"]`, Zen key at `["opencode"]["key"]` |
| Antigravity | none — the `agy` CLI owns its login (`agy acp --login`); Borg removes `GEMINI_API_KEY`/`GOOGLE_API_KEY` from its env |
| Grok, Muse | none — `grok login` / `muse login` run the vendor sign-in; Grok has no borgd inference route, Muse runs through `muse acp` (§4.1) |

---

## 1. Claude subscription (Anthropic OAuth) — direct HTTP/SSE, no CLI

Wire baseline: Claude Code **2.1.296** (`prov_anthropic::CC_VERSION`).

### 1.1 Credential document (`<authority>/.credentials.json`)

```json
{
  "claudeAiOauth": {
    "accessToken": "…", "refreshToken": "…", "expiresAt": 1765000000000,          // ms epoch
    "refreshTokenExpiresAt": 1767000000000,                                        // optional, ms
    "scopes": ["user:profile","user:inference", "…"],                              // when present, MUST contain user:inference
    "subscriptionType": "max|pro|team|enterprise", "rateLimitTier": "…",
    "clientId": "9d1c250a-e61b-44d9-88ed-5944d1962f5e"                             // written on login; refresh always sends this id
  },
  "borgClaudeSubscription": {"accountUuid": "…", "organizationUuid": "…"}          // Borg binding (optional)
}
```
Unknown top-level fields are preserved (load → patch → save); the `borgClaudeSubscription` binding is rewritten.

Storage (`prov_auth.grl`):
* File store only: `<dir>/.credentials.json`, atomic `0600` write. No macOS Keychain store.
* Locks are **directories** (proper-lockfile compatible, `mkdir`, stale after 60 s):
  refresh lock `<dir>/.oauth_refresh.lock` **and** `<dir>.lock`; write lock `<dir>/.storage-write.lock`.

Account identity: `borgClaudeSubscription.{accountUuid, organizationUuid}`; a login or refresh for a different
account/org is a hard error with the credentials untouched.

### 1.2 OAuth endpoints

| Op | Method/URL | Headers | Body |
|---|---|---|---|
| Authorize (browser) | `GET https://claude.com/cai/oauth/authorize?code=true&client_id=9d1c250a-e61b-44d9-88ed-5944d1962f5e&response_type=code&redirect_uri=<R>&scope=<S>&code_challenge=<b64url(sha256(verifier))>&code_challenge_method=S256&state=<b64url(32B)>` | — | — |
| Redirect `R` | manual: `https://platform.claude.com/oauth/code/callback`; loopback: `http://localhost:<port>/callback` | | |
| Scopes `S` | `user:profile user:inference user:sessions:claude_code user:mcp_servers user:file_upload user:plugins` | | |
| Exchange | `POST https://platform.claude.com/v1/oauth/token` | `Content-Type: application/json`, `User-Agent: axios/1.15.2`, `Accept: application/json, text/plain, */*` | `{"grant_type":"authorization_code","code","redirect_uri","client_id","code_verifier","state"}` |
| Refresh | same URL + headers | | `{"grant_type":"refresh_token","refresh_token","client_id":"9d1c…5e","scope":"<old scopes space-joined>"}` |
| Profile | `GET https://api.anthropic.com/api/oauth/profile` | `Authorization: Bearer`, `User-Agent: claude-code/2.1.296`, `Cache-Control: no-cache`, `Content-Type: application/json` | — |
| Usage | `GET https://api.anthropic.com/api/oauth/usage?cedar_ember=1&at_wall=1&skip_spend=1` | Bearer, `User-Agent: claude-cli/2.1.332 (external, cli)`, `x-app: cli`, `anthropic-client-platform: cli`, `Cache-Control: no-cache`, `anthropic-beta: oauth-2025-04-20` | — |
| Banked reset | `POST https://api.anthropic.com/api/organizations/{org_uuid}/reset_rate_limits` (org must match `[A-Za-z0-9_-]+`) | usage headers | `{"program":"cedar_ember","grant_id"?,"request_id"?}` or `{"program":"juniper_tide"}` |

Exchange/refresh response fields consumed: `access_token`, `expires_in` (s, >0), `scope` (must contain
`user:inference`), optional `refresh_token`, `refresh_token_expires_in`, `account.uuid`, `organization.uuid`.
Login MUST fail if no `refresh_token`; pending login expires after 600 s; state compared in constant time.
The token endpoint answers a `claude-code/*` UA with 429 — hence the axios UA.

Account-endpoint error policy: one request, no retry; 400/401/403 ⇒ rejected (error), other failures ⇒ unavailable
(error). No redirects, 10 s connect / 30 s read timeout, 1 MiB body cap.

Profile → plan mapping: `organization.organization_type` `claude_max|claude_pro|claude_enterprise|claude_team` ⇒
`max|pro|enterprise|team`; `organization.rate_limit_tier` is stored.

### 1.3 Refresh algorithm (coexists with Claude Code on the same store)

1. `needs_refresh` = `now + 300 000 ms ≥ expiresAt`, checked before each turn (`prov_router::ensure_fresh_credential`). An HTTP 401 on a turn does not trigger a refresh.
2. Take the refresh locks (blocking, 10 s timeout; stale locks are broken after 60 s).
3. Under lock, reload; if another process already rotated (no longer `needs_refresh`), use it.
4. POST refresh (§1.2). 400/401/403 ⇒ "reconnect the subscription" error; any other failure ⇒ error with the login unchanged.
5. Compare-and-swap: write only if stored `refreshToken` still equals the one posted; copy `accessToken, refreshToken, expiresAt, refreshTokenExpiresAt, scopes`.
6. Enforce the identity binding (§1.1); the profile is fetched only while the account uuid is unknown.

### 1.4 Inference: `POST https://api.anthropic.com/v1/messages?beta=true`

Request builder: `prov_anthropic::build_request`.

Headers (exact set; `x-api-key` is never sent on this route):
```
authorization: Bearer <accessToken>
content-type: application/json
accept: application/json
anthropic-version: 2023-06-01
x-app: cli
user-agent: claude-cli/2.1.296 (external, borg)
x-claude-code-session-id: <session_id>            # when the turn has a session id
x-claude-code-agent-id: <session_id>              # when the turn has a session id
x-claude-code-parent-agent-id: <parent>          # subagents only
x-client-request-id: <request_id>                 # UUID
anthropic-beta: claude-code-20250219,oauth-2025-04-20[,<betas below>…]
```
Body:
* `body.model` = the model's wire id for known models (unknown ids pass through); `stream:true`.
* Attribution (subscription, with `device_id` and `account_uuid` known):
  `metadata = {"user_id": "<JSON string of {device_id, account_uuid, session_id}>"}`.
  `device_id` is 64 hex in `$HOME/.config/borg/claude-subscription/device-id` (dir `0700`, file `0600`).
* With attribution, prepend system block 0:
  `x-anthropic-billing-header: cc_version=2.1.296.<fp>; cc_entrypoint=borg; cch=00000;[ cc_is_subagent=true;]`
  where `fp = hex(sha256("59cf53e54c78" + c[4]+c[7]+c[20] + "2.1.296"))[..3]`, `c` = UTF-16 units of the first user text (missing ⇒ `'0'`).
* Then **stamp** the serialized bytes (do not re-serialize afterwards): find `"system":[`, locate `cch=00000` within 300 bytes, replace the 5 digits with lowercase hex of `xxh64(normalized(body), seed=0x4d659218e32a3268) & 0xfffff`. `normalized` deletes (byte-pattern, not JSON) the value of every `"model":"<value>"` (key and quotes kept), every `"fallbacks":[…]`, `"fallback_credit_token":"…"`, `"max_tokens":<digits>` together with one adjacent comma.

Request shaping: effort is snapped to the model's ladder (nearest rank, ties upward); thinking-required models never get
thinking disabled; `max_tokens` is clamped to the model's max output; `speed:"fast"` is sent only when fast/ultrafast is
requested and the model offers it.

Betas after the mandatory pair (`prov_anthropic::effective_betas`; also sent as `anthropic-beta` on the API-key route):

| Beta | Condition |
|---|---|
| `interleaved-thinking-2025-05-14` | model has thinking (unknown models: not `claude-3-*`) |
| `effort-2025-11-24` | body sends `output_config.effort` |
| `fast-mode-2026-02-01` | body sends `speed:"fast"` |
| `extended-cache-ttl-2025-04-11` | subscription route |
| `server-side-fallback-2026-06-01` | `[capabilities] claude_refusal_fallback` and the model has a refusal-fallback model (body `fallbacks:[{model}]`), or history replays a fallback block |
| `compact-2026-01-12` | server-side compaction on (`BORG_ANTHROPIC_SERVER_COMPACTION`; body `context_management`) |

Model facts (wire id, thinking, adaptive, thinking-required, efforts, default out, max out, fast) — `prov_types::claude_caps`; efforts ladder `low,medium,high,xhigh,max`; 3-count = low/medium/high, 4-count = +max.

Rate limits: an HTTP 429 whose `anthropic-ratelimit-unified-status: rejected` + `anthropic-ratelimit-unified-reset` (unix s), or `Retry-After`, is ≥ 10 min away becomes `usage_limit_reached` (no retry).

Usage response windows read: `five_hour`, `seven_day`, `seven_day_opus`, `seven_day_sonnet`, `model_scoped[]` each `{utilization: percent, resets_at}`; `extra_usage`, `juniper_tide`.

### 1.5 Request body (shared with Anthropic API-key route)

API-key route: `POST https://api.anthropic.com/v1/messages`, headers `x-api-key`, `anthropic-version: 2023-06-01`, `content-type: application/json`, optional `anthropic-beta`. borgd `--provider-base` overrides the origin.

Body builder (`prov_anthropic.grl`):
* System prompt → `system:[{type:"text",text,cache_control}]`, after the billing block when attributed.
* Cache markers (cache policy `Ephemeral`; `cache_control:{type:"ephemeral"}`, plus `ttl:"1h"` on the subscription route): the system block, **only the last tool**, the last cacheable block (`text`, `tool_result`, `image`, `tool_use`, `compaction`) of the last message that has one, and with ≥ 5 wire messages the preceding user turn — at most 4 markers.
* Tool results → `user` turn `{type:"tool_result",tool_use_id,content[,is_error]}`; consecutive same-role turns are merged (API requires alternation).
* Native assistant replay: signed `thinking`, `redacted_thinking`, `fallback` and `compaction` blocks are replayed; unsigned thinking, empty redacted thinking and `tool_use` blocks whose id has no answered call are dropped.
* Thinking: mode `Adaptive` ⇒ `thinking:{type:"adaptive",display:"summarized"}`; mode `Budget` (non-adaptive Claude, 4096) ⇒ `thinking:{type:"enabled",budget_tokens,display:"summarized"}`, budget clamped below `max_tokens`; `output_config:{effort}` when the model has an effort ladder; effort `none|off|minimal` ⇒ `thinking:{type:"disabled"}`. No `display` value returns the text a model writes before a tool call when the server turns it into a progress-update (`narration`) block: `omitted` leaves it empty, `summarized` and the `updates` beta return a summary; the original exists only in the signature.

### 1.6 Anthropic Messages SSE — exact assembly rules (`prov_anthropic::Stream`)

Framing (`prov_types::SseFeed`): lines split on `\n` (CR stripped), a blank line ends an event; `event:` names the type (fallback: `data.type`); multi-line `data:` joined with `\n`; empty or `[DONE]` ignored; invalid JSON ⇒ protocol error.

| Event | Rule |
|---|---|
| `message_start` | exactly once; `message` must be object; one placeholder block per `message.content` element |
| `content_block_start` | `index` MUST equal current `blocks.len()` (< 16 384); push `content_block`; mark open. `tool_use` ⇒ "tool call started" |
| `content_block_delta` | only for open index. `text_delta.text`→`text`, `thinking_delta.thinking`→`thinking`, `signature_delta.signature`→`signature` (string append); `input_json_delta.partial_json` appended to a per-index buffer (block must be `tool_use`); `citations_delta` ignored; anything else ⇒ protocol error |
| `content_block_stop` | close; parse the JSON buffer (empty ⇒ `{}`) ⇒ `input` (parse failure ⇒ error); `tool_use` MUST have `id`,`name`, object `input` ⇒ "tool call done"; `thinking` ⇒ "thinking block done" with its text and signature, flagged `narration` when the signature (base64 protobuf) carries the tag `narration` at field 2.1.8: the server's rewrite of prose written for the user, which borgd shows as an assistant message, quotes to the model on the step's last tool result (`user_saw_summary`) and replays unchanged |
| `message_delta` | `delta.stop_reason`; `usage` fields overwrite the running totals |
| `message_stop` | finished; any later non-`ping` event is an error |
| `ping` | ignored |
| `error` | `error.type` mapped to its HTTP status, classified like HTTP errors |

Completion requires started ∧ finished ∧ stop_reason ∧ no open blocks. `stop_reason` map:
`tool_use→ToolUse`, `max_tokens→MaxTokens`, `refusal` ⇒ fatal `content_filter`, anything else `→EndTurn`. Usage: `input_tokens`, `output_tokens`,
`cache_read_input_tokens`, `cache_creation_input_tokens`.
Error classes: context length (`prompt is too long|context length|context window|too many tokens`) ⇒ fatal `context_length`;
`rate_limit_error` (429), `overloaded_error` (529) ⇒ rate limited (integer `Retry-After` honoured); 408, 5xx and unknown types ⇒ transient;
`authentication_error`, `permission_error`, `invalid_request_error`, `not_found_error`, `request_too_large` ⇒ not retried.

---

## 2. ChatGPT / Codex subscription (OpenAI OAuth) — Responses API

### 2.1 Credential document (`auth.json`, Codex-CLI compatible)

```json
{"auth_mode":"chatgpt",
 "tokens":{"access_token":"<JWT>","refresh_token":"…","id_token":"…","account_id":"<chatgpt_account_id>"},
 "last_refresh":"<RFC3339>"}
```
`auth_mode == "apikey"` or missing `tokens` ⇒ not a subscription.
Identity: JWT payload claim `https://api.openai.com/auth` → `chatgpt_account_id` (required) and `chatgpt_plan_type`;
stored `tokens.account_id` must match. Lock: sibling file `<auth without extension>.borg-lock` (e.g. `auth.borg-lock`, flock).
Unknown fields preserved.

### 2.2 OAuth

| Op | Request |
|---|---|
| Client id | `app_EMoamEEZ73f0CkXaXp7hrann` |
| Refresh | `POST https://auth.openai.com/oauth/token` JSON `{"client_id","grant_type":"refresh_token","refresh_token"}`; before a turn when `exp ≤ now+60 s`. 400/401 ⇒ reconnect; else keep creds. Update non-null `access_token`,`refresh_token`,`id_token`; account must not change; set `last_refresh` |
| Device code | `POST https://auth.openai.com/api/accounts/deviceauth/usercode` `{"client_id"}` → `user_code`\|`usercode`, `device_auth_id`, `interval` (default 5, clamp 1–60) |
| Verify URL | `https://auth.openai.com/codex/device` |
| Poll | `POST https://auth.openai.com/api/accounts/deviceauth/token` `{"device_auth_id","user_code"}`; 403/404 = pending; 15 min deadline → `authorization_code`, `code_verifier` |
| Exchange | `POST https://auth.openai.com/oauth/token` **form**: `grant_type=authorization_code&client_id=…&code=…&code_verifier=…&redirect_uri=https://auth.openai.com/deviceauth/callback` |

### 2.3 Account APIs (all: `Authorization: Bearer`, `ChatGPT-Account-Id: <id>`, `originator: borg`; one request, 400/401/403 ⇒ error)

| Method/URL | Use |
|---|---|
| `GET https://chatgpt.com/backend-api/wham/usage` | `{plan_type, rate_limit:{primary_window,secondary_window:{used_percent,limit_window_seconds,reset_at}}, rate_limit_reset_credits:{available_count}}` |
| `GET https://chatgpt.com/backend-api/wham/rate-limit-reset-credits` | banked credits detail |
| `POST https://chatgpt.com/backend-api/wham/rate-limit-reset-credits/consume` | `{"redeem_request_id"(idempotent, one per redeem),"credit_id"?}` |
| `GET https://chatgpt.com/backend-api/codex/models?client_version=9999.0.0` | model catalog `models[].{slug, display_name, description, visibility, context_window, input_modalities, supported_reasoning_levels[].effort}`; only `visibility:"list"` models are offered. `client_version` is required (`MAJOR.MINOR.PATCH`); the backend omits models whose `minimal_client_version`, a Codex CLI release, exceeds it, so Borg sends a version above every release to get the whole list. |

### 2.4 Inference: `POST https://chatgpt.com/backend-api/codex/responses` (API key: `https://api.openai.com/v1/responses`)

Headers (`prov_openai::build_responses_request`):
```
Authorization: Bearer <access_token>
ChatGPT-Account-Id: <account_id>           # subscription only
originator: borg
x-codex-routing-hint: model=<m>[;tier=priority|ultrafast]   # subscription only
Content-Type: application/json
Accept: text/event-stream
session-id: <prompt_cache_key or session_id>   # cache affinity key (upstream spelling)
thread-id: <session_id>
x-codex-turn-state: <token>                    # echo the value returned by the previous response in this turn
X-Client-Request-Id: <request_id>
```
A 401 is not refreshed and replayed; the token is refreshed before the turn (§2.2).
Record response header `x-codex-turn-state` for sticky routing.

Body:
```json
{"model":"<m>","instructions":"<system>","stream":true,"store":false,"input":[…],
 "tools":[{"type":"function","name","description","strict":false,"parameters"}],
 "tool_choice":"auto","parallel_tool_calls":true,
 "reasoning":{"effort":"<e>","summary":"detailed"}?, "include":["reasoning.encrypted_content"]?,
 "max_output_tokens"?, "service_tier":"priority|ultrafast"?, "prompt_cache_key":"…"?}
```
* Input items: user `{"role":"user","content":[{"type":"input_text"},{"type":"input_image","image_url":"data:<mt>;base64,…"}]}`; assistant items are rebuilt from the stored message parts (text, encrypted reasoning, compaction, answered `function_call`s only); tool result `function_call_output`.
* Effort change mid-thread (subscription, session baseline effort ≠ requested effort): `reasoning.effort` stays at the baseline and `{"type":"configuration_update","reasoning":{"effort":…}}` is appended to `input`.
* Effort names on the wire: `ultra` ⇒ `max`; `persistent` ⇒ `disabled` on the subscription (also in `configuration_update`). With an API key, `persistent` sends no effort: `"reasoning":{"experimental":{"persistent":{"deadline":"24h"}},"summary":"detailed"}` plus the hosted tool `{"type":"clock"}`, and no `configuration_update`.
* Speed: `fast` ⇒ `service_tier:"priority"`, `ultrafast` ⇒ `"ultrafast"`; a session has one speed.

### 2.5 Responses SSE — assembly rules (`prov_openai.grl`)

| Event | Rule |
|---|---|
| `response.output_item.added` (item.type `function_call`) | register `item.id → (call_id, name, arguments)`; emit tool call started |
| `response.function_call_arguments.delta` | append `delta` to the call keyed by `item_id` (unknown item ⇒ error) |
| `response.output_text.delta` | visible text stream |
| `response.reasoning_summary_text.delta` | reasoning stream |
| `response.output_item.done` | authoritative item (`reasoning`, `compaction`, `function_call`) |
| `response.completed` / `response.incomplete` (reason `max_output_tokens`) | terminal; `response.output` (or collected items) is final |
| `response.failed` / `response.incomplete` / `error` | terminal failure; code from `response.error`/`error`/event. `usage_limit_reached`, `rate_limit_exceeded` ⇒ rate limited; `insufficient_quota`, `content_filter` ⇒ fatal; empty code ⇒ `server_error` (retryable); other codes retryable; incomplete with another reason ⇒ fatal |

Finish: final `function_call` items are authoritative — `call_id` non-empty & unique, `name` non-empty, `arguments`
must parse to a JSON object; `compaction` requires `encrypted_content`; any other item type ⇒ error, no tools run.
Reasoning, compaction and function-call items are kept as message parts and replayed next turn (§2.4).

---

## 3. OpenAI-compatible Chat Completions lanes

### 3.1 Endpoints (`<base>/chat/completions`, appended unless already present)

| Lane | Base | Key |
|---|---|---|
| Kimi Code plan | `https://api.kimi.com/coding/v1` | `KIMI_API_KEY` → `kimi` key |
| GLM Coding | `https://api.z.ai/api/coding/paas/v4` | `ZAI_API_KEY` → `glm` key |
| Qwen Coding | `https://coding.dashscope.aliyuncs.com/v1` | `BAILIAN_CODING_PLAN_API_KEY` → `qwen` key |
| OpenRouter | `BORG_OPENROUTER_BASE_URL` → `https://openrouter.ai/api/v1` | `OPENROUTER_API_KEY` → `openrouter` key |
| Vercel AI Gateway | `BORG_VERCEL_BASE_URL` → `https://ai-gateway.vercel.sh/v1` | `VERCEL_AI_GATEWAY_API_KEY` → `vercel` key |
| Custom provider | `[custom_providers.<id>] base_url` (`api_format = "anthropic"` ⇒ Messages, §1.5) | `custom_provider_<id>_key_<name>` |
| Mistral / Mistral Vibe | `https://api.mistral.ai/v1` (no `stream_options`, `temperature:1.0`, `reasoning_effort:"none"`; `mistral-large-4*`: low/medium/high) | `MISTRAL_API_KEY` / `BORG_MISTRAL_VIBE_KEY` → `mistral_vibe` key |
| OpenCode Go | `https://opencode.ai/zen/go/v1/chat/completions`; header **`x-opencode-session: <borg session id>`**; model id = strip `opencode-go/` | Go key |
| OpenCode Zen | `https://opencode.ai/zen/v1`; header `x-opencode-session`; model id = strip `opencode/` | `OPENCODE_API_KEY` → `opencode_api_key` → `auth.json["opencode"]`; free models use `public` |

Custom providers are saved with `accounts.custom_provider.save`. A new save must use an unused id; built-in
provider ids and aliases (`claude`, `openai`, `codex`, `glm`, `mistral-vibe`, …) are reserved, and inline
`key_name`/named key additions/removals validate login names (refusing `used_` and `strategy`). Editing sends
`original` (the saved id): changing the id renames the `[custom_providers.<id>]` table and moves every
`custom_provider_<old>_key_<name>` credential-store entry to the new prefix in one locked store update, refusing a
target id that already exists. Setting `replace_auth: true` replaces or clears the provider's saved named keys;
with no `api_key` it removes all key slots and leaves `keys = []`.

Headers: `Authorization: Bearer <key>`; OpenRouter adds `HTTP-Referer: https://borg.ml`, `X-Title: Borg`, `x-session-id: <session>`; all lanes `x-borg-request-id`. Retries: connection failures and 408/429/5xx are retried up to 3 times before the stream starts. borgd `--provider-base` overrides the origin.

Body: `{"model","messages","stream":true,"stream_options":{"include_usage":true}}` + tools + reasoning (+ `prompt_cache_key`, `max_tokens` when set).
Reasoning field by lane (omitted when thinking is off): Kimi `reasoning_effort` (low/high/max, default high); GLM `reasoning_effort`
(low/medium/high, default medium); Qwen `reasoning_effort` if the catalog entry has an effort ladder else
`enable_thinking: bool` (false only for `none|off`); OpenRouter/Vercel nested `reasoning:{effort}` (`ultra→max`);
generic none. Ladder lanes clamp to the nearest rank, ties upward.
Anthropic-style `cache_control` markers only on OpenRouter for `anthropic/*`, `google/gemini*` and `*claude*` models (cache policy `Ephemeral`): system text, the last user message's last text part when it ends the conversation, last tool.

### 3.2 OpenCode Go native routing

* Catalog `GET https://opencode.ai/zen/go/v1/models` → `data[].{id, recommended_api, api.<kind>.base_url, capabilities.reasoning.{supported,effort}}`; reasoning ladders come from `capabilities.reasoning.effort` when supported; Borg ids are `opencode-go/<id>`.
* `recommended_api == "responses"` ⇒ Responses (§2.4) at `<api.responses.base_url | https://opencode.ai/zen/go/v1>/responses`; `"messages"` ⇒ Anthropic Messages (§1.5); otherwise Chat Completions. Zen models route the same way.
* Usage: `GET https://opencode.ai/zen/go/v1/usage` (Bearer, `accept: application/json`) → `usage.{rolling,weekly,monthly}.{percent,status("ok"),resetsAt RFC3339}`; a status other than `ok` is exhausted.

### 3.3 Chat Completions SSE — assembly rules (`prov_openai.grl`)

* Framing: `data:` events; `[DONE]` ⇒ stop; empty ignored; invalid JSON ⇒ error.
* A chunk with top-level `error` ⇒ fail with that message (mid-stream refusal), not "truncated".
* Reasoning: `choices[0].delta.reasoning_content` or `.reasoning` (string); `delta.reasoning_details[]` text is surfaced only if no direct reasoning string in the same chunk.
* Content: `delta.content` string, or array of `{type:"text",text}`.
* Tool calls: `delta.tool_calls[]`, keyed by **`index`** (required). `id` (last non-empty wins), `function.name` and `function.arguments` are **concatenated** fragments. "Started" fires once id and name are both known.
* `choices[0].finish_reason` captured; `usage` from top-level or `choices[0].usage` (last wins).
* Termination: finish_reason present ⇒ complete even without `[DONE]`; `[DONE]` without finish_reason ⇒ `tool_calls` if any calls else `stop`; neither ⇒ ConnectionLost (retryable).
* Each call needs non-empty id & name; duplicate ids ⇒ error; empty arguments ⇒ `{}`. Calls are ordered by `index`.
* Reasoning replay (DeepSeek/Qwen/Kimi thinking with tools): assistant tool-call turns of the active user turn carry their non-empty `reasoning_content`.

---

## 4. Agent-CLI routes and the generic ACP + MCP adapter

### 4.1 What exists

| Route | Transport |
|---|---|
| Antigravity (Gemini) | `agy acp --sandbox [--dangerously-skip-permissions]` (the flag with Full Access) — **ACP v1 JSON-RPC 2.0 NDJSON over stdio** |
| OpenCode | HTTP lanes only (§3.1, §3.2); no `opencode` CLI route |
| Muse Code | `muse acp --trust-workspace [-c reasoning_effort=...]` — **ACP v1**; model/mode are session config options, effort is spawn-time host config (an effort change respawns the agent) |
| Grok Build | sign-in only (`grok login`); no agent loop |

Antigravity and Muse Code speak ACP. `prov_acp` is a generic ACP adapter; its vendor entry (`prov_acp::Vendor`) carries only
the `_meta` key, the steer-continuity flag, and whether the model is a config option. Muse's verified `initialize` reply
(protocol 1) advertises no `systemPrompt.append` `_meta`, so the system prompt is prepended to the first prompt; its
`session/new` result lists `configOptions` (mode: `allowAll`/`promptUnmatched`/`onRequest`/`denyUnmatched`, model: the
visible Muse models) instead of `models.availableModels`, the model is set with `session/set_config_option`
(`configId: "model"`), modes with `session/set_mode`, and `session/set_model` is method-not-found. Do not claim ACP
support for a CLI without verifying its `initialize` reply.

### 4.2 Antigravity ACP handshake & turn (exact)

Process: `agy` in its own session with PDEATHSIG, `GEMINI_API_KEY`/`GOOGLE_API_KEY` removed, cwd = workspace,
stdin/stdout piped, stderr piped (a bounded tail is kept for errors); closed with a 5 s grace. Framing: one JSON object
per line (`\n`-terminated) both ways. Setup deadlines: 20 s for `initialize` and `session/new`, 5 s for `set_mode` and `set_model`.

```text
→ {"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1,"clientCapabilities":{"session":{"compaction":{}}},"clientInfo":{"name":"borg","version":"borgd/<version>"}}}
← result.protocolVersion MUST == 1
   result.agentCapabilities.promptCapabilities.image : bool
   result.agentCapabilities._meta.antigravity.systemPrompt.append : bool
→ {"id":2,"method":"session/new","params":{"cwd":"<abs>","mcpServers":[{"name":"borg_agent","command":"<borg exe>","args":["__agent-mcp"],"env":[{"name":"K","value":"V"},…]}],
        "_meta":{"antigravity":{"systemPrompt":{"append":"<system>"}}}}}      # _meta only if append supported
← result.sessionId, result.modes.currentModeId, result.models.availableModels[].modelId
→ {"id":3,"method":"session/set_mode","params":{"sessionId","modeId":"default"}}   # new session, unless FullAccess or already default
→ {"id":4,"method":"session/set_model","params":{"sessionId","modelId":"<model>[-<effort>]"}}  # must be in availableModels
→ {"id":5,"method":"session/prompt","params":{"sessionId","prompt":[{"type":"text","text":"…"},{"type":"image","data":"<b64>","mimeType":"image/png|jpeg|gif|webp"}…]}}
```
Without `append` support the system prompt is prepended to the prompt text. Attachments are listed in the prompt text
as `\n[Attachment: <path>]` (images add `(image WxH, blob <id>)`).

While no prompt is in flight, server→client requests are answered: `session/request_permission` ⇒
`{"outcome":{"outcome":"selected","optionId":<reject_once>}}` (or `cancelled` without such an option); any other method with an `id` ⇒ JSON-RPC error `-32601 "Unsupported client method"`.

Turn loop:
* `session/update` (matching `sessionId`): `update.sessionUpdate` ∈ `agent_message_chunk` (text delta from `update.content.text`), `agent_thought_chunk` (reasoning delta), `tool_call`, `tool_call_update` (close the current visible text segment; tool row).
* `session/request_permission` (has `id`): options `[{optionId, kind}]`; if an `allow_once` exists, raise a Borg approval (`toolCall.title`, `toolCall.rawInput`) — Full Access allows, a cancelling turn rejects; reply `{"outcome":{"outcome":"selected","optionId":<allow_once|reject_once>}}` or `{"outcome":{"outcome":"cancelled"}}`.
* Response to the prompt id: `result.stopReason` `end_turn` ⇒ turn done; `cancelled` ⇒ turn cancelled; anything else ⇒ fatal `stop_<reason>`.
* Steering: send notification `{"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId"}}`, wait ≤ 10 s for the prompt response (ACP forbids overlapping prompts), then send `session/prompt` with the next id.
* Quota: `agy usage --json` → `status=="SUCCESS"`, `command.name=="usage"`, `command.data.groups[name=="Gemini Models"].buckets[].{name,remaining_fraction,reset_time}`.

### 4.3 Borg MCP server exposed to agent CLIs (`borg __agent-mcp`)

* Spawned as MCP server `borg_agent` = `{command: <borg exe>, args:["__agent-mcp"], env}`; the exe is `BORG_AGENT_MCP_BIN`, else `borg` next to borgd, else `borg` on `PATH`. Env: `BORG_AGENT_MCP_SOCKET` (borgd socket), `BORG_AGENT_MCP_SESSION`. Omitted when the socket, session or binary is missing.
* Tools: borgd's `agent_mcp.tools` — `runtime_exec` (with `say`, as on every provider) plus `send_user_message`; the CLI names them `mcp__borg_agent__<tool>`.
* MCP stdio framing: NDJSON JSON-RPC, protocol `2024-11-05` (`initialize` answers it for any requested version). Methods: `initialize, ping, tools/list, tools/call, resources/list (empty), resources/templates/list (empty)`; others (incl. `server/discover`) ⇒ `-32601`; tool failure ⇒ `-32000` after `initialize`, else `isError:true`; `notifications/cancelled` does not abort the in-flight call.
* `tools/call` result: `{"content":[{"type":"text","text":<JSON>}, …lifted images],"isError":false,"structuredContent":<object only>}`; `action` argument is stripped first.
* Host bridge: per call one connection to the borgd socket, JSON-RPC `agent_mcp.call` `{session_id,name,arguments}` (120 s), one reply line: `result {content,is_error,images}` or `error` ⇒ failure.

### 4.4 Generic ACP adapter (`prov_acp`) — shape

1. Spawn `<cli> <acp args>` with stripped API-key env; NDJSON JSON-RPC 2.0; request ids monotonic from 1.
2. `initialize{protocolVersion:1, clientCapabilities:{session:{compaction:{}}}, clientInfo}` → require v1; read `promptCapabilities.image` and vendor `_meta`.
3. `session/new{cwd, mcpServers:[borg_agent], _meta?}`; then optional `set_mode("default")` unless full access, `set_model` validated against `availableModels`.
4. `session/prompt` loop exactly as §4.2; map `session/update` kinds → text delta / reasoning delta / tool row (plus plan, usage and compaction updates); permissions → Borg approval queue (never auto-allow unless FullAccess).
5. Steering = `session/cancel` → await prompt reply (10 s) → new prompt. Track visible assistant text streamed in the current uncommitted planner step (reset on `tool_call`/`tool_call_update`); if `stopReason != "end_turn"` and visible text was already shown, prepend a bounded `<already-shown-assistant-reply>` continuity block to the steered prompt because Antigravity omits `CANCELED` planner steps from session history; a replay of that text at the start of the next turn is suppressed.
6. All unknown server→client requests ⇒ `-32601`. The vendor table holds the `_meta` key and steer continuity; the model-effort suffix, `agy` argv and quota command are Antigravity-specific code.

---

## 5. Web search (`borg/src/tools/tool_search.grl`)

Backends are JSON (or JSON-RPC over SSE) except DuckDuckGo, which scrapes HTML and is used only when chosen explicitly.

### 5.1 Selection and limits

* Backend = agent.toml `[search] backend` → `auto`.
  Accepted spellings (trimmed, lowercased): `auto|""`, `exa`, `firecrawl`, `parallel`, `brave`, `tavily`, `perplexity`, `exa-mcp|exa_mcp|keyless`, `duckduckgo|ddg`; else error.
* Timeouts: connect 10 s, read 30 s.
* Request bounds: query trimmed, 1–400 chars; `max_results` 1–20 (default 5); ≤ 20 include/exclude domains each, each 1–255 chars. Response body cap 8 MiB; snippet cap 2 000 chars + `…`.
* Credentials: env (first non-empty wins) over agent.toml `[search] <backend>_api_key`; never logged:
  Exa `EXA_API_KEY|BORG_EXA_API_KEY`; Firecrawl `FIRECRAWL_API_KEY|FIRECRAWL_KEY|BORG_FIRECRAWL_API_KEY`;
  Parallel `PARALLEL_API_KEY|BORG_PARALLEL_API_KEY`; Brave `BRAVE_SEARCH_API_KEY|BRAVE_API_KEY|BORG_BRAVE_SEARCH_API_KEY`;
  Tavily `TAVILY_API_KEY|BORG_TAVILY_API_KEY`; Perplexity `PERPLEXITY_API_KEY|PPLX_API_KEY|BORG_PERPLEXITY_API_KEY`.

### 5.2 Backends (exact requests)

| Backend | Request | Result mapping |
|---|---|---|
| `exa` | `POST https://api.exa.ai/search`, `x-api-key: <k>`, JSON `{"query","numResults":n,"contents":{"highlights":true},"includeDomains"?,"excludeDomains"?}` | `results[].{title,url, snippet=first(highlights|text|summary), publishedDate}`; `requestId` |
| `firecrawl` | `POST https://api.firecrawl.dev/v2/search`, `Authorization: Bearer <k>`, `{"query","limit":n,"sources":["web"],"highlights":true,"includeDomains"?,"excludeDomains"?}` | `data.web[].{title|metadata.title, url|metadata.sourceURL, snippet=first(description|markdown|text), publishedDate|published_at|date}`; `id`; `warning` |
| `parallel` | `POST https://api.parallel.ai/v1/search`, `x-api-key: <k>`, `{"objective":q,"search_queries":[q],"mode":"turbo","max_chars_total":n*2000}` (no server domain filter) | `results[].{title,url, snippet=first(excerpts|excerpt), publish_date|publishedDate}`; id `search_id|searchId|session_id`; `warnings[]` |
| `brave` | `GET https://api.search.brave.com/res/v1/web/search?q=<q>&count=<n>&result_filter=web`, `Accept: application/json`, `Accept-Encoding: gzip`, `X-Subscription-Token: <k>` | `web.results[].{title,url, snippet=description, page_age|age|published}` |
| `tavily` | `POST https://api.tavily.com/search`, `Authorization: Bearer <k>`, `{"query","max_results":n,"include_domains"?,"exclude_domains"?}` | `results[].{title,url, snippet=first(content|raw_content), published_date}`; `request_id` |
| `perplexity` | `POST https://api.perplexity.ai/chat/completions`, `Authorization: Bearer <k>`, `{"model":"sonar","messages":[{"role":"user","content":q}],"search_domain_filter"?:[include…, "-"+exclude…]}` | `search_results[].{title,url,snippet, date|last_updated}`, else `citations[]` URLs; `id` |
| `exa-mcp` (keyless) | `POST https://mcp.exa.ai/mcp`, `accept: application/json, text/event-stream`, **`user-agent: borg/<borgd version>` (required: Cloudflare 1010 without UA)**, body `{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"web_search_exa","arguments":{"query","numResults"}}}` | first `data:` line with `result`/`error` (or plain JSON body); join `result.content[].text`; parse label lines `Title:/URL:/Published:/Author:/Highlights:/Text:/Summary:` — `Title` starts a result, highlight/text/summary and unlabeled lines append to snippet; `Published` placeholders `n/a|na|none|unknown|-` ⇒ none; drop results without URL |
| `firecrawl-mcp` (keyless) | `POST https://mcp.firecrawl.dev/v2/mcp`, headers and envelope as `exa-mcp`, tool `firecrawl_search`, `{"query","limit":n,"includeDomains"?,"excludeDomains"?}` | `result.content[].text` is Firecrawl's JSON: `data.web[]` as `firecrawl`; `success` not true ⇒ retryable failure |
| `duckduckgo` (keyless) | `GET https://html.duckduckgo.com/html/?q=<q>`, `accept: text/html`, `user-agent: borg/<borgd version>` | `result__a` links (title, target URL) + `result__snippet`; a bot-challenge (anomaly) page ⇒ retryable failure |

`first(...)` takes the first field that is a string, or a non-empty array of strings joined by `\n`.
Exa-MCP error mapping: JSON-RPC `error` ⇒ failure (non-retryable only for codes −32700/−32600/−32601/−32602);
`result._meta["ai.exa/rateLimited"] == true` ⇒ retryable failure naming keyed alternatives; `result.isError` ⇒ retryable
failure; empty text ⇒ error (never "0 results").

### 5.3 Chain semantics (exact)

* **Auto** = every *keyed* backend in fixed order `exa, firecrawl, parallel, brave, tavily, perplexity`; if none keyed ⇒ `[exa-mcp, firecrawl-mcp, duckduckgo]`, tried sequentially like an explicit choice (keyless is never added alongside keys). One backend ⇒ direct call; several ⇒ each is called in turn, then merged (`prov_router::execute_search_chain`).
* Merge: ≥1 success required; results concatenated in provider order, de-duplicated by URL key (fragment removed, trailing `/` stripped, empty path ⇒ `/`), truncated to `max_results`; `backend:"federated"`, `backends:[…]`, warnings `"<backend>: <warning>"` + `"search failed: <backend>: <summary>"`.
* **Explicit** choice: routes = [preferred if keyed or keyless (`exa-mcp`, `firecrawl-mcp`, `duckduckgo`)] + other keyed backends in fixed order; tried **sequentially, once each**. Fallback only on retryable failures: HTTP 401/402/403/408/429/5xx, transport timeout/connect/body/decode, malformed JSON. Successful empty result is final; non-retryable error stops the chain. No sleeps/cooldowns; no implicit keyed→keyless fallback. Missing preferred key adds warning `"<backend>: skipped (credential unavailable)"`.
* Post-filter on every backend: include/exclude by host equality or subdomain suffix; `*.` prefix and any path in the filter are ignored; unparsable or non-http(s) URLs dropped.
* Diagnostics never include provider bodies or URLs (may carry credentials).
* An explicit choice with no usable route and no keyed fallback is an error; `auto` always has a route.

Tool output (borgd `web_search`): `{backend, query, results:[{title,url,snippet,published_at?}], warnings:[…]}`.

---

## 6. Computer use (CUA)

### 6.1 Layering and transport

| Layer | Transport |
|---|---|
| Tool `computer_use` (model-facing JSON schema, `op` required) | tool call |
| Permission | an ungated op is classed like a workspace write (allowed in Auto/Full Access or by a session grant); a gated op (§6.5) needs a human confirmation bound to the exact action in every mode |
| Client | `tool_cua::CuaClient` in borgd: one owner connection to the display's control socket (§6.4), request ≤ 256 KiB, response ≤ 8 MiB, 45 s deadline per request |
| Display | borgd `--cua-socket PATH` attaches to a running display; otherwise borgd starts `borg-display` on first use (binary: `BORG_DISPLAY_BIN` → `borg-display` next to the executable → `borg_cua_probe`, which also searches `PATH`) |
| Private display | `borg-display` headless Grail Wayland compositor (`borg/src/display/`, `native/borg_display_ffi/`); owner control socket NDJSON |
| Host desktop | `display: "desktop"` spawns `borg-cua-linux` (`tool_cua::HostCuaClient`; binary: `borgd` `cua_bin` → `BORG_CUA_BIN` → `borg-cua-linux` next to the executable → `PATH`), one NDJSON stdin/stdout pipe per daemon, 45 s deadline per request, responses ≤ 8 MiB |

`computer_use` defaults to the isolated private display (`display: "private"`); `display: "desktop"` drives
the user's real desktop through the AT-SPI/uinput helper (the native `observe`/`click`/`set_value`/`screenshot`/
input ops below). Subagents (any session with a parent, and scouts) are refused `display: "desktop"` at the gate.

### 6.2 Operations (exact)

Private display: `op` ∈ `capabilities, health, list_windows, launch, screenshot, pointer_move, pointer_click, scroll, drag, key, type_text, clipboard_get, clipboard_set, close_window` (`tool_cua::CuaClient::execute`); anything else ⇒ `unsupported op`.

Host desktop (`display: "desktop"`): `op` ∈ `capabilities, list_windows, observe, screenshot, click, set_value, perform_secondary_action, select_text, paste, type_text, key, key_down, key_up, type_characters, pointer_click, scroll, drag, drag_handle, pointer_move, list_apps, launch_app` (`tool_cua::HostCuaClient::execute`; args and results are the helper's, documented in `docs/computer-use.md`; screenshots return their PNG as a borgd blob, never inline base64). `borgd --cua-bin PATH` or `cua_bin` in the daemon config overrides helper discovery.

| Op | Arguments | Semantics |
|---|---|---|
| `capabilities` | — | `{platform:"linux",backend:"borg-display",private_display:true,operations[],input_coordinate_space:"window",capture_scopes:["desktop","window"],display:<info>}` |
| `health` | — | `{healthy,renderer_lost,width,height,hardware}` |
| `list_windows` | — | `{windows:[{id:"pd:<n>",title,app_id,pid,bounds:{x,y,width,height},focused}], display:"private"}` |
| `screenshot` | `scope: desktop|window`, `window_id` (window scope), `cursor?` | PNG fitted to ≤ 4 MiB (downscaled when larger) → `{width,height,source_width,source_height,downscaled,bytes[,cursor]}`; borgd stores the PNG as a blob |
| `pointer_move` | `x,y` **or** `dx,dy` (raw relative motion, games/pointer-lock) | |
| `pointer_click` | `x,y`, `button: left|right|middle`, `count` 1–2 | move, then press/release |
| `scroll` | `dx,dy` (each within ±10 000 px; 120 px per notch, at least one; +dy = content down) | `axis` |
| `drag` | `from_x,from_y,to_x,to_y` | left press, 8 moves, release |
| `key` | `keys` (e.g. `ctrl+s`, ≤64 chars), `hold_ms` 0–10 000 (raised to 20) | chord pressed in order, released in reverse |
| `type_text` | `text` ≤16 384 chars | `type` (any Unicode) |
| `clipboard_get` / `clipboard_set` | — / `text` ≤ 1 MiB | `wl-paste --no-newline` / `wl-copy` on the private display |
| `close_window` | `window_id` | xdg `close` |
| `launch` | `argv` (1–256 strings), `env` (may NOT set `DISPLAY, WAYLAND_DISPLAY, WAYLAND_SOCKET, NIRI_SOCKET, SWAYSOCK, HYPRLAND_INSTANCE_SIGNATURE, XAUTHORITY, DESKTOP_STARTUP_ID, XDG_ACTIVATION_TOKEN, XDG_RUNTIME_DIR`), `cwd`, `wait_ms` 0–10 000 (default 5000), `detached` | app env scrubbed then `WAYLAND_DISPLAY=borg-private-<id>`, `XDG_RUNTIME_DIR`, `XDG_SESSION_TYPE=wayland`; waits for a window with the app's pid → `{pid, window}`; apps not `detached` die with borgd |

Common: coordinates are display pixels, or relative to `window_id` when given; points outside the display are refused;
`window_id` is a `pd:<n>` handle from `list_windows`. The display starts at 1920x1080 and stops with borgd
(non-detached apps and the compositor get a 3 s grace; its directory is removed).

### 6.3 Accessibility tree and diff format (Linux)

Private display: no `observe` op, element tree or observation diff; CUA targets are windows (§6.5).

Host desktop: `observe {window_id, max_nodes?, since?, screenshot?}` returns the helper's element tree
`{window_id, observation_id, truncated, coordinate_space, nodes|changed+removed, ...}`. borgd caches the
latest observation per window (`HostObservation`) to resolve consequential targets: element actions use the
observed element's name/role, `type_text`/`key` the focused element or window title, coordinates the window
under the point (compositor geometry when reported, else the active window). A missing or stale
`observation_id`/`element_id` is refused before the helper is called.

### 6.4 Private display `pd:` protocol (`borg-display`)

Spawn (`tool_cua::start_display`, `borg/src/bin/display_main.grl`):
`borg-display --socket borg-private-<id16> --control $XDG_RUNTIME_DIR/borg-display-<id16>/control --size WxH [--render-node <path>|auto]`
(dir `0700`, `/tmp` without `XDG_RUNTIME_DIR`; default 1920x1080; 64..8192; PDEATHSIG). One readiness line on stdout:
`{"ready":true,"reset_detection","renderer_lost":false,"renderer_error":null,"wayland_display","control","width","height","gl_renderer","render_node","hardware","dmabuf"}`.

Control socket: Unix stream (mode `0600`), NDJSON, request ≤256 KiB (a larger request drops the connection), response `{"ok":true,"result"}|{"ok":false,"error"}`.
**The first connection is the owner; when it closes (or a write fails) the compositor exits.**

| op | request | result |
|---|---|---|
| `info` | — | `{renderer_lost,reset_detection,renderer_error,width,height,gl_renderer,render_node,hardware,dmabuf,pointer:{x,y},pointer_constraint}` |
| `windows` | — | `{windows:[{id:u64,title,app_id,pid,bounds:{x,y,width,height},focused}]}` (exposed to the model as `pd:<id>`) |
| `focus` / `close` | `window` | `{focused}` / `{closing}` (xdg `close`) |
| `pointer_move` | `x,y` absolute **or** `dx,dy` relative | `{pointer,pointer_constraint}` |
| `button` | `code` (evdev), `pressed` | `{}` |
| `axis` | `dx,dy` integer notches (each within ±1000) | `{}` |
| `key` | `code` (evdev), `pressed` | `{}` |
| `type` | `text` (any Unicode) | `{typed:n}` |
| `screenshot` | `path`, `window?`, `cursor?` | image written to `path` |

Input to the private seat exists only through this socket, so it can never reach the user's seat.

### 6.5 Consequential-action classification

Implementation (`tool_registry::classify_cua`, `tool_cua::effective_gate`, borgd's tool gate):
* Word list (whole-word, ASCII case-insensitive; non-ASCII bytes are word characters; words over 31 bytes never match): `send submit post publish share reply tweet buy purchase pay checkout order subscribe donate transfer withdraw delete remove erase discard uninstall format reset wipe empty confirm agree accept apply install sign authorize approve grant allow revoke permission permissions privacy security password passcode pin unlock login logout card cvv iban`. Drop targets also match `trash`, `bin`, `recycle`.
* The name matched is borgd's own view of the private display: the title of the window under the click/drop point, of the focused window for `key`/`type_text`, of the target window for `close_window` (gated as `click`). There is no element tree.
* `pointer_click`, `drag`, `key`, `type_text` and `close_window` put input on the private seat and are classified with the table below; every other op is free.
* A model cannot approve: there is no `confirmed` argument, and canonical arguments drop top-level `confirmed`/`confirmation_token`.

**`HumanConfirmationToken`.** An unforgeable, single-use capability minted only after the human approves the rendered action:

```
// tool_registry.grl: no copy, no public fields, no public constructor.
@move pub struct HumanConfirmationToken { action_hash: [32]u8, nonce: [16]u8, expires_ms: i64, minted: Minted }

action_hash = SHA-256(u64be-length-prefixed "borg.cua.confirm.v1" || session_id || call_id || op || canonical_args)
mac         = HMAC-SHA256(runtime_secret, action_hash)        // attached by the UI on approval
```
Binding rules: `canonical_args` = `borg_cua_canonical_args` (`native/borg_media`: sorted keys, no whitespace, normalized
numbers). `verify_human_approval` checks the MAC in constant time, refuses an action hash already confirmed and mints a
token with a CSPRNG nonce expiring ≤ 120 s later; `consume_confirmation` takes it by value and requires the same action
hash before expiry. Session grants and Full Access never satisfy a gated call.

Classification table (**T** = requires the token; "name" = consequential word list above):

| Op | Target | Requires token |
|---|---|---|
| `capabilities`, `health`, `list_windows`, `screenshot`, `launch`, `pointer_move`, `scroll`, `clipboard_get`, `clipboard_set` | private display | no (permission policy still applies) |
| `close_window` | window whose name matches | **T** |
| `pointer_click` | window under the point matches, or no window there | **T** |
| `drag` | window under the drop point matches | **T** |
| `type_text` | focused window matches | **T** |
| `key` | `ctrl/cmd+enter` or `ctrl/cmd+return` always; `enter`/`return`/`space`/`ctrl/cmd+s` while the focused window matches | **T** |
| Host desktop (`display: "desktop"`): `click`, `set_value`, `perform_secondary_action`, `select_text` | observed element's name/role (password text = human only) | **T**; `set_value`/`select_text` on a password field is refused to the model |
| Host desktop: `paste`, `type_characters` | focused element/window (or active window for `type_characters`) | **T** when named or a password field |
| Host desktop: `pointer_click` | observed element (when element_id/observation_id given) or window under the point | **T** when named or unresolvable |
| Host desktop: `drag` | window under the drop point | **T** when the name matches |
| Host desktop: `type_text` | focused element/window | **T** when named or a password field |
| Host desktop: `key`, `key_down`, `key_up` | focused element/window + chord | **T** for `ctrl/cmd+enter` or `ctrl/cmd+return`, or submit/save keys on a named target |
| Host desktop: `drag_handle` | window under the point (active window for `end`) | **T** when the name matches |
| Host desktop: ungated ops | `capabilities`, `list_windows`, `observe`, `screenshot`, `scroll`, `pointer_move`, `list_apps`, `launch_app` | no; allowed with Full Access or by approval (classed like `exec`), never silently in Auto |
| Non-CUA tools whose name matches, and `ConsequentialDesktop`/`ExternalSideEffect` effects | — | **T** via the same token type |

---

## 7. Extensions, skills, tools, commands, hooks, workflows

Manifest parser, activation gate, wire names and `SKILL.md` parsing: `borg/src/tools/tool_extensions.grl`; loading and
dispatch: borgd (`borg/src/runtime/rt_daemon.grl`).

### 7.1 Discovery

| Item | Value |
|---|---|
| Project packages | `<workspace>/.borg/extensions/` |
| User packages | `${XDG_CONFIG_HOME:-$HOME/.config}/borg/extensions/` |
| Manifest names | a subdirectory containing `blu.toml` (preferred) or `extension.toml`; entries sorted by name |
| Reload | at startup and on `reload_extensions` / control `extensions.reload`; no file watching |
| Precedence | project before user; a later package whose `id` is already active is inactive (`shadowed by <dir>`) |
| Activation | in scan order; invalid packages become inactive with a reason, never block startup |

Packages in this repo (`.borg/extensions/surf-lab/`) use `blu.toml`.

### 7.2 Manifest schema (TOML, `deny_unknown_fields` everywhere)

```toml
manifest_version = 1                 # REQUIRED, must equal 1
id = "native"                        # REQUIRED, [A-Za-z0-9_-]{1,64}
version = "0.2.0"                    # REQUIRED, semver
name = "…"                           # optional
description = "…"                    # optional
enabled = true                       # default true; false ⇒ inactive
runtime_access = "sandboxed"         # "sandboxed" | "trusted" (default) | "native"
borg_version = ">=0.9.5"             # semver req vs running Borg; mismatch ⇒ inactive
required_capabilities = []           # ⊆ {multiplayer, subagents, autonomous_team, shared_work, presence, cloud_sync, web_relay}
skill_roots = ["skills"]             # relative, no `..`, must exist, must stay inside package
[dependencies]                       # id = "semver req"
[config.<key>]                       # type (default "string"), description, required, secret, default
[mcp.<name>]                         # command (templated), args[], env{}, allowed_tools[] ([A-Za-z0-9_.-]{1,256})
[workflows.<name>]                   # entrypoint (relative; ≤256 KiB; no NUL), description,
                                     # runtime = "blu"(default; .blu/.lua/.luau) | "python"|"ipython"(.py) | "javascript"(.js) | "typescript"(.ts),
                                     # command (override; defaults python3 / ipython / bun), args[]
[native]                             # only with runtime_access="native": library (relative), sha256 (64 hex), abi_version 1|2
[api]                                # version = 0 | 1
[api.tools.<name>]                   # workflow, description (1..4 KiB), input_schema (TOML table; default {type="object"}), effect, scope
```

borgd acts on `enabled`, `borg_version`, `required_capabilities`, `runtime_access`, `skill_roots` and `[api.tools]` with
their `[workflows]`; the other tables are validated but unused (`[dependencies]` are not resolved, `[mcp]` servers are
not started, hooks are not dispatched).

Templates: only `${extension_dir}`, `${config.<declared key>}`, `${env.<NAME>}` are accepted in MCP
`command/args/env` and workflow `command/args`; anything else is an error; NUL forbidden. borgd expands
`${extension_dir}` in workflow `command/args`.

Access policy: `sandboxed` packages may not declare `[mcp]` and may only use `blu` workflows. borgd allows project and
user packages up to `trusted`; `native` packages are inactive.

Native ABI: not supported — `[native]` is validated (pinned sha256, `abi_version` 1|2) but no extension library is loaded.

State file: none; no `blu.toml` state file is read.

### 7.3 Wire names and runtime contract

| Kind | Wire/user name |
|---|---|
| Tool | `ext__<id>__<tool>`; spec `{"name","description":"<desc> (durable extension workflow <id>:<workflow>)","inputSchema"}` |
| Effect class | `pure` (read-only) \| `idempotent` (local write) \| `at_most_once`/`at-most-once` (exec process), for the permission gate |
| Scope | `session` \| `project` \| `user` (validated, unused) |
| Limits | ≤256 registrations; names `[A-Za-z0-9_.:-]{1,128}` |

Tool run: `timeout 600 sh -c 'cd "$BORG_WORKDIR" && exec "$@"' borg-extension <command> <args…> <entrypoint>`
(`command` defaults: `python3` / `ipython` / `bun`; a `blu` workflow without `command` is refused). Env:
`BORG_TOOL_NAME`, `BORG_TOOL_ARGS` (JSON), `BORG_EXTENSION_ID`, `BORG_EXTENSION_DIR`, `BORG_SESSION_ID`, `BORG_WORKDIR`.
Stdout (≤ 4 MiB) is the result (JSON when it parses); a non-zero exit is a failure.

Extension processes: only per-call workflow runs.

### 7.4 Skills (`SKILL.md`)

* Roots, in order: `~/.agents/skills`, `~/.borg/skills`, `~/.codex/skills`, `$CODEX_HOME/skills`, `<workspace>/.agents/skills`, `<workspace>/.borg/skills`, then active extensions' `skill_roots`; later roots override earlier ones by name.
* Skill = `<root>/<dir>/SKILL.md` (≤512 KiB, UTF-8). Front-matter between leading `---` lines: `name:` and `description:` (quotes trimmed); fallback name = directory name, description = "Reusable agent workflow".
* Max 128 skills; when the catalog is full, new names from later roots are dropped (same-name overrides still apply).
* Prompt: the static prefix lists `Skills (read the SKILL.md before following one):` then `- <name>: <description> (<path>)` per skill, sorted by name.

### 7.5 `borg capture`

`borg capture` runs the sibling binary `borg-capture` (`borg/src/bin/capture_main.grl`, HUD and evdev helper in
`native/borg_capture_wl`); it is not an extension package. It reads the agent.toml `[capture]` table and top-level `steer_active`.
* Delivery: JSON-line `session.prompt` to the borgd socket (`$BORG_SOCKET`, else `$XDG_RUNTIME_DIR/borg/borgd.sock`, …) with `{session_id, message_id, text, attachments:[abs paths], delivery: steer|queue}`; 3 attempts × 10 s with the same `message_id` (borgd dedupes).
* Context: `<target cwd>/.borg/capture-context.json` or `--context-file` (≤32 KiB, ≤ 15 s old) and `--context-command` (≤16 KiB output, 2 s timeout).
* Own runtime dir `$XDG_RUNTIME_DIR/borg/capture` (else `/tmp/borg-capture-<uid>`) with `control.sock`; subcommands `stop|cancel|status|doctor`.

---

## 8. Implementation map

1. §0–§2 credentials, logins, usage and refresh: `borg/src/providers/prov_auth.grl`, `prov_login.grl`, `prov_router.grl`.
2. §1 wire: `prov_anthropic.grl`; §2–§3 wire: `prov_openai.grl`; catalogs: `prov_catalog.grl`; shared types and SSE framing: `prov_types.grl`.
3. §4: `prov_acp.grl`; `borg __agent-mcp`: `borg/src/bin/borg_main.grl`.
4. §5: `borg/src/tools/tool_search.grl`. §6: `tool_cua.grl`, `tool_registry.grl`, `borg/src/display/`. §7: `tool_extensions.grl`, `borg/src/bin/capture_main.grl`.

## 9. Known gaps / risks

* CUA gate is name-based on window titles (no element tree); `pointer_move` and `scroll` are never gated.
* Claude wire identity is pinned to Claude Code 2.1.296 (`prov_anthropic::CC_VERSION`) while usage calls claim 2.1.332 (`prov_login.grl`); bumping either changes billing attribution — treat as one versioned constant set.
* Only Antigravity speaks ACP (§4.1).
