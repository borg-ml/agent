#!/usr/bin/env bash
# Builds libborg_tls.{so,a} and the test binaries into ./build.
#   ./build.sh        build only
#   ./build.sh test   build, then run the -O2 and ASan+UBSan test binaries
set -euo pipefail
cd "$(dirname "$0")"

CC=${CC:-cc}
OUT=build
mkdir -p "$OUT"

if pkg-config --exists openssl 2>/dev/null; then
    SSL_CFLAGS=$(pkg-config --cflags openssl)
    SSL_LIBS=$(pkg-config --libs openssl)
else
    SSL_CFLAGS=""
    SSL_LIBS="-lssl -lcrypto"
fi

WARN="-std=c11 -Wall -Wextra -Werror -Wpedantic"
# shellcheck disable=SC2086
{
    $CC $WARN -O2 -fPIC -fvisibility=hidden $SSL_CFLAGS -c borg_tls.c -o "$OUT/borg_tls.o"
    $CC -shared -Wl,-soname,libborg_tls.so -o "$OUT/libborg_tls.so" "$OUT/borg_tls.o" $SSL_LIBS
    rm -f "$OUT/libborg_tls.a"
    ar rcs "$OUT/libborg_tls.a" "$OUT/borg_tls.o"

    $CC $WARN -O2 $SSL_CFLAGS -I. test_borg_tls.c "$OUT/libborg_tls.a" -o "$OUT/test_borg_tls" $SSL_LIBS
    $CC $WARN -O1 -g -fno-omit-frame-pointer -fsanitize=address,undefined \
        -fno-sanitize-recover=all $SSL_CFLAGS -I. borg_tls.c test_borg_tls.c \
        -o "$OUT/test_borg_tls_asan" $SSL_LIBS
}
echo "built: $OUT/libborg_tls.so $OUT/libborg_tls.a $OUT/test_borg_tls $OUT/test_borg_tls_asan"

if [[ "${1:-}" == "test" ]]; then
    echo "== test_borg_tls (-O2)"
    "$OUT/test_borg_tls"
    echo "== test_borg_tls_asan (ASan + UBSan)"
    ASAN_OPTIONS=detect_leaks=1:abort_on_error=1 UBSAN_OPTIONS=print_stacktrace=1:halt_on_error=1 \
        "$OUT/test_borg_tls_asan"
fi
