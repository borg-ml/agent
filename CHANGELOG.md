# Changelog

User-visible changes. Release pages use these highlights and link to the full
Git comparison.

## Unreleased (since 0.33.10)

- **Fix startup hang/crash in `borg-ui` on desktop and mobile (`grail-ui` `1b47510`):** stopped `gui_vk_end_frame()` from overwriting `r->last_submit` with `gr_queue_present_damaged()`'s unsignaled software counter (which caused `gr_fence_wait()` to deadlock permanently on Frame 2 across Linux, macOS, Windows, Android, and iOS), synchronized prior-frame completion before `gui_vk_resize()`, guarded Vulkan 1.1 drivers lacking core `vkWaitSemaphores` (with `vkWaitSemaphoresKHR` / `vkQueueWaitIdle` fallback) and fixed the `signal_values` stack array length in `grail_graphics_crossplatform.patch`, and moved Android's inset listener staging state out of `phone_window` with atomic `platform` publication so `onCreate` cannot race `android_main`.

## 0.33.10 (2026-12-30)

- **Non-blocking `ask_user` by default (`blocking: true` opt-in):** `ask_user` now opens the interactive quick-pick card and returns immediately (`pending: true, blocking: false`) across direct tool calls, Code Mode (`borg.ask_user`), and the `borg_agent` MCP bridge without stalling the turn or pausing active long-running goals; answers submitted on the card are delivered automatically to the session. Passing `blocking: true` preserves synchronous waiting and goal pause when the agent is genuinely blocked, with tool schema and system prompts discouraging `blocking: true` on long-running tasks.

## 0.33.9 (2026-12-30)

- **Faster text shaping, Vulkan rendering, and mobile responsiveness (`grail-ui` `ce88827` + `borg-ui`):** wired the new cached HarfBuzz `ui_type::Shaper` into `ui_window::Window` (reusing parsed `hb_face_t`, styled `hb_font_t`, `hb_buffer_t`, and `hb_raster_draw_t` across calls for ~16× faster `measure_width` and ~1.9× faster rasterization); double-buffered Vulkan frame command buffers and mapped storage rings with timeline-fence pipelining instead of per-frame `gr_queue_wait_idle`; added dirty row-band atlas sub-rect uploads and a persistent staging buffer + reusable command buffer/fence in `grail_graphics_crossplatform.patch` (eliminating 4 MiB per-upload `vkAllocateMemory` + `vkQueueWaitIdle` stalls on mobile/cross-platform builds); bypassed `scene_tex` + `blit_swap` when `glass_count == 0`, scissored Kawase blur passes to active glass panel bands, and simplified flat-interior `liquid_glass.frag` sampling from 5 taps to 1; replaced Android's per-pump JNI inset reflection storm with `OnApplyWindowInsetsListener`, throttled mobile fling polling from 500 Hz to 120 Hz, and made `gui_wl_peek_event` non-blocking.
- **Faster transcript layout, rendering & glyph/width caching (desktop & mobile):** replaced O(W²)/O(C²) inline-code prose wrapping with O(W) incremental measurement + O(log C) binary search, preserved finalized streaming prose parts and pooled rows across scroll/toggle actions instead of wiping the layout pool, cached focused-tool inspector rows across scroll frames, precomputed per-part code-fence state and `pretty_meta` on `Message`, replaced O(R²) `row_y` layout scans and per-frame `Message` clones in `paint()` with O(R) prefix sums and zero-copy views, switched `Window` label/width hash caches from full-table rebuilds to O(1) tombstone reuse, bounded the aurora/glow quad to its active bottom band, and quantized running ribbon/atmosphere texture updates.
- **Faster streaming & lower mobile/desktop UI latency (client & network pipeline):** batched WebSocket relay frames into a single SQLite transaction per frame, replaced `WsDecoder::next`'s O(N²) front-shift with an O(1) cursor, capped `Conn::pump` per-call socket reads, switched `borg_client` event polling/compaction to zero-copy `mem::replace`, fixed a leaked transaction in `borg_client_clear_summary`, replaced per-`SessionSummary` full SQLite table scans and O(N²) sorts with incremental in-memory row updates and O(N log N) sorting, throttled background peer discovery and multi-host directory rebuilds, and tightened interactive per-frame pump budgets.
- **Hash-derived session IDs & archived thread deletion:** derived new session IDs from SHA-256 (`borg:session-id:v1:` over the command/seed UUID, RFC 9562 v4-formatted) so consecutive sessions no longer share identical timestamp prefixes while keeping `CreateSession` retries idempotent; added `borg_store_delete_session` and the `session.delete` daemon RPC (for idle archived threads and their subagent subtrees) along with a trash button and inline `Delete?` confirmation pill on archived rows in the sessions sidebar.
- **Persist unsent GUI prompts across quit and restart by default:** enabled private `desktop-drafts` persistence by default in `borg-ui` (opt-out with `BORG_UI_DRAFTS=0`), removed the single-window directory lock that silently disabled saving on additional windows or quick restarts, persisted unsent new-chat drafts (keyed by computer and folder) and subagent/director switches, flushed drafts before close and hot-restart, and preserved unsent new-chat drafts across `Restart UI`.
- **Choose Project computer dropdown & copyable thread ID:** turned the computer indicator in the Choose Project modal into a clickable host dropdown when multiple computers are paired, and added one-click full thread UUID copying from the sessions sidebar (next to the Archive/Unarchive icon) and the `Ctrl+Shift+P` command palette.

## 0.33.8 (2026-12-30)

- Tagged without publishing; superseded by 0.33.9.

## 0.33.7 (2026-12-30)

- **Post-compaction continuity across all providers:** capture the immediately preceding visible assistant reply (up to 6 KB, keeping both opening context and closing recommendation/offer) across all ACP compaction paths (Borg `/compact`, agent-initiated `compaction_update` such as Muse, and silent compactions, preserved across double `/compact` and session resume) and prepend it once to the next user prompt; on non-ACP providers (OpenAI/Codex, Claude, and Chat Completions lanes), guard `plan_compaction_split` so a large follow-up prompt still retains the immediately preceding assistant reply verbatim, keep head+tail instead of head-only when truncating assistant replies for compaction transcripts/offline summaries, and instruct compaction prompts to preserve any pending assistant recommendation, options, or question awaiting user reply.
## 0.33.6 (2026-12-29)

- **Non-blocking image send & cleaner Answered card:** moved disposable `blob-cache` image/preview writes and composer prompt-history writes off the main GUI thread onto `tui_select::FileWriter` (removing synchronous `fsync()` stalls under heavy disk I/O), added a bounded in-memory upload cache for instant zero-disk-read echo rendering and recall, fixed a hover-preview GPU texture leak, and removed the vertical left accent bar from inline Answered/dismissed question cards.
- **Unified Settings & Accounts menu:** embedded `Accounts & usage` natively inside Settings as the first section (`Ctrl+,` / `Ctrl+1–7` / `Ctrl+Tab`), removed the separate fullscreen Accounts screen and redundant Sessions header button, and redesigned all seven Settings sections around grouped warm-obsidian cards, a grouped navigation rail with live connected-provider count badge, recessed segmented controls (semantic colors on Access mode), frosted action buttons, accurate status indicator dots, and clean provider wrap-around navigation with zero shortcut-key text leakage.
- **Ask User Liquid Glass redesign & inline thread Q&A:** rebuilt `ui_question.grl` with Borg's native `18px` G2 squircle Liquid Glass sheet, 115 ms cubic-out entrance, borderless rows, squircle keycaps, warm `ui_palette` tokens with inline `Recommended` badges, fixed live `question` notice sync (`ui_sessions.grl`), hid the redundant status-strip attention chip while the card is open, and persisted/rendered answered and dismissed `ask_user` Q&A directly in the thread (both GUI and TUI, with automatic recovery for historical `ask_user` tool cards).
- **UI surface consistency & calmer failed actions:** aligned the approval bar, composer attachment chips & hover preview, Connection sheet, Project Work board, Choose Project modal, Plan and Background popovers, reading-mode hint bar, floating Paste pill, and Review `Allow session` button to the unified Liquid Glass material and `ui_palette` accents; toned down failed action groups and rows so only the `!` marker is red.

- The `jq` shim now passes two-argument `all` and `any` filters to upstream jq instead of treating the input as an array.

## 0.33.5 (2026-12-29)

- **Voice-reactive dictation aurora (desktop & phone):** fixed the daemon meter drop race when audio arrives between ticks, switched Linux PipeWire capture to unbuffered 20 ms chunks (`stdbuf -o0 pw-record --latency 20ms`), added adaptive noise-floor tracking, three-band motion, smooth gap decay, and a partial-result fallback on Android, and calibrated listening colors and lift above the composer dock for the linear HDR compositor.
- **Calmer aurora states:** slowed aurora drift by 50%, removed all aurora colour in `idle` sessions (and the Sessions list), and added a gentle deep blue-violet drift with zero aurora green while parked in `waiting`.

## 0.33.4 (2026-12-29)

- Tagged without publishing; superseded by 0.33.5.

## 0.33.3 (2026-12-29)

- Unused empty `New session` drafts no longer flash in the Sessions list while connecting or reconnecting before disappearing once synced.

## 0.33.2 (2026-12-29)

- Faster, more reliable images on phones and off-LAN connections: `borgd` serves compact resized previews inline (preserving transparency for PNGs and exact originals when opening the lightbox), streams image chunks lazily with explicit cancellation when backing out or switching images, bounds remote TCP and relay queues so chat controls stay responsive during downloads, and keeps open image downloads resumable with live progress across brief drops.

## 0.33.1 (2026-12-29)

This is the first packaged release of the 0.33 series. It fixes Windows startup by using Borg's bundled library instead of looking for a separate `crypto.dll`.

- **Connect your computers.** Sign in on the phone and authorize it from a trusted computer. You can self-host the directory and relay, or keep using QR pairing without an account.
- **Invite someone to a chat.** Run `borg share --list`, then `borg share SESSION_ID`. Guests can watch from a browser without an install. Only use `--chat` with trusted collaborators: their prompts can direct your agent.
- **Use less mobile data.** Reconnects skip unchanged chats and settings. Hidden chats stop streaming details. Large successful tool cards load on demand. Borg retries after network changes and distinguishes queued prompts from delivered ones.
- **See GIFs move inline.** Update both `borgd` and `borg-ui` for animated images in new messages. The folded spinner now uses Sunburst colors and the northern lights behind the composer are softer.
- **See your voice while dictating.** A violet and pink aurora reacts to bass, mids and treble on desktop and iPhone. On Android it follows the recognizer’s volume when available.

