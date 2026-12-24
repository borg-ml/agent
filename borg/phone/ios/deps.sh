#!/usr/bin/env bash
# Builds the phone app's static libraries on a Mac: borg/phone/ios/deps.sh OUT iphonesimulator|iphoneos
# OUT gets include/, lib/ (OpenSSL, zstd, libpng, libjpeg-turbo, libwebp, giflib, libvterm, HarfBuzz,
# MoltenVK) and cacert.pem (Mozilla's roots).
set -euo pipefail
out=$(mkdir -p "$1" && cd "$1" && pwd); sdk=$2
src=$out/src; mkdir -p "$src" "$out/include" "$out/lib"; cd "$src"
get() { [[ -f $1 ]] || curl -fLsS --retry 3 -o "$1" "$2"; mkdir -p "${1%.tgz}"; tar xf "$1" -C "${1%.tgz}" --strip-components 1; }
get openssl.tgz https://github.com/openssl/openssl/releases/download/openssl-3.5.4/openssl-3.5.4.tar.gz
get zstd.tgz https://github.com/facebook/zstd/releases/download/v1.5.7/zstd-1.5.7.tar.gz
get png.tgz https://github.com/pnggroup/libpng/archive/refs/tags/v1.6.50.tar.gz
get jpeg.tgz https://github.com/libjpeg-turbo/libjpeg-turbo/releases/download/3.1.2/libjpeg-turbo-3.1.2.tar.gz
get webp.tgz https://github.com/webmproject/libwebp/archive/refs/tags/v1.6.0.tar.gz
get gif.tgz https://downloads.sourceforge.net/project/giflib/giflib-5.x/giflib-5.2.2.tar.gz
get vterm.tgz https://www.leonerd.org.uk/code/libvterm/libvterm-0.3.3.tar.gz
get harfbuzz.tgz https://github.com/harfbuzz/harfbuzz/releases/download/15.2.0/harfbuzz-15.2.0.tar.xz
# The iOS-only package lacks the simulator.
get moltenvk.tgz https://github.com/KhronosGroup/MoltenVK/releases/download/v1.4.2/MoltenVK-all.tar
curl -fLsS --retry 3 -o "$out/cacert.pem" https://curl.se/ca/cacert.pem

min=16.0; jobs=$(sysctl -n hw.ncpu)
case $sdk in
    iphonesimulator) minflag=-mios-simulator-version-min=$min; ossl=iossimulator-arm64-xcrun; slice=ios-arm64_x86_64-simulator ;;
    iphoneos) minflag=-miphoneos-version-min=$min; ossl=ios64-xcrun; slice=ios-arm64 ;;
    *) echo "unknown SDK $sdk" >&2; exit 2 ;;
esac
cc=(xcrun --sdk "$sdk" clang -arch arm64 "$minflag" -O2 -w)
cxx=(xcrun --sdk "$sdk" clang++ -arch arm64 "$minflag" -O2 -w -std=c++17 -fno-exceptions -fno-rtti)

(cd openssl && ./Configure "$ossl" no-shared no-tests no-apps no-docs no-engine "$minflag" --prefix="$out" --libdir=lib >/dev/null && make -j"$jobs" build_libs >/dev/null 2>&1 && make install_dev >/dev/null)
cm() {
    cmake -S "$1" -B "$1-build" -DCMAKE_SYSTEM_NAME=iOS -DCMAKE_OSX_SYSROOT="$sdk" -DCMAKE_OSX_ARCHITECTURES=arm64 \
        -DCMAKE_OSX_DEPLOYMENT_TARGET=$min -DCMAKE_BUILD_TYPE=Release -DCMAKE_INSTALL_PREFIX="$out" -DCMAKE_INSTALL_LIBDIR=lib \
        -DCMAKE_MACOSX_BUNDLE=OFF "${@:2}" >/dev/null
    cmake --build "$1-build" -j"$jobs" --target install >/dev/null
}
cm png -DPNG_SHARED=OFF -DPNG_FRAMEWORK=OFF -DPNG_TESTS=OFF -DPNG_TOOLS=OFF
cm jpeg -DENABLE_SHARED=OFF -DWITH_TURBOJPEG=OFF -DCMAKE_SYSTEM_PROCESSOR=arm64
cm webp -DWEBP_BUILD_ANIM_UTILS=OFF -DWEBP_BUILD_CWEBP=OFF -DWEBP_BUILD_DWEBP=OFF -DWEBP_BUILD_GIF2WEBP=OFF -DWEBP_BUILD_IMG2WEBP=OFF \
    -DWEBP_BUILD_VWEBP=OFF -DWEBP_BUILD_WEBPINFO=OFF -DWEBP_BUILD_WEBPMUX=OFF -DWEBP_BUILD_EXTRAS=OFF
library() { # NAME DIR SOURCES... with the include flags in $inc
    local name=$1 dir=$2 objs=() f; shift 2
    for f in "$@"; do "${cc[@]}" "${inc[@]}" -c "$dir/$f" -o "$dir/$(basename "$f" .c).o"; objs+=("$dir/$(basename "$f" .c).o"); done
    rm -f "$out/lib/lib$name.a"; ar rcs "$out/lib/lib$name.a" "${objs[@]}"
}
inc=(-Igif); library gif gif dgif_lib.c egif_lib.c gifalloc.c gif_err.c gif_hash.c openbsd-reallocarray.c; cp gif/gif_lib.h "$out/include/"
inc=(-Ivterm/include -Ivterm/src); library vterm vterm $(cd vterm && ls src/*.c)
inc=(-DZSTD_DISABLE_ASM); library zstd zstd $(cd zstd && ls lib/common/*.c lib/compress/*.c lib/decompress/*.c); cp zstd/lib/zstd*.h "$out/include/"
objs=()
for f in harfbuzz hb-raster-draw hb-raster-image hb-raster-paint; do "${cxx[@]}" -Iharfbuzz/src -c "harfbuzz/src/$f.cc" -o "$f.o"; objs+=("$f.o"); done
rm -f "$out/lib/libharfbuzz.a"; ar rcs "$out/lib/libharfbuzz.a" "${objs[@]}"
mvk=$(find moltenvk -path "*static*/$slice/libMoltenVK.a" | head -1)
[[ -n $mvk ]] || { echo "no static MoltenVK for $slice" >&2; exit 1; }
cp "$mvk" "$out/lib/"
cp -R "$(find moltenvk -type d -path '*include/vulkan' | head -1)" "$(find moltenvk -type d -path '*include/vk_video' | head -1)" "$out/include/"
