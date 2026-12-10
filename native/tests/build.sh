#!/usr/bin/env bash
# Builds and runs test_e2e_native.
#   ./build.sh o2      -O2 against native/dist (static libs + dist/link_flags.txt)
#   ./build.sh asan    ASan+UBSan+LSan, library sources compiled in with instrumentation
#   ./build.sh [test]  both
set -euo pipefail
cd "$(dirname "$0")"
NATIVE=$(cd .. && pwd)
REPO=$(cd "$NATIVE/.." && pwd)
CC=${CC:-cc}
OUT=build
mkdir -p "$OUT"
WARN="-std=c11 -Wall -Wextra -Werror -Wpedantic"
DEFS="-DBORG_PY_WORKER_DEFAULT=\"$REPO/python/borg_worker.py\""
DEPS="-lssl -lcrypto -lsqlite3 -lzstd -lpthread -lm"

o2() {
    [[ -f $NATIVE/dist/link_flags.txt ]] || "$NATIVE/build_all.sh" dist
    # shellcheck disable=SC2046
    $CC $WARN -O2 -g $DEFS -I"$NATIVE/dist/include" test_e2e_native.c -o "$OUT/test_e2e_native" \
        $(cat "$NATIVE/dist/link_flags.txt")
    echo "== test_e2e_native (-O2)"
    "$OUT/test_e2e_native"
}

asan() {
    local san="-O1 -g -fno-omit-frame-pointer -fsanitize=address,undefined -fno-sanitize-recover=all"
    local inc="" src="" c
    [[ -f $NATIVE/dist/lib/libborg_client.a ]] || "$NATIVE/build_all.sh" dist
    rm -f "$OUT"/borg_*.o
    for c in borg_crypto borg_tls borg_store; do
        inc+=" -I$NATIVE/$c"
        src+=" $NATIVE/$c/$c.c"
    done
    inc+=" -I$NATIVE/borg_client -I$NATIVE/borg_sys -I$REPO/proto/gen/c"
    src+=" $NATIVE/borg_sys/borg_sys_posix.c $REPO/proto/gen/c/borg_proto.c"
    # shellcheck disable=SC2086
    (cd "$OUT" && $CC -std=c11 $san -c $src $inc)
    # shellcheck disable=SC2086
    $CC $WARN $san $DEFS $inc test_e2e_native.c "$NATIVE/dist/lib/libborg_client.a" "$OUT"/borg_*.o -o "$OUT/test_e2e_native_asan" $DEPS
    echo "== test_e2e_native_asan (ASan + UBSan + LSan)"
    ASAN_OPTIONS=detect_leaks=1:abort_on_error=1 UBSAN_OPTIONS=print_stacktrace=1:halt_on_error=1 \
        "$OUT/test_e2e_native_asan"
}

case "${1:-test}" in
o2) o2 ;;
asan) asan ;;
test) o2 && asan ;;
*) echo "usage: $0 [o2|asan|test]" >&2; exit 2 ;;
esac
