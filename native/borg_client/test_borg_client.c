/* test_borg_client.c - end-to-end tests for libborg_client against a mock borgd peer speaking
 * Borg Protocol v2 (Cap'n Proto, borg_proto.h) inside borg_crypto AEAD frames over socketpairs,
 * plus a relay leg over borg_tls. */
#define _POSIX_C_SOURCE 200809L
#include "borg_client.h"

#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <stdbool.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <time.h>
#include <sys/stat.h>
#include <sys/resource.h>
#include <signal.h>
#include <unistd.h>

#include <openssl/evp.h>
#include <sqlite3.h>

#include "borg_crypto.h"
#include "borg_proto.h"
#include "borg_tls.h"

#define CHECK(cond)                                                                       \
    do {                                                                                  \
        if (!(cond)) {                                                                    \
            fprintf(stderr, "%s:%d: CHECK failed: %s\n", __FILE__, __LINE__, #cond);      \
            exit(1);                                                                      \
        }                                                                                 \
    } while (0)
#define CHECK_RC(expr, want)                                                              \
    do {                                                                                  \
        int rc_ = (expr);                                                                 \
        if (rc_ != (want)) {                                                              \
            fprintf(stderr, "%s:%d: %s = %d (%s), want %d\n", __FILE__, __LINE__, #expr,  \
                    rc_, borg_client_strerror(rc_), (int)(want));                         \
            exit(1);                                                                      \
        }                                                                                 \
    } while (0)
#define OK(expr) CHECK_RC(expr, 0)

static double mono_ms(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (double)ts.tv_sec * 1e3 + (double)ts.tv_nsec / 1e6;
}

/* ------------------------------------------------------------- buffers */

typedef struct {
    uint8_t *d;
    size_t len, cap;
} Buf;

static void buf_add(Buf *b, const void *p, size_t n) {
    if (b->len + n > b->cap) {
        size_t ncap = b->cap ? b->cap : 4096;
        while (ncap < b->len + n) ncap *= 2;
        b->d = realloc(b->d, ncap);
        CHECK(b->d);
        b->cap = ncap;
    }
    if (n) memcpy(b->d + b->len, p, n);
    b->len += n;
}
static void buf_drop(Buf *b, size_t n) {
    memmove(b->d, b->d + n, b->len - n);
    b->len -= n;
}
static void buf_free(Buf *b) {
    free(b->d);
    memset(b, 0, sizeof(*b));
}

/* --------------------------------------------------------- Cap'n Proto */

/* Finishes a heap builder for `kind` into out (validated by the generated codec). */
static void finish(BorgBuilder *b, uint8_t kind, Buf *out) {
    const uint8_t *p;
    size_t n;
    OK(borg_builder_finish(b, kind, &p, &n));
    out->len = 0;
    buf_add(out, p, n);
    borg_builder_free(b);
}

static void set_markdown(BorgRenderBlockBuilder rb, const char *text) {
    BorgMarkdownBuilder md = borg_render_block_init_markdown(rb);
    borg_markdown_set_text(md, text, strlen(text));
}

/* Markdown text of a standalone RenderBlock message (as cached by the client). */
static bool block_text_is(const uint8_t *blk, size_t n, const char *want) {
    BorgMsg m;
    if (borg_msg_init(&m, blk, n) || borg_msg_validate(&m, &borg_render_block_desc)) return false;
    BorgRenderBlock rb = {borg_msg_root(&m)};
    if (borg_render_block_which(rb) != BORG_RENDER_BLOCK_MARKDOWN) return false;
    BorgText t = borg_markdown_text(borg_render_block_markdown(rb));
    return t.len == strlen(want) && !memcmp(t.ptr, want, t.len);
}

/* ---------------------------------------------------------------- keys */

typedef struct {
    uint8_t client_priv[BORG_IDENTITY_PRIVATE_LEN];
    size_t client_priv_len;
    uint8_t client_pub[BORG_IDENTITY_PUBLIC_MAX_LEN];
    size_t client_pub_len;
    uint8_t server_pub[BORG_IDENTITY_PUBLIC_MAX_LEN];
    size_t server_pub_len;
    uint8_t root_pub[BORG_ROOT_PUBLIC_KEY_LEN];
    size_t root_pub_len;
    uint8_t *cert_sig;
    size_t cert_sig_len;
    uint8_t psk[BORG_PSK_LEN];
    uint8_t relay_host[16];
    BorgIdentity *server;      /* private */
    BorgIdentity *client_pubid;
    BorgIdentity *rogue;       /* a different private server identity */
} Keys;

static void keys_init(Keys *k) {
    BorgIdentity *client;
    OK(borg_identity_generate(BORG_SUITE_STANDARD, NULL, &client));
    OK(borg_identity_generate(BORG_SUITE_STANDARD, NULL, &k->server));
    OK(borg_identity_generate(BORG_SUITE_STANDARD, NULL, &k->rogue));
    OK(borg_identity_serialize_private(client, k->client_priv, sizeof(k->client_priv), &k->client_priv_len));
    OK(borg_identity_serialize_public(client, k->client_pub, sizeof(k->client_pub), &k->client_pub_len));
    OK(borg_identity_serialize_public(k->server, k->server_pub, sizeof(k->server_pub), &k->server_pub_len));
    OK(borg_identity_deserialize_public(k->client_pub, k->client_pub_len, &k->client_pubid));
    borg_identity_free(client);
    BorgRootKey *root;
    OK(borg_root_generate(&root));
    OK(borg_root_export_public(root, k->root_pub, sizeof(k->root_pub), &k->root_pub_len));
    k->cert_sig = malloc(BORG_ROOT_CERT_SIG_LEN);
    CHECK(k->cert_sig);
    OK(borg_root_sign_cert(root, k->server_pub, k->server_pub_len, k->cert_sig, BORG_ROOT_CERT_SIG_LEN,
                           &k->cert_sig_len));
    borg_root_free(root);
    OK(borg_psk_generate(k->psk));
    OK(borg_random_bytes(k->relay_host, 16));
}

static void keys_free(Keys *k) {
    borg_identity_free(k->server);
    borg_identity_free(k->client_pubid);
    borg_identity_free(k->rogue);
    free(k->cert_sig);
}

static BorgClientConfig base_cfg(const Keys *k, const char *db) {
    BorgClientConfig cfg;
    memset(&cfg, 0, sizeof(cfg));
    cfg.db_path = db;
    cfg.identity_private = k->client_priv;
    cfg.identity_private_len = k->client_priv_len;
    cfg.server_identity_public = k->server_pub;
    cfg.server_identity_public_len = k->server_pub_len;
    cfg.psk = k->psk;
    cfg.relay_host_id = k->relay_host;
    cfg.jitter_seed = 42;
    cfg.client_version = "test/2.0";
    cfg.device_name = "pixel";
    cfg.platform = BORG_PLATFORM_ANDROID;
    cfg.render_caps = 0xfff;
    return cfg;
}

/* ----------------------------------------------------------- mock borgd */

typedef struct {
    uint64_t id, seq;
    char text[96];
} Block;

typedef struct {
    const Keys *k;
    const BorgIdentity *self;  /* server identity used for the handshake */
    uint8_t psk[BORG_PSK_LEN];
    BorgHandshake *hs;
    BorgAeadChannel *ch;
    int stage;                 /* 0 ClientHello, 1 ClientFinish, 2 frames, -1 failed */
    int last_err;
    Buf rx, out;
    /* behaviour */
    bool auto_welcome, ack_commands, auto_snapshot;
    uint32_t window;           /* Welcome.initialCreditBytes */
    uint32_t heartbeat;
    uint32_t rekey_every;
    /* observations */
    uint8_t log_lane[8192], log_kind[8192];
    size_t nlog;
    int hellos;
    uint16_t hs_flags;         /* flags of the last ClientHello */
    uint16_t hello_min, hello_max, hello_platform;
    char hello_version[65], hello_device[129];
    bool hello_resume;
    uint8_t cmds_rx[256][16];  /* every mutating command in arrival order */
    uint8_t cmd_kind[256];
    size_t ncmds_rx;
    uint8_t executed[256][16]; /* idempotent execution set (borgd commands table) */
    size_t nexecuted;
    Buf bulk;
    Buf approve_token;
    int pings, tokens, grants, unsubscribes, list_requests;
    char token[BORG_DPOP_MAX_TOKEN_LEN + 1];
    uint64_t credit[4];        /* our send credit toward the client */
    uint64_t frames_sent;
    /* session model */
    uint8_t sid[16];
    Block blocks[64];
    size_t nblocks;
    uint64_t seq;
    uint32_t snap_id;
    int subscribes;
    bool last_want;
    uint64_t last_from;
    bool corrupt_next_snapshot;
    int focus_count;
    uint8_t last_focus[16];
} Srv;

static void srv_conn_reset(Srv *s) {
    borg_handshake_free(s->hs);
    borg_aead_free(s->ch);
    s->hs = NULL;
    s->ch = NULL;
    s->stage = 0;
    s->rx.len = s->out.len = 0;
    for (int i = 0; i < 4; i++) s->credit[i] = 0;
}

static void srv_init(Srv *s, const Keys *k) {
    memset(s, 0, sizeof(*s));
    s->k = k;
    s->self = k->server;
    memcpy(s->psk, k->psk, BORG_PSK_LEN);
    s->auto_welcome = s->ack_commands = s->auto_snapshot = true;
    s->window = 262144;
    s->heartbeat = 5000;
    OK(borg_random_bytes(s->sid, 16));
    srv_conn_reset(s);
}

static void srv_free(Srv *s) {
    srv_conn_reset(s);
    buf_free(&s->rx);
    buf_free(&s->out);
    buf_free(&s->bulk);
    buf_free(&s->approve_token);
}

/* Seals one frame as-is (tests use it to break the contract on purpose). */
static void srv_send_raw(Srv *s, uint8_t lane, uint8_t kind, uint8_t flags, const uint8_t *p, size_t n) {
    CHECK(s->ch);
    if (s->rekey_every && s->frames_sent && s->frames_sent % s->rekey_every == 0) OK(borg_aead_rekey(s->ch));
    uint8_t *w = malloc(n + BORG_FRAME_OVERHEAD);
    size_t wl = 0;
    CHECK(w);
    OK(borg_aead_seal(s->ch, lane, kind, 0, flags, p, n, w, n + BORG_FRAME_OVERHEAD, &wl));
    buf_add(&s->out, w, wl);
    free(w);
    s->frames_sent++;
}

/* Sends a valid message on its kind's lane, honouring the client's credit; zstd when it shrinks. */
static void srv_send(Srv *s, uint8_t kind, const Buf *msg) {
    const BorgMessageInfo *info = borg_message_info(kind);
    CHECK(info && info->direction == BORG_DIRECTION_DAEMON_TO_CLIENT);
    uint8_t flags = 0;
    const uint8_t *p = msg->d;
    size_t n = msg->len;
    static uint8_t z[1 << 17];
    size_t zl = 0;
    if (info->lane != BORG_LANE_L3_BULK && n > 512 && borg_zstd_compress(p, n, 3, z, sizeof(z), &zl) == 0 && zl < n) {
        flags = BORG_FRAME_FLAG_ZSTD;
        p = z;
        n = zl;
    }
    if (info->lane) {
        CHECK(s->credit[info->lane] >= n); /* the mock honours the client's flow control */
        s->credit[info->lane] -= n;
    }
    srv_send_raw(s, info->lane, kind, flags, p, n);
}

static Block *srv_block(Srv *s, uint64_t id) {
    for (size_t i = 0; i < s->nblocks; i++)
        if (s->blocks[i].id == id) return &s->blocks[i];
    CHECK(s->nblocks < 64);
    Block *b = &s->blocks[s->nblocks++];
    memset(b, 0, sizeof(*b));
    b->id = id;
    return b;
}

static void srv_put(Srv *s, uint64_t id, const char *text) {
    Block *b = srv_block(s, id);
    b->seq = ++s->seq;
    snprintf(b->text, sizeof(b->text), "%s", text);
}

static void build_commit(Srv *s, const Block *b, Buf *out) {
    BorgBuilder bb;
    borg_builder_init(&bb, NULL, 0);
    BorgRenderBlockCommitBuilder r = borg_render_block_commit_init_root(&bb);
    borg_render_block_commit_set_session_id(r, s->sid, 16);
    borg_render_block_commit_set_block_id(r, b->id);
    borg_render_block_commit_set_seq(r, b->seq);
    borg_render_block_commit_set_turn_id(r, 7);
    set_markdown(borg_render_block_commit_init_block(r), b->text);
    finish(&bb, BORG_KIND_RENDER_BLOCK_COMMIT, out);
}

/* Mutates the model and streams it as a RenderBlockCommit. */
static void srv_commit(Srv *s, uint64_t id, const char *text) {
    srv_put(s, id, text);
    Buf m = {0};
    build_commit(s, srv_block(s, id), &m);
    srv_send(s, BORG_KIND_RENDER_BLOCK_COMMIT, &m);
    buf_free(&m);
}

/* appendText delta (model text grows by `add`). */
static void srv_append(Srv *s, uint64_t id, const char *add, bool send) {
    Block *b = srv_block(s, id);
    b->seq = ++s->seq;
    strncat(b->text, add, sizeof(b->text) - strlen(b->text) - 1);
    BorgBuilder bb;
    borg_builder_init(&bb, NULL, 0);
    BorgRenderBlockDeltaBuilder r = borg_render_block_delta_init_root(&bb);
    borg_render_block_delta_set_session_id(r, s->sid, 16);
    borg_render_block_delta_set_block_id(r, id);
    borg_render_block_delta_set_seq(r, b->seq);
    borg_render_block_delta_set_op(r, BORG_DELTA_OP_APPEND_TEXT);
    borg_render_block_delta_set_text(r, add, strlen(add));
    Buf m = {0};
    finish(&bb, BORG_KIND_RENDER_BLOCK_DELTA, &m);
    if (send) srv_send(s, BORG_KIND_RENDER_BLOCK_DELTA, &m);
    buf_free(&m);
}

/* SnapshotBegin, one SnapshotChunk per block newer than `from`, SnapshotEnd. */
static void srv_snapshot(Srv *s, uint64_t from) {
    uint32_t id = ++s->snap_id, count = 0;
    for (size_t i = 0; i < s->nblocks; i++) count += s->blocks[i].seq > from;
    Buf m = {0};
    BorgBuilder bb;
    borg_builder_init(&bb, NULL, 0);
    BorgSnapshotBeginBuilder sb = borg_snapshot_begin_init_root(&bb);
    borg_snapshot_begin_set_session_id(sb, s->sid, 16);
    borg_snapshot_begin_set_snapshot_id(sb, id);
    borg_snapshot_begin_set_block_count(sb, count);
    borg_snapshot_begin_set_base_seq(sb, from);
    finish(&bb, BORG_KIND_SNAPSHOT_BEGIN, &m);
    srv_send(s, BORG_KIND_SNAPSHOT_BEGIN, &m);
    uint32_t idx = 0;
    for (size_t i = 0; i < s->nblocks; i++) {
        Block *b = &s->blocks[i];
        if (b->seq <= from) continue;
        borg_builder_init(&bb, NULL, 0);
        BorgSnapshotChunkBuilder ch = borg_snapshot_chunk_init_root(&bb);
        borg_snapshot_chunk_set_session_id(ch, s->sid, 16);
        borg_snapshot_chunk_set_snapshot_id(ch, id);
        /* a corrupt snapshot skips an index: the client must reject it and keep its cache */
        borg_snapshot_chunk_set_index(ch, s->corrupt_next_snapshot && idx == 1 ? 2 : idx);
        idx++;
        borg_snapshot_chunk_set_block_id(ch, b->id);
        borg_snapshot_chunk_set_seq(ch, b->seq);
        set_markdown(borg_snapshot_chunk_init_block(ch), b->text);
        finish(&bb, BORG_KIND_SNAPSHOT_CHUNK, &m);
        srv_send(s, BORG_KIND_SNAPSHOT_CHUNK, &m);
    }
    s->corrupt_next_snapshot = false;
    borg_builder_init(&bb, NULL, 0);
    BorgSnapshotEndBuilder se = borg_snapshot_end_init_root(&bb);
    borg_snapshot_end_set_session_id(se, s->sid, 16);
    borg_snapshot_end_set_snapshot_id(se, id);
    borg_snapshot_end_set_last_seq(se, s->seq);
    finish(&bb, BORG_KIND_SNAPSHOT_END, &m);
    srv_send(s, BORG_KIND_SNAPSHOT_END, &m);
    buf_free(&m);
}

static void srv_welcome(Srv *s) {
    BorgBuilder bb;
    borg_builder_init(&bb, NULL, 0);
    BorgWelcomeBuilder w = borg_welcome_init_root(&bb);
    uint8_t host[16] = {7};
    borg_welcome_set_server_version(w, "borgd/2", 7);
    borg_welcome_set_host_id(w, host, 16);
    borg_welcome_set_daemon_epoch(w, 99);
    borg_welcome_set_heartbeat_ms(w, s->heartbeat);
    borg_welcome_set_initial_credit_bytes(w, s->window);
    borg_welcome_set_resume_token(w, (const uint8_t *)"resume-me", 9);
    Buf m = {0};
    finish(&bb, BORG_KIND_WELCOME, &m);
    for (int i = 1; i < 4; i++) s->credit[i] = s->window;
    srv_send(s, BORG_KIND_WELCOME, &m);
    buf_free(&m);
}

static void srv_ack(Srv *s, const uint8_t *id, bool dup) {
    BorgBuilder bb;
    borg_builder_init(&bb, NULL, 0);
    BorgCommandAckBuilder a = borg_command_ack_init_root(&bb);
    borg_command_ack_set_client_cmd_id(a, id, 16);
    borg_command_ack_set_status(a, dup ? BORG_ACK_STATUS_DUPLICATE : BORG_ACK_STATUS_ACCEPTED);
    borg_command_ack_set_applied_seq(a, s->seq);
    Buf m = {0};
    finish(&bb, BORG_KIND_COMMAND_ACK, &m);
    srv_send(s, BORG_KIND_COMMAND_ACK, &m);
    buf_free(&m);
}

static void srv_frame(Srv *s, const BorgFrameHeader *h, const uint8_t *p0, size_t n0) {
    static uint8_t dz[65536];
    const uint8_t *p = p0;
    size_t n = n0;
    if (h->flags & BORG_FRAME_FLAG_ZSTD) {
        CHECK(h->lane != BORG_LANE_L3_BULK);
        OK(borg_zstd_decompress(p0, n0, dz, sizeof(dz), &n));
        p = dz;
    }
    if (s->nlog < sizeof(s->log_lane)) {
        s->log_lane[s->nlog] = h->lane;
        s->log_kind[s->nlog++] = h->kind;
    }
    /* Everything the client sends is a valid Cap'n Proto v2 message on its kind's lane. */
    BorgMsg m;
    OK(borg_decode_frame(&m, h->kind, h->lane, p, n));
    const BorgMessageInfo *info = borg_message_info(h->kind);
    CHECK(info->direction == BORG_DIRECTION_CLIENT_TO_DAEMON);
    BorgStruct root = borg_msg_root(&m);
    switch (h->kind) {
    case BORG_KIND_HELLO: {
        BorgHello r = {root};
        s->hellos++;
        s->hello_min = borg_hello_proto_min(r);
        s->hello_max = borg_hello_proto_max(r);
        s->hello_platform = borg_hello_platform(r);
        BorgText v = borg_hello_client_version(r), d = borg_hello_device_name(r);
        memcpy(s->hello_version, v.ptr, v.len);
        s->hello_version[v.len] = 0;
        memcpy(s->hello_device, d.ptr, d.len);
        s->hello_device[d.len] = 0;
        s->hello_resume = borg_hello_has_resume_token(r);
        if (s->auto_welcome) srv_welcome(s);
        break;
    }
    case BORG_KIND_PING: {
        s->pings++;
        BorgPing r = {root};
        BorgBuilder bb;
        borg_builder_init(&bb, NULL, 0);
        BorgPongBuilder pb = borg_pong_init_root(&bb);
        borg_pong_set_nonce(pb, borg_ping_nonce(r));
        borg_pong_set_echo_sent_at_ms(pb, borg_ping_sent_at_ms(r));
        Buf out = {0};
        finish(&bb, BORG_KIND_PONG, &out);
        srv_send(s, BORG_KIND_PONG, &out);
        buf_free(&out);
        break;
    }
    case BORG_KIND_GRANT_CREDIT: {
        BorgGrantCredit r = {root};
        uint16_t lane = borg_grant_credit_lane(r);
        CHECK(lane >= 1 && lane <= 3);
        s->credit[lane] += borg_grant_credit_credit_bytes(r);
        s->grants++;
        break;
    }
    case BORG_KIND_FOCUS_SESSION: {
        BorgFocusSession r = {root};
        BorgData sid = borg_focus_session_session_id(r);
        CHECK(sid.len == 16);
        memcpy(s->last_focus, sid.ptr, 16);
        s->focus_count++;
        break;
    }
    case BORG_KIND_SUBSCRIBE_SESSION: {
        BorgSubscribeSession r = {root};
        CHECK(!memcmp(borg_subscribe_session_session_id(r).ptr, s->sid, 16));
        s->subscribes++;
        s->last_want = borg_subscribe_session_want_snapshot(r);
        s->last_from = borg_subscribe_session_has_from_seq(r) ? borg_subscribe_session_from_seq(r) : 0;
        if (s->auto_snapshot && s->last_want) srv_snapshot(s, s->last_from);
        break;
    }
    case BORG_KIND_UNSUBSCRIBE_SESSION: s->unsubscribes++; break;
    case BORG_KIND_LIST_SESSIONS: s->list_requests++; break;
    case BORG_KIND_TOKEN_REFRESH: {
        BorgText t = borg_token_refresh_dpop_token((BorgTokenRefresh){root});
        memcpy(s->token, t.ptr, t.len);
        s->token[t.len] = 0;
        s->tokens++;
        break;
    }
    default: {
        CHECK(info->mutating && s->ncmds_rx < 256);
        const uint8_t *id = borg_rd_data(root, 0).ptr;
        s->cmd_kind[s->ncmds_rx] = h->kind;
        memcpy(s->cmds_rx[s->ncmds_rx++], id, 16);
        bool seen = false;
        for (size_t i = 0; i < s->nexecuted; i++) seen |= !memcmp(s->executed[i], id, 16);
        if (!seen) memcpy(s->executed[s->nexecuted++], id, 16);
        if (h->kind == BORG_KIND_BLOB_CHUNK_CMD && !seen) {
            BorgData d = borg_blob_chunk_cmd_data((BorgBlobChunkCmd){root});
            buf_add(&s->bulk, d.ptr, d.len);
        }
        if (h->kind == BORG_KIND_APPROVE_ACTION) {
            BorgData t = borg_approve_action_confirmation_token((BorgApproveAction){root});
            s->approve_token.len = 0;
            buf_add(&s->approve_token, t.ptr, t.len);
        }
        if (s->ack_commands) srv_ack(s, id, seen);
        break;
    }
    }
}

static void srv_feed(Srv *s, const uint8_t *data, size_t len) {
    buf_add(&s->rx, data, len);
    for (;;) {
        if (s->stage == 0 || s->stage == 1) {
            if (s->rx.len < 2) return;
            size_t n = (size_t)(s->rx.d[0] | (s->rx.d[1] << 8));
            if (s->rx.len < 2 + n) return;
            if (s->stage == 0) {
                static uint8_t sh[BORG_HANDSHAKE_MAX_PAIRING_MSG_LEN + 2];
                size_t shl = 0;
                uint16_t suite = 0;
                uint8_t dev[16];
                s->hs_flags = 0;
                borg_handshake_peek_client_hello_flags(s->rx.d + 2, n, &suite, &s->hs_flags, dev);
                if (s->hs_flags == BORG_HS_FLAG_PAIRING) /* borgd: the QR's pairing PSK, root-certified host */
                    OK(borg_handshake_new_server_pairing(s->self, s->k->root_pub, s->k->root_pub_len, s->k->cert_sig,
                                                         s->k->cert_sig_len, s->psk, &s->hs));
                else
                    OK(borg_handshake_new_server(s->self, s->k->client_pubid, s->psk, &s->hs));
                s->last_err = borg_handshake_server_respond(s->hs, s->rx.d + 2, n, sh + 2, sizeof(sh) - 2, &shl);
                if (s->last_err) {
                    s->stage = -1;
                    return;
                }
                sh[0] = (uint8_t)shl;
                sh[1] = (uint8_t)(shl >> 8);
                buf_add(&s->out, sh, shl + 2);
                s->stage = 1;
            } else {
                s->last_err = borg_handshake_server_finish(s->hs, s->rx.d + 2, n, &s->ch);
                borg_handshake_free(s->hs);
                s->hs = NULL;
                if (s->last_err) {
                    s->stage = -1;
                    return;
                }
                s->stage = 2;
            }
            buf_drop(&s->rx, 2 + n);
        } else if (s->stage == 2) {
            if (s->rx.len < 16) return;
            size_t n = (size_t)(s->rx.d[4] | (s->rx.d[5] << 8)) + BORG_FRAME_OVERHEAD;
            if (s->rx.len < n) return;
            static uint8_t pt[65536];
            BorgFrameHeader h;
            size_t pl = 0;
            OK(borg_aead_open(s->ch, s->rx.d, n, &h, pt, sizeof(pt), &pl));
            buf_drop(&s->rx, n);
            srv_frame(s, &h, pt, pl);
        } else {
            return;
        }
    }
}

/* ------------------------------------------------------- transport pipe */

typedef struct {
    int cfd, sfd;
    BorgTlsConn *ctls, *stls; /* relay leg: TLS 1.3 over the socketpair */
    Buf c2s, s2c;
    int last_rc;
} Pipe;

static void set_nonblock(int fd) { CHECK(fcntl(fd, F_SETFL, fcntl(fd, F_GETFL) | O_NONBLOCK) == 0); }

static void pipe_open(Pipe *p) {
    int fds[2];
    CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, fds) == 0);
    set_nonblock(fds[0]);
    set_nonblock(fds[1]);
    memset(p, 0, sizeof(*p));
    p->cfd = fds[0];
    p->sfd = fds[1];
}

