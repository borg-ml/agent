// borg_jsi_host.cpp - see borg_jsi_host.h.
#include "borg_jsi_host.h"

#include <arpa/inet.h>
#include <fcntl.h>
#include <netdb.h>
#include <netinet/in.h>
#include <netinet/tcp.h>
#include <poll.h>
#include <sys/socket.h>
#include <unistd.h>

#include <openssl/crypto.h>
#include <openssl/evp.h>

#include <algorithm>
#include <cerrno>
#include <chrono>
#include <climits>
#include <cstring>

#include "borg_crypto.h"
#include "borg_tls.h"

#ifndef MSG_NOSIGNAL
#define MSG_NOSIGNAL 0
#endif

namespace borg {

namespace {

constexpr size_t kOutBacklog = 64 * 1024;       // stop pulling engine units beyond this
constexpr size_t kMaxHttpHeader = 16 * 1024;
constexpr uint64_t kMaxWsPayload = 1u << 24;
constexpr size_t kReadBudget = 256 * 1024;      // bytes read per loop iteration
constexpr const char *kWsGuid = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
constexpr const char *kWsProtocol = "borg.v2";

int64_t steadyMs() {
    return std::chrono::duration_cast<std::chrono::milliseconds>(std::chrono::steady_clock::now().time_since_epoch())
        .count();
}

int64_t epochMs() {
    return std::chrono::duration_cast<std::chrono::milliseconds>(std::chrono::system_clock::now().time_since_epoch())
        .count();
}

bool setNonBlockCloexec(int fd) {
    int fl = fcntl(fd, F_GETFL);
    if (fl < 0 || fcntl(fd, F_SETFL, fl | O_NONBLOCK) < 0) return false;
    int fdfl = fcntl(fd, F_GETFD);
    return fdfl >= 0 && fcntl(fd, F_SETFD, fdfl | FD_CLOEXEC) == 0;
}

std::string lower(std::string s) {
    for (auto &ch : s) ch = (char)std::tolower((unsigned char)ch);
    return s;
}

std::string trim(const std::string &s) {
    size_t a = s.find_first_not_of(" \t"), b = s.find_last_not_of(" \t");
    return a == std::string::npos ? std::string() : s.substr(a, b - a + 1);
}

std::string base64(const uint8_t *p, size_t n) {
    std::string out(4 * ((n + 2) / 3) + 1, '\0');
    int len = EVP_EncodeBlock(reinterpret_cast<unsigned char *>(&out[0]), p, (int)n);
    out.resize(len > 0 ? (size_t)len : 0);
    return out;
}

bool parsePort(const std::string &s, uint16_t &port) {
    uint64_t v = 0;
    if (!parseU64(s, v) || v == 0 || v > 65535) return false;
    port = (uint16_t)v;
    return true;
}

// "host", "host:port", "[v6]", "[v6]:port"; port optional only when defPort != 0.
bool splitAuthority(const std::string &a, uint16_t defPort, std::string &host, uint16_t &port) {
    std::string h, p;
    if (!a.empty() && a[0] == '[') {
        size_t close = a.find(']');
        if (close == std::string::npos || close < 2) return false;
        h = a.substr(1, close - 1);
        if (close + 1 < a.size()) {
            if (a[close + 1] != ':') return false;
            p = a.substr(close + 2);
        }
    } else {
        size_t colon = a.rfind(':');
        if (colon != std::string::npos) {
            if (a.find(':') != colon) return false;  // bare IPv6 needs brackets
            h = a.substr(0, colon);
            p = a.substr(colon + 1);
        } else {
            h = a;
        }
    }
    if (h.empty()) return false;
    for (char ch : h)
        if (!(std::isalnum((unsigned char)ch) || ch == '.' || ch == '-' || ch == ':' || ch == '_' || ch == '%'))
            return false;
    if (p.empty()) {
        if (!defPort) return false;
        port = defPort;
    } else if (!parsePort(p, port)) {
        return false;
    }
    host = h;
    return true;
}

}  // namespace

// ------------------------------------------------------------------------- helpers

std::string hexId(const uint8_t *id) {
    static const char *d = "0123456789abcdef";
    std::string s(32, '0');
    for (int i = 0; i < 16; i++) {
        s[2 * i] = d[id[i] >> 4];
        s[2 * i + 1] = d[id[i] & 15];
    }
    return s;
}

bool parseHexId(const std::string &hex, Id16 &out) {
    if (hex.size() != 32) return false;
    for (size_t i = 0; i < 32; i++) {
        char ch = hex[i];
        int v = ch >= '0' && ch <= '9' ? ch - '0' : ch >= 'a' && ch <= 'f' ? ch - 'a' + 10 : ch >= 'A' && ch <= 'F' ? ch - 'A' + 10 : -1;
        if (v < 0) return false;
        if (i % 2 == 0)
            out[i / 2] = (uint8_t)(v << 4);
        else
            out[i / 2] |= (uint8_t)v;
    }
    return true;
}

bool parseU64(const std::string &s, uint64_t &out) {
    if (s.empty() || s.size() > 20) return false;
    uint64_t v = 0;
    for (char ch : s) {
        if (ch < '0' || ch > '9') return false;
        uint64_t d = (uint64_t)(ch - '0');
        if (v > (UINT64_MAX - d) / 10) return false;
        v = v * 10 + d;
    }
    out = v;
    return true;
}

bool parseHostPort(const std::string &hint, RouteEndpoint &ep) {
    std::string host;
    uint16_t port = 0;
    if (!splitAuthority(hint, 0, host, port)) return false;
    ep.host = host;
    ep.port = port;
    return true;
}

bool parseRelayUrl(const std::string &url, RouteEndpoint &ep) {
    size_t sep = url.find("://");
    if (sep == std::string::npos) return false;
    std::string scheme = lower(url.substr(0, sep));
    bool tls, ws;
    if (scheme == "wss" || scheme == "https") {
        tls = true;
        ws = true;
    } else if (scheme == "ws" || scheme == "http") {
        tls = false;
        ws = true;
    } else if (scheme == "tls") {
        tls = true;
        ws = false;
    } else if (scheme == "tcp") {
        tls = false;
        ws = false;
    } else {
        return false;
    }
    std::string rest = url.substr(sep + 3);
    size_t slash = rest.find('/');
    std::string authority = rest.substr(0, slash);
    std::string path = slash == std::string::npos ? std::string("/") : rest.substr(slash);
    if (authority.find('@') != std::string::npos) return false;
    std::string host;
    uint16_t port = 0;
    if (!splitAuthority(authority, tls ? 443 : 80, host, port)) return false;
    if (!ws && path != "/") return false;
    ep.host = host;
    ep.port = port;
    ep.tls = tls;
    ep.mode = ws ? RelayMode::WebSocket : RelayMode::Tcp;
    ep.wsPath = path;
    return true;
}

PairingInfo::~PairingInfo() { OPENSSL_cleanse(psk.data(), psk.size()); }

int decodePairingUri(const std::string &uri, PairingInfo &out) {
    BorgPairInfo pi;
    int rc = borg_pair_decode_uri(uri.data(), uri.size(), &pi);
    if (rc == BORG_PUSH_OK) {
        out.version = pi.version;
        out.suite = pi.suite;
        std::memcpy(out.hostId.data(), pi.host_id, 16);
        std::memcpy(out.rootPubkeySha256.data(), pi.root_pubkey_sha256, 32);
        std::memcpy(out.psk.data(), pi.psk, 32);
        out.expiresMs = pi.expires_ms;
        out.relayUrl = pi.relay_url;
        out.lanHint = pi.lan_hint;
        out.tailscaleHint = pi.tailscale_hint;
        out.hostLabel = pi.host_label;
    }
    borg_pair_info_wipe(&pi);
    return rc;
}

int applyPairing(const PairingInfo &info, HostConfig &cfg) {
    if (!cfg.rootPublic.empty()) {
        unsigned char md[32];
        unsigned int mdlen = 0;
        if (!EVP_Digest(cfg.rootPublic.data(), cfg.rootPublic.size(), md, &mdlen, EVP_sha256(), nullptr) ||
            mdlen != 32)
            return BORG_PUSH_ERR_INTERNAL;
        if (CRYPTO_memcmp(md, info.rootPubkeySha256.data(), 32) != 0) return BORG_PUSH_ERR_AUTH;
    }
    HostConfig next = cfg;
    if (!info.lanHint.empty()) {
        if (!parseHostPort(info.lanHint, next.routes[BORG_ROUTE_DIRECT_LAN])) return BORG_PUSH_ERR_FORMAT;
        next.routeEnabled[BORG_ROUTE_DIRECT_LAN] = true;
    }
    if (!info.tailscaleHint.empty()) {
        if (!parseHostPort(info.tailscaleHint, next.routes[BORG_ROUTE_TAILSCALE])) return BORG_PUSH_ERR_FORMAT;
        next.routeEnabled[BORG_ROUTE_TAILSCALE] = true;
    }
    if (!info.relayUrl.empty()) {
        if (!parseRelayUrl(info.relayUrl, next.routes[BORG_ROUTE_THIN_RELAY])) return BORG_PUSH_ERR_FORMAT;
        next.routeEnabled[BORG_ROUTE_THIN_RELAY] = true;
    }
    next.psk.assign(info.psk.begin(), info.psk.end());
    next.hostId.assign(info.hostId.begin(), info.hostId.end());
    next.rootPubkeySha256.assign(info.rootPubkeySha256.begin(), info.rootPubkeySha256.end());
    next.relayHostId.assign(info.hostId.begin(), info.hostId.end());
    if (!next.suite) next.suite = info.suite;
    if (!cfg.psk.empty()) OPENSSL_cleanse(cfg.psk.data(), cfg.psk.size());
    cfg = std::move(next);
    return BORG_PUSH_OK;
}

int openPushWake(const uint8_t psk[32], const uint8_t deviceId[16], const uint8_t *blob, size_t len,
                 BorgPushWakePayload &out) {
    return borg_push_open_wake(psk, deviceId, blob, len, &out);
}

int openPushWakeB64(const uint8_t psk[32], const uint8_t deviceId[16], const std::string &b64,
                    BorgPushWakePayload &out) {
    uint8_t blob[BORG_WAKE_BLOB_LEN];
    size_t n = 0;
    std::memset(&out, 0, sizeof(out));
    if (b64.size() != BORG_WAKE_B64_LEN) return BORG_PUSH_ERR_FORMAT;
    int rc = borg_b64url_decode(b64.data(), b64.size(), blob, sizeof(blob), &n);
    if (rc) return rc;
    return borg_push_open_wake(psk, deviceId, blob, n, &out);
}

// ------------------------------------------------------------------------- transport state

struct BorgJsiHost::Resolve {
    std::mutex m;
    std::atomic<bool> done{false};
    int err = 0;
    std::vector<sockaddr_storage> addrs;
    std::vector<socklen_t> lens;
};

struct BorgJsiHost::Conn {
    enum Phase { Resolving, Connecting, Tls, Upgrade, Open, Failed };
    uint64_t gen = 0;
    uint32_t route = BORG_ROUTE_NONE;
    RouteEndpoint ep;
    std::string token;       // relay DPoP for the WebSocket upgrade
    std::string pairTicket;  // relay admission while first-contact pairing is pending
    Phase phase = Resolving;
    uint32_t failError = BORG_TRANSPORT_IO;
    int fd = -1;
    BorgTlsConn *tls = nullptr;
    int tlsWant = 0;  // BORG_TLS_WANT_READ / WANT_WRITE of the last TLS call that would block
    bool writeBlocked = false;
    std::shared_ptr<Resolve> resolve;
    std::vector<sockaddr_storage> addrs;
    std::vector<socklen_t> lens;
    size_t addrIdx = 0;
    std::vector<uint8_t> out;
    size_t outOff = 0;
    std::vector<uint8_t> in;  // HTTP response / WebSocket frames not yet parsed
    std::string wsAccept;
    bool wsInMessage = false;
    bool wsCloseSent = false;
    bool connected = false;
};

// ------------------------------------------------------------------------- lifecycle

int BorgJsiHost::create(const HostConfig &cfg, std::unique_ptr<BorgJsiHost> &out) {
    out.reset();
    bool pairing = cfg.serverIdentityPublic.empty();
    if (cfg.dbPath.empty() || cfg.identityPrivate.empty() || cfg.psk.size() != BORG_PSK_LEN ||
        (!cfg.relayHostId.empty() && cfg.relayHostId.size() != 16) ||
        (pairing && (cfg.hostId.size() != 16 || cfg.rootPubkeySha256.size() != 32)))
        return BORG_CLIENT_ERR_ARG;
    if (!pairing && !cfg.rootPublic.empty() && !cfg.rootPubkeySha256.empty()) {
        unsigned char md[32];
        unsigned int mdlen = 0;
        if (cfg.rootPubkeySha256.size() != 32 ||
            !EVP_Digest(cfg.rootPublic.data(), cfg.rootPublic.size(), md, &mdlen, EVP_sha256(), nullptr) ||
            mdlen != 32 || CRYPTO_memcmp(md, cfg.rootPubkeySha256.data(), 32) != 0)
            return BORG_CLIENT_ERR_AUTH;
    }
    std::unique_ptr<BorgJsiHost> h(new BorgJsiHost());
    h->steadyBaseMs_ = steadyMs();
    h->epochBaseMs_ = epochMs();
    BorgClientConfig cc;
    std::memset(&cc, 0, sizeof(cc));
    cc.db_path = cfg.dbPath.c_str();
    cc.identity_private = cfg.identityPrivate.data();
    cc.identity_private_len = cfg.identityPrivate.size();
    if (!pairing) {
        cc.server_identity_public = cfg.serverIdentityPublic.data();
        cc.server_identity_public_len = cfg.serverIdentityPublic.size();
    }
    if (!pairing && !cfg.rootPublic.empty()) {
        cc.root_public = cfg.rootPublic.data();
        cc.root_public_len = cfg.rootPublic.size();
        cc.server_cert_sig = cfg.serverCertSig.data();
        cc.server_cert_sig_len = cfg.serverCertSig.size();
    }
    cc.psk = cfg.psk.data();
    cc.relay_host_id = cfg.relayHostId.empty() ? nullptr : cfg.relayHostId.data();
    cc.client_version = cfg.clientVersion.empty() ? nullptr : cfg.clientVersion.c_str();
    cc.device_name = cfg.deviceName.empty() ? nullptr : cfg.deviceName.c_str();
    cc.jitter_seed = cfg.jitterSeed;
    cc.backoff_base_ms = cfg.backoffBaseMs;
    cc.backoff_max_ms = cfg.backoffMaxMs;
    cc.connect_timeout_ms = cfg.connectTimeoutMs;
    cc.dpop_ttl_ms = cfg.dpopTtlMs;
    cc.render_caps = cfg.renderCaps;
    cc.platform = cfg.platform;
    cc.suite = cfg.suite;
    int rc = pairing ? borg_client_new_pairing(&cc, cfg.hostId.data(), cfg.rootPubkeySha256.data(), &h->client_)
                     : borg_client_new(&cc, &h->client_);
    if (rc) return rc;
    for (uint32_t r = 0; r < BORG_ROUTE_COUNT; r++) {
        h->endpoints_[r] = cfg.routes[r];
        if (h->endpoints_[r].caFile.empty()) h->endpoints_[r].caFile = cfg.caFile;
        if (cfg.routeEnabled[r] && (rc = h->setRoute(r, true)) != BORG_CLIENT_OK) return rc;
    }
    int fds[2];
    if (pipe(fds) != 0) return BORG_CLIENT_ERR_NOMEM;
    h->wakeR_ = fds[0];
    h->wakeW_ = fds[1];
    if (!setNonBlockCloexec(fds[0]) || !setNonBlockCloexec(fds[1])) return BORG_CLIENT_ERR_NOMEM;
    try {
        h->thread_ = std::thread([p = h.get()] { p->run(); });
    } catch (...) {
        return BORG_CLIENT_ERR_NOMEM;
    }
    out = std::move(h);
    return BORG_CLIENT_OK;
}

BorgJsiHost::~BorgJsiHost() {
    {
        std::lock_guard<std::mutex> g(mu_);
        if (client_) borg_client_stop(client_, nowMs());
        quit_ = true;
    }
    wake();
    if (thread_.joinable()) thread_.join();
    closeConn();
    reapResolvers(true);
    for (auto &kv : ctxs_) borg_tls_client_ctx_free(kv.second);
    ctxs_.clear();
    borg_client_free(client_);
    client_ = nullptr;
    if (wakeR_ >= 0) close(wakeR_);
    if (wakeW_ >= 0) close(wakeW_);
}

uint64_t BorgJsiHost::nowMs() const { return (uint64_t)(epochBaseMs_ + (steadyMs() - steadyBaseMs_)); }

void BorgJsiHost::wake() {
    if (wakeW_ < 0) return;
    const char b = 1;
    ssize_t n;
    do n = write(wakeW_, &b, 1);
    while (n < 0 && errno == EINTR);  // EAGAIN: a wake-up is already pending
}

// ------------------------------------------------------------------------- bridge methods

int BorgJsiHost::start() {
    int rc;
    {
        std::lock_guard<std::mutex> g(mu_);
        rc = borg_client_start(client_, nowMs());
    }
    wake();
    return rc;
}

int BorgJsiHost::stop() {
    int rc;
    {
        std::lock_guard<std::mutex> g(mu_);
        rc = borg_client_stop(client_, nowMs());
    }
    wake();
    return rc;
}

int BorgJsiHost::notifyNetworkChange() {
    int rc;
    {
        std::lock_guard<std::mutex> g(mu_);
        rc = borg_client_notify_network_change(client_, nowMs());
    }
    wake();
    return rc;
}

int BorgJsiHost::setRoute(uint32_t route, bool enabled) {
    if (route >= BORG_ROUTE_COUNT) return BORG_CLIENT_ERR_ARG;
    int rc;
    {
        std::lock_guard<std::mutex> g(mu_);
        if (enabled && !endpoints_[route].valid()) return BORG_CLIENT_ERR_NOT_FOUND;
        rc = borg_client_set_route(client_, route, enabled ? 1 : 0);
    }
    wake();
    return rc;
}

int BorgJsiHost::setRouteEndpoint(uint32_t route, const RouteEndpoint &ep) {
    if (route >= BORG_ROUTE_COUNT || !ep.valid()) return BORG_CLIENT_ERR_ARG;
    std::lock_guard<std::mutex> g(mu_);
    std::string ca = endpoints_[route].caFile;
    endpoints_[route] = ep;
    if (endpoints_[route].caFile.empty()) endpoints_[route].caFile = ca;
    return BORG_CLIENT_OK;
}

int BorgJsiHost::enqueueCommand(uint32_t kind, const uint8_t *clientCmdId, const uint8_t *capnp, size_t len) {
    int rc;
    {
        std::lock_guard<std::mutex> g(mu_);
        rc = borg_client_enqueue_command(client_, kind, clientCmdId, capnp, len, nowMs());
    }
    wake();
    return rc;
}

int BorgJsiHost::subscribe(const uint8_t sessionId[16], bool wantSnapshot, uint64_t fromSeq) {
    int rc;
    {
        std::lock_guard<std::mutex> g(mu_);
        rc = borg_client_subscribe(client_, sessionId, wantSnapshot ? 1 : 0, fromSeq, nowMs());
    }
    wake();
    return rc;
}

int BorgJsiHost::unsubscribe(const uint8_t sessionId[16]) {
    int rc;
    {
        std::lock_guard<std::mutex> g(mu_);
        rc = borg_client_unsubscribe(client_, sessionId, nowMs());
    }
    wake();
    return rc;
}

int BorgJsiHost::requestSnapshot(const uint8_t sessionId[16], uint64_t fromSeq) {
    int rc;
    {
        std::lock_guard<std::mutex> g(mu_);
        rc = borg_client_request_snapshot(client_, sessionId, fromSeq, nowMs());
    }
    wake();
    return rc;
}

int BorgJsiHost::cachedSessions(std::vector<CachedSession> &out) {
    out.clear();
    std::lock_guard<std::mutex> g(mu_);
    const BorgCachedSession *v = nullptr;
    size_t n = 0;
    int rc = borg_client_cached_sessions(client_, &v, &n);
    if (rc) return rc;
    out.resize(n);
    for (size_t i = 0; i < n; i++) {
        CachedSession &s = out[i];
        std::memcpy(s.sessionId.data(), v[i].session_id, 16);
        s.hasSummary = v[i].summary != nullptr;
        if (v[i].summary) s.summary.assign(v[i].summary, v[i].summary + v[i].summary_len);
        s.updatedAtMs = v[i].updated_at_ms;
        s.lastAppliedSeq = v[i].last_applied_seq;
        s.syncState = v[i].sync_state;
        s.subscribed = v[i].subscribed != 0;
        s.turnState = v[i].turn_state;
        s.unread = v[i].unread;
        s.pendingApprovals = v[i].pending_approvals;
        s.archived = v[i].archived != 0;
    }
    return BORG_CLIENT_OK;
}

int BorgJsiHost::cachedBlocks(const uint8_t sessionId[16], CachedBlocks &out) {
    out = CachedBlocks();
    std::lock_guard<std::mutex> g(mu_);
    const BorgCachedBlock *v = nullptr;
    size_t n = 0;
    int rc = borg_client_cached_blocks(client_, sessionId, &v, &n, &out.lastAppliedSeq);
    if (rc) return rc;
    out.blocks.resize(n);
    for (size_t i = 0; i < n; i++) {
        out.blocks[i].blockId = v[i].block_id;
        out.blocks[i].seq = v[i].seq;
        out.blocks[i].block.assign(v[i].block, v[i].block + v[i].block_len);
    }
    return BORG_CLIENT_OK;
}

int BorgJsiHost::stats(HostStats &out) {
    out = HostStats();
    std::lock_guard<std::mutex> g(mu_);
    BorgClientStats s;
    int rc = borg_client_stats(client_, &s);
    if (!rc) rc = borg_client_outbox_count(client_, &out.outboxCount);
    if (rc) return rc;
    for (int i = 0; i < 4; i++) {
        out.framesTx[i] = s.frames_tx[i];
        out.framesRx[i] = s.frames_rx[i];
        out.bytesQueued[i] = s.bytes_queued[i];
    }
    out.deltasApplied = s.deltas_applied;
    out.snapshotsApplied = s.snapshots_applied;
    out.resyncs = s.resyncs;
    out.srttMs = s.srtt_ms;
    return BORG_CLIENT_OK;
}

void BorgJsiHost::setListener(EventCallback cb) {
    std::shared_ptr<EventCallback> next = cb ? std::make_shared<EventCallback>(std::move(cb)) : nullptr;
    std::lock_guard<std::mutex> g(cbMu_);
    cb_.swap(next);
}

uint32_t BorgJsiHost::linkState() {
    std::lock_guard<std::mutex> g(mu_);
    return borg_client_link_state(client_);
}

uint32_t BorgJsiHost::route() {
    std::lock_guard<std::mutex> g(mu_);
    return borg_client_route(client_);
}

// ------------------------------------------------------------------------- I/O thread

namespace {
struct Action {
    bool dial;
    uint64_t gen;
    uint32_t route;
    RouteEndpoint ep;
    std::string token;
    std::string pairTicket;
};
}  // namespace

void BorgJsiHost::run() {
    std::vector<uint8_t> unit(BORG_CLIENT_MAX_UNIT);
    std::vector<NativeEvent> evs;
    std::vector<Action> acts;
    bool progress = true;
    for (;;) {
        uint64_t deadline;
        {
            std::lock_guard<std::mutex> g(mu_);
            if (quit_) break;
            uint64_t now = nowMs();
            if (borg_client_next_deadline_ms(client_) <= now) borg_client_tick(client_, now);
            BorgClientEvent ev;
            while (borg_client_poll_event(client_, &ev) == BORG_CLIENT_OK) {
                NativeEvent ne;
                ne.ev = ev;
                if (ev.capnp && ev.capnp_len) ne.capnp.assign(ev.capnp, ev.capnp + ev.capnp_len);
                ne.ev.capnp = nullptr;
                if (ev.type == BORG_EV_DIAL) {
                    Action a{true, ev.link_gen, ev.route, RouteEndpoint(), std::string(), std::string()};
                    if (ev.route < BORG_ROUTE_COUNT) a.ep = endpoints_[ev.route];
                    char tok[BORG_DPOP_MAX_TOKEN_LEN + 1];
                    size_t tl = 0;
                    if (a.ep.mode == RelayMode::WebSocket &&
                        borg_client_relay_token(client_, tok, sizeof(tok), &tl) == BORG_CLIENT_OK)
                        a.token.assign(tok, tl);
                    if (a.ep.mode == RelayMode::WebSocket && ev.route == BORG_ROUTE_THIN_RELAY &&
                        borg_client_pair_relay_ticket(client_, tok, sizeof(tok), &tl) == BORG_CLIENT_OK)
                        a.pairTicket.assign(tok, tl);
                    OPENSSL_cleanse(tok, sizeof(tok));
                    acts.push_back(std::move(a));
                } else if (ev.type == BORG_EV_CLOSE_TRANSPORT) {
                    acts.push_back(Action{false, ev.link_gen, ev.route, RouteEndpoint(), std::string(), std::string()});
                }
                evs.push_back(std::move(ne));
            }
        }
        for (auto &a : acts) {
            if (!a.dial) {
                if (conn_ && conn_->gen == a.gen) closeConn();
            } else {
                closeConn();
                openConn(a.gen, a.route, a.ep, std::move(a.token), std::move(a.pairTicket));
            }
            progress = true;
        }
        acts.clear();
        if (!evs.empty()) {
            std::shared_ptr<EventCallback> cb;
            {
                std::lock_guard<std::mutex> g(cbMu_);
                cb = cb_;
            }
            if (cb && *cb)
                for (const auto &e : evs) (*cb)(e);
            evs.clear();
            progress = true;
        }
        if (conn_ && stepConn(nowMs())) progress = true;
        if (conn_ && conn_->phase == Conn::Open && conn_->connected) {
            std::lock_guard<std::mutex> g(mu_);
            size_t n = 0;
            while (conn_->out.size() - conn_->outOff < kOutBacklog &&
                   borg_client_poll_transmit(client_, nowMs(), unit.data(), unit.size(), &n) == BORG_CLIENT_OK) {
                if (conn_->ep.mode == RelayMode::WebSocket)
                    queueWsFrame(0x2, unit.data(), n);
                else
                    conn_->out.insert(conn_->out.end(), unit.data(), unit.data() + n);
                progress = true;
            }
        }
        if (conn_ && (conn_->phase == Conn::Upgrade || conn_->phase == Conn::Open) && conn_->outOff < conn_->out.size() && flushOut())
            progress = true;
        {
            std::lock_guard<std::mutex> g(mu_);
            deadline = borg_client_next_deadline_ms(client_);
        }
        int timeout = -1;
        if (progress) {
            timeout = 0;
        } else if (deadline != UINT64_MAX) {
            uint64_t now = nowMs();
            timeout = deadline <= now ? 0 : (int)std::min<uint64_t>(deadline - now, INT_MAX);
        }
        pollfd pf[2];
        nfds_t np = 0;
        pf[np++] = pollfd{wakeR_, POLLIN, 0};
        if (conn_ && conn_->fd >= 0) {
            short evmask = 0;
            switch (conn_->phase) {
            case Conn::Connecting: evmask = POLLOUT; break;
            case Conn::Tls: evmask = conn_->tlsWant == BORG_TLS_WANT_WRITE ? POLLOUT : POLLIN; break;
            case Conn::Upgrade:
            case Conn::Open:
                evmask = POLLIN;
                if (conn_->tlsWant == BORG_TLS_WANT_WRITE || conn_->outOff < conn_->out.size()) evmask |= POLLOUT;
                break;
            default: break;
            }
            if (evmask) pf[np++] = pollfd{conn_->fd, evmask, 0};
        }
        int prc = poll(pf, np, timeout);
        if (prc > 0 && (pf[0].revents & POLLIN)) {
            char buf[256];
            while (read(wakeR_, buf, sizeof(buf)) > 0) {
            }
        }
        reapResolvers(false);
        progress = false;
    }
}

BorgTlsClientCtx *BorgJsiHost::tlsCtx(const std::string &caFile, bool http) {
    std::string key = (http ? "h|" : "r|") + caFile;
    auto it = ctxs_.find(key);
    if (it != ctxs_.end()) return it->second;
    static const unsigned char alpnHttp[] = "\x08http/1.1";
    BorgTlsClientCtx *ctx = borg_tls_client_ctx_new(caFile.empty() ? nullptr : caFile.c_str(),
                                                    http ? alpnHttp : nullptr, http ? sizeof(alpnHttp) - 1 : 0, 1);
    if (ctx) ctxs_[key] = ctx;
    return ctx;
}

void BorgJsiHost::reapResolvers(bool all) {
    for (auto it = resolvers_.begin(); it != resolvers_.end();) {
        if (all || it->first->done.load()) {
            it->second.join();
            it = resolvers_.erase(it);
        } else {
            ++it;
        }
    }
}

void BorgJsiHost::openConn(uint64_t gen, uint32_t route, const RouteEndpoint &ep, std::string token,
                           std::string pairTicket) {
    conn_.reset(new Conn());
    Conn &c = *conn_;
    c.gen = gen;
    c.route = route;
    c.ep = ep;
    c.token = std::move(token);
    c.pairTicket = std::move(pairTicket);
    if (c.ep.sni.empty()) c.ep.sni = c.ep.host;
    if (!c.ep.valid()) {
        c.phase = Conn::Failed;
        return;
    }
    std::string port = std::to_string(c.ep.port);
    addrinfo hints;
    std::memset(&hints, 0, sizeof(hints));
    hints.ai_socktype = SOCK_STREAM;
    hints.ai_flags = AI_NUMERICHOST | AI_NUMERICSERV;
    addrinfo *res = nullptr;
    if (getaddrinfo(c.ep.host.c_str(), port.c_str(), &hints, &res) == 0) {
        for (addrinfo *ai = res; ai; ai = ai->ai_next) {
            sockaddr_storage ss;
            std::memcpy(&ss, ai->ai_addr, ai->ai_addrlen);
            c.addrs.push_back(ss);
            c.lens.push_back((socklen_t)ai->ai_addrlen);
        }
        freeaddrinfo(res);
        startConnect();
        return;
    }
    // DNS name: resolve off the I/O thread so timers and other wake-ups stay accurate.
    auto r = std::make_shared<Resolve>();
    c.resolve = r;
    c.phase = Conn::Resolving;
    try {
        std::thread t([r, host = c.ep.host, port, wfd = wakeW_] {
            addrinfo h;
            std::memset(&h, 0, sizeof(h));
            h.ai_socktype = SOCK_STREAM;
            h.ai_flags = AI_NUMERICSERV | AI_ADDRCONFIG;
            addrinfo *list = nullptr;
            int err = getaddrinfo(host.c_str(), port.c_str(), &h, &list);
            {
                std::lock_guard<std::mutex> g(r->m);
                r->err = err;
                for (addrinfo *ai = err ? nullptr : list; ai; ai = ai->ai_next) {
                    sockaddr_storage ss;
                    std::memcpy(&ss, ai->ai_addr, ai->ai_addrlen);
                    r->addrs.push_back(ss);
                    r->lens.push_back((socklen_t)ai->ai_addrlen);
                }
            }
            if (list) freeaddrinfo(list);
            r->done.store(true);
            const char b = 2;
            ssize_t n;
            do n = write(wfd, &b, 1);
            while (n < 0 && errno == EINTR);
        });
        resolvers_.emplace_back(r, std::move(t));
    } catch (...) {
        c.phase = Conn::Failed;
    }
}

void BorgJsiHost::closeConn() {
    if (!conn_) return;
    if (conn_->tls) {
        if (conn_->phase == Conn::Open || conn_->phase == Conn::Upgrade) borg_tls_shutdown(conn_->tls);
        borg_tls_free(conn_->tls);
    }
    if (conn_->fd >= 0) close(conn_->fd);
    if (!conn_->token.empty()) OPENSSL_cleanse(&conn_->token[0], conn_->token.size());
    conn_.reset();
}

void BorgJsiHost::failConn(uint32_t error) {
    uint64_t gen = conn_->gen;
    closeConn();
    std::lock_guard<std::mutex> g(mu_);
    borg_client_transport_failed(client_, gen, error, nowMs());
}

bool BorgJsiHost::startConnect() {
    Conn &c = *conn_;
    while (c.addrIdx < c.addrs.size()) {
        const sockaddr_storage &ss = c.addrs[c.addrIdx];
        int fd = socket(ss.ss_family, SOCK_STREAM, 0);
        if (fd >= 0 && setNonBlockCloexec(fd)) {
#ifdef SO_NOSIGPIPE
            int one = 1;
            setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &one, sizeof(one));
#endif
            int rc;
            do rc = connect(fd, reinterpret_cast<const sockaddr *>(&ss), c.lens[c.addrIdx]);
            while (rc < 0 && errno == EINTR);
            if (rc == 0 || errno == EINPROGRESS) {
                c.fd = fd;
                c.phase = Conn::Connecting;
                return true;
            }
        }
        if (fd >= 0) close(fd);
        c.addrIdx++;
    }
    c.phase = Conn::Failed;
    return true;
}

