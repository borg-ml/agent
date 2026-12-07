# Borg 2.0 — Grail 0.4.0 Module Architecture & Parallel Build Blueprint

This document defines the exact directory layout, module DAG, Grail `0.4.0` type/FFI boundaries,
explicit state-machine ownership, and disjoint parallel-worker slices for building Borg 2.0 in
`/home/shulgin/agent/borg2/` against Grail `0.4.0` (`/home/shulgin/grail`).

All `.grl` modules MUST strictly conform to `/home/shulgin/grail/docs/design/grail-0.4.0-spec.md`:
- `[mut] pat : [Type] [= expr];` (`x := 1`, `mut x := 1`, `x: u32 = 1`, `x = 2` mutation only)
- Postfix deref `r.*`, auto-deref on `.field`/`.method()`/`[i]`, `^T` owned heap box, `[N]T` stack arrays, `T[]` vecs, `[K: V]` maps
- Zero-alloc `&str` literals, `b"..."` `&[u8]`, `f"..."` explicit string formatting
- Implicit POD `Copy`, `@move struct` for non-copyable linear tokens, `@c struct` for C ABI records
- Per-field struct privacy (private by default, explicit `pub` / `pub(crate)`)
- `()` unit (omit `-> ()`), `E!T` / `!T` errors + `T?` optionals + `??` coalesce/early-exit
- `defer` / `errdefer`, `.Variant` dot-shorthand, `enum Tag: u8`, `distinct` newtypes, `BitSet<E>`, `Bump`
- Postfix builtins (`.u32()`, `.cptr()`, `.cptr_mut()`, `.cstr()`, `scope.spawn(...)`, `task.join()`)

---

## 1. Repository & Binary Layout

