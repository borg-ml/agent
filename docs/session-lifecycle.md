# Session lifecycle

Borg separates a durable session from any terminal displaying it. One local
daemon, `borgd`, owns every session: provider model access, turn execution,
tools, and subagents. `borg` terminals and paired remote clients are viewers
and command clients; they are not the lifetime owner.

## Closing and attaching views

Starting `borg` connects to the local `borgd` socket
(`$XDG_RUNTIME_DIR/borg/borgd.sock`), starting the sibling `borgd` binary when
the socket does not answer, then creates or resolves a session and attaches the
terminal. `borg resume` can attach another terminal to the same session.

Closing one view only detaches that view. An active turn and its subagents
continue, and another attached view keeps receiving durable events. `/quit`
closes the current view; use the explicit stop or interrupt controls when the
intent is to stop work.

## Daemon lifetime

`borgd` runs until it receives SIGINT or SIGTERM; it does not exit when its
sessions go idle. When its binary is replaced (for example by `borg update`), it
re-executes the new binary once it is idle, so installing a binary does not
interrupt running work. `borgd handoff` (or `borg update --force`) restarts it
on the new binary immediately and interrupts running turns;
`borgd --no-self-update` disables the idle re-exec.

## Storage and recovery

Session events are stored in SQLite under `$XDG_DATA_HOME/borg/v2/borgd`
(`borgd --data-dir` changes it), separately from configuration in
`$XDG_CONFIG_HOME/borg/v2` (normally `~/.config/borg/v2`). A viewer
can reconnect after a frontend crash. If `borgd` itself crashes, the current
provider call may fail, but the durable session remains available when `borgd`
starts again.

For project-oriented resume behavior and shared workspaces, see
[`multiplayer-workspaces.md`](multiplayer-workspaces.md).
