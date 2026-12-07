#!/usr/bin/env bash
# Linux verification of the React Native native client: compiles borg_jsi_host.cpp (plain C++17, no
# React Native headers) and borg_jsi_binding.cpp (against the test JSI shim in test/jsi_mock), links
# them with test_borg_jsi_host.cpp against the prebuilt native/dist static libraries, in -O2 and in
# ASan+UBSan+LSan.
#   ./build_host_test.sh        build only
#   ./build_host_test.sh test   build, then run both binaries
set -euo pipefail
cd "$(dirname "$0")"

CXX=${CXX:-g++}
DIST=../../../../native/dist
OUT=build
mkdir -p "$OUT"

WARN="-std=c++17 -Wall -Wextra -Werror -Wshadow"
INC="-I. -Itest/jsi_mock -I$DIST/include"
DEPS=$(pkg-config --libs openssl sqlite3 libzstd 2>/dev/null || echo "-lssl -lcrypto -lsqlite3 -lzstd")
LIBS="$DIST/lib/libborg_client.a $DIST/lib/libborg_proto.a $DIST/lib/libborg_tls.a $DIST/lib/libborg_push.a \
$DIST/lib/libborg_crypto.a $DEPS -lpthread"
SRC="borg_jsi_host.cpp borg_jsi_binding.cpp test_borg_jsi_host.cpp"
ASAN="-O1 -g -fno-omit-frame-pointer -fsanitize=address,undefined -fno-sanitize-recover=all"

# shellcheck disable=SC2086
{
    # The host must build without any React Native headers (iOS/Android glue links it directly).
    $CXX $WARN -O2 -I$DIST/include -c borg_jsi_host.cpp -o "$OUT/borg_jsi_host.o"
    $CXX $WARN -O2 -DBORG_HAS_RN_JSI $INC $SRC -o "$OUT/test_borg_jsi_host" $LIBS
    $CXX $WARN $ASAN -DBORG_HAS_RN_JSI $INC $SRC -o "$OUT/test_borg_jsi_host_asan" $LIBS
}

if [[ "${1:-}" == "test" ]]; then
    echo "== -O2"
    "$OUT/test_borg_jsi_host"
    echo "== ASan + UBSan + LSan"
    ASAN_OPTIONS=detect_leaks=1:abort_on_error=1 UBSAN_OPTIONS=print_stacktrace=1:halt_on_error=1 \
        "$OUT/test_borg_jsi_host_asan"
fi
