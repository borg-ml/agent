# Optional native session browser (Linux)

`borg ui` runs `borg-ui` next to `borg`. No SDL installation is needed for
`borg`, the TUI or `borgd`. With the normal Borg build prerequisites and
`native/dist/lib` in place, install SDL3 and HarfBuzz 15.2
(including `harfbuzz-raster`) development files and build this
one extra binary from the repository root:

```sh
work=$(mktemp -d)
git clone --revision=cd8859f62189436cc3a1d84ead2644e479244426 \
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
Use the TUI for tools, approvals and sending messages.

Set `BORG_UI_FONT` to a trusted outline font file to override Adwaita Sans
or DejaVu Sans. Wrapping currently handles left-to-right text. Unsupported
glyphs show the font's missing-glyph box. The v2 client uses an in-memory
cache. Switching unsubscribes the old session and focuses the new one.
