# Borg Remote unattended-host runbook

## Connect another computer

The quickest way to enable remote access on any Linux, macOS, or Windows host is:

```sh
borg up
```

`borg up` starts `borgd` if needed, enables a direct TLS 1.3 listener live
(persisted under `[remote]` in `agent.toml` without restarting `borgd` or
interrupting active sessions), installs the OS background service (`borg service
install`), checks the local listener, auto-detects Tailscale and non-virtual LAN
addresses, and prints a single-use pairing URI + QR code. Pass `--relay
wss://RELAY_HOST:PORT` if you also want relay fallback outside Tailscale/LAN, or
`borg down` to turn remote access off without stopping local sessions.

**Check off-LAN access before leaving.** A listening laptop and a successful
pairing over Wi-Fi do not prove mobile data can reach it. Run `borg remote status`
on the host. If there is no relay and only private addresses, verify Tailscale is
connected on **both** devices, the phone can see the host, and the phone's
**Connection → Routes** includes Tailscale. Turn off phone Wi-Fi, tap **Retry now**
and confirm the route actually connects. A LAN address alone needs a route back
to that network; a connected relay is an alternative. Do not expose the port to
the entire Internet or unpair just to troubleshoot a network change.

On the other computer, run:

```sh
borg connect '<borg-pair://v2/...>'
```

`borg connect` enrolls the host as a peer, verifies the live Hybrid PQC
handshake (automatically failing over across Tailscale -> LAN -> relay with no
manual CA setup needed for direct ephemeral TLS links), and prints actionable
4-stage diagnostics if the host cannot be reached. Pass `--tui` to attach a
remote TUI directly, or run tasks immediately on an idle peer host with
`borg remote run <host> "<prompt>"` (or `followup_task(target="host:<host>")`).

`borgd` also loads `[remote]` (`listen`, `relay_url`, `relay_ca`, `push_url`)
from `agent.toml` on startup; CLI flags (`borgd --relay ... --listen ...`)
override config values when supplied. `borg remote status` reports Tailscale,
LAN, direct, relay errors, paired devices, and per-peer routes; `borg remote
peers` lists enrolled peer hosts and their instances.

## Paired devices, roles, and peer capabilities

Each paired device has a role (`owner`, `operate`, `approve`, or `view`,
configurable via the `device.set_role` RPC; newly paired devices default to
`owner`). The relay forwards only devices the host has allowed, plus
first-contact connections carrying the ticket of an open pairing window; it
relays ciphertext and never decrypts it, enforces per-host client quotas, and
applies a short allowlist-sync grace window (`503`) on fresh host reconnects. A
pairing window closes when a device pairs through it or when it expires.

```sh
borg remote unpair --device <DEVICE_ID>
borg remote unpair --peer <HOST_ID>
borg remote forward <peer> [local_port:]<remote_port>   # E2E PQC TCP port forward (`list`, `stop <id>`)
borg remote handoff <peer> [--session <id>] [--cwd <dir>] [note...]
```

Revoking a device sends an authenticated fatal `UNAUTHORIZED` close on live
connections immediately and removes it from the relay's allow list. `--peer`
removes an enrolled peer host and its directory entries. Remote shell execution
from peers (`borg remote exec` / `borg.exec(..., host=...)`) is **opt-in** and
disabled by default (`borg up --allow-peer-exec` or `allow_peer_exec = true`
under `[remote]` in `agent.toml`).

## Linux unattended operation

This runbook covers a personal Linux machine that should stay reachable
through Borg Remote while unattended. With `--relay`, borgd makes an outbound
connection to the relay; it does not require an internet-facing inbound port.

## Keep borgd running

`borg service install` (also run automatically by `borg up`) installs a
platform-native background service for `borgd`:

- **Linux:** `~/.config/systemd/user/borgd.service` (`systemd --user`, `Restart=always`, and automatic `loginctl enable-linger` attempt).
- **macOS:** `~/Library/LaunchAgents/ml.borg.borgd.plist` (`KeepAlive`, `RunAtLoad`, `ProcessType=Interactive`).
- **Windows:** Zero-UAC windowless Task Scheduler task `BorgAgentDaemon` (`conhost.exe --headless`, `LogonTrigger` + 1-minute watchdog trigger, battery-safe).

