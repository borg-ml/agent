# Borg GUI — Native Liquid Glass (`borg-ui`)

`borg ui` runs `borg-ui` next to `borg` on native Wayland + linear-HDR Vulkan
Liquid Glass on Linux (zero SDL3 dependency), with native macOS, Windows,
Android, and iOS builds sharing the same `borg/ui` codebase (see
[`borg/phone/README.md`](../phone/README.md) for phones).

With the normal Borg prerequisites, `native/dist/lib`, and `grail-ui` (at the
commit pinned in `borg/.grail-ui-commit`) built (`make -C ../grail-ui native`),
build and atomically install `borg-ui` and its matching `libborg_client.so` from
the repository root:

```sh
git clone https://github.com/graillang/grail-ui.git ../grail-ui
make -C ../grail-ui native
just gui          # release build + atomic install into ~/.local/bin (or `just gui-dev`)
borg ui
```

On Linux, prerequisites include glibc 2.34+, `libvterm` 0.3, `wayland-client`,
`xkbcommon`, GLib 2.74+ (GIO), Vulkan, and HarfBuzz 15.2+ (including
`harfbuzz-raster`).

Compositor desktop translucency and backdrop blur (`ext-background-effect-v1`)
are enabled by default. Optional environment toggles: `BORG_UI_OPAQUE=1` (or
`BORG_UI_TRANSPARENT=0`) disables window translucency,
`BORG_UI_REDUCED_TRANSPARENCY=1` renders opaque high-legibility glass, and
`BORG_UI_REDUCED_MOTION=1` holds the aurora still and snaps scroll and mode transitions
immediately.

For an installed Borg, install only `borg/build/borg-ui` alongside a matching
`borg` and `borgd`. The launcher starts the local daemon if needed.
Press Ctrl+N or click **New** to draft a chat in the selected computer’s home
folder. Use **Computer** to switch hosts. In **Project**, type a name or path
and use ↑/↓ and Enter or click a result. Tab or the row chevron browses inside;
Shift+Tab goes up. Enter after a trailing slash chooses that folder. Local
suggestions include directories in Home and under the path you type (`~/` works;
type `.` to reveal hidden names). Paired computers suggest their own recent
folders, not folders on the device running the app. You can also paste a full
path on the selected computer. The controls below the composer set the
model, effort, supported speed and access for this draft. The session is
created on the first send, without changing the computer’s defaults.
Press Ctrl+K in the picker or chat for recent sessions. Type a title, directory
or computer name to search recent and archived chats together. Archived matches
are labeled and stay archived when opened. The desktop sidebar has separate
scroll areas for recent and archived chats. Click **Archived** to fold or expand
it. The number below the status icon counts running and waiting subagents together.
The count stays visible when the parent pauses and disappears at zero.
Drag either scrollbar or click its track to jump through long lists. The
Archived heading shows the visible range while the list overflows. Opening an
archived chat keeps it archived until you send a new message.
On phones, swipe a chat in either direction to archive it. Expand **Archived**
and swipe either way to restore a chat. A short swipe cancels on release.
Click the status dot for host connection details (not model availability) or
the cog for Settings.

