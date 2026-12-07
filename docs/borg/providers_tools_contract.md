# Grail 0.4.0 — Providers & Tools Wire/Compatibility Contract (Borg 0.25)

Status: normative extraction from the current Borg tree (`/home/shulgin/agent`, crates as of this writing).
Every rule below is cited `file:line` (paths relative to `crates/`). Where the current code is the
contract, Grail MUST reproduce it byte-for-byte; where this document says "Grail SHOULD", it is a
recommendation, not current behaviour.

Abbreviations: `PS` = `borg-provider/src`, `PP` = `borg-provider/src/provider`, `AR` = `borg-agent-runtime/src`,
`CLI` = `borg-cli/src`, `DS` = `borg-display/src`, `SR` = `borg-search/src/lib.rs`.

Global invariants (AGENTS.md + code):

* No silent billing fallback. A subscription route never falls back to an API key, another
  provider, another model, a lower effort or standard speed (`PS/claude_subscription.rs:1`,
  `PP/claude_subscription_protocol.rs:20`, `PS/credentials.rs:366-368`, `PP/opencode_model.rs:33-35`).
* Never copy a rotating refresh token. Select an *authority* (file/dir) and refresh it in place under
  its lock (`PS/claude_subscription.rs:3`, `PS/openai_subscription.rs:62`).
* Rotation is persisted before anything else can fail (detached `tokio::spawn`, so caller
  cancellation cannot drop a rotated grant) (`PS/claude_subscription.rs:200-231`, `PS/openai_subscription.rs:108-112`, `:611-612`).
* Secrets are never `Debug`/`Serialize` and never journaled (`PS/claude_subscription.rs:47`, `PS/openai_subscription.rs:21`).
* Credential files are written atomically (temp file in same dir → `fsync` → rename → dir `fsync`) with mode `0600`
  in a `0700` dir (`PS/openai_subscription.rs:343-368`, `:643-654`; `PS/claude_subscription/storage.rs:225-260`).

---

## 0. Day-1 credential discovery (existing logins MUST keep working)

### 0.1 Borg home and the shared credential store

| Item | Value | Cite |
|---|---|---|
| Borg home | `$BORG_HOME` if non-empty, else `$HOME/.borg` | `PS/credentials.rs:82-89` |
| Key/value store | `<borg_home>/credentials.json` — flat JSON object `{string: string}` | `PS/credentials.rs:76-93` |
| Store lock | `<borg_home>/credentials.lock` (exclusive file lock around read-modify-write) | `PS/credentials.rs:395-404` |
| Mode | file `0600` | `PS/credentials.rs:508-515` |

Keys in `credentials.json` Grail MUST read unchanged:

| Key | Meaning | Cite |
|---|---|---|
| `openai_api_key`, `opencode_go_api_key`, `anthropic_api_key`, `openrouter_api_key`, `vercel_ai_gateway_api_key`, `zai_api_key`, `kimi_api_key`, `qwen_api_key` | API keys | `PS/credentials.rs:62-71` |
| `provider:<id>` | named custom-provider key | `PS/credentials.rs:140-162` |
| `active_subscription` | `glm-coding` / `kimi-code` / `qwen-coding` plan (env `BORG_SUBSCRIPTION` wins; `none`/`off` = no plan) | `PS/credentials.rs:164-179`, `PS/subscription.rs:108-139` |
| `openai_auth_mode` | `subscription` \| `api-key` (absent = follow the Codex login; unknown value is an error) | `PS/credentials.rs:181-210` |
| `claude_auth_mode` | `api-key` selects API billing; anything else/absent = subscription | `PS/credentials.rs:212-228` |
| `claude_subscription_config_dir` | selected Claude authority dir (env `BORG_CLAUDE_CONFIG_DIR` wins) | `PS/credentials.rs:230,239-241,269-275` |
| `openai_subscription_auth_file` | selected ChatGPT `auth.json` (env `BORG_OPENAI_AUTH_FILE` wins) | `PS/credentials.rs:231,245-247,263-265` |
| `claude_account_<name>`, `openai_account_<name>` | named login → authority path | `PS/subscription_accounts.rs:81-83` |
| `<provider>_account_strategy` | account switching policy (reserved name `strategy`) | `PS/subscription_accounts.rs:77-79` |

API-key resolution order: env var → selected named key account → stored key
(`PS/credentials.rs:124-132`). Env names: `OPENAI_API_KEY`, `OPENCODE_GO_API_KEY`, `ANTHROPIC_API_KEY`,
`OPENROUTER_API_KEY`, `VERCEL_AI_GATEWAY_API_KEY`, `ZAI_API_KEY`, `KIMI_API_KEY`, `BAILIAN_CODING_PLAN_API_KEY`
(`PS/credentials.rs:43-60`). Profile-level fallbacks: Kimi → `BORG_KIMI_API_KEY`, `MOONSHOT_API_KEY`; GLM →
`BORG_GLM_API_KEY`, `ZHIPUAI_API_KEY`; Qwen → `BORG_QWEN_API_KEY`, `DASHSCOPE_API_KEY` (`PP/openai_compatible.rs:119-140`).

### 0.2 Subscription authorities and multi-account

| Provider | Authority discovery order | Cite |
|---|---|---|
| Claude | (1) `BORG_CLAUDE_CONFIG_DIR` / stored `claude_subscription_config_dir`; (2) `$CLAUDE_SECURESTORAGE_CONFIG_DIR` (empty ⇒ `~/.claude`); (3) `$CLAUDE_CONFIG_DIR`; (4) `~/.claude`. Relative ⇒ joined to cwd; existing dir is canonicalized (locks follow symlink target). | `PS/claude_subscription/storage.rs:29-116` |
| Claude Borg-owned login default | `<borg_home>/claude` | `PS/credentials.rs:277-280` |
| ChatGPT | (1) `BORG_OPENAI_AUTH_FILE` / stored `openai_subscription_auth_file`; (2) `<borg_home>/openai-subscription.json` if exists; (3) `${CODEX_HOME:-~/.codex}/auth.json` if it has an object `tokens`; (4) else (2) as the target for a new login | `PS/openai_subscription.rs:34-60` |
| Named accounts | `<borg_home>/accounts/claude/<name>/` (dir) and `<borg_home>/accounts/openai/<name>/auth.json`; name: 1–40 printable ASCII, starts alnum, no `/\:*?"<>|`, no trailing space/`.`, no double space | `PS/subscription_accounts.rs:28-75` |
| Switching | `activate(provider, name)` rewrites the *selection key* (`claude_subscription_config_dir` / `openai_subscription_auth_file`) — the adapter reads it on the next turn; an env override makes switching refuse | `PS/subscription_accounts.rs:85-105,297-323`, `PS/credentials.rs:237-247` |
| Legacy | a host with no named accounts reports its single login as `default` | `PS/subscription_accounts.rs:16,114-118` |
| Codex API key | `${CODEX_HOME:-~/.codex}/auth.json` → `OPENAI_API_KEY` field | `PS/credentials.rs:300-325` |
| OpenCode | `$OPENCODE_AUTH_CONTENT` (inline JSON) else `${XDG_DATA_HOME:-~/.local/share}/opencode/auth.json`; Go key at `["opencode-go"]["key"]` | `PS/credentials.rs:327-364` |
| Antigravity | none — the `agy` CLI owns its login (`agy acp --login`); Borg removes `GEMINI_API_KEY`/`GOOGLE_API_KEY` from its env | `PS/antigravity.rs:1-15` |
| Grok | `~/.grok/auth.json` via `grok login`, or `XAI_API_KEY` (CLI-owned) | `PP/grok_stream.rs:1-13` |

---

## 1. Claude subscription (Anthropic OAuth) — direct HTTP/SSE, no CLI

Wire baseline: Claude Code **2.1.296** (`PP/claude_subscription_protocol.rs:46`).

### 1.1 Credential document (`<authority>/.credentials.json`, or macOS Keychain)

```json
{
  "claudeAiOauth": {
    "accessToken": "…", "refreshToken": "…", "expiresAt": 1765000000000,          // ms epoch
    "refreshTokenExpiresAt": 1767000000000,                                        // optional, ms
    "scopes": ["user:profile","user:inference", "…"],                              // MUST contain user:inference
    "subscriptionType": "max|pro|team|enterprise", "rateLimitTier": "…",
    "clientId": "9d1c250a-e61b-44d9-88ed-5944d1962f5e"                             // absent ⇒ treated as this id
  },
  "borgClaudeSubscription": {"accountUuid": "…", "organizationUuid": "…"}          // Borg binding (optional)
}
```
Cites: parse `PS/claude_subscription.rs:69-100`; binding `:393-406`, `:630-642`; clientId check `:277-283`.
Unknown top-level fields MUST be preserved (load → patch → save).

Storage (`PS/claude_subscription/storage.rs`):
* File store: `<dir>/.credentials.json` (`:65-67`), atomic `0600` write (`:237-260`).
* macOS: Keychain via `/usr/bin/security -i` (secret on stdin, never argv) (`:482-496`); service
  `Claude Code-credentials` for the default dir (`:419-425`), or `Claude Code-credentials-<first 8 hex of sha256(normalized configured dir string)>` for a custom dir — hashed on the *configured string*, NFC-normalized via CoreFoundation, before canonicalization (`:102-113`, `:428-438`).
* Locks are **directories** (proper-lockfile compatible, `mkdir`, stale 60 s, holder touches mtime every 5 s) (`:269-275`):
  refresh lock `<dir>/.oauth_refresh.lock` **and** `<dir>.lock` (`:198-212`); write lock `<dir>/.storage-write.lock` (`:177-187`).