```text
/home/shulgin/agent/
├── native/                      # Verified C11 FFI foundations (ASan/UBSan clean)
│   ├── borg_store/              # SQLite WAL group-commit + pi-durable + CAS blobs + FTS5 + undo
│   ├── borg_crypto/             # Hybrid PQC 1-RTT + ChaCha20-Poly1305 + DPoP + Zstd
│   ├── borg_tls/                # Non-blocking OpenSSL 4.1 TLS 1.3 client/server (X25519MLKEM768 + ML-DSA-65)
│   ├── borg_sys/                # POSIX/Win32 TTY raw/SIGWINCH, ProcId spawn/wait, AF_UNIX/NamedPipe, fsync, keychain
│   ├── borg_media/              # Kitty/iTerm2/Sixel/halfblock encoders, GPU/CPU parakeet dictation, CUA HMAC tokens
│   ├── borg_client/             # Shared cross-client core (PQC tunnel, 4-lane QoS, offline cache/outbox, reducer)
│   ├── borg_cua_helpers/        # Standalone Linux (C11 AT-SPI2/uinput), macOS (Swift), Windows (PS1) CUA helpers
│   ├── borg_capture_wl/         # Wayland layer-shell HUD + zero-grab evdev helper
│   ├── borg_push/               # QR pairing URI, E2E push-wake envelopes, APNs ES256 / FCM RS256 JWT signers
│   └── build_all.sh             # Unified native build + test + archive aggregation (outputs native/dist/)
├── crates/borg-display/         # Isolated Linux headless-Wayland compositor sidecar (Smithay/DRM/EGL; separate binary)
├── proto/                       # Canonical Borg Wire Protocol v2 Cap'n Proto schema & zero-dep codegen
│   ├── borg_proto_v2.capnp      # Official Cap'n Proto schema (49 messages incl. SteerTurn on L0, TokenRefresh.dpopToken 6400 B, RenderBlock union, QoS lane annotations)
│   ├── schema_layout.json       # libcapnp-verified deterministic struct/bit/union layout snapshot
│   └── gen/{grail,c,ts,swift,kotlin}/ + vectors.json (byte-for-byte verified vs libcapnp)
├── tools/
│   ├── gen_capnp.py             # Zero-dep multi-target Cap'n Proto codegen + libcapnp oracle verifier
│   ├── mock_providers/          # Zero-dep deterministic mock Anthropic/OpenAI/Codex/Gemini-ACP/Search/Push harness
│   └── migrate_v1_to_v2.py      # Idempotent Borg v1 -> Borg 2.0 SQLite WAL + FTS5 migrator
├── python/                      # Persistent Python code-mode worker + SDK + tests
├── packages/borg-client-ts/     # Shared zero-dep TS client runtime (Cap'n Proto v2, 4-lane QoS, outbox, view-store) for web & mobile
├── mobile/                      # Expo / React Native (New Arch + C++ JSI over libborg_client) iOS + Android app
├── borg2/                       # Grail 0.4.0 native binaries & libraries
│   ├── build.sh                 # Builds native/ + compiles & links borgd, borg, borg-relay, borg-capture
│   ├── src/
│   │   ├── ffi/                 # Thin typed Grail 0.4.0 extern "C" wrappers (zero business logic)
│   │   │   ├── store.grl        # libborg_store.a (blocking on write/fsync/recover calls)
│   │   │   ├── crypto.grl       # libborg_crypto.a
│   │   │   ├── tls.grl          # libborg_tls.a
│   │   │   ├── sys.grl          # libborg_sys.a (blocking on proc_spawn/keychain/fsync)
│   │   │   ├── media.grl        # libborg_media.a (blocking on parakeet transcribe & image resize/encode)
│   │   │   ├── push.grl         # libborg_push.a (QR pairing URIs, E2E push-wake envelopes, APNs/FCM JWT signers)
│   │   │   └── client.grl       # libborg_client.a (blocking on sqlite cache/connect ops)
│   │   ├── core/                # Nominal IDs, wire framing, JSON/TOML, canonical RenderBlocks
│   │   │   ├── ids.grl          # pub distinct SessionId, TurnId, Seq, EffectId, LeaseToken, DeviceId, BlobHash
│   │   │   ├── proto.grl        # Re-exports / wrappers over proto/gen/grail/proto.grl (zero-copy Cap'n Proto v2)
│   │   │   ├── render_blocks.grl# Canonical UI-ready RenderBlock projection (shared by TUI, Web, Mobile)
│   │   │   ├── json.grl         # Fast zero-copy JSON scanner + writer
│   │   │   ├── toml.grl         # Strict TOML parser (extension manifests & config)
│   │   │   └── config.grl       # Borg home, profiles, credential paths, theme/keybind config
│   │   ├── net/                 # Pure Grail 0.4.0 async networking over event-driven sockets + borg_tls
│   │   │   ├── http.grl         # HTTP/1.1 keep-alive pooled client + minimal HTTP/WS server
│   │   │   ├── sse.grl          # Zero-copy streaming SSE parser (64 KiB read chunks, backpressure-safe)
│   │   │   ├── ws.grl           # RFC 6455 WebSocket client & server (binary + text, ping/pong, close FSM)
│   │   │   ├── mux.grl          # 4-lane strict-priority QoS multiplexer (L0..L3, 4 KiB bulk preemption)
│   │   │   └── tunnel.grl       # Hybrid PQC 1-RTT handshake + ChaCha20-Poly1305 AEAD stream + rekey FSM
│   │   ├── runtime/             # borgd core runtime, durability, undo, subagents
│   │   │   ├── state_machines.grl # Core Turn, Effect, Undo, Subagent, Lease, SessionFSM definitions
│   │   │   ├── durable.grl      # pi-durable Effect Sandwich + crash-recovery journal reconciler
│   │   │   ├── undo.grl         # CAS FS snapshot + journal checkpoint undo/redo engine
│   │   │   ├── actor.grl        # Per-session green-task SessionActor (Chan<^ActorMsg>, steering, cancellation)
│   │   │   ├── subagent.grl     # Green-task SubagentSupervisor, wait_agent, watcher hub, team router
│   │   │   ├── context.grl      # Context budget, auto-compaction, cache-preserving prompt projection
│   │   │   └── daemon.grl       # borgd listener (local AF_UNIX + remote WS/TLS + relay outbound + push-wake)
│   │   ├── providers/           # Native HTTP/SSE providers + generic ACP/MCP adapter
│   │   │   ├── auth.grl         # Shared credential discovery, OAuth refresh lock, multi-account switcher
│   │   │   ├── types.grl        # ProviderStreamEvent, ModelSpec, UsageSnapshot, RetryFSM
│   │   │   ├── claude.grl       # Anthropic Messages API + OAuth subscription SSE
│   │   │   ├── openai.grl       # ChatGPT/Codex Responses API + OpenAI/OpenCode-Go/OpenAI-compat SSE
│   │   │   ├── acp.grl          # Lean ~500 LOC generic ACP + MCP external provider adapter (Gemini `agy`)
│   │   │   └── router.grl       # Provider registry, health/usage snapshot, streaming dispatch
│   │   ├── tools/               # Tool host, Python code mode, web search, CUA, extensions, dictation
│   │   │   ├── registry.grl     # Unified ToolDef, ToolEffectClass, PermissionFSM, HumanConfirmationToken
│   │   │   ├── builtins.grl     # File read/edit/write (with undo capture), search, exec/pty supervision
│   │   │   ├── codemode.grl     # Persistent Python worker supervisor (idle eviction, RSS cap, soft SIGINT)
│   │   │   ├── search.grl       # Parallel web search (Tavily/Brave/Exa/DDG/etc. chain per contract)
│   │   │   ├── cua.grl          # Cross-platform CUA driver + `pd:` display + unforgeable HumanConfirmationToken
│   │   │   ├── dictation.grl    # Shared warm GPU/CPU parakeet.cpp dictation service + audio capture
│   │   │   └── extensions.grl   # Manifest loader, hooks, custom tools/commands/skills, extension IPC
│   │   ├── tui/                 # Snappy thin Grail TUI (~6-8k LOC, zero runtime/provider imports!)
│   │   │   ├── state.grl        # Disjoint sub-states (Composer, Viewport, OverlayModal, HoverTarget, StreamPulse)
│   │   │   ├── term.grl         # Double-buffered cell grid + Bump scratch diff + ?2026 sync + Kitty input
│   │   │   ├── markdown.grl     # Incremental syntax-highlighted Markdown & diff hunk layout
│   │   │   ├── widgets.grl      # Status bar, RenderBlock cards, accordions, team drawer, pickers, images
│   │   │   └── app.grl          # Event-driven TUI loop (zero idle CPU, mouse matrix, dictation, undo)
│   │   ├── bin/
│   │   │   ├── borgd_main.grl   # borgd daemon entry point
│   │   │   ├── borg_main.grl    # borg CLI + TUI + remote/pair/capture/mcp dispatch
│   │   │   ├── relay_main.grl   # ~500 LOC zero-state E2E relay + DPoP + APNs/FCM push-wake hook
│   │   │   └── capture_main.grl # First-party `borg capture` extension binary
│   └── tests/                   # Unit, state-machine, fuzz, netem, and SIGKILL end-to-end tests
```

