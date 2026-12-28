# Borg on phones

The latest signed Android ARM64 build:
<https://github.com/borg-ml/agent/releases/download/android/borg-android.apk>
(matching checksum: `borg-android.apk.sha256` on the [`android` release page](https://github.com/borg-ml/agent/releases/tag/android)).
`borg/phone/android/publish.sh FILE.apk` updates both assets.

## Architecture

The Android and iOS apps compile the desktop Liquid Glass GUI (`borg/ui`) as a
native library (`libborg_ui.a` + `libborg_client.a`), paired with `grail-ui`'s
native platform layers (`android/`, `ios/`, `phone/` in `graillang/grail-ui`).
`@if target.env != .host` isolates mobile-only hooks.

- **Pairing & multi-host:** Run `borg pair` (or `borg up`) on the host computer
  and scan the QR code or tap **Paste code**. Pair each computer you want to use.
  Sessions lists them together, with the computer beside each chat. Tap a row to
  open it on its own host. **New session** starts a draft immediately when a folder
  is known. Tap **Run on** to change computer or folder before sending. The host
  keeps working after you leave. Android Back returns to Sessions without stopping it.
  **Connection Details** still shows route latency, transport status and the Link Log.
  Each host has a separate cache under `hosts/<host_id>/`.
- **Before leaving Wi-Fi:** Connect both devices to the same tailnet and check
  `borg remote status` on the computer for its Tailscale address. Open Borg on
  the phone while still on Wi-Fi. On connection, a previously LAN-only pairing
  can learn the computer’s current Tailscale route without a new code. Tap the
  host name under Sessions and look in **Connection → Routes**. A saved route
  is not proof the VPN is running. Leave Tailscale connected on the phone,
  switch off Wi-Fi and check **Active** for Tailscale. If it stays offline,
  check mobile data and background access for Tailscale and Borg, then tap
  **Retry now**. A private LAN address alone won’t work on mobile data.
- **Secrets & push:** Device keys and PSKs are stored in hardware-backed storage
  (Android Keystore AES-256-GCM / iOS Keychain `AfterFirstUnlockThisDeviceOnly`,
  excluded from iCloud backups). Push tokens (FCM / APNs) register automatically
  with `borgd` for high-priority approval and completion alerts.
- **Reconnect & sync:** Direct routes (Tailscale/LAN) race to TLS completion
  alongside relay failover with last-good route memory, 0 ms immediate redial on
  online drops, OS network-change hooks (`NetworkCallback` / `NWPathMonitor`),
  SQLite WAL outbox + session cache, 200-block paged transcripts, and
  hash-verified on-disk image blob caching.
- **Touch UI:** 120 Hz frame pacing, 1:1 touch tracking with native fling &
  overscroll physics, 3-line live session rows, clickable web links (tapping
  `file://` links copies the path), multi-image attachment queue, and
  pinch-to-zoom / double-tap / swipe image inspection.

## Android (API 30+, Vulkan 1.3)

```sh
export ANDROID_HOME=... JAVA_HOME=... ANDROID_NDK=... GRAIL_HOME=... GRAIL_BIN=... GRAIL_UI_DIR=...
borg/phone/android/deps.sh ~/borg-deps arm64-v8a
BORG_ANDROID_DEPS=~/borg-deps HARFBUZZ=~/borg-deps/src/harfbuzz borg/phone/android/build.sh borg.apk arm64-v8a
# Or build a Google Play Store App Bundle (.aab, requires bundletool on PATH or BUNDLETOOL=...):
BORG_ANDROID_DEPS=~/borg-deps HARFBUZZ=~/borg-deps/src/harfbuzz borg/phone/android/build.sh borg.aab arm64-v8a
```

`build.sh` defaults to `~/.local/share/borg-android/app-key.jks` when present
(override with `BORG_KEYSTORE`), otherwise creates a debug key in
`borg/build/android`. Android only accepts in-place updates signed with the same
key as the installed app.

## iOS (iOS 16+, Metal / MoltenVK)

```sh
borg/phone/ios/objects.sh objects ios-aarch64           # any host with Grail + llvm-objcopy
borg/phone/ios/deps.sh deps iphoneos                    # on a Mac, with Xcode and cmake
OBJECTS=objects DEPS=deps GRAIL_HOME=... GRAIL_UI_DIR=... borg/phone/ios/build.sh Borg.app iphoneos
```

For the simulator use `ios-simulator-aarch64` and `iphonesimulator`. Device
builds require `SIGN_IDENTITY` and `PROFILE` from an Apple Developer account.

## Known limitations

- Clipboard image paste from the OS keyboard and the embedded terminal panel are
  desktop-only for now.
- Closed-app push delivery requires a configured `[remote] push_url` relay on
  the host `borgd`.
