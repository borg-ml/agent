// borg_jsi_binding.cpp - see borg_jsi_binding.h.
#ifdef BORG_HAS_RN_JSI

#include "borg_jsi_binding.h"

#include <openssl/crypto.h>

#include "borg_crypto.h"

#include <cmath>
#include <cstring>
#include <utility>

namespace borg {
namespace rn {

namespace jsi = facebook::jsi;
namespace react = facebook::react;

namespace {

const char *const kMethods[] = {"configure",       "start",          "stop",          "notifyNetworkChange",
                                "setRoute",        "enqueueCommand", "subscribe",     "unsubscribe",
                                "requestSnapshot", "cachedSessions", "cachedBlocks",  "stats",
                                "setListener",     "decodePairingUri", "openPushWake",  "generateIdentity"};

// secret: wiped with OPENSSL_cleanse when the JS ArrayBuffer is collected.
class OwnedBuffer : public jsi::MutableBuffer {
  public:
    OwnedBuffer(std::vector<uint8_t> &&v, bool secret) : v_(std::move(v)), secret_(secret) {}
    ~OwnedBuffer() override {
        if (secret_ && !v_.empty()) OPENSSL_cleanse(v_.data(), v_.size());
    }
    size_t size() const override { return v_.size(); }
    uint8_t *data() override { return v_.data(); }