Account identity: `subscription_id = hex(sha256("claude-subscription\0" + account_uuid + "\0" + organization_uuid))` (`PS/claude_subscription.rs:108-116`).

### 1.2 OAuth endpoints

| Op | Method/URL | Headers | Body | Cite |
|---|---|---|---|---|
| Authorize (browser) | `GET https://claude.com/cai/oauth/authorize?code=true&client_id=9d1c250a-e61b-44d9-88ed-5944d1962f5e&response_type=code&redirect_uri=<R>&scope=<S>&code_challenge=<b64url(sha256(verifier))>&code_challenge_method=S256&state=<b64url(32B)>` | — | — | `PS/claude_subscription/login.rs:4,41-56` |
| Redirect `R` | manual: `https://platform.claude.com/oauth/code/callback`; loopback: `http://localhost:<port>/callback` | | | `login.rs:5,15-23` |
| Scopes `S` | `user:profile user:inference user:sessions:claude_code user:mcp_servers user:file_upload user:plugins` | | | `PS/claude_subscription.rs:38-45` |
| Exchange | `POST https://platform.claude.com/v1/oauth/token` | `Content-Type: application/json`, `User-Agent: axios/1.15.2`, `Accept: application/json, text/plain, */*` | `{"grant_type":"authorization_code","code","redirect_uri","client_id","code_verifier","state"}` | `login.rs:85-91`, `PS/claude_subscription.rs:772-781` |
| Refresh | same URL + headers | | `{"grant_type":"refresh_token","refresh_token","client_id":"9d1c…5e","scope":"<old scopes space-joined>"}` | `PS/claude_subscription.rs:284` |
| Profile | `GET https://api.anthropic.com/api/oauth/profile` | `Authorization: Bearer`, `User-Agent: claude-code/2.1.296`, `Cache-Control: no-cache`, `Content-Type: application/json` | — | `:28,787-789` |
| Usage | `GET https://api.anthropic.com/api/oauth/usage?cedar_ember=1&at_wall=1&skip_spend=1` | Bearer, `User-Agent: claude-cli/2.1.332 (external, cli)`, `x-app: cli`, `anthropic-client-platform: cli`, `Cache-Control: no-cache`, `anthropic-beta: oauth-2025-04-20` | — | `:32-35,782-799` |
| Fast eligibility | `GET https://api.anthropic.com/api/claude_code_penguin_mode` → `{"enabled":bool}` | claude-code UA + `anthropic-beta: oauth-2025-04-20` | — | `:30,602-611` |
| Banked reset | `POST https://api.anthropic.com/api/organizations/{org_uuid}/reset_rate_limits` (org must match `[A-Za-z0-9_-]+`) | usage headers | `{"program":"cedar_ember","grant_id"?,"request_id"?}` or `{"program":"juniper_tide"}` | `:465-499,715`, `PS/banked_resets.rs:9-14` |
| Bootstrap | `GET https://api.anthropic.com/api/claude_cli/bootstrap?entrypoint=borg&model=<id>` | Bearer, `anthropic-beta: oauth-2025-04-20`, `content-type: application/json`, `user-agent: claude-code/2.1.296` | — | `PP/claude_native_client.rs:33,503-521`, `PP/claude_subscription_protocol.rs:349-372` |
| Policy limits | `GET https://api.anthropic.com/api/claude_code/policy_limits` (5 s timeout; 401/403 ⇒ no policy) | bootstrap headers + `cache-control: no-cache`, `pragma: no-cache` | — | `PP/claude_native_client.rs:35,443-470` |

Exchange/refresh response fields consumed: `access_token`, `expires_in` (s, >0), `scope` (must contain
`user:inference`), optional `refresh_token`, `refresh_token_expires_in`, `account.uuid`, `organization.uuid`
(`PS/claude_subscription.rs:542-591`, `login.rs:140-150`). Login MUST fail if no `refresh_token`
(`login.rs:95-98`); pending login expires after 600 s; state compared in constant time (`login.rs:69-76,151-159`).
The token endpoint answers a `claude-code/*` UA with 429 — hence the axios UA (`:773-777`).

Account-endpoint error policy: 400/401/403 ⇒ fatal "reconnect"; 429/5xx ⇒ retry up to 4×, honour integer
`Retry-After`, else `2^attempt` s, capped 30 s, then `Throttled` (temporary) (`:800-830`). HTTPS only, no redirects,
30 s timeout, 1 MiB body cap (`:742-760,831-848`).

Profile → plan mapping: `organization.organization_type` `claude_max|claude_pro|claude_enterprise|claude_team` ⇒
`max|pro|enterprise|team`; `organization.rate_limit_tier`, `organization.plan_display_name`, `account.email` (`:139-170`).

### 1.3 Refresh algorithm (MUST match to coexist with Claude Code on the same store)

1. `needs_refresh` = `now + 300 000 ms ≥ expiresAt` (`:37,65-68`). A bearer rejected with 401 forces refresh once.
2. `try_lock` refresh lock; if held by a sibling, keep using a not-yet-expired token or poll every 250 ms and adopt the sibling's rotation (`:244-257`).
3. Under lock, reload; if another process already rotated, use it (`:258-266`).
4. POST refresh (§1.2). On failure: adopt a sibling's fresh token, else keep using an unexpired un-rejected token, else error (`:285-302`).
5. Compare-and-swap: write only if stored `refreshToken` still equals the one posted; copy `accessToken, refreshToken, expiresAt, refreshTokenExpiresAt, scopes` (`:306-318,593-629`).
6. Verify profile (once per bearer; cached by `sha256(bearer)` per authority) and enforce identity binding (`:325-391`). Account/org change ⇒ hard error, credentials untouched (`:117-123,652-666`).

### 1.4 Inference: `POST https://api.anthropic.com/v1/messages?beta=true`

Cite `PP/claude_subscription_transport.rs:14,25-87,113-120`; headers `PP/claude_subscription_protocol.rs:293-345`.

Headers (exact set; `x-api-key` is forbidden on this route, `transport.rs:114-117`):
```
authorization: Bearer <accessToken>
content-type: application/json
accept: application/json
anthropic-version: 2023-06-01
x-app: cli
user-agent: claude-cli/2.1.296 (external, borg)
x-claude-code-session-id: <session_id>
x-claude-code-agent-id: <session_id>
x-claude-code-parent-agent-id: <parent>          # subagents only
x-client-request-id: <request_id>                 # [A-Za-z0-9_:.-]
anthropic-beta: claude-code-20250219,oauth-2025-04-20[,<approved betas>…]
```
Body rewriting (`transport.rs:32-86`):
* `body.model` MUST equal the verified capability model; `stream:true` forced.
* `metadata = {"user_id": "<JSON string of {device_id, account_uuid, session_id}>"}` (`protocol.rs:276-288`).
  `device_id` is a persistent private file under `~/.config/borg/claude-subscription/` (dirs `0700`, owner-only, `O_NOFOLLOW`) (`PP/claude_native_client.rs:897-960`).
* Non-continuation turns prepend system block 0:
  `x-anthropic-billing-header: cc_version=2.1.296.<fp>; cc_entrypoint=borg; cch=00000;[ cc_is_subagent=true;]`
  where `fp = hex(sha256("59cf53e54c78" + c[4]+c[7]+c[20] + "2.1.296"))[..3]`, `c` = UTF-16 units of the first user text (missing ⇒ `'0'`) (`protocol.rs:376-426`).
* Then **stamp** the serialized bytes (do not re-serialize afterwards): find `"system":[`, locate `cch=00000` within 300 bytes, replace the 5 digits with lowercase hex of `xxh64(normalized(body), seed=0x4d659218e32a3268) & 0xfffff`. `normalized` deletes (byte-pattern, not JSON) every `"model":"<value>` value, every `"fallbacks":[…]`, `"fallback_credit_token":"…"`, `"max_tokens":<digits>` together with one adjacent comma (`PP/claude_subscription_wire.rs:5-127`).
* Thread continuation (`thread.type == "continue"`, beta `message-threads-2026-08-12`) MUST omit `system` and `tools` and is not stamped (`transport.rs:44-50,83-85`, `PP/anthropic_threads.rs:6`).
* A `betas` array in the body is moved into the header (deduped).

Admission (`PP/claude_native_client.rs:189-225,826-895`): only one HTTP-401 retry per request after refresh; `speed` ∈ {absent, `"fast"`}; `output_config.effort` ∈ caps; thinking-required models need `thinking.type` ∈ {`adaptive`,`enabled`}; `max_tokens ≤ caps.max_output`; org `override_user_effort` must be honoured exactly.

Beta allow-list (`PP/claude_native_client.rs:774-895`):

| Beta | Condition |
|---|---|
| `claude-code-20250219`, `oauth-2025-04-20` | always |
| `interleaved-thinking-2025-05-14` | model not `claude-3-*` |
| `thinking-token-count-2026-05-13`, `context-management-2025-06-27` | experimental policy ∧ ¬HIPAA ∧ interleaved |
| `prompt-caching-scope-2026-01-05` | experimental ∧ ¬HIPAA |
| `mid-conversation-system-2026-04-07` | ¬HIPAA ∧ model newer than opus-4-7 list |
| `per-turn-control-2026-07-01`, `mid-conversation-tool-changes-2026-07-01` | experimental ∧ model ∈ {opus-5-5, sonnet-5-5, haiku-5-5} |
| `effort-2025-11-24` | model has efforts |
| `fast-mode-2026-02-01` | model fast ∧ account fast-eligible |
| `extended-cache-ttl-2025-04-11`, `message-threads-2026-08-12`, `structured-outputs-2025-12-15` (not 3.x/4.0) | experimental ∧ ¬HIPAA |