On wide layouts the chat header names the selected billing login reported by
the daemon when you open a session and while the turn runs, including Claude,
ChatGPT, OpenCode Go, coding-plan/API-key lanes, Mistral Vibe and custom
providers. It stays visible when an approval or team action appears on the
header row; the action or session title gives up width first. Change the
selection here or check other logins in the terminal with `/login`.
Press **Ctrl+Shift+P** and choose **Accounts and usage** when connected to
open the account overlay. It lists every built-in provider and each
OpenAI/Anthropic-compatible custom provider you configured. Up/Down,
Page Up/Down, Home/End or Tab/Shift+Tab move between logins; Left/Right
switch provider (or click its arrow). Enter switches the highlighted saved
login, R refreshes usage for the built-in providers, and Esc or Close
returns without sending anything. Each built-in row shows its own quota
(`Rolling 20%` means 20% remaining; `· Stale` or `Error` marks a failed refresh).
Highlighting a row (or clicking it once) only selects it for inspection;
Enter, or clicking the highlighted row again, changes the login for new
turns. Press S to cycle the provider’s automatic switching policy (Manual,
Most headroom or Soonest reset); it applies to new turns and never changes
billing or the running login. For a Claude or ChatGPT/Codex subscription login
with a usable banked reset, press U to preview the grant and cleared windows,
then U again to redeem (irreversible); unavailable resets show the provider's
reason. Each subscription row's summary and selected detail surface the
banked resets' remaining count, cleared windows, expiry and unavailable reason
as reported by the provider. On a subscription lane, `A` starts browser sign-in:
Claude, ChatGPT and Mistral Vibe first offer an optional login-name dialog (`Enter` starts
with the typed name, else the next free `Profile N`; invalid names stay in the
dialog with the rule, and `Esc` returns), while other sign-in lanes start
immediately. An existing saved login keeps working until the new browser
approval succeeds, adding another Claude/ChatGPT/Mistral Vibe login picks the next free
`Profile N` name when left blank, and an already running sign-in blocks other
account changes. The overlay shows the
sign-in status, link, device code and—when the provider accepts one—a code
field; the link opens in your browser (`O` reopens it, `C` copies it when no
code field is shown; `Ctrl+O`/`Ctrl+C` do the same while typing a code) and
`Esc` cancels sign-in. Paste the browser code or callback address into the field
(`Ctrl+V`, `Backspace`/`Delete`, `Ctrl+U` to clear), then `Enter` submits it
through `login.code` and keeps polling; clicking the field shows a text cursor. `K` opens an add-key
dialog for a provider that accepts saved keys (and for custom providers): type
or paste the name and key (`Tab` or a click switches fields, `Ctrl+V` pastes,
`Backspace` edits, `Ctrl+U` clears a field), then `Enter` saves; an empty name becomes the
next free `Profile N`. Keys are shown masked, errors stay in the dialog for
correction, and `Esc` cancels. Press `P` to add a custom OpenAI- or
Anthropic-compatible provider: fill Provider ID, optional display name, base
URL, format (`Left`/`Right`), optional comma-separated model IDs, and optional
key/key name. On a configured custom provider, `E` edits its ID, name, URL or
format while keeping existing model settings and keys (leave the key blank).
`Tab` moves fields (the form pages fields automatically on short windows);
when editing, the `Clear saved keys` toggle (`Space`/`Left`/`Right` or click)
opts into removing saved keys, and entering a replacement key with it on keeps
only that key. `Enter` saves; `Esc` cancels; errors stay in the form for
correction.
Left/Right provider navigation works even when
the current provider has no saved logins. Delete removes a saved login after a
second Delete confirmation; provider and custom-provider rows are removed
through the daemon, while host environment logins and the only remaining
subscription login of an OAuth provider are refused with the reason. Key-backed
logins remain removable even when last. For a custom provider, press X twice to
remove its configuration and all saved keys after confirmation. Running turns stay on their
original login and custom endpoint. An environment
API-key login appears as `$NAME`, and a pinned Claude/ChatGPT authority outside
saved accounts appears as `$BORG_CLAUDE_CONFIG_DIR` or
`$BORG_OPENAI_AUTH_FILE`. They can be selected to change billing kind (for
example back to subscription), but while one is set a saved login of that kind
shows `Saved login only…` and is refused with an explanation and no
credential-store change. A usage
refresh in progress never delays a switch you enter.

Press **Ctrl+Shift+P** in the session list or chat to find an action by
name or shortcut. The list offers session search and creation; chat offers
session search, transcript navigation and the cell editor. For example, type
`follow` and press Enter to follow the newest messages. Up/Down select,
Enter opens and Esc returns with your draft and focus intact. The picker
cannot send a draft, run a cell or approve a request.