[Set up Connect and browser guests](https://github.com/borg-ml/agent/blob/v0.33.1/docs/borg-connect.md) · [Slow-link measurements](https://github.com/borg-ml/agent/blob/v0.33.1/docs/remote-low-bandwidth.md) · [All changes since 0.32.6](https://github.com/borg-ml/agent/compare/v0.32.6...v0.33.1)

## 0.33.0 (2026-12-29)

- Find the session ID for a browser invitation with `borg share --list` on the host.
- Remote chats load large successful tool cards and diffs on expansion. Auto-expanded cards, failures, approval prompts and local sessions keep their full previews.
- Reconnecting phones and desktop clients skip unchanged model menus and preferences without delaying questions, permissions or turn status.
- Browser guests join without an install or account. The same-origin `/join/` page streams messages, attributes guest prompts, and reconnects in memory without saving invite secrets.
- Use `borg share SESSION_ID` for a view-only browser invite, `--chat` for a trusted collaborator, and `--stop` to disconnect guests. Guests cannot approve actions or browse other chats.
- Sign in once on a phone, get approval from a trusted computer, then choose which linked computers to pair. QR pairing stays available without an account.
- Link a host with `borg up --connect https://SERVER`; list, approve and revoke account devices with `borg remote`. Hosts apply revocations after reconnect without touching unrelated QR pairings.
- Self-host the optional Borg Connect directory to link computers and approve devices through your identity provider. Account-wide trust requires explicit enrollment.
- After network changes Borg tries alternate routes sooner, checks the paired host before switching, and keeps pending messages on their original connection when possible.
- Phones distinguish drafts, messages queued on the phone and host-confirmed delivery. Timed-out messages resume without sending twice, and temporary push relay failures are retried.
- On reconnect, updated clients compare the summaries saved on the phone and download only changed rows when possible. Cold opens page conversations with recent and urgent chats first.
- Several invitations can stay open at once on the updated relay, without issuing a new QR code when a second phone joins.
- The northern lights behind the composer glow in shorter, softer patches rather than tracing a continuous wave.
- On phones and remote connections, tap to load large or unknown-size images and file previews. Small and cached previews, including animated GIFs, still display inline.
- Going back to Sessions or backgrounding the phone stops streaming the chat and polling its details. Approvals and unread counts keep updating, and reopening shows cached messages while catching up.
- Larger text and tool updates and history pages now use less bandwidth. Smaller send batches keep approvals and pings responsive.
- Reduce streamed tool traffic without shortening approval details or completed results.
- On slow connections, Borg no longer throws away and re-downloads a session list that is still arriving.
- Animated GIFs shared in chat now play inline and in the full-screen viewer. Play or pause them in the viewer. Reduced motion keeps them still until you press Play.
- Centered the Back arrow and label in the image viewer and lifted the button slightly to balance the glass header.
- The main running spinner flows through five ribbon shapes with shifting aurora colors. Reduced motion keeps it still.

## 0.32.6 (2026-12-29)

- The main running timer now has a folded ribbon spinner. Sidebar, tool and subagent indicators stay compact.
- A soft aurora behind the composer moves while Borg works and settles at idle. It’s visible on both solid and translucent backgrounds. Reduced motion keeps it still.
- On Android and iOS, swipe left or right to archive a chat or restore an archived one. A yellow strip with one icon replaces the changing swipe labels and permanent Unarchive buttons.
- Type in **Find session** (Ctrl+K) to search archived chats alongside recent ones, even when Archived is collapsed. Opening a match does not unarchive it.
- Each chat in Sessions shows one live count for running and waiting subagents combined. In the desktop sidebar the number sits below the status icon, leaving every spinner the same size.
- Archived chats get twice the room where space allows and use spare height on tall screens. Scroll smoothly with a wheel or trackpad, or drag the scrollbar to jump through a long history.
- Gemini chats and subagents now share one Antigravity server per daemon for the same login and permission settings, instead of keeping a server running for every chat. Borg rejects missing or conflicting conversation IDs before sending prompts.
- Sidebar chats show the project first, followed by the computer and time. Local chats use “This PC”.

## 0.32.5 (2026-12-29)

- Short, single-line code blocks fit their text and center it vertically. Wrapped commands and multiline examples keep the full width.
- The floating chat title refracts the conversation as you scroll instead of blurring it behind the label.

## 0.32.4 (2026-12-28)

- Phones can now learn an existing computer’s Tailscale route when reconnecting over Wi-Fi, without pairing again. Connection shows which route is active and when mobile data needs Tailscale.
- The Project picker suggests matching folders as you type. Use Tab or the chevron to browse inside, Shift+Tab to go up, and Enter to open. Local projects include folders you haven’t used in Borg yet.
- Sending a new message in an archived chat now restores it in the app even when the computer is still running a pre-0.32.1 daemon. The chat stays archived if you just open it, an upload fails, or a send is replayed.
- Switching models now keeps supported reasoning levels and replaces unsupported ones. For example, switching from Astra’s persistent mode to Gemini 4 Neon selects high.
- Remote shell results include the number of bytes omitted from stdout and stderr, just like local results.
- Remote shell requests over the 16 KiB peer limit now report the encoded size and how to split the command instead of saying the peer went offline.

## 0.32.3 (2026-12-28)

- Settings fills the window without showing chat text underneath. Descriptions and controls wrap to fit narrow windows.
- Connection now fits the available space, keeps the log separate from the buttons, and uses an opaque panel.
- The native app and TUI label background compactions separately, including when reopening chats with a recorded background marker.
- Paste confirmations keep the standard glass style and sit above the attachment chips. Previews and remove buttons follow wrapped rows.
- Long image captions wrap beside Inspect instead of running into the action or losing the end of the sentence.
- A faint line separates exchanges in the chat transcript without adding space or changing message styles.
- Recentered the Borg app icon on Android, iOS, macOS, Windows and Linux while keeping its original lettering and shadow.

## 0.32.2 (2026-12-28)

- **New** starts in the selected computer’s home folder, not the open chat’s folder. Compact **Computer** and **Project** pickers let you change either before sending.
- Choose a model, effort, speed and access level below the composer before the first send. Draft choices apply to that chat without changing the computer’s defaults.

## 0.32.1 (2026-12-28)

- Sessions and Archived scroll independently in the desktop sidebar. Both lists show counts, and the connection indicator shows how many paired machines are online.
- Sending a new message in an archived chat brings it back to Sessions. Opening the chat or replaying an old send leaves it archived.
- Route `jq` filters using `map_values` to the system jq instead of failing in the fast shim.

- **New** and **Find session** in the desktop sidebar now use the same glass and hover highlights as the other Sessions controls.
- Call OpenAI Sound directly from Python or Bun with `borg.generate_audio(prompt, seconds, out)`. The tool returns the file receipt, not audio bytes. Discover the method and parameters with `borg.tools("sound")`.
- Generate effects and ambience with `borg sound --subscription` using the signed-in OpenAI Sound plugin. Preserve each WAV, signed `.dat` and receipt. No speaker playback, agent loop or API-key fallback.

- Analyze one WAV or compare two with `borg listen --subscription --model gpt-6.3-astra`. Returns ordered input hashes, response ID and token use. No playback or fallback to API billing.

## 0.32.0 (2026-12-28)

- Inspect 3D models in the conversation. Drag to orbit, zoom, switch to wireframe, or reset. No WebGL or game engine is needed.
- Preview animated images and SVGs, page through PDFs, read documents and filter spreadsheets on desktop and phone. Shared documents stay read-only.
- Play audio and video on demand with system playback controls on phones, mpv on Linux, and the associated player on macOS and Windows. No autoplay.
- Code Mode can publish a bounded, durable file preview from Python or Bun with `borg.show_preview(path)`. The tool returns metadata instead of feeding binary data into the model.
- Live HTML on Linux animates in the visible conversation, not just in the expanded view. A single isolated, muted renderer pauses when hidden and honors reduced motion.
- Compact agent messages show the message and a short sender instead of a participant UUID. Delivery checks show the status instead of a message ID.
- New session opens straight into a draft when the project is known. Tap **Run on** to change computer or folder without losing the draft.
- Android Back dismisses the current panel or returns from a chat to Sessions. Navigating away no longer stops an active turn.
- Desktop and mobile show sessions from all directly paired machines together. Pick where to run a new chat, and reopen it on its own machine after leaving the app. Offline and view-only machines cannot receive new work.
- Paired-device permissions now survive daemon restarts. View, approve and operate roles are enforced on session controls, and a failed save no longer changes live access.

## 0.31.2 (2026-12-28)

- On Android and iOS, swipe left on a session to archive it. Expand Archived and tap Unarchive or swipe right to restore the session without opening it.
- Release uploads automatically recover from a stalled connection by checking the draft and retrying only unmatched files.

## 0.31.1 (2026-12-28)

- On Android, press and hold an empty composer or an existing draft to show Paste. Tap Paste to insert clipboard text without sending the message.
- Release builds use a separate iOS runner pool, overlap native and end-to-end checks, transfer packages in parallel and verify every uploaded digest. Retries skip matching files.
- Release recovery can resume a tagged build after new work lands on main. It checks the remote tag and packages only its source in a temporary checkout.
- Pending prompts now show image previews, animated Sending, Queued or Steering badges and a Not sent yet label. ↑ restores the actual attachment to the desktop composer, even with an empty image cache. Background controls only appear on actions the daemon can detach.
- An unfinished tool that stops generating no longer holds a human steer indefinitely. Healthy calls still finish normally. Pending recall can check the exact prompt before taking it, and the live session response identifies which actions can move to the background.
- Terminal recall restores pending image chips even without local image data. Explicit `/queue` and `/steer` keep attachments, and partially generated calls no longer offer background actions.

## 0.31.0 (2026-12-28)

- Sessions gains glass New and Find controls, a Settings shortcut and a named connection indicator that opens route details. Initial subagent briefs open in full below a calmer header. Active goals and working agents have motion-aware sweeps.
- New chat opens a recent-project picker with a custom folder option. Choose a directory and compose a draft without creating an empty session. The first send creates the chat.
- Improved prompt cache reuse. Changes to live skill lists no longer rewrite native instructions. Codex subscription turns preserve earlier effort changes across follow-ups and restarts, while API-key requests keep using their own settings.
- Active goals and working subagents now have gentle sweeps in the terminal. Disabled animations and reduced motion stop the sweeps and their redraw timers.
- Fixed model switches after silent Gemini/Antigravity compaction. Borg now saves a portable summary and recent messages, retains the full journal, restores from damaged snapshots, and no longer reports a pre-trim count or transport details as chat status.
- Sessions now show live running and waiting subagent counts in the sidebar, full-screen picker and TUI. Agents can name and retitle a conversation when its focus changes; user-set titles stay locked.
- Added `/project` in desktop and terminal chats plus agent board tools. Pin a project from a home thread, inspect and page through its work, and hand claims to teammates without starting a turn.
- Added `borg project` for durable local project boards shared by linked Git worktrees. Track prerequisites, exclusive claims, revision-checked handoffs, review evidence and task history independently of session plans.

## 0.30.13 (2026-12-28)

- Coordinated `borg-ui` semantic colors with `borg` TUI across transcript actions, statusline, composer footer, sidebar, and popovers via a shared `ui_palette` module: distinct domain colors for running, waiting, subagents/delegation, watchers, peers, background shells, goals/to-dos, effort/speed/access modes, completed tool category micro-markers, failed/cancelled action-group badges, and subtle left containment rails on expanded action groups.
- Fixed collapsed action groups in `borg-ui` rendering a phantom inner scrollbar and hijacking wheel scrolling; inner action scrollbars and scroll capture now activate only when an action group is expanded and overflowing.
- Added a collapsible `Archived` section (collapsed by default, matching the sidebar) to the full-screen `Sessions` view with keyboard/mouse toggle, live right-pane preview, click/Enter to open archived chats, and hover Unarchive buttons.
- Added floating hover thumbnail previews and click-to-open image viewer support on both composer attachment chips (`Image #N`) and inline `[Image #N]` tokens inside the composer input.
- Merged the top-left Back (`‹`) and Expand Sidebar buttons into a single unified floating Liquid Glass segmented pill and removed the top transcript clip band so scrolled images and text flow cleanly behind the floating pill.
- Polished the desktop Sessions sidebar into a flush integrated rail (removing the floating double-bordered box), quieter compact header, aligned vertical icon/text rails, `folder · age` subtitles without lone `~` lines or hover title reflow, generous `Archived` divider spacing, and a deduplicated connection footer aligned to the composer bottom bar.
- Added matching vertical divider bars between all bottom composer-bar items (left `model | effort | speed | access` and right `path | quota | context`) so the bottom strip matches the top status strip.
- Replaced the blocky sidebar Archive and Unarchive icons with crisp anti-aliased GPU SDF icons (`grail-ui` `a3054d6`) centered inside rounded-square hover buttons.
- Fixed clicking archived sessions in the desktop sidebar so `select_row` and `resume` open and display archived chats cleanly.

## 0.30.12 (2026-12-27)

- Added Borg’s native `ask_user` interactive quick-pick tool across direct providers, Code Mode (`borg.ask_user`), and the `borg_agent` MCP server, with a calm Liquid Glass question card in `borg-ui` and matching docked quick-pick panel in `borg` TUI (1-click and `1`–`9` selection, auto-advancing multi-question tabs, one-click `Use recommended` / `Shift+Enter` / `r`, custom replies straight from the composer, `Esc` dismiss, chat-message fallback, and active-goal pause so durable goals never auto-answer open questions).
- Redesigned the desktop sessions sidebar into a flat recency-first list with subtle per-row directory tags, an understated selection highlight (removing the left accent bar), hover Archive/Unarchive buttons, and a collapsible Archived section. Live activity sorts sessions by most recent action while pausing re-sorting whenever the pointer hovers the sidebar or Resume is open.
- Fixed stale model names in thread headers after mid-turn model switches, `[models] fallback`, live config updates, or compaction: `borgd` now updates the active turn’s stamped attribution on route/effort/speed changes and every step launch, and `borg-ui` splits assistant headers and highlights the change when a turn switches models mid-flight.
- Added subtle vertical divider bars between items on the composer’s top status strip (`idle | 4 inactive | goal`, `waiting | 1 subagent | goal | to-dos | watcher`) matching the footer dividers.
- Restored inline `[Image #1]`, `[Image #2]`, `[Image #3]` tokens inside the GUI composer and sent messages (matching TUI) so both you and the AI see exact image order and references in prose, with subtle token highlights, matching numbered attachment chips, atomic Backspace/Delete/Cut removal, Ctrl+Z undo restoration, history-navigation stashing, and `StartBlobUpload` name labels.
- Fixed `ui_window.grl` SDF icons/spinners to apply `origin_x` consistently, animated `TURN_STATE_CANCELLING` sidebar rows, and removed the font-missing `▮▮` glyph from paused/blocked Goal transcript headers.

## 0.30.11 (2026-12-27)

- Prioritized human messages over subagent/team traffic in `borgd`: queued human prompts now run ahead of buffered subagent messages instead of being starved across turns, human steers are admitted without buffered subagent reports mixed ahead of them, subagent updates wait until an unanswered human prompt receives a visible reply, non-waking (`wake: false`) team notifications no longer force extra turns at step end, and subagent messages no longer background a running bridge command during an unanswered human turn.
- Clarified when remote access is only verified locally. Pairing, `borg remote status`, and the phone connection sheet now identify direct-only routes, explain the off-Wi-Fi check, and distinguish a failed attempt from an active connection.
- Refresh in Accounts, Refresh status, and `borg accounts refresh` now bypass the provider usage cooldown once, across all comparison batches. Background polls stay cached. Stale data is labeled, and the composer and sidebar only show limits from the active login.
- Redesigned the desktop sessions sidebar with an inset glass panel, a visible Find control and shortcut, larger touch targets, workspace counts, activity cues and a clearer selection. The sidebar adapts to the window and reveals an offscreen selection without resetting manual scrolling.
- Stabilized thread and folder positions across live updates in the sidebar and Resume menus. Statuses and ages still refresh, and clicking a thread follows its ID rather than whichever row arrives next.
- Fixed disappearing composer lines and running timers in long-lived windows. The GPU text cache now leaves room for changing labels even when older labels are still on screen (`grail-ui` `90d943f`).
- Fixed valid `jq` conditionals such as `if .online then . else null end` failing in Borg shell commands by forwarding them to the system `jq`.
- Fixed inactive subagent ordering in the subagent menu across both `borg-ui` and `borg` TUI (`ui_team.grl`, `tui_widgets.grl`, `tui_app.grl`, `rt_daemon.grl`):
  - `borgd` now stamps `updated_ms` on subagent state transitions (`tree_delta`) and includes `updated_ms` in `team.roster`.
  - Inactive subagents now sort most-recently-active/stopped first (descending `updated_ms`, with UUIDv7 recency fallback and preserved live `SubagentTreeDelta` bumps when connected to older daemons).
- Fixed mobile soft keyboard failing to reopen after using voice dictation (`borg_ui.grl`, `ui_window.grl`, `ui_composer.grl`, paired with `grail-ui` `63fe48a`):
  - Tapping the composer Mic button now dismisses the soft keyboard (`Window::dismiss_keyboard`) without permanently disabling composer text-input mode (`typing_on`), and dictation completion/error restores text-input mode defensively.
  - Updated the mobile composer text hit-target (`Window::set_editor_rect`) to span the full height of multi-line/dictated text while excluding the attach, mic, and send buttons.
  - Fixed Android `gui_wl_set_text_input` (`grail_android.c`, `GrailActivity.java`) to always invoke `typing(true)` with a posted `showSoftInput` retry so tapping back into the composer reliably reopens the keyboard after dictation or system Back dismissal.

## 0.30.10 (2026-12-27)

- Overhauled remote and mobile connection, sync, and pairing reliability across `borg-ui` (Android/iOS/desktop), `borg` TUI, `borgd`, `borg-relay`, `libborg_client`, and `grail-ui` (`fdf8466`):
  - **Eliminated stuck `Syncing…` state when opening threads**: added centralized `Browser::reconcile_active_session()` in `ui_sessions.grl` so opening or refocusing a session already `LIVE` (e.g. after background `Welcome` auto-resubscription) reconciles `live`, `know_turn` (via per-session turn-state caching and 1-RTT snapshot fencing), and bounded transcript hydration immediately; fixed Sessions-list status pills never reporting `Syncing` when no thread is open; added `SNAPSHOT_SYNC` (12 s no-progress / 60 s hard cap) and `older_wait` (12 s) watchdogs in `borg_client` with escalation from failed incremental syncs to full fresh-page snapshots.
  - **Eliminated hours-long `Connecting…` / roaming stalls**: replaced blocking DNS with a cross-platform bounded async multi-address resolver (`native/borg_sys` + `net_tunnel::Conn::open_async` with RFC-8305 IPv4/IPv6 interleaving and numeric fast path), added multi-candidate transport racing in `client_link.grl` (primary direct + 600 ms delayed relay hedge with separate public-CA TLS context and atomic `borg_client_transport_connected_on` winner commitment), fixed the pre-`Welcome` partial-success route-rotation trap with a 10 s stability window, enforced nonce-correlated fresh-`Pong` wake probes and 30 s outbound-idle `Ping` keepalives, added suspend-inclusive `bg_ms` and filtered network fingerprinting on Android/iOS (`grail-ui`), and wired multi-fd polling into `tui_app.grl`.
  - **Added host-side relay registration watchdog & credit-aware daemon poll servicing**: `rt_daemon.grl` now uses non-blocking relay connect/WS-upgrade with a 15 s connect deadline, 20 s WebSocket `Ping` / 45 s verified `Pong` watchdog, immediate `flush_tx()` on `relay_on_online` and `Pong`, jittered reconnect backoff, `relay_verified`/`relay_connecting`/`relay_last_verified_age_ms` fields in `remote.status`, credit-aware `peer_has_runnable_output()` poll servicing (`net_mux::Scheduler::has_runnable`), atomic PSK rollback on device persistence failure, and increased `borg-relay` cold-start allowlist grace from 5 s to 20 s.
  - **Prevented surprise logouts and destructive re-pairing**: separated retryable relay HTTP 401/403 (`BORG_TRANSPORT_RELAY_AUTH`) from host-revoked `UNAUTHORIZED` (`BORG_LINK_AUTH_BLOCKED`), fixed swallowed `auth_blocked` during startup burst, made the pairing/auth-blocked screen non-trapping with Back/Retry access to cached chats, staged QR pairing in an in-memory client before committing so failed or cancelled pairing never wipes existing per-host caches/outboxes, hardened Android Keystore (`lookupMasterKey` read-only vs write-only creation + transient retry) and iOS Keychain (`SecItemUpdate` before `SecItemAdd`) so temporarily unavailable keystores never look unpaired or silently rotate `device.key`, added `list_due` timeout/retry and non-destructive `sessions.list` catalog reconciliation, added bounded tail-window transcript loading on mobile (`borg_client_cached_blocks_window`), and redacted raw LAN/Tailscale IPs in copied link diagnostics.
  - *Upgrade note*: upgraded mobile/desktop clients immediately benefit from UI sync reconciliation, multi-candidate relay hedging, async DNS, wake probes, and auth/storage fixes against existing `v0.30.1–v0.30.9` hosts; the host-side relay registration watchdog and credit-aware poll servicing activate once the host `borgd` upgrades to `v0.30.10`.

## 0.30.9 (2026-12-27)

- Fixed mobile and desktop `borg-ui` app crash/exit when clicking a thread in the Sessions list (`ui_sessions.grl`, `borg_ui.grl`):
  - `Browser::resume` and `focus_subagent` no longer return fatal errors when `borg_client_sync_state` returns `NOT_FOUND` for a newly-loaded/cached thread, when `borg_client_unsubscribe` returns `NOT_FOUND` after a reconnect/offline detach, when the target thread is already subscribed (`state != DETACHED`), or when `self.client == 0` while offline.
  - `borg_ui.grl` now handles a failed thread open gracefully with a toast instead of exiting the main event loop.
- Replaced the Settings `Left sidebar` toggle with a dedicated top-left Liquid Glass sidebar button right next to the `<` back button whenever the desktop window is wide enough (`>= 760 px`), paired with a matching macOS/T3 Code panel icon on both the expand button and the sidebar's collapse button (`borg_ui.grl`, `ui_sidebar.grl`, `ui_settings.grl`).
- Fixed Android ANR (“Borg isn’t responding”) and out-of-bounds crash when syncing long chats or tapping **Jump to bottom** in `borg-ui`:
  - Fixed an infinite loop in `ui_reading::clip_ellipsis` (when multi-byte UTF-8 punctuation such as `—`, `·`, `…`, or emoji straddled the narrow phone truncation boundary, `lo = cut` made zero progress) and out-of-bounds `b[b.len()]` indexing across all five UTF-8 truncation helpers (`ui_window::ellipsis`, `ui_reading::clip_ellipsis`, `ui_team::clip_str`, `ui_bg::clip_ellipsis`, `ui_composer::truncate_cwd`, plus fixing a trailing continuation-byte bug in `truncate_cwd`) via a shared bounds-safe `ui_window::utf8_floor` helper.
  - Capped non-live `borg_client_cached_blocks` preview reads to the newest `2 * page_blocks` rows via a reverse primary-key scan when paged sync is active, added time-budgeted inbound transport draining (`Link::recv_budgeted`, 32 ms) and event polling (`Browser::pump`, 40 ms) so mobile input loopers (`ALooper`) never starve during sync bursts, removed redundant image SHA-256 hashing/retry storms in `ui_images::fetch_or_decode`, replaced `Transcript::load`'s $O(N \cdot M)$ expanded-block scan with a sorted linear pass, and skipped empty `batch` copies when `Reader::rebuild` walks backward across collapsed tool groups.

- Added mobile & cross-platform text selection with automatic clipboard copy in `borg-ui` (paired with `grail-ui` `ece08a7`):
  - On Android and iOS (`grail_phone.c`), long-pressing (380 ms) enters selection mode highlighting the word under your finger and lets you drag across words/lines/blocks to extend the selection (with edge auto-scroll), and double-/triple-tap selects a word or line.
  - Releasing a transcript, read-only file viewer, or terminal selection now automatically copies the selected text to the OS clipboard on Linux, macOS, Windows, Android, and iOS (with a brief `Copied` toast) without overwriting clipboards during editable composer selection.
- Upgraded `borg` toolchain pin (`borg/.grail-toolchain`) to latest verified Grail `f09ae7350`.
- Upgraded `borg-ui` typography with Clearstem / macOS CoreText-grade text rendering across all platforms (paired with `grail-ui` `8e858e4`):
  - Enabled auto-tapering optical stem darkening (`ui_type::stem_darkening` via `hb_font_set_synthetic_bold` in-place + `hb_font_set_ppem`), adding crisp CoreText stem weight at 1x desktop sizes (`~0.25 px` horizontal, `~0.16 px` vertical at 14 px Regular) while preserving glyph advances bit-for-bit, skipping color emoji, and tapering smoothly to zero on Retina/3x displays and heavy/large text.
  - Added dual-polarity `SkMaskGamma` (`gamma = 1.8`, `contrast = 0.25`) coverage compensation (`clearstem_glyph_cov`) in `ui_quad.frag` for both linear HDR Layer 0 (transcript) and UNORM sRGB Layers 1–3 (sidebar, composer, modals), unifying glyph weight across all layers and eliminating dark-mode OLED bloom and light-mode washout.
- Fixed unread indicators not clearing when opening or reading a thread in `borg-ui`:
  - `Browser::resume` now always clears unread state (including when re-opening the previously active thread from the Sessions list), sends both `FocusSession` and `session.mark_read` immediately, and records the thread's read `updated_ms` watermark so stale cached `SessionSummary` or in-flight `sessions.list` refreshes cannot re-light the unread dot until a genuinely newer message arrives.
  - Exiting a thread back to Sessions now sends `FocusSession(nil)` via `Browser::unfocus`, and `ui_sidebar.grl` never paints an unread dot on the active thread.

## 0.30.8 (2026-12-26)

- Fixed Markdown table column clipping and orphan punctuation wrapping in `borg-ui`:
  - Added per-column unbreakable-token minimum widths and square-root concave slack distribution in `compute_table_col_widths_with_min`, so wide description columns no longer crush sibling title or commit-hash columns below a single word.
  - Updated `wrap_prose_with_code` to keep inline-code tokens and attached punctuation (e.g. `` `a6d24b38`, ``) atomic, measure exact candidate lines, and cleanly break oversized single tokens at `/`, `-`, `_`, `.`, `,`, or UTF-8 boundaries so text never clips off cell edges.
- Fixed the invisible top-left back arrow (`‹`) on mobile transcripts (`borg_ui.grl`): centered `‹` inside `back_btn_w` instead of the full session-title pill width, added a divider between `‹` and the title, and made the full top-left pill tappable on phones.
- Added multi-file and non-image attachment support across **Android**, **iOS**, **Linux**, **macOS**, **Windows**, `borg-ui`, and `borgd` (paired with `grail-ui` `bf6ff54`):
  - Selecting multiple images or arbitrary files (PDFs, text/code, JSON/CSV, logs, archives, audio, etc., up to 16 attachments / 50 MiB each) now works in a single picker invocation on every platform (Android `ACTION_OPEN_DOCUMENT` + `EXTRA_ALLOW_MULTIPLE`, iOS multi-select Photos + Files picker, Linux `zenity`/`kdialog --multiple`, macOS `NSOpenPanel`, Windows `OFN_ALLOWMULTISELECT`).
  - `borgd` now preserves attachment filenames/MIME types, materializes non-image uploads to `<data_dir>/attachments/`, emits an `attached_file` transcript notice, and passes small UTF-8 text files inline (or binary/large files by saved path) to the agent.

## 0.30.7 (2026-12-26)

- Includes all unpublished `0.30.6` highlights (automatic inline `show_html` previews + `borg-html`, faster/unclipped inline images, multi-column Markdown tables, native macOS & Windows app icons, and composer/footer/reasoning-picker polish); moved Apple Silicon release runners from `macos-15` to `macos-26`.

- Fixed private-display drags being delivered as instant left clicks in frame-based apps. Drags now use the requested mouse button and support `duration_ms` and `steps`.

- Fixed Code Mode history queries and index pages over 64 KiB arriving as broken text instead of structured results.

## 0.30.6 (2026-12-26)

- Added automatic inline HTML previews and fixed inline image rendering in `borg-ui`:
  - Updated `borg/ui/html/borg-html` to use `borg-display` cleanly on Wayland when `xvfb-run` is absent, and wired `borg/tools/build.sh` (`install` and `gui`) to build and install `borg-html` + `borg-html-gtk` alongside `borg-ui` when `webkit2gtk-4.1` is present.
  - Added non-blocking, SHA-256 disk-cached `HtmlPreviewCache` (`borg/ui/ui_images.grl` + `ui_reading.grl`): `show_html` blocks now render inline inside the transcript automatically with their `<title>` header (no click required), while clicking opens the live interactive isolated WebKitGTK window.
  - Accelerated inline image loading (`RANGE_LEN` raised from 256 KiB to 2 MiB, synchronous 0 ms same-frame disk-cache decode, immediate event-loop wakeup while fetching/decoding, and a subtle `Loading image…` placeholder).
  - Fixed top-bar overlap and artificial `y = 64` image top cropping: transcript Pass 1 and Pass 2b now clip cleanly below `TOP_Y` on both desktop and phone so scrolled text, captions, and images never collide with the `<` back button or `Restart UI` pill.
- Polished `borg-ui` composer, footer, and reasoning effort picker clarity:
  - Replaced `Steer this run…` / `Steer` with clearer `Send a follow-up…` / `Send now` wording in the composer placeholder, shortcut hints, and Settings.
  - Labeled the footer's account limits (`quota 5h XX% · wk YY%`) and session context (`context ZZ% left`) explicitly with a subtle vertical divider between them so the percentages are never confused.
  - Gave every reasoning effort tier (`none`/`minimal`/`low`/`medium`/`high`/`xhigh`/`max`/`ultra`/`persistent`) a distinct, accurate description in `ui_picker.grl`, widened the picker card (`372px`), increased row height (`46px`), and added viewport-clamped row clipping so long tier lists never clip.
- Added full native Borg app icons across **macOS** and **Windows** (matching Android, iOS, and Linux; paired with `grail-ui` `70a9101`):
  - **macOS**: added Apple HIG squircle icon assets (`assets/borg-logo-macos.png` / `assets/borg-logo-macos-256.png`), embedded the icon directly in `borg-ui`'s Mach-O `(__DATA,__app_icon)` section so `[NSApp setApplicationIconImage:]` shows the Borg logo in the Dock & Cmd-Tab even on standalone launches or in-place updates, bundled `Borg.icns` + `borg-icon.png` into release packages & self-updates, and updated `scripts/install.sh` to install `~/Applications/Borg.app` for Spotlight and Launchpad.
  - **Windows**: added multi-resolution `assets/borg-logo.ico` (16–256px), embedded `RT_GROUP_ICON` directly into `borg-ui.exe` and `borg.exe` PE resources during packaging, wired `WNDCLASSEXW` / `WM_SETICON` / `Shell_NotifyIconW` in `grail-ui` to load the embedded or sibling icon, bundled `borg.ico` in release archives & self-updates, and updated `scripts/install.ps1` to create a Start Menu `Borg.lnk` shortcut.
- Replaced `borg-ui`'s flattened `·`-separated Markdown table fallback with a real multi-column GFM table renderer (`borg/ui/ui_reading.grl`): supports both outer-piped and pipe-less tables, column alignments (`:---`, `:---:`, `---:`), cross-part table boundary detection (keeping columns aligned across `msg.cuts` and emoji/RTL messages), water-filling column widths so narrow filename/status columns stay unwrapped while description columns wrap cleanly, full inline Markdown (code chips, bold, italic, clickable links) inside cells, rounded dark-glass table cards with elevated headers and subtle dividers, and drag-selection/copy.

## 0.30.5 (2026-12-26)

- Fixed Windows cross-compilation in `borg_gtools::ensure_shims_on_path` (`@if target.os == .windows { ... } else { ... }`) so Windows x86_64/ARM64 release builds succeed cleanly alongside the Grail Agent-Tools and mobile launch-readiness updates.

## 0.30.4 (2026-12-26)

- Launch-readiness polish for the iOS and Android apps (paired with `grail-ui` `db209a1`):
  - **iOS (`borg/phone/ios`)**: added Apple Privacy Manifest (`PrivacyInfo.xcprivacy`), export compliance (`ITSAppUsesNonExemptEncryption=false`), full iPhone + iPad app icons + `Assets.car` compilation via `actool`, iPad orientations, monotonic `CFBundleVersion` build numbers, `UIBackgroundModes` (`remote-notification`), native `UNUserNotificationCenter` authorization/delegate/badge clearing + `UserNotifications` framework link, and wired `ui_window::Window::alert` to native local notifications & haptics.
  - **Android (`borg/phone/android`)**: added `POST_NOTIFICATIONS` and `VIBRATE` permissions, `NotificationChannel` (`borg_alerts`) + native `showAlert` notifications & haptics, dark `Theme.Borg` launch theme + dark status/navigation bars (`#120F10`), API 31+ `dataExtractionRules` & `backup_rules` (keeping private keys/outbox out of cloud backup), predictive back (`enableOnBackInvokedCallback`), optional microphone `uses-feature`, and Google Play Store `.aab` App Bundle packaging alongside 16 KiB-aligned `.apk` builds.
  - **Mobile UX**: added a Back button and Escape/Android-Back handling to the pairing screen (`ui_pair::screen`) when adding another computer while already paired.
- Integrated the full Grail Agent-Tools ecosystem (`9379096865`) into Borg so agents automatically get Grail-speed drop-in tools and search bars:
  - Upgraded `borg/.grail-toolchain` to `9379096865dc` (bringing `lib/fuzzy`, `lib/diff`, `lib/json_stream`, `lib/loc`, `lib/outline`, and the 10 zero-libc `apps/g*` tools).
  - Added `./borg/tools/build.sh gtools` (`just gtools`) and bundled all 10 zero-libc Grail Agent-Tools (`ggrep`, `gfd`, `gjson`, `gfzf`, `gdiff`, `gwc`, `gsd`, `gloc`, `gast`, `gtools`) in `just install` and Linux release builds.
  - Added `borg_gtools` (`borg/src/core/borg_gtools.grl`): on POSIX `borgd` startup, atomically materializes strict-allowlist drop-in shims (`rg`→`ggrep`, `fd`→`gfd`, `jq`→`gjson`, `fzf --filter`→`gfzf`, `diff -u`→`gdiff`, `wc`→`gwc`, `sd`→`gsd`, `tokei`→`gloc`) into `<data_dir>/shims` and prepends `<shims_dir>` to `PATH` (respecting `GRAIL_SHIM_OFF=1` / `GRAIL_SHIM_OFF_<TOOL>=1` / `BORG_GRAIL_SHIMS=0`, with automatic upstream fallback on any unsupported flag, piped stdin without path for `rg`, interactive `fzf`, or complex `jq` filters).
  - Upgraded in-process Borg tools & search bars: `list_files` and TUI `@`-file search now use `lib/dirwalk` (zero-lstat `openat`/`getdents64`), `synthesize_unified_diff` now uses `lib/diff` (AVX2 Myers + Patience LIS), and TUI pickers + `borg-ui` session/command search (`ui_switch`) now use `lib/fuzzy` (`gfzf` AVX2 ranked fuzzy matching).

## 0.30.3 (2026-12-26)

- Added a toggleable t3-code-style left sidebar (`ui_sidebar`) to `borg-ui`: toggleable in Settings (`Appearance -> Left sidebar`), via `Ctrl+\` / `Ctrl+Shift+B`, or from the Command Palette (persisted as `ui_sidebar` in `borg.toml`), featuring workspace-grouped collapsible folders with per-folder `+` thread creation, live running/approval/attention/unread indicators, relative timestamps, quick search & collapse controls, and a bottom compact quota + Settings footer.
- Added a consistent compact 5-hour & weekly subscription quota readout (`5h XX% · wk YY%`, clickable to open Accounts) to `borg-ui`'s footer strip across all subscription providers (`claude`, `openai`/`codex`, `google`/`gemini` + Antigravity Claude/GPT buckets, `opencode-go`, `muse`), with automatic background quota refresh on connect, after turns, and periodically.
- Surfaced ACID persistent unread red dots and elevated coral-amber `!` `needs_attention` badges (with reason subtitles and click-to-dismiss pill on the active thread) across `borg-ui`'s Sessions menu, floating top-left back button, and active composer status strip.

- Added ACID persistent unread tracking and an elevated `request_attention` agent tool (`borg.request_attention(reason=..., clear=False)` in Code Mode): `borg_store` now persists per-session `unread_count`, `last_response_ms`, `last_read_ms`, `needs_attention`, `attention_reason`, and `attention_set_ms` in an ACID SQLite WAL `session_attention` table; `borgd` increments `unread` when a top-level turn finishes without an attached viewer, clears `unread` on focus / `session.mark_read`, preserves `needs_attention` until the user replies or dismisses via `session.clear_attention`, and propagates `needsAttention` + `attentionReason` over `SessionSummary` and `sessions.list`.

## 0.30.2 (2026-12-26)

- Added `export_history_message` tool (`borg.export_history_message(...)` in Code Mode) to write the verbatim public visible text of an earlier user message or assistant reply from the durable journal (including compacted multipart Markdown/UTF-8 messages) directly to a workspace file without loading its contents into model context; supports `selector` (`last_assistant`, `previous_user`, `last_user` with optional `offset`) and exact `sequence`/`event_id`, strips hidden thinking/tool/system/synthetic parts, enforces workspace permissions, scout read-only rules, undo capture, and no silent overwrite (`overwrite` defaults to `false`), and returns a compact receipt (`path`, `bytes`, `sha256`, `created`, `session_id`, `event_id`, `sequence`, `actor`, `created_ms`, `text_parts`).

- Fixed GPT / OpenAI Responses thinking display in both the daemon stream and UI: `prov_openai::ResponsesStream` now inserts `\n\n` between consecutive `reasoning_summary_part` items (matching `item_done` instead of gluing `**Title 1****Title 2**` together), `borg-ui` now uses a TUI-matching live `thinking_preview` (showing the latest bold section heading without raw `**` markers, or latest prose thought) and renders expanded/inspected Reasoning blocks as Markdown with legacy glued `****` heading normalization, and TUI `reasoning_lines` splits glued consecutive `**Title**` headings onto separate rows.

## 0.30.1 (2026-12-26)

- Fixed Antigravity (`agy acp`) accidentally arming its native `/goal` stop hook (and re-injecting stale canonical replay prompts after compaction) whenever `/goal` or another built-in slash command appeared inside a prompt or serialized tool result: `prov_acp::defang_slash_commands` now neutralizes unintended slash-command tokens in `acp_dispatch_prompt` while leaving filesystem paths and Borg's own `/compact` intact.
- Fixed `borg-ui` Copy button & Wayland clipboard: clicking `Copy` on a `borg` turn header now copies the turn's assistant prose instead of a leading Thinking/Tool block (`copy_message_text`), and updated pinned `grail-ui` (`6eb8fdb`) to fix same-window Wayland self-paste deadlock, >64 KiB clipboard writes, `text/plain` MIME offering, and `ptr_enter` serial clobbering.
- Fixed `borg-ui` missing model/effort/speed attribution on `borg` turn headers when a turn starts with a Thinking block (`ui_transcript` now copies `th.meta()` onto thinking rows).
- Fixed `borg-ui` Up-arrow pending-prompt recall (`pending.recall` when pressing Up in an empty composer while prompts are pending, matching TUI), kept trailing action groups expanded while only synthetic pending/steering user rows sit below them (`group_should_auto_collapse` now checks `journal_len()` instead of `len()`), and hardened `scripts/release.sh` with per-asset retried uploads and post-upload verification before publishing releases.
- Fixed mid-turn steering on Gemini/ACP sessions when native ACP tools (`execute`, `read`, `manage_task`, etc.) are running: `rt_daemon::maybe_trigger_acp_steer_after_tool` now triggers `session/cancel` for any pending human steer (`has_pending_human_steers`) rather than only image-bearing steers, and `borg-ui` now preserves `pending_prompts[].delivery` to display `user · steering` vs `user · queued` (and honors `steer_active` for short text sends).
- Fixed `borg-ui`'s bottom working-mode glow staying orange when a session is idle (or parked `waiting` on subagents/watchers, or after leaving a conversation for the Sessions list): `detect_mode` no longer scans transcript blocks when the session is not running and restricts running-tool checks (`has_running_tool_since_user`, `is_running_tool`) to tool/diff rows so completed compaction notices (`COMPACT_DONE == 1`) no longer collide with `TOOL_STATUS_RUNNING` (`1`).

## 0.30.0 (2026-12-25)

- Added smooth cursor-anchored desktop zoom and pan to `borg-ui`'s built-in image viewer (`ui_images` / `ui_window`): wired mouse wheel and trackpad zoom (`1x`–`16x` with spring-gliding `Lens` and crisp nearest-neighbor pixel inspection above `2x` native resolution), click-drag panning clamped via `Lens::held_in` with zero void border, double-click fit/zoom toggle, backdrop click-outside dismissal only when not dragging, keyboard shortcuts (`+`/`=`, `-`, `0` fit, `1` 1:1 actual-pixel zoom, `Space`, arrow pan when zoomed vs `←`/`→` prev/next at fit), local image opening (`file://` / `Ctrl+O` / `--open`), and a subtle Liquid Glass zoom HUD (`−` / `%` / `+` / `1:1`–`Fit`) while preserving mobile pinch-zoom and touch gestures.
- Added a pure-Grail built-in quick text/code viewer-editor (`ui_file`) and stripped-down tabular sheet viewer (`ui_sheet`) to `borg-ui`: clicking local `file://` links (or `Ctrl+O` / Command Palette `Open file…` / `borg-ui --open PATH[:LINE]`) opens UTF-8 text/code files with virtualized line numbers, `#L123`/`#L123-L145` jump & highlight, in-file `Ctrl+F` find with match navigation, quick-edit mode (`Ctrl+E`) with undo/redo, dirty indicator, atomic `Ctrl+S` save, unsaved-changes guard, and external editor handoff; `.csv`, `.tsv`, and `.jsonl`/`.ndjson` files open in a virtualized 2D grid with sticky headers and row numbers, numeric-aware column sorting (`Asc`/`Desc`/original), live substring filtering, `Ctrl+C` cell copy, and inline cell editing with lossless atomic save back to RFC 4180 CSV, TSV, or typed JSONL.
- Replaced the external `rg --sort=path` subprocess in `search_files` and the backtracking regex scanner in `query_history` with Grail's new in-process AVX2 `lib/grep` + `lib/regex` engines (AVX2 rarest-pair, AVX2 Slim Teddy, immutable flat byte-class DFA, linear-time zero-alloc Thompson NFA, parallel component-sorted `--sort=path`, global match-cap early stop, and AVX2 binary sniffing — cutting bounded repo searches from ~60 ms to ~2.5 ms with zero subprocess dependency, superseding PR #12's `tool_regex` fallback while preserving its API and full test coverage).
- Fixed two Windows local named-pipe IPC reliability bugs in `borg_sys_win32.c` and `borg_libc_win32.c`: raised `listener_pipe`'s outbound quota from 64 KB to 64 MB so clients reading 64 KB+ chunks no longer exhaust `WriteQuotaAvailable` and stall replies (PR #13, by `melo-maniak`), and guarded `is_socket()` with `!GetNamedPipeInfo(...)` so recycled closed-socket handles reused by named pipes are never mistaken for Winsock sockets (PR #14, by `melo-maniak`).
- Upgraded the pinned Grail toolchain (`borg/.grail-toolchain`) from `3f80d9149e` to `377716c74c` (bringing lazy `rt_reactor`, coalesced scheduler startup, LLVM TBAA alias tags, sound `for`-in-slice bounds-check elimination, zero-libc `host::{openat, getdents, fstat_into, mmap_ro}`, `lib/{ignore,dirwalk,regex,grep}`, and the simplified `time::sleep_ms() -> ()` API).
- Brought `borg-ui` desktop notifications and completion chime to full parity with the TUI: added `$XDG_RUNTIME_DIR/bus` D-Bus fallback in `borg_alert::notify` (so GUI launches without an explicit `DBUS_SESSION_BUS_ADDRESS` deliver `notify-send` alerts), switched Linux completion chime to direct `paplay`/`pw-play` with `canberra-gtk-play` fallback and silent test env guards (`BORG_NO_AUDIO` / `SDL_AUDIODRIVER=dummy`), loaded/refreshed global notification and sound preferences on connect, Settings open, and turn end (even from the Sessions list), eliminated the status-poll vs `TurnStateChanged` completion-alert race, added live approval-required notifications, aligned Notifications settings labels (`Off` / `When unfocused` / `Always`), and kept Android/iOS builds cleanly guarded under `@if target.env == .host`.
- Polished `borg-ui` status-strip spacing and vector icons: removed trailing dead width on stoppable `waiting` status (`status_pill_inner`), fixed the Team label weight measurement mismatch, unified icon-to-label optical spacing and vertical alignment across all status-strip items (including optically raising `↗` and switching active `goal` to the vector SDF play triangle), replaced transcript waiting indicators (group header `waiting` badge and individual waiting action rows) with the vector SDF hourglass icon, and replaced the Watchers bullseye dot in the status strip and Watchers popover with a vector SDF eye icon (`icon_kind = 12`).

## 0.29.3 (2026-12-25)

- Fixed a mobile (`Android`/`iOS`) Grail compile error in `ui_sessions::open_link` (`unreachable statement after transfer` across `@if target.env` blocks) and included the full `0.29.2` changeset in the published release.
- Replaced the missing Unicode waiting glyph (`◔`) across `borg-ui` (status strip, subagents indicator, Sessions list, and Team popover) with a crisp GPU SDF vector hourglass icon.
- Updated `CONTRIBUTING.md`, `README.md`, `NOTICE.md`, `borg/ui/README.md`, `borg/phone/README.md`, `packages/borg-client-ts/README.md`, and remote/release docs to match the current Grail/`grail-ui` workflow, native phone app, and Remote v2 capabilities; removed the stale `mobile/` call from `just client-test`.
- Made markdown links (`[label](url)`), angle-bracket autolinks, and bare `http(s)://` URLs clickable in `borg-ui` (regular click, Ctrl+click, and mobile tap, with hover underline and hand cursor, without blocking drag-to-select). Normalized `file://` links (stripping `file://`, `#L...` fragments, and `%XX` escapes) in both `borg-ui` and the TUI so local file links open cleanly in the system editor.
- Auto-resumed interrupted root turns across `borgd` restarts and handoffs (up to 2 consecutive resumes for crash-loop safety, still pausing whenever a recovery approval is pending), and added Up/Down arrow prompt history cycling to `borg-ui`'s composer (shared with TUI's `prompt_history.txt` and current session prompts).
- Fixed large desktop sessions (>64 MiB journal) getting stuck on `Syncing…`: enabled paged snapshots on desktop `borg-ui` (200 blocks/page with scroll-up paging), raised `libborg_client`'s default unpaged snapshot cap from 64 MiB to 256 MiB, and unified all `borg_client_*` calls in `ui_sessions` onto monotonic `now_ms()` while generating UUIDv7s from `wall_clock`.
- Update rollback & remote dev workflows (M7): `borg update` now snapshots `borg.db*` before upgrading (keeping the last 3 backups), backs up replaced binaries, and automatically rolls back if the post-install `--version` smoke check fails; added E2E PQC-tunneled TCP port forwarding (`borg remote forward` / `remote.forward`); and added peer thread handoff (`borg remote handoff` / `remote.handoff`) sending recent conversation context plus git branch, status, and diff to a paired peer.
- Multi-host, durable outbox & device authorization (M6): added multi-host pairing registry (`hosts/<host_id>/` with automatic single-host migration) and a Paired Hosts switcher + `+ Host` button in Connection Details; enabled the durable SQLite outbox on phones so queued prompts and approvals replay across disconnects and restarts; enforced per-device roles (`view`/`approve`/`operate`/`owner`) with `device.set_role`; sent an authenticated fatal `ProtocolError(UNAUTHORIZED)` frame on live device revocation; and seeded daemon epochs from a wall-clock floor (`max(prev+1, secs_since_2025)`) for backup-restore safety.
- Push & mobile security (M5): added `aps.alert` to high-priority APNs wake payloads (`apns-push-type: alert`), idle-reaped silent `Wire::Direct` peers after 90 s so backgrounded phones receive push wakes, added a bounded exponential-backoff wake retry queue with 60 s expiry, wired native APNs/FCM push token registration and hardware-backed secret storage (iOS Keychain `AfterFirstUnlockThisDeviceOnly` + Android Keystore AES-256-GCM), sized and centered the phone `+ New session` button cleanly, and removed the retired `mobile/` Expo app.
- Hardened remote relay, peer routing, and security: `borg-relay` returns `503` during the host allowlist-sync window (eliminating false `401` disconnects on daemon restart), enforces a 64-client per-host quota, and evicts oldest offline hosts at capacity; `borgd` caps direct TLS connections (128) and enforces a 15 s unauthenticated handshake deadline; `rt_peers` enforces a 10 s per-route connect timeout; `borg_client` and `client_host` remember and try the last working route first; and `allow_peer_exec` is now opt-in (`false` by default).
- Overhauled UI metadata and the Sessions list: pushed live `latestText`/`latestFromUser`/`turnAtMs`/`effort`/`speed` on `SessionSummary` (with immediate prompt/state updates and throttled streaming updates), upgraded weak auto-titles (`New session`, `hi`, etc.) on the next substantive prompt, added capitalized short model names (`Opus 5.6 high`, `Gemini 4 Neon xhigh`, `GPT-6.3 Astra`), 3-line phone rows & hairline live/settled divider, per-turn `borg` header model attribution + start–end timestamps, phone `TOP_Y` clipping + title beside `‹`, and offline spinner freeze.
- Fixed missing `borg` turn header when a turn starts with a `Goal`/`Plan`/`Notice` block, switched active goal status strip icon to a play triangle (`▶`), restored the TUI waiting glyph (`◔`), and ensured `borg/tools/build.sh gui` installs `libborg_client.so` alongside `borg-ui`.
- Fixed blank/stalled images after app reopen and slow image loads: `ui_images::Cache` now invalidates Vulkan handles safely across renderer-generation recreations, refreshes progress-based stall timeouts per chunk, retries transient misses instead of permanently caching them, fetches in 256 KiB ranges, and persists a hash-verified disk cache reused by fullscreen inspection (even offline); `borgd` caps sealed bulk socket backlog at 128 KiB so image transfers never starve control pings or approvals.
- Hardened remote reconnection on phone and desktop: monotonic timers in `borg_client` (eliminating wall-clock jump drops while keeping real wall-clock DPoP tokens), `recv`-before-`tick` and wake/network-change hooks (`APP_CMD_RESUME`, Android `ConnectivityManager.NetworkCallback`, iOS `NWPathMonitor`), probe-over-liveness after screen-off wake, instant first redial on online drop, TLS-completion direct route racing without duplicate timeouts, safe pairing-exit handling, iOS backup exclusion, and an in-app Connection Details sheet with a 64-entry Link Log, Retry, Copy log, and Unpair.
- Fixed `0% context left` and `0% → 52% → 0%` flicker on ACP (Gemini/Antigravity) sessions by stopping `projected_usage` from falling back to the uncompacted lifetime projector when `context_used == 0` and preserving `acp_silent_compactor` across temporary ACP restarts.
- Aligned default context/compaction budgets with first-party harnesses: Claude 1M models default to Claude Code's 400k working window (~367k compaction limit) with opt-in to 1M in Settings, and Codex 272k models use Codex's ~95% (~258k) auto-compact threshold (matching effective code capacity across tokenizers).
- Replaced the missing Unicode watcher glyph (`◎`) in `borg-ui`'s status strip and Watchers popover with a vector concentric ring icon, and drew vector pause bars (`||`) for both `goal paused` and `goal blocked` to match TUI.

