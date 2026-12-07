# @borg/client

Zero-dependency TypeScript runtime shared by `borg/apps/web-react` and the Expo / React Native
app, so both render the same state from the same reducer.

- `proto.ts`: Borg Protocol v2 codec (`proto/gen/ts`), plus the 16-byte `BorgFrameHeader` from
  `native/borg_crypto`: `ver<<4|flags, lane, kind, 0, payload_len LE16, stream_id LE16, seq LE64`.
  It enforces lanes per kind and caps L3_BULK frames at 4096 B.
- `store.ts`: a pure reducer over daemon frames that drives `BorgStore`, which works with
  `useSyncExternalStore`. It handles snapshot swap, delta seq/gap handling, approvals, the
  outbox and blob reassembly. Memoized selectors share structure, so unchanged parts keep the
  same object identity.
- `client.ts`: `BorgClient`, with every user workflow, an offline outbox keyed by UUIDv7
  `clientCmdId`, and automatic resync.
- `qos.ts`: strict L0 > L1 > L2 > L3 scheduler with credit accounting and queue caps.
- `transport.ts`: three transports: `WebSocketTransport` (web/Bun/Node), `NativeJsiTransport`
  (a JSI TurboModule over `native/borg_client`, using app kind = 128 + protocol kind) and
  `LoopbackTransport` (fault injection for tests).
- `pairing.ts`: synchronous `borg-pair://v2/` codec that matches `native/borg_push` byte for byte.
- `storage.ts`: `MemoryStorage` and `WebLocalStorageAdapter` for the web outbox and session
  cache.
- `web_adapter.ts`: `createExternalStoreBinding` / `bindSelector` for React 18/19 without a
  React dependency.

React Native needs a `crypto.getRandomValues` polyfill (for example
`react-native-get-random-values`).

## Verify

```sh
bun test tests                                   # unit, loopback, Bun.serve WebSocket e2e, native interop
tsc --noEmit -p tsconfig.json                    # any local TypeScript >= 5.x
```

The native pairing interop test compiles `native/borg_push/borg_push.c` with `cc -lcrypto`.
It is skipped when `cc` is missing or when `BORG_SKIP_NATIVE=1` is set.