---

## 2. Strict Dependency DAG (Enforcing Zero Coupling & Zero Drift)

```text
core/  ──► ffi/{store,crypto,tls,sys,media,client}
net/   ──► core/, ffi/{crypto,tls,sys}
providers/ ──► core/, net/, ffi/{sys}
tools/ ──► core/, net/, runtime/undo, ffi/{store,sys,media}
runtime/ ──► core/, net/, providers/, tools/, ffi/{store,crypto,sys}
tui/   ──► core/, ffi/{client,sys,media}    # FORBIDDEN: runtime/, providers/, tools/
relay_main ──► core/, net/, ffi/{crypto,tls,sys}  # ZERO session/store state
capture_main ──► core/, ffi/{client,sys,media}    # Talks only to borgd IPC
```

**Architectural invariant:** `tui/`, `capture_main`, `mobile/`, and `../borg/apps/web-react` all consume the **exact same `borg-proto v2` wire stream and canonical `RenderBlock` projections** emitted by `borgd`. No UI client ever imports provider parsers, SQLite schemas, or agent loop logic.

---

## 3. Grail `0.4.0` Explicit State Machines & Invariants

Every implicit boolean/`Option` soup from Rust Borg is replaced by an explicit Grail `0.4.0` sum type or `@move struct` with private fields:

| # | State Machine | Owning Module | Key Grail `0.4.0` Representation |
|---|---|---|---|
| 1 | **Turn Lifecycle** | `runtime/state_machines.grl` | `pub enum TurnPhase { Idle, Preparing, Streaming(StreamHandle), ExecutingTools(ToolBatch), WaitingApproval(ApprovalWait), Compacting, Completed(TurnOutcome), Cancelled, Failed(TurnError) }` |
| 2 | **Effect Sandwich (`pi-durable`)** | `runtime/durable.grl` | `pub enum EffectState { IntentLogged(Seq), Executing(ProcId?), Settled(EffectOutcome), Interrupted(RecoveryHint) }` |
| 3 | **Human Confirmation Token** | `tools/registry.grl` | `@move pub struct HumanConfirmationToken { action_hash: [32]u8, nonce: [16]u8, expires_ms: i64 }` — private fields; ONLY mintable by `verify_human_approval()`, consumed linearly by `cua::execute_consequential()` |
| 4 | **Undo / Redo Stack** | `runtime/undo.grl` | `pub enum UndoPointState { Active, Undone, Conflicted(ConflictDiff), Superseded }` + CAS pre-hash check before filesystem restore |
| 5 | **Provider Stream / Retry** | `providers/types.grl` | `pub enum StreamFsm { Connecting, Streaming(BlockState), RefreshingAuth(u8), BackingOff(u64), Done, Fatal(ProviderError) }` |
| 6 | **Python Worker Supervision** | `tools/codemode.grl` | `pub enum WorkerFsm { Cold, Starting(ProcId), Idle(ProcId, i64), Busy(ProcId, TurnId, i64), Cancelling(ProcId, i64), Dead(ExitStatus) }` |
| 7 | **Subagent Lifecycle** | `runtime/subagent.grl` | `pub enum SubagentPhase { Starting, Running(TurnId), ParkedOnWatchers(u64[]), AwaitingApproval(ApprovalId), IdleReady, Stopping, Exited(ExitReason) }` |
| 8 | **Fenced Lease** | `runtime/state_machines.grl` | `pub struct HeldLease { key: string, token: LeaseToken, expires_ms: i64 }` (private fields; renewal checks monotonic token) |
| 9 | **PQC Tunnel Handshake & Rekey** | `net/tunnel.grl` | `pub enum TunnelState { Handshaking(HandshakeHandle), Established(AeadEpoch), Rekeying(AeadEpoch), Closed }` |
| 10 | **4-Lane QoS Mux** | `net/mux.grl` | `pub enum Lane: u8 { Control = 0, FocusedLive = 1, Background = 2, Bulk = 3 }` + bounded 4 KiB chunk scheduler |
| 11 | **Remote Route & Sync FSM** | `native/borg_client` + `runtime/daemon.grl` | `pub enum ConnFsm { Offline, Probing, Handshaking, SyncingSnapshot, Live(Seq), NeedsResync(Seq), Backoff(u64) }` |
| 12 | **TUI Overlay Modal** | `tui/state.grl` | `pub enum ActiveModal { None, CommandPalette(PaletteState), ModelPicker(PickerState), SessionSwitcher(SwitcherState), ApprovalDialog(ApprovalCard), UndoPreview(UndoDiff), Settings(SettingsState), SignIn(AuthFlow) }` (mutually exclusive!) |
| 13 | **TUI Hover Target** | `tui/state.grl` | `pub enum HoverTarget { None, StatusItem(u8), ToolCard(u64), Link(u32), CopyBtn(u64), Scrollbar, DictateBtn, DrawerRow(u32) }` (replaces 30-field `HoverState`!) |
| 14 | **Capture HUD / Dictation FSM** | `tools/dictation.grl` + `bin/capture_main.grl` | `pub enum CapturePhase { Idle, Armed, Recording(u64), Transcribing, Reviewing, Sending, Sent, Error(string) }` |