bool BorgJsiHost::beginSession() {
    Conn &c = *conn_;
    c.tlsWant = 0;
    if (c.ep.mode == RelayMode::WebSocket) {
        uint8_t key[16];
        if (borg_random_bytes(key, sizeof(key))) {
            c.phase = Conn::Failed;
            return true;
        }
        std::string k = base64(key, sizeof(key));
        std::string acc = k + kWsGuid;
        unsigned char md[EVP_MAX_MD_SIZE];
        unsigned int mdlen = 0;
        if (!EVP_Digest(acc.data(), acc.size(), md, &mdlen, EVP_sha1(), nullptr)) {
            c.phase = Conn::Failed;
            return true;
        }
        c.wsAccept = base64(md, mdlen);
        bool v6 = c.ep.host.find(':') != std::string::npos;
        std::string host = v6 ? "[" + c.ep.host + "]" : c.ep.host;
        if (c.ep.port != (c.ep.tls ? 443 : 80)) host += ":" + std::to_string(c.ep.port);
        std::string req = "GET " + c.ep.wsPath + " HTTP/1.1\r\nHost: " + host +
                          "\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: " + k +
                          "\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Protocol: " + kWsProtocol + "\r\n";
        if (!c.token.empty()) req += "Authorization: DPoP " + c.token + "\r\n";
        if (!c.pairTicket.empty()) req += "X-Borg-Pair-Ticket: " + c.pairTicket + "\r\n";
        req += "\r\n";
        c.out.insert(c.out.end(), req.begin(), req.end());
        OPENSSL_cleanse(&req[0], req.size());
        if (!c.token.empty()) OPENSSL_cleanse(&c.token[0], c.token.size());
        c.token.clear();
        c.pairTicket.clear();
        c.phase = Conn::Upgrade;
        return true;
    }
    c.phase = Conn::Open;
    uint64_t gen = c.gen;
    int rc;
    {
        std::lock_guard<std::mutex> g(mu_);
        rc = borg_client_transport_connected(client_, gen, nowMs());
    }
    if (rc) {
        closeConn();  // engine moved on (stale gen / stopped)
        return true;
    }
    c.connected = true;
    return true;
}

