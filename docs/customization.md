# Customizing Borg Agent

Borg has two customization layers:

1. `agent.toml` controls preferences, capabilities, models, custom providers,
   capture, MCP servers and extension policy.
2. Blu packages add skills and workflow-backed tools.

borgd reads `$XDG_CONFIG_HOME/borg/v2/agent.toml` (`~/.config/borg/v2` when
`XDG_CONFIG_HOME` is unset), overlaid by `<workspace>/.borg/agent.toml`. Start
from [`configs/agent.example.toml`](../configs/agent.example.toml);
`borgd --config-dir DIR` changes the directory.

## Personal agent instructions

Set `prompt.append` in `agent.toml` to add instructions to Borg's coding system
prompt without replacing its core instructions:

```toml
[prompt]
append = "If a Borg harness issue arises during a task, inspect ~/agent and fix it."
```

It is added to each session's system prompt when the session first sends a
request, so a change applies to sessions started (or resumed by a restarted
borgd) afterwards.

## Project guidance and compaction

Borg adds `AGENTS.md` and `CLAUDE.md` from `~/.borg` and from every directory
between the git root and the session's directory, outermost first, to the
session's system prompt (at most 512 KiB). A `CLAUDE.md` that repeats the
`AGENTS.md` beside it is included once. They are read when the session first
sends a request.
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

## Agent shell and commit identity

Agent shell commands run under `/bin/sh -c`. Borg sets no git identity: the
commands a session runs inherit Borg's environment, so `git commit` resolves the
identity from your own git configuration, and fails with git's own message when
none is set.

## Interactive agent settings

Click **Settings** in the top-right corner of the start screen, or run
`/settings` (or Ctrl+,), to open the settings screen. It groups every setting
below into Agent, Providers, Models, Transcript, Names, Appearance,
Notifications, Capture and System. Click an option or use
←/→ to change it, Tab to move between sections, and type to search; Esc closes
it. Changes apply at once and are persisted to `agent.toml`.

| Setting | Command | Configuration |
| --- | --- | --- |
| Shortcut numbers | Settings → Appearance | `key_hints = true` or `false` |
| Horizontal margin | Settings → Appearance | `horizontal_margin = 0..40` |
| Composer maximum height | Settings → Appearance | `composer_max_height = 3..30` |
| Status footer | Settings → Appearance | `show_footer = true` or `false` |
| Recent directories | Settings → Appearance | `recent_directory_limit = 0..20` (default 5) |
| Dictation | Settings → System → Dictation | `[dictation]` `enabled`, `backend`, `model`, `hotkey`, `language` |
| Interface language | Settings → Appearance | `ui_language = "auto"`, `"en"`, `"zh-Hans"`, `"es"`, or `"ru"` |
| Active-turn messages | Settings → Agent | `steer_active = true` (default: send right away) or `false` (wait until done) |
| Keep machine awake | Settings → System | `keep_awake = "off"` (default), `"on"`, or `"lid"` (even with the lid closed) |
| Desktop completion notification | Settings → Notifications | `notifications = "off"`, `"unfocused"` (default), or `"always"` |
| Completion sound | Settings → Notifications | `sound = "off"` (default), `"unfocused"`, or `"always"` |
| Refresh rate | Settings → Appearance | `refresh_fps = 1..1000` (default 120) |
| Streaming refresh rate | Settings → Appearance | `streaming_refresh_fps = 1..1000` (default 120) |
| Edit diff display | Settings → Transcript | `diff_expansion = "expanded"`, `"collapsed"`, or `"until_next_action"` (default) |
| Expand tool details | Settings → Transcript | `auto_expand_tools = true` or `false` |
| Expand thinking while it streams | Settings → Transcript | `auto_expand_thinking = true` or `false` |
| Timeline detail click behavior | Settings → Transcript | `tool_click_inline = false` (fullscreen, default) or `true` (inline) |
| Reply streaming | Settings → Transcript | `streaming_word = false` (by paragraph, default) or `true` (word by word) |
| Action descriptors | Settings → Transcript | `action_descriptors = true` or `false` |
| Running animations | Settings → Appearance | `animations = true` or `false` |
| Icons | `/icons` | `icons = "unicode"` (default), `"ascii"`, or `"nerd"` |
| Transcript labels | Settings → Names | `user_label`, `assistant_label` |

