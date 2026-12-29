# Remote on slow links: measurements and choices

Decision note, not a setup guide. [Current setup](remote-unattended-runbook.md)
works with a self-hosted relay. No public service was provisioned for these tests.

## What the phone pays for

Measured on Borg `6a04741b` and `4abc4bf1` with a disposable daemon, synthetic
sessions with short titles and no history, and a Linux harness driving the native
phone session browser over loopback TLS. This is not a physical phone, carrier
trace or production traffic distribution. The daemon counted v2 frame lengths
by direction and kind; a separate shaper counted TLS stream bytes, including
handshakes but not TCP/IP overhead. Do not compare the two as the same metric.

**Returning to the list without opening a chat.** Repeating the same connection
on an unthrottled link (2.3 s window, paired identity, in-memory cache):

| Sessions | Host → phone, frame bytes | Of which summaries | Of which bulk replies | Phone → host |
| ---: | ---: | ---: | ---: | ---: |
| 1 | 9,320 | 256 | 8,624 | 584 |
| 100 | 99,344 | 25,800 | 73,104 | 584 |
| 500 | 463,840 | 129,000 | 334,400 | 584 |

On Hello, [`rt_daemon`](../borg/src/runtime/rt_daemon.grl) sends a summary
for every top-level session. On Welcome, [`ui_sessions`](../borg/ui/ui_sessions.grl)
also requests `sessions.list` to reconcile extra fields, permissions and deletions.
The JSON list alone was about 319 KB before framing in the 500-row test. Bulk
also includes settings and usage. Removing either list blindly loses information.

**Slow link, 500 unchanged sessions, populated SQLite cache.** At 256 kbit/s,
200 ms added RTT and no packet loss, the client had all cached rows after 18 ms,
yet still received 463,840 frame bytes. Reconciliation finished after 16.0 s.
Cached display and confirmation from the host are different milestones.

At **192 kbit/s** with the same RTT, counting TLS stream bytes in a fixed 33 s window:

| Client / experiment | Host → phone | Phone → host | List confirmed from start |
| --- | ---: | ---: | ---: |
| Before timeout fix | 771,484 | 7,255 | Not within 33 s |
| Restart deadline on contiguous progress | 482,190 | 7,065 | 20.9 s |
| Same fix, fresh daemon for comparison | 482,158 | 7,065 | 20.9 s |
| Simulated unchanged reply on that daemon | 23,956 | 7,063 | 2.1 s |

Only the timeout fix landed (`4abc4bf1`). The old 15 s deadline discarded a
partially received list, then queued another full request. The new deadline
moves only when a valid chunk adds contiguous bytes. Size and retry limits remain.

For the last row, the test verified the host's 500 rows were unchanged, suppressed
initial summaries and substituted a 59-byte success/unchanged response retaining
the permission hint. Settings, usage, liveness and authentication still ran.
**95% less download is a best case**, not a working cache validation protocol.
A real version needs version negotiation, a per-device cursor, deletion records,
permission changes, and a bounded snapshot fallback after gaps or cache loss.

**Leaving a chat.** A synthetic provider streamed 7,830 bytes of tool arguments
in 96-byte fragments every 65 ms. Visible and unfocused runs each produced 87
render deltas totaling **364,856 frame bytes**. `on_tool_call_args_delta` replaces
the growing tool card repeatedly. The test stresses this pattern; normal prose
and short tool calls differ.

- Unfocus alone: **385,424** total host → phone frame bytes over 11 s.
- Experimental `UnsubscribeSession` at unfocus: **1,792** bytes including state
  and summaries. Reopening cost **10,752** bytes and restored the three finished
  blocks. This was an isolated client experiment, not a shipping behavior change.
- Estimating zstd level 3 per visible delta over 512 bytes, keeping only smaller
  results, would reduce those 364,856 bytes to **58,071**. Not transmitting hidden
  updates wins outright. Do not just enable compression on bulk: the current
  protocol disallows it and flow control must account for the actual wire bytes.

## Reaching a machine without installing a VPN

1. **Recommended: opt-in Borg-hosted relay, no account required.** Enable Remote,
   scan a one-use QR, approve the named device, and test the relay path even on
   home Wi-Fi. Both devices connect outbound over WSS on 443. Keep Borg's
   authenticated end-to-end sessions; the relay forwards opaque traffic but
   still sees connection metadata and volumes. Provide device revocation, short
   pairing windows, abuse limits, and minimal metadata retention. Requires
   service uptime, regional capacity, egress funding and a privacy policy.
