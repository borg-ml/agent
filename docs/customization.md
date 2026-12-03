# Customizing Borg Agent

Borg has three customization layers:

1. The agent interface preference file (`editor.toml`) controls shared language,
   terminal presentation, and interaction behavior.
2. `agent.toml` controls capabilities, keybindings, aliases, providers, and extension policy.
3. Blu packages add skills, commands, tools, hooks, workflows, or native code.

The default user configuration directory is `$XDG_CONFIG_HOME/borg`, or
`~/.config/borg` when `XDG_CONFIG_HOME` is unset. Start from
[`configs/editor.example.toml`](../configs/editor.example.toml) and
[`configs/agent.example.toml`](../configs/agent.example.toml). An explicit
`borg agent --config PATH` replaces the default agent configuration path.

## Personal agent instructions

Set `prompt.append` in `agent.toml` to add instructions to Borg's coding system
prompt without replacing its core instructions:

```toml
[prompt]
append = "If a Borg harness issue arises during a task, inspect ~/agent and fix it."
```

The instruction applies to local turns, including turns started by an enrolled
host on this machine, after the session/host executor is restarted with the new
settings. It is limited to 16 KiB. Changing this setting does not rewrite the
prompt of a running session.

## Project guidance and compaction

Borg loads applicable ancestor `AGENTS.md` and `CLAUDE.md` files. Identical
contents in both files in one directory are included once. Nested guidance
reached during tool work is re-read and restated on each request, bounded to
256 KiB with an omission notice; it is not just a one-time tool-result hint.
After mid-turn compaction Borg restates instruction slots and the current plan.
An unfinished session goal is included on every turn, including ordinary user
turns, and survives compaction through the harness context slot.

## Shell language diagnostics

Borg already routes shell files to `bash-language-server start`. Install the
language server and ShellCheck on the host where Borg runs, with their binaries
on `PATH` (for example, `bun add --global bash-language-server shellcheck`).
Borg starts the server lazily when a shell file is used with its LSP tools;
no agent configuration or restart is needed. ShellCheck supplies shell diagnostics
through `lsp_diagnostics` and `lsp_workspace_diagnostics`.

## Agent shell

Agent shell commands run under one interpreter, resolved once when a session
starts: `shell.command` in `agent.toml`, else `BORG_AGENT_SHELL`, else bash when
it is installed, else `/bin/sh` (PowerShell, then `ComSpec`, on Windows). Borg
does not consult `SHELL`: that variable describes how you talk to your terminal,
and on a fish host it made every agent command a fish command, where
`VAR=value`, heredocs, `$( )` in command position, and `<`/`>` are a different
language the model never chose. Set `shell.command` (`command = "fish"`) to pin a
specific interpreter; an explicit choice is honored, and a configured shell that
is not installed is refused when the configuration loads instead of being
quietly replaced. Each shell family is invoked in its own form (`-c` for the
`sh` family, `-NoProfile -Command` for PowerShell, `/D /S /C` for `cmd`).

A running session keeps the shell it started with; a change applies to the next
session. Only the environment carries over to the agent's shell: functions and
aliases you define interactively in your own shell do not exist there, which is
why they are interactive conveniences rather than configuration. Select that
shell explicitly if you want them.

## Commits and agent identity

By default Borg overrides nothing. The commands a session runs inherit Borg's
environment, so `git commit` resolves the identity from your own git
configuration, exactly as it does in an ordinary shell. When no identity can be
resolved, git fails with its own message: Borg does not invent one, because a
commit attributed to a name nobody chose is worse than a commit that fails.

`git.identity` is the one opt-in for marking automation on purpose:

```toml
[git]
identity = "Borg Agent <agent@borg.local>"
```

It is applied to the commands a session spawns, as both author and committer.
Nothing else changes: Borg writes no git configuration file, and an unset
setting is the same as never having configured one.

## Interactive agent settings

