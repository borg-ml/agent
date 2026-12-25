# Contributing

Thank you for improving Borg Agent.

## Contributor Licence Agreement

Borg requires an executed Contributor Licence Agreement (CLA) before accepting
a contribution. The CLA must:

- preserve availability of the contributed code under the MIT licence; and
- grant Borg the rights needed to distribute the contribution as part of Borg.

This checked-in document is policy, **not a signing mechanism**, and opening a
pull request does not by itself execute a CLA. A maintainer must provide and
confirm Borg's approved signing process before a contribution can be merged.
The final CLA text and signing workflow require Borg's software-licensing
counsel.
Until that process exists, please discuss proposed contributions in an issue
before opening a pull request.

Contributors must have the right to submit their work. Do not submit customer
data, credentials, generated model transcripts, or third-party code whose
licence is incompatible with the repository.

## Prerequisites

- **Grail compiler:** builds use the Grail commit pinned in
  [`borg/.grail-toolchain`](borg/.grail-toolchain). On first build,
  `borg/tools/grail-toolchain.sh` checks out and caches that commit under
  `~/.cache/grail/toolchains` (from `../grail` if present, or set `GRAIL_HOME`
  to point at a local checkout).
- **`grail-ui` (for `borg-ui` desktop and phone builds):** pinned in
  [`borg/.grail-ui-commit`](borg/.grail-ui-commit). Clone
  [`graillang/grail-ui`](https://github.com/graillang/grail-ui) next to this
  repo (or set `GRAIL_UI_DIR`) and run `make -C ../grail-ui native`.
- **Native C11 substrate:** a C11 compiler (`cc`/`clang`), `pkg-config`,
  OpenSSL/libcrypto, SQLite3, zstd, and (on Linux desktop) `wayland-client`,
  `xkbcommon`, `libvterm`, GLib 2.74+, Vulkan, and HarfBuzz 15.2+.
- **Tooling:** [`just`](https://github.com/casey/just),
  [`bun`](https://bun.sh) (for `packages/borg-client-ts`), and Python 3 / `uv`
  (for `tools/gen_capnp.py`, `proto/test_proto.py`, and multi-binary E2E).

## Repository layout

- `borg/src/` — Core Grail daemon (`borgd`), CLI/TUI (`borg` / `borg-tui`),
  relay (`borg-relay`), providers, tools, and tests (`borg/tests/`).
- `borg/ui/` — Native Liquid Glass desktop & phone GUI (`borg-ui`, built on
  `grail-ui`). See [`borg/ui/README.md`](borg/ui/README.md).
- `borg/phone/` — Native Android & iOS packaging, deps, and build scripts for
  `borg-ui`. See [`borg/phone/README.md`](borg/phone/README.md).
- `native/` — C11 native substrate (`borg_crypto`, `borg_tls`, `borg_store`,
  `borg_client`, `borg_sys`, `borg_media`, `borg_push`, `borg_capture_wl`,
  `borg_display_ffi`, `borg_cua_helpers`). Run `./native/build_all.sh dist`
  after changing C11 FFI or `proto/borg_proto_v2.capnp`.
- `proto/` — Cap'n Proto v2 wire schema (`borg_proto_v2.capnp`) and generated
  codecs (`tools/gen_capnp.py --check`).
- `packages/borg-client-ts/` — Pure-TypeScript `@borg/client` Hybrid PQC client
  for web, Bun, and Node.
- `python/` — Persistent Python Code Mode worker.

## Building and verifying

```sh
just bins              # Build release binaries (borg, borgd, borg-relay, borg-capture, borg-display)
just gui               # Build and atomically install borg-ui (+ libborg_client.so) into ~/.local
just install           # Build and install all desktop binaries and borg-ui into ~/.local
just test              # Run all 31 Grail test suites (dev)
just test-release      # Run all Grail test suites (--release)
just proto-test        # Verify Cap'n Proto v2 codecs and codegen
just client-test       # Run @borg/client TypeScript tests and type-check
just display-verify    # Verify headless Wayland compositor (borg-display)
just e2e               # Run live multi-binary E2E and bad-network chaos tests
just verify            # Full local verification gate
```

To run a single Grail test suite while iterating:

```sh
./borg/tools/build.sh test ui_regressions
./borg/tools/build.sh test daemon_e2e
```

For Android and iOS builds, see [`borg/phone/README.md`](borg/phone/README.md).

## Guidelines

- Keep protocol and provider contracts in their owning module (see
  [`docs/provider-ownership.md`](docs/provider-ownership.md)), and keep changes
  small enough to review and validate independently.
- Update [`CHANGELOG.md`](CHANGELOG.md) under the top
  `## Unreleased (since <latest-tag>)` heading in the same commit as any
  user-visible change (`scripts/release-notes.py` enforces this heading).
- When upgrading `borg/.grail-toolchain` or `borg/.grail-ui-commit`, bump the
  pin in the same commit as any required source changes after
  `tools/grail-pin-check.sh` passes.
- Delete dead code together with its tests and documentation in the same change
  rather than leaving compatibility stubs behind.
- Never commit secrets, credentials, signing keys, or user session transcripts.
