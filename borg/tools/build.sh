#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
BORG_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"
REPO_ROOT="$(cd "$BORG_DIR/.." && pwd)"
GRAIL_CACHE_DIR="${GRAIL_CACHE_DIR:-$BORG_DIR/.work/cache}"
BORG_OUT_DIR="${BORG_OUT_DIR:-$BORG_DIR/build}"

# Borg builds with the Grail commit in borg/.grail-toolchain, built once under
# ~/.cache/grail/toolchains by Grail's tools/toolchain.mjs (Grail docs/toolchains.md).
# An explicit GRAIL_HOME builds with that checkout instead, unpinned.
if [ -n "${GRAIL_HOME:-}" ]; then
  echo "note: GRAIL_HOME=$GRAIL_HOME overrides borg/.grail-toolchain" >&2
  GRAIL_BIN="${GRAIL_BIN:-$(ls -t "$GRAIL_HOME"/.work/native/*/grail 2>/dev/null | head -n 1 || true)}"
elif [ -n "${GRAIL_BIN:-}" ]; then
  echo "error: GRAIL_BIN needs GRAIL_HOME, the Grail checkout it was built from" >&2
  exit 1
else
  pin="$(cat "$BORG_DIR/.grail-toolchain")"
  toolchain="${GRAIL_TOOLCHAINS:-${XDG_CACHE_HOME:-$HOME/.cache}/grail/toolchains}/$pin.env"
  if [ -f "$toolchain" ]; then
    . "$toolchain"
  fi
  if [ ! -x "${GRAIL_BIN:-}" ]; then
    tool="$REPO_ROOT/../grail/tools/toolchain.mjs"
    if [ ! -f "$tool" ]; then
      echo "error: Grail $pin is not built and $tool does not exist; run bun <any Grail checkout>/tools/toolchain.mjs $BORG_DIR" >&2
      exit 1
    fi
    resolved="$(bun "$tool" "$BORG_DIR")"
    eval "$resolved"
  fi
fi
if [ ! -x "${GRAIL_BIN:-}" ]; then
  echo "error: no Grail compiler in $GRAIL_HOME/.work/native (build it with bun tools/native.mjs build)" >&2
  exit 1
fi
GRAIL_COMPILER="$GRAIL_BIN"
mkdir -p "$GRAIL_CACHE_DIR" "$BORG_OUT_DIR"

MODULE_ROOTS=(
  --module-root "$BORG_DIR/src/ffi"
  --module-root "$BORG_DIR/src/core"
  --module-root "$BORG_DIR/src/net"
  --module-root "$BORG_DIR/src/runtime"
  --module-root "$BORG_DIR/src/providers"
  --module-root "$BORG_DIR/src/tools"
  --module-root "$BORG_DIR/src/tui"
  --module-root "$BORG_DIR/src/bin"
  --module-root "$GRAIL_HOME/lib"
)

export GRAIL_HOME GRAIL_BIN
export GRAIL_CACHE_DIR
export GRAIL_LINKER="$SCRIPT_DIR/borg-link.sh"

cmd="${1:-help}"
shift || true