Model facts (id, wire id, ctx, default out, max out, efforts, adaptive, thinking-required, fast) — `PP/claude_subscription_protocol.rs:87-111`; efforts ladder `low,medium,high,xhigh,max` (`:49`); 3-count = low/medium/high, 4-count = +max. Account caps (`model_access[].max_effort_level`, `additional_model_options[].disabled_reason`) only narrow (`:143-236`). `validate_selection` rejects unavailable effort/fast rather than downgrading (`:239-258`).

Rate-limit headers on inference responses: `anthropic-ratelimit-unified-{5h,7d}-utilization` (fraction) and `-reset` (unix s) update the usage cache (`PP/chat_stream.rs:676-725`).

Usage response windows read: `five_hour, seven_day, seven_day_oauth_apps, seven_day_opus, seven_day_sonnet, cinder_cove, wattle_ember` each `{utilization: percent, resets_at}` (`PS/claude_subscription.rs:500-540`).

### 1.5 Request body (shared with Anthropic API-key route)

API-key route: `POST ${BORG_ANTHROPIC_BASE_URL:-https://api.anthropic.com}/v1/messages`, headers `x-api-key`, `anthropic-version: 2023-06-01`, optional `anthropic-beta` (`PP/anthropic_messages.rs:55-59,172-180`).

Body builder `PP/anthropic_messages.rs:308-505`:
* `System` messages → one `system:[{type:"text",text:join("\n\n"),cache_control:{type:"ephemeral"}}]`.
* Tools → `{name,description,input_schema}`; **only the last tool** gets `cache_control:{type:"ephemeral"}`.
* Tail marker: last block of last message gets `cache_control` iff it is `text` or `tool_result` (`:546-566`). Total ≤ 3 markers of the API's 4 (`:45-52`).
* Tool results → `user` turn `{type:"tool_result",tool_use_id,content}`; consecutive same-role turns are merged (API requires alternation) (`:415-433,568-588`).
* Native assistant replay: original blocks (incl. `thinking` signature, `redacted_thinking`) are replayed verbatim; `tool_use` blocks whose id no longer has an answered call are dropped (`:336-399`).
* Images over 24 MB total (newest kept) are replaced by a text note (`:507-536`).
* Thinking: adaptive models ⇒ `thinking:{type:"adaptive",display:"summarized"}` + `output_config:{effort}`; older ⇒ `thinking:{type:"enabled",budget_tokens:4096}`, `max_tokens = 8192+4096`; effort `none|off|minimal` disables (`:487-503,692-709`).

### 1.6 Anthropic Messages SSE — exact assembly rules (`PP/anthropic_messages.rs:926-1208`)

Framing: split on `\n\n` or `\r\n\r\n`; `event:` names the type (fallback: `data.type`); multi-line `data:` joined with `\n`; empty or `[DONE]` ignored; invalid JSON ⇒ protocol error (`:926-976`).

| Event | Rule |
|---|---|
| `message_start` | exactly once; `message` must be object; seeds `blocks = message.content` |
| `content_block_start` | `index` MUST equal current `blocks.len()` (< 16 384); push `content_block`; mark open. `tool_use` (≠ `SendUserMessage`) ⇒ "tool call generating" |
| `content_block_delta` | only for open index. `text_delta.text`→`text`, `thinking_delta.thinking`→`thinking`, `signature_delta.signature`→`signature` (string append); `input_json_delta.partial_json` appended to a per-index buffer (block must be `tool_use`); `citations_delta.citation` pushed to `citations[]`; anything else ⇒ protocol error |
| `content_block_stop` | close; if JSON buffer non-empty, parse ⇒ `input` (parse failure ⇒ error); `tool_use` MUST have `id`,`name`, object `input` ⇒ "tool call started" |
| `message_delta` | merge `delta` into message; `delta.stop_reason`; `usage` merged key-wise (nested objects extended — deltas are running totals); `context_management` copied |
| `message_stop` | finished; any later non-`ping` event is an error |
| `ping` | ignored |
| `error` | `error.message`; classified like HTTP errors |

Completion requires started ∧ finished ∧ stop_reason ∧ no open blocks (`:881-893`). `stop_reason` map:
`tool_use→tool_calls`, `max_tokens→length`, `end_turn|null→stop` (`:899-906`). Usage: `input_tokens`, `output_tokens`,
`cache_read_input_tokens`, `cache_creation_input_tokens`, `cache_creation.ephemeral_1h_input_tokens` (`:805-828`).
Narration: a `thinking` block whose base64 signature decodes (protobuf field 2 → 1 → 8) to `"narration"` is display-only
and never streamed as reasoning (`PP/claude_subscription_protocol.rs:26-33,429-467`).
Error classes: context length (`prompt is too long|context length|context window|too many tokens`), transient
(`overloaded_error|rate_limit_error|429|5xx`), fatal (`authentication_error|permission_error|invalid_request_error|not_found_error|400|401|403|404`) (`:722-750`).

---

## 2. ChatGPT / Codex subscription (OpenAI OAuth) — Responses API

### 2.1 Credential document (`auth.json`, Codex-CLI compatible)

```json
{"auth_mode":"chatgpt",
 "tokens":{"access_token":"<JWT>","refresh_token":"…","id_token":"…","account_id":"<chatgpt_account_id>"},
 "last_refresh":"<RFC3339>"}
```
`auth_mode == "apikey"` or missing `tokens` ⇒ not a subscription (`PS/openai_subscription.rs:78-88`).
Identity: JWT payload claim `https://api.openai.com/auth` → `chatgpt_account_id` (required) and `chatgpt_plan_type`;
stored `tokens.account_id` must match (`:279-322`). Lock: sibling file `<auth>.borg-lock` (flock) (`:262-277`).
Unknown fields preserved.

### 2.2 OAuth

| Op | Request | Cite |
|---|---|---|
| Client id | `app_EMoamEEZ73f0CkXaXp7hrann` | `:17` |
| Refresh | `POST https://auth.openai.com/oauth/token` JSON `{"client_id","grant_type":"refresh_token","refresh_token"}`; when `exp ≤ now+60 s` or bearer rejected. 400/401 ⇒ reconnect; else keep creds. Update non-null `access_token`,`refresh_token`,`id_token`; account must not change; set `last_refresh` | `:18,176-229` |
| Device code | `POST https://auth.openai.com/api/accounts/deviceauth/usercode` `{"client_id"}` → `user_code`\|`usercode`, `device_auth_id`, `interval` (default 5, clamp 1–60) | `:533-583` |
| Verify URL | `https://auth.openai.com/codex/device` | `:576` |
| Poll | `POST https://auth.openai.com/api/accounts/deviceauth/token` `{"device_auth_id","user_code"}`; 403/404 = pending; 15 min deadline → `authorization_code`, `code_verifier` | `:585-610` |
| Exchange | `POST https://auth.openai.com/oauth/token` **form**: `grant_type=authorization_code&client_id=…&code=…&code_verifier=…&redirect_uri=https://auth.openai.com/deviceauth/callback` | `:612-640` |

In-process access cache keyed by (path, len, mtime, dev, ino) reused while `exp > now+90 s` (`:114-167,237-258`).

### 2.3 Account APIs (all: `Authorization: Bearer`, `ChatGPT-Account-Id: <id>`, `originator: borg`; one 401→refresh retry, same account enforced)

| Method/URL | Use | Cite |
|---|---|---|
| `GET https://chatgpt.com/backend-api/wham/usage` | `{plan_type, rate_limit:{primary_window,secondary_window:{used_percent,limit_window_seconds,reset_at}}, rate_limit_reset_credits:{available_count}}` | `PS/openai_subscription.rs:405-435`, `PP/chat_stream.rs:842-876` |
| `GET https://chatgpt.com/backend-api/wham/rate-limit-reset-credits` | banked credits detail | `:438-468` |
| `POST https://chatgpt.com/backend-api/wham/rate-limit-reset-credits/consume` | `{"redeem_request_id"(idempotent, reused across 401 retry),"credit_id"?}` | `:470-516` |
| `GET https://chatgpt.com/backend-api/codex/models?client_version=<v>` (+`originator: borg`) | model catalog; `<v>` = npm `@openai/codex` latest (`https://registry.npmjs.org/@openai/codex/latest`), never below fallback `0.159.0`; 5 min cache | `PP/codex_model.rs:30-33,214-306,431-447` |

### 2.4 Inference: `POST https://chatgpt.com/backend-api/codex/responses` (API key: `https://api.openai.com/v1/responses`)

Headers (`PP/codex_model.rs:1324-1392`, auth `:332-364`):
```
Authorization: Bearer <access_token>
ChatGPT-Account-Id: <account_id>           # subscription only
originator: borg
x-codex-routing-hint: model=<m>[;tier=priority|ultrafast]
Accept: text/event-stream
session-id: <prompt_cache_key or session_id>   # cache affinity key (upstream spelling)
thread-id: <session_id>
x-openai-internal-codex-responses-lite: true   # subscription ∧ reasoning.context=="all_turns"
x-codex-turn-state: <token>                    # echo the value returned by the previous response in this turn
X-Client-Request-Id: <request_id>
```
On 401 (subscription): refresh with the rejected token, verify same account, replay once (`:339-364`).
Record response header `x-codex-turn-state` for sticky routing (`:1383-1390`).

