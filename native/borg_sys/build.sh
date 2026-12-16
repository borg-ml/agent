#!/bin/sh
# Builds libborg_sys.{so,a} and test_borg_sys, then runs the suite.
#   ./build.sh           release (-O2) build + tests
#   ./build.sh asan      additionally build+run with -fsanitize=address,undefined
#   ./build.sh win32     cross-compile the Win32 build with mingw (-Werror); runs tests under wine if present
set -eu
cd "$(dirname "$0")"
CC=${CC:-cc}
OUT=${OUT:-build}
mkdir -p "$OUT"
CFLAGS="-std=c11 -O2 -g -Wall -Wextra -Werror -fvisibility=hidden"

case "$(uname -s)" in
  Darwin) SO=libborg_sys.dylib; LIBS="-framework Security -framework CoreFoundation"; SHARED="-dynamiclib" ;;
  *)      SO=libborg_sys.so;    LIBS="-lcrypto -lpthread"; SHARED="-shared -Wl,-soname,libborg_sys.so.1" ;;
esac
TESTLIBS="$LIBS"
[ "$(uname -s)" = Linux ] && TESTLIBS="$LIBS -lutil"

build() { # dir extra-cflags
  d=$1; shift
  mkdir -p "$d"
  $CC $CFLAGS "$@" -fPIC -c borg_sys_posix.c -o "$d/borg_sys.o"
  $CC $CFLAGS "$@" $SHARED "$d/borg_sys.o" -o "$d/$SO" $LIBS
  ar rcs "$d/libborg_sys.a" "$d/borg_sys.o"
  $CC $CFLAGS "$@" test_borg_sys.c "$d/libborg_sys.a" -o "$d/test_borg_sys" $TESTLIBS
}

mode=${1:-release}
case "$mode" in
  release)
    build "$OUT"
    "$OUT/test_borg_sys"
    ;;
  asan)
    build "$OUT"
    "$OUT/test_borg_sys"
    build "$OUT/asan" -O1 -fno-omit-frame-pointer -fsanitize=address,undefined -fno-sanitize-recover=all
    ASAN_OPTIONS=detect_leaks=1:abort_on_error=1 UBSAN_OPTIONS=print_stacktrace=1:halt_on_error=1 \
      "$OUT/asan/test_borg_sys"
    ;;
  win32)
    W=${WINCC:-x86_64-w64-mingw32-gcc}
    mkdir -p "$OUT/win32"
    $W -std=c11 -O2 -Wall -Wextra -Werror -DBORG_SYS_BUILD_SHARED -c borg_sys_win32.c -o "$OUT/win32/borg_sys.o"
    $W -shared "$OUT/win32/borg_sys.o" -o "$OUT/win32/borg_sys.dll" \
      -Wl,--out-implib,"$OUT/win32/libborg_sys.dll.a" -lbcrypt -lcrypt32 -ladvapi32 -lws2_32
    $W -std=c11 -O2 -Wall -Wextra -Werror -c borg_sys_win32.c -o "$OUT/win32/borg_sys_static.o"
    x86_64-w64-mingw32-ar rcs "$OUT/win32/libborg_sys.a" "$OUT/win32/borg_sys_static.o"
    $W -std=c11 -O2 -Wall -Wextra -Werror test_borg_sys.c "$OUT/win32/libborg_sys.a" \
      -o "$OUT/win32/test_borg_sys.exe" -lbcrypt -lcrypt32 -ladvapi32 -lws2_32
    if command -v wine >/dev/null 2>&1; then
      WINEDEBUG=-all WINEPREFIX=${WINEPREFIX:-$PWD/$OUT/wineprefix} wine "$OUT/win32/test_borg_sys.exe"
    fi
    ;;
  *) echo "usage: $0 [release|asan|win32]" >&2; exit 2 ;;
esac