void BorgJsiHost::queueWsFrame(uint8_t opcode, const uint8_t *p, size_t n) {
    std::vector<uint8_t> &o = conn_->out;
    uint8_t h[14];
    size_t hl = 0;
    h[hl++] = (uint8_t)(0x80 | opcode);
    if (n < 126) {
        h[hl++] = (uint8_t)(0x80 | n);
    } else if (n <= 0xFFFF) {
        h[hl++] = 0x80 | 126;
        h[hl++] = (uint8_t)(n >> 8);
        h[hl++] = (uint8_t)n;
    } else {
        h[hl++] = 0x80 | 127;
        for (int i = 7; i >= 0; i--) h[hl++] = (uint8_t)((uint64_t)n >> (8 * i));
    }
    uint8_t mask[4];
    if (borg_random_bytes(mask, 4)) std::memset(mask, 0x5a, 4);
    std::memcpy(h + hl, mask, 4);
    hl += 4;
    o.insert(o.end(), h, h + hl);
    size_t at = o.size();
    o.resize(at + n);
    for (size_t i = 0; i < n; i++) o[at + i] = p[i] ^ mask[i & 3];
}

// Parses complete server frames from conn_->in, appending binary payload to rx. False = fatal.
bool BorgJsiHost::parseWs(std::vector<uint8_t> &rx) {
    Conn &c = *conn_;
    size_t off = 0;
    bool ok = true;
    while (c.in.size() - off >= 2) {
        const uint8_t *p = c.in.data() + off;
        size_t avail = c.in.size() - off;
        bool fin = p[0] & 0x80;
        uint8_t op = p[0] & 0x0F;
        if ((p[0] & 0x70) || (p[1] & 0x80)) {  // no extensions; servers never mask
            ok = false;
            break;
        }
        uint64_t len = p[1] & 0x7F;
        size_t hl = 2;
        if (len == 126) {
            if (avail < 4) break;
            len = (uint64_t)p[2] << 8 | p[3];
            hl = 4;
        } else if (len == 127) {
            if (avail < 10) break;
            len = 0;
            for (int i = 0; i < 8; i++) len = len << 8 | p[2 + i];
            hl = 10;
        }
        if (len > kMaxWsPayload || (op >= 0x8 && (len > 125 || !fin))) {
            ok = false;
            break;
        }
        if (avail < hl + len) break;
        const uint8_t *pl = p + hl;
        off += hl + (size_t)len;
        if (op == 0x2 || op == 0x0) {
            if ((op == 0x2) == c.wsInMessage) {  // new message inside a fragmented one, or stray continuation
                ok = false;
                break;
            }
            c.wsInMessage = !fin;
            rx.insert(rx.end(), pl, pl + len);
        } else if (op == 0x9) {
            queueWsFrame(0xA, pl, (size_t)len);
        } else if (op == 0xA) {
            // unsolicited pong: ignore
        } else if (op == 0x8) {
            if (!c.wsCloseSent) {
                queueWsFrame(0x8, pl, len >= 2 ? 2 : 0);
                c.wsCloseSent = true;
                flushOut();
            }
            ok = false;
            break;
        } else {  // text and reserved opcodes are outside the Borg relay contract
            ok = false;
            break;
        }
    }
    c.in.erase(c.in.begin(), c.in.begin() + (ptrdiff_t)off);
    return ok;
}