Body (`PP/codex_model.rs:1106-1322`):
```json
{"model":"<m>","instructions":"<system joined \n\n>","input":[…],"tools":[{"type":"function","name","description","parameters","strict":false}],
 "tool_choice":"auto","parallel_tool_calls":true,"reasoning":{"effort":"<e>","summary":"detailed"},
 "store":false,"stream":true,"include":["reasoning.encrypted_content"],
 "service_tier":"priority|ultrafast"?, "prompt_cache_key":"…"?, "text":{"verbosity"?, "format"?:{"type":"json_schema","name":"borg_response","strict":true,"schema"}}}
```
* Input items: user `{"role":"user","content":[{"type":"input_text"},{"type":"input_image","image_url":"data:<mt>;base64,…"}]}`; assistant replay = stored `output` items minus `configuration_update`, minus unanswered `function_call`s; tool result `function_call_output` (+ follow-up user image message) (`:1142-1248`).
* Effort changes mid-thread (subscription + catalog `supports_reasoning_effort_updates`): insert `{"type":"configuration_update","reasoning":{"effort":…}}` (after a `compaction` item if present) (`:1199-1254`).
* Responses-lite (`use_responses_lite`): `instructions:""`, drop top-level `tools`, `reasoning.context:"all_turns"`, `parallel_tool_calls:false`, prefix input with `{"type":"additional_tools","role":"developer","tools":…,"id":"at_<uuidv5>"}` and developer message `msg_<uuidv5>`; namespace `uuidv5(OID, prompt_cache_key|session_id|"borg-unscoped")` (`:1266-1297`).
* `fast` and `ultrafast` are mutually exclusive (`:1112-1115`).

### 2.5 Responses SSE — assembly rules (`PP/codex_model.rs:1748-2124`)

| Event | Rule |
|---|---|
| `response.output_item.added` (item.type `function_call`) | register `item.id → (call_id, name, arguments)`; emit generating/started |
| `response.function_call_arguments.delta` | append `delta` to the call keyed by `item_id` (unknown item ⇒ error) |
| `response.output_text.delta` | visible text stream |
| `response.reasoning_summary_text.delta` / `.done`, `response.reasoning_summary_part.done` | reasoning stream |
| `response.output_item.added/done` (type `reasoning`) | reasoning item lifecycle |
| `response.output_item.done` | `output[output_index] = item` (authoritative item) |
| `response.completed` / `response.incomplete` (reason `max_output_tokens`) | terminal; `response.output` (or collected items) is final |
| `response.failed` / `response.incomplete` / `error` | terminal failure; code from `response.error`/`error`/event. Retryable: `server_error`, `internal_error`, `service_unavailable`, or unknown code; never `usage_limit_reached`, `rate_limit_exceeded`, `insufficient_quota`, `content_filter`, nor any incomplete with reason |

Finish: final `function_call` items are authoritative — `call_id` non-empty & unique, `name` non-empty, `arguments`
must parse to a JSON object; `message` content concatenates `text`/`refusal`; `compaction` requires
`encrypted_content`; any other item type ⇒ error, no tools run (`:2047-2124`). The whole `output` array is stored as
provider state and replayed next turn.

---

## 3. OpenAI-compatible Chat Completions lanes

### 3.1 Endpoints (`<base>/chat/completions`, appended unless already present — `PP/openai_compatible.rs:984-991`)

| Lane | Base (env override first) | Key | Cite |
|---|---|---|---|
| Kimi Code plan | `BORG_KIMI_BASE_URL` → plan `https://api.kimi.com/coding/v1` → `https://api.moonshot.ai/v1` | plan key → `BORG_KIMI_API_KEY` → `MOONSHOT_API_KEY` | `:993-1001`, `PS/subscription.rs:69-75` |
| GLM Coding | `BORG_GLM_BASE_URL` → `https://api.z.ai/api/coding/paas/v4` → `https://api.z.ai/api/paas/v4` | plan → `BORG_GLM_API_KEY` → `ZHIPUAI_API_KEY` | `:1003-1009` |
| Qwen Coding | `BORG_QWEN_BASE_URL` → `https://coding-intl.dashscope.aliyuncs.com/v1` (`BORG_QWEN_REGION=china|cn|beijing` ⇒ `https://coding.dashscope.aliyuncs.com/v1`) → `https://dashscope-intl.aliyuncs.com/compatible-mode/v1` | plan → `BORG_QWEN_API_KEY` → `DASHSCOPE_API_KEY` | `:1011-1018`, `PS/subscription.rs:141-158` |
| OpenRouter | `BORG_OPENROUTER_BASE_URL` → `https://openrouter.ai/api/v1` | `OPENROUTER_API_KEY`/store | `:1493-1502` |
| Vercel AI Gateway | `BORG_VERCEL_BASE_URL` → `https://ai-gateway.vercel.sh/v1` | `VERCEL_AI_GATEWAY_API_KEY` | `:1482-1491`, `PS/runtime.rs:620` |
| Generic/local | `BORG_OPENAI_COMPATIBLE_BASE_URL` → `http://127.0.0.1:8000/v1` | optional | `:1471-1480` |
| Mistral | `https://api.mistral.ai/v1/chat/completions` (no `stream_options`, `reasoning_effort:"none"`) | | `:32,1280-1292` |
| OpenCode Go | `https://opencode.ai/zen/go/v1/chat/completions`; header **`x-opencode-session: <borg session UUID>`** (required, else `MissingSessionID`); model id = strip `opencode-go/` | Go key | `PP/opencode_model.rs:45-140` |

Headers: `Authorization: Bearer <key>`; gateway-configured headers; OpenRouter adds `HTTP-Referer: https://borg.ml`, `X-Title: Borg`, `x-session-id: <session>`; all lanes `x-borg-request-id` (`:579-598`). Retries: up to 3 attempts on 429/5xx (`:575-578,1880-1882`).

Body: `{"model","messages","stream":true,"stream_options":{"include_usage":true}}` + tools + reasoning (`:401-406`).
Reasoning field by lane (`:2186-2406`): Kimi `reasoning_effort` (low/high/max, default high); GLM `reasoning_effort`
(low/medium/high, default medium); Qwen `reasoning_effort` if the models.dev entry has an effort ladder else
`enable_thinking: bool` (false only for `none|off`); OpenRouter/Vercel nested `reasoning:{effort}` (`ultra→max`; a
catalog-mandatory model gets its required level); generic none. Clamp = nearest rank, ties upward (`:2333-2356`).
Anthropic-style `cache_control` markers only on route `opencode-go` and model prefix `qwen` (override
`BORG_ANTHROPIC_CACHE_MARKERS=on|off`): system message's last text part, last non-system message's last text part, last tool (`:1179-1244`).

### 3.2 OpenCode Go native routing

* Catalog `GET https://opencode.ai/zen/go/v1/models` → `data[].{id, recommended_api, api.<kind>.base_url}`; Borg ids are `opencode-go/<id>` (`PS/runtime.rs:381-412`).
* If `recommended_api == "responses"`, speak Responses at `<api.responses.base_url | https://opencode.ai/zen/go/v1>/responses` (e.g. `https://opencode.ai/inference/go/openai/v1/responses`) (`PP/opencode_model.rs:217-243`).
* `*-free` models do not consume allowance (`:76-82`).
* Usage: `GET https://opencode.ai/zen/go/v1/usage` (Bearer, `accept: application/json`) → `usage.{rolling,weekly,monthly}.{percent,status("ok"),resetsAt RFC3339}` (`:265-340`).

### 3.3 Chat Completions SSE — assembly rules (`PP/openai_compatible.rs:1596-1878`)

* Line framing: only `data:` lines; trim; `[DONE]` ⇒ stop; empty ignored; invalid JSON ⇒ error.
* A chunk with top-level `error` ⇒ fail with that message (mid-stream refusal), not "truncated".
* Reasoning: `choices[0].delta.reasoning_content` or `.reasoning` (string); `delta.reasoning_details[]` kept verbatim for replay, its text surfaced only if no direct reasoning string in the same chunk.
* Content: `delta.content` string, or array of `{type:"text",text}`.
* Tool calls: `delta.tool_calls[]`, keyed by **`index`** (required). `id` (first non-empty wins/overwrites), `function.name` and `function.arguments` are **concatenated** fragments. "Started" fires once id and name are both known.
* `choices[0].finish_reason` captured; `usage` from top-level or `choices[0].usage` (last wins).
* Termination: finish_reason present ⇒ complete even without `[DONE]`; `[DONE]` without finish_reason ⇒ `tool_calls` if any calls else `stop`; neither ⇒ ConnectionLost (retryable).
* Each call needs non-empty id & name; duplicate ids ⇒ error. Calls are ordered by `index`.
* DeepSeek replay: assistant tool rounds carry `reasoning_content: ""` (`:1431-1460`).

---

## 4. Agent-CLI compatibility routes and the generic ACP + MCP adapter

### 4.1 What exists today

