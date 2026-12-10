#!/usr/bin/env bash
# Builds libborg_client.{a,so} from Grail (../../borg/src/client/borg_client.grl),
# libborg_proto.a (the generated Cap'n Proto v2 codec from ../../proto/gen/c),
# libborg_crypto.a (read-only from ../borg_crypto), and the C11 test binaries into ./build.
#   ./build.sh        build only
#   ./build.sh test   build, then run the -O2 and ASan+UBSan+LSan test binaries
set -euo pipefail
cd "$(dirname "$0")"

REPO="$(cd ../.. && pwd)"
CC=${CC:-cc}
OUT=build
CRYPTO=../borg_crypto
TLS=../borg_tls
PROTO=../../proto/gen/c
BORG_SRC=../../borg/src
mkdir -p "$OUT"

find_grail_bin() {
    if [[ -n "${GRAIL_BIN:-}" && -x "$GRAIL_BIN" ]]; then
        echo "$GRAIL_BIN"; return 0
    fi
    if [[ -n "${GRAIL_COMPILER:-}" && -x "$GRAIL_COMPILER" ]]; then
        echo "$GRAIL_COMPILER"; return 0
    fi
    local ghome="${GRAIL_HOME:-/home/shulgin/grail}"
    local newest=""
    newest="$(ls -t "$ghome"/.work/native/*/grail 2>/dev/null | head -n 1 || true)"
    if [[ -n "$newest" && -x "$newest" ]]; then
        echo "$newest"; return 0
    fi
    if [[ -x "$ghome/.work/selfhost/stage2" ]]; then
        echo "$ghome/.work/selfhost/stage2"; return 0
    fi
    if command -v grail >/dev/null 2>&1; then
        command -v grail; return 0
    fi
    echo "error: could not locate Grail compiler with --staticlib support (set GRAIL_BIN or GRAIL_HOME)" >&2
    return 1
}

find_grail_lib() {
    local gbin="$1"
    local ghome="${GRAIL_HOME:-/home/shulgin/grail}"
    if [[ -d "$ghome/lib" ]]; then
        echo "$ghome/lib"; return 0
    fi
    local dir
    dir="$(cd "$(dirname "$gbin")" && pwd)"
    if [[ -d "$dir/lib" ]]; then
        echo "$dir/lib"; return 0
    fi
    if [[ -d "$dir/../lib" ]]; then
        echo "$(cd "$dir/../lib" && pwd)"; return 0
    fi
    echo "error: could not locate Grail stdlib directory (set GRAIL_HOME)" >&2
    return 1
}

GRAIL_COMPILER="$(find_grail_bin)"
GRAIL_STDLIB="$(find_grail_lib "$GRAIL_COMPILER")"
export GRAIL_CACHE_DIR="${GRAIL_CACHE_DIR:-$REPO/borg/.work/cache}"
mkdir -p "$GRAIL_CACHE_DIR"

DEPS_CFLAGS=$(pkg-config --cflags openssl libzstd sqlite3 2>/dev/null || true)
DEPS_LIBS=$(pkg-config --libs openssl libzstd sqlite3 2>/dev/null || echo "-lssl -lcrypto -lzstd -lsqlite3")

WARN="-std=c11 -Wall -Wextra -Werror -Wpedantic"
INC="-I. -I$PROTO -I$CRYPTO -I$TLS"
ASAN="-O1 -g -fno-omit-frame-pointer -fsanitize=address,undefined -fno-sanitize-recover=all"

# shellcheck disable=SC2086
{
    $CC $WARN -O2 -fPIC -I$PROTO -c "$PROTO/borg_proto.c" -o "$OUT/borg_proto.o"
    $CC -std=c11 -O2 -fPIC -fvisibility=hidden $DEPS_CFLAGS -c "$CRYPTO/borg_crypto.c" -o "$OUT/borg_crypto.o"
    rm -f "$OUT/libborg_client.a" "$OUT/libborg_client.so" "$OUT/libborg_proto.a" "$OUT/libborg_crypto.a"
    ar rcs "$OUT/libborg_proto.a" "$OUT/borg_proto.o"
    ar rcs "$OUT/libborg_crypto.a" "$OUT/borg_crypto.o"

    "$GRAIL_COMPILER" build --staticlib --release --cache \
        --module-root "$BORG_SRC/client" \
        --module-root "$BORG_SRC/core" \
        --module-root "$BORG_SRC/ffi" \
        --module-root "$GRAIL_STDLIB" \
        -o "$OUT/libborg_client.a" \
        "$BORG_SRC/client/borg_client.grl"

    $CC -shared -Wl,-Bsymbolic -Wl,-soname,libborg_client.so -Wl,--no-undefined -o "$OUT/libborg_client.so" \
        -Wl,--whole-archive "$OUT/libborg_client.a" -Wl,--no-whole-archive \
        "$OUT/borg_proto.o" "$OUT/borg_crypto.o" $DEPS_LIBS -lpthread

    # The tests drive a relay transport through borg_tls (prebuilt archive when present).
    TLS_LIB="$TLS/build/libborg_tls.a"
    [[ -f "$TLS_LIB" ]] || TLS_LIB="$TLS/borg_tls.c"
    $CC $WARN -O2 $DEPS_CFLAGS $INC test_borg_client.c "$OUT/libborg_client.a" "$OUT/libborg_proto.a" \
        "$OUT/libborg_crypto.a" "$TLS_LIB" -o "$OUT/test_borg_client" $DEPS_LIBS -lpthread
    $CC $WARN $ASAN $DEPS_CFLAGS $INC test_borg_client.c "$OUT/libborg_client.a" "$PROTO/borg_proto.c" \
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
