# Borg on phones

The latest Android build: <https://github.com/borg-ml/agent/releases/download/android/borg-android.apk>.
`android/publish.sh FILE.apk` replaces it.

The Android and iOS apps are the desktop GUI (`borg/ui`) as a library, with a remote connection
instead of the local socket and a screen to pair (`ui_pair`). `client_host` keeps the pairing,
`client_link` is the transport the TUI and desktop share, and grail-ui has the window layers
(`android/`, `ios/`, `phone/`). `@if target.env != .host` marks what only phones do.

Pair with `borg pair` on the computer: the phone's camera opens the app with the code, or copy the
code and tap **Paste code**. A pairing gives the phone full control of Borg on that computer.

## Android (API 30, Vulkan 1.3)

    export ANDROID_HOME=... JAVA_HOME=... ANDROID_NDK=... GRAIL_HOME=... GRAIL_BIN=... GRAIL_UI_DIR=...
    borg/phone/android/deps.sh ~/borg-deps arm64-v8a
    BORG_ANDROID_DEPS=~/borg-deps HARFBUZZ=~/borg-deps/src/harfbuzz borg/phone/android/build.sh borg.apk

Without `BORG_KEYSTORE` the APK is signed with a debug key made in `borg/build/android`. An update has
to be signed with the key of the installed app.

## iOS (16)

    borg/phone/ios/objects.sh objects ios-aarch64           # any host with Grail
    borg/phone/ios/deps.sh deps iphoneos                    # on a Mac, with Xcode and cmake
    OBJECTS=objects DEPS=deps GRAIL_HOME=... GRAIL_UI_DIR=... borg/phone/ios/build.sh Borg.app iphoneos

For the simulator use `ios-simulator-aarch64` and `iphonesimulator`. A device needs `SIGN_IDENTITY`
and `PROFILE` from an Apple developer account.

## Not there yet

Pasting images, the terminal panel, and notifications while the app is closed.
