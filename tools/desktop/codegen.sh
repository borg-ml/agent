#!/usr/bin/env bash
# Linux host: compile Grail natively for a desktop target. macOS SDK linking
# and Windows DLL builds happen on the corresponding native runners.
set -euo pipefail
cd "$(dirname "$0")/../.."
. borg/tools/grail-toolchain.sh
target=$1
out=$2
mkdir -p "$out"
out=$(cd "$out" && pwd)
gui_dir=${GRAIL_UI_DIR:-$PWD/.grail-ui}
if [[ ! -d $gui_dir/src && -d $HOME/grail-ui/src ]]; then
  gui_dir=$HOME/grail-ui
fi
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
src=$tmp/src
cp -RL borg/src "$src"
has_ui=0
if [[ -f borg/ui/borg_ui.grl && -d $gui_dir/src ]]; then
  has_ui=1
  cp -RL borg/ui "$tmp/ui"
  mkdir -p "$tmp/grail-ui/access" "$tmp/grail-ui/text"
  cp -RL "$gui_dir/src" "$tmp/grail-ui/src"
  cp -RL "$gui_dir/access/src" "$tmp/grail-ui/access/src"
  cp -RL "$gui_dir/text/src" "$tmp/grail-ui/text/src"
  python3 tools/desktop/inline-client.py "$src" "$tmp/ui"
else
  python3 tools/desktop/inline-client.py "$src"
fi
case $target in
  windows-*)
    if [[ $has_ui == 1 ]]; then
      python3 tools/desktop/windows-imports.py "$src" "$tmp/ui" "$tmp/grail-ui"
    else
      python3 tools/desktop/windows-imports.py "$src"
    fi
    ;;
  macos-*)
    # The driver always requests a final link. Preserve its object instead,
    # remapping only Grail's libc calls before the native link.
    export GRAIL_LINKER=$tmp/save-object
    cat >"$GRAIL_LINKER" <<'LINK'
#!/usr/bin/env bash
set -eu
for input in "$@"; do
  if [[ $input == *.o ]]; then exec bash native/build-macos.sh prepare "$input" "$MACH_OBJECT"; fi
done
exit 1
LINK
    chmod +x "$GRAIL_LINKER"
    ;;
  *) exit 2 ;;
esac
args=()
for root in "$src"/*/ "$GRAIL_HOME/lib"; do args+=(--module-root "$root"); done
ui_args=("${args[@]}")
if [[ $has_ui == 1 ]]; then
  ui_args+=(--module-root "$tmp/ui"
            --module-root "$tmp/grail-ui/src"
            --module-root "$tmp/grail-ui/access/src"
            --module-root "$tmp/grail-ui/text/src")
fi
pids=()
build_one() {
  local name=$1 entry=$2
  shift 2
  echo "Building $name for $target"
  case $target in
    windows-aarch64)
      # Clang assembly dominates the ARM64 build. Each invocation owns its intermediates.
      bash tools/desktop/windows-arm64.sh "$out/$name.exe" "$entry" "$@" &
      pids+=("$!")
      ;;
    windows-x86_64)
      "$GRAIL_BIN" build --target "$target" --no-debug-info "$@" -o "$tmp/$name.exe" "$entry"
      mv "$tmp/$name.exe" "$out/"
      ;;
    macos-*)
      export MACH_OBJECT=$out/$name.o
      "$GRAIL_BIN" build --target "$target" --no-debug-info "$@" -o "$tmp/$name" "$entry"
      test -s "$MACH_OBJECT"
      ;;
    *) exit 2 ;;
  esac
}
for pair in borg:borg_main borgd:borgd_main borg-relay:relay_main; do
  build_one "${pair%:*}" "$src/bin/${pair#*:}.grl" "${args[@]}"
done
if [[ $has_ui == 1 ]]; then
  build_one borg-ui "$tmp/ui/borg_ui.grl" "${ui_args[@]}"
fi
for pid in "${pids[@]}"; do wait "$pid"; done