// HTTP/1.1 101 response of the WebSocket upgrade. False = fatal (failError set).
bool BorgJsiHost::parseUpgrade() {
    Conn &c = *conn_;
    static const char crlf2[] = "\r\n\r\n";
    auto end = std::search(c.in.begin(), c.in.end(), crlf2, crlf2 + 4);
    if (end == c.in.end()) {
        if (c.in.size() > kMaxHttpHeader) return false;
        return true;
    }
    std::string head(c.in.begin(), end);
    c.in.erase(c.in.begin(), end + 4);
    size_t eol = head.find("\r\n");
    std::string status = head.substr(0, eol);
    if (status.compare(0, 9, "HTTP/1.1 ") != 0 || status.size() < 12) return false;
    int code = std::atoi(status.c_str() + 9);
    if (code == 401 || code == 403) {
        c.failError = BORG_TRANSPORT_AUTH;
        return false;
    }
    if (code != 101) return false;
    std::map<std::string, std::string> hdr;
    while (eol != std::string::npos) {
        size_t start = eol + 2;
        eol = head.find("\r\n", start);
        std::string line = head.substr(start, eol == std::string::npos ? std::string::npos : eol - start);
        size_t colon = line.find(':');
        if (colon == std::string::npos) continue;
        hdr[lower(trim(line.substr(0, colon)))] = trim(line.substr(colon + 1));
    }
    if (lower(hdr["upgrade"]) != "websocket" || lower(hdr["connection"]).find("upgrade") == std::string::npos ||
        hdr["sec-websocket-accept"] != c.wsAccept)
        return false;
    auto proto = hdr.find("sec-websocket-protocol");
    if (proto != hdr.end() && proto->second != kWsProtocol) return false;
    c.phase = Conn::Open;
    uint64_t gen = c.gen;
    int rc;
    {
        std::lock_guard<std::mutex> g(mu_);
        rc = borg_client_transport_connected(client_, gen, nowMs());
    }
    if (rc) return false;
    c.connected = true;
    return true;
}

