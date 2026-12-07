#!/usr/bin/env bash
set -euo pipefail
if [ "${1:-}" = "--version" ]; then
  exec "${BORG_LLD:-ld.lld}" "$@"
fi
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"
exec "${BORG_LLD:-ld.lld}" \
  -L"$REPO_ROOT/native/dist/lib" \
  -L/usr/lib/x86_64-linux-gnu \
  -L/usr/local/lib \
  -rpath '$ORIGIN/../lib' \
  -rpath "$REPO_ROOT/native/dist/lib" \
  "$@"
