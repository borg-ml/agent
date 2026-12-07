// test_borg_jsi_host.cpp - Linux end-to-end test of BorgJsiHost and the JSI binding.
//
// Everything is real except the JavaScript engine: the binding runs against the mock jsi/jsi.h in
// test/jsi_mock, and this thread plays the JS thread by draining the mock react::CallInvoker.
// A mock borgd (its own thread) serves two loopback listeners with borg_tls (TLS 1.3,
// X25519MLKEM768, ML-DSA-65 certificate): "tailscale" (raw stream) and "relay" (HTTP/1.1
// WebSocket upgrade with Authorization: DPoP verified by borg_dpop_verify, RFC 6455 binary
// framing incl. fragmentation and an interleaved ping). Inside, borg_crypto's hybrid PQC 1-RTT
// handshake and AEAD frames carry Borg Protocol v2 Cap'n Proto messages.
#include <ReactCommon/CallInvoker.h>
#include <jsi/jsi.h>

#include <dirent.h>
#include <fcntl.h>
#include <ftw.h>
#include <netinet/in.h>
#include <netinet/tcp.h>
#include <poll.h>
#include <signal.h>
#include <sys/socket.h>
#include <unistd.h>

#include <openssl/evp.h>
#include <openssl/pem.h>
#include <openssl/x509.h>

#include <algorithm>
#include <chrono>
#include <condition_variable>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <deque>
#include <functional>
#include <map>
#include <memory>
#include <mutex>
#include <set>
#include <string>
#include <thread>
#include <vector>

#include "borg_crypto.h"
#include "borg_jsi_binding.h"
#include "borg_jsi_host.h"
#include "borg_proto.h"
#include "borg_push.h"
#include "borg_tls.h"

namespace jsi = facebook::jsi;
namespace react = facebook::react;
using Bytes = std::vector<uint8_t>;

