#!/usr/bin/env bash
set -euo pipefail

readonly REPOSITORY_URL="https://github.com/borg-ml/agent"
if [[ -z "${TMPDIR:-}" ]]; then
  export TMPDIR="${XDG_CACHE_HOME:-$HOME/.cache}/borg-release-tmp"
  mkdir -p -- "$TMPDIR"
fi

readonly VERSION_PATTERN='^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$'

readonly RELEASE_FILES=(
  Cargo.toml
  Cargo.lock
  CHANGELOG.md
  borg/src/bin/borg_main.grl
  borg/src/bin/capture_main.grl
  borg/src/bin/relay_main.grl
  borg/src/runtime/rt_daemon.grl
  borg/src/tools/tool_lsp.grl
  borg/src/tools/tool_mcp.grl
  borg/src/tui/tui_widgets.grl
  packages/borg-client-ts/package.json
  mobile/package.json
  mobile/app.config.ts
  mobile/modules/borg-native-client/package.json
  mobile/src/context/BorgProvider.tsx
  mobile/modules/borg-native-client/ios/BorgNativeClient.podspec
)

die() {
  echo "release: $*" >&2
  exit 1
}

workspace_version_from_stdin() {
  awk '
    /^\[workspace\.package\][[:space:]]*$/ {
      inside_workspace_package = 1
      next
    }
    /^\[/ {
      inside_workspace_package = 0
    }
    inside_workspace_package &&
      $0 ~ /^[[:space:]]*version[[:space:]]*=[[:space:]]*"[^"]+"/ {
        version = $0
        sub(/^[^"]*"/, "", version)
        sub(/".*$/, "", version)
        print version
        found += 1
    }
    END {
      if (found != 1) {
        exit 1
      }
    }
  '
}

workspace_version() {
  workspace_version_from_stdin <Cargo.toml
}

base_version() {
  local raw="$1"
  printf '%s\n' "${raw%-dev}"
}

validate_version() {
  local version="$1"
  [[ "$version" =~ $VERSION_PATTERN ]]
}

next_patch_version() {
  local version
  version="$(base_version "$1")"
  validate_version "$version" || die "workspace version '$1' is not stable SemVer"
  local major minor patch
  IFS=. read -r major minor patch <<<"$version"
  printf '%d.%d.%d\n' "$((10#$major))" "$((10#$minor))" "$((10#$patch + 1))"
}

next_minor_version() {
  local version
  version="$(base_version "$1")"
  validate_version "$version" || die "workspace version '$1' is not stable SemVer"
  local major minor patch
  IFS=. read -r major minor patch <<<"$version"
  printf '%d.%d.0\n' "$((10#$major))" "$((10#$minor + 1))"
}

version_is_greater() {
  local candidate="$1"
  local current="$2"
  local candidate_major candidate_minor candidate_patch
  local current_major current_minor current_patch

  IFS=. read -r candidate_major candidate_minor candidate_patch <<<"$candidate"
  IFS=. read -r current_major current_minor current_patch <<<"$current"

  ((10#$candidate_major > 10#$current_major)) ||
    {
      ((10#$candidate_major == 10#$current_major)) &&
        {
          ((10#$candidate_minor > 10#$current_minor)) ||
            {
              ((10#$candidate_minor == 10#$current_minor)) &&
                ((10#$candidate_patch > 10#$current_patch))
            }
        }
    }
}

update_release_versions() {
  local target="$1"
  python3 - "$target" <<'PY'
import re
import sys
from pathlib import Path

target = sys.argv[1]

replacements = [
    (
        "Cargo.toml",
        r'(?m)^(\[workspace\.package\]\n(?:[^\[]*\n)*?version\s*=\s*")([^"]+)(")',
        rf'\g<1>{target}\g<3>',
    ),
    (
        "borg/src/bin/borg_main.grl",
        r'(?m)^(const VERSION: string = ")([^"]+)(";)$',
        rf'\g<1>{target}\g<3>',
    ),
    (
        "borg/src/bin/capture_main.grl",
        r'(?m)^(pub const VERSION: string = "borg-capture )([^ ]+)( \(grail [^)]+\)";)$',
        rf'\g<1>{target}\g<3>',
    ),
    (
        "borg/src/bin/relay_main.grl",
        r'(?m)^(pub const VERSION: string = "borg-relay )([^"]+)(";)$',
        rf'\g<1>{target}\g<3>',
    ),
    (
        "borg/src/runtime/rt_daemon.grl",
        r'(?m)^(pub const VERSION: string = ")([^"]+)(";)$',
        rf'\g<1>{target}\g<3>',
    ),
    (
        "borg/src/tools/tool_lsp.grl",
        r'(?m)^(pub const CLIENT_VERSION: string = ")([^"]+)(";)$',
        rf'\g<1>{target}\g<3>',
    ),
    (
        "borg/src/tools/tool_mcp.grl",
        r'(?m)^(const CLIENT_VERSION: string = ")([^"]+)(";)$',
        rf'\g<1>{target}\g<3>',
    ),
    (
        "borg/src/tui/tui_widgets.grl",
        r'(?m)^(pub const SPLASH_VERSION: string = ")([^"]+)(";)$',
        rf'\g<1>{target}\g<3>',
    ),
    (
        "packages/borg-client-ts/package.json",
        r'(?m)^(\s*"version":\s*")([^"]+)(",)$',
        rf'\g<1>{target}\g<3>',
    ),
    (
        "mobile/package.json",
        r'(?m)^(\s*"version":\s*")([^"]+)(",)$',
        rf'\g<1>{target}\g<3>',
    ),
    (
        "mobile/app.config.ts",
        r'(?m)^(\s*version:\s*")([^"]+)(",)$',
        rf'\g<1>{target}\g<3>',
    ),
    (
        "mobile/modules/borg-native-client/package.json",
        r'(?m)^(\s*"version":\s*")([^"]+)(",)$',
        rf'\g<1>{target}\g<3>',
    ),
    (
        "mobile/src/context/BorgProvider.tsx",
        r'(?m)^(const CLIENT_VERSION = "borg-mobile/)([^"]+)(";)$',
        rf'\g<1>{target}\g<3>',
    ),
    (
        "mobile/modules/borg-native-client/ios/BorgNativeClient.podspec",
        r'(?m)^(\s*s\.version\s*=\s*")([^"]+)(")$',
        rf'\g<1>{target}\g<3>',
    ),
]

for rel, pattern, repl in replacements:
    path = Path(rel)
    if not path.exists():
        raise SystemExit(f"release: missing version file {rel}")
    text = path.read_text(encoding="utf-8")
    updated, count = re.subn(pattern, repl, text, count=1)
    if count != 1:
        raise SystemExit(f"release: could not update version in {rel}")
    path.write_text(updated, encoding="utf-8")
PY
}

require_disk_space() {
  local minimum_kib="$1" path available
  for path in "$repo_root" "${CARGO_TARGET_DIR:-$repo_root/target}" "${TMPDIR:-/tmp}"; do
    while [[ ! -d "$path" ]]; do path="$(dirname "$path")"; done
    available="$(df -Pk "$path" | awk 'NR == 2 {print $4}')"
    if [[ ! "$available" =~ ^[0-9]+$ ]] || ((available < minimum_kib)); then
      die "insufficient free space at $path: need at least $((minimum_kib / 1024 / 1024)) GiB; release stopped to protect session storage"
    fi
  done
}

run_build() (
  # A separate job process group lets us stop child builds cleanly on abort.
  set -m
  # Builds and tests must not inherit the landing lock.
  if [[ -n "${landing_lock_fd:-}" ]]; then
    "$@" {landing_lock_fd}>&- &
  else
    "$@" &
  fi
  build_pid=$!
  stop_build() {
    if kill -TERM -- "-$build_pid" 2>/dev/null; then
      sleep 1
      kill -KILL -- "-$build_pid" 2>/dev/null || true
    fi
    wait "$build_pid" 2>/dev/null || true
  }
  trap stop_build EXIT
  trap "exit 130" INT
  trap "exit 143" TERM
  while kill -0 "$build_pid" 2>/dev/null; do
    require_disk_space 5242880
    sleep 1
  done
  wait "$build_pid"
)

run_release_checks() (
  local test_tmp
  test_tmp="$(mktemp -d "${TMPDIR:-/tmp}/b.XXXXXX")"
  trap 'rm -rf -- "$test_tmp"' EXIT
  run_build just display-verify
  TMPDIR="$test_tmp" run_build just proto-test
  TMPDIR="$test_tmp" run_build just client-test
  TMPDIR="$test_tmp" run_build just bins
  TMPDIR="$test_tmp" run_build just test
  TMPDIR="$test_tmp" run_build just test-release
  TMPDIR="$test_tmp" run_build just e2e
  git diff --check -- "${RELEASE_FILES[@]}"
)

mode="release"
release_kind="patch"
if [[ "${1:-}" == "--next-version" ]]; then
  [[ "$#" -eq 2 ]] || die "usage: $0 --next-version CURRENT"
  next_patch_version "$2"
  exit 0
elif [[ "${1:-}" == "--next-minor" ]]; then
  [[ "$#" -eq 2 ]] || die "usage: $0 --next-minor CURRENT"
  next_minor_version "$2"
  exit 0
elif [[ "${1:-}" == "--check" ]]; then
  mode="check"
  shift
elif [[ "${1:-}" == "--minor" ]]; then
  release_kind="minor"
  shift
elif [[ "${1:-}" == "--verify-tag" ]]; then
  mode="verify-tag"
  shift
fi

if [[ "$mode" == "verify-tag" ]]; then
  [[ "$#" -eq 1 ]] || die "usage: $0 --verify-tag TAG"
else
  [[ "$#" -le 1 ]] || die "usage: $0 [--check|--minor] [VERSION]"
fi

script_dir="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
repo_root="$(cd -- "$script_dir/.." && pwd)"
cd "$repo_root"

for command in cargo just git awk python3 tar; do
  command -v "$command" >/dev/null 2>&1 || die "required command '$command' was not found"
done

if [[ "$mode" == "release" ]]; then
  command -v gh >/dev/null 2>&1 || die "required command 'gh' was not found"
  gh auth status >/dev/null 2>&1 || die "'gh' is not authenticated; run 'gh auth login' before releasing"
fi

host_target_triple() {
  local os arch
  os="$(uname -s)"
  arch="$(uname -m)"
  case "$os:$arch" in
    Linux:x86_64) echo "x86_64-unknown-linux-gnu" ;;
    Linux:aarch64|Linux:arm64) echo "aarch64-unknown-linux-gnu" ;;
    Darwin:arm64|Darwin:aarch64) echo "aarch64-apple-darwin" ;;
    Darwin:x86_64) echo "x86_64-apple-darwin" ;;
    *) die "unsupported release host platform: $os/$arch" ;;
  esac
}

publish_github_release() {
  local version="$1"
  local tag="$2"
  local triple work stage tarball notes prev_tag
  triple="$(host_target_triple)"
  work="$(mktemp -d "${TMPDIR:-/tmp}/borg-gh-release.XXXXXX")"
  stage="$work/stage"
  mkdir -p -- "$stage"
  run_build cargo build --release -p borg-display --locked
  ./borg/tools/build.sh install --release "$stage"
  tarball="borg-${triple}.tar.gz"
  tar -C "$stage" -czf "$work/$tarball" bin lib share
  if command -v sha256sum >/dev/null 2>&1; then
    (cd "$work" && sha256sum "$tarball" > "${tarball}.sha256")
  else
    (cd "$work" && shasum -a 256 "$tarball" > "${tarball}.sha256")
  fi
  notes="$work/release-notes.md"
  python3 "$script_dir/release-notes.py" extract "$version" CHANGELOG.md > "$notes"
  if prev_tag="$(git describe --tags --abbrev=0 --match 'v*' "${tag}^" 2>/dev/null)"; then
    printf '\n[Full changelog](%s/compare/%s...%s)\n' "$REPOSITORY_URL" "$prev_tag" "$tag" >> "$notes"
  fi
  echo "Publishing GitHub Release $tag with $tarball..."
  if gh release view "$tag" >/dev/null 2>&1; then
    gh release upload "$tag" "$work/$tarball" "$work/${tarball}.sha256" --clobber
    gh release edit "$tag" --title "Borg Agent $version" --notes-file "$notes" --latest
  else
    gh release create "$tag" "$work/$tarball" "$work/${tarball}.sha256"       --title "Borg Agent $version"       --notes-file "$notes"       --latest
  fi
  rm -rf -- "$work"
}

raw_version="$(workspace_version)" ||
  die "could not read [workspace.package].version from Cargo.toml"
current_version="$(base_version "$raw_version")"
validate_version "$current_version" ||
  die "workspace version '$raw_version' is not stable SemVer (or X.Y.Z-dev)"

if [[ "$mode" == "verify-tag" ]]; then
  [[ "$raw_version" == "$current_version" ]] ||
    die "workspace version '$raw_version' must be stable SemVer on a release tag"
  [[ "$1" == "v$current_version" ]] ||
    die "tag '$1' does not match workspace version v$current_version"
  python3 "$script_dir/release-notes.py" verify "$current_version" CHANGELOG.md
  echo "Release tag $1 matches workspace version and notes for $current_version."
  exit 0
fi

require_disk_space 5242880
export CARGO_INCREMENTAL=0

requested_version="${1:-}"
requested_version="${requested_version#v}"
if [[ -n "$requested_version" ]]; then
  validate_version "$requested_version" ||
    die "requested version '$requested_version' must be stable SemVer (X.Y.Z)"
fi
remote="${BORG_RELEASE_REMOTE:-origin}"
branch="${BORG_RELEASE_BRANCH:-main}"

worktree_status="$(git status --porcelain --untracked-files=all)"
release_file_status="$(git status --porcelain --untracked-files=all -- "${RELEASE_FILES[@]}")"
[[ -z "$release_file_status" ]] ||
  die "release version files and CHANGELOG.md must be clean before release"
if [[ -n "$worktree_status" ]]; then
  echo "release: continuing with unrelated worktree changes; only release version files and CHANGELOG.md will be committed" >&2
fi
[[ "$(git branch --show-current)" == "$branch" ]] ||
  die "release must run from branch '$branch'"
git remote get-url "$remote" >/dev/null 2>&1 ||
  die "git remote '$remote' does not exist"

# Agents land on main under this lock (see AGENTS.md). Hold it for the whole
# release so a landing cannot move main between verification and the atomic
# push, which would reject the push and abort the release.
landing_lock="$(git rev-parse --path-format=absolute --git-common-dir)/borg-landing.lock"
if command -v flock >/dev/null 2>&1; then
  exec {landing_lock_fd}>"$landing_lock"
  if ! flock -n "$landing_lock_fd"; then
    echo "release: waiting for an in-progress landing to finish" >&2
    flock "$landing_lock_fd"
  fi
else
  echo "release: flock unavailable; not serialising with agent landings" >&2
fi

echo "Fetching $remote/$branch and release tags..."
git fetch --quiet "$remote" "$branch" --tags

remote_head="$(git rev-parse "refs/remotes/$remote/$branch")"
local_head="$(git rev-parse HEAD)"
[[ "$local_head" == "$remote_head" ]] ||
  die "local $branch must exactly match $remote/$branch before release"

recovered=0
tag="v$current_version"
current_tag_commit=""
if current_tag_commit="$(git rev-parse --verify "refs/tags/$tag^{commit}" 2>/dev/null)" &&
  ! git ls-remote --quiet --exit-code "$remote" "refs/tags/$tag" >/dev/null 2>&1 &&
  [[ "$current_tag_commit" == "$local_head" ]] &&
  [[ "$raw_version" == "$current_version" ]]; then
  recovered=1
  target_version="$current_version"
else
  if [[ -n "$requested_version" ]]; then
    target_version="$requested_version"
  elif [[ "$release_kind" == "minor" ]]; then
    target_version="$(next_minor_version "$current_version")"
  else
    target_version="$(next_patch_version "$current_version")"
  fi
  version_is_greater "$target_version" "$current_version" ||
    die "target $target_version must be newer than current version $current_version"
  tag="v$target_version"
fi

if [[ "$release_kind" == "minor" && -n "$requested_version" ]]; then
  expected_minor="$(next_minor_version "$current_version")"
  [[ "$requested_version" == "$expected_minor" ]] ||
    die "minor release target must be $expected_minor (got $requested_version)"
fi

if [[ "$recovered" -eq 0 ]] && git rev-parse --quiet --verify "refs/tags/$tag^{commit}" >/dev/null; then
  die "tag $tag already exists"
fi

if [[ "$recovered" -eq 1 ]]; then
  python3 "$script_dir/release-notes.py" verify "$target_version" CHANGELOG.md
  echo "Recovered pending tag release: $target_version (version bump already committed)"
else
  python3 "$script_dir/release-notes.py" check "$current_version" CHANGELOG.md
  echo "Release plan: $current_version -> $target_version"
fi

if [[ "$mode" == "check" ]]; then
  run_release_checks
  if [[ "$recovered" -eq 1 ]]; then
    echo "Release checks passed. Run 'just release' to publish v$target_version."
  else
    echo "Release checks passed. Run 'just release${requested_version:+ $requested_version}' to publish."
  fi
  exit 0
fi

if [[ "$recovered" -eq 1 ]]; then
  run_release_checks
  if ! git rev-parse --quiet --verify "refs/tags/$tag^{commit}" >/dev/null; then
    git tag -a "$tag" -m "Borg Agent $target_version"
  fi
  echo "Pushing $tag atomically to $remote to publish $tag..."
  git push --atomic "$remote" "HEAD:refs/heads/$branch" "refs/tags/$tag"
  publish_github_release "$target_version" "$tag"
  echo "Published $tag ($REPOSITORY_URL/releases/tag/$tag)."
  exit 0
fi

backup_dir="$(mktemp -d "${TMPDIR:-/tmp}/borg-release-backup.XXXXXX")"
for file in "${RELEASE_FILES[@]}"; do
  mkdir -p -- "$backup_dir/$(dirname "$file")"
  cp -- "$file" "$backup_dir/$file"
done
committed=0

cleanup() {
  local status="$?"
  trap - EXIT
  if [[ "$status" -ne 0 && "$committed" -eq 0 ]]; then
    for file in "${RELEASE_FILES[@]}"; do
      if [[ -f "$backup_dir/$file" ]]; then
        cp -f -- "$backup_dir/$file" "$file"
      fi
    done
    echo "release: restored release files after failure" >&2
  elif [[ "$status" -ne 0 ]]; then
    echo "release: the release commit was retained; inspect it before retrying the atomic push" >&2
  fi
  rm -rf -- "$backup_dir"
  exit "$status"
}
trap cleanup EXIT
trap "exit 130" INT
trap "exit 143" TERM

update_release_versions "$target_version"
python3 "$script_dir/release-notes.py" stamp "$current_version" "$target_version" CHANGELOG.md

# Refresh workspace package versions in Cargo.lock before enforcing --locked.
run_build cargo check --workspace --all-targets

[[ "$(workspace_version)" == "$target_version" ]] ||
  die "workspace version did not update to $target_version"

run_release_checks

# Commit only the release files. Other staged or concurrently generated work
# must remain in the working tree and must never hitchhike into a release commit.
git commit --only "${RELEASE_FILES[@]}" -m "Release Borg Agent $target_version"
committed=1
git tag -a "$tag" -m "Borg Agent $target_version"

echo "Pushing $tag atomically to $remote to publish $tag..."
git push --atomic "$remote" "HEAD:refs/heads/$branch" "refs/tags/$tag"
publish_github_release "$target_version" "$tag"

echo "Published $tag ($REPOSITORY_URL/releases/tag/$tag)."