static void pipe_close(Pipe *p) {
    borg_tls_free(p->ctls);
    borg_tls_free(p->stls);
    if (p->cfd > 0) close(p->cfd);
    if (p->sfd > 0) close(p->sfd);
    buf_free(&p->c2s);
    buf_free(&p->s2c);
    p->ctls = p->stls = NULL;
    p->cfd = p->sfd = -1;
}

static size_t io_write(int fd, BorgTlsConn *t, const uint8_t *d, size_t n) {
    if (!n) return 0;
    if (t) {
        size_t w = 0;
        int rc = borg_tls_write(t, d, n, &w);
        CHECK(rc >= 0);
        return rc == BORG_TLS_OK ? w : 0;
    }
    ssize_t w = write(fd, d, n);
    if (w < 0) {
        CHECK(errno == EAGAIN || errno == EWOULDBLOCK);
        return 0;
    }
    return (size_t)w;
}

static size_t io_read(int fd, BorgTlsConn *t, uint8_t *d, size_t cap) {
    if (t) {
        size_t r = 0;
        int rc = borg_tls_read(t, d, cap, &r);
        CHECK(rc >= 0 && rc != BORG_TLS_EOF);
        return rc == BORG_TLS_OK ? r : 0;
    }
    ssize_t r = read(fd, d, cap);
    if (r < 0) {
        CHECK(errno == EAGAIN || errno == EWOULDBLOCK);
        return 0;
    }
    return (size_t)r;
}

/* Runs client <-> socket <-> mock server until quiescent. */
static void pump(BorgClient *c, Srv *s, Pipe *p, uint64_t now) {
    static uint8_t unit[BORG_CLIENT_MAX_UNIT], rbuf[65536];
    uint64_t gen = borg_client_link_gen(c);
    p->last_rc = 0;
    /* TLS reads may consume records (session tickets) without yielding data: settle after 3 idle rounds. */
    for (int iter = 0, idle = 0; iter < 1000000; iter++) {
        bool progress = false;
        size_t n;
        while (p->c2s.len < (1u << 20) && borg_client_poll_transmit(c, now, unit, sizeof(unit), &n) == BORG_CLIENT_OK) {
            buf_add(&p->c2s, unit, n);
            progress = true;
        }
        if ((n = io_write(p->cfd, p->ctls, p->c2s.d, p->c2s.len))) {
            buf_drop(&p->c2s, n);
            progress = true;
        }
        if ((n = io_read(p->sfd, p->stls, rbuf, sizeof(rbuf)))) {
            if (s->stage >= 0) srv_feed(s, rbuf, n);
            progress = true;
        }
        if (s->out.len) {
            buf_add(&p->s2c, s->out.d, s->out.len);
            s->out.len = 0;
        }
        if ((n = io_write(p->sfd, p->stls, p->s2c.d, p->s2c.len))) {
            buf_drop(&p->s2c, n);
            progress = true;
        }
        if ((n = io_read(p->cfd, p->ctls, rbuf, sizeof(rbuf)))) {
            int rc = borg_client_transport_recv(c, gen, rbuf, n, now);
            if (rc && !p->last_rc) p->last_rc = rc;
            progress = true;
        }
        idle = progress ? 0 : idle + 1;
        if (idle == 3) return;
    }
    CHECK(!"pump did not settle");
}

/* Delivers the server's pending output straight to the client (pipe must be idle). */
static int deliver(BorgClient *c, Srv *s, uint64_t now) {
    int rc = borg_client_transport_recv(c, borg_client_link_gen(c), s->out.d, s->out.len, now);
    s->out.len = 0;
    return rc;
}

/* ------------------------------------------------------------- events */

#define EVS_MAX 1024
typedef struct {
    BorgClientEvent e[EVS_MAX];
    Buf capnp[EVS_MAX]; /* event payloads stay valid only until the next poll: keep copies */
    size_t n;
} Evs;

static Evs g_ev;

static void drain(BorgClient *c) {
    for (size_t i = 0; i < g_ev.n; i++) buf_free(&g_ev.capnp[i]);
    g_ev.n = 0;
    BorgClientEvent e;
    while (borg_client_poll_event(c, &e) == BORG_CLIENT_OK) {
        if (g_ev.n == EVS_MAX) continue;
        CHECK(!e.capnp == !e.capnp_len);
        buf_add(&g_ev.capnp[g_ev.n], e.capnp, e.capnp_len);
        e.capnp = NULL;
        g_ev.e[g_ev.n++] = e;
    }
}

static const BorgClientEvent *find_ev(uint32_t type, size_t *idx) {
    for (size_t i = idx ? *idx : 0; i < g_ev.n; i++)
        if (g_ev.e[i].type == type) {
            if (idx) *idx = i + 1;
            return &g_ev.e[i];
        }
    return NULL;
}

static size_t count_ev(uint32_t type) {
    size_t k = 0;
    for (size_t i = 0; i < g_ev.n; i++) k += g_ev.e[i].type == type;
    return k;
}

static bool has_sync(uint32_t from, uint32_t to) {
    for (size_t i = 0; i < g_ev.n; i++)
        if (g_ev.e[i].type == BORG_EV_SYNC_STATE && g_ev.e[i].prev_state == from && g_ev.e[i].state == to) return true;
    return false;
}

static void tls_attach(Pipe *p) {
    static char pem[8192];
    size_t pem_len = 0;
    BorgTlsServerCtx *sctx = borg_tls_server_ctx_new_ephemeral_selfsigned("relay.test", pem, sizeof(pem), &pem_len);
    CHECK(sctx);
    char path[] = "/tmp/borg_client_ca_XXXXXX";
    int fd = mkstemp(path);
    CHECK(fd >= 0 && write(fd, pem, pem_len) == (ssize_t)pem_len);
    close(fd);
    BorgTlsClientCtx *cctx = borg_tls_client_ctx_new(path, NULL, 0, 1);
    CHECK(cctx);
    unlink(path);
    p->ctls = borg_tls_connect_fd(cctx, p->cfd, "relay.test");
    p->stls = borg_tls_accept_fd(sctx, p->sfd);
    CHECK(p->ctls && p->stls);
    int a = -1, b = -1;
    for (int i = 0; i < 1000 && (a || b); i++) {
        if (a) a = borg_tls_handshake(p->ctls);
        if (b) b = borg_tls_handshake(p->stls);
        CHECK(a >= 0 && b >= 0);
    }
    CHECK(a == 0 && b == 0);
    borg_tls_client_ctx_free(cctx);
    borg_tls_server_ctx_free(sctx);
}

/* Drives the client from DISCONNECTED/DIALING/BACKOFF to ONLINE (+ Welcome when the mock sends it). */
static void go_online(BorgClient *c, Srv *s, Pipe *p, uint64_t now, bool tls) {
    if (borg_client_link_state(c) == BORG_LINK_DISCONNECTED) OK(borg_client_start(c, now));
    if (borg_client_link_state(c) == BORG_LINK_BACKOFF) OK(borg_client_notify_network_change(c, now));
    CHECK(borg_client_link_state(c) == BORG_LINK_DIALING);
    pipe_open(p);
    if (tls) tls_attach(p);
    srv_conn_reset(s);
    OK(borg_client_transport_connected(c, borg_client_link_gen(c), now));
    CHECK(borg_client_link_state(c) == BORG_LINK_HANDSHAKING);
    pump(c, s, p, now);
    OK(p->last_rc);
    CHECK(borg_client_link_state(c) == BORG_LINK_ONLINE);
    CHECK(s->stage == 2);
    CHECK(borg_client_ready(c) == s->auto_welcome);
}

static BorgClient *client_new(const BorgClientConfig *cfg) {
    BorgClient *c = NULL;
    OK(borg_client_new(cfg, &c));
    return c;
}

/* Sets the segment table of a builder whose finish() would refuse the message (raw test bytes). */
static void raw_message(BorgBuilder *b, Buf *out) {
    b->buf[0] = b->buf[1] = b->buf[2] = b->buf[3] = 0;
    uint32_t words = (uint32_t)((b->used - 8) / 8);
    for (int i = 0; i < 4; i++) b->buf[4 + i] = (uint8_t)(words >> (8 * i));
    out->len = 0;
    buf_add(out, b->buf, b->used);
    borg_builder_free(b);
}

/* ================================================================ tests */

