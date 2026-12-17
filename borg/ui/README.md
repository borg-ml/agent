# Optional native session browser (Linux)

`borg ui` runs `borg-ui` next to `borg`. No SDL installation is needed for
`borg`, the TUI or `borgd`. With the normal Borg build prerequisites and
`native/dist/lib` in place, install SDL3 and HarfBuzz 15.2
(including `harfbuzz-raster`) development files and build this
one extra binary from the repository root:

```sh
work=$(mktemp -d)
git clone --revision=9eb139e416aa7a3ecc337a6c045d9fa3d18165a0 \
  https://github.com/sashaduke/grail-ui.git "$work/grail-ui"
borg/tools/build.sh build --module-root "$work/grail-ui/src" \
  --module-root "$work/grail-ui/text/src" -o borg/build/borg-ui borg/ui/borg_ui.grl
borg/build/borg ui
```

For an installed Borg, install only `borg/build/borg-ui` alongside a matching
`borg` and `borgd`. The launcher starts the local daemon if needed. Use
Select with Up/Down and open with Enter or click. Escape returns to the
session list or quits. Scroll with Up/Down, Page Up/Down or the wheel;
End follows new messages. Only user and assistant text is shown so far.
Enter sends the draft (or steers a running turn); Ctrl+. stops that turn.
The composer accepts one paragraph up to 4096 UTF-8 bytes. Use Ctrl+A/C/X/V
for selection and clipboard, Shift+Left/Right to extend, and click to place
the caret. Drafts are per session, in memory only, and clear on acknowledgement.
If delivery is unknown after a disconnect, inspect the transcript before
resending. Use the TUI for tools, approvals, attachments and new sessions.

Set `BORG_UI_FONT` to a trusted outline font file to override Adwaita Sans
or DejaVu Sans. Wrapping currently handles left-to-right text. Unsupported
glyphs show the font's missing-glyph box. The v2 client uses an in-memory
cache. Switching unsubscribes the old session and focuses the new one.