| Route | Transport | LOC | Cite |
|---|---|---|---|
| Antigravity (Gemini) | `agy acp --sandbox [--dangerously-skip-permissions]` — **ACP v1 JSON-RPC 2.0 NDJSON over stdio** | 718 | `PP/antigravity_acp.rs` |
| OpenCode (non-Go routes) | `opencode serve --hostname 127.0.0.1 --port 0` + REST (`POST /session`, `POST /session/{id}/prompt_async`, `POST /session/{id}/permissions/{pid}`, `GET /event` chunked SSE, `GET /session/{id}/message`, `GET /session/status`) | 1 587 | `PP/opencode_stream.rs:99-125,138,199,286,720,799,824` |
| Grok Build | `grok -p <prompt> --output-format streaming-json [--no-auto-update -m <model> --always-approve --resume <sid>]`; NDJSON events `thought,text,tool_call,end` | 468 | `PP/grok_stream.rs:1-13,69-95` |
| Muse Code | `muse exec --json --session-id <uuid> [--model --reasoning-effort --yolo|--disable-approval] <prompt>`; NDJSON envelopes `payload_type` ∈ `run.output.delta`, `tool.result`, `run.terminal.*` | 491 | `PP/muse_stream.rs:1-16,81-111` |
| Shared | `subprocess.rs` (521), `provider_bin.rs` (529) | 1 050 | |

Only Antigravity speaks ACP today. A single Grail ACP adapter therefore replaces `antigravity_acp.rs`
directly; Grok/Muse/OpenCode collapse into it **only** for CLIs that expose an ACP server mode — otherwise keep a
thin NDJSON event-mapper per CLI (≈80 LOC each) behind the same `ChatStreamEvent` sink. Do not claim ACP support
for a CLI without verifying its `initialize` reply.

### 4.2 Antigravity ACP handshake & turn (exact)

Process: `agy` with `kill_on_drop`, `GEMINI_API_KEY`/`GOOGLE_API_KEY` removed, cwd = workspace, stdin/stdout piped,
stderr null (`PS/antigravity.rs:8-15`, `PP/antigravity_acp.rs:114-161`). Framing: one JSON object per line
(`\n`-terminated) both ways (`:48-65`). Client-side request timeout 25 s for setup calls (`:76-98`).

```text
→ {"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1,"clientCapabilities":{},"clientInfo":{"name":"borg","version":"<pkg>"}}}
← result.protocolVersion MUST == 1
   result.agentCapabilities.promptCapabilities.image : bool
   result.agentCapabilities._meta.antigravity.systemPrompt.append : bool
→ {"id":2,"method":"session/new","params":{"cwd":"<abs>","mcpServers":[{"name":"borg_agent","command":"<borg exe>","args":["__agent-mcp"],"env":[{"name":"K","value":"V"},…]}],
        "_meta":{"antigravity":{"systemPrompt":{"append":"<system>"}}}}}      # _meta only if append supported
← result.sessionId, result.modes.currentModeId, result.models.availableModels[].modelId
→ {"id":3,"method":"session/set_mode","params":{"sessionId","modeId":"default"}}   # unless FullAccess or already default
→ {"id":4,"method":"session/set_model","params":{"sessionId","modelId":"<model>[-<effort>]"}}  # must be in availableModels
→ {"id":5,"method":"session/prompt","params":{"sessionId","prompt":[{"type":"text","text":"…"},{"type":"image","data":"<b64>","mimeType":"image/png|jpeg|gif|webp"}…]}}
```
(`:162-258,408-469`). Without `append` support the system prompt is prepended to the prompt text. Non-image
attachments become `\nLocal attachment: <path>` lines.

While a request is pending, server→client requests are answered: `session/request_permission` during setup ⇒
`{"outcome":{"outcome":"cancelled"}}`; any other method with an `id` ⇒ JSON-RPC error `-32601 "Unsupported client method"` (`:67-98`).

Turn loop (`:260-406`):
* `session/update` (matching `sessionId`): `update.sessionUpdate` ∈ `agent_message_chunk` (text delta from `update.content.text`), `agent_thought_chunk` (reasoning delta), `tool_call`, `tool_call_update` (close the current visible text segment as narration).
* `session/request_permission` (has `id`): options `[{optionId, kind}]`; if an `allow_once` exists, raise a Borg approval (`toolCall.title`, `toolCall.rawInput`); reply `{"outcome":{"outcome":"selected","optionId":<allow_once|reject_once>}}` or `{"outcome":{"outcome":"cancelled"}}`.
* Response to the prompt id: `result.stopReason` MUST be `end_turn` (else error); emit `Done{final_text}`.
* Steering: send notification `{"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId"}}`, wait ≤ 10 s for the prompt response (ACP forbids overlapping prompts), then send `session/prompt` with `id+1`.
* Quota: `agy usage --json` → `status=="SUCCESS"`, `command.name=="usage"`, `command.data.groups[name=="Gemini Models"].buckets[].{name,remaining_fraction,reset_time}` (`PS/antigravity.rs:39-73`).

### 4.3 Borg MCP server exposed to agent CLIs (`borg __agent-mcp`)

* Spawned as MCP server `borg_agent` = `{command: <borg exe>, args:["__agent-mcp"], env}` (`AR/subagents.rs:805-870`). Env: `BORG_AGENT_TOOL_PROVIDER` (serde snake_case `CodingProvider`), unix `BORG_AGENT_TOOL_SOCKET`, non-unix `BORG_AGENT_TOOL_TCP` (loopback only) + `BORG_AGENT_TOOL_TOKEN`; optional `BORG_AGENT_TOOL_APPROVED=1` (`CLI/agent_mcp.rs:340-365,905-922`).
* Allowed tools: Gemini gets only `mcp__borg_agent__runtime_exec` (+ `await_watchers`); others the full surface + extension tool names (`AR/subagents.rs:836-863`). Claude-style config file `<work_dir>/.borg-local-mcp.json` `{"mcpServers":{name:{command,args,env[,timeout]}}}`, `0600`, `borg_agent.timeout = 7 260 000 ms` (`PS/mcp.rs:11-106`). Allow-list names are `mcp__<server>__<tool>`; foreign-namespace entries are dropped (`PS/mcp.rs:52-65`).
* MCP stdio framing: NDJSON JSON-RPC. Protocols: legacy `2024-11-05` (stateful `initialize`) and stateless `2026-07-28` (`params._meta["io.modelcontextprotocol/protocolVersion"]` + `…/clientCapabilities`; `server/discover`). Methods: `server/discover, initialize, ping, tools/list, tools/call, resources/list (empty), resources/templates/list (empty)`; others ⇒ `-32601`; bad version ⇒ `-32022` with `data.supported`; tool failure ⇒ `-32000` (legacy) or `isError:true` (modern); `notifications/cancelled{requestId}` cancels (`CLI/agent_mcp.rs:18-22,400-590,943-967`).
* `tools/call` result: `{"content":[{"type":"text","text":<JSON>}, …lifted images],"isError":false,"structuredContent":<object only>}`; `action` argument is stripped first (`:519,538-541,796-829`).
* Host bridge: per call one connection to the socket, write `{"name","arguments","workflow_approved",["token"],["parent"]}\n`, read one JSON line; `{"error":"…"}` ⇒ failure (`:852-941`).

### 4.4 Grail generic ACP adapter (≈500 LOC) — normative shape

1. Spawn `<cli> <acp args>` with stripped API-key env; NDJSON JSON-RPC 2.0; request ids monotonic from 1.
2. `initialize{protocolVersion:1, clientCapabilities:{}, clientInfo}` → require v1; read `promptCapabilities.image` and vendor `_meta`.
3. `session/new{cwd, mcpServers:[borg_agent], _meta?}`; then optional `set_mode("default")` unless full access, `set_model` validated against `availableModels`.
4. `session/prompt` loop exactly as §4.2; map `session/update` kinds → Delta/Reasoning/Narration/ToolRow; permissions → Borg approval queue (never auto-allow unless FullAccess).
5. Steering = `session/cancel` → await prompt reply (10 s) → new prompt. Track visible assistant text streamed in the current uncommitted planner step (reset on `tool_call`/`tool_call_update`); if `stopReason != "end_turn"` and visible text was already shown, prepend a bounded `<already-shown-assistant-reply>` continuity block to the steered prompt because Antigravity omits `CANCELED` planner steps from session history.
6. All unknown server→client requests ⇒ `-32601`. All vendor specifics (`_meta.antigravity.*`, model-effort suffix, quota command) live in a per-vendor table, not code paths.

---

## 5. Web search (`borg-search`, `SR` = `borg-search/src/lib.rs`)

No HTML scraping exists: every backend is JSON (or JSON-RPC over SSE). Grail MUST NOT add a scraping backend
silently.

### 5.1 Selection and limits

* Effective backend = per-call `backend` arg → user `[search] backend` setting → `BORG_SEARCH_BACKEND` → `auto` (`SR:72-83`).
  Accepted spellings: `auto|""`, `exa`, `firecrawl`, `parallel`, `brave`, `exa-mcp|exa_mcp|keyless`; else error (`SR:95-108`).
* Timeout: `BORG_SEARCH_TIMEOUT_SECS` (0 ⇒ default 20 s); connect timeout 5 s (`SR:25,167-175,392-401`).
* Request bounds: query trimmed, 1–400 chars; `max_results` 1–20 (default 5); ≤ 20 include/exclude domains each, each 1–255 chars (`SR:18-23,227-270`). Response body cap 8 MiB (`SR:24,818-843`); snippet cap 2 000 chars + `…` (`SR:1165-1171`).
* Credentials (first non-empty wins, never logged) (`SR:176-191`):
  Exa `EXA_API_KEY|BORG_EXA_API_KEY`; Firecrawl `FIRECRAWL_API_KEY|FIRECRAWL_KEY|BORG_FIRECRAWL_API_KEY`;
  Parallel `PARALLEL_API_KEY|BORG_PARALLEL_API_KEY`; Brave `BRAVE_SEARCH_API_KEY|BRAVE_API_KEY|BORG_BRAVE_SEARCH_API_KEY`.

