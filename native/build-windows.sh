#!/usr/bin/env bash
# MSYS2 UCRT64 or CLANGARM64:
#   pacman -S --needed "$MINGW_PACKAGE_PREFIX"-{toolchain,openssl,zstd,sqlite,libpng,libjpeg-turbo,libwebp,giflib}
#   bash native/build-windows.sh <directory containing Grail executables>
# borg_client.grl is part of the Grail build, not a separate C library.
set -euo pipefail
export LC_ALL=C
if [[ $# != 1 || -z $1 ]]; then
    echo "usage: $0 OUT_DIR" >&2
    exit 2
fi
case ${MSYSTEM:-} in
    UCRT64)     cc=gcc;   tools=;      machine=i386:x86-64 ;;
    CLANGARM64) cc=clang; tools=llvm-; machine=arm64 ;;
    *) echo 'run in an MSYS2 UCRT64 or CLANGARM64 shell' >&2; exit 2 ;;
esac
mkdir -p -- "$1"
out=$(cd -- "$1" && pwd)
cd "$(dirname "$0")"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

dll() {
    local name=$1
    shift
    echo "Building $name.dll"
    "${CC:-$cc}" -std=c11 -O2 -Wall -Wextra -shared -Wl,--export-all-symbols \
        -o "$tmp/$name.dll" "$@"
}

dll borg_proto ../proto/gen/c/borg_proto.c
dll borg_crypto borg_crypto/borg_crypto.c -lcrypto -lzstd
dll borg_push borg_push/borg_push.c -lcrypto
dll borg_tls borg_tls/borg_tls.c -lssl -lcrypto -lws2_32
dll borg_media borg_media/borg_{img,dict,cua}.c -lpng -ljpeg -lwebp -lgif -lws2_32
dll borg_sys -DBORG_SYS_BUILD_SHARED borg_sys/borg_sys_win32.c -lbcrypt -lcrypt32 -ladvapi32 -lws2_32
dll c borg_sys/borg_libc_win32.c -lws2_32 -ladvapi32 -lntdll

# Grail imports sqlite3.dll. Link the store to the same instance, not a
# second copy under the MSYS2 name (libsqlite3-0.dll).
cp "$MINGW_PREFIX"/bin/libsqlite3-*.dll "$tmp/sqlite3.dll"
"${tools}nm" -g --defined-only "$MINGW_PREFIX/lib/libsqlite3.dll.a" |
    awk 'BEGIN { print "EXPORTS" } { sub(/\r$/, "") } $2 == "T" && $3 ~ /^sqlite3_/ { print $3 }' > "$tmp/sqlite.def"
"${tools}dlltool" -m "$machine" -D sqlite3.dll -d "$tmp/sqlite.def" -l "$tmp/sqlite.a"
dll borg_store borg_store/borg_store.c "$tmp/sqlite.a" -lzstd -lcrypto -lwinpthread

# Follow the PE import table, including indirect dependencies such as zlib,
# without shipping system DLLs or relying on the user's PATH.
copy_deps() {
    local dep imports
    imports=$("${tools}objdump" -p "$1" | awk '/DLL Name:/ { sub(/\r$/, ""); print $3 }')
    while read -r dep; do
        [[ -n $dep && ! -f $tmp/$dep ]] || continue
        if [[ -f $MINGW_PREFIX/bin/$dep ]]; then
            cp "$MINGW_PREFIX/bin/$dep" "$tmp/"
            copy_deps "$tmp/$dep"
        elif [[ ${dep,,} == lib*.dll || ${dep,,} == zlib*.dll ]]; then
            echo "missing runtime dependency: $dep" >&2
            exit 1
        fi
    done <<< "$imports"
}
for file in "$tmp"/*.dll; do copy_deps "$file"; done
cp "$tmp"/*.dll "$out/"