case "$cmd" in
  which)
    echo "$GRAIL_COMPILER"
    ;;
  check)
    exec "$GRAIL_COMPILER" check "${MODULE_ROOTS[@]}" "$@"
    ;;
  build)
    exec "$GRAIL_COMPILER" build --cache "${MODULE_ROOTS[@]}" "$@"
    ;;
  run)
    exec "$GRAIL_COMPILER" run "${MODULE_ROOTS[@]}" "$@"
    ;;
  test-one)
    # Build and run a single test .grl file cleanly into borg/build/<stem>
    rel_flags=()
    src=""
    bin_args=()
    for arg in "$@"; do
      if [ "$arg" = "--release" ] && [ ${#bin_args[@]} -eq 0 ]; then
        rel_flags+=(--release)
      elif [ -z "$src" ]; then
        src="$arg"
      else
        bin_args+=("$arg")
      fi
    done
    if [ -z "$src" ]; then
      echo "Usage: $0 test-one [--release] FILE [ARGS...]" >&2
      exit 2
    fi
    stem="$(basename "$src" .grl)"
    suffix=""
    if [ ${#rel_flags[@]} -gt 0 ]; then
      suffix="_rel"
    fi
    out="$BORG_OUT_DIR/${stem}${suffix}"
    "$GRAIL_COMPILER" build --cache "${rel_flags[@]}" "${MODULE_ROOTS[@]}" -o "$out" "$src"
    exec "$out" "${bin_args[@]}"
    ;;
  test)
    rel_flags=()
    filter=""
    for arg in "$@"; do
      if [ "$arg" = "--release" ]; then
        rel_flags+=(--release)
      elif [ -z "$filter" ]; then
        filter="$arg"
      fi
    done
    shopt -s nullglob
    tests=("$BORG_DIR"/tests/*_test.grl)
    if [ ${#tests[@]} -eq 0 ]; then
      echo "No tests in $BORG_DIR/tests/*_test.grl"
      exit 0
    fi
    suffix=""
    if [ ${#rel_flags[@]} -gt 0 ]; then
      suffix="_rel"
    fi
    passed=0
    failed=0
    for t in "${tests[@]}"; do
      stem="$(basename "$t" .grl)"
      if [ -n "$filter" ] && [[ "$stem" != *"$filter"* ]]; then
        continue
      fi
      out="$BORG_OUT_DIR/${stem}${suffix}"
      echo "=== TEST $stem${suffix} ==="
      if "$GRAIL_COMPILER" build --cache "${rel_flags[@]}" "${MODULE_ROOTS[@]}" -o "$out" "$t" && "$out"; then
        passed=$((passed + 1))
      else
        failed=$((failed + 1))
      fi
    done
    echo "Summary: $passed passed, $failed failed"
    [ "$failed" -eq 0 ]
    ;;
  bins)
    # Grail's unit cache does not key whether a module is the program entry, so a `*_main`
    # module a test imports would be reused as a binary's entry (or vice versa) and fail to link.
    export GRAIL_CACHE_DIR="$GRAIL_CACHE_DIR/bins"
    mkdir -p "$GRAIL_CACHE_DIR"
    rel_flags=()
    for arg in "$@"; do
      if [ "$arg" = "--release" ]; then
        rel_flags+=(--release)
      fi
    done
    pairs=(
      "borg:borg_main.grl"
      "borgd:borgd_main.grl"
      "borg-relay:relay_main.grl"
      "borg-capture:capture_main.grl"
    )
    built=0
    for pair in "${pairs[@]}"; do
      bin_name="${pair%%:*}"
      src="$BORG_DIR/src/bin/${pair##*:}"
      if [ ! -f "$src" ]; then
        continue
      fi
      out="$BORG_OUT_DIR/$bin_name"
      echo "=== BUILD $bin_name (${rel_flags[*]:-dev}) ==="
      "$GRAIL_COMPILER" build --cache "${rel_flags[@]}" "${MODULE_ROOTS[@]}" -o "$out" "$src"
      if [ "${#rel_flags[@]}" -gt 0 ] && command -v strip >/dev/null 2>&1; then
        strip --strip-debug "$out"
      fi
      built=$((built + 1))
    done
    echo "Built $built binaries into $BORG_OUT_DIR"
    ;;
  install)
    rel_flags=()
    prefix=""
    for arg in "$@"; do
      if [ "$arg" = "--release" ]; then
        rel_flags+=(--release)
      elif [ -z "$prefix" ]; then
        prefix="$arg"
      fi
    done
    prefix="${prefix:-$HOME/.local}"
    bindir="$prefix/bin"
    mkdir -p "$bindir"
    "$0" bins "${rel_flags[@]}"
    install_atomic() {
      local src="$1"
      local name="$2"
      if [ -x "$src" ]; then
        install -m 0755 "$src" "$bindir/$name.new"
        mv -f "$bindir/$name.new" "$bindir/$name"
        echo "Installed $bindir/$name"
      fi
    }
    libdir="$prefix/lib"
    mkdir -p "$libdir"
    if [ -f "$REPO_ROOT/native/dist/lib/libborg_client.so" ]; then
      install -m 0755 "$REPO_ROOT/native/dist/lib/libborg_client.so" "$libdir/libborg_client.so.new"
      mv -f "$libdir/libborg_client.so.new" "$libdir/libborg_client.so"
      echo "Installed $libdir/libborg_client.so"
    fi
    for b in borg borgd borg-relay borg-capture; do
      install_atomic "$BORG_OUT_DIR/$b" "$b"
    done
    for h in borg-capture-hud borg-evdev borg-cua-linux; do
      install_atomic "$REPO_ROOT/native/dist/bin/$h" "$h"
    done
    install_atomic "$REPO_ROOT/target/release/borg-display" "borg-display"
    pydir="$prefix/share/borg/python"
    mkdir -p "$pydir"
    for py in borg_worker.py borg_sdk.py protocol.py borg_worker_bun.js; do
      if [ -f "$REPO_ROOT/python/$py" ]; then
        install -m 0644 "$REPO_ROOT/python/$py" "$pydir/$py.new"
        mv -f "$pydir/$py.new" "$pydir/$py"
        echo "Installed $pydir/$py"
      fi
    done
    ;;
  *)
    echo "Usage: $0 {which|check|build|run|test-one FILE|test [FILTER]|bins [--release]|install [--release] [PREFIX]}" >&2
    exit 2
    ;;
esac
