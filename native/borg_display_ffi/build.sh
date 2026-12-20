#!/usr/bin/env bash
# Build the minimal C11 Wayland/EGL/GLES2 FFI shim for Grail `borg-display`:
#   ./build.sh [all|test|clean]
set -euo pipefail
cd "$(dirname "$0")"
B=build
CC=${CC:-cc}
AR=${AR:-ar}
WARN="-std=c11 -Wall -Wextra -Werror"
PKGS="wayland-server egl glesv2 libdrm"
SAN="-O1 -g -fno-omit-frame-pointer -fsanitize=address,undefined -fno-sanitize-recover=all"

gen() {
    mkdir -p "$B/gen"
    local p dmabuf
    p="$(pkg-config --variable=pkgdatadir wayland-protocols)"
    dmabuf="$p/stable/linux-dmabuf/linux-dmabuf-v1.xml"
    [ -f "$dmabuf" ] || dmabuf="$p/unstable/linux-dmabuf/linux-dmabuf-unstable-v1.xml"

    gen_one() {
        local xml=$1 stem=$2
        wayland-scanner server-header "$xml" "$B/gen/${stem}-server-protocol.h"
        wayland-scanner private-code  "$xml" "$B/gen/${stem}-protocol.c"
    }
    gen_one "$p/stable/xdg-shell/xdg-shell.xml" xdg-shell
    gen_one "$dmabuf" linux-dmabuf-v1
    gen_one "$p/stable/viewporter/viewporter.xml" viewporter
    gen_one "$p/unstable/relative-pointer/relative-pointer-unstable-v1.xml" relative-pointer-unstable-v1
    gen_one "$p/unstable/pointer-constraints/pointer-constraints-unstable-v1.xml" pointer-constraints-unstable-v1
    gen_one "$p/unstable/text-input/text-input-unstable-v3.xml" text-input-unstable-v3
    gen_one "$p/unstable/xdg-output/xdg-output-unstable-v1.xml" xdg-output-unstable-v1

    # Client headers for the real wayland-client integration test.
    wayland-scanner client-header "$p/stable/xdg-shell/xdg-shell.xml" "$B/gen/xdg-shell-client-protocol.h"
    wayland-scanner client-header "$p/unstable/xdg-output/xdg-output-unstable-v1.xml" "$B/gen/xdg-output-unstable-v1-client-protocol.h"
    wayland-scanner client-header "$p/unstable/relative-pointer/relative-pointer-unstable-v1.xml" "$B/gen/relative-pointer-unstable-v1-client-protocol.h"
    wayland-scanner client-header "$p/unstable/pointer-constraints/pointer-constraints-unstable-v1.xml" "$B/gen/pointer-constraints-unstable-v1-client-protocol.h"
    wayland-scanner client-header "$p/unstable/text-input/text-input-unstable-v3.xml" "$B/gen/text-input-unstable-v3-client-protocol.h"
}

PROTO_SRCS=(
    "$B/gen/xdg-shell-protocol.c"
    "$B/gen/linux-dmabuf-v1-protocol.c"
    "$B/gen/viewporter-protocol.c"
    "$B/gen/relative-pointer-unstable-v1-protocol.c"
    "$B/gen/pointer-constraints-unstable-v1-protocol.c"
    "$B/gen/text-input-unstable-v3-protocol.c"
    "$B/gen/xdg-output-unstable-v1-protocol.c"
)

build_lib() {
    local out=$1 flags=$2
    mkdir -p "$out/obj"
    local cflags
    cflags="$(pkg-config --cflags $PKGS)"
    local objs=()
    for src in bd_wl.c bd_gpu.c "${PROTO_SRCS[@]}"; do
        local obj="$out/obj/$(basename "$src" .c).o"
        $CC $WARN $flags -fPIC -I"$B/gen" $cflags -c "$src" -o "$obj"
        objs+=("$obj")
    done
    rm -f "$out/libborg_display_ffi.a"
    $AR rcs "$out/libborg_display_ffi.a" "${objs[@]}"
}

build_test() {
    local out=$1 flags=$2
    local cflags libs
    cflags="$(pkg-config --cflags $PKGS wayland-client libpng)"
    libs="$(pkg-config --libs $PKGS wayland-client libpng)"
    $CC $WARN $flags -I"$B/gen" $cflags test_display_ffi.c \
        "$out/libborg_display_ffi.a" \
        $libs -lm -o "$out/test_display_ffi"
}

case "${1:-all}" in
all)
    gen
    build_lib "$B" "-O2 -g"
    ls -l "$B/libborg_display_ffi.a"
    ;;
test)
    gen
    build_lib "$B" "-O2 -g"
    build_lib "$B/asan" "$SAN"
    if [ -f test_display_ffi.c ]; then
        build_test "$B" "-O2 -g"
        build_test "$B/asan" "$SAN"
        echo "== $B/test_display_ffi"
        "$B/test_display_ffi"
        echo "== $B/asan/test_display_ffi"
        printf 'leak:libEGL\nleak:libGL\nleak:libgallium\nleak:libLLVM\nleak:libdrm\nleak:dri\nleak:mesa\n' >"$B/asan/lsan.supp"
        ASAN_OPTIONS=detect_leaks=1:abort_on_error=1:fast_unwind_on_malloc=0 \
            UBSAN_OPTIONS=print_stacktrace=1:halt_on_error=1 \
            LSAN_OPTIONS="suppressions=$PWD/$B/asan/lsan.supp:print_suppressions=0" \
            "$B/asan/test_display_ffi"
    fi
    echo "borg_display_ffi tests passed"
    ;;
clean)
    rm -rf "$B"
    ;;
*)
    echo "usage: $0 [all|test|clean]" >&2
    exit 2
    ;;
esac
