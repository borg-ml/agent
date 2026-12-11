# TUI & `borg capture` specification

Status: current spec for the Borg TUI (`borg/src/tui/`) and `borg-capture` (`borg/src/bin/capture_main.grl`,
`native/borg_capture_wl/`). Settings named below are top-level keys of `agent.toml` unless a table is given
(schema: `borg/src/core/borg_config.grl`).

---

## 0. Architecture rules

### 0.1 State as disjoint values
TUI state is a few values (`tui_state.grl`, `tui_app.grl`), not per-control flags:

| State | Shape |
|---|---|
| `viewport.hit_map: HitRegion[]` | rebuilt each frame by the draw code, last-pushed wins on overlap; target is `HoverTarget` (None, StatusItem(PillKind), Link, Entry, RunHeader, ActionGroupHeader, Scrollbar, Composer, Dictation, Hint, Settings, TeamRow, WatchRow, ShellRow, MenuBox, ApprovalBtn, DictationRow, PendingHeader); status/footer pills and chrome buttons (jump to bottom, back, settings, resume, git, cwd, key hints) are `PillKind` values |
| `hover: HoverTarget` | redraw only when the hovered target changes, and only the regions it touches |
| `overlays: OverlayStack` | stack of `OverlayModal` (ApprovalModal, CommandPalette, Chooser (pickers), PairingQrModal, TeamDrawer, Settings, SignIn, DictationSetup, Export); **Esc pops the top**; the top owns the keyboard. Watch/shell menus and the plan tooltip are model flags, the tool inspector is `focused_tool_idx`; a mouse press outside the team/shell/watch menus closes them |
| `gesture: Gesture` | `enum Gesture { Idle, ThumbDrag(grab_offset), Pressed, Selecting, ComposerSelecting }` |

### 0.2 Frame scheduler
* **No timer runs when nothing animates.** `next_timeout` returns −1 (block on input) when nothing is due: idle, no running work = 0 frames/s.
* Wake sources and their cadence:
  | Source | Cadence | Active only while |
  |---|---|---|
  | input event that changed state (hover/scroll/text/overlay) | next frame | — |
  | frame cap | `streaming_refresh_fps` while a turn is active, else `refresh_fps` (both default **120**, 1–1000; Settings offers 30/60/90/120/144/165/240) | — |
  | spinner `⠋⠙⠹⠸⠼⠴⠦⠧` | **120 ms/frame**, phase = `unix_ms/120 % 8` (wall-clock so all spinners agree) | the focused session streams/warms or a child agent is working |
  | shimmer sweep (tool rows / status label) | frame cap | `animations=true` and the stream pulse is active |
  | `ultrathink` rainbow | 50 ms | `ultrathink` in the composer, `animations=true` |
  | wheel-scroll easing | **16 ms** frames (`SCROLL_FRAME_MS`, or the frame interval if shorter) | `remaining != 0` |
  | selection autoscroll | 50 ms, 2 lines/step | drag held at viewport edge |
  | notice expiry | one-shot 5 s | notice visible |
  | lone-ESC flush | 25 ms | an incomplete escape sequence is pending |
  | composer draft save | 1 s after the last edit | unsaved draft |
  | git status | refreshed when older than 3 s; 50 ms polls while a commit/push/pull job runs | footer visible |
  | splash glitch | 12 frames × 110 ms, then a pass every 5–20 s | launch screen, `animations=true` |
  | image re-placement | 80 ms after the last wheel event | graphics images on screen |
* Render caches: streaming markdown renders finished blocks once and re-renders only the unfinished tail (width is the
  cache key); completed reasoning lines are reused incrementally (`ReasoningCache`: only text after the last newline re-wraps).

### 0.3 Terminal input pipeline
* One loop `poll`s stdin, the SIGWINCH fd and the borgd link, sleeping for `next_timeout` (§0.2). Stdin is read in up to
  8 × 64 KiB chunks per wake and parsed in order (keys, paste, mouse, focus).
* Resize: on SIGWINCH the size is re-read and applied once per wake.
* Wheel: each event queues `clamp(ceil(viewport_h/8), 1, 9)` lines into the easing queue (≤ 160 pending; reversing direction resets it).
* A pointer move only redraws if the hovered target changed.
* A lone ESC is delivered as Esc after 25 ms; under the Kitty protocol Esc arrives undelayed.

### 0.4 Terminal modes (in this order; undone in reverse on exit)
`raw mode` → alternate screen 1049 (default; `BORG_TUI_SCREEN=inline` ⇒ no alternate screen) → hide cursor 25 →
bracketed paste 2004 → mouse 1000/1002/1003 + SGR 1006 → focus change 1004 → cursor `\e[4 q` (steady underline) →
Kitty keyboard push `\e[>31u` (DISAMBIGUATE_ESCAPE_CODES | REPORT_EVENT_TYPES | REPORT_ALTERNATE_KEYS |
REPORT_ALL_KEYS_AS_ESCAPE_CODES | REPORT_ASSOCIATED_TEXT); exit pops it with `\e[<u` (`tui_term::enter_modes`/`exit_modes`).
Key release events are ignored.
`TERM` ∈ {"", dumb, unknown} or `BORG_TUI` ∈ {plain, off, false, 0} ⇒ refuse rich TUI.
Composer cursor shape from `cursor`: underline (default) | bar | block, all *steady*.

---

## 1. Color system

