/* test_borg_client.c - end-to-end tests for libborg_client against a mock borgd peer
 * (borg_crypto server handshake + AEAD) over socketpairs, plus a relay leg over borg_tls. */
#define _POSIX_C_SOURCE 200809L
#include "borg_client.h"

#include <errno.h>
#include <fcntl.h>
#include <stdbool.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <time.h>
#include <unistd.h>

#include "borg_crypto.h"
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

static void put64(uint8_t *p, uint64_t v) {
    for (int i = 0; i < 8; i++) p[i] = (uint8_t)(v >> (8 * i));
}
static void put32(uint8_t *p, uint32_t v) {
    for (int i = 0; i < 4; i++) p[i] = (uint8_t)(v >> (8 * i));
}
static uint64_t get64(const uint8_t *p) {
    uint64_t v = 0;
    for (int i = 7; i >= 0; i--) v = (v << 8) | p[i];
    return v;
}
static uint32_t get32(const uint8_t *p) { return (uint32_t)get64((const uint8_t[8]){p[0], p[1], p[2], p[3]}); }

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
    return cfg;
}

/* ----------------------------------------------------------- mock borgd */

typedef struct {
    uint64_t id, seq;
    bool deleted;
    uint8_t data[64];
    size_t len;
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
    /* observations */
    uint8_t log_lane[8192], log_kind[8192];
    size_t nlog;
    uint8_t cmds_rx[64][16];   /* every command frame in arrival order */
    size_t ncmds_rx;
    uint8_t executed[64][16];  /* idempotent execution set (borgd commands table) */
    size_t nexecuted;
    bool ack_commands;
    Buf bulk;
    int bulk_fins;
    size_t max_bulk_chunk;
    size_t app_rx[4];
    int pings, tokens;
    uint8_t token[BORG_DPOP_MAX_TOKEN_LEN + 1];
    size_t token_len;
    uint64_t consumed[4];
    uint64_t credit[4];        /* our send credit toward the client */
    uint32_t rekey_every;
    uint64_t frames_sent;
    /* session model */
    uint8_t sid[16];
    Block blocks[64];
    size_t nblocks;
    uint64_t seq;
    bool auto_snapshot;
    int subscribes, snapshot_requests;
    uint64_t last_from;
    Buf pre_snapshot;          /* frames to emit before the next snapshot (raw payload of a DELTA) */
    bool corrupt_next_snapshot;
} Srv;

static void srv_conn_reset(Srv *s) {
    borg_handshake_free(s->hs);
    borg_aead_free(s->ch);
    s->hs = NULL;
    s->ch = NULL;
    s->stage = 0;
    s->rx.len = s->out.len = 0;
    for (int i = 0; i < 4; i++) {
        s->consumed[i] = 0;
        s->credit[i] = 262144;
    }
}

static void srv_init(Srv *s, const Keys *k) {
    memset(s, 0, sizeof(*s));
    s->k = k;
    s->self = k->server;
    memcpy(s->psk, k->psk, BORG_PSK_LEN);
    s->ack_commands = true;
    s->auto_snapshot = true;
    srv_conn_reset(s);
}

static void srv_free(Srv *s) {
    srv_conn_reset(s);
    buf_free(&s->rx);
    buf_free(&s->out);
    buf_free(&s->bulk);
    buf_free(&s->pre_snapshot);
}