## 0.29.2 (2026-12-25)

- Unpublished tag superseded by 0.29.3 (fixed Android/iOS compile in `ui_sessions::open_link`).

## 0.29.1 (2026-12-25)

- `borg-ui` (desktop and phone) now supports attaching and pasting up to 16 images per message (matching TUI and `SendPrompt`), with individual removable chips above the composer and sequential pipelined blob uploads.
- Fixed direct-route failover in `client_link`: if the primary direct address fails immediately or drops while the rival direct address is still connecting, the surviving address is now promoted instead of cancelling both.
## 0.29.0 (2026-12-25)

- `search_files` now runs on its own cancellable worker thread with a 30s timeout so a massive directory search never freezes `borgd` or blocks turn cancellation/steering (#8).
- Windows fixes: load Segoe UI Symbol for ticks and status glyphs (#6), report local UTC offset via `FileTimeToLocalFileTime` (#7), open OAuth/external links with `rundll32 url.dll,FileProtocolHandler` instead of Explorer (#9), fix Claude named login lock paths and `net_tunnel` connections for logins/usage checks (#10), and accept drag-and-drop files when the window is unfocused (#11).
- Phone apps (Android and iOS) now include the composer microphone button backed by native speech recognition (`SpeechRecognizer` + runtime `RECORD_AUDIO` permission on Android; `SFSpeechRecognizer` + `AVAudioEngine` with usage descriptions on iOS), inserting transcribed speech at the caret.
- Session list and composer paths now shorten remote host home prefixes (`/home/<user>`, `/Users/<user>`, `<drive>:\Users\<user>`) to `~/` even when viewing from a phone or another machine.
- Action rows now truncate long titles cleanly with an ellipsis instead of clipping mid-character, and finished action groups of 2+ steps auto-collapse once a later block breaks up the group (manual expand/collapse overrides are preserved).
- Android launcher icon is now a full-bleed `#FF6A00` adaptive icon (`mipmap-anydpi-v26/icon.xml` + centered foreground) with no white circular border.
- Releases now automatically build and publish the signed Android arm64 APK (and refresh the rolling `android` pre-release) plus the iOS unsigned `.ipa` from GitHub Actions alongside Linux, macOS, and Windows bundles.
## 0.28.12 (2026-12-25)
- Fixed a `borg-ui` crash (`arithmetic overflow` in `ui_reading::Reader::hover_key`) when moving the pointer over a queued/waiting user message whose synthetic `block_id` (`WAITING_ID`) sits near `u64::MAX`.
- Redesigned the Accounts & usage page in `borg-ui`: removed capsule pill clutter in favour of flat hairline buttons, borderless secondary actions, and inline status labels; switched quota meters to a responsive 2-column grid with sleek 3px bars so long labels (`Gemini · 5-hour`, `Claude/GPT · Weekly`) never truncate; and surfaced reset countdowns on every quota row, the provider header, and the provider sidebar.
- Accounts sign-in code input now uses a real single-line editor (`ui_edit::Editor`) with a visible caret, text selection (`Ctrl+A`), horizontal scrolling for long callback URLs, click/double-click caret placement, inline `Paste` and `Clear` buttons, key-repeat support on editing/navigation keys, and permissive paste shortcuts (`Ctrl+V`, `Ctrl+Shift+V`, `Super+V`, `Shift+Insert`, plus `Numpad Enter` to submit).
- Switched the `Approval` bottom aurora glow and composer tint in `borg-ui` / `grail-ui` from amber to deep blue (`0x2563eb` / `0x1e3a8a`).
- Polished `borg-ui` composer dock spacing and symmetry: balanced vertical margins above and below the input pill, matched all three inner circular buttons (attach, dictation, send/stop) to concentric `32×32` sizing, aligned status-row spinners/dots and the footer settings cog to the text optical center, tightened running-timer width buckets, and anchored center footer hints to the dock's true midpoint.

## 0.28.11 (2026-12-25)
- Restart UI in `borg-ui` takes one click with a popover open, and an attached image comes back with the draft. It used to only close the popover, or refuse until the image was removed.
- Signing in to Gemini works while a Google account is already signed in, which `agy` used to refuse. Accounts shows the Google account with its limits, where it said "not connected".
- Gemini takes several Google accounts. Accounts lists each with its limits to use or remove, and when one runs out during a turn the turn continues on another, unless switching is set to manual.
- After a session moves from Gemini to another model, that model sees Borg's tools by their own names. It used to copy Gemini's `call_mcp_tool` wrapper, which is now also understood.
- Goal and Subagent popovers (and their statusline/header controls) now match the rest of `borg-ui`'s frosted dark glass style; long goals wrap completely and can be scrolled or clicked to expand.
- Scrolling in the phone app moves with the finger, pixel for pixel, slows down as the system's own lists do, and resists and springs back at the ends. The session list scrolls instead of stepping through its rows. A tap that stops a fling is not a tap on what is under it.
- The phone app's image viewer: pinch or double-tap to magnify, drag to move, swipe to the next image, swipe down to close.
- The phone app starts with the sessions and messages it had, and connects over the local network or Tailscale, whichever answers first.
- Borg's phone app opens a session with its newest messages and fetches older ones as you scroll up, instead of downloading the whole transcript. This needs an updated `borgd` on the computer.
- Scrolling a transcript in `borg-ui` reuses text it has already laid out, for a fraction of the work per frame.
- The Android app is upright and fills the screen on unfolded and turned displays, paints down to the bottom edge, and leaves the keyboard closed until it is asked for. A failure is written to the system log at the next start.
- Borg for Android and iOS: `borg-ui` itself, connected to a computer over Tailscale, the local network or a relay. Scan the code from `borg pair` with the phone's camera, or paste it. `borg/phone/README.md` has how to build it and what is missing.
- `borg-ui` keeps an approval on screen until it is answered. It used to disappear after two minutes while the session went on waiting for it.
- `borg-ui`'s Settings fits narrow windows: sections across the top, and each choice under its description.
- Sending is instant in `borg-ui`: the message appears and the composer clears at once. You can go on typing, and an Enter before the last message has arrived sends when it can instead of being lost. A message that fails comes back to the composer.
- `borg-ui` shows messages that are waiting for the current action, marked "queued".
- A message that interrupts Claude's thinking hands the unfinished thought on to it, which it used to lose.
- `borg-ui`'s plan and goal read like the action lists around them, without the box and highlights. The glow at the bottom is orange while a tool runs, no longer blue.
- Steering while a tool call is still being written lets it finish: the action starts, moves to the background, and your message is answered. The half-written call used to be thrown away. Steering during thinking or text still interrupts at once.
- The model menu opens with the current model at the top and Gemini and Claude under it, instead of scrolled down to the current model. Its search takes `5.6` and `5-6` as the same, so "opus 5.6" finds `claude-opus-5-6`.
- Signing in to Gemini, or any provider, works again after an earlier sign-in was left unfinished: the new one replaces it. It used to be refused until the daemon restarted. A provider's sign-in error shows in its card.
- `borg-ui`'s Reasoning row now keeps its preview current as reasoning streams in, instead of showing only the opening words until the step ends.
- Expanded tool and action output in `borg-ui` stays inside a bounded box about 14 lines tall, with its own scrollbar; the mouse wheel scrolls the output without moving the transcript. Settings → Clicking a tool (inline or fullscreen) and Open tool details now apply, as does opening new reasoning.
- MCP bridge tool calls (`mcp__borg_agent__*`, `mcp_borg_agent_*`) render like every other tool call again in the TUI and `borg-ui`; only Borg's own `send_user_message` stays drawn as its message.
- Fixed pressing Esc while the Shells or Watchers popover was open cancelling the running turn; Esc now closes the popover, and its rows take clicks and wheel scrolling.

## 0.28.10 (2026-12-24)
- Borg tells you when work has stopped: a desktop notification with the session's title, and an optional chime, as Settings → Notifications asks (by default, a notification while its window is unfocused). It stays quiet while a session waits on subagents, shells or watchers and when the next turn starts at once. Works in `borg-ui` and the TUI, which falls back to the terminal's own notification over SSH.
- Fixed `borg-ui` hanging on "Creating…" for a new session once the session list had loaded.
- `borg-ui` applies saved preferences (notifications, sound, animations and others) from the first session opened, not only after the model picker.
- Softer rims and shadows on `borg-ui`'s glass, most of all on small floating controls.
- The `borg-ui` Sessions screen matches the chat: floating glass controls instead of a full-width bar, a glass selection, compact two-line rows without dividers, and an unboxed preview. Restart UI sits at its top right when there is room.
- `borg-ui`'s notices, Restart UI, Jump to bottom, connection and Review pills fade and slide in; notices, Restart UI and Jump to bottom also fade out. Reduced motion turns this off, and a notice no longer nudges the transcript up.

## 0.28.9 (2026-12-23)
- Every small control floating over a `borg-ui` chat (Restart UI, Jump to bottom, connection state, Review, notices) is made of the composer's glass.
- `borg-ui` no longer restarts itself when an update is installed. A "Restart UI" button appears instead, and clicking it brings back the open thread and typed prompt.
- The status row counts open to-dos ("2 to-dos") instead of "plan 4/6", and hides the count once all are done.
- An action parked in `await_watchers` or `wait_agent` is marked as waiting again, and so is its group in `borg-ui`. The daemon tried to mark it while the action was briefly off its list, so it kept showing as running.
- `borg-ui` shows a turn blocked on subagents or watchers as a calm "waiting", like an idle session parked on them, instead of "running" with a timer and shimmer. Waiting actions lose their spinner, interrupting shows "stopping", and a waiting turn can still be interrupted.
- A tool call that is fully written but held behind an earlier one says "Queued" instead of "Generating", in the TUI and `borg-ui`.
- Code being written by a tool call is collapsed by default. Settings → Stream tool generation turns the live view back on.
- `borg-ui` splits its crowded status row: live activity (running, subagents, goal, plan, shells) stays above the composer, and model, effort, speed, access, path, context and Settings move below it. Items drop out whole on narrow windows instead of being cut off, and their menus open above the composer.
- `borg-ui` builds for macOS (Cocoa and Metal through a bundled MoltenVK) and Windows (Win32 and Vulkan), and ships in those desktop packages. `borg` opens it by default there, as on Linux.
- `borg-ui`'s model picker is now the TUI's: a centered menu with one section per provider (Claude and Gemini included, which it used to miss), connected markers, custom and pinned models, the same fuzzy filter ("openrouter opus") and the same keys. Both build their list from the shared `tui_models.grl`. Effort, speed and access popovers take the TUI's number and wrap-around keys too.
- Redesigned `borg-ui`'s Accounts & usage screen: every provider in a sidebar with its status, a card per login with quota bars and reset times, and buttons for sign-in, adding keys, switching, redeeming, removing and custom providers. Settings → Providers opens it directly.
- Fixed the session list showing "No messages yet" for every session after `borgd` restarts: the latest prompt and reply are read back from the journal. `borg-ui` shows the last reply on each row, longer previews without Markdown marks, and leaves out sessions that were never used.
- Fixed transcript order after steering while a tool call was still being written: the half-written call is closed as cancelled instead of staying on "Generating", and the reply appears below your message instead of above it.
- Borg tools called over MCP by Antigravity (`mcp_borg_agent_*`) show like any other tool call in the TUI and `borg-ui`: same names, summaries and collapsing.
- Fixed `borg-ui` freezing when text was shortened in the middle of a multi-byte character, and control replies being lost when another request was sent before they arrived.

## 0.28.8 (2026-12-23)
- Redesigned `borg-ui`'s fullscreen tool inspector (`borg_ui.grl`, `ui_reading.grl`) and composer image-attachment chip (`ui_composer.grl`): removed the nested orange Back pill, redundant second title header, harsh divider, and clipped `13.5 px`-measured code boxes in favor of a borderless `‹ Back | Title` glass pill, quiet Title-Case section headers with right-aligned hover-only `Copy`, exact `14.0 px` mono wrapping with `16 px` padding, and a smoked dark glass `[paperclip] PNG  W×H · KB  ×` attachment pill.
- Matched `borg-ui`'s `% context left` and Context popover readout to `borg-tui` (`ui_sessions.grl`, `ui_composer.grl`, `ui_picker.grl`): compute remaining percentage against `context_limit` (compaction budget, e.g. Gemini's 45% proactive threshold) using `context_used.max(context_budget_used)` instead of raw `context_max`.

## 0.28.7 (2026-12-23)
- Fixed `borg-ui` action-group scroll isolation (`ui_reading.grl`): scrolling up inside a scrollable action box no longer leaks queued delta/inertia into the background transcript or jumps the viewport anchor when the top of the group is partially off-screen, and adds a brief edge-dwell at group boundaries.
- Fixed Windows DNS resolution, drive-letter tool paths, and >4 KB named-pipe IPC freezes (`net_tunnel.grl`, `prov_router.grl`, `tool_registry.grl`, `tool_builtins.grl`, `borg_libc_win32.c`, `borg_sys_win32.c`): routed provider DNS through OS `getaddrinfo` instead of reading `/etc/resolv.conf`, added native Windows drive (`C:\...`, `C:/...`) and UNC path support to tool normalization and permission containment, waited briefly for async `ERROR_IO_PENDING` named-pipe kernel copies instead of immediately cancelling >4 KB reads/writes at 0 ms, and stopped setting unsupported `PIPE_NOWAIT` on overlapped named pipes.
- Fixed `borg-ui` scrolling lockups and ping-pong jumps across Plan, Compaction, Goal, and action-group blocks by replacing byte-offset anchor matching with exact `(block, part, part_row)` row indexing, preserving anchors on the `above` fast-path, fixing spring wheel timestamp initialization, and lowering action-group scroll stall thresholds.
- Replaced the full-width `borg-ui` reading header bar with a compact floating Liquid Glass back pill on the top-left and moved the clickable workspace `~/path` and redesigned 6-tooth Settings cog to the right side of the bottom status strip alongside the refined minimal outline mic icon.

## 0.28.6 (2026-12-23)
- Fixed `borg-ui` auto-update / hot-reload persistence and composer Undo/Redo (`borg_ui.grl`, `ui_composer.grl`, `ui_buffer.grl`, `ui_reading.grl`): isolated hot-reload state per process PID (`borg-ui-restore-<pid>.json`) so simultaneous tiled windows never overwrite or steal each other's thread/draft on update, waited for the target session's summary before completing restore, restored exact caret position and `w.typing(true)` focus, upgraded composer undo/redo (`Ctrl+Z`, `Ctrl+Shift+Z`, `Ctrl+Y`) with word/burst coalescing and a 256-step stack while preventing `reader.target` from swallowing editing keys, and removed the horizontal divider hairline below scrolled action group headers.
- Upgraded `borg-ui` Liquid Glass optics (linked against redesigned `grail-ui` meniscus refraction + multiplicative Beer-Lambert dark filter), background task/shell/watcher handling (`ui_bg.grl`, `ui_transcript.grl`, `ui_reading.grl`, `ui_sessions.grl`, `ui_composer.grl`, `ui_switch.grl`, `borg_ui.grl`), collapsed-by-default subagent/peer messages (`← <sender> preview...` with prose inspector view), and Resume menu previews (two-pane latest user/subagent + `borg` response preview on wide windows and inline previews on compact tiles). Added sky-blue `↗` background shell rows & action-group summaries, `Bg ↗` hover/inspector button, `Ctrl+B` / `/bg` / `/background`, borderless `↗ N shell(s)` & `◎ N watcher(s)` status-strip items with floating Liquid Glass popovers, `background_done` folding, and clean `<background-updates>` formatting.
- Redesigned `borg-ui`'s Plan UI (`ui_transcript.grl`, `ui_reading.grl`, `ui_plan.grl`, `ui_sessions.grl`, `ui_composer.grl`, `ui_switch.grl`, `borg_ui.grl`): replaced raw pink `• Plan` / `[x]`/`[~]`/`[ ]` notice dumps with a structured native Plan card featuring a `done / total` progress bar, status icons (`✓`, live comet spinner / `●`, `○`, `⊘`, `◇`), active-step highlight, proper hanging indent on wrapped lines, and smart collapse for long plans; added a borderless `plan N/M` status-strip indicator and a floating Liquid Glass Plan popover (with scrollable checklist, inline `+ Add step` via `plan.add`, and Command Palette `Plan` entry).
- Added `←`/`→` keyboard navigation and header `‹ N / M ›` gallery controls in `borg-ui`'s fullscreen image viewer (`ui_images.grl`, `ui_sessions.grl`, `ui_window.grl`, `borg_ui.grl`), stepping smoothly forward and back across all images in the conversation (while preserving 1:1 horizontal arrow panning when zoomed wider than the viewport).
- Fixed clicking images directly in `borg-ui` chat to open the fullscreen viewer (`ui_reading.grl`, `ui_sessions.grl`, `ui_transcript.grl`, `ui_images.grl`, `borg_ui.grl`): enabled pointer hit-testing and `.Hand` hover cursor across `row.picture` rows, flushed `RequestBlob` immediately on image open/fetch, raised `IMAGE_LIMIT` to 50 MiB, showed cached thumbnails immediately while full-res decodes, and upgraded the fullscreen image viewer with a floating Liquid Glass `‹ Back` / `1:1` header.
- Redesigned `borg-ui`'s Goal status indicator and popover (`ui_quad.frag`, `ui_window.grl`, `ui_composer.grl`, `ui_goal.grl`): added crisp GPU SDF Play (`kind == 9`) and Pause (`kind == 10`) icons, replaced the boxed yellow `‖ goal paused` pill with a borderless status-strip item matching the rest of the strip, and streamlined the Goal popover into a compact Liquid Glass card with a horizontal Play/Pause action bar.
- Restored the realistic thick curved-bevel Liquid Glass refraction (`9334e06`/`06a0542` optical lensing, crystal-clear bright-content bevel transmission, and convex magnification) onto the curved 3D lens edge shader in `grail-ui` (`liquid_glass.frag`, `ui_glass.grl`), and restored translucent desktop backdrop visibility (`WINDOW_ALPHA` `0.945 -> 0.84`, glass tint `0.54/0.70 -> 0.46/0.60`, and floating glass alpha `0.984 -> ~0.89` while keeping opaque mode solid).
- Added native Liquid Glass Goal UI in `borg-ui` (`ui_goal.grl`, `ui_sessions.grl`, `ui_composer.grl`, `ui_switch.grl`, `borg_ui.grl`): shows a live-ticking active/paused/blocked goal pill in the composer status strip (plus hover-only `goal` trigger, `Ctrl+G` shortcut, and `Ctrl+Shift+P` Command Palette entry) and a floating Goal popover with elapsed time, token usage/budget progress bar, inline create/edit objective & token budget form, and one-click/keyboard Pause, Resume, Mark complete, and Clear actions synchronized live with `goal.get`/`goal.control` and incoming goal notices.
- Fixed pasting and sending long messages in `borg-ui` (`ui_buffer.grl`, `ui_composer.grl`, `ui_window.grl`, `ui_attachment.grl`, `ui_sessions.grl`, `tui_select.grl`, `rt_daemon.grl`): replaced the 4096-byte editor/layout cap with a 1 MiB UTF-8 buffer and layout-safe paragraph/UTF-8 chunking, raised Wayland clipboard reads to 2 MiB and desktop draft recovery to 1 MiB, added `Shift+Insert` paste and multiline composer wheel scrolling, and added chunked `text_blob_id` upload support in `session.prompt` for messages over 60 KB.
- Fixed `borg-ui` running sweep/shimmer animations stopping partway across wide reasoning, action, and action-group rows (`ui_reading.grl`, `ui_window.grl`): removed the fixed `200`/`380`/`420 px` span caps in favor of exact rendered text width measurement and extended action-group sweeps across the summary text.

## 0.28.5 (2026-12-23)
- Promoted `borg-ui` (native Wayland + Vulkan Liquid Glass GUI) and `borg-tui` (TUI) to twin first-class release interfaces with GUI listed first: added `--version` to `borg-ui`, bundled `borg-ui` + `borg-tui` + portable `borg-ui.desktop` & Borg icons into Linux GitHub release tarballs (`scripts/release.sh`, `borg/tools/build.sh`), wired `borg-ui` + desktop entry into `borg update` and `scripts/install.sh`, and updated Grail 0.9 CI checks (`borg_client.grl`, `client_capnp.grl`, `tools/gen_capnp.py`, `proto/test_proto.py`).
- Restored visible curved-bevel optical refraction, convex magnification, crisp crystal lip clarity, and subtle prismatic RGB dispersion in Liquid Glass (`liquid_glass.frag`, `ui_glass.grl`) while preserving the 3D curved lens edge, and moved header text dissolve to `10..26 px` so scrolling content refracts through the full lens.
- Replaced the blocky rectangle settings cog in `borg-ui` with a crisp antialiased GPU SDF outline gear icon (`kind == 8` in `ui_quad.frag`, transparent hollow center), and upgraded running tool/action sweeps from a white flash to the warm orange-to-gold sunburst gradient.
- Made the `borg-ui` composer Send/Stop button an exact `32×32` circle, removed `·` separator dots from the status strip above the composer, widened item spacing, and bumped status-strip typography to `13 px`.
- Refined `borg-ui` following a blind dialectic visual review: replaced the flat 1 px glass outline with a curved 3D optical lens bevel (`liquid_glass.frag`) and wider, calmer working-mode glow (`ui_quad.frag`, `ui_glass.grl`); dissolved scrolled text smoothly inside the lower header lip; un-nested header controls (`~/agent`, gear) to hover-only pills; replaced boxed `user`/`borg` pills with borderless colored typographic headers, bolder prompts, and 26 px turn gaps; moved `✓`/spinner to the trailing slot of `N actions` without redundant `running` text and unwrapped single-action rows; added a single in-place hairline Compaction divider with live spinner, sweep, and statusline integration; fixed markdown rendering across fences, lists, blockquotes, horizontal rules, tables, and lines containing `✓`/`✗`/`⚠`; neutralized inactive/routine status-strip noise; renamed footer `Actions` to `Commands`; and turned the empty-composer Send button into a click-only Stop button during active turns (with a 500 ms post-send guard).
- Polished `borg-ui` & `grail-ui` optics, animations, and fullscreen tool inspection: refined Liquid Glass edge optics (`liquid_glass.frag`) with non-folding curved-bevel refraction (`max_bend <= 0.44 * bevel` so text stretches cleanly without inverting), eliminated both the chalky white inner halo and dark Mach-band trough inside glass rims, and centralized softer glass rim opacity tokens (`GLASS_DOCK_RIM` / `GLASS_SHEET_RIM`) in `ui_glass.grl`; ported the TUI's sunburst running-status sweep and white-crest activity sweeps across running tool calls, action groups, reasoning, and `responding` headers via GPU glyph shading (`gui_vk_push_glyph_sweep`); replaced the action-group `−` with a crisp GPU SDF down-chevron (`kind == 7`) that smoothly rotates 90° counter-clockwise to `›` on collapse using `cubic-bezier(0.22, 1.0, 0.36, 1.0)`; and made clicking any tool call, diff, or reasoning row open a fullscreen tool inspector (`‹ Back` / `Esc` restores scroll without interrupting running turns) with unwrapped multi-line source/arguments, colorized diffs, live-streaming stdout/stderr (`OUTPUT` above `SOURCE` for Code Mode calls, matching TUI), and one-click `Copy`; and ensured the `borg` turn-start header always renders after user messages with attached images (`is_user_block`).
- Fixed `borg-ui`'s floating Team popover freezing mid-animation on idle threads (`team_pop.animating()` wired into `anim_active` with a guaranteed final-frame settled latch and synchronized text fade), slightly reduced translucency across the board, and centralized all window/glass/popover/modal opacity tokens into `grail-ui`'s `ui_glass.grl`, and suppressed duplicate action-group timestamps right beneath the `borg` header (or within the same minute).
- **Major `borg-ui` ergonomics, Liquid Glass refraction, Agents parity, hot-reload, and `borg` / `borg-tui` CLI split**:
  - **Single-ray Liquid Glass refraction & crisp vector dock icons**: replaced the double-vision displaced rim sample in `grail-ui` (`liquid_glass.frag`) with a single continuous curved-bevel refraction ray, subtle convex interior magnification, clear optical bevel-to-frosted interior mip transition, and edge-localized RGB dispersion; added anti-aliased GPU SDF icons (`grail_ui_vk`) with a minimal outline **paperclip** attach button on the left of the composer and a minimal outline **mic** + circular **paper airplane** send/steer button on the right.
  - **Zero-jitter statusline & full TUI-parity Agents UI**: running elapsed time displays whole seconds with tabular numerals and fixed bucket width (zero horizontal UI shift as digits tick); replaced the old side-split pane with a floating Liquid Glass Team popover (`ui_team.grl`) on hover or click/`F6` showing `director`, live working/waiting states with GPU spinners, collapsible `›`/`− Inactive · N` rows, tabular `AGENT / MODEL / EFFORT / MODE / STATE / CTX`, `1–9`/`0` quick jump, purple `‹ Director` header pill, and `to <name>` / `← director` statusline controls.
  - **State-preserving `execv()` hot-reload**: `borg-ui` automatically detects atomic binary replacement on disk (`gui_wl_exe_stamp`) and seamlessly `execv()`-reloads on idle while restoring the active session, focused subagent, composer draft, and open modal (plus a deferred `Reload` header pill when busy).
  - **Instant connect, instant pipelined image sends (including while steering), `Enter` submit, `Esc` interrupt, and cleaner transcripts**: eliminated 80 ms IPC handshake and TX-flush stalls so startup, Resume, and Accounts connect immediately; pipelined `StartBlobUpload`/`BlobChunkCmd`/`FinishBlobUpload` on `L3Bulk` with instant TX flush and `session.prompt` steering so images send in milliseconds both idle and mid-turn via plain `Enter`; mapped `Esc` to interrupt a running turn (matching TUI); deduplicated the `borg · model · effort` header to appear once at the start of an assistant turn, styled image subtitles and `Inspect` links in neutral grey instead of orange, and removed `!` and `· failed` from action group headers; removed the orange vertical left accent bar from Resume rows; and made `borg` launch `borg-ui` by default on Wayland while installing the TUI as `borg-tui` (plus `borg tui`) and building/installing `borg-ui` in `just install` plus standalone `just gui` (`just ui` / `just gui-dev`) recipes.
- **Pi-style live tool-call generation streaming (`stream_tool_calls`, default on)**: `borgd` now streams provider `ToolCallStart` and `ToolCallArgsDelta` events onto live `TOOL_STATUS_PENDING` cards — leading immediately with the tool's `action` summary while streaming unescaped code/arguments live — and seamlessly reuses the exact same block when execution starts. Both `borg-ui` and the TUI display a live tail preview while generating, with a live toggle under **Settings → Transcript → Stream tool generation**.
- **`borg-ui` TUI-parity tool labels, braille spinners, and action scrollbox capture**: ported the TUI's tool label formatting and verb conjugation (promoting `runtime_exec` action summaries, `Run Python`/`Ran Python`, `Read`/`Edited`/`Inspected desktop`, etc.); added silky 60 fps native GPU anti-aliased comet-ring spinners (`grail_ui_vk` `kind == 3`) across Resume `Running` badges, action group headers, running/generating tools, streaming reasoning, `borg` responding headers, and the bottom status strip; and fixed bounded action scrollboxes so wheel scrolling cancels background inertia and stays locked inside the action box whenever room remains in that direction (spanning expanded/streaming rows and full-row width, matching the TUI).
- Ported the TUI Settings screen into a full two-column Apple Liquid Glass Settings modal in `borg-ui` (`ui_settings.grl`, `Ctrl+,` or top-right vector Settings cog button replacing the `Actions` pill) covering Agent, Providers, Transcript, Appearance, Notifications, Capture, and System with live `borgd` `settings.get`/`settings.set` persistence; fixed Resume menu hover dead-band so row highlights appear immediately on slow 1 px boundary crossings; restored local `HH:MM` timestamps on `user`, `borg`, and action group headers; switched runtimes to whole seconds only (hiding sub-second / `0s` values); and changed the hovered running pill label from `stop turn` to centered `Interrupt`.
- Fixed permanent UI text disappearance, scroll lag, Resume menu hover lag, large clipboard image paste, empty-Enter errors, and unbounded action lists in `borg-ui`: replaced per-label Vulkan `VkImage` allocations (which exhausted `grail_vulkan`'s monotonic bindless table and stalled on per-label `vk_oneshot` uploads) with a persistent 12-page 4096×256 GPU shelf atlas (`grail_ui_vk.c`, batched single upload per dirty page, 12 bindless slots forever); added a 4096-slot pure-CPU width cache (`ui_type::measure_width`) so text measurements never touch the GPU, plus intra-buffer scroll reuse and multi-packet Wayland pointer drain (cutting 30-step scroll CPU by 5.75× and Resume hover CPU to ~0 ms); bounded action lists to 6-row scrollable viewports with mini-scrollbars and darker muted action text; raised clipboard & file image attachment limits to 50 MiB (matching TUI, with PNG/JPEG/WebP/GIF/BMP decode and transparent >12 MiB JPEG compression); ignored Enter/Send on empty or whitespace-only prompts; and improved the `no speech detected` dictation toast to hint checking microphone mute/input.
- Refined `borg-ui` chat thread layout and text editing: made the main chat thread, composer, and review modal expand dynamically to fill wide windows (aligned with the floating header instead of capping at 780px); removed background bubbles behind user messages and action groups plus the vertical side bar on user prompts; renamed `You` to `user` with a matching light-blue squircle badge and cool ice-white message text; added `TAIL_PAD` and dynamic bottom-stack clearance (status strip, image/code badges, notices, approval bar) so the bottom of action blocks and messages never clips above the composer; added Wayland multi-click tracking (`grail_wl.c`) for double-click word selection and triple-click line selection in both composer and transcript; and added undo-safe word/line editing shortcuts (`Ctrl/Alt+Backspace`, `Ctrl/Alt+Delete`, `Ctrl+W`, `Ctrl+U`, `Ctrl+K`, `Ctrl/Alt+Left/Right` with `Shift` selection, and `Home`/`End`) across the composer, search palette, and model picker.
- Fixed scrolling lockups/lag in `borg-ui` (coalesced Wayland scroll events and separated `axis_value120` vs `axis` in `grail_wl.c`, fixed multi-row `start==0` action-group anchor restoration with exact `row_idx`, removed the one-way spacer scroll trap, and added a zero-reshape sub-row fast-scroll path); added Wayland `image/png` & `image/jpeg` clipboard paste (`Ctrl+V`); added a clickable vector Mic/Dictation glass pill wired to `borgd` `dictation.start`/`stop`/`cancel`; removed the orange vertical bar left of the `borg` message squircle; and added subtle 85–115ms critically-damped micro-animations for popovers, toasts, jump-to-bottom, live pulse, and selection glide.
- Fixed mouse hover lag in `borg-ui`: coalesced high-polling-rate Wayland pointer-motion & resize events in `grail_wl.c` with non-blocking socket drain, replaced the thrashing 256-slot O(N) label texture cache in `ui_window.grl` with an O(1) 1536-slot hash-indexed cache, and gated hover redraws on exact `hover_key` transitions instead of repainting on every pixel of pointer movement.
- **Full clickable mouse UI in `borg-ui`**: added floating Apple Liquid Glass popovers (`ui_picker.grl`) for switching models (live `models.list` + filter), reasoning effort, response speed, tool access mode, and session context/compaction directly from the bottom telemetry strip; clickable `running` status pill to stop turns, inline approval action bar (`Allow once`, `Session`, `Deny`, `Inspect`), clickable `+` attach button and bottom hint chips, collapsible action groups (`−`/`›`), hover `Copy` pills on messages, interactive draggable transcript scrollbar and floating `↓ Jump to bottom` button, clickable header controls (`‹ Sessions`, session switcher title, copyable workspace path, `Actions`, `Accounts`), mouse wheel scrolling and hover highlights on the session list / search palette / Agents pane, and clickable Liquid Glass buttons in the approval/code review modal.
- Upgraded the pinned Grail toolchain (`borg/.grail-toolchain`) to Phase 3 (`26dc9aff101a5f05a565b5b4b3305d36527745af`) and migrated all 124 `.grl` modules across `proto/gen/grail`, `borg/src`, `borg/tests`, and `borg/ui` to Grail 0.9 syntax (`[]T`, Phase 2 `.to_vec()`/`.to_text_lossy()`/prefix effects, and Phase 3 strict S3 `.Variant` & S4 `Ok`/`Err` patterns). Verified `just install`, `borg-ui`, 30/30 test compile-checks, and 3,669 test assertions with 0 failures.
- Removed duplicate `Agents` and `Idle`/`Running` pills from `borg-ui`'s top chat header: moved the compact workspace path (`~/agent`) to the top-right header pill, right-aligned `% context left` on the bottom telemetry strip, and made the bottom `● N agents` item clickable to toggle the Agents pane.
- Fixed inline Markdown `` `code` `` spans nested inside `**bold**`, `*italic*`, and links — plus CommonMark multi-backtick code spans (`` `` `code` `` ``) — so they render as clean inline code chips instead of raw backticks (`ui_reading.grl`).
- Unified `borg-ui`'s `Send`, `Steer`, `Review`, and `F8 Review` buttons into the sleek translucent mode-tinted Liquid Glass pill style (calm frosted tint when the composer is empty, luminous top-lit tint when typing or hovered) instead of heavy solid neon fills.
- Upgraded `borg-ui` to V8 with a TUI-inspired Liquid Glass refresh and fixes: fixed clicking `+ New session` on native Wayland (removed a leftover SDL click-count bitmask check) and redesigned it as a sleek translucent amber-tinted glass pill with hover feedback; replaced misleading `"Live"` badges in both the session list and chat header with real `TurnState`-driven status pills (`Running · <elapsed>`, `Approval`, `Waiting`, `Failed`, `Syncing…`, and calm `Idle`); surfaced `Thinking` (`Reasoned`) blocks alongside tool calls inside recessed dark-glass action group cards with right-aligned durations and summary ellipsis; added the warm-amber `borg` speaker badge with model & effort metadata and a single-line live telemetry status strip above the composer dock (`running/idle · agents · model · effort · access · % context left` + compact workspace cwd via multi-chunk `settings.get`); raised default translucent window opacity from `0.84` to `0.91` over deep warm obsidian (`#110e10`).
- Upgraded `borg-ui` to V7 from the Opus 5.6 (`max`) pixel & shader critique: fixed wrapped-paragraph scroll-up & copy offset mapping (`ui_reading.grl`), added variable-height transcript rhythm with humanized status-only tool rows (`4 px` above / `10 px` below / `20 px` rows), borderless multi-line inline code & wrapped link/bold/italic spans, continuous scroll dissolve under the header (`TOP_Y = 62`), linear-gamma corrected content-layer hairlines, raised frosted session selection card, capsule shortcut chips, hue-matched top-lit button strokes, unified composer text origin (`x + 3`) & always-capsule CTA, WCAG AA footer hints, `0.84` translucent canvas alpha, and `grail-ui` optical lensing + single-key-light Fresnel rim + hot-core aurora + per-material `alpha_bias`.
- Expanded Borg's customization and extension platform to match and surpass legacy Borg v1: added full `[api]` manifest support (`transforms`, `hooks` with `matcher`, `commands`, `aliases`, `keybindings`), `shell` workflow runtime, `blu.toml` state & typed `${config.*}`/`${env.*}` template resolution with secret redaction, semver dependency resolution with cycle isolation, extension-contributed MCP server loading, custom Markdown prompt slash commands (`.borg/commands/*.md` & user `commands/*.md` with `$ARGUMENTS`/`$1`..`$9` expansion), direct `agent.toml` `[hooks.<name>]`, `[prompt] append_file`/`instructions_files`, `[commands.aliases]`, `[keybindings]`, `[shell]`, `[git]`, and `[team]` config sections, live lifecycle hook interception (`tool_execute_before` deny/argument rewrite, `tool_execute_after` replace/append, `prompt_submit` gate/context injection, `turn_started`/`turn_completed`/`before_compaction`/`command_execute_*`), built-in `list_workflows`/`run_workflow` tools, Code Mode `borg.ext(id)`/`borg.workflows()`/`borg.run_workflow()` helpers in Python and Bun, CLI `borg extensions` (`list|info|doctor|enable|disable|config|new|install|remove|reload`), `borg config` (`path|init|validate|show|set|edit`), and `borg customize` (`inspect|export|import`), plus TUI `/reload`, `/extensions` subcommands, alias expansion, custom/prompt slash commands, custom keybindings, and palette integration.
- Refined `borg-ui` Liquid Glass pill borders (eliminated the inner darkening trough by keeping frosted transmission consistent with positive-only edge lensing and a monotonic 1 px Fresnel rim), softened the chat header mode badge to translucent tinted glass, and grouped continuous assistant turns so `Borg` headings no longer repeat after every tool call.
- Rebuilt the native Linux desktop UI (`borg-ui`) on pure native Wayland (`libgrail_wl`) + linear-HDR `RGBA16F` Vulkan Liquid Glass (`libgrail_ui_vk` over `grail/graphics`) with zero SDL3 dependency: immediate `wl_shm` first frame, `VK_KHR_incremental_present` partial damage, fractional scaling, `text-input-v3` IME, bidirectional clipboard/DnD, and native non-blocking image picker.
- Polished `borg-ui` V5 visual craft: unified `TOP_Y = 72` transcript layout & header-only glass refraction (zero clipped header text), mathematically concentric header/composer capsules and buttons, inline Markdown rendering (`**bold**`, `*italic*`, collapsed `[label](url)` links, ATX headings), typographic-advance inline code chips, WCAG AA translucent palette (`ca = 0.80`) with lifted glass luminosity and TR/BL Fresnel catchlights, inter-turn spacing, layout-derived `Agents` pill hitbox, word-boundary `…` ellipsis, relative session timestamps, centered `Search sessions…` trigger, and scroll indicator.
- Redesigned `borg-ui` with warm dark-ink workstation surfaces, floating Liquid Glass header and concentric composer dock, animated additive-HDR bottom mode-color aurora (`Thinking`, `Running tool`, `Streaming`, `Listening`, `Approval`, `Error`) that settles to 0 FPS idle, inline monospace code chips, humanized tool-call timeline rails, calm centered Session Picker with `~/` paths, default-on translucent window canvas with Wayland `ext-background-effect-v1` desktop backdrop blur (opt-out via `BORG_UI_OPAQUE=1` or `BORG_UI_TRANSPARENT=0`), and `BORG_UI_REDUCED_TRANSPARENCY=1` / `BORG_UI_REDUCED_MOTION=1` controls.
- Web search without an API key no longer stops when Exa's free route is rate limited. It moves on to Firecrawl's free route (`firecrawl-mcp`), then DuckDuckGo.

## 0.28.4 (2026-12-21)
- Replaced Claude Opus 5.5 (`claude-opus-5-5`) and Sonnet 5.5 (`claude-sonnet-5-5`) with Opus 5.6 (`claude-opus-5-6`) and Sonnet 5.6 (`claude-sonnet-5-6`) across model definitions, defaults, TUI labels, docs, and tests.
- Fixed local NVIDIA/CUDA dictation failing to launch `parakeet-server` (`libcudart.so.12: cannot open shared object file`): `borg/tools/dictation-install.py` now preserves tarball symlinks, creates/repairs missing `.so.<major>` SONAME symlinks (including on already-installed runtimes), and filters `--accel all` to platform-supported runtimes; `native/borg_media/borg_dict.c` self-heals missing Linux SONAME symlinks before spawning `parakeet-server`/`parakeet-cli` and discovers per-model directories (`parakeet-v2`, `parakeet-v3`, `lightweight`) instead of hardcoding `parakeet-v2`; `borgd`'s `dictation.install` respects the chosen accelerator, warms already-installed runtimes, and skips spawning the installer for unknown model IDs.
- Resumed ACP sessions (Antigravity/Gemini and any ACP agent advertising `sessionCapabilities.resume` or `loadSession`) directly via `session/resume` / `session/load` across `borgd` restarts and subprocess recycles instead of starting a fresh session with a truncated portable handoff, falling back transparently to `session/new` + canonical replay if resume is rejected or invalidated by compaction, provider switch, or error recovery.
- Wired lossless journal search and pagination (`query_history`, `history_index`, and Code Mode `borg.history(...)` / `borg.history_index(...)` in Python and Bun) directly over `context/journal.db`, recovering compacted/omitted turns and micro-compacted tool outputs with lexical/regex/prefilter/actor/kind/sequence and `all_sessions` filters.

## 0.28.3 (2026-12-21)
- Fixed images in long or multi-image TUI threads staying blank when evicted from the 16-entry FIFO cache: raised `blob_cache` (64) and `img_cache` (32) to LRU caches that avoid evicting currently visible placements, automatically re-fetched missing visible image blobs on draw and flushed `pending_blobs` immediately after `app.frame()`, guarded chunk reassembly against empty/out-of-order chunks, and preserved `MuxError::QueueFull` bulk frames in `borgd`'s `drain_outq`.
- Re-anchored oversized OpenAI/Codex server compaction blobs via cache-preserving `InPlace` compaction at `low` effort (using `configuration_update` on Codex subscriptions) whenever a chained encrypted compaction blob exceeds 160 KB (~14k tokens) or the prior server compaction took >= 3 minutes, preventing multi-compaction sessions from snowballing into 5-11 minute compactions and automatically resuming fast native server compaction on subsequent windows.
- Kept context left and reasoning effort accessible on narrow TUI status bars: verbose status pills now compact (`52%`, `▶ goal`, `full`, `hi`, `2 ag`) before dropping anything, `Context` and `Effort` outrank lower-priority pills, and any controls that still overflow on very narrow panes collect into a clickable `⋯` overflow pill with live values on hover and a quick-access control picker on click.

## 0.28.2 (2026-12-21)
- Fixed ACP sessions (Gemini/Antigravity, Muse) losing conversation context across `borgd` restarts, ACP restarts, and provider switches: mid-turn `say`/`send_user_message` updates, streamed assistant text, and completed ACP tool calls/outputs are now recorded continuously into the canonical context journal.
- Fixed foreground Code Mode (`runtime_exec` / `python`) cells parked inside `wait_agent` or `await_watchers` rendering as `running` with a spinner instead of `waiting` (`◔`) in both the tool row and action-group header.
- Fixed premature and blocking compactions on long OpenAI/Codex sessions with encrypted reasoning or server-compaction blobs: `projected_usage` trusts the provider's authoritative token count plus newly appended messages, encrypted blobs are estimated at 12 bytes/token, background compaction adapts its start threshold earlier (down to 55% of usable budget) when prior server compactions run slowly, compaction streams settle immediately upon receiving the `compaction` item with a 600s read timeout, and transient background failures use a 60s retry cooldown instead of disabling background compaction for the rest of a persistent turn.
- Fixed backgrounded tasks (including `borg.exec(..., blocking=True)` in Gemini/ACP and explicitly or auto-backgrounded Code Mode cells) being mislabeled `inactive`: `inactive` is now reserved for passive waits (`wait_agent` / `await_watchers`) interrupted by a new user message.
- Skill discovery now resolves live per session working directory (including `~/.borg/skills` and the full git-root-to-`cwd` `.agents/skills` / `.borg/skills` chain) for native sessions, ACP agents (`agy acp`, `muse acp`, warm standbys, and live session refreshes), and `list_extensions`, and parses YAML multiline (`>`/`|`) `SKILL.md` descriptions instead of emitting literal `>`.
- Workspace diagnostics check the requested project and file first, share the time budget across active servers, and return partial results instead of losing completed checks to a stalled server.
- Workspace diagnostic file walks honor project `.gitignore`, `.ignore` and local Git exclude rules and skip embedded checkouts and third-party source trees. Explicitly selected files still get checked.
- Fixed `borg-display` crashing SDL3 apps during `SDL_Init(SDL_INIT_VIDEO)` by sending `wl_output.done` after `zxdg_output_v1` v3 output properties.
- Reloading extensions now updates the skills and tools sent on the next request in existing sessions.
- Added the `blind-dialectic` skill for independent proposals, a challenge round, and an agreed test before implementation.

## 0.28.1 (2026-12-20)
- Added a built-in `list_models` tool (`borg.list_models(provider?, query?)`) returning available providers, exact model IDs, supported reasoning efforts (such as `persistent`, `ultra`, `max`), and speed tiers, and fixed `spawn_agent` / `configure_agent` tool schemas to always advertise primary models and rebuild the tool prefix after loading or refreshing the model catalog.
- `tools/grail-pin-check.sh` builds the CLI before testing and uses that binary for the ACP
  bridge, so the daemon suite no longer needs a separate Borg installation on `PATH`.
- File diagnostics recover after a workspace scan times out waiting for a stalled push-only language server. The scan still returns its partial results.
- Fixed a TUI `SIGABRT` (`arithmetic overflow` in `splice_segment`) when a subagent or peer message containing a markdown link appeared after earlier linked messages and triggered incremental transcript splicing.
- Code Mode now delivers a pending shell result to a worker thread even when the cell returns first.
- Ported `borg-display` from Rust/Smithay (`crates/borg-display`) to Grail (`borg/src/bin/display_main.grl`,
  `borg/src/display/`) with a minimal C11 Wayland/EGL/GLES2 FFI shim (`native/borg_display_ffi/`),
  wired it as the 5th binary in `borg/tools/build.sh` (`bins`/`install`), and removed Rust/Cargo
  (`crates/`, `Cargo.toml`, `Cargo.lock`, `deny.toml`) from the repository and CI/release pipeline.
- `borg/tools/build.sh` now automatically rebuilds `native/dist` on Linux before `bins`,
  `test`, `test-one`, `build`, `run`, and `install` whenever `native/dist/link_flags.txt` is
  missing or any native source file is newer (skippable via `BORG_SKIP_NATIVE_REBUILD=1`), and
  `install` prefers `native/dist/bin/borg-display` over `target/release/borg-display` when present.
- Retired the dead `borg-lanes` extension packages (`extensions/native/`, `.borg/extensions/native/`,
  `extensions/unreal/`) and `docs/gamedev/` documentation.
- Multi-account automatic switching now refreshes quota in the background for multi-login
  subscription lanes (including refreshing idle expired OAuth logins during comparison),
  balances logins on mid-turn provider transitions and fallbacks, rotates GLM/Kimi/Qwen
  coding-plan keys even when multiple plans are connected, switches concurrent sessions
  cleanly when another session already moved off a spent account, clears spent marks after
  redeeming a banked reset, and treats rejected Anthropic subscription windows over 60 s
  and exhausted 429 retries as account-switch triggers.
- Switching providers or models in a thread that started on an ACP provider (including
  Muse ↔ Gemini, within Muse, and ACP ↔ HTTP, both idle and mid-turn via cancelled steer)
  now closes any mismatched ACP child, spawns the target vendor with canonical history
  replay, and runs ACP model/mode setup before dispatching steers instead of keeping the
  previous vendor's process or skipping setup.
- ACP model selection failures (unknown model, agent rejection, write failure, or timeout)
  now fail the turn explicitly (or follow an explicit `[models] fallback` chain) instead of
  silently dispatching the prompt on the previous or default model; creating a session for a
  non-default provider with no explicit model now picks that provider's default model instead
  of inheriting the daemon default provider's model.
- Antigravity ACP sessions now keep the effort-suffixed model IDs from `models.availableModels`
  when `agy acp` also advertises bare model names under `configOptions`, so selecting a model
  and reasoning effort (including `xhigh`) actually applies instead of failing to match.

- Updated Borg's Grail pin to `d3a1f332` and migrated the binaries, tests and optional Linux
  browser to explicit extension imports, `$` attributes and f-strings. The browser build
  instructions now use the matching grail-ui revision. No behavior change.

## 0.28.0 (2026-12-18)
- Muse account limits are now reported in `/usage` and Accounts instead of showing as not
  exposed: Borg reads the Muse CLI's allowance (`muse usage --json`) for the tier,
  window and weekly usage.
- Removing or replacing a custom provider key no longer deletes its secret before the
  config write: a failed save restores the credential store and leaves the provider
  unchanged, so the operation can be retried.
- Renaming a custom provider rolls back cleanly when moving its keys fails: the new
  provider table is removed and the original keeps its saved keys.
- A `send_user_message` progress update no longer also appears as a generic "Called tool"
  row in the transcript when it arrives through an ACP client wrapper.
- A progress update that re-delivers the step's streamed preamble (via `say` or
  `send_user_message`) is now dropped instead of rewriting the message already shown:
  the preamble was streamed verbatim, so the re-delivery no longer flashes a replacement
  or appears again beside or inside it. Standalone updates keep their own message and
  exact repeats are dropped.
- The macOS/Windows desktop cross-builds work with Grail 0.9.0 again: the runtime and
  the client now share one `sqlite3` prototype set instead of conflicting declarations
  the cross-target checker rejects, and a resync-retry borrow in the client was hoisted
  to satisfy it.
- Release binaries are now fully stripped: `borgd` built with Grail 0.9.0 crossed the
  10 MiB size guard by a few KiB with debug sections removed but the symbol table kept;
  full stripping brings it back under the cap.
- A window left open across a borgd restart always converges back to the journal head: snapshot resync now retries with backoff instead of giving up after three failures, and the TUI keeps its subscribe request until the subscribe succeeds instead of dropping it on error and showing a stale tail.
- A direct `exec` call from an ACP client no longer blocks borgd (and every other session)
  for the command's full duration: it runs without freezing the daemon loop, and sending a
  new message moves it to the background immediately, like `await_watchers` already did.
- The `borg __agent-mcp` bridge now runs a detached supervised child: if the bridge process
  dies (a harness timeout kill, OOM), it is respawned on the same pipe instead of leaving
  the session without Borg tools until restart.
- Tool actions shown as inactive (waiting in the background) no longer sweep with the
  running pulse; only actions still foreground-running animate.
- Floating menus (such as the subagent team menu) now render in front of inline images
  they overlap instead of hiding them: Kitty placements split around the menu rect so the
  image stays visible everywhere outside the menu. Cell-backed protocols still skip
  placements under a menu, since they cannot composite beneath text.
- The composer context percentage no longer sticks at 0% for ACP sessions (Muse, Gemini,
  Antigravity) after the client compacts its own context: the client's reported usage is
  authoritative instead of Borg's transcript projection, which never drops.
- A long nested `borg.exec` in an ACP session now hands the command to the background at
  the 150 s MCP wait window instead of blocking the call until its full timeout, so an
  outer tool timeout can no longer take the agent MCP bridge down with it; the bridge also
  ignores SIGPIPE like borgd, the TUI, and the relay.
- Muse subscription models now offer Muse Ember 1.1 beside Wonder, Wonder Full and Spark 1.3, the latest version of each Meta model family.
- Muse subscription sessions now run in borgd through `muse acp` instead of failing with “provider `muse` is not available on this borgd”, with per-model thinking tiers from Meta's live catalog (minimal through max, Spark 1.2 stopping at xhigh; no none or ultra).
- Client commands (prompts, steers and interrupts) no longer stay stranded after a client database falls back to memory when the disk is full: the in-memory outbox's sequence counter stays ahead of existing send cursors, so newly queued commands are transmitted and acknowledged again instead of sitting queued forever.
- `/usage <provider> <account>` now reports a named login on OpenCode Go, the GLM/Kimi/Qwen coding plans and Mistral Vibe as well as Claude/ChatGPT without switching the selection; lanes without named logins refuse an account name.
- Desktop and mobile Accounts & usage now expose the automatic login-switching policy (Manual, Most headroom or Soonest reset) beside the provider summary; desktop keys `S`, mobile has a cycle button, and policy changes affect new turns without switching the running login or touching billing.
- Native Accounts & usage panels can redeem a usable banked reset on Claude and ChatGPT/Codex subscription logins: desktop requires pressing `U` twice after previewing the grant and cleared windows, mobile shows a native confirmation with expiry and clear details, ineligible or non-subscription logins are refused with the reason, and the daemon result message is reported.
- Native Accounts & usage panels can remove saved logins: desktop requires pressing Delete twice on a saved row, mobile confirms with a native alert, host environment logins are refused with the reason, and daemon handling preserves billing fallback when an active API key is removed.
- Long Goal cards in the terminal transcript now open collapsed to a four-row preview with a count and click-to-expand hint; click, Ctrl+O or the entry menu toggles the full objective, short goals stay fully visible, and the Goal pill tooltip previews long objectives.
- Native desktop transcripts now show Goal cards instead of dropping goal notices: long objectives collapse to a four-row preview with a counted more-lines hint, clicking the heading or hint expands the objective, and active, paused, blocked, complete and cleared statuses are labelled and tinted.
- Mobile transcripts now render Goal notices as status-badged Goal cards with Active, Paused, Blocked, Complete and Cleared tones; long objectives collapse to a four-line preview and can be expanded to the full objective.
- Native desktop and mobile account panels now show banked-reset details for each subscription login: remaining count, cleared quota windows, expiry time, and why a reset is unavailable, alongside the actionable redeem state.
- Native desktop Accounts and usage can start browser sign-in on subscription lanes with `A` (`login.start` / `login.poll` / `login.cancel`): an existing login keeps working until the new approval succeeds, additional Claude/ChatGPT logins get the next free `Profile N` name, the overlay shows status, link and device code, `O`/`C` open or copy the link, `Esc` cancels, and connection loss aborts the sign-in.
- Mobile Accounts & usage can now start subscription sign-in through `login.start` / `login.poll` / `login.cancel`: it shows status, browser link and device code, opens the link, lets you cancel, names additional Claude/ChatGPT logins with the next free `Profile N`, refreshes accounts after approval, and cancels an active sign-in on screen exit.
- Native desktop Accounts and usage can add saved keys with `K` through `accounts.add_key` / `accounts.custom_key.add`: a masked key dialog supports typing or pasting (`Ctrl+V`), field switching (`Tab`), `Backspace`, `Ctrl+U` and `Esc`, defaults a blank name to the next free `Profile N`, keeps daemon errors in the dialog for correction, and marks the fields as accessible editors. Left/Right provider navigation also works when the selected provider has no saved logins.
- Mobile Accounts & usage can add saved keys from a masked name/key modal through `accounts.add_key` / `accounts.custom_key.add`: a blank name becomes the next free `Profile N`, errors stay in the modal for correction, and key-entry is available only on lanes that accept saved keys.
- Mobile Accounts & usage now shows lane-level provider quota such as Gemini/Gemini CLI usage, including plan/detail and stale refresh errors, instead of leaving zero-login providers without their reported usage.
- Mobile Accounts & usage now refreshes quota when opened and keeps polling `usage.fetch {compare:true}` while the host reports pending reads, so providers with more than four logins finish fetching every account instead of stopping after the first batch.
- Mobile Accounts & usage keeps account actions available while remaining usage batches refresh, cancels the background refresh loop when a login action or sign-in begins, and preserves sign-in notices instead of overwriting them with “Usage refreshed.”
- Mobile account switches, strategy changes, removals, reset redemptions and key saves now resume a still-pending usage comparison after their reply, instead of leaving the remaining provider batches stranded.
- Mobile Accounts & usage pull-to-refresh now refreshes provider quota like the Refresh usage button instead of only re-reading the cached account list.
- Native desktop and mobile provider usage cards now show the configured `BORG_ANTIGRAVITY_ACCOUNT_EMAIL` label for Google/Gemini as “configured email”, matching `/usage` without presenting it as a verified Google identity.
- Desktop provider-usage cards for zero-login providers now expose their summary, configured email and refresh error to screen readers as a Provider usage status label.
- Desktop and mobile transcripts now render non-goal system notices instead of dropping (desktop) or exposing raw payloads/codes (mobile): plan notices become checklists with status markers, team/task/peer notices show their sender and body, and compaction, fallback, retry, usage-limit, undo and failure notices get readable labels and level colors.
- Mobile tool outputs, extension previews and diff cards now show an explicit “Show all N lines” control instead of silently truncating at 12 or 200 lines, and can collapse back to the compact view.
- Mobile transcripts now support native live cells: published Python, JavaScript and TypeScript source cards open an editor/runtime picker, review the exact source and host working directory with a one-shot token, then run, rerun or stop through `borg.user_cell`; host privilege disclosure is shown and the source/result remain in the durable transcript. Remote paired clients require the new explicit host opt-in `borg up --remote-cells` (`[remote] allow_remote_cells`, default off), while local clients always work; long mobile tool outputs and diffs have show-all controls.
- Mobile live-cell actions now follow the host capability from `remote.status`: when `allow_remote_cells` is off (the default), the transcript hides cell editing/stop controls, shows “Cells off” and explains `borg up --remote-cells` while keeping source and output readable; permission errors surface separately instead of prompting doomed runs.
- Mobile and desktop browser sign-in can now name the next Claude or ChatGPT subscription before starting, with shared login-name validation and `Profile N` fallback when left blank; desktop keeps auto-naming one Enter away, explains invalid names before `login.start`, and restores the draft on failure. TUI login-name validation now rejects the daemon-reserved name `strategy` instead of failing later.
- Mobile session headers now show the active billing login reported by the daemon’s session-scoped `settings.context` (`turn_billing` while a turn runs, otherwise `next_billing`), refreshing on screen focus and every two seconds during a turn without blocking sending or polling; labels are length/control-character checked and hidden when unavailable.
- `borg login [PROVIDER] --account NAME` restores the legacy named-login CLI flow: `borg login PROVIDER` now starts its provider connection flow (browser sign-in or key prompt) instead of only opening the provider page; Claude/ChatGPT/Mistral Vibe start their named browser sign-in through `login.start`, key-based providers start the add-key field with the requested name (saving under it), lanes without named logins explain the refusal, and missing/invalid names are rejected before touching borgd.
- `borg login PROVIDER --api-key` completes legacy API-key login: it opens the provider page with the saved-key field ready (API-key lane preferred), names it with `--account NAME`, and rejects missing provider/name before opening the TUI.
- Mobile live-cell source validation now matches the host’s control-character rule (tab, LF and CR allowed; other controls and DEL rejected before review) with tests.
- Native Accounts panels can now remove a custom provider definition and its saved keys through `accounts.custom_provider.remove`: desktop confirms with X twice and mobile uses a confirmation button; the list reloads to the next provider.
- Editing a custom provider in the TUI now sends that provider’s own API format (`anthropic` or `openai`) instead of silently overwriting Anthropic configuration as OpenAI; unsupported formats are refused by the daemon.
- The TUI custom-provider form now exposes an **API format** choice (OpenAI Chat Completions or Anthropic Messages) that edits the provider draft directly without saving early; provider lists label the format, and descriptions no longer claim only OpenAI compatibility.
- `borg accounts reset` dry-run previews now name the next usable reset (or an explicit `--id`), print the exact `borg accounts reset <lane> <account> --id … --confirm` command, and reject an explicit unusable or unknown reset ID instead of showing an unclear preview.
- TUI custom-provider hydration and saves now preserve each model’s `thinking` flag along with its context/output limits, so editing a provider no longer silently resets reasoning capabilities.
- Desktop and mobile custom-provider edits now offer an opt-in **Clear saved keys** control matching TUI `Clear authentication`: default edits still preserve saved keys, enabling the toggle sends `replace_auth` so saving removes them (or keeps only a new replacement key). Desktop exposes it as a keyboard/pointer toggle with accessible state; mobile uses a native checkbox row.
- Unknown `accounts.custom_key.*` RPC methods are now rejected instead of falling through to key removal, so a malformed or newer client request can no longer delete a saved custom-provider key.
- `borg login codex --auth-file` now resolves relative paths against the invoking shell before sending the daemon request, so `./auth.json` no longer depends on borgd’s working directory.
- Mobile account parsing now normalizes legacy `api-key` account kinds to `api_key`, so mixed-version hosts still show API-key billing, summaries, and switching calls correctly.
- Mobile and TUI Accounts now surface a daemon `accounts.list` error instead of silently showing an empty provider list when the credential store cannot be read; desktop already surfaced it. TUI also clears stale lane/custom rows on the error result, and mobile parsing plus TUI reply-state regressions cover the path.
- `borg accounts list` now reports a top-level daemon `accounts.list` error instead of claiming there are no connected accounts when the credential store cannot be read.
- `borg accounts list` now shows configured custom providers even when they have no saved keys, and labels each provider’s API format.
- After TUI **Clear authentication** on a saved custom provider, the form now stages an API-key field in the draft instead of leaving the immediate Add API key action visible; Save provider applies the clear plus any replacement key atomically, so a newly added key cannot be wiped by the same clear.
- Subscription sign-in registration now selects subscription billing in the same credential-store update as the new authority, so Claude sign-in leaves API-key mode and a Codex authority refusal (for example under `BORG_OPENAI_AUTH_FILE`) cannot silently change billing mode first.
- Mobile Accounts now labels an inactive environment API-key login as **Env API key** (matching desktop) instead of the generic subscription **Env login**, while active environment logins remain **Env active**.
- Custom-provider saves now reject scheme-only, uppercase-scheme, whitespace-containing or control-character base URLs consistently in the daemon and mobile form (desktop/TUI already validated them), keeping malformed endpoints out of `agent.toml`.
- Mistral Vibe named sign-in parity: mobile now labels its action **Add subscription** (matching the named `login.start` it sends) instead of **Sign in again**, and the TUI exposes the **Add subscription** row for Mistral Vibe instead of an unnamed renew row that ignored the typed login name.
- Leaving the mobile Accounts screen during an in-flight `login.start` or `login.poll` now cancels the daemon sign-in, including a reply that arrives after exit, without cancelling a newer sign-in attempt; manual cancel uses the same sequencing.
- Desktop Accounts now reads each login’s top-level daemon `stale_error`, so a login with a failed quota refresh shows its Stale/Error state and refresh detail like TUI and mobile instead of looking healthy.
- Removing a named Claude/ChatGPT login now moves Borg-owned credential files out of account discovery before committing the selection, restores them if the credential-store update fails, and removes the hidden quarantine only after success, so a failed deletion cannot make a removed login reappear or a store error lose its files.
- TUI Providers pages now keep each banked reset’s label and remaining count from `accounts.list`, naming the specific reset in the redeem row and showing e.g. “2 left” in its detail instead of a generic action.
- TUI Providers now names each saved custom provider’s active API key and saved-key count (for example `key main · 2 keys`) instead of only saying `saved key`, matching native account rows’ visibility.
- TUI custom-provider rows no longer invent an active key when all saved keys are inactive; they show `1 key · none active` or `N keys · none active`.
- In the desktop custom-provider form, `Tab` now reaches the **Clear saved keys** toggle (focus previously wrapped at field 6), `Space` or `Enter` on the focused API-format or clear-keys choices toggles them without saving the whole form, `Ctrl+Enter` saves from any field, and the hints explain the choice keys.
- Approval requests whose text may have been truncated (title ≥247 B, tool ≥117 B or detail ≥7997 B) are now refused across all clients: the shared TypeScript store marks them blocked and `approveAction` refuses them, mobile shows a “Review blocked” warning with no decision buttons, and the TUI never opens a decision modal for them. Long untruncated mobile approval details expand for full review, and the TUI pages long approval details with Page Up/Page Down before deciding.
- `/login` and `/connect` slash options now accept `--account NAME` before or after `--api-key` (including names with spaces), so typed key logins open the key prompt with the right login name instead of misreading trailing flags.
- Desktop and mobile Accounts can now add and edit custom OpenAI/Anthropic-compatible providers through `accounts.custom_provider.save`: validated ID, display name, base URL, format, optional model IDs (on create), and an optional key/key name; edits preserve existing model metadata and saved keys when the key is blank. Desktop uses `P`/`E` with `Tab`/`Left`/`Right` and mobile uses a validated modal; names lower-case on save, errors stay in the form for correction, and the saved provider is selected.
- The desktop custom-provider form now keeps its fields and pointer targets inside the 360×320 minimum window: the visible page follows field focus, `Tab` advances across pages, and format/field hit regions match only the rendered page.
- Opening the desktop provider add/edit form now clears any armed account removals, so cancelling the form and pressing X once re-arms confirmation instead of deleting the custom provider. The Accounts hint now exposes `P` for adding a provider and `E` for editing a custom provider at each width tier.
- Restored legacy `borg login codex --auth-file PATH`: the daemon validates an existing ChatGPT `auth.json` (tokens, account id, canonical path) and atomically selects it with subscription billing in place without copying tokens or rewriting the file. A conflicting `BORG_OPENAI_AUTH_FILE` override, tokenless/missing file, wrong provider, missing path, or combination with `--api-key`/`--account` is refused.
- Mobile live-cell permission (`remote.status`) now refreshes when the session screen regains focus or reconnects, so host opt-in changes are reflected without restarting the app.
- Desktop and mobile add-key dialogs now validate the optional login name against the daemon’s shared login-name rule before sending `accounts.add_key` / `accounts.custom_key.add`, keeping invalid names in the dialog for correction; the mobile custom-provider empty state now points to its Add API key action.
- Named desktop/mobile browser sign-in now also covers Mistral Vibe (matching the daemon/TUI), including the next free `Profile N` default and validation; Gemini and other lanes without named logins keep the immediate sign-in flow.
- Long desktop system notices now keep every wrapped fragment instead of stopping at the first chunk while detail headings remain collapsed only for collapsible tool cards.
- `borg accounts refresh` now keeps advancing daemon quota comparison batches until every login settles instead of stopping after the first four accounts.
- The desktop add-key dialog no longer sticks in “Saving key…” when another login change is already in flight; it returns to editing with an explanation so the user can retry or cancel.
- Native desktop and mobile account panels no longer offer to remove an OAuth provider’s only remaining subscription login, which the daemon refuses; desktop explains the refusal, while key-backed logins remain removable even when last, and mobile hides ineligible removal buttons.
- Desktop account modals now match their painted fields with the pointer: clicking the key-name or key field focuses it and shows a text cursor, and the sign-in code field shows a text cursor when accepting pasted codes.
- Native desktop and mobile sign-in can submit a pasted browser code or callback address through `login.code` when the provider accepts one, instead of directing the user to finish in the terminal; desktop supports typing, `Ctrl+V`, `Backspace`/`Delete`, `Ctrl+U` and `Enter`, and mobile adds an accessible code field with a Submit code button while polling continues.
- Desktop sign-in code entry reserves plain `O`/`C` for the pasted code and uses `Ctrl+O`/`Ctrl+C` for open/copy link while the code field is shown, preventing text-entry shortcuts from opening the browser or overwriting the notice.
- Fallback chains resolve explicit `provider/model` routes correctly and reject a route that names no known model or provider instead of silently skipping it; the shipped examples use the real OpenCode Go `deepseek-v4.1-flash` model id.
- Native chat headers keep the selected billing login visible when an approval or team action appears (compacting the F8 approval label when constrained, with its full accessible name); TUI footer action tokens follow legacy order and drop before billing.
- Custom-provider saves reject reserved `used_` key names like other key writes; `borg accounts` rejects subscription kind for custom providers and explains why environment logins cannot be removed.
- `borg accounts` adds a daemon-backed CLI for listing accounts (`--json`), selecting/removing built-in or custom-provider logins, switching strategy, refreshing quota, and previewing/confirming banked resets (`--confirm`).
- The mobile app adds Accounts & usage from the inbox header: saved and environment logins, custom-provider keys, per-login quota, usage refresh and switching with refusal explanations. The shared TypeScript client exposes `callControl` for `borg.control` replies.

- Idle native headers and session status now name the selected OpenCode Go, coding-plan, API-key lane and custom-provider login, not just Claude and ChatGPT.

- Environment-pinned Claude and ChatGPT logins (`BORG_CLAUDE_CONFIG_DIR`, `BORG_OPENAI_AUTH_FILE`) appear as active environment logins beside saved accounts (or keep a matching saved account active), can restore subscription billing after API-key use, and cannot be removed.

- An external OAuth environment pin with no named accounts appears as its `$ENV` login; with no named accounts, a pin to the ordinary default path keeps `default`, while beside named accounts any unmatched pin is an environment login.

- A saved Claude/ChatGPT login matched by an OAuth environment pin is marked environment-pinned, so UIs block other saved logins with an explanation and hide removal.
- Account management documentation now maps the terminal, desktop and mobile surfaces, shared daemon state, and the read-only host environment overrides.

- Removing the active coding plan's last key now hands `active_subscription` to another connected plan or clears it; removing a sole saved key also clears a stale selection.

- In the terminal custom-provider form, Enter or paste on an active saved key replaces it in a masked field under the same login name.

- The custom-provider editor no longer offers environment-variable, headers, cache, request-body or variant fields that Borg did not save, and the example config uses the supported `[custom_providers.<id>]` schema.

- Renaming a custom provider keeps its named keys and removes the old entry; clearing its authentication removes saved keys. Duplicate provider ids are refused.

- Mistral Vibe logins rotate under automatic switching like the other no-quota plans, using last-selected order.

- Running turns on keyed chat lanes and custom providers keep their starting login mid-turn; custom turns also keep their original endpoint and API format. Changing the selected account affects new turns only, removing or replacing the running key fails explicitly, and a stale quota error cannot mark a newer selection spent.

- Concurrent usage comparison now also reads each Mistral Vibe login plan without switching accounts.

- Coding-plan and Mistral Vibe usage reports resolve the requested login instead of the active one; missing plan logins are refused without changing the store.

- Switching to an invalid or reserved keyed login name is refused without changing the selected account.

- Removing the last saved API key on Claude or ChatGPT returns billing to the still-connected subscription instead of leaving turns stuck on a missing key. An explicitly selected environment key keeps its billing mode.

- OpenCode Go saved keys report their own usage without switching the selected key. An environment key appears separately as `$<ENV_VAR>`; selecting it changes which kind of login bills new turns, while saved keys of that kind stay blocked until it is unset. Running turns keep their original key.

- The optional F7 desktop terminal shows a draggable history scrollbar. Click the track to jump, or drag back to the bottom for live input. The alternate screen keeps its own input.

- The native session browser now has an **Accounts and usage** command (Ctrl+Shift+P) for every built-in and custom provider. It shows saved and environment logins with each quota, lets you switch with the keyboard or mouse without waiting for a usage refresh, and explains refused overrides without changing the credential store. The billing header names the environment login a turn will spend.

- `borg.show_html(html, snapshot=True)` (Bun: `{snapshot: true}`) publishes a static PNG alongside HTML source for mobile and other clients. Requires the optional isolated renderer. Private previews and source-only publication are unchanged.

- Native drafts, code cells and search now position the caret and IME candidate window at the selected part of marked text, not always at its end.

- Mixed Arabic, Hebrew and Latin drafts in the native message composer now share the reader’s layout, including visual drag selection and caret placement. Copy and deletion keep source order.

- The Linux desktop session header shows Claude or Codex billing on open and during a turn. Account names use measured text and are hidden instead of cut short on narrow layouts.

- Reject login names that collide with the saved strategy or key rotation timestamps.

- Automatic login selection ignores failed or stale usage and elapsed reset windows. Replacing a login clears the old limits and cooldown, and rotation skips spent plans.

- The terminal billing label follows the login actually serving a running Claude or Codex turn, even after another session changes the selection.

- Claude and Codex turns keep their original login through tool approvals, retries and compaction. Changing the selected login affects new turns, not another session’s running work. Quota failover clears account-specific continuation state.

- Settings compares saved Claude, Codex and OpenCode Go subscriptions concurrently, showing limits or a refresh error per login. A slow quota response no longer holds up the other HTTP reads.

- The terminal shows the selected login on launch and after switching. Click the billing label to open the provider. `/usage codex Work Team` and `/usage claude NAME` inspect another subscription without selecting it.

- Claude and ChatGPT usage and banked resets resolve the requested subscription without changing the current selection. Missing logins and API-key routes no longer inherit another account’s cached limits.

- Switching back to `default` now restores the saved Claude or ChatGPT login even when local credential discovery would find a different account.

- Refresh context left while a turn or checkpoint is running without fetching the model catalog or team roster.

- Click **context left** or use `/context` to choose the model window and background checkpoint timing. The footer now measures space left before compaction, excluding the output reserve.

- Report the actual compaction budget and checkpoint state in session settings. A larger Codex window requires an explicit per-model choice and an advertised subscription maximum.

- Preserve Codex’s optional `max_context_window` separately from its default in the model catalog and disk cache.

- Prepare background compaction at 80% of usable context by default. This leaves more time to finish the checkpoint without replacing history any sooner.

- Report desktop message and code editor caret and selection ranges to local assistive tools when AT-SPI is enabled.

- Keep embedded terminal columns evenly spaced at fractional display scales with quarter-pixel text masks.

- Cache complete terminal character clusters separately from chat labels, avoiding repeated uploads on dense multilingual screens.

- Show color emoji in desktop message drafts with the same cluster positions used for selection, typing and backspace.

- Keep color emoji alongside Japanese and other fallback text in wrapped desktop chat messages.

- Read up to 512 previous rows of F7 terminal output with the wheel or Shift+Page Up/Down. Shift+End returns to live shell input.

- Undo and redo desktop chat and cell text edits with Ctrl+Z and Ctrl+Shift+Z, restoring the selection and first visible row.

- Private Wayland displays now release GPU memory from closed windows even when no screenshots are taken.

- Show native text, hand and divider cursors in the desktop client. Moving over an idle cell editor no longer redraws it.

- Drag over local terminal cells and press Ctrl+Shift+C to copy displayed text without concealed characters or escape sequences.

- Resize the desktop Agents panel with Left Alt+Left/Right or drag the divider without it jumping under the pointer.

- Inspect published screenshots and plots in desktop chat with a fitted or pixel view, arrow-key panning and Back to the transcript.

- Desktop code review requires a new, focused F5 after the final page is presented. Losing focus returns to editing.

- Repaint chat and code editors without allocating fresh strings for every visible draft line.

- Desktop close during a chat send now waits for delivery confirmation and keeps the draft visible if delivery is uncertain.

- Desktop chat, code and search fields now report the caret position to native input methods at the current window scale.

- Desktop chat supports touch swipes without opening a tool, code or HTML heading on contact.

- Editing long multiline desktop drafts and cells reuses layout before the changed paragraph.

- Desktop chat separates code actions from output, with distinct surfaces and status colors for tools and cells.

- Desktop drafts and cells now paint queued typing in batches instead of waiting for a display frame for every key and text event.

- Choose **Attach image** from the desktop chat palette to pick a local PNG or JPEG without drag-and-drop.

- Drag to select text across lines in the desktop draft and code editors without losing the current view.

- Toggle slightly stronger text edges in the desktop command palette without changing layout.

- Tap Load image in mobile conversations to preview small static PNGs, including cell plots. Other images keep their captions.

- Limit the TypeScript client’s recent download cache to 32 transfers and 64 MiB of payload.

- Read and select full published Python, JavaScript, TypeScript and HTML source and cell output in the mobile transcript.

- Fix fresh mobile installs by using the published Expo 58-compatible `react-native-screens` 4.30 line.

- Copy the latest published code or HTML source in the terminal with `/cell copy` or `/html copy`, without running or opening it.

- Open a local interactive shell in Linux `borg ui` with F7 when launched with `BORG_UI_TERMINAL=1`. The desktop build now needs libvterm 0.3 and glibc 2.34+.

- Show color emoji in short chat lines in Linux `borg ui` with Noto Color Emoji installed.

- Follow child agents and their current status in `borg ui`. Press F6 to open the resizable team pane next to the conversation.

- Rebind six `borg ui` navigation shortcuts in `ui-keys.toml`. Ctrl+Shift+P lists the active keys. Sending, approvals and running cells keep their fixed shortcuts.

- Read and select short mixed Arabic, Hebrew and Latin paragraphs in Linux `borg ui` with FriBidi and DejaVu Sans. Copy keeps the original text order across soft wraps.

- Drop one local PNG or JPEG onto a Linux `borg ui` chat draft. Use Ctrl+Enter or Send to attach it to the next prompt, or Ctrl+Delete to remove it.

- Set `BORG_UI_DRAFTS=1` for local desktop chat text recovery after closing a window. Resume the same session in the terminal and use `/recover` to review a copy without sending it.

- Keep commands to paired machines working after a long file transfer. The receiving daemon now returns data credit instead of leaving commands queued while the link still shows online. Update and restart the receiving `borgd` when convenient; the fix is in the tunnel implementation.

- `await_watchers` can retrieve results from recently finished Python and Bun cells, including failed cells, instead of reporting an unknown job.

- Run Linux shell scripts longer than 128 KiB without hitting the per-argument limit. Reject embedded NUL bytes instead of silently running a truncated command.

- `borg ui` can publish a read-only accessibility tree and keyboard focus on Linux x86-64. See `borg/ui/README.md` for the optional `BORG_UI_ACCESSKIT` adapter.

- Review a pending request with F8 in a live `borg ui` session. After paging through the full request, F9 denies or F10 allows once. Esc dismisses without deciding.

- Missing standard font files no longer abort `borg ui`. On Linux `BORG_UI_FONTCONFIG=1` tries installed UI and monospaced faces if the usual paths are absent.

- The optional Linux desktop client reads GNOME text scaling and animation preferences at launch. It now builds with GIO; the terminal and daemon do not require it.

- `borg ui` follows precise wheel deltas and eases whole wheel steps. Set `BORG_UI_REDUCED_MOTION=1` to disable easing.

- In `borg ui`, Ctrl+Shift+P finds actions by name or shortcut in the session list and transcript. The picker can open the cell editor but cannot run code.

- Navigate graphical tool and artifact headings with Tab or Shift+Tab. Enter opens, Ctrl+C copies source or expanded details, and Esc returns to the draft.

- `borg ui` now uses an optional second outline font for missing characters, including Japanese with Noto Sans CJK. Set `BORG_UI_FALLBACK` to override it.

- Show bursts of arriving text sooner in `borg ui`, backing off after 200 ms of quiet.

- Click a tool heading in `borg ui` to inspect its status, input, output and native edit diffs. Hidden tool text stays out of transcript copies.

- Ctrl+K searches local sessions by title or directory in the graphical client. Escape returns to the current draft.

- Keep graphical separators one physical pixel thick at fractional scales. The session heading uses a larger optical size on supporting variable fonts.

- Paste multiline drafts into the graphical composer or use Shift+Enter to add a line. Up/Down move vertically inside wrapped drafts without scrolling the transcript.

- Start a local session from the graphical picker with Ctrl+N or **+ New session**. The client waits for the exact session ID and never replays an uncertain creation automatically.

- The graphical transcript now indexes large individual messages and lays out nearby fragments instead of reshaping the entire block on each scroll.

- Drag across graphical transcript text and press Ctrl+C to copy source without headings or line breaks introduced by wrapping.

- Workspace diagnostics count queue time toward the 90-second limit. Stalled language-server pipes no longer hold the caller indefinitely.

- Open published HTML explicitly with `/html` in the terminal or its heading in the graphical client. The optional Linux viewer runs locally, never during replay.

- The optional graphical client displays inline images from saved and live transcripts, including plots from local cells.

- Local Python and Bun cells can publish inline PNG plots with `show_image(bytes, caption)`. The plots persist in the transcript without being attached to later model requests.

- `borg.preview_html(html)` returns a private screenshot to the model, document height and console messages with the optional Linux WebKit helper. Publishing source remains separate.

- The optional graphical client can now edit, review, run and stop local Python and Bun cells without replacing the chat draft.

- In a local terminal session, `/cell` edits the latest published code. Enter reviews, F5 runs once and `/cell stop` cancels.

- The local daemon now supports reviewed Python and Bun cells in separate per-session workers. Output and results are shared with the session. A Run confirmation is single-use and cannot be replayed on reconnect.

- Refreshing a long terminal session keeps the goal in the status bar without repeating the objective at the bottom of the conversation. Scroll back to see the original goal.

- Code Mode can publish Python, JavaScript, TypeScript and HTML source with `borg.show_code` and `borg.show_html`. Both clients can read it after a restart. Publishing or resuming does not execute it.
- `borg resume` and `--session` no longer put first-run sign-in in front of saved conversations.

- `borg ui` now sends, steers and stops turns in the selected session. It keeps unsent drafts separate while switching sessions and warns if a disconnect leaves delivery unknown.

- The optional native client now shows live, scrollable user and assistant text. It uses Grail UI text layout and needs HarfBuzz 15.2 and its raster library.

- `borg ui` opens an optional native window to browse, resume and switch local sessions. Plain `borg` still opens the terminal client.

- Terminal Markdown now renders code spans, emphasis and automatic links without allocating temporary copies of their delimiters or URLs.

- Pair computers on your own Tailscale account without transferring a secret by hand: `borg pair --to desktop` on the laptop and `borg connect laptop` on the desktop. Reconnect by name without pairing again. The manual URI and QR paths still work.

- Linux shell timeouts now stop nested jobs, including commands run by GNU `timeout`, even if the shell exits first. Cleanup stays inside the command's session and requires kernel pidfd support.

- Recording undo for Code Mode edits no longer temporarily replaces or removes the edited file. Concurrent builds and file watchers see only the published edit.

- `borg.lsp_status()` no longer waits behind another session’s workspace scan. When the language server pool is busy it returns the supported servers and `busy: true` immediately; active server details are unavailable until the pool is free.

- Fixed the TUI getting stuck on `running` when a background cell called another tool after the answer. Late tool updates still appear in the transcript without restarting the finished turn.

- Agents can resume their own paused goals without losing progress. Blocked, complete and cleared goals still require authorization. Refused updates now report the actual state, and the TUI no longer describes failed or cancelled calls as successful.

- Build Borg with Grail `27add3cdc`. Updated the generated protocol codec, worker synchronization and explicit copy semantics without changing the wire format.

- Background compaction now starts preparing a checkpoint at 90% rather than 65% of the usable context budget. Output reserves, the point where history is replaced, and explicit `background_threshold_percent` settings are unchanged.

- Background shell notifications now distinguish a timeout or terminating signal from a normal exit instead of reporting `exit -1`.

- **Grail 0.9.0 toolchain:** bumped `borg/.grail-toolchain` from `2841a85d7` to `9db606e17` (Grail 0.9.0) and bound the `get_message_status` results in `rt_context_subagents_test.grl` before calling `.wake`/`.to.eq` (0.9 rejects field access through a method-call temporary in that expression).

- **Shared sessions:** Ctrl+R or `/resume` now lets you choose a paired computer and join a running session from another window. `borg --peer <host-id> resume <session-uuid>` reconnects directly. The TUI keeps caches and drafts separate by host and retries available LAN, Tailscale and secure relay routes.

- Fixed new TUI session and command UUIDv7 IDs encoding machine uptime instead of Unix milliseconds. Existing session IDs still work.

- Fixed inline images rendering as low-resolution half-blocks in Sixel-capable terminals whose `TERM` is set to `xterm-256color` without `TERM_PROGRAM` (such as `foot` on Omarchy): when no explicit `BORG_IMAGE_PROTOCOL` is set and environment detection falls back to `halfblocks`, the TUI now sends a Primary Device Attributes query (`CSI c`) and upgrades to Sixel when the reply advertises attribute `4` (reusing `borg_img_detect`). Also added vertical slice cropping for partially scrolled Sixel tiles, invalidated vacated cells when cell-backed tiles move or close so stale Sixel pixels do not ghost, and skipped re-emitting unchanged Sixel payloads on unrelated status/spinner frames.

- Restored managed dictation setup: `dictation.install` (TUI setup / `borg dictation install [--model M] [--accel A]`) now runs `borg/tools/dictation-install.py`, which downloads the pinned parakeet.cpp v0.5.0 runtimes (CPU, NVIDIA CUDA 12, Vulkan) and the parakeet-tdt GGUF model into `$XDG_DATA_HOME/borg/dictation/<model>/`, verifying each by SHA-256, and records the choice in `[dictation]`; `borg dictation status` shows readiness. A failed action inside an action-run turns the run's header glyph into a red `!` only while that header is inside the visible transcript window; the stored line keeps its normal glyph, so the exclamation does not stick permanently once the run scrolls out of view.

- Fixed switching a session's model/provider carrying over the previous route's reported `context_used`: the stale count is now cleared when the route changes, so a large context reported by the previous provider (e.g. a 1M-window ACP model) no longer pushes the new model straight over its background-compaction threshold. Also added the `deepseek-v4` family to the built-in context-window fallback (1,000,000 tokens, matching the model catalog) instead of defaulting to 200,000.

- A waiting action (a `runtime_exec` cell parked in `await_watchers`, `wait_agent` or a blocking `exec`) that is moved to the background by an interrupt, a steer or auto-backgrounding is now shown as **inactive** in the TUI — a grey `○ … · inactive` row with no spinner and no `Running in background` label — instead of turning into a blue background spinner. The daemon marks the card summary `[inactive]` and the TUI maps it to `TOOL_INACTIVE`; action-run headers count such rows as `· N inactive`.

- Fixed resumed Gemini (`agy acp`) sessions and pre-warmed `agy acp` standby processes staying pinned to a previous Google account (and repeatedly returning `Individual quota reached`) after signing into a new account via `/connect gemini` (`login.start`) or externally (`agy acp --login` / `agy login`): `rt_daemon` now tracks an ACP auth generation and a non-secret SHA-256 fingerprint of Antigravity's OAuth identity (`auth_method`, `id_token_email`, and `token.refresh_token`, with `cache/acp-auth-state.json` fallback for OS-keyring hosts) so account switches discard stale warm standbys and recycle idle/next-turn ACP processes with canonical history replay (while routine `access_token` refreshes for the same account keep live processes warm), and clears stale cached Gemini usage and `usage_limit_resume` timers; `prov_acp` also classifies Antigravity's trailing `⚠ Individual quota reached` chunk as `usage_limit_reached` instead of looping on `end_turn`, and `rt_daemon` closes the exhausted ACP process and warm standby on terminal quota failure.

- Fixed outbound daemon-to-daemon peer links (`rt_peers::PeerLink`) stalling permanently on L1–L3 frames (including `borg remote exec`, `borg remote cp` setup, and peer messages) after receiving 4 MiB (`INITIAL_CREDIT`) from a paired host: `PeerLink` now returns `GrantCredit` on consumed L1–L3 bytes (and honors `Welcome.initial_credit_bytes` and inbound `GrantCredit`).

- Fixed `borg remote cp` (`net_xfer::safe_rel_path`) rejecting POSIX filenames containing colons (such as Arch package epochs `pkg-1:1.9.1.pkg.tar.zst` or timestamps): colons are now rejected only on Windows targets (`safe_rel_path_for_os`) where drive prefixes and NTFS alternate data streams are unsafe.

- Fixed Windows remote/local PowerShell execution (`tool_builtins::shell_argv`) to pass UTF-16LE Base64 `-EncodedCommand` with console-safe UTF-8 setup (preventing silent failures on detached sessions, quotes, newlines, and `$variables`), updated `borg_proc_spawn` on Windows (`borg_sys_win32.c`) to use `CREATE_NO_WINDOW` for piped/null children so headless commands never flash a console window, and added a Linux `ufw` firewall hint in `borg up` / `borg remote status` when `/etc/ufw/ufw.conf` has `ENABLED=yes`.

- Fixed Linux release tarball and `just install` missing `lib/libborg_tls.so` (which caused `error while loading shared libraries: libborg_tls.so` on clean Linux machines outside the build checkout), and added a release-staging `ldd` guard in `scripts/release.sh`.

## 0.27.5 (2026-12-16)

- Added wire-speed, PQC-authenticated file and directory transfer (`borg remote cp`):
  - `borg remote cp [--no-resume] [--quiet] [--json] <src> <dst>` pushes or pulls files and recursive directory trees (`<peer>:<path>`, preserving Windows drive letters like `C:\...`) without OpenSSH or SFTP.
  - Control plane (`PEER_KIND_TRANSFER_REQ`/`RES`, `remote.transfer` RPC) exchanges an ephemeral ML-DSA-65 TLS 1.3 certificate PEM and single-use 256-bit CSPRNG token over the paired Hybrid PQC tunnel; data streams directly over cert-pinned TLS 1.3 (`X25519MLKEM768` + `AES-256-GCM`) in 256 KiB frames preferring LAN Ethernet first with automatic Tailscale fallback (>260 MiB/s), atomic `.borg-part` -> rename writes, and idempotent crash-safe resume-skip.

- Added native SSH-free remote shell execution over Borg's paired Hybrid PQC peer tunnel:
  - `borg remote exec <peer> [--cwd DIR] [--shell auto|powershell|pwsh|cmd|sh|bash] [--timeout SECS] [--json] [--] <cmd...>` executes commands directly on paired peer hosts (Linux, macOS, Windows) with streamed stdout/stderr, preserved exit codes, and zero OpenSSH server or `authorized_keys` setup.
  - Code Mode `borg.exec(cmd, host="<peer>", ...)` and local `remote.exec` async RPC dispatch bidirectionally over live outbound or inbound paired tunnels; `borg up --no-exec` / `--exec` (`[remote] allow_peer_exec`) lets hosts opt out or re-enable live.
  - Fixed Windows local & remote `exec` shell dispatch in `tool_builtins::shell_argv` to run UTF-8 PowerShell (`powershell.exe` / `pwsh.exe`) or `cmd.exe` natively instead of `/bin/sh`.

## 0.27.4 (2026-12-16)

- Fixed backgrounded `runtime_exec` actions losing their description (turning into bare `"python"`): `prov_acp` now preserves `action` for tools declaring it (`runtime_exec`/`python`), `rt_daemon` preserves `action` / prior card summary / first meaningful code line across `background_mcp_cell`, `background_running_cell`, and `step_bg_cells`, and `tui_widgets` strips MCP prefixes when rendering code cells.
- Made running vs. waiting vs. backgrounded states clearly distinct across the TUI: `.Waiting` now uses the cyan-teal `SUBAGENT_WAITING` color (instead of flat gray identical to `ready`), shows live elapsed time during active waits and an accurate waiting tooltip, foreground tool rows distinguish `◇ … · Running` (peach) vs. `◔ … · Waiting` (cyan-teal) vs. `↗ … · Running in background` (blue), action-run headers display `· running` / `· waiting` / `· N in background` instead of showing a `✓` checkmark while background actions are still running, and team roster rows distinguish working (peach), waiting (cyan-teal), and inactive (gray).

- Added native Windows sleep and lid-close prevention (`borg_sleep_inhibit_begin` / `borg_sleep_inhibit_end` in `borg_sys_win32.c` using kernel-scoped `PowerCreateRequest` with `PowerRequestSystemRequired`, `PowerRequestExecutionRequired` for Modern Standby S0ix, and `PowerRequestAwayModeRequired`, plus `SetThreadExecutionState`), added `gnome-session-inhibit` fallback on Linux, extended `keep_awake` to stay active whenever remote access (`borg up`) is enabled as well as during running turns, added `borg up --keep-awake <lid|on|off>` / `--no-keep-awake` (auto-enabling `lid` from `off` on `borg up`), and surfaced live `keep_awake` state plus a Windows AC lid-close `powercfg` tip in `borg up` / `borg remote status`.

- Fixed `borg service install` / `borg up` failing with `schtasks /Create failed: ERROR: Access is denied.` on non-elevated Windows accounts by scoping `<LogonTrigger>` and `<Principal id="Author">` to the current `<UserId>` (`DOMAIN\User` / `whoami.exe`), ordering `<StartBoundary>` before `<Repetition>`, and setting explicit `System32\conhost.exe` + `<WorkingDirectory>`.

## 0.27.3 (2026-12-16)

- Added T3-grade multi-device onboarding and background service commands:
  - `scripts/install.ps1` (Windows PowerShell 5.1+/7+ with SHA-256 verification, `REG_EXPAND_SZ`-safe User `PATH` updates, and `WM_SETTINGCHANGE` broadcast) and `scripts/install.sh` (macOS + Linux x86_64).
  - `borg up` / `borg down`: one-command live remote enable/disable (zero `borgd` restart, `[remote]` persistence, live reachability check, automatic background service install, and QR + `borg connect` output).
  - `borg connect <uri>`: one-command peer linking (or `--tui` remote TUI attach) with live Hybrid PQC handshake verification and 4-stage actionable failure diagnostics.
  - `borg service install|status|restart|uninstall`: cross-platform background daemon management (Linux `systemd --user` + linger, macOS `LaunchAgent`, Windows zero-UAC windowless `conhost.exe --headless` Task Scheduler).
  - `borg remote run <peer> <prompt>` CLI command and automatic direct-listener enablement on `borg pair` / TUI `/pair`.
- Added `host:<peer>` remote session auto-spawning: `list_instances` now includes enrolled peer
  hosts (`peers` with `target: "host:<name>"`) even when a peer has zero open sessions, and
  `followup_task` / `send_message` with `target: "host:<peer>"` (optional `cwd`) durably spawns
  and wakes a fresh session on the target peer host and immediately publishes it back to the
  caller's instance directory.
- Fixed Windows `cmd.exe` / PowerShell / Windows Terminal rejecting `borg` with `TERM is
  dumb/unknown` when `TERM` is unset: `rich_tui_allowed_for_os` now allows an empty `TERM` on
  Windows (where `borg_tty_enter_raw` enables VT processing directly).
- Made direct Tailscale/LAN remote connections work out of the box without a relay or CA file:
  direct `tls://` and peer links now authenticate the host via Borg's inner Hybrid PQC tunnel
  (`SLH-DSA` root digest + `X25519MLKEM768`) over ephemeral TLS 1.3; `net_endpoints` discovers
  Tailscale and non-virtual LAN IPv4 addresses (filtering Docker/VM bridges) and populates real
  `tailscale_hint` + `lan_hint` in `borg-pair://v2` URIs; `rt_peers` performs rapid 3-route
  failover (`tailscale` -> `direct` -> `relay`); `borgd` loads `[remote]` from `agent.toml` on
  startup and supports live `remote.configure` hot-reconfiguration without restarting or dropping
  sessions; and `remote.status` / `borg remote status` surface exact relay and peer errors.
- Fixed Windows TCP/remote networking (`borgd --relay`, `borgd --listen`, `borg --connect`,
  `borg --pair`, `borg remote enroll`, and non-blocking provider TLS sockets): `borg_ipc_set_nonblocking`
  and `borg_fd_close` in `borg_sys_win32.c` now detect Winsock sockets and call `ioctlsocket(FIONBIO)` /
  `closesocket()` instead of calling `SetNamedPipeHandleState` / `CloseHandle` on sockets. Added a
  Win32 Winsock nonblocking unit test and direct-listener/relay smoke checks to desktop packaging.
- Fixed Gemini / Antigravity ACP sessions getting permanently wedged after hitting Antigravity's
  24 MiB (`25,165,824` B) inline media request budget (`mediaresolve: request inline media budget
  exceeded`). `prov_acp` now detects Antigravity's text-streamed `⚠ agent executor error:` before
  `end_turn` as a provider error instead of a completed turn (preventing bogus assistant messages
  and repeated `/goal` retries into a poisoned session), `rt_daemon` automatically resets poisoned
  ACP sessions onto a fresh canonical handoff (and closes them on terminal failure or failed
  `/compact`), and Borg proactively triggers `/compact` between turns once cumulative ACP inline
  media reaches 16 MiB.

## 0.27.2 (2026-12-15)

- `borg update`, `borg status`, `borg doctor`, `borgd status`, and the TUI now detect when the
  running local `borgd` differs from the installed `borg` version instead of silently reconnecting
  to a stale daemon. `borg update` now triggers an immediate idle-safe `daemon.update.handoff`
  restart on healthy daemons and prints explicit manual restart instructions (`pkill -x borgd` /
  `taskkill /IM borgd.exe /F`) when an older or self-update-disabled daemon cannot restart itself.
- Hardened Code Mode worker discovery and added automatic native-tool fallback:
  `default_worker_script` resolves symlinked `borgd` binaries, `bun_script_for` handles Windows
  backslashes, default `python3`/`bun` startup probes standard install locations when the default
  `PATH` binary is missing or exits at startup (e.g., macOS Xcode CLT stubs or `~/.bun/bin`), and
  sessions automatically fall back to direct native tools (`exec`, `read_file`, `list_files`,
  `search_files`, `write_file`, `edit_file`, etc.) when neither Python nor Bun can start.
- Source builds now use Grail 0.8.0. The build scripts select the pinned compiler automatically.

## 0.27.1 (2026-12-14)

- Desktop `computer_use` covers the rest of the `@oai/sky` surface through the same
  `borg-cua-linux` helper: `perform_secondary_action`, `select_text` (AT-SPI text selection and
  caret placement by character offset), clipboard-restoring `paste`, `key_down`/`key_up`,
  `type_characters`, `drag_handle` (press/move/release with optional screenshots) and
  `list_apps`/`launch_app` (desktop entries, detached exec). `borgd --cua-bin PATH` selects the
  helper binary.

- Gemini/ACP reasoning rows now time only the reasoning itself: a thinking block's
  duration ends at its last reasoning chunk instead of when the following answer
  or tool-call card arrives, so the printed seconds no longer include silent time
  spent producing the next action. The expanded actions scrollbox keeps a fixed
  frame height while scrolling (its bottom "↓ more" row is reserved even at the
  tail), and hovering the first action under a run header no longer highlights the
  run header above it.

- `computer_use` can drive the user's real desktop again with `display: "desktop"` through the
  `borg-cua-linux` helper (AT-SPI element tree with observation diffs, screenshots, semantic and
  coordinate input), alongside the isolated private display: element actions target
  `window_id`/`element_id`/`observation_id` from `observe`, consequential targets resolved from
  borgd's own observation cache wait for the human's single-use confirmation token, stale
  observations and password fields fail closed, and subagents stay restricted to their private
  display.

- Terminal images render at the previous version's speed again: Kitty uploads
  carry compressed PNG pixels through a fast libpng encoder (34 ms and ~4× fewer
  bytes than raw RGBA for a large HiDPI screenshot), and `show_image`/`borg.image`
  reuse an already-fitting PNG blob instead of re-encoding it at full resolution
  (avoiding ~1 s per 3024×1964 screenshot).

- OpenCode Go/Zen model reasoning ladders are now read from the catalog's
  `capabilities.reasoning.effort` field, with DeepSeek fallbacks matching the
  provider (DeepSeek V4.1 Flash: `low`/`high`/`max`; DeepSeek V4 Pro:
  `high`/`max`). Unsupported levels such as `xhigh` are no longer offered in
  `/effort` or the settings screen and are clamped to the nearest supported
  level (`xhigh` → `max`) in the session footer and daemon settings.

## 0.27.0 (2026-12-14)

- Ordered ACP `say` and parallel `send_user_message` updates before the tool
  calls they introduce: `borgd` now reserves a pre-tool `block_id` (and caps
  `created_ms`) when opening ACP tool cards so `runtime_exec(say=...)` and
  parallel `send_user_message` blocks commit ahead of their tool call, and the
  TUI inserts blocks in canonical `block_id` order live (matching `borg_client`
  and `@borg/client`).
- Built on Grail `0.7.0` (first pre-1.0 stabilization release): migrated Borg's
  runtime, providers, tools, client library, and desktop cross-builds to Grail
  `0.7.0` (`&str` JSON/env APIs, linear socket handles, `<no_block>` mutex
  checkout in the LSP worker, `from_exposed` pointer helpers, and platform
  `borg_ipc_set_nonblocking`).
- Centralized HTTP MCP OAuth gateway: `borgd` now connects remote Streamable
  HTTP MCP servers (`[mcp.<name>]` / `[mcp.servers.<name>]` / `.borg/mcp.json`
  with `url`, optional `headers`, `bearer_token_env`, and `oauth = true` or
  `[mcp.<name>.oauth]`), supporting JSON and `text/event-stream` SSE responses,
  `Mcp-Session-Id` persistence, automatic re-initialization on expired sessions,
  and cancellable calls. OAuth 2.1 + PKCE sign-in (`mcp.auth.start/poll/code/cancel/logout`
  RPCs and `/mcp login|code|cancel|logout|reload` in the TUI) supports RFC 9728
  Protected Resource Metadata, RFC 8414/OIDC discovery, RFC 7591 Dynamic Client
  Registration, and automatic token refresh with `0600` locked credential
  storage in `~/.borg/mcp-oauth.json` bound to each server's canonical URL —
  keeping OAuth tokens out of `agent.toml` and ACP provider subprocesses while
  exposing remote MCP tools across native turns, Code Mode, and ACP.
- Restart-cancelled background work notes: `borgd` now persists active
  background jobs (`sh-N`, `py-N`, `js-N`) and undelivered `<background-updates>`
  in `session-prefs`. After a daemon restart (self-update, shutdown, or crash),
  sessions that had running background jobs emit a warning notice and deliver a
  structured `[restart]` `<background-updates>` note on the next HTTP or ACP
  turn naming every terminated job ID and summary once (idempotent across
  repeated restarts) so the agent never assumes terminated work succeeded.
- Portable ACP/provider handoffs now use budgeted head+tail history selection
  scaled to the target model's context window (capped at 168 KiB): the user's
  new prompt is never shortened, the original request or latest compaction
  summary is anchored at the head (with properly closed `<conversation-summary>`
  tags), active `/goal` and `/plan` state travel in `<borg-state>`, recent turns
  and tool error outcomes fill the remaining budget newest-first, and any
  skipped middle span reports exact message and tool-call counts.
- Usage-limit auto-resume (`[models] usage_limit_auto_resume = true`, default on,
  `BORG_USAGE_LIMIT_AUTO_RESUME` override): when a turn exhausts its account usage
  limit and all account/model fallbacks with a known reset time within 24 hours
  (Anthropic unified reset headers, `Retry-After`, or OpenAI/Codex `resets_in_seconds`
  / `resets_at`), `borgd` persists a durable auto-resume timer in `session-prefs`,
  automatically resumes the turn once the quota window resets (including across
  daemon restarts), and reactivates any `/goal` that was blocked by the limit.
  Sending a message, cancelling, archiving, switching routes, or clearing the goal
  disarms the timer.
- Image blocks are now relabeled from their actual magic bytes (PNG, JPEG, GIF,
  WebP) before every Anthropic, OpenAI Responses/Chat, and ACP send (including
  replayed history and tool-result images), and decodable non-wire formats such
  as BMP/TIFF/ICO are always transcoded to JPEG/PNG instead of being sent under
  a mismatched `image/png` media type.
- Background compaction is now enabled by default (`[compaction] background = true`,
  `background_threshold_percent = 65`, overridable via `BORG_BACKGROUND_COMPACTION`):
  once an active native HTTP turn (Claude, Codex/OpenAI, OpenCode, custom providers)
  crosses 65% of its compaction limit with a meaningful pair-safe cut, `borgd`
  prepares a compaction checkpoint asynchronously on the cached prefix while the
  turn keeps working. When context later reaches the compaction limit or `/compact`
  runs, a ready checkpoint swaps in instantaneously while preserving every post-cut
  message verbatim, and an in-flight background prepare is promoted into `Phase::Compact`
  instead of starting over. OpenAI API-key `/v1/responses/compact` also runs
  non-blockingly on `http_pool` in both background and foreground compaction.
- `borg __agent-mcp` now multiplexes stdin and in-flight `agent_mcp.call`
  sockets non-blockingly and handles `notifications/cancelled` immediately by
  closing the cancelled RPC socket (so `borgd` drops the wait and frees its
  worker), preventing a single timed-out or long-running MCP tool call from
  wedging subsequent `runtime_exec` or `send_user_message` calls. Foreground
  `wait_agent`, `await_watchers`, and blocking `exec` waits under ACP sessions
  also cap each wait window at 150 s so they return cleanly before Antigravity's
  180 s MCP tool-call deadline.

## 0.26.2 (2026-12-14)

- `borg __agent-mcp` no longer cuts off long-running `runtime_exec`,
  `wait_agent`, and `await_watchers` calls at 120 seconds with
  `borgd did not answer agent_mcp.call`; its RPC wait timeout now tracks the
  call's `timeout_ms` up to `borgd`'s 30-minute ceiling (with 30 s headroom).
- Switching an active HTTP turn (Claude, Codex, etc.) mid-turn to Gemini/ACP
  and steering or continuing after tools/compaction now hands the turn off to
  a fresh ACP session with canonical history replay instead of routing `gemini`
  into the HTTP stream builder (`provider 'gemini' is not available on this
  borgd`) and falling back to another model. In-flight route errors after a
  mid-turn model switch continue on the newly chosen route, stale ACP processes
  are closed when moving off ACP so returning to Gemini replays intervening
  HTTP turns, and `[models] fallback` now supports falling over onto ACP routes
  like `gemini-4-neon`.
- Claude sessions no longer fail with "`compaction` blocks require a `compact_20260112`
  strategy" after a server-side compaction: requests that don't enable the strategy
  replay the summary as text instead of a native compaction block.

- `wait_agent` waits for new events again. Before, it returned at once
  whenever any subagent had finished since the parent's last `wait_agent`,
  even when that result had already reached the parent as a team message.
  A turn the parent interrupted itself, or a child left at an approval
  prompt, had the same effect. A parent with many finished children could
  never block. Each answer also repeated every child's old final message.
  Now a wait returns only what changed since the parent last heard from its
  children: new results in full, a line per running child, and a count of
  the rest.
- `await_watchers` inside `runtime_exec` returns `input_pending` when a
  subagent's report, a team message or a user message arrives for the
  waiting session. A parent blocked on a background job now hears from a
  finished child at once, instead of when the job ends or times out.
- TUI: the latest actions run of a live turn stays open after a plan, goal or
  message splits the turn. Before, the new bottom run opened only if a frame
  caught one of its calls running, so fast calls, or a burst replayed after
  switching back from a subagent, left it folded while the older run stayed
  open. Collapsing it by hand still sticks.
- TUI: the `/goal` pill no longer drops off a subagent's status row or
  disappears after snapshot hydration. Its status-row priority now outlasts
  the informational pills (`model`, `effort`, `access`, `fast`, `director`)
  alongside the agents pill, `hydrate_cached_blocks` preserves an open goal
  when the goal notice lies above the 60-block initial tail window, and
  `SnapshotApplied` re-syncs `goal.get`.
- TUI: the agents pill (the team menu) no longer drops off the status row
  while viewing a subagent. A subagent's row also carries `to <name>` and the
  back button, so on a narrow terminal, or once the status read `running 12m`,
  the pill was the first thing cut and the team menu was unreachable by mouse.
  It now outlasts the effort, access and model pills.

## 0.26.1 (2026-12-13)

- Fixed `borgd.exe` startup on Windows (`STATUS_ENTRYPOINT_NOT_FOUND` /
  `0xC0000139`): gated the POSIX `getrlimit`/`setrlimit` imports and
  `raise_soft_limit` helper in `borgd_main.grl` to non-Windows targets so the
  Windows PE import table no longer references absent `c.dll` symbols. This
  release publishes the 0.26 minor changes (macOS Intel tool/storage fixes,
  SQLite WAL / cold-boot / subagent-switching speedups, and `/resume` subagent
  filtering) across Linux, macOS, and Windows.

## 0.26.0 (2026-12-13)

- Switching to subagent threads from the subagent menu is much faster (12x-42x
  faster team-roster loading, 5x-9x faster daemon snapshot streaming, and up to
  16x faster warm thread switching): `team_roster_json` and `settings_json` no
  longer replay every team member's context journal, `subscribe()` rewrites
  single-segment journaled block frames into snapshot chunks in place over
  2 MiB local IPC buffers and flushes immediately, `SubagentTreeDelta` snapshots
  batch up to 32 agents per frame, in-team switches use compact session-scoped
  `settings.get` without redundant `team.roster` RPCs, and the TUI skips
  re-hydrating from `client.db` when an in-memory cached thread is already at
  the latest sequence.

- Fixed tool execution and durable storage on Intel macOS (`macos-x86_64`):
  - `BORG_SPAWN_PDEATHSIG` is now gated to Linux and Windows (`ffi_sys::pdeathsig_flag()`)
    so child tool workers, `exec`, MCP servers, and ACP processes no longer fail with
    `-ENOTSUP` on macOS, and desktop packaging now runs an end-to-end tool-execution
    (`exec` + `runtime_exec`) and durable-storage smoke test.
  - Redirected Grail's macOS `_stat`/`_lstat` calls through `borg_libc_darwin.c`
    so Intel macOS uses the 64-bit-inode `struct stat` (`$INODE64`) layout instead of
    reading legacy 32-bit `st_ino` bits as `st_mode` (which made `fs::create_dir_all`
    fail with `ENOTDIR` inside `DurableStore::open`).
  - Reserved `"Disk full"` warnings strictly for actual out-of-space errors
    (`ENOSPC` / `EDQUOT` / `SQLITE_FULL` / `BORG_ERR_DISK_FULL`) and surfaced the
    exact underlying OS/SQLite error in notices, agent prompts, stderr startup logs,
    and `daemon.status` (`storage_degraded`, `disk_full`, `storage_error`) whenever
    storage degrades for any other reason.
- `borg.image` and `show_image` accept a blob id as a path, such as the
  `png_blob` that `computer_use` returns, so private-display screenshots can be
  inspected and shown without saving a file first.

- Cold `borgd` startup is much faster (~20x faster on large histories with
  hundreds of subagents): historical subagent turn states are inferred lazily
  from the journal tail on demand instead of decoding every subagent's full
  block history at boot, stdio MCP servers start on first non-ACP turn or
  `mcp.status` instead of blocking daemon boot, and `borgd` opens its local
  socket before incrementally resuming interrupted sessions on the event loop.

- `/resume` and `borg resume` no longer show or resume into subagent
  sessions. The resume picker requests only top-level sessions from `borgd`
  (shrinking the payload ~9x), prunes legacy cached subagents without
  flashing them on open, defers `borg resume` until the top-level list
  arrives, and refuses direct `/resume <uuid>` or `borg resume <uuid>`
  targets that belong to a subagent (while team-drawer inspection remains
  unchanged). Cached-block prompt extraction also skips validating
  non-prompt blocks when hydrating large sessions.

- `borgd` startup, streaming, and multi-session CPU usage are substantially
  faster: `block_append` mutates in place instead of recopying the entire
  message on every token, `drain_outq` drains in linear time, `find_session`
  uses an O(1) hash table, idle sessions defer static-prefix and context-DB
  hydration out of cold boot, `Daemon::step` avoids repeated full-session
  scans and throttles idle cache-warming checks, and `SessionSummary`
  broadcasts omit subagent sessions.

- Client cache streaming and command submission no longer block the UI on
  per-token SQLite rewrites or outbox fsyncs: `borg_client` now coalesces
  streaming text deltas in memory until commit/read/flush, drops
  `PRAGMA synchronous=FULL` from outbox writes (keeping WAL
  `synchronous=NORMAL`), and raises `client.db` page cache, mmap, and
  autocheckpoint thresholds.

- `borgd` storage no longer stalls the event loop on per-operation fsyncs
  or full-table context scans on boot: WAL commits stay at
  `synchronous=NORMAL`, checkpoints run every 30 s / 32 MiB instead of
  every 2 s, Linux directories set `FS_NOCOW_FL` where supported, a partial
  index accelerates metadata/team/goal/compaction queries, block restore
  filters by event kind, and `context/journal.db` skips spawning an unused
  FTS indexer thread.

- The terminal UI no longer freezes for seconds at a time while the disk is
  busy or after borgd restarts. Drafts and prompt history are saved on a
  background thread again instead of syncing to disk between keystrokes, and
  each TUI follows only the sessions it shows. Before, every session ever
  opened stayed subscribed, so each TUI re-downloaded and rewrote all of them
  after a daemon restart and stored every running agent's output.

- Quitting the terminal UI no longer waits up to two seconds on a busy
  disk: closing the client cache skips its checkpoint, which the next writer
  makes anyway.

- Pooled provider connections no longer make an extra, uncached DNS lookup.
  Each new connection resolved the host directly and then again through the
  pool's DNS cache, so the cache saved nothing.

- The bundled `native` and `unreal` extensions load again. Their manifests
  still declared `[api.commands]` entries after Borg stopped accepting them,
  so both packages were rejected. The native lane is the `ext__native__run`
  tool; its skills no longer mention a `/ext:native:run` command.

- Images returned by MCP tools now reach the model. Borg removed image
  blocks from MCP results and then dropped them; they are now attached like
  `show_image` pictures, scaled to the same limits, for direct tool calls and
  for `borg.mcp` in Code Mode.

- Claude sessions no longer fail with "Input tag 'compaction' … does not match"
  on the request after a server-side compaction: the compaction beta is now sent
  whenever the history replays a compaction block.

- Local, CI and release builds all use the Grail commit pinned in
  `borg/.grail-toolchain`, now Grail 0.6.0 plus 256 commits (66ed5092).
  Local builds previously used whatever `../grail` was at.
  `tools/grail-pin-check.sh` checks a pin bump against every build path.

- The daemon no longer runs out of file descriptors after many sessions.
  Each session kept its idle Python and Bun workers, three pipes apiece,
  until the daemon exited; after a few hundred sessions every command failed
  with "errno 24". A worker idle for 30 minutes now stops, and the next
  `runtime_exec` restarts it with `namespace_reset: true`. borgd also raises
  its open-file soft limit to the hard limit at startup.

- When a subagent switches models through `[models] fallback`, its parent
  now receives a team message naming the old and new models. Previously only
  the subagent was told.

- Borg shows a wait notice after a minute without visible provider output.
  After five minutes without model output, Borg retries the unfinished step
  once on the same route. Tool arguments count as progress; keepalives don't.
  Explicit `persistent` reasoning gets the notice without the automatic retry.

## 0.25.14 (2026-12-12)

- Borg now builds with Grail 0.5.1, including its native macOS linker and
  desktop file metadata fixes.

- Releases now require verified native CLI and daemon packages for Intel and
  Apple silicon Macs and x64 and ARM64 Windows before becoming Latest. The
  single-file launcher installs the matching runtime on first use, without
  a container. Restart legacy sessions after upgrading.

- Click a visible image in the terminal transcript to open the original in
  your default viewer. Dragging still selects text.

- Scouts inherit the parent's provider, model, reasoning effort and speed.
  A different configured route now stops before launch and shows how to
  [confirm that exact route or keep the parent](docs/scout.md#route-confirmation).

- A leading `y` now types into an empty prompt even with transcript text
  selected. Use Ctrl+C or Ctrl+Shift+C to copy the selection.

- Workspace diagnostics now stop looking for files when the shared 90-second
  budget expires and report partial results even if no files were scanned.

- On Linux, dictation tries the installed CPU runtime first when Vulkan GPU
  load stays at 90% or higher, without replacing the warm GPU server.
  `scripts/borg-transcribe FILE.wav` transcribes 16 kHz mono PCM16 audio
  without opening the microphone.

- The launch screen now shows both menu shortcuts (`tab` and `?`) without
  clipping the hint in terminals as narrow as 32 columns.

- Long tool runs now compact completed work instead of repeatedly rewriting
  the previous summary, even after an interrupted tool call. Oversized
  histories use a bounded summary request, and OpenAI context overflows
  trigger recovery instead of repeated retries.

## 0.25.13 (2026-12-12)

- **Platform availability:** This release is Linux x86-64 only. Mac and Windows
  users seeing a missing archive in `borg update` can [target the last native
  release](https://github.com/borg-ml/agent#updating-a-release-installation)
  (v0.24.3) without replacing their installation with a Linux binary.

- `borgd` starts faster with large session archives by loading conversation
  history when a session needs it, rather than replaying every chat at startup.

- An Esc sent for an earlier turn no longer stops the new turn when a
  terminal reconnects.

- Stopping a turn pauses its active `/goal` until you resume it. Esc still
  sends pending input without pausing the goal. After a restart, Borg keeps
  stopped goals paused and continues active goals interrupted between turns.

- **Choose model** is clickable on the first terminal frame, even while
  borgd is starting. Pick from built-ins and the local cached catalog or use
  `/model NAME`. Borg keeps the selection through connection and applies it
  before the first prompt. Live model lists no longer reset the highlighted row.

- `just install` now lets borgd switch binaries when idle instead of
  disconnecting clients and interrupting running turns. Use `borgd handoff`
  only if you intend to force a restart.

## 0.25.12 (2026-12-12)

- A message you send while the agent is compacting its context (or that has to
  wait for the current step) shows once, in Pending Input, instead of also
  appearing as an already-sent message above it. It moves into the
  conversation when the agent receives it.

- With a ChatGPT/Codex subscription, the model picker and effort levels come
  from your account's live Codex model list instead of a list built into Borg.
  New OpenAI models and reasoning levels (such as `persistent`) show up without
  a Borg update, older models your account still offers (such as GPT-6.2 Astra
  and GPT-6.1 Sol) can be picked again, and each model offers only the levels
  it supports (GPT-6 Luna no longer lists `ultra`). The built-in list is still
  used until the first refresh, if the list cannot be fetched, and when you
  are signed in with an API key.

- GPT-6.3 Astra's new **persistent** reasoning level is available. Choose
  `persistent` like any effort: the model works to a 24-hour deadline that
  renews every 12 hours and keeps improving and verifying its work instead of
  running at a fixed effort. It works on the ChatGPT/Codex subscription and
  with an OpenAI API key. Switching effort mid-conversation on the subscription
  no longer sends a redundant effort update when the earlier turns ran at
  `ultra`.

- Terminals stay responsive when the local daemon stops answering. They retry
  incomplete connections and keep unsent prompts, pastes and images editable
  until you press Enter after reconnecting.

- A slow language-server scan in one session no longer leaves every terminal
  on `starting`. Other sessions can send prompts and load the model picker
  while diagnostics run.

- Everything an agent writes for you mid-turn reaches you word for word, on
  every provider. Claude's API often returns the text a model writes before a
  tool call only as a short server-written summary, and no request option
  returns the original. Agents are now told to send replies, answers,
  progress updates and questions with `send_user_message` or the `say` field of
  `runtime_exec` (now offered on every provider, not only Claude), keeping
  plain text for a turn's final message; the "Progress update due" reminder
  asks for the same. When a summary still stands in for an agent's text, the
  agent is told what you saw and asked to resend anything you need word for
  word. A `say` or `send_user_message` that repeats the message right above it
  shows once, and both now count as progress updates.
- What Claude writes to you before a tool call always shows as a full message.
  Claude's server returns some of these replies only as a rewritten note inside
  a signed thinking block, and the transcript showed that note as a collapsed,
  dimmed "Reasoned" row inside the actions group (in recent sessions, about one
  signed block in eight). borgd now recognises these blocks by their signature
  and shows the note in full as a Borg message, in order between the actions
  and with any real reasoning kept as its own Reasoned row. It also counts as a
  progress update. Claude still gets the block back unchanged. The server keeps
  the original wording only in encrypted form, so these replies read as its
  rewrite; `say` still delivers text word for word.
- `wait_agent` blocks again after a finished subagent is given a follow-up task.
  It used to return at once on every call until that subagent finished again.
- The model picker and settings offer `gpt-6.3-astra` (Astra 6.3) in place of
  `gpt-6.2-astra`.
- Sessions with many screenshots respond quickly again. Every model request
  re-uploads every image in the context, and screenshot PNGs of 2–4 MB each
  made long sessions upload over 100 MB per step and wait minutes for a first
  token. Requests now send each image once converted to a JPEG within Claude's
  1568 px / 1.15 MP input (a PNG for translucent images), typically 5–10×
  smaller, and send the same bytes every time so the prompt cache still hits.
  The transcript keeps the full-resolution original.
- `borg remote status` says remote access is off when borgd runs without
  `--relay` or `--listen`, instead of listing paired devices that cannot
  connect.
- Agents can find the sessions you have open: `list_instances` takes
  `attached: true` to list only sessions open in a window, its `query` also
  matches session titles and working directories, and a conversation that
  spawned subagents is listed under its title instead of `/root`.

## 0.25.11 (2026-12-11)

- Gemini (Antigravity) compaction shows again. Antigravity compacts without
  any ACP notification, so borgd sends it `/compact` before a prompt once the
  context passes 45% of the window (start and end cards, then the prompt), and
  shows a sharp drop in its reported context as a compaction. ACP agents that
  report their own compactions still own them.
- `keep_awake` works: while a turn runs, borgd holds a sleep inhibitor
  (`systemd-inhibit`, or `caffeinate` on macOS); `lid` also blocks lid-close
  suspend.
- A 401 on a Claude or ChatGPT subscription refreshes the login once and
  retries the step instead of failing the turn.
- Settings that never did anything are gone: the Helper models section
  (`commit_model`, `title_model`, `thread_titles`), colour overrides,
  `wrap_action_rows`, `[shell]`, `[git]`, `watcher_yield`, the `[remote]` and
  capture hotkey writes, `[approvals]` reviewer model, `dictation.language`,
  the `auto_resume_usage_limits` and `resume_paused_goal_on_message`
  capabilities, and extension `[api]` keybindings, aliases, transforms, hooks
  and commands.
- borgd puts project guidance in the system prompt again: `AGENTS.md` and
  `CLAUDE.md` from `~/.borg` and from the git root down to the session's
  directory (a `CLAUDE.md` that repeats its `AGENTS.md` is skipped), the skill
  catalog, and `[prompt] append`. None of these reached the model before.
- Code Mode no longer offers `borg.harness`, which had no tool behind it.
- API keys live only as named logins: the single pre-login key slots
  (`anthropic_api_key`, `opencode_go_api_key`, ...) are no longer read; a lane
  with no selected login spends its `default` key.
- Background updates follow `[updates]` in agent.toml: every
  `check_interval_hours` (24 by default), off with `auto_install = false`.
  `borgd --no-auto-update` and `BORG_NO_AUTO_UPDATE` are gone.
- One config file: borgd and `borg capture` read only
  `~/.config/borg/v2/agent.toml`. borgd no longer layers the Borg v1
  `editor.toml` underneath it or accepts `config.toml`, and capture reads its
  `[capture]` table there, so the Settings capture options now take effect and
  show their saved values. Extension manifests lose `[api.editor]`.
- `borg migrate` and the Settings "Import" entry are gone: Borg no longer
  imports Borg v1 sessions.
- Borg switches between your subscription logins of one provider again, as
  the Settings strategy says: before each turn by soonest reset or most
  headroom, and mid-turn when a login's limit is spent (before the
  `[models] fallback` chain). The spent login sits out until its reset.
- `[capabilities] claude_refusal_fallback = true` works again: a Claude model
  that refuses a request answers it with claude-opus-4-8, labelled in the
  transcript. With it off, a refusal now says Claude declined (and how to turn
  the fallback on) instead of ending the turn silently.
- Plans from Codex models show their item text again: `update_plan` accepts
  the item text as `step` (the Codex convention) as well as `content`, and
  rejects items with no text instead of drawing empty rows.

## 0.25.10 (2026-12-11)

- A goal card moves to the end of the transcript when its status or objective
  changes, so a completed goal shows crossed out where it finished.
- `show_image` also gives the model a downscaled copy of each image it shows
  you, and `borg.image()` in Code Mode shows the image to you by default in a
  top-level session (pass `show=False` to keep it private; subagents keep it
  private unless asked).
- The `borg capture` session menu always ends with "New session" in the
  default session's workspace; scroll up once from the default to send the
  capture to a fresh session, which opens in a terminal.
- A spent Claude subscription limit (for example the weekly Fable allowance)
  now fails the turn at once, or moves to a `[models] fallback` route, with
  when the limit resets. Borg used to retry it six times a minute apart.
- `just install` / `just cli` restart a running borgd on the binary they just
  installed instead of waiting until it is idle; `borgd handoff` does the same
  by hand. Running turns are interrupted.
- Images interrupted by a reconnect are requested again instead of staying
  blank, and Kitty-protocol terminals get raw pixels instead of a re-encoded
  PNG, which drew each large screenshot about 180 ms slower.
- Images no longer stop loading in a long-open Borg window: borgd now refills
  each connection's send window as the client consumes data, instead of
  stalling a lane for good after 1 GiB.
- Borg updates itself: the local daemon checks for a newer release a minute
  after it starts and every 6 hours, installs it like `borg update`, and
  restarts on it when idle. Turn it off with `borgd --no-auto-update` or
  `BORG_NO_AUTO_UPDATE=1`.

## 0.25.9 (2026-12-11)

- Gemini/ACP agents own their context: Borg no longer sends `/compact` at 45% of
  the window or infers compactions from usage drops. It advertises ACP's
  `session.compaction` capability and shows the agent's own compaction events;
  `/compact` runs only when you ask and the agent offers it.
- The context meter for ACP agents uses the window size the agent reports.
- The system prompt no longer tells Claude that text before a tool call is
  hidden, which made it repeat each progress update.

## 0.25.8 (2026-12-11)

- Dictation now recovers from GPU resets and unresponsive Parakeet servers by
  restarting the server and retrying the same recording. If GPU transcription
  still fails, Borg falls back to CPU transcription.
- Failed recordings no longer block new ones, and transcription errors now
  show the server’s error message when available.
- The welcome screen status reads Ready instead of Waiting when other sessions
  have active watchers.
- Gemini/ACP compaction no longer reports the compaction request's size as the
  compacted size, or a second “Compacted context” card once the agent resumes.
- Clicking the billing badge (for example “Claude sub”) opens that provider's
  settings page.
- “Ran Python” actions stay collapsed when their output happens to start with
  `--- `; only real diffs preview inline.
- A subagent's view opens with its assignment as a message card labelled with
  the agent that spawned it (director or parent agent), instead of hiding it
  in the first actions group.

## 0.25.7 (2026-12-10)

- Kept the TUI status bar on Running when the focused agent is working, even if an old wait card remains in its transcript.
- Backgrounded Borg-managed shell and Code Mode work when a user redirects the agent, so the work can finish without holding up the new message.
- Rendered empty plan updates as “Plan cleared” instead of raw JSON.

## 0.25.6 (2026-12-10)

- Limited the status bar to Starting, Ready, Running, Waiting, and Stopping; restart interruptions are noted in the transcript.

- Removed the fixed 16-subagent limit per team.
- Preserved saved model history when the static prompt prefix changes across a restart.

- Restored `borg update`, `borg update --check`, and `borg update --force` for verified GitHub release installs and local daemon handoff.

- Fixed image attachments appearing blank in Ghostty and other Kitty-graphics terminals: the message background no longer covers the image.
- Kept the spinner moving while a subagent works even if the parent session is idle.

## 0.25.5 (2026-12-10)

- Removed the duplicate Plan progress badge above the TUI composer. The Plan card and footer to-dos shortcut are unchanged.
- Fixed duplicate transcript messages when sending or steering with a text-only prompt, and restored attached image previews inside the sender's message card.
- Standardized TUI labels on “Watchers.”

- Ported the shared `libborg_client` protocol v2 client engine (`native/borg_client/borg_client.c`) to native Grail (`borg/src/client/{borg_client,client_capnp,client_sqlite}.grl`) compiled via Grail's `--staticlib --release` C-ABI library export, preserving exact `borg_client.h` ABI across C11, C++17 JSI, TypeScript FFI, Python ctypes, and Grail TUI consumers.
- Ported the v1-to-v2 session migration tool (`tools/migrate_v1_to_v2.py`) to native Grail (`borg migrate` / `borg/src/runtime/rt_migrate.grl`).
- Made subagent goals, models, effort levels, and speed/priority tiers changeable from the subagent view composer/pills/pickers, slash commands (including `@<agent>` targeting), director agent, and peer agents without overwriting global defaults.
- Surfaced Gemini/ACP and provider context compaction start and end clearly with a pulsing live compaction card, `"compacting"` status bar indicator, proactive ACP `/compact` trigger, and mid-turn upstream usage-drop detection.

## 0.25.4 (2026-12-09)

- Fixed phantom old user messages jumping to the bottom of the transcript on
  daemon reconnect/snapshot hydration: `upsert_item` now matches truncated
  prompts (>= 1,000 B) FIFO, and `hydrate_cached_blocks` checks both visible
  items and `older_blocks` with an in-flight/temporal guard so stale optimistic
  items are never appended below newer messages.
- Fixed completed/cleared Goal elapsed timestamps: `goal_json` now exposes
  `created_ms` decoded from the UUIDv7 `goal_id`, `upsert_item` and `goal.get`
  preserve the original start time and compute the frozen completion runtime,
  and completed goals no longer live-tick after completion.
- Persisted composer image and collapsed-paste attachments (PNG bytes, markers,
  and counters) atomically in per-session drafts (`save_draft_bundle` /
  `load_draft_bundle`), flushing immediately when an image or paste is attached
  so drafts survive GPU resets, crashes, restarts, session/subagent switches,
  double-`Ctrl+C`, and `Up`/`Down` prompt history navigation.
- Fixed Antigravity ACP `call_mcp_tool` / `MCP Tool runtime_exec` enrichment so
  generic wrapper names and `{}` stub inputs no longer block or clobber action
  summaries and code previews.
- Aligned all subagent UI accents (`SUBAGENT_PURPLE`, `Sent message`, subagents
  pill & menu, director badge, and focused subagent composer) to the `Listed
  peers` violet (`RGB(167, 139, 250)`).
- Restored `legacy-agent` push delivery for `send_message`: defaults to `steer`
  delivery, pushes into active turns on both native providers and Antigravity
  ACP (via JSON-safe `incoming_messages` on MCP tool results and post-prompt
  follow-ups without cancelling running tools), and labels cross-workspace
  senders with their `participant:<uuid>` address.
- Restored the default full-screen action inspector on click (`tool_click_inline
  = false`) with `Output` above `Source` for Code Mode (`runtime_exec`/Python),
  `← Back to thread` / `Esc` return preserving scroll position, and live stdout
  streaming from Python/Bun Code Mode workers (`"output"` frames + nested
  `borg.exec` chunks).
- Updated collapsed/streaming reasoning headlines (`thought_headline`) to track
  the latest bold title or latest paragraph/sentence (with 6-word live stability
  guard) instead of freezing on the first line.
- Fixed `Shift` and `Caps Lock` input in the TUI composer by enabling Kitty
  keyboard flag 16 (`\x1b[>31u`, `REPORT_ASSOCIATED_TEXT`) and honoring
  associated text with Shift/CapsLock XOR fallback while preserving control
  shortcuts.
- Restored the `legacy-agent` Pending Input strip above the status bar (for
  both native queued prompts and Gemini ACP steers), backed by deferred
  transcript admission, `pending.list` / `pending.recall` RPCs (`↑` recall),
  clickable collapse/expand header, and immediate Gemini ACP steer delivery
  (cancelling passive waits/schedules and injecting pending steers + images
  into MCP tool results without duplicate image blocks).
- Fixed duplicate Kitty image placements clobbering earlier slots (`p=1` ->
  unique per-slot `p=` IDs), dropped redundant standalone `background_done`
  notices (folding historical ones into actions), cleared stuck `◌ responding`
  indicators during waiting/tool states, improved bare `Ran Python` fallback
  summaries (`summarize_codemode_code`), removed noisy tool-name lists from
  both collapsed and expanded actions group headers, darkened user & Borg chat
  message boxes (`MESSAGE_BG` / `MESSAGE_HOVER_BG`), and added periodic
  `progress_update_due` nudges so Gemini keeps users updated more reliably.
- Fixed `FullAccess` sessions being hit with approval prompts after a reboot or
  on ACP permission requests: crash recovery now settles orphaned inflight
  effects cleanly under `FullAccess`, and ACP `.Permission` auto-approves in
  `FullAccess`.
- Restored subagent status (`completed`/`failed`/`interrupted`) across daemon
  restarts/reboots (with journal fallback for pre-existing sessions),
  automatically resumed mid-turn subagents and active `/goal` sessions
  interrupted by a reboot, and fixed `borg.wait_agent(timeout_ms=...)` inside
  Code Mode to block non-blockingly via `CellWait` instead of returning at once.
- Restored `/goal` automatic continuation loop (with `<!-- GOAL_COMPLETE -->` /
  `<!-- GOAL_CANCELLED -->` handling, 3-idle-turn auto-block, token budget
  checks, pause-aware frozen elapsed timers, and launch-screen `/goal`), live
  structured Plan cards (`update_plan` / `plan.add` / `ControlPlan`, removed
  step counts, `⊘ blocked ·` / `◇ awaiting review ·` glyphs), the rich
  orange-bordered `" Plan "` hover popover with click-to-expand on the
  `N to-dos` pill, and `/resume` filtering out subagent sessions.

## 0.25.3 (2026-12-09)

- Fixed Code Mode image inspection (`borg.image`), worker isolation, and
  background execution:
  - `borg.image` now keeps inspected PNG bytes on the host and attaches them as
    real model image blocks (across native Anthropic/OpenAI providers AND via
    native MCP `image` content blocks on Gemini/Antigravity ACP) instead of
    dumping raw base64 text into tool output.
  - Each session now owns its own persistent Python and Bun Code Mode workers so
    concurrent sessions and subagents cannot share or overwrite each other's
    globals or imported modules.
  - Nested `borg.exec` and `await_watchers` now run non-blockingly on the daemon
    event loop: long commands move to the background (`sh-N`) instead of being
    silently killed at 120s, `await_watchers` / `list_watchers` / `stop_watcher`
    track running jobs, and backgrounded-cell notes name the triggering UI action.

- Fixed `say` and `send_user_message` mid-turn text rendering as orange `@ You`
  rows folded into the actions box: they now commit and replay as normal
  assistant Markdown messages (including model/effort/tier header metadata).

- Fixed subagent messages leaking into or waking the main thread: cancelling a
  subagent directly from the UI (`TURN_STATE_CANCELLED` when the parent is not
  waiting in `wait_agent`) or finishing a direct human conversation inside a
  subagent thread (`turn.user_direct`) no longer wakes the parent or injects
  `team_message` blocks into the main thread; also refuse invalid short model
  aliases (e.g., `opus`/`sonnet`) on `spawn_agent` with the valid full model IDs.

- Fixed TUI showing `○ ready` while turns were actively running: reconciled
  `TurnStateChanged` for unfocused sessions into `saved_threads` / `sessions` /
  `team`, reconciled state on thread focus switches, and promoted out of
  terminal states (`TURN_COMPLETED`/`TURN_FAILED`/`TURN_CANCELLED`) on
  authoritative `SessionSummary`, `settings.get`, and newer-turn commits.

- Fixed action rows and collapsed run headers showing `Ran Python` or
  `Ran  MCP Tool runtime_exec` instead of what is actually being done: ACP
  `MCP Tool runtime_exec` cards are now enriched directly with `action` and
  `code` from `agent_mcp.call`, descriptive `runtime_exec` action summaries are
  conjugated and shown directly as the operation label and run summary, and
  `borg.exec(...)` wrappers surface the shell command.

- Restored single-click-to-copy raw markdown on User/Assistant/Error/Notice
  messages (while keeping drag-select, double-click word copy, and triple-click
  row copy intact).

- Fixed cancelling a running turn with pending or queued user messages losing
  those messages: matching Codex CLI, user cancellation (`Esc` / `CancelTurn`)
  now interrupts the running turn and immediately submits all pending human
  messages (merged in order) as a fresh turn, durably recording them in
  conversation history so user input is never dropped. Also prevented pending
  human steers from being lost on compaction or turn failure, while keeping
  `interrupt_agent` hard-stopping subagents without auto-starting their queue.

- Fixed the status bar subagent count including inactive agents: `agents_seg`
  now displays only active (`running + waiting`) subagents when work is in
  flight, and `complete_turn` transitions subagent phase before broadcasting
  `SubagentTreeDelta` so completed subagents settle to inactive immediately.

- Completed `waiting` state parity with the legacy agent across daemon and TUI:
  sessions and subagents blocked in `wait_agent` / `await_watchers` /
  `schedule` or parked on live watchers/background jobs now report
  `TURN_STATE_AWAITING_INPUT` (`waiting`) in the status bar, team drawer, and
  `Agents` pill rather than `working`/`running`.

- Fixed blurry TUI image previews and images disappearing when hovering the
  subagent menu:
  - Read real terminal cell pixel dimensions (`ws_xpixel`/`ws_ypixel` via
    `TIOCGWINSZ`) at startup and on resize instead of hardcoding `10x20` px,
    avoided pre-downscaling display blobs to 1568px in `emit_blob_blocks` and
    `show_image`, preserved exact 1:1 original pixels for screenshots that fit
    the viewport, and omitted `c=`/`r=` stretching on Kitty `a=p` placements
    when real cell pixels are known.
  - Placed Kitty images at deep negative z-index (`z=-1073741825`) and kept
    them visible while floating menus (`TeamDrawer`, hover subagent menu,
    Watchers, Shells, slash/`@` popups) are open so opaque menus composite
    cleanly on top without deleting or flickering images.

- Fixed `borg_tls` custom BIO error handling on OpenSSL 3.5.x (switched from
  `BIO_meth_set_write_ex`/`read_ex` to `BIO_meth_set_write`/`read` returning
  `-1` on hard socket errors so `EPIPE` is always reported as
  `BORG_TLS_ERR_SYSCALL` instead of silently succeeding).

- Fixed a null-pointer `qsort(NULL, 0)` undefined behavior crash in
  `borg-cua-linux` (`cua_private_capabilities`) on headless hosts where
  `/dev/dri` exists with no `renderD*` nodes.

- Fixed the `native C11 substrate` GitHub Actions CI job to build and test all
  native libraries via `./native/build_all.sh test`.

## 0.25.2 (2026-12-09)

- Major TUI responsiveness upgrade matching high-refresh-rate displays across
  scrolling, typing, streaming, hover, and animations:
  - Added incremental per-segment transcript rendering (in-place O(1) prefix
    reuse during streaming token deltas and cached segment splicing on middle
    edits and lazy history prepends), plus pre-indexed running-header and image
    row lookups.
  - Added per-row dirty tracking, an ASCII fast path in `CellGrid::put_text`,
    and single-write transcript lines, cutting typing and active-animation frame
    times to single-digit microseconds.
  - Matched `WheelEasing` pacing to the configured `refresh_rate_fps` (e.g.
    120/144/165/240 Hz instead of hardcoded 60 Hz), added a phase-locked
    frame-paced TTY loop with coalesced stdin/socket draining, scoped hover and
    tooltip invalidation to covered rows, cached composer layout, shared
    `status_input` across status and footer rows, and moved periodic
    `git status` refreshes to a non-blocking background job.

- Fixed mouse hover across the subagent menu and all TUI overlays/menus,
  improved subagent transcript scrolling (auto-paging collapsed tails, top-edge
  paging, ordered `client.db` re-hydration), and added model, effort, and
  non-standard priority tier (`fast` / `ultrafast`) metadata to Borg assistant
  message headers.

- Made turn interrupts instant across daemon, providers, ACP, shells, Code Mode,
  and TUI (non-blocking child reaping, non-blocking connect/TLS/ACP/MCP loops,
  immediate `CancelTurn` flush, and lone-ESC streaming fix), enforced
  model-specific effort ceilings (`gemini-4-neon` capped at `xhigh`), and fixed
  smart copy selection and large paste truncation.

- Fixed stale queued subagent turns (pruning acknowledged messages from both
  queues and pending steers and coalescing queued team wakes), preserved
  historical `journal.db` block and `/goal` timestamps across `/resume`
  (`client.db` v3 migration), and ported the proactive progress-update and
  mid-turn user-steer reply contract into the system prompt.

## 0.25.1 (2026-12-09)

- Eliminated TUI scroll lag and restored legacy image and resume behavior:
  - Cached rendered terminal images (16 entries) and switched Kitty rendering to
    transmit-once (`a=t`) with lightweight cropped `a=p` placements, fixed
    full-height image slots with vertical clipping, synchronized clear+place
    updates, and an 80 ms scroll-settle defer for uncached decodes.
  - Decoupled transcript row and link hover highlighting from full transcript
    rebuilds, upgraded wheel easing to wall-clock time steps, and paused
    per-second running-timer rebuilds while actively scrolling.
  - Added lazy transcript loading on resume (loading the newest 60 blocks first,
    seeding composer history from unloaded older blocks, paging older blocks in
    on scroll near the top without jumping, and loading all blocks before
    `/find`, `/rewind`, and `/export`).

- Wired Borg's native `borg_agent` MCP bridge (`borg __agent-mcp`) into
  Gemini/Antigravity ACP sessions so Gemini sessions can invoke Borg's native
  tools (`spawn_agent`, `send_user_message`, `show_image`, goals, plans,
  watchers, etc.) directly, fixed `spawn_agent` to infer provider from `model`
  (and pick the target provider's default model when switching providers), and
  updated the system prompt to encourage brief periodic progress updates on
  longer tasks.

- Updated `borg-capture` (`borg capture`) to default to creating a new session
  for `target_workspace` when no matching session is attached (instead of
  targeting a detached session first), and to automatically open a terminal
  window attached to the session whenever delivering to an unattached target;
  also improved focus tracking, live dictation metering, and HUD reliability.

- Made action labels and verb tenses consistent across tool-run headers and
  rows (e.g. `Reasoned, Ran, Edited, Viewed, Waited, Showed`), and displayed
  image file reads as `Viewed` (`Viewing…` while running) without `:1` line
  ranges or `1 line` outcomes.

- Halved the expanded actions viewport, aligned action text cutoffs and
  capitalization, improved background action controls, synchronized active turn
  state and queued/steered image previews on subscribe, and hardened shared
  `client.db` SQLite locking and outbox ownership.

- Fixed Gemini/Antigravity ACP reliability, diffs, and MCP framing:
  - Fixed `ACP prompt: ACP forbids overlapping prompts` after user cancel or
    steer by draining/resetting cancelled ACP prompts cleanly, handling
    non-blocking steer and cancel, replaying canonical session history on
    recovery, and applying default agent mode.
  - Replaced full-file diffs on ACP edits with minimal LCS unified diffs, and
    fixed duplicate blank-line framing in `borg __agent-mcp` stdio replies.

- Made Code Mode (`runtime_exec` with persistent Python and Bun JS/TS workers
  plus `send_user_message`) the default tool surface across native turns and
  Gemini ACP.

- Upgraded context compaction, reasoning continuity, and prompt caching:
  - Preserved full and encrypted reasoning across turns and compaction
    (Anthropic multi-block `thinking`+`signature` and `redacted_thinking`,
    OpenAI/Codex `reasoning.encrypted_content`, active-turn Chat Completions
    `reasoning_content`) with strict cross-provider isolation.
  - Added server-side compaction (Codex subscription `compaction_trigger`,
    OpenAI `/v1/responses/compact`, Anthropic `compact_20260112`) and a 4-tier
    local waterfall (durable micro-compaction, server-side compaction,
    cache-warm in-place LLM checkpointing, and rich offline fallback) honoring
    per-model `[compaction.budgets]` and real context windows.
  - Improved prompt cache hit rates with frozen per-session prefixes, stable
    `prompt_cache_key` reuse, `x-codex-turn-state` echo across steps,
    append-only durable volatile notes, 4-breakpoint Anthropic sliding caching,
    and non-blocking proactive cache warming with live cache hit % telemetry.

- Restored full `/usage` and `/status` parity with legacy Borg across Claude,
  Codex (including banked reset credits), Gemini/Antigravity, OpenCode Go,
  Mistral Vibe, GLM, Kimi, and Qwen, including `/usage reset` confirmation,
  stale-fallback notices, and session token/cache totals.

- Fixed subagent parity and interrupt handling:
  - Added `[scout]` routing and read-only enforcement, synchronous catalog model
    validation, `wait_agent` and `inspect_agent` support, `steer=true` parent
    delivery, rich `list_agents` snapshots, and child identity/live-count
    prompts.
  - Eliminated duplicate `Subagent ... was interrupted` rows when a parent stops
    a child via `interrupt_agent`.

- Polished TUI rendering and crash recovery:
  - Fixed a slice-bounds panic in `tui_select` when selecting whitespace-only
    lines and added async-signal-safe TTY cleanup with `borg resume <session>`
    output even on abnormal exits (`SIGABRT`).
  - Switched tool diffs to the compact single-number gutter, wired the File
    edits (`diff_expansion`) setting, removed noisy `IMAGE` headings so images
    render directly, and rendered notices/errors as plain activity rows.

- Restored `just release`, `just release-minor`, and `just release-check`
  (`scripts/release.sh`) for Borg v2 version bumps, changelog stamping, full
  verification, and atomic tag pushes.

## 0.25.0 (2026-12-08)

- Showed mid-turn notes to the user (`send_user_message`) and agent/peer
  messages as compact rows inside the actions group (`@ you`, `← <agent>`)
  instead of full message cards that split the group. A collapsed group keeps
  its newest note visible; agent messages show their first line until
  expanded. Action rows now always leave room for the elapsed-time column.

- Fixed 16 KiB Wayland clipboard/subprocess image truncation by capturing child
  stdout over blocking pipes (`ffi_sys::run_capture`), validating image blobs
  before storing/projecting them, and retrying without images if historical
  corrupted images are rejected by a provider instead of bricking the session.

- Printed the `borg resume <session_id>` hint on TUI exit / Ctrl+C and added
  `borg resume [UUID]` CLI support.

- Eliminated TUI streaming page flicker (layout `text_w` churn, `◌ responding`
  bounce/blank-line trap, and per-tick Kitty image redraws).

- Restored composer word wrapping, plain-drag text selection + Backspace/Delete,
  Ctrl+Z/Y undo/redo, Up/Down prompt history recall, durable drafts, agent/peer
  message sender badges, and the `/goal` command, card, status pill and picker.

- Rendered live Gemini/Antigravity ACP tool-call cards and context usage updates,
  fixed warm ACP `cwd` preservation across `settings.get`/`settings.set`/session
  configuration, and flushed turn-start acks before cold/retarget ACP setup.

- Removed the 16-step tool limit: a turn no longer fails with "tool step limit
  reached" however many tool calls it makes.

- Added the `send_user_message` tool (OG `SendUserMessage`): the model can post a
  message to the transcript mid-turn and keep working.

- Tool-run accordions that open while running now stay open after their calls
  finish (until you collapse them); timers keep a one-cell margin from the
  scrollbar; subagent, watch and peer actions are coloured pink/violet again
  (with the ◆ delegation marker); running sweeps, pulses and the `ultrathink`
  shimmer redraw at the configured refresh rate instead of every 120 ms.

- Removed `gpt-6-astra`, `gpt-6-sol` and `gpt-6.1-sol` from the model picker
  and default model choices; new GPT sessions default to `gpt-6.2-sol`.
  Existing sessions using those model IDs remain readable.

- **Borg `0.25` on Grail `0.4.0` (`borg/`, `native/`, `proto/`, `packages/borg-client-ts/`, `mobile/`, `python/`)**:
  - Added the 10-library C11 native substrate (`borg_crypto` hybrid PQC 1-RTT & QR `SLH-DSA` pairing, `borg_tls` TLS 1.3 `X25519MLKEM768` + ALPN, `borg_store` SQLite WAL group-commit + CAS FS undo + FTS5, `borg_client` Cap'n Proto v2 client engine + SQLite outbox/cache, `borg_sys`, `borg_media` + `parakeet.cpp` dictation, `borg_push`, `borg_capture_wl`, `borg_cua_helpers`).
  - Added the 49-message Cap'n Proto v2 wire schema (`proto/borg_proto_v2.capnp`) with zero-dependency codecs for C11, Grail `0.4.0`, TypeScript, Swift 6, and Kotlin.
  - Built the four Grail `0.4.0` binaries (`borg` TUI/CLI with local `AF_UNIX`, direct TLS 1.3, thin-relay WSS/DPoP, QR pairing & zero-flag Day-2 reconnect; `borgd` daemon/actor runtime; `borg-relay` zero-plaintext WSS relay + APNs/FCM push-wake; `borg-capture` Wayland HUD extension) with native Anthropic/OpenAI/Codex/OpenCode-Go streaming, Gemini ACP+MCP steer continuity, persistent Python Code Mode, gated `computer_use`, federated `web_search`, `show_image` inline terminal rendering (`ImageRef`/`RequestBlob`), durable subagent trees/goals/plans/watchers, and CAS undo/redo.
  - Added the shared `@borg/client` TypeScript package (`packages/borg-client-ts/`) and Expo / React Native New Architecture mobile app (`mobile/`) with C++17 JSI TurboModule bindings (`mobile/modules/borg-native-client/`).
  - Added end-to-end thinking/reasoning effort (`ultrathink` + composer shimmer + automatic Claude/OpenAI/OpenCode OAuth refresh), OG-parity+ 10-section Settings TUI with 11-lane interactive subscription logins, live quota usage + banked reset redemption, custom providers/keys, QR Sign-In modal + `borgd pair` terminal QR, clickable mic button + `Super+V` dictation hotkey + `ComposerUndo`, external stdio MCP host, native 9-tool LSP pool, cross-instance peer messaging (`list_instances`/`send_message`/`followup_task`/`get_message_status`) + `borg remote` CLI, and non-preemptive Gemini ACP subagent/peer steering (in both legacy Rust and Borg `0.25`).
  - Completed full OG `borg-tui` parity in Borg `0.25` (`tui_render.grl`, `tui_select.grl`, `tui_chrome.grl`, `tui_widgets.grl`, `tui_state.grl`, `tui_app.grl`), including the responsive vertical half-screen & wide launch/chat layouts, syntax highlighting and width-aware unified/split diffs, JSON tool trees, collapsible grouped tool-run accordions with nested scroll, intelligent drag-to-copy selection (skipping chrome, code/diff gutters, and elapsed timers with wrap-stable anchors, autoscroll, auto-copy, copy notice, and composer selection), rich mouse hover/click controls, unified Command Palette, `/` slash autocomplete, `@` mentions, 1-/2-pane `/resume`, Thread Find, collapsed paste/image chips, atomic drafts, `editor.toml` UI preference inheritance, and automatic first-prompt session titling.
  - Defaulted Gemini/Antigravity ACP sessions to `agy acp --sandbox` (adding `--dangerously-skip-permissions` under FullAccess and stripping `GEMINI_API_KEY`/`GOOGLE_API_KEY`) when `--acp-cmd` is unset, fixed bare/variant ACP model-effort resolution, inferred session `provider` from `model` when only `model` is specified, and made `FullAccess` the default permission mode in `borgd` and the TUI.
  - Added automatic idle self-update to `borgd`: watches its on-disk executable (debounced + SHA-256 + executable-header checked, opt-out via `--no-self-update` or `BORG_NO_SELF_UPDATE=1`) and cleanly re-execs in place once no turns, approvals, subagents, watchers, dictation, logins, pairing windows, uploads, pushes, or unflushed peers are active.
  - Restored OG v1 chat message card parity in `tui_render.grl` (`MESSAGE_BG` cards for both user and assistant, `▌ label ▐` badges, 2-space body indent, no user vertical rail, preserved diff tints) and upgraded both the Model Menu (`/model`) and Resume Menu (`Ctrl+R` / `/resume`) to near-fullscreen modals with filter bars, metadata, and full preview.
  - Updated `borg-capture` (`borg capture`) to auto-start `borgd` when needed, resolve `target_workspace` directories and create a new session via `session.create` when no matching session is open, and render `working` sessions cleanly in the HUD.
  - Wired the remaining OG slash commands in the Borg `0.25` TUI: `/goal OBJECTIVE|pause|resume|clear` (bare `/goal` opens the goal actions; goals show as a Goal card and a status-bar pill, and setting or resuming one starts work on it), `/connect [PROVIDER]` (provider connections; a browser lane starts its sign-in), `/plan`/`/todo` (show the plan or add an item), `/compact` (manual context compaction), `/queue`, `/team`/`/broadcast` (steer running subagents), `/ultrafast [on|off]`, `/extensions`, and the `/stop`, `/status` and `/dictate` aliases; no listed command reports "not available" any more.
  - Added OpenCode-style `/export` transcript export (`tui_export.grl`) with interactive Markdown/JSON modal, secret/home-path sanitization, clipboard copy, and `$VISUAL`/`$EDITOR` suspend/resume launch.
  - Archived the retired v0.24 Rust crates to the `legacy-agent` branch, tag `legacy-v1`, and `borg-ml/legacy-agent`, keeping `crates/borg-display` in `main` for Linux `computer_use` private displays.
  - Added end-to-end verification across all 27 Grail suites (dev and `--release`), `crates/borg-display` (`cargo fmt`/`check`/`clippy`/`deny`), native C11/ASan/UBSan/LSan suites, `@borg/client` pure-TS Hybrid PQC + IndexedDB + live relay tests, `mobile/` tests, live multi-binary + PTY + `SIGKILL` recovery (`tests/test_borg_multibin_e2e.py`), and bad-internet chaos (`tests/test_borg_bad_net_chaos.py`).

## 0.24.3 (2026-12-04)

- This release includes the changes from the unpublished 0.24.1 and 0.24.2
  tags. Highlights include the official Antigravity ACP integration, direct
  image attachments, compact Borg tools, and live `/steer` support, plus
  improvements to code mode, screenshot uploads, dictation, and Borg Remote.
  See the [full changes since 0.24.0][changes-since-0240].
- Release checks now reject unformatted Rust before tagging instead of
  rewriting files locally and leaving the tagged source unformatted.

[changes-since-0240]: https://github.com/borg-ml/agent/compare/v0.24.0...v0.24.3

## 0.24.2 (2026-12-04)

- Antigravity ACP now exposes Borg's compact code-mode MCP surface
  (`runtime_exec`, plus `await_watchers` when watcher yield is enabled) with
  the Borg capability catalog in the prompt, instead of advertising ~95
  individual tool schemas that overflowed Antigravity's customization budget
  and caused it to drop `runtime_exec` and core goal/plan/shell/watch tools.
  Switching a live session between providers also refreshes
  `BORG_AGENT_TOOL_PROVIDER` and the tool dispatcher's provider live.

- Antigravity has a tighter prompt budget and compacts retained context to
  avoid ACP request truncation. When ACP supports images, Borg sends PNG,
  JPEG, GIF, and WebP attachments directly rather than passing local paths.

- Antigravity follow-ups now honor `/steer` and the active-message setting
  instead of silently queueing before reaching the ACP steer handler.

## 0.24.1 (2026-12-03)

- Antigravity steers cancel the active ACP prompt and deliver the new input
  in the same conversation. Tool and reasoning boundaries split assistant
  messages, and interrupt preserves partial text for the next prompt.

- Borg's terminal opens without waiting for Antigravity's networked account
  check. Quota and sign-in checks still run when needed.

- Antigravity `/usage` can show a configured email label from
  `BORG_ANTIGRAVITY_ACCOUNT_EMAIL`, without reading Google credentials.

- Antigravity skips its own approval prompts in Borg Full Access. Auto and
  Manual still relay ACP approvals, and all modes keep the Antigravity sandbox.

- Antigravity subscriptions now use Google's official `agy acp` runtime with
  Borg's scoped MCP tools, including Python/Bun code mode. Borg no longer
  signs in as Antigravity or calls Google's private inference API. Reconnect
  with `borg login gemini`; legacy credentials and named Google logins are
  not used. Quota comes from `agy usage --json`.

- Action gutters no longer dangle below a goal or plan card when that card
  separates a nested action from its parent run.

- Added an opt-in Mistral Vibe model route using a dedicated Vibe CLI key and
  Borg's native agent loop. It never falls back to a generic API key; live
  subscription billing is not yet verified.

- Claude turns show the model's own words before a tool call. Claude's
  server returns the prose a model writes before a tool call only as a
  rewritten summary, and the transcript showed that summary marked
  "summarized", so answers and options the model wrote were lost. Borg no
  longer shows that summary. `runtime_exec` takes a `say` field on Claude, and
  its text reaches the user verbatim before the call runs. The system prompt
  points models at it, and a model that wrote prose without `say` is told the
  user did not see it. `SendUserMessage` is unchanged.

- A `runtime_exec` whose code is blocked in a nested `borg.exec(...,
  blocking=True)` no longer moves to the background after ten seconds. Before,
  the model got a new handle to wait on, and the `runtime_exec` it waited in
  backgrounded too, so the handles chained without end. Nested `wait_agent` and
  `await_watchers` already stayed in the foreground. `await_watchers` on a
  `runtime_exec` that finished while a call it started still runs in the
  background now waits for that call instead of answering `not_waiting`.

- Action details shows stdout and stderr from Python and Bun as the code runs,
  and keeps the final output in the same action after it finishes, including
  when it ran in the background. Diff details default to the same numbered,
  signed gutter as the inline diff; press `g` for the compact gutter.
- Code mode shows succinct Borg tool errors without a language traceback;
  exceptions in user code still show a traceback. The SDK help shows the
  `read` and `exec` return shapes, how to keep partial results in a batch,
  and how to detach a Python SDK call with `async_=True`. Bun code mode also
  accepts multiple statements on the same line, including with `await`.

- Managed dictation starts Parakeet on a private localhost port instead of
  trusting whatever is on port 5092. If the local server disconnects while
  transcribing, Borg retries the same recording on a fresh server. Explicit
  dictation endpoints are unchanged.

- A stalled host tunnel no longer gets the Borg Remote host killed with every
  session it hosts. The host's heartbeat waited without limit to queue a frame
  on the tunnel, so when the tunnel stalled the queue stayed full, the systemd
  watchdog (90 s, SIGKILL) went unfed and systemd killed the host, stopping
  every running subagent at once. A heartbeat that cannot be queued within
  15 s now fails and retries, which keeps feeding the watchdog.
- `await_watchers` called from code in `runtime_exec` now waits. It used to
  return "waiting" at once, because code cannot park the turn, so a
  `while running: await_watchers(...)` loop made thousands of calls a minute
  until the user interrupted it. It now blocks until a named watcher exits or
  reports, input arrives for the session, or the call is 5 seconds from its
  timeout, and returns `status` (`watcher_update`, `input_pending`, `timeout`,
  `cancelled` or `not_waiting`) with the watchers' state.
- `runtime_exec` says when its namespace was reset. A call that timed out or
  was cancelled stops the session's Python or Bun worker, and the next call
  silently started a fresh one, so the model got only `NameError`s for
  everything it had defined. The first result after such a restart now carries
  `namespace_reset: true` and a note with the cause and time (a failing call's
  error starts with it). A `wait_agent` inside `runtime_exec` is capped to the
  call's remaining time minus 5 seconds, so a long wait no longer times out the
  call and loses the namespace.
- `runtime_exec` errors are shorter. Tracebacks show only the code's own frames,
  not the worker's internals, and a refused Borg call reads as one `BorgError`
  line under the line that made it, in Python and Bun. The "Runtime dispatched
  N host call(s) ... query_history" advice appears only when the code made Borg
  calls.
- Screenshot-heavy sessions upload several times less per request on every
  provider (Claude, Codex, OpenAI-compatible routes such as OpenRouter, and
  Gemini), as do images Borg's MCP tools hand to Claude Code or Codex. Every
  request resends the images still in history, and large rendered or
  photographic images (game frames, renders) went out as PNG, on Codex,
  OpenAI-compatible and Gemini routes at full original size, on Claude
  sometimes larger than the original after resizing: a Claude session with 12
  screenshots sent 23.6 MB of images per request, enough on a busy uplink for
  requests to fail with `http2 ... protocol error` and retry. Large opaque
  images and tiles now go as JPEG when that at least halves them (6.4 MB for
  the same session, and no older screenshots dropped to fit the request
  limit). Text, flat UI and anything with transparency stay lossless PNG.
- A `runtime_exec` call no longer hangs behind an earlier call that went to the
  background. Before, the backgrounded call kept the session's Python worker,
  so every later call (even `list_watchers` or the `stop_watcher` that could end
  it) silently waited for it, for up to 30 minutes, and was itself reported as
  "running in the background". Such a call now runs at once in a fresh temporary
  worker; its result says it did not share the persistent namespace and names
  the busy job. Parallel calls within one turn still share the namespace.

## 0.24.0 (2026-12-01)

- Action details diffs show one line-number column with color-only change
  indicators by default. Press `g` to toggle the expanded gutter with both
  line numbers and `+`/`−` markers.
- Context compaction now waits for your next message, as Claude Code does,
  instead of summarizing as soon as an answer crosses the threshold, so a
  session you leave is not compacted. Set `[compaction] after_answer = true`
  to keep compacting right after the answer.
- When Python code mode only dispatches a shell command, the transcript leads
  with the shell action (such as “Inspected repository”) rather than “Ran Python.”
- `wait_agent` no longer ends instantly in a loop when team reports arrive: a
  wait that ends because a message is waiting now hands the model that message
  in the same step. Before, the model often saw "input waiting" with no input,
  waited again, and got the message one round later, costing a model request
  per report.
- All native harness tools now run in Python-first code mode through
  `runtime_exec` (keeping `SendUserMessage` on Claude): multi-file reads,
  `borg.edit`/`borg.write`, `borg.exec`/`borg.sh`, `borg.image`, LSP, and
  host/MCP capabilities compose inside a single turn, with nested calls
  linked to their outer `runtime_exec` call ID.
- Nested tool calls invoked inside `runtime_exec` (or `exec`) now render as
  an indented step tree under their parent call in TUI, GUI, and view
  projections, with structured diffs on `write_file` overwrites and concise
  `action` titles on `runtime_exec` rows.
- The footer's push (`↑`), pull (`↓`) and commit (branch) buttons respond to a
  click on their own text again; their click areas sat one cell to the right.
- A command such as `pkill -f my-server` no longer kills the agent's own shell:
  a `bash`/`sh` command's text is passed to the shell outside its argv, so
  `pkill -f`/`pgrep -f` cannot match the shell running it.
- A background job the agent stopped with `stop_watcher` no longer wakes the session
  later with a "finished" notice for it (one stopped from the watches panel still does).
- `/usage` follows the focused subagent: a child on Gemini shows Gemini
  account limits and its own token usage instead of the director's. Name a
  provider to check another one, e.g. `/usage gemini` or `/usage claude`.
- Usage limits read "resets in 6d 3h (Sun 15:00)" instead of a bare
  timestamp. Banked resets state the shared cleared windows and expiry once,
  and long info-card rows wrap under their own text instead of at the card
  edge.

## 0.23.4 (2026-11-30)

- Keep repeated tool-call groups of 5 or more collapsed by default when a new
  in-flight call of the same type joins the group.

- Borg can reopen sessions when its local PostgreSQL cluster gets stuck
  shutting down during crash recovery.
- Updated the remote connection signing dependency `ed25519-dalek` to
  address RUSTSEC-2026-0620.

## 0.23.3 (2026-11-29)

- Official banked quota reset support for OpenAI Codex / GPT and Anthropic
  Claude subscriptions: `/usage`, `borg accounts`, and Settings › Providers now
  display available banked resets (Codex `wham/rate-limit-reset-credits`,
  Claude `cedar_ember` banked grants and `juniper_tide` weekly 5-hour session
  resets) with cleared windows and expiry dates. Redeem resets directly inside
  Borg with explicit confirmation via `/usage reset`, Settings › Providers, or
  `borg accounts reset <provider> [account] [--id ID] --confirm`, using
  idempotent request identifiers and automatic post-reset usage refresh.
  Providers without redeemable banked resets (such as Google Gemini /
  Antigravity) report that clearly.

- Preserve canonical transcript ordering for reasoning blocks: new reasoning
  rows always append in event order instead of jumping above a trailing
  assistant message and merging into the previous action group during `/goal`
  continuations, queued steers, or interleaved prose-then-thinking rounds.
  OpenAI-compatible SSE chunks containing both reasoning and content now emit
  reasoning before prose at the source.

- Clarify in system prompts and tool-result image metadata
  (`attached_images_visibility`) that images delivered via `borg image` or tool
  results are visible only to the model and not shown in the human's
  transcript, directing agents to call `show_image` when showing images to the
  user.

## 0.23.2 (2026-11-27)

- Re-cut release with rustfmt formatting fixes so CI release validation
  passes and publishes the 0.23.1 latency and streaming improvements.

## 0.23.1 (2026-11-27)

- Lower TTFT and inter-round latency across providers and the native harness:
  enabled HTTP/2 multiplexing and keepalive (`reqwest` `http2` + `tcp_nodelay`
  + 90 s idle pools) across Anthropic, Claude, Codex, Gemini, OpenRouter, and
  OpenCode clients; stopped blocking first-turn TTFT on external version
  metadata fetches in Gemini (`hub_version`) and Codex
  (`catalog_client_version`); reused pooled HTTP clients and stat-validated
  Codex credential reads; overlapped independent turn-startup I/O in
  `native_harness` via `tokio::join!`; batched `TurnStarted` + `StatusChanged`
  into one journal commit; replaced per-round full `SessionState` reads with a
  targeted `session_configuration` query; cached historical image tile counts;
  and widened parallel read-only tool batches from 4 to 16.

- Faster, smoother live streaming with dramatically lower database load:
  streamed assistant and reasoning deltas now coalesce in batches, deliver to
  attached terminals immediately in memory, and flush live preview state to
  PostgreSQL on a bounded cadence (250 ms / 16 KiB) and before every durable
  boundary rather than running a full transaction on every reasoning token or
  newline. Live preview writes skip parsing the full session state JSON, cache
  durable anchors in memory, combine live-text lookup queries, and avoid
  synchronous WAL fsyncs when no durable anchor is written. Attached TUI loops
  also keep only the live tail instead of cloning full session history per turn.

- Faster `runtime_exec` and Python `borg` tool calls: the persistent Python
  worker defers heavy stdlib imports (`asyncio`, `traceback`) and isolates its
  stdout control pipe so cold starts drop from ~83 ms to ~27 ms without child
  stdout noise corrupting the protocol. Host calls inside `runtime_exec` now
  execute concurrently on the Rust host instead of serializing one-by-one,
  unlocking real parallelism for Python `borg.batch([...])`, `borg.aio`
  (`await asyncio.gather(...)` on a reused event loop), `ThreadPoolExecutor`,
  and Bun `Promise.all`. Results avoid redundant JSON round-trips across
  Python, Bun, and Rust, and the shipped `borg.py` client reuses a persistent
  thread-local tool socket across calls.

## 0.23.0 (2026-11-26)

- Automatic context compaction on OpenAI-compatible gateways such as
  OpenCode Go no longer fails with "Input tokens exceed the model context
  limit". That plain HTTP 400 refusal is now recognised as a context-length
  error, so compaction falls back to summarising the history in smaller
  chunks instead of giving up.
- The sign-in view shows its QR code whenever the terminal can physically fit
  it. It used to require the code to fit inside the 96-column text column
  together with the fully wrapped sign-in link, so a long sign-in link said
  "Enlarge the terminal" at any size. The code now uses the whole terminal, and
  the wrapped link gives way to a one-line hint (Ctrl+Y still copies it).

- A goal whose agent can only wait now blocks instead of continuing. Turns
  that did nothing but wait for agents or watchers counted as progress, so a
  director that kept reporting the same blocker was prompted to continue
  indefinitely, resending its whole context each time.

- A Claude turn that ends with a complete tool call and an `end_turn` stop
  reason now runs the call instead of failing with "native provider returned
  tool calls with inconsistent finish reason `stop`". Several
  OpenAI-compatible models report `stop` the same way. Truncated tool calls are
  still rejected.

- A model, effort or speed change made while viewing a nested agent now
  shows in the TUI as soon as it is accepted. The status line read the agent
  from activity that only reaches its own parent's journal, so a grandchild
  kept showing its old model.

- Escape, prompts and model changes no longer wait minutes behind a busy
  team. Every journal write rewrote the session's whole projected state, about
  100 KB for a director with many agents, once per event, so a backlog of 256
  events cost 2.8s on a loaded disk; a write now rewrites it once per batch
  (0.18s). After an interrupt the turn's buffered events, and a director's
  child activity, also commit as one batch rather than one commit each: with
  slow commits an Escape took 33s to end the turn and now takes about
  half a second: the interrupted turn's tail, its status and its settlement
  share one commit.
  Team-message and work wakeups are sent after their commit, not inside it.

- Clicking beside a screenshot in the TUI no longer opens it. On graphics
  terminals the clickable area of an image spanned the whole transcript width,
  but a screenshot capped at 24 rows often fills only part of it. Only the
  picture itself and its caption open the file now.

- Busy teams no longer stall every session on the host. Each journal write
  sent its Postgres wakeup (NOTIFY) inside its own transaction, which holds
  one cluster-wide lock until the commit reaches disk, so all writes from all
  sessions committed one at a time. With many subagents a prompt could wait
  seconds just to be saved. Wakeups are now sent after commit and coalesced.

- The TUI no longer freezes its spinners and timers while subagents stream
  text you are not looking at. Hidden child output kept the frame loop in
  "streaming" mode without anything to paint, so nothing redrew until another
  visible change arrived; busy teams could leave the screen frozen for long
  stretches.

- The status line no longer shows "ready" for a whole turn after Esc sends
  pending input while the session is idle. The stop acknowledgement now ends
  when a new turn starts, not only when the stopped turn completes, so the
  next turn shows as running.

- Markdown tables in the TUI are framed with a top and bottom border, so the
  last row no longer looks cut off where the next paragraph begins. Inline
  HTML that models put in table cells is laid out: `<br>` and `<p>` start a new
  line, and `<ul>`/`<ol>` with `<li>` become bullet or numbered lines instead of
  showing raw tags.

- A new session no longer starts on one provider with another provider's
  model (for example Claude with `opencode-go/hungerg-free`), which failed the
  first prompt with "unknown Claude model". Two sessions saving their last
  model at the same time could mix the provider of one with the model of the
  other; the remembered route is now saved whole, and a remembered model its
  provider does not offer is ignored at startup.

## 0.22.6 (2026-11-25)

- Signing in to Claude, ChatGPT or Gemini from a terminal with no browser no
  longer needs port forwarding. The TUI shows a full-screen sign-in view with a
  QR code to scan on a phone, the link (Ctrl+Y copies it, over SSH too),
  ChatGPT's device code, and a field to paste the result back: over SSH or on a
  headless host Claude's page shows a code to paste, and for Claude and Gemini
  the address the browser lands on after approval can be pasted instead.
  `borg login` prints the same QR code and reads the pasted code from the
  terminal. Over SSH the TUI no longer tries to open a browser on the host.

- Borg now runs as root on Linux instead of refusing with "Borg cannot create its session
  database as root". PostgreSQL's server tools refuse root, so Borg runs `initdb`, `pg_ctl` and
  `postgres` through util-linux `unshare` as `nobody` in a user namespace that maps back to root;
  the cluster stays in root's Borg home and owned by root.

## 0.22.5 (2026-11-25)

- Borg has no telemetry. The opt-in active-install heartbeat (`[usage_count]`,
  `BORG_DISABLE_USAGE_COUNT`) and the unused `telemetry` capability are removed;
  existing configs that still set them keep loading. The README states the
  privacy stance and lists the only network destinations, and now describes the
  in-app workflow instead of CLI commands.

- The footer's git branch, `↑` and `↓` now highlight and underline on hover like
  the other footer controls. Git, goal and context tooltips share one layout:
  they wrap instead of clipping, and git titles say what a click does.

- Images are no longer refused for their number or size. A message carries up
  to 100 images (was 4), and the composer no longer blocks a send with more;
  beyond what one request can carry, the rest stay listed by path for the model
  to open. Oversized images are re-encoded to fit (paste and source files up to
  50 MiB) instead of failing, in prompts, `show_image`, `borg image`,
  `send_message`/`followup_task` attachments and tool results, which now carry
  20 images each.

- An active goal no longer spins forever when the agent only answers in text.
  After three goal continuations in a row that call no tool (for example, a
  worker told to stop replying "I'm stopped" every 20 seconds), Borg marks the
  goal blocked and waits for input instead of starting another turn.

- A subagent blocked in `wait_agent` or `await_watchers` now shows as waiting in its
  parent's agent roster and team summary, matching its own status bar, instead of
  working.

## 0.22.4 (2026-11-24)

- `[team] worker_concurrency` now applies live: running teams re-read it on every
  subagent spawn and resume, so raising the cap no longer requires restarting a
  long-lived session that kept its launch-time limit.

- Windows builds compile again: the storage free-space probe is Unix-only, and
  `borg storage` reports free space as unknown on Windows instead of failing to build.

- Starting Borg as root no longer fails with a bare `initdb: hint: Please log in ...` after the
  session directory is created. Borg says up front that its PostgreSQL cluster cannot be
  initialised as root and asks for a normal user; that first run opens Settings › Providers,
  where a provider can be connected without logging in beforehand.

- Gemini tool calls no longer fail with HTTP 400 `Unknown name "examples"` when a tool
  schema contains JSON Schema `examples`; Borg strips that annotation before sending
  function declarations.

- The working-directory path in the footer and on the launch screen now uses
  the same white, bold underline hover treatment as other clickable status
  controls. `/cd` shows five recent session directories by default, and
  **Settings → Appearance → Recent directories** configures the count from
  0 to 20 (`layout.recent_directory_limit`).
- Updated `cookie` to 0.18.3 (RUSTSEC-2026-0594: private-cookie nonces could
  repeat after `fork`), unblocking the release dependency audit.
- OpenCode Go free models remain available when the paid subscription allowance is exhausted.
  Provider admission now checks the selected model, so workers such as `opencode-go/hungerg-free`
  can spawn while paid Go models stay blocked; scouts, fallback routes and helper titles use the
  same model-aware rule.
- Grouped action headers now use the same running/completed tense as their
  rows (`Ran (2)`, not `Run (2)`), and read-only Git history is labeled
  `View commit` / `View commits` rather than `Show` / `Shown`.
- Tool-call progress keeps its action description when the provider pauses
  for arguments instead of replacing `Generating tool call · …` with the
  less informative `Awaiting tool-call arguments…`.
- Resumed transcripts keep durable messages that arrive after a live
  snapshot, so lazy-loading an older page can no longer drop the newest
  reply. Resume continues to open anchored at the bottom.
- Native-harness sessions now expose `spawn_agent` and `wait_agent` as
  first-class tools with their full schemas instead of mentioning them only in
  prose. The prompt names both the native tool and its MCP alias correctly, so
  agents no longer have to search source code to delegate work.
- Local model context settings no longer cap hosted OpenAI-compatible routes.
  `[local].ctx_size` now applies only to the built-in local server, so OpenCode
  Go and configured gateways keep their own advertised context windows instead
  of inheriting the local model's limit.
- Images reach OpenCode Go vision models again. The Go route lists a model's input
  modalities as MIME types (`image/png`, `image/jpeg`, ...) while OpenRouter writes
  `image`; Borg matched only the bare word, so `deepseek-v4.1-flash` looked text-only and
  every attachment was withheld with "accepts text-only input". Both spellings now count.
- OpenCode agents start again on hosts where an OpenCode 2.x install sits next to
  a 1.x one: Borg now skips 2.x (whose server API moved under `/api`, which made
  every turn fail with "405 Method Not Allowed") and names the reason in
  `borg doctor`. A bare OpenCode Go model slug such as `deepseek-v4.1-flash` is
  accepted and means `opencode-go/deepseek-v4.1-flash`.

- Starting Borg no longer fails with "opening the Borg session cluster timed
  out after 30s" while a long reader such as `pg_dump` runs, including
  `borg storage backup`. Opening checks the schema in the catalog and runs no
  DDL when it is already complete, whichever release last recorded its
  fingerprint, so mixed releases stop re-migrating each other. A migration
  that cannot get its locks is skipped: the session opens on the existing
  schema and background maintenance finishes the migration later.
  `borg storage compact` skips tables other sessions hold locks on rather
  than queueing an exclusive lock behind them.

- The session database stays bounded. On a 168 GB store most of the disk was
  copies, caches and history nobody had opened in weeks; it now keeps:
  - **Payloads** (oversized tool output, provider messages) as
    content-addressed blobs: base64 images are stored decoded, everything
    else zstd-compressed, and identical content once across sessions.
  - **Mirrored subagent events**, the parent's copy of every child event
    (16 GB of 37 GB of events), compressed with the trained event
    dictionary.
  - **Provider usage snapshots** only when quota changes. Reset times drifted
    by a fraction of a second on every 3-second probe, so each session
    journaled a new snapshot almost every time (2.3 million rows).
  - **Remote-view and search caches** only for sessions active in the last
    7 days. Opening an older session in the remote view, or searching it by
    id, rebuilds them; a global search names the sessions it skipped.
  - **Workspace session-event pointers**, which nothing reads, for a day,
    keeping each session's newest so projection resumes where it was.
- `borg storage archive` moves sessions idle for 30 days
  (`--older-than-days`) into compressed, content-addressed files in
  `$BORG_ARCHIVE_DIR` (default `~/.borg/archive`). Archived sessions stay
  listed and are restored automatically the first time anything reads them
  (resume, inspect, history, remote view), or with `borg storage restore`.
  A session is archived only when it and all its descendants are idle and
  none is running, so active sessions and their ancestors stay.
- Long-running Borg processes apply this retention in the background every
  6 hours, one at a time machine-wide. Until an operator has run
  `borg storage prune --apply` once (after restarting every Borg process on
  this release, since older ones cannot read rewritten payloads), the
  background only drops idle caches and old pointers; after it, it also
  rewrites payloads and, when `BORG_ARCHIVE_DIR` is set, archives.
  `BORG_STORAGE_MAINTENANCE=0` turns it off.
- New `borg storage` commands: `prune` applies retention by hand, `backup`
  takes a pg_dump into the archive directory, and `compact` returns freed
  space to the filesystem table by table (pg_repack when installed,
  otherwise VACUUM FULL) after checking free disk space and that no session
  is running. `prune`, `archive` and `compact` dry-run without `--apply` and
  require a backup from the last 24 hours. `borg session compact` is removed;
  `borg storage prune` and `borg storage compact` replace it.

- `borg storage report` shows where the session database's disk goes: every
  table's heap, TOAST, index and dead-row sizes with stale-statistics flags,
  the largest indexes, and sampled breakdowns of events by kind, mirrored
  subagent events, payloads, workspace events, sessions by age, the largest
  sessions, and the derived remote-view and search caches by session age.
  Read-only and sampled, so it is safe on a live store.

- `consult_model` no longer freezes the session while the consulted model
  works. A long review (an xhigh Opus consult can take ten minutes) used to
  hold the session loop, so its tool rows stayed on "Generating tool call",
  status and stall reporting stopped, Esc and steering waited, and two
  consultations ran one after the other. Consultations now run in the
  background and are cancelled with the turn.

- Removed the duplicate 180-second reasoning-stream stall watchdog that could
  cancel turns after 3 minutes of silence (for example while Gemini buffered a
  large tool call or a model reasoned silently between summary chunks) and
  lowered the default session stall timeout (`BORG_PROVIDER_STALL_TIMEOUT_SECS`)
  from 20 minutes to 15 minutes.

## 0.22.3 (2026-11-23)

- A lane job with a stall timeout is no longer killed as stalled (exit 125)
  before it starts. The stall clock now waits for `systemd-run` to hand over
  to the workload, which can take seconds while the systemd user manager is
  busy.