2. **Optional signed-in fleet.** Sign in once per device to discover all linked
   machines, then authorize each new device with an existing trusted device.
   Reuse the same transport. Easier for many hosts, but adds account recovery,
   device-directory privacy and availability dependencies. Account sign-in
   alone should not grant filesystem access. Managed tunnels like T3's are an
   alternative if browser access is essential, not a prerequisite for native apps.
3. **Own relay.** Keep `borg up --relay wss://RELAY_HOST:PORT` for teams or
   personal deployments with a reachable, trusted TLS endpoint. No VPN needed
   on the phone, but someone runs the service. LAN-only remains a private option,
   not a promise of cellular access. Direct peer-to-peer traversal could reduce
   relay bills later; carrier NAT and restrictive networks still need a fallback.

The existing [relay integration test](../tests/test_borg_multibin_e2e.py)
(`RelayPairingTest`) passed with a local WSS relay, QR-only bootstrap, a live
turn, SQLite reopen, ticketless reconnect and a second turn. This does **not**
test public infrastructure or real cellular handover. Today a LAN-only pairing
may need a fresh QR to learn a new relay. Don't silently publish a host.

## Implementation order independent of hosting

1. **Stop paying for hidden work.** Unsubscribe from detail when returning to the
   list; keep summaries, urgent approvals, questions, turn state and push wakeups.
   Reopen from the last durable cursor. Verify backgrounding, uploads, unread
   counts, reconnect and multiple devices before changing the default. Coalesce
   transient tool previews before numbering events, append only changed text,
   and fetch output, diffs and full media on expansion. Never defer what a
   user needs to make an informed approval.
2. **Send one versioned list.** Atomically persist rows and cursor. Resume from
   an epoch and revision, with changed fields and explicit removals. For a cold
   open, prioritize recent rows and items needing attention, page older rows
   by byte budget. Validate settings and model catalogs separately. Keep the
   existing path for older peers. Reserve bandwidth for input, cancel and approvals.
3. **Make network changes uneventful.** Extend the [last-good route and 600 ms
   fallback](../borg/src/client/client_link.grl). On Wi-Fi loss, try the relay
   immediately. When LAN returns, verify it before closing a working route;
   resume the same cursor and never deliver an outbox item twice. Show cached
   work immediately and distinguish queued, delivered, reconnecting and offline.
   A sleeping laptop cannot execute work; offer an always-on host rather than
   implying a relay fixes sleep. Confirm route updates through a trusted device.
4. **Gate regressions on bytes, not just wall time.** Measure both directions
   for cold and warm starts, a single edit, lost connections, hidden chats and
   large tools. Include 192/256 kbit/s, high latency, loss and Wi-Fi-to-cellular
   handover. Initial targets: under 16 KiB of application frames for an unchanged
   500-row resume, zero hidden render deltas, no duplicate prompt or missed approval.

## References

- T3 Code `main` at [`e1da1463`](https://github.com/pingdotgg/t3code/blob/e1da14635ff4d3867a4ba4fb4150f7edbb0ef9ae/docs/user/remote-access.md):
  [account broker vs tunnel data path](https://github.com/pingdotgg/t3code/blob/e1da14635ff4d3867a4ba4fb4150f7edbb0ef9ae/docs/internals/06_t3-connect.md),
  [route switching](https://github.com/pingdotgg/t3code/blob/e1da14635ff4d3867a4ba4fb4150f7edbb0ef9ae/packages/client-runtime/src/connection/supervisor.ts),
  [incremental sidebar](https://github.com/pingdotgg/t3code/blob/e1da14635ff4d3867a4ba4fb4150f7edbb0ef9ae/apps/server/src/orchestration-v2/ShellStream.ts),
  [bounded replay](https://github.com/pingdotgg/t3code/blob/e1da14635ff4d3867a4ba4fb4150f7edbb0ef9ae/apps/server/src/orchestration-v2/ThreadStream.ts),
  [on-demand command output and transfer budgets](https://github.com/pingdotgg/t3code/blob/e1da14635ff4d3867a4ba4fb4150f7edbb0ef9ae/docs/internals/16_performance-regressions.md).
- [Claude Code Remote Control](https://code.claude.com/docs/en/remote-control):
  continue a local session and recover from interruptions while the host runs.
- [Codex on mobile](https://openai.com/index/work-with-codex-from-anywhere/):
  relay-backed access across machines, full thread context and approvals.
