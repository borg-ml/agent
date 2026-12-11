# Blu extensions

For the user-facing settings and extension access-policy guide, start with
[`customization.md`](customization.md).

Blu is Borg's extension package system. It combines the discoverability
of an agent extension manager with a deliberately small, auditable execution
surface.

## Package layout

```text
.borg/extensions/docs/
├── blu.toml
└── skills/
    └── docs/
        └── SKILL.md
```

User packages use `$XDG_CONFIG_HOME/borg/extensions/<id>/`. The manifest is
`blu.toml` (or `extension.toml`). A package can also contain workflow
entrypoints and the files they use. Every declared skill root and workflow
entrypoint must be a relative path inside the package.

`manifest_version = 1` accepts:

- package id, display name, description, semantic version, and `enabled`;
- a semantic-version Borg requirement;
- effective capability requirements;
- semantic-version dependencies on other Blu packages;
- one or more skill roots;
- typed string, integer, float, boolean, and array settings, optionally
  marked `secret` or `required`;
- namespaced stdio MCP servers with per-server tool allowlists;
- executable workflows declared with [workflows.<name>] and an in-package
  relative entrypoint;
- versioned declarative API registrations;
- `${config.name}`, `${env.NAME}`, and `${extension_dir}` templates; and
- `sandboxed`, `trusted`, and `native` access modes.

Any other key makes the manifest invalid. borgd currently applies the package
metadata, activation requirements, skill roots, workflows, and `[api.tools]`.
Dependencies, settings, MCP servers, and the other `[api.*]` tables are
validated but have no effect, and `${extension_dir}` is the only template
that is substituted.

See [`configs/extension.example.toml`](../configs/extension.example.toml).

## Runtime access

Packages declare `runtime_access = "sandboxed" | "trusted" | "native"`
(default `trusted`). Sandboxed packages cannot declare MCP servers or
non-Blu workflows. borgd activates sandboxed and trusted packages from both the
project and the user directory; the `[extensions]` table of `agent.toml` has no
access settings for packages.

Native packages also declare `[native]` with `library`, `sha256`, and
`abi_version` (1 or 2). borgd validates these fields but always denies native
access: the package is listed as inactive ("requested access exceeds user
policy") and its library is never loaded.

## Lifecycle

```text
scan → parse → validate → activate → rebuild tool list and skill catalog
```

borgd scans `<workspace>/.borg/extensions`, then
`$XDG_CONFIG_HOME/borg/extensions`, when it starts and whenever the
`reload_extensions` tool (or the `extensions.reload` client request) runs.
There is no file watcher. A package is inactive when its skill roots are
missing, a workflow entrypoint is unreadable or too large, it is disabled, its
`borg_version` does not match, a `required_capabilities` entry is not enabled
in `[capabilities]`, or it requests native access. Invalid and inactive
packages stay listed with the reason.

A rescan replaces the registered extension tools and the skill catalog in the
prompt prefix for every session. Skills from active packages' roots are added
after the user and workspace skill roots; a later skill with the same name
replaces an earlier one.

## Extension API v1

An extension can expose declarative registrations alongside its workflows:

```toml
[api]
version = 1

[api.keybindings]
send = ["ctrl+enter"]

[api.aliases]
ship = "/fast on"

[api.transforms.concise]
append_system_prompt = "Prefer concise release notes."
append_context = "Keep the release checklist in view."

[api.hooks.after_turn]
event = "turn_completed"
workflow = "review"
effect = "idempotent"

[api.tools.review]
workflow = "review"
description = "Run the durable review workflow"
input_schema = { type = "object" }
effect = "at_most_once"

[api.commands.review]
workflow = "review"
description = "Run the durable review command"
```

Each `[api.tools.<name>]` entry of an active package is registered as
`ext__<extension-id>__<name>` with its description and `input_schema` (default
`{ type = "object" }`). Its `effect` selects the approval class: `pure` is
gated like a read-only tool, `idempotent` (the default) like a workspace write,
and `at_most_once` like process execution.

borgd validates keybindings, aliases (which must target slash commands),
transforms, hooks, and commands, but nothing applies them: they do not change
the TUI, the prompt, or the slash commands. The accepted hook events are
`turn_started`, `turn_completed`, `tool_execute_before`, `tool_execute_after`,
`command_execute_before`, `command_execute_after`, and `before_compaction`.

## Inspecting extensions

There is no `borg extensions` command. Inside a running Borg TUI,
`/extensions` lists each package with its tool count or inactivity reason,
plus the number of skills. The `list_extensions` tool returns the same catalog
with versions, scope, directories, tools, and skills; `reload_extensions`
rescans packages and skills first.

## Workflow runtimes

A workflow selects its runtime with `runtime` (default `blu`). The entrypoint
must match it: `.blu`, `.lua`, or `.luau` for Blu, `.py` for Python and
IPython, `.js` for JavaScript, and `.ts` for TypeScript.

```toml
[workflows.analysis]
runtime = "ipython" # blu | python | ipython | javascript | typescript
entrypoint = "workflows/analysis.py"
description = "Use the project's Python environment for analysis"
command = "ipython" # optional executable override
args = ["--no-banner"] # optional arguments before the entrypoint
```

The default executable profiles are `python3` for Python, `ipython` for IPython,
and `bun` for both JavaScript and TypeScript. `command = "node"` is an explicit
JavaScript override when a project needs Node. Set `command` when a project
uses a virtual environment, Deno, a package-manager shim, or another runtime
installation.

Calling an extension tool runs `<command> <args...> <entrypoint>` in the
session's working directory with a 600-second timeout; `${extension_dir}` in
`command` and `args` becomes the package directory. The process inherits
borgd's environment plus `BORG_TOOL_NAME`, `BORG_TOOL_ARGS` (the call arguments
as JSON), `BORG_EXTENSION_ID`, `BORG_EXTENSION_DIR`, `BORG_SESSION_ID`, and
`BORG_WORKDIR`. Its bounded stdout is the tool result (parsed as JSON when
possible); a non-zero exit returns an error with stderr. A worker process is
**not a sandbox**: Python and JavaScript code runs with the permissions of the
user and must be treated as trusted.