static void test_fsm_and_api_contract(const Keys *k) {
    CHECK(borg_link_transition_allowed(BORG_LINK_DISCONNECTED, BORG_LINK_DIALING));
    CHECK(borg_link_transition_allowed(BORG_LINK_HANDSHAKING, BORG_LINK_ONLINE));
    CHECK(!borg_link_transition_allowed(BORG_LINK_DISCONNECTED, BORG_LINK_ONLINE));
    CHECK(!borg_link_transition_allowed(BORG_LINK_DIALING, BORG_LINK_ONLINE));
    CHECK(!borg_link_transition_allowed(BORG_LINK_BACKOFF, BORG_LINK_ONLINE));
    CHECK(!borg_link_transition_allowed(BORG_LINK_AUTH_BLOCKED, BORG_LINK_DIALING));
    CHECK(!borg_link_transition_allowed(BORG_LINK_ONLINE, BORG_LINK_HANDSHAKING));
    CHECK(!borg_link_transition_allowed(9, 0));
    CHECK(borg_sync_transition_allowed(BORG_SYNC_DETACHED, BORG_SYNC_SNAPSHOT_SYNC));
    CHECK(borg_sync_transition_allowed(BORG_SYNC_DETACHED, BORG_SYNC_LIVE)); /* resume from the cached seq */
    CHECK(borg_sync_transition_allowed(BORG_SYNC_LIVE, BORG_SYNC_NEEDS_RESYNC));
    CHECK(borg_sync_transition_allowed(BORG_SYNC_LIVE, BORG_SYNC_SNAPSHOT_SYNC));
    CHECK(!borg_sync_transition_allowed(BORG_SYNC_NEEDS_RESYNC, BORG_SYNC_LIVE));
    CHECK(!borg_sync_transition_allowed(BORG_SYNC_DETACHED, BORG_SYNC_NEEDS_RESYNC));

    /* Pairing-root verification of the host's operational certificate. */
    BorgClientConfig cfg = base_cfg(k, ":memory:");
    cfg.root_public = k->root_pub;
    cfg.root_public_len = k->root_pub_len;
    cfg.server_cert_sig = k->cert_sig;
    cfg.server_cert_sig_len = k->cert_sig_len;
    BorgClient *c = client_new(&cfg);
    borg_client_free(c);
    uint8_t *bad = malloc(k->cert_sig_len);
    CHECK(bad);
    memcpy(bad, k->cert_sig, k->cert_sig_len);
    bad[100] ^= 1;
    cfg.server_cert_sig = bad;
    c = NULL;
    CHECK_RC(borg_client_new(&cfg, &c), BORG_CLIENT_ERR_AUTH);
    CHECK(!c);
    free(bad);

    /* RFC 9562 UUIDv7: big-endian ms timestamp, version 7, variant 10, random tail. */
    uint8_t u1[16], u2[16];
    OK(borg_client_generate_uuidv7(u1, 0x0123456789abull));
    OK(borg_client_generate_uuidv7(u2, 0x0123456789abull));
    CHECK(u1[0] == 0x01 && u1[1] == 0x23 && u1[5] == 0xab && (u1[6] >> 4) == 7 && (u1[8] >> 6) == 2);
    CHECK(memcmp(u1, u2, 16) != 0);

    cfg = base_cfg(k, ":memory:");
    cfg.relay_host_id = NULL;
    c = client_new(&cfg);
    uint8_t sid[16] = {1}, unit[64], id[16];
    size_t n;
    /* Commands are validated Cap'n Proto of their kind; engine-driven kinds are not enqueueable. */
    CHECK_RC(borg_client_enqueue_command(c, BORG_KIND_PING, NULL, unit, 8, 0), BORG_CLIENT_ERR_ARG);
    CHECK_RC(borg_client_enqueue_command(c, BORG_KIND_WELCOME, NULL, unit, 8, 0), BORG_CLIENT_ERR_ARG);
    CHECK_RC(borg_client_enqueue_command(c, 200, NULL, unit, 8, 0), BORG_CLIENT_ERR_ARG);
    memset(unit, 0xa5, sizeof(unit));
    unit[0] = unit[1] = unit[2] = unit[3] = 0; /* one segment whose size runs past the buffer */
    CHECK_RC(borg_client_enqueue_command(c, BORG_KIND_CANCEL_TURN, u1, unit, 64, 0), BORG_CLIENT_ERR_PROTOCOL);
    BorgBuilder b;
    borg_builder_init(&b, NULL, 0);
    BorgCancelTurnBuilder ct = borg_cancel_turn_init_root(&b);
    borg_cancel_turn_set_client_cmd_id(ct, u1, 16);
    borg_cancel_turn_set_session_id(ct, sid, 16);
    Buf msg = {0};
    finish(&b, BORG_KIND_CANCEL_TURN, &msg);
    CHECK_RC(borg_client_enqueue_command(c, BORG_KIND_CANCEL_TURN, u2, msg.d, msg.len, 0), BORG_CLIENT_ERR_ARG);
    OK(borg_client_enqueue_command(c, BORG_KIND_CANCEL_TURN, u1, msg.d, msg.len, 0));
    OK(borg_client_enqueue_command(c, BORG_KIND_CANCEL_TURN, u1, msg.d, msg.len, 0)); /* same id: no-op */
    uint32_t pending = 0;
    OK(borg_client_outbox_count(c, &pending));
    CHECK(pending == 1);
    /* An oversized L3 message never leaves the client (4096 B bulk cap). */
    borg_builder_init(&b, NULL, 0);
    BorgStructBuilder bc = borg_builder_root(&b, BORG_BLOB_CHUNK_CMD_DATA_WORDS, 4);
    uint8_t blob[4000] = {0}, tid[16] = {2};
    borg_wr_data(bc, 0, u2, 16);
    borg_wr_data(bc, 1, tid, 16);
    borg_wr_data(bc, 2, blob, sizeof(blob));
    borg_wr_data(bc, 3, blob, 200); /* unknown (newer) field pushes the frame over 4096 B */
    raw_message(&b, &msg);
    CHECK(msg.len > BORG_PROTO_BULK_MAX_PAYLOAD);
    CHECK_RC(borg_client_enqueue_command(c, BORG_KIND_BLOB_CHUNK_CMD, u2, msg.d, msg.len, 0), BORG_CLIENT_ERR_LIMIT);
    buf_free(&msg);
    /* Non-mutating requests and snapshots need a ready link; typed builders validate their input. */
    CHECK_RC(borg_client_list_sessions(c, 0, 0, 0, NULL, 0), BORG_CLIENT_ERR_STATE);
    OK(borg_client_subscribe(c, sid, 1, 0, 0));
    CHECK_RC(borg_client_request_snapshot(c, sid, 0, 0), BORG_CLIENT_ERR_STATE);
    CHECK_RC(borg_client_subscribe(c, sid, 1, 5, 0), BORG_CLIENT_ERR_ARG); /* from_seq != cached seq */
    CHECK_RC(borg_client_approve_action(c, sid, sid, BORG_APPROVAL_DECISION_APPROVE_ONCE, (const uint8_t *)"short", 5,
                                        NULL, 0, id),
             BORG_CLIENT_ERR_PROTOCOL); /* confirmationToken $minLen(16) */

    CHECK_RC(borg_client_transport_connected(c, 0, 0), BORG_CLIENT_ERR_STALE_GEN); /* no attempt exists */
    CHECK_RC(borg_client_start(c, 0), BORG_CLIENT_ERR_NOT_FOUND);               /* no route enabled */
    CHECK_RC(borg_client_set_route(c, BORG_ROUTE_THIN_RELAY, 1), BORG_CLIENT_ERR_ARG); /* no relay host id */
    OK(borg_client_set_route(c, BORG_ROUTE_DIRECT_LAN, 1));
    OK(borg_client_start(c, 0));
    CHECK(borg_client_link_state(c) == BORG_LINK_DIALING);
    CHECK_RC(borg_client_start(c, 0), BORG_CLIENT_ERR_STATE);
    uint64_t gen = borg_client_link_gen(c);
    CHECK_RC(borg_client_transport_recv(c, gen, (const uint8_t *)"x", 1, 0), BORG_CLIENT_ERR_STATE);
    CHECK_RC(borg_client_poll_transmit(c, 0, unit, sizeof(unit), &n), BORG_CLIENT_IDLE);
    CHECK_RC(borg_client_transport_connected(c, gen + 7, 0), BORG_CLIENT_ERR_STALE_GEN);
    OK(borg_client_transport_connected(c, gen, 0));
    CHECK_RC(borg_client_transport_connected(c, gen, 0), BORG_CLIENT_ERR_STATE); /* HANDSHAKING -> HANDSHAKING */
    CHECK_RC(borg_client_poll_transmit(c, 0, unit, sizeof(unit), &n), BORG_CLIENT_ERR_BUFFER); /* ClientHello */
    CHECK(n > 1000 && n < 2000);
    OK(borg_client_stop(c, 1));
    CHECK(borg_client_link_state(c) == BORG_LINK_DISCONNECTED);
    drain(c);
    CHECK(count_ev(BORG_EV_CLOSE_TRANSPORT) == 1);
    CHECK_RC(borg_client_transport_failed(c, gen, BORG_TRANSPORT_IO, 2), BORG_CLIENT_ERR_STALE_GEN); /* stopped */
    borg_client_free(c);
    printf("ok  FSM tables, root cert, UUIDv7, Cap'n Proto command validation (schema, clientCmdId, 4096 B L3 cap)\n");
}

static void test_hello_welcome_4lanes(const Keys *k) {
    BorgClientConfig cfg = base_cfg(k, ":memory:");
    cfg.rekey_max_frames = 3;
    BorgClient *c = client_new(&cfg);
    OK(borg_client_set_route(c, BORG_ROUTE_LOCAL_IPC, 1));
    Srv s;
    srv_init(&s, k);
    s.rekey_every = 5;
    s.window = 65536;
    Pipe p;
    uint64_t now = 1000;
    go_online(c, &s, &p, now, false);
    /* Hello (kind 1, L0) is the first application frame, Welcome negotiates the session. */
    CHECK(s.hellos == 1 && s.log_kind[0] == BORG_KIND_HELLO && s.log_lane[0] == BORG_LANE_L0_CONTROL);
    CHECK(s.hello_min == 2 && s.hello_max == 2 && s.hello_platform == BORG_PLATFORM_ANDROID);
    CHECK(!strcmp(s.hello_version, "test/2.0") && !strcmp(s.hello_device, "pixel") && !s.hello_resume);
    drain(c);
    const BorgClientEvent *w = find_ev(BORG_EV_WELCOME, NULL);
    CHECK(w && w->heartbeat_ms == 5000 && w->initial_credit == 65536 && w->daemon_epoch == 99);
    BorgMsg m;
    OK(borg_msg_init(&m, g_ev.capnp[w - g_ev.e].d, g_ev.capnp[w - g_ev.e].len));
    CHECK(borg_welcome_server_version(borg_welcome_root(&m)).len == 7);

    /* client -> daemon: L0 SteerTurn, L1 SendPrompt (zstd on the wire), L3 BlobChunkCmd */
    uint8_t sid[16] = {3};
    static char big[20000];
    memset(big, 'a', sizeof(big) - 1);
    OK(borg_client_steer_turn(c, sid, 1, "left", now, NULL));
    OK(borg_client_send_prompt(c, sid, big, NULL, 0, now, NULL));
    uint8_t id[16], tid[16] = {9}, chunk[4000];
    for (size_t i = 0; i < sizeof(chunk); i++) chunk[i] = (uint8_t)(i * 7 + 3);
    BorgBuilder b;
    borg_builder_init(&b, NULL, 0);
    BorgBlobChunkCmdBuilder bc = borg_blob_chunk_cmd_init_root(&b);
    OK(borg_client_generate_uuidv7(id, now));
    borg_blob_chunk_cmd_set_client_cmd_id(bc, id, 16);
    borg_blob_chunk_cmd_set_transfer_id(bc, tid, 16);
    borg_blob_chunk_cmd_set_data(bc, chunk, sizeof(chunk));
    Buf msg = {0};
    finish(&b, BORG_KIND_BLOB_CHUNK_CMD, &msg);
    OK(borg_client_enqueue_command(c, BORG_KIND_BLOB_CHUNK_CMD, id, msg.d, msg.len, now));
    pump(c, &s, &p, now);
    OK(p.last_rc);
    CHECK(s.ncmds_rx == 3 && s.cmd_kind[0] == BORG_KIND_STEER_TURN && s.cmd_kind[1] == BORG_KIND_SEND_PROMPT &&
          s.cmd_kind[2] == BORG_KIND_BLOB_CHUNK_CMD);
    CHECK(s.bulk.len == sizeof(chunk) && !memcmp(s.bulk.d, chunk, sizeof(chunk)));
    drain(c);
    CHECK(count_ev(BORG_EV_COMMAND_ACK) == 3);
    uint32_t pending = 9;
    OK(borg_client_outbox_count(c, &pending));
    CHECK(pending == 0);

    /* daemon -> client: L0 TurnStateChanged, L1 RenderBlockCommit (zstd), L2 SessionSummary, L3 BlobChunkEvt */
    BorgBuilder bb;
    borg_builder_init(&bb, NULL, 0);
    BorgTurnStateChangedBuilder ts = borg_turn_state_changed_init_root(&bb);
    borg_turn_state_changed_set_session_id(ts, s.sid, 16);
    borg_turn_state_changed_set_turn_id(ts, 4);
    borg_turn_state_changed_set_state(ts, BORG_TURN_STATE_RUNNING);
    finish(&bb, BORG_KIND_TURN_STATE_CHANGED, &msg);
    srv_send(&s, BORG_KIND_TURN_STATE_CHANGED, &msg);
    borg_builder_init(&bb, NULL, 0);
    BorgSessionSummaryBuilder sm = borg_session_summary_init_root(&bb);
    borg_session_summary_set_session_id(sm, s.sid, 16);
    borg_session_summary_set_title(sm, "port grail", 10);
    borg_session_summary_set_updated_at_ms(sm, 1234);
    borg_session_summary_set_unread(sm, 2);
    finish(&bb, BORG_KIND_SESSION_SUMMARY, &msg);
    srv_send(&s, BORG_KIND_SESSION_SUMMARY, &msg);
    for (int i = 0; i < 9; i++) { /* 9 x 4 KiB on L3: over half the 64 KiB window */
        borg_builder_init(&bb, NULL, 0);
        BorgBlobChunkEvtBuilder be = borg_blob_chunk_evt_init_root(&bb);
        borg_blob_chunk_evt_set_transfer_id(be, tid, 16);
        borg_blob_chunk_evt_set_offset(be, (uint64_t)i * sizeof(chunk));
        borg_blob_chunk_evt_set_total_len(be, 9 * sizeof(chunk));
        borg_blob_chunk_evt_set_data(be, chunk, sizeof(chunk));
        finish(&bb, BORG_KIND_BLOB_CHUNK_EVT, &msg);
        srv_send(&s, BORG_KIND_BLOB_CHUNK_EVT, &msg);
    }
    pump(c, &s, &p, now); /* subscribing is not needed for the summary; the commit needs LIVE */
    OK(p.last_rc);
    BorgClientStats st;
    OK(borg_client_stats(c, &st));
    CHECK(st.rx_credit[3] < 65536 / 2 + 1024 && s.grants == 0); /* credit returns only as the app consumes */
    drain(c);
    CHECK(count_ev(BORG_EV_TURN_STATE_CHANGED) == 1 && count_ev(BORG_EV_SESSION_SUMMARY) == 1 &&
          count_ev(BORG_EV_BLOB_CHUNK) == 9);
    const BorgClientEvent *tsc = find_ev(BORG_EV_TURN_STATE_CHANGED, NULL);
    CHECK(tsc->turn_id == 4 && tsc->state == BORG_TURN_STATE_RUNNING && !memcmp(tsc->session_id, s.sid, 16));
    size_t bi = 0;
    const BorgClientEvent *be = find_ev(BORG_EV_BLOB_CHUNK, &bi);
    OK(borg_decode_frame(&m, BORG_KIND_BLOB_CHUNK_EVT, BORG_LANE_L3_BULK, g_ev.capnp[bi - 1].d, g_ev.capnp[bi - 1].len));
    BorgData got = borg_blob_chunk_evt_data(borg_blob_chunk_evt_root(&m));
    CHECK(be->lane == 0 && got.len == sizeof(chunk) && !memcmp(got.ptr, chunk, sizeof(chunk)));
    pump(c, &s, &p, now); /* polling returned the credit: GrantCredit(L3) reaches the daemon */
    CHECK(s.grants == 1 && s.credit[3] >= 65536 / 2);
    const BorgCachedSession *cs;
    size_t ncs;
    OK(borg_client_cached_sessions(c, &cs, &ncs));
    CHECK(ncs == 1 && !memcmp(cs[0].session_id, s.sid, 16) && cs[0].updated_at_ms == 1234 && cs[0].unread == 2);
    OK(borg_msg_init(&m, cs[0].summary, cs[0].summary_len));
    CHECK(borg_session_summary_title(borg_session_summary_root(&m)).len == 10);

    /* keys rotated automatically in both directions */
    uint32_t tx = 0, rx = 0, stx = 0, srx = 0;
    OK(borg_client_epochs(c, &tx, &rx));
    OK(borg_aead_epochs(s.ch, &stx, &srx));
    CHECK(tx >= 1 && rx >= 1 && srx == tx && stx == rx);

    /* keepalive Ping after heartbeatMs of silence, srtt from the matching Pong */
    OK(borg_client_tick(c, now + 5000));
    pump(c, &s, &p, now + 5040);
    CHECK(s.pings == 1);
    OK(borg_client_stats(c, &st));
    CHECK(st.srtt_ms == 40);
    CHECK(borg_client_link_state(c) == BORG_LINK_ONLINE);
    printf("ok  hybrid PQC 1-RTT -> Hello/Welcome -> Cap'n Proto on 4 lanes both ways (zstd, rekey tx=%u rx=%u), "
           "GrantCredit on consumption, Ping/Pong RTT\n",
           tx, rx);
    buf_free(&msg);
    pipe_close(&p);
    srv_free(&s);
    borg_client_free(c);
}

