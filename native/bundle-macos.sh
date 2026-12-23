#!/usr/bin/env bash
# macOS: bundle-macos.sh EXECUTABLE [EXTRA_DYLIB...]
# Copies the Homebrew dylibs an executable needs, directly or not, beside it and
# points every reference at them, so the destination Mac needs no Homebrew.
set -euo pipefail
exe=$1
shift
dir=$(cd "$(dirname "$exe")" && pwd)
brew_lib=$(brew --prefix)/lib

deps() { otool -L "$1" | awk 'NR > 1 { print $1 }'; }

# Prints the file behind a load command, or nothing for system libraries.
locate() {
    case $1 in
        /System/*|/usr/lib/*|@executable_path/*) ;;
        @rpath/*|@loader_path/*) echo "$brew_lib/${1##*/}" ;;
        *) echo "$1" ;;
    esac
}

adopt() {
    local file=$1 name=${1##*/}
    if [[ ! -f $dir/$name ]]; then
        cp -L "$file" "$dir/$name"
        chmod 755 "$dir/$name"
        install_name_tool -id "@executable_path/$name" "$dir/$name"
        relink "$dir/$name"
    fi
}

relink() {
    local target=$1 dep file
    for dep in $(deps "$target"); do
        [[ ${dep##*/} != "${target##*/}" ]] || continue
        file=$(locate "$dep")
        [[ -n $file ]] || continue
        adopt "$file"
        install_name_tool -change "$dep" "@executable_path/${dep##*/}" "$target"
    done
}

for extra in "$@"; do adopt "$extra"; done
relink "$exe"
for file in "$dir"/*.dylib "$exe"; do
    codesign --force --sign - "$file"
    for dep in $(deps "$file"); do
        case $dep in
            /System/*|/usr/lib/*) ;;
            @executable_path/*) [[ -f $dir/${dep##*/} ]] || { echo "$file: missing $dep" >&2; exit 1; } ;;
            *) echo "$file: unbundled dependency $dep" >&2; exit 1 ;;
        esac
    done
done