---

## 4. `extern "C" blocking` Rules (Scheduler Non-Starvation)

Grail's work-stealing scheduler (`lib/sched.grl`) hands its worker queue to a spare thread when a green task invokes an `extern "C" blocking` function. To guarantee 64+ concurrent sessions never stall the reactor:
- **MUST be `extern "C" blocking`:**
  - `borg_store`: `open`, `close`, `append_event`, `commit_command`, `upsert_*`, `set_*`, `save_*`, `effect_*`, `recover_inflight`, `restore_file_checked`, `put_blob`, `acquire_lease`, `search_wait`
  - `borg_sys`: `borg_proc_spawn`, `borg_fs_write_atomic`, `borg_keychain_*`
  - `borg_media`: `borg_dict_server_open`, `borg_dict_transcribe_wav`, `borg_dict_transcribe_cli`, `borg_img_decode_file`, `borg_img_render`
  - `borg_client`: `borg_client_open`, `borg_client_connect`, `borg_client_poll` (when blocking)
- **Fast non-blocking `extern "C"` (sub-microsecond / memory-only):**
  - `borg_crypto`: all AEAD seal/open, DPoP sign/verify, Zstd small-frame compress/decompress
  - `borg_tls`: `handshake`, `read`, `write`, `pending` (strictly `WANT_READ`/`WANT_WRITE` non-blocking!)
  - `borg_sys`: `mono_ms`, `mono_ns`, `wall_ms`, `csprng`, `tty_size`, `proc_try_wait`, `ipc_accept` (non-blocking)
  - `borg_store`: fast WAL point-reads on the 8-reader pool may remain `blocking` if query size is unbounded, or non-blocking for single-row lookups.

---

## 5. Relay v2 & Push-Wake Contract (`bin/relay_main.grl`)

- Pure Grail `0.4.0` + `borg_tls` + `borg_crypto` (~500 LOC, zero DB, zero V8, zero S3, <5 MB binary).
- Terminates TLS 1.3 (preferring `X25519MLKEM768` + `ML-DSA-65` cert, or sits behind Caddy/reverse proxy).
- Authenticates paired hosts and clients via replay-protected DPoP (`borg_dpop_verify`), and admits first-contact unpaired clients presenting `X-Borg-Pair-Ticket` (verified via `borg_pair_relay_ticket(host_id, psk)`) alongside DPoP so the client can complete the 1-RTT `BORG_HS_FLAG_PAIRING` (`SLH-DSA` root-certified) pairing handshake end-to-end with `borgd`.
- Maintains only in-memory rendezvous tables: `host_id -> active host tunnel`, `pairing_code -> short-lived rendezvous`, and `device_id -> encrypted/opaque push_token (APNs / FCM)`.
- **Zero plaintext visibility:** forwards opaque E2E-encrypted frames between client and `borgd`.
- **Push-wake hook:** `borgd` can send a tiny signed `PushWakeRequest { device_id, kind: ApprovalNeeded | TurnDone | AgentBlocked, badge_count }` when no mobile socket is currently attached; Relay dispatches a minimal opaque APNs (HTTP/2 JWT) / FCM (HTTP/1.1 OAuth2) push notification so the iOS/Android app wakes and fetches the encrypted delta over E2E Remote v2.
- **Browser compatibility:** accepts standard RFC 6455 WebSockets on `/ws` so `../borg/apps/web-react` connects directly with zero translation proxy.

