# Scout subagents

`scout(task_name, message)` is a first-class Borg tool for bounded exploration.
It starts a fresh child and returns its identity immediately. Use `wait_agent`
and messaging to collect findings, or `inspect_agent` for an explicit bounded
inspection. The scout owns its context window: its transcript and tool results
are not dumped into the calling model's context. It is instructed to report
concise findings with paths and evidence, not edit files or delegate further;
this is a task brief, not a read-only security sandbox.

## Route confirmation

By default a scout uses the parent's provider, model, current reasoning effort
and speed. There is no built-in list of alternative scout models. To always
use the parent for one call, pass `confirm_route="parent"`.

An optional `[scout]` section in `agent.toml` proposes a route. For example:

```toml
[scout]
model = "claude-haiku-5-5@xhigh"
fallback = ["gpt-6-luna@xhigh"]
```

Borg checks `model` and then `fallback` in order. If no route is usable, it
uses the parent. An omitted effort inherits the parent's effort, adjusted to
what the selected model supports. If the selected provider, model or effort
differs, **no child is created**. The error shows both routes and two options:

- Retry with `confirm_route="parent"` to keep the parent's settings.
- Only after the human approves the exact alternative, retry with the value
  shown in the error, for example `confirm_route="claude/claude-haiku-5-5@xhigh"`.
  A different selection on retry requires a new confirmation.

Confirmation applies to one call and never edits settings. The result reports
provider, model, effort and speed. The fallback list is for selection before
launch; automatic turn recovery cannot switch a scout to another model.
