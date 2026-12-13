#!/usr/bin/env bash
# Linux: ./native/build-macos.sh prepare input.o output.o  (once per Grail Mach-O object)
# macOS: brew install openssl@3 sqlite zstd libpng jpeg-turbo webp giflib
#        ./native/build-macos.sh
#        ./native/dist/link-macos.sh -o borg borg.o   (likewise for borgd)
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