// Writes queued bytes until the socket would block. True on progress.
bool BorgJsiHost::flushOut() {
    Conn &c = *conn_;
    bool any = false;
    while (c.outOff < c.out.size()) {
        size_t n = 0;
        if (c.tls) {
            int rc = borg_tls_write(c.tls, c.out.data() + c.outOff, c.out.size() - c.outOff, &n);
            if (rc == BORG_TLS_WANT_READ || rc == BORG_TLS_WANT_WRITE) {
                c.tlsWant = rc;
                break;
            }
            if (rc != BORG_TLS_OK) {
                c.phase = Conn::Failed;
                return true;
            }
            c.tlsWant = 0;
        } else {
            ssize_t w = send(c.fd, c.out.data() + c.outOff, c.out.size() - c.outOff, MSG_NOSIGNAL);
            if (w < 0) {
                if (errno == EINTR) continue;
                if (errno == EAGAIN || errno == EWOULDBLOCK) break;
                c.phase = Conn::Failed;
                return true;
            }
            n = (size_t)w;
        }
        c.outOff += n;
        any = true;
    }
    if (c.outOff == c.out.size()) {
        c.out.clear();
        c.outOff = 0;
    } else if (c.outOff > (1u << 20)) {
        c.out.erase(c.out.begin(), c.out.begin() + (ptrdiff_t)c.outOff);
        c.outOff = 0;
    }
    return any;
}

