// borg_jsi_host.h - thread-safe C++17 host around native/borg_client for React Native (JSI),
// iOS (ObjC++) and Android (JNI).
//
// BorgJsiHost owns one BorgClient (sans-IO engine + SQLite cache/outbox) and one background
// I/O thread. The thread runs a poll() loop over a self-pipe and the current transport socket:
// non-blocking TCP, borg_tls TLS 1.3 (X25519MLKEM768 preferred) and, for a THIN_RELAY route in
// WebSocket mode, an HTTP/1.1 upgrade carrying "Authorization: DPoP <borg_client_relay_token()>"
// (plus "X-Borg-Pair-Ticket: <borg_client_pair_relay_ticket()>" until first-contact pairing
// completes) followed by RFC 6455 binary framing. Engine timers are driven from
// borg_client_next_deadline_ms(). Every public method only takes the engine mutex for a
// non-blocking engine call and then wakes the thread; no public method performs network I/O.
//
// Engine events are copied (capnp included) and delivered, in order and without any lock held, to
// the EventCallback on the I/O thread. Bindings hop them onto their JS thread.
//
// Clock: engine now_ms is a monotonic clock anchored at unix epoch milliseconds when the host is
// created, so relay DPoP iat/exp and approval expiries are wall-clock meaningful while timers
// never jump backwards.
#pragma once

#include <array>
#include <atomic>
#include <cstddef>
#include <cstdint>
#include <functional>
#include <map>
#include <memory>
#include <mutex>
#include <string>
#include <thread>
#include <vector>

#include "borg_client.h"
#include "borg_push.h"

struct BorgTlsClientCtx;

namespace borg {

using Id16 = std::array<uint8_t, 16>;

// 32-char lowercase hex <-> 16-byte id. parseHexId accepts upper or lower case; "" -> false.
std::string hexId(const uint8_t *id16);
bool parseHexId(const std::string &hex, Id16 &out);
// Base-10 u64 (no sign, no whitespace, no overflow).
bool parseU64(const std::string &s, uint64_t &out);

enum class RelayMode : uint8_t { Tcp = 0, WebSocket = 1 };

struct RouteEndpoint {
    std::string host;       // DNS name or IP literal (no brackets)
    uint16_t port = 0;
    std::string sni;        // TLS server name / verified identity; empty = host
    std::string caFile;     // pinned PEM trust anchors (exclusive); empty = system CA store
    bool tls = true;        // borg_tls TLS 1.3 (min TLS 1.3 enforced)
    RelayMode mode = RelayMode::Tcp;
    std::string wsPath = "/v2/connect";  // WebSocket mode request target
    bool valid() const { return !host.empty() && port != 0; }
};

// Parses "host:port", "[v6]:port" (LAN / Tailscale hints) into ep.host/ep.port.
bool parseHostPort(const std::string &hint, RouteEndpoint &ep);
// Parses a relay URL: wss:// https:// (WebSocket over TLS), ws:// http:// (WebSocket over TCP),
// tls:// (raw stream over TLS), tcp:// (raw stream). Default ports 443 / 80.
bool parseRelayUrl(const std::string &url, RouteEndpoint &ep);

struct HostConfig {
    std::string dbPath;                       // SQLite cache + outbox (":memory:" allowed)
    std::vector<uint8_t> identityPrivate;     // borg_identity_serialize_private()
    std::vector<uint8_t> serverIdentityPublic; // empty = first-contact pairing (hostId + rootPubkeySha256)
    std::vector<uint8_t> hostId;              // 16 bytes from the pairing QR
    std::vector<uint8_t> rootPubkeySha256;    // 32 bytes from the pairing QR
    std::vector<uint8_t> rootPublic;          // optional; pinned by the pairing root hash
    std::vector<uint8_t> serverCertSig;       // optional
    std::vector<uint8_t> psk;                 // 32 bytes
    std::vector<uint8_t> relayHostId;         // 16 bytes or empty (THIN_RELAY unavailable)
    std::string clientVersion;
    std::string deviceName;
    std::string caFile;                       // default trust anchors for routes without their own
    uint16_t platform = 0;
    uint16_t suite = 0;
    uint32_t connectTimeoutMs = 0;
    uint32_t backoffBaseMs = 0;
    uint32_t backoffMaxMs = 0;
    uint32_t dpopTtlMs = 0;
    uint32_t renderCaps = 0;
    uint64_t jitterSeed = 0;
    std::array<RouteEndpoint, BORG_ROUTE_COUNT> routes{};
    std::array<bool, BORG_ROUTE_COUNT> routeEnabled{};
};

// Decoded borg-pair://v2/ payload (borg_pair_decode_uri). psk is secret.
struct PairingInfo {
    uint16_t version = 0;
    uint16_t suite = 0;
    Id16 hostId{};
    std::array<uint8_t, 32> rootPubkeySha256{};
    std::array<uint8_t, 32> psk{};
    uint64_t expiresMs = 0;
    std::string relayUrl, lanHint, tailscaleHint, hostLabel;
    ~PairingInfo();
};

// BORG_PUSH_OK or a BORG_PUSH_ERR_* code (ERR_AUTH = integrity tag mismatch).
int decodePairingUri(const std::string &uri, PairingInfo &out);
// Fills psk, hostId, rootPubkeySha256, relayHostId, suite and the direct_lan / tailscale /
// thin_relay endpoints (enabled) from a pairing payload. When cfg.rootPublic is set its SHA-256 must equal the pinned
// rootPubkeySha256 (BORG_PUSH_ERR_AUTH otherwise). BORG_PUSH_ERR_FORMAT for unusable hints.
int applyPairing(const PairingInfo &info, HostConfig &cfg);

// borg_push_open_wake. blob is the 88-byte envelope; openPushWakeB64 takes its 118-char base64url.
int openPushWake(const uint8_t psk[32], const uint8_t deviceId[16], const uint8_t *blob, size_t len,
                 BorgPushWakePayload &out);
int openPushWakeB64(const uint8_t psk[32], const uint8_t deviceId[16], const std::string &b64,
                    BorgPushWakePayload &out);

// One engine event, owning a copy of its Cap'n Proto message (ev.capnp is left NULL).
struct NativeEvent {
    BorgClientEvent ev{};
    std::vector<uint8_t> capnp;
};

struct CachedSession {
    Id16 sessionId{};
    std::vector<uint8_t> summary;  // empty before the first SessionSummary
    bool hasSummary = false;
    uint64_t updatedAtMs = 0;
    uint64_t lastAppliedSeq = 0;
    uint32_t syncState = 0;
    bool subscribed = false;
    uint32_t turnState = 0;
    uint32_t unread = 0;
    uint32_t pendingApprovals = 0;
    bool archived = false;
};

struct CachedBlock {
    uint64_t blockId = 0;
    uint64_t seq = 0;
    std::vector<uint8_t> block;
};

struct CachedBlocks {
    uint64_t lastAppliedSeq = 0;
    std::vector<CachedBlock> blocks;
};

struct HostStats {
    std::array<uint64_t, 4> framesTx{}, framesRx{}, bytesQueued{};
    uint64_t deltasApplied = 0, snapshotsApplied = 0, resyncs = 0, srttMs = 0;
    uint32_t outboxCount = 0;
};

class BorgJsiHost {
  public:
    using EventCallback = std::function<void(const NativeEvent &)>;