static void srv_send(Srv *s, uint8_t lane, uint8_t kind, uint16_t stream, uint8_t flags, const uint8_t *p,
                     size_t n) {
    CHECK(s->ch);
    if (lane) {
        CHECK(s->credit[lane] >= n); /* the mock honours the client's flow control */
        s->credit[lane] -= n;
    }
    if (s->rekey_every && s->frames_sent && s->frames_sent % s->rekey_every == 0) OK(borg_aead_rekey(s->ch));
    uint8_t *w = malloc(n + BORG_FRAME_OVERHEAD);
    size_t wl = 0;
    CHECK(w);
    OK(borg_aead_seal(s->ch, lane, kind, stream, flags, p, n, w, n + BORG_FRAME_OVERHEAD, &wl));
    buf_add(&s->out, w, wl);
    free(w);
    s->frames_sent++;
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

/* Mutates the model and returns the DELTA payload for it (the caller decides whether to send it). */
static size_t srv_put(Srv *s, uint64_t id, const char *text, bool del, uint8_t *delta) {
    Block *b = srv_block(s, id);
    b->seq = ++s->seq;
    b->deleted = del;
    b->len = del ? 0 : strlen(text);
    if (!del) memcpy(b->data, text, b->len);
    memcpy(delta, s->sid, 16);
    put64(delta + 16, b->seq);
    put64(delta + 24, id);
    delta[32] = del ? BORG_BLOCK_OP_DELETE : BORG_BLOCK_OP_UPSERT;
    memcpy(delta + 33, b->data, b->len);
    return 33 + b->len;
}

static void srv_send_snapshot(Srv *s, uint64_t from) {
    Buf raw = {0};
    uint8_t h[44] = {'B', 'G', 'S', 'N', 1, 0, 0, 0};
    memcpy(h + 8, s->sid, 16);
    put64(h + 24, from);
    put64(h + 32, s->seq);
    uint32_t count = 0;
    buf_add(&raw, h, sizeof(h));
    for (size_t i = 0; i < s->nblocks; i++) {
        Block *b = &s->blocks[i];
        if (from ? b->seq <= from : b->deleted) continue;
        uint8_t e[13];
        put64(e, b->id);
        e[8] = b->deleted ? BORG_BLOCK_OP_DELETE : BORG_BLOCK_OP_UPSERT;
        put32(e + 9, (uint32_t)b->len);
        buf_add(&raw, e, 13);
        buf_add(&raw, b->data, b->len);
        count++;
    }
    put32(raw.d + 40, count);
    size_t cap = borg_zstd_compress_bound(raw.len), zl = 0;
    uint8_t *z = malloc(cap);
    CHECK(z);
    OK(borg_zstd_compress(raw.d, raw.len, 6, z, cap, &zl));
    uint32_t declared = (uint32_t)raw.len;
    if (s->corrupt_next_snapshot) {
        declared -= 8; /* lies about the raw size: decompression must hit the bound and be rejected */
        s->corrupt_next_snapshot = false;
    }
    for (size_t off = 0; off < zl;) {
        size_t n = zl - off < 4096 - 28 ? zl - off : 4096 - 28;
        uint8_t chunk[4096];
        memcpy(chunk, s->sid, 16);
        put32(chunk + 16, (uint32_t)zl);
        put32(chunk + 20, declared);
        put32(chunk + 24, (uint32_t)off);
        memcpy(chunk + 28, z + off, n);
        off += n;
        srv_send(s, BORG_LANE_BULK, BORG_MSG_SNAPSHOT_CHUNK, 1, off == zl ? BORG_FRAME_FLAG_FIN : 0, chunk, 28 + n);
    }
    free(z);
    buf_free(&raw);
}

static void srv_grant(Srv *s, uint8_t lane, uint64_t n) {
    s->consumed[lane] += n;
    if (s->consumed[lane] < 65536) return;
    uint8_t g[5] = {lane};
    put32(g + 1, (uint32_t)s->consumed[lane]);
    s->consumed[lane] = 0;
    srv_send(s, BORG_LANE_CONTROL, BORG_MSG_CREDIT_GRANT, 0, 0, g, 5);
}

static void srv_frame(Srv *s, const BorgFrameHeader *h, const uint8_t *p0, size_t n0) {
    static uint8_t dz[65536];
    const uint8_t *p = p0;
    size_t n = n0;
    if (h->flags & BORG_FRAME_FLAG_ZSTD) {
        OK(borg_zstd_decompress(p0, n0, dz, sizeof(dz), &n));
        p = dz;
    }
    if (s->nlog < sizeof(s->log_lane)) {
        s->log_lane[s->nlog] = h->lane;
        s->log_kind[s->nlog++] = h->kind;
    }
    if (h->lane) srv_grant(s, h->lane, n0);
    switch (h->kind) {
    case BORG_MSG_PING:
        s->pings++;
        srv_send(s, 0, BORG_MSG_PONG, 0, 0, p, n);
        break;
    case BORG_MSG_PONG: break;
    case BORG_MSG_CREDIT_GRANT:
        CHECK(n == 5 && p[0] >= 1 && p[0] <= 3);
        s->credit[p[0]] += get32(p + 1);
        break;
    case BORG_MSG_SUBSCRIBE:
    case BORG_MSG_SNAPSHOT_REQUEST:
        CHECK(n == 24 && !memcmp(p, s->sid, 16));
        if (h->kind == BORG_MSG_SUBSCRIBE)
            s->subscribes++;
        else
            s->snapshot_requests++;
        s->last_from = get64(p + 16);
        if (s->pre_snapshot.len) {
            srv_send(s, BORG_LANE_FOCUSED, BORG_MSG_DELTA, 0, 0, s->pre_snapshot.d, s->pre_snapshot.len);
            s->pre_snapshot.len = 0;
        }
        if (s->auto_snapshot) srv_send_snapshot(s, s->last_from);
        break;
    case BORG_MSG_TOKEN_REFRESH:
        CHECK(n < sizeof(s->token));
        memcpy(s->token, p, n);
        s->token[n] = 0;
        s->token_len = n;
        s->tokens++;
        break;
    case BORG_MSG_CMD_PROMPT:
    case BORG_MSG_CMD_CANCEL:
    case BORG_MSG_CMD_STEER:
    case BORG_MSG_CMD_APPROVE: {
        CHECK(n >= 32 && s->ncmds_rx < 64);
        memcpy(s->cmds_rx[s->ncmds_rx++], p, 16);
        bool seen = false;
        for (size_t i = 0; i < s->nexecuted; i++) seen |= !memcmp(s->executed[i], p, 16);
        if (!seen) memcpy(s->executed[s->nexecuted++], p, 16);
        if (s->ack_commands) {
            uint8_t ack[17];
            memcpy(ack, p, 16);
            ack[16] = seen ? 1 : 0;
            srv_send(s, 0, BORG_MSG_COMMAND_ACK, 0, 0, ack, 17);
        }
        break;
    }
    default:
        CHECK(h->kind >= BORG_MSG_APP_MIN);
        s->app_rx[h->lane]++;
        if (h->lane == BORG_LANE_BULK) {
            if (n > s->max_bulk_chunk) s->max_bulk_chunk = n;
            buf_add(&s->bulk, p, n);
            if (h->flags & BORG_FRAME_FLAG_FIN) s->bulk_fins++;
        }
        break;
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
                uint8_t sh[BORG_HANDSHAKE_MAX_MSG_LEN + 2];
                size_t shl = 0;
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

static size_t drain(BorgClient *c, BorgClientEvent *evs, size_t cap) {
    size_t n = 0;
    BorgClientEvent e;
    while (borg_client_poll_event(c, &e) == BORG_CLIENT_OK)
        if (n < cap) evs[n++] = e;
    return n;
}

static bool has_sync_event(const BorgClientEvent *e, size_t n, uint32_t from, uint32_t to) {
    for (size_t i = 0; i < n; i++)
        if (e[i].type == BORG_EV_SYNC_STATE && e[i].prev_state == from && e[i].state == to) return true;
    return false;
}

static size_t count_events(const BorgClientEvent *e, size_t n, uint32_t type) {
    size_t k = 0;
    for (size_t i = 0; i < n; i++) k += e[i].type == type;
    return k;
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

/* Drives the client from DISCONNECTED/DIALING/BACKOFF to ONLINE against the mock server. */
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
}

static BorgClient *client_new(const BorgClientConfig *cfg) {
    BorgClient *c = NULL;
    OK(borg_client_new(cfg, &c));
    return c;
}

/* ================================================================ tests */

static void test_fsm_tables_and_illegal(const Keys *k) {
    CHECK(borg_link_transition_allowed(BORG_LINK_DISCONNECTED, BORG_LINK_DIALING));
    CHECK(borg_link_transition_allowed(BORG_LINK_HANDSHAKING, BORG_LINK_ONLINE));
    CHECK(!borg_link_transition_allowed(BORG_LINK_DISCONNECTED, BORG_LINK_ONLINE));
    CHECK(!borg_link_transition_allowed(BORG_LINK_DIALING, BORG_LINK_ONLINE));
    CHECK(!borg_link_transition_allowed(BORG_LINK_BACKOFF, BORG_LINK_ONLINE));
    CHECK(!borg_link_transition_allowed(BORG_LINK_AUTH_BLOCKED, BORG_LINK_DIALING));
    CHECK(!borg_link_transition_allowed(BORG_LINK_ONLINE, BORG_LINK_HANDSHAKING));
    CHECK(!borg_link_transition_allowed(9, 0));
    CHECK(borg_sync_transition_allowed(BORG_SYNC_DETACHED, BORG_SYNC_SYNCING_SNAPSHOT));
    CHECK(borg_sync_transition_allowed(BORG_SYNC_LIVE, BORG_SYNC_NEEDS_RESYNC));
    CHECK(!borg_sync_transition_allowed(BORG_SYNC_DETACHED, BORG_SYNC_LIVE));
    CHECK(!borg_sync_transition_allowed(BORG_SYNC_NEEDS_RESYNC, BORG_SYNC_LIVE));
    CHECK(!borg_sync_transition_allowed(BORG_SYNC_LIVE, BORG_SYNC_SYNCING_SNAPSHOT));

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

    cfg = base_cfg(k, ":memory:");
    cfg.relay_host_id = NULL;
    c = client_new(&cfg);
    uint8_t unit[64];
    size_t n;
    CHECK_RC(borg_client_send(c, 0, 200, 0, (const uint8_t *)"x", 1), BORG_CLIENT_ERR_STATE);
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
    CHECK_RC(borg_client_send(c, 1, 200, 0, (const uint8_t *)"x", 1), BORG_CLIENT_ERR_STATE);
    CHECK_RC(borg_client_poll_transmit(c, 0, unit, sizeof(unit), &n), BORG_CLIENT_ERR_BUFFER); /* ClientHello */
    CHECK(n > 1000 && n < 2000);
    CHECK_RC(borg_client_enqueue_command(c, BORG_MSG_PING, 0, NULL, NULL, 0, 0, NULL), BORG_CLIENT_ERR_ARG);
    OK(borg_client_stop(c, 1));
    CHECK(borg_client_link_state(c) == BORG_LINK_DISCONNECTED);
    BorgClientEvent ev[16];
    size_t ne = drain(c, ev, 16);
    CHECK(count_events(ev, ne, BORG_EV_CLOSE_TRANSPORT) == 1);
    CHECK_RC(borg_client_transport_failed(c, gen, BORG_TRANSPORT_IO, 2), BORG_CLIENT_ERR_STALE_GEN); /* stopped */
    borg_client_free(c);
    printf("ok  fsm tables + illegal transitions + root cert verification\n");
}

static void test_handshake_4lane_bidirectional(const Keys *k) {
    BorgClientConfig cfg = base_cfg(k, ":memory:");
    cfg.rekey_max_frames = 8;
    BorgClient *c = client_new(&cfg);
    OK(borg_client_set_route(c, BORG_ROUTE_LOCAL_IPC, 1));
    Srv s;
    srv_init(&s, k);
    s.rekey_every = 5;
    Pipe p;
    uint64_t now = 1000;
    go_online(c, &s, &p, now, false);

    /* client -> server on all four lanes */
    uint8_t big[8000], blob[20000];
    memset(big, 'a', sizeof(big));
    for (size_t i = 0; i < sizeof(blob); i++) blob[i] = (uint8_t)(i * 7 + 3);
    OK(borg_client_send(c, 0, 130, 1, (const uint8_t *)"ctl", 3));
    OK(borg_client_send(c, 1, 131, 2, big, sizeof(big))); /* zstd on the wire */
    for (int i = 0; i < 20; i++) OK(borg_client_send(c, 2, 132, 3, (const uint8_t *)"bg", 2));
    OK(borg_client_send(c, 3, 133, 4, blob, sizeof(blob)));
    pump(c, &s, &p, now);
    OK(p.last_rc);
    CHECK(s.app_rx[0] == 1 && s.app_rx[1] == 1 && s.app_rx[2] == 20 && s.app_rx[3] == 5);
    CHECK(s.bulk.len == sizeof(blob) && !memcmp(s.bulk.d, blob, sizeof(blob)));
    CHECK(s.bulk_fins == 1 && s.max_bulk_chunk == BORG_FRAME_BULK_MAX_PAYLOAD);

    /* server -> client on all four lanes, one zstd-compressed */
    uint8_t zbig[9000], z[16384];
    size_t zl;
    memset(zbig, 'b', sizeof(zbig));
    OK(borg_zstd_compress(zbig, sizeof(zbig), 3, z, sizeof(z), &zl));
    srv_send(&s, 0, 140, 10, 0, (const uint8_t *)"L0", 2);
    srv_send(&s, 1, 141, 11, BORG_FRAME_FLAG_ZSTD, z, zl);
    for (int i = 0; i < 12; i++) srv_send(&s, 2, 142, 12, 0, (const uint8_t *)"L2", 2);
    srv_send(&s, 3, 143, 13, BORG_FRAME_FLAG_FIN, blob, 4096);
    pump(c, &s, &p, now);
    OK(p.last_rc);
    uint8_t buf[16384], lane, kind, flags;
    uint16_t stream;
    size_t n;
    OK(borg_client_recv_app(c, &lane, &kind, &stream, &flags, buf, sizeof(buf), &n));
    CHECK(lane == 0 && kind == 140 && stream == 10 && n == 2 && !memcmp(buf, "L0", 2));
    CHECK_RC(borg_client_recv_app(c, &lane, &kind, &stream, &flags, buf, 16, &n), BORG_CLIENT_ERR_BUFFER);
    CHECK(n == sizeof(zbig));
    OK(borg_client_recv_app(c, &lane, &kind, &stream, &flags, buf, sizeof(buf), &n));
    CHECK(lane == 1 && kind == 141 && n == sizeof(zbig) && !memcmp(buf, zbig, n));
    for (int i = 0; i < 12; i++) {
        OK(borg_client_recv_app(c, &lane, &kind, &stream, &flags, buf, sizeof(buf), &n));
        CHECK(lane == 2 && kind == 142);
    }
    OK(borg_client_recv_app(c, &lane, &kind, &stream, &flags, buf, sizeof(buf), &n));
    CHECK(lane == 3 && n == 4096 && (flags & BORG_FRAME_FLAG_FIN) && !memcmp(buf, blob, 4096));
    CHECK_RC(borg_client_recv_app(c, &lane, &kind, &stream, &flags, buf, sizeof(buf), &n), BORG_CLIENT_IDLE);

    /* automatic key epochs advanced in both directions */
    uint32_t tx = 0, rx = 0, stx = 0, srx = 0;
    OK(borg_client_epochs(c, &tx, &rx));
    OK(borg_aead_epochs(s.ch, &stx, &srx));
    CHECK(tx >= 2 && rx >= 2 && srx == tx && stx == rx);

    /* keepalive Ping after 5 s of silence, srtt from the Pong */
    OK(borg_client_tick(c, now + 5000));
    pump(c, &s, &p, now + 5040);
    CHECK(s.pings == 1);
    BorgClientStats st;
    OK(borg_client_stats(c, &st));
    CHECK(st.srtt_ms == 40);
    CHECK(borg_client_link_state(c) == BORG_LINK_ONLINE);
    printf("ok  1-RTT hybrid PQC handshake + encrypted 4-lane bidirectional framing (epochs tx=%u rx=%u)\n", tx, rx);
    pipe_close(&p);
    srv_free(&s);
    borg_client_free(c);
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

    const size_t blob_len = 2u << 20;
    uint8_t *blob = malloc(blob_len);
    CHECK(blob);
    for (size_t i = 0; i < blob_len; i++) blob[i] = (uint8_t)(i * 31 + 7);
    static uint8_t u[BORG_CLIENT_MAX_UNIT];
    size_t n;
    Buf held = {0};

    /* A 2 MiB blob starts transferring on lane 3. */
    OK(borg_client_send(c, BORG_LANE_BULK, 200, 9, blob, blob_len));
    OK(borg_client_poll_transmit(c, now, u, sizeof(u), &n));
    CHECK(u[1] == BORG_LANE_BULK && n == BORG_FRAME_BULK_MAX_PAYLOAD + BORG_FRAME_OVERHEAD);
    size_t in_flight = n; /* the chunk already on the wire when Cancel is pressed */
    buf_add(&held, u, n);

    /* 64 background summaries + a Cancel arrive mid-transfer. */
    uint8_t summary[200];
    memset(summary, 's', sizeof(summary));
    for (int i = 0; i < 64; i++) OK(borg_client_send(c, BORG_LANE_BG_SUMMARY, 201, (uint16_t)i, summary, 200));
    uint8_t sid[16] = {1}, cancel_id[16], steer_id[16];
    OK(borg_client_enqueue_command(c, BORG_MSG_CMD_CANCEL, 0, sid, (const uint8_t *)"stop", 4, now, cancel_id));

    /* The very next unit is the Cancel: zero further bulk bytes ahead of it. */
    OK(borg_client_poll_transmit(c, now, u, sizeof(u), &n));
    CHECK(u[1] == BORG_LANE_CONTROL && u[2] == BORG_MSG_CMD_CANCEL);
    double latency_ms = (double)(in_flight + n) * 8.0 / 500.0; /* 500 kbps link */
    CHECK(latency_ms < 200.0);
    buf_add(&held, u, n);
    /* then all 64 lane-2 frames, still ahead of any further bulk */
    for (int i = 0; i < 64; i++) {
        OK(borg_client_poll_transmit(c, now, u, sizeof(u), &n));
        CHECK(u[1] == BORG_LANE_BG_SUMMARY);
        buf_add(&held, u, n);
    }
    /* Bulk resumes and runs until its credit window (256 KiB) is exhausted. */
    size_t bulk_bytes = BORG_FRAME_BULK_MAX_PAYLOAD;
    int rc;
    while ((rc = borg_client_poll_transmit(c, now, u, sizeof(u), &n)) == BORG_CLIENT_OK) {
        CHECK(u[1] == BORG_LANE_BULK && n - BORG_FRAME_OVERHEAD <= BORG_FRAME_BULK_MAX_PAYLOAD);
        bulk_bytes += n - BORG_FRAME_OVERHEAD;
        buf_add(&held, u, n);
    }
    CHECK(rc == BORG_CLIENT_IDLE && bulk_bytes == 262144);
    BorgClientStats st;
    OK(borg_client_stats(c, &st));
    CHECK(st.tx_credit[3] == 0 && st.bytes_queued[3] == blob_len - bulk_bytes);
    /* Lane 0 is never credit-blocked: a Steer still goes out immediately. */
    OK(borg_client_enqueue_command(c, BORG_MSG_CMD_STEER, 2, sid, (const uint8_t *)"left", 4, now, steer_id));
    OK(borg_client_poll_transmit(c, now, u, sizeof(u), &n));
    CHECK(u[1] == BORG_LANE_CONTROL && u[2] == BORG_MSG_CMD_STEER);
    buf_add(&held, u, n);

    /* The server consumes, grants credit, and the transfer completes intact. */
    srv_feed(&s, held.d, held.len);
    buf_free(&held);
    pump(c, &s, &p, now);
    OK(p.last_rc);
    CHECK(s.bulk.len == blob_len && !memcmp(s.bulk.d, blob, blob_len));
    CHECK(s.bulk_fins == 1 && s.max_bulk_chunk == BORG_FRAME_BULK_MAX_PAYLOAD);
    CHECK(s.ncmds_rx == 2 && !memcmp(s.cmds_rx[0], cancel_id, 16) && !memcmp(s.cmds_rx[1], steer_id, 16));
    /* Strict priority in the server's arrival log: chunk, Cancel, 64 x L2, then bulk. */
    CHECK(s.log_lane[0] == 3 && s.log_kind[1] == BORG_MSG_CMD_CANCEL);
    for (int i = 2; i < 66; i++) CHECK(s.log_lane[i] == 2);
    CHECK(s.log_lane[66] == 3);
    uint32_t pending = 99;
    OK(borg_client_outbox_count(c, &pending));
    CHECK(pending == 0); /* both commands acked and evicted */

    /* Lane queues are bounded: a 17 MiB bulk message is refused, not buffered. */
    uint8_t *huge = calloc(1, 17u << 20);
    CHECK(huge);
    CHECK_RC(borg_client_send(c, BORG_LANE_BULK, 200, 1, huge, 17u << 20), BORG_CLIENT_ERR_BUSY);
    free(huge);
    printf("ok  QoS: L0 Cancel emitted on the next unit behind one 4 KiB chunk (%.1f ms @500 kbps), "
           "64 x L2 before bulk, 2 MiB bulk credit-paced and intact\n",
           latency_ms);
    free(blob);
    pipe_close(&p);
    srv_free(&s);
    borg_client_free(c);
}

static void check_block(BorgClient *c, const uint8_t *sid, uint64_t id, const char *want) {
    uint8_t buf[128];
    size_t n = 0;
    uint64_t seq;
    if (!want) {
        CHECK_RC(borg_client_get_block(c, sid, id, buf, sizeof(buf), &n, &seq), BORG_CLIENT_ERR_NOT_FOUND);
        return;
    }
    OK(borg_client_get_block(c, sid, id, buf, sizeof(buf), &n, &seq));
    CHECK(n == strlen(want) && !memcmp(buf, want, n));
}

static void test_sync_gap_resync(const Keys *k) {
    BorgClientConfig cfg = base_cfg(k, ":memory:");
    BorgClient *c = client_new(&cfg);
    OK(borg_client_set_route(c, BORG_ROUTE_TAILSCALE, 1));
    Srv s;
    srv_init(&s, k);
    OK(borg_random_bytes(s.sid, 16));
    uint8_t d[128];
    const char *names[] = {"one", "two", "three", "four", "five"};
    for (int i = 0; i < 5; i++) srv_put(&s, (uint64_t)i + 1, names[i], false, d);
    srv_put(&s, 3, NULL, true, d); /* seq 6 deletes block 3 */
    OK(borg_client_subscribe(c, s.sid));
    uint32_t state;
    uint64_t last;
    OK(borg_client_sync_state(c, s.sid, &state, &last));
    CHECK(state == BORG_SYNC_DETACHED && last == 0);

    Pipe p;
    uint64_t now = 100;
    BorgClientEvent ev[256];
    go_online(c, &s, &p, now, false);
    size_t ne = drain(c, ev, 256);
    CHECK(has_sync_event(ev, ne, BORG_SYNC_DETACHED, BORG_SYNC_SYNCING_SNAPSHOT));
    CHECK(has_sync_event(ev, ne, BORG_SYNC_SYNCING_SNAPSHOT, BORG_SYNC_LIVE));
    CHECK(count_events(ev, ne, BORG_EV_SNAPSHOT_APPLIED) == 1);
    OK(borg_client_sync_state(c, s.sid, &state, &last));
    CHECK(state == BORG_SYNC_LIVE && last == 6 && s.subscribes == 1 && s.last_from == 0);
    check_block(c, s.sid, 1, "one");
    check_block(c, s.sid, 3, NULL);
    uint64_t ids[8];
    size_t nids;
    OK(borg_client_list_blocks(c, s.sid, ids, 8, &nids));
    CHECK(nids == 4 && ids[0] == 1 && ids[1] == 2 && ids[2] == 4 && ids[3] == 5);

    /* in-order delta applies; a duplicate is dropped as stale */
    size_t dl = srv_put(&s, 2, "two-v2", false, d);
    srv_send(&s, BORG_LANE_FOCUSED, BORG_MSG_DELTA, 0, 0, d, dl);
    srv_send(&s, BORG_LANE_FOCUSED, BORG_MSG_DELTA, 0, 0, d, dl);
    OK(deliver(c, &s, now));
    check_block(c, s.sid, 2, "two-v2");
    BorgClientStats st;
    OK(borg_client_stats(c, &st));
    CHECK(st.deltas_applied == 1 && st.deltas_stale == 1);

    /* seq 8 is lost, seq 9 arrives: gap -> NEEDS_RESYNC, delta dropped, cache untouched */
    uint8_t d8[128], d9[128];
    srv_put(&s, 6, "six", false, d8);
    size_t d9l = srv_put(&s, 1, "one-v2", false, d9);
    srv_send(&s, BORG_LANE_FOCUSED, BORG_MSG_DELTA, 0, 0, d9, d9l);
    OK(deliver(c, &s, now));
    OK(borg_client_sync_state(c, s.sid, &state, &last));
    CHECK(state == BORG_SYNC_NEEDS_RESYNC && last == 7);
    check_block(c, s.sid, 1, "one");
    check_block(c, s.sid, 6, NULL);
    ne = drain(c, ev, 256);
    CHECK(has_sync_event(ev, ne, BORG_SYNC_LIVE, BORG_SYNC_NEEDS_RESYNC));

    /* The server pushes a live delta before the snapshot: rejected while SYNCING_SNAPSHOT;
     * the incremental Zstd snapshot from last_applied_seq (7) then hydrates atomically. */
    buf_add(&s.pre_snapshot, d9, d9l);
    pump(c, &s, &p, now);
    OK(p.last_rc);
    CHECK(s.snapshot_requests == 1 && s.last_from == 7);
    ne = drain(c, ev, 256);
    CHECK(has_sync_event(ev, ne, BORG_SYNC_NEEDS_RESYNC, BORG_SYNC_SYNCING_SNAPSHOT));
    CHECK(has_sync_event(ev, ne, BORG_SYNC_SYNCING_SNAPSHOT, BORG_SYNC_LIVE));
    bool rejected_while_syncing = false;
    for (size_t i = 0; i < ne; i++)
        rejected_while_syncing |= ev[i].type == BORG_EV_DELTA_REJECTED && ev[i].seq == 9 &&
                                  ev[i].state == BORG_SYNC_SYNCING_SNAPSHOT;
    CHECK(rejected_while_syncing);
    OK(borg_client_sync_state(c, s.sid, &state, &last));
    CHECK(state == BORG_SYNC_LIVE && last == 9);
    check_block(c, s.sid, 1, "one-v2");
    check_block(c, s.sid, 6, "six");
    check_block(c, s.sid, 2, "two-v2");
    OK(borg_client_stats(c, &st));
    CHECK(st.deltas_rejected == 1 && st.snapshots_applied == 2 && st.resyncs == 1);

    /* A snapshot that lies about its decompressed size is rejected (bounded decompression),
     * the cache is untouched, and the client re-requests and recovers. */
    s.corrupt_next_snapshot = true;
    srv_put(&s, 4, "four-v2", false, d);
    dl = srv_put(&s, 5, "five-v2", false, d);
    srv_send(&s, BORG_LANE_FOCUSED, BORG_MSG_DELTA, 0, 0, d, dl);
    pump(c, &s, &p, now);
    OK(p.last_rc);
    OK(borg_client_stats(c, &st));
    CHECK(st.snapshots_rejected == 1 && st.resyncs == 3 && s.snapshot_requests == 3);
    OK(borg_client_sync_state(c, s.sid, &state, &last));
    CHECK(state == BORG_SYNC_LIVE && last == 11);
    check_block(c, s.sid, 4, "four-v2");
    check_block(c, s.sid, 5, "five-v2");

    /* delete op; delta for an unsubscribed session; unsolicited snapshot while LIVE */
    dl = srv_put(&s, 5, NULL, true, d);
    srv_send(&s, BORG_LANE_FOCUSED, BORG_MSG_DELTA, 0, 0, d, dl);
    uint8_t other[48] = {0};
    memset(other, 0xee, 16);
    put64(other + 16, 1);
    put64(other + 24, 1);
    other[32] = BORG_BLOCK_OP_UPSERT;
    srv_send(&s, BORG_LANE_BG_SUMMARY, BORG_MSG_DELTA, 0, 0, other, 40);
    srv_send_snapshot(&s, 0);
    OK(deliver(c, &s, now));
    check_block(c, s.sid, 5, NULL);
    CHECK_RC(borg_client_get_block(c, other, 1, d, sizeof(d), &dl, NULL), BORG_CLIENT_ERR_NOT_FOUND);
    OK(borg_client_stats(c, &st));
    CHECK(st.deltas_rejected == 2 && st.snapshots_rejected == 2);
    OK(borg_client_sync_state(c, s.sid, &state, &last));
    CHECK(state == BORG_SYNC_LIVE && last == 12);

    /* link loss detaches every scope */
    OK(borg_client_transport_failed(c, borg_client_link_gen(c), BORG_TRANSPORT_IO, now));
    OK(borg_client_sync_state(c, s.sid, &state, &last));
    CHECK(state == BORG_SYNC_DETACHED && last == 12);
    printf("ok  seq gap -> NEEDS_RESYNC -> Zstd snapshot hydration; deltas rejected while syncing; "
           "bomb/unsolicited snapshots rejected\n");
    pipe_close(&p);
    srv_free(&s);
    borg_client_free(c);
}

static void test_unauthenticated_before_online(const Keys *k) {
    BorgClientConfig cfg = base_cfg(k, ":memory:");
    BorgClient *c = client_new(&cfg);
    OK(borg_client_set_route(c, BORG_ROUTE_DIRECT_LAN, 1));
    OK(borg_client_set_route(c, BORG_ROUTE_SSH_TUNNEL, 1));
    uint8_t sid[16] = {9};
    OK(borg_client_subscribe(c, sid));
    OK(borg_client_start(c, 0));
    uint64_t gen = borg_client_link_gen(c);
    OK(borg_client_transport_connected(c, gen, 0));
    /* An AEAD-shaped DELTA frame where the ServerHello must be. */
    uint8_t forged[332];
    OK(borg_random_bytes(forged, sizeof(forged)));
    forged[0] = 0x10;
    forged[1] = BORG_LANE_FOCUSED;
    forged[2] = BORG_MSG_DELTA;
    forged[3] = 0;
    forged[4] = 300 & 0xff;
    forged[5] = 300 >> 8;
    CHECK_RC(borg_client_transport_recv(c, gen, forged, sizeof(forged), 0), BORG_CLIENT_ERR_PROTOCOL);
    CHECK(borg_client_link_state(c) == BORG_LINK_DIALING && borg_client_route(c) == BORG_ROUTE_SSH_TUNNEL);
    CHECK(borg_client_link_gen(c) == gen + 1);
    uint8_t buf[64];
    size_t n;
    CHECK_RC(borg_client_recv_app(c, NULL, NULL, NULL, NULL, buf, sizeof(buf), &n), BORG_CLIENT_IDLE);
    uint32_t state;
    OK(borg_client_sync_state(c, sid, &state, NULL));
    CHECK(state == BORG_SYNC_DETACHED);
    OK(borg_client_list_blocks(c, sid, NULL, 0, &n));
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

static void test_tamper_stale_replay(const Keys *k) {
    BorgClientConfig cfg = base_cfg(k, ":memory:");
    BorgClient *c = client_new(&cfg);
    OK(borg_client_set_route(c, BORG_ROUTE_DIRECT_LAN, 1));
    Srv s;
    srv_init(&s, k);
    Pipe p;
    uint64_t now = 0;
    BorgClientEvent ev[64];
    uint8_t buf[64];
    size_t n;
    /* byte 20 = ciphertext, byte 6 = stream_id inside the authenticated header */
    const size_t tamper_at[2] = {20, 6};
    for (int i = 0; i < 2; i++) {
        go_online(c, &s, &p, now, false);
        uint64_t gen = borg_client_link_gen(c);
        drain(c, ev, 64);
        srv_send(&s, BORG_LANE_FOCUSED, 150, 3, 0, (const uint8_t *)"hello world", 11);
        s.out.d[tamper_at[i]] ^= 0x01;
        CHECK_RC(deliver(c, &s, now), BORG_CLIENT_ERR_AUTH);
        CHECK(borg_client_link_state(c) == BORG_LINK_BACKOFF);
        size_t ne = drain(c, ev, 64);
        bool closed = false;
        for (size_t j = 0; j < ne; j++) closed |= ev[j].type == BORG_EV_CLOSE_TRANSPORT && ev[j].link_gen == gen;
        CHECK(closed);
        CHECK_RC(borg_client_recv_app(c, NULL, NULL, NULL, NULL, buf, sizeof(buf), &n), BORG_CLIENT_IDLE);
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
    srv_send(&s, BORG_LANE_FOCUSED, 150, 3, 0, (const uint8_t *)"once", 4);
    Buf copy = {0};
    buf_add(&copy, s.out.d, s.out.len);
    OK(deliver(c, &s, now));
    OK(borg_client_recv_app(c, NULL, NULL, NULL, NULL, buf, sizeof(buf), &n));
    CHECK(n == 4 && !memcmp(buf, "once", 4));
    CHECK_RC(borg_client_transport_recv(c, borg_client_link_gen(c), copy.d, copy.len, now), BORG_CLIENT_ERR_PROTOCOL);
    CHECK(borg_client_link_state(c) == BORG_LINK_BACKOFF);
    CHECK_RC(borg_client_recv_app(c, NULL, NULL, NULL, NULL, buf, sizeof(buf), &n), BORG_CLIENT_IDLE);
    buf_free(&copy);
    printf("ok  tampered ciphertext / tampered AAD / replay drop the link; stale-generation callbacks rejected\n");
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
    OK(borg_random_bytes(s.sid, 16));
    uint8_t d[128];
    char text[40];
    for (int i = 0; i < 40; i++) {
        snprintf(text, sizeof(text), "render block %02d", i);
        srv_put(&s, (uint64_t)(100 + i), text, false, d);
    }
    Pipe p;
    uint64_t now = 1000;

    /* Session 1: subscribe, hydrate, summary, then the network dies. */
    BorgClient *c = client_new(&cfg);
    OK(borg_client_set_route(c, BORG_ROUTE_DIRECT_LAN, 1));
    OK(borg_client_subscribe(c, s.sid));
    go_online(c, &s, &p, now, false);
    uint8_t summary[40];
    memcpy(summary, s.sid, 16);
    put64(summary + 16, 777);
    memcpy(summary + 24, "agent: idle 3 tasks", 16);
    srv_send(&s, BORG_LANE_BG_SUMMARY, BORG_MSG_SUMMARY, 0, 0, summary, 40);
    pump(c, &s, &p, now);
    OK(p.last_rc);
    OK(borg_client_transport_failed(c, borg_client_link_gen(c), BORG_TRANSPORT_IO, now));
    CHECK(borg_client_link_state(c) == BORG_LINK_BACKOFF);
    pipe_close(&p);

    /* Offline: commands are durable before anything is sent. */
    struct {
        uint32_t kind;
        uint8_t prio;
        const char *body;
    } cmds[5] = {{BORG_MSG_CMD_PROMPT, 5, "prompt a"},
                 {BORG_MSG_CMD_CANCEL, 0, "cancel"},
                 {BORG_MSG_CMD_STEER, 2, "steer"},
                 {BORG_MSG_CMD_APPROVE, 1, "approve"},
                 {BORG_MSG_CMD_PROMPT, 5, "prompt b"}};
    uint8_t ids[5][16];
    for (int i = 0; i < 5; i++)
        OK(borg_client_enqueue_command(c, cmds[i].kind, cmds[i].prio, s.sid, (const uint8_t *)cmds[i].body,
                                       strlen(cmds[i].body), now + (uint64_t)i, ids[i]));
    CHECK((ids[0][6] >> 4) == 7 && (ids[0][8] >> 6) == 2); /* UUIDv7 */
    borg_client_free(c); /* process exit */

    /* Cold start, fully offline: cached sessions and blocks in < 5 ms. */
    double t0 = mono_ms();
    c = client_new(&cfg);
    BorgSessionInfo info[4];
    size_t ns;
    OK(borg_client_list_sessions(c, info, 4, &ns));
    uint64_t bids[64];
    size_t nb;
    OK(borg_client_list_blocks(c, s.sid, bids, 64, &nb));
    uint8_t bb[128];
    size_t bl;
    for (size_t i = 0; i < nb; i++) OK(borg_client_get_block(c, s.sid, bids[i], bb, sizeof(bb), &bl, NULL));
    uint8_t sbuf[64];
    size_t sl;
    OK(borg_client_get_summary(c, s.sid, sbuf, sizeof(sbuf), &sl));
    double cold_ms = mono_ms() - t0;
    CHECK(cold_ms < 5.0);
    CHECK(ns == 1 && !memcmp(info[0].session_id, s.sid, 16) && info[0].last_applied_seq == 40 &&
          info[0].block_count == 40 && info[0].subscribed == 1 && info[0].summary_updated_ms == 777 &&
          info[0].sync_state == BORG_SYNC_DETACHED);
    CHECK(nb == 40 && sl == 16 && !memcmp(sbuf, "agent: idle 3 tasks", 16));
    OK(borg_client_get_block(c, s.sid, 117, bb, sizeof(bb), &bl, NULL));
    CHECK(bl == 15 && !memcmp(bb, "render block 17", 15));
    uint32_t pending;
    OK(borg_client_outbox_count(c, &pending));
    CHECK(pending == 5);

    /* Reconnect #1: all five flushed in (priority, FIFO) order; the acks are lost. */
    OK(borg_client_set_route(c, BORG_ROUTE_DIRECT_LAN, 1));
    s.ack_commands = false;
    go_online(c, &s, &p, now + 100, false);
    const int order[5] = {1, 3, 2, 0, 4};
    CHECK(s.ncmds_rx == 5 && s.nexecuted == 5);
    for (int i = 0; i < 5; i++) CHECK(!memcmp(s.cmds_rx[i], ids[order[i]], 16));
    OK(borg_client_outbox_count(c, &pending));
    CHECK(pending == 5); /* never evicted without CommandAck */
    uint32_t state;
    OK(borg_client_sync_state(c, s.sid, &state, NULL));
    CHECK(state == BORG_SYNC_LIVE && s.last_from == 40);
    OK(borg_client_transport_failed(c, borg_client_link_gen(c), BORG_TRANSPORT_IO, now + 200));
    pipe_close(&p);

    /* Reconnect #2 after a Wi-Fi -> LTE handoff: same client_cmd_ids resent, server dedups, acks evict. */
    s.ack_commands = true;
    OK(borg_client_notify_network_change(c, now + 300));
    drain(c, (BorgClientEvent[1]){0}, 0);
    go_online(c, &s, &p, now + 300, false);
    CHECK(s.ncmds_rx == 10 && s.nexecuted == 5);
    for (int i = 0; i < 5; i++) CHECK(!memcmp(s.cmds_rx[5 + i], ids[order[i]], 16));
    OK(borg_client_outbox_count(c, &pending));
    CHECK(pending == 0);
    BorgClientEvent ev[64];
    size_t ne = drain(c, ev, 64);
    CHECK(count_events(ev, ne, BORG_EV_COMMAND_ACKED) == 5);
    pipe_close(&p);
    borg_client_free(c);

    c = client_new(&cfg); /* evictions are durable too */
    OK(borg_client_outbox_count(c, &pending));
    CHECK(pending == 0);
    borg_client_free(c);
    srv_free(&s);
    char cmd[300];
    snprintf(cmd, sizeof(cmd), "rm -rf '%s'", dir);
    CHECK(system(cmd) == 0);
    printf("ok  offline outbox survives restart; cold start %.2f ms; idempotent FIFO/priority flush; "
           "evicted only on CommandAck\n",
           cold_ms);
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
    BorgClientEvent ev[64];
    OK(borg_client_start(c, now));
    size_t ne = drain(c, ev, 64);
    CHECK(ev[ne - 1].type == BORG_EV_DIAL && ev[ne - 1].route == BORG_ROUTE_DIRECT_LAN && ev[ne - 1].link_gen == 1);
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

    /* liveness: silence -> Ping at 5 s -> link declared dead at 12 s */
    Srv s;
    srv_init(&s, k);
    Pipe p;
    OK(borg_client_set_route(c, BORG_ROUTE_THIN_RELAY, 0));
    OK(borg_client_set_route(c, BORG_ROUTE_TAILSCALE, 0));
    now = 100000;
    go_online(c, &s, &p, now, false);
    OK(borg_client_tick(c, now + 5000));
    static uint8_t u[BORG_CLIENT_MAX_UNIT];
    size_t n;
    OK(borg_client_poll_transmit(c, now + 5000, u, sizeof(u), &n));
    CHECK(u[1] == BORG_LANE_CONTROL && u[2] == BORG_MSG_PING);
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
    CHECK(u[2] == BORG_MSG_PING);
    OK(borg_client_tick(c, now + 2500));
    CHECK(borg_client_link_state(c) == BORG_LINK_BACKOFF);
    pipe_close(&p);
    /* ...but a live socket answers the probe and stays up */
    now += 20000;
    go_online(c, &s, &p, now, false);
    OK(borg_client_notify_network_change(c, now));
    pump(c, &s, &p, now + 80);
    OK(borg_client_tick(c, now + 2500));
    CHECK(borg_client_link_state(c) == BORG_LINK_ONLINE);
    OK(borg_client_stop(c, now + 2600));
    pipe_close(&p);

    /* relay leg over borg_tls (TLS 1.3) with silent DPoP refresh 60 s before expiry */
    OK(borg_client_set_route(c, BORG_ROUTE_DIRECT_LAN, 0));
    OK(borg_client_set_route(c, BORG_ROUTE_THIN_RELAY, 1));
    now += 100000;
    go_online(c, &s, &p, now, true);
    CHECK(borg_client_route(c) == BORG_ROUTE_THIN_RELAY);
    uint64_t t = now;
    while (s.tokens == 0 && t < now + 70000) {
        t += 5000;
        OK(borg_client_tick(c, t));
        pump(c, &s, &p, t);
        OK(p.last_rc);
        CHECK(borg_client_link_state(c) == BORG_LINK_ONLINE);
    }
    CHECK(s.tokens == 1 && t == now + 60000);
    OK(borg_dpop_verify(k->client_pubid, (const char *)s.token, s.token_len, k->relay_host, t, 0, jti, &claims));
    CHECK(claims.iat_ms == t);
    OK(borg_client_send(c, 2, 160, 1, (const uint8_t *)"via relay", 9));
    srv_send(&s, 2, 161, 1, 0, (const uint8_t *)"back", 4);
    pump(c, &s, &p, t);
    OK(p.last_rc);
    uint8_t buf[16];
    OK(borg_client_recv_app(c, NULL, NULL, NULL, NULL, buf, sizeof(buf), &n));
    CHECK(n == 4 && !memcmp(buf, "back", 4) && s.app_rx[2] == 1);
    printf("ok  supervisor: route priority + failover, stale gen, jittered backoff (cap 30 s), network change, "
           "AUTH_BLOCKED, liveness/probe, relay over TLS + DPoP refresh\n");
    borg_jti_cache_free(jti);
    pipe_close(&p);
    srv_free(&s);
    borg_client_free(c);
    borg_client_free(twin);
}

int main(void) {
    setvbuf(stdout, NULL, _IONBF, 0);
    Keys k;
    keys_init(&k);
    test_fsm_tables_and_illegal(&k);
    test_handshake_4lane_bidirectional(&k);
    test_qos_preemption(&k);
    test_sync_gap_resync(&k);
    test_unauthenticated_before_online(&k);
    test_tamper_stale_replay(&k);
    test_outbox_cold_restart(&k);
    test_supervisor(&k);
    keys_free(&k);
    printf("all borg_client tests passed\n");
    return 0;
}