---

## 6. Disjoint Parallel Worker Execution Waves (Post Grail `0.4.0` Reseed #2)

- **Wave 2 (Grail Substrate on `/home/shulgin/grail` `main` via `flock /tmp/grail-landing.lock`):**
  - Implement C1–C5 from `docs/borg2/grail_substrate_patch_plan.md` (full-duplex `epoll`/`kqueue`/IOCP per-fd waiter table, event-driven `lib/socket.grl`, `lib/chan.grl` deadlines + `select2`/`select_any`, `fs::write_atomic` `fdatasync` + dir `fsync`, `lib/dns.grl` CSPRNG txid) + full concurrency/zero-CPU/full-duplex tests.
- **Wave 3 (Core, FFI, Net & Durable Daemon — 5 parallel workers):**
  - `w3_ffi_core`: `borg2/src/ffi/*.grl` + `borg2/src/core/*.grl`
  - `w3_net`: `borg2/src/net/{http,sse,ws,mux,tunnel}.grl`
  - `w3_durable_undo`: `borg2/src/runtime/{state_machines,durable,undo,context}.grl`
  - `w3_actor_subagent`: `borg2/src/runtime/{actor,subagent,daemon}.grl` + `bin/borgd_main.grl`
  - `w3_relay`: `borg2/src/bin/relay_main.grl` (E2E relay + DPoP + APNs/FCM push-wake + WS)
- **Wave 4 (Providers, Tools, CUA, Dictation & Extensions — 5 parallel workers):**
  - `w4_providers_http`: `borg2/src/providers/{auth,types,claude,openai,router}.grl`
  - `w4_provider_acp`: `borg2/src/providers/acp.grl` (generic ACP + MCP server for Gemini `agy`)
  - `w4_tools_codemode`: `borg2/src/tools/{registry,builtins,codemode,search}.grl`
  - `w4_cua_dictation`: `borg2/src/tools/{cua,dictation}.grl`
  - `w4_extensions_capture`: `borg2/src/tools/extensions.grl` + `borg2/src/bin/capture_main.grl`
- **Wave 1 (Completed & Verified Pre-Grail-0.4.0 Foundations):**
  - All 10 native C11 libraries (`native/`), unified `libborg_client` over Cap'n Proto v2 (`native/borg_client/`), and 1-RTT QR first-contact pairing (`BORG_HS_FLAG_PAIRING`, `borg_client_new_pairing`, `borg_client_pair_relay_ticket`)
  - Official Cap'n Proto v2 schema + 5 zero-dep codecs (`proto/`), live-verified against `libcapnp` and Grail `0.4.0` `stage2`
  - Shared `@borg/client` (`packages/borg-client-ts/` with `NativeBorgClient` + live `libborg_client.so` FFI bridge), C++17 JSI TurboModule + iOS/Android bindings (`mobile/modules/borg-native-client/`), Expo Router New Arch mobile app (`mobile/`), persistent Python code-mode worker (`python/`), deterministic mock provider harness (`tools/mock_providers/`), and Borg v1→v2 migrator (`tools/migrate_v1_to_v2.py`)
- **Wave 5 (TUI & CLI):**
  - `w5_tui`: `borg2/src/tui/{state,term,markdown,widgets,app}.grl` + `borg2/src/bin/borg_main.grl`
- **Wave 6 (End-to-End Integration, Stress/Chaos Verification & Main Cutover):**
  - Build all binaries via `borg2/build.sh`
  - Run full automated gates: 64-agent concurrency throughput, `SIGKILL` `pi-durable` crash recovery, `tc netem` / 500 kbps 200 ms RTT 4-lane QoS preemption, 50k-event offline snapshot resync, TUI headless PTY mouse/image/undo test, `borg capture` HUD test, Python worker leak/cancel test, and live provider smoke tests
  - Retire dead legacy Rust code & update top-level build/docs, commit and push on `origin/main`
