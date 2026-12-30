#!/usr/bin/env bash
# Builds the Borg phone app (APK or Play Store AAB): borg/phone/android/build.sh OUT.apk|OUT.aab [arm64-v8a|x86_64 ...]
#   ANDROID_HOME, JAVA_HOME, ANDROID_NDK   SDK (platform 35, build-tools 35.0.0), JDK 17, NDK r27
#   GRAIL_HOME, GRAIL_BIN                  a Grail with the android-* targets
#   GRAIL_UI_DIR                           grail-ui with android/
#   HARFBUZZ                               an unpacked HarfBuzz 15.2 source release
#   BORG_ANDROID_DEPS                      <abi>/{include,lib} from borg/phone/android/deps.sh
#   BORG_KEYSTORE, BORG_KEYSTORE_PASS      the release key; a debug key is made without them
set -euo pipefail
out=$(realpath -m "$1"); shift
abis=("$@"); [[ ${#abis[@]} -gt 0 ]] || abis=(arm64-v8a)
here=$(cd "$(dirname "$0")" && pwd); repo=$(cd "$here/../../.." && pwd); borg=$repo/borg; n=$repo/native
[[ -n ${GRAIL_BIN:-} && -n ${GRAIL_HOME:-} ]] || . "$borg/tools/grail-toolchain.sh"
: "${ANDROID_HOME:=$HOME/Android/Sdk}"
: "${JAVA_HOME:=$HOME/Android/jdk}"
: "${ANDROID_NDK:=$({ ls -d "$HOME/Android/ndk/"* "$ANDROID_HOME/ndk/"* 2>/dev/null || true; } | sort -V | tail -n1)}"
: "${BORG_ANDROID_DEPS:=$HOME/Android/borg-deps}"
: "${HARFBUZZ:=$({ ls -d "$HOME/Android/dl/harfbuzz-"* "$BORG_ANDROID_DEPS/src/harfbuzz" 2>/dev/null || true; } | sort -V | tail -n1)}"
if [[ -z ${GRAIL_UI_DIR:-} ]]; then [[ -d $repo/../grail-ui ]] && GRAIL_UI_DIR=$repo/../grail-ui || GRAIL_UI_DIR=$HOME/grail-ui; fi
export PATH="$JAVA_HOME/bin:$PATH"
ui=$GRAIL_UI_DIR; work=$borg/build/android; stage=$work/stage
bin=$ANDROID_NDK/toolchains/llvm/prebuilt/linux-x86_64/bin
glue=$ANDROID_NDK/sources/android/native_app_glue
tools=$ANDROID_HOME/build-tools/35.0.0; jar=$ANDROID_HOME/platforms/android-35/android.jar
version=$(sed -n 's/^const VERSION: string = "\(.*\)";.*/\1/p' "$borg/ui/borg_ui.grl")
[[ -n $version ]] || { echo "no VERSION in borg_ui.grl" >&2; exit 1; }
IFS=. read -r major minor patch <<<"$version"
rm -rf "$stage" "$work/graphics" "$work/classes"; mkdir -p "$stage/lib" "$work/classes" "$work/res"
cp -RL "$GRAIL_HOME/graphics" "$work/graphics"
patch -s -d "$work/graphics" -p1 < "$ui/gpu/grail_graphics_crossplatform.patch"
cp "$ui"/android/java/ml/grail/ui/*.java "$work/classes/"
[[ $(git hash-object "$work/classes/GrailActivity.java") == 6077780689640bb813f820a9d1f0d9f304cd4de1 ]] || {
    echo "grail-ui GrailActivity.java changed; review $here/dictate.patch" >&2; exit 1;
}
patch -s -F 0 "$work/classes/GrailActivity.java" < "$here/dictate.patch"
roots=()
for d in ui src/client src/core src/ffi src/net src/tui; do roots+=(--module-root "$borg/$d"); done
for d in src access/src text/src; do roots+=(--module-root "$ui/$d"); done

for abi in "${abis[@]}"; do
    case $abi in
        arm64-v8a) arch=aarch64 ;;
        x86_64) arch=x86_64 ;;
        *) echo "unsupported ABI $abi" >&2; exit 2 ;;
    esac
    deps=$BORG_ANDROID_DEPS/$abi
    obj=$work/$abi; mkdir -p "$obj" "$stage/lib/$abi"
    cc=("$bin/$arch-linux-android30-clang" -O2 -fPIC -fvisibility=hidden -Wall -Wextra)
    cxx=("$bin/$arch-linux-android30-clang++" -std=c++17 -O2 -fPIC -fno-exceptions -fno-rtti -fvisibility=hidden "-I$HARFBUZZ/src")
    if [[ ! -f $obj/hb.done ]]; then
        "${cxx[@]}" -c "$HARFBUZZ/src/harfbuzz.cc" -o "$obj/hb.o"
        for part in draw image paint; do "${cxx[@]}" -c "$HARFBUZZ/src/hb-raster-$part.cc" -o "$obj/hb-raster-$part.o"; done
        touch "$obj/hb.done"
    fi
    for src in grail_core grail_reflect grail_wire grail_shader_library grail_vk_common grail_vk_probe \
               grail_vulkan grail_d3d12 grail_graph grail_sdl grail_null grail_null_window; do
        "${cc[@]}" -std=c11 -I"$work/graphics/include" -c "$work/graphics/src/$src.c" -o "$obj/gfx_$src.o"
    done
    "${cc[@]}" -std=gnu11 -I"$ui/gpu" -I"$work/graphics/include" -c "$ui/gpu/grail_ui_vk.c" -o "$obj/ui_vk.o"
    "${cc[@]}" -std=gnu11 -Werror -I"$ui/wayland" -I"$ui/phone" -I"$glue" -c "$ui/android/grail_android.c" -o "$obj/platform.o"
    "${cc[@]}" -std=gnu11 -Werror -I"$ui/wayland" -I"$ui/phone" -I"$glue" -c "$ui/phone/grail_phone.c" -o "$obj/phone.o"
    "${cc[@]}" -std=gnu11 -Werror -c "$here/../dictate.c" -o "$obj/dictate.o"
    "${cc[@]}" -w -I"$glue" -c "$glue/android_native_app_glue.c" -o "$obj/glue.o"
    for src in borg_crypto/borg_crypto borg_tls/borg_tls borg_push/borg_push borg_sys/borg_sys_posix \
               borg_media/borg_img borg_media/borg_dict borg_media/borg_cua ../proto/gen/c/borg_proto; do
        "${cc[@]}" -std=c11 -D_GNU_SOURCE -I"$deps/include" -I"$n/borg_crypto" -I"$n/borg_tls" -I"$n/borg_push" -I"$n/borg_sys" \
            -I"$n/borg_media" -I"$repo/proto/gen/c" -c "$n/$src.c" -o "$obj/$(basename "$src").o"
    done
    "$GRAIL_BIN" build --staticlib --release --target "android-$arch" --module-root "$borg/src/client" --module-root "$borg/src/core" \
        --module-root "$borg/src/ffi" -o "$obj/libborg_client.a" "$borg/src/client/borg_client.grl"
    "$GRAIL_BIN" build --staticlib --release --target "android-$arch" "${roots[@]}" -o "$obj/libborg_ui.a" "$borg/ui/borg_ui.grl"
    "$bin/$arch-linux-android30-clang++" -shared -static-libstdc++ -Wl,--no-undefined -Wl,-z,max-page-size=16384 -Wl,--gc-sections \
        -Wl,-soname,libborgapp.so -u ANativeActivity_onCreate -Wl,--export-dynamic-symbol=ANativeActivity_onCreate -Wl,--export-dynamic-symbol=Java_* \
        "$obj"/*.o "$obj/libborg_ui.a" "$obj/libborg_client.a" \
        "$deps"/lib/lib{ssl,crypto,sqlite3,zstd,png,jpeg,webp,sharpyuv,gif,vterm}.a -landroid -llog -lz -ldl -lm \
        -o "$stage/lib/$abi/libborgapp.so"
    "$bin/llvm-strip" "$stage/lib/$abi/libborgapp.so"
done

mkdir -p "$work/res/mipmap-xxxhdpi" "$work/res/mipmap-anydpi-v26" "$work/res/values" "$work/res/xml"
cp "$here/icon.png" "$work/res/mipmap-xxxhdpi/icon.png"
cp "$here/icon_fg.png" "$work/res/mipmap-xxxhdpi/icon_fg.png"
cat > "$work/res/values/colors.xml" <<'XML'
<?xml version="1.0" encoding="utf-8"?>
<resources>
    <color name="ic_launcher_background">#FF6A00</color>
    <color name="borg_bg">#120F10</color>
</resources>
XML
cat > "$work/res/values/styles.xml" <<'XML'
<?xml version="1.0" encoding="utf-8"?>
<resources>
    <style name="Theme.Borg" parent="@android:style/Theme.DeviceDefault.NoActionBar">
        <item name="android:windowBackground">@color/borg_bg</item>
        <item name="android:statusBarColor">@color/borg_bg</item>
        <item name="android:navigationBarColor">@color/borg_bg</item>
        <item name="android:windowLightStatusBar">false</item>
        <item name="android:windowLightNavigationBar">false</item>
    </style>
</resources>
XML
cat > "$work/res/xml/backup_rules.xml" <<'XML'
<?xml version="1.0" encoding="utf-8"?>
<full-backup-content>
    <exclude domain="root" path="." />
    <exclude domain="file" path="." />
    <exclude domain="database" path="." />
    <exclude domain="sharedpref" path="." />
</full-backup-content>
XML
cat > "$work/res/xml/data_extraction_rules.xml" <<'XML'
<?xml version="1.0" encoding="utf-8"?>
<data-extraction-rules>
    <cloud-backup>
        <exclude domain="root" path="." />
        <exclude domain="file" path="." />
        <exclude domain="database" path="." />
        <exclude domain="sharedpref" path="." />
    </cloud-backup>
    <device-transfer>
        <exclude domain="root" path="." />
        <exclude domain="file" path="." />
        <exclude domain="database" path="." />
        <exclude domain="sharedpref" path="." />
    </device-transfer>
</data-extraction-rules>
XML
cat > "$work/res/mipmap-anydpi-v26/icon.xml" <<'XML'
<?xml version="1.0" encoding="utf-8"?>
<adaptive-icon xmlns:android="http://schemas.android.com/apk/res/android">
    <background android:drawable="@color/ic_launcher_background"/>
    <foreground android:drawable="@mipmap/icon_fg"/>
</adaptive-icon>
XML
"$tools/aapt2" compile --dir "$work/res" -o "$work/res.zip"
"$JAVA_HOME/bin/javac" --release 11 -cp "$jar" -d "$work/classes" "$work/classes"/*.java
"$tools/d8" --release --lib "$jar" --min-api 30 --output "$stage" "$work"/classes/ml/grail/ui/*.class
ver_code=$((10#$major * 1000000 + 10#$minor * 1000 + 10#$patch))
own=$HOME/.local/share/borg-android/app-key.jks # the published app's, where there is one
[[ -n ${BORG_KEYSTORE:-} || ! -f $own ]] || BORG_KEYSTORE=$own
key=${BORG_KEYSTORE:-$work/debug.jks}; pass=${BORG_KEYSTORE_PASS:-android}; alias=${BORG_KEY_ALIAS:-borg}
if [[ -z ${BORG_KEYSTORE:-} && ! -f $key ]]; then
    "$JAVA_HOME/bin/keytool" -genkeypair -keystore "$key" -storepass "$pass" -alias "$alias" -keyalg RSA -dname CN=borg-debug -validity 10000 2>/dev/null
fi
if [[ "$out" == *.aab ]]; then
    "$tools/aapt2" link --proto-format -o "$work/proto.apk" -I "$jar" --manifest "$here/AndroidManifest.xml" \
        --version-name "$version" --version-code "$ver_code" "$work/res.zip"
    rm -rf "$work/base" "$work/base.zip"
    mkdir -p "$work/base/manifest" "$work/base/dex"
    (cd "$work/base" && unzip -q "$work/proto.apk" && mv AndroidManifest.xml manifest/AndroidManifest.xml)
    cp "$stage/classes.dex" "$work/base/dex/classes.dex"
    cp -r "$stage/lib" "$work/base/lib"
    (cd "$work/base" && zip -qr "$work/base.zip" manifest dex lib res resources.pb)
    rm -f "$out"
    if [[ -n ${BUNDLETOOL:-} ]]; then
        if [[ "$BUNDLETOOL" == *.jar ]]; then
            "$JAVA_HOME/bin/java" -jar "$BUNDLETOOL" build-bundle --modules="$work/base.zip" --output="$out"
        else
            "$BUNDLETOOL" build-bundle --modules="$work/base.zip" --output="$out"
        fi
    elif command -v bundletool >/dev/null 2>&1; then
        bundletool build-bundle --modules="$work/base.zip" --output="$out"
    elif [[ -f "$HOME/Android/bundletool.jar" ]]; then
        "$JAVA_HOME/bin/java" -jar "$HOME/Android/bundletool.jar" build-bundle --modules="$work/base.zip" --output="$out"
    else
        echo "error: bundletool not found (set BUNDLETOOL=/path/to/bundletool.jar or install bundletool on PATH)" >&2
        exit 1
    fi
    "$JAVA_HOME/bin/jarsigner" -sigalg SHA256withRSA -digestalg SHA-256 -keystore "$key" -storepass "$pass" "$out" "$alias"
else
    "$tools/aapt2" link -o "$work/unaligned.apk" -I "$jar" --manifest "$here/AndroidManifest.xml" \
        --version-name "$version" --version-code "$ver_code" "$work/res.zip"
    (cd "$stage" && zip -qr "$work/unaligned.apk" classes.dex lib)
    "$tools/zipalign" -f -P 16 4 "$work/unaligned.apk" "$out"
    BORG_PASS=$pass "$tools/apksigner" sign --ks "$key" --ks-pass env:BORG_PASS "$out"
fi
