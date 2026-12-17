#!/bin/sh
set -eu
src=$(dirname "$0")
out=${1:-build}
mkdir -p "$out"
pkg-config --atleast-version=2.42 webkit2gtk-4.1
cc -std=c11 -O2 -Wall -Wextra "$src/html.c" -o "$out/borg-html-gtk" $(pkg-config --cflags --libs webkit2gtk-4.1)
install -m755 "$src/borg-html" "$out/borg-html"
