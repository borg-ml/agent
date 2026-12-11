set shell := ["bash", "-eu", "-o", "pipefail", "-c"]

# Build all 4 Borg release binaries (`borg`, `borgd`, `borg-relay`, `borg-capture`).
bins:
    ./borg/tools/build.sh bins --release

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

# Verify the shared @borg/client TypeScript package and mobile client suites.
client-test:
    cd packages/borg-client-ts && bun test && bunx tsc --noEmit
    cd mobile && bun test

# Run live multi-binary E2E, bad-network chaos, and v1->v2 migration suites.
e2e:
    python3 tests/test_borg_multibin_e2e.py
    python3 tests/test_borg_bad_net_chaos.py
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

# Build and install Borg release binaries + borg-display into ~/.local, then restart a
# running borgd on the new binary (interrupts running turns).
install:
    cargo build --release -p borg-display --locked
    ./borg/tools/build.sh install --release

# Aliases kept for scripts that call `just cli` / `just cli-dev`.
cli: install

cli-dev:
    cargo build -p borg-display --locked
    ./borg/tools/build.sh install