/* Every inbound contract violation drops the link with ERR_PROTOCOL and a local PROTOCOL_ERROR. */
static void test_inbound_violations(const Keys *k) {
    BorgClientConfig cfg = base_cfg(k, ":memory:");
    BorgClient *c = client_new(&cfg);
    OK(borg_client_set_route(c, BORG_ROUTE_DIRECT_LAN, 1));
    Srv s;
    srv_init(&s, k);
    Pipe p;
    uint64_t now = 100;
    Buf msg = {0};
    BorgBuilder b;
    /* a valid RenderBlockCommit to misuse */
    srv_put(&s, 1, "hello");
    build_commit(&s, &s.blocks[0], &msg);
    static uint8_t zeros[1 << 20], z[1 << 16];
    size_t zl = 0;
    OK(borg_zstd_compress(zeros, sizeof(zeros), 3, z, sizeof(z), &zl));
    CHECK(zl < 1024);
    /* Cap'n Proto amplification: a root pointer to a struct whose only pointer claims 2^29-1 words. */
    uint8_t amp[8 + 3 * 8] = {0, 0, 0, 0, 3, 0, 0, 0};
    amp[8 + 0] = 0;                 /* root: struct, offset 0 */
    amp[8 + 6] = 1;                 /* dw 0, pc 1 */
    amp[16 + 0] = 1;                /* list, offset 0 */
    amp[16 + 4] = 7 | 0xf8;         /* composite, huge word count */
    amp[16 + 5] = amp[16 + 6] = amp[16 + 7] = 0xff;
    uint8_t garbage[64];
    memset(garbage, 0xc3, sizeof(garbage));
    const char *names[] = {"lane mismatch", "client kind from daemon", "malformed capnp", "unknown kind",
                           "zstd bomb", "pointer amplification", "frame before Welcome", "credit overrun",
                           "zstd on L3"};
    for (int i = 0; i < 9; i++) {
        s.auto_welcome = i != 6;
        s.window = i == 7 ? 64 : 262144;
        go_online(c, &s, &p, now, false);
        drain(c);
        uint8_t kind = 0;
        switch (i) {
        case 0: srv_send_raw(&s, BORG_LANE_L0_CONTROL, kind = BORG_KIND_RENDER_BLOCK_COMMIT, 0, msg.d, msg.len); break;
        case 1: srv_send_raw(&s, BORG_LANE_L1_FOCUSED, kind = BORG_KIND_SEND_PROMPT, 0, msg.d, msg.len); break;
        case 2: srv_send_raw(&s, BORG_LANE_L0_CONTROL, kind = BORG_KIND_PONG, 0, garbage, sizeof(garbage)); break;
        case 3: srv_send_raw(&s, BORG_LANE_L0_CONTROL, kind = 50, 0, msg.d, msg.len); break; /* unknown kind */
        case 4: srv_send_raw(&s, BORG_LANE_L1_FOCUSED, kind = BORG_KIND_RENDER_BLOCK_COMMIT, BORG_FRAME_FLAG_ZSTD, z, zl); break;
        case 5: srv_send_raw(&s, BORG_LANE_L2_BG_SUMMARY, kind = BORG_KIND_SESSION_SUMMARY, 0, amp, sizeof(amp)); break;
        case 6: srv_send_raw(&s, BORG_LANE_L1_FOCUSED, kind = BORG_KIND_RENDER_BLOCK_COMMIT, 0, msg.d, msg.len); break;
        case 7: srv_send_raw(&s, BORG_LANE_L1_FOCUSED, kind = BORG_KIND_RENDER_BLOCK_COMMIT, 0, msg.d, msg.len); break;
        case 8: srv_send_raw(&s, BORG_LANE_L3_BULK, kind = BORG_KIND_BLOB_CHUNK_EVT, BORG_FRAME_FLAG_ZSTD, z, zl); break;
        }
        uint64_t gen = borg_client_link_gen(c);
        CHECK_RC(deliver(c, &s, now), BORG_CLIENT_ERR_PROTOCOL);
        CHECK(borg_client_link_state(c) == BORG_LINK_BACKOFF);
        drain(c);
        const BorgClientEvent *e = find_ev(BORG_EV_PROTOCOL_ERROR, NULL);
        CHECK(e && e->status == BORG_CLIENT_ERR_PROTOCOL && e->kind == kind && e->link_gen == gen && !e->capnp_len);
        CHECK(count_ev(BORG_EV_RENDER_BLOCK_COMMIT) == 0 && count_ev(BORG_EV_SESSION_SUMMARY) == 0);
        OK(borg_client_stop(c, now));
        pipe_close(&p);
        (void)names;
    }
    /* A fatal daemon ProtocolError is surfaced with its message and drops the link too. */
    s.auto_welcome = true;
    s.window = 262144;
    go_online(c, &s, &p, now, false);
    borg_builder_init(&b, NULL, 0);
    BorgProtocolErrorBuilder pe = borg_protocol_error_init_root(&b);
    borg_protocol_error_set_code(pe, BORG_ERROR_CODE_UNAUTHORIZED);
    borg_protocol_error_set_fatal(pe, true);
    borg_protocol_error_set_message(pe, "revoked", 7);
    finish(&b, BORG_KIND_PROTOCOL_ERROR, &msg);
    srv_send(&s, BORG_KIND_PROTOCOL_ERROR, &msg);
    drain(c);
    CHECK_RC(deliver(c, &s, now), BORG_CLIENT_ERR_PROTOCOL);
    drain(c);
    const BorgClientEvent *e = find_ev(BORG_EV_PROTOCOL_ERROR, NULL);
    CHECK(e && e->status == 1 && e->error_code == BORG_ERROR_CODE_UNAUTHORIZED && e->capnp_len && count_ev(BORG_EV_PROTOCOL_ERROR) == 1);
    CHECK(borg_client_link_state(c) == BORG_LINK_BACKOFF);
    pipe_close(&p);
    buf_free(&msg);
    srv_free(&s);
    borg_client_free(c);
    printf("ok  inbound lane/kind/direction mismatch, unknown kind, malformed Cap'n Proto, zstd bomb, pointer "
           "amplification, pre-Welcome frame, credit overrun, fatal ProtocolError -> link dropped\n");
}

static void test_qos_preemption(const Keys *k) {
    BorgClientConfig cfg = base_cfg(k, ":memory:");
    BorgClient *c = client_new(&cfg);
    OK(borg_client_set_route(c, BORG_ROUTE_DIRECT_LAN, 1));
    Srv s;
    srv_init(&s, k);
    Pipe p;
    uint64_t now = 5000;
    go_online(c, &s, &p, now, false);

    /* A 512 KB upload: 128 durable BlobChunkCmd frames queued on lane 3. */
    enum { CHUNKS = 128 };
    static uint8_t blob[CHUNKS * 4000];
    for (size_t i = 0; i < sizeof(blob); i++) blob[i] = (uint8_t)(i * 31 + 7);
    uint8_t tid[16] = {5}, sid[16] = {6}, cancel_id[16], steer_id[16];
    Buf msg = {0};
    for (int i = 0; i < CHUNKS; i++) {
        uint8_t id[16];
        OK(borg_client_generate_uuidv7(id, now));
        BorgBuilder b;
        borg_builder_init(&b, NULL, 0);
        BorgBlobChunkCmdBuilder bc = borg_blob_chunk_cmd_init_root(&b);
        borg_blob_chunk_cmd_set_client_cmd_id(bc, id, 16);
        borg_blob_chunk_cmd_set_transfer_id(bc, tid, 16);
        borg_blob_chunk_cmd_set_offset(bc, (uint64_t)i * 4000);
        borg_blob_chunk_cmd_set_data(bc, blob + (size_t)i * 4000, 4000);
        finish(&b, BORG_KIND_BLOB_CHUNK_CMD, &msg);
        OK(borg_client_enqueue_command(c, BORG_KIND_BLOB_CHUNK_CMD, id, msg.d, msg.len, now));
    }
    static uint8_t u[BORG_CLIENT_MAX_UNIT];
    size_t n;
    Buf held = {0};
    OK(borg_client_poll_transmit(c, now, u, sizeof(u), &n));
    CHECK(u[1] == BORG_LANE_L3_BULK && u[2] == BORG_KIND_BLOB_CHUNK_CMD && n - BORG_FRAME_OVERHEAD <= 4096);
    size_t in_flight = n;
    buf_add(&held, u, n);
    /* Cancel then Steer pressed mid-transfer: the very next units are lane 0. */
    OK(borg_client_cancel_turn(c, sid, 1, 3, now, cancel_id));
    OK(borg_client_steer_turn(c, sid, 3, "stop and use C11", now, steer_id));
    OK(borg_client_poll_transmit(c, now, u, sizeof(u), &n));
    CHECK(u[1] == BORG_LANE_L0_CONTROL && u[2] == BORG_KIND_CANCEL_TURN);
    double latency_ms = (double)(in_flight + n) * 8.0 / 500.0; /* 500 kbps link */
    CHECK(latency_ms < 200.0);
    buf_add(&held, u, n);
    OK(borg_client_poll_transmit(c, now, u, sizeof(u), &n));
    CHECK(u[1] == BORG_LANE_L0_CONTROL && u[2] == BORG_KIND_STEER_TURN);
    buf_add(&held, u, n);
    int rc, bulk = 1;
    while ((rc = borg_client_poll_transmit(c, now, u, sizeof(u), &n)) == BORG_CLIENT_OK) {
        CHECK(u[1] == BORG_LANE_L3_BULK && n - BORG_FRAME_OVERHEAD <= BORG_PROTO_BULK_MAX_PAYLOAD);
        buf_add(&held, u, n);
        bulk++;
    }
    CHECK(rc == BORG_CLIENT_IDLE && bulk == CHUNKS);
    srv_feed(&s, held.d, held.len);
    buf_free(&held);
    pump(c, &s, &p, now);
    OK(p.last_rc);
    CHECK(s.bulk.len == sizeof(blob) && !memcmp(s.bulk.d, blob, sizeof(blob)));
    CHECK(s.ncmds_rx == CHUNKS + 2 && !memcmp(s.cmds_rx[1], cancel_id, 16) && !memcmp(s.cmds_rx[2], steer_id, 16));
    uint32_t pending = 99;
    OK(borg_client_outbox_count(c, &pending));
    CHECK(pending == 0); /* every command acked and retired */

    /* Lane queues are bounded for non-durable traffic too: a full L0 refuses a request. */
    BorgClientConfig small = base_cfg(k, ":memory:");
    small.lane_queue_cap[0] = 64;
    BorgClient *c2 = client_new(&small);
    OK(borg_client_set_route(c2, BORG_ROUTE_DIRECT_LAN, 1));
    Pipe p2;
    go_online(c2, &s, &p2, now, false);
    OK(borg_client_list_sessions(c2, 10, 0, 0, NULL, now));
    CHECK_RC(borg_client_list_sessions(c2, 10, 0, 0, "query", now), BORG_CLIENT_ERR_BUSY);
    pipe_close(&p2);
    borg_client_free(c2);
    printf("ok  QoS: L0 CancelTurn + SteerTurn emitted right behind one in-flight 4 KiB BlobChunkCmd (%.1f ms @500 "
           "kbps), 512 KB upload intact, lane caps enforced\n",
           latency_ms);
    buf_free(&msg);
    pipe_close(&p);
    srv_free(&s);
    borg_client_free(c);
}

static void check_cache(BorgClient *c, const Srv *s) {
    const BorgCachedBlock *v;
    size_t n;
    uint64_t last;
    OK(borg_client_cached_blocks(c, s->sid, &v, &n, &last));
    size_t want = 0;
    for (size_t i = 0; i < s->nblocks; i++) {
        want++;
        bool found = false;
        for (size_t j = 0; j < n; j++)
            if (v[j].block_id == s->blocks[i].id) {
                CHECK(block_text_is(v[j].block, v[j].block_len, s->blocks[i].text));
                CHECK(v[j].seq == s->blocks[i].seq);
                found = true;
            }
        CHECK(found);
    }
    CHECK(n == want && last == s->seq);
}

static void test_snapshot_sync_resync(const Keys *k) {
    BorgClientConfig cfg = base_cfg(k, ":memory:");
    BorgClient *c = client_new(&cfg);
    OK(borg_client_set_route(c, BORG_ROUTE_TAILSCALE, 1));
    Srv s;
    srv_init(&s, k);
    const char *names[] = {"one", "two", "three", "four", "five"};
    for (int i = 0; i < 5; i++) srv_put(&s, (uint64_t)i + 1, names[i]);
    OK(borg_client_subscribe(c, s.sid, 1, 0, 0));
    uint32_t state;
    uint64_t last;
    OK(borg_client_sync_state(c, s.sid, &state, &last));
    CHECK(state == BORG_SYNC_DETACHED && last == 0);

    /* Welcome -> SubscribeSession{wantSnapshot} -> SnapshotBegin/Chunk x5/End -> one transaction -> LIVE */
    Pipe p;
    uint64_t now = 100;
    go_online(c, &s, &p, now, false);
    drain(c);
    CHECK(has_sync(BORG_SYNC_DETACHED, BORG_SYNC_SNAPSHOT_SYNC) && has_sync(BORG_SYNC_SNAPSHOT_SYNC, BORG_SYNC_LIVE));
    const BorgClientEvent *e = find_ev(BORG_EV_SNAPSHOT_APPLIED, NULL);
    CHECK(e && e->seq == 5 && e->block_id == 5);
    CHECK(s.subscribes == 1 && s.last_want && s.last_from == 0);
    OK(borg_client_sync_state(c, s.sid, &state, &last));
    CHECK(state == BORG_SYNC_LIVE && last == 5);
    check_cache(c, &s);

    /* RenderBlockCommit seq 6 applies; its duplicate is ignored; appendText delta seq 7 extends the block. */
    srv_commit(&s, 2, "two v2");
    Buf dup = {0};
    build_commit(&s, srv_block(&s, 2), &dup);
    srv_send(&s, BORG_KIND_RENDER_BLOCK_COMMIT, &dup);
    srv_append(&s, 2, " + streamed tail", true);
    OK(deliver(c, &s, now));
    check_cache(c, &s);
    drain(c);
    e = find_ev(BORG_EV_RENDER_BLOCK_COMMIT, NULL);
    CHECK(e && e->seq == 6 && e->block_id == 2 && e->turn_id == 7 && count_ev(BORG_EV_RENDER_BLOCK_COMMIT) == 1);
    size_t di = 0;
    e = find_ev(BORG_EV_RENDER_BLOCK_DELTA, &di);
    CHECK(e && e->seq == 7);
    /* the event carries the validated RenderBlockDelta for zero-copy renderers */
    BorgMsg m;
    OK(borg_decode_frame(&m, BORG_KIND_RENDER_BLOCK_DELTA, BORG_LANE_L1_FOCUSED, g_ev.capnp[di - 1].d,
                         g_ev.capnp[di - 1].len));
    CHECK(borg_render_block_delta_op(borg_render_block_delta_root(&m)) == BORG_DELTA_OP_APPEND_TEXT);
    BorgClientStats st;
    OK(borg_client_stats(c, &st));
    CHECK(st.deltas_applied == 2 && st.deltas_stale == 1);
    buf_free(&dup);

    /* seq 8 is lost, seq 9 arrives: LIVE -> NEEDS_RESYNC -> SubscribeSession{wantSnapshot, fromSeq 7}
     * -> incremental snapshot -> LIVE @9 */
    srv_put(&s, 6, "six");
    srv_commit(&s, 1, "one v2");
    pump(c, &s, &p, now);
    OK(p.last_rc);
    drain(c);
    CHECK(has_sync(BORG_SYNC_LIVE, BORG_SYNC_NEEDS_RESYNC) && has_sync(BORG_SYNC_NEEDS_RESYNC, BORG_SYNC_SNAPSHOT_SYNC) &&
          has_sync(BORG_SYNC_SNAPSHOT_SYNC, BORG_SYNC_LIVE));
    e = find_ev(BORG_EV_RESYNC_REQUIRED, NULL);
    CHECK(e && e->status == BORG_RESYNC_REASON_SEQ_GAP && e->seq == 7);
    CHECK(s.subscribes == 2 && s.last_want && s.last_from == 7);
    OK(borg_client_sync_state(c, s.sid, &state, &last));
    CHECK(state == BORG_SYNC_LIVE && last == 9);
    check_cache(c, &s);

    /* Live frames while SNAPSHOT_SYNC are rejected; the snapshot then catches up. */
    s.auto_snapshot = false;
    OK(borg_client_request_snapshot(c, s.sid, 9, now));
    pump(c, &s, &p, now);
    srv_commit(&s, 3, "three v2");
    OK(deliver(c, &s, now));
    drain(c);
    e = find_ev(BORG_EV_DELTA_REJECTED, NULL);
    CHECK(e && e->seq == 10 && e->state == BORG_SYNC_SNAPSHOT_SYNC);
    srv_snapshot(&s, 9);
    OK(deliver(c, &s, now));
    OK(borg_client_sync_state(c, s.sid, &state, &last));
    CHECK(state == BORG_SYNC_LIVE && last == 10);
    check_cache(c, &s);

    /* A snapshot with a non-contiguous chunk index is rejected atomically (cache untouched), the client
     * re-requests from its cursor and the stray frames of the dead snapshot are ignored. */
    s.auto_snapshot = true;
    s.corrupt_next_snapshot = true;
    srv_put(&s, 4, "four v2");
    srv_put(&s, 5, "five v2");
    srv_put(&s, 7, "seven");
    s.auto_snapshot = false;
    OK(borg_client_request_snapshot(c, s.sid, 10, now));
    pump(c, &s, &p, now);
    srv_snapshot(&s, 10); /* corrupt */
    s.auto_snapshot = true;
    pump(c, &s, &p, now); /* client rejects, re-requests; mock answers with a good one */
    OK(p.last_rc);
    OK(borg_client_stats(c, &st));
    CHECK(st.snapshots_rejected >= 1 && st.snapshots_applied == 4);
    OK(borg_client_sync_state(c, s.sid, &state, &last));
    CHECK(state == BORG_SYNC_LIVE && last == 13);
    check_cache(c, &s);

    /* Daemon-initiated ResyncRequired (server restart) */
    drain(c);
    BorgBuilder b;
    borg_builder_init(&b, NULL, 0);
    BorgResyncRequiredBuilder rr = borg_resync_required_init_root(&b);
    borg_resync_required_set_reason(rr, BORG_RESYNC_REASON_SERVER_RESTART);
    borg_resync_required_set_last_good_seq(rr, 13);
    borg_resync_required_set_session_id(rr, s.sid, 16);
    Buf msg = {0};
    finish(&b, BORG_KIND_RESYNC_REQUIRED, &msg);
    srv_send(&s, BORG_KIND_RESYNC_REQUIRED, &msg);
    int subs = s.subscribes;
    pump(c, &s, &p, now);
    OK(p.last_rc);
    drain(c);
    e = find_ev(BORG_EV_RESYNC_REQUIRED, NULL);
    CHECK(e && e->status == BORG_RESYNC_REASON_SERVER_RESTART && e->kind == BORG_KIND_RESYNC_REQUIRED && e->capnp_len);
    CHECK(s.subscribes == subs + 1 && has_sync(BORG_SYNC_SNAPSHOT_SYNC, BORG_SYNC_LIVE));

    /* Unsubscribe detaches; later commits are rejected; link loss detaches every scope. */
    OK(borg_client_unsubscribe(c, s.sid, now));
    pump(c, &s, &p, now);
    CHECK(s.unsubscribes == 1);
    OK(borg_client_sync_state(c, s.sid, &state, &last));
    CHECK(state == BORG_SYNC_DETACHED && last == 13);
    srv_commit(&s, 1, "one v3");
    OK(deliver(c, &s, now));
    OK(borg_client_stats(c, &st));
    CHECK(st.deltas_rejected == 2);
    OK(borg_client_subscribe(c, s.sid, 0, 13, now)); /* resume LIVE from the cached seq, no snapshot */
    OK(borg_client_sync_state(c, s.sid, &state, NULL));
    CHECK(state == BORG_SYNC_LIVE);
    pump(c, &s, &p, now);
    CHECK(!s.last_want && s.last_from == 13);
    OK(borg_client_transport_failed(c, borg_client_link_gen(c), BORG_TRANSPORT_IO, now));
    OK(borg_client_sync_state(c, s.sid, &state, &last));
    CHECK(state == BORG_SYNC_DETACHED && last == 13);
    printf("ok  SnapshotBegin/Chunk/End transactional apply, commit/appendText deltas, duplicate drop, seq gap -> "
           "NEEDS_RESYNC -> incremental snapshot, corrupt snapshot rejected, ResyncRequired, unsubscribe/resume\n");
    buf_free(&msg);
    pipe_close(&p);
    srv_free(&s);
    borg_client_free(c);
}