Click **Settings** in the top-right corner of the start screen, or run
`/settings`, to open the settings screen. It groups every setting below into
Agent, Helper models, Providers, Transcript, Names & colours, Appearance,
Notifications and System. Click an option or use
←/→ to change it, Tab to move between sections, and type to search; Esc closes
it. Changes apply at once and are persisted to `editor.toml`.

| Setting | Command | Configuration |
| --- | --- | --- |
| Commit message model | Settings → Helper models | `interaction.commit_message_model = "gpt-6-luna@low"` |
| Thread title model | Settings → Helper models | `interaction.title_model = "gpt-6-luna@low"` |
| Thread titles | Settings → Helper models | `interaction.thread_titles = "off"`, `"same_provider"` (default), or `"all_providers"` |
| Shortcut numbers | Settings → Appearance | `interaction.key_hints = true` or `false` |
| Horizontal margin | Settings → Appearance | `layout.horizontal_margin = 0..40` |
| Composer maximum height | Settings → Appearance | `layout.composer_max_height = 3..30` |
| Status footer | Settings → Appearance | `layout.show_footer = true` or `false` |
| Recent directories | Settings → Appearance | `layout.recent_directory_limit = 0..20` (default 5) |
| Dictation model and accelerator | Settings → System → Dictation | `presentation.dictation_model`, `presentation.dictation_accelerator` |
| Interface language | `/ui-language` | `presentation.ui_language = "auto"`, `"en"`, `"zh-Hans"`, `"es"`, or `"ru"` |
| Active-turn messages | `/followups` | `interaction.active_messages = "steer"` or `"queue"` |
| Keep machine awake | `/sleep lid`, `/sleep idle`, `/sleep off` | `interaction.prevent_sleep = true` or `false`; `interaction.prevent_lid_sleep = true` (default) also blocks lid-close sleep — on macOS this needs a one-time admin approval (Touch ID or password), tracked in `interaction.lid_sleep_setup = "ask"`, `"authorized"`, or `"declined"` |
| Desktop completion notification | `/notifications` | `interaction.completion_notifications = "off"`, `"unfocused"`, or `"always"` |
| Completion sound | `/sound` | `interaction.completion_sound = "off"`, `"unfocused"`, or `"always"` |
| Refresh rate | `/refresh` | `presentation.refresh_rate_fps = 15..240` |
| Streaming refresh rate | `/refresh streaming` | `presentation.streaming_refresh_rate_fps = 15..240` (default 120) |
| Edit diff display | `/expand-edits` | `presentation.diff_expansion = "expanded"`, `"collapsed"`, or `"until_next_action"` |
| Expand tool details | `/expand-tools` | `presentation.auto_expand_tools = true` or `false` |
| Expand thinking while it streams | `/expand-thinking` | `presentation.auto_expand_thinking = true` or `false` |
| Timeline detail click behavior | `/tool-click` | `presentation.tool_click_behavior = "fullscreen"` or `"inline"` |
| Reply streaming | `/streaming` | `presentation.response_streaming = "paragraph"` or `"token"` |
| Action descriptors | `/action-descriptors` | `presentation.action_descriptors = true` or `false` |
| Running animations | `/animations` | `presentation.running_sweeps = true` or `false` |
| Icons | `/icons` | `presentation.icons = "nerd_font"` or `"unicode"` |
| Transcript labels | `/user-label`, `/assistant-label` | `transcript.user_label`, `transcript.assistant_label` |
| Transcript colors | `/colors`, `/color` | the four `transcript.*_color` values in `#RRGGBB` form |

See [Private input and provider-key requests](sensitive-input.md) before entering credentials.

### Mistral Vibe (experimental)