  private:
    std::vector<uint8_t> v_;
    bool secret_;
};

jsi::ArrayBuffer buffer(jsi::Runtime &rt, std::vector<uint8_t> &&v, bool secret = false) {
    return jsi::ArrayBuffer(rt, std::make_shared<OwnedBuffer>(std::move(v), secret));
}

[[noreturn]] void fail(jsi::Runtime &rt, const std::string &method, const std::string &msg) {
    throw jsi::JSError(rt, "BorgNativeClient." + method + ": " + msg);
}

jsi::String str(jsi::Runtime &rt, const std::string &s) { return jsi::String::createFromUtf8(rt, s); }

jsi::String dec(jsi::Runtime &rt, uint64_t v) { return jsi::String::createFromUtf8(rt, std::to_string(v)); }

bool allZero(const uint8_t *p, size_t n) {
    for (size_t i = 0; i < n; i++)
        if (p[i]) return false;
    return true;
}

const jsi::Value &arg(const jsi::Value *args, size_t count, size_t i) {
    static const jsi::Value undef;
    return i < count ? args[i] : undef;
}

std::string strArg(jsi::Runtime &rt, const std::string &m, const jsi::Value &v, const char *what) {
    if (!v.isString()) fail(rt, m, std::string(what) + " must be a string");
    return v.getString(rt).utf8(rt);
}

bool boolArg(jsi::Runtime &rt, const std::string &m, const jsi::Value &v, const char *what) {
    if (!v.isBool()) fail(rt, m, std::string(what) + " must be a boolean");
    return v.getBool();
}

uint32_t u32Arg(jsi::Runtime &rt, const std::string &m, const jsi::Value &v, const char *what) {
    double d = v.isNumber() ? v.getNumber() : -1;
    if (!(d >= 0 && d <= 4294967295.0) || std::floor(d) != d)
        fail(rt, m, std::string(what) + " must be an integer in 0..2^32-1");
    return (uint32_t)d;
}

// ArrayBuffer, or an ArrayBufferView ({buffer, byteOffset, byteLength}: Uint8Array, DataView...).
std::vector<uint8_t> bytesArg(jsi::Runtime &rt, const std::string &m, const jsi::Value &v, const char *what) {
    if (v.isObject()) {
        jsi::Object o = v.getObject(rt);
        if (o.isArrayBuffer(rt)) {
            jsi::ArrayBuffer ab = o.getArrayBuffer(rt);
            const uint8_t *p = ab.data(rt);
            return std::vector<uint8_t>(p, p + ab.size(rt));
        }
        jsi::Value b = o.getProperty(rt, "buffer");
        if (b.isObject() && b.getObject(rt).isArrayBuffer(rt)) {
            jsi::ArrayBuffer ab = b.getObject(rt).getArrayBuffer(rt);
            jsi::Value off = o.getProperty(rt, "byteOffset"), len = o.getProperty(rt, "byteLength");
            double fo = off.isNumber() ? off.getNumber() : -1, fl = len.isNumber() ? len.getNumber() : -1;
            double size = (double)ab.size(rt);
            if (fo >= 0 && fl >= 0 && std::floor(fo) == fo && std::floor(fl) == fl && fo + fl <= size) {
                const uint8_t *p = ab.data(rt) + (size_t)fo;
                return std::vector<uint8_t>(p, p + (size_t)fl);
            }
        }
    }
    fail(rt, m, std::string(what) + " must be an ArrayBuffer or ArrayBufferView");
}

// Optional config fields.
bool has(jsi::Runtime &rt, const jsi::Object &o, const char *k) {
    jsi::Value v = o.getProperty(rt, k);
    return !v.isUndefined() && !v.isNull();
}

std::string optStr(jsi::Runtime &rt, const jsi::Object &o, const char *k) {
    return has(rt, o, k) ? strArg(rt, "configure", o.getProperty(rt, k), k) : std::string();
}

std::vector<uint8_t> optBytes(jsi::Runtime &rt, const jsi::Object &o, const char *k) {
    return has(rt, o, k) ? bytesArg(rt, "configure", o.getProperty(rt, k), k) : std::vector<uint8_t>();
}

uint32_t optU32(jsi::Runtime &rt, const jsi::Object &o, const char *k) {
    return has(rt, o, k) ? u32Arg(rt, "configure", o.getProperty(rt, k), k) : 0;
}

jsi::Object sessionToJs(jsi::Runtime &rt, CachedSession &s) {
    jsi::Object o(rt);
    o.setProperty(rt, "sessionIdHex", str(rt, hexId(s.sessionId.data())));
    if (s.hasSummary) o.setProperty(rt, "summaryCapnp", buffer(rt, std::move(s.summary)));
    o.setProperty(rt, "updatedAtMs", jsi::Value((double)s.updatedAtMs));
    o.setProperty(rt, "lastAppliedSeq", dec(rt, s.lastAppliedSeq));
    o.setProperty(rt, "syncState", jsi::Value((double)s.syncState));
    o.setProperty(rt, "subscribed", jsi::Value(s.subscribed));
    o.setProperty(rt, "turnState", jsi::Value((double)s.turnState));
    o.setProperty(rt, "unread", jsi::Value((double)s.unread));
    o.setProperty(rt, "pendingApprovals", jsi::Value((double)s.pendingApprovals));
    o.setProperty(rt, "archived", jsi::Value(s.archived));
    return o;
}

jsi::Array numbers4(jsi::Runtime &rt, const std::array<uint64_t, 4> &v) {
    jsi::Array a(rt, 4);
    for (size_t i = 0; i < 4; i++) a.setValueAtIndex(rt, i, jsi::Value((double)v[i]));
    return a;
}

}  // namespace

// ------------------------------------------------------------------------- events

jsi::Value eventToJs(jsi::Runtime &rt, NativeEvent &ne) {
    const BorgClientEvent &e = ne.ev;
    jsi::Object o(rt);
    o.setProperty(rt, "type", jsi::Value((double)e.type));
    o.setProperty(rt, "linkGen", dec(rt, e.link_gen));
    o.setProperty(rt, "seq", dec(rt, e.seq));
    o.setProperty(rt, "blockId", dec(rt, e.block_id));
    o.setProperty(rt, "turnId", dec(rt, e.turn_id));
    o.setProperty(rt, "expiresAtMs", jsi::Value((double)e.expires_at_ms));
    o.setProperty(rt, "daemonEpoch", dec(rt, e.daemon_epoch));
    o.setProperty(rt, "state", jsi::Value((double)e.state));
    o.setProperty(rt, "prevState", jsi::Value((double)e.prev_state));
    o.setProperty(rt, "route", jsi::Value((double)e.route));
    o.setProperty(rt, "status", jsi::Value((double)e.status));
    o.setProperty(rt, "kind", jsi::Value((double)e.kind));
    o.setProperty(rt, "lane", jsi::Value((double)e.lane));
    o.setProperty(rt, "risk", jsi::Value((double)e.risk));
    o.setProperty(rt, "ackStatus", jsi::Value((double)e.ack_status));
    o.setProperty(rt, "hasErrorCode", jsi::Value(e.has_error_code != 0));
    o.setProperty(rt, "errorCode", jsi::Value((double)e.error_code));
    o.setProperty(rt, "heartbeatMs", jsi::Value((double)e.heartbeat_ms));
    o.setProperty(rt, "initialCredit", jsi::Value((double)e.initial_credit));
    if (!allZero(e.session_id, 16)) o.setProperty(rt, "sessionIdHex", str(rt, hexId(e.session_id)));
    if (!allZero(e.cmd_id, 16)) o.setProperty(rt, "cmdIdHex", str(rt, hexId(e.cmd_id)));
    if (!allZero(e.approval_id, 16)) o.setProperty(rt, "approvalIdHex", str(rt, hexId(e.approval_id)));
    if (!allZero(e.result_id, 16)) o.setProperty(rt, "resultIdHex", str(rt, hexId(e.result_id)));
    if (!ne.capnp.empty()) o.setProperty(rt, "capnp", buffer(rt, std::move(ne.capnp)));
    return jsi::Value(std::move(o));
}

// ------------------------------------------------------------------------- host object

struct BorgNativeClientHostObject::Listener {
    std::shared_ptr<jsi::Function> fn;
};

BorgNativeClientHostObject::BorgNativeClientHostObject(std::shared_ptr<react::CallInvoker> invoker,
                                                       std::string defaultDbPath)
    : invoker_(std::move(invoker)), defaultDbPath_(std::move(defaultDbPath)), listener_(std::make_shared<Listener>()) {}

BorgNativeClientHostObject::~BorgNativeClientHostObject() {
    std::shared_ptr<BorgJsiHost> h;
    {
        std::lock_guard<std::mutex> g(hostMu_);
        h.swap(host_);
    }
    if (h) h->setListener(nullptr);
}

std::shared_ptr<BorgJsiHost> BorgNativeClientHostObject::host() {
    std::lock_guard<std::mutex> g(hostMu_);
    return host_;
}

int BorgNativeClientHostObject::notifyNetworkChange() {
    std::shared_ptr<BorgJsiHost> h = host();
    return h ? h->notifyNetworkChange() : BORG_CLIENT_ERR_STATE;
}

std::shared_ptr<BorgJsiHost> BorgNativeClientHostObject::requireHost(jsi::Runtime &rt, const std::string &method) {
    std::shared_ptr<BorgJsiHost> h = host();
    if (!h) fail(rt, method, "not configured; call configure() first");
    return h;
}

std::vector<jsi::PropNameID> BorgNativeClientHostObject::getPropertyNames(jsi::Runtime &rt) {
    std::vector<jsi::PropNameID> names;
    for (const char *m : kMethods) names.push_back(jsi::PropNameID::forAscii(rt, m));
    return names;
}

void BorgNativeClientHostObject::set(jsi::Runtime &rt, const jsi::PropNameID &name, const jsi::Value &) {
    fail(rt, name.utf8(rt), "property is read-only");
}

jsi::Value BorgNativeClientHostObject::get(jsi::Runtime &rt, const jsi::PropNameID &propName) {
    std::string name = propName.utf8(rt);
    unsigned params = 0;
    bool known = false;
    for (const char *m : kMethods)
        if (name == m) known = true;
    if (!known) return jsi::Value::undefined();
    if (name == "setRoute" || name == "requestSnapshot") params = 2;
    if (name == "enqueueCommand" || name == "subscribe" || name == "openPushWake") params = 3;
    if (name == "generateIdentity") params = 2;
    if (name == "configure" || name == "unsubscribe" || name == "cachedBlocks" || name == "setListener" ||
        name == "decodePairingUri")
        params = 1;
    std::weak_ptr<BorgNativeClientHostObject> weak = shared_from_this();
    return jsi::Function::createFromHostFunction(
        rt, propName, params,
        [weak, name](jsi::Runtime &r, const jsi::Value &, const jsi::Value *args, size_t count) -> jsi::Value {
            std::shared_ptr<BorgNativeClientHostObject> self = weak.lock();
            if (!self) fail(r, name, "native client was released");
            return self->call(r, name, args, count);
        });
}

jsi::Value BorgNativeClientHostObject::configure(jsi::Runtime &rt, const jsi::Value &v) {
    const std::string m = "configure";
    if (!v.isObject()) fail(rt, m, "config must be an object");
    jsi::Object o = v.getObject(rt);
    HostConfig cfg;
    cfg.dbPath = has(rt, o, "dbPath") ? optStr(rt, o, "dbPath") : defaultDbPath_;
    cfg.identityPrivate = optBytes(rt, o, "identityPrivate");
    cfg.serverIdentityPublic = optBytes(rt, o, "serverIdentityPublic");
    cfg.hostId = optBytes(rt, o, "hostId");
    cfg.rootPubkeySha256 = optBytes(rt, o, "rootPubkeySha256");
    cfg.rootPublic = optBytes(rt, o, "rootPublic");
    cfg.serverCertSig = optBytes(rt, o, "serverCertSig");
    cfg.psk = optBytes(rt, o, "psk");
    cfg.clientVersion = optStr(rt, o, "clientVersion");
    cfg.deviceName = optStr(rt, o, "deviceName");
    cfg.caFile = optStr(rt, o, "caFile");
#if defined(__APPLE__)
    cfg.platform = BORG_PLATFORM_IOS;
#elif defined(__ANDROID__)
    cfg.platform = BORG_PLATFORM_ANDROID;
#endif
    if (has(rt, o, "platform")) cfg.platform = (uint16_t)optU32(rt, o, "platform");
    cfg.suite = (uint16_t)optU32(rt, o, "suite");
    cfg.connectTimeoutMs = optU32(rt, o, "connectTimeoutMs");
    cfg.backoffBaseMs = optU32(rt, o, "backoffBaseMs");
    cfg.backoffMaxMs = optU32(rt, o, "backoffMaxMs");
    cfg.dpopTtlMs = optU32(rt, o, "dpopTtlMs");
    cfg.renderCaps = optU32(rt, o, "renderCaps");
    if (has(rt, o, "jitterSeed") && !parseU64(optStr(rt, o, "jitterSeed"), cfg.jitterSeed))
        return jsi::Value((double)BORG_CLIENT_ERR_ARG);
    if (has(rt, o, "relayHostIdHex")) {
        Id16 id{};
        if (!parseHexId(optStr(rt, o, "relayHostIdHex"), id)) return jsi::Value((double)BORG_CLIENT_ERR_ARG);
        cfg.relayHostId.assign(id.begin(), id.end());
    }
    if (has(rt, o, "pairingUri")) {
        PairingInfo info;
        int rc = decodePairingUri(optStr(rt, o, "pairingUri"), info);
        if (!rc) rc = applyPairing(info, cfg);
        if (rc) return jsi::Value((double)rc);
    }
    if (has(rt, o, "routes")) {
        jsi::Value rv = o.getProperty(rt, "routes");
        if (!rv.isObject() || !rv.getObject(rt).isArray(rt)) fail(rt, m, "routes must be an array");
        jsi::Array routes = rv.getObject(rt).getArray(rt);
        for (size_t i = 0, n = routes.size(rt); i < n; i++) {
            jsi::Value ev = routes.getValueAtIndex(rt, i);
            if (!ev.isObject()) fail(rt, m, "routes[] entries must be objects");
            jsi::Object e = ev.getObject(rt);
            uint32_t route = u32Arg(rt, m, e.getProperty(rt, "route"), "route");
            if (route >= BORG_ROUTE_COUNT) return jsi::Value((double)BORG_CLIENT_ERR_ARG);
            RouteEndpoint ep = cfg.routes[route];
            if (has(rt, e, "url")) {
                if (!parseRelayUrl(optStr(rt, e, "url"), ep)) return jsi::Value((double)BORG_CLIENT_ERR_ARG);
            } else {
                ep.host = optStr(rt, e, "host");
                uint32_t port = u32Arg(rt, m, e.getProperty(rt, "port"), "port");
                if (port == 0 || port > 65535) return jsi::Value((double)BORG_CLIENT_ERR_ARG);
                ep.port = (uint16_t)port;
            }
            if (has(rt, e, "sni")) ep.sni = optStr(rt, e, "sni");
            if (has(rt, e, "caFile")) ep.caFile = optStr(rt, e, "caFile");
            if (has(rt, e, "tls")) ep.tls = boolArg(rt, m, e.getProperty(rt, "tls"), "tls");
            if (has(rt, e, "websocket"))
                ep.mode = boolArg(rt, m, e.getProperty(rt, "websocket"), "websocket") ? RelayMode::WebSocket
                                                                                      : RelayMode::Tcp;
            if (has(rt, e, "path")) ep.wsPath = optStr(rt, e, "path");
            if (!ep.valid()) return jsi::Value((double)BORG_CLIENT_ERR_ARG);
            cfg.routes[route] = ep;
            cfg.routeEnabled[route] =
                has(rt, e, "enabled") ? boolArg(rt, m, e.getProperty(rt, "enabled"), "enabled") : true;
        }
    }
    // Replace any previous engine first: it holds the SQLite cache this one may reopen.
    {
        std::shared_ptr<BorgJsiHost> old;
        {
            std::lock_guard<std::mutex> g(hostMu_);
            old.swap(host_);
        }
        if (old) old->setListener(nullptr);
    }
    std::unique_ptr<BorgJsiHost> created;
    int rc = BorgJsiHost::create(cfg, created);
    if (!cfg.psk.empty()) std::memset(cfg.psk.data(), 0, cfg.psk.size());
    if (!cfg.identityPrivate.empty()) std::memset(cfg.identityPrivate.data(), 0, cfg.identityPrivate.size());
    if (rc) return jsi::Value((double)rc);
    std::shared_ptr<BorgJsiHost> h(std::move(created));
    std::weak_ptr<Listener> weakListener = listener_;
    std::shared_ptr<react::CallInvoker> invoker = invoker_;
    h->setListener([weakListener, invoker](const NativeEvent &e) {
        auto ev = std::make_shared<NativeEvent>(e);
        invoker->invokeAsync([weakListener, ev](jsi::Runtime &r) {
            std::shared_ptr<Listener> l = weakListener.lock();
            std::shared_ptr<jsi::Function> fn = l ? l->fn : nullptr;
            if (!fn) return;
            jsi::Value arg = eventToJs(r, *ev);
            fn->call(r, &arg, 1);
        });
    });
    {
        std::lock_guard<std::mutex> g(hostMu_);
        host_ = std::move(h);
    }
    return jsi::Value((double)BORG_CLIENT_OK);
}

jsi::Value BorgNativeClientHostObject::call(jsi::Runtime &rt, const std::string &m, const jsi::Value *args,
                                            size_t count) {
    const jsi::Value &a0 = arg(args, count, 0), &a1 = arg(args, count, 1), &a2 = arg(args, count, 2);
    if (m == "configure") return configure(rt, a0);
    if (m == "setListener") {
        if (a0.isNull() || a0.isUndefined()) {
            listener_->fn.reset();
        } else {
            if (!a0.isObject() || !a0.getObject(rt).isFunction(rt)) fail(rt, m, "listener must be a function or null");
            listener_->fn = std::make_shared<jsi::Function>(a0.getObject(rt).getFunction(rt));
        }
        return jsi::Value::undefined();
    }
    if (m == "decodePairingUri") {
        PairingInfo info;
        int rc = decodePairingUri(strArg(rt, m, a0, "uri"), info);
        if (rc) fail(rt, m, std::string(borg_push_strerror(rc)) + " (" + std::to_string(rc) + ")");
        jsi::Object o(rt);
        o.setProperty(rt, "version", jsi::Value((double)info.version));
        o.setProperty(rt, "suite", jsi::Value((double)info.suite));
        o.setProperty(rt, "hostIdHex", str(rt, hexId(info.hostId.data())));
        std::string root;
        for (size_t i = 0; i < 32; i += 16) root += hexId(info.rootPubkeySha256.data() + i);
        o.setProperty(rt, "rootPubkeySha256Hex", str(rt, root));
        o.setProperty(rt, "psk", buffer(rt, std::vector<uint8_t>(info.psk.begin(), info.psk.end())));
        o.setProperty(rt, "expiresMs", dec(rt, info.expiresMs));
        o.setProperty(rt, "relayUrl", str(rt, info.relayUrl));
        o.setProperty(rt, "lanHint", str(rt, info.lanHint));
        o.setProperty(rt, "tailscaleHint", str(rt, info.tailscaleHint));
        o.setProperty(rt, "hostLabel", str(rt, info.hostLabel));
        return jsi::Value(std::move(o));
    }
    if (m == "generateIdentity") {
        uint32_t suite = a0.isUndefined() ? BORG_SUITE_STANDARD : u32Arg(rt, m, a0, "suite");
        if (suite != BORG_SUITE_STANDARD && suite != BORG_SUITE_HIGH)
            fail(rt, m, "suite must be BORG_SUITE_STANDARD (1) or BORG_SUITE_HIGH (2)");
        bool hasDevice = !a1.isUndefined() && !a1.isNull();
        Id16 device{};
        if (hasDevice && !parseHexId(strArg(rt, m, a1, "deviceIdHex"), device))
            fail(rt, m, "deviceIdHex must be 32 hex chars");
        BorgIdentity *id = nullptr;
        int rc = borg_identity_generate((uint16_t)suite, hasDevice ? device.data() : nullptr, &id);
        if (rc) fail(rt, m, std::string(borg_crypto_strerror(rc)) + " (" + std::to_string(rc) + ")");
        uint8_t priv[BORG_IDENTITY_PRIVATE_LEN];
        std::vector<uint8_t> pub(BORG_IDENTITY_PUBLIC_MAX_LEN);
        uint8_t dev[BORG_DEVICE_ID_LEN];
        size_t privLen = 0, pubLen = 0;
        rc = borg_identity_serialize_private(id, priv, sizeof(priv), &privLen);
        if (!rc) rc = borg_identity_serialize_public(id, pub.data(), pub.size(), &pubLen);
        if (!rc) rc = borg_identity_device_id(id, dev);
        borg_identity_free(id);
        std::vector<uint8_t> privOut;
        if (!rc) privOut.assign(priv, priv + privLen);
        OPENSSL_cleanse(priv, sizeof(priv));
        if (rc) fail(rt, m, std::string(borg_crypto_strerror(rc)) + " (" + std::to_string(rc) + ")");
        pub.resize(pubLen);
        jsi::Object o(rt);
        o.setProperty(rt, "identityPrivate", buffer(rt, std::move(privOut), true));
        o.setProperty(rt, "identityPublic", buffer(rt, std::move(pub)));
        o.setProperty(rt, "deviceIdHex", str(rt, hexId(dev)));
        return jsi::Value(std::move(o));
    }
    if (m == "openPushWake") {
        std::vector<uint8_t> psk = bytesArg(rt, m, a0, "psk");
        Id16 device{};
        if (psk.size() != BORG_PUSH_PSK_LEN) fail(rt, m, "psk must be 32 bytes");
        if (!parseHexId(strArg(rt, m, a1, "deviceIdHex"), device)) fail(rt, m, "deviceIdHex must be 32 hex chars");
        BorgPushWakePayload p;
        int rc = a2.isString() ? openPushWakeB64(psk.data(), device.data(), a2.getString(rt).utf8(rt), p)
                               : [&] {
                                     std::vector<uint8_t> blob = bytesArg(rt, m, a2, "blob");
                                     return openPushWake(psk.data(), device.data(), blob.data(), blob.size(), p);
                                 }();
        std::memset(psk.data(), 0, psk.size());
        if (rc) fail(rt, m, std::string(borg_push_strerror(rc)) + " (" + std::to_string(rc) + ")");
        jsi::Object o(rt);
        o.setProperty(rt, "version", jsi::Value((double)p.version));
        o.setProperty(rt, "kind", jsi::Value((double)p.kind));
        o.setProperty(rt, "priority", jsi::Value((double)p.priority));
        o.setProperty(rt, "hostIdHex", str(rt, hexId(p.host_id)));
        o.setProperty(rt, "sessionIdHex", str(rt, allZero(p.session_id, 16) ? std::string() : hexId(p.session_id)));
        o.setProperty(rt, "seq", dec(rt, p.seq));
        o.setProperty(rt, "approvalId", dec(rt, p.approval_id));
        o.setProperty(rt, "createdMs", dec(rt, p.created_ms));
        return jsi::Value(std::move(o));
    }
    if (m == "stop") {
        std::shared_ptr<BorgJsiHost> h = host();
        if (h) h->stop();
        return jsi::Value::undefined();
    }
    std::shared_ptr<BorgJsiHost> h = requireHost(rt, m);
    if (m == "start" || m == "notifyNetworkChange") {
        int rc = m == "start" ? h->start() : h->notifyNetworkChange();
        // start() while already running is a no-op for JS callers.
        if (rc < 0 && !(m == "start" && rc == BORG_CLIENT_ERR_STATE))
            fail(rt, m, std::string(borg_client_strerror(rc)) + " (" + std::to_string(rc) + ")");
        return jsi::Value::undefined();
    }
    if (m == "setRoute")
        return jsi::Value((double)h->setRoute(u32Arg(rt, m, a0, "route"), boolArg(rt, m, a1, "enabled")));
    if (m == "enqueueCommand") {
        uint32_t kind = u32Arg(rt, m, a0, "kind");
        std::string idHex = strArg(rt, m, a1, "clientCmdIdHex");
        std::vector<uint8_t> capnp = bytesArg(rt, m, a2, "capnp");
        Id16 id{};
        if (!idHex.empty() && !parseHexId(idHex, id)) return jsi::Value((double)BORG_CLIENT_ERR_ARG);
        return jsi::Value(
            (double)h->enqueueCommand(kind, idHex.empty() ? nullptr : id.data(), capnp.data(), capnp.size()));
    }
    if (m == "stats") {
        HostStats s;
        int rc = h->stats(s);
        if (rc) fail(rt, m, std::string(borg_client_strerror(rc)) + " (" + std::to_string(rc) + ")");
        jsi::Object o(rt);
        o.setProperty(rt, "framesTx", numbers4(rt, s.framesTx));
        o.setProperty(rt, "framesRx", numbers4(rt, s.framesRx));
        o.setProperty(rt, "bytesQueued", numbers4(rt, s.bytesQueued));
        o.setProperty(rt, "deltasApplied", jsi::Value((double)s.deltasApplied));
        o.setProperty(rt, "snapshotsApplied", jsi::Value((double)s.snapshotsApplied));
        o.setProperty(rt, "resyncs", jsi::Value((double)s.resyncs));
        o.setProperty(rt, "srttMs", jsi::Value((double)s.srttMs));
        o.setProperty(rt, "outboxCount", jsi::Value((double)s.outboxCount));
        return jsi::Value(std::move(o));
    }
    if (m == "cachedSessions") {
        std::vector<CachedSession> v;
        int rc = h->cachedSessions(v);
        if (rc) fail(rt, m, std::string(borg_client_strerror(rc)) + " (" + std::to_string(rc) + ")");
        jsi::Array a(rt, v.size());
        for (size_t i = 0; i < v.size(); i++) a.setValueAtIndex(rt, i, sessionToJs(rt, v[i]));
        return jsi::Value(std::move(a));
    }
    Id16 sid{};
    bool sidOk = parseHexId(strArg(rt, m, a0, "sessionIdHex"), sid);
    if (m == "subscribe") {
        bool want = boolArg(rt, m, a1, "wantSnapshot");
        uint64_t from = 0;
        if (!sidOk || !parseU64(strArg(rt, m, a2, "fromSeq"), from)) return jsi::Value((double)BORG_CLIENT_ERR_ARG);
        return jsi::Value((double)h->subscribe(sid.data(), want, from));
    }
    if (m == "unsubscribe") return jsi::Value((double)(sidOk ? h->unsubscribe(sid.data()) : BORG_CLIENT_ERR_ARG));
    if (m == "requestSnapshot") {
        uint64_t from = 0;
        if (!sidOk || !parseU64(strArg(rt, m, a1, "fromSeq"), from)) return jsi::Value((double)BORG_CLIENT_ERR_ARG);
        return jsi::Value((double)h->requestSnapshot(sid.data(), from));
    }
    if (m == "cachedBlocks") {
        if (!sidOk) fail(rt, m, "sessionIdHex must be 32 hex chars");
        CachedBlocks cb;
        int rc = h->cachedBlocks(sid.data(), cb);
        if (rc) fail(rt, m, std::string(borg_client_strerror(rc)) + " (" + std::to_string(rc) + ")");
        jsi::Array blocks(rt, cb.blocks.size());
        for (size_t i = 0; i < cb.blocks.size(); i++) {
            jsi::Object b(rt);
            b.setProperty(rt, "blockId", dec(rt, cb.blocks[i].blockId));
            b.setProperty(rt, "seq", dec(rt, cb.blocks[i].seq));
            b.setProperty(rt, "blockCapnp", buffer(rt, std::move(cb.blocks[i].block)));
            blocks.setValueAtIndex(rt, i, std::move(b));
        }
        jsi::Object o(rt);
        o.setProperty(rt, "lastAppliedSeq", dec(rt, cb.lastAppliedSeq));
        o.setProperty(rt, "blocks", std::move(blocks));
        return jsi::Value(std::move(o));
    }
    fail(rt, m, "unknown method");
}

std::shared_ptr<BorgNativeClientHostObject> install(jsi::Runtime &rt, std::shared_ptr<react::CallInvoker> invoker,
                                                    std::string defaultDbPath) {
    auto ho = std::make_shared<BorgNativeClientHostObject>(std::move(invoker), std::move(defaultDbPath));
    rt.global().setProperty(rt, "__borgNativeClient", jsi::Object::createFromHostObject(rt, ho));
    return ho;
}

}  // namespace rn
}  // namespace borg

#endif  // BORG_HAS_RN_JSI
