#!/bin/sh
# Build borg-cua-linux (and, with `test`, run its tests plus an ASan/UBSan pass).
#   ./build.sh          build ./build/borg-cua-linux
#   ./build.sh test     build, then run the normal and the ASan/UBSan test suites
#   CUA_NO_DBUS=1       build without dbus-1 (AT-SPI2 then reports itself unavailable)
#   CUA_NO_PNG=1        build without libpng (screenshots over 4 MiB are then refused, not downscaled)
set -eu
cd "$(dirname "$0")"

CC=${CC:-cc}
OUT=${OUT:-build}
WARN="-std=c11 -Wall -Wextra -Werror -Wshadow -Wformat=2 -Wvla"
CFLAGS_OPT=${CFLAGS:-"-O2 -g"}
SRC="cua_util.c cua_json.c cua_png.c cua_atspi.c cua_observe.c cua_desktop.c cua_display.c cua_helper.c"

DBUS_CFLAGS=""
DBUS_LIBS=""
if [ -z "${CUA_NO_DBUS:-}" ] && pkg-config --exists dbus-1 2>/dev/null; then
    DBUS_CFLAGS="-DCUA_HAVE_DBUS $(pkg-config --cflags dbus-1)"
    DBUS_LIBS="$(pkg-config --libs dbus-1)"
else
    echo "build.sh: dbus-1 not found; building without AT-SPI2 (observe/click/set_value report it as unavailable)" >&2
fi
if [ -z "${CUA_NO_PNG:-}" ] && pkg-config --exists libpng 2>/dev/null; then
    DBUS_CFLAGS="$DBUS_CFLAGS $(pkg-config --cflags libpng)"
    DBUS_LIBS="$DBUS_LIBS $(pkg-config --libs libpng)"
else
    echo "build.sh: building without libpng; screenshots over 4 MiB will be refused instead of downscaled" >&2
    DBUS_CFLAGS="$DBUS_CFLAGS -DCUA_NO_PNG"
fi

mkdir -p "$OUT"

build() { # name flags...
    name=$1
    shift
    # shellcheck disable=SC2086
    $CC $WARN "$@" $DBUS_CFLAGS -o "$OUT/$name" $SRC linux_cua.c $DBUS_LIBS -lm
    # shellcheck disable=SC2086
    $CC $WARN "$@" $DBUS_CFLAGS -o "$OUT/test_$name" $SRC test_linux_cua.c $DBUS_LIBS -lm
}

SAN="-O1 -g -fsanitize=address,undefined -fno-omit-frame-pointer -fno-sanitize-recover=all"

# shellcheck disable=SC2086
$CC $WARN $CFLAGS_OPT $DBUS_CFLAGS -o "$OUT/borg-cua-linux" $SRC linux_cua.c $DBUS_LIBS -lm
echo "built $OUT/borg-cua-linux"

if [ "${1:-}" = test ]; then
    # shellcheck disable=SC2086
    $CC $WARN $CFLAGS_OPT $DBUS_CFLAGS -o "$OUT/test_linux_cua" $SRC test_linux_cua.c $DBUS_LIBS -lm
    echo "== tests (normal build)"
    BORG_CUA_BIN="$PWD/$OUT/borg-cua-linux" "$OUT/test_linux_cua"
    build asan $SAN
    mv "$OUT/asan" "$OUT/borg-cua-linux-asan"
    echo "== tests (ASan/UBSan build)"
    ASAN_OPTIONS=${ASAN_OPTIONS:-detect_leaks=1:abort_on_error=1} \
    UBSAN_OPTIONS=${UBSAN_OPTIONS:-print_stacktrace=1:halt_on_error=1} \
        BORG_CUA_BIN="$PWD/$OUT/borg-cua-linux-asan" "$OUT/test_asan"
    echo "all tests passed (normal + ASan/UBSan)"
fi
