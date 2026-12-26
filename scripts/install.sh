#!/usr/bin/env sh
# Borg Agent installer for macOS and Linux.
# Usage:
#   curl -fsSL https://raw.githubusercontent.com/borg-ml/agent/main/scripts/install.sh | sh
# Optional environment variables:
#   BORG_VERSION      - release tag or version (default: latest)
#   BORG_PREFIX       - Linux install prefix (default: $HOME/.local)
#   BORG_INSTALL_DIR  - macOS launcher directory (default: $HOME/.local/bin)
#   BORG_REPO         - GitHub repo slug (default: borg-ml/agent)
set -eu

REPO="${BORG_REPO:-borg-ml/agent}"
PREFIX="${BORG_PREFIX:-$HOME/.local}"
INSTALL_DIR="${BORG_INSTALL_DIR:-$PREFIX/bin}"

say()  { printf '%s\n' "$*"; }
step() { printf '==> %s\n' "$*"; }
die()  { printf 'error: %s\n' "$*" >&2; exit 1; }

need_cmd() {
  command -v "$1" >/dev/null 2>&1 || die "missing required command: $1"
}

need_cmd curl
need_cmd tar

OS="$(uname -s)"
ARCH_RAW="$(uname -m)"
case "$ARCH_RAW" in
  x86_64|amd64)  ARCH="x86_64" ;;
  arm64|aarch64) ARCH="aarch64" ;;
  *) die "unsupported CPU architecture: $ARCH_RAW" ;;
esac

case "$OS" in
  Darwin)
    ASSET="borg-${ARCH}-apple-darwin.tar.gz"
    IS_MACOS=1
    ;;
  Linux)
    [ "$ARCH" = "x86_64" ] || die "prebuilt Linux binaries currently support x86_64 (found $ARCH); build from source with 'just install'"
    ASSET="borg-x86_64-unknown-linux-gnu.tar.gz"
    IS_MACOS=0
    ;;
  *)
    die "unsupported OS: $OS (on Windows, run scripts/install.ps1 in PowerShell)"
    ;;
esac

if [ -n "${BORG_VERSION:-}" ]; then
  case "$BORG_VERSION" in
    v*) TAG="$BORG_VERSION" ;;
    *)  TAG="v$BORG_VERSION" ;;
  esac
else
  TAG="$(curl -fsSL -H 'User-Agent: borg-installer' "https://api.github.com/repos/$REPO/releases/latest" \
    | sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' | head -n 1)"
  [ -n "$TAG" ] || die "could not determine latest release tag from GitHub ($REPO)"
fi

BASE_URL="https://github.com/$REPO/releases/download/$TAG"
TMP="$(mktemp -d "${TMPDIR:-/tmp}/borg-install.XXXXXX")"
trap 'rm -rf "$TMP"' EXIT INT TERM

step "Downloading Borg $TAG ($OS $ARCH)..."
curl -fsSL --retry 3 --retry-delay 1 -H 'User-Agent: borg-installer' "$BASE_URL/$ASSET" -o "$TMP/$ASSET"
curl -fsSL --retry 3 --retry-delay 1 -H 'User-Agent: borg-installer' "$BASE_URL/$ASSET.sha256" -o "$TMP/$ASSET.sha256"

step "Verifying SHA-256 checksum..."
EXPECTED="$(awk '{print tolower($1)}' "$TMP/$ASSET.sha256" | head -n 1)"
if command -v sha256sum >/dev/null 2>&1; then
  ACTUAL="$(sha256sum "$TMP/$ASSET" | awk '{print tolower($1)}')"
elif command -v shasum >/dev/null 2>&1; then
  ACTUAL="$(shasum -a 256 "$TMP/$ASSET" | awk '{print tolower($1)}')"
else
  die "neither sha256sum nor shasum is installed"
fi
[ -n "$EXPECTED" ] && [ "$ACTUAL" = "$EXPECTED" ] || die "SHA-256 mismatch for $ASSET: expected $EXPECTED, got $ACTUAL"

