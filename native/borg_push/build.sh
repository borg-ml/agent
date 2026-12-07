#!/usr/bin/env bash
# Builds libborg_push.{so,a}, the -O2 test binary and an ASan+UBSan(+LSan) test binary.
# Usage: ./build.sh [all|test|clean]   (default: all; test also runs both binaries)
set -euo pipefail
cd "$(dirname "$0")"
CC=${CC:-cc}
WARN="-std=c11 -Wall -Wextra -Werror -Wpedantic -Wshadow -Wconversion"
OUT=build

case "${1:-all}" in
clean) rm -rf "$OUT"; exit 0 ;;
all | test) ;;
*) echo "usage: $0 [all|test|clean]" >&2; exit 2 ;;
esac
mkdir -p "$OUT/release" "$OUT/asan"

$CC $WARN -O2 -fPIC -fvisibility=hidden -c borg_push.c -o "$OUT/release/borg_push.o"
$CC -shared -o "$OUT/libborg_push.so" "$OUT/release/borg_push.o" -lcrypto
ar rcs "$OUT/libborg_push.a" "$OUT/release/borg_push.o"
$CC $WARN -O2 test_borg_push.c -o "$OUT/test_borg_push" -L"$OUT" -Wl,-rpath,'$ORIGIN' -lborg_push -lcrypto

SAN="-O1 -g -fno-omit-frame-pointer -fsanitize=address,undefined -fno-sanitize-recover=all"
$CC $WARN $SAN -c borg_push.c -o "$OUT/asan/borg_push.o"
$CC $WARN $SAN test_borg_push.c "$OUT/asan/borg_push.o" -o "$OUT/test_borg_push_asan" -lcrypto

[[ "${1:-all}" == "test" ]] || exit 0
echo "--- release (-O2, $CC) ---"
"$OUT/test_borg_push"
echo "--- ASan + UBSan + LSan ($CC) ---"
ASAN_OPTIONS=detect_leaks=1:abort_on_error=1 UBSAN_OPTIONS=print_stacktrace=1:halt_on_error=1 \
    "$OUT/test_borg_push_asan"
