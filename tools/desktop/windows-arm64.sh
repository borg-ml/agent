#!/usr/bin/env bash
set -euo pipefail

if (( $# < 2 )); then
  echo "Usage: $0 OUTPUT_PATH ENTRY.grl [--module-root DIR ...]" >&2
  exit 2
fi
: "${GRAIL_HOME:?Set GRAIL_HOME to the pinned Grail source tree}"
: "${GRAIL_BIN:?Set GRAIL_BIN to the host compiler}"
output=$1
entry=$2
shift 2

mkdir -p -- "$(dirname -- "$output")"
work=$(mktemp -d "$(dirname -- "$output")/.win-arm64.XXXXXXXX")
trap 'rm -rf -- "$work"' EXIT

# compileProgram resolves all arguments as paths. Pass module flags directly instead.
"$GRAIL_BIN" --target windows-aarch64 --no-debug-info "$@" "$work/main.s" "$entry" \
  "$GRAIL_HOME/compiler/runtime.grl" "$GRAIL_HOME/compiler/os-windows.grl"

# Keep the multi-million-line assembly out of programImports' line array.
LC_ALL=C sed -n '/^\/\/ grail-link: import /p' "$work/main.s" > "$work/imports"
bun - "$work" <<'JS'
import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';
const win = await import(resolve(process.env.GRAIL_HOME, 'tools/windows.mjs'));
const dir = resolve(process.argv[2]);
const spec = win.targets[win.windowsAarch64];
const imports = win.programImports(readFileSync(`${dir}/imports`, 'utf8'));
const lib = win.writeImportLibrary(`${dir}/lib`, spec.machine, imports);
const obj = win.assemble(`${dir}/main.s`, `${dir}/main.obj`, win.windowsAarch64);
win.link([obj, lib], `${dir}/main.exe`, { machine: spec.linkMachine });
JS
mv -f -- "$work/main.exe" "$output"
