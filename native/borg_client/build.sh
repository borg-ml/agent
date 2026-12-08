#!/usr/bin/env bash
# Builds libborg_client.{a,so}, libborg_proto.a (the generated Cap'n Proto v2 codec from
# ../../proto/gen/c) and the test binaries into ./build. borg_crypto is compiled read-only from
# ../borg_crypto into build/libborg_crypto.a; libborg_client.so links borg_proto and borg_crypto in.
#   ./build.sh        build only
#   ./build.sh test   build, then run the -O2 and ASan+UBSan+LSan test binaries
set -euo pipefail
cd "$(dirname "$0")"

CC=${CC:-cc}
OUT=build
CRYPTO=../borg_crypto
TLS=../borg_tls
PROTO=../../proto/gen/c
mkdir -p "$OUT"

DEPS_CFLAGS=$(pkg-config --cflags openssl libzstd sqlite3 2>/dev/null || true)
DEPS_LIBS=$(pkg-config --libs openssl libzstd sqlite3 2>/dev/null || echo "-lssl -lcrypto -lzstd -lsqlite3")

WARN="-std=c11 -Wall -Wextra -Werror -Wpedantic"
INC="-I. -I$PROTO -I$CRYPTO -I$TLS"
ASAN="-O1 -g -fno-omit-frame-pointer -fsanitize=address,undefined -fno-sanitize-recover=all"
# shellcheck disable=SC2086
{
    $CC $WARN -O2 -fPIC -fvisibility=hidden $DEPS_CFLAGS $INC -c borg_client.c -o "$OUT/borg_client.o"
    $CC $WARN -O2 -fPIC -I$PROTO -c "$PROTO/borg_proto.c" -o "$OUT/borg_proto.o"
    $CC -std=c11 -O2 -fPIC -fvisibility=hidden $DEPS_CFLAGS -c "$CRYPTO/borg_crypto.c" -o "$OUT/borg_crypto.o"
    rm -f "$OUT/libborg_client.a" "$OUT/libborg_proto.a" "$OUT/libborg_crypto.a"
    ar rcs "$OUT/libborg_client.a" "$OUT/borg_client.o"
    ar rcs "$OUT/libborg_proto.a" "$OUT/borg_proto.o"
    ar rcs "$OUT/libborg_crypto.a" "$OUT/borg_crypto.o"
    $CC -shared -Wl,-soname,libborg_client.so -Wl,--no-undefined -o "$OUT/libborg_client.so" \
        "$OUT/borg_client.o" "$OUT/borg_proto.o" "$OUT/borg_crypto.o" $DEPS_LIBS

    # The tests drive a relay transport through borg_tls (prebuilt archive when present).
    TLS_LIB="$TLS/build/libborg_tls.a"
    [[ -f "$TLS_LIB" ]] || TLS_LIB="$TLS/borg_tls.c"
    $CC $WARN -O2 $DEPS_CFLAGS $INC test_borg_client.c "$OUT/libborg_client.a" "$OUT/libborg_proto.a" \
        "$OUT/libborg_crypto.a" "$TLS_LIB" -o "$OUT/test_borg_client" $DEPS_LIBS -lpthread
    $CC $WARN $ASAN $DEPS_CFLAGS $INC borg_client.c test_borg_client.c "$PROTO/borg_proto.c" \
        "$CRYPTO/borg_crypto.c" "$TLS/borg_tls.c" -o "$OUT/test_borg_client_asan" $DEPS_LIBS -lpthread
}
echo "built: $OUT/libborg_client.a $OUT/libborg_proto.a $OUT/libborg_client.so $OUT/test_borg_client" \
    "$OUT/test_borg_client_asan"

if [[ "${1:-}" == "test" ]]; then
    echo "== test_borg_client (-O2)"
    "$OUT/test_borg_client"
    echo "== test_borg_client_asan (ASan + UBSan + LSan)"
    ASAN_OPTIONS=detect_leaks=1:abort_on_error=1 UBSAN_OPTIONS=print_stacktrace=1:halt_on_error=1 \
        "$OUT/test_borg_client_asan"
fi
