#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
BORG_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"
REPO_ROOT="$(cd "$BORG_DIR/.." && pwd)"
GRAIL_CACHE_DIR="${GRAIL_CACHE_DIR:-$BORG_DIR/.work/cache}"
BORG_OUT_DIR="${BORG_OUT_DIR:-$BORG_DIR/build}"

. "$SCRIPT_DIR/grail-toolchain.sh"
GRAIL_COMPILER="$GRAIL_BIN"
mkdir -p "$GRAIL_CACHE_DIR" "$BORG_OUT_DIR"

MODULE_ROOTS=(
  --module-root "$BORG_DIR/src/ffi"
  --module-root "$BORG_DIR/src/core"
  --module-root "$BORG_DIR/src/net"
  --module-root "$BORG_DIR/src/runtime"
  --module-root "$BORG_DIR/src/providers"
  --module-root "$BORG_DIR/src/tools"
  --module-root "$BORG_DIR/src/tui"
  --module-root "$BORG_DIR/src/bin"
  --module-root "$BORG_DIR/src/client"
  --module-root "$BORG_DIR/src/display"
  --module-root "$GRAIL_HOME/lib"
)

export GRAIL_CACHE_DIR
export GRAIL_LINKER="$SCRIPT_DIR/borg-link.sh"

ensure_native_dist() {
  if [ "${BORG_SKIP_NATIVE_REBUILD:-0}" = "1" ]; then
    return 0
  fi
  if [ "$(uname -s)" != "Linux" ]; then
    return 0
  fi
  local stamp="$REPO_ROOT/native/dist/link_flags.txt"
  local need_rebuild=0
  if [ ! -f "$stamp" ]; then
    need_rebuild=1
  elif [ -n "$(find "$REPO_ROOT/native" \
      \( -path "$REPO_ROOT/native/dist" \
         -o -path "$REPO_ROOT/native/*/build" \
         -o -path "$REPO_ROOT/native/*/build-asan" \
         -o -path "$REPO_ROOT/native/tests" \) -prune \
      -o -type f -newer "$stamp" -print -quit)" ]; then
    need_rebuild=1
  fi
  if [ "$need_rebuild" -eq 1 ]; then
    echo "=== REBUILD native/dist ==="
    env -u GRAIL_LINKER "$REPO_ROOT/native/build_all.sh" dist
  fi
}

cmd="${1:-help}"
shift || true