static void test_approval_token_echo(const Keys *k) {
    BorgClientConfig cfg = base_cfg(k, ":memory:");
    BorgClient *c = client_new(&cfg);
    OK(borg_client_set_route(c, BORG_ROUTE_DIRECT_LAN, 1));
    Srv s;
    srv_init(&s, k);
    Pipe p;
    uint64_t now = 77;
    go_online(c, &s, &p, now, false);
    uint8_t approval[16], token[48];
    OK(borg_random_bytes(approval, 16));
    OK(borg_random_bytes(token, sizeof(token)));
    BorgBuilder b;
    borg_builder_init(&b, NULL, 0);
    BorgApprovalRequestedBuilder ar = borg_approval_requested_init_root(&b);
    borg_approval_requested_set_session_id(ar, s.sid, 16);
    borg_approval_requested_set_approval_id(ar, approval, 16);
    borg_approval_requested_set_turn_id(ar, 12);
    borg_approval_requested_set_title(ar, "rm -rf build", 12);
    borg_approval_requested_set_detail(ar, "delete build outputs", 20);
    borg_approval_requested_set_risk(ar, BORG_RISK_LEVEL_HIGH);
    borg_approval_requested_set_confirmation_token(ar, token, sizeof(token));
    borg_approval_requested_set_expires_at_ms(ar, 999999);
    Buf msg = {0};
    finish(&b, BORG_KIND_APPROVAL_REQUESTED, &msg);
    srv_send(&s, BORG_KIND_APPROVAL_REQUESTED, &msg);
    pump(c, &s, &p, now);
    OK(p.last_rc);
    drain(c);
    size_t ai = 0;
    const BorgClientEvent *e = find_ev(BORG_EV_APPROVAL_REQUESTED, &ai);
    CHECK(e && !memcmp(e->approval_id, approval, 16) && !memcmp(e->session_id, s.sid, 16) && e->turn_id == 12 &&
          e->risk == BORG_RISK_LEVEL_HIGH && e->expires_at_ms == 999999);
    /* The app reads confirmationToken from the event's Cap'n Proto and echoes it verbatim. */
    BorgMsg m;
    OK(borg_decode_frame(&m, BORG_KIND_APPROVAL_REQUESTED, BORG_LANE_L0_CONTROL, g_ev.capnp[ai - 1].d,
                         g_ev.capnp[ai - 1].len));
    BorgData t = borg_approval_requested_confirmation_token(borg_approval_requested_root(&m));
    uint8_t cmd[16];
    OK(borg_client_approve_action(c, e->session_id, e->approval_id, BORG_APPROVAL_DECISION_APPROVE_ONCE, t.ptr, t.len,
                                  "ok", now, cmd));
    pump(c, &s, &p, now);
    OK(p.last_rc);
    CHECK(s.ncmds_rx == 1 && s.cmd_kind[0] == BORG_KIND_APPROVE_ACTION && !memcmp(s.cmds_rx[0], cmd, 16));
    CHECK(s.approve_token.len == sizeof(token) && !memcmp(s.approve_token.d, token, sizeof(token)));
    drain(c);
    e = find_ev(BORG_EV_COMMAND_ACK, NULL);
    CHECK(e && !memcmp(e->cmd_id, cmd, 16) && e->ack_status == BORG_ACK_STATUS_ACCEPTED);
    uint32_t pending = 9;
    OK(borg_client_outbox_count(c, &pending));
    CHECK(pending == 0);
    printf("ok  ApprovalRequested -> ApproveAction echoes the exact confirmationToken; CommandAck retires it\n");
    buf_free(&msg);
    pipe_close(&p);
    srv_free(&s);
    borg_client_free(c);
}

static void test_outbox_cold_restart(const Keys *k) {
    char dir[] = "/tmp/borg_client_test_XXXXXX";
    CHECK(mkdtemp(dir));
    char db[256];
    snprintf(db, sizeof(db), "%s/cache.db", dir);
    BorgClientConfig cfg = base_cfg(k, db);
    Srv s;
    srv_init(&s, k);
    char text[40];
    for (int i = 0; i < 40; i++) {
        snprintf(text, sizeof(text), "render block %02d", i);
        srv_put(&s, (uint64_t)(100 + i), text);
    }
    Pipe p;
    uint64_t now = 1000;

    /* Session 1: subscribe, hydrate, summary, then the network dies. */
    BorgClient *c = client_new(&cfg);
    OK(borg_client_set_route(c, BORG_ROUTE_DIRECT_LAN, 1));
    OK(borg_client_subscribe(c, s.sid, 1, 0, now));
    go_online(c, &s, &p, now, false);
    BorgBuilder b;
    borg_builder_init(&b, NULL, 0);
    BorgSessionSummaryBuilder sm = borg_session_summary_init_root(&b);
    borg_session_summary_set_session_id(sm, s.sid, 16);
    borg_session_summary_set_title(sm, "agent: idle", 11);
    borg_session_summary_set_updated_at_ms(sm, 777);
    borg_session_summary_set_pending_approvals(sm, 1);
    borg_session_summary_set_state(sm, BORG_TURN_STATE_AWAITING_APPROVAL);
    Buf msg = {0};
    finish(&b, BORG_KIND_SESSION_SUMMARY, &msg);
    srv_send(&s, BORG_KIND_SESSION_SUMMARY, &msg);
    pump(c, &s, &p, now);
    OK(p.last_rc);
    OK(borg_client_transport_failed(c, borg_client_link_gen(c), BORG_TRANSPORT_IO, now));
    CHECK(borg_client_link_state(c) == BORG_LINK_BACKOFF);
    pipe_close(&p);

    /* Offline: commands are durable before anything is sent. */
    uint8_t ids[5][16], ckpt[16] = {4}, tok[16] = {8};
    OK(borg_client_send_prompt(c, s.sid, "prompt a", NULL, 0, now, ids[0]));
    OK(borg_client_cancel_turn(c, s.sid, 0, 0, now + 1, ids[1]));
    OK(borg_client_approve_action(c, s.sid, ckpt, BORG_APPROVAL_DECISION_DENY, tok, 16, NULL, now + 2, ids[2]));
    OK(borg_client_undo_turn(c, s.sid, ckpt, now + 3, ids[3]));
    OK(borg_client_create_session(c, "/src", "new", "claude", NULL, NULL, now + 4, ids[4]));
    CHECK((ids[0][6] >> 4) == 7 && (ids[0][8] >> 6) == 2); /* UUIDv7 */
    borg_client_free(c); /* process exit */

    /* Cold start, fully offline: cached summaries and RenderBlocks in < 5 ms. */
    double t0 = mono_ms();
    c = client_new(&cfg);
    const BorgCachedSession *cs;
    size_t ns;
    OK(borg_client_cached_sessions(c, &cs, &ns));
    const BorgCachedBlock *cb;
    size_t nb;
    uint64_t last;
    OK(borg_client_cached_blocks(c, s.sid, &cb, &nb, &last));
    double cold_ms = mono_ms() - t0;
    CHECK(cold_ms < 5.0);
    CHECK(ns == 1 && !memcmp(cs[0].session_id, s.sid, 16) && cs[0].last_applied_seq == 40 && cs[0].subscribed == 1 &&
          cs[0].updated_at_ms == 777 && cs[0].pending_approvals == 1 &&
          cs[0].turn_state == BORG_TURN_STATE_AWAITING_APPROVAL && cs[0].sync_state == BORG_SYNC_DETACHED);
    BorgMsg m;
    OK(borg_decode_frame(&m, BORG_KIND_SESSION_SUMMARY, BORG_LANE_L2_BG_SUMMARY, cs[0].summary, cs[0].summary_len));
    CHECK(borg_session_summary_title(borg_session_summary_root(&m)).len == 11);
    CHECK(nb == 40 && last == 40 && cb[17].block_id == 117 && block_text_is(cb[17].block, cb[17].block_len, "render block 17"));
    uint32_t pending;
    OK(borg_client_outbox_count(c, &pending));
    CHECK(pending == 5);

    /* Reconnect #1 (resume token in Hello): all five replayed, FIFO within each lane (L0 Cancel and
     * Approve ahead of the L1 ones); the acks are lost. The session resumes LIVE from its cached seq. */
    OK(borg_client_set_route(c, BORG_ROUTE_DIRECT_LAN, 1));
    s.ack_commands = false;
    int subs = s.subscribes;
    go_online(c, &s, &p, now + 100, false);
    CHECK(s.hello_resume);
    const int order[5] = {1, 2, 0, 3, 4};
    CHECK(s.ncmds_rx == 5 && s.nexecuted == 5);
    for (int i = 0; i < 5; i++) CHECK(!memcmp(s.cmds_rx[i], ids[order[i]], 16));
    OK(borg_client_outbox_count(c, &pending));
    CHECK(pending == 5); /* never retired without CommandAck */
    uint32_t state;
    OK(borg_client_sync_state(c, s.sid, &state, NULL));
    CHECK(state == BORG_SYNC_LIVE && s.subscribes == subs + 1 && !s.last_want && s.last_from == 40);
    OK(borg_client_transport_failed(c, borg_client_link_gen(c), BORG_TRANSPORT_IO, now + 200));
    pipe_close(&p);

    /* Reconnect #2 after a Wi-Fi -> LTE handoff: same clientCmdIds resent, daemon dedups, acks retire. */
    s.ack_commands = true;
    OK(borg_client_notify_network_change(c, now + 300));
    drain(c);
    go_online(c, &s, &p, now + 300, false);
    CHECK(s.ncmds_rx == 10 && s.nexecuted == 5);
    for (int i = 0; i < 5; i++) CHECK(!memcmp(s.cmds_rx[5 + i], ids[order[i]], 16));
    OK(borg_client_outbox_count(c, &pending));
    CHECK(pending == 0);
    drain(c);
    CHECK(count_ev(BORG_EV_COMMAND_ACK) == 5);
    const BorgClientEvent *e = find_ev(BORG_EV_COMMAND_ACK, NULL);
    CHECK(e->ack_status == BORG_ACK_STATUS_DUPLICATE);
    pipe_close(&p);
    borg_client_free(c);

    c = client_new(&cfg); /* retirements are durable too */
    OK(borg_client_outbox_count(c, &pending));
    CHECK(pending == 0);
    borg_client_free(c);
    buf_free(&msg);
    srv_free(&s);
    char cmd[300];
    snprintf(cmd, sizeof(cmd), "rm -rf '%s'", dir);
    CHECK(system(cmd) == 0);
    printf("ok  offline outbox survives restart; cold start %.2f ms (40 RenderBlocks + summary); lane-FIFO replay; "
           "duplicate CommandAck retires; resume LIVE from cached seq\n",
           cold_ms);
}

static void test_unauthenticated_before_online(const Keys *k) {
    BorgClientConfig cfg = base_cfg(k, ":memory:");
    BorgClient *c = client_new(&cfg);
    OK(borg_client_set_route(c, BORG_ROUTE_DIRECT_LAN, 1));
    OK(borg_client_set_route(c, BORG_ROUTE_SSH_TUNNEL, 1));
    uint8_t sid[16] = {9};
    OK(borg_client_subscribe(c, sid, 1, 0, 0));
    OK(borg_client_start(c, 0));
    uint64_t gen = borg_client_link_gen(c);
    OK(borg_client_transport_connected(c, gen, 0));
    /* An AEAD-shaped RenderBlockCommit frame where the ServerHello must be. */
    uint8_t forged[332];
    OK(borg_random_bytes(forged, sizeof(forged)));
    forged[0] = 0x10;
    forged[1] = BORG_LANE_L1_FOCUSED;
    forged[2] = BORG_KIND_RENDER_BLOCK_COMMIT;
    forged[3] = 0;
    forged[4] = 300 & 0xff;
    forged[5] = 300 >> 8;
    CHECK_RC(borg_client_transport_recv(c, gen, forged, sizeof(forged), 0), BORG_CLIENT_ERR_PROTOCOL);
    CHECK(borg_client_link_state(c) == BORG_LINK_DIALING && borg_client_route(c) == BORG_ROUTE_SSH_TUNNEL);
    CHECK(borg_client_link_gen(c) == gen + 1);
    uint32_t state;
    OK(borg_client_sync_state(c, sid, &state, NULL));
    CHECK(state == BORG_SYNC_DETACHED);
    const BorgCachedBlock *v;
    size_t n;
    OK(borg_client_cached_blocks(c, sid, &v, &n, NULL));
    CHECK(n == 0);
    OK(borg_client_stop(c, 1));

    /* Wrong PSK on the host side, then an impostor host identity: AUTH_BLOCKED, no retry loop. */
    for (int round = 0; round < 2; round++) {
        Srv s;
        srv_init(&s, k);
        if (round == 0)
            s.psk[0] ^= 1;
        else
            s.self = k->rogue;
        Pipe p;
        OK(borg_client_start(c, 10));
        pipe_open(&p);
        OK(borg_client_transport_connected(c, borg_client_link_gen(c), 10));
        pump(c, &s, &p, 10);
        CHECK(p.last_rc == BORG_CLIENT_ERR_AUTH);
        CHECK(borg_client_link_state(c) == BORG_LINK_AUTH_BLOCKED);
        CHECK_RC(borg_client_start(c, 20), BORG_CLIENT_ERR_STATE);
        OK(borg_client_tick(c, 1000000));
        CHECK(borg_client_link_state(c) == BORG_LINK_AUTH_BLOCKED);
        CHECK(borg_client_next_deadline_ms(c) == UINT64_MAX);
        OK(borg_client_stop(c, 30));
        pipe_close(&p);
        srv_free(&s);
    }
    printf("ok  unauthenticated frame before ONLINE rejected; wrong PSK / impostor host -> AUTH_BLOCKED\n");
    borg_client_free(c);
}

static void send_turn_state(Srv *s) {
    BorgBuilder b;
    borg_builder_init(&b, NULL, 0);
    BorgTurnStateChangedBuilder ts = borg_turn_state_changed_init_root(&b);
    borg_turn_state_changed_set_session_id(ts, s->sid, 16);
    borg_turn_state_changed_set_turn_id(ts, 1);
    borg_turn_state_changed_set_state(ts, BORG_TURN_STATE_COMPLETED);
    Buf m = {0};
    finish(&b, BORG_KIND_TURN_STATE_CHANGED, &m);
    srv_send(s, BORG_KIND_TURN_STATE_CHANGED, &m);
    buf_free(&m);
}

