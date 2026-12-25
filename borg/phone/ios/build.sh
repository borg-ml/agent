#!/usr/bin/env bash
# Builds Borg.app on a Mac: borg/phone/ios/build.sh OUT.app iphonesimulator|iphoneos
#   OBJECTS        borg_ui.o and borg_client.o for the SDK's target, from objects.sh (any host)
#   GRAIL_HOME     a Grail checkout (its graphics/)
#   GRAIL_UI_DIR   grail-ui with ios/
#   DEPS           the output of deps.sh for the same SDK
#   SIGN_IDENTITY  a codesign identity, with an embedded profile from PROFILE; ad hoc without
set -euo pipefail
app=$1; sdk=$2
here=$(cd "$(dirname "$0")" && pwd); repo=$(cd "$here/../../.." && pwd); borg=$repo/borg; n=$repo/native; ui=$GRAIL_UI_DIR
work=$(mktemp -d); trap 'rm -rf "$work"' EXIT
min=16.0
[[ $sdk == iphoneos ]] && minflag=-miphoneos-version-min=$min || minflag=-mios-simulator-version-min=$min
cc=(xcrun --sdk "$sdk" clang -arch arm64 "$minflag" -O2 -Wall -Wextra)
cp -RL "$GRAIL_HOME/graphics" "$work/graphics"
patch -s -d "$work/graphics" -p1 < "$ui/gpu/grail_graphics_crossplatform.patch"
for src in grail_core grail_reflect grail_wire grail_shader_library grail_vk_common grail_vk_probe \
           grail_vulkan grail_d3d12 grail_graph grail_sdl grail_null grail_null_window; do
    "${cc[@]}" -std=c11 -I"$work/graphics/include" -I"$DEPS/include" -c "$work/graphics/src/$src.c" -o "$work/gfx_$src.o"
done
"${cc[@]}" -std=gnu11 -I"$ui/gpu" -I"$work/graphics/include" -c "$ui/gpu/grail_ui_vk.c" -o "$work/ui_vk.o"
"${cc[@]}" -std=gnu11 -Werror -I"$ui/wayland" -I"$ui/phone" -c "$ui/phone/grail_phone.c" -o "$work/phone.o"
"${cc[@]}" -fobjc-arc -Werror -I"$ui/wayland" -I"$ui/phone" -c "$ui/ios/grail_ios.m" -o "$work/platform.o"
for src in borg_crypto/borg_crypto borg_tls/borg_tls borg_push/borg_push borg_sys/borg_sys_posix borg_sys/borg_libc_darwin \
           borg_media/borg_img borg_media/borg_dict borg_media/borg_cua ../proto/gen/c/borg_proto; do
    "${cc[@]}" -std=c11 -I"$DEPS/include" -I"$n/borg_crypto" -I"$n/borg_tls" -I"$n/borg_push" -I"$n/borg_sys" \
        -I"$n/borg_media" -I"$repo/proto/gen/c" -c "$n/$src.c" -o "$work/$(basename "$src").o"
done
rm -rf "$app"; mkdir -p "$app"
libs=(); for l in ssl crypto zstd png16 jpeg webp sharpyuv gif vterm harfbuzz MoltenVK; do libs+=("$DEPS/lib/lib$l.a"); done
xcrun --sdk "$sdk" clang++ -arch arm64 "$minflag" -Wl,-dead_strip -o "$app/Borg" "$work"/*.o "$OBJECTS/borg_ui.o" "$OBJECTS/borg_client.o" \
    "${libs[@]}" -lsqlite3 -lz -framework UIKit -framework PhotosUI -framework Foundation -framework QuartzCore -framework Metal \
    -framework IOSurface -framework CoreGraphics -framework Security -framework CoreFoundation -framework Speech -framework AVFoundation -framework AVFAudio -framework Network
[[ $sdk == iphoneos ]] && xcrun --sdk "$sdk" strip -x "$app/Borg"
version=$(sed -n 's/^const VERSION: string = "\(.*\)";.*/\1/p' "$borg/ui/borg_ui.grl")
[[ -n $version ]] || { echo "no VERSION in borg_ui.grl" >&2; exit 1; }
platform=iPhoneOS; [[ $sdk == iphoneos ]] || platform=iPhoneSimulator
sed -e "s/@VERSION@/$version/g" -e "s/@PLATFORM@/$platform/g" "$here/Info.plist" > "$app/Info.plist"
cp "$DEPS/cacert.pem" "$here"/fonts/*.ttf "$app/"
cp "$here/icon.png" "$app/AppIcon60x60@2x.png"
if [[ -n ${SIGN_IDENTITY:-} ]]; then
    cp "$PROFILE" "$app/embedded.mobileprovision"
    security cms -D -i "$PROFILE" > "$work/profile.plist"
    /usr/libexec/PlistBuddy -x -c 'Print :Entitlements' "$work/profile.plist" > "$work/entitlements.plist"
    codesign -f -s "$SIGN_IDENTITY" --entitlements "$work/entitlements.plist" "$app"
else
    codesign -f -s - "$app"
fi
