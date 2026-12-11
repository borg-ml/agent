# Grail 0.4.0 — TUI & `borg capture` compatibility contract

Status: normative for Borg 0.25 / Grail 0.4.0. Every value below is copied from the
current implementation (file:line references are to the tree this was written
against) unless it is marked **NEW** (a Grail addition) or **CUT** (deliberately
dropped). "Must" = parity requirement; anything not listed may differ.

Sources: `crates/borg-tui/src/{lib,rendering,transcript,markdown,terminal_input,key_hints,composer_draft,composer_undo,attachments,clipboard,settings,sign_in}.rs`,
`crates/borg-ui/src/{lib,preferences,ultrathink}.rs`, `crates/borg-cli/src/{capture,capture_hud}.rs`,
`crates/borg-cli/src/remote_commands.rs` (frame loop), `crates/borg-agent-runtime/src/local_control.rs` (session socket),
`crates/borg-dictation/src/lib.rs`.

---

## 0. Architecture rules (what Grail changes, what it must not)

### 0.1 Kill the god struct
Today `Terminal` carries ~64 `bool` and ~90 `Option` fields (one `*_hovered` bool and one
`*_area: Option<Rect>` per clickable thing, lib.rs:8380–8410). Grail replaces them with four values:

| Grail state | Replaces | Shape |
|---|---|---|
| `hit_map: Vec<(Rect, Target)>` | every `*_area`, `next_*_area`, `*_hit_areas` | rebuilt each frame by the renderer, last-pushed wins on overlap; `Target` is one enum (StatusSegment(kind), Tool(i), ToolRunHeader(i), ActionRunHeader(i), Message(i), Entry(i), Link(url), Scrollbar, ScrollThumb, Composer, DictationButton, SettingsButton, ResumeButton, JumpToBottom, BackToThread, TeamRow(target), WatchRow, ShellRow, PickerOption(i), GitCommit/GitPush/GitPull, Cwd, KeybindingsHint, PendingInputHeader) |
| `hover: Option<Target>` | all `*_hovered` bools (~25) | redraw only when `hover` changes (`hover_state_changed`) |
| `overlays: Vec<Overlay>` | `picker`, `keybindings_open`, `team_switcher_open`, `shell_menu_open`, `watch_menu_open`, `todo_status_expanded`, `focused_tool` (inspector), settings, sign-in, key-hint session | a stack; **Esc pops the top**; the top owns the keyboard; mouse outside a modal's rect closes it (team/shell/watch menus) |
| `pointer_gesture: Gesture` | `dragging_scrollbar`, `scrollbar_drag_offset`, `text_selection.dragging`, `composer_selection.dragging`, `pending_transcript_click` | `enum Gesture { Idle, Pressed{target, at, click}, ThumbDrag{offset}, SelectTranscript{anchor,focus,autoscroll}, SelectComposer{anchor,focus} }` |

### 0.2 Kill the 100 ms redraw storm
Today `remote_commands.rs:69 IDLE_FRAME_INTERVAL = 100ms` and `:3531 tool_timer_tick = interval(100ms)`
wake and redraw ten times a second while idle. Grail frame scheduler (must):

* **No timer runs when nothing animates.** Idle, focused-out, no running tool = 0 frames/s.
* Wake sources and their cadence:
  | Source | Cadence | Active only while |
  |---|---|---|
  | input event that changed state (hover/scroll/text/overlay) | next frame | — |
  | transcript delta from borgd | coalesced to `streaming_refresh_rate_fps` (default **120**, 15–240) | stream burst; burst ends after **100 ms** idle gap |
  | non-stream UI redraw cap | `refresh_rate_fps` default **60** (15–240; picker offers 30/60/90/120/144/165/240) | — |
  | spinner `⠋⠙⠹⠸⠼⠴⠦⠧` | **120 ms/frame**, phase = `unix_ms/120 % 8` (wall-clock so all spinners agree) | a running glyph is **on screen** |
  | shimmer sweep (tool rows / status label / `ultrathink`) | 30 fps is enough | `running_sweeps=true` and the swept text is on screen |
  | tool elapsed label | **1 Hz**, aligned to whole seconds; label hidden under 1 s | a running tool row is on screen |
  | wheel-scroll easing | **16 ms** frames (`SCROLL_MOTION_FRAME`) | `remaining_lines != 0` |
  | selection autoscroll | 16 ms, 2 lines/frame | drag held at viewport edge |
  | copy/notice expiry | one-shot 5 s timer | notice visible |
  | git status refresh | 2 s background poll; redraw **only if label changed** | footer visible |
  | splash glitch | 1.5 s total | launch screen |
* Draw cost guard: streaming frames may use ≤ ½ of the loop (`STREAMING_DRAW_COST_MULTIPLIER=2`), backoff ≤ 1 s.
* Render caches (must keep): markdown per `(entry_index, width)`; tool body per `(index, width, output?, boxed?)`;
  completed reasoning lines reused incrementally (only the unterminated last line re-wraps); syntax set warmed on a
  background thread at startup; render > 512 messages with ≤ 16 parallel markdown workers.

### 0.3 Terminal input pipeline (must)
* Reader task never back-pressures the tty. Three channels, polled **biased** in this order:
  1. *priority* (unbounded): keys, paste, clicks, focus;
  2. *visual* (cap 32): pointer moves, drags, resize (resize coalesced to latest, 33 ms);
  3. *wheel* (cap 1): wheel bursts summed per direction, clamped ±32 events, flushed every 4 ms; delivered as one event with `scroll_repetitions`.
* Pointer-move flush 8 ms, drag flush 8 ms. Hover from a `Moved` event only redraws if the hovered target changed.
* On exit drain in-flight bytes (`discard_pending_terminal_input`) so CSI-u tails never reach the shell.

### 0.4 Terminal modes (must, in this order; undo in reverse on exit/panic)
`raw mode` → `EnterAlternateScreen` (default; `BORG_TUI_SCREEN=inline` ⇒ inline viewport 24 rows) →
`EnableBracketedPaste` → `EnableMouseCapture` (1000/1002/1003/1006 SGR) + `EnableFocusChange` + cursor
`SteadyUnderScore` → Kitty `PushKeyboardEnhancementFlags(DISAMBIGUATE_ESCAPE_CODES | REPORT_EVENT_TYPES |
REPORT_ALTERNATE_KEYS | REPORT_ALL_KEYS_AS_ESCAPE_CODES)` (failure tolerated) → `PopKeyboardEnhancementFlags` on exit.
Ignore `KeyEventKind::Release` everywhere except key-hint (hold Ctrl/Cmd/F12) detection.
`TERM` ∈ {"", dumb, unknown} or `BORG_TUI` ∈ {plain, off, false, 0} ⇒ refuse rich TUI.
Composer cursor shape from `presentation.composer_cursor_style`: underline (default) | bar | block, all *steady*.

---

## 1. Color system

