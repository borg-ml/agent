#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
BORG2_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"
REPO_ROOT="$(cd "$BORG2_DIR/.." && pwd)"
GRAIL_HOME="${GRAIL_HOME:-/home/shulgin/grail}"
GRAIL_CACHE_DIR="${GRAIL_CACHE_DIR:-$BORG2_DIR/.work/cache}"

find_grail_bin() {
  if [ -n "${GRAIL_BIN:-}" ] && [ -x "$GRAIL_BIN" ]; then
    echo "$GRAIL_BIN"
    return 0
  fi
  local newest=""
  newest="$(ls -t "$GRAIL_HOME"/.work/native/*/grail 2>/dev/null | head -n 1 || true)"
  if [ -n "$newest" ] && [ -x "$newest" ]; then
    echo "$newest"
    return 0
  fi
  if [ -x "$GRAIL_HOME/.work/selfhost/stage2" ]; then
    echo "$GRAIL_HOME/.work/selfhost/stage2"
    return 0
  fi
  if command -v grail >/dev/null 2>&1; then
    command -v grail
    return 0
  fi
  echo "error: could not locate Grail 0.4.0 compiler binary (set GRAIL_BIN or GRAIL_HOME)" >&2
  return 1
}

GRAIL_COMPILER="$(find_grail_bin)"
mkdir -p "$GRAIL_CACHE_DIR" "$BORG2_DIR/build"

MODULE_ROOTS=(
  --module-root "$BORG2_DIR/src/ffi"
  --module-root "$BORG2_DIR/src/core"
  --module-root "$BORG2_DIR/src/net"
  --module-root "$BORG2_DIR/src/runtime"
  --module-root "$BORG2_DIR/src/providers"
  --module-root "$BORG2_DIR/src/tools"
  --module-root "$BORG2_DIR/src/tui"
  --module-root "$BORG2_DIR/src/bin"
  --module-root "$GRAIL_HOME/lib"
)

export GRAIL_HOME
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
    # Build and run a single test .grl file cleanly into borg2/build/<stem>
    src="$1"
    shift || true
    stem="$(basename "$src" .grl)"
    out="$BORG2_DIR/build/$stem"
    "$GRAIL_COMPILER" build --cache "${MODULE_ROOTS[@]}" -o "$out" "$src"
    exec "$out" "$@"
    ;;
  test)
    filter="${1:-}"
    shopt -s nullglob
    tests=("$BORG2_DIR"/tests/*_test.grl)
    if [ ${#tests[@]} -eq 0 ]; then
      echo "No tests in $BORG2_DIR/tests/*_test.grl"
      exit 0
    fi
    passed=0
    failed=0
    for t in "${tests[@]}"; do
      stem="$(basename "$t" .grl)"
      if [ -n "$filter" ] && [[ "$stem" != *"$filter"* ]]; then
        continue
      fi
      out="$BORG2_DIR/build/$stem"
      echo "=== TEST $stem ==="
      if "$GRAIL_COMPILER" build --cache "${MODULE_ROOTS[@]}" -o "$out" "$t" && "$out"; then
        passed=$((passed + 1))
      else
        failed=$((failed + 1))
      fi
    done
    echo "Summary: $passed passed, $failed failed"
    [ "$failed" -eq 0 ]
    ;;
  *)
    echo "Usage: $0 {which|check|build|run|test-one FILE|test [FILTER]}" >&2
    exit 2
    ;;
esac
