#!/usr/bin/env bash
set -euo pipefail
if [ "${1:-}" = "--version" ]; then
  exec "${BORG_LLD:-ld.lld}" "$@"
fi
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"
GRAIL_UI_DIR="${GRAIL_UI_DIR:-$HOME/grail-ui}"
GRAIL_GRAPHICS_LIB_DIR="${GRAIL_GRAPHICS_LIB_DIR:-$HOME/grail/.work/graphics}"
EXTRA_LIBS=()
for arg in "$@"; do
  if [ "$arg" = "-lgrail_wl" ] || [ "$arg" = "-lgrail_ui_vk" ]; then
    EXTRA_LIBS=(-lgrail_ui_vk -lgrail_graphics -lwayland-client -lxkbcommon -ldl -lm)
    break
  fi
done
exec "${BORG_LLD:-ld.lld}" \
  --gc-sections \
  -L"$REPO_ROOT/native/dist/lib" \
  -L"$GRAIL_UI_DIR/wayland" \
  -L"$GRAIL_UI_DIR/gpu" \
  -L"$GRAIL_GRAPHICS_LIB_DIR" \
  -L/usr/lib/x86_64-linux-gnu \
  -L/usr/local/lib \
  -rpath '$ORIGIN/../lib' \
  -rpath "$REPO_ROOT/native/dist/lib" \
  "$@" "${EXTRA_LIBS[@]}"
