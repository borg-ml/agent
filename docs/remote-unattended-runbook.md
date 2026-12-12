# Borg Remote unattended-host runbook

## Connect another computer

Remote access is served by `borgd`, the daemon that owns every session on the
host. Start it with a relay registration, a direct listener, or both:

```sh
borgd --relay wss://RELAY_HOST:PORT --listen HOST:PORT
```

`--relay` registers at a `borg-relay` over WSS (`--relay-ca` names a CA bundle
for a private relay). `--listen` opens a direct TLS 1.3 listener for a LAN or
Tailscale address, with a self-signed ML-DSA-65 certificate unless
`--tls-cert` and `--tls-key` are given. The borgd that `borg` starts on demand
has neither, so Borg Remote is off until you start borgd this way.

Then pair each device:

```sh
borg remote pair
```

It prints a single-use `borg-pair://v2` URI and its QR code (`--relay URL`
overrides the relay it names; `--ttl SECS` the window, 600 seconds by default
and at most 3600). Scan it with the Borg app, or run `borg --pair <uri>` on the
other computer. To make another borgd a peer host for cross-host agent
messaging, run `borg remote enroll <uri> --name "My laptop"` there instead.

`borg remote status` prints the host ID, the relay and whether it is online,
the direct port, and the number of paired devices and peers; it says remote
access is off when borgd has neither a relay nor a listener.
`borg remote peers` lists the peer hosts and their instances.

## Paired devices

Every paired device can control this host. The relay forwards only devices the
host has allowed, plus first-contact connections that carry the ticket of an
open pairing window; it relays ciphertext and never decrypts it. A pairing
window closes when a device pairs through it or when it expires.

```sh
borg remote unpair --device <DEVICE_ID>
borg remote unpair --peer <HOST_ID>
```

Revoking a device ends its live connections at once and removes it from the
relay's allow list. `--peer` removes an enrolled peer host and its directory
entries.

## Linux unattended operation

This runbook covers a personal Linux machine that should stay reachable
through Borg Remote while unattended. With `--relay`, borgd makes an outbound
connection to the relay; it does not require an internet-facing inbound port.

## Keep borgd running

borgd runs until SIGINT/SIGTERM and has no idle exit, but Borg installs no
service: nothing restarts it after a crash, logout or reboot. Run it under your
own login service (for example a systemd user service with lingering enabled)
with the `--relay` or `--listen` options above.

When idle, borgd re-execs itself with the same arguments once its binary is
replaced (`--no-self-update` disables this; `borgd handoff` forces it,
interrupting running turns). Background updates follow `[updates]
auto_install` and `check_interval_hours` in agent.toml.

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

- Every provider needed on the trip is signed in (`borg login PROVIDER`).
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