#define CHECK(cond)                                                                  \
    do {                                                                             \
        if (!(cond)) {                                                               \
            std::fprintf(stderr, "%s:%d: CHECK failed: %s\n", __FILE__, __LINE__, #cond); \
            std::fflush(stderr);                                                     \
            _exit(1);                                                                \
        }                                                                            \
    } while (0)
#define OK(expr)                                                                     \
    do {                                                                             \
        long rc_ = (long)(expr);                                                     \
        if (rc_ != 0) {                                                              \
            std::fprintf(stderr, "%s:%d: %s = %ld\n", __FILE__, __LINE__, #expr, rc_); \
            std::fflush(stderr);                                                     \
            _exit(1);                                                                \
        }                                                                            \
    } while (0)

static std::string g_tmp;

static uint64_t epochMs() {
    return (uint64_t)std::chrono::duration_cast<std::chrono::milliseconds>(
               std::chrono::system_clock::now().time_since_epoch())
        .count();
}

static std::string hex(const uint8_t *p, size_t n) {
    std::string s;
    char b[3];
    for (size_t i = 0; i < n; i++) {
        std::snprintf(b, sizeof(b), "%02x", p[i]);
        s += b;
    }
    return s;
}

static int countThreads() {
    DIR *d = opendir("/proc/self/task");
    CHECK(d);
    int n = 0;
    while (dirent *e = readdir(d))
        if (e->d_name[0] != '.') n++;
    closedir(d);
    return n;
}

// Linux clears CLONE_CHILD_CLEARTID (waking pthread_join) slightly before release_task() unlinks
// /proc/self/task/<tid>, so wait briefly after join() before declaring a thread leak.
static bool waitThreadCount(int expected, int timeoutMs = 500) {
    const auto deadline = std::chrono::steady_clock::now() + std::chrono::milliseconds(timeoutMs);
    for (;;) {
        if (countThreads() == expected) return true;
        if (std::chrono::steady_clock::now() >= deadline) return false;
        std::this_thread::sleep_for(std::chrono::milliseconds(1));
    }
}

static Bytes finish(BorgBuilder &b, uint8_t kind) {
    const uint8_t *p = nullptr;
    size_t n = 0;
    OK(borg_builder_finish(&b, kind, &p, &n));
    Bytes v(p, p + n);
    borg_builder_free(&b);
    return v;
}

static std::string blockText(const uint8_t *p, size_t n) {
    BorgMsg m;
    if (borg_msg_init(&m, p, n) || borg_msg_validate(&m, &borg_render_block_desc)) return "<invalid>";
    BorgRenderBlock rb = {borg_msg_root(&m)};
    if (borg_render_block_which(rb) != BORG_RENDER_BLOCK_MARKDOWN) return "<not markdown>";
    BorgText t = borg_markdown_text(borg_render_block_markdown(rb));
    return std::string(t.ptr, t.len);
}

// ---------------------------------------------------------------------------- keys

struct Keys {
    Bytes clientPriv, clientPub, serverPub, rootPub, serverSig, psk;
    uint8_t deviceId[16];
    uint8_t hostId[16];
    BorgIdentity *server = nullptr;
    BorgIdentity *clientPubId = nullptr;

    Keys() {
        BorgRootKey *root;
        BorgIdentity *client;
        uint8_t buf[BORG_IDENTITY_PUBLIC_MAX_LEN];
        size_t n = 0;
        OK(borg_root_generate(&root));
        rootPub.resize(BORG_ROOT_PUBLIC_KEY_LEN);
        OK(borg_root_export_public(root, rootPub.data(), rootPub.size(), &n));
        rootPub.resize(n);
        OK(borg_identity_generate(BORG_SUITE_STANDARD, nullptr, &server));
        OK(borg_identity_generate(BORG_SUITE_STANDARD, nullptr, &client));
        OK(borg_identity_serialize_private(client, buf, sizeof(buf), &n));
        clientPriv.assign(buf, buf + n);
        OK(borg_identity_serialize_public(client, buf, sizeof(buf), &n));
        clientPub.assign(buf, buf + n);
        OK(borg_identity_device_id(client, deviceId));
        OK(borg_identity_serialize_public(server, buf, sizeof(buf), &n));
        serverPub.assign(buf, buf + n);
        borg_identity_free(client);
        serverSig.resize(BORG_ROOT_CERT_SIG_LEN);
        OK(borg_root_sign_cert(root, serverPub.data(), serverPub.size(), serverSig.data(), serverSig.size(), &n));
        serverSig.resize(n);
        borg_root_free(root);
        OK(borg_identity_deserialize_public(clientPub.data(), clientPub.size(), &clientPubId));
        psk.resize(BORG_PSK_LEN);
        OK(borg_psk_generate(psk.data()));
        OK(borg_identity_device_id(server, hostId));  // the pairing QR's host id is borgd's device id
    }
    ~Keys() {
        borg_identity_free(server);
        borg_identity_free(clientPubId);
    }
};

// ---------------------------------------------------------------------------- mock borgd

static int listenOn(uint16_t port) {
    int fd = socket(AF_INET, SOCK_STREAM | SOCK_CLOEXEC | SOCK_NONBLOCK, 0);
    CHECK(fd >= 0);
    int one = 1;
    setsockopt(fd, SOL_SOCKET, SO_REUSEADDR, &one, sizeof(one));
    sockaddr_in a;
    std::memset(&a, 0, sizeof(a));
    a.sin_family = AF_INET;
    a.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    a.sin_port = htons(port);
    CHECK(bind(fd, (sockaddr *)&a, sizeof(a)) == 0 && listen(fd, 8) == 0);
    return fd;
}

static uint16_t portOf(int fd) {
    sockaddr_in a;
    socklen_t al = sizeof(a);
    CHECK(getsockname(fd, (sockaddr *)&a, &al) == 0);
    return ntohs(a.sin_port);
}

struct SConn {
    int fd = -1;
    BorgTlsConn *tls = nullptr;
    bool ws = false, tlsDone = false, upgraded = false, dead = false, closeAfterFlush = false;
    bool fragmentNext = true;
    Bytes raw;   // ws: unparsed HTTP / frames
    Bytes rx;    // Borg stream (handshake records, AEAD frames)
    Bytes wire;  // TLS plaintext to write
    BorgHandshake *hs = nullptr;
    BorgAeadChannel *ch = nullptr;
    int stage = 0;  // 0 ClientHello, 1 ClientFinish, 2 frames
    bool subscribed = false;
};

class MockBorgd {
  public:
    struct Entry {
        uint64_t seq, id;
        std::string text;
    };

    // Everything below is guarded by m (the server thread holds it while it works).
    std::mutex m;
    uint8_t sid[16];
    std::vector<Entry> journal;
    std::set<std::string> cmds;
    std::vector<std::string> prompts;
    int hellos = 0, helloResume = 0, subscribes = 0, tsAccepts = 0, relayAccepts = 0, dpopOk = 0, dpopBad = 0;
    int wsPongs = 0, acks = 0, dups = 0, unmasked = 0;
    int pairingHellos = 0, pairTickets = 0;  // first-contact handshakes / relay upgrades admitted by ticket
    uint16_t hsFlags = 0;                    // flags of the last ClientHello
    bool tokenMatched = false;
    Bytes approvalToken;
    std::string tlsInfo, wsPath, authScheme, wsProtocol;
    uint16_t tsPort = 0, relayPort = 0;

    MockBorgd(const Keys &k, BorgTlsServerCtx *sctx) : k_(k), sctx_(sctx) {
        OK(borg_random_bytes(sid, 16));
        OK(borg_jti_cache_new(1024, &jti_));
        tsL_ = listenOn(0);
        relayL_ = listenOn(0);
        tsPort = portOf(tsL_);
        relayPort = portOf(relayL_);
        int p[2];
        CHECK(pipe2(p, O_CLOEXEC | O_NONBLOCK) == 0);
        wakeR_ = p[0];
        wakeW_ = p[1];
        appendBlock(1, "user: build the app", false);
        appendBlock(2, "assistant: on it", false);
        th_ = std::thread([this] { run(); });
    }

    ~MockBorgd() {
        post([this] { quit_ = true; });
        th_.join();
        for (auto &c : conns_) kill(*c);
        conns_.clear();
        if (tsL_ >= 0) close(tsL_);
        if (relayL_ >= 0) close(relayL_);
        close(wakeR_);
        close(wakeW_);
        borg_jti_cache_free(jti_);
        borg_identity_free(paired_);
    }

    void post(std::function<void()> f) {
        {
            std::lock_guard<std::mutex> g(m);
            posts_.push_back(std::move(f));
        }
        char b = 1;
        CHECK(write(wakeW_, &b, 1) == 1);
    }
    template <class F>
    auto query(F f) {
        std::lock_guard<std::mutex> g(m);
        return f();
    }

    // --- server-thread actions (call inside post())
    uint64_t head() const { return journal.empty() ? 0 : journal.back().seq; }

    uint64_t appendBlock(uint64_t id, const std::string &text, bool live) {
        uint64_t seq = head() + 1;
        journal.push_back(Entry{seq, id, text});
        if (live)
            for (auto &c : conns_)
                if (c->stage == 2 && c->subscribed) send(*c, BORG_KIND_RENDER_BLOCK_COMMIT, commitMsg(journal.back()));
        return seq;
    }

    uint64_t appendDelta(uint64_t id, const std::string &suffix) {
        std::string text = current(id) + suffix;
        uint64_t seq = head() + 1;
        journal.push_back(Entry{seq, id, text});
        BorgBuilder b;
        borg_builder_init(&b, nullptr, 0);
        BorgRenderBlockDeltaBuilder d = borg_render_block_delta_init_root(&b);
        borg_render_block_delta_set_session_id(d, sid, 16);
        borg_render_block_delta_set_block_id(d, id);
        borg_render_block_delta_set_seq(d, seq);
        borg_render_block_delta_set_op(d, BORG_DELTA_OP_APPEND_TEXT);
        borg_render_block_delta_set_text(d, suffix.data(), suffix.size());
        Bytes msg = finish(b, BORG_KIND_RENDER_BLOCK_DELTA);
        for (auto &c : conns_)
            if (c->stage == 2 && c->subscribed) send(*c, BORG_KIND_RENDER_BLOCK_DELTA, msg);
        return seq;
    }

    std::string current(uint64_t id) const {
        std::string t;
        for (auto &e : journal)
            if (e.id == id) t = e.text;
        return t;
    }

    std::map<uint64_t, Entry> folded() const {
        std::map<uint64_t, Entry> out;
        for (auto &e : journal) out[e.id] = e;
        return out;
    }

    void requestApproval(const uint8_t approvalId[16]) {
        approvalToken.resize(32);
        OK(borg_random_bytes(approvalToken.data(), approvalToken.size()));
        BorgBuilder b;
        borg_builder_init(&b, nullptr, 0);
        BorgApprovalRequestedBuilder r = borg_approval_requested_init_root(&b);
        borg_approval_requested_set_session_id(r, sid, 16);
        borg_approval_requested_set_approval_id(r, approvalId, 16);
        borg_approval_requested_set_turn_id(r, 1);
        borg_approval_requested_set_title(r, "run make", 8);
        borg_approval_requested_set_detail(r, "make -j8", 8);
        borg_approval_requested_set_risk(r, BORG_RISK_LEVEL_MEDIUM);
        borg_approval_requested_set_confirmation_token(r, approvalToken.data(), approvalToken.size());
        borg_approval_requested_set_expires_at_ms(r, epochMs() + 60000);
        Bytes msg = finish(b, BORG_KIND_APPROVAL_REQUESTED);
        for (auto &c : conns_)
            if (c->stage == 2) send(*c, BORG_KIND_APPROVAL_REQUESTED, msg);
    }

    // Link drop: every connection is reset and both listeners refuse new ones.
    void goDark() {
        for (auto &c : conns_) kill(*c);
        conns_.clear();
        close(tsL_);
        close(relayL_);
        tsL_ = relayL_ = -1;
    }
    void reopenRelay() { relayL_ = listenOn(relayPort); }

  private:
    const Keys &k_;
    BorgTlsServerCtx *sctx_;
    BorgJtiCache *jti_ = nullptr;
    int tsL_ = -1, relayL_ = -1, wakeR_ = -1, wakeW_ = -1;
    bool quit_ = false;
    std::thread th_;
    std::deque<std::function<void()>> posts_;
    std::vector<std::unique_ptr<SConn>> conns_;
    BorgIdentity *paired_ = nullptr;  // device identity learned by first-contact pairing

    const BorgIdentity *client() const { return paired_ ? paired_ : k_.clientPubId; }

    Bytes commitMsg(const Entry &e) {
        BorgBuilder b;
        borg_builder_init(&b, nullptr, 0);
        BorgRenderBlockCommitBuilder r = borg_render_block_commit_init_root(&b);
        borg_render_block_commit_set_session_id(r, sid, 16);
        borg_render_block_commit_set_block_id(r, e.id);
        borg_render_block_commit_set_seq(r, e.seq);
        borg_render_block_commit_set_turn_id(r, 1);
        BorgMarkdownBuilder md = borg_render_block_init_markdown(borg_render_block_commit_init_block(r));
        borg_markdown_set_text(md, e.text.data(), e.text.size());
        return finish(b, BORG_KIND_RENDER_BLOCK_COMMIT);
    }

    void kill(SConn &c) {
        borg_tls_free(c.tls);
        c.tls = nullptr;
        if (c.fd >= 0) close(c.fd);
        c.fd = -1;
        borg_handshake_free(c.hs);
        c.hs = nullptr;
        borg_aead_free(c.ch);
        c.ch = nullptr;
        c.dead = true;
    }

    void wsFrame(SConn &c, uint8_t op, bool fin, const uint8_t *p, size_t n) {
        uint8_t h[10];
        size_t hl = 0;
        h[hl++] = (uint8_t)((fin ? 0x80 : 0) | op);
        if (n < 126) {
            h[hl++] = (uint8_t)n;
        } else if (n <= 0xFFFF) {
            h[hl++] = 126;
            h[hl++] = (uint8_t)(n >> 8);
            h[hl++] = (uint8_t)n;
        } else {
            h[hl++] = 127;
            for (int i = 7; i >= 0; i--) h[hl++] = (uint8_t)((uint64_t)n >> (8 * i));
        }
        c.wire.insert(c.wire.end(), h, h + hl);
        c.wire.insert(c.wire.end(), p, p + n);
    }

    // One Borg wire unit; over WebSocket the first one is fragmented around a ping.
    void unit(SConn &c, const uint8_t *p, size_t n) {
        if (!c.ws) {
            c.wire.insert(c.wire.end(), p, p + n);
            return;
        }
        if (c.fragmentNext && n >= 2) {
            c.fragmentNext = false;
            wsFrame(c, 0x2, false, p, n / 2);
            wsFrame(c, 0x9, true, (const uint8_t *)"borg-ping", 9);
            wsFrame(c, 0x0, true, p + n / 2, n - n / 2);
            return;
        }
        wsFrame(c, 0x2, true, p, n);
    }

    void send(SConn &c, uint8_t kind, const Bytes &msg) {
        const BorgMessageInfo *info = borg_message_info(kind);
        CHECK(info && info->direction == BORG_DIRECTION_DAEMON_TO_CLIENT && c.ch);
        Bytes w(msg.size() + BORG_FRAME_OVERHEAD);
        size_t wl = 0;
        OK(borg_aead_seal(c.ch, info->lane, kind, 0, 0, msg.data(), msg.size(), w.data(), w.size(), &wl));
        unit(c, w.data(), wl);
    }

    void ack(SConn &c, const uint8_t *id, bool dup) {
        BorgBuilder b;
        borg_builder_init(&b, nullptr, 0);
        BorgCommandAckBuilder a = borg_command_ack_init_root(&b);
        borg_command_ack_set_client_cmd_id(a, id, 16);
        borg_command_ack_set_status(a, dup ? BORG_ACK_STATUS_DUPLICATE : BORG_ACK_STATUS_ACCEPTED);
        borg_command_ack_set_applied_seq(a, head());
        send(c, BORG_KIND_COMMAND_ACK, finish(b, BORG_KIND_COMMAND_ACK));
        acks++;
    }

    void snapshot(SConn &c, uint64_t from) {
        static uint32_t snapId = 0;
        std::vector<Entry> blocks;
        for (auto &kv : folded())
            if (kv.second.seq > from) blocks.push_back(kv.second);
        uint32_t id = ++snapId;
        BorgBuilder b;
        borg_builder_init(&b, nullptr, 0);
        BorgSnapshotBeginBuilder sb = borg_snapshot_begin_init_root(&b);
        borg_snapshot_begin_set_session_id(sb, sid, 16);
        borg_snapshot_begin_set_snapshot_id(sb, id);
        borg_snapshot_begin_set_block_count(sb, (uint32_t)blocks.size());
        borg_snapshot_begin_set_base_seq(sb, from);
        send(c, BORG_KIND_SNAPSHOT_BEGIN, finish(b, BORG_KIND_SNAPSHOT_BEGIN));
        for (size_t i = 0; i < blocks.size(); i++) {
            borg_builder_init(&b, nullptr, 0);
            BorgSnapshotChunkBuilder ch = borg_snapshot_chunk_init_root(&b);
            borg_snapshot_chunk_set_session_id(ch, sid, 16);
            borg_snapshot_chunk_set_snapshot_id(ch, id);
            borg_snapshot_chunk_set_index(ch, (uint32_t)i);
            borg_snapshot_chunk_set_block_id(ch, blocks[i].id);
            borg_snapshot_chunk_set_seq(ch, blocks[i].seq);
            BorgMarkdownBuilder md = borg_render_block_init_markdown(borg_snapshot_chunk_init_block(ch));
            borg_markdown_set_text(md, blocks[i].text.data(), blocks[i].text.size());
            send(c, BORG_KIND_SNAPSHOT_CHUNK, finish(b, BORG_KIND_SNAPSHOT_CHUNK));
        }
        borg_builder_init(&b, nullptr, 0);
        BorgSnapshotEndBuilder se = borg_snapshot_end_init_root(&b);
        borg_snapshot_end_set_session_id(se, sid, 16);
        borg_snapshot_end_set_snapshot_id(se, id);
        borg_snapshot_end_set_last_seq(se, head());
        send(c, BORG_KIND_SNAPSHOT_END, finish(b, BORG_KIND_SNAPSHOT_END));
    }

    void summary(SConn &c) {
        BorgBuilder b;
        borg_builder_init(&b, nullptr, 0);
        BorgSessionSummaryBuilder r = borg_session_summary_init_root(&b);
        borg_session_summary_set_session_id(r, sid, 16);
        borg_session_summary_set_title(r, "build the app", 13);
        borg_session_summary_set_state(r, BORG_TURN_STATE_RUNNING);
        borg_session_summary_set_updated_at_ms(r, epochMs());
        borg_session_summary_set_pending_approvals(r, 1);
        send(c, BORG_KIND_SESSION_SUMMARY, finish(b, BORG_KIND_SESSION_SUMMARY));
    }

    void welcome(SConn &c) {
        BorgBuilder b;
        borg_builder_init(&b, nullptr, 0);
        BorgWelcomeBuilder w = borg_welcome_init_root(&b);
        borg_welcome_set_server_version(w, "borgd-mock/2", 12);
        borg_welcome_set_host_id(w, k_.hostId, 16);
        borg_welcome_set_daemon_epoch(w, 7);
        borg_welcome_set_heartbeat_ms(w, 15000);
        borg_welcome_set_initial_credit_bytes(w, 262144);
        borg_welcome_set_resume_token(w, (const uint8_t *)"mock-resume", 11);
        send(c, BORG_KIND_WELCOME, finish(b, BORG_KIND_WELCOME));
    }

    void frame(SConn &c, const BorgFrameHeader &h, const uint8_t *p, size_t n) {
        CHECK(!(h.flags & BORG_FRAME_FLAG_ZSTD) || h.lane != BORG_LANE_L3_BULK);
        Bytes dz;
        if (h.flags & BORG_FRAME_FLAG_ZSTD) {
            dz.resize(65536);
            size_t dl = 0;
            OK(borg_zstd_decompress(p, n, dz.data(), dz.size(), &dl));
            dz.resize(dl);
            p = dz.data();
            n = dz.size();
        }
        BorgMsg msg;
        OK(borg_decode_frame(&msg, h.kind, h.lane, p, n));
        BorgStruct root = borg_msg_root(&msg);
        switch (h.kind) {
        case BORG_KIND_HELLO: {
            BorgHello r = {root};
            CHECK(borg_hello_proto_min(r) == 2 && borg_hello_platform(r) == BORG_PLATFORM_ANDROID);
            hellos++;
            helloResume += borg_hello_has_resume_token(r);
            welcome(c);
            break;
        }
        case BORG_KIND_PING: {
            BorgPing r = {root};
            BorgBuilder b;
            borg_builder_init(&b, nullptr, 0);
            BorgPongBuilder pb = borg_pong_init_root(&b);
            borg_pong_set_nonce(pb, borg_ping_nonce(r));
            borg_pong_set_echo_sent_at_ms(pb, borg_ping_sent_at_ms(r));
            send(c, BORG_KIND_PONG, finish(b, BORG_KIND_PONG));
            break;
        }
        case BORG_KIND_SUBSCRIBE_SESSION: {
            BorgSubscribeSession r = {root};
            CHECK(!std::memcmp(borg_subscribe_session_session_id(r).ptr, sid, 16));
            subscribes++;
            c.subscribed = true;
            uint64_t from = borg_subscribe_session_has_from_seq(r) ? borg_subscribe_session_from_seq(r) : 0;
            if (borg_subscribe_session_want_snapshot(r)) {
                snapshot(c, from);
            } else {
                for (auto &e : journal)
                    if (e.seq > from) send(c, BORG_KIND_RENDER_BLOCK_COMMIT, commitMsg(e));
            }
            summary(c);
            break;
        }
        case BORG_KIND_SEND_PROMPT: {
            BorgSendPrompt r = {root};
            BorgData id = borg_send_prompt_client_cmd_id(r);
            BorgText t = borg_send_prompt_text(r);
            bool dup = !cmds.insert(hex(id.ptr, 16)).second;
            if (dup) {
                dups++;
            } else {
                prompts.emplace_back(t.ptr, t.len);
                appendBlock(100 + prompts.size(), "assistant: done " + prompts.back(), true);
            }
            ack(c, id.ptr, dup);
            break;
        }
        case BORG_KIND_APPROVE_ACTION: {
            BorgApproveAction r = {root};
            BorgData t = borg_approve_action_confirmation_token(r);
            tokenMatched = t.len == approvalToken.size() && !std::memcmp(t.ptr, approvalToken.data(), t.len) &&
                           borg_approve_action_decision(r) == BORG_APPROVAL_DECISION_APPROVE_ONCE;
            ack(c, borg_approve_action_client_cmd_id(r).ptr, false);
            break;
        }
        case BORG_KIND_UNSUBSCRIBE_SESSION: c.subscribed = false; break;
        default: break;  // GrantCredit, TokenRefresh...
        }
    }

    void feed(SConn &c, const uint8_t *data, size_t len) {
        c.rx.insert(c.rx.end(), data, data + len);
        size_t off = 0;
        static uint8_t pt[65536];
        for (;;) {
            const uint8_t *p = c.rx.data() + off;
            size_t avail = c.rx.size() - off;
            if (c.stage < 2) {
                if (avail < 2) break;
                size_t n = (size_t)(p[0] | (p[1] << 8));
                if (avail < 2 + n) break;
                if (c.stage == 0) {
                    uint16_t suite = 0;
                    uint8_t dev[16], want[16];
                    OK(borg_handshake_peek_client_hello_flags(p + 2, n, &suite, &hsFlags, dev));
                    CHECK(suite == BORG_SUITE_STANDARD);
                    static uint8_t sh[BORG_HANDSHAKE_MAX_PAIRING_MSG_LEN + 2];
                    size_t shl = 0;
                    if (hsFlags == BORG_HS_FLAG_PAIRING) {  // PSK-checked before any KEM or signing work
                        pairingHellos++;
                        OK(borg_handshake_verify_pairing_hello(p + 2, n, k_.psk.data(), nullptr, 0, nullptr));
                        OK(borg_handshake_new_server_pairing(k_.server, k_.rootPub.data(), k_.rootPub.size(),
                                                             k_.serverSig.data(), k_.serverSig.size(), k_.psk.data(),
                                                             &c.hs));
                    } else {
                        OK(borg_identity_device_id(client(), want));
                        CHECK(!std::memcmp(dev, want, 16));
                        OK(borg_handshake_new_server(k_.server, client(), k_.psk.data(), &c.hs));
                    }
                    OK(borg_handshake_server_respond(c.hs, p + 2, n, sh + 2, sizeof(sh) - 2, &shl));
                    sh[0] = (uint8_t)shl;
                    sh[1] = (uint8_t)(shl >> 8);
                    unit(c, sh, shl + 2);
                    c.stage = 1;
                } else {
                    OK(borg_handshake_server_finish(c.hs, p + 2, n, &c.ch));
                    if (hsFlags == BORG_HS_FLAG_PAIRING) {
                        uint8_t pub[BORG_IDENTITY_PUBLIC_MAX_LEN];
                        size_t pl = 0;
                        OK(borg_handshake_export_paired_client(c.hs, pub, sizeof(pub), &pl));
                        borg_identity_free(paired_);
                        paired_ = nullptr;
                        OK(borg_identity_deserialize_public(pub, pl, &paired_));
                    }
                    borg_handshake_free(c.hs);
                    c.hs = nullptr;
                    c.stage = 2;
                }
                off += 2 + n;
            } else {
                if (avail < BORG_FRAME_HEADER_LEN) break;
                size_t n = (size_t)(p[4] | (p[5] << 8)) + BORG_FRAME_OVERHEAD;
                if (avail < n) break;
                BorgFrameHeader h;
                size_t pl = 0;
                OK(borg_aead_open(c.ch, p, n, &h, pt, sizeof(pt), &pl));
                off += n;
                frame(c, h, pt, pl);
            }
        }
        c.rx.erase(c.rx.begin(), c.rx.begin() + (ptrdiff_t)off);
    }

    // HTTP/1.1 upgrade request of the relay leg; verifies the DPoP admission token, or, for a device
    // that is not paired yet (its identity unknown), the pairing ticket proving the QR's PSK.
    void upgrade(SConn &c) {
        static const char crlf2[] = "\r\n\r\n";
        auto end = std::search(c.raw.begin(), c.raw.end(), crlf2, crlf2 + 4);
        if (end == c.raw.end()) return;
        std::string head(c.raw.begin(), end);
        c.raw.erase(c.raw.begin(), end + 4);
        std::map<std::string, std::string> hdr;
        size_t eol = head.find("\r\n");
        std::string reqLine = head.substr(0, eol);
        while (eol != std::string::npos) {
            size_t s = eol + 2;
            eol = head.find("\r\n", s);
            std::string line = head.substr(s, eol == std::string::npos ? std::string::npos : eol - s);
            size_t colon = line.find(':');
            if (colon == std::string::npos) continue;
            std::string name = line.substr(0, colon);
            for (auto &ch : name) ch = (char)std::tolower((unsigned char)ch);
            size_t v = line.find_first_not_of(' ', colon + 1);
            hdr[name] = v == std::string::npos ? "" : line.substr(v);
        }
        wsPath = reqLine.substr(4, reqLine.rfind(' ') - 4);
        wsProtocol = hdr["sec-websocket-protocol"];
        const std::string &auth = hdr["authorization"];
        authScheme = auth.substr(0, auth.find(' '));
        bool ok = reqLine.compare(0, 4, "GET ") == 0 && hdr["upgrade"] == "websocket" &&
                  hdr["sec-websocket-version"] == "13" && !hdr["sec-websocket-key"].empty() && authScheme == "DPoP";
        const std::string &ticket = hdr["x-borg-pair-ticket"];
        if (ok && !ticket.empty()) {
            uint8_t raw[BORG_PAIR_RELAY_TICKET_LEN], dev[16];
            char want[64];
            size_t wl = 0;
            OK(borg_pair_relay_ticket(k_.hostId, k_.psk.data(), raw));
            OK(borg_b64url_encode(raw, sizeof(raw), want, sizeof(want), &wl));
            std::string token = auth.substr(5);
            ok = ticket == std::string(want, wl) && borg_dpop_peek_device_id(token.data(), token.size(), dev) == 0;
            pairTickets += ok;
        } else if (ok) {
            std::string token = auth.substr(5);
            BorgDpopClaims claims;
            uint8_t want[16];
            OK(borg_identity_device_id(client(), want));
            ok = borg_dpop_verify(client(), token.data(), token.size(), k_.hostId, epochMs(), 0, jti_, &claims) == 0 &&
                 !std::memcmp(claims.device_id, want, 16);
        }
        if (!ok) {
            dpopBad++;
            static const char r401[] = "HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n";
            c.wire.insert(c.wire.end(), r401, r401 + sizeof(r401) - 1);
            c.closeAfterFlush = true;
            return;
        }
        dpopOk++;
        std::string acc = hdr["sec-websocket-key"] + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
        unsigned char md[EVP_MAX_MD_SIZE];
        unsigned int mdlen = 0;
        CHECK(EVP_Digest(acc.data(), acc.size(), md, &mdlen, EVP_sha1(), nullptr) == 1);
        char b64[64];
        EVP_EncodeBlock((unsigned char *)b64, md, (int)mdlen);
        std::string resp = std::string("HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n") +
                           "Sec-WebSocket-Accept: " + b64 + "\r\nSec-WebSocket-Protocol: borg.v2\r\n\r\n";
        c.wire.insert(c.wire.end(), resp.begin(), resp.end());
        c.upgraded = true;
    }

    // Client -> relay frames: must be masked; binary/continuation payload is the Borg stream.
    void wsParse(SConn &c) {
        size_t off = 0;
        while (c.raw.size() - off >= 2) {
            const uint8_t *p = c.raw.data() + off;
            size_t avail = c.raw.size() - off;
            uint8_t op = p[0] & 0x0F;
            if (!(p[1] & 0x80)) unmasked++;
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
            if (avail < hl + 4 + len) break;
            const uint8_t *mask = p + hl;
            Bytes pl(p + hl + 4, p + hl + 4 + len);
            for (size_t i = 0; i < pl.size(); i++) pl[i] ^= mask[i & 3];
            off += hl + 4 + (size_t)len;
            if (op == 0x2 || op == 0x0) {
                feed(c, pl.data(), pl.size());
            } else if (op == 0xA) {
                if (pl == Bytes((const uint8_t *)"borg-ping", (const uint8_t *)"borg-ping" + 9)) wsPongs++;
            } else if (op == 0x8) {
                c.dead = true;
            }
        }
        c.raw.erase(c.raw.begin(), c.raw.begin() + (ptrdiff_t)off);
    }

    void service(SConn &c) {
        if (!c.tlsDone) {
            int rc = borg_tls_handshake(c.tls);
            if (rc < 0) {
                c.dead = true;
                return;
            }
            if (rc != BORG_TLS_OK) return;
            c.tlsDone = true;
            char info[256];
            borg_tls_cipher_info(c.tls, info, sizeof(info));
            tlsInfo = info;
        }
        uint8_t buf[65536];
        for (;;) {
            size_t n = 0;
            int rc = borg_tls_read(c.tls, buf, sizeof(buf), &n);
            if (rc == BORG_TLS_WANT_READ || rc == BORG_TLS_WANT_WRITE) break;
            if (rc != BORG_TLS_OK) {
                c.dead = true;
                return;
            }
            if (!c.ws) {
                feed(c, buf, n);
                continue;
            }
            c.raw.insert(c.raw.end(), buf, buf + n);
            if (!c.upgraded) upgrade(c);
            if (c.upgraded) wsParse(c);
        }
        while (!c.wire.empty()) {
            size_t n = 0;
            int rc = borg_tls_write(c.tls, c.wire.data(), c.wire.size(), &n);
            if (rc == BORG_TLS_WANT_READ || rc == BORG_TLS_WANT_WRITE) break;
            if (rc != BORG_TLS_OK) {
                c.dead = true;
                return;
            }
            c.wire.erase(c.wire.begin(), c.wire.begin() + (ptrdiff_t)n);
        }
        if (c.wire.empty() && c.closeAfterFlush) c.dead = true;
    }

    void acceptOn(int lfd, bool ws) {
        if (lfd < 0) return;
        for (;;) {
            int fd = accept4(lfd, nullptr, nullptr, SOCK_CLOEXEC | SOCK_NONBLOCK);
            if (fd < 0) return;
            int one = 1;
            setsockopt(fd, IPPROTO_TCP, TCP_NODELAY, &one, sizeof(one));
            auto c = std::make_unique<SConn>();
            c->fd = fd;
            c->ws = ws;
            c->tls = borg_tls_accept_fd(sctx_, fd);
            CHECK(c->tls);
            (ws ? relayAccepts : tsAccepts)++;
            conns_.push_back(std::move(c));
        }
    }

    void run() {
        for (;;) {
            std::vector<pollfd> pf;
            {
                std::lock_guard<std::mutex> g(m);
                pf.push_back(pollfd{wakeR_, POLLIN, 0});
                if (tsL_ >= 0) pf.push_back(pollfd{tsL_, POLLIN, 0});
                if (relayL_ >= 0) pf.push_back(pollfd{relayL_, POLLIN, 0});
                for (auto &c : conns_)
                    pf.push_back(pollfd{c->fd, (short)(POLLIN | (c->wire.empty() ? 0 : POLLOUT)), 0});
            }
            poll(pf.data(), pf.size(), 20);
            std::lock_guard<std::mutex> g(m);
            char b[64];
            while (read(wakeR_, b, sizeof(b)) > 0) {
            }
            while (!posts_.empty()) {
                auto f = std::move(posts_.front());
                posts_.pop_front();
                f();
            }
            if (quit_) return;
            acceptOn(tsL_, false);
            acceptOn(relayL_, true);
            for (auto &c : conns_)
                if (!c->dead) service(*c);
            for (auto it = conns_.begin(); it != conns_.end();) {
                if ((*it)->dead) {
                    kill(**it);
                    it = conns_.erase(it);
                } else {
                    ++it;
                }
            }
        }
    }
};

// ---------------------------------------------------------------------------- JS thread

struct TestInvoker : react::CallInvoker {
    std::mutex m;
    std::condition_variable cv;
    std::deque<react::CallFunc> q;
    void invokeAsync(react::CallFunc &&f) noexcept override {
        {
            std::lock_guard<std::mutex> g(m);
            q.push_back(std::move(f));
        }
        cv.notify_one();
    }
    void invokeSync(react::CallFunc &&) override { CHECK(!"invokeSync is not used"); }
    size_t drain(jsi::Runtime &rt, int waitMs) {
        std::deque<react::CallFunc> run;
        {
            std::unique_lock<std::mutex> lk(m);
            cv.wait_for(lk, std::chrono::milliseconds(waitMs), [&] { return !q.empty(); });
            run.swap(q);
        }
        for (auto &f : run) f(rt);
        return run.size();
    }
};

struct Ev {
    int type = 0, state = 0, prevState = 0, route = 0, status = 0, kind = 0, ackStatus = 0;
    std::string linkGen, seq, blockId, turnId, sessionIdHex, cmdIdHex, approvalIdHex;
    Bytes capnp;
    bool hasCapnp = false;
};

static bool isDecimal(const std::string &s) {
    return !s.empty() && std::all_of(s.begin(), s.end(), [](char ch) { return ch >= '0' && ch <= '9'; });
}
static bool isHexId(const std::string &s) {
    return s.size() == 32 && std::all_of(s.begin(), s.end(), [](char ch) {
               return (ch >= '0' && ch <= '9') || (ch >= 'a' && ch <= 'f');
           }) && s != std::string(32, '0');
}

static Bytes bytesOf(jsi::Runtime &rt, const jsi::Value &v) {
    jsi::ArrayBuffer ab = v.getObject(rt).getArrayBuffer(rt);
    return Bytes(ab.data(rt), ab.data(rt) + ab.size(rt));
}

class OwnedBuf : public jsi::MutableBuffer {
  public:
    explicit OwnedBuf(Bytes b) : b_(std::move(b)) {}
    size_t size() const override { return b_.size(); }
    uint8_t *data() override { return b_.data(); }

  private:
    Bytes b_;
};
static jsi::Value ab(jsi::Runtime &rt, const Bytes &b) {
    return jsi::Value(jsi::ArrayBuffer(rt, std::make_shared<OwnedBuf>(b)));
}
static jsi::Value s(jsi::Runtime &rt, const std::string &v) { return jsi::String::createFromUtf8(rt, v); }

struct Js {
    jsi::Runtime rt;
    std::shared_ptr<TestInvoker> invoker = std::make_shared<TestInvoker>();
    std::vector<Ev> events;

    jsi::Object client() { return rt.global().getProperty(rt, "__borgNativeClient").getObject(rt); }
    jsi::Value call(const char *name, std::vector<jsi::Value> args = {}) {
        jsi::Function f = client().getProperty(rt, name).getObject(rt).getFunction(rt);
        return f.call(rt, args.data(), args.size());
    }
    double num(const char *name, std::vector<jsi::Value> args = {}) { return call(name, std::move(args)).getNumber(); }
    std::string thrown(const char *name, std::vector<jsi::Value> args = {}) {
        try {
            call(name, std::move(args));
        } catch (const jsi::JSError &e) {
            return e.getMessage();
        }
        return "";
    }

    static std::string str(jsi::Runtime &rt, const jsi::Object &o, const char *k) {
        jsi::Value v = o.getProperty(rt, k);
        return v.isString() ? v.getString(rt).utf8(rt) : std::string();
    }
    static int n(jsi::Runtime &rt, const jsi::Object &o, const char *k) { return (int)o.getProperty(rt, k).getNumber(); }

    void record(jsi::Runtime &r, const jsi::Value &v) {
        jsi::Object o = v.getObject(r);
        Ev e;
        e.type = n(r, o, "type");
        e.state = n(r, o, "state");
        e.prevState = n(r, o, "prevState");
        e.route = n(r, o, "route");
        e.status = n(r, o, "status");
        e.kind = n(r, o, "kind");
        e.ackStatus = n(r, o, "ackStatus");
        e.linkGen = str(r, o, "linkGen");
        e.seq = str(r, o, "seq");
        e.blockId = str(r, o, "blockId");
        e.turnId = str(r, o, "turnId");
        e.sessionIdHex = str(r, o, "sessionIdHex");
        e.cmdIdHex = str(r, o, "cmdIdHex");
        e.approvalIdHex = str(r, o, "approvalIdHex");
        jsi::Value cap = o.getProperty(r, "capnp");
        if (!cap.isUndefined()) {
            e.hasCapnp = true;
            e.capnp = bytesOf(r, cap);
        }
        // Contract: u64 as decimal strings, ids as 32-char lowercase hex or absent.
        CHECK(e.type >= 1 && e.type <= 20);
        CHECK(isDecimal(e.linkGen) && isDecimal(e.seq) && isDecimal(e.blockId) && isDecimal(e.turnId) &&
              isDecimal(str(r, o, "daemonEpoch")));
        CHECK(o.getProperty(r, "hasErrorCode").isBool() && o.getProperty(r, "expiresAtMs").isNumber());
        for (const std::string *id : {&e.sessionIdHex, &e.cmdIdHex, &e.approvalIdHex})
            CHECK(id->empty() || isHexId(*id));
        events.push_back(std::move(e));
    }

    // Runs the JS thread until pred() holds.
    template <class P>
    void until(P pred, int timeoutMs, const char *what) {
        auto deadline = std::chrono::steady_clock::now() + std::chrono::milliseconds(timeoutMs);
        while (!pred()) {
            if (std::chrono::steady_clock::now() > deadline) {
                std::fprintf(stderr, "timeout waiting for %s; events:\n", what);
                for (auto &e : events)
                    std::fprintf(stderr, "  type=%d state=%d prev=%d route=%d status=%d gen=%s\n", e.type, e.state,
                                 e.prevState, e.route, e.status, e.linkGen.c_str());
                CHECK(!"timeout");
            }
            invoker->drain(rt, 5);
        }
    }

    size_t find(size_t from, std::function<bool(const Ev &)> f) const {
        for (size_t i = from; i < events.size(); i++)
            if (f(events[i])) return i;
        return SIZE_MAX;
    }
};

template <class... A>
static std::vector<jsi::Value> V(A &&...a) {
    std::vector<jsi::Value> v;
    v.reserve(sizeof...(a));
    (v.push_back(jsi::Value(std::forward<A>(a))), ...);
    return v;
}

static Bytes makePrompt(const uint8_t sid[16], const uint8_t id[16], const char *text) {
    BorgBuilder b;
    borg_builder_init(&b, nullptr, 0);
    BorgSendPromptBuilder r = borg_send_prompt_init_root(&b);
    borg_send_prompt_set_client_cmd_id(r, id, 16);
    borg_send_prompt_set_session_id(r, sid, 16);
    borg_send_prompt_set_text(r, text, std::strlen(text));
    return finish(b, BORG_KIND_SEND_PROMPT);
}

static std::string pairUri(const Keys &k, uint16_t lanPort, uint16_t tsPort, uint16_t relayPort, bool goodRoot) {
    BorgPairInfo pi;
    std::memset(&pi, 0, sizeof(pi));
    pi.version = BORG_PAIR_VERSION;
    pi.suite = BORG_PUSH_SUITE_STANDARD;
    std::memcpy(pi.host_id, k.hostId, 16);
    unsigned int mdlen = 0;
    CHECK(EVP_Digest(k.rootPub.data(), k.rootPub.size(), pi.root_pubkey_sha256, &mdlen, EVP_sha256(), nullptr));
    if (!goodRoot) pi.root_pubkey_sha256[0] ^= 1;
    std::memcpy(pi.psk, k.psk.data(), 32);
    pi.expires_ms = epochMs() + 600000;
    std::snprintf(pi.relay_url, sizeof(pi.relay_url), "wss://localhost:%u/v2/connect", relayPort);
    std::snprintf(pi.lan_hint, sizeof(pi.lan_hint), "127.0.0.1:%u", lanPort);
    std::snprintf(pi.tailscale_hint, sizeof(pi.tailscale_hint), "127.0.0.1:%u", tsPort);
    std::snprintf(pi.host_label, sizeof(pi.host_label), "devbox");
    char uri[BORG_PAIR_URI_MAX_LEN + 1];
    size_t n = 0;
    OK(borg_pair_encode_uri(&pi, uri, sizeof(uri), &n));
    borg_pair_info_wipe(&pi);
    return std::string(uri, n);
}

static int rmEntry(const char *path, const struct stat *, int, struct FTW *) { return remove(path); }

// Direct C++ use: re-entrant host calls from the event callback, destruction mid-redial.
static void testDirectHost(const Keys &k, uint16_t deadPort) {
    borg::HostConfig cfg;
    cfg.dbPath = ":memory:";
    cfg.identityPrivate = k.clientPriv;
    cfg.serverIdentityPublic = k.serverPub;
    cfg.psk = k.psk;
    cfg.backoffBaseMs = 20;
    cfg.backoffMaxMs = 40;
    CHECK(borg::parseHostPort("127.0.0.1:" + std::to_string(deadPort), cfg.routes[BORG_ROUTE_DIRECT_LAN]));
    cfg.routes[BORG_ROUTE_DIRECT_LAN].tls = false;
    cfg.routeEnabled[BORG_ROUTE_DIRECT_LAN] = true;
    std::unique_ptr<borg::BorgJsiHost> host;
    OK(borg::BorgJsiHost::create(cfg, host));
    CHECK(host->setRoute(BORG_ROUTE_THIN_RELAY, true) == BORG_CLIENT_ERR_NOT_FOUND);  // no endpoint
    std::mutex m;
    std::condition_variable cv;
    int dials = 0, reentrant = 0;
    borg::BorgJsiHost *h = host.get();
    host->setListener([&](const borg::NativeEvent &e) {
        borg::HostStats st;
        if (h->stats(st) == BORG_CLIENT_OK) reentrant++;  // engine calls from the callback must not deadlock
        std::lock_guard<std::mutex> g(m);
        if (e.ev.type == BORG_EV_DIAL) dials++;
        cv.notify_all();
    });
    OK(host->start());
    {
        std::unique_lock<std::mutex> lk(m);
        CHECK(cv.wait_for(lk, std::chrono::seconds(10), [&] { return dials >= 3; }));
    }
    host.reset();  // joins the I/O thread while it keeps redialing
    CHECK(reentrant >= 3);
    std::printf("ok  direct BorgJsiHost: refused route -> BACKOFF -> timer redial x%d, re-entrant callbacks, "
                "destroyed mid-redial\n", dials);
}

int main() {
    signal(SIGPIPE, SIG_IGN);
    setvbuf(stdout, nullptr, _IOLBF, 0);
    const char *base = getenv("TMPDIR");
    std::string tmpl = std::string(base && *base ? base : "/tmp") + "/borg_jsi_XXXXXX";
    CHECK(mkdtemp(&tmpl[0]));
    g_tmp = tmpl;

    Keys k;
    static char pem[16384];
    size_t pemLen = 0;
    BorgTlsServerCtx *sctx = borg_tls_server_ctx_new_ephemeral_selfsigned("127.0.0.1", pem, sizeof(pem), &pemLen);
    CHECK(sctx);
    {
        BIO *bio = BIO_new_mem_buf(pem, (int)pemLen);
        X509 *x = PEM_read_bio_X509(bio, nullptr, nullptr, nullptr);
        CHECK(x && EVP_PKEY_is_a(X509_get0_pubkey(x), "ML-DSA-65"));
        X509_free(x);
        BIO_free(bio);
    }
    std::string caFile = g_tmp + "/borgd-ca.pem";
    FILE *f = std::fopen(caFile.c_str(), "wb");
    CHECK(f && std::fwrite(pem, 1, pemLen, f) == pemLen);
    std::fclose(f);
    int deadFd = listenOn(0);
    uint16_t deadPort = portOf(deadFd);
    close(deadFd);  // direct_lan: connection refused

    auto srv = std::make_unique<MockBorgd>(k, sctx);
    const int baseThreads = countThreads();
    testDirectHost(k, deadPort);
    CHECK(waitThreadCount(baseThreads));

    auto js = std::make_unique<Js>();
    jsi::Runtime &rt = js->rt;
    borg::rn::install(rt, js->invoker, g_tmp + "/default.db");
    std::string sidHex = hex(srv->sid, 16), deviceHex = hex(k.deviceId, 16), hostHex = hex(k.hostId, 16);

    // ---- surface
    CHECK(js->client().getPropertyNames(rt).size(rt) == 16);
    CHECK(js->client().getProperty(rt, "nope").isUndefined());
    CHECK(js->thrown("start").find("not configured") != std::string::npos);
    bool setThrew = false;
    try {
        js->client().setProperty(rt, "start", 1);
    } catch (const jsi::JSError &) {
        setThrew = true;
    }
    CHECK(setThrew);

    // ---- identity: generateIdentity() output round-trips through borg_crypto and becomes the client
    // identity the mock borgd pins for every handshake and DPoP proof below.
    {
        auto pubOf = [](const Bytes &priv) {
            BorgIdentity *id = nullptr;
            uint8_t buf[BORG_IDENTITY_PUBLIC_MAX_LEN];
            size_t n = 0;
            OK(borg_identity_deserialize_private(priv.data(), priv.size(), &id));
            OK(borg_identity_serialize_public(id, buf, sizeof(buf), &n));
            uint16_t suite = borg_identity_suite(id);
            borg_identity_free(id);
            return std::make_pair(suite, Bytes(buf, buf + n));
        };
        jsi::Object std1 = js->call("generateIdentity").getObject(rt);
        jsi::Object std2 = js->call("generateIdentity", V(1.0, jsi::Value::undefined())).getObject(rt);
        Bytes p1 = bytesOf(rt, std1.getProperty(rt, "identityPrivate"));
        CHECK(p1.size() == BORG_IDENTITY_PRIVATE_LEN && isHexId(Js::str(rt, std1, "deviceIdHex")));
        CHECK(pubOf(p1) == std::make_pair((uint16_t)BORG_SUITE_STANDARD, bytesOf(rt, std1.getProperty(rt, "identityPublic"))));
        CHECK(Js::str(rt, std1, "deviceIdHex") != Js::str(rt, std2, "deviceIdHex"));  // random device ids
        CHECK(p1 != bytesOf(rt, std2.getProperty(rt, "identityPrivate")));

        jsi::Object high = js->call("generateIdentity", V((double)BORG_SUITE_HIGH, s(rt, deviceHex))).getObject(rt);
        Bytes highPub = bytesOf(rt, high.getProperty(rt, "identityPublic"));
        CHECK(Js::str(rt, high, "deviceIdHex") == deviceHex && highPub.size() == BORG_IDENTITY_PUBLIC_MAX_LEN);
        CHECK(pubOf(bytesOf(rt, high.getProperty(rt, "identityPrivate"))) == std::make_pair((uint16_t)BORG_SUITE_HIGH, highPub));

        auto rejects = [&](std::vector<jsi::Value> a) {
            return js->thrown("generateIdentity", std::move(a)).rfind("BorgNativeClient.generateIdentity: ", 0) == 0;
        };
        CHECK(rejects(V(0.0)) && rejects(V(3.0)) && rejects(V(1.5)) && rejects(V(s(rt, "1"))));
        CHECK(rejects(V(1.0, s(rt, "abc"))) && rejects(V(1.0, s(rt, std::string(32, 'g')))) && rejects(V(1.0, 7.0)));

        jsi::Object mine = js->call("generateIdentity", V(1.0, s(rt, deviceHex))).getObject(rt);
        CHECK(Js::str(rt, mine, "deviceIdHex") == deviceHex);
        Bytes minePub = bytesOf(rt, mine.getProperty(rt, "identityPublic"));
        BorgIdentity *pinned = nullptr;
        OK(borg_identity_deserialize_public(minePub.data(), minePub.size(), &pinned));
        borg_identity_free(k.clientPubId);  // the mock borgd is idle until configure() + start()
        k.clientPubId = pinned;
        k.clientPriv = bytesOf(rt, mine.getProperty(rt, "identityPrivate"));
        k.clientPub = minePub;
    }
    std::printf("ok  identity) generateIdentity: default / explicit device id / HIGH suite, bad args rejected; "
                "the generated identity drives every handshake + DPoP below\n");

    // ---- a) pairing URI
    std::string uri = pairUri(k, deadPort, srv->tsPort, srv->relayPort, true);
    {
        jsi::Object p = js->call("decodePairingUri", V(s(rt, uri))).getObject(rt);
        CHECK(Js::n(rt, p, "version") == 2 && Js::n(rt, p, "suite") == 1);
        CHECK(Js::str(rt, p, "hostIdHex") == hostHex && Js::str(rt, p, "rootPubkeySha256Hex").size() == 64);
        CHECK(bytesOf(rt, p.getProperty(rt, "psk")) == k.psk && isDecimal(Js::str(rt, p, "expiresMs")));
        CHECK(Js::str(rt, p, "lanHint") == "127.0.0.1:" + std::to_string(deadPort) &&
              Js::str(rt, p, "relayUrl") == "wss://localhost:" + std::to_string(srv->relayPort) + "/v2/connect" &&
              Js::str(rt, p, "hostLabel") == "devbox");
        std::string bad = uri;
        size_t at = std::strlen(BORG_PAIR_URI_PREFIX) + 20;
        bad[at] = bad[at] == 'A' ? 'B' : 'A';
        std::string err = js->thrown("decodePairingUri", V(s(rt, bad)));
        CHECK(err.find("(-4)") != std::string::npos);
        CHECK(!js->thrown("decodePairingUri", V(s(rt, "borg-pair://v1/xyz"))).empty());
    }
    std::printf("ok  a) decodePairingUri round-trips borg_pair_encode_uri; tampered URI rejected (integrity tag)\n");

    auto config = [&](const std::string &pairing) {
        jsi::Object c(rt);
        c.setProperty(rt, "dbPath", g_tmp + "/client.db");
        c.setProperty(rt, "identityPrivate", ab(rt, k.clientPriv));
        c.setProperty(rt, "serverIdentityPublic", ab(rt, k.serverPub));
        c.setProperty(rt, "rootPublic", ab(rt, k.rootPub));
        c.setProperty(rt, "serverCertSig", ab(rt, k.serverSig));
        c.setProperty(rt, "pairingUri", pairing);
        c.setProperty(rt, "caFile", caFile);
        c.setProperty(rt, "clientVersion", "borg-mobile-test/2");
        c.setProperty(rt, "deviceName", "pixel");
        c.setProperty(rt, "platform", (double)BORG_PLATFORM_ANDROID);
        c.setProperty(rt, "connectTimeoutMs", 4000.0);
        c.setProperty(rt, "backoffBaseMs", 100.0);
        c.setProperty(rt, "backoffMaxMs", 400.0);
        c.setProperty(rt, "jitterSeed", "7");
        // The relay certificate names 127.0.0.1 while the URL dials "localhost" (resolver path).
        jsi::Array routes(rt, 1);
        jsi::Object relay(rt);
        relay.setProperty(rt, "route", (double)BORG_ROUTE_THIN_RELAY);
        relay.setProperty(rt, "url", "wss://localhost:" + std::to_string(srv->relayPort) + "/v2/connect");
        relay.setProperty(rt, "sni", "127.0.0.1");
        routes.setValueAtIndex(rt, 0, std::move(relay));
        c.setProperty(rt, "routes", std::move(routes));
        return jsi::Value(std::move(c));
    };
    // The pairing payload pins the root key hash: a mismatching one is refused.
    CHECK(js->num("configure", V(config(pairUri(k, deadPort, srv->tsPort, srv->relayPort, false)))) == BORG_PUSH_ERR_AUTH);
    CHECK(js->thrown("stats").find("not configured") != std::string::npos);
    CHECK(js->num("configure", V(config(uri))) == 0);

    Js *J = js.get();
    jsi::Function listener = jsi::Function::createFromHostFunction(
        rt, jsi::PropNameID::forAscii(rt, "listener"), 1,
        [J](jsi::Runtime &r, const jsi::Value &, const jsi::Value *args, size_t n) {
            CHECK(n == 1);
            J->record(r, args[0]);
            return jsi::Value::undefined();
        });
    js->call("setListener", V(std::move(listener)));

    // argument validation
    CHECK(js->num("setRoute", V(9.0, true)) == BORG_CLIENT_ERR_ARG);
    CHECK(js->num("subscribe", V(s(rt, "xyz"), true, s(rt, "0"))) == BORG_CLIENT_ERR_ARG);
    CHECK(js->num("subscribe", V(s(rt, sidHex), true, s(rt, "-1"))) == BORG_CLIENT_ERR_ARG);
    CHECK(js->num("enqueueCommand", V(4.0, s(rt, "zz"), ab(rt, Bytes{1}))) == BORG_CLIENT_ERR_ARG);
    CHECK(!js->thrown("enqueueCommand", V(4.0, s(rt, sidHex), 3.0)).empty());
    CHECK(!js->thrown("setRoute", V(s(rt, "1"), true)).empty());

    // ---- b) failover: direct_lan refused -> tailscale (TLS 1.3, PQC)
    CHECK(js->num("subscribe", V(s(rt, sidHex), true, s(rt, "0"))) == 0);  // offline: sent after Welcome
    js->call("start");
    js->call("start");  // already running: no-op
    auto online = [&](size_t from, int route) {
        return js->find(from, [&](const Ev &e) {
                   return e.type == BORG_EV_LINK_STATE && e.state == BORG_LINK_ONLINE && e.route == route;
               }) != SIZE_MAX;
    };
    js->until([&] { return online(0, BORG_ROUTE_TAILSCALE); }, 15000, "online via tailscale");
    size_t dialLan = js->find(0, [](const Ev &e) { return e.type == BORG_EV_DIAL && e.route == BORG_ROUTE_DIRECT_LAN; });
    size_t dialTs = js->find(0, [](const Ev &e) { return e.type == BORG_EV_DIAL && e.route == BORG_ROUTE_TAILSCALE; });
    CHECK(dialLan < dialTs && dialTs != SIZE_MAX);
    std::string tlsInfo = srv->query([&] { return srv->tlsInfo; });
    CHECK(tlsInfo.find("TLSv1.3") != std::string::npos && tlsInfo.find("X25519MLKEM768") != std::string::npos);
    std::printf("ok  b) direct_lan refused -> failover to tailscale over %s + hybrid PQC 1-RTT -> ONLINE\n",
                tlsInfo.c_str());

    // ---- c) live delivery
    auto has = [&](size_t from, int type, const std::string &seq = "") {
        return js->find(from, [&](const Ev &e) {
            return e.type == type && e.sessionIdHex == sidHex && (seq.empty() || e.seq == seq);
        });
    };
    js->until([&] { return has(0, BORG_EV_SNAPSHOT_APPLIED) != SIZE_MAX && has(0, BORG_EV_SESSION_SUMMARY) != SIZE_MAX; },
              10000, "snapshot + summary");
    CHECK(js->events[has(0, BORG_EV_SNAPSHOT_APPLIED)].seq == "2" && js->events[has(0, BORG_EV_SNAPSHOT_APPLIED)].blockId == "2");
    CHECK(js->events[has(0, BORG_EV_SESSION_SUMMARY)].hasCapnp);
    size_t mark = js->events.size();
    uint64_t commitSeq = 0, deltaSeq = 0;
    srv->post([&] {
        commitSeq = srv->appendBlock(3, "assistant: streaming", true);
        deltaSeq = srv->appendDelta(3, " done");
    });
    js->until([&] { return has(mark, BORG_EV_RENDER_BLOCK_DELTA) != SIZE_MAX; }, 10000, "delta");
    const Ev &commit = js->events[has(mark, BORG_EV_RENDER_BLOCK_COMMIT)];
    const Ev &delta = js->events[has(mark, BORG_EV_RENDER_BLOCK_DELTA)];
    CHECK(commit.seq == std::to_string(commitSeq) && commit.blockId == "3" && commit.turnId == "1" && commit.hasCapnp);
    CHECK(delta.seq == std::to_string(deltaSeq) && delta.blockId == "3" && delta.hasCapnp);
    {
        jsi::Object cb = js->call("cachedBlocks", V(s(rt, sidHex))).getObject(rt);
        CHECK(Js::str(rt, cb, "lastAppliedSeq") == std::to_string(deltaSeq));
        jsi::Array blocks = cb.getProperty(rt, "blocks").getObject(rt).getArray(rt);
        CHECK(blocks.size(rt) == 3);
        jsi::Object b3 = blocks.getValueAtIndex(rt, 2).getObject(rt);
        Bytes blk = bytesOf(rt, b3.getProperty(rt, "blockCapnp"));
        CHECK(Js::str(rt, b3, "blockId") == "3" && blockText(blk.data(), blk.size()) == "assistant: streaming done");
    }
    std::printf("ok  c) SessionSummary + SnapshotApplied(seq 2) + RenderBlockCommit(seq %llu) + RenderBlockDelta(seq %llu) "
                "via setListener; cache holds \"assistant: streaming done\"\n",
                (unsigned long long)commitSeq, (unsigned long long)deltaSeq);

    // ---- d) approval round trip
    uint8_t approvalId[16];
    OK(borg_random_bytes(approvalId, 16));
    mark = js->events.size();
    srv->post([&] { srv->requestApproval(approvalId); });
    js->until([&] { return has(mark, BORG_EV_APPROVAL_REQUESTED) != SIZE_MAX; }, 10000, "approval");
    Bytes approveMsg, approveCmd(16);
    {
        const Ev &ar = js->events[has(mark, BORG_EV_APPROVAL_REQUESTED)];
        CHECK(ar.approvalIdHex == hex(approvalId, 16) && ar.hasCapnp);
        BorgMsg am;
        OK(borg_decode_frame(&am, BORG_KIND_APPROVAL_REQUESTED, BORG_LANE_L0_CONTROL, ar.capnp.data(), ar.capnp.size()));
        BorgApprovalRequested r = borg_approval_requested_root(&am);
        BorgData token = borg_approval_requested_confirmation_token(r);
        OK(borg_client_generate_uuidv7(approveCmd.data(), epochMs()));
        BorgBuilder b;
        borg_builder_init(&b, nullptr, 0);
        BorgApproveActionBuilder ab2 = borg_approve_action_init_root(&b);
        borg_approve_action_set_client_cmd_id(ab2, approveCmd.data(), 16);
        borg_approve_action_set_session_id(ab2, srv->sid, 16);
        borg_approve_action_set_approval_id(ab2, approvalId, 16);
        borg_approve_action_set_decision(ab2, BORG_APPROVAL_DECISION_APPROVE_ONCE);
        borg_approve_action_set_confirmation_token(ab2, token.ptr, token.len);
        approveMsg = finish(b, BORG_KIND_APPROVE_ACTION);
    }
    std::string approveHex = hex(approveCmd.data(), 16);
    mark = js->events.size();
    // Passed as an ArrayBufferView-like {buffer, byteOffset, byteLength} slice.
    Bytes padded(4, 0xee);
    padded.insert(padded.end(), approveMsg.begin(), approveMsg.end());
    jsi::Object view(rt);
    view.setProperty(rt, "buffer", ab(rt, padded));
    view.setProperty(rt, "byteOffset", 4.0);
    view.setProperty(rt, "byteLength", (double)approveMsg.size());
    CHECK(js->num("enqueueCommand", V((double)BORG_KIND_APPROVE_ACTION, s(rt, approveHex), std::move(view))) == 0);
    js->until([&] {
        return js->find(mark, [&](const Ev &e) { return e.type == BORG_EV_COMMAND_ACK && e.cmdIdHex == approveHex; }) !=
               SIZE_MAX;
    }, 10000, "approval ack");
    CHECK(srv->query([&] { return srv->tokenMatched; }));
    std::printf("ok  d) ApprovalRequested -> enqueueCommand(ApproveAction) echoed the exact confirmationToken -> CommandAck\n");

    // ---- e) link drop -> offline outbox -> relay WebSocket -> replay
    mark = js->events.size();
    srv->post([&] { srv->goDark(); });
    js->until([&] {
        return js->find(mark, [](const Ev &e) { return e.type == BORG_EV_LINK_STATE && e.state == BORG_LINK_BACKOFF; }) !=
               SIZE_MAX;
    }, 10000, "backoff");
    uint8_t promptId[16];
    OK(borg_client_generate_uuidv7(promptId, epochMs()));
    std::string promptHex = hex(promptId, 16);
    Bytes prompt = makePrompt(srv->sid, promptId, "ship the mobile app");
    CHECK(js->num("enqueueCommand", V((double)BORG_KIND_SEND_PROMPT, s(rt, promptHex), ab(rt, prompt))) == 0);
    CHECK(js->num("enqueueCommand", V((double)BORG_KIND_SEND_PROMPT, s(rt, promptHex), ab(rt, prompt))) == 0);  // idempotent
    CHECK(Js::n(rt, js->call("stats").getObject(rt), "outboxCount") == 1);
    srv->post([&] { srv->reopenRelay(); });
    mark = js->events.size();
    js->call("notifyNetworkChange");
    js->until([&] { return online(mark, BORG_ROUTE_THIN_RELAY); }, 20000, "online via relay");
    js->until([&] {
        return js->find(mark, [&](const Ev &e) { return e.type == BORG_EV_COMMAND_ACK && e.cmdIdHex == promptHex; }) !=
                   SIZE_MAX &&
               js->find(mark, [&](const Ev &e) { return e.type == BORG_EV_RENDER_BLOCK_COMMIT && e.blockId == "101"; }) !=
                   SIZE_MAX;
    }, 10000, "prompt replay ack");
    jsi::Object st = js->call("stats").getObject(rt);
    CHECK(Js::n(rt, st, "outboxCount") == 0 && Js::n(rt, st, "snapshotsApplied") >= 1 && Js::n(rt, st, "deltasApplied") >= 2);
    jsi::Array framesTx = st.getProperty(rt, "framesTx").getObject(rt).getArray(rt);
    CHECK(framesTx.size(rt) == 4 && framesTx.getValueAtIndex(rt, 0).getNumber() > 0);
    srv->query([&] {
        CHECK(srv->prompts.size() == 1 && srv->prompts[0] == "ship the mobile app" && srv->dpopOk >= 1 &&
              srv->dpopBad == 0 && srv->authScheme == "DPoP" && srv->wsPath == "/v2/connect" &&
              srv->wsProtocol == "borg.v2" && srv->unmasked == 0 && srv->wsPongs >= 1 && srv->hellos == 2 &&
              srv->helloResume == 1);
        return 0;
    });
    std::printf("ok  e) link drop -> BACKOFF -> offline SendPrompt in SQLite outbox -> notifyNetworkChange -> "
                "thin_relay (wss, Authorization: DPoP verified, RFC 6455 masked binary + fragments/ping) -> outbox "
                "replay -> CommandAck\n");

    // ---- f) restart on the same SQLite cache
    js->call("stop");
    js->until([&] {
        return js->find(mark, [](const Ev &e) { return e.type == BORG_EV_LINK_STATE && e.state == BORG_LINK_DISCONNECTED; }) !=
               SIZE_MAX;
    }, 10000, "disconnected");
    std::map<uint64_t, MockBorgd::Entry> want = srv->query([&] { return srv->folded(); });
    uint64_t head = srv->query([&] { return srv->head(); });
    auto t0 = std::chrono::steady_clock::now();
    CHECK(js->num("configure", V(config(uri))) == 0);  // replaces the engine: same db, fresh I/O thread
    auto t1 = std::chrono::steady_clock::now();
    jsi::Array sessions = js->call("cachedSessions").getObject(rt).getArray(rt);
    jsi::Object cached = js->call("cachedBlocks", V(s(rt, sidHex))).getObject(rt);
    auto t2 = std::chrono::steady_clock::now();
    double reloadMs = std::chrono::duration<double, std::milli>(t2 - t1).count();
    double openMs = std::chrono::duration<double, std::milli>(t1 - t0).count();
    CHECK(reloadMs < 5.0);
    CHECK(sessions.size(rt) == 1);
    jsi::Object s0 = sessions.getValueAtIndex(rt, 0).getObject(rt);
    CHECK(Js::str(rt, s0, "sessionIdHex") == sidHex && Js::str(rt, s0, "lastAppliedSeq") == std::to_string(head));
    CHECK(s0.getProperty(rt, "subscribed").getBool() && Js::n(rt, s0, "turnState") == BORG_TURN_STATE_RUNNING &&
          Js::n(rt, s0, "pendingApprovals") == 1 && !s0.getProperty(rt, "archived").getBool());
    Bytes summary = bytesOf(rt, s0.getProperty(rt, "summaryCapnp"));
    BorgMsg sm;
    OK(borg_decode_frame(&sm, BORG_KIND_SESSION_SUMMARY, BORG_LANE_L2_BG_SUMMARY, summary.data(), summary.size()));
    CHECK(borg_session_summary_title(borg_session_summary_root(&sm)).len == 13);
    jsi::Array cblocks = cached.getProperty(rt, "blocks").getObject(rt).getArray(rt);
    CHECK(Js::str(rt, cached, "lastAppliedSeq") == std::to_string(head) && cblocks.size(rt) == want.size());
    for (size_t i = 0; i < cblocks.size(rt); i++) {
        jsi::Object b = cblocks.getValueAtIndex(rt, i).getObject(rt);
        uint64_t id = std::stoull(Js::str(rt, b, "blockId"));
        Bytes blk = bytesOf(rt, b.getProperty(rt, "blockCapnp"));
        CHECK(want.count(id) && want[id].text == blockText(blk.data(), blk.size()) &&
              Js::str(rt, b, "seq") == std::to_string(want[id].seq));
    }
    std::printf("ok  f) restart on the same SQLite path: %zu session + %zu blocks @seq %llu reloaded offline in %.3f ms "
                "(engine reopen %.1f ms)\n",
                (size_t)sessions.size(rt), (size_t)cblocks.size(rt), (unsigned long long)head, reloadMs, openMs);

    // ---- g) push wake
    {
        BorgPushWakePayload p;
        std::memset(&p, 0, sizeof(p));
        p.version = BORG_WAKE_VERSION;
        p.kind = BORG_WAKE_APPROVAL_NEEDED;
        p.priority = BORG_WAKE_PRIORITY_HIGH;
        std::memcpy(p.host_id, k.hostId, 16);
        std::memcpy(p.session_id, srv->sid, 16);
        p.seq = 42;
        p.approval_id = 7;
        p.created_ms = epochMs();
        uint8_t blob[BORG_WAKE_BLOB_LEN];
        size_t bl = 0;
        OK(borg_push_seal_wake(k.psk.data(), k.deviceId, &p, blob, sizeof(blob), &bl));
        char b64[BORG_WAKE_B64_LEN + 1];
        size_t b64len = 0;
        OK(borg_b64url_encode(blob, bl, b64, sizeof(b64), &b64len));
        for (int pass = 0; pass < 2; pass++) {
            jsi::Value arg = pass ? s(rt, std::string(b64, b64len)) : ab(rt, Bytes(blob, blob + bl));
            jsi::Object w = js->call("openPushWake", V(ab(rt, k.psk), s(rt, deviceHex), std::move(arg))).getObject(rt);
            CHECK(Js::n(rt, w, "kind") == BORG_WAKE_APPROVAL_NEEDED && Js::n(rt, w, "priority") == 0 &&
                  Js::str(rt, w, "hostIdHex") == hostHex && Js::str(rt, w, "sessionIdHex") == sidHex &&
                  Js::str(rt, w, "seq") == "42" && Js::str(rt, w, "approvalId") == "7" &&
                  Js::str(rt, w, "createdMs") == std::to_string(p.created_ms));
        }
        blob[50] ^= 1;
        CHECK(js->thrown("openPushWake", V(ab(rt, k.psk), s(rt, deviceHex), ab(rt, Bytes(blob, blob + bl)))).find("(-4)") !=
              std::string::npos);
        uint8_t wrongDev[16] = {1};
        blob[50] ^= 1;
        CHECK(js->thrown("openPushWake", V(ab(rt, k.psk), s(rt, hex(wrongDev, 16)), ab(rt, Bytes(blob, blob + bl))))
                  .find("(-4)") != std::string::npos);
    }
    std::printf("ok  g) openPushWake opens a real borg_push_seal_wake envelope (ArrayBuffer and base64url); tampered "
                "blob / wrong device rejected\n");

    // ---- h) first contact from the QR alone: no server identity, root key or certificate in the config
    {
        js->call("stop");
        jsi::Object p = js->call("decodePairingUri", V(s(rt, uri))).getObject(rt);
        auto unhex = [](const std::string &h) {
            Bytes b(h.size() / 2);
            for (size_t i = 0; i < b.size(); i++) b[i] = (uint8_t)std::stoul(h.substr(2 * i, 2), nullptr, 16);
            return b;
        };
        Bytes qrHost = unhex(Js::str(rt, p, "hostIdHex")), qrRoot = unhex(Js::str(rt, p, "rootPubkeySha256Hex"));
        Bytes qrPsk = bytesOf(rt, p.getProperty(rt, "psk"));
        jsi::Object fresh = js->call("generateIdentity", V(1.0)).getObject(rt);  // a brand-new device
        Bytes freshPriv = bytesOf(rt, fresh.getProperty(rt, "identityPrivate"));
        auto qrConfig = [&] {
            jsi::Object c(rt);
            c.setProperty(rt, "dbPath", g_tmp + "/paired.db");
            c.setProperty(rt, "identityPrivate", ab(rt, freshPriv));
            c.setProperty(rt, "hostId", ab(rt, qrHost));
            c.setProperty(rt, "rootPubkeySha256", ab(rt, qrRoot));
            c.setProperty(rt, "psk", ab(rt, qrPsk));
            c.setProperty(rt, "caFile", caFile);
            c.setProperty(rt, "platform", (double)BORG_PLATFORM_ANDROID);
            c.setProperty(rt, "connectTimeoutMs", 4000.0);
            c.setProperty(rt, "backoffBaseMs", 100.0);
            c.setProperty(rt, "backoffMaxMs", 400.0);
            jsi::Array routes(rt, 1);
            jsi::Object relay(rt);
            relay.setProperty(rt, "route", (double)BORG_ROUTE_THIN_RELAY);
            relay.setProperty(rt, "url", "wss://localhost:" + std::to_string(srv->relayPort) + "/v2/connect");
            relay.setProperty(rt, "sni", "127.0.0.1");
            routes.setValueAtIndex(rt, 0, std::move(relay));
            c.setProperty(rt, "routes", std::move(routes));
            return jsi::Value(std::move(c));
        };
        jsi::Value noRoot = qrConfig();
        noRoot.getObject(rt).setProperty(rt, "rootPubkeySha256", jsi::Value::undefined());
        CHECK(js->num("configure", V(std::move(noRoot))) == BORG_CLIENT_ERR_ARG);
        CHECK(js->num("configure", V(qrConfig())) == 0);
        int hellos0 = srv->query([&] { return srv->hellos; });
        mark = js->events.size();
        CHECK(js->num("subscribe", V(s(rt, sidHex), true, s(rt, "0"))) == 0);
        js->call("start");
        js->until([&] { return online(mark, BORG_ROUTE_THIN_RELAY) && has(mark, BORG_EV_SNAPSHOT_APPLIED) != SIZE_MAX; },
                  20000, "first-contact pairing via relay");
        CHECK(js->find(mark, [](const Ev &e) { return e.type == BORG_EV_WELCOME; }) != SIZE_MAX);
        size_t live = js->events.size();
        uint64_t seq = 0;
        srv->post([&] { seq = srv->appendBlock(7, "assistant: paired from a QR code", true); });
        js->until([&] { return has(live, BORG_EV_RENDER_BLOCK_COMMIT) != SIZE_MAX; }, 10000, "commit after pairing");
        CHECK(js->events[has(live, BORG_EV_RENDER_BLOCK_COMMIT)].seq == std::to_string(seq));
        srv->query([&] {
            CHECK(srv->pairingHellos == 1 && srv->hsFlags == BORG_HS_FLAG_PAIRING && srv->pairTickets == 1 &&
                  srv->dpopBad == 0 && srv->hellos == hellos0 + 1);
            return 0;
        });

        // Teardown and restart with the exact same QR-derived config: already paired, lean reconnect.
        js->call("stop");
        js->until([&] {
            return js->find(live, [](const Ev &e) { return e.type == BORG_EV_LINK_STATE && e.state == BORG_LINK_DISCONNECTED; }) !=
                   SIZE_MAX;
        }, 10000, "disconnected after pairing");
        int dpop0 = srv->query([&] { return srv->dpopOk; });
        CHECK(js->num("configure", V(qrConfig())) == 0);
        mark = js->events.size();
        js->call("start");
        js->until([&] { return online(mark, BORG_ROUTE_THIN_RELAY); }, 20000, "paired reconnect via relay");
        js->until([&] { return srv->query([&] { return srv->hellos == hellos0 + 2; }); }, 10000, "paired Hello");
        srv->query([&] {
            CHECK(srv->pairingHellos == 1 && srv->hsFlags == 0 && srv->pairTickets == 1 && srv->dpopOk == dpop0 + 1 &&
                  srv->dpopBad == 0);
            return 0;
        });
        js->call("stop");
    }
    std::printf("ok  h) QR only: decodePairingUri + generateIdentity -> configure({hostId, rootPubkeySha256, psk}) -> "
                "wss thin_relay (X-Borg-Pair-Ticket) -> SLH-DSA-certified pairing handshake -> Welcome + snapshot + "
                "RenderBlockCommit; restart on the same cache -> flags=0 handshake, DPoP only\n");

    // ---- i) teardown
    js->call("setListener", V(nullptr));
    rt.global().setProperty(rt, "__borgNativeClient", jsi::Value::undefined());  // last reference: joins I/O
    while (js->invoker->drain(rt, 0)) {
    }
    js.reset();
    CHECK(waitThreadCount(baseThreads));
    srv.reset();
    borg_tls_server_ctx_free(sctx);
    CHECK(waitThreadCount(baseThreads - 1));
    CHECK(nftw(g_tmp.c_str(), rmEntry, 16, FTW_DEPTH | FTW_PHYS) == 0);
    std::printf("ok  i) stop + destruction joined every host thread (threads back to %d)\n", baseThreads - 1);
    std::printf("all borg_jsi_host tests passed\n");
    return 0;
}