Search for **Toggle text contrast** to strengthen the edges of outline text
for the current window. Toggle again for the original coverage. The setting
changes neither advances nor wrapping; photos and color emoji lines are unchanged.

With `BORG_UI_TERMINAL=1`, press **F7** from chat to start or return to a
local interactive `/bin/sh` in the app's launch directory. This shell runs
with your user privileges, not in a sandbox. It's one shell per window,
not per agent, session or workspace. F7 hides it without stopping jobs;
`exit` then F7 closes it. Its output isn't part of the chat or history.
Use a separate terminal for durable jobs. The first visible terminal text
allocates a 512-slot mask atlas (3.125 MiB of RGBA pixels). It caches up
to four horizontal positions per cluster at fractional scales. Scale or contrast
changes clear it. Oversized masks use the regular text cache.

The embedded screen supports
UTF-8 input, Ctrl+letter, arrows and alternate screens. Drag to select
visible cells; Ctrl+Shift+C copies their text, with a newline between
screen rows. New output or resizing clears selection. Use the wheel, drag the right edge
scrollbar or press Shift+Page Up/Down for up to 512 previous rows. History clips
at the right edge on resize and isn't available on the alternate screen.
While scrolled back, typing is ignored. Shift+End returns to live input,
where Ctrl+C sends an interrupt. No mouse reporting, paste or shell access
to the clipboard. F7 is reserved for return.

In chat, click the **goal** status pill, press **Ctrl+G**, or choose **Goal** from **Ctrl+Shift+P** to inspect or manage the session's durable goal: view active elapsed time and token budget/usage, create or edit the objective and optional token budget (`200k`, `1m`), and pause, resume, complete, or clear it.

In chat, type `/project` or choose **Project work** from **Ctrl+Shift+P** to
open the shared board. Use the wheel or Up/Down to scroll, click a row or
press Enter for details, and use Left/Right for more pages. **R** refreshes
without replaying a change. Esc goes back or closes the panel. Use
`/project help` for filters and edits, `/project bind PATH` to select a
project from a home session, or `/project unbind` to return to the session
directory. Project commands never start a turn.

The session list and sidebar show live **Agents** counts beside each thread:
a purple play icon for running and a teal hourglass for waiting (including
approvals). Zero counts are hidden.

In chat, **F6** or **Agents** toggles a live, read-only list of child agents.
Drag the divider or press Left Alt+Left/Right to resize. Alt+Page Up / Page
Down page through longer teams.
On narrow windows the roster replaces the conversation until you close it
with Esc or F6. Use the TUI to open or steer a child thread.

To change navigation shortcuts, create `~/.config/borg/v2/ui-keys.toml`
(under `$XDG_CONFIG_HOME` if set) and restart. For example:

```toml
find = "Ctrl+F"
next = "Ctrl+J"
previous = "Ctrl+K"
```

`earlier`, `later` and `follow` change Page Up, Page Down and End.
Only `Ctrl+D`, `Ctrl+F`, `Ctrl+J`, `Ctrl+K`, `Ctrl+L` and `Ctrl+U` are
available (physical US key positions). Omitted actions keep their defaults.
Invalid entries or collisions, including with defaults, reset the whole map
for that launch. Remove the file to restore defaults. **Ctrl+Shift+P** stays
fixed and shows the active shortcuts. Approval and editing keys stay fixed.

