#!/usr/bin/env bash
set -euo pipefail

readonly REPOSITORY_URL="https://github.com/borg-ml/agent"
if [[ -z "${TMPDIR:-}" ]]; then
  export TMPDIR="${XDG_CACHE_HOME:-$HOME/.cache}/borg-release-tmp"
  mkdir -p -- "$TMPDIR"
fi

readonly VERSION_PATTERN='^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$'

readonly RELEASE_FILES=(
  CHANGELOG.md
  borg/src/bin/borg_main.grl
  borg/src/bin/capture_main.grl
  borg/src/bin/display_main.grl
  borg/src/bin/relay_main.grl
  borg/ui/borg_ui.grl
  borg/src/runtime/rt_daemon.grl
  borg/src/tools/tool_lsp.grl
  borg/src/tools/tool_mcp.grl
  borg/src/tui/tui_widgets.grl
  packages/borg-client-ts/package.json
)

die() {
  echo "release: $*" >&2
  exit 1
}

workspace_version_from_stdin() {
  awk '
    /^const VERSION: string = "[^"]+";$/ {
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
  workspace_version_from_stdin <borg/src/bin/borg_main.grl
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
        "borg/src/bin/borg_main.grl",
        r'(?m)^(const VERSION: string = ")([^"]+)(";)$',
        rf'\g<1>{target}\g<3>',
    ),
    (
        "borg/src/bin/display_main.grl",
        r'(?m)^(const VERSION: string = ")([^"]+)(";)$',
        rf'\g<1>{target}\g<3>',
    ),
    (
        "borg/src/bin/capture_main.grl",
        r'(?m)^(const VERSION: string = "borg-capture )([^ ]+)( \(grail [^)]+\)";)$',
        rf'\g<1>{target}\g<3>',
    ),
    (
        "borg/src/bin/relay_main.grl",
        r'(?m)^(const VERSION: string = "borg-relay )([^"]+)(";)$',
        rf'\g<1>{target}\g<3>',
    ),
    (
        "borg/ui/borg_ui.grl",
        r'(?m)^(const VERSION: string = ")([^"]+)(";)$',
        rf'\g<1>{target}\g<3>',
    ),
    (
        "borg/src/runtime/rt_daemon.grl",
        r'(?m)^(pub const VERSION: string = ")([^"]+)(";)$',
        rf'\g<1>{target}\g<3>',
    ),
    (
        "borg/src/tools/tool_lsp.grl",
        r'(?m)^(const CLIENT_VERSION: string = ")([^"]+)(";)$',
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
  # shellcheck disable=SC2329 # invoked by the EXIT trap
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
  TMPDIR="$test_tmp" run_build just proto-test
  TMPDIR="$test_tmp" run_build just client-test
  TMPDIR="$test_tmp" run_build just bins
  if [[ "$(uname -s)" == "Linux" ]]; then
    BORG_DISPLAY_BIN="$PWD/borg/build/borg-display" run_build ./native/borg_display_ffi/build.sh test
  fi
  # Once the release binaries exist, live tests only read them. Grail
  # suites build separate executables. Wait for both, even if one fails.
  TMPDIR="$test_tmp" run_build bash -eu -c '
    just e2e & live=$!
    rc=0
    just test-release || rc=$?
    wait "$live" || rc=$?
    exit "$rc"
  '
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
elif [[ "${1:-}" == "--resume-publish" ]]; then
  [[ $# -eq 2 ]] || die "usage: $0 --resume-publish TAG"
  release_kind="resume"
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

for command in just git awk python3 tar; do
  command -v "$command" >/dev/null 2>&1 || die "required command '$command' was not found"
done

if [[ "$mode" == "release" ]]; then
  [[ $(uname -sm) == 'Linux x86_64' ]] || die "publish from Linux x86-64; CI supplies the desktop packages"
  command -v gh >/dev/null 2>&1 || die "required command 'gh' was not found"
  command -v timeout >/dev/null 2>&1 || die "required command 'timeout' was not found"
  gh auth status >/dev/null 2>&1 || die "'gh' is not authenticated; run 'gh auth login' before releasing"
fi

# Only the tagged push is trusted: a manual test build or another branch
# must never supply binaries for a public release.
desktop_packages() {
  local tag=$1 destination=$2 commit run='' name attempt
  commit=$(git rev-parse "refs/tags/$tag^{commit}")
  for _ in {1..24}; do
    run=$(gh run list --workflow desktop.yml --event push --branch "$tag" --commit "$commit" \
      --limit 1 --json databaseId --jq '.[0].databaseId // empty')
    [[ -n $run ]] && break
    sleep 5
  done
  [[ $run =~ ^[0-9]+$ ]] || die "no desktop.yml run for $tag at $commit"
  # GitHub drops a job it finds no runner for within 15 minutes, Apple Silicon above all.
  for attempt in 1 2 3 4 5; do
    gh run watch "$run" --exit-status --interval 15 >/dev/null && break
    ((attempt < 5)) || die "desktop builds failed; inspect gh run view $run"
    [[ -z $(gh run view "$run" --json jobs --jq '.jobs[] | select(.conclusion == "failure") | .name') ]] ||
      die "desktop builds failed; inspect gh run view $run"
    echo "release: no runner was free; retrying the remaining desktop builds" >&2
    gh run rerun "$run" --failed
    sleep 10
  done
  # Fetch the five independent archives together. Retry just the failed
  # transfer, and verify every archive before creating the release draft.
  local -a transfers=()
  local failed=0 pid
  for name in borg-{x86_64,aarch64}-apple-darwin.tar.gz borg-{x86_64,aarch64}-pc-windows-msvc.zip borg-ios-unsigned.ipa; do
    download_package "$run" "$name" "$destination" &
    transfers+=("$!")
  done
  for pid in "${transfers[@]}"; do wait "$pid" || failed=1; done
  ((failed == 0)) || die "could not verify all desktop artifacts from run $run"
}

download_package() {
  local run=$1 name=$2 destination=$3 artifact dir attempt
  artifact=${name%.tar.gz}
  artifact=${artifact%.zip}
  artifact=${artifact%.ipa}
  dir="$destination/ci-$artifact"
  for attempt in 1 2 3; do
    rm -rf -- "$dir"
    if gh run download "$run" --name "$artifact" --dir "$dir"; then break; fi
    ((attempt < 3)) || die "failed to download $artifact from run $run"
    echo "release: retrying $artifact (attempt $attempt/3)" >&2
    sleep $((attempt * 5))
  done
  [[ -s $dir/$name && -s $dir/$name.sha256 ]] || die "missing $name or checksum from run $run"
  (cd "$dir" && [[ $(sha256sum "$name") == "$(cat "$name.sha256")" ]]) || die "invalid checksum for $name"
  mv "$dir/$name" "$dir/$name.sha256" "$destination/"
  rm -rf -- "$dir"
  echo "Verified $name"
}

publish_github_release() {
  local version="$1"
  local tag="$2"
  local work stage tarball notes prev_tag
  work="$(mktemp -d "${TMPDIR:-/tmp}/borg-gh-release.XXXXXX")"
  stage="$work/stage"
  mkdir -p -- "$stage"
  BORG_REQUIRE_GUI=1 ./borg/tools/build.sh install --release "$stage"
  [[ -x "$stage/bin/borg-ui" ]] || die "staged release is missing first-class GUI binary bin/borg-ui"
  [[ -L "$stage/bin/borg-tui" || -x "$stage/bin/borg-tui" ]] || die "staged release is missing first-class TUI binary bin/borg-tui"
  [[ -f "$stage/share/applications/borg-ui.desktop" ]] || die "staged release is missing share/applications/borg-ui.desktop"
  [[ -f "$stage/share/icons/hicolor/512x512/apps/borg-ui.png" ]] || die "staged release is missing borg-ui icon"
  for b in borg-ui borg borgd borg-relay borg-capture borg-display; do
    if [ -x "$stage/bin/$b" ]; then
      ldd_out="$(ldd "$stage/bin/$b")"
      if printf '%s\n' "$ldd_out" | grep -qE "not found|$repo_root/native/dist/lib"; then
        die "staged $b has unresolved or checkout-local shared library:\n$ldd_out"
      fi
    fi
  done
  tarball=borg-x86_64-unknown-linux-gnu.tar.gz
  tar -C "$stage" -czf "$work/$tarball" bin lib share
  (cd "$work" && sha256sum "$tarball" > "$tarball.sha256")
  apk=borg-android-arm64.apk
  echo "Building signed Android arm64 APK ($version)..."
  bash borg/phone/android/build.sh "$work/$apk" arm64-v8a
  PATH="${JAVA_HOME:-$HOME/Android/jdk}/bin:$PATH" "${ANDROID_HOME:-$HOME/Android/Sdk}/build-tools/35.0.0/apksigner" \
    verify --print-certs "$work/$apk" | grep -q "SHA-256 digest: e50a4d89776f229673dadec21af05c464fc0095ab05c22b618db82f62ba44633" ||
    die "$apk is not signed with the published app key (BORG_KEYSTORE)"
  (cd "$work" && sha256sum "$apk" > "$apk.sha256")
  desktop_packages "$tag" "$work"
  notes="$work/release-notes.md"
  python3 "$script_dir/release-notes.py" extract "$version" CHANGELOG.md > "$notes"
  if prev_tag="$(git describe --tags --abbrev=0 --match 'v*' "${tag}^" 2>/dev/null)"; then
    printf '\n[Full changelog](%s/compare/%s...%s)\n' "$REPOSITORY_URL" "$prev_tag" "$tag" >> "$notes"
  fi
  echo "Staging GitHub Release $tag with verified Linux, macOS, Windows, Android and iOS packages..."
  if gh release view "$tag" >/dev/null 2>&1; then
    [[ $(gh release view "$tag" --json isDraft --jq .isDraft) == true ]] || die "$tag is already public"
  else
    gh release create "$tag" --draft --verify-tag --title "Borg Agent $version" --notes-file "$notes"
  fi
  local asset attempt uploaded
  local -a assets=(
    "$work/borg-x86_64-unknown-linux-gnu.tar.gz"
    "$work/borg-x86_64-unknown-linux-gnu.tar.gz.sha256"
    "$work/borg-x86_64-apple-darwin.tar.gz"
    "$work/borg-x86_64-apple-darwin.tar.gz.sha256"
    "$work/borg-aarch64-apple-darwin.tar.gz"
    "$work/borg-aarch64-apple-darwin.tar.gz.sha256"
    "$work/borg-x86_64-pc-windows-msvc.zip"
    "$work/borg-x86_64-pc-windows-msvc.zip.sha256"
    "$work/borg-aarch64-pc-windows-msvc.zip"
    "$work/borg-aarch64-pc-windows-msvc.zip.sha256"
    "$work/borg-android-arm64.apk"
    "$work/borg-android-arm64.apk.sha256"
    "$work/borg-ios-unsigned.ipa"
    "$work/borg-ios-unsigned.ipa.sha256"
  )
  # gh uploads a batch concurrently. A retry or a resumed draft only
  # uploads files whose remote digest does not match the verified copy.
  local -a pending=()
  local digest
  for attempt in {1..6}; do
    uploaded=$(gh release view "$tag" --json isDraft,assets --jq '
      if .isDraft then .assets[] | select(.state == "uploaded") | [.digest, .name] | @tsv
      else error("release is already public") end')
    pending=()
    for asset in "${assets[@]}"; do
      [[ -s "$asset" ]] || die "missing staged release asset: $asset"
      digest=$(sha256sum "$asset")
      if ! grep -Fxq "sha256:${digest%% *}"$'\t'"${asset##*/}" <<<"$uploaded"; then
        pending+=("$asset")
      fi
    done
    ((${#pending[@]} > 0)) || break
    ((attempt <= 5)) || die "could not verify ${#pending[@]} uploaded assets for $tag"
    echo "Uploading ${#pending[@]} release assets (attempt $attempt/5)..."
    # A connection can stay open after the last byte without a response.
    # Recheck the draft after two minutes; give slower links longer on retry.
    timeout --kill-after=10s "$((attempt * 120))s" gh release upload "$tag" "${pending[@]}" --clobber || sleep $((attempt * 5))
  done
  for attempt in 1 2 3; do
    if gh release edit "$tag" --notes-file "$notes" --draft=false --latest; then
      break
    fi
    ((attempt < 3)) || die "failed to publish draft release $tag"
    echo "release: publishing $tag failed (attempt $attempt/3); retrying..." >&2
    sleep $((attempt * 5))
  done
  [[ $(gh release view "$tag" --json isDraft --jq .isDraft) == false ]] || die "release $tag is still a draft after publish"
  echo "Updating rolling Android pre-release link..."
  bash "${publish_script_root:-$repo_root}/borg/phone/android/publish.sh" "$work/$apk"
  rm -rf -- "$work"
}

raw_version="$(workspace_version)" ||
  die "could not read VERSION from borg/src/bin/borg_main.grl"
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

if [[ $release_kind == resume ]]; then
  tag="v$requested_version"
  tag_commit="$(git rev-parse "refs/tags/$tag^{commit}")"
  [[ $raw_version == "$requested_version" ]] ||
    die "resume requires workspace version $requested_version (got $raw_version)"
  git diff --quiet HEAD -- || die "resume requires a clean release checkout"
  git merge-base --is-ancestor "$tag_commit" "$remote_head" || die "$tag is not part of $remote/$branch"
  # The initial publish unlocks main before waiting on CI. Landings can then
  # advance it, so package the exact pushed tree, not the current checkout.
  remote_tag=$(git ls-remote --exit-code --refs "$remote" "refs/tags/$tag" | cut -f1)
  [[ $remote_tag == "$(git rev-parse "refs/tags/$tag")" ]] || die "remote tag differs for $tag"
  resume_root=$repo_root
  publish_script_root=$resume_root
  release_tree=$(mktemp -d "${TMPDIR:-/tmp}/borg-resume.XXXXXX")
  git worktree add --quiet --detach "$release_tree" "$tag_commit"
  trap 'cd "$resume_root"; git worktree remove --force "$release_tree"' EXIT
  cd "$release_tree"
  repo_root=$PWD
  script_dir=$repo_root/scripts
  unset BORG_OUT_DIR BORG_BIN_DIR BORG_SKIP_NATIVE_REBUILD GRAIL_CACHE_DIR
  [[ $(git rev-parse HEAD) == "$tag_commit" && $(workspace_version) == "$requested_version" ]] ||
    die "resume checkout does not match $tag"
  if [[ -n ${landing_lock_fd:-} ]]; then flock -u "$landing_lock_fd"; fi
  echo "Resuming from isolated $tag ($tag_commit); leaving $branch at $local_head."
  python3 "$script_dir/release-notes.py" verify "$current_version" CHANGELOG.md
  publish_github_release "$current_version" "$tag"
  echo "Published $tag ($REPOSITORY_URL/releases/tag/$tag)."
  exit 0
fi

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
  if [[ -n "${landing_lock_fd:-}" ]]; then
    exec {landing_lock_fd}>&-
    landing_lock_fd=""
  fi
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
# Release the landing lock before waiting on GitHub Actions so other agents can land on main.
if [[ -n "${landing_lock_fd:-}" ]]; then
  exec {landing_lock_fd}>&-
  landing_lock_fd=""
fi
publish_github_release "$target_version" "$tag"

echo "Published $tag ($REPOSITORY_URL/releases/tag/$tag)."
