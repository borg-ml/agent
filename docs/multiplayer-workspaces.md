# Multiplayer workspaces

Status: implementation contract

## Product model

Borg is multiplayer infrastructure for humans and agents. A workspace is the
shared durable unit. Humans, agents, automation, and execution hosts attach to
the same workspace and consume the same ordered event stream from CLI or web.

An execution session is not an identity and a chat thread is not a workspace.
A participant can outlive many sessions, use more than one client, and take
part in more than one thread.

## Authorities

Each kind of fact has exactly one durable authority:

| Fact | Authority |
| --- | --- |
| Shared authored content and coordination | workspace event stream |
| Provider turns, tool calls, approvals, usage | session event stream |
| Current participant access | workspace membership projection |
| Message admission for one recipient | message delivery projection |
| Ephemeral online state | renewable presence lease |
| Local process control | attached execution host |

The session journal remains the complete execution transcript; workspace
events reference session IDs and sequences instead of copying tool deltas.

## Stable identities

`Participant` is the shared identity envelope:

- `human`: authenticated user or explicitly invited teammate;
- `agent`: persistent logical teammate that may have many execution sessions;
- `service`: trusted automation or integration.

Every authored event records an immutable `author_participant_id`. Display
names, avatars, providers, models, and presence are mutable projections and
must never replace authorization identity.

An agent's participant ID is created when the agent joins the workspace. A
restart creates or resumes a session attached to that participant; it does not
create a new teammate.

`ExecutionHost` is separate from participant identity. Local laptops, shared
machines, and cloud workers advertise capabilities and hold expiring presence
leases. A participant may request work on a host only within both its
membership authority and the host's granted capability scope.

## Ordered event envelope

Every committed workspace event has:

- globally unique event ID;
- workspace ID;
- monotonically increasing workspace sequence;
- immutable author participant ID;
- client idempotency key scoped to `(workspace, author)`;
- typed payload and schema version;
- server commit time and optional causal event ID.

The append transaction allocates a sequence and persists the event atomically.
Repeating the same idempotency key returns the original event. Reusing the key
with a different payload is a conflict. Consumers replay after a cursor and
then subscribe; reconnecting cannot create a gap between backfill and live
delivery.

## Messages and threads

A message has one body, one author, and one immutable audience. It may start a
thread or reply to an earlier message. Mentions are structured participant
references, not reparsed display text.

Audience forms:

- whole workspace;
- explicit participants;
- role or group;
- direct message.

The workspace timeline is not a mandatory group chat. Workspace broadcasts are
rendered on the shared timeline, work/artifact threads are rendered with their
subject, and direct messages appear only in the participants' private inboxes.
All three use the same ordered envelope and delivery machinery so identity,
restart recovery, and references remain consistent. A participant can
explicitly promote a useful direct-message result into a shared thread; Borg
never does so implicitly.

Agent collaboration tools are address adapters over this same machinery:

- `/root/...` addresses a member of the current in-memory team and preserves
  the immediate wake/steer fast path;
- `session:<UUID>` addresses any session owned by the local borgd, including
  another team or project workspace;
- `list_instances` discovers agents on this host and on paired peer hosts,
  with their host IDs, working directories and open windows (`attached: true`
  lists only sessions open in a window; `query` also matches titles and
  working directories);
- `participant:<UUID>` addresses an instance returned by `list_instances`;
- `broadcast_team` sends to every other member of the caller's team rather
  than only its children.

Local agents owned by the same borgd can message one another without joining
each other's projects. Across machines, agents on paired peer hosts can
discover and message one another without sharing a project workspace. A direct
message grants no access to either project's history or files. Broadcasts
remain team-scoped. Every successful send returns the message ID
(`broadcast_team` returns the count and IDs). A peer send also reports whether
it was dispatched at once or queued offline; neither is proof of recipient
delivery.

Visibility and delivery are different. Visibility determines who may read a
message. The delivery mode records how the recipient agent should admit it:

- `steer` (default): push into the active turn at the next step boundary;
- `queue`: hold until the recipient's next turn reads its inbox;
- `wake: true` (with either mode): also start an idle recipient.

Delivery state is per recipient and only moves forward: local team messages go
from queued to delivered to acknowledged; peer messages go through pending,
relayed, admitted, and acknowledged, or end as failed or recalled while still
in flight. Inbound peer messages are admitted at most once per message ID, even
across process restart.

## Shared work