static void test_tamper_stale_replay(const Keys *k) {
    BorgClientConfig cfg = base_cfg(k, ":memory:");
    BorgClient *c = client_new(&cfg);
    OK(borg_client_set_route(c, BORG_ROUTE_DIRECT_LAN, 1));
    Srv s;
    srv_init(&s, k);
    Pipe p;
    uint64_t now = 0;
    uint8_t buf[64];
    /* byte 20 = ciphertext, byte 6 = stream_id inside the authenticated header */
    const size_t tamper_at[2] = {20, 6};
    for (int i = 0; i < 2; i++) {
        go_online(c, &s, &p, now, false);
        uint64_t gen = borg_client_link_gen(c);
        drain(c);
        send_turn_state(&s);
        s.out.d[tamper_at[i]] ^= 0x01;
        CHECK_RC(deliver(c, &s, now), BORG_CLIENT_ERR_AUTH);
        CHECK(borg_client_link_state(c) == BORG_LINK_BACKOFF);
        drain(c);
        bool closed = false;
        for (size_t j = 0; j < g_ev.n; j++) closed |= g_ev.e[j].type == BORG_EV_CLOSE_TRANSPORT && g_ev.e[j].link_gen == gen;
        CHECK(closed && count_ev(BORG_EV_TURN_STATE_CHANGED) == 0);
        /* the dead transport keeps calling back: rejected by generation */
        CHECK_RC(borg_client_transport_recv(c, gen, buf, 4, now), BORG_CLIENT_ERR_STALE_GEN);
        CHECK_RC(borg_client_transport_failed(c, gen, BORG_TRANSPORT_IO, now), BORG_CLIENT_ERR_STALE_GEN);
        pipe_close(&p);
        now = borg_client_retry_at_ms(c);
        CHECK(now > 0);
        OK(borg_client_tick(c, now));
        CHECK(borg_client_link_state(c) == BORG_LINK_DIALING && borg_client_link_gen(c) == gen + 1);
    }
    BorgClientStats st;
    OK(borg_client_stats(c, &st));
    CHECK(st.stale_callbacks == 4);

    /* replayed frame */
    go_online(c, &s, &p, now, false);
    drain(c);
    send_turn_state(&s);
    Buf copy = {0};
    buf_add(&copy, s.out.d, s.out.len);
    OK(deliver(c, &s, now));
    drain(c);
    CHECK(count_ev(BORG_EV_TURN_STATE_CHANGED) == 1);
    CHECK_RC(borg_client_transport_recv(c, borg_client_link_gen(c), copy.d, copy.len, now), BORG_CLIENT_ERR_PROTOCOL);
    CHECK(borg_client_link_state(c) == BORG_LINK_BACKOFF);
    drain(c);
    CHECK(count_ev(BORG_EV_TURN_STATE_CHANGED) == 0);
    buf_free(&copy);
    printf("ok  tampered ciphertext / tampered AAD / replay drop the link; stale-generation callbacks rejected\n");
    pipe_close(&p);
    srv_free(&s);
    borg_client_free(c);
}

static void test_supervisor(const Keys *k) {
    BorgClientConfig cfg = base_cfg(k, ":memory:");
    cfg.dpop_ttl_ms = 120000;
    BorgClient *c = client_new(&cfg), *twin = client_new(&cfg);
    BorgClient *both[2] = {c, twin};
    for (int i = 0; i < 2; i++) {
        OK(borg_client_set_route(both[i], BORG_ROUTE_THIN_RELAY, 1));
        OK(borg_client_set_route(both[i], BORG_ROUTE_DIRECT_LAN, 1));
        OK(borg_client_set_route(both[i], BORG_ROUTE_TAILSCALE, 1));
    }
    uint64_t now = 10000;
    OK(borg_client_start(c, now));
    drain(c);
    const BorgClientEvent *last = &g_ev.e[g_ev.n - 1];
    CHECK(last->type == BORG_EV_DIAL && last->route == BORG_ROUTE_DIRECT_LAN && last->link_gen == 1);
    /* LAN refused -> immediate failover to Tailscale */
    OK(borg_client_transport_failed(c, 1, BORG_TRANSPORT_IO, now));
    CHECK(borg_client_link_state(c) == BORG_LINK_DIALING && borg_client_route(c) == BORG_ROUTE_TAILSCALE);
    CHECK_RC(borg_client_transport_connected(c, 1, now), BORG_CLIENT_ERR_STALE_GEN); /* late LAN connect */
    /* Tailscale hangs: connect timeout -> relay, with a fresh DPoP admission token */
    CHECK(borg_client_next_deadline_ms(c) == now + 10000);
    OK(borg_client_tick(c, now + 10000));
    now += 10000;
    CHECK(borg_client_route(c) == BORG_ROUTE_THIN_RELAY && borg_client_link_gen(c) == 3);
    char token[BORG_DPOP_MAX_TOKEN_LEN + 1];
    size_t tl;
    OK(borg_client_relay_token(c, token, sizeof(token), &tl));
    BorgJtiCache *jti;
    OK(borg_jti_cache_new(64, &jti));
    BorgDpopClaims claims;
    OK(borg_dpop_verify(k->client_pubid, token, tl, k->relay_host, now, 0, jti, &claims));
    CHECK(claims.exp_ms - claims.iat_ms == 120000);
    /* relay down too -> BACKOFF with deterministic equal-jitter delay */
    OK(borg_client_transport_failed(c, 3, BORG_TRANSPORT_IO, now));
    CHECK(borg_client_link_state(c) == BORG_LINK_BACKOFF);
    CHECK_RC(borg_client_relay_token(c, token, sizeof(token), &tl), BORG_CLIENT_ERR_NOT_FOUND);
    uint64_t r1 = borg_client_retry_at_ms(c) - now;
    CHECK(r1 >= 250 && r1 <= 500);
    /* the twin with the same seed computes the same schedule */
    OK(borg_client_start(twin, now));
    for (int i = 0; i < 3; i++)
        OK(borg_client_transport_failed(twin, borg_client_link_gen(twin), BORG_TRANSPORT_IO, now));
    CHECK(borg_client_retry_at_ms(twin) - now == r1);
    /* repeated failed rounds grow exponentially up to the 30 s cap */
    uint64_t prev_hi = 500;
    for (int round = 2; round <= 9; round++) {
        now = borg_client_retry_at_ms(c);
        OK(borg_client_tick(c, now));
        CHECK(borg_client_link_state(c) == BORG_LINK_DIALING && borg_client_route(c) == BORG_ROUTE_DIRECT_LAN);
        for (int i = 0; i < 3; i++)
            OK(borg_client_transport_failed(c, borg_client_link_gen(c), BORG_TRANSPORT_TIMEOUT, now));
        uint64_t hi = prev_hi * 2 > 30000 ? 30000 : prev_hi * 2, dly = borg_client_retry_at_ms(c) - now;
        CHECK(dly >= hi / 2 && dly <= hi);
        prev_hi = hi;
    }
    CHECK(prev_hi == 30000);
    /* network change (Wi-Fi -> LTE): instant redial at the best route, backoff reset */
    uint64_t gen = borg_client_link_gen(c);
    OK(borg_client_notify_network_change(c, now + 1));
    CHECK(borg_client_link_state(c) == BORG_LINK_DIALING && borg_client_route(c) == BORG_ROUTE_DIRECT_LAN &&
          borg_client_link_gen(c) == gen + 1);
    for (int i = 0; i < 3; i++)
        OK(borg_client_transport_failed(c, borg_client_link_gen(c), BORG_TRANSPORT_IO, now + 1));
    CHECK(borg_client_retry_at_ms(c) - (now + 1) <= 500);
    /* relay refuses our admission -> AUTH_BLOCKED */
    OK(borg_client_notify_network_change(c, now + 2));
    OK(borg_client_transport_failed(c, borg_client_link_gen(c), BORG_TRANSPORT_AUTH, now + 2));
    CHECK(borg_client_link_state(c) == BORG_LINK_AUTH_BLOCKED);
    OK(borg_client_notify_network_change(c, now + 3));
    CHECK(borg_client_link_state(c) == BORG_LINK_AUTH_BLOCKED);
    OK(borg_client_stop(c, now + 4));

    /* liveness: silence -> Ping at heartbeatMs (5 s) -> link declared stale at 12 s */
    Srv s;
    srv_init(&s, k);
    Pipe p;
    OK(borg_client_set_route(c, BORG_ROUTE_THIN_RELAY, 0));
    OK(borg_client_set_route(c, BORG_ROUTE_TAILSCALE, 0));
    /* Local socket accepts but never answers the client hello. Retry without a network hint. */
    now = 60000;
    OK(borg_client_start(c, now));
    OK(borg_client_transport_connected(c, borg_client_link_gen(c), now));
    OK(borg_client_tick(c, now + 10000));
    CHECK(borg_client_link_state(c) == BORG_LINK_BACKOFF);
    now = borg_client_retry_at_ms(c);
    OK(borg_client_tick(c, now));
    CHECK(borg_client_link_state(c) == BORG_LINK_DIALING);
    /* Slow crypto succeeds but Welcome never comes: still one connect budget. */
    s.auto_welcome = false;
    go_online(c, &s, &p, now + 9000, false);
    CHECK(!borg_client_ready(c) && borg_client_next_deadline_ms(c) == now + 10000);
    OK(borg_client_tick(c, now + 10000));
    CHECK(borg_client_link_state(c) == BORG_LINK_BACKOFF);
    pipe_close(&p);
    s.auto_welcome = true;
    now = 100000;
    OK(borg_client_tick(c, now));
    go_online(c, &s, &p, now, false);
    OK(borg_client_tick(c, now + 5000));
    static uint8_t u[BORG_CLIENT_MAX_UNIT];
    size_t n;
    OK(borg_client_poll_transmit(c, now + 5000, u, sizeof(u), &n));
    CHECK(u[1] == BORG_LANE_L0_CONTROL && u[2] == BORG_KIND_PING);
    CHECK(borg_client_next_deadline_ms(c) == now + 10000); /* next Ping slot */
    OK(borg_client_tick(c, now + 11999));
    CHECK(borg_client_link_state(c) == BORG_LINK_ONLINE);
    OK(borg_client_tick(c, now + 12000));
    CHECK(borg_client_link_state(c) == BORG_LINK_BACKOFF);
    pipe_close(&p);
    /* network change while ONLINE: probe Ping, dead socket detected within 2.5 s */
    now += 20000;
    go_online(c, &s, &p, now, false);
    OK(borg_client_notify_network_change(c, now));
    OK(borg_client_poll_transmit(c, now, u, sizeof(u), &n));
    CHECK(u[2] == BORG_KIND_PING);
    OK(borg_client_tick(c, now + 2500));
    CHECK(borg_client_link_state(c) == BORG_LINK_BACKOFF);
    pipe_close(&p);
    /* ...but a live socket answers the probe with a Pong and stays up */
    now += 20000;
    go_online(c, &s, &p, now, false);
    OK(borg_client_notify_network_change(c, now));
    pump(c, &s, &p, now + 80);
    OK(borg_client_tick(c, now + 2500));
    CHECK(borg_client_link_state(c) == BORG_LINK_ONLINE);
    OK(borg_client_stop(c, now + 2600));
    pipe_close(&p);

    /* relay leg over borg_tls (TLS 1.3) with a TokenRefresh carrying a fresh DPoP 60 s before expiry */
    OK(borg_client_set_route(c, BORG_ROUTE_DIRECT_LAN, 0));
    OK(borg_client_set_route(c, BORG_ROUTE_THIN_RELAY, 1));
    now += 100000;
    go_online(c, &s, &p, now, true);
    CHECK(borg_client_route(c) == BORG_ROUTE_THIN_RELAY);
    uint64_t t = now;
    int trc = BORG_CLIENT_OK;
    while (s.tokens == 0 && trc == BORG_CLIENT_OK && t < now + 70000) {
        t += 5000;
        trc = borg_client_tick(c, t);
        pump(c, &s, &p, t);
        OK(p.last_rc);
        CHECK(borg_client_link_state(c) == BORG_LINK_ONLINE);
    }
    CHECK(t == now + 60000);
    OK(borg_client_relay_token(c, token, sizeof(token), &tl));
    OK(borg_dpop_verify(k->client_pubid, token, tl, k->relay_host, t, 0, jti, &claims));
    CHECK(claims.iat_ms == t);
    CHECK(tl <= BORG_DPOP_MAX_TOKEN_LEN);
    CHECK(trc == BORG_CLIENT_OK && s.tokens == 1 && !strcmp(s.token, token));
    OK(borg_client_list_sessions(c, 0, 0, 1, "relay", t));
    pump(c, &s, &p, t);
    OK(p.last_rc);
    CHECK(s.list_requests == 1);
    /* M1 regressions: backward clock step, +40s wake probe-over-liveness, and 0ms first redial */
    {
        BorgClientConfig mc = base_cfg(k, ":memory:");
        BorgClient *m = client_new(&mc);
        OK(borg_client_set_route(m, BORG_ROUTE_DIRECT_LAN, 1));
        Srv ms; srv_init(&ms, k);
        Pipe mp;
        uint64_t t = 500000;
        go_online(m, &ms, &mp, t, false);
        CHECK(borg_client_link_state(m) == BORG_LINK_ONLINE && borg_client_ready(m));
        /* 5 ms backward clock step must not wrap_sub underflow and drop the link */
        OK(borg_client_tick(m, t - 5));
        CHECK(borg_client_link_state(m) == BORG_LINK_ONLINE);
        /* +40 s screen-off wake: notify_network_change sets 2.5 s probe overriding 12 s liveness */
        uint64_t wake = t + 40000;
        OK(borg_client_notify_network_change(m, wake));
        OK(borg_client_tick(m, wake + 100));
        CHECK(borg_client_link_state(m) == BORG_LINK_ONLINE);
        pump(m, &ms, &mp, wake + 200);
        CHECK(borg_client_link_state(m) == BORG_LINK_ONLINE);
        /* First online IO drop enters BACKOFF with retry_at == now for instant redial */
        OK(borg_client_transport_failed(m, borg_client_link_gen(m), BORG_TRANSPORT_IO, wake + 300));
        CHECK(borg_client_link_state(m) == BORG_LINK_BACKOFF && borg_client_retry_at_ms(m) == wake + 300);
        OK(borg_client_tick(m, wake + 300));
        CHECK(borg_client_link_state(m) == BORG_LINK_DIALING);
        pipe_close(&mp); srv_free(&ms); borg_client_free(m);
    }
    printf("ok  supervisor: route priority + failover, stale gen, jittered backoff (cap 30 s), network change, "
           "AUTH_BLOCKED, liveness/probe, relay over TLS + TokenRefresh(DPoP)\n");
    borg_jti_cache_free(jti);
    pipe_close(&p);
    srv_free(&s);
    borg_client_free(c);
    borg_client_free(twin);
}

/* First contact from QR data only: pairing handshake -> ONLINE -> Welcome -> Snapshot, the host
 * identity persisted; reopening the cache reconnects with the normal flags=0 handshake. */
static void test_first_contact_pairing(const Keys *k) {
    char dir[] = "/tmp/borg_client_pair_XXXXXX";
    CHECK(mkdtemp(dir));
    char db[256], db2[256];
    snprintf(db, sizeof(db), "%s/cache.db", dir);
    snprintf(db2, sizeof(db2), "%s/other.db", dir);
    uint8_t host_id[16], root_sha[32], bad_sha[32];
    unsigned int dl = 32;
    OK(borg_identity_device_id(k->server, host_id));
    CHECK(EVP_Digest(k->root_pub, k->root_pub_len, root_sha, &dl, EVP_sha256(), NULL) == 1);
    memcpy(bad_sha, root_sha, 32);
    bad_sha[9] ^= 1;
    BorgClientConfig cfg = base_cfg(k, db);
    BorgClient *c = NULL;
    CHECK_RC(borg_client_new_pairing(&cfg, host_id, root_sha, &c), BORG_CLIENT_ERR_ARG); /* identity given */
    cfg.server_identity_public = NULL;
    cfg.server_identity_public_len = 0;
    cfg.relay_host_id = NULL;
    CHECK_RC(borg_client_new(&cfg, &c), BORG_CLIENT_ERR_ARG);
    CHECK_RC(borg_client_new_pairing(&cfg, NULL, root_sha, &c), BORG_CLIENT_ERR_ARG);
    CHECK_RC(borg_client_new_pairing(&cfg, host_id, NULL, &c), BORG_CLIENT_ERR_ARG);

    OK(borg_client_new_pairing(&cfg, host_id, root_sha, &c));
    CHECK(borg_client_is_paired(c) == 0);
    char ticket[64];
    size_t tl = 0;
    CHECK_RC(borg_client_pair_relay_ticket(c, ticket, 43, &tl), BORG_CLIENT_ERR_BUFFER);
    OK(borg_client_pair_relay_ticket(c, ticket, sizeof(ticket), &tl));
    CHECK(tl == 43 && strlen(ticket) == 43 && strspn(ticket, "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz"
                                                                 "0123456789-_") == 43);
    OK(borg_client_set_route(c, BORG_ROUTE_THIN_RELAY, 1)); /* relay host defaults to the QR host id */
    OK(borg_client_set_route(c, BORG_ROUTE_THIN_RELAY, 0));
    OK(borg_client_set_route(c, BORG_ROUTE_DIRECT_LAN, 1));
    Srv s;
    srv_init(&s, k);
    srv_put(&s, 1, "paired block");
    OK(borg_client_subscribe(c, s.sid, 1, 0, 0));
    Pipe p;
    uint64_t now = 100;
    go_online(c, &s, &p, now, false);
    CHECK(s.hs_flags == BORG_HS_FLAG_PAIRING && s.hellos == 1);
    CHECK(borg_client_is_paired(c) == 1);
    CHECK_RC(borg_client_pair_relay_ticket(c, ticket, sizeof(ticket), &tl), BORG_CLIENT_ERR_NOT_FOUND);
    drain(c);
    CHECK(find_ev(BORG_EV_WELCOME, NULL));
    const BorgClientEvent *e = find_ev(BORG_EV_SNAPSHOT_APPLIED, NULL);
    CHECK(e && e->seq == 1 && e->block_id == 1);
    pipe_close(&p);
    borg_client_free(c);

    /* Same cache, same QR config: already paired, lean reconnect. */
    OK(borg_client_new_pairing(&cfg, host_id, root_sha, &c));
    CHECK(borg_client_is_paired(c) == 1);
    CHECK_RC(borg_client_pair_relay_ticket(c, ticket, sizeof(ticket), &tl), BORG_CLIENT_ERR_NOT_FOUND);
    OK(borg_client_set_route(c, BORG_ROUTE_DIRECT_LAN, 1));
    go_online(c, &s, &p, now, false);
    CHECK(s.hs_flags == 0 && s.hellos == 2);
    pipe_close(&p);
    borg_client_free(c);

    /* A stored pairing for another QR is not adopted. */
    uint8_t other_host[16];
    memcpy(other_host, host_id, 16);
    other_host[3] ^= 1;
    OK(borg_client_new_pairing(&cfg, other_host, root_sha, &c));
    CHECK(borg_client_is_paired(c) == 0);
    borg_client_free(c);

    /* Wrong root digest: AUTH_BLOCKED and nothing persisted. */
    cfg.db_path = db2;
    OK(borg_client_new_pairing(&cfg, host_id, bad_sha, &c));
    OK(borg_client_set_route(c, BORG_ROUTE_DIRECT_LAN, 1));
    OK(borg_client_start(c, now));
    pipe_open(&p);
    srv_conn_reset(&s);
    OK(borg_client_transport_connected(c, borg_client_link_gen(c), now));
    pump(c, &s, &p, now);
    CHECK(p.last_rc == BORG_CLIENT_ERR_AUTH);
    CHECK(borg_client_link_state(c) == BORG_LINK_AUTH_BLOCKED && borg_client_is_paired(c) == 0);
    pipe_close(&p);
    borg_client_free(c);
    OK(borg_client_new_pairing(&cfg, host_id, root_sha, &c));
    CHECK(borg_client_is_paired(c) == 0);
    borg_client_free(c);

    srv_free(&s);
    char cmd[300];
    snprintf(cmd, sizeof(cmd), "rm -rf '%s'", dir);
    CHECK(system(cmd) == 0);
    printf("ok  first-contact pairing from QR data -> Welcome + snapshot -> persisted -> flags=0 reconnect; "
           "wrong root digest AUTH_BLOCKED, nothing persisted\n");
}

