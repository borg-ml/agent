#!/usr/bin/env bash
# Check the Grail pinned in borg/.grail-toolchain (or a GRAIL_HOME checkout) against every Borg build
# path before landing a pin bump: the Grail test suites, the Linux binaries, libborg_client and the
# desktop codegen for the four release targets, as .github/workflows/desktop-target.yml runs it. Run it
# in a checkout with the native libraries built (native/build_all.sh) and the local .borg extensions,
# which some tests read.
#   tools/grail-pin-check.sh [OUT]
set -euo pipefail
cd "$(dirname "$0")/.."
out=${1:-$(mktemp -d)}
. borg/tools/grail-toolchain.sh
echo "Grail $GRAIL_BIN; output in $out"
BORG_OUT_DIR="$out/bins" ./borg/tools/build.sh bins --release
# Exercise the ACP bridge with this build, not a Borg installation on PATH.
BORG_AGENT_MCP_BIN="$(realpath "$out/bins/borg")" BORG_OUT_DIR="$out/tests" ./borg/tools/build.sh test
bash native/borg_client/build.sh test
for target in macos-aarch64 macos-x86_64 windows-x86_64 windows-aarch64; do
  bash tools/desktop/codegen.sh "$target" "$out/$target"
done
echo "Grail pin check passed: $(cat borg/.grail-toolchain)"
