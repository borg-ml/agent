# Remote on slow links: measurements and choices

Performance report. [Current setup](remote-unattended-runbook.md)
works with a self-hosted relay. No public service was provisioned for these tests.

## Results with the 0.33 changes

Measured on a disposable Linux host with a native phone-mode UI harness and real v2 TLS. Numbers below count sealed application frames by direction (not TLS handshake or IP bytes). They are synthetic, not a carrier benchmark. [Setup and access choices](borg-connect.md).

| Scenario | Host → phone | Phone → host | Summary traffic |
| --- | ---: | ---: | --- |
| 500 saved sessions, unchanged, catalog change alone | 8,248 B | 648 B | zero summaries |
| Add session 501 | 8,504 B | 648 B | one 256 B summary |
| Paired phone, empty catalog, 500 rows | 138,064 B | 1,104 B | 129,000 B, paged |
| Integrated build, 501 unchanged rows, 192 kbit/s | 5,952 B | 528 B | zero summaries |

The 500-row baseline below used 463,840 B down. The catalog change alone cut unchanged downloads by **98.2%** and cold downloads by **70.2%**. The final row uses a different, restarted test host and the new settings path; it is not an exact A/B run. All cached rows were visible in 2 ms. Host confirmation took 2.26 s at 192 kbit/s and 1.96 s at 256 kbit/s. These timings use Linux `netem` inside an isolated network namespace with 100 ms delay per direction, 1,350-byte MTU, loopback and no packet loss. At 192 kbit/s with 5% random loss configured, all three further runs confirmed the catalog in 2.26–3.92 s (10 packets dropped in total). Test limits: no actual carrier radio, handoff, sleeping host or external push service.

- The phone computes its catalog fingerprint from the exact locally stored summaries, not a high-water mark. The daemon keeps eight recent fingerprints and row hashes. A hit returns only changed rows and explicit removals; an unknown fingerprint can force a full check. Interrupted reload from 168 of 501 stored rows recovered all 501. Cold pages prioritize attention and recent sessions, with a 32 KiB summary budget. Old peers keep their original protocol.
- In a separate settings fixture, repeated JSON replies measured 869 B rather than 5,236 B. Model and preference validators are independent, held in memory. Active state and pending questions stay unconditional.
- A 7,830-byte synthetic `runtime_exec` argument stream fell from 87 deltas (364,080 B) to six (17,736 B) before selective zstd compression. Back stopped detail delivery: zero of 50 hidden render deltas and no detail polling for 16.4 seconds. Approval and unread updates continued. Unfolding a successful tool card restored the exact 7,697-byte input and output on both a live view and a fresh history request. Failed, running, unsaved and approval cards are not deferred.
- Handover tests with real local sockets retained a healthy route and switched to a verified replacement on loss. A silent direct failure after wake moved to the relay in 943 ms; a stalled remembered relay yielded to direct in 665 ms. A dropped command acknowledgment did not duplicate the prompt.

## Historical baseline (0.32)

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

At the time of this baseline only the timeout fix had landed (`4abc4bf1`). The old 15 s deadline discarded a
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
  updates wins outright. Do not just enable compression on bulk: the v2
  protocol disallows it and flow control must account for the actual wire bytes.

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