Create a dedicated key in [Mistral Code → Vibe CLI](https://chat.mistral.ai/code/extensions)
(not a key from Mistral Studio). Set `BORG_MISTRAL_VIBE_KEY` privately in the environment
of the machine running Borg, and add this to `borg config path`:

```toml
[providers.mistral-vibe]
protocol = "mistral-vibe"
name = "Mistral Vibe (experimental)"

[providers.mistral-vibe.models.mistral-vibe-cli-latest]
name = "Mistral Medium 3.5"
context_window_tokens = 262144
```

Validate with `borg config validate`, then choose `mistral-vibe/mistral-vibe-cli-latest`
in `/model`. Borg runs its own agent loop and sends model calls to Mistral's
fixed endpoint. It does not use `MISTRAL_API_KEY` or try an alternate credential.
Thinking mode and subscription quota meters are not yet supported. For the first
live test, disable pay-as-you-go in Mistral and check which allowance changes;
Borg does not yet verify which allowance Mistral debits.

### Custom endpoints in settings

Open **Settings → Providers → Add custom provider**. Give the connection a stable
ID and friendly name, then enter its OpenAI-compatible base URL (including any
required `/v1` path) or complete `/chat/completions` URL. Local servers such as
Ollama, vLLM and llama.cpp can use no API key. Cloud and enterprise gateways can
use an environment-variable reference or a masked saved key, plus custom headers.
Blank replacement-key input keeps the existing key; **Clear authentication**
removes it from the draft. Saved keys live only in the private `agent.toml` file,
not session history. A custom connection never inherits the generic OpenAI key.

Use **Add model** to enter the exact upstream model ID, a display name, context
and output limits, and optional request options. **Variants** maps preset names
to JSON request options, for example `{"high":{"reasoning_effort":"high"}}` or
`{"creative":{"temperature":0.8}}`. Presets appear in the model's reasoning
controls and work for chat and commit-message drafting. **Keep model changes**
returns to the provider draft; **Save provider** validates and writes the whole
connection. Escape cancels the current draft. Removing a provider requires a
second confirmation.

Configured models appear as `provider/model` in both model pickers. Saving does
not switch the chat model or contact the endpoint. Future turns use refreshed
routes; an in-flight turn keeps its original endpoint and key. Removing a route
makes later calls fail clearly instead of falling through to another connection.
Agent-driven edits to the same configuration are picked up by settings, while a
stale form cannot overwrite a provider changed elsewhere. Comments, unrelated
settings and unknown keys survive saves. The same schema is documented in
[`configs/agent.example.toml`](../configs/agent.example.toml).

Custom connections currently speak OpenAI-compatible Chat Completions; arbitrary
URLs do not imply support for an unrelated wire protocol such as Responses or
Anthropic Messages. Borg's built-in Anthropic route remains separate.

**Settings → Helper models** holds the two background helpers, commit messages
and thread titles. Each has the same three rows: a model, a typed route and its
reasoning effort, all independent of chat and using that model's existing
connection and billing route. The searchable picker includes native subscription
models, OpenCode Go, API catalogs and configured endpoints; the route row also
accepts `PROVIDER::MODEL@EFFORT`, with provider names such as `anthropic`,
`open_router`, `vercel`, `kimi`, `glm` and `qwen`. Both default to
`gpt-6-luna@low`; for commits, an explicit saved choice takes precedence over
`BORG_COMMIT_MODEL`, which otherwise overrides the default. Grok, Muse and non-Go
OpenCode require external agent loops and are not used for background helpers.
No different model or billing route is substituted on failure: a commit uses a
file summary and reports that fallback, and a thread keeps the title taken from
its first message.

**Thread titles** chooses which new threads send up to 2,000 characters of their
first message to the title model: **Off**, **Same provider** (the default: only
threads already running on the title model's provider) or **All providers**.
Codex and Claude title models are used only through their subscriptions, never
an OpenAI API key. Changes apply to threads started afterwards. Dictation
configuration does not start recording.

Messages sent while a turn is running (`/followups steer`) reach the model at
its next tool boundary. For Fable (`claude-fable-5-1` and `claude-fable-5-2`), Borg frames each one with an instruction to address it
in the agent's next visible response, because that model tends to fold the
bare text into the running task without a word (Codex answers such messages
promptly on its own, so it is not framed). `capabilities.steer_reply_prompt`
in `agent.toml` is that list of provider names and model ids:
`["claude-fable-5-1", "claude-fable-5-2"]` by default, `["claude"]` for every Claude model,
`false` to always deliver the bare text, `true` for the default set (see
`configs/agent.example.toml`). The session journal
keeps your message verbatim either way, and team messages are never framed as
yours.

The click preference applies to expandable tool, action, plan, and compaction details. Fullscreen details wrap long lines and retain complete text; Escape returns to the timeline. Action-group headers still open or close their group, and message context menus keep their copy/edit actions.


Interface language and response language are deliberately separate. The former
translates Borg's labels and chrome and is a local preference shared by the TUI
and GUI. The latter is selected with `/language`, belongs to the durable
session configuration, and instructs the model which language to use. Command
names, model IDs, paths, tool output, and user content are never translated.

Tool clicks default to `fullscreen`, which isolates the selected call so its
complete stdout or edit diff can use the viewport. `inline` toggles the body in
place instead. Clicking a grouped tool-run header continues to expand or
collapse the run inline in either mode.

`auto` follows `LC_ALL`, then `LC_MESSAGES`, then `LANG`, with English as the
fallback. A language change applies immediately to newly rendered interface
copy; persisted events and provider output are left unchanged.

Notification and sound policies are independent. This always shows a desktop
notification but only sounds when the terminal is unfocused:

```toml
[interaction]
completion_notifications = "always"
completion_sound = "unfocused"
```

Borg uses the terminal's desktop-notification and bell protocols. Whether a
bell is audible follows the terminal and operating-system settings. Terminals
that support focus reporting let `unfocused` distinguish foreground from
background windows. Replayed session history never produces alerts.

## Subagent messages

The footer also shows active collaborators from recent agent messages that
are not already represented in the cached child roster. Their
status is refreshed from live local session owners; this read-only indicator
does not make them children or grant parent controls.

The parent/director transcript shows explicit incoming child and peer messages
expanded by default. Automatic child-transcript mirrors and ordinary lifecycle
status rows stay out of the conversation; current lifecycle indicators stay in
the roster. Approvals and failures remain visible. Focused child transcripts
retain their full conversations.

Launch with `BORG_TUI_SHOW_SUBAGENT_MESSAGES=1 borg` to show ordinary child
lifecycle status rows in the parent transcript too. The values `true`, `yes`, and `on` also enable
this option. It applies to both live events and replayed history.

## Image previews

Attachments render as real images when the terminal supports a graphics
protocol (Kitty, Sixel, or iTerm2 — Ghostty, Kitty, WezTerm, iTerm2); Borg
uses terminal environment hints and reported pixel dimensions, without reading
keyboard or mouse input to detect capabilities. Other terminals, including
connections that do not report pixel dimensions, keep the half-block glyph
preview. Set `BORG_IMAGE_PROTOCOL=halfblocks` to force glyphs, or `kitty`,
`sixel`, or `iterm2` to select a protocol explicitly when pixel dimensions are
available.

## Reasoning effort

When no Claude effort is selected or inherited, Borg explicitly requests `high`.
Explicit effort selections and team worker presets take precedence. The team
roster shows the recorded effort level, never `default`; older sessions without
a recorded level show `—` until their configuration is resolved.

## Terminal frame rate

The interface redraws on a bounded timer rather than once per streamed token, so
a model that thinks quickly cannot make the terminal redraw faster than it can be
painted. Two variables tune it:

- `BORG_TUI_FPS` - the redraw rate for ordinary frames.
- `BORG_TUI_STREAMING_FPS` - the rate while text is streaming. This is the one to
  reach for if streamed reasoning or output arrives in visible steps. Raising it
  makes text smoother and costs more CPU; lowering it is the right move on a slow
  terminal or over SSH.

Both are clamped to a supported range, so a typo cannot ask for a rate the
terminal cannot deliver. A rate below what a frame actually costs has no effect
either: the interval is raised to at least the time the previous draw took, so the
loop slows itself down rather than queueing frames it cannot finish. That also
means an expensive frame - a long expanded code or reasoning block being
re-rendered - is felt as lag, because the next frame waits for it.

## Dictation model

Borg downloads Parakeet TDT 0.6B V2 by default. To use a smaller or otherwise
different GGUF supported by `parakeet-server`, point the managed backend at the
local model file before launching Borg:

```sh
export BORG_CLI_DICTATION_MODEL_PATH=/path/to/model.gguf
```

Borg still installs and manages the Parakeet runtime, but skips the bundled
609 MiB model download and starts the server with the selected file. The
existing `BORG_CLI_DICTATION_MODEL` setting remains the API model name for an
externally managed dictation endpoint.

## Keybindings and command aliases

Keybindings live in `agent.toml`. An action accepts one or more chords; omitted
actions retain their defaults. Supported modifiers are `ctrl`, `alt`, `shift`,
and `cmd` (`command` and `super` are aliases).

```toml
[keybindings]
send = ["enter"]
queue = ["tab"]
newline = ["shift+enter", "alt+enter"]
interrupt = ["esc"]
copy = ["cmd+c"] # macOS; use ctrl+shift+c on Linux/Windows
find = ["cmd+f"] # macOS; use ctrl+f on Linux/Windows
```

Thread search is also available as `/find <regex>`. Repeat `/find` to advance
to the next match and wrap around the thread.

Aliases prepend a built-in slash command and preserve trailing arguments:

```toml
[commands.aliases]
quick = "/fast on"
deep = "/effort xhigh"
```

## Extension authority

A package declares its required authority in `blu.toml`:

```toml
runtime_access = "sandboxed" # sandboxed | trusted | native
```

- `sandboxed` packages may use skills and embedded Blu/Lua/Luau workflows.
  They cannot launch MCP or external workflow processes.
- `trusted` packages may launch MCP servers and supervised external workflows
  with the user's operating-system authority.
- `native` packages load compiled code into Borg's process. Native code has
  the same authority and failure domain as Borg itself.

The user's `agent.toml` caps package authority:

```toml
[extensions]
default_access = "trusted"
project_access = "sandboxed"
native_access = "prompt" # deny | prompt | allow
```

`default_access` applies to user-installed packages and `project_access` to
packages under `.borg/extensions`. A repository cannot raise these limits.
`native_access = "allow"` is the deliberate, prompt-free setting. The legacy
`allow_project_mcp = true` setting raises project MCP packages to trusted for
compatibility.

Use `borg extensions list`, `borg extensions info ID`, `borg extensions doctor`,
or `/extensions` to see requested access, activation state, and admission
failures. Valid package changes are picked up at the next turn boundary.

### Agent UI API (`api.editor`)

An active package can contribute a validated partial agent UI preference tree
(`editor.toml`) plus
keybindings and command aliases. This covers every public agent UI preference;
unknown fields and invalid chords isolate the package.

```toml
[api.editor.transcript]
assistant_label = "friend"
assistant_label_color = "#c084fc"

[api.editor.presentation]
auto_expand_tools = true
running_sweeps = false

[api.editor.layout]
horizontal_margin = 4
composer_max_height = 12
show_footer = true

[api.keybindings]
send = ["ctrl+enter"]

[api.aliases]
ship = "/fast on"
```

Declarative commands, tools, prompt/context transforms, and lifecycle hooks use
the same `[api]` snapshot. See [`blu-extensions.md`](blu-extensions.md).

## Native extensions

The C header is only the binary contract for `native` packages. Blu, Lua, and
Luau workflows do not include it and continue to use `[api.*]` plus Borg's Blu
host functions. A C ABI is used because it is the portable common boundary for
compiled extensions written in C, C++, Rust, Zig, Swift, or another language;
it does not require the extension itself to be written in C.

Native packages pair `runtime_access = "native"` with a hash-pinned library:

```toml
runtime_access = "native"

[native]
library = "lib/my_extension.so"
sha256 = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
abi_version = 2
```

The library must stay inside the package. ABI v2 is published as
[`include/borg_extension.h`](../include/borg_extension.h) and provides resolved
configuration, structured event emission, logging, an opaque instance handle,
and an optional shutdown callback:

```c
#include "borg_extension.h"

int32_t borg_extension_init_v2(const borg_extension_host_v2 *host, void **handle) {
    host->log(1, "extension ready");
    *handle = 0;
    return 0;
}
```

ABI v1's `borg_extension_init(uint32_t)` remains supported for compatibility.

Borg verifies the SHA-256 digest before loading. A zero result activates the
extension; a nonzero result isolates it. Loaded native libraries are not hot
unloaded. If their bytes change, restart Borg before activating the new build.

Native extensions are the escape hatch for arbitrary in-process behavior.
Stable, portable integrations should prefer Blu workflows and the versioned
extension API described in [`blu-extensions.md`](blu-extensions.md).

## Package settings and live reload

Extensions can declare typed settings in their manifest. Values live in the
user or project `blu.toml`, keeping installed packages immutable. Blu supports
string, integer, float, boolean, and array values, secret redaction, and
`${config.name}`, `${env.NAME}`, and `${extension_dir}` interpolation.

The complete package, workflow, hook, storage, and persistent-runtime contract
is in [`blu-extensions.md`](blu-extensions.md). Run `borg extensions doctor`
after editing a manifest; invalid packages are isolated without replacing the
last-known-good runtime snapshot.

## Profiles and effective-state inspection

`borg customize inspect` shows the contributing files, effective interface state,
keybindings, aliases, extension access policy, catalog revision, and every
extension admission decision. Add `--json` for tooling.

`borg customize export PROFILE.json` writes user agent and interface settings plus user
and current-project Blu state as one versioned profile. Use `--force` to replace
an existing archive. `borg customize import PROFILE.json` validates the entire
archive before changing anything; `--force` deliberately makes the imported
profile exact, including removing target state files represented as absent.
Profile files can contain configured secrets and are created through a private
temporary file, so treat them as credentials.

## Runtime version freshness

Borg Agent pins Blu to an exact Git revision so builds remain reproducible.
`just blu-check` verifies that the pin equals the current upstream Blu HEAD;
release CI runs this as a hard gate. `just blu-update` advances the manifest and
lockfile together when upstream moves. A release therefore cannot silently ship
an older Blu revision.

## Speed tier

Use `/fast` in the TUI or GUI to select **Standard**, **Fast** (provider
priority mode), or **Ultrafast**. `/fast on` selects fast; `/fast off` selects
standard. `/ultrafast` or `/ultrafast on` enables ultrafast, and
`/ultrafast off` returns to standard. `/fast ultrafast` is an alias.

Select a child agent's thread before using `/fast` to change that child's
speed tier rather than the director's. The director can set `fast: true`
(or `false` for standard) on `spawn_agent` and `configure_agent`; `ultrafast`
is also available for supported Codex/OpenAI accounts. With no speed override,
a new child inherits the parent's current tier only on the same provider.
Speed changes apply on the next turn and keep the child's conversation intact.

New sessions can request `--fast` or `--ultrafast` (not both).

Ultrafast is an explicit **Codex/OpenAI-only premium, access-dependent tier**
request. It does not change your provider or silently fall back to a different
tier or API-key billing. Unsupported providers or unavailable tier access are
reported as errors. The selected tier is saved with the session; turn badges
show the tier used for that turn, including during replay.