typedef struct {
    const char *db_path;
    pthread_mutex_t mu;
    pthread_cond_t cv;
    bool locked;
    int rc;
} LockHolder;

static void *hold_write_lock_thread(void *arg) {
    LockHolder *lh = arg;
    sqlite3 *db = NULL;
    int rc = sqlite3_open_v2(lh->db_path, &db, SQLITE_OPEN_READWRITE, NULL);
    if (rc == SQLITE_OK) {
        sqlite3_busy_timeout(db, 5000);
        rc = sqlite3_exec(db, "BEGIN IMMEDIATE; INSERT OR REPLACE INTO meta(k,v) VALUES('lock_probe', X'01');",
                          NULL, NULL, NULL);
    }
    pthread_mutex_lock(&lh->mu);
    lh->rc = rc;
    lh->locked = true;
    pthread_cond_signal(&lh->cv);
    pthread_mutex_unlock(&lh->mu);
    if (rc == SQLITE_OK) {
        struct timespec slp = {0, 80 * 1000 * 1000L}; /* 80 ms write lock */
        nanosleep(&slp, NULL);
        sqlite3_exec(db, "COMMIT;", NULL, NULL, NULL);
    }
    if (db) sqlite3_close(db);
    return NULL;
}

static void enqueue_blob_chunk(BorgClient *c, const uint8_t tid[16], uint64_t off, uint64_t now, uint8_t out_id[16]) {
    uint8_t data[256];
    memset(data, (int)(off & 0xff), sizeof(data));
    OK(borg_client_generate_uuidv7(out_id, now));
    BorgBuilder b;
    borg_builder_init(&b, NULL, 0);
    BorgBlobChunkCmdBuilder bc = borg_blob_chunk_cmd_init_root(&b);
    borg_blob_chunk_cmd_set_client_cmd_id(bc, out_id, 16);
    borg_blob_chunk_cmd_set_transfer_id(bc, tid, 16);
    borg_blob_chunk_cmd_set_offset(bc, off);
    borg_blob_chunk_cmd_set_data(bc, data, sizeof(data));
    Buf msg = {0};
    finish(&b, BORG_KIND_BLOB_CHUNK_CMD, &msg);
    OK(borg_client_enqueue_command(c, BORG_KIND_BLOB_CHUNK_CMD, out_id, msg.d, msg.len, now));
    buf_free(&msg);
}

/* Shared client.db contract across multiple live BorgClient instances:
 * 1. Transient SQLite write-lock contention waits via busy_timeout + BEGIN IMMEDIATE instead of
 *    dropping the daemon link (which would miss TurnStateChanged / leave TUI stuck ready).
 * 2. Live clients sharing client.db do not steal each other's in-flight outbox commands (including
 *    chunked blob uploads) or count them in outbox_count; clean exit releases rows for replay.
 * 3. Disk-full/read-only DB during live on_summary and on_ack falls back to :memory: instead of
 *    tearing down the connection. */
static void test_shared_db_concurrency_and_outbox(const Keys *k) {
    char dir[] = "/tmp/borg-client-shared-XXXXXX";
    CHECK(mkdtemp(dir) != NULL);
    char db[256];
    snprintf(db, sizeof db, "%s/client.db", dir);
    BorgClientConfig cfg = base_cfg(k, db);

    Srv s1, s2;
    srv_init(&s1, k);
    srv_init(&s2, k);
    memcpy(s2.sid, s1.sid, 16);
    uint8_t sid2[16];
    memcpy(sid2, s1.sid, 16);
    sid2[0] ^= 0x55;
    Pipe p1, p2;
    uint64_t now = 50000;

    BorgClient *c1 = client_new(&cfg);
    OK(borg_client_set_route(c1, BORG_ROUTE_DIRECT_LAN, 1));
    OK(borg_client_subscribe(c1, s1.sid, 1, 0, now));
    go_online(c1, &s1, &p1, now, false);
    drain(c1);

    /* Hold a real write lock on client.db from another connection while c1 uploads chunks,
     * sends a prompt, and receives SessionSummary + TurnStateChanged(RUNNING) + CommandAck. */
    LockHolder lh = {.db_path = db, .mu = PTHREAD_MUTEX_INITIALIZER, .cv = PTHREAD_COND_INITIALIZER};
    pthread_t th;
    CHECK(pthread_create(&th, NULL, hold_write_lock_thread, &lh) == 0);
    pthread_mutex_lock(&lh.mu);
    while (!lh.locked) pthread_cond_wait(&lh.cv, &lh.mu);
    pthread_mutex_unlock(&lh.mu);
    CHECK(lh.rc == SQLITE_OK);

    uint8_t tid[16] = {7}, cid[16], prompt_id[16];
    enqueue_blob_chunk(c1, tid, 0, now, cid);
    OK(borg_client_send_prompt(c1, s1.sid, "contended prompt", NULL, 0, now + 1, prompt_id));

    BorgBuilder b;
    borg_builder_init(&b, NULL, 0);
    BorgTurnStateChangedBuilder ts = borg_turn_state_changed_init_root(&b);
    borg_turn_state_changed_set_session_id(ts, s1.sid, 16);
    borg_turn_state_changed_set_turn_id(ts, 1);
    borg_turn_state_changed_set_state(ts, BORG_TURN_STATE_RUNNING);
    Buf ts_msg = {0};
    finish(&b, BORG_KIND_TURN_STATE_CHANGED, &ts_msg);
    srv_send(&s1, BORG_KIND_TURN_STATE_CHANGED, &ts_msg);
    buf_free(&ts_msg);

    borg_builder_init(&b, NULL, 0);
    BorgSessionSummaryBuilder sm = borg_session_summary_init_root(&b);
    borg_session_summary_set_session_id(sm, s1.sid, 16);
    borg_session_summary_set_title(sm, "agent running", 13);
    borg_session_summary_set_updated_at_ms(sm, now + 2);
    borg_session_summary_set_state(sm, BORG_TURN_STATE_RUNNING);
    Buf sm_msg = {0};
    finish(&b, BORG_KIND_SESSION_SUMMARY, &sm_msg);
    srv_send(&s1, BORG_KIND_SESSION_SUMMARY, &sm_msg);
    buf_free(&sm_msg);

    pump(c1, &s1, &p1, now + 2);
    OK(p1.last_rc);
    CHECK(pthread_join(th, NULL) == 0);
    CHECK(borg_client_link_state(c1) == BORG_LINK_ONLINE);
    drain(c1);
    const BorgClientEvent *tev = find_ev(BORG_EV_TURN_STATE_CHANGED, NULL);
    CHECK(tev && tev->turn_id == 1 && tev->state == BORG_TURN_STATE_RUNNING);
    uint32_t pending = 99;
    OK(borg_client_outbox_count(c1, &pending));
    CHECK(pending == 0);

    /* Multi-client outbox isolation: c1 has 5 un-acked commands (4 blob chunks + 1 prompt) in
     * shared client.db while c2 opens the same DB, connects, and sends its own prompt. */
    s1.ack_commands = false;
    size_t s1_before = s1.ncmds_rx;
    uint8_t c1_ids[5][16];
    for (int i = 0; i < 4; i++) enqueue_blob_chunk(c1, tid, (uint64_t)i * 256, now + 10 + (uint64_t)i, c1_ids[i]);
    OK(borg_client_send_prompt(c1, s1.sid, "c1 prompt", NULL, 0, now + 15, c1_ids[4]));
    pump(c1, &s1, &p1, now + 15);
    OK(p1.last_rc);
    CHECK(s1.ncmds_rx == s1_before + 5);
    OK(borg_client_outbox_count(c1, &pending));
    CHECK(pending == 5);

    BorgClient *c2 = client_new(&cfg);
    OK(borg_client_set_route(c2, BORG_ROUTE_DIRECT_LAN, 1));
    go_online(c2, &s2, &p2, now + 20, false);
    OK(borg_client_outbox_count(c2, &pending));
    CHECK(pending == 0); /* c2 does not count c1's live in-flight outbox rows */
    CHECK(s2.ncmds_rx == 0); /* c2 did not steal c1's in-flight commands on Welcome */

    uint8_t c2_id[16];
    OK(borg_client_send_prompt(c2, sid2, "c2 prompt", NULL, 0, now + 25, c2_id));
    pump(c2, &s2, &p2, now + 25);
    OK(p2.last_rc);
    CHECK(s2.ncmds_rx == 1 && !memcmp(s2.cmds_rx[0], c2_id, 16));
    OK(borg_client_outbox_count(c2, &pending));
    CHECK(pending == 0);
    OK(borg_client_outbox_count(c1, &pending));
    CHECK(pending == 5);

    /* c1 reconnects with acks enabled: replays and retires all 5 of its own commands. */
    s1.ack_commands = true;
    OK(borg_client_transport_failed(c1, borg_client_link_gen(c1), BORG_TRANSPORT_IO, now + 30));
    pipe_close(&p1);
    OK(borg_client_notify_network_change(c1, now + 35));
    drain(c1);
    go_online(c1, &s1, &p1, now + 35, false);
    OK(borg_client_outbox_count(c1, &pending));
    CHECK(pending == 0);

    /* Clean exit of c1 releases an un-acked command so a fresh c3 can replay it. */
    s1.ack_commands = false;
    uint8_t orphan_id[16];
    OK(borg_client_send_prompt(c1, s1.sid, "after c1 exit", NULL, 0, now + 40, orphan_id));
    OK(borg_client_outbox_count(c1, &pending));
    CHECK(pending == 1);
    pipe_close(&p1);
    borg_client_free(c1);

    BorgClient *c3 = client_new(&cfg);
    OK(borg_client_outbox_count(c3, &pending));
    CHECK(pending == 1);
    s1.ack_commands = true;
    OK(borg_client_set_route(c3, BORG_ROUTE_DIRECT_LAN, 1));
    go_online(c3, &s1, &p1, now + 50, false);
    OK(borg_client_outbox_count(c3, &pending));
    CHECK(pending == 0);

    pipe_close(&p1);
    pipe_close(&p2);
    borg_client_free(c2);
    borg_client_free(c3);
    srv_free(&s1);
    srv_free(&s2);
    char rm_cmd[300];
    snprintf(rm_cmd, sizeof rm_cmd, "rm -rf '%s'", dir);
    CHECK(system(rm_cmd) == 0);
    printf("ok  shared client.db: concurrent writer waits without link drop, outbox isolated across live clients, "
           "clean exit releases for replay\n");
}

static void test_disk_full_fallback(const Keys *k) {
    char dir[] = "/tmp/borg-client-ro-XXXXXX";
    CHECK(mkdtemp(dir) != NULL);
    char db[256];
    snprintf(db, sizeof db, "%s/client.db", dir);
    BorgClientConfig cfg = base_cfg(k, db);
    BorgClient *c = NULL;
    OK(borg_client_new(&cfg, &c));
    Srv s;
    srv_init(&s, k);
    Pipe p;
    OK(borg_client_set_route(c, BORG_ROUTE_DIRECT_LAN, 1));
    OK(borg_client_subscribe(c, s.sid, 1, 0, 100));
    go_online(c, &s, &p, 150, false);
    /* Advance the per-lane outbox cursor on the durable database first; a fresh :memory: DB whose
     * AUTOINCREMENT restarts at 1 must keep sending commands after the fallback, not strand every
     * new row below that cursor. */
    uint8_t warm_id[16] = {0};
    OK(borg_client_send_prompt(c, s.sid, "before disk full", NULL, 0, 160, warm_id));
    pump(c, &s, &p, 165);
    OK(p.last_rc);
    CHECK(s.ncmds_rx == 1 && s.cmd_kind[0] == BORG_KIND_SEND_PROMPT && !memcmp(s.cmds_rx[0], warm_id, 16));
    /* Make the database + WAL files read-only so subsequent disk writes fail like a full/RO disk. */
    char wal[280], shm[280];
    snprintf(wal, sizeof wal, "%s-wal", db);
    snprintf(shm, sizeof shm, "%s-shm", db);
    CHECK(chmod(db, 0444) == 0);
    (void)chmod(wal, 0444);
    (void)chmod(shm, 0444);
    CHECK(chmod(dir, 0555) == 0);
    /* Enqueueing a prompt, receiving SessionSummary + CommandAck, and subscribing must fall back
     * cleanly to :memory: without dropping the live link. RLIMIT_FSIZE makes the already-open
     * SQLite file fail writes with SQLITE_FULL deterministically (chmod alone does not revoke
     * write access on existing descriptors). */
    struct rlimit fs_old;
    CHECK(getrlimit(RLIMIT_FSIZE, &fs_old) == 0);
    struct rlimit fs_zero = {0, fs_old.rlim_max};
    signal(SIGXFSZ, SIG_IGN);
    CHECK(setrlimit(RLIMIT_FSIZE, &fs_zero) == 0);
    uint8_t cmd_id[16] = {0};
    OK(borg_client_send_prompt(c, s.sid, "free disk space", NULL, 0, 200, cmd_id));
    BorgBuilder b;
    borg_builder_init(&b, NULL, 0);
    BorgSessionSummaryBuilder sm = borg_session_summary_init_root(&b);
    borg_session_summary_set_session_id(sm, s.sid, 16);
    borg_session_summary_set_title(sm, "ro fallback", 11);
    borg_session_summary_set_updated_at_ms(sm, 205);
    borg_session_summary_set_state(sm, BORG_TURN_STATE_RUNNING);
    Buf sm_msg = {0};
    finish(&b, BORG_KIND_SESSION_SUMMARY, &sm_msg);
    srv_send(&s, BORG_KIND_SESSION_SUMMARY, &sm_msg);
    buf_free(&sm_msg);
    pump(c, &s, &p, 205);
    CHECK(setrlimit(RLIMIT_FSIZE, &fs_old) == 0);
    OK(p.last_rc);
    CHECK(borg_client_link_state(c) == BORG_LINK_ONLINE);
    CHECK(s.ncmds_rx == 2 && s.cmd_kind[1] == BORG_KIND_SEND_PROMPT && !memcmp(s.cmds_rx[1], cmd_id, 16));
    uint32_t pending = 99;
    OK(borg_client_outbox_count(c, &pending));
    CHECK(pending == 0);
    uint8_t sid2[16] = {10};
    OK(borg_client_subscribe(c, sid2, 1, 0, 210));
    pipe_close(&p);
    borg_client_free(c);
    srv_free(&s);
    CHECK(chmod(dir, 0700) == 0);
    (void)chmod(db, 0600);
    (void)chmod(wal, 0600);
    (void)chmod(shm, 0600);
    char rm_cmd[300];
    snprintf(rm_cmd, sizeof rm_cmd, "rm -rf '%s'", dir);
    CHECK(system(rm_cmd) == 0);
    printf("ok  mid-session disk-full/read-only DB seamlessly falls back to :memory: (outbox, summary, ack)\n");
}

