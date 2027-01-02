# Model fallback chains

A session can run on an ordered chain of models. Borg first retries transient
provider failures on the same model: a dropped or truncated stream, a malformed
response, overload or a short rate limit re-opens the step with backoff
(honouring `Retry-After`, up to 6 times), and a context-length error compacts
the conversation once and retries. When the model it is on reaches a usage
limit (a 5-hour window, a weekly cap or a billing limit), cannot be reached
(missing or rejected credentials) or keeps failing after those retries, Borg
switches to the next model in the chain the turn has not tried yet and
continues the same turn at once. The session stays on that model until you
change it. Only when no route in the chain is left does the turn fail.

```toml
[models]
fallback = ["claude-opus-5-6@max", "gpt-6.2-sol@xhigh", "opencode-go/deepseek-v4.1-flash"]
```

An OpenAI `cyber_policy` refusal ends the attempt. It is not a temporary outage:
Borg does not retry it or forward the prompt to another route.

Before choosing a fallback, the daemon re-reads the route list and named chains
from the configured user and project files. An edit applies to an existing session
without resetting the current model or retrying routes already used this turn.
An invalid file does not authorize use of a previously saved route.

A new session started without `--provider` or `--model` begins on the model the
last interactive session used, or on the first route when there is none,
provided its subscription is signed in (or the route allows API billing);
resumed sessions keep their recorded model.

## Routes

Each entry is a route: `model`, `model@effort`, `provider/model@effort` or
`provider@effort`.

- `claude-opus-5-6@max` runs Claude (subscription) at `max` effort.
- `gpt-6.2-sol@xhigh` runs Codex at `xhigh` effort.
- `opencode-go/deepseek-v4.1-flash` runs OpenCode Go's DeepSeek model.
- `anthropic/claude-opus-5-6` names the Anthropic API lane explicitly, which is
  a different route from the Claude subscription even for the same model.

## Composing chains

Named chains live under `[models.chains]` and are included with
`chain:<name>`, anywhere in `fallback` or in another chain. Includes may nest;
a chain that includes itself is rejected when the config loads, and a route
listed twice keeps its first position.

```toml
[models]
fallback = ["claude-opus-5-6@max", "chain:subscriptions", "chain:cheap"]

[models.chains]
subscriptions = ["gpt-6.2-sol@xhigh"]
cheap = ["opencode-go/deepseek-v4.1-flash"]
```

## Billing

A route never spends pay-as-you-go API credit unless it says so. When the host
reports that a provider is only reachable with an API key, a plain route on it
is skipped. Opt a route in with a table entry:

```toml
[models.chains]
paid = [{ route = "anthropic/claude-opus-5-6@high", allow_api_billing = true }]
```

## What you see

Each retry and each switch is shown as a notice ("… retrying in 4s", "… failed
(…); continuing this turn on …"), and the model shown in the status row
follows the session. A configured ACP route (such as Gemini/Antigravity) can
also take over. Borg starts a fresh ACP session and replays the conversation
history it maintains.

Ordinary subagents use the same fallback chain. The parent gets a message
when a child switches. Selecting a model and effort for a worker, even with
`configure_agent`, sets its current route; it does not disable fallback.
Interrupt the worker before changing it if you want to inspect the new
settings without starting another turn. If only one model is acceptable,
remove other fallback routes in Settings → Models before resuming. This
changes the shared configuration, not just that worker.
