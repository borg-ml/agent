# Native remote sessions

Laptop-to-PC attachment can use the existing Borg terminal interface over SSH,
without exposing Borg's local control socket.

On the PC, leave `borgd` running. From the laptop, attach to a session with:

```sh
ssh -t pc.example 'borg resume'
ssh -t pc.example 'borg resume SESSION_UUID'
```

Either command runs the Borg TUI on the PC through an SSH PTY. `borg resume`
opens the latest session (or the given one) through the PC's `borgd` on its
local Unix socket; `/resume` lists the others. Closing the SSH client detaches
that view without stopping the session.

This route covers the important operational properties:

- Authentication, host verification, encryption, and optional hardware keys
  remain SSH's responsibility.
- Reconnecting repeats `borg resume SESSION_UUID`; the durable store restores
  missed events.
- Terminal latency is one SSH stream with no browser rendering layer.
- PTY resize messages keep the remote Borg viewport synchronized with the
  laptop terminal.
- The PC remains the sole session owner and filesystem authority, avoiding a
  split-brain replicated session store.

The main limitation is local clipboard image capture: the Borg process runs on
the PC, so direct clipboard APIs see the PC clipboard. Bracketed text paste and
OSC 52 copy continue to cross SSH.

For phone and other-computer access without SSH, Borg Remote v2 pairs a device
with `borg up` / `borg pair` (a `borg-pair://v2` URI + QR code, or Taildrop via
`borg pair --to <device>`) and connects over a direct TLS 1.3 listener
(`borgd --listen`) or a `borg-relay` tunnel. Use the native
[Android / iOS app](../borg/phone/README.md) on phones, or `borg connect`,
`borg remote forward`, and `borg remote handoff` between computers.
`borg remote status` lists paired devices and `borg remote unpair` revokes one
immediately; see the [unattended-host runbook](remote-unattended-runbook.md).
The Unix control socket stays local-only; exposing it over TCP would weaken the
single-owner trust boundary.