borgd has no embedded Blu engine. A tool backed by a Blu workflow is
registered, but calling it fails with "Blu workflows run in the Borg agent
runtime, not borgd".

## Precedence

Project packages take precedence over user packages with the same id. The
shadowed package is listed as inactive ("shadowed by <dir>"). Dependencies are
not resolved or used for load order.

## Trust and safety

Blu extension packages never run package install hooks, update hooks, or
activation scripts. borgd does not start extension MCP servers. The user's
opt-in

```toml
[extensions]
allow_project_mcp = true
```

applies only to the project's own MCP configuration (the project overlay's
`[mcp.*]` tables and `<workspace>/.borg/mcp.json`), not to packages.

Workflow commands are argv lists, not shell snippets. Workflow source is
bounded to 256 KiB and must remain inside its package.

## Persistent code-mode runtime

Borg's native harness runs all model tools in code mode through `runtime_exec`,
a persistent Python (default) or Bun JavaScript/TypeScript worker with the
preloaded `borg` SDK (`read`, `edit`, `write`, `search`, `list`/`ls`,
`exec`/`sh`, `image`, `tools`, `batch`, `aio`, `mcp`, `rlm`, `cua`,
and every host capability as `borg.<name>(**kwargs)`). Active extension tools
are capabilities too, called as `borg.ext__<extension-id>__<tool>(...)`.

The Python worker is a session-scoped plain CPython process started lazily
with `python3 -B python/borg_worker.py`, so variables, imports, helper
functions, and parsed data survive multiple calls and turns.

The worker intentionally has no `ipykernel` dependency. It supports a
normal persistent Python namespace, final-expression values, top-level await,
captured stdout/stderr, and the `borg` host bridge. It is not an IPython
kernel: IPython magics, rich display protocols, kernel extensions, and
notebook-style comms are not supported. `runtime = "javascript"` or
`runtime = "typescript"` selects a persistent Bun worker
(`python/borg_worker_bun.js`) with the same host bridge. The selected
environment determines which packages are importable; Borg does not install
Python or Bun dependencies.

`await borg.rlm("subtask")` admits a child agent and returns a handle
immediately; the handle can refresh status, send a follow-up, interrupt, or
wait. Child results remain explicit agent events rather than being silently
injected into the parent namespace. `borg.mcp_tools()` lists the tools of the
configured MCP servers, and `borg.mcp(name, arguments)` calls one by its
`mcp__<server>__<tool>` name.

`python/borg_sdk.py` and the Bun worker also define `borg.history`,
`borg.history_index`, `borg.storage`, `borg.harness`, and retrieval-adapter
helpers, but borgd serves none of their operations, so they fail with
"... is not available".

The lifecycle is:

```text
runtime_exec call
        ↓ lazy worker start
execute ↔ Borg host-call bridge ↔ filesystem/process/Borg tools
        ↓ next call / next turn
same in-memory namespace
        ↓ timeout, cancellation, or crash
worker is killed; the next call starts a new worker and reports
`namespace_reset: true`
        ↓ optional explicit restore
`state = borg.restore("checkpoint-key")` returns the saved JSON state
```

The worker is trusted user-authority execution, not a sandbox: it inherits
borgd's environment and the user's operating-system permissions. Borg does not
replay code after a worker restart. A skill that wants recovery should call
`borg.checkpoint("name", {"parameters": ..., "cursor": ...})` at a safe
boundary; borgd keeps that JSON state in memory for the session's worker, so
`borg.restore("name")` still returns it after the worker restarts. Checkpoints
are not written to the session store, do not survive a borgd restart, and are
never applied to the namespace automatically.
