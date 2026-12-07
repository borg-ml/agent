set shell := ["bash", "-eu", "-o", "pipefail", "-c"]

# Build all 4 Borg 2.0 release binaries (`borg`, `borgd`, `borg-relay`, `borg-capture`).
bins:
    ./borg2/tools/build.sh bins --release

# Build debug binaries.
bins-dev:
    ./borg2/tools/build.sh bins

# Run all Borg 2.0 Grail test suites (dev).
test:
    ./borg2/tools/build.sh test

# Run all Borg 2.0 Grail test suites (--release).
test-release:
    ./borg2/tools/build.sh test --release

# Verify the Cap'n Proto v2 wire codecs (C11, Grail, TS, Swift, Kotlin).
proto-test:
    #!/usr/bin/env bash
    set -euo pipefail
    if python3 -c "import capnp" 2>/dev/null; then
      python3 proto/test_proto.py
    else
      uv run --with pycapnp python3 proto/test_proto.py
    fi

# Verify the shared @borg/client TypeScript package and mobile client suites.
client-test:
    cd packages/borg-client-ts && bun test && bunx tsc --noEmit
    cd mobile && bun test

# Run live multi-binary E2E, bad-network chaos, and v1->v2 migration suites.
e2e:
    python3 tests/test_borg2_multibin_e2e.py
    python3 tests/test_borg2_bad_net_chaos.py
    python3 tests/test_migrate_v1_to_v2.py

# Verify the headless Wayland compositor sidecar (`crates/borg-display`).
display-verify:
    cargo fmt --all -- --check
    cargo check --workspace --all-targets --locked
    cargo clippy --workspace --all-targets --locked -- -D warnings
    cargo deny check

# Full repository verification.
verify: display-verify proto-test client-test bins test test-release e2e
    git diff --check

# Build and install Borg 2.0 release binaries + borg-display into ~/.local.
install: bins
    cargo build --release -p borg-display --locked
    ./borg2/tools/install.sh

# Aliases kept for scripts that call `just cli` / `just cli-dev`.
cli: install

cli-dev: bins-dev
    cargo build -p borg-display --locked
    ./borg2/tools/install.sh --dev
