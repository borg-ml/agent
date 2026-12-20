#!/usr/bin/env bash
# Unified build of the Borg native libraries.
#   ./build_all.sh [all]   build every component (release)
#   ./build_all.sh dist    all + populate dist/{lib,include,bin} and dist/link_flags.txt
#   ./build_all.sh test    dist + every component's test suite + tests/test_e2e_native (-O2 and ASan)
#   ./build_all.sh asan    dist + tests/test_e2e_native under ASan+UBSan+LSan
#   ./build_all.sh clean   remove dist/, tests/build/ and every component build directory
# Optional components (borg_push, borg_cua_helpers) are built only when their sources are present.
# borg_proto is the generated Borg Protocol v2 Cap'n Proto codec (../proto/gen/c); borg_client builds it.
set -euo pipefail
cd "$(dirname "$0")"
NATIVE=$PWD
DIST=$NATIVE/dist
# Static libraries in link order (dependents before dependencies).
LIBS=(borg_client borg_proto borg_tls borg_store borg_sys borg_media borg_push borg_crypto)
PROTO_GEN=$NATIVE/../proto/gen/c
# borg_cua_helpers may be mid-edit by another worker: build it into a private directory
# (relative to the component: its build.sh resolves "$PWD/$OUT").
CUA_REL=../dist/.build/borg_cua_helpers
CUA_OUT=$NATIVE/dist/.build/borg_cua_helpers

have() { [[ -f "$NATIVE/$1/build.sh" ]]; }
cua_ready() { have borg_cua_helpers && [[ -f borg_cua_helpers/linux_cua.c ]]; }

run() { # component args...
    local comp=$1
    shift
    echo "==> $comp ${*:-}"
    (cd "$NATIVE/$comp" && "$@")
}

build_component() {
    case $1 in
    borg_crypto) run borg_crypto ./build.sh --no-test ;;
    borg_tls | borg_store | borg_client) run "$1" ./build.sh ;;
    borg_sys) run borg_sys ./build.sh release ;; # release always runs its (fast) suite
    borg_media) run borg_media ./build.sh release ;;
    borg_capture_wl) run borg_capture_wl ./build.sh all ;;
    borg_display_ffi) run borg_display_ffi ./build.sh all ;;
    borg_push) run borg_push ./build.sh ;;
    borg_cua_helpers) mkdir -p "$CUA_OUT" && OUT=$CUA_REL run borg_cua_helpers ./build.sh ;;
    esac
}

test_component() {
    case $1 in
    borg_crypto) run borg_crypto ./build.sh ;;
    borg_sys) run borg_sys ./build.sh asan ;;
    borg_cua_helpers)
        if [[ -f borg_cua_helpers/test_linux_cua.c ]]; then
            mkdir -p "$CUA_OUT" && OUT=$CUA_REL run borg_cua_helpers ./build.sh test
        else
            echo "==> borg_cua_helpers: no test sources yet, skipped"
        fi
        ;;
    *) run "$1" ./build.sh test ;;
    esac
}

components() {
    local c
    for c in borg_crypto borg_tls borg_store borg_sys borg_media borg_client borg_capture_wl; do echo $c; done
    [[ $(uname -s) == Linux ]] && have borg_display_ffi && echo borg_display_ffi
    have borg_push && echo borg_push
    cua_ready && echo borg_cua_helpers
    return 0
}

build_all() {
    local c
    for c in $(components); do build_component "$c"; done
}

dist() {
    build_all
    rm -rf "$DIST/lib" "$DIST/include" "$DIST/bin"
    mkdir -p "$DIST/lib" "$DIST/include" "$DIST/bin"
    local c lib flags="-L$DIST/lib"
    for c in "${LIBS[@]}"; do
        lib=$c/build/lib$c.a
        [[ $c == borg_proto ]] && lib=borg_client/build/libborg_proto.a
        [[ -f $lib ]] || continue
        cp "$lib" "$DIST/lib/"
        [[ -f $c/$c.h ]] && cp "$c/$c.h" "$DIST/include/"
        flags+=" -l:lib$c.a" # static archives even though shared libraries sit next to them
    done
    cp "$PROTO_GEN/borg_proto.h" "$DIST/include/" # borg_client.h includes it
    cp borg_client/build/libborg_client.so "$DIST/lib/" # self-contained: borg_proto + borg_crypto linked in
    cp borg_capture_wl/borg_evdev.h borg_capture_wl/borg_capture_hud.h "$DIST/include/"
    cp borg_capture_wl/build/borg-evdev borg_capture_wl/build/borg-capture-hud "$DIST/bin/"
    if [[ -f borg_display_ffi/build/libborg_display_ffi.a ]]; then
        cp borg_display_ffi/build/libborg_display_ffi.a "$DIST/lib/"
        cp borg_display_ffi/borg_display_ffi.h "$DIST/include/"
    fi
    if cua_ready && [[ -x $CUA_OUT/borg-cua-linux ]]; then cp "$CUA_OUT/borg-cua-linux" "$DIST/bin/"; fi
    local deps
    deps=$(pkg-config --libs openssl sqlite3 libzstd libpng libjpeg libwebp 2>/dev/null ||
        echo "-lssl -lcrypto -lsqlite3 -lzstd -lpng -ljpeg -lwebp")
    flags+=" $deps -lgif -lpthread -lm"
    [[ $(uname -s) == Linux ]] && flags+=" -ldl"
    echo "$flags" >"$DIST/link_flags.txt"
    echo "dist: $(ls "$DIST/lib" | tr '\n' ' ')"
    echo "link flags: $flags"
}

case "${1:-all}" in
all) build_all ;;
dist) dist ;;
test)
    dist
    for c in $(components); do test_component "$c"; done
    "$NATIVE/tests/build.sh" test # -O2 against dist, then ASan+UBSan+LSan
    echo "all native tests passed"
    ;;
asan)
    dist
    "$NATIVE/tests/build.sh" asan
    ;;
clean)
    rm -rf "$DIST" "$NATIVE/tests/build"
    for c in $(components); do
        case $c in
        borg_media) rm -rf borg_media/build borg_media/build-asan ;;
        borg_cua_helpers) ;; # owned by its worker; its private output lives under dist/
        *) rm -rf "$c/build" ;;
        esac
    done
    ;;
*) echo "usage: $0 [all|dist|test|asan|clean]" >&2; exit 2 ;;
esac
