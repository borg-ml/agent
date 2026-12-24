#!/usr/bin/env bash
# Builds the phone app's static libraries: borg/phone/android/deps.sh OUT [arm64-v8a|x86_64 ...]
# Needs ANDROID_NDK (r27), cmake and ninja. OUT/<abi> is build.sh's BORG_ANDROID_DEPS, and
# OUT/src/harfbuzz its HARFBUZZ.
set -euo pipefail
root=$(mkdir -p "$1/src" && cd "$1" && pwd); shift
abis=("$@"); [[ ${#abis[@]} -gt 0 ]] || abis=(arm64-v8a)
bin=$ANDROID_NDK/toolchains/llvm/prebuilt/linux-x86_64/bin; api=30; jobs=$(nproc)
export ANDROID_NDK_ROOT=$ANDROID_NDK PATH=$bin:$PATH
cd "$root/src"
get() { [[ -f $1.tar ]] || curl -fLsS --retry 3 -o "$1.tar" "$2"; [[ -d $1 ]] || { mkdir "$1"; tar xf "$1.tar" -C "$1" --strip-components 1; }; }
get openssl https://github.com/openssl/openssl/releases/download/openssl-3.5.4/openssl-3.5.4.tar.gz
get zstd https://github.com/facebook/zstd/releases/download/v1.5.7/zstd-1.5.7.tar.gz
get sqlite https://www.sqlite.org/2025/sqlite-autoconf-3500400.tar.gz
get png https://github.com/pnggroup/libpng/archive/refs/tags/v1.6.50.tar.gz
get jpeg https://github.com/libjpeg-turbo/libjpeg-turbo/releases/download/3.1.2/libjpeg-turbo-3.1.2.tar.gz
get webp https://github.com/webmproject/libwebp/archive/refs/tags/v1.6.0.tar.gz
get gif https://downloads.sourceforge.net/project/giflib/giflib-5.x/giflib-5.2.2.tar.gz
get vterm https://www.leonerd.org.uk/code/libvterm/libvterm-0.3.3.tar.gz
get harfbuzz https://github.com/harfbuzz/harfbuzz/releases/download/15.2.0/harfbuzz-15.2.0.tar.xz
for abi in "${abis[@]}"; do
    case $abi in
        arm64-v8a) arch=aarch64; ossl=android-arm64 ;;
        x86_64) arch=x86_64; ossl=android-x86_64 ;;
        *) echo "unsupported ABI $abi" >&2; exit 2 ;;
    esac
    out=$root/$abi; build=$root/build/$abi; rm -rf "$build"; mkdir -p "$out/include" "$out/lib" "$build"
    cc=("$bin/$arch-linux-android$api-clang" -O2 -fPIC -w)
    library() { # NAME DIR SOURCES... with the include flags in $inc
        local name=$1 dir=$2 objs=() f o; shift 2
        for f in "$@"; do o=$build/$name-$(basename "$f" .c).o; "${cc[@]}" "${inc[@]}" -c "$dir/$f" -o "$o"; objs+=("$o"); done
        rm -f "$out/lib/lib$name.a"; llvm-ar rcs "$out/lib/lib$name.a" "${objs[@]}"
    }
    cm() {
        cmake -G Ninja -S "$1" -B "$build/$1" -DCMAKE_TOOLCHAIN_FILE="$ANDROID_NDK/build/cmake/android.toolchain.cmake" -DANDROID_ABI="$abi" \
            -DANDROID_PLATFORM=$api -DCMAKE_BUILD_TYPE=Release -DCMAKE_INSTALL_PREFIX="$out" -DCMAKE_INSTALL_LIBDIR=lib "${@:2}" >/dev/null
        ninja -C "$build/$1" install >/dev/null
    }
    (mkdir -p "$build/openssl" && cd "$build/openssl" && "$root/src/openssl/Configure" "$ossl" -D__ANDROID_API__=$api no-shared no-tests no-apps \
        no-docs --prefix="$out" --libdir=lib >/dev/null && make -j"$jobs" build_libs >/dev/null 2>&1 && make install_dev >/dev/null)
    cm png -DPNG_SHARED=OFF -DPNG_TESTS=OFF -DPNG_TOOLS=OFF
    cm jpeg -DENABLE_SHARED=OFF -DWITH_TURBOJPEG=OFF
    cm webp -DWEBP_BUILD_ANIM_UTILS=OFF -DWEBP_BUILD_CWEBP=OFF -DWEBP_BUILD_DWEBP=OFF -DWEBP_BUILD_GIF2WEBP=OFF -DWEBP_BUILD_IMG2WEBP=OFF \
        -DWEBP_BUILD_VWEBP=OFF -DWEBP_BUILD_WEBPINFO=OFF -DWEBP_BUILD_WEBPMUX=OFF -DWEBP_BUILD_EXTRAS=OFF
    inc=(-Isqlite); library sqlite3 sqlite sqlite3.c; cp sqlite/sqlite3.h "$out/include/"
    inc=(-Igif); library gif gif dgif_lib.c egif_lib.c gifalloc.c gif_err.c gif_hash.c openbsd-reallocarray.c; cp gif/gif_lib.h "$out/include/"
    inc=(-Ivterm/include -Ivterm/src); library vterm vterm $(cd vterm && ls src/*.c)
    inc=(-DZSTD_DISABLE_ASM); library zstd zstd $(cd zstd && ls lib/common/*.c lib/compress/*.c lib/decompress/*.c); cp zstd/lib/zstd*.h "$out/include/"
done
