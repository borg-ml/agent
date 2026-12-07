#!/bin/sh
# Builds the generated C11 codec warning-free and runs its golden-vector tests under ASan/UBSan.
# Build products live in a private temporary directory that is removed on exit.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
cc=${CC:-cc}
out=$(mktemp -d)
trap 'rm -rf "$out"' EXIT INT TERM
flags="-std=c11 -Wall -Wextra -Werror -pedantic"
"$cc" $flags -O2 -c "$here/gen/c/borg_proto.c" -o "$out/borg_proto.o"
"$cc" $flags -g -O1 -fno-omit-frame-pointer -fsanitize=address,undefined -fno-sanitize-recover=all \
    "$here/gen/c/borg_proto.c" "$here/gen/c/test_borg_proto.c" -o "$out/test_borg_proto"
"$out/test_borg_proto"