mkdir -p "$INSTALL_DIR"
if [ "$IS_MACOS" -eq 1 ]; then
  step "Installing borg launcher to $INSTALL_DIR/borg..."
  mkdir -p "$TMP/extract"
  tar -xzf "$TMP/$ASSET" -C "$TMP/extract"
  [ -f "$TMP/extract/borg" ] || die "expected top-level borg inside $ASSET"
  cp "$TMP/extract/borg" "$INSTALL_DIR/borg.tmp.$$"
  chmod 755 "$INSTALL_DIR/borg.tmp.$$"
  mv -f "$INSTALL_DIR/borg.tmp.$$" "$INSTALL_DIR/borg"
  RUNTIME_DIR="$HOME/Library/Application Support/Borg/runtime"
  if [ -d "$RUNTIME_DIR" ] && [ -d "$TMP/extract/bin" ]; then
    STAGE="$HOME/Library/Application Support/Borg/.runtime-new.$$"
    mkdir -p "$STAGE"
    cp -R "$TMP/extract/bin" "$STAGE/bin"
    [ -d "$TMP/extract/share" ] && cp -R "$TMP/extract/share" "$STAGE/share"
    OLD="$HOME/Library/Application Support/Borg/.runtime-old.$$"
    mv "$RUNTIME_DIR" "$OLD" && mv "$STAGE" "$RUNTIME_DIR" && rm -rf "$OLD"
  fi
  BORG_BIN="$INSTALL_DIR/borg"
  # Install ~/Applications/Borg.app so Spotlight, Launchpad, and the Dock show the Borg logo.
  if [ -f "$TMP/extract/bin/borg-ui" ]; then
    APP_BUNDLE="$HOME/Applications/Borg.app"
    APP_STAGE="$HOME/Applications/.Borg.app.new.$$"
    mkdir -p "$APP_STAGE/Contents/MacOS" "$APP_STAGE/Contents/Resources"
    if [ -f "$TMP/extract/share/borg/Borg.icns" ]; then
      cp "$TMP/extract/share/borg/Borg.icns" "$APP_STAGE/Contents/Resources/Borg.icns"
    fi
    cat > "$APP_STAGE/Contents/MacOS/Borg" <<'LAUNCH'
#!/bin/sh
RUNTIME="$HOME/Library/Application Support/Borg/runtime"
if [ ! -x "$RUNTIME/bin/borg-ui" ]; then
  if [ -x "$HOME/.local/bin/borg" ]; then
    "$HOME/.local/bin/borg" --version >/dev/null 2>&1 || true
  fi
fi
if [ -x "$RUNTIME/bin/borg-ui" ]; then
  exec "$RUNTIME/bin/borg-ui" "$@"
fi
exec "$HOME/.local/bin/borg" "$@"
LAUNCH
    chmod 755 "$APP_STAGE/Contents/MacOS/Borg"
    APP_VER="${TAG#v}"
    cat > "$APP_STAGE/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleDevelopmentRegion</key><string>en</string>
  <key>CFBundleDisplayName</key><string>Borg</string>
  <key>CFBundleExecutable</key><string>Borg</string>
  <key>CFBundleIconFile</key><string>Borg</string>
  <key>CFBundleIdentifier</key><string>ml.borg.desktop</string>
  <key>CFBundleInfoDictionaryVersion</key><string>6.0</string>
  <key>CFBundleName</key><string>Borg</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>${APP_VER}</string>
  <key>CFBundleVersion</key><string>${APP_VER}</string>
  <key>NSHighResolutionCapable</key><true/>
  <key>NSLocalNetworkUsageDescription</key><string>Borg connects to your daemon and paired devices on your local network or Tailscale.</string>
  <key>NSMicrophoneUsageDescription</key><string>Borg uses the microphone for voice dictation into the composer.</string>
</dict>
</plist>
PLIST
    rm -rf "$APP_BUNDLE"
    mv "$APP_STAGE" "$APP_BUNDLE"
    touch "$APP_BUNDLE" 2>/dev/null || true
    say "Installed $APP_BUNDLE"
  fi
else
  step "Installing Borg into $PREFIX..."
  mkdir -p "$PREFIX"
  tar -xzf "$TMP/$ASSET" -C "$PREFIX"
  if [ -d "$PREFIX/share/applications" ] && command -v update-desktop-database >/dev/null 2>&1; then
    update-desktop-database "$PREFIX/share/applications" >/dev/null 2>&1 || true
  fi
  if [ -d "$PREFIX/share/icons/hicolor" ] && command -v gtk-update-icon-cache >/dev/null 2>&1; then
    gtk-update-icon-cache -f -t "$PREFIX/share/icons/hicolor" >/dev/null 2>&1 || true
  fi
  BORG_BIN="$PREFIX/bin/borg"
  INSTALL_DIR="$PREFIX/bin"
fi

step "Verifying installation..."
if [ "$IS_MACOS" -eq 0 ] && [ -x "$PREFIX/bin/borg-ui" ]; then
  GUI_VER="$("$PREFIX/bin/borg-ui" --version)"
  say "Installed $GUI_VER (GUI)"
fi
VER="$("$BORG_BIN" --version)"
say "Installed $VER (CLI / TUI)"

case ":$PATH:" in
  *":$INSTALL_DIR:"*) ;;
  *)
    say ""
    say "Add Borg to your PATH:"
    say "  export PATH=\"$INSTALL_DIR:\$PATH\""
    ;;
esac

say ""
say "Next steps:"
if [ "$IS_MACOS" -eq 1 ] && [ -d "$HOME/Applications/Borg.app" ]; then
  say "  open -a Borg       Launch Borg GUI (also in ~/Applications and Spotlight)"
  say "  borg               Launch Borg from this terminal"
elif [ "$IS_MACOS" -eq 0 ] && [ -x "$PREFIX/bin/borg-ui" ]; then
  say "  borg               Launch Borg GUI (or run 'borg-ui' / open Borg from your app launcher)"
  say "  borg-tui           Launch Borg TUI in this terminal"
else
  say "  borg               Launch Borg in this terminal"
fi
say "  borg up            Enable remote access, start background service, and show pairing code"
