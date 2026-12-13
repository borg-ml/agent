# Sourced by every Borg build that runs Grail: sets and exports GRAIL_HOME and GRAIL_BIN.
# Borg builds with the Grail commit in borg/.grail-toolchain, built once under ~/.cache/grail/toolchains
# by Grail's tools/toolchain.mjs (Grail docs/toolchains.md). An explicit GRAIL_HOME builds with that
# checkout instead (its newest native compiler unless GRAIL_BIN names one). Bump the pin in the same
# commit as the changes a newer Grail needs.
grail_pin="$(cat "$(dirname "${BASH_SOURCE[0]}")/../.grail-toolchain")"
if [ -n "${GRAIL_HOME:-}" ]; then
  if [ "$(git -C "$GRAIL_HOME" rev-parse HEAD 2>/dev/null)" != "$grail_pin" ]; then
    echo "note: building with GRAIL_HOME=$GRAIL_HOME, not the pinned Grail ${grail_pin:0:12}" >&2
  fi
  GRAIL_BIN="${GRAIL_BIN:-$(ls -t "$GRAIL_HOME"/.work/native/*/grail 2>/dev/null | head -n 1 || true)}"
elif [ -n "${GRAIL_BIN:-}" ]; then
  echo "error: GRAIL_BIN needs GRAIL_HOME, the Grail checkout it was built from" >&2
  exit 1
else
  grail_env="${GRAIL_TOOLCHAINS:-${XDG_CACHE_HOME:-$HOME/.cache}/grail/toolchains}/$grail_pin.env"
  if [ -f "$grail_env" ]; then
    . "$grail_env"
  fi
  if [ ! -x "${GRAIL_BIN:-}" ]; then
    # The Grail checkout beside the main checkout supplies the tool.
    grail_tool="$(dirname "$(git -C "$(dirname "${BASH_SOURCE[0]}")" rev-parse --path-format=absolute --git-common-dir)")/../grail/tools/toolchain.mjs"
    if [ ! -f "$grail_tool" ]; then
      echo "error: Grail $grail_pin is not built and $grail_tool does not exist; run bun <any Grail checkout>/tools/toolchain.mjs $(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)" >&2
      exit 1
    fi
    grail_resolved="$(bun "$grail_tool" "$(dirname "${BASH_SOURCE[0]}")/..")"
    eval "$grail_resolved"
  fi
fi
if [ ! -x "${GRAIL_BIN:-}" ]; then
  echo "error: no Grail compiler in $GRAIL_HOME/.work/native (build it there with bun tools/native.mjs build)" >&2
  exit 1
fi
export GRAIL_HOME GRAIL_BIN
