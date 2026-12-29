# @borg/client

Pure-TypeScript Borg Remote v2 client SDK (`@borg/client`) for web, Bun, and Node
(the phone app itself is now native Grail in [`borg/phone/`](../../borg/phone/README.md)). Its only dependencies are the audited pure-TS
`@noble/*` crypto libraries and `fzstd`, so it runs under a strict production CSP (no
`'wasm-unsafe-eval'`, no eval, no native bindings) as well as in Bun and Node.

- `proto.ts`: Borg Protocol v2 codec (`proto/gen/ts`), plus the 16-byte `BorgFrameHeader` from
  `native/borg_crypto`: `ver<<4|flags, lane, kind, 0, payload_len LE16, stream_id LE16, seq LE64`.
  It enforces lanes per kind and caps L3_BULK frames at 4096 B.
- `store.ts`: a pure reducer over daemon frames that drives `BorgStore`, which works with
  `useSyncExternalStore`. It handles snapshot swap, delta seq/gap handling, approvals, the
  outbox and blob reassembly. Memoized selectors share structure, so unchanged parts keep the
  same object identity.
- `api.ts`: `BorgClientApi`, the one surface UIs and `web_adapter.ts` bindings use, and
  `BorgClientBase`, which encodes every command for both clients below.
- `client.ts`: `BorgClient` (web) over a `BorgTransport`, with an offline outbox keyed by UUIDv7
  `clientCmdId` and automatic resync.
- `native_client.ts`: `NativeBorgClient` adapter over the `BorgNativeBridge` interface,
  which is 1-to-1 with `native/borg_client/borg_client.h` (verified against `libborg_client.so` via `bun:ffi`). The C11 engine owns the PQC channel,
  Hello/Welcome, lanes, the durable outbox, the sync FSM and the SQLite WAL cache. The client
  hydrates `BorgStore` from that cache synchronously, folds `BorgClientEvent`s into the store and
  passes commands to `enqueueCommand`.
- `qos.ts`: strict L0 > L1 > L2 > L3 scheduler with credit accounting and queue caps.
- `pqc_tunnel.ts`: a byte-for-byte port of `native/borg_crypto`'s Remote v2 tunnel:
  - Ed25519 + ML-DSA-65 device identities (`BGIS`/`BGIP` encodings).
  - The SLH-DSA-SHAKE-128f root certificate check.
  - The 1-RTT `ClientHello` -> `ServerHello` -> `ClientFinish` handshake (X25519MLKEM768 KEM,
    HKDF-SHA256 key schedule, PSK confirmations). It covers both QR pairing
    (`flags = BORG_HS_FLAG_PAIRING`) and Day-2 (`flags = 0`), client and server sides.
  - ChaCha20-Poly1305 frames with sequence numbers, key-update epochs and zstd payloads.
  - `borg-v2-dpop` tokens and the relay pairing ticket.
- `transport.ts`: `WebSocketTransport` (web/Bun/Node) and `LoopbackTransport` (fault injection
  for tests). With `tunnel` (for example `tunnelFromPairingUri(uri)`), `WebSocketTransport`
  speaks the real borgd wire through borg-relay's `/ws/client/<host_id_hex>`:
  - **Admission:** the first contact is admitted with the pairing ticket. Once paired (persist
    what `onPaired` reports), each dial mints a fresh DPoP and the client sends a `TokenRefresh`
    before it expires.
  - **Credential transport:** Bun and Node send credentials as headers
    (`Authorization: DPoP`, `X-Borg-Pair-Ticket`, subprotocol `borg.v2`). Browsers send them as
    subprotocols (`borg-v2`, `borg-dpop.<token>`, `borg-ticket.<hex>`).
  - **Direct connections:** borgd's direct listener is raw TLS rather than WebSocket, so browsers
    reach borgd only through the relay.
- `pairing.ts`: synchronous `borg-pair://v2/` codec that matches `native/borg_push` byte for byte.
- `storage.ts`: `MemoryStorage`, `WebLocalStorageAdapter` and `IndexedDbStorageAdapter` for the
  web outbox and session cache. The IndexedDB adapter also stores per-session render blocks,
  drafts and paired-host records (device identity, PSK and certified host for Day-2).
  `createWebStorage()` picks IndexedDB first, then localStorage, then memory.
- `web_adapter.ts`: `createExternalStoreBinding` / `bindSelector` for React 18/19 without a
  React dependency.

## Shared session page

With the package dependencies available, `bun run build:guest` produces static
files in `dist/join/`. Publish **only that directory**, including the JS chunks,
at `/join/` on the same HTTPS authority as the WSS relay. For example, alongside
the existing WebSocket routes in a Caddy site (with `dist/join/` copied to
`/srv/borg/dist/join/`):

```caddyfile
handle /join/* {
    root * /srv/borg/dist
    header {
        Cache-Control "no-store"
        Content-Security-Policy "frame-ancestors 'none'"
        Referrer-Policy "no-referrer"
        X-Content-Type-Options "nosniff"
        Cross-Origin-Opener-Policy "same-origin"
    }
    encode gzip
    file_server
}
```

The page supplies the remaining CSP directives. Use a trusted, dedicated origin:
whoever serves its JavaScript could read invitations and messages. Don’t redirect
`/join/`, inject analytics, or log request headers (especially
`Sec-WebSocket-Protocol`, which carries relay admission credentials).

Give each guest a separate host-generated link. The fragment is a secret, not a
URL query. The page removes it before loading the tunnel, then uses a fresh
identity and an in-memory SDK client for that invitation. Keep the tab open:
reconnects reuse the paired keys and pending prompt ID until expiry. Leaving or
reloading discards them. There’s no browser transcript cache or relay-side room
store. The host must enforce scope, expiry, revocation and prompt attribution;
neither the display name nor the fragment’s `mode` grants permission.

## Verify

```sh
bun install
bun test tests                                   # unit, loopback, WebSocket, native interop, live borgd + relay
./node_modules/.bin/tsc --noEmit -p tsconfig.json
```

- `tests/pqc_tunnel.test.ts` cross-checks `pqc_tunnel.ts` against `libborg_crypto.so` through
  `bun:ffi`. It loads `native/borg_crypto/build/` or `native/dist/lib/`, falling back to
  `libborg_client.so`. It covers:
  - Identities.
  - The root certificate.
  - The relay ticket.
  - DPoP both ways.
  - TS client with C server and C client with TS server, for both handshake flags.
  - AEAD with rekey and zstd.
- `tests/live_borgd_relay.test.ts` spawns `borg/build/borg-relay`, `borg/build/borgd` and
  `tools/mock_providers/server.py`. It pairs a `BorgClient` from `borgd pair --json`, creates a
  session and streams a reply. It then reconnects on Day-2 (`flags = 0` + DPoP) from persisted
  credentials and replays a prompt queued offline. `BORG_SKIP_LIVE=1` skips it.

The native pairing interop test compiles `native/borg_push/borg_push.c` with `cc -lcrypto`.
`tests/native_bridge.test.ts` loads `native/dist/lib/libborg_client.so` (built by
`./native/build_all.sh dist`) through `bun:ffi`. It converts events exactly as the JSI module
does and runs `NativeBorgClient` against a real `BorgClient*` and an in-process borgd that does
the real PQC handshake and AEAD frames. It covers cold start from the SQLite cache, snapshots,
deltas, confirmation token echo, `CommandAck`, the durable outbox, resume and resync. Both
native tests are skipped when their toolchain or library is missing, or when
`BORG_SKIP_NATIVE=1` is set.
