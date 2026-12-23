#!/usr/bin/env bash
# Linux: ./native/build-macos.sh prepare input.o output.o  (once per Grail Mach-O object)
# macOS: brew install openssl@3 sqlite zstd libpng jpeg-turbo webp giflib harfbuzz molten-vk vulkan-headers
#        ./native/build-macos.sh
#        ./native/dist/link-macos.sh -o borg borg.o
#        ./native/dist/link-macos-ui.sh -o borg-ui borg-ui.o
set -euo pipefail

# Only redirect Grail imports. Native C, including OpenSSL and SQLite, must
# continue to see Darwin libc's own flags, structs and variadic calling convention.
if [[ ${1:-} == prepare && $# == 3 ]]; then
    # Grail can retain an already-prefixed __errno_location verbatim on Mach-O.
    rename=(--redefine-sym __errno_location=_borg_grl_errno
            --redefine-sym ___errno_location=_borg_grl_errno)
    for fn in socket bind connect accept4 fcntl setsockopt getsockopt getpeername getsockname \
              send sendto recvfrom getaddrinfo freeaddrinfo pthread_sigmask signalfd \
              stat lstat; do
        rename+=(--redefine-sym "_$fn=_borg_grl_$fn")
    done
    exec "${LLVM_OBJCOPY:-llvm-objcopy}" "${rename[@]}" "$2" "$3"
fi
if [[ $# != 0 || $(uname -s) != Darwin ]]; then
    echo 'usage: build-macos.sh prepare input.o output.o | build-macos.sh (on macOS)' >&2
    exit 2
fi

cd "$(dirname "$0")"
repo_root=$(cd .. && pwd)
out=$PWD/dist/macos
mkdir -p "$out"
cc=${CC:-clang}
cflags=(-std=c11 -O2 -Wall -Wextra -fvisibility=hidden)
libs=()

# Use formula prefixes (including keg-only packages) and explicit archives so
# neither executable needs a Homebrew installation on the destination Mac.
dep() {
    local prefix name
    prefix=$(brew --prefix "$1")
    shift
    cflags+=(-I"$prefix/include")
    for name in "$@"; do
        if [[ ! -f $prefix/lib/lib$name.a ]]; then
            echo "missing $prefix/lib/lib$name.a" >&2
            exit 1
        fi
        libs+=("$prefix/lib/lib$name.a")
    done
}
dep openssl@3 ssl crypto
dep sqlite sqlite3
dep zstd zstd
dep libpng png
dep jpeg-turbo jpeg
dep webp webp sharpyuv
dep giflib gif

archive() {
    local lib=$out/lib$1.a src obj
    local objects=()
    shift
    for src in "$@"; do
        obj=$out/$(basename "$src" .c).o
        "$cc" "${cflags[@]}" -c "$src" -o "$obj"
        objects+=("$obj")
    done
    rm -f "$lib"
    ar rcs "$lib" "${objects[@]}"
    libs=("$lib" "${libs[@]}")
}
archive borg_crypto borg_crypto/borg_crypto.c
archive borg_push borg_push/borg_push.c
archive borg_media borg_media/borg_{img,dict,cua}.c
archive borg_sys borg_sys/borg_{sys_posix,libc_darwin}.c
archive borg_store borg_store/borg_store.c
archive borg_tls borg_tls/borg_tls.c
archive borg_proto ../proto/gen/c/borg_proto.c

# The Grail object contains the client. Bind its FFI imports on the same runner.
{
    printf '#!/usr/bin/env bash\nexec %q "$@"' "$cc"
    printf ' %q' "${libs[@]}" -lz -framework Security -framework CoreFoundation
    printf '\n'
} >dist/link-macos.sh
chmod +x dist/link-macos.sh

# Build native Liquid Glass UI libraries (Cocoa + CAMetalLayer + Vulkan/MoltenVK) when sources exist.
gui_dir=${GRAIL_UI_DIR:-$repo_root/.grail-ui}
grail_dir=${GRAIL_HOME:-$repo_root/.grail}
if [[ -f $gui_dir/cocoa/grail_cocoa.m && -d $grail_dir/graphics ]]; then
    vk_inc=$(brew --prefix vulkan-headers)/include
    hb_prefix=$(brew --prefix harfbuzz)
    mvk_dylib=$(brew --prefix molten-vk)/lib/libMoltenVK.dylib
    if [[ ! -f $mvk_dylib ]]; then
        echo "missing $mvk_dylib" >&2
        exit 1
    fi

    gfx_stage=$out/graphics
    rm -rf "$gfx_stage"
    cp -RL "$grail_dir/graphics" "$gfx_stage"
    patch -d "$gfx_stage" -p1 < "$gui_dir/gpu/grail_graphics_crossplatform.patch"

    gfx_objs=()
    for src in "$gfx_stage"/src/{grail_core,grail_reflect,grail_wire,grail_shader_library,grail_vk_common,grail_vk_probe,grail_vulkan,grail_d3d12,grail_graph,grail_sdl,grail_null,grail_null_window}.c; do
        obj=$out/gfx_$(basename "$src" .c).o
        "$cc" -std=c11 -O2 -Wall -Wextra -I"$gfx_stage/include" -I"$vk_inc" -c "$src" -o "$obj"
        gfx_objs+=("$obj")
    done
    rm -f "$out/libgrail_graphics.a"
    ar rcs "$out/libgrail_graphics.a" "${gfx_objs[@]}"

    "$cc" -std=c11 -O2 -Wall -Wextra -I"$gui_dir/gpu" -I"$gfx_stage/include" \
        -c "$gui_dir/gpu/grail_ui_vk.c" -o "$out/grail_ui_vk.o"
    rm -f "$out/libgrail_ui_vk.a"
    ar rcs "$out/libgrail_ui_vk.a" "$out/grail_ui_vk.o"

    "$cc" -fobjc-arc -O2 -Wall -Wextra -Werror -I"$gui_dir/wayland" \
        -c "$gui_dir/cocoa/grail_cocoa.m" -o "$out/grail_cocoa.o"
    rm -f "$out/libgrail_wl.a"
    ar rcs "$out/libgrail_wl.a" "$out/grail_cocoa.o"

    ui_libs=(
        "$out/libgrail_wl.a"
        "$out/libgrail_ui_vk.a"
        "$out/libgrail_graphics.a"
        "$hb_prefix/lib/libharfbuzz-raster.dylib"
        "$hb_prefix/lib/libharfbuzz.dylib"
        "${libs[@]}"
    )
    {
        printf '#!/usr/bin/env bash\nset -euo pipefail\n'
        printf 'out_bin=""\nprev=""\nfor a in "$@"; do\n  if [[ $prev == -o ]]; then out_bin=$a; fi\n  prev=$a\ndone\n'
        printf '%q "$@"' "$cc"
        printf ' %q' "${ui_libs[@]}" -lz -framework Cocoa -framework QuartzCore -framework Metal -framework Security -framework CoreFoundation
        printf '\n'
        printf 'if [[ -n $out_bin ]]; then\n'
        printf '  bin_dir=$(dirname "$out_bin")\n'
        printf '  cp -f %q "$bin_dir/libMoltenVK.dylib"\n' "$mvk_dylib"
        printf '  chmod 755 "$bin_dir/libMoltenVK.dylib"\n'
        printf '  install_name_tool -id "@executable_path/libMoltenVK.dylib" "$bin_dir/libMoltenVK.dylib"\n'
        printf '  bundle_deps() {\n'
        printf '    local target=$1 dep base dst\n'
        printf '    while read -r dep; do\n'
        printf '      [[ -n $dep ]] || continue\n'
        printf '      case $dep in /System/*|/usr/lib/*|@executable_path/*|@loader_path/*|@rpath/*) continue ;; esac\n'
        printf '      [[ -f $dep ]] || continue\n'
        printf '      base=$(basename "$dep")\n'
        printf '      dst="$bin_dir/$base"\n'
        printf '      if [[ ! -f $dst ]]; then\n'
        printf '        cp -L "$dep" "$dst"\n'
        printf '        chmod 755 "$dst"\n'
        printf '        install_name_tool -id "@executable_path/$base" "$dst"\n'
        printf '        bundle_deps "$dst"\n'
        printf '      fi\n'
        printf '      install_name_tool -change "$dep" "@executable_path/$base" "$target"\n'
        printf '    done < <(otool -L "$target" | tail -n +2 | awk "{print \$1}")\n'
        printf '  }\n'
        printf '  bundle_deps "$out_bin"\n'
        printf '  bundle_deps "$bin_dir/libMoltenVK.dylib"\n'
        printf '  for f in "$bin_dir"/*.dylib "$out_bin"; do\n'
        printf '    codesign --force --sign - "$f" >/dev/null 2>&1 || true\n'
        printf '    if otool -L "$f" | tail -n +2 | awk "{print \$1}" | grep -E "^(/opt/homebrew/|/usr/local/)"; then\n'
        printf '      echo "unbundled Homebrew dependency in $f" >&2; exit 1\n'
        printf '    fi\n'
        printf '  done\n'
        printf 'fi\n'
    } >dist/link-macos-ui.sh
    chmod +x dist/link-macos-ui.sh
fi