case "$cmd" in
  which)
    echo "$GRAIL_COMPILER"
    ;;
  check)
    exec "$GRAIL_COMPILER" check "${MODULE_ROOTS[@]}" "$@"
    ;;
  build)
    ensure_native_dist
    exec "$GRAIL_COMPILER" build --cache "${MODULE_ROOTS[@]}" "$@"
    ;;
  run)
    ensure_native_dist
    exec "$GRAIL_COMPILER" run "${MODULE_ROOTS[@]}" "$@"
    ;;
  test-one)
    # Build and run a single test .grl file cleanly into borg/build/<stem>
    rel_flags=()
    src=""
    bin_args=()
    for arg in "$@"; do
      if [ "$arg" = "--release" ] && [ ${#bin_args[@]} -eq 0 ]; then
        rel_flags+=(--release)
      elif [ -z "$src" ]; then
        src="$arg"
      else
        bin_args+=("$arg")
      fi
    done
    if [ -z "$src" ]; then
      echo "Usage: $0 test-one [--release] FILE [ARGS...]" >&2
      exit 2
    fi
    ensure_native_dist
    stem="$(basename "$src" .grl)"
    suffix=""
    if [ ${#rel_flags[@]} -gt 0 ]; then
      suffix="_rel"
    fi
    out="$BORG_OUT_DIR/${stem}${suffix}"
    "$GRAIL_COMPILER" build --cache "${rel_flags[@]}" "${MODULE_ROOTS[@]}" -o "$out" "$src"
    exec "$out" "${bin_args[@]}"
    ;;
  test)
    rel_flags=()
    filter=""
    for arg in "$@"; do
      if [ "$arg" = "--release" ]; then
        rel_flags+=(--release)
      elif [ -z "$filter" ]; then
        filter="$arg"
      fi
    done
    shopt -s nullglob
    tests=("$BORG_DIR"/tests/*_test.grl)
    if [ ${#tests[@]} -eq 0 ]; then
      echo "No tests in $BORG_DIR/tests/*_test.grl"
      exit 0
    fi
    ensure_native_dist
    suffix=""
    if [ ${#rel_flags[@]} -gt 0 ]; then
      suffix="_rel"
    fi
    passed=0
    failed=0
    for t in "${tests[@]}"; do
      stem="$(basename "$t" .grl)"
      if [ -n "$filter" ] && [[ "$stem" != *"$filter"* ]]; then
        continue
      fi
      if [ "$stem" = "display_test" ] && [ "$(uname -s)" != "Linux" ]; then
        continue
      fi
      extra_roots=()
      if [[ "$stem" == ui_* ]]; then
        gui_dir="${GRAIL_UI_DIR:-$HOME/grail-ui}"
        gfx_dir="${GRAIL_GRAPHICS_LIB_DIR:-$HOME/grail/.work/graphics}"
        if [ "$(uname -s)" != "Linux" ] || [ ! -d "$gui_dir/src" ] || [ ! -d "$gfx_dir" ]; then
          continue
        fi
        export GRAIL_UI_DIR="$gui_dir"
        export GRAIL_GRAPHICS_LIB_DIR="$gfx_dir"
        export BORG_NATIVE_LIB="$REPO_ROOT/native/dist/lib"
        extra_roots=(
          --module-root "$BORG_DIR/ui"
          --module-root "$gui_dir/src"
          --module-root "$gui_dir/access/src"
          --module-root "$gui_dir/text/src"
        )
      fi
      out="$BORG_OUT_DIR/${stem}${suffix}"
      echo "=== TEST $stem${suffix} ==="
      if "$GRAIL_COMPILER" build --cache "${rel_flags[@]}" "${extra_roots[@]}" "${MODULE_ROOTS[@]}" -o "$out" "$t" && "$out"; then
        passed=$((passed + 1))
      else
        failed=$((failed + 1))
      fi
    done
    echo "Summary: $passed passed, $failed failed"
    [ "$failed" -eq 0 ]
    ;;
  bins)
    ensure_native_dist
    # Grail's unit cache does not key whether a module is the program entry, so a `*_main`
    # module a test imports would be reused as a binary's entry (or vice versa) and fail to link.
    export GRAIL_CACHE_DIR="$GRAIL_CACHE_DIR/bins"
    mkdir -p "$GRAIL_CACHE_DIR"
    rel_flags=()
    for arg in "$@"; do
      if [ "$arg" = "--release" ]; then
        rel_flags+=(--release)
      fi
    done
    pairs=(
      "borg:borg_main.grl"
      "borgd:borgd_main.grl"
      "borg-relay:relay_main.grl"
      "borg-capture:capture_main.grl"
    )
    if [ "$(uname -s)" = "Linux" ]; then
      pairs+=("borg-display:display_main.grl")
    fi
    built=0
    for pair in "${pairs[@]}"; do
      bin_name="${pair%%:*}"
      src="$BORG_DIR/src/bin/${pair##*:}"
      if [ ! -f "$src" ]; then
        continue
      fi
      out="$BORG_OUT_DIR/$bin_name"
      echo "=== BUILD $bin_name (${rel_flags[*]:-dev}) ==="
      "$GRAIL_COMPILER" build --cache "${rel_flags[@]}" "${MODULE_ROOTS[@]}" -o "$out" "$src"
      if [ "${#rel_flags[@]}" -gt 0 ] && command -v strip >/dev/null 2>&1; then
        strip --strip-all "$out"
      fi
      built=$((built + 1))
    done
    echo "Built $built binaries into $BORG_OUT_DIR"
    ;;
  gtools)
    export GRAIL_CACHE_DIR="$GRAIL_CACHE_DIR/gtools"
    mkdir -p "$GRAIL_CACHE_DIR"
    rel_flags=()
    for arg in "$@"; do
      if [ "$arg" = "--release" ]; then
        rel_flags+=(--release)
      fi
    done
    gtools_list=(ggrep gfd gjson gfzf gdiff gwc gsd gloc gast gtools)
    built=0
    for t in "${gtools_list[@]}"; do
      src="$GRAIL_HOME/apps/$t/main.grl"
      if [ ! -f "$src" ]; then
        continue
      fi
      out="$BORG_OUT_DIR/$t"
      echo "=== BUILD $t (${rel_flags[*]:-dev}) ==="
      env -u GRAIL_LINKER "$GRAIL_COMPILER" build --cache "${rel_flags[@]}" --module-root "$GRAIL_HOME/lib" -o "$out" "$src"
      if [ "${#rel_flags[@]}" -gt 0 ] && command -v strip >/dev/null 2>&1; then
        strip --strip-all "$out"
      fi
      built=$((built + 1))
    done
    echo "Built $built Grail agent-tools into $BORG_OUT_DIR"
    ;;
  install)
    ensure_native_dist
    rel_flags=()
    prefix=""
    for arg in "$@"; do
      if [ "$arg" = "--release" ]; then
        rel_flags+=(--release)
      elif [ -z "$prefix" ]; then
        prefix="$arg"
      fi
    done
    prefix="${prefix:-$HOME/.local}"
    bindir="$prefix/bin"
    mkdir -p "$bindir"
    "$0" bins "${rel_flags[@]}"
    install_atomic() {
      local src="$1"
      local name="$2"
      if [ -x "$src" ]; then
        install -m 0755 "$src" "$bindir/$name.new"
        mv -f "$bindir/$name.new" "$bindir/$name"
        echo "Installed $bindir/$name"
      fi
    }
    libdir="$prefix/lib"
    mkdir -p "$libdir"
    for so in "$REPO_ROOT"/native/dist/lib/*.so; do
      [ -f "$so" ] || continue
      name="$(basename "$so")"
      install -m 0755 "$so" "$libdir/$name.new"
      mv -f "$libdir/$name.new" "$libdir/$name"
      echo "Installed $libdir/$name"
    done
    for b in borg borgd borg-relay borg-capture borg-display; do
      install_atomic "$BORG_OUT_DIR/$b" "$b"
    done
    if [ "${BORG_SKIP_GTOOLS:-0}" != "1" ] && [ -f "$GRAIL_HOME/apps/ggrep/main.grl" ]; then
      "$0" gtools "${rel_flags[@]}"
      for t in ggrep gfd gjson gfzf gdiff gwc gsd gloc gast gtools; do
        install_atomic "$BORG_OUT_DIR/$t" "$t"
      done
    fi
    ln -sf borg "$bindir/borg-tui"
    echo "Installed $bindir/borg-tui -> borg"
    install_gui_desktop() {
      local pfx="$1"
      local appdir="$pfx/share/applications"
      local icondir512="$pfx/share/icons/hicolor/512x512/apps"
      local icondirsvg="$pfx/share/icons/hicolor/scalable/apps"
      mkdir -p "$appdir" "$icondir512" "$icondirsvg"
      if [ -f "$REPO_ROOT/assets/borg-logo-solid.png" ]; then
        install -m 0644 "$REPO_ROOT/assets/borg-logo-solid.png" "$icondir512/borg-ui.png.new"
        mv -f "$icondir512/borg-ui.png.new" "$icondir512/borg-ui.png"
      fi
      if [ -f "$REPO_ROOT/assets/borg-logo-vector.svg" ]; then
        install -m 0644 "$REPO_ROOT/assets/borg-logo-vector.svg" "$icondirsvg/borg-ui.svg.new"
        mv -f "$icondirsvg/borg-ui.svg.new" "$icondirsvg/borg-ui.svg"
      fi
      cat >"$appdir/borg-ui.desktop.new" <<'EOF'
[Desktop Entry]
Version=1.0
Name=Borg
GenericName=AI Coding Agent
Comment=Native Wayland & Vulkan Liquid Glass GUI for Borg Agent
Exec=borg-ui
Icon=borg-ui
Terminal=false
Type=Application
Categories=Development;Utility;
Keywords=borg;agent;ai;coding;chat;assistant;
StartupNotify=true
StartupWMClass=borg-ui
EOF
      chmod 0644 "$appdir/borg-ui.desktop.new"
      mv -f "$appdir/borg-ui.desktop.new" "$appdir/borg-ui.desktop"
      echo "Installed $appdir/borg-ui.desktop"
    }
    if [ "$(uname -s)" = "Linux" ]; then
      gui_dir="${GRAIL_UI_DIR:-$HOME/grail-ui}"
      gfx_dir="${GRAIL_GRAPHICS_LIB_DIR:-$HOME/grail/.work/graphics}"
      if [ -f "$BORG_DIR/ui/borg_ui.grl" ] && [ -d "$gui_dir/src" ] && [ -d "$gfx_dir" ]; then
        echo "=== BUILD borg-ui (${rel_flags[*]:-dev}) ==="
        GRAIL_UI_DIR="$gui_dir" GRAIL_GRAPHICS_LIB_DIR="$gfx_dir" BORG_NATIVE_LIB="$REPO_ROOT/native/dist/lib"           "$GRAIL_COMPILER" build --cache "${rel_flags[@]}"             --module-root "$BORG_DIR/ui"             --module-root "$BORG_DIR/src/core"             --module-root "$BORG_DIR/src/ffi"             --module-root "$BORG_DIR/src/net"             --module-root "$BORG_DIR/src/client"             --module-root "$BORG_DIR/src/tui"             --module-root "$gui_dir/src"             --module-root "$gui_dir/access/src"             --module-root "$gui_dir/text/src"             -o "$BORG_OUT_DIR/borg-ui" "$BORG_DIR/ui/borg_ui.grl"
        if [ "${#rel_flags[@]}" -gt 0 ] && command -v strip >/dev/null 2>&1; then
          strip --strip-all "$BORG_OUT_DIR/borg-ui"
        fi
        install_atomic "$BORG_OUT_DIR/borg-ui" "borg-ui"
        install_gui_desktop "$prefix"
        if [ -f "$BORG_DIR/ui/html/build.sh" ] && command -v pkg-config >/dev/null 2>&1 && pkg-config --atleast-version=2.42 webkit2gtk-4.1 2>/dev/null; then
          sh "$BORG_DIR/ui/html/build.sh" "$BORG_OUT_DIR"
          install_atomic "$BORG_OUT_DIR/borg-html-gtk" "borg-html-gtk"
          install_atomic "$BORG_OUT_DIR/borg-html" "borg-html"
        fi
      elif [ "${BORG_REQUIRE_GUI:-0}" = "1" ]; then
        echo "error: BORG_REQUIRE_GUI=1 but borg-ui prerequisites missing ($gui_dir/src, $gfx_dir)" >&2
        exit 1
      fi
    fi
    for h in borg-capture-hud borg-evdev borg-cua-linux; do
      install_atomic "$REPO_ROOT/native/dist/bin/$h" "$h"
    done
    pydir="$prefix/share/borg/python"
    mkdir -p "$pydir"
    for py in borg_worker.py borg_sdk.py borg_sound.py borg_preview.py protocol.py borg_worker_bun.js; do
      if [ -f "$REPO_ROOT/python/$py" ]; then
        install -m 0644 "$REPO_ROOT/python/$py" "$pydir/$py.new"
        mv -f "$pydir/$py.new" "$pydir/$py"
        echo "Installed $pydir/$py"
      fi
    done
    if [ -f "$REPO_ROOT/borg/tools/dictation-install.py" ]; then
      install -m 0755 "$REPO_ROOT/borg/tools/dictation-install.py" "$pydir/dictation-install.py.new"
      mv -f "$pydir/dictation-install.py.new" "$pydir/dictation-install.py"
      echo "Installed $pydir/dictation-install.py"
    fi
    ;;
  gui)
    ensure_native_dist
    rel_flags=()
    prefix=""
    for arg in "$@"; do
      if [ "$arg" = "--release" ]; then
        rel_flags+=(--release)
      elif [ -z "$prefix" ]; then
        prefix="$arg"
      fi
    done
    prefix="${prefix:-$HOME/.local}"
    bindir="$prefix/bin"
    mkdir -p "$bindir" "$BORG_OUT_DIR"
    gui_dir="${GRAIL_UI_DIR:-$HOME/grail-ui}"
    gfx_dir="${GRAIL_GRAPHICS_LIB_DIR:-$HOME/grail/.work/graphics}"
    if [ "$(uname -s)" != "Linux" ] || [ ! -f "$BORG_DIR/ui/borg_ui.grl" ] || [ ! -d "$gui_dir/src" ] || [ ! -d "$gfx_dir" ]; then
      echo "borg-ui requires Linux, $gui_dir/src, and $gfx_dir" >&2
      exit 1
    fi
    echo "=== BUILD borg-ui (${rel_flags[*]:-dev}) ==="
    GRAIL_UI_DIR="$gui_dir"     GRAIL_GRAPHICS_LIB_DIR="$gfx_dir"     BORG_NATIVE_LIB="$REPO_ROOT/native/dist/lib"     "$GRAIL_COMPILER" build --cache "${rel_flags[@]}"       --module-root "$BORG_DIR/ui"       --module-root "$BORG_DIR/src/core"       --module-root "$BORG_DIR/src/ffi"       --module-root "$BORG_DIR/src/net"       --module-root "$BORG_DIR/src/client"       --module-root "$BORG_DIR/src/tui"       --module-root "$gui_dir/src"       --module-root "$gui_dir/access/src"       --module-root "$gui_dir/text/src"       -o "$BORG_OUT_DIR/borg-ui" "$BORG_DIR/ui/borg_ui.grl"
    if [ "${#rel_flags[@]}" -gt 0 ] && command -v strip >/dev/null 2>&1; then
      strip --strip-all "$BORG_OUT_DIR/borg-ui"
    fi
    libdir="$prefix/lib"
    mkdir -p "$libdir"
    if [ -f "$REPO_ROOT/native/dist/lib/libborg_client.so" ]; then
      install -m 0755 "$REPO_ROOT/native/dist/lib/libborg_client.so" "$libdir/libborg_client.so.new"
      mv -f "$libdir/libborg_client.so.new" "$libdir/libborg_client.so"
    fi
    install -m 0755 "$BORG_OUT_DIR/borg-ui" "$bindir/borg-ui.new"
    mv -f "$bindir/borg-ui.new" "$bindir/borg-ui"
    echo "Installed $bindir/borg-ui"
    if [ -f "$BORG_DIR/ui/html/build.sh" ] && command -v pkg-config >/dev/null 2>&1 && pkg-config --atleast-version=2.42 webkit2gtk-4.1 2>/dev/null; then
      sh "$BORG_DIR/ui/html/build.sh" "$BORG_OUT_DIR"
      install -m 0755 "$BORG_OUT_DIR/borg-html-gtk" "$bindir/borg-html-gtk.new"
      mv -f "$bindir/borg-html-gtk.new" "$bindir/borg-html-gtk"
      install -m 0755 "$BORG_OUT_DIR/borg-html" "$bindir/borg-html.new"
      mv -f "$bindir/borg-html.new" "$bindir/borg-html"
      echo "Installed $bindir/borg-html"
    fi
    appdir="$prefix/share/applications"
    icondir512="$prefix/share/icons/hicolor/512x512/apps"
    icondirsvg="$prefix/share/icons/hicolor/scalable/apps"
    mkdir -p "$appdir" "$icondir512" "$icondirsvg"
    if [ -f "$REPO_ROOT/assets/borg-logo-solid.png" ]; then
      install -m 0644 "$REPO_ROOT/assets/borg-logo-solid.png" "$icondir512/borg-ui.png.new"
      mv -f "$icondir512/borg-ui.png.new" "$icondir512/borg-ui.png"
    fi
    if [ -f "$REPO_ROOT/assets/borg-logo-vector.svg" ]; then
      install -m 0644 "$REPO_ROOT/assets/borg-logo-vector.svg" "$icondirsvg/borg-ui.svg.new"
      mv -f "$icondirsvg/borg-ui.svg.new" "$icondirsvg/borg-ui.svg"
    fi
    cat >"$appdir/borg-ui.desktop.new" <<'EOF'
[Desktop Entry]
Version=1.0
Name=Borg
GenericName=AI Coding Agent
Comment=Native Wayland & Vulkan Liquid Glass GUI for Borg Agent
Exec=borg-ui
Icon=borg-ui
Terminal=false
Type=Application
Categories=Development;Utility;
Keywords=borg;agent;ai;coding;chat;assistant;
StartupNotify=true
StartupWMClass=borg-ui
EOF
    chmod 0644 "$appdir/borg-ui.desktop.new"
    mv -f "$appdir/borg-ui.desktop.new" "$appdir/borg-ui.desktop"
    ;;
  *)
    echo "Usage: $0 {which|check|build|run|test-one FILE|test [FILTER]|bins [--release]|gui [--release] [PREFIX]|install [--release] [PREFIX]}" >&2
    exit 2
    ;;
esac
