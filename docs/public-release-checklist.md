# Public release checklist

Use this checklist after a behavior or schema freeze. It is intentionally
focused on release boundaries rather than broad refactors.

## Local verification

- Run `just verify`.
- Run `just release-check` from a clean checkout.
- Confirm the platform CI jobs pass for the
  exact commit to be tagged. Re-run a failed job and investigate any repeated
  failure before publishing.

For changes to scheduling or delivery, additionally run the affected tests
with default parallelism to catch races hidden by the serial workspace gate.

## Public-facing material

- Review the user-facing `CHANGELOG.md` Unreleased section and the release
  notes rendered from it. Include supported platforms, notable fixes and
  known limitations.
- Provide a private security-reporting path and a `SECURITY.md` that names it.
- Confirm the contributor licence signing path described in
  `CONTRIBUTING.md` is available before inviting external contributions.

## Recovery and boundaries

- Start a fresh install and resume a session after a forced process kill.
- Verify supported SQLite store schema upgrades and rejection of future schema
  versions without losing durable session history.
- Exercise Remote reconnect, duplicate delivery, late delivery, and revoked
  device behavior.
- Verify non-loopback Remote endpoints use TLS and that host key files are not
  exposed through permissions or logs.
- Run permission-mode, project-MCP trust, path-boundary, and symlink tests.

## Package and update verification

- Build and smoke-test every supported platform archive.
- Test fresh install, upgrade, interrupted update, and next-launch recovery.
- Verify the Borg binary and, on Linux, `borg-display` together.
- Install the candidate archive on a canary host and exercise one real provider
  session before tagging the release.

## Publication

- Before tagging, use `gh workflow run desktop.yml --ref main` to exercise the
  native Mac and Windows builds. Manual runs produce test artifacts only.
- Use `just release` on Linux x86-64. The tag starts `desktop.yml`; the local
  script builds the Linux archive and waits for the matching tag and commit's
  four native desktop packages. Each runner verifies the standalone legacy
  upgrade and the new CLI's local RPC connection to the packaged daemon.
  All five archives and their checksums must upload before the draft goes public.
- To retry a transient failure, rerun the failed jobs on the **tag push** run
  and use `scripts/release.sh --resume-publish vX.Y.Z` from clean, up-to-date
  main at that same version. If main has advanced since tagging, the publisher
  checks the remote tag and its ancestry, then builds in an isolated worktree
  at the exact release commit. Never move a tag or overwrite a public release.
  If fixes are needed, make a new patch release.
- When phone-app changes are included, rebuild the signed ARM64 APK and update
  the `android` pre-release (plus `borg-android.apk.sha256`) with
  `borg/phone/android/publish.sh` (see [`borg/phone/README.md`](../borg/phone/README.md)).

## Rollback

Keep the previous release artifacts and installer instructions available. If a
release is withdrawn, publish the next fixed version rather than retagging a
published version.