See [Private input and provider keys](sensitive-input.md) before entering credentials.

### Mistral Vibe (experimental)

Create a dedicated key in [Mistral Code → Vibe CLI](https://chat.mistral.ai/code/extensions)
(not a key from Mistral Studio). Set `BORG_MISTRAL_VIBE_KEY` privately in the environment
of the machine running Borg, or add it under **Settings → Providers → Mistral Vibe**.

Choose `mistral-vibe/mistral-vibe-cli-latest` in `/model`. Borg runs its own
agent loop and sends model calls to Mistral's
fixed endpoint. It does not use `MISTRAL_API_KEY` or try an alternate credential.
Thinking mode and subscription quota meters are not yet supported. For the first
live test, disable pay-as-you-go in Mistral and check which allowance changes;
Borg does not yet verify which allowance Mistral debits.

### Custom endpoints in settings

Open **Settings → Providers → Add custom provider**. Give the connection a stable
ID and friendly name, choose **API format** (OpenAI Chat Completions or
Anthropic Messages), then enter its compatible base URL (including any
required `/v1` path) or complete `/chat/completions` URL. Local servers such as
Ollama, vLLM and llama.cpp can use no API key. Other endpoints use named API
keys: each is kept in Borg's credential store, never in `agent.toml` or session
history, and `agent.toml` records only the key names and which one is active.
A custom connection never inherits the generic OpenAI key.

For a saved custom provider, **New login name** and **Key to connect** add a
named key; Enter or pasting on an active saved key opens a masked replacement
under the same name, and **Clear authentication** removes all saved keys when
saved.

Use **Add model** to enter the exact upstream model ID, a display name, and
context and output limits. **Keep model changes**
returns to the provider draft; **Save provider** validates and writes the whole
connection. Escape cancels the current draft. Removing a provider requires a
second confirmation.

Configured models appear as `provider/model` in both model pickers. Saving does
not switch the chat model or contact the endpoint. Future turns use refreshed
routes; an in-flight turn keeps its original endpoint and key. Removing a route
makes later calls fail clearly instead of falling through to another connection.
Agent-driven edits to the same configuration are picked up by settings. A form
whose provider was removed or renamed elsewhere is refused; concurrent edits
to the same provider id are last-write-wins. Unrelated settings survive saves;
comments in `agent.toml` are not kept. Each connection is stored as a
`[custom_providers.<id>]` table (`name`, `base_url`, `api_format`, `keys`,
`active_key`, `models`); see
[`configs/agent.example.toml`](../configs/agent.example.toml). Renaming a
custom provider's id moves its named keys with it and removes the old
table; clearing its authentication deletes its saved keys.

Custom connections speak OpenAI-compatible Chat Completions
(`api_format = "openai"`, the default) or Anthropic Messages
(`api_format = "anthropic"`); arbitrary URLs do not imply support for another
wire protocol such as Responses.

**Thread titles** chooses which new threads send up to 2,000 characters of their
first message to the title model: **Off**, **Same provider** (the default: only
threads already running on the title model's provider) or **All providers**.
Codex and Claude title models are used only through their subscriptions, never
an OpenAI API key. Changes apply to threads started afterwards. Dictation
configuration does not start recording.

Messages sent while a turn is running (`steer_active = true`) reach the model at
its next tool boundary. The session journal keeps your message verbatim, and
team messages are never framed as yours.

The click preference applies to expandable tool, action, plan, and compaction details. Fullscreen details wrap long lines and retain complete text; Escape returns to the timeline. Action-group headers still open or close their group, and message context menus keep their copy/edit actions.


Interface language and response language are deliberately separate. The former
translates Borg's labels and chrome and is a local preference of the TUI. The
latter is **Settings → Agent → Reply language** (`response_language`) and
instructs the model which language to use. Command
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
notifications = "always"
sound = "unfocused"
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

GPT-6.3 Astra also offers `persistent`: instead of a fixed effort, the model
works to a 24-hour deadline that renews every 12 hours while the turn runs, and
keeps improving and verifying its work until it is done. On the ChatGPT/Codex
subscription Borg sends it as effort `disabled`, the way Codex does; with an
OpenAI API key it uses the Responses API's persistent reasoning beta (a `24h`
deadline with the hosted `clock` tool). Persistent turns can use far more
tokens and reach usage limits sooner. Pick it like any other level, for example
`configure_agent(effort="persistent")`. On a model that does not offer it, the
model's default effort runs instead.

## Terminal frame rate

The interface redraws on a bounded timer rather than once per streamed token, so
a model that thinks quickly cannot make the terminal redraw faster than it can be
painted. Two settings tune it:

- `refresh_fps` - the redraw rate for ordinary frames.
- `streaming_refresh_fps` - the rate while text is streaming. This is the one to
  reach for if streamed reasoning or output arrives in visible steps. Raising it
  makes text smoother and costs more CPU; lowering it is the right move on a slow
  terminal or over SSH.

Both are limited to 1..1000. A rate below what a frame actually costs has no effect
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
609 MiB model download and starts the server with the selected file.

## Thread search

Thread search is available as `/find <regex>`. Repeat `/find` to advance
to the next match and wrap around the thread.

## Extension authority

A package declares its required authority in `blu.toml`:

```toml
runtime_access = "sandboxed" # sandboxed | trusted | native
```

- `sandboxed` packages may use skills and Blu/Lua/Luau workflows.
  They cannot declare MCP servers or external workflow processes.
- `trusted` packages may also run external workflow processes (Python,
  IPython, JavaScript, TypeScript) with the user's operating-system authority.
- `native` packages ask to load compiled code into Borg's process.

borgd admits `sandboxed` and `trusted` packages, from both the user's
`$XDG_CONFIG_HOME/borg/extensions` and the project's `.borg/extensions`, and
denies `native` access. In the user's `agent.toml`,
`[extensions] allow_project_mcp = true` also starts the project's MCP servers
(the project overlay's `[mcp.*]` tables and `<workspace>/.borg/mcp.json`); a
repository cannot opt itself in.

Use `/extensions` to see activation state and admission failures. Packages
are rescanned when borgd starts and when the `reload_extensions` tool runs.

## Native extensions

Native packages pair `runtime_access = "native"` with a hash-pinned library:

```toml
runtime_access = "native"

[native]
library = "lib/my_extension.so"
sha256 = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
abi_version = 2
```

The library must stay inside the package. borgd validates the manifest but
denies native access, so such a package is reported as inactive and its library
is not loaded. Stable, portable integrations should use workflow-backed
extension tools described in [`blu-extensions.md`](blu-extensions.md).

## Package settings

Extensions can declare typed settings in their manifest; borgd validates them
but does not apply them, and `${extension_dir}` is the only template it
substitutes.

The complete package, workflow, tool, and persistent-runtime contract
is in [`blu-extensions.md`](blu-extensions.md). Check `/extensions`
after editing a manifest and rescanning; invalid packages stay listed with the
reason.

## Speed tier

Use `/fast` in the TUI, or **Settings → Agent**, to select **Standard**,
**Fast** (provider priority mode), or **Ultrafast**. `/fast` toggles fast;
`/fast on` selects fast and `/fast off` selects standard. `/ultrafast` toggles
ultrafast, `/ultrafast on` enables it, and `/ultrafast off` returns to standard.

Use `/fast @agent on|off` (or `/ultrafast @agent on|off`) to change a child's
speed tier rather than the director's. The director can set `fast: true`
(or `false` for standard) on `spawn_agent` and `configure_agent`; `ultrafast`
is also available for supported Codex/OpenAI accounts. With no speed override,
a new child inherits the parent's current tier only on the same provider.
Speed changes apply on the next turn and keep the child's conversation intact.

Ultrafast is an explicit **Codex/OpenAI-only premium, access-dependent tier**
request. It does not change your provider or silently fall back to a different
tier or API-key billing. Unsupported providers or unavailable tier access are
reported as errors. The selected tier is saved with the session; turn badges
show the tier used for that turn, including during replay.