Manage it with `borg service status`, `borg service restart`, and `borg service uninstall`.

When idle, borgd re-execs itself with the same arguments once its binary is
replaced (`--no-self-update` disables this; `borgd handoff` forces an immediate
handoff). Interrupted root turns auto-resume cleanly after a daemon restart or
handoff (capped at 2 consecutive automatic resumes for crash-loop safety, and
still pausing whenever a recovery approval is pending). `borg update` snapshots
`borg.db*` before replacing binaries and rolls back automatically on a failed
`--version` smoke check. Background updates follow `[updates] auto_install` and
`check_interval_hours` in `agent.toml`.

## Preflight before leaving

```sh
borgd status
borg remote status
borg remote peers
borgd doctor --json
loginctl show-user "$USER" -p Linger
df -h "$HOME"
```

Check all of the following:

- Every provider needed on the trip is signed in (`borg login PROVIDER`, or
  `borg login PROVIDER --account NAME` for a named login, including key-based providers).
- `borg remote status` shows the relay online (or the direct port) and the
  paired devices you expect.
- borgd runs under a service that restarts it; if that is a systemd user
  service, Linger is `yes`.
- `borgd doctor` finds the host identity and data directory, and the borgd
  socket answers.
- There is ample free disk space. Investigate before free space falls below
  the amount a long turn, build, and WAL checkpoint may need.

Never print the files of the config directory (`$XDG_CONFIG_HOME/borg/v2`,
`borgd --config-dir`) in logs or support messages: they hold the host identity
keys and the paired devices' PSKs. A pairing URI also carries a secret until
it expires.

## Automatic recovery contract

| Fault | Expected automatic behavior |
| --- | --- |
| The relay or the network is unavailable | borgd keeps running and reconnects to the relay with backoff from 0.5 to 30 seconds. |
| A peer host is unreachable | Outgoing peer messages stay in `peers.db` and are retried with 2- to 60-second backoff until the peer acknowledges them. |

After a network interruption, allow up to a few minutes for DNS, network
readiness, and backoff before intervening.

## Diagnose through an independent connection

If the host still shows offline, use the independently tested access path,
then run:

```sh
borgd status
borg remote status
borgd doctor
```

If borgd is not running, restart it through its service. If a device was
revoked or lost its credentials, pair it again with a fresh `borg remote pair`
URI. Do not copy a pairing URI or key file through chat or place it in a shell
history entry.

## Disk and database recovery

Start with read-only checks:

```sh
df -h "$HOME"
du -sh "${XDG_DATA_HOME:-$HOME/.local/share}/borg/v2/borgd"
borgd doctor --json
```

Do not delete or hand-edit the borgd data directory
(`$XDG_DATA_HOME/borg/v2/borgd` by default, `borgd --data-dir`; its SQLite
`journal.db`, `search.db` and `peers.db`, and `blobs/`) while borgd is running.
Stop borgd first, and copy the directory before attempting any manual repair.
A full disk is not fixed by repeatedly restarting borgd.

## Independent access and physical failures

The Borg connection cannot repair itself if the binary, user service manager,
host keys, whole network, or machine is unavailable. Before departure, test
an independent path from the actual travel laptop, preferably SSH over a
private overlay network such as Tailscale:

```sh
tailscale status
tailscale ping HOST
ssh USER@HOST
```

Test a real login and `borg remote status` over that path. Keep SSH private to
the overlay network rather than forwarding port 22 from the public internet.

Also verify that the desktop will not suspend, that firmware restores power
after an outage if desired, and that the router and machine have reliable
power. A UPS is the only automatic recovery from many short power cuts.

## Departure acceptance test

The host is ready to leave unattended only after all of these pass:

1. A paired device runs a small real turn in every provider needed on the
   trip, in every intended project directory.
2. Killing borgd produces a new borgd process through its service, and
   `borg remote status` shows the relay online again without manual repair.
3. A reboot brings borgd back with the relay online without a local login.
4. The travel laptop can reach an independent shell after the reboot.
5. Disk space and database health have comfortable margins.