### 5.2 Backends (exact requests)

| Backend | Request | Result mapping | Cite |
|---|---|---|---|
| `exa` | `POST https://api.exa.ai/search`, `x-api-key: <k>`, JSON `{"query","numResults":n,"contents":{"highlights":true},"includeDomains"?,"excludeDomains"?}` | `results[].{title,url, snippet=first(highlights|text|summary), publishedDate}`; `requestId` | `SR:469-501,1032-1053` |
| `firecrawl` | `POST https://api.firecrawl.dev/v2/search`, `Authorization: Bearer <k>`, `{"query","limit":n,"sources":["web"],"highlights":true,"includeDomains"?,"excludeDomains"?}` | `data.web[].{title|metadata.title, url|metadata.sourceURL, snippet=first(description|markdown|text), publishedDate|published_at|date}`; `id`; `warning` | `SR:554-591,1055-1090` |
| `parallel` | `POST https://api.parallel.ai/v1/search`, `x-api-key: <k>`, `{"objective":q,"search_queries":[q],"mode":"turbo","max_chars_total":n*2000}` (no server domain filter) | `results[].{title,url, snippet=first(excerpts|excerpt), publish_date|publishedDate}`; id `search_id|searchId|session_id`; `warnings[]` | `SR:593-628,1092-1114` |
| `brave` | `GET https://api.search.brave.com/res/v1/web/search?q=<q>&count=<n>&result_filter=web`, `Accept: application/json`, `Accept-Encoding: gzip`, `X-Subscription-Token: <k>` | `web.results[].{title,url, snippet=description, page_age|age|published}` | `SR:630-654,1116-1141` |
| `exa-mcp` (keyless) | `POST https://mcp.exa.ai/mcp`, `accept: application/json, text/event-stream`, **`user-agent: borg/<pkg version>` (required: Cloudflare 1010 without UA)**, body `{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"web_search_exa","arguments":{"query","numResults"}}}` | first `data:` line with `result`/`error` (or plain JSON body); join `result.content[].text`; parse label lines `Title:/URL:/Published:/Author:/Highlights:/Text:/Summary:` — `Title` starts a result, highlight/text/summary and unlabeled lines append to snippet; `Published` placeholders `n/a|na|none|unknown|-` ⇒ none; drop results without URL | `SR:503-552,845-1030` |

`first(...)` takes the first field that is a string, or a non-empty array of strings joined by `\n` (`SR:1143-1163`).
Exa-MCP error mapping: JSON-RPC `error` ⇒ failure (non-retryable only for codes −32700/−32600/−32601/−32602);
`result._meta["ai.exa/rateLimited"] == true` ⇒ retryable failure naming keyed alternatives; `result.isError` ⇒ retryable
failure; empty text ⇒ error (never "0 results") (`SR:880-944`).

### 5.3 Chain semantics (exact)

* **Auto** = every *keyed* backend in fixed order `exa, firecrawl, parallel, brave`; if none keyed ⇒ `[exa-mcp]` (keyless is never added alongside keys) (`SR:729-751`). One backend ⇒ direct call; several ⇒ **parallel** `join_all`, then merge (`SR:711-727`).
* Merge: ≥1 success required; results concatenated in provider order, de-duplicated by URL key (fragment removed, trailing `/` stripped, empty path ⇒ `/`), truncated to `max_results`; `backend:"federated"`, `backends:[…]`, warnings `"<backend>: <warning>"` + `"search failed: <backend>: <summary>"` (`SR:753-816`).
* **Explicit** choice: routes = [preferred if keyed or exa-mcp] + other keyed backends in fixed order; tried **sequentially, once each** (`SR:670-708,341-367`). Fallback only on retryable failures: HTTP 401/402/403/408/429/5xx, transport timeout/connect/body/decode, malformed JSON. Successful empty result is final; non-retryable error stops the chain. No sleeps/cooldowns; no implicit keyed→keyless fallback. Missing preferred key adds warning `"<backend>: skipped (credential unavailable)"`.
* Post-filter on every backend: include/exclude by host equality or subdomain suffix; `*.` prefix and any path in the filter are ignored; unparsable URLs dropped (`SR:1173-1204`).
* Diagnostics never include provider bodies or URLs (may carry credentials) (`SR:296-339`).
* Service exists iff the selected route is usable or any keyed fallback exists (`SR:404-418`).

Output schema (`SR:272-294`): `{backend, query, request_id?, results:[{title,url,snippet,published_at?}], backends?:[…], warnings?:[…]}`.

---

## 6. Computer use (CUA)

### 6.1 Layering and transport

| Layer | Transport | Cite |
|---|---|---|
| Tool `computer_use` (model-facing JSON schema, `additionalProperties:false`) | tool call | `AR/subagents.rs:10775-10818` |
| Permission | requires `FullAccess` **or** host-side `workflow_approved` — *even for observation*; non-director sessions without a desktop grant are restricted to the private display | `AR/subagents.rs:3465-3479`, `AR/computer_use.rs:89-125` |
| Session helper | one child per session; NDJSON: request = the tool arguments (≤128 KiB) + `\n`; response `{"ok":bool,"result"|"error"}` (≤8 MiB). Deadline 45 s for `start_display/launch/stop_display/attach_display` and any private (`display:"private"` or `pd:` window) op, else 15 s. Timeout ⇒ helper killed, all handles invalid ("outcome unknown, observe before retrying"). `launch` exchange is detached from caller cancellation | `AR/computer_use.rs:180-304,508-524` |
| Helper binary | Linux `borg __computer-use-helper` (env `BORG_DISPLAY_BIN` → sibling `borg-display`); macOS Swift helper compiled with `swiftc -O` to `~/.borg/state/computer-use/macos-<sha16>`; Windows `pwsh|powershell -NoProfile -NonInteractive -ExecutionPolicy Bypass -File ~/.borg/state/computer-use/windows-<sha16>.ps1` | `AR/computer_use.rs:369-506` |
| Linux worker | AT-SPI2 a11y + compositor listing/capture + evdev uinput + `wtype`/`xdotool` + private display | `AR/computer_use/linux.rs:1-50,144-261` |
| Private display | `borg-display` headless Smithay Wayland compositor; owner control socket NDJSON | `DS/control.rs`, `DS/compositor.rs` |

### 6.2 Operations (exact)

`op` ∈ `capabilities, list_windows, observe, screenshot, click, set_value, type_text, key, pointer_click, pointer_move, scroll, drag, launch, start_display, stop_display, attach_display` (`AR/computer_use.rs:192-213`).

| Op | Arguments | Semantics | Cite |
|---|---|---|---|
| `capabilities` | — | `{platform:"linux",backend:"AT-SPI2",desktop_available,session_type,operations[],window_backend,capture_scopes[],input_backend,input_coordinate_space,limitations[],private_display}`; input ops listed only when uinput+typing tool present | `AR/computer_use/linux.rs:193-261` |
| `list_windows` | `display?` | desktop: `{windows, window_backend (niri|sway|hyprland|x11|foreign-toplevel), window_backend_error?}`; private: `{windows:[{id:"pd:<n>",…}], display}` | `linux.rs:161-182` |
| `observe` | `window_id`, `max_nodes` 1–1000 (default 300), `since?`, `screenshot?`, `screenshot_scope?` | BFS a11y tree, see §6.3 | `AR/computer_use/linux/a11y.rs:451-531` |
| `screenshot` | `scope: desktop|window`, `window_id?`, `cursor?` (private) | image ≤4 MiB | `linux.rs:25,166-168,183` |
| `click` | `window_id, element_id, observation_id, confirmed?` | AT-SPI action named `click|press|activate`; **no coordinate fallback** | `a11y.rs:581-600` |
| `set_value` | + `text` ≤16 384 chars | AT-SPI text replace; refused on `PasswordText` ("password entry requires a human") | `a11y.rs:601-615` |
| `type_text` | `window_id, text` ≤16 384 | focus window then wtype/xdotool; windows without a11y tree get US-layout virtual-keyboard keycodes | `AR/computer_use/linux/input.rs:936-973` |
| `key` | `keys` (e.g. `ctrl+s`, ≤64 chars), `hold_ms` 0–10 000 (min 20) | press/release | `input.rs:974-991` |
| `pointer_click` | `element_id+observation_id` **or** `x,y` (+`coordinate_space: desktop|window`), `button: left|right|middle`, `count` 1–2 | move, verify origin, click | `input.rs:993-1050` |
| `scroll` | `dx,dy` (|·| ≤ 10 000 px; ≈120 px per notch; +dy = content down) | REL_WHEEL/REL_HWHEEL | `input.rs:1002-1044` |
| `drag` | `from_x,from_y,to_x,to_y` | | `input.rs:994` |
| `pointer_move` | `dx,dy`, `steps` 1–1000, `duration_ms` ≤10 000, `hold_keys` | raw relative motion (games/pointer-lock) | `input.rs:992`, schema `AR/subagents.rs:10800-10802` |
| `start_display` | `width,height` 64–8192, `render_node?` (env `BORG_DISPLAY_RENDER_NODE`) | idempotent; size change requires `stop_display` | `AR/computer_use/linux/private.rs:664-691` |
| `attach_display` | `display_id` (16 hex) | share another session's display (not owner) | `private.rs:377-395,693-703` |
| `stop_display` | — | terminate non-detached apps (3 s), stop compositor if owner → `{running:false,stopped,detached,terminated_pids}` | `private.rs:705-725` |
| `launch` | `argv` (1–256 strings), `env` (may NOT set `DISPLAY, WAYLAND_DISPLAY, WAYLAND_SOCKET, NIRI_SOCKET, SWAYSOCK, HYPRLAND_INSTANCE_SIGNATURE, XAUTHORITY, DESKTOP_STARTUP_ID, XDG_ACTIVATION_TOKEN`), `cwd`, `wait` 0–10 s (default 5), `x11` (xwayland-satellite on `:100..999`), `detached` | starts display on demand; app env scrubbed then `WAYLAND_DISPLAY=borg-private-<id>`, `XDG_SESSION_TYPE=wayland`; log `app-<8hex>.log` | `private.rs:65-76,769-860` |

