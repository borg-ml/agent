#!/bin/sh
# Builds the generated C11 codec warning-free at -O2 and under ASan+UBSan (+LSan) and runs its
# self-test with both. Usage: proto/build.sh [OUT_DIR]. With OUT_DIR the binaries
# (test_borg_proto_o2, test_borg_proto_asan) are kept there for the interop suite; otherwise they
# live in a private temporary directory removed on exit.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
cc=${CC:-cc}
if [ $# -ge 1 ]; then
    out=$1
else
    out=$(mktemp -d)
    trap 'rm -rf "$out"' EXIT INT TERM
fi
flags="-std=c11 -Wall -Wextra -Werror -Wpedantic"
src="$here/gen/c/borg_proto.c $here/gen/c/test_borg_proto.c"
"$cc" $flags -O2 $src -o "$out/test_borg_proto_o2"
"$cc" $flags -g -O1 -fno-omit-frame-pointer -fsanitize=address,undefined -fno-sanitize-recover=all \
    $src -o "$out/test_borg_proto_asan"
"$out/test_borg_proto_o2"
ASAN_OPTIONS=detect_leaks=1 "$out/test_borg_proto_asan"