Rule: named colors are **ANSI indices** (respect the user's terminal theme); only `Rgb` tokens are truecolor.
The RGB column for ANSI entries is the reference the code itself uses when it must compute (hover-lift table,
lib.rs:19938) — use it for GUI/HUD ports only.

### 1.1 Truecolor tokens (borg-tui lib.rs:122–145, rendering.rs:16–17, settings.rs:31–36, sign_in.rs:11–13)
| Token | RGB | Hex | Use |
|---|---|---|---|
| `BORG_ORANGE` | 255,142,36 | #ff8e24 | brand; assistant label; launch composer left border; selected `›` marker; idle dictation icon; "Action details" heading |
| `BORG_ORANGE_HOVER` | 255,184,92 | #ffb85c | markdown headings, list markers, quote gutter, keybinding keys |
| `RUNNING_STATUS_PEACH` | 255,132,112 | #ff8470 | running status label resting color (= shimmer stop 0) |
| `SUBAGENT_PURPLE` | 213,126,177 | #d57eb1 | subagents, delegation rows, director prompt, team drawer, "to NAME" |
| `WATCH_PURPLE` | 213,126,177 | #d57eb1 | watcher rows/footer token |
| `PEER_PURPLE` | 167,139,250 | #a78bfa | Peer agent rows |
| `SUBAGENT_WAITING` | 110,190,210 | #6ebed2 | waiting subagent roster rows |
| `TODO_ORANGE` | 255,177,76 | #ffb14c | goal status, plan in-progress, todo footer token, Plan tooltip border |
| `USER_LABEL_BLUE` | 74,163,255 | #4aa3ff | user label; backgrounded tools; shell footer token; focused command text |
| `USER_TEXT` | 198,228,255 | #c6e4ff | user message body |
| `BACKGROUND_RUNNING_TEXT` | 142,199,255 | #8ec7ff | background verb/suffix; "← Back to thread" over inspector |
| `MESSAGE_BG` | 33,25,29 | #21191d | chat message band |
| `MESSAGE_HOVER_BG` | 48,36,41 | #302429 | hovered message/row, selected suggestion, hovered buttons |
| `COMMAND_PANEL_BG` | 31,24,27 | #1f181b | palettes, tooltips, team drawer, buttons |
| `COMPOSER_BG` | 35,27,31 | #231b1f | band from composer top to footer bottom |
| `COMPOSER_INPUT_BG` | 20,20,22 | #141416 | text well (also picker surface) |
| `SUBAGENT_COMPOSER_BG` | 49,27,40 | #311b28 | text well while a subagent is focused |
| `DIFF_ADDED_BG` | 25,57,39 | #193927 | `+` rows |
| `DIFF_REMOVED_BG` | 67,31,34 | #431f22 | `−` rows |
| `SELECTION_BG` | 45,83,120 | #2d5378 | text selection (fg forced White) |
| scrollbar thumb | 155,165,180 / hover-or-drag 205,214,226 | #9ba5b4 / #cdd6e2 | glyph ` ▐` |
| settings `PANEL` / `ROW_SELECTED` / `SEGMENT` / `SEGMENT_HOVER` / `MUTED` / `LIST_PANEL` | 28,28,30 / 36,36,40 / 48,48,52 / 72,72,78 / 128,128,134 / 40,40,44 | | settings screen |
| settings rules | 54,54,58 and 44,44,48 | | dividers |
| sign-in `MUTED` / `ACCENT` / `FIELD` | 140,140,148 / 255,155,104 / 36,36,40 | | sign-in view |

Derived message badge colors (`message_badge_colors`: bg = 84% MESSAGE_BG + 16% accent; text = 38% accent + 62% white):
user → bg (39,47,65) text (186,220,255); borg → bg (68,43,30) text (255,212,171); director → bg (61,41,52) text (239,205,225).
Recompute when the user overrides label colors.

### 1.2 ANSI roles
| ANSI | Ref RGB | Roles |
|---|---|---|
| DarkGray (8) | 100,100,100 | gutters `│ ┊`, timestamps, separators in status row, muted hints, table rules, placeholder, `…N more lines` |
| Gray (7) | 170,170,170 | footer text, status `·` separators, reasoning text (italic), context status, hint keys |
| White (15) | — | primary text, tool names (bold), hovered interactive text |
| LightGreen (10) | — | diff `+` marker, "manual approvals", copy-notice bg (fg Black, bold) |
| LightRed (9) | — | diff `−` marker, failed tools, errors, "full access", recording ■ |
| Red (1) | — | failed/interrupted glyph, "■ user interrupted", "↪ redirected by follow-up" |
| Yellow (3) | — | approvals/waiting, "auto approvals", context ≥ imminent, dictation installing/transcribing, key-hint badges (bg) |
| LightYellow (11) | — | fast/ultrafast tier status, composer attachment/paste tokens (bold) |
| LightMagenta (13) | — | effort and billing status (one shared color, deliberately not graded) |
| LightCyan (14) | — | inline code (bold), math, image captions & graphics-tile gutter `▌` |
| LightBlue (12) | — | links (underlined), hovered link (bold) |
| Cyan (6) | — | `◌ responding`, JSON keys |
| Blue (4) | — | "Tool" actor label, diagnostics `●` |

### 1.3 Themes
There is exactly **one** built-in theme. User-overridable tokens (`agent.toml`, Settings → "Names & colours",
`#RRGGBB` validated, live swatch preview): `user_label` "user", `assistant_label` "borg" (≤ 32 chars),
`user_label_color #4aa3ff`, `user_message_color #c6e4ff`, `assistant_label_color #ff8e24`, `assistant_message_color #ffffff`.
GUI/HUD-neutral palette (borg-ui `palette`): CANVAS #120f10, SURFACE #181315, SURFACE_RAISED #21191d, BORDER #49363d,
TEXT #e8e0df, TEXT_MUTED #95878b, ORANGE #ff8e24, PEACH #ff8470, BLUE #4aa3ff, PINK #ff69b4, GREEN #9fcb67, RED #ec6a76.
Grail must not add theme presets in 0.4.0 (CUT: none exist to port).

### 1.4 Animated colors
* **Sunburst shimmer** (`sunburst_color`): 3-stop gradient (255,132,112) → (255,168,64) → (255,222,120); intensity =
  raised cosine `0.5·(1+cos(π·d/hw))` around a moving crest; text bold. Tool rows: half-width 5.0, padding 10 cells,
  pass 2000 ms then rest one pass (interval 4000 ms). Status label: half-width 3.75, pass 2000·16/9 ≈ 3556 ms, interval ×4/3.
* **ultrathink rainbow** (Claude models that honour it only): per-letter (235,95,87) (245,145,70) (240,200,80)
  (120,200,120) (95,165,235) (125,120,225) (190,115,210), bold; crest half-width 3, padding 3, pass 1600 ms,
  interval 2400 ms, lift `c + (255−c)·k·0.8`. Hint text: "Deeper reasoning requested for this turn".
* **Hover lift** for arbitrary fg: DarkGray→Gray, Gray→White, Red→LightRed … (lib.rs:19964–19979).
* **Splash** "BORG" glitch letters cycle Cyan/White/Red/BORG_ORANGE over 1.5 s.

---

## 2. Screen layout (alternate screen)

Vertical chunks (`terminal_vertical_chunks`), full width, `horizontal_margin` default 0:

```
row 0..        transcript viewport (Min 3)      [2-col scrollbar gutter on the right]
               queued-input group (0 or N rows)
1 row          STATUS ROW   (bg Reset)          [… ↓ Jump to bottom ][ ↩ Return ] right-aligned
composer_h     COMPOSER     (band COMPOSER_BG; well COMPOSER_INPUT_BG rows 1..h-1)  [dictation 6 cols top-right]
1 row          FOOTER       (bg Reset)          controls left · metadata right
```
* composer content height = clamp(lines, cursor_row+1, 1..`composer_max_height`(8)) + 1, plus 1 top band row
  (non-launch). Model/resume pickers raise the max to 18. Prompt marker `" › "` (White); `" ! "` when an approval or
  provider question is pending. No borders (launch screen: left border BORG_ORANGE only, centered).
* Placeholders (DarkGray; SUBAGENT_PURPLE when a subagent is focused and nothing needs attention):
  idle "Message Borg…", running "Redirect the current task…" (steer) / "Queue a follow-up…" (queue),
  approval "Allow · Y   Deny · N", provider question "Answer the provider request…", launch "".
* Tool-run (accordion) viewport = clamp(viewport_h/3 − 2, 6, 30) rows.
* Wide content: sticky header (tool or run header pinned to first visible row; hover bg MESSAGE_HOVER_BG).
* `show_footer=false` hides the footer row. Settings modal: max 140×44, min height 12, sidebar 18 cols.

### 2.1 Status row (left → right, separator `" · "` in Gray, each value its own span so only the value underlines)
1. **Session status**: glyph + label + duration; resting `RUNNING_STATUS_PEACH` with shimmer while running; hover (only when
   interruptible) → White **bold+underline**; click = interrupt.
2. **Agents**: `⠋ N subagent(s)` | `◔ N waiting` | `● N inactive` in SUBAGENT_PURPLE (glyph bold); hover/open → White underline; click toggles team drawer.
3. **Goal**: `▶ active` / `▮▮ paused|blocked|usage limit reached|token budget reached` / `complete` in TODO_ORANGE; hover → White bold underline + tooltip (title + objective); click = pause/resume toggle or goal picker; **right-click = clear goal**.
4. **Model** (Gray) → click model picker. 5. **Effort** (LightMagenta) → effort picker. 6. **Fast tier** (LightYellow) → fast picker.
7. **Permission** ("manual approvals" LightGreen / "auto approvals" Yellow / "full access" LightRed) → permission picker.
8. **Context** (Gray; Yellow when compaction imminent) → hover tooltip " Context window ", click shows it as notice.
9. `· DIRECTOR` / `· to NAME` (SUBAGENT_PURPLE bold) when relevant.
Interactive hover style everywhere: `interactive_status_style` = fg White + BOLD|UNDERLINED, else resting color.
Truncate from the right to `width − reserved_buttons`. Right buttons: `" ↓ Jump to bottom "` (Gray on COMMAND_PANEL_BG; hover White on MESSAGE_HOVER_BG) and
`" ↩ Return "` (subagent focused) / `" ← Back to thread "` (inspector) (SUBAGENT_PURPLE bold on COMMAND_PANEL_BG, over inspector BACKGROUND_RUNNING_TEXT on Reset).

### 2.2 Footer
Left: `commands / · palette menu tab or ?` (DarkGray words, Gray keys); the `?` label is the keybindings hint (hover/`?` opens the
keybinding table tooltip, ≤ 90 wide). Right-aligned metadata: `billing · shells · watches · todos · cwd  branch* · ↑N · ↓N`.
billing LightMagenta (click → provider page), shells USER_LABEL_BLUE (click → shell menu), watches WATCH_PURPLE (click → watch table
WATCHER STATE AGE EVENTS LAST; click a running row stops it), todos TODO_ORANGE (click → Plan tooltip), cwd Gray (click = `/cd`),
`branch*` (click = commit+push with helper model, only when dirty), `↑N` click = push, `↓N` click = pull; all hover-underline.
The path is never ellipsized; context telemetry is the first thing truncated.

### 2.3 Copy/notice line
Copy notices: `"  {notice}  "` Black on LightGreen bold, 5 s. Other notices Gray/Yellow in the footer.

---

## 3. Components

### 3.1 Chat messages
```
                                   ← blank row, bg MESSAGE_BG (hover MESSAGE_HOVER_BG)
  ▌ borg ▐  claude-opus-5-5 high  14:03      ← "▌"/"▐" fg=accent bg=badge_bg; label bold badge_text; meta DarkGray
  body markdown, 2-col left pad, text color = *_message_color
    ◌ responding                              ← Cyan, while streaming and no running tool
                                   ← blank row, same bg
```
User = USER_LABEL_BLUE/USER_TEXT; director prompt = SUBAGENT_PURPLE; Tool actor "Tool" Blue; System DarkGray (no badge).
Interrupted: `    ■ user interrupted` (Red); redirected: `    ↪ redirected by follow-up` (Red). Time format `HH:MM`, prefixed
by date `YYYY-MM-DD ` when not today. Completed backgrounds may be deferred (painted at composite time) to keep cache hits.

### 3.2 Tool rows ("cards") — collapsed (default)
One row: `"  " + "HH:MM  " + glyph + " " + name(padded to 9) + "  " + detail + [" · suffix"]` then right-aligned
`outcome  elapsed` in a fixed **8-col** column + 2 gap. Over-long detail ends with `…`. Nested rows (inside a run) omit the time.
* Glyph by state: running `◇` (replaced by spinner frame while animating), backgrounded `↗` (USER_LABEL_BLUE), waiting `?`,
  received `↙`, interrupted `■` (Red), failed `!` (Red). Finished glyph by kind: Reasoning `◦`, Delegation `◆`,
  Read/List/View/Open/Inspect `≡`, Search/Find/Grep `⌕` (Nerd Font ``), Write/Edit/Update/Create/Delete/Apply/Rename/Move `◈`,
  Run/Wait/Send/Stop/Build/Test `›`, else `✓`.
* Name style: White bold; failed/stopped LightRed bold; backgrounded USER_LABEL_BLUE bold with the verb in BACKGROUND_RUNNING_TEXT
  and suffix "Running in background"; Delegation SUBAGENT_PURPLE bold; Reasoning Gray bold italic.
  Lifecycle rows (non-call): Agent SUBAGENT_PURPLE (Peer PEER_PURPLE), Watch WATCH_PURPLE, Approval/ProviderInteraction Yellow, Error LightRed.
* Gutter/glyph DarkGray; Gray when hovered. Hover tints the summary rows with MESSAGE_HOVER_BG.
* Elapsed: whole seconds only, hidden < 1 s (`3s`, `1m 05s`, `2h 07m`, `1d 03h`). `wrap_action_rows=false` (default) keeps one row; true wraps.
* Hover hint (footer): "click inspect · right-click copy diff|output|thinking|tool call" / "right-click copy tool details".

### 3.3 Tool rows — expanded
Body lines under the header with gutter `"  │ "` (nested `"    │ "`), DarkGray. Input then output (runtime_exec in inspector:
output first, with `  Output` / `  Source` labels). Body renderer by view language: `command`/`text` plain White, `json` tree
(keys Cyan, strings White, numbers/bools Yellow, null/{}/[]/"" DarkGray), `diff`/`patch`/`udiff[:lang]` diff (§3.6),
`diagnostic(s)`/`lsp` (§3.8), `reasoning` (§3.4), `subagent` SUBAGENT_PURPLE text, else syntax-highlighted code (§3.7).
Inline diff preview capped at **18 rows** then `… N more lines` (DarkGray). Non-call bodies clip to 3 rows ending `…` unless expanded.
Click behaviour from `presentation.tool_click_behavior`: **fullscreen** (default) opens the *Action details* inspector
(heading `  Action details` BORG_ORANGE bold + ` · NAME · complete|live` Gray + ` · Esc to return` DarkGray [+ ` · g: expand/compact gutter`]),
or **inline** toggles expansion in place (scroll anchor preserved on collapse). Defaults: `auto_expand_edits` (diff_expansion=expanded) true,
`auto_expand_tools` false, `auto_expand_thinking` false.

### 3.4 Tool runs / action runs (accordions)
Consecutive tool rows group under a header `▸ ` (collapsed) / `▾ ` (expanded) + `HH:MM · N actions … · ~/cwd`; label part in the
row's label style, metadata DarkGray; `" · ↑ scroll"` when scrolled. Expanded run is a nested viewport (§2) that scrolls
independently; the first visible tool header sticks. One blank row closes a run, none between its rows.

### 3.5 Thinking / reasoning blocks
Row = Reasoning tool row (`◦`, Gray bold italic name). Body: Gray **italic**, list bullets `• - *` stripped, `**` removed,
single blank line between paragraphs, leading/trailing blanks dropped; `**Title**` thoughts get their own parse. Collapsed
by default; live summary keeps a bounded tail of recent thinking while full text stays expandable. Click = inspect/expand,
right-click = copy thinking.

### 3.6 Diff rendering
* Unified (default) when width < 120 or the diff isn't two-sided; **split** when width ≥ 120 and both sides change:
  panes separated by `" │ "` DarkGray on Reset.
* Unified row gutter: `"{old:>w} {new:>w} │ {marker} "` (w = max(digits, 4)); without hunk headers just `"{marker} "`;
  compact gutter (inline, toggled by `g` in inspector): `"{new_or_old:>w}│ "`.
  Marker `+` LightGreen bold on DIFF_ADDED_BG, `−` (U+2212) LightRed bold on DIFF_REMOVED_BG, context `' '` DarkGray; row bg fills full width.
* Continuation of a wrapped row uses `┊` in place of the marker column (copy rejoins on `┊`).
* Syntax highlight inside diffs with the file extension from `+++`/`*** Update File` path; unhighlighted text Gray.
* Hidden lines: git extended headers, `--- `, apply_patch control lines (`*** Begin Patch`, `*** End Patch`, `@@`, `*** End of File`).
  A new file in a multi-file diff prints its path (DarkGray).
* Syntax theme: syntect `base16-ocean.dark` (fg RGB straight from the theme), TS/TSX via JS grammar, custom TOML grammar.

### 3.7 Code blocks
Gutter `"{n:>digits} │ "` DarkGray; wrapped continuation `"{pad} ┊ "` (copy rejoins); **wrap, never clip** (clipping loses
copyable bytes); empty block renders `"  · │ "`. Language = first word of the fence, trimmed of `{}.`, lowercased; `lang:src` routes diffs.

### 3.8 Diagnostics
`×` LightRed (error), `▲` Yellow (warning), `·` LightCyan (info), `●` Blue (hint); marker bold, message in same color.

### 3.9 Markdown (block + inline)
| Element | Rendering |
|---|---|
| H1 | BORG_ORANGE_HOVER bold+underline |
| H2 | … bold |
| H3 | … bold+italic |
| H4–H6 | … italic |
| paragraph | base color; soft break = space (user messages keep line breaks: each paragraph separated by blank row) |
| bullet | `• ` (depth n indents 2n spaces) BORG_ORANGE_HOVER bold |
| ordered | `N. ` same style, numbering continues |
| task | `[x]`/`[ ]` marker as text |
| blockquote | gutter `"│ "`×depth BORG_ORANGE_HOVER, text Gray italic; code inside quote uses Gray gutter |
| rule | `─` × min(width,48) DarkGray |
| bold / italic / strike | BOLD / ITALIC / CROSSED_OUT |
| inline code | LightCyan bold |
| link | LightBlue underline; hover LightBlue bold; click opens (file:// resolved against session cwd) |
| inline/display math | terminal-rendered Unicode, LightCyan; `$12.50 ($4/day)` currency stays literal |
| table | box rules `┌┬┐ ├┼┤ └┴┘ │ ─` DarkGray, header row bold, cell padding 1, alignment honoured, column widths binary-search fitted; too narrow ⇒ stacked `Header: value` blocks; inline HTML lists in cells become `• ` lines |
| HTML | passed through as text |

### 3.10 Plan / goal cards
Items: completed `✓` DarkGray + crossed-out text; in-progress `●` TODO_ORANGE bold (text too); pending `○` White bold;
blocked `⊘ blocked ·` Yellow + Gray text; awaiting review `◇ awaiting review ·` SUBAGENT_PURPLE + Gray text. Collapsed card shows
the change log plus ≤ 3 open items (≤ 5 total); click expands.

### 3.11 Image attachments
* **Composer chips**: inline tokens `[Image N]` / `[Pasted Text N]` rendered LightYellow bold; Backspace at a token's end deletes
  the whole token + its attachment; pasted text > 1000 chars collapses into a `[Pasted Text N]` token; numbering continues across restore.
* **Transcript tiles**: graphics protocol (Kitty/iTerm2 OSC 1337/Sixel via picker) when available: tile = width−2, rows by aspect,
  ≤ 24 rows, with a LightCyan `▌ ` left gutter; else half-block `▀` glyph tile (fg top pixel, bg bottom pixel, Lanczos3), ≤ 48×24.
  Tiles flow in columns `(avail+2)/(tile+2)`, 2-col gap; caption below in LightCyan; tile + caption are file links.
  Limit 50 MiB per attachment. While wheel-scrolling with graphics, image re-placement settles 75 ms after the last wheel.

### 3.12 Dictation button / waveform
6-col button at composer top-right (row 1 of the band). Idle: mic icon (Nerd `󰍬` U+F036C / `🎤`) BORG_ORANGE bold;
installing/transcribing `" ...  "` Yellow; recording `"  ■   "` LightRed; hover inverts (fg Black, bg = state color, bold).
**NEW waveform (recording only)**: render `" ■▂▅▃ "` — cell1 `■` LightRed, cells 2–4 bars from weights [0.72,1.0,0.72] ×
`level·(0.65+0.35·wave)` (floor 0.14·w idle), glyph ramp `▁▂▃▄▅▆▇█`, color (248,113,113) when level > 0.08 else (148,163,184);
`wave = 0.5+0.5·sin(t·7.5 + i·0.95)`; level from borgd `dictation.level` events, smoothed attack 0.58 / release 0.22 /
no-sample decay ×0.86; 30 fps only while recording. Click = toggle dictation (or opens enable-dictation flow until
`interaction.dictation_enabled`). Models: parakeet-v2 (default, ~609 MB), parakeet-v3 (~644 MB), lightweight (~582 MB);
accelerators auto / nvidia (CUDA 12, ~891 MB) / vulkan (~35 MB).

### 3.13 Team drawer (subagent switcher)
Opens upward from the agents status segment (hover or click). Width = table width + 2, clamp 30..min(96, status width);
height rows+3. Block: ALL borders DarkGray, bg COMMAND_PANEL_BG, title `" Team · N working [· M waiting] "` SUBAGENT_PURPLE bold.
Header row `AGENT MODEL EFFORT MODE STATE COST` DarkGray bold. Row marker `1`…`9`,`0` (shortcut index) else `› ` for focused.
Row style: hovered Black on SUBAGENT_PURPLE bold; focused SUBAGENT_PURPLE bold; waiting SUBAGENT_WAITING; else White.
Column caps: name 34 (≥ 12), model 20 (≥ 5), effort 8, state 17, cost 36; drop order when narrow: mode, effort, cost, state.
Inactive agents collapse into one header row (click toggles). Wheel scrolls rows. Focused subagent: composer well
SUBAGENT_COMPOSER_BG, placeholder purple, status `· to NAME`, `↩ Return` button.

### 3.14 Pickers / command palette / suggestions
Panels: White on COMMAND_PANEL_BG, DarkGray ALL border. Slash suggestions (≤ 5 visible above the composer): selected row
` › ` BORG_ORANGE + text White on MESSAGE_HOVER_BG, others `   ` + Gray; command column bold, padded, 3-space gap, help text.
Command palette (Tab/`?` on empty composer) sections: **Commands** (`{cmd:<16}{help}`), **Extension commands** (`{name:<24}{desc}`),
**Keybindings** (reference rows, Enter just closes). Typing filters; Ctrl+P pins the selected model in model pickers.

### 3.15 Scrollbar
2-col gutter right of the transcript (` ▐`), thumb height = max(6, track²/content), min(track); position proportional to
scroll/scroll_max. Hidden when content fits.

### 3.16 Key-hint badges (click targets by keyboard)
Hold Ctrl (Cmd on macOS) or press F12: every visible clickable gets a 1-cell badge `1–9,0` (Black on Yellow bold) one row above
its target; bottom-left label Yellow: "1–9 / 0 activate · Esc/F12 cancel" / "Hints changed · release / F12 to retry" /
"No such target · …". Resize, paste or click invalidates. Disabled by `interaction.key_hints=false`.

### 3.17 Settings / sign-in
Sections: Agent, Helper models, Providers, Models, Transcript, Names & colours, Appearance, Notifications, Capture, System.
Selected nav `Black on White`, segments SEGMENT/SEGMENT_HOVER, pending edits expire 3 s. Sign-in: QR (half-block Dense1x2, 1-module
quiet zone), link chunks, device code, paste field on FIELD bg; max width 100.

---

## 4. Mouse interaction matrix

Click = press and release on the same target with no drag in between (`finish_text_selection`: a surviving pending click wins even if live
output moved text under a still pointer). Priority top→bottom; first match consumes.

| Gesture | Target | Action |
|---|---|---|
| move | anything | update `hover`; redraw only on change; link hover shows "click open PATH" hint |
| L click | settings / resume button | open settings / submit `/resume` |
| L click | dictation button | toggle dictation (or enable flow) |
| L click | team drawer row | focus that child / director; inactive header toggles |
| L click | queued-input header | expand/collapse pending prompts |
| L click | `↩ Return` / `← Back to thread` | leave subagent / close inspector |
| L click | `↓ Jump to bottom` | scroll 0, follow tail, clear selections |
| L click | status label (interruptible) | interrupt focused session |
| L click | agents · goal · billing · shells · watches · todos · model · effort · context · fast · permission · branch* · ↑ · ↓ · cwd | see §2.1/§2.2 |
| L click | picker option | select + run (MessageActions/Goal: run action) |
| L click outside open menus | — | close team drawer / menus |
| L press | scrollbar track | jump: thumb centered on pointer (offset = (thumb_h−1)/2), start thumb drag |
| L press | scrollbar thumb | start drag keeping grab offset |
| L drag | thumb | scroll so the thumb follows the pointer (cancels easing) |
| L press+drag | composer | caret to point, select by drag; release auto-copies if `auto_copy_selection` (default true) |
| L press+drag | transcript | text selection (bg #2d5378, White), autoscroll 2 lines/16 ms at top/bottom edge, wheel while dragging extends selection; release copies (native clipboard, OSC 52 over SSH) |
| L click | link (markdown, image tile, caption) | open via OS opener; `file://` resolved against session cwd; error → notice "Could not open link: …" |
| L click | tool run / action run header | toggle accordion (anchor preserved on collapse) |
| L click | tool row | if it is a delegation, open that child's thread; else inspector (fullscreen) or inline toggle |
| L click | message band | message action menu (single-option menus run directly) |
| L click | other entry | expand compaction/action/plan, or entry actions |
| L click | background | clear entry selection |
| R click | goal status | clear goal |
| R click | entry/message | action menu: user "Revert to here"/"Copy message"; assistant "Copy response"; goal "Copy goal"; plan "Copy todo list"; card "Copy details"; compaction "Revert to after compaction"/"Copy compaction summary" |
| R click | running foreground tool | **send it to background** |
| R click | finished tool | copy its payload (diff/output/thinking/call/details) |
| wheel | over picker / team drawer / watch table | scroll that list by `scroll_repetitions` |
| wheel | over expanded run viewport | nested scroll: lines/event = 1 + 8·t² where t = clamp(term_h, 36, 72) mapped to 0..1; consumed fully by the accordion unless it starts at its edge (`nested_scroll_handoff`) |
| wheel | transcript | lines/event = clamp(ceil(viewport_h/8), 1, 9) × repetitions; queued, ≤ 160 pending, eased (ceil(remaining/8) clamped 1..8 lines per 16 ms frame); up = unfollow tail; down at 0 = follow tail; approaching top within 2 viewports triggers history paging |
| Shift+drag | anywhere | bypass app: terminal-native selection |
| **NEW** double-click (≤ 400 ms, same cell) | transcript/composer | select word (Unicode word boundaries); copy on release if auto-copy |
| **NEW** triple-click | transcript/composer | select logical line (rejoins `┊` continuations); copy |
| middle-click | — | not handled (terminal paste) |

Hit-testing invariants: status-row targets stop at the right buttons' left edge; history-loader row and overlays occlude targets
under them; hover is suppressed under modal overlays (`background_hover_suppressed`).

---

## 5. Keyboard & Kitty protocol

Configurable actions (`KeybindingConfig`, `agent.toml [keybindings]`, chords validated, never empty). Defaults:

| Action | Linux/Windows | macOS | Behaviour |
|---|---|---|---|
| send | Enter | Enter | submit (`/cmd` runs); during a turn uses `active_messages` (steer default) |
| queue | Tab | Tab | empty composer: open palette; slash matches: complete the selected command; else queue after the current turn (submits immediately when idle) |
| newline | Shift+Enter, Alt+Enter | same | also: any Enter with Shift/Alt (not Ctrl) even with extra protocol bits, literal `\n`, Ctrl+J |
| keybindings | `?` (empty composer) | `?` | open command palette |
| interrupt | Esc | Esc | see Esc ladder below |
| clear_or_exit | Ctrl+C | Ctrl+C | see Ctrl+C ladder |
| exit | Ctrl+D | Ctrl+D | close view; work continues |
| attach_image / paste | Ctrl+V | Cmd+V | read clipboard (image ⇒ `[Image N]`, text ⇒ insert or `[Pasted Text N]`); bracketed paste also accepted |
| dictate | Alt+V | Alt+V | toggle dictation |
| copy | Ctrl+Shift+C | Cmd+C | copy selection, else last assistant response |
| find | Ctrl+F | Cmd+F | find-in-thread (regex) |
| scroll_up / scroll_down | PageUp / PageDown | same | 8 lines; down to 0 resumes follow-tail |
| select_previous / next | Alt+Up / Alt+Down | same | select transcript entry, notice describes actions |
| approve / deny | y / n, Esc | same | when an approval is pending |
| undo / redo (composer) | Ctrl+Z / Ctrl+Y, Ctrl+Shift+Z | same | checkpoint history, 200 steps, typing coalesced within 2 s, whitespace joins the previous word, deletes coalesce; "Nothing to undo/redo" notice |

Fixed bindings:
* **Ctrl+C ladder**: (1) Ctrl+Shift+C / Cmd+C with a selection = copy; (2) two Ctrl+C presses within **1 s** = force quit;
  (3) composer non-empty ⇒ clear it ("Prompt cleared"); (4) idle ⇒ "Press Ctrl-C again to exit"; (5) otherwise behaves as Esc (interrupt).
* **Esc ladder** (first match): dismiss hover tooltip → close keybindings tooltip → close inspector → dismiss slash suggestions for
  this text → pop top overlay/picker → if prompts are queued: flush them now ("Sending pending input") → interrupt focused child →
  interrupt running turn (resend after 500 ms if unacknowledged) → idle & empty composer: first Esc primes "Edit a previous message ·
  press Esc again", second opens the rewind picker.
* Ctrl/Cmd+1..9,0: focus status-row segment N (`←/→ status menus · ↑/↓ items · Enter open · Esc back`); Down on empty composer enters status focus.
* With agents segment hovered/drawer open: bare `1..9,0` focus roster row.
* Composer navigation: Ctrl/Alt+←/→ word, Ctrl/Alt+↑/↓ visual line, Cmd/Super ←/→ line start/end, Cmd ↑/↓ doc start/end,
  Home/End line, Ctrl+Home/End doc, Alt+B/F word, Ctrl+A/E line; any of these with Shift extends selection.
* Deletion: Ctrl+Backspace / Ctrl+W / Ctrl+H / Alt+Backspace = previous word; Ctrl+Delete / Alt+Delete / Alt+D = next word;
  Cmd+Backspace / Ctrl+U = to line start.
* Up: slash list prev → recall queued/steered prompts (borgd reconciles) → history previous when caret on first row → move up.
  Down: slash list next → history next → move down → enter status focus.
* Inspector: `g` toggles diff gutter; Esc returns. Pickers: ↑/↓/Tab move, PgUp/PgDn/Home/End, type to filter, Backspace, Enter, Esc.
* Character insertion requires no Ctrl/Super/Meta (Alt+char allowed for layouts).
* **NEW `@` file mention**: `@` at word start opens an inline suggestion list (same widget as slash suggestions) of workspace paths
  (git-tracked first, fuzzy match, ≤ 5 visible); Tab/Enter inserts `@relative/path ` as a token styled LightYellow bold; Esc dismisses
  for this token. borgd resolves `@path` into context on submit. Not present today.
* Composer draft persists to `sessions/{session_id}.draft.json` (atomic tmp+rename, written by a background thread) with text,
  attachments and recall state; restored on resume.

---

## 6. Slash commands

### 6.1 Keep (core) — must ship in Grail 0.4.0
| Command | Help text | Notes |
|---|---|---|
| `/help` | open commands and keybindings | = palette |
| `/undo` | undo the last turn | **NEW name** for today's rewind (Esc Esc / "Revert to here"): borgd reverts to before the last user turn, restores its text to the composer |
| `/redo` | restore the last undone turn | **NEW**: borgd keeps the reverted branch until the next submit |
| `/model [MODEL[@EFFORT]]` | choose the model | picker with pins (Ctrl+P), `/model-for` helper routes stay internal |
| `/effort` | choose reasoning effort | |
| `/fast [on\|off]` | choose a speed tier the model offers | absorbs `/ultrafast` |
| `/provider` | manage provider connections and billing | **NEW name** merging `/connect` + `/login` |
| `/login` | sign in to a provider | alias kept: opens sign-in for the session's provider |
| `/compact` | compact the current conversation context | |
| `/clear` | clear conversation context | |
| `/goal [text\|pause\|resume\|clear]` | view or update the durable goal | `/goal clear` literal kept |
| `/plan` | view or update the durable plan | **NEW name** for `/todo` |
| `/agents` | show and switch agents | **NEW name** opening the team drawer; `/agents MSG` = today's `/team` steer |
| `/remote` | share this chat in Borg Remote | |
| `/dictate` | start or stop local dictation | |
| `/settings` | open settings | absorbs `/customize`, `/lsp`, `/extensions`, `/import` as settings pages |
| `/quit` | close this view; active work continues | |

### 6.2 Keep (secondary, cheap)
`/copy`, `/find`, `/resume`, `/cd`, `/usage` (+`/usage PROVIDER`), `/queue TEXT`, `/steer TEXT`, `/interrupt`.

### 6.3 Cut (with replacement)
| Cut | Replacement |
|---|---|
| `/status`, `/todos`, `/stop`, `/exit` (aliases) | `/usage`, `/plan`, `/interrupt` or Esc, `/quit` |
| `/connect` | `/provider` |
| `/todo` | `/plan` |
| `/team` | `/agents MSG` |
| `/ultrafast` | `/fast` |
| `/usage reset` | Settings → Providers |
| `/customize`, `/lsp`, `/extensions`, `/import` | Settings pages |
| `/ask`, `/claude`, `/gpt`, `/peer` | first-party **peer** extension commands (extension command section) |
| `/director`, `/promote`, `/main` | first-party **team** extension; `/main` = `↩ Return` button / Esc in subagent |
| `/broadcast`, `/collab` | first-party extensions |
Matching rule unchanged: prefix match on the first token, no whitespace yet; extension commands listed after core.

---

## 7. `borg capture` — first-party extension specification

### 7.1 Shape
* Binary `borg-capture` (first-party extension, own process; launched by a compositor bind such as `bind = , mouse:276, exec, borg capture`).
  It never links the agent loop. All session work goes through **borgd**.
* Subcommands/flags (must keep): `stop`, `cancel`, `status`, `doctor`; `--mode auto|still|multiframe`, `--target WORKSPACE|PATH|ID-prefix`,
  `--session UUID`, `--hold-button forward|back|none`, `--hold-threshold-ms`, `--region-confirm|--no-region-confirm`,
  `--multiframe-target full|window`, `--fps`, `--max-frames`, `--no-dictation`, `--no-hud`, `--delivery steer|queue`,
  `--context-file`, `--context-command`, `--dir`, `--note TEXT`, `--dry-run`, `--json`.
* Config `$XDG_CONFIG_HOME/borg/v2/agent.toml [capture]` defaults (delivery default: top-level `steer_active`): mode auto, hold_button forward, hold_threshold_ms **260** (100–2000), region_confirm true,
  multiframe_target full, multiframe_fps **4** (1–10), multiframe_max_frames **8** (2–16), multiframe_max_duration_secs **10** (1–30),
  dictation true, delivery = `interaction.active_messages` (steer), sounds true, notifications true, hud true,
  scroll_switch global|hud_only|off (global), context_max_age_secs 15, screenshot_dir `~/Pictures/Screenshots`.

### 7.2 Single-instance toggle (unchanged protocol)
Runtime dir `$XDG_RUNTIME_DIR/borg/capture/` (fallback cache/tmp). `capture.lock` (flock, non-blocking) + `control.sock`
(JSON-lines, 200 ms connect/exchange timeout). Request `{"action":"toggle|stop|cancel|status"}` → `{"ok":true,"phase":P,"action":A}`
with P ∈ starting|capturing_still|capturing_multiframe|recording|transcribing|delivering:
`stop|toggle` while recording → `stopping_dictation`; while multiframe → `stopping_multiframe`; `toggle` while still-selecting →
`cancelling_still`; `cancel` → `cancelling`; else `busy`. A second invocation first tries `toggle`; if the lock is held but the socket
is not yet up it waits 30 ms and retries once, then fails "another `borg capture` is already starting". Lock + socket are released
**before** the 1350 ms "Sent" linger so the next press starts instantly.

### 7.3 State machine
```
start ─┬─ spawn: dictation.ensure (warm GPU)   ─┐  (parallel)
       ├─ spawn: sessions.list (rank targets)   ─┤
       ├─ spawn: focused window (niri msg -j focused-window, 250 ms)
       └─ classify (mode=auto & hold device present):
            button not down at start → STILL
            poll every 10 ms; released before threshold → STILL; held ≥ threshold → MULTIFRAME
STILL: region select (dms screenshot region --json [--no-confirm] | slurp→grim -g | grim | screencapture -i | custom {dir}/{output});
       cancel/Ctrl-C kills the tool; "cancelled"/empty ⇒ exit silently
MULTIFRAME: frame every max(1000/fps, 80) ms → burst-YYYYmmdd-HHMMSS/frame-NNN.jpg (jpg q88; dms full|window or grim);
       in mode=auto with evdev release: delay BurstStart cue/notification until frame 2 starts; if button is already released
       with ≤1 frame (and not IPC-stopped), delete burst dir and fall back to STILL (region selection);
       stop when: button released (evdev, polled ≤ 15 ms) | control stop | max duration; cancel ⇒ delete burst dir & exit;
       subsample to max_frames evenly, keeping first and last
RECORD (if dictation & no --note): decode thumbnail + start recorder + start HUD first; drain stale stop_dictation;
       then cue RecordStart & arm Recording phase; wait stop(toggle/second click) | cancel(right-click/✕/Ctrl-C);
       wheel cycles targets (global evdev unless pointer over HUD; hud_only ⇒ HUD wheel only; off ⇒ click only); cue ScrollTick;
       the last target is always "New session" in the default target's workspace (unless one already leads the list or --session pins one)
TRANSCRIBE: cue RecordStop; HUD Transcribing; "empty" ⇒ ""; error ⇒ HUD Error 1600 ms, fail
DELIVER: HUD Sending; build prompt; session.prompt; if target has 0 attached viewers open terminal attached to `borg --session <id>`; cue Delivered; HUD Sent 1350 ms (or notify-send "Sent to Borg")
failure anywhere: cue Error + critical notification; transcript copied to clipboard (wl-copy) and screenshot path reported
```
Prompt text (exact): transcript, or "Captured screenshot for review." / "Captured a N-frame sequence (S.SSs) for review.";
then (only if multiframe, any state snapshot, or hook output) `\n\n[Capture context]` with lines `- Sequence: …`, `- Window: app — title`,
`- State file: PATH`, `- State: JSON`, `- Frames:` `  i. +S.SSs (name)[ — state]`, `- Hook context:\n…`. Context file =
`--context-file` or `<target cwd>/.borg/capture-context.json`, ≤ 32 KiB, ignored when older than max age, JSON compacted.
Context command: `sh -c`, 2 s timeout, ≤ 16 KiB stdout, env `BORG_CAPTURE_MODE|DIR|FILES|TARGET_SESSION|TARGET_WORKSPACE|TARGET_CWD|WINDOW_APP_ID|WINDOW_TITLE`.
Attachments: canonical absolute frame paths, chronological.

### 7.4 borgd local IPC used by capture (**NEW** — replaces direct session-socket + store access)
Socket `$XDG_RUNTIME_DIR/borg/borgd.sock`, JSON-lines request/response, each request `{"id":N,"method":M,"params":{…}}`.

| Method | Params | Result | Replaces today |
|---|---|---|---|
| `sessions.list` | `{"live":true,"top_level_first":true,"match":"WORKSPACE\|PATH\|ID-prefix"?,"session":UUID?}` | `[{session_id, parent_session_id, workspace_label, cwd, title, status, pending_approval, attached_viewers, last_focus_at, activity_at, latest_prompt, latest_response}]` **already ranked** | scanning `sessions/*.control.owner.json`, probing each `{id}.control.sock` with `{"probe":true}` (250 ms), opening the session store |
| `session.prompt` | `{session_id, message_id(UUIDv4, idempotent), text, attachments:[abs paths], delivery:"steer"\|"queue"}` | `{ok:true}`; timeout ⇒ caller keeps message_id and may retry (borgd dedups) | `HostCommand::Prompt` `{"type":"prompt",…}` over `{id}.control.sock` (30 s ack) |
| `dictation.ensure` | `{model?, accelerator?}` | `{ready:true}` (starts/reuses shared Parakeet server) | `borg_dictation::ensure_backend` in-process |
| `dictation.start` | `{}` | `{recording_id}` then **stream** `{"event":"level","value":0..1}` every ~33 ms | WAV-tail RMS sampling by the HUD |
| `dictation.stop` | `{recording_id}` | `{text}` (trimmed; "" when empty) | `finish_and_transcribe` |
| `dictation.cancel` | `{recording_id}` | `{ok}` | `recorder.abort()` |

Ranking (must, borgd side): match filter (UUID prefix, workspace name case-insensitive, cwd exact/canonical, cwd basename) →
prefer top-level over child sessions → attached viewers first → most recent **human** `last_focus_at` (never advanced by agent
output) → `activity_at` → session_id. HUD item status: pending approval/provider question ⇒ "approval" (Attention);
0 viewers ⇒ "running"/"detached"; running ⇒ Running; failed ⇒ "failed" Attention; ready/completed ⇒ "idle"; stopped ⇒ "detached".
Previews strip any `[Capture context]` block and collapse whitespace. Level formula borgd must emit: last 40 ms (1280 B, 16 kHz s16le mono)
RMS → `sqrt(rms·6.5)` clamped 0..1.
If borgd is absent, capture falls back to the legacy per-session socket protocol above (kept until 0.5).

### 7.5 Native helpers — none in C required
* **evdev (tap/hold + global wheel)**: plain Rust/libc. Enumerate `/sys/class/input/event*`; hold devices = `device/capabilities/key`
  has BTN_EXTRA **0x114** (forward) or BTN_SIDE **0x113** (back); wheel devices = `capabilities/rel` has REL_WHEEL **8**
  (sysfs MSB-first hex words). Open `/dev/input/eventN` `O_RDONLY|O_NONBLOCK`; pressed state via `ioctl(EVIOCGKEY(96))`
  (`(2<<30)|(96<<16)|('E'<<8)|0x18`) — **never grab** (`EVIOCGRAB` would steal the button from the compositor bind). Wheel:
  read `input_event`s, `EV_REL(2)/REL_WHEEL(8)`: value > 0 ⇒ −1 (previous), < 0 ⇒ +1; drain once at open.
  Permission: user in `input` group or a udev `uaccess` rule; `doctor` must report missing access.
  If Grail's capture is not Rust, the allowed fallback is a ≤ 200-line C helper `borg-evdev` that prints JSON lines
  `{"btn":"extra|side","down":bool}` and `{"wheel":±1}` on stdout and exits on stdin EOF — same semantics, no grabs.
* **HUD**: pure Rust `wayland-client` + `wlr-layer-shell-unstable-v1` + `tiny-skia` + `cosmic-text`; no GTK/C. Missing
  `zwlr_layer_shell_v1` or no Wayland ⇒ HUD silently off, notifications (`notify-send -a "Borg Capture" -h string:x-canonical-private-synchronous:borg-capture -t 2500|5000 [-u critical]`) instead. macOS/Windows: no HUD.
* Audio cues: `paplay --volume=24576` (tick 15000) or `pw-play --volume=0.38` (tick 0.22) of freedesktop sounds
  camera-shutter (burst), message-new-instant (rec start), audio-volume-change (rec stop, tick), complete (delivered), dialog-error;
  macOS afplay -v 0.3 Tink/Pop/Tink/Tink/Glass/Basso.

### 7.6 HUD exact spec (logical px; multiply by `wl_output` scale 1–4, `set_buffer_scale`)
* Layer **Overlay**, namespace `borg-capture-hud`, anchor **Top**, top margin 10, exclusive zone 0, keyboard interactivity **None**,
  input region = card rect only. Surface width 456 + 2·12 shadow pad = **480**; height = card + 24. Double-buffered wl_shm (memfd) slots;
  configure must arrive within 2000 ms, ready within 2500 ms, else HUD off. Never scan/mmap all system fonts on HUD startup; resolve only the active sans-serif family weights (fontconfig/Pango).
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
  prompt/response line, ≥ 48), others 38. Status dot r 3.5 + pill (255,255,255,15) r 8.5, text 9.8 px semibold (`status · focused` when
  it was last focused): idle dot (52,211,153) text (110,231,183); running (251,191,36)/(253,224,71); attention (251,146,60)/(253,186,116);
  detached (148,163,184,210). Title `workspace · title` 12.5 px semibold (248,250,252) selected / 11.5 px medium (203,213,225,225);
  previews `You: …` (203,213,225,235) and `Borg: …` (148,163,184,210) 11 px.
* Sent body: (34,197,94,26) r10, border (74,222,128,86), accent bar (34,197,94,245); `Sent to WS · title` 12.5 px semibold (187,247,208);
  quoted transcript ≤ 92 chars 11.5 px wrapped (226,232,240,235); height 40 or 68. Error body: (244,63,94,30) border (251,113,133,90),
  message ≤ 110 chars 12 px medium (254,205,211,250), height 50.
* Pointer: right button anywhere = cancel; left on ✕ = cancel; left on a row = select. Wheel per `wl_pointer.frame`: prefer
  `axis_value120` (±120 per step) over `axis_discrete`, else continuous axis in 14 px steps — never double-step within a frame;
  scroll ignored unless `scroll_switch` enabled; selection wraps (rem_euclid); only during Recording with > 1 session.

---

## 8. Acceptance checks for Grail 0.4.0
1. Idle TUI with no running work: 0 redraws over 10 s (instrument frame counter). Running tool, nothing streaming: ≤ 1 redraw/s
   plus 8.3 Hz spinner only while its row is visible.
2. Golden-frame tests at 80×24 and 160×48 for: message badges, collapsed/expanded tool row, run accordion, unified + split diff,
   code block wrap, table + stacked table, plan card, status row, footer, team drawer — RGB-exact against §1.
3. Mouse: wheel burst of 32 events produces one eased scroll; thumb drag tracks pointer; drag-select + release copies identical
   bytes to OSC 52 (`ESC ] 52 ; c ; BASE64 BEL`, tmux-wrapped `ESC P tmux; ESC ESC ]52… BEL ESC \`, max 100 000 raw bytes; native
   clipboard preferred unless `SSH_TTY`/`SSH_CONNECTION`).
4. Kitty: Shift+Enter, Alt+Enter, Ctrl+J and raw LF all insert a newline; Esc arrives undelayed.
5. Capture: tap < 260 ms ⇒ still; hold ⇒ burst ending ≤ 15 ms after release; second tap during recording stops & sends; right-click
   cancels with no prompt delivered; `session.prompt` retried with the same `message_id` never duplicates.