Common: `display: desktop|private` (anything else is an error); `restore_focus:true` returns focus after injection;
injection refuses if the target did not become focused (`linux.rs:146-154,219`).

### 6.3 Accessibility tree and diff format (Linux)

Node (`a11y.rs:237-271`): `{"id":"<epoch>:<n>","parent":<id|null>,"role":"<AT-SPI role name>","name":"<≤1024 chars>","enabled","focused","showing","bounds"?:{x,y,width,height},"text"? (never for PasswordText),"actions"?:[…]}`.
Element ids are stable per helper epoch and invalid after helper restart (`AR/computer_use.rs:1`, `a11y.rs:222-235`).

Observe result (`a11y.rs:484-531`):
* Full: `{"window_id","observation_id":"<uuid simple>","truncated":bool,"coordinate_space":"…","nodes":[…]}`.
* Diff (`since = <previous observation_id>`; unknown baseline ⇒ error "unknown diff baseline; observe without since"):
  `{"window_id","observation_id","truncated","coordinate_space","changed":[<full node whose JSON differs or is new>],"removed":["<id>",…]}`.
* Compositor-only windows: `nodes` empty, `accessible:false`, `compositor:{…}`, `note`.
* `coordinate_space`: private `pd:` ⇒ window-relative (add window bounds origin); Wayland ⇒ window-relative logical; X11 ⇒ screen logical.
* Every element action requires the **latest** `observation_id` for that window; the observation is consumed *before* the effect (even on failure) (`a11y.rs:533-586`). Effect results include a settled re-observation (two identical trees within 1.5 s) (`a11y.rs:622-660`).
* Host mirror: the runtime caches `{role,name}` per element from `nodes` (replace) / `changed` (upsert) / `removed` (delete) for gating (`AR/computer_use.rs:339-360`).

### 6.4 Private display `pd:` protocol (`borg-display`)

Spawn (`private.rs:284-310`, `DS/compositor.rs:116-156,378-395`):
`borg-display --socket borg-private-<id16> --control $XDG_RUNTIME_DIR/borg-display-<id16>/control --size WxH [--render-node <path>|auto]`
(dir `0700`; default 1920x1080; 64..8192). One readiness line on stdout:
`{"ready":true,"reset_detection","renderer_lost":false,"renderer_error":null,"wayland_display","control","width","height","gl_renderer","render_node","hardware","dmabuf"}`.

Control socket (`DS/control.rs:38-260`): Unix stream, NDJSON, request ≤256 KiB, response `{"ok":true,"result"}|{"ok":false,"error"}`.
**The first connection is the owner; when it closes (or a write fails) the compositor exits** (`:43-117`).

| op | request | result |
|---|---|---|
| `info` | — | `{renderer_lost,reset_detection,renderer_error,width,height,gl_renderer,render_node,hardware,dmabuf,pointer:{x,y},pointer_constraint}` |
| `windows` | — | `{windows:[{id:u64,title,app_id,pid,bounds:{x,y,width,height},focused}]}` (helper exposes them as `pd:<id>`) |
| `focus` / `close` | `window` | `{focused}` / `{closing}` (xdg `close`) |
| `pointer_move` | `x,y` absolute **or** `dx,dy` relative | `{pointer,pointer_constraint}` |
| `button` | `code` (evdev), `pressed` | `{}` |
| `axis` | `dx,dy` notches (|·| ≤ 1000) | `{}` |
| `key` | `code` (evdev), `pressed` | `{}` |
| `type` | `text` (any Unicode) | `{typed:n}` |
| `screenshot` | `path`, `window?`, `cursor?` | image written to `path` |

Input to the private seat exists only through this socket, so it can never reach the user's seat (`DS/control.rs:1-4`).

### 6.5 Consequential-action classification

Current implementation (`AR/computer_use.rs:34-136,306-337`):
* Word list (whole-word, case-insensitive match on the observed element **name**): `send submit post publish share reply tweet buy purchase pay checkout order subscribe donate transfer withdraw delete remove erase discard uninstall format reset wipe empty confirm agree accept apply install sign authorize approve grant allow revoke permission permissions privacy security password passcode pin unlock login logout card cvv iban`.
* `action_is_consequential` covers `click, set_value, pointer_click, type_text`, but `gate_consequential_action` only runs for `click, set_value, pointer_click` and only when `element_id` is present in the host's cached observation; otherwise it passes.
* Bypass = model-supplied `confirmed:true` (a plain boolean). `lane_tools` already treats `confirmed` as an identity/authority field a model must not supply (`AR/lane_tools.rs:25-39`); `workflow_approved` is host state, never a model field (`AR/persistent_runtime.rs:2661-2665`, `CLI/agent_mcp.rs:917-922`).

**Grail 0.4.0 requirement — `HumanConfirmationToken`.** Replace `confirmed:bool` with an unforgeable,
single-use capability minted only by the human-facing UI after the human approves the rendered action:

```move
/// No `copy`, no `drop`, no `store`: it can only be created by the UI module and must be consumed.
struct HumanConfirmationToken {
    session: ID, window_id: vector<u8>, observation_id: vector<u8>,
    element_id: Option<vector<u8>>, op: u8, payload_hash: vector<u8>, // sha256(text|keys|coords)
    expires_ms: u64, nonce: u128,
}
public fun consume(t: HumanConfirmationToken, req: &CuaRequest) { /* exact field equality, not expired, nonce unused */ }
```
Binding rules: (session, window, observation, element, op, payload hash) MUST equal the executed request; nonce
single-use; expiry ≤ 120 s; the observation must still be the latest. Rust shape: non-`Clone`, non-`Deserialize`
struct with a private constructor; the tool argument carries only a handle id that the host resolves.

Classification table (Grail MUST gate every row marked **T**; "name" = consequential word list above):

| Op | Target | Requires token |
|---|---|---|
| `capabilities`, `list_windows`, `observe`, `screenshot` | any | no (still needs Full Access/approval) |
| `click`, `set_value` | element whose name matches | **T** |
| `set_value` | element role `PasswordText` | refused (human only) |
| `pointer_click` | element whose name matches | **T** |
| `pointer_click` | raw `x,y` on desktop (unresolvable target) | **T** if the hit-test element (re-observed at the point) matches, or if the hit-test is impossible on the user desktop (today: not gated — gap) |
| `type_text` | focused element whose name matches, or any field of role `PasswordText` | **T** (today: not gated — gap) |
| `key` | `Enter`/`Return`/`space` while a matching element is focused, or any chord in {`ctrl/cmd+enter`, `ctrl/cmd+s` on a send/publish form} | **T** (today: not gated — gap) |
| `drag` | drop target name matches (e.g. "Trash", "Delete") | **T** (today: not gated — gap) |
| `launch` | private display only | no (does not touch user seat) |
| any op on `pd:` window / `display:"private"` | private display | no |
| `start_display`/`stop_display`/`attach_display` | private | no |
| Non-CUA tools with `confirmed`/`force`/approval semantics (lane submits, deletes) | — | **T** via the same token type (`AR/lane_tools.rs:27-39`) |

---

## 7. Extensions, skills, tools, commands, hooks, workflows

Parser: `borg-cli/src/extensions.rs` (`EX`). API registry: `AR/extension_api.rs`. Skills: `AR/native_context.rs`.

### 7.1 Discovery

| Item | Value | Cite |
|---|---|---|
| Project packages | `<cwd>/.borg/extensions/` | `EX:494-512` |
| User packages | `${XDG_CONFIG_HOME:-$HOME/.config}/borg/extensions/` (fallback: platform config dir) | `EX:2221-2239` |
| State files | project `<cwd>/.borg/blu.toml`, user `<config>/borg/blu.toml` | `EX:503-508` |
| Manifest names | a top-level `*.toml` file in the extensions dir, **or** a subdirectory containing `blu.toml` (preferred) or `extension.toml`; entries sorted by file name | `EX:26,1687-1712` |
| Reload | catalog `revision` = sha256 over capabilities/config, both state files, dir signatures, every manifest and package tree, and the `blu.reload` signal file next to the extensions dir; any change ⇒ live reload | `EX:527-627,663-668` |
| Precedence | project before user; duplicate `id` ⇒ later one shadowed (warning) | `EX:629-646` |
| Activation | dependency-first `load_order`; invalid packages become diagnostics, never block startup | `EX:44-53,648-669` |

Note: the user's brief says `extension.toml`; the code accepts it, but every shipped package uses **`blu.toml`**
(`.borg/extensions/{native,self-audit,surf-lab}/blu.toml`). Grail MUST accept both, `blu.toml` first.

### 7.2 Manifest schema (TOML, `deny_unknown_fields` everywhere) — `EX:279-442`

