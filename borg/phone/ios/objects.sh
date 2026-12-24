#!/usr/bin/env bash
# Compiles the app's Grail code for iOS on any host: borg/phone/ios/objects.sh OUT ios-aarch64|ios-simulator-aarch64
# Needs GRAIL_HOME, GRAIL_BIN and GRAIL_UI_DIR; OUT is build.sh's OBJECTS.
set -euo pipefail
out=$(mkdir -p "$1" && cd "$1" && pwd); target=$2
repo=$(cd "$(dirname "$0")/../../.." && pwd); borg=$repo/borg
client=(); for d in client core ffi; do client+=(--module-root "$borg/src/$d"); done
roots=(--module-root "$borg/ui" "${client[@]}" --module-root "$borg/src/net" --module-root "$borg/src/tui")
for d in src access/src text/src; do roots+=(--module-root "$GRAIL_UI_DIR/$d"); done
build() { # NAME ROOT ARGS...
    "$GRAIL_BIN" build --staticlib --target "$target" "${@:3}" -o "$out/$1.a" "$2"
    bash "$repo/native/build-macos.sh" prepare "$out/$1.a.o" "$out/$1.o"
    rm -f "$out/$1.a" "$out/$1.a.o" "$out/$1.a.s"
}
build borg_client "$borg/src/client/borg_client.grl" "${client[@]}"
build borg_ui "$borg/ui/borg_ui.grl" "${roots[@]}"