// Reads what the transport has (bounded). Returns true on progress; eof set on EOF / error.
bool BorgJsiHost::readSome(std::vector<uint8_t> &rx, bool &eof) {
    Conn &c = *conn_;
    eof = false;
    uint8_t buf[16384];
    size_t total = 0;
    while (total < kReadBudget) {
        size_t n = 0;
        if (c.tls) {
            int rc = borg_tls_read(c.tls, buf, sizeof(buf), &n);
            if (rc == BORG_TLS_WANT_READ || rc == BORG_TLS_WANT_WRITE) {
                if (rc == BORG_TLS_WANT_WRITE) c.tlsWant = rc;
                break;
            }
            if (rc != BORG_TLS_OK) {
                eof = true;
                break;
            }
        } else {
            ssize_t r = recv(c.fd, buf, sizeof(buf), 0);
            if (r < 0) {
                if (errno == EINTR) continue;
                if (errno != EAGAIN && errno != EWOULDBLOCK) eof = true;
                break;
            }
            if (r == 0) {
                eof = true;
                break;
            }
            n = (size_t)r;
        }
        rx.insert(rx.end(), buf, buf + n);
        total += n;
    }
    return total > 0 || eof;
}

bool BorgJsiHost::stepConn(uint64_t now) {
    Conn &c = *conn_;
    switch (c.phase) {
    case Conn::Failed: failConn(c.failError); return true;
    case Conn::Resolving: {
        if (!c.resolve->done.load()) return false;
        {
            std::lock_guard<std::mutex> g(c.resolve->m);
            if (!c.resolve->err) {
                c.addrs = c.resolve->addrs;
                c.lens = c.resolve->lens;
            }
        }
        c.resolve.reset();
        startConnect();
        return true;
    }
    case Conn::Connecting: {
        pollfd p{c.fd, POLLOUT, 0};
        if (poll(&p, 1, 0) <= 0) return false;
        int err = 0;
        socklen_t el = sizeof(err);
        if (getsockopt(c.fd, SOL_SOCKET, SO_ERROR, &err, &el) != 0 || err != 0) {
            close(c.fd);
            c.fd = -1;
            c.addrIdx++;
            startConnect();
            return true;
        }
        int one = 1;
        setsockopt(c.fd, IPPROTO_TCP, TCP_NODELAY, &one, sizeof(one));
        if (!c.ep.tls) return beginSession();
        BorgTlsClientCtx *ctx = tlsCtx(c.ep.caFile, c.ep.mode == RelayMode::WebSocket);
        c.tls = ctx ? borg_tls_connect_fd(ctx, c.fd, c.ep.sni.c_str()) : nullptr;
        if (!c.tls) {
            c.phase = Conn::Failed;
            return true;
        }
        c.phase = Conn::Tls;
        c.tlsWant = BORG_TLS_WANT_WRITE;
    }
        // fallthrough
    case Conn::Tls: {
        int rc = borg_tls_handshake(c.tls);
        if (rc == BORG_TLS_WANT_READ || rc == BORG_TLS_WANT_WRITE) {
            bool changed = c.tlsWant != rc;
            c.tlsWant = rc;
            return changed;
        }
        if (rc != BORG_TLS_OK) {
            c.phase = Conn::Failed;
            return true;
        }
        return beginSession();
    }
    case Conn::Upgrade:
    case Conn::Open: {
        std::vector<uint8_t> rx;
        bool eof = false;
        bool any = readSome(rx, eof);
        if (!any) return false;
        if (c.ep.mode == RelayMode::WebSocket) {
            c.in.insert(c.in.end(), rx.begin(), rx.end());
            rx.clear();
            if (c.phase == Conn::Upgrade && !parseUpgrade()) {
                failConn(c.failError);
                return true;
            }
            if (c.phase == Conn::Open && !parseWs(rx)) eof = true;
        }
        if (!rx.empty() && c.connected) {
            uint64_t gen = c.gen;
            int rc;
            {
                std::lock_guard<std::mutex> g(mu_);
                rc = borg_client_transport_recv(client_, gen, rx.data(), rx.size(), now);
            }
            if (rc == BORG_CLIENT_ERR_STALE_GEN) {
                closeConn();
                return true;
            }
            // Other errors: the engine already failed the link and queued CLOSE_TRANSPORT.
        }
        if (eof && conn_ && conn_->gen == c.gen) failConn(BORG_TRANSPORT_IO);
        return true;
    }
    }
    return false;
}

}  // namespace borg