```toml
manifest_version = 1                 # REQUIRED, must equal 1 (EX:23,681-686)
id = "native"                        # REQUIRED, [A-Za-z0-9_-]{1,64} (EX:2254-2260)
version = "0.2.0"                    # REQUIRED, semver
name = "…"                           # optional
description = "…"                    # optional
enabled = true                       # default true; state file overrides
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
[api.editor]                         # partial editor.toml tree (unknown keys rejected)
[api.keybindings]                    # action = ["chord", …]
[api.aliases]                        # alias = "/slash-command"
[api.transforms.<name>]              # append_system_prompt (≤16 KiB), append_context (≤16 KiB), scope
[api.hooks.<name>]                   # event, workflow, effect (default "idempotent"), scope (default "project")
[api.tools.<name>]                   # workflow, description (1..4 KiB), input_schema (TOML table; default {type="object"}), effect, scope
[api.commands.<name>]                # workflow, description (1..4 KiB), effect, scope
```

Templates (`EX:1408-1474`): only `${extension_dir}`, `${config.<declared key>}`, `${env.<NAME>}` in MCP
`command/args/env` and workflow `command/args`; anything else is an error; NUL forbidden.

Access policy (`EX:767-800,875-962`): `sandboxed` packages may not declare `[mcp]` and may only use `blu`
workflows; project packages are capped by `[extensions].project_access` (raised to trusted iff
`allow_project_mcp`); user packages by `default_access`; `native` additionally needs
`[extensions].native_access = "allow"` (`prompt` ⇒ inactive "awaits approval", `deny` ⇒ inactive).

Native ABI (`EX:1190-1335`): sha256 of the library must match (pinned; changed bytes require restart).
ABI 1: `int32 borg_extension_init(uint32 abi=1)`; ABI 2: `int32 borg_extension_init_v2(const NativeHostV2*, void** handle)`
with `NativeHostV2 {u32 abi_version=2; usize struct_size; const char* extension_id; const char* config_json; void (*log)(u32,const char*); int32 (*emit_event)(const char* json)}`, optional `void borg_extension_shutdown_v2(void*)`; status 0 = ok.

State file (`EX:444-466`): `state_version = 1`; `[extensions.<id>] enabled = bool, config = {…}`; `[sources.<id>] kind, location, revision?`.

### 7.3 Wire names and runtime contract (`AR/extension_api.rs`)

| Kind | Wire/user name | Cite |
|---|---|---|
| MCP server | `<ext id>__<server name>` (tools then `mcp__<id>__<server>__<tool>`) | `EX:851-857`, `PS/mcp.rs:52-65` |
| Tool | `ext__<id>__<tool>`; spec `{"name","description":"<desc> (durable extension workflow <id>:<workflow>)","inputSchema"}` | `EX:166`, `AR/extension_api.rs:217-231` |
| Command | model wire `extcmd__<id>__<cmd>` (input `{type:object}`); user `/ext:<id>:<cmd>` | `:237-276` |
| Transform | appended to system prompt as `\n\n[Extension transform <id>:<name>]\n<text>` and context as `\n\n[Extension context <id>:<name>]\n<text>` | `:187-215` |
| Effect class | `pure` \| `idempotent` \| `at_most_once`/`at-most-once` | `:38-44,305-312` |
| Scope | `session` \| `project` \| `user` | `:30-36` |
| Limits | ≤256 registrations; names `[A-Za-z0-9_.:-]{1,128}`; unique tool wire names; hook args ≤64 KiB (else `{truncated,bytes,limit}`) | `:13-18,98-185,279-303` |

Hook events (`AR/extension_api.rs:20-28`) and payloads:

| Event | Payload | Failure semantics | Cite |
|---|---|---|---|
| `turn_started` | `{event,session_id,message_id,context_generation,provider,model,prompt_delta(≤16 384 chars),attachments}` | aborts the turn | `AR/agent.rs:818-832` |
| `turn_completed` | `{event,session_id,message_id,context_generation,provider,model,result:{provider_session_id,final_text(≤16 384)}|{error}}` | | `AR/agent.rs:862-879` |
| `tool_execute_before` / `command_execute_before` | `{event,session_id,call_id,tool|command,arguments}` | error **blocks the call** | `AR/subagents.rs:2992-3006` |
| `tool_execute_after` / `command_execute_after` | + `result` or `error` | logged only | `AR/subagents.rs:3016-3042` |
| `before_compaction` | `{event,…}` | | `AR/session.rs:2752-2780` |

Each hook runs its workflow with deterministic id `uuidv5(invocation_id, "extension-hook:<event>:<ext>:<hook>")` — replay-safe (`AR/subagents.rs:3046-3088`).

"Daemons": the only long-lived extension processes today are `[mcp.<name>]` stdio servers (spawned with the
agent turn; for Gemini only `borg_agent` is passed through ACP) and in-process `native` libraries. There is no
separate daemon hook; Grail SHOULD model daemons as MCP servers with an explicit lifecycle rather than adding a
new primitive.

Plugin state (`AR/plugin_store.rs:1-40`): host-owned KV + artifact receipts (Postgres), scope `session|project`, key ≤256 B, value ≤512 KiB, batch ≤64, artifact ≤64 MiB, sha256-addressed; plugin code never gets a DB handle.

### 7.4 Skills (`SKILL.md`) — `AR/native_context.rs`

* Roots, in order: `~/.agents/skills`, `~/.borg/skills`, `~/.codex/skills`, `$CODEX_HOME/skills`; then for every dir from the git root (first ancestor with `.git`, ≤32 levels) down to cwd: `<dir>/.agents/skills`, `<dir>/.borg/skills`; later roots override earlier ones by name (`:72-76,255-281`).
* Skill = `<root>/<dir>/SKILL.md` (≤512 KiB). Front-matter between leading `---` lines: `name:` and `description:` (quotes trimmed); fallback name = directory name, description = "Reusable agent workflow" (`:283-351`).
* Max 128 skills; active extension skills (from `skill_roots`) are reserved room first and must stay inside their canonical root (`:86-114,304-309`).
* Prompt: catalog `- <name>: <description>` + instruction to call `read_skill` (tool enum = skill names; root re-verified on read) (`:121-160`). Extension skills are additionally listed with absolute `SKILL.md` paths (`:195-215`).
* Guidance files `AGENTS.md`/`CLAUDE.md`: user `~/.borg` first, then project chain; total ≤512 KiB (`:43-71`).

### 7.5 `borg capture` as a first-party extension

Today `borg capture` is a CLI subcommand (`CLI/cli.rs:168-169`, `CLI/capture.rs`, 3 024 LOC), not a package. Its
integration surface is already extension-shaped:
* Delivery: `HostCommand::Prompt{session_id, message_id, text, attachments:[abs paths], output_schema:None, delivery: steer|queue}` over the target session's local control socket (`CLI/capture.rs:1106-1120`).
* Context: optional `<workspace>/.borg/capture-context.json` (≤32 KiB, freshness-bounded) and a context command (≤16 KiB output, 2 s timeout) (`CLI/capture.rs:36-42,581-608`).
* Own runtime dir/socket `${XDG_RUNTIME_DIR|cache|tmp}/borg/capture/control.sock`; subcommands `stop|cancel|status|doctor` (`:127-136,1204-1212`).

Grail packaging (proposal): ship `extensions/capture/blu.toml` with `runtime_access = "trusted"`,
`[api.commands.capture]` (+`stop`,`cancel`,`status`,`doctor`) bound to a `python`/native workflow that execs
`borg capture …`, and `[api.transforms.capture]` describing how attached frames/transcripts arrive. Delivery MUST
keep using the host `Prompt` command (journaled, steer/queue), not a new side channel.

---

## 8. Implementation checklist for Grail 0.4.0 workers

1. Credential readers for §0 exactly; never write to a store Borg does not own except via the locked refresh path (Claude dir-locks, ChatGPT `.borg-lock`).
2. Claude: §1.3 refresh CAS + §1.4 headers + billing block + `cch` stamping over raw bytes; one 401 retry; no API-key fallback.
3. ChatGPT: §2.2 refresh (60 s skew), §2.4 headers incl. `x-codex-turn-state` echo and `session-id` = prompt cache key; store `output` items verbatim for replay.
4. Streaming: implement the three assemblers in §1.6, §2.5, §3.3 as pure state machines; treat their termination rules as the completeness contract.
5. One ACP adapter per §4.4; `borg __agent-mcp` per §4.3 (both MCP protocol versions).
6. Search: §5.3 chain semantics byte-for-byte, including keyless-only-when-no-keys.
7. CUA: keep NDJSON helper + `pd:` socket protocol; replace `confirmed:bool` with `HumanConfirmationToken` and close the four gaps in §6.5.
8. Extensions: accept the §7.2 schema unchanged (`deny_unknown_fields`), wire names §7.3, skills §7.4.

## 9. Known gaps / risks found while extracting

* CUA gate is name-based and skips `type_text`, `key`, `drag`, coordinate `pointer_click` and elements absent from the host cache (`AR/computer_use.rs:306-337`).
* Claude wire identity is pinned to Claude Code 2.1.296 (`PP/claude_subscription_protocol.rs:46`) while usage calls claim 2.1.332 (`PS/claude_subscription.rs:35`); bumping either changes billing attribution — treat as one versioned constant set.
* `PP/claude_subscription_transport.rs:1-2` says "Staged until … integrated", but it is live: `PP/claude_native_client.rs:252-279` sends every subscription turn through `transport::prepare` + `transport::send`. The comment is stale; port the transport as the live path.
* Only Antigravity speaks ACP; "one adapter replaces all CLI shims" holds only for CLIs with an ACP mode (§4.1).