Rule: named colors are **ANSI indices** (respect the user's terminal theme); only `Rgb` tokens are truecolor.
The Ref RGB column for ANSI entries is what `tui_term::reference_rgb` uses when code must compute with them.

### 1.1 Truecolor tokens (`tui_term.grl`)
| Token | RGB | Hex | Use |
|---|---|---|---|
| `BORG_ORANGE` | 255,142,36 | #ff8e24 | brand; assistant label; launch composer left border; selected `›` marker; idle dictation icon |
| `BORG_ORANGE_HOVER` | 255,184,92 | #ffb85c | markdown headings, list markers, quote gutter, keybinding keys |
| `RUNNING_STATUS_PEACH` | 255,132,112 | #ff8470 | running status label resting color (= shimmer stop 0) |
| `SUBAGENT_PURPLE` | 167,139,250 | #a78bfa | subagents, delegation rows, director prompt, team drawer, "to NAME" |
| `WATCH_PURPLE` | 213,126,177 | #d57eb1 | watcher rows/footer token |
| `PEER_PURPLE` | 167,139,250 | #a78bfa | Peer agent rows |
| `SUBAGENT_WAITING` | 110,190,210 | #6ebed2 | waiting subagent roster rows |
| `TODO_ORANGE` | 255,177,76 | #ffb14c | goal status, plan in-progress, to-do footer token |
| `USER_LABEL_BLUE` | 74,163,255 | #4aa3ff | user label; backgrounded tools; shell footer token and menu |
| `USER_TEXT` | 198,228,255 | #c6e4ff | user message body |
| `BACKGROUND_RUNNING_TEXT` | 142,199,255 | #8ec7ff | "Running in background" suffix |
| `MESSAGE_BG` | 22,17,19 | #161113 | chat message band |
| `MESSAGE_HOVER_BG` | 40,30,35 | #281e23 | hovered message/row, selected suggestion, status-row buttons |
| `COMMAND_PANEL_BG` | 31,24,27 | #1f181b | palettes, tooltips, team drawer, back button |
| `COMPOSER_INPUT_BG` | 20,20,22 | #141416 | composer (also picker surface) |
| `SUBAGENT_COMPOSER_BG` | 36,30,56 | #241e38 | composer while a subagent is focused |
| `DIFF_ADDED_BG` | 25,57,39 | #193927 | `+` rows |
| `DIFF_REMOVED_BG` | 67,31,34 | #431f22 | `−` rows |
| `SELECTION_BG` | 45,83,120 | #2d5378 | text selection (fg forced White) |
| scrollbar thumb | 155,165,180 / hover-or-drag 205,214,226 | #9ba5b4 / #cdd6e2 | glyph `▐` |
| settings `PANEL` / `ROW_SELECTED` / `SEGMENT` / `SEGMENT_HOVER` / `MUTED` / `LIST_PANEL` | 28,28,30 / 36,36,40 / 48,48,52 / 72,72,78 / 128,128,134 / 40,40,44 | | settings screen |
| settings rules | 54,54,58 and 44,44,48 | | dividers |
| sign-in `MUTED` / `ACCENT` / `FIELD` | 140,140,148 / 255,155,104 / 36,36,40 | | sign-in view |

Derived message badge colors (`message_badge_colors`: bg = 84% MESSAGE_BG + 16% accent; text = 38% accent + 62% white, truncated):
user → bg (30,40,56) text (186,220,255); borg → bg (59,37,21) text (255,212,171); director/agent prompt (accent SUBAGENT_PURPLE) → bg (45,36,55) text (221,210,253).

### 1.2 ANSI roles
| ANSI | Ref RGB | Roles |
|---|---|---|
| DarkGray (8) | 100,100,100 | gutters `│ ┊`, timestamps, footer hint separators, muted hints, table rules, placeholder, `… N more lines`, image captions |
| Gray (7) | 170,170,170 | footer text, status `·` separators, reasoning text (italic), context status, hint keys |
| White (15) | — | primary text, tool names (bold), hovered interactive text |
| LightGreen (10) | — | diff `+` marker, "manual approvals", copy-notice bg (fg Black, bold) |
| LightRed (9) | — | diff `−` marker, failed tools, errors, "full access", offline status, recording ■ |
| Red (1) | — | failed/interrupted glyph, " · User interrupted" suffix |
| Yellow (3) | — | approvals/waiting, "auto approvals", context ≤ 20 % left, dictation installing/transcribing, warning notices |
| LightYellow (11) | — | fast/ultrafast tier status, composer attachment/paste tokens (bold) |
| LightMagenta (13) | — | effort and billing status (one shared color, deliberately not graded) |
| LightCyan (14) | — | inline code (bold), hovered link (underlined), diagnostic hints |
| LightBlue (12) | — | links (underlined) |
| Cyan (6) | — | `◌ responding`, JSON keys |
| Blue (4) | — | diagnostics `●` (other severities) |

### 1.3 Themes
There is exactly **one** built-in theme (`Theme::builtin`). User-overridable tokens (`agent.toml`, Settings → "Names & colours",
`#RRGGBB` validated, live swatch preview): `user_label` "user", `assistant_label` "borg", and `colours` =
[user label #4aa3ff, user message #c6e4ff, assistant label #ff8e24, assistant message #ffffff] (also settable as
`user_label_color`, `user_message_color`, `assistant_label_color`, `assistant_message_color`). The labels are applied;
the colours are stored and previewed in Settings, but the transcript renders with the built-in accents.

### 1.4 Animated colors
* **Sunburst shimmer** (`sunburst_color`): 3-stop gradient (255,132,112) → (255,168,64) → (255,222,120); intensity =
  raised cosine `0.5·(1+cos(π·d/hw))` around a moving crest; text bold. Tool rows: half-width 5.0, padding 10 cells,
  pass 2000 ms then rest one pass (interval 4000 ms). Status label: half-width 3.75, pass 3555 ms (2000·16/9), interval 4740 ms (×4/3).
* **ultrathink rainbow** (Claude models that honour it only): per-letter (235,95,87) (245,145,70) (240,200,80)
  (120,200,120) (95,165,235) (125,120,225) (190,115,210), bold; crest half-width 3, padding 3, pass 1600 ms,
  interval 2400 ms, lift `c + (255−c)·k·0.8`. Hint text: "Deeper reasoning requested for this turn".
* **Hover lift** for arbitrary fg (`hover_lift`): DarkGray→Gray, Gray→White, each dark ANSI color (Red…Cyan) → its light twin.
* **Splash** "BORG" glitch letters cycle Cyan/White/Red/BORG_ORANGE over 12 frames × 110 ms.

---

## 2. Screen layout (alternate screen)

Vertical chunks (`tui_widgets::compute_layout`), full width, `horizontal_margin` default 0 (0–40):

```
row 0..        transcript viewport              [2-col scrollbar gutter on the right]
               queued-input group (0 or N rows)
1 row          STATUS ROW   (bg Reset)          [↓ Jump to bottom] [← director] right-aligned
composer_h     COMPOSER     (COMPOSER_INPUT_BG, pad row above and below the text)  [dictation 6 cols, right of first text row]
1 row          FOOTER       (bg Reset)          key hints left · metadata right
```
* composer height = clamp(lines, cursor_row+1, 1..`composer_max_height` (default 8, 3–30)) + 2 pad rows.
  Prompt marker `" › "` (White); `" ! "` when an approval is pending. No borders (launch screen: left border
  BORG_ORANGE only, centered).
* Placeholders (DarkGray; SUBAGENT_PURPLE when a subagent is focused and nothing needs attention):
  idle "Message Borg…", running "Redirect the current task…" (`steer_active`) / "Queue a follow-up…" (queue),
  approval "Allow · Y   Deny · N", launch "".
* Tool-run (accordion) viewport = clamp(transcript_h/4, 3, 15) rows.
* Wide content: sticky header (tool or run header pinned to first visible row; hover bg MESSAGE_HOVER_BG).
* `show_footer=false` hides the footer row. Settings modal: max 140×44, min height 12, sidebar 18 cols.

### 2.1 Status row (left → right, separator `" · "` in Gray, each value its own span so only the value underlines)
1. **Session status**: glyph + label + elapsed (≥ 1 s); resting `RUNNING_STATUS_PEACH` with shimmer while running, Yellow `●` on
   approval, LightRed offline; hover (only when actionable) → White **bold+underline**; click = interrupt while running, else the
   tooltip as a notice.
2. **Agents**: `⠋ N subagent(s)` | `◔ N waiting` | `● N inactive` in SUBAGENT_PURPLE (glyph bold); hover → White bold underline; click toggles team drawer.
3. **Goal**: `▶ active /goal` / `▮▮ paused|blocked|usage limit reached|token budget reached /goal` in TODO_ORANGE (hidden when complete);
   hover → White bold underline + tooltip (objective); click = pause/resume toggle or goal actions; **right-click = clear goal**.
4. **Model** (Gray) → click model picker. 5. **Effort** (LightMagenta) → effort picker. 6. **Fast tier** (LightYellow) → click toggles fast.
7. **Permission** ("manual approvals" LightGreen / "auto approvals" Yellow / "full access" LightRed) → access picker.
8. **Context** (Gray; Yellow when ≤ 20 % left) → hover tooltip "N used of M window [· K cached] · …", click shows it as notice.
9. `director NAME` / `to NAME` (SUBAGENT_PURPLE bold) when relevant.
Interactive hover style everywhere: `interactive_style` = fg White + BOLD|UNDERLINED, else resting color.
Segments drop by priority to fit left of the right buttons. Right buttons: `↓ Jump to bottom` (Gray on MESSAGE_HOVER_BG) and
`← director` / `← NAME` (subagent focused) / `← Back to thread` (inspector) (SUBAGENT_PURPLE bold on COMMAND_PANEL_BG); hover White bold underline on MESSAGE_HOVER_BG.

### 2.2 Footer
Left: context key hints (`action key` pairs, DarkGray action, Gray key, ` · ` DarkGray), e.g. idle `commands / · files @ · resume ctrl+r · keys ?`;
the `keys ?` pill opens the command palette. `key_hints=false` hides them. The launch screen shows `commands / · palette menu tab or ?` instead.
Right-aligned metadata: `billing · N shells · N watchers · N to-dos · cwd · branch · ↑N · ↓N · ⚙`.
billing LightMagenta (click → provider settings), shells USER_LABEL_BLUE (click → shell menu), watchers WATCH_PURPLE (click → watcher table
WATCHER STATE EVENTS; click a running row stops it), to-dos TODO_ORANGE (click → plan tooltip), cwd Gray (click → directory picker, `/dir`),
branch (dirty: click = commit+push with helper model; clean: git picker), `↑N` click = push, `↓N` click = pull, `⚙` DarkGray (click = settings);
all hover-underline. The path is never ellipsized; settings, watchers, billing, then git drop first.

### 2.3 Copy/notice line
Copy notices: `"  {notice}  "` Black on LightGreen bold, 5 s. Other notices Gray (Yellow for warnings) in the footer.

---

## 3. Components

### 3.1 Chat messages
```
                                   ← blank row, bg MESSAGE_BG (hover MESSAGE_HOVER_BG)
  ▌ borg ▐  claude-opus-5-5 high  14:03      ← "▌"/"▐" fg=accent bg=badge_bg; label bold badge_text; meta DarkGray
  body markdown, 2-col left pad
    ◌ responding                              ← Cyan, while the reply streams
                                   ← blank row, same bg
```
User = USER_LABEL_BLUE/USER_TEXT; director/agent prompt = SUBAGENT_PURPLE; notices Gray (no badge, DarkGray time); errors LightRed.
Time format `HH:MM`.

### 3.2 Tool rows ("cards") — collapsed (default)
One row: `"  " + "HH:MM  " + glyph + " " + name(padded to 9) + "  " + detail + [" · suffix"]` then right-aligned
`outcome  elapsed` + 1-col margin. Over-long detail ends with `…`. Nested rows (inside a run) omit the time.
* Glyph by state: running `◇` (replaced by spinner frame while animating), backgrounded `↗` (USER_LABEL_BLUE),
  interrupted `■` (Red), failed `!` (Red). Finished glyph by kind: Reasoning `◦`, Delegation `◆`,
  Read/List/View/Open/Inspect/Fetch `≡`, Search/Find/Grep `⌕`, Write/Edit/Update/Create/Delete/Remove/Apply/Rename/Move `◈`,
  Run/Wait/Send/Stop/Build/Test `›`, else `✓`.
* Name style: White bold; failed LightRed bold; interrupted keeps the White name with suffix ` · User interrupted` (Red);
  backgrounded USER_LABEL_BLUE bold with suffix ` · Running in background` in BACKGROUND_RUNNING_TEXT; Delegation SUBAGENT_PURPLE bold;
  Reasoning Gray bold italic. Lifecycle rows (non-call): Agent SUBAGENT_PURPLE (Peer PEER_PURPLE), Watch WATCH_PURPLE, Error LightRed.
* Gutter/glyph DarkGray; Gray when hovered. Hover tints the summary rows with MESSAGE_HOVER_BG.
* Elapsed: whole seconds only, hidden < 1 s (`3s`, `1m 05s`, `2h 07m`). Rows always clip to one row (`wrap_action_rows` is stored but not applied).
* Right-click opens the action menu (§4).

### 3.3 Tool rows — expanded
Body lines under the header with gutter `"  │ "`, DarkGray. Input then output (Code Mode `runtime_exec` in the inspector: output first, with `  Output` / `  Source`
labels). Body renderer by view language: `command`/`text` plain White, `json` tree
(keys Cyan, strings White, numbers/bools Yellow, null/{}/[]/"" DarkGray), `diff`/`patch`/`udiff[:lang]` diff (§3.6),
`diagnostic(s)`/`lsp` (§3.8), `reasoning` (§3.4), else syntax-highlighted code (§3.7).
Inline diff preview capped at **18 rows** then `… N more lines` (DarkGray).
Click behaviour from `tool_click_inline`: false (default) opens the tool inspector (the item re-rendered expanded; `← Back to thread`
button or Esc returns), true toggles expansion in place. Defaults: `diff_expansion` expanded | collapsed | until_next_action
(default until_next_action), `auto_expand_tools` false, `auto_expand_thinking` false.

### 3.4 Tool runs / action runs (accordions)
Consecutive tool rows group under a header `▸ ` (collapsed) / `▾ ` (expanded) + `HH:MM · ` + status glyph + `N actions` (White bold);
`" · ↑ scroll"` when scrolled. Expanded run is a nested viewport (§2) that scrolls independently; the first visible tool header
sticks. Same-type actions inside a run group under their own action-group header.

### 3.5 Thinking / reasoning blocks
Row = Reasoning tool row (`◦`, Gray bold italic name). Body: Gray **italic**, list bullets `• - *` stripped, `**` removed,
single blank line between paragraphs, leading/trailing blanks dropped; `**Title**` thoughts get their own parse. Collapsed
by default; live summary keeps a bounded tail of recent thinking while full text stays expandable. Click = inspect/expand,
right-click = action menu (Copy details).

### 3.6 Diff rendering
* Unified (default) when width < 120 or the diff isn't two-sided; **split** when width ≥ 120, both sides change and the panes fit:
  panes separated by `" │ "` DarkGray on Reset.
* Unified row gutter: `"{old:>w} {new:>w} │ {marker} "` (w = max(digits, 4)); without hunk headers just `"{marker} "`;
  compact gutter (`compact_diff_lines`): `"{new_or_old:>w}│ "` with w = digits of the largest number.
  Marker `+` LightGreen bold on DIFF_ADDED_BG, `−` (U+2212) LightRed bold on DIFF_REMOVED_BG, context `' '` DarkGray; row bg fills full width.
* Continuation of a wrapped row uses `┊` in place of the marker column (copy rejoins on `┊`).
* Syntax highlight inside diffs with the file extension from `+++`/`*** Update File` path; unhighlighted text Gray.
* Hidden lines: git extended headers, `--- `, apply_patch control lines (`*** Begin Patch`, `*** End Patch`, `@@`, `*** End of File`).
  A new file in a multi-file diff prints its path (DarkGray).
* Syntax colors: `base16-ocean.dark` foregrounds (`tui_term::SYNTAX_*`), TS/TSX via JS grammar, custom TOML grammar.

### 3.7 Code blocks
Gutter `"{n:>digits} │ "` DarkGray; wrapped continuation `"{pad} ┊ "` (copy rejoins); **wrap, never clip** (clipping loses
copyable bytes); empty block renders `"  · │ "`. Language = first word of the fence, trimmed of `{}.`, lowercased; `lang:src` routes diffs.

### 3.8 Diagnostics
`×` LightRed (error), `▲` Yellow (warning), `·` LightCyan (hint), `●` Blue (anything else); marker bold, message in same color.

### 3.9 Markdown (block + inline)
| Element | Rendering |
|---|---|
| H1 | BORG_ORANGE_HOVER bold+underline |
| H2 | … bold |
| H3 | … bold+italic |
| H4–H6 | … italic |
| paragraph | base color; soft break = space (user messages keep line breaks) |
| bullet | `• ` (depth n indents 2n spaces) BORG_ORANGE_HOVER bold |
| ordered | `N. ` same style, numbering continues |
| blockquote | gutter `"│ "`×depth BORG_ORANGE_HOVER, text Gray italic |
| rule | `─` × min(width,48) DarkGray |
| bold / italic / strike | BOLD / ITALIC / CROSSED_OUT |
| inline code | LightCyan bold |
| link | LightBlue underline; hover LightCyan underline; click opens it in the browser (when a display is present), else copies the URL |
| table | box rules `┌┬┐ ├┼┤ └┴┘ │ ─` DarkGray, header row bold, cell padding 1, alignment honoured, column widths binary-search fitted; too narrow ⇒ stacked `Header: value` blocks |
| HTML | passed through as text |

### 3.10 Plan / goal cards
Items: completed `✓` DarkGray + crossed-out text; in-progress `●` TODO_ORANGE bold (text too); pending `○` White bold;
blocked `⊘ blocked ·` Yellow + Gray text; awaiting review `◇ awaiting review ·` SUBAGENT_PURPLE + Gray text. Collapsed card shows
≤ 5 items around the first open one plus `+ N more`; `+ N more` / `− show less` toggles expansion.

### 3.11 Image attachments
* **Composer chips**: inline tokens `[Image N]` / `[Pasted Text N]` rendered LightYellow bold; Backspace at a token's end deletes
  the whole token + its attachment; pasted text > 1000 chars collapses into a `[Pasted Text N]` token.
* **Transcript tiles**: graphics protocol (Kitty/iTerm2/Sixel) when available: tile = width−4, rows by aspect, ≤ 24 rows;
  else half-block `▀` glyph tile (fg top pixel, bg bottom pixel, Lanczos3). Caption below in DarkGray.
  Clipboard images ≤ 50 MiB. While wheel-scrolling with graphics, image re-placement settles 80 ms after the last wheel.

### 3.12 Dictation button / waveform
6-col button at the right of the composer's first text row. Idle: mic icon (Nerd `󰍬` U+F036C / `🎤`) BORG_ORANGE bold;
installing/transcribing `" ...  "` Yellow; recording `"  ■   "` LightRed; hover inverts (fg Black, bg = state color, bold).
The TUI draws no waveform (the capture HUD does, §7.6). Click = toggle dictation (or opens the dictation setup until
`[dictation] enabled`). Models: parakeet-v2 (default, ~609 MB), parakeet-v3 (~644 MB), lightweight (~582 MB);
accelerators auto / nvidia (CUDA 12, ~891 MB) / vulkan (~35 MB).

### 3.13 Team drawer (subagent switcher)
Opens upward from the agents status segment (hover or click). Width = max(table width + 2, title + 4), clamp min(30, cols)..min(96, cols);
height rows+3. Block: ALL borders DarkGray, bg COMMAND_PANEL_BG, title `" Team · N working [· M waiting] "` SUBAGENT_PURPLE bold.
Header row `AGENT MODEL EFFORT MODE STATE COST` DarkGray bold. Row marker `1`…`9`,`0` (shortcut index); `› ` marks the focused row past the tenth.
Row style: hovered Black on SUBAGENT_PURPLE bold; focused SUBAGENT_PURPLE bold; waiting SUBAGENT_WAITING; else White.
Column caps: name 34 (≥ 12), model 20 (≥ 5), effort 8, state 17, cost 24; drop order when narrow: mode, effort, cost, state.
Inactive agents collapse into one header row (click toggles). Wheel scrolls rows. Focused subagent: composer
SUBAGENT_COMPOSER_BG, placeholder purple, status `to NAME`, `← director` button.

### 3.14 Pickers / command palette / suggestions
Panels: White on COMMAND_PANEL_BG, DarkGray ALL border. Slash suggestions and `@` file mentions are popups above the composer: selected row
` › ` BORG_ORANGE + text White on MESSAGE_HOVER_BG, others `   ` + Gray.
Command palette (Tab/`?` on empty composer, Ctrl+K, Ctrl+P) sections: **Commands** (§6), **Keybindings** (reference rows, Enter just closes).
Typing filters; `pinned_models` are listed first (section "Pinned") in model pickers.

### 3.15 Scrollbar
Thumb `▐` in the rightmost column of a 2-col gutter right of the transcript; thumb height = max(6, track²/content), min(track); position
proportional to scroll/scroll_max. Hidden when content fits.

### 3.16 Key-hint badges (click targets by keyboard)
Not implemented: there are no keyboard click-target badges. `key_hints` (default true, Settings → "Shortcut numbers") only shows or hides the footer key hints (§2.2).

### 3.17 Settings / sign-in
Sections: Agent, Helper models, Providers, Models, Transcript, Names & colours, Appearance, Notifications, Capture, System.
Selected nav BORG_ORANGE bold on ROW_SELECTED with a `▌ ` marker, segments SEGMENT/SEGMENT_HOVER, pending edits expire 3 s. Sign-in: QR
(half-block Dense1x2, 1-module quiet zone), link chunks, device code, paste field on FIELD bg; max width 100.

---

## 4. Mouse interaction matrix

Click = press and release on the same cell with no drag in between. Priority top→bottom; first match consumes.

| Gesture | Target | Action |
|---|---|---|
| move | anything | update `hover`; redraw only on change; under an overlay only that overlay's own targets hover |
| L click | settings / resume pill | open settings / resume picker |
| L click | dictation button | toggle dictation (or dictation setup) |
| L click | team drawer row | focus that child / director; inactive header toggles |
| L click | queued-input header | expand/collapse pending prompts |
| L click | `← director` / `← Back to thread` | focus the director / close inspector |
| L click | `↓ Jump to bottom` | scroll 0, follow tail |
| L click | status label (running) | interrupt focused session |
| L click | agents · goal · billing · shells · watchers · to-dos · model · effort · context · fast · permission · branch · ↑ · ↓ · cwd · ⚙ · `keys ?` | see §2.1/§2.2 |
| L click | picker option | select + run |
| L click outside open menus | — | close team drawer / menus |
| L press | scrollbar track | jump: thumb centered on pointer (offset = (thumb_h−1)/2), start thumb drag |
| L press | scrollbar thumb | start drag keeping grab offset |
| L drag | thumb | scroll so the thumb follows the pointer (cancels easing) |
| L press+drag | composer | caret to point, select by drag; release copies if `auto_copy` (default false) |
| L press+drag | transcript | text selection (bg #2d5378, White), autoscroll 2 lines/50 ms at top/bottom edge; release copies if `auto_copy` (native clipboard, OSC 52 over SSH) |
| L click | link | open in the browser (`xdg-open`/`open`) when a display is present, else copy the URL |
| L click | tool run / action group header | toggle accordion |
| L click | tool / diff / thinking / plan / agent-message row | a delegation opens that child's thread; else inspector (default) or inline toggle (`tool_click_inline`) |
| L click | user / assistant / error / notice message | copy it |
| R click | goal status | clear goal |
| R click | entry | action menu: "Send to background" (running foreground tool), "Copy message" / "Copy goal" / "Copy details" (tool, diff, thinking), "Expand"/"Collapse", "Rewind to checkpoint" (when a checkpoint precedes it) |
| wheel | over picker | scroll 3 rows |
| wheel | over team drawer | scroll 1 row |
| wheel | over watcher / shell menu | consumed |
| wheel | over expanded run viewport | nested scroll, 3 lines/event; at its edge the wheel falls through to the transcript |
| wheel | transcript | lines/event = clamp(ceil(viewport_h/8), 1, 9) × repetitions; queued, ≤ 160 pending, eased (ceil(remaining/8) clamped 1..8 lines per 16 ms frame); up = unfollow tail; down at 0 = follow tail; within 2 viewports of the top loads older history |
| Shift+drag | anywhere | bypass app: terminal-native selection |
| double-click (≤ 400 ms, same cell) | transcript/composer | select word; copy if `auto_copy` |
| triple-click | transcript/composer | select line; copy if `auto_copy` |
| middle-click | — | not handled (terminal paste) |

Hit-testing invariants: status-row targets stop at the right buttons' left edge; overlays occlude targets under them.

---

## 5. Keyboard & Kitty protocol

Bindings are fixed (`handle_key`/`handle_char` in `tui_app.grl`); there is no keybinding config. Super is Cmd on macOS.

| Action | Keys | Behaviour |
|---|---|---|
| send | Enter | submit (`/cmd` runs); during a turn steers (`steer_active`, default true) or queues |
| palette | Tab or `?` (empty composer), Ctrl+K, Ctrl+P | open command palette; Tab in the slash popup completes the selected command |
| newline | Shift+Enter, Alt+Enter, Ctrl+J, raw LF | also any Enter with Shift/Alt (not Ctrl) even with extra protocol bits |
| interrupt | Esc | see Esc ladder below |
| clear_or_exit | Ctrl+C | see Ctrl+C ladder |
| exit | Ctrl+D | close view; work continues |
| paste | Ctrl+V, Alt+V | read clipboard (image ⇒ `[Image N]`, text ⇒ insert or `[Pasted Text N]`); bracketed paste also accepted |
| dictate | Super+V | toggle dictation |
| copy | Ctrl+Shift+C; `y` with a transcript selection and empty composer | copy selection, else last assistant response |
| find | Ctrl+F | find-in-thread (Enter next, Shift+Enter previous, Esc close) |
| settings / resume | Ctrl+, / Ctrl+R | open settings / resume picker |
| expand | Ctrl+O | expand/collapse the focused entry |
| scroll_up / scroll_down | PageUp / PageDown | 8 lines |
| approve / deny | y (once) / a (session) / n or Esc (deny) | when an approval is pending |
| undo / redo (composer) | Ctrl+Z / Ctrl+Y, Ctrl+Shift+Z (also Super) | checkpoint history, 200 steps, typing coalesced within 2 s |

Fixed bindings:
* **Ctrl+C ladder**: (1) composer or transcript selection = copy; (2) two Ctrl+C presses within **1 s** = quit;
  (3) composer non-empty ⇒ clear it ("Prompt cleared"); (4) turn running or prompt pending ⇒ interrupt; (5) idle ⇒ "Press Ctrl-C again to exit".
* **Esc ladder** (first match): pending approval ⇒ deny → close watcher/shell menu → pop top overlay/picker → close find →
  dismiss slash/`@` popup → close team drawer → close inspector → clear composer selection → clear transcript selection →
  interrupt the running turn (or pending prompt/upload).
* With the team drawer open: bare `1..9,0` focus that roster row.
* Composer navigation: Ctrl/Alt+←/→ word, Ctrl/Alt+↑/↓ visual line, Cmd/Super ←/→ line start/end, Cmd ↑/↓ doc start/end,
  Home/End line, Ctrl+Home/End doc, Alt+B/F word, Ctrl+A select all, Ctrl+E line end; movement keys with Shift extend selection.
* Deletion: Ctrl+Backspace / Ctrl+W / Ctrl+H / Alt+Backspace = previous word; Ctrl+Delete / Alt+Delete / Alt+D = next word;
  Cmd+Backspace / Ctrl+U = to line start.
* Up: slash list prev → recall pending prompts (blank composer) → history previous when caret on first row → move up.
  Down: slash list next → history next → move down.
* Inspector: Esc returns. Pickers: ↑/↓/Tab, Ctrl+P/Ctrl+N move, PgUp/PgDn/Home/End, type to filter, Backspace, Enter, Esc.
* Character insertion requires no Ctrl/Super/Meta (Alt+char allowed for layouts).
* **`@` file mention**: `@` at word start opens an inline popup (same widget as slash suggestions) of workspace files
  (breadth-first walk of the cwd skipping `.git`, `target`, `node_modules` and similar, ≤ 20 000 entries; ranked basename prefix,
  substring, then fuzzy; ≤ 50 results); Enter inserts `@relative/path ` as plain text; Esc dismisses.
* Composer draft persists to `<data dir>/drafts/<session-id>-<fnv1a(cwd)>.draft` (atomic tmp+rename), saved 1 s after the last edit,
  with text, attachments and token markers; restored into an empty composer on resume.

---

## 6. Slash commands

### 6.1 Commands (palette order, `tui_chrome::slash_commands`)
| Command | Help text | Notes |
|---|---|---|
| `/help` | open commands and keybindings | = palette |
| `/settings` | open settings | |
| `/resume` | resume a saved Borg session | resume picker |
| `/new` | start a fresh session here | |
| `/model [MODEL[@EFFORT]]` | choose the model | picker (pinned first); `refresh` refetches the catalog; `@agent MODEL` configures a team agent |
| `/effort` | choose reasoning effort | |
| `/access` | choose approvals and sandbox access | |
| `/fast [on\|off]` | choose a speed tier the model offers | |
| `/ultrafast [on\|off]` | ultrafast tier, where the model offers it; on\|off | |
| `/dir [PATH]` | start a new session in another directory | no PATH = directory picker |
| `/cd` | alias for /dir | |
| `/find` | find text in this thread | |
| `/rewind` | rewind to an earlier message | checkpoint picker |
| `/copy` | copy the last assistant message | |
| `/export` | export this session transcript to Markdown or JSON | |
| `/clear` | clear conversation context | clears the local transcript view ("Transcript cleared") |
| `/compact` | compact the current conversation context | |
| `/goal [text\|pause\|resume\|clear]` | view or update the durable goal | bare = goal actions |
| `/plan [ITEM]` | view or update the durable plan | ITEM adds an item |
| `/agents` | view and steer subagents | opens the team drawer |
| `/main` | return to the current director thread | |
| `/director [TEXT]` | send text to the current director thread | bare = focus the director |
| `/promote [TARGET]` | make the focused agent (or TARGET) team director | |
| `/mcp` | view MCP servers and tools | |
| `/lsp` | view language server support | |
| `/extensions` | view the live Blu extension runtime | |
| `/remote` | share this chat in Borg Remote | |
| `/pair` | pair a phone or another machine | pairing QR |
| `/dictation` | start or stop local dictation | |
| `/doctor` | diagnose providers, daemon and terminal | points to `borg doctor` |
| `/usage [codex\|claude\|gemini]` | view account limits and session usage | `/usage reset …` also accepted |
| `/login [PROVIDER\|cancel]` | switch subscription / API key billing | opens provider settings |
| `/connect [PROVIDER]` | manage provider connections | opens provider settings; with PROVIDER starts sign-in |
| `/queue TEXT` | send after the current turn finishes | |
| `/steer TEXT` | send now and redirect the current turn | |
| `/team [MSG]` | view subagents, or steer the running ones | bare = team drawer; MSG broadcasts to the team |
| `/background` | send the currently running action to the background | |
| `/interrupt` | interrupt the current turn | |
| `/quit` | close this view; active work continues | |
| `/exit` | alias for /quit | |

### 6.2 Aliases and unlisted commands
Aliases: `/keys` (= `/help`), `/sessions` (= `/resume`), `/thinking` (= `/effort`), `/undo` (= `/rewind`), `/status` (= `/usage`),
`/todo`, `/todos` (= `/plan`), `/dictate` (= `/dictation`), `/broadcast MSG` (= `/team MSG`), `/bg` (= `/background`), `/stop` (= `/interrupt`).
Unlisted: `/redo` (restores the last rewound checkpoint), `/focus [main|director|TARGET]`, `/icons`.

### 6.3 Matching and unknown commands
Prefix match on the first token, no whitespace yet; the palette lists only the commands above. An unknown command shows
"Unknown command /x".

---

## 7. `borg capture` — first-party extension specification

### 7.1 Shape
* Binary `borg-capture` (first-party extension, own process; `borg capture` runs it; bind it in the compositor, e.g. `bind = , mouse:276, exec, borg capture`).
  It never links the agent loop. All session work goes through **borgd**.
* Subcommands/flags: `stop`, `cancel`, `status`, `doctor`; `--mode auto|still|multiframe`, `--target WORKSPACE|PATH|ID-prefix`,
  `--session UUID`, `--hold-button forward|back|none`, `--hold-threshold-ms`, `--region-confirm|--no-region-confirm`,
  `--multiframe-target full|window`, `--fps`, `--max-frames`, `--no-dictation`, `--no-hud`, `--delivery steer|queue`,
  `--context-file`, `--context-command`, `--dir`, `--note TEXT`, `--dry-run`, `--json`.
* Config `$XDG_CONFIG_HOME/borg/v2/agent.toml [capture]` (precedence: flags > `BORG_CAPTURE_SCREENSHOT_COMMAND|SOUNDS|NOTIFICATIONS` env > config > defaults;
  wrong-typed keys are ignored, numbers clamp): mode auto, hold_button forward, hold_threshold_ms **260** (100–2000), region_confirm true,
  multiframe_target full, multiframe_fps **4** (1–10), multiframe_max_frames **8** (2–16), multiframe_max_duration_secs **10** (1–30),
  dictation true, delivery steer|queue (default from top-level `steer_active`: true ⇒ steer), sounds true, notifications true, hud true,
  scroll_switch global|hud_only|off (global), context_max_age_secs 15, screenshot_dir `~/Pictures/Screenshots`, screenshot_command,
  target_workspace, target_session, context_file, context_command.

### 7.2 Single-instance toggle
Runtime dir `$XDG_RUNTIME_DIR/borg/capture/` (fallback `/tmp/borg-capture-<uid>/`). `capture.lock` (flock, non-blocking) + `control.sock`
(JSON-lines, 200 ms exchange timeout). Request `{"action":"toggle|stop|cancel|status"}` → `{"ok":true,"phase":P,"action":A}`
with P ∈ starting|capturing_still|capturing_multiframe|recording|transcribing|delivering:
`stop|toggle` while recording → `stopping_dictation`; while multiframe → `stopping_multiframe`; `toggle` while still-selecting →
`cancelling_still`; `cancel` → `cancelling`; else `busy`. A second invocation first tries `toggle`; if the lock is held but the socket
is not yet up it waits 30 ms and retries once, then fails "another `borg capture` is already starting". Lock + socket are released
**before** the 1350 ms "Sent" linger so the next press starts instantly.

### 7.3 State machine
```
start ─┬─ start borgd if its socket does not answer
       ├─ spawn: dictation.ensure (warm GPU)   ─┐  (parallel)
       ├─ spawn: sessions.list (rank targets)   ─┤
       ├─ spawn: focused window (niri msg -j focused-window, 250 ms; niri only)
       └─ classify (mode=auto & hold device present):
            button not down at start → STILL
            poll every 10 ms; released before threshold → STILL; held ≥ threshold → MULTIFRAME
STILL: region select (custom screenshot_command {dir}/{output} | dms screenshot region --json [--no-confirm] | slurp→grim -g | grim);
       cancel/Ctrl-C kills the tool; "cancelled"/empty ⇒ exit silently
MULTIFRAME: frame every max(1000/fps, 80) ms → burst-YYYYmmdd-HHMMSS/frame-NNN.jpg (jpg q88; dms full|window or grim);
       in mode=auto with evdev release: delay BurstStart cue/notification until frame 2 starts; if button is already released
       with ≤1 frame (and not IPC-stopped), delete burst dir and fall back to STILL (region selection);
       stop when: button released (evdev, polled ≤ 15 ms) | control stop | max duration; cancel ⇒ delete burst dir & exit;
       subsample to max_frames evenly, keeping first and last
RECORD (if dictation & no --note): decode thumbnail + start recorder + start HUD first; drain stale stop_dictation;
       then cue RecordStart & arm Recording phase; wait stop(toggle/second click) | cancel(right-click/✕/Ctrl-C);
       wheel cycles targets (global evdev unless pointer over HUD; hud_only ⇒ HUD wheel only; off ⇒ click only); cue ScrollTick;
       targets: --session pins exactly one; else ranked sessions then "New session" in the top target's cwd; with --target naming a
       directory and no attached session, "New session" there comes first
TRANSCRIBE: cue RecordStop; HUD Transcribing; "empty" ⇒ ""; error ⇒ HUD Error 1600 ms, fail
DELIVER: HUD Sending; build prompt; session.prompt; if target has 0 attached viewers open terminal attached to `borg --session <id>`; cue Delivered; HUD Sent 1350 ms (or notify-send "Sent to Borg")
failure anywhere: cue Error + critical notification; on delivery failure the transcript is copied to the clipboard (wl-copy) and the screenshot path reported
```
Prompt text (exact): transcript, or "Captured screenshot for review." / "Captured a N-frame sequence (S.SSs) for review.";
then (only if multiframe, any state snapshot, or hook output) `\n\n[Capture context]` with lines `- Sequence: …`, `- Window: app — title`,
`- State file: PATH`, `- State: JSON`, `- Frames:` `  i. +S.SSs (name)[ — state]`, `- Hook context:\n…`. Context file =
`--context-file` or `<target cwd>/.borg/capture-context.json`, ≤ 32 KiB, ignored when older than max age, JSON compacted.
Context command: `sh -c`, 2 s timeout, ≤ 16 KiB stdout, env `BORG_CAPTURE_MODE|DIR|FILES|TARGET_SESSION|TARGET_WORKSPACE|TARGET_CWD|WINDOW_APP_ID|WINDOW_TITLE`.
Attachments: canonical absolute frame paths, chronological.

### 7.4 borgd local IPC used by capture
Socket `$BORG_SOCKET`, else `$XDG_RUNTIME_DIR/borg/borgd.sock` (fallbacks `/run/user/<uid>/borg/borgd.sock`, `/tmp/borg-<uid>/borgd.sock`);
JSON-lines request/response, each request `{"id":N,"method":M,"params":{…}}`. If the socket does not answer, capture starts `borgd`
(beside itself or on PATH, `BORG_CAPTURE_BORGD_BIN`) detached.

| Method | Params | Result |
|---|---|---|
| `sessions.list` | capture sends `{"live":true,"top_level_first":true,"match":"WORKSPACE\|PATH\|ID-prefix"?,"session":UUID?}`; borgd reads only `include_subagents` (default true) | `[{session_id, parent_session_id, workspace_label, cwd, title, status (awaiting_approval\|working\|idle), pending_approval, attached_viewers, last_focus_at, activity_at, latest_prompt, latest_response, …}]` sorted attached → `last_focus_at` → activity → id |
| `session.create` | `{cwd, title?, provider?, model?}` | `{ok, session_id}` ("New session" target) |
| `session.prompt` | `{session_id, message_id (UUID, idempotent; capture uses v7), text, attachments:[abs paths], delivery:"steer"\|"queue"}` | `{ok:true, duplicate, seq, session_id, attached_viewers, pending_prompts}`; capture retries up to 3× (10 s each) with the same message_id, borgd dedups |
| `dictation.ensure` | `{}` | `{ready, missing, …}` (warms the shared Parakeet runtime when ready) |
| `dictation.start` | `{}` | `{recording_id}` then **stream** `{"event":"level","value":0..1}` every ~33 ms |
| `dictation.stop` | `{recording_id}` | `{text}` (trimmed); an empty recording is an error, which capture maps to "" |
| `dictation.cancel` | `{recording_id?}` | `{ok}` |

Ranking (capture side, `rank_targets`): match filter (UUID prefix, workspace name case-insensitive, cwd exact after `~` expansion, cwd
basename case-insensitive) → only top-level sessions when any match → attached viewers first → most recent **human** `last_focus_at`
(never advanced by agent output) → `activity_at` → session_id. HUD item status (`hud_status`): pending approval ⇒ "approval" (attention);
0 viewers ⇒ "running" if working else "detached"; running ⇒ running; failed ⇒ "failed" (attention); stopped ⇒ "stopped" (detached); else "idle".
Previews strip any `[Capture context]` block and collapse whitespace. Level formula borgd emits: last 40 ms (1280 B, 16 kHz s16le mono)
RMS → `sqrt(rms·6.5)` clamped 0..1.
Without borgd, capture records and transcribes in-process (`ffi_media`).

### 7.5 Native helpers (`native/borg_capture_wl/`, located beside `borg-capture` or via `BORG_CAPTURE_*_BIN`)
* **`borg-evdev` (tap/hold + global wheel, C)**: Enumerate `/sys/class/input/event*`; hold devices = `device/capabilities/key`
  has BTN_EXTRA **0x114** (forward) or BTN_SIDE **0x113** (back); wheel devices = `capabilities/rel` has REL_WHEEL **8**
  (sysfs MSB-first hex words). Open `/dev/input/eventN` `O_RDONLY|O_NONBLOCK`; pressed state via `ioctl(EVIOCGKEY(96))`
  (`(2<<30)|(96<<16)|('E'<<8)|0x18`) — **never grab** (`EVIOCGRAB` would steal the button from the compositor bind). Wheel:
  read `input_event`s, `EV_REL(2)/REL_WHEEL(8)`: value > 0 ⇒ −1 (previous), < 0 ⇒ +1; drain once at open.
  Prints JSON lines `{"btn":"extra|side","down":bool}` (on change) and `{"wheel":±1}` on stdout; exits on stdin EOF.
  Permission: user in `input` group or a udev `uaccess` rule; `borg-evdev --doctor` (run by `borg capture doctor`) reports missing access.
* **`borg-capture-hud` (C: libwayland-client, wlr-layer-shell via wayland-scanner, cairo + Pango)**: reads NDJSON state on stdin, writes
  NDJSON pointer events on stdout. Missing `zwlr_layer_shell_v1` or no Wayland ⇒ HUD reports unavailable and capture falls back to
  notifications (`notify-send -a "Borg Capture" -h string:x-canonical-private-synchronous:borg-capture -t 2500|5000 [-u critical]`).
* Audio cues: `paplay --volume=24576` (tick 15000) or `pw-play --volume=0.38` (tick 0.22) of freedesktop sounds
  camera-shutter (burst), message-new-instant (rec start), audio-volume-change (rec stop, tick), complete (delivered), dialog-error.

### 7.6 HUD exact spec (logical px; multiply by `wl_output` scale 1–4, `set_buffer_scale`)
* Layer **Overlay**, namespace `borg-capture-hud`, anchor **Top**, top margin 10, exclusive zone 0, keyboard interactivity **None**,
  input region = card rect only. Surface width 456 + 2·12 shadow pad = **480**; height = card + 24. Double-buffered wl_shm (memfd) slots;
  configure must arrive within 2000 ms, ready within 2500 ms, else HUD off. Text uses the Pango `Sans` family.
* Loop: redraw on state revision, hover change, or every **33 ms** while Recording/Transcribing; poll 28 ms animating / 40 ms idle.
* Card: radius 16, fill rgba(17,20,27,242), 1 px border rgba(255,255,255,34); 6-layer shadow (spread,yoff,alpha) =
  (9.5,4.5,7) (7.2,3.4,10) (5.2,2.5,13) (3.5,1.7,17) (2.0,1.0,22) (0.9,0.5,28), black, radius 16+0.45·spread. Horizontal pad 16.
* Header (y+11, h 24): phase pill radius 12, width 22 + text + 11; dot r=4 at pill+12; label 11 px bold:
  | Phase | pill bg | dot | label |
  |---|---|---|---|
  | REC | (239,68,68,42) | (239,68,68) | (252,165,165) |
  | TRANSCRIBING | (56,189,248,42) | (56,189,248) | (125,211,252) |
  | SENDING | (129,140,248,44) | (129,140,248) | (199,210,254) |
  | SENT | (34,197,94,44) | (34,197,94) | (134,239,172) |
  | ERROR | (244,63,94,46) | (244,63,94) | (253,164,175) |
  Pulse halo (Recording/Transcribing): `p = 0.5+0.5·sin(t·2π·1.15)`, r = 4.5+3.2p, alpha = 110·(1−0.65p).
  Timer `M:SS` 12.5 px semibold (226,232,240,235) 10 px right of pill (Recording only).
  Cancel ✕ (Recording only): 24×24 r=12 at right−24, hit 32×32; bg (255,255,255,16) / hover (239,68,68,72); ✕ half 4, stroke 1.5,
  (148,163,184,220) / hover (254,202,202).
  **Waveform** (Recording): 7 bars 3 px wide, 3 px gap, right-aligned 12 px left of ✕, centred at header+12; weights
  [0.45,0.72,0.92,1.0,0.92,0.72,0.45]; `wave = 0.5+0.5·sin(t·7.5 + i·0.95)`; amp = clamp(max(level·w·(0.65+0.35·wave), 0.14·w·(0.5+0.5·wave)), 0.10, 1);
  height 4+15·amp, radius 1.5; color (248,113,113, 150+105·level) when level > 0.08 else (148,163,184,120).
  Level smoothing: rising `0.42·old+0.58·new`, falling `0.78·old+0.22·new`, no sample `×0.86`.
  Transcribing: 68×4 track (255,255,255,22) with a 24 px segment (56,189,248,220) sweeping at 1.4 Hz.
* Preview strip (y+46, h 68): 1 px divider (255,255,255,18); thumbnail 88×50 crop-to-fill, radius 6, border (255,255,255,36);
  frame badge `Nf` 28×15 r4 (10,12,18,215) text (253,224,71) 10 px bold at thumb bottom-right; title `summary  ·  + state`
  13 px semibold (241,245,249,250) ≤ 46 chars ("Screenshot captured" / "N frames · S.Ss"); action hint 11.5 px (148,163,184,235) ≤ 54 chars
  ("Click MouseForward to stop & send · Right-click to cancel", "Transcribing speech on local GPU…", "Delivering capture to session…").
* "SEND TO" 10 px bold (148,163,184,195); right hint `i / N  ·  Scroll to switch|Hover & scroll|Click to switch` 10.5 px semibold
  (165,180,252,235). List (Recording & N>1): sliding window of ≤ 4 rows centred on selection, 6 px gaps, `+K more open session(s) — keep scrolling`.
  Session card radius 10: selected bg (99,102,241,38) border (129,140,248,148) 1.2 px + 3 px accent bar (129,140,248) ; hovered
  bg (35,41,56,215) border (255,255,255,42); idle bg (24,28,38,195) border (255,255,255,18) 0.8 px. Selected height 38 (+17 per
  prompt/response line, ≥ 48), others 38. Status dot r 3.5 + pill (255,255,255,15) r 8.5, text 9.8 px semibold (`status · focused` on the
  selected row when it was last focused): idle dot (52,211,153) text (110,231,183); running (251,191,36)/(253,224,71); attention (251,146,60)/(253,186,116);
  detached (148,163,184,210). Title `workspace · title` 12.5 px semibold (248,250,252) selected / 11.5 px medium (203,213,225,225);
  previews `You: …` (203,213,225,235) and `Borg: …` (148,163,184,210) 11 px.
* Sent body: (34,197,94,26) r10, border (74,222,128,86), accent bar (34,197,94,245); `Sent to WS · title` 12.5 px semibold (187,247,208);
  quoted transcript ≤ 92 chars 11.5 px wrapped (226,232,240,235); height 40 or 68. Error body: (244,63,94,30) border (251,113,133,90),
  `error` text ≤ 110 chars (default "Capture failed") 12 px medium (254,205,211,250), height 50.
* Pointer: right button anywhere = cancel; left on ✕ = cancel; left on a row = select; left elsewhere on the card while Recording = stop.
  Wheel per `wl_pointer.frame`: `axis_value120` (±120 per step, accumulated) or the frame's first `axis_discrete`, else continuous
  axis in 14 px steps; scroll ignored unless `scroll_switch` enabled; selection wraps (rem_euclid); only during Recording with > 1 session.

---

## 8. Acceptance checks (`borg/tests/`)
1. Idle TUI with no running work: 0 redraws over 10 s and `next_timeout` = −1 (`tui_app_test.grl`). While work runs the spinner wakes
   every 120 ms.
2. Frame tests (`tui_app_test.grl`, `tui_render_test.grl`, `tui_chrome_test.grl`) render scenarios from 80×24 to 130×48 and check rows
   and cell colors against §1 (message badges, tool rows, run accordions, diffs, status row, shimmer/rainbow colors).
3. Mouse: wheel burst of 32 events produces one eased scroll; thumb drag tracks pointer; drag-select + release (with `auto_copy`) copies
   identical bytes to OSC 52 (`ESC ] 52 ; c ; BASE64 BEL`, tmux-wrapped `ESC P tmux; ESC ESC ]52… BEL ESC \`, max 100 000 raw bytes); native
   clipboard preferred unless `SSH_TTY`/`SSH_CONNECTION`, OSC 52 when it is skipped or fails.
4. Kitty: Shift+Enter, Alt+Enter, Ctrl+J and raw LF all insert a newline; Esc arrives undelayed (a legacy lone ESC flushes after 25 ms).
5. Capture: tap < 260 ms ⇒ still; hold ⇒ burst ending ≤ 15 ms after release; second tap during recording stops & sends; right-click
   cancels with no prompt delivered; `session.prompt` retried with the same `message_id` never duplicates.
