# Optional native session browser (Linux)

`borg ui` runs `borg-ui` next to `borg`. No SDL installation is needed for
`borg`, the TUI or `borgd`. With the normal Borg build prerequisites and
`native/dist/lib` in place, install SDL3 development files and build this
one extra binary from the repository root:

```sh
work=$(mktemp -d)
git clone --revision=d8758b1452e279503ae8c671599b30f153dabf53 \
  https://github.com/sashaduke/grail-ui.git "$work/grail-ui"
borg/tools/build.sh build --module-root "$work/grail-ui/src" \
  -o borg/build/borg-ui borg/ui/borg_ui.grl
borg/build/borg ui
```

For an installed Borg, install only `borg/build/borg-ui` alongside a matching
`borg` and `borgd`. The launcher starts the local daemon if needed. Use
Up/Down to select across pages, Enter or click to resume, Esc to exit.
The highlight selects a preview; LIVE marks the actual subscription.
Switching unsubscribes the old session and focuses the new one. The v2 client
keeps snapshots and sequence numbers in memory for the life of the window.

This slice shows local unarchived session summaries, not a transcript or a
composer. Use the terminal client for conversation. Temporary SDL text shows
non-ASCII characters as `?`; the client keeps the original UTF-8.
