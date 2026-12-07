#!/usr/bin/env bash
# Build the borg capture Wayland helpers: ./build.sh [all|test|clean]
set -euo pipefail
cd "$(dirname "$0")"
B=build
CC=${CC:-cc}
WARN="-std=c11 -Wall -Wextra -Werror"
PKGS="wayland-client pangocairo cairo"
SAN="-O1 -g -fno-omit-frame-pointer -fsanitize=address,undefined -fno-sanitize-recover=all"

gen() {
    mkdir -p $B/gen
    local xdg
    xdg="$(pkg-config --variable=pkgdatadir wayland-protocols)/stable/xdg-shell/xdg-shell.xml"
    wayland-scanner client-header protocols/wlr-layer-shell-unstable-v1.xml $B/gen/wlr-layer-shell-unstable-v1-client-protocol.h
    wayland-scanner private-code protocols/wlr-layer-shell-unstable-v1.xml $B/gen/wlr-layer-shell-unstable-v1-protocol.c
    # layer-shell's get_popup references xdg_popup_interface.
    wayland-scanner private-code "$xdg" $B/gen/xdg-shell-protocol.c
}

# build OUTDIR "CFLAGS"
build() {
    local out=$1 flags=$2
    mkdir -p "$out"
    $CC $WARN $flags borg_evdev.c -o "$out/borg-evdev"
    $CC $WARN $flags -I$B/gen borg_capture_hud.c $B/gen/wlr-layer-shell-unstable-v1-protocol.c \
        $B/gen/xdg-shell-protocol.c $(pkg-config --cflags --libs $PKGS) -lm -o "$out/borg-capture-hud"
    $CC $WARN $flags -DBORG_EVDEV_NO_MAIN -DBORG_HUD_NO_MAIN test_capture_wl.c borg_evdev.c borg_capture_hud.c \
        $(pkg-config --cflags --libs pangocairo cairo) -lm -o "$out/test_capture_wl"
}

run_tests() {
    local out=$1
    echo "== $out"
    BORG_HUD_BIN="$out/borg-capture-hud" BORG_EVDEV_BIN="$out/borg-evdev" BORG_TEST_TMP="$out/tmp" "$out/test_capture_wl"
}

case "${1:-all}" in
all)
    gen
    build $B "-O2 -g"
    ls -l $B/borg-evdev $B/borg-capture-hud
    ;;
test)
    gen
    build $B "-O2 -g"
    build $B/asan "$SAN"
    # Fontconfig/Pango/GLib keep process-lifetime caches; only those are suppressed.
    printf 'leak:libfontconfig\nleak:libpango\nleak:libglib\nleak:libgobject\nleak:libharfbuzz\nleak:libcairo\nleak:libpixman\nleak:libfreetype\n' >$B/asan/lsan.supp
    run_tests $B
    ASAN_OPTIONS=detect_leaks=1:abort_on_error=1 UBSAN_OPTIONS=print_stacktrace=1:halt_on_error=1 \
        LSAN_OPTIONS=suppressions=$PWD/$B/asan/lsan.supp:print_suppressions=0 run_tests $B/asan
    echo "all tests passed (normal + ASan/UBSan)"
    ;;
clean) rm -rf $B ;;
*) echo "usage: $0 [all|test|clean]" >&2; exit 2 ;;
esac
