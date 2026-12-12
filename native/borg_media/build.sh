#!/usr/bin/env bash
# Build libborg_media.{so,a}, borg-transcribe and test_borg_media.
#   ./build.sh          release build (-O2 -Wall -Wextra -Werror) into build/
#   ./build.sh test     release build + run the suite, then an ASan+UBSan build + run
#   ./build.sh asan     ASan+UBSan build into build-asan/ and run the suite
set -euo pipefail
cd "$(dirname "$0")"

CC=${CC:-cc}
MODE=${1:-release}
PKGS="libpng libjpeg libwebp"
for pkg in $PKGS; do
    pkg-config --exists "$pkg" || { echo "missing $pkg development files" >&2; exit 1; }
done
[ -f /usr/include/gif_lib.h ] || [ -f /usr/local/include/gif_lib.h ] ||
    [ -f /opt/homebrew/include/gif_lib.h ] || { echo "missing giflib (gif_lib.h)" >&2; exit 1; }
PKG_CFLAGS=$(pkg-config --cflags $PKGS)
LIBS="$(pkg-config --libs $PKGS) -lgif -lm"
[ "$(uname -s)" = Linux ] && LIBS="$LIBS -ldl"
# libwebp's encoder (test only) lives in the same library as the decoder.
WARN="-std=c11 -Wall -Wextra -Werror"
SRCS="borg_img.c borg_dict.c borg_cua.c"

build() { # build <outdir> <extra cflags>
    local out=$1 flags=$2 objs=""
    mkdir -p "$out"
    for src in $SRCS; do
        "$CC" $WARN $flags -fPIC -fvisibility=hidden $PKG_CFLAGS -c "$src" -o "$out/${src%.c}.o"
        objs="$objs $out/${src%.c}.o"
    done
    rm -f "$out/libborg_media.a"
    ar rcs "$out/libborg_media.a" $objs
    if [ "$(uname -s)" = Darwin ]; then
        "$CC" -dynamiclib $flags $objs $LIBS -o "$out/libborg_media.dylib"
    else
        "$CC" -shared $flags -Wl,-soname,libborg_media.so.1 -Wl,--no-undefined $objs $LIBS \
            -o "$out/libborg_media.so"
    fi
    "$CC" $WARN $flags borg_transcribe.c "$out/libborg_media.a" $LIBS -o "$out/borg-transcribe"
    "$CC" $WARN $flags -D_DEFAULT_SOURCE $PKG_CFLAGS test_borg_media.c "$out/libborg_media.a" \
        $LIBS -lpthread -o "$out/test_borg_media"
}

release() { build build "-O2"; echo "built build/libborg_media.{so,a} build/borg-transcribe build/test_borg_media"; }
asan() {
    build build-asan "-O1 -g -fno-omit-frame-pointer -fsanitize=address,undefined -fno-sanitize-recover=all"
    ASAN_OPTIONS=detect_leaks=1:abort_on_error=1 UBSAN_OPTIONS=print_stacktrace=1:halt_on_error=1 \
        ./build-asan/test_borg_media
}

case "$MODE" in
release) release ;;
test) release; ./build/test_borg_media; asan ;;
asan) asan ;;
*) echo "usage: $0 [release|test|asan]" >&2; exit 2 ;;
esac
