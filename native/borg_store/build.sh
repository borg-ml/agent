#!/usr/bin/env bash
# Builds libborg_store.{so,a} and the test binaries into ./build.
#   ./build.sh         build everything
#   ./build.sh test    build, then run the -O2 suite (strict benchmark) and the ASan+UBSan suite
set -euo pipefail
cd "$(dirname "$0")"
CC=${CC:-gcc}
OUT=build
mkdir -p "$OUT"
WARN="-std=c11 -Wall -Wextra -Werror"
LIBS="-lsqlite3 -lzstd -lcrypto -lpthread"

$CC $WARN -O2 -g -fPIC -fvisibility=hidden -c borg_store.c -o "$OUT/borg_store.o"
$CC -shared -Wl,-soname,libborg_store.so -o "$OUT/libborg_store.so" "$OUT/borg_store.o" $LIBS
rm -f "$OUT/libborg_store.a"
ar rcs "$OUT/libborg_store.a" "$OUT/borg_store.o"

# -O2 suite links the shared library to exercise the exported ABI.
$CC $WARN -O2 -g test_borg_store.c -o "$OUT/test_borg_store" -L"$OUT" -lborg_store -Wl,-rpath,'$ORIGIN' $LIBS
# Sanitizer suite compiles the library sources in.
SAN="-fsanitize=address,undefined -fno-omit-frame-pointer -fno-sanitize-recover=all"
$CC $WARN -O1 -g $SAN borg_store.c test_borg_store.c -o "$OUT/test_borg_store_asan" $LIBS

# ABI hygiene: only borg_store_* symbols are exported; header is valid C++.
bad=$(nm -D --defined-only "$OUT/libborg_store.so" | awk '$2 ~ /[TDB]/ {print $3}' | grep -v '^borg_store_' || true)
if [ -n "$bad" ]; then echo "unexpected exports: $bad" >&2; exit 1; fi
if command -v g++ >/dev/null; then g++ -fsyntax-only -x c++ borg_store.h; fi
echo "built: $OUT/libborg_store.so $OUT/libborg_store.a $OUT/test_borg_store $OUT/test_borg_store_asan"

if [ "${1:-}" = "test" ]; then
    DATA="$PWD/$OUT/testdata"
    echo "== -O2 suite (strict benchmark) =="
    BORG_BENCH_STRICT=${BORG_BENCH_STRICT:-1} "$OUT/test_borg_store" "$DATA"
    echo "== ASan + UBSan suite =="
    ASAN_OPTIONS=detect_leaks=1:abort_on_error=1 UBSAN_OPTIONS=print_stacktrace=1:halt_on_error=1 \
        "$OUT/test_borg_store_asan" "$DATA"
    rmdir "$DATA" 2>/dev/null || true
fi