    // Opens the engine (cache, outbox, resume token) and starts the I/O thread. Returns a
    // BORG_CLIENT_* code; secrets in cfg are copied into the engine and not retained here.
    static int create(const HostConfig &cfg, std::unique_ptr<BorgJsiHost> &out);
    ~BorgJsiHost();
    BorgJsiHost(const BorgJsiHost &) = delete;
    BorgJsiHost &operator=(const BorgJsiHost &) = delete;

    // BorgNativeBridge. Every method returns a BORG_CLIENT_* status and never blocks on I/O.
    int start();
    int stop();
    int notifyNetworkChange();
    int setRoute(uint32_t route, bool enabled);
    int enqueueCommand(uint32_t kind, const uint8_t *clientCmdId /* 16 or NULL */, const uint8_t *capnp,
                       size_t len);
    int subscribe(const uint8_t sessionId[16], bool wantSnapshot, uint64_t fromSeq);
    int unsubscribe(const uint8_t sessionId[16]);
    int requestSnapshot(const uint8_t sessionId[16], uint64_t fromSeq);
    int cachedSessions(std::vector<CachedSession> &out);
    int cachedBlocks(const uint8_t sessionId[16], CachedBlocks &out);
    int stats(HostStats &out);
    // Replaces the listener (nullptr clears it). Safe from any thread, including the callback.
    void setListener(EventCallback cb);

    // Endpoint for a route (taken on the next dial of that route).
    int setRouteEndpoint(uint32_t route, const RouteEndpoint &ep);
    uint32_t linkState();
    uint32_t route();
    // Engine clock (see header comment).
    uint64_t nowMs() const;

  private:
    struct Conn;
    struct Resolve;
    BorgJsiHost() = default;

    void run();
    void wake();
    void openConn(uint64_t gen, uint32_t route, const RouteEndpoint &ep, std::string token, std::string pairTicket);
    void closeConn();
    bool stepConn(uint64_t now);  // returns true on progress
    void failConn(uint32_t error);
    bool startConnect();
    bool beginSession();
    void queueWsFrame(uint8_t opcode, const uint8_t *p, size_t n);
    bool parseWs(std::vector<uint8_t> &rx);
    bool parseUpgrade();
    bool flushOut();
    bool readSome(std::vector<uint8_t> &rx, bool &eof);
    BorgTlsClientCtx *tlsCtx(const std::string &caFile, bool http);
    void reapResolvers(bool all);

    std::mutex mu_;  // guards client_, endpoints_, quit_
    BorgClient *client_ = nullptr;
    std::array<RouteEndpoint, BORG_ROUTE_COUNT> endpoints_{};
    bool quit_ = false;

    std::mutex cbMu_;
    std::shared_ptr<EventCallback> cb_;

    int wakeR_ = -1, wakeW_ = -1;
    std::thread thread_;
    int64_t epochBaseMs_ = 0;
    int64_t steadyBaseMs_ = 0;

    // I/O-thread-only state.
    std::unique_ptr<Conn> conn_;
    std::map<std::string, BorgTlsClientCtx *> ctxs_;
    std::vector<std::pair<std::shared_ptr<Resolve>, std::thread>> resolvers_;
};

}  // namespace borg
