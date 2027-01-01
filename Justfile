set shell := ["bash", "-eu", "-o", "pipefail", "-c"]

# Build all 5 Borg release binaries (`borg`, `borgd`, `borg-relay`, `borg-capture`, `borg-display`).
bins:
    ./borg/tools/build.sh bins --release

# Build all 10 Grail Agent-Tools release binaries (`ggrep`, `gfd`, `gjson`, `gfzf`, `gdiff`, `gwc`, `gsd`, `gloc`, `gast`, `gtools`).
gtools:
    ./borg/tools/build.sh gtools --release

# Build debug binaries.
bins-dev:
    ./borg/tools/build.sh bins

# Run all Borg Grail test suites (dev).
test:
    ./borg/tools/build.sh test

# Run all Borg Grail test suites (--release).
test-release:
    ./borg/tools/build.sh test --release

# Verify the Cap'n Proto v2 wire codecs (C11, Grail, TS, Swift, Kotlin).
proto-test:
    #!/usr/bin/env bash
    set -euo pipefail
    if python3 -c "import capnp" 2>/dev/null; then
      python3 proto/test_proto.py
    else
      uv run --with pycapnp python3 proto/test_proto.py
    fi

# Verify the @borg/client TypeScript package suite and types.
client-test:
    cd packages/borg-client-ts && bun test && bunx tsc --noEmit

# Run live multi-binary E2E, bad-network chaos, and v1->v2 migration suites.
e2e:
    python3 tests/test_borg_multibin_e2e.py
    python3 tests/test_borg_bad_net_chaos.py

# Verify the headless Wayland compositor (`borg/src/display/`, `native/borg_display_ffi/`).
display-verify:
    ./borg/tools/build.sh build -o borg/build/borg-display borg/src/bin/display_main.grl
    ./borg/tools/build.sh test display_test
    BORG_DISPLAY_BIN="$PWD/borg/build/borg-display" ./native/borg_display_ffi/build.sh test

# Full repository verification.
verify: display-verify proto-test client-test bins test test-release e2e
    git diff --check

# Validate a release without changing the repository.
release-check version="":
    ./scripts/release.sh --check {{ quote(version) }}

# Deploy a verified GitHub release.
alias deploy := release

# Bump, verify, commit, tag, and publish the release. Defaults to the next patch.
release version="":
    ./scripts/release.sh {{ quote(version) }}

# Bump the minor component, reset the patch component, and publish the release.
release-minor version="":
    ./scripts/release.sh --minor {{ quote(version) }}

# Install the GUI and launcher into ~/.local. Click Restart UI in each open window to update it.
gui:
    ./borg/tools/build.sh gui --release
    @echo 'In each open Borg window, click Restart UI to use the new build.'

alias ui := gui

# Fast incremental dev build + atomic install of `borg-ui`.
gui-dev:
    ./borg/tools/build.sh gui

# Install all Borg release binaries (GUI `borg-ui`, TUI `borg-tui`, `borg`, `borgd`, `borg-relay`, `borg-capture`, `borg-display`) into ~/.local.
install:
    ./borg/tools/build.sh install --release

# Aliases kept for scripts that call `just cli` / `just cli-dev`.
cli: install

cli-dev:
    ./borg/tools/build.sh install