static void test_focus_session(const Keys *k) {
    char dir[] = "/tmp/borg-client-focus-XXXXXX";
    CHECK(mkdtemp(dir) != NULL);
    char db[256];
    snprintf(db, sizeof db, "%s/client.db", dir);
    BorgClientConfig cfg = base_cfg(k, db);
    BorgClient *c = client_new(&cfg);
    OK(borg_client_set_route(c, BORG_ROUTE_DIRECT_LAN, 1));
    Srv s;
    srv_init(&s, k);
    Pipe p;
    uint64_t now = 6000;
    uint8_t sid_a[16] = {1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16};
    uint8_t sid_b[16] = {16, 15, 14, 13, 12, 11, 10, 9, 8, 7, 6, 5, 4, 3, 2, 1};
    uint8_t zero[16] = {0};

    /* Focusing before online is queued in memory and sent immediately after Welcome. */
    OK(borg_client_focus(c, sid_a, now));
    go_online(c, &s, &p, now + 10, false);
    CHECK(s.focus_count == 1 && !memcmp(s.last_focus, sid_a, 16));

    /* Live switch sends FocusSession immediately. */
    OK(borg_client_focus(c, sid_b, now + 20));
    pump(c, &s, &p, now + 20);
    CHECK(s.focus_count == 2 && !memcmp(s.last_focus, sid_b, 16));

    /* Reconnect replays the in-memory focus after the new Welcome. */
    OK(borg_client_stop(c, now + 30));
    pipe_close(&p);
    srv_conn_reset(&s);
    go_online(c, &s, &p, now + 40, false);
    CHECK(s.focus_count == 3 && !memcmp(s.last_focus, sid_b, 16));

    /* Clearing focus sends the 16-zero sentinel. */
    OK(borg_client_focus(c, NULL, now + 50));
    pump(c, &s, &p, now + 50);
    CHECK(s.focus_count == 4 && !memcmp(s.last_focus, zero, 16));

    /* A fresh client sharing the same client.db does NOT inherit persisted focus. */
    pipe_close(&p);
    borg_client_free(c);
    srv_conn_reset(&s);
    BorgClient *c2 = client_new(&cfg);
    OK(borg_client_set_route(c2, BORG_ROUTE_DIRECT_LAN, 1));
    go_online(c2, &s, &p, now + 60, false);
    CHECK(s.focus_count == 4);

    pipe_close(&p);
    borg_client_free(c2);
    srv_free(&s);
    char rm_cmd[300];
    snprintf(rm_cmd, sizeof rm_cmd, "rm -rf '%s'", dir);
    CHECK(system(rm_cmd) == 0);
    printf("ok  FocusSession: queued before Welcome, sent live, replayed on reconnect, NULL clears, never persisted\n");
}


static void test_remote_reliability_v03010(const Keys *k) {
    /* 1. RelayAuth (HTTP 401/403 on relay) is route-local & retryable, NEVER AUTH_BLOCKED */
    {
        BorgClientConfig cfg = base_cfg(k, ":memory:");
        BorgClient *c = client_new(&cfg);
        OK(borg_client_set_recovery_policy(c, BORG_POLICY_ALL));
        OK(borg_client_set_route(c, BORG_ROUTE_DIRECT_LAN, 1));
        OK(borg_client_set_route(c, BORG_ROUTE_THIN_RELAY, 1));
        OK(borg_client_set_preferred_route(c, BORG_ROUTE_THIN_RELAY));
        uint64_t now = 10000;
        OK(borg_client_start(c, now));
        /* Cold start honors preferred route (THIN_RELAY) */
        CHECK(borg_client_link_state(c) == BORG_LINK_DIALING && borg_client_route(c) == BORG_ROUTE_THIN_RELAY);
        /* Relay HTTP 401 -> RelayAuth fails over to DIRECT_LAN (never AUTH_BLOCKED!) */
        OK(borg_client_transport_failed(c, borg_client_link_gen(c), BORG_TRANSPORT_RELAY_AUTH, now));
        CHECK(borg_client_link_state(c) == BORG_LINK_DIALING && borg_client_route(c) == BORG_ROUTE_DIRECT_LAN);
        CHECK(borg_client_relay_auth_failures(c) == 1);
        /* Even if all routes fail, RelayAuth stays in BACKOFF, not AUTH_BLOCKED */
        OK(borg_client_transport_failed(c, borg_client_link_gen(c), BORG_TRANSPORT_IO, now));
        CHECK(borg_client_link_state(c) == BORG_LINK_BACKOFF);
        borg_client_free(c);
    }

    /* 2. Opt-in AUTH_REVOKE_BLOCKS: authenticated fatal UNAUTHORIZED -> AUTH_BLOCKED, MANUAL_RETRY recovers */
    {
        BorgClientConfig cfg = base_cfg(k, ":memory:");
        BorgClient *c = client_new(&cfg);
        OK(borg_client_set_recovery_policy(c, BORG_POLICY_ALL));
        OK(borg_client_set_route(c, BORG_ROUTE_DIRECT_LAN, 1));
        Srv s; srv_init(&s, k);
        Pipe p;
        uint64_t now = 20000;
        go_online(c, &s, &p, now, false);
        BorgBuilder b; borg_builder_init(&b, NULL, 0);
        BorgProtocolErrorBuilder pe = borg_protocol_error_init_root(&b);
        borg_protocol_error_set_code(pe, BORG_ERROR_CODE_UNAUTHORIZED);
        borg_protocol_error_set_fatal(pe, true);
        borg_protocol_error_set_message(pe, "device revoked", 14);
        Buf msg = {0};
        finish(&b, BORG_KIND_PROTOCOL_ERROR, &msg);
        srv_send(&s, BORG_KIND_PROTOCOL_ERROR, &msg);
        CHECK_RC(deliver(c, &s, now + 10), BORG_CLIENT_ERR_PROTOCOL);
        CHECK(borg_client_link_state(c) == BORG_LINK_AUTH_BLOCKED);
        /* Passive net-change stays AUTH_BLOCKED; explicit MANUAL_RETRY transitions cleanly to DIALING */
        OK(borg_client_notify_wake(c, BORG_WAKE_NET_CHANGE, 0, now + 20));
        CHECK(borg_client_link_state(c) == BORG_LINK_AUTH_BLOCKED);
        OK(borg_client_notify_wake(c, BORG_WAKE_MANUAL_RETRY, 0, now + 30));
        CHECK(borg_client_link_state(c) == BORG_LINK_DIALING);
        buf_free(&msg); pipe_close(&p); srv_free(&s); borg_client_free(c);
    }

    /* 3. Partial-success route trap: crypto ONLINE fails before Welcome -> advances to next untried route */
    {
        BorgClientConfig cfg = base_cfg(k, ":memory:");
        BorgClient *c = client_new(&cfg);
        OK(borg_client_set_recovery_policy(c, BORG_POLICY_ALL));
        OK(borg_client_set_route(c, BORG_ROUTE_DIRECT_LAN, 1));
        OK(borg_client_set_route(c, BORG_ROUTE_THIN_RELAY, 1));
        Srv s; srv_init(&s, k);
        s.auto_welcome = false; /* completes Noise -> ONLINE, never sends Welcome */
        Pipe p;
        uint64_t now = 30000;
        OK(borg_client_start(c, now));
        CHECK(borg_client_route(c) == BORG_ROUTE_DIRECT_LAN);
        pipe_open(&p);
        OK(borg_client_transport_connected(c, borg_client_link_gen(c), now));
        pump(c, &s, &p, now + 10);
        CHECK(borg_client_link_state(c) == BORG_LINK_ONLINE && !borg_client_ready(c));
        /* Pre-Welcome drop legally enters BACKOFF with retry_at == now and preserves tried mask */
        OK(borg_client_transport_failed(c, borg_client_link_gen(c), BORG_TRANSPORT_IO, now + 20));
        CHECK(borg_client_link_state(c) == BORG_LINK_BACKOFF && borg_client_retry_at_ms(c) == now + 20);
        OK(borg_client_tick(c, now + 20));
        CHECK(borg_client_link_state(c) == BORG_LINK_DIALING && borg_client_route(c) == BORG_ROUTE_THIN_RELAY);
        pipe_close(&p); srv_free(&s); borg_client_free(c);
    }

    /* 4. Hedged relay token minting + transport_connected_on winning-route commit + soft net-change no-starve */
    {
        BorgClientConfig cfg = base_cfg(k, ":memory:");
        BorgClient *c = client_new(&cfg);
        OK(borg_client_set_recovery_policy(c, BORG_POLICY_ALL));
        OK(borg_client_set_route(c, BORG_ROUTE_DIRECT_LAN, 1));
        OK(borg_client_set_route(c, BORG_ROUTE_TAILSCALE, 1));
        OK(borg_client_set_route(c, BORG_ROUTE_THIN_RELAY, 1));
        uint64_t now = 40000;
        OK(borg_client_start(c, now));
        uint64_t gen = borg_client_link_gen(c);
        CHECK(borg_client_route(c) == BORG_ROUTE_DIRECT_LAN);
        /* 100 noisy network-change events during DIALING must NOT abort/reset link_gen */
        for (int i = 0; i < 100; i++) {
            OK(borg_client_notify_network_change(c, now + (uint64_t)i * 10));
        }
        CHECK(borg_client_link_gen(c) == gen && borg_client_link_state(c) == BORG_LINK_DIALING);
        /* Mint hedged relay DPoP token without mutating c->route */
        char tok[BORG_DPOP_MAX_TOKEN_LEN + 1];
        size_t tlen = 0;
        OK(borg_client_mint_relay_token(c, gen, tok, sizeof(tok), &tlen));
        CHECK(tlen > 0 && borg_client_route(c) == BORG_ROUTE_DIRECT_LAN);
        /* Hedged relay wins the transport race and atomically commits THIN_RELAY */
        OK(borg_client_transport_connected_on(c, gen, BORG_ROUTE_THIN_RELAY, now + 1000));
        CHECK(borg_client_route(c) == BORG_ROUTE_THIN_RELAY && borg_client_link_state(c) == BORG_LINK_HANDSHAKING);
        borg_client_free(c);
    }

    /* 5. Fresh probe nonce correlation: pre-wake buffered SessionSummary does NOT satisfy wake probe */
    {
        BorgClientConfig cfg = base_cfg(k, ":memory:");
        BorgClient *c = client_new(&cfg);
        OK(borg_client_set_recovery_policy(c, BORG_POLICY_ALL));
        OK(borg_client_set_route(c, BORG_ROUTE_DIRECT_LAN, 1));
        Srv s; srv_init(&s, k);
        Pipe p;
        uint64_t now = 50000;
        go_online(c, &s, &p, now, false);
        /* Queue a wake probe (LONG_RESUME -> 3000 ms window) */
        OK(borg_client_notify_wake(c, BORG_WAKE_LONG_RESUME, 15000, now + 100));
        /* Feed a pre-sleep buffered SessionSummary (NOT the matching Pong!) */
        BorgBuilder b; borg_builder_init(&b, NULL, 0);
        BorgSessionSummaryBuilder ss = borg_session_summary_init_root(&b);
        borg_session_summary_set_session_id(ss, s.sid, 16);
        borg_session_summary_set_title(ss, "stale", 5);
        Buf sm = {0};
        finish(&b, BORG_KIND_SESSION_SUMMARY, &sm);
        srv_send(&s, BORG_KIND_SESSION_SUMMARY, &sm);
        OK(deliver(c, &s, now + 500));
        /* Probe deadline MUST still expire at now + 100 + 3000 because no matching Pong arrived */
        OK(borg_client_tick(c, now + 3100));
        CHECK(borg_client_link_state(c) == BORG_LINK_BACKOFF);
        buf_free(&sm); pipe_close(&p); srv_free(&s); borg_client_free(c);
    }

    /* 6. Snapshot no-progress watchdog (12 s) -> escalates to fresh-page from_seq=0; older_wait timeout preserves LIVE */
    {
        BorgClientConfig cfg = base_cfg(k, ":memory:");
        BorgClient *c = client_new(&cfg);
        OK(borg_client_set_recovery_policy(c, BORG_POLICY_ALL));
        OK(borg_client_set_route(c, BORG_ROUTE_DIRECT_LAN, 1));
        Srv s; srv_init(&s, k);
        Pipe p;
        uint64_t now = 60000;
        go_online(c, &s, &p, now, false);
        srv_put(&s, 1, "one");
        srv_put(&s, 2, "two");
        OK(borg_client_subscribe(c, s.sid, 1, 0, now));
        pump(c, &s, &p, now + 10);
        uint32_t st = 0; uint64_t seq = 0;
        OK(borg_client_sync_state(c, s.sid, &st, &seq));
        CHECK(st == BORG_SYNC_LIVE && seq == 2);
        /* Request snapshot from seq=2, suppress server reply (while link stays healthy) */
        s.auto_snapshot = false;
        OK(borg_client_request_snapshot(c, s.sid, 2, now + 100));
        pump(c, &s, &p, now + 110);
        OK(borg_client_sync_state(c, s.sid, &st, &seq));
        CHECK(st == BORG_SYNC_SNAPSHOT_SYNC);
        /* Keep link alive with Ping/Pong at +5.5 s and +11 s while snapshot makes zero progress for 12 s */
        OK(borg_client_tick(c, now + 5600));
        pump(c, &s, &p, now + 5650);
        OK(borg_client_tick(c, now + 11100));
        pump(c, &s, &p, now + 11150);
        CHECK(borg_client_link_state(c) == BORG_LINK_ONLINE);
        OK(borg_client_sync_state(c, s.sid, &st, &seq));
        CHECK(st == BORG_SYNC_SNAPSHOT_SYNC);
        /* At +12 s of zero snapshot progress, watchdog escalates to fresh-page from_seq == 0 */
        s.auto_snapshot = true;
        OK(borg_client_tick(c, now + 100 + 12000));
        pump(c, &s, &p, now + 100 + 12050);
        /* Watchdog escalated to fresh-page from_seq == 0 and recovered to LIVE! */
        CHECK(s.last_want && s.last_from == 0);
        OK(borg_client_sync_state(c, s.sid, &st, &seq));
        CHECK(st == BORG_SYNC_LIVE && seq == 2);
        /* Bounded window read returns newest 1 block while reporting total_count == 2 */
        const BorgCachedBlock *blks = NULL;
        size_t cnt = 0, total = 0; uint64_t lseq = 0;
        OK(borg_client_cached_blocks_window(c, s.sid, 1, &blks, &cnt, &total, &lseq));
        CHECK(cnt == 1 && total == 2 && blks[0].block_id == 2 && lseq == 2);
        /* Outbound-idle keepalive: continuous inbound summaries for >30s still trigger client Ping */
        uint64_t t_idle = now + 100 + 12050;
        for (int step = 1; step <= 6; step++) {
            t_idle += 5500;
            BorgBuilder b2; borg_builder_init(&b2, NULL, 0);
            BorgSessionSummaryBuilder ss2 = borg_session_summary_init_root(&b2);
            borg_session_summary_set_session_id(ss2, s.sid, 16);
            borg_session_summary_set_title(ss2, "alive", 5);
            Buf sm2 = {0};
            finish(&b2, BORG_KIND_SESSION_SUMMARY, &sm2);
            srv_send(&s, BORG_KIND_SESSION_SUMMARY, &sm2);
            OK(deliver(c, &s, t_idle));
            buf_free(&sm2);
            OK(borg_client_tick(c, t_idle));
        }
        static uint8_t u[BORG_CLIENT_MAX_UNIT];
        size_t ulen = 0;
        OK(borg_client_poll_transmit(c, t_idle, u, sizeof(u), &ulen));
        CHECK(u[1] == BORG_LANE_L0_CONTROL && u[2] == BORG_KIND_PING);
        pipe_close(&p); srv_free(&s); borg_client_free(c);
    }

    /* 7. Wall-clock suspend jump detection arms wake probe automatically */
    {
        BorgClientConfig cfg = base_cfg(k, ":memory:");
        BorgClient *c = client_new(&cfg);
        OK(borg_client_set_recovery_policy(c, BORG_POLICY_ALL));
        OK(borg_client_set_route(c, BORG_ROUTE_DIRECT_LAN, 1));
        Srv s; srv_init(&s, k);
        Pipe p;
        uint64_t now = 100000;
        go_online(c, &s, &p, now, false);
        borg_client_set_wall_ms(c, 1700000000000ULL);
        /* Simulate 60 s OS sleep where CLOCK_MONOTONIC advanced 0 ms while wall clock jumped +60 s */
        borg_client_set_wall_ms(c, 1700000060000ULL);
        /* Probe should have queued a Ping and expire in 3000 ms if unanswered */
        static uint8_t u[BORG_CLIENT_MAX_UNIT];
        size_t ulen = 0;
        OK(borg_client_poll_transmit(c, now, u, sizeof(u), &ulen));
        CHECK(u[2] == BORG_KIND_PING);
        OK(borg_client_tick(c, now + 3000));
        CHECK(borg_client_link_state(c) == BORG_LINK_BACKOFF);
        pipe_close(&p); srv_free(&s); borg_client_free(c);
    }

    printf("ok  v0.30.10 remote reliability: RelayAuth failover, opt-in revocation, pre-Welcome route advance, "
           "hedged token/route commit, soft net-change, nonce probe, snapshot watchdog, window read, outbound keepalive, suspend jump\n");
}

int main(void) {
    setvbuf(stdout, NULL, _IONBF, 0);
    Keys k;
    keys_init(&k);
    test_fsm_and_api_contract(&k);
    test_hello_welcome_4lanes(&k);
    test_inbound_violations(&k);
    test_qos_preemption(&k);
    test_snapshot_sync_resync(&k);
    test_approval_token_echo(&k);
    test_unauthenticated_before_online(&k);
    test_tamper_stale_replay(&k);
    test_outbox_cold_restart(&k);
    test_supervisor(&k);
    test_first_contact_pairing(&k);
    test_shared_db_concurrency_and_outbox(&k);
    test_disk_full_fallback(&k);
    test_focus_session(&k);
    test_remote_reliability_v03010(&k);
    for (size_t i = 0; i < EVS_MAX; i++) buf_free(&g_ev.capnp[i]);
    keys_free(&k);
    printf("all borg_client tests passed\n");
    return 0;
}