**Local project work is available now.** Use `borg project` in a checkout, or
`/project` in an open desktop or terminal session. In desktop chat you can
also open **Project work** with Ctrl+Shift+P. Use `R` to fetch fresh results,
Enter for details, and left/right to page. `/project help` shows the syntax.

```sh
borg project add "Preserve a loaded belt" --id LINE-1 --priority 0 --area factory \
    --acceptance "Item counts and endpoints survive two reloads"
borg project list --ready
borg project claim LINE-1 --rev 1
borg project submit LINE-1 --rev 2 --note "Patch ready; check both endpoints"
borg project show LINE-1 --json
borg project verify LINE-1 --rev 3 --evidence "Cold reload, two runs, identical inventory"
borg project history LINE-1
```

A board belongs to the canonical main checkout on one host. Linked worktrees
and subdirectories share it. A directory outside Git uses its own canonical
path. No name matching, remote URL matching, checked-in instructions, or
peer replication is involved. Unsupported Git pointers (including detached
administrative directories) fail rather than guessing. Moving a repository
does not migrate its board; reusing a path reuses its board. Use `--project PATH`
for one operation, or `/project bind /absolute/path` to pin this thread and its
subagents, even from a home session. `/project unbind` goes back to the session
directory. Binding does not change cwd, start turns or grant filesystem access.

The CLI (no daemon required) and `borgd` use the same local `projects.db` in
the daemon data directory. Use `--data-dir DIR` with custom daemon paths.
Back up this SQLite database alongside the session data. The database keeps
all revisions, and `history` shows the most recent 50 for one ID. The board
is independent of the session goal and the ordered `/plan`. Replanning,
archiving or restarting never discards claims or reopens work.

- Agents call `get_project_work` (list/show/history) and `project_work` (one
  action). Agent mutations are attributed to the actual session. Scouts can
  only inspect. A path override by an agent requires full access.
- `claim` requires an open task with verified prerequisites. Set dependencies
  by ID (`--depends-on A,B`), not by title. Priorities run from 0 to 3.
  Every change to an existing task checks `expected_revision` (`--rev`) and
  ownership in the same transaction. Read again if a change is refused.
- A claimant can hand off to another non-scout in the team via `handoff`
  with `target` and a note, or `release` for another thread to claim. Send a
  message separately to notify or wake the recipient. `recover` is an explicit
  human action with a reason for an abandoned claim, never a timer.
- `block` releases the claim and records a reason. `submit` means review,
  not done. `verify` needs evidence and a different session or human reviewer.
  `reopen` and `retire` take a reason. Nothing deletes the previous revision.

## Autonomous teams

Autonomous teams are a configurable topology over normal participants and work
events. They are not a separate agent runtime.

A useful preset is:

- one high-reasoning director owns decomposition, assignment, review,
  synthesis, and the team budget;
- low-cost workers execute bounded work items concurrently;
- workers report completion, uncertainty, blockers, and evidence into the
  workspace;
- the director may clarify, retry, reassign, or spawn a temporary
  high-reasoning specialist;
- stop conditions bound time, tokens, cost, failures, and fan-out.

Core policy is provider-neutral. Provider, model, reasoning effort, permission
mode, concurrency, budgets, retry limits, and escalation thresholds are
configuration. An `xhigh` Codex director with `low` Codex workers is a preset,
not a protocol requirement.

Escalation is explicit and durable. A worker reports a reason such as missing
authority, ambiguous acceptance criteria, repeated failure, low confidence,
security risk, or budget pressure, together with evidence and the work item
cursor. The director decides whether to answer, change scope, grant authority,
or start a specialist. This makes autonomous execution inspectable instead of
hiding coordination in prompts.

## Authorization

Workspace roles are capability sets, not presentation labels. The built-in
roles are owner, administrator, editor, contributor, and viewer. Agent/service
members receive explicit roles and may be further restricted to assigned work,
hosts, paths, tools, budgets, and approval modes.

Required checks:

1. authenticate the acting human, service credential, or host;
2. resolve the durable participant represented by that credential;
3. verify active workspace membership and required capability;
4. validate payload references are visible in the same workspace;
5. persist immutable actor and approval provenance.

The client cannot choose an arbitrary `author_participant_id`. Server-side
credentials and session attachment determine it.

## Local and peer synchronization

The same cursor protocol serves local CLI, remote CLI, and web:

1. attach using workspace, participant, client, and optional host identity;
2. send idempotent commands carrying the last observed sequence;
3. replay events after the local cursor;
4. renew presence and host capability leases;
5. receive live events and advance durable read/delivery cursors;
6. reconnect from the last committed cursor.

Workspaces use the local borgd journal (SQLite under `borgd --data-dir`) as
authority; Borg never silently merges two writable authorities with the same
workspace ID.

Paired peer hosts exchange directories and messages over the same Hybrid PQC
tunnel as any client, through a `borg-relay` or a direct TLS listener; the
relay never sees plaintext. Outbound messages are persisted to
`<data_dir>/peers.db` before any send and retried with 2- to 60-second backoff
until the peer acknowledges them; receivers deduplicate by message ID.

Both hosts must be paired for remote discovery: `borg remote pair` on one
prints a `borg-pair://v2` URI that `borg remote enroll` accepts on the other.
Peer directory entries can be stale or offline; a successful enqueue is not an
acknowledgement.

Execution is disposable; coordination is durable. Workers, sandboxes,
worktrees, containers, and cloud hosts may be ephemeral, but their lifecycle,
authority, costs, approvals, reports, and published outputs are committed to
the workspace. Memory-only autonomous teams are not a supported durability
mode.

## Extension surface

Extensions may add typed workspace payloads, views, coordination policies,
tools, hooks, and participant groups. They register versioned schemas and
reducers. Unknown event payloads remain replayable and visible as unsupported;
they must not corrupt the core projection.

Extensions cannot bypass membership checks, forge authorship, mutate committed
audiences, weaken delivery idempotency, or obtain host capabilities not granted
by the user.

Blu workflows consume the normal participant directory and message tools. They
may choose routing policy or compose communication with work events, but they
do not own a separate inbox, relay, cursor, or delivery state machine.

### Capability composition

Optional subsystems are explicit session capabilities rather than build-time
assumptions. `multiplayer`, `subagents`, `autonomous_team`, `shared_work`,
`presence`, `cloud_sync`, and `web_relay` can be configured under
`[capabilities]` in `agent.toml`. Disabling a parent capability cascades to its
dependents:

- `subagents = false` also makes autonomous teams inactive;
- `multiplayer = false` disables shared-work collaboration and presence; private
  todo storage remains part of the core agent;
- `cloud_sync = false` also makes the web relay inactive.

The core local agent, journal, goal/plan tools, replay, authorization, and
provider adapters continue to work. Private plans use the same work model without
starting discovery, broadcasts, or a second task store. borgd applies the
effective set to extensions: a package whose `required_capabilities` names a
disabled capability stays inactive. The flags do not otherwise switch off
built-in tools or peer messaging.

Borg has no telemetry capability and collects no usage data.

## Verification matrix

Completion requires boundary-level tests for:

- concurrent append produces a gap-free sequence;
- idempotent retry returns the original event and conflicting retry fails;
- human, agent, and service authors round-trip without losing identity;
- audience and membership prevent unauthorized replay;
- one message has independent delivery outcomes for two recipients;
- steer delivery survives tool/model transitions and process restart;
- recall succeeds only before admission;
- director delegates to low-cost workers, receives reports, escalates a blocked
  item to a specialist, and respects team budget/concurrency/stop policies;
- two human clients plus several agents converge after disconnect/reconnect;
- local and cloud hosts retain explicit approval and execution provenance.

## Remote agent inbox

Cross-host agent messages arrive over the peer link into the same team inbox
as local agent messages. Sender, message, and reply identities survive replay;
peer messages are not human prompts and never become editable pending input.
Human-authored remote chat retains its normal prompt controls.

Peer links sync automatically. To refresh discovery now, run:

```sh
borg remote sync
```

This asks every online peer for its directory; it does not take over a session,
invoke a provider, or restart agents.

`borg remote sync --send-pending` also replays every in-flight outgoing peer
message now. Receivers deduplicate by message ID, so previously accepted
messages are not duplicated. Default sync does not resend.

## Notifications and explicit wake requests

`send_message` delivers an attributed agent notification by default, including
child reports to `/root`. It does not start an idle recipient. Use
`send_message` with `wake: true`, or `followup_task`, to request a new turn.

Stop cancels the current turn; later explicit wake requests can start another turn.
Goal pause state remains durable across session reloads.

Incoming messages appear as read-only **Agent message** entries with their sender
and full body, even while the recipient is stopped. Receipt is independent of
provider admission and never adds text to editable human Pending Input.
