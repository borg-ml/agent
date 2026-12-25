#!/usr/bin/env bash
# Puts an APK where the phone gets the latest one: borg/phone/android/publish.sh FILE.apk
#   https://github.com/borg-ml/agent/releases/download/android/borg-android.apk
# A pre-release of its own, never the "latest" one: `borg update` and the installer take that.
set -euo pipefail
apk=$1; repo=${BORG_REPO:-borg-ml/agent}
: "${ANDROID_HOME:=$HOME/Android/Sdk}"
: "${JAVA_HOME:=$HOME/Android/jdk}"
export PATH="$JAVA_HOME/bin:$PATH"
tools=$ANDROID_HOME/build-tools/35.0.0
# An update installs only over an app signed with the same key.
want=f8dded541d0649e75b2f646fafb13534fa26c5544f5aa3fa34993c57e8dd07fe
"$tools/apksigner" verify --print-certs "$apk" | grep -q "SHA-256 digest: $want" ||
    { echo "$apk is not signed with the published app's key (BORG_KEYSTORE)" >&2; exit 1; }
version=$("$tools/aapt2" dump badging "$apk" | sed -n "s/.*versionName='\([^']*\)'.*/\1/p" | head -1)
stage=$(mktemp -d); trap 'rm -rf "$stage"' EXIT
cp "$apk" "$stage/borg-android.apk"
(cd "$stage" && sha256sum borg-android.apk > borg-android.apk.sha256)
notes="Preview of Borg for Android 11 and later on arm64 phones with Vulkan 1.3. Built $(date -u '+%Y-%m-%d %H:%M') UTC, version $version.

Download \`borg-android.apk\`, open it and allow the install. Then run \`borg pair\` on your computer and scan the code with the phone's camera. A new build installs over the last one and keeps the pairing.

This page always holds the newest build."
if gh release view android -R "$repo" >/dev/null 2>&1; then
    gh release upload android -R "$repo" --clobber "$stage"/*
    gh release edit android -R "$repo" --prerelease --notes "$notes"
else
    gh release create android -R "$repo" --prerelease --latest=false --title "Borg for Android (preview)" --notes "$notes" "$stage"/*
fi
