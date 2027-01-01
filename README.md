# Borg Agent

Borg Agent is a local-first coding agent built in **Grail** (the commit pinned in `borg/.grail-toolchain`) with a native **C11** substrate, a first-class native **Liquid Glass GUI** (`borg-ui` on desktop Linux/macOS/Windows and native [Android & iOS](borg/phone/README.md)), a first-class **terminal UI** (`borg-tui` / `borg tui`), durable SQLite WAL event/CAS store, Hybrid PQC Remote v2 transport (`X25519MLKEM768` + `SLH-DSA` QR pairing), persistent Python/Bun Code Mode, Blu extensions & lifecycle hooks, MCP/LSP tooling, and a pure-TypeScript `@borg/client` SDK.

> **Looking for Borg `v0.24` (Rust)?** The frozen v0.24 Rust codebase (`v0.24.3` + post-release fixes) is archived on the [`legacy-agent`](https://github.com/borg-ml/agent/tree/legacy-agent) branch, tag `legacy-v1`, and [`borg-ml/legacy-agent`](https://github.com/borg-ml/legacy-agent).

## Install

**Windows (PowerShell):**

```powershell
irm https://raw.githubusercontent.com/borg-ml/agent/main/scripts/install.ps1 | iex
```

**macOS and Linux (x86_64):**

```sh
curl -fsSL https://raw.githubusercontent.com/borg-ml/agent/main/scripts/install.sh | sh
```

Both installers verify SHA-256 checksums, unpack the runtime automatically, and update `PATH` (preserving `REG_EXPAND_SZ` and broadcasting `WM_SETTINGCHANGE` on Windows).

### Connect another computer (Tailscale / LAN / Relay)

**Android or iOS:** Run `borg pair` on the computer and scan the QR code with your phone’s
camera to open [Borg](borg/phone/README.md). The app doesn’t read Taildrop invitations.

**Two of your computers on the same Tailscale account:** to control `laptop` from `desktop`,
use the device names from `tailscale status`. On the computer **granting access**, run
`borg pair --to desktop`. On the computer **receiving access**, run `borg connect laptop`.
You can start on the receiving side: it waits 90 seconds and prints the command for the other machine.
Only invite a computer you trust to control this host. This enables direct Borg access if it is off.

No secret to copy. The invite expires in ten minutes. Both machines need the Tailscale CLI and
Taildrop, and the receiver needs `tailscale debug localapi` access to the Taildrop inbox. The
receiver checks the named Tailscale route, completes the usual authenticated handshake and removes
only that invitation. Repeating `borg connect laptop` checks the saved peer, not a new pairing.
Use `--name my-laptop` on first connect to choose a friendly name.

**QR code or manual alternative** (phones, LAN, relay, or no Taildrop):

1. On the host machine:
   ```sh
   borg up
   ```
   Starts `borgd`, enables direct Hybrid PQC-authenticated TLS live (zero restart, persisted to `[remote]` in `agent.toml`), installs the OS background service (`systemd --user` / `LaunchAgent` / windowless Windows Task Scheduler), verifies reachability, detects Tailscale and LAN addresses, and prints a single-use `borg connect '...'` command + QR code.
2. On the other computer:
   ```sh
   borg connect '<borg-pair://v2/...>'
   ```
   Enrolls the peer, completes and verifies the live Hybrid PQC handshake (racing Tailscale/LAN direct routes with Relay failover and zero CA cert setup for direct links), and lets you copy files/directories at wire speed (`borg remote cp <src> <host>:<dst>`), forward TCP ports over the E2E PQC tunnel (`borg remote forward <host> [local:]<remote>`), hand off an active thread with recent context and git state (`borg remote handoff <host>`), run remote agent tasks (`borg remote run <host> "<prompt>"` or `followup_task(target="host:<host>")`, even when the peer has zero open TUI windows), and—when the host opts in with `borg up --allow-peer-exec`—run remote shell commands (`borg remote exec <host> '<cmd>'` or `borg.exec(cmd, host="<host>")`). Pass `--tui` to attach a remote TUI directly. For phones, pair with the [native Android / iOS app](borg/phone/README.md) ([latest Android APK](https://github.com/borg-ml/agent/releases/download/android/borg-android.apk)).

**Multiple computers or guest links:** [Borg Connect and browser guests](docs/borg-connect.md)
explains how to use a self-hosted directory, approve your phone once, or invite
someone into just one chat using `borg share --list` and `borg share SESSION_ID`.
No account is needed for QR pairing or guest links. See [measurements on slow links](docs/remote-low-bandwidth.md).

### Start work from desktop or phone

The graphical app lists chats from all computers **you paired directly**. On a
phone, choose computers from Connect or scan a separate pairing code for each one; on another computer use
`borg connect` as above. Pairing A to B doesn't give a phone paired to A access to B.

- Open a chat to read, reply, or approve work on the computer shown next to it.
- Click **New session** (Ctrl+N on desktop) and type. Tap **Run on** to change
  the machine or project before sending. Pick a recent folder or enter an absolute
  path **on that computer**. If there's no default, Borg asks first.
- Only Send creates the session. An offline or view-only target won't silently
  redirect your work elsewhere. Once accepted, work runs on the target's `borgd`
  even when the app is closed, provided the computer stays awake and online.

This selects where work runs; it doesn't copy a repository, sync files, or enable
remote shell access. For example, to build on a Mac and test on Linux, put the
same revision on both machines. A paired agent can discover instances with
`list_instances`, delegate a task with `followup_task`, and check delivery with
`get_message_status`. See [remote setup](docs/remote-unattended-runbook.md).

### Share a running session between two computers

Pair once **in each direction** if both computers should host sessions. Repeat the steps above
with the computers swapped. Use ordinary `connect`, not `connect --tui`.
Only pair trusted machines: pairing grants control of the host, not read-only viewing.

1. Open `borg` on either computer and start a session as usual.
2. Open `borg` on the other computer, press **Ctrl+R** (or `/resume`), choose **Connect to desktop**
   or **Connect to laptop**, then select the session. The status bar identifies the remote host.
3. Send prompts from either window. To return, press **Ctrl+R** and choose **Connect to this computer**.

The original machine owns the conversation, provider login, tools and files. Keep it awake and
reachable. Ethernet and Wi-Fi work together if the router allows the two devices to communicate.
The TUI retries available LAN, Tailscale and secure relay routes for that same host; it never
redirects a remote prompt to a local session. Caches and drafts are separate per host.
For a shortcut, use `borg --peer <32-hex-host-id> resume <session-uuid>` (see `borg remote peers`).

### Choose a subscription

Click the billing label in the terminal or enter `/login codex` or `/login claude`.
The filled dot marks the selection for new turns. To check a different login
without selecting it, include its provider and login name: `/usage codex Work
Team`, `/usage glm second` or `/usage mistral-vibe work`. Lanes without named
logins take only the provider (`/usage gemini`).
The picker compares saved subscriptions in the background. Failed reads show
an error, and stale limits are not used to pick a better login.

From a shell, `borg accounts` lists connected logins, quota and source, and
`borg accounts use <provider> <name>` selects one for new turns (`--json` for
scripts). The same accounts are available in the native desktop **Accounts &
usage** palette action and the mobile **Accounts & usage** screen.

Choose **Manual** under **Switching** to stay on one subscription. **Most
headroom** favors the most remaining capacity, keeping the current login
within 15 percentage points. **Soonest reset** favors allowance expiring
first. These strategies switch between subscription logins, not to API keys.
A running Claude or Codex turn keeps its login across tool calls even if you
change the selection in another session. Its footer shows that login until
the turn ends or an automatic quota switch moves it.

### Generate an effect or ambience

```sh
borg sound --subscription --seconds 1.2 --out latch.wav -- 'A single spring latch clicks shut with a soft wood thump, then silence.'
```

This invokes the official **OpenAI Sound** plugin through the locally installed Codex CLI (sign in with ChatGPT and enable Sound). Python 3 is required. No API key, agent turn, workspace upload or playback. Only the prompt, length and optional `--seed` go to the Sound tool. Subscription limits apply; Sound may keep clips and prompts in your private history. Choose 0.1–180 seconds in tenths.

In a Borg `runtime_exec` cell the same operation is `borg.generate_audio("A spring latch clicks shut.", 1.2, "latch.wav", seed=3)` (Python), or `await borg.generate_audio("A spring latch clicks shut.", 1.2, "latch.wav", {seed: 3})` (Bun). Both return the receipt. Pass `resume=True` or `{resume: true}` for an interrupted download.

Keep `latch.wav` and the matching signed `latch.dat` together. `latch.json` and stdout contain the same `borg.sound.v1` receipt with both hashes, PCM format, actual task ID and input digest. `audiogen` identifies the plugin, not an inferred model checkpoint. Output is never overwritten. If a download was interrupted and a task ID was recorded in `latch.pending`, repeat the command with `--resume` to retrieve **that task only**. An empty marker means the original submission was not confirmed; check private Sound history rather than resubmitting automatically.

### Listen to one recording or compare two

```sh
borg listen --subscription --model gpt-6.3-astra 'Compare the attacks and tails; give times.' a.wav b.wav
```

This sends the WAVs to OpenAI using the selected ChatGPT subscription, not API billing. Use only material you can share for processing. The command accepts one or two local files (8 MiB each), never plays them, and does not send their paths. It makes one independent request without tools or chat history. There is no model fallback or retry. Usage counts against the signed-in plan.

For structured results, put `--schema '<JSON Schema>'` before the prompt. Read `text` in the `borg.listen.v1` JSON response, with the actual `model`, `billing`, response `id`, token `usage`, and the ordered WAV SHA-256 values in `inputs` (A, then B). These identify what was sent, not whether a judgment is correct. The command analyzes sound; it does not generate it.

### Review and run a local cell

Use `/cell copy` or `/html copy` to copy the latest published source of that
kind without opening it. Over SSH this needs OSC 52 clipboard support.

In a live session on the daemon host, type `/cell python print(6 * 7)` or use
`javascript` or `typescript` for Bun. `/cell` alone loads the latest published
code into the editor. Enter requests a review; **it does not run the code**.
Check the directory and the entire source (Page Down for more), then press F5
on the last page to run once, or Esc to edit. `/cell stop` interrupts the
running cell and resets its worker. No model turn is required.

**Only run trusted code.** This is unsandboxed host execution with your local
account's privileges, not agent tool approvals. Source and bounded output are
shared with session readers. Python and Bun keep separate temporary state
per session, not the agent's state. Idle eviction, cancellation and restarts
can clear variables. Reviewing a cell, opening history or reconnecting never
executes it. A cell can be up to 16 KiB. Markdown fences are not cells.

For a plot, call `show_image(png_bytes, "caption")` **inside the cell**.
Pass Python bytes or a `BytesIO` (for example from `fig.savefig(buf,
format="png")`), or a Bun `Buffer` or `Uint8Array`. This accepts PNG data,
not paths, up to four images and 4 MiB total. Successful runs publish the
images to session readers without attaching them to model requests.
This is separate from the agent SDK's path-based `borg.show_image`.

For files, the agent can use `borg.show_preview("vase.glb")` to share a model
that you can rotate in the chat. The same [preview API](docs/image-delivery.md#publishing-a-file-preview)
handles animations, PDFs, documents, spreadsheets, video and audio. Media
plays only when you choose **Play** (Linux viewers need `mpv`).

## Repository layout

| Path | Description |
| --- | --- |
| `borg/` | Borg Grail binaries (`borg-ui` GUI, `borg` / `borg-tui` TUI, `borgd`, `borg-relay`, `borg-capture`, `borg-display`), Liquid Glass GUI (`borg/ui/`), TUI, daemon runtime, headless Wayland compositor, providers, tools, and test suites |
| `native/` | C11 native substrate (`borg_crypto`, `borg_tls`, `borg_store`, `borg_client`, `borg_sys`, `borg_media`, `borg_push`, `borg_capture_wl`, `borg_display_ffi`, `borg_cua_helpers`) |
| `proto/` | Cap'n Proto v2 wire schema (`borg_proto_v2.capnp`) and zero-dependency codecs (C11, Grail, TypeScript, Swift 6, Kotlin) |
| `packages/borg-client-ts/` | Pure-TypeScript `@borg/client` Hybrid PQC + IndexedDB client for web, Bun, and Node |
| `borg/phone/` | Native [Android & iOS Borg app](borg/phone/README.md) (Grail + Vulkan/Metal; [Android APK](https://github.com/borg-ml/agent/releases/download/android/borg-android.apk)) |
| `python/` | Persistent Python Code Mode runtime worker |
| `tools/` | Cap'n Proto codegen (`gen_capnp.py`), mock providers, and companion utilities |
| `tests/` | Multi-binary E2E and bad-network chaos test suites |
| `configs/` | Example configuration files (`agent.example.toml`, `ghostty-borg.conf`) |
| `docs/` | Architecture, engineering specs, and operational docs |

## Updating a release installation

**macOS and Windows:** Choose the `apple-darwin.tar.gz` (Mac) or
`pc-windows-msvc.zip` (Windows) archive for your processor: `x86_64` for
Intel/AMD or `aarch64` for Apple silicon and Windows on ARM. Verify the
matching `.sha256` file, then extract the top-level `borg` or `borg.exe`
onto your `PATH`. On first launch it installs the CLI, daemon and relay in
`~/Library/Application Support/Borg/runtime` or `%LOCALAPPDATA%\Borg\runtime`.
No container or build tools are needed. Finish active Rust sessions before
upgrading: the new daemon starts on the next launch, without a live handoff.

**If `borg update` reports `release ... has no borg-...`:** The v0.25
releases through v0.25.13 lack these desktop archives. The failed update
leaves your installation intact. Until a release includes your archive,
Rust users can pin the updater (including background checks) to
[v0.24.3](https://github.com/borg-ml/agent/releases/tag/v0.24.3) for this shell:

```sh
# macOS
export BORG_UPDATE_API_URL=https://api.github.com/repos/borg-ml/agent/releases/tags/v0.24.3
borg update
```

```powershell
# Windows PowerShell
$env:BORG_UPDATE_API_URL = 'https://api.github.com/repos/borg-ml/agent/releases/tags/v0.24.3'
borg update
```

This updates older Rust installations to v0.24.3 or leaves v0.24.3 in place.
It does not install v0.25. Remove the override to resume checking GitHub Latest.

**Self-updating (`borg update`):** Run `borg update` to download and verify the latest GitHub release for your
platform and update the installation containing the running `borg` command. Before replacing binaries, `borg update` snapshots `borg.db*` (keeping the last 3 backups) and rolls back automatically if the new binary fails its `--version` smoke check.
The local daemon also checks in the background a minute after startup and
then every `[updates] check_interval_hours` (24 by default) when installed
as `<prefix>/bin/borgd` beside `<prefix>/bin/borg` (`[updates] auto_install =
false` turns that off), adopting the replacement when idle. `borg update --check` only
reports availability; `borg update --force` hands off immediately (interrupted
root turns resume automatically on restart unless a recovery approval is pending).

## Building and testing

The Grail builds use the Grail commit pinned in `borg/.grail-toolchain` and the `grail-ui` commit pinned in `borg/.grail-ui-commit`. On first use, `borg/tools/grail-toolchain.sh` checks out and caches the pinned Grail compiler under `~/.cache/grail/toolchains`. Set `GRAIL_HOME` or `GRAIL_UI_DIR` to build against local checkouts instead. When a Grail upgrade needs code changes, bump the pin in the same commit after `tools/grail-pin-check.sh` passes. The native [Liquid Glass GUI](borg/ui/README.md) (`borg-ui`) is built and installed alongside the TUI (`borg-tui`) by `just install` (or standalone with `just gui`); see [borg/phone/README.md](borg/phone/README.md) for Android and iOS builds and [CONTRIBUTING.md](CONTRIBUTING.md) for the full developer workflow.

Import extension modules directly in each Grail source or test (`use strings;` for `.trim()`,
`use iter;` for `.iter()`, `use vecs;` for `.sort()`). Slice and vector `.get(i)`, `.first()`
and `.last()` need no import. For text, use `.get(start..end)` for a checked substring or
`.bytes().get(i)` for a byte.

```bash
# Build and atomically install Borg GUI (`borg-ui`) into ~/.local/bin.
# Click Restart UI in each open window to load the update and restore the thread and draft.
just gui

# Install Borg GUI (`borg-ui`), TUI (`borg-tui`), daemon, and tools into ~/.local/bin (borgd upgrades when idle)
just install

# Build all core CLI/daemon release binaries (`borg`, `borgd`, `borg-relay`, `borg-capture`, `borg-display`)
just bins

# Run Grail test suites (dev and --release)
just test
just test-release

# Run Cap'n Proto codec, @borg/client, borg-display, and live E2E suites
just proto-test
just client-test
just display-verify
just e2e
```

## Key capabilities

- **Native Liquid Glass GUI (`borg-ui` on desktop & phones)**: Pure native Vulkan/Metal Liquid Glass UI (`borg-ui`, default `borg` on Wayland, plus native [Android & iOS](borg/phone/README.md)) with curved 3D lens optics, ambient mode glow, GPU SDF icons & spinners, collapsible action groups, fullscreen live-streaming tool inspector, clickable markdown/web/`file://` links, per-turn timestamps & capitalized model attribution, automatic paged transcripts for huge sessions, Up/Down prompt history, floating Team/Agents & model/effort/access/context popovers, two-column Settings modal (`Ctrl+,`), multi-image paste/attach queue, pinch-to-zoom/swipe image viewer, local voice dictation, and state-preserving `execv()` hot-reload.
- **First-class terminal UI (`borg-tui` / `borg tui`)**: Responsive vertical half-screen & wide launch/chat layouts, syntax-highlighted code and width-aware unified/split diffs, collapsible grouped tool-run accordions with nested scroll, intelligent drag-to-copy selection that skips chrome/gutters/diff markers/timers, rich mouse hover/click controls, unified Command Palette (`Tab`/`?`), `/` slash autocomplete, `@` file mentions, 1-/2-pane `/resume`, Thread Find (`Ctrl+F`), 10-section Settings (`Ctrl+,`), QR Sign-In modal, clickable mic + `Super+V` local dictation, and OpenCode-style `/export` (Markdown/JSON modal, clipboard, `$EDITOR`).
- **Providers & thinking**: Native Anthropic, OpenAI/Codex, OpenCode Go, OpenRouter/custom providers, and Gemini ACP+MCP (with non-preemptive subagent steering); per-session reasoning effort (`min`..`xhigh`), `ultrathink` + shimmer, first-party-aligned compaction budgets, automatic OAuth refresh, and 11-lane interactive subscription logins + live quota usage.
- **Remote v2**: Local `AF_UNIX`, direct TLS 1.3 `X25519MLKEM768` (with last-good route memory and direct-route racing), and zero-plaintext `borg-relay` WSS/DPoP tunnels with QR/Taildrop pairing, multi-host pairing registry, device roles (`view`/`approve`/`operate`/`owner`) with live revocation, native FCM/APNs push wakeups, E2E PQC TCP port forwarding (`borg remote forward`), cross-machine thread handoff (`borg remote handoff`), and cross-instance peer messaging (`borg remote`).
