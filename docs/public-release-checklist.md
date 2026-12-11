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

- Create the version tag only after the release candidate and notes are
  approved. The tag workflow attaches every platform archive and its checksum
  to a draft release, then publishes that draft in the same run once the upload
  completes, so a release never appears without its assets. A workflow run that
  fails leaves the release a draft; re-run it for the same tag to finish, and
  the run refuses to touch a release that is already published.

## Rollback

Keep the previous release artifacts and installer instructions available. If a
release is withdrawn, publish the next fixed version rather than retagging a
published version.