If delivery is uncertain, check the list before retrying. Select an existing session with Up/Down
and open with Enter or click. Escape returns to the
session list or quits. The transcript tracks fractional wheel deltas directly
and eases whole notches. Set `BORG_UI_REDUCED_MOTION=1` for immediate
scrolling. At startup, if the `org.gnome.desktop.interface` settings schema
is installed, the client also respects disabled animations and scales its
controls and type together with `text-scaling-factor`. Zoom-in is limited
by the space available for the minimum 360 × 320 layout. Scroll with Up/Down, Page Up/Down or the wheel;
End follows new messages. The conversation includes published code and cell results.
Plan notices render as checklists, and team, task and peer notices show their sender.
Provider waits, automatic retries and failed turns appear as compact rows. Click or tap
one to see the original diagnostic. The current wait or retry is amber; earlier ones
are muted, and failed turns stay red. Compaction, fallback, usage-limit and undo notices
keep their labels and severity colors.
Long Goal cards collapse to a four-row preview with a counted more-lines hint;
click the Goal heading (or the hint) to expand the full objective, and click again
to collapse it. Click a tool heading to expand or collapse its read-only preview,
including unified diffs for native edits. Tool text is never a runnable cell.
Tab and Shift+Tab cycle tool, diff, published cell and HTML headings.
Enter activates the focused heading. Ctrl+C copies the whole source or
expanded preview. Esc returns focus to the draft.
Drag in chat drafts and cell editors to select text across lines. Ctrl+C copies
the selection and Ctrl+X cuts it. Ctrl+Z undoes a text edit, Ctrl+Shift+Z or
Ctrl+Y redoes it. Up to 32 edits stay in memory per editor. Sending a chat
message clears its history on acknowledgement. Undo never sends, runs,
changes runtime or modifies attachments. Swipe or drag on touch devices to scroll the transcript, or tap a heading or
link to activate it on release. With a mouse, drag to select visible transcript
text (Ctrl+C copies the original text without headings, images or extra newlines
from visual wrapping), or click / Ctrl+click any markdown link, autolink, or
bare `http(s)://` URL to open it (`file://` links normalize local paths and
strip `#L...` fragments before opening in your system editor; non-local paths
copy to the clipboard). Very large sessions page automatically (200 blocks per
page) and load older history on scroll-up.
Enter sends the draft (or steers a running turn); Ctrl+. stops that turn.
Shift+Enter inserts a newline. Up/Down move within a multiline draft and cycle
prompt history at the top/bottom boundary (sharing `<data dir>/drafts/prompt_history.txt`
with the TUI); Page Up/Down still scroll the transcript. The composer accepts up to
1 MiB of UTF-8 text including long multi-line pastes (over 60 KB uploads via
chunked text blobs automatically). Use Ctrl+A/C/X/V
for selection and clipboard, Shift+Left/Right to extend, and click to place
the caret. Chat drafts are per session (and per computer/project for unsent new chats),
persisted atomically in the private `borg/v2/desktop-drafts` directory under XDG
data home by default, and clear on acknowledgement. Set `BORG_UI_DRAFTS=0` to
disable disk draft persistence. Closing the window during a chat send waits for
that acknowledgement. If delivery fails or is uncertain, the window stays open
with your draft.

Disk recovery persists **chat text only** (not images, code edits or IME
preedit) across normal quits, restarts, and crashes. The most recent edits can be lost on a crash. In a
terminal, `borg resume SESSION_ID` then `/recover` copies this session's
saved desktop text into the composer for review. It does not import commands
starting with `/`, send a prompt, or remove the desktop copy. Clear it from
the desktop if you switch clients. Turning recovery off does not erase files.
If delivery is unknown after a disconnect, inspect the transcript before
resending.

In chat, click the attach button, paste an image from the clipboard (`Ctrl+V`),
drop local PNG/JPEG/WebP/GIF files into chat, or press `Ctrl+Shift+P` and choose
**Attach image** to open the native file picker. Multiple images can be queued
on a single message; each thumbnail badge can be removed individually or with
`Ctrl+Delete`. The client decodes and re-encodes pixels without file metadata
and uploads queued attachments when you send the message.

**Approvals:** Open the marked session and press F8 in live chat. Check the
session, risk, tool and request text. Page Down advances; Home restarts.
Only on the last page can you press F9 to deny or F10 to allow once.
Esc goes back without deciding; Enter never decides. Open each pending
request separately. Losing focus or reconnecting invalidates the review.
If request text may be truncated or cannot be displayed, the GUI does not
offer a decision. Check the action independently before proceeding.

