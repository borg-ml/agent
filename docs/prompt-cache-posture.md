# Prompt cache posture

Borg keeps stable request prefixes and preserves provider-native continuation
state without delegating context policy to an upstream agent loop.

## What each route sends

| Route | Vendor mechanism | Borg wiring |
| --- | --- | --- |
| Anthropic API | Explicit `cache_control` breakpoints, at most four per request | One on the system block, one on the last tool definition, and one on the newest text so the marker advances with the conversation |
| Codex (ChatGPT subscription, Responses API) | Implicit prefix cache, keyed by `prompt_cache_key`, with turn-scoped sticky routing | Stable per-session key, deterministic `instructions`, `store: false`, reasoning items replayed, and the `x-codex-turn-state` token from a turn's first response replayed on the rest of that turn |
| OpenAI-compatible family: Go gateway, Kimi, GLM, Qwen, OpenRouter, configured endpoints | Implicit prefix cache, keyed by `prompt_cache_key` for vendors that honour it | Same stable key; some profiles also send the session id |
| Claude subscription (native HTTP/SSE) | Explicit Messages cache breakpoints with one-hour retention; the native transport supplies subscription authentication and required request attribution | Borg constructs stable instructions, sorted tools, breakpoint placement, lossless native history and thinking settings. Restart replays Borg's journal without a provider-owned session |

## Automatic warming

`[warming] mode` selects `off`, `streaming`, or `idle` (the default);
`BORG_CACHE_WARMING` overrides it. Refreshes replay the last request without
adding messages or executing generated tool calls. They stop on cancellation,
route/context changes, errors, or fixed one-hour active / thirty-minute idle
horizons. A refresh does not extend those horizons.

Claude subscription refreshes use the same pinned account, credential directory,
and native transport as real turns, with a one-token output cap and the original
one-hour cache markers. Adaptive thinking settings remain unchanged; budget-based
thinking is rejected before inference because reducing its output budget cannot
faithfully preserve the cached request. Subscription warming consumes quota, not
API billing: decision events label catalog-price comparisons as API-equivalent
estimates, and usage retains its subscription cost basis.

Codex's logged-in subscription cache has indefinite server-side retention,
[announced on October 20, 2026](https://x.com/thsottiaux/status/2112712984644784534).
No client-side `infinite` retention parameter is needed: upstream Codex's
[Responses request schema](https://github.com/openai/codex/blob/f3a9054/codex-rs/codex-api/src/common.rs)
still uses `prompt_cache_key`, without a retention override. Borg preserves that
stable key and native replay across resumes. It explicitly disables subscription
keepalives and expiry-triggered idle compaction rather than treating an
indefinite lifetime as a finite timer. Context-limit and manual compaction still
work normally; changing the prefix can still prevent reuse.

This is distinct from OpenAI API-key cache retention and its separately priced
options. Borg does not request the API's extended-retention tier, claim infinite
retention for API keys, or switch billing routes. Actual cache hits remain
provider-reported usage; a short continuation test cannot prove indefinite
server-side retention.

## Invariants

- **Append-only during ordinary continuation.** Runtime context that varies between turns
  (skills and MCP availability, harness state, provider usage status) trails the
  prompt. It is durable conversation content, replayed
  where it was sent, so turn N+1's request extends turn N's byte for byte. Each
  slot is appended again only when its text changes, as Codex does with its
  reference context item.
- **A cache key that does not rotate.** The `prompt_cache_key` (`borg-<session>`)
  deliberately ignores context generation, system prompt and tools. A key that changed when
  the prefix changed would defeat the affinity it exists to provide.
- **One request shape per turn.** Every request a native turn sends, compaction
  included, is built from one template: system prompt, tools, cache key, session
  identity and turn routing. Background compaction (on by default via
  `[compaction] background = true` at `background_threshold_percent = 80`) prepares
  the checkpoint asynchronously against that same cached prefix once an active
  turn reaches 80% of its compaction limit, swaps it in instantaneously when
  compaction is due or `/compact` runs while keeping post-cut messages verbatim,
  and promotes an in-flight prepare rather than starting a second pass. Compaction
  falls back to the bounded text fold only after a length refusal, when the history
  leaves no room for the checkpoint, or when the reply is unusable.
- **Deterministic separators.** Audited across every adapter: the only
  whitespace introduced on the request path is constant (a double newline
  between hoisted system parts and between instruction blocks). No timestamp,
  counter or randomness reaches the prompt. Tool definitions are sorted before
  the request.
- **Micro-compaction trades cache reuse for space.** It replaces old tool
  outputs in the model-visible history before resorting to a summary. The
  unchanged prefix can still hit, but a provider cannot reuse cached tokens
  from the first changed output onward on the first replay of the shorter
  request. A stable cache key does not prevent this. Cleared call IDs are
  journaled and the original transcript remains available. Restoring a snapshot
  under a different system/tool prefix still preserves its message history.

## Usage and verification

`input_tokens` is uncached input, excluding cache writes. Cache reads and writes
are separate counters; `total_tokens` includes all input categories plus output.
Reasoning is a subset of output. These are processed tokens, not measured
subscription-allowance debits or dollar savings.

Interrupted streams can have partial usage; absent counters are unknown, not
zero.

Warm-cache checks must match the model, account, instructions, tools and workload.
Byte-stable replay is necessary but does not guarantee a service-side hit.
Restart, fork, effort changes, long contexts and expiry need separate checks;
a bounded successful continuation does not establish general provider parity.
Codex uses full-history HTTP replay rather than incremental WebSockets.

Never invent an expiry timer or switch to API
credentials to warm a subscription request.

## Context left in the terminal

Click **context left** or type `/context`. The percentage uses the space left
before foreground compaction, not the advertised window. Borg subtracts the
output reserve first, then counts the greater of reported and projected usage.
Background preparation at 80% used means **20% left**. It does not replace the
history then. Idle policy and `/compact` can still compact earlier.

Window choices apply to the exact provider/model. On a Codex subscription,
**Maximum** opts in to the larger catalog window where offered. **Default**
removes the override. Neither choice changes billing routes. A longer history
can consume more tokens. If an older cache lacks the maximum, run `/model refresh`,
close the model list and reopen `/context` with an updated CLI and daemon.

Background timing applies globally. Choosing a percentage doesn't turn on a
disabled background worker or override provider-managed compaction.
