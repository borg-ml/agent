# @borg/native-client

React Native / Expo module wrapping `native/borg_client` (Borg Protocol v2 engine), `native/borg_tls`
and `native/borg_push` behind a C++17 JSI host object, `global.__borgNativeClient`, that implements
the shared `BorgNativeBridge` contract of `packages/borg-client-ts`.

| Path | Role |
| --- | --- |
| `cpp/borg_jsi_host.{h,cpp}` | `BorgJsiHost`: engine + one poll() I/O thread (self-pipe wake, non-blocking TCP, TLS 1.3, WebSocket relay with DPoP), engine timers, event fan-out. No React Native dependency. |
| `cpp/borg_jsi_binding.{h,cpp}` | `jsi::HostObject` (`BORG_HAS_RN_JSI`): bridge methods + `configure`, `decodePairingUri`, `openPushWake`, `generateIdentity`; events reach JS via `CallInvoker::invokeAsync`. |
| `cpp/test_borg_jsi_host.cpp`, `cpp/build_host_test.sh` | Linux end-to-end test (mock JSI in `cpp/test/jsi_mock`, mock borgd over TLS 1.3 + PQC, mock WebSocket relay). |
| `ios/` | Podspec, TurboModule (`NWPathMonitor` → `notifyNetworkChange`), Live Activity / Dynamic Island, push-wake notification service extension. |
| `android/` | CMake + JNI, Kotlin TurboModule (`ConnectivityManager` → `notifyNetworkChange`), FCM wake decryptor, status widget. |
| `src/` | Codegen spec and typed `getBorgNativeClient()`. |

Verify on Linux (links `native/dist/lib`, builds -O2 and ASan+UBSan+LSan):

```sh
./cpp/build_host_test.sh test
```

Wire conventions: u64 values cross JSI as base-10 strings, 16-byte ids as 32-char lowercase hex
(absent when all-zero), Cap'n Proto payloads as `ArrayBuffer`. Engine time is a monotonic clock
anchored at unix epoch milliseconds, so `expiresAtMs` and relay DPoP lifetimes are wall-clock values.

The relay leg dials `wss://host[:port]/path` (from the pairing URI or `routes[]`), sends
`Authorization: DPoP <borg_client_relay_token()>` and `Sec-WebSocket-Protocol: borg.v2`, and carries
each engine wire unit in one masked binary frame; inbound fragments, pings and close are handled.
A 401/403 upgrade answer is reported as `BORG_TRANSPORT_AUTH` (AUTH_BLOCKED).

iOS expects prebuilt `ios/Frameworks/{BorgNative,OpenSSL,zstd}.xcframework`; Android expects
`BORG_ANDROID_DEPS/<ABI>/{include,lib}` with OpenSSL >= 3.5, SQLite and zstd.
