#!/usr/bin/env bash
# Builds libborg_crypto.{so,a} and the test binary, then runs the tests twice:
# optimized (-O2, enforces the >=500 MB/s AEAD benchmark) and ASan+UBSan.
# Usage: ./build.sh [--no-test]
set -euo pipefail
cd "$(dirname "$0")"
CC=${CC:-cc}
WARN="-std=c11 -Wall -Wextra -Werror -Wpedantic -Wshadow -Wconversion"
OUT=build
mkdir -p "$OUT/release" "$OUT/asan"

# Release library + test
$CC $WARN -O2 -fPIC -fvisibility=hidden -c borg_crypto.c -o "$OUT/release/borg_crypto.o"
$CC -shared -o "$OUT/libborg_crypto.so" "$OUT/release/borg_crypto.o" -lcrypto -lzstd
ar rcs "$OUT/libborg_crypto.a" "$OUT/release/borg_crypto.o"
$CC $WARN -O2 -DBORG_BENCH_ENFORCE test_borg_crypto.c -o "$OUT/test_borg_crypto" \
    -L"$OUT" -Wl,-rpath,'$ORIGIN' -lborg_crypto -lcrypto -lzstd

# ASan + UBSan (instrumented object linked statically into the test)
SAN="-O1 -g -fno-omit-frame-pointer -fsanitize=address,undefined -fno-sanitize-recover=all"
$CC $WARN $SAN -c borg_crypto.c -o "$OUT/asan/borg_crypto.o"
$CC $WARN $SAN test_borg_crypto.c "$OUT/asan/borg_crypto.o" -o "$OUT/test_borg_crypto_asan" -lcrypto -lzstd

[[ "${1:-}" == "--no-test" ]] && exit 0
echo "--- release (-O2) ---"
"$OUT/test_borg_crypto"
echo "--- ASan + UBSan ---"
ASAN_OPTIONS=detect_leaks=1:abort_on_error=1 UBSAN_OPTIONS=print_stacktrace=1:halt_on_error=1 \
    "$OUT/test_borg_crypto_asan"
