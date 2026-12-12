#!/usr/bin/env bash
# Linux host: compile Grail natively for a desktop target. macOS SDK linking
# and Windows DLL builds happen on the corresponding native runners.
set -euo pipefail
: "${GRAIL_BIN:?Set GRAIL_BIN to the pinned, patched compiler}"
: "${GRAIL_HOME:?Set GRAIL_HOME to the compiler checkout}"
cd "$(dirname "$0")/../.."
target=$1
out=$2
mkdir -p "$out"
out=$(cd "$out" && pwd)
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
src=$tmp/src
cp -RL borg/src "$src"
python3 tools/desktop/inline-client.py "$src"
case $target in
  windows-*) python3 tools/desktop/windows-imports.py "$src" ;;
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
pids=()
for pair in borg:borg_main borgd:borgd_main borg-relay:relay_main; do
  name=${pair%:*}
  entry=$src/bin/${pair#*:}.grl
  echo "Building $name for $target"
  case $target in
    windows-aarch64)
      # Clang assembly dominates the ARM64 build. Each invocation owns its intermediates.
      bash tools/desktop/windows-arm64.sh "$out/$name.exe" "$entry" "${args[@]}" &
      pids+=("$!")
      ;;
    windows-x86_64)
      "$GRAIL_BIN" build --target "$target" --no-debug-info "${args[@]}" -o "$tmp/$name.exe" "$entry"
      mv "$tmp/$name.exe" "$out/"
      ;;
    macos-*)
      export MACH_OBJECT=$out/$name.o
      "$GRAIL_BIN" build --target "$target" --no-debug-info "${args[@]}" -o "$tmp/$name" "$entry"
      test -s "$MACH_OBJECT"
      ;;
    *) exit 2 ;;
  esac
done
for pid in "${pids[@]}"; do wait "$pid"; done