Click an Edit cell heading, or press F5 in chat to edit the latest source
(default Python if none). The multiline cell editor is independent of your
chat draft and accepts up to 16384 bytes. Tab switches Python, JavaScript and
TypeScript. Enter inserts a newline; Ctrl+Enter reviews. Read the full source
(Page Down), then press F5 in the focused window after the last page appears
to run once. Losing focus cancels review. Esc returns to editing, then
discards the cell draft. Ctrl+Shift+. stops a cell, not a model turn.
**Only run code you trust:** it runs locally with your privileges, without a
sandbox. Source and output are shared in the session. Use DejaVu Sans Mono
or Noto Sans Mono for code; the application falls back to its main face.
Paired remote clients need an explicit host opt-in (`borg up --remote-cells`,
default off) before `borg.user_cell` accepts review/run/stop; the local client
always works, and every run still needs a focused, subscribed session and an
explicit review.

Click a published HTML heading to open the document locally in the
[optional isolated viewer](../../docs/image-delivery.md). It never opens
on replay. Without this helper the source is still readable.

Images and file previews load when visible in the foreground chat. On phones
and remote connections, uncached items larger than 64 KiB or of unknown size
wait for a tap or click. Audio and video always wait for **Play**. Verified
cached images (including animated GIFs) remain available offline. The client
requests one blob at a time and retains up to 12 fitted images per window.
Click an image (or **Inspect**, or Tab then Enter) for the full-screen viewer:
pinch or double-tap to zoom, drag to pan while zoomed, swipe sideways between
images, or swipe down / press Esc to close. On desktop, Space also switches
between fit and 1:1 pixel view and arrow keys pan. Pixel view maps each decoded
pixel to one backing pixel, after fitting oversized sources to 2560×1600.
This uses one additional texture while open. Only explicitly published
screenshots appear here; private computer-use observations stay private.

On Linux x86-64 with GLib 2.74+, set `BORG_UI_ACCESSKIT` to the absolute
path of a trusted [AccessKit C 0.24.0 library](https://github.com/graillang/grail-ui/tree/161f2bb/access).
This loads native code. With desktop accessibility enabled it exposes session
names and paths, visible conversation and review lines, controls, draft values
and keyboard focus to local assistive technology via AT-SPI. The bridge is
read-only; use the keyboard for commands. The chat and code editors also
report text, caret and selection ranges when cluster boundaries fit the
adapter. No remote clicks, decisions or edits. Without the library the UI
works as before.

Set `BORG_UI_FONT` to a trusted outline font file to override Adwaita Sans
or DejaVu Sans. On Linux, `BORG_UI_FONTCONFIG=1` enables `/usr/bin/fc-match`
as a last resort when the usual UI or monospace font paths are absent. Use
only with trusted local font configuration. An explicit `BORG_UI_FONT`
still takes precedence. For missing clusters the UI also looks for Noto Sans CJK
Regular in `/usr/share/fonts/{noto-cjk,opentype/noto}`. Set `BORG_UI_FALLBACK`
to choose another trusted outline font (face zero). Unsupported glyphs retain
the missing-glyph box.

If Noto Color Emoji is installed under `/usr/share/fonts/{noto,truetype/noto}`
and HarfBuzz raster supports PNG, left-to-right messages and drafts can wrap
across rows with color emoji alongside the outline fallback. Symbols already
covered by the outline faces may stay monochrome. Unsupported paragraphs
(including over 64 color glyphs per row or 2 MiB of color images per
paragraph or draft) use the usual outline path.

On Linux with `libfribidi.so.0` and DejaVu Sans, chat paragraphs up to 1024
UTF-8 bytes can mix Arabic or Hebrew with Latin text and numbers, including
in the message composer. Drag on the visible characters; copy, horizontal
stepping and deletion follow source order. Up/down follows the visible column.
Both views keep a left margin. Mixed-direction lines prefer DejaVu Sans over
CJK as the single alternate. Oversize or unsupported paragraphs, code and
reviews retain the left-to-right path. The v2 client uses an in-memory cache.
Switching unsubscribes the old session and focuses the new one.
