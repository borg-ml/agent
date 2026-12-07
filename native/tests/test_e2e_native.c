/* test_e2e_native.c - cross-library end-to-end test of the Borg 2.0 native stack.
 *
 * Everything runs for real in this process and its children: loopback TCP sockets wrapped in
 * borg_tls (TLS 1.3, X25519MLKEM768, ML-DSA-65 certificate), borg_crypto's hybrid PQC 1-RTT
 * handshake and AEAD frames, borg_client's link/sync engines and SQLite cache, and a minimal
 * borgd peer persisting commands, pi-durable effects and RenderBlocks in borg_store. Also covers
 * borg_store filesystem undo/redo and borg_sys supervision of the Python code-mode worker. */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <ftw.h>
#include <netinet/in.h>
#include <netinet/tcp.h>
#include <poll.h>
#include <signal.h>
#include <stdbool.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <time.h>
#include <unistd.h>
#include <dirent.h>

#include <openssl/evp.h>
#include <openssl/pem.h>
#include <openssl/x509.h>

#include "borg_client.h"
#include "borg_crypto.h"
#include "borg_store.h"
#include "borg_sys.h"
#include "borg_tls.h"

#define CHECK(cond)                                                                    \
    do {                                                                               \
        if (!(cond)) {                                                                 \
            fprintf(stderr, "%s:%d: CHECK failed: %s\n", __FILE__, __LINE__, #cond);   \
            exit(1);                                                                   \
        }                                                                              \
    } while (0)
#define OK(expr)                                                                       \
    do {                                                                               \
        long rc_ = (long)(expr);                                                       \
        if (rc_ != 0) {                                                                \
            fprintf(stderr, "%s:%d: %s = %ld\n", __FILE__, __LINE__, #expr, rc_);      \
            exit(1);                                                                   \
        }                                                                              \
    } while (0)

#define KIND_BLOCK 40u /* borg_store event kind of a RenderBlock mutation in the render journal */
#define KIND_APP_BULK 200u
#define KIND_APP_CTL 201u
#define KIND_APP_FOCUS 202u
#define BULK_LEN (512u * 1024u)
#define MAX_BLOCKS 128

static char g_tmp[128];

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
static uint32_t get32(const uint8_t *p) {
    return (uint32_t)p[0] | (uint32_t)p[1] << 8 | (uint32_t)p[2] << 16 | (uint32_t)p[3] << 24;
}
static void hex(const uint8_t *p, size_t n, char *out) {
    for (size_t i = 0; i < n; i++) sprintf(out + 2 * i, "%02x", p[i]);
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
    uint8_t *server_sig, *client_sig;
    size_t server_sig_len, client_sig_len;
    uint8_t psk[BORG_PSK_LEN];
    BorgIdentity *server;       /* private: borgd's operational identity */
    BorgIdentity *client_pubid; /* the paired device, as borgd knows it */
} Keys;

static void keys_init(Keys *k) {
    memset(k, 0, sizeof(*k));
    BorgRootKey *root;
    BorgIdentity *client;
    OK(borg_root_generate(&root)); /* SLH-DSA-SHAKE-128f pairing root */
    OK(borg_root_export_public(root, k->root_pub, sizeof(k->root_pub), &k->root_pub_len));
    OK(borg_identity_generate(BORG_SUITE_STANDARD, NULL, &k->server)); /* Ed25519 + ML-DSA-65 */
    OK(borg_identity_generate(BORG_SUITE_STANDARD, NULL, &client));
    OK(borg_identity_serialize_private(client, k->client_priv, sizeof(k->client_priv), &k->client_priv_len));
    OK(borg_identity_serialize_public(client, k->client_pub, sizeof(k->client_pub), &k->client_pub_len));
    OK(borg_identity_serialize_public(k->server, k->server_pub, sizeof(k->server_pub), &k->server_pub_len));
    borg_identity_free(client);
    k->server_sig = malloc(BORG_ROOT_CERT_SIG_LEN);
    k->client_sig = malloc(BORG_ROOT_CERT_SIG_LEN);
    CHECK(k->server_sig && k->client_sig);
    OK(borg_root_sign_cert(root, k->server_pub, k->server_pub_len, k->server_sig, BORG_ROOT_CERT_SIG_LEN,
                           &k->server_sig_len));
    OK(borg_root_sign_cert(root, k->client_pub, k->client_pub_len, k->client_sig, BORG_ROOT_CERT_SIG_LEN,
                           &k->client_sig_len));
    borg_root_free(root);
    /* borgd only admits a device whose operational certificate chains to the pairing root. */
    OK(borg_root_verify_cert(k->root_pub, k->root_pub_len, k->client_pub, k->client_pub_len, k->client_sig,
                             k->client_sig_len));
    OK(borg_identity_deserialize_public(k->client_pub, k->client_pub_len, &k->client_pubid));
    OK(borg_psk_generate(k->psk));
}

static void keys_free(Keys *k) {
    borg_identity_free(k->server);
    borg_identity_free(k->client_pubid);
    free(k->server_sig);
    free(k->client_sig);
}

/* ------------------------------------------------- loopback TCP + TLS 1.3 */

typedef struct {
    int lfd;
    char ca_path[300];
    BorgTlsServerCtx *sctx;
    BorgTlsClientCtx *cctx;
} Net;

static void net_init(Net *n) {
    static char pem[16384];
    size_t pem_len = 0;
    n->sctx = borg_tls_server_ctx_new_ephemeral_selfsigned("127.0.0.1", pem, sizeof(pem), &pem_len);
    CHECK(n->sctx);
    /* The relay certificate is post-quantum: ML-DSA-65. */
    BIO *bio = BIO_new_mem_buf(pem, (int)pem_len);
    X509 *x = PEM_read_bio_X509(bio, NULL, NULL, NULL);
    CHECK(x && EVP_PKEY_is_a(X509_get0_pubkey(x), "ML-DSA-65"));
    X509_free(x);
    BIO_free(bio);
    snprintf(n->ca_path, sizeof(n->ca_path), "%s/relay-ca.pem", g_tmp);
    FILE *f = fopen(n->ca_path, "wb");
    CHECK(f && fwrite(pem, 1, pem_len, f) == pem_len);
    fclose(f);
    n->cctx = borg_tls_client_ctx_new(n->ca_path, NULL, 0, 1);
    CHECK(n->cctx);

    n->lfd = socket(AF_INET, SOCK_STREAM | SOCK_CLOEXEC, 0);
    CHECK(n->lfd >= 0);
    struct sockaddr_in a;
    memset(&a, 0, sizeof(a));
    a.sin_family = AF_INET;
    a.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    CHECK(bind(n->lfd, (struct sockaddr *)&a, sizeof(a)) == 0 && listen(n->lfd, 4) == 0);
}

static void net_free(Net *n) {
    borg_tls_server_ctx_free(n->sctx);
    borg_tls_client_ctx_free(n->cctx);
    close(n->lfd);
}

typedef struct {
    int cfd, sfd;
    BorgTlsConn *ctls, *stls;
    Buf c2s; /* client units not yet accepted by TLS */
} Link;

static void set_nonblock(int fd) { CHECK(fcntl(fd, F_SETFL, fcntl(fd, F_GETFL) | O_NONBLOCK) == 0); }

/* Dials borgd over loopback TCP and completes TLS 1.3 on both ends (non-blocking). */
static void link_open(Net *n, Link *l) {
    memset(l, 0, sizeof(*l));
    struct sockaddr_in a;
    socklen_t al = sizeof(a);
    CHECK(getsockname(n->lfd, (struct sockaddr *)&a, &al) == 0);
    l->cfd = socket(AF_INET, SOCK_STREAM | SOCK_CLOEXEC | SOCK_NONBLOCK, 0);
    CHECK(l->cfd >= 0);
    int rc = connect(l->cfd, (struct sockaddr *)&a, al);
    CHECK(rc == 0 || errno == EINPROGRESS);
    l->sfd = accept4(n->lfd, NULL, NULL, SOCK_CLOEXEC);
    CHECK(l->sfd >= 0);
    set_nonblock(l->sfd);
    struct pollfd p = {.fd = l->cfd, .events = POLLOUT};
    CHECK(poll(&p, 1, 5000) == 1);
    int err = 0, one = 1;
    socklen_t el = sizeof(err);
    CHECK(getsockopt(l->cfd, SOL_SOCKET, SO_ERROR, &err, &el) == 0 && err == 0);
    setsockopt(l->cfd, IPPROTO_TCP, TCP_NODELAY, &one, sizeof(one));
    setsockopt(l->sfd, IPPROTO_TCP, TCP_NODELAY, &one, sizeof(one));

    l->ctls = borg_tls_connect_fd(n->cctx, l->cfd, "127.0.0.1");
    l->stls = borg_tls_accept_fd(n->sctx, l->sfd);
    CHECK(l->ctls && l->stls);
    int c = -1, s = -1;
    for (int i = 0; i < 10000 && (c || s); i++) {
        if (c) c = borg_tls_handshake(l->ctls);
        if (s) s = borg_tls_handshake(l->stls);
        CHECK(c >= 0 && s >= 0);
        if (c && s) {
            struct pollfd ps[2] = {{.fd = l->cfd, .events = c == BORG_TLS_WANT_WRITE ? POLLOUT : POLLIN},
                                   {.fd = l->sfd, .events = s == BORG_TLS_WANT_WRITE ? POLLOUT : POLLIN}};
            poll(ps, 2, 100);
        }
    }
    CHECK(c == 0 && s == 0);
    char info[256];
    borg_tls_cipher_info(l->ctls, info, sizeof(info));
    CHECK(strstr(info, "TLSv1.3") && strstr(info, "X25519MLKEM768"));
}

static void link_close_client(Link *l) {
    borg_tls_free(l->ctls);
    l->ctls = NULL;
    if (l->cfd >= 0) close(l->cfd);
    l->cfd = -1;
    buf_free(&l->c2s);
}

static void link_close_server(Link *l) {
    borg_tls_free(l->stls);
    l->stls = NULL;
    if (l->sfd >= 0) close(l->sfd);
    l->sfd = -1;
}

/* ------------------------------------------------- borgd peer on borg_store */

typedef struct {
    uint8_t *p;
    size_t n;
    uint16_t stream;
    uint8_t lane, kind, flags;
    bool snap_fin; /* last chunk of a snapshot: releases the held live deltas */
} OutF;

typedef struct {
    OutF *v;
    size_t head, len, cap;
} FQ;

static void fq_push(FQ *q, uint8_t lane, uint8_t kind, uint16_t stream, uint8_t flags, const uint8_t *p, size_t n,
                    bool snap_fin) {
    if (q->len == q->cap) {
        q->cap = q->cap ? q->cap * 2 : 64;
        q->v = realloc(q->v, q->cap * sizeof(*q->v));
        CHECK(q->v);
    }
    OutF *f = &q->v[q->len++];
    f->p = malloc(n ? n : 1);
    CHECK(f->p);
    if (n) memcpy(f->p, p, n);
    f->n = n;
    f->lane = lane;
    f->kind = kind;
    f->stream = stream;
    f->flags = flags;
    f->snap_fin = snap_fin;
}
static bool fq_empty(const FQ *q) { return q->head == q->len; }
static void fq_clear(FQ *q) {
    for (size_t i = q->head; i < q->len; i++) free(q->v[i].p);
    q->head = q->len = 0;
}

typedef struct {
    uint64_t id, seq;
    bool del;
    size_t len;
    uint8_t data[128];
} Blk;

typedef struct {
    const Keys *k;
    BorgStore *st;
    uint8_t sid[16];
    char sess[33];      /* command/effect journal */
    char render[48];    /* RenderBlock journal: its seqs are the sync seqs */
    /* connection */
    BorgHandshake *hs;
    BorgAeadChannel *ch;
    int stage;          /* 0 ClientHello, 1 ClientFinish, 2 frames */
    Buf rx, wire;
    FQ q[4], held;
    uint64_t credit[4], consumed[4];
    bool subscribed, snap_inflight;
    /* behaviour */
    uint32_t withhold_ack_kind; /* drop the COMMAND_ACK of the first command of this kind once */
    bool stale_snapshot_once;   /* answer the next SUBSCRIBE with a stale snapshot + a gapped delta */
    /* observations */
    uint8_t log_lane[4096], log_kind[4096], log_flags[4096];
    size_t nlog;
    uint8_t cmd_order[16][16];
    size_t ncmds, fresh, dups, acks_sent;
    int subscribes, snapshot_requests, pongs;
    uint64_t last_from;
    Buf bulk_rx;
    const size_t *client_bulk; /* client's received bulk bytes, sampled when PONG arrives */
    size_t bulk_at_pong;
    int turn;
} Srv;

static void srv_conn_reset(Srv *s) {
    borg_handshake_free(s->hs);
    borg_aead_free(s->ch);
    s->hs = NULL;
    s->ch = NULL;
    s->stage = 0;
    s->rx.len = s->wire.len = 0;
    for (int i = 0; i < 4; i++) {
        fq_clear(&s->q[i]);
        s->credit[i] = 262144;
        s->consumed[i] = 0;
    }
    fq_clear(&s->held);
    s->subscribed = s->snap_inflight = false;
}

static void srv_init(Srv *s, const Keys *k, const char *dir) {
    memset(s, 0, sizeof(*s));
    s->k = k;
    char db[512], search[512], blobs[512];
    snprintf(db, sizeof(db), "%s/journal.db", dir);
    snprintf(search, sizeof(search), "%s/search.db", dir);
    snprintf(blobs, sizeof(blobs), "%s/blobs", dir);
    OK(borg_store_open(db, search, blobs, 4, &s->st));
    OK(borg_random_bytes(s->sid, 16));
    hex(s->sid, 16, s->sess);
    snprintf(s->render, sizeof(s->render), "render-%s", s->sess);
    OK(borg_store_upsert_session(s->st, s->sess, NULL, "/root", g_tmp, "claude", "claude-opus-5-5", NULL));
    OK(borg_store_upsert_session(s->st, s->render, s->sess, "/root", g_tmp, "claude", "claude-opus-5-5", NULL));
    srv_conn_reset(s);
}

static void srv_free(Srv *s) {
    srv_conn_reset(s);
    for (int i = 0; i < 4; i++) free(s->q[i].v);
    free(s->held.v);
    buf_free(&s->rx);
    buf_free(&s->wire);
    buf_free(&s->bulk_rx);
    borg_store_close(s->st);
}

static void srv_queue(Srv *s, uint8_t lane, uint8_t kind, uint16_t stream, uint8_t flags, const uint8_t *p, size_t n) {
    fq_push(&s->q[lane], lane, kind, stream, flags, p, n, false);
}

/* Strict-priority scheduler: seals frames only while the TLS backlog is small, so a newly queued
 * lane-0/1 frame overtakes the rest of a bulk transfer. Lanes 1..3 honour the client's credit. */
static void srv_sched(Srv *s) {
    static uint8_t w[65536 + BORG_FRAME_OVERHEAD];
    while (s->ch && s->wire.len < 16384) {
        FQ *q = NULL;
        for (int lane = 0; lane < 4 && !q; lane++)
            if (!fq_empty(&s->q[lane]) && (lane == 0 || s->credit[lane] >= s->q[lane].v[s->q[lane].head].n))
                q = &s->q[lane];
        if (!q) return;
        OutF f = q->v[q->head++];
        if (f.lane) s->credit[f.lane] -= f.n;
        size_t wl = 0;
        OK(borg_aead_seal(s->ch, f.lane, f.kind, f.stream, f.flags, f.p, f.n, w, sizeof(w), &wl));
        buf_add(&s->wire, w, wl);
        free(f.p);
        if (f.snap_fin) {
            s->snap_inflight = false;
            for (size_t i = s->held.head; i < s->held.len; i++) {
                OutF *h = &s->held.v[i];
                fq_push(&s->q[h->lane], h->lane, h->kind, h->stream, h->flags, h->p, h->n, false);
            }
            fq_clear(&s->held);
        }
    }
}

/* Folds the render journal after `after` into per-block state (deletes kept) and returns head. */
static size_t srv_fold(Srv *s, uint64_t after, Blk *out, uint64_t *head) {
    static uint8_t buf[1 << 18];
    size_t n = 0;
    *head = after;
    for (;;) {
        size_t len = 0;
        uint32_t count = 0;
        int32_t rc = borg_store_read_events(s->st, s->render, after, 1000, 0, buf, sizeof(buf), &len, &count);
        CHECK(rc == BORG_OK || rc == BORG_OK_MORE);
        for (size_t off = 0; off < len;) {
            const uint8_t *r = buf + off + 4;
            off += 4 + get32(buf + off);
            uint64_t seq = get64(r);
            CHECK(get32(r + 8) == KIND_BLOCK);
            const uint8_t *t = r + 20;
            uint32_t tl = get32(t);
            const uint8_t *pl = t + 4 + (tl == 0xFFFFFFFFu ? 0 : tl);
            uint32_t plen = get32(pl);
            const uint8_t *p = pl + 4;
            uint64_t id = get64(p);
            Blk *b = NULL;
            for (size_t i = 0; i < n && !b; i++)
                if (out[i].id == id) b = &out[i];
            if (!b) {
                CHECK(n < MAX_BLOCKS);
                b = &out[n++];
                memset(b, 0, sizeof(*b));
                b->id = id;
            }
            b->seq = seq;
            b->del = p[8] == BORG_BLOCK_OP_DELETE;
            b->len = plen - 9;
            CHECK(b->len <= sizeof(b->data));
            memcpy(b->data, p + 9, b->len);
            *head = after = seq;
        }
        if (rc == BORG_OK) return n;
    }
}

static void srv_delta(Srv *s, uint64_t seq, uint64_t id, bool del, const char *text, uint8_t lane) {
    uint8_t d[33 + 128];
    size_t tl = del ? 0 : strlen(text);
    memcpy(d, s->sid, 16);
    put64(d + 16, seq);
    put64(d + 24, id);
    d[32] = del ? BORG_BLOCK_OP_DELETE : BORG_BLOCK_OP_UPSERT;
    if (tl) memcpy(d + 33, text, tl);
    if (s->snap_inflight)
        fq_push(&s->held, lane, BORG_MSG_DELTA, 0, 0, d, 33 + tl, false);
    else
        srv_queue(s, lane, BORG_MSG_DELTA, 0, 0, d, 33 + tl);
}

/* Durably appends a RenderBlock mutation to the render journal and streams it as a live delta. */
static uint64_t srv_block(Srv *s, uint64_t id, const char *text, bool live) {
    uint8_t p[9 + 128];
    size_t tl = text ? strlen(text) : 0;
    CHECK(tl <= 128);
    put64(p, id);
    p[8] = text ? BORG_BLOCK_OP_UPSERT : BORG_BLOCK_OP_DELETE;
    if (tl) memcpy(p + 9, text, tl);
    BorgCommitResult r;
    OK(borg_store_append_event(s->st, s->render, KIND_BLOCK, NULL, p, 9 + tl, 0, &r));
    if (live && s->subscribed) srv_delta(s, r.seq, id, !text, text, BORG_LANE_FOCUSED);
    return r.seq;
}

static void srv_snapshot(Srv *s, uint64_t from, bool stale) {
    static Blk blocks[MAX_BLOCKS];
    uint64_t head = from;
    size_t nb = stale ? 0 : srv_fold(s, from, blocks, &head);
    Buf raw = {0};
    uint8_t h[44] = {'B', 'G', 'S', 'N', 1, 0, 0, 0};
    memcpy(h + 8, s->sid, 16);
    put64(h + 24, from);
    put64(h + 32, head);
    buf_add(&raw, h, sizeof(h));
    uint32_t count = 0;
    for (size_t i = 0; i < nb; i++) {
        if (!from && blocks[i].del) continue;
        uint8_t e[13];
        put64(e, blocks[i].id);
        e[8] = blocks[i].del ? BORG_BLOCK_OP_DELETE : BORG_BLOCK_OP_UPSERT;
        put32(e + 9, (uint32_t)blocks[i].len);
        buf_add(&raw, e, 13);
        buf_add(&raw, blocks[i].data, blocks[i].len);
        count++;
    }
    put32(raw.d + 40, count);
    if (!from && !stale && head) OK(borg_store_save_snapshot(s->st, s->render, head, raw.d, raw.len, NULL));
    size_t cap = borg_zstd_compress_bound(raw.len), zl = 0;
    uint8_t *z = malloc(cap);
    CHECK(z);
    OK(borg_zstd_compress(raw.d, raw.len, 6, z, cap, &zl));
    for (size_t off = 0; off < zl;) {
        size_t n = zl - off < BORG_FRAME_BULK_MAX_PAYLOAD - 28 ? zl - off : BORG_FRAME_BULK_MAX_PAYLOAD - 28;
        uint8_t chunk[BORG_FRAME_BULK_MAX_PAYLOAD];
        memcpy(chunk, s->sid, 16);
        put32(chunk + 16, (uint32_t)zl);
        put32(chunk + 20, (uint32_t)raw.len);
        put32(chunk + 24, (uint32_t)off);
        memcpy(chunk + 28, z + off, n);
        off += n;
        fq_push(&s->q[BORG_LANE_BULK], BORG_LANE_BULK, BORG_MSG_SNAPSHOT_CHUNK, 1, off == zl ? BORG_FRAME_FLAG_FIN : 0,
                chunk, 28 + n, off == zl);
    }
    s->snap_inflight = true;
    free(z);
    buf_free(&raw);
}

/* One command: atomic idempotent commit, then the pi-durable effect sandwich around its execution. */
static void srv_command(Srv *s, uint8_t kind, const uint8_t *p, size_t n) {
    CHECK(n >= 32 && !memcmp(p + 16, s->sid, 16) && s->ncmds < 16);
    memcpy(s->cmd_order[s->ncmds++], p, 16);
    char key[33], eff[40], turn[24], body[96];
    hex(p, 16, key);
    snprintf(eff, sizeof(eff), "eff-%s", key);
    size_t bl = n - 32 < sizeof(body) - 1 ? n - 32 : sizeof(body) - 1;
    memcpy(body, p + 32, bl);
    body[bl] = 0;
    BorgCommitResult r;
    uint8_t reply[16];
    size_t reply_len = 0;
    OK(borg_store_commit_command(s->st, key, s->sess, BORG_EV_COMMAND_COMMIT, NULL, p, n, 0,
                                 (const uint8_t *)"accepted", 8, &r, reply, sizeof(reply), &reply_len));
    CHECK(reply_len == 8 && !memcmp(reply, "accepted", 8));
    if (r.duplicate) {
        /* Redelivery from the client's durable outbox: the effect is never executed twice. */
        s->dups++;
        BorgCommitResult again;
        snprintf(turn, sizeof(turn), "turn-%d", s->turn);
        OK(borg_store_effect_intent(s->st, eff, s->sess, turn, "agent_turn", "external_effect", p + 32, n - 32,
                                    NULL, 0, &again));
        CHECK(again.duplicate == 1);
    } else {
        s->fresh++;
        snprintf(turn, sizeof(turn), "turn-%d", ++s->turn);
        BorgCommitResult ri, rx, rs;
        OK(borg_store_effect_intent(s->st, eff, s->sess, turn, "agent_turn", "external_effect", p + 32, n - 32,
                                    NULL, 0, &ri));
        CHECK(!ri.duplicate);
        OK(borg_store_effect_executing(s->st, eff, 0, 0, NULL, &rx));
        char text[128];
        snprintf(text, sizeof(text), "%s: %s", kind == BORG_MSG_CMD_PROMPT ? "user" : "steer", body);
        srv_block(s, (uint64_t)s->turn * 10 + 1, text, true);
        snprintf(text, sizeof(text), "assistant: done %s", body);
        srv_block(s, (uint64_t)s->turn * 10 + 2, text, true);
        OK(borg_store_effect_settle(s->st, eff, "settled", NULL, 0, (const uint8_t *)"ok", 2, &rs));
    }
    if (s->withhold_ack_kind == kind) {
        s->withhold_ack_kind = 0; /* the ACK is "lost" with the link */
        return;
    }
    uint8_t ack[17];
    memcpy(ack, p, 16);
    ack[16] = r.duplicate ? 1 : 0;
    srv_queue(s, 0, BORG_MSG_COMMAND_ACK, 0, 0, ack, 17);
    s->acks_sent++;
}

static void srv_grant(Srv *s, uint8_t lane, uint64_t n) {
    s->consumed[lane] += n;
    if (s->consumed[lane] < 65536) return;
    uint8_t g[5] = {lane};
    put32(g + 1, (uint32_t)s->consumed[lane]);
    s->consumed[lane] = 0;
    srv_queue(s, 0, BORG_MSG_CREDIT_GRANT, 0, 0, g, 5);
}

static void srv_frame(Srv *s, const BorgFrameHeader *h, const uint8_t *p0, size_t n0) {
    static uint8_t dz[65536];
    const uint8_t *p = p0;
    size_t n = n0;
    if (h->flags & BORG_FRAME_FLAG_ZSTD) {
        OK(borg_zstd_decompress(p0, n0, dz, sizeof(dz), &n));
        p = dz;
    }
    CHECK(s->nlog < sizeof(s->log_lane));
    s->log_lane[s->nlog] = h->lane;
    s->log_kind[s->nlog] = h->kind;
    s->log_flags[s->nlog++] = h->flags;
    if (h->lane) srv_grant(s, h->lane, n0);
    switch (h->kind) {
    case BORG_MSG_PING: srv_queue(s, 0, BORG_MSG_PONG, 0, 0, p, n); break;
    case BORG_MSG_PONG:
        s->pongs++;
        if (s->client_bulk) s->bulk_at_pong = *s->client_bulk;
        break;
    case BORG_MSG_CREDIT_GRANT:
        CHECK(n == 5 && p[0] >= 1 && p[0] <= 3);
        s->credit[p[0]] += get32(p + 1);
        break;
    case BORG_MSG_SUBSCRIBE:
    case BORG_MSG_SNAPSHOT_REQUEST:
        CHECK(n == 24 && !memcmp(p, s->sid, 16));
        s->last_from = get64(p + 16);
        if (h->kind == BORG_MSG_SNAPSHOT_REQUEST) {
            s->snapshot_requests++;
            srv_snapshot(s, s->last_from, false);
            break;
        }
        s->subscribes++;
        s->subscribed = true;
        if (s->stale_snapshot_once) {
            /* Stale view: nothing newer than the client has, then the newest delta -> seq gap. */
            s->stale_snapshot_once = false;
            srv_snapshot(s, s->last_from, true);
            static Blk all[MAX_BLOCKS];
            uint64_t head;
            size_t nb = srv_fold(s, 0, all, &head);
            for (size_t i = 0; i < nb; i++)
                if (all[i].seq == head) {
                    char text[129];
                    memcpy(text, all[i].data, all[i].len);
                    text[all[i].len] = 0;
                    srv_delta(s, head, all[i].id, all[i].del, text, BORG_LANE_FOCUSED);
                }
        } else {
            srv_snapshot(s, s->last_from, false);
        }
        break;
    case BORG_MSG_CMD_PROMPT:
    case BORG_MSG_CMD_CANCEL:
    case BORG_MSG_CMD_STEER:
    case BORG_MSG_CMD_APPROVE: srv_command(s, h->kind, p, n); break;
    default:
        CHECK(h->kind >= BORG_MSG_APP_MIN);
        if (h->lane == BORG_LANE_BULK) buf_add(&s->bulk_rx, p, n);
        break;
    }
}

static void srv_feed(Srv *s, const uint8_t *data, size_t len) {
    static uint8_t pt[65536];
    buf_add(&s->rx, data, len);
    for (;;) {
        if (s->stage < 2) {
            if (s->rx.len < 2) return;
            size_t n = (size_t)(s->rx.d[0] | (s->rx.d[1] << 8));
            if (s->rx.len < 2 + n) return;
            if (s->stage == 0) {
                uint16_t suite = 0;
                uint8_t dev[16], want[16];
                OK(borg_handshake_peek_client_hello(s->rx.d + 2, n, &suite, dev));
                OK(borg_identity_device_id(s->k->client_pubid, want));
                CHECK(suite == BORG_SUITE_STANDARD && !memcmp(dev, want, 16));
                uint8_t sh[BORG_HANDSHAKE_MAX_MSG_LEN + 2];
                size_t shl = 0;
                OK(borg_handshake_new_server(s->k->server, s->k->client_pubid, s->k->psk, &s->hs));
                OK(borg_handshake_server_respond(s->hs, s->rx.d + 2, n, sh + 2, sizeof(sh) - 2, &shl));
                sh[0] = (uint8_t)shl;
                sh[1] = (uint8_t)(shl >> 8);
                buf_add(&s->wire, sh, shl + 2);
                s->stage = 1;
            } else {
                OK(borg_handshake_server_finish(s->hs, s->rx.d + 2, n, &s->ch));
                borg_handshake_free(s->hs);
                s->hs = NULL;
                s->stage = 2;
            }
            buf_drop(&s->rx, 2 + n);
        } else {
            if (s->rx.len < BORG_FRAME_HEADER_LEN) return;
            size_t n = (size_t)(s->rx.d[4] | (s->rx.d[5] << 8)) + BORG_FRAME_OVERHEAD;
            if (s->rx.len < n) return;
            BorgFrameHeader h;
            size_t pl = 0;
            OK(borg_aead_open(s->ch, s->rx.d, n, &h, pt, sizeof(pt), &pl));
            buf_drop(&s->rx, n);
            srv_frame(s, &h, pt, pl);
        }
    }
}

/* ------------------------------------------------------- client driver */

typedef struct {
    bool app; /* app frame (recv_app) rather than an engine event */
    uint32_t type, state, prev;
    uint64_t seq, block_id;
    int32_t status;
    uint8_t lane, kind, flags;
    uint8_t cmd[16];
    size_t bulk_at; /* client bulk bytes received when this entry was logged */
} LogE;

typedef struct Ctx Ctx;
struct Ctx {
    BorgClient *c;
    Srv *s;
    Link *l;
    uint64_t now, gen;
    LogE *log;
    size_t nlog, logcap;
    Buf bulk;      /* lane-3 app bytes received by the client */
    size_t bulk_n; /* == bulk.len, sampled by the server */
    int bulk_fins;
    int link_rc;   /* first transport_recv error */
    bool link_down;
    void (*hook)(Ctx *);
    bool hooked;
};

static void ctx_log(Ctx *x, const LogE *e) {
    if (x->nlog == x->logcap) {
        x->logcap = x->logcap ? x->logcap * 2 : 1024;
        x->log = realloc(x->log, x->logcap * sizeof(*x->log));
        CHECK(x->log);
    }
    x->log[x->nlog] = *e;
    x->log[x->nlog++].bulk_at = x->bulk.len;
}

static void client_drain(Ctx *x) {
    BorgClientEvent ev;
    while (borg_client_poll_event(x->c, &ev) == BORG_CLIENT_OK) {
        LogE e = {.type = ev.type, .state = ev.state, .prev = ev.prev_state, .seq = ev.seq,
                  .block_id = ev.block_id, .status = ev.status};
        memcpy(e.cmd, ev.cmd_id, 16);
        ctx_log(x, &e);
        if (ev.type == BORG_EV_CLOSE_TRANSPORT && x->l->cfd >= 0) link_close_client(x->l);
    }
    static uint8_t buf[65536];
    LogE e = {.app = true};
    uint16_t stream;
    size_t n;
    while (borg_client_recv_app(x->c, &e.lane, &e.kind, &stream, &e.flags, buf, sizeof(buf), &n) == BORG_CLIENT_OK) {
        if (e.lane == BORG_LANE_BULK) {
            buf_add(&x->bulk, buf, n);
            x->bulk_n = x->bulk.len;
            x->bulk_fins += !!(e.flags & BORG_FRAME_FLAG_FIN);
        }
        ctx_log(x, &e);
    }
}

/* Moves bytes client <-> TLS <-> TCP <-> TLS <-> borgd until both directions are quiescent. */
static void pump(Ctx *x) {
    static uint8_t unit[BORG_CLIENT_MAX_UNIT], rbuf[65536];
    Link *l = x->l;
    Srv *s = x->s;
    for (int iter = 0, idle = 0; iter < 2000000; iter++) {
        bool progress = false;
        size_t n;
        if (l->ctls) {
            while (l->c2s.len < 32768 &&
                   borg_client_poll_transmit(x->c, x->now, unit, sizeof(unit), &n) == BORG_CLIENT_OK) {
                buf_add(&l->c2s, unit, n);
                progress = true;
            }
            if (l->c2s.len) {
                int rc = borg_tls_write(l->ctls, l->c2s.d, l->c2s.len, &n);
                CHECK(rc >= 0 || l->sfd < 0);
                if (rc == BORG_TLS_OK) {
                    buf_drop(&l->c2s, n);
                    progress = true;
                }
            }
        }
        if (l->stls) {
            int rc = borg_tls_read(l->stls, rbuf, sizeof(rbuf), &n);
            CHECK(rc >= 0 && rc != BORG_TLS_EOF);
            if (rc == BORG_TLS_OK) {
                srv_feed(s, rbuf, n);
                progress = true;
            }
            srv_sched(s);
            if (s->wire.len) {
                rc = borg_tls_write(l->stls, s->wire.d, s->wire.len, &n);
                CHECK(rc >= 0);
                if (rc == BORG_TLS_OK) {
                    buf_drop(&s->wire, n);
                    progress = true;
                }
            }
        }
        if (l->ctls) {
            int rc = borg_tls_read(l->ctls, rbuf, sizeof(rbuf), &n);
            if (rc == BORG_TLS_OK) {
                int crc = borg_client_transport_recv(x->c, x->gen, rbuf, n, x->now);
                if (crc && !x->link_rc) x->link_rc = crc;
                progress = true;
            } else if (rc != BORG_TLS_WANT_READ && rc != BORG_TLS_WANT_WRITE) {
                /* peer vanished: EOF, truncation or reset */
                x->link_down = true;
                OK(borg_client_transport_failed(x->c, x->gen, BORG_TRANSPORT_IO, x->now));
                link_close_client(l);
                progress = true;
            }
        }
        client_drain(x);
        if (x->hook && !x->hooked) x->hook(x);
        if (progress) {
            idle = 0;
            continue;
        }
        struct pollfd ps[2];
        nfds_t np = 0;
        if (l->cfd >= 0) ps[np++] = (struct pollfd){.fd = l->cfd, .events = POLLIN};
        if (l->sfd >= 0) ps[np++] = (struct pollfd){.fd = l->sfd, .events = POLLIN};
        if (np && poll(ps, np, 20) > 0) continue;
        if (++idle == 3) return;
    }
    CHECK(!"pump did not settle");
}

static size_t log_find(const Ctx *x, size_t from, bool (*pred)(const LogE *, const void *), const void *arg) {
    for (size_t i = from; i < x->nlog; i++)
        if (pred(&x->log[i], arg)) return i;
    return SIZE_MAX;
}
static bool is_sync(const LogE *e, const void *arg) {
    const uint32_t *ft = arg;
    return !e->app && e->type == BORG_EV_SYNC_STATE && e->prev == ft[0] && e->state == ft[1];
}
static bool is_type(const LogE *e, const void *arg) { return !e->app && e->type == *(const uint32_t *)arg; }
static bool is_app(const LogE *e, const void *arg) { return e->app && e->kind == *(const uint8_t *)arg; }
static bool is_bulk_fin(const LogE *e, const void *arg) {
    (void)arg;
    return e->app && e->lane == BORG_LANE_BULK && (e->flags & BORG_FRAME_FLAG_FIN);
}
static bool is_block(const LogE *e, const void *arg) {
    return !e->app && e->type == BORG_EV_BLOCK_UPDATED && e->block_id == *(const uint64_t *)arg;
}
static size_t find_sync(const Ctx *x, size_t from, uint32_t a, uint32_t b) {
    uint32_t ft[2] = {a, b};
    return log_find(x, from, is_sync, ft);
}
static size_t count_type(const Ctx *x, size_t from, uint32_t type) {
    size_t n = 0;
    for (size_t i = from; i < x->nlog; i++) n += !x->log[i].app && x->log[i].type == type;
    return n;
}

/* Dials (start or network change) a fresh TCP+TLS link and drives the PQC handshake to ONLINE. */
static void go_online(Ctx *x, Net *net) {
    uint32_t st = borg_client_link_state(x->c);
    if (st == BORG_LINK_DISCONNECTED) OK(borg_client_start(x->c, x->now));
    if (st == BORG_LINK_BACKOFF) OK(borg_client_notify_network_change(x->c, x->now));
    CHECK(borg_client_link_state(x->c) == BORG_LINK_DIALING);
    size_t mark = x->nlog;
    client_drain(x);
    CHECK(count_type(x, mark, BORG_EV_DIAL) == 1);
    x->gen = borg_client_link_gen(x->c);
    link_open(net, x->l);
    srv_conn_reset(x->s);
    x->link_down = false;
    x->link_rc = 0;
    OK(borg_client_transport_connected(x->c, x->gen, x->now));
    CHECK(borg_client_link_state(x->c) == BORG_LINK_HANDSHAKING);
    pump(x);
    OK(x->link_rc);
    CHECK(borg_client_link_state(x->c) == BORG_LINK_ONLINE && x->s->stage == 2);
}

/* The client's SQLite cache must equal the server's borg_store render journal, block for block. */
static size_t check_state_matches(BorgClient *c, Srv *s, uint64_t *head_out) {
    static Blk all[MAX_BLOCKS];
    uint64_t head;
    size_t nb = srv_fold(s, 0, all, &head), live = 0;
    uint64_t ids[MAX_BLOCKS];
    size_t nids = 0;
    OK(borg_client_list_blocks(c, s->sid, ids, MAX_BLOCKS, &nids));
    for (size_t i = 0; i < nb; i++) {
        uint8_t buf[256];
        size_t n = 0;
        uint64_t seq = 0;
        int rc = borg_client_get_block(c, s->sid, all[i].id, buf, sizeof(buf), &n, &seq);
        if (all[i].del) {
            CHECK(rc == BORG_CLIENT_ERR_NOT_FOUND);
            continue;
        }
        live++;
        OK(rc);
        CHECK(n == all[i].len && !memcmp(buf, all[i].data, n));
    }
    CHECK(nids == live);
    uint32_t state;
    uint64_t last;
    OK(borg_client_sync_state(c, s->sid, &state, &last));
    CHECK(last == head);
    if (head_out) *head_out = head;
    return live;
}

/* Mid-transfer (>= 64 KiB of the 512 KiB bulk delivered) borgd emits a PING, a lane-0 app frame and a
 * focused RenderBlock delta. */
static void hook_server_preempt(Ctx *x) {
    if (x->bulk.len < 65536) return;
    x->hooked = true;
    uint8_t ping[8];
    put64(ping, 7777);
    srv_queue(x->s, 0, BORG_MSG_PING, 0, 0, ping, 8);
    srv_queue(x->s, 0, KIND_APP_CTL, 3, 0, (const uint8_t *)"ctl", 3);
    srv_block(x->s, 999, "focused: tool output streaming", true);
}

/* Same in the other direction, through borg_client's own lane scheduler. */
static void hook_client_preempt(Ctx *x) {
    if (x->s->bulk_rx.len < 65536) return;
    x->hooked = true;
    OK(borg_client_send(x->c, BORG_LANE_CONTROL, KIND_APP_CTL, 4, (const uint8_t *)"cancel", 6));
    OK(borg_client_send(x->c, BORG_LANE_FOCUSED, KIND_APP_FOCUS, 5, (const uint8_t *)"focus", 5));
}

static size_t srv_log_find(const Srv *s, uint8_t lane, uint8_t kind, uint8_t flags) {
    for (size_t i = 0; i < s->nlog; i++)
        if (s->log_lane[i] == lane && s->log_kind[i] == kind && (s->log_flags[i] & flags) == flags) return i;
    return SIZE_MAX;
}

static void count_store_kinds(Srv *s, size_t *commits, size_t *intents, size_t *outcomes) {
    static uint8_t buf[1 << 16];
    size_t len = 0;
    uint32_t count = 0;
    CHECK(borg_store_read_events(s->st, s->sess, 0, 1000, 0, buf, sizeof(buf), &len, &count) == BORG_OK);
    *commits = *intents = *outcomes = 0;
    for (size_t off = 0; off < len; off += 4 + get32(buf + off)) {
        uint32_t kind = get32(buf + off + 4 + 8);
        *commits += kind == BORG_EV_COMMAND_COMMIT;
        *intents += kind == BORG_EV_EFFECT_INTENT;
        *outcomes += kind == BORG_EV_EFFECT_OUTCOME;
    }
}

static void test_remote_v2_stack(void) {
    Keys k;
    keys_init(&k);
    Net net;
    net_init(&net);
    char srvdir[256], db[256];
    snprintf(srvdir, sizeof(srvdir), "%s/borgd", g_tmp);
    snprintf(db, sizeof(db), "%s/client-cache.db", g_tmp);
    CHECK(mkdir(srvdir, 0700) == 0);
    Srv s;
    srv_init(&s, &k, srvdir);

    BorgClientConfig cfg;
    memset(&cfg, 0, sizeof(cfg));
    cfg.db_path = db;
    cfg.identity_private = k.client_priv;
    cfg.identity_private_len = k.client_priv_len;
    cfg.server_identity_public = k.server_pub;
    cfg.server_identity_public_len = k.server_pub_len;
    cfg.root_public = k.root_pub;
    cfg.root_public_len = k.root_pub_len;
    cfg.server_cert_sig = k.server_sig;
    cfg.server_cert_sig_len = k.server_sig_len;
    cfg.psk = k.psk;
    cfg.jitter_seed = 7;
    cfg.suite = BORG_SUITE_STANDARD;

    Link link = {.cfd = -1, .sfd = -1};
    Ctx x = {.s = &s, .l = &link, .now = 1000};
    s.client_bulk = &x.bulk_n;
    OK(borg_client_new(&cfg, &x.c));

    /* 1. Offline: subscribe and enqueue Prompt (priority 5) then Steer (priority 1) durably. */
    uint8_t prompt_id[16], steer_id[16];
    OK(borg_client_subscribe(x.c, s.sid));
    OK(borg_client_enqueue_command(x.c, BORG_MSG_CMD_PROMPT, 5, s.sid, (const uint8_t *)"build the app", 13, x.now,
                                   prompt_id));
    OK(borg_client_enqueue_command(x.c, BORG_MSG_CMD_STEER, 1, s.sid, (const uint8_t *)"use C11", 7, x.now, steer_id));
    uint32_t outbox = 0;
    OK(borg_client_outbox_count(x.c, &outbox));
    CHECK(outbox == 2 && borg_client_link_state(x.c) == BORG_LINK_DISCONNECTED);

    /* 2. Real TCP + TLS 1.3 (X25519MLKEM768, ML-DSA-65 cert) + hybrid PQC 1-RTT -> ONLINE. The ACK of
     * the Prompt is lost with this link, so it must be redelivered later. */
    OK(borg_client_set_route(x.c, BORG_ROUTE_DIRECT_LAN, 1));
    s.withhold_ack_kind = BORG_MSG_CMD_PROMPT;
    go_online(&x, &net);
    uint64_t gen1 = x.gen;
    uint32_t tx_epoch, rx_epoch;
    OK(borg_client_epochs(x.c, &tx_epoch, &rx_epoch));

    CHECK(s.ncmds == 2 && !memcmp(s.cmd_order[0], steer_id, 16) && !memcmp(s.cmd_order[1], prompt_id, 16));
    CHECK(s.fresh == 2 && s.dups == 0 && s.subscribes == 1);
    CHECK(find_sync(&x, 0, BORG_SYNC_DETACHED, BORG_SYNC_SYNCING_SNAPSHOT) <
          find_sync(&x, 0, BORG_SYNC_SYNCING_SNAPSHOT, BORG_SYNC_LIVE));
    CHECK(find_sync(&x, 0, BORG_SYNC_SYNCING_SNAPSHOT, BORG_SYNC_LIVE) != SIZE_MAX);
    CHECK(count_type(&x, 0, BORG_EV_SNAPSHOT_APPLIED) == 1 && count_type(&x, 0, BORG_EV_COMMAND_ACKED) == 1);
    OK(borg_client_outbox_count(x.c, &outbox));
    CHECK(outbox == 1); /* Steer ACKed and evicted; Prompt still durable */

    /* Live RenderBlock deltas for the running turn. */
    size_t mark = x.nlog;
    srv_block(&s, 11, "user: build the app (edited)", true);
    srv_block(&s, 3, "assistant: streaming...", true);
    srv_block(&s, 3, "assistant: streaming... done", true);
    pump(&x);
    OK(x.link_rc);
    CHECK(count_type(&x, mark, BORG_EV_BLOCK_UPDATED) == 3);
    size_t nblocks = check_state_matches(x.c, &s, NULL);
    CHECK(nblocks == 5);

    /* 3. QoS borgd -> client: 512 KiB bulk on lane 3, preempted mid-flight by lane 0 and lane 1. */
    uint8_t *blob = malloc(BULK_LEN);
    CHECK(blob);
    for (size_t i = 0; i < BULK_LEN; i++) blob[i] = (uint8_t)(i * 131 + 17);
    for (size_t off = 0; off < BULK_LEN; off += BORG_FRAME_BULK_MAX_PAYLOAD)
        srv_queue(&s, BORG_LANE_BULK, KIND_APP_BULK, 9, off + BORG_FRAME_BULK_MAX_PAYLOAD >= BULK_LEN ? BORG_FRAME_FLAG_FIN : 0,
                  blob + off, BORG_FRAME_BULK_MAX_PAYLOAD);
    mark = x.nlog;
    x.hook = hook_server_preempt;
    pump(&x);
    OK(x.link_rc);
    CHECK(x.hooked && x.bulk_fins == 1 && x.bulk.len == BULK_LEN && !memcmp(x.bulk.d, blob, BULK_LEN));
    uint8_t ctl = KIND_APP_CTL;
    uint64_t focus_block = 999;
    size_t i_fin = log_find(&x, mark, is_bulk_fin, NULL), i_ctl = log_find(&x, mark, is_app, &ctl),
           i_focus = log_find(&x, mark, is_block, &focus_block);
    CHECK(i_fin != SIZE_MAX && i_ctl < i_fin && i_focus < i_fin);
    CHECK(x.log[i_ctl].bulk_at < BULK_LEN && x.log[i_focus].bulk_at < BULK_LEN);
    CHECK(s.pongs >= 1 && s.bulk_at_pong < BULK_LEN);
    printf("ok  QoS borgd->client over TLS: lane0 app @%zu KiB, lane1 delta @%zu KiB, PONG @%zu KiB, "
           "bulk FIN @512 KiB\n",
           x.log[i_ctl].bulk_at >> 10, x.log[i_focus].bulk_at >> 10, s.bulk_at_pong >> 10);

    /* 4. QoS client -> borgd through borg_client's strict-priority, credit-paced lanes. */
    x.hook = hook_client_preempt;
    x.hooked = false;
    s.nlog = 0;
    OK(borg_client_send(x.c, BORG_LANE_BULK, KIND_APP_BULK, 9, blob, BULK_LEN));
    pump(&x);
    OK(x.link_rc);
    CHECK(x.hooked && s.bulk_rx.len == BULK_LEN && !memcmp(s.bulk_rx.d, blob, BULK_LEN));
    size_t j_fin = srv_log_find(&s, BORG_LANE_BULK, KIND_APP_BULK, BORG_FRAME_FLAG_FIN),
           j_ctl = srv_log_find(&s, BORG_LANE_CONTROL, KIND_APP_CTL, 0),
           j_focus = srv_log_find(&s, BORG_LANE_FOCUSED, KIND_APP_FOCUS, 0);
    CHECK(j_fin != SIZE_MAX && j_ctl < j_fin && j_focus < j_fin);
    printf("ok  QoS client->borgd over TLS: lane0 frame #%zu, lane1 frame #%zu, bulk FIN frame #%zu\n", j_ctl,
           j_focus, j_fin);
    x.hook = NULL;
    free(blob);
    nblocks = check_state_matches(x.c, &s, NULL);

    /* 5. borgd drops the socket; it advances its store by 20 events while the client is away. */
    link_close_server(&link);
    pump(&x);
    CHECK(x.link_down && borg_client_link_state(x.c) == BORG_LINK_BACKOFF);
    uint32_t state;
    uint64_t last_before;
    OK(borg_client_sync_state(x.c, s.sid, &state, &last_before));
    CHECK(state == BORG_SYNC_DETACHED);
    for (int i = 0; i < 20; i++) {
        char text[64];
        snprintf(text, sizeof(text), "offline progress %d", i);
        if (i == 5)
            srv_block(&s, 12, NULL, false); /* delete */
        else
            srv_block(&s, 100 + (uint64_t)(i % 7), text, false);
    }

    /* 6. Reconnect on a new link_gen; borgd injects a sequence gap -> NEEDS_RESYNC -> catch-up -> LIVE. */
    s.stale_snapshot_once = true;
    x.now += 60000;
    mark = x.nlog;
    go_online(&x, &net);
    CHECK(x.gen > gen1);
    CHECK(borg_client_transport_recv(x.c, gen1, (const uint8_t *)"x", 1, x.now) == BORG_CLIENT_ERR_STALE_GEN);
    size_t a = find_sync(&x, mark, BORG_SYNC_DETACHED, BORG_SYNC_SYNCING_SNAPSHOT);
    size_t b = find_sync(&x, a, BORG_SYNC_SYNCING_SNAPSHOT, BORG_SYNC_LIVE);
    size_t c = find_sync(&x, b, BORG_SYNC_LIVE, BORG_SYNC_NEEDS_RESYNC);
    size_t d = find_sync(&x, c, BORG_SYNC_NEEDS_RESYNC, BORG_SYNC_SYNCING_SNAPSHOT);
    size_t e = find_sync(&x, d, BORG_SYNC_SYNCING_SNAPSHOT, BORG_SYNC_LIVE);
    CHECK(a != SIZE_MAX && b != SIZE_MAX && c != SIZE_MAX && d != SIZE_MAX && e != SIZE_MAX);
    CHECK(count_type(&x, mark, BORG_EV_DELTA_REJECTED) == 1 && s.snapshot_requests == 1 &&
          s.last_from == last_before);
    BorgClientStats stats;
    OK(borg_client_stats(x.c, &stats));
    CHECK(stats.resyncs == 1 && stats.snapshots_applied == 3);
    uint64_t head = 0;
    nblocks = check_state_matches(x.c, &s, &head);
    OK(borg_client_sync_state(x.c, s.sid, &state, NULL));
    CHECK(state == BORG_SYNC_LIVE && head == last_before + 20);

    /* The Prompt was redelivered from the durable outbox: borgd dedups it atomically, never re-executes. */
    CHECK(s.ncmds == 3 && !memcmp(s.cmd_order[2], prompt_id, 16) && s.fresh == 2 && s.dups == 1);
    OK(borg_client_outbox_count(x.c, &outbox));
    CHECK(outbox == 0);
    size_t i_ack = log_find(&x, mark, is_type, &(uint32_t){BORG_EV_COMMAND_ACKED});
    CHECK(i_ack != SIZE_MAX && !memcmp(x.log[i_ack].cmd, prompt_id, 16) && x.log[i_ack].status == 1);
    size_t commits, intents, outcomes;
    count_store_kinds(&s, &commits, &intents, &outcomes);
    CHECK(commits == 2 && intents == 2 && outcomes == 2);
    size_t inflight_len = 0;
    uint32_t inflight = 99;
    uint8_t ibuf[4096];
    OK(borg_store_recover_inflight(s.st, s.sess, ibuf, sizeof(ibuf), &inflight_len, &inflight));
    CHECK(inflight == 0);
    /* borgd's persisted folded snapshot is the state the client converged to. */
    static uint8_t snap[1 << 16];
    uint64_t snap_seq = 0;
    size_t snap_len = 0;
    OK(borg_store_get_snapshot(s.st, s.render, &snap_seq, snap, sizeof(snap), &snap_len));
    CHECK(snap_len >= 44 && !memcmp(snap, "BGSN", 4) && get64(snap + 32) == snap_seq && get32(snap + 40) >= 1);
    printf("ok  Remote v2 over TCP+TLS1.3(X25519MLKEM768, ML-DSA-65)+PQC 1-RTT: outbox priority flush, "
           "idempotent redelivery (commits=%zu), effect sandwich settled, gap -> NEEDS_RESYNC -> LIVE @seq %llu "
           "(gen %llu -> %llu, epochs %u/%u)\n",
           commits, (unsigned long long)head, (unsigned long long)gen1, (unsigned long long)x.gen, tx_epoch,
           rx_epoch);

    /* 7. Cold start: reopen the same SQLite cache offline; everything is served without a link. */
    OK(borg_client_stop(x.c, x.now));
    client_drain(&x);
    link_close_client(&link);
    link_close_server(&link);
    borg_client_free(x.c);
    x.c = NULL;
    BorgClient *cold;
    OK(borg_client_new(&cfg, &cold));
    CHECK(borg_client_link_state(cold) == BORG_LINK_DISCONNECTED);
    BorgSessionInfo info[4];
    size_t nsess = 0;
    OK(borg_client_list_sessions(cold, info, 4, &nsess));
    CHECK(nsess == 1 && !memcmp(info[0].session_id, s.sid, 16) && info[0].last_applied_seq == head &&
          info[0].block_count == nblocks && info[0].subscribed);
    CHECK(check_state_matches(cold, &s, NULL) == nblocks);
    OK(borg_client_outbox_count(cold, &outbox));
    CHECK(outbox == 0);
    borg_client_free(cold);
    printf("ok  cold start: %zu cached blocks @seq %llu reloaded offline from %s\n", nblocks,
           (unsigned long long)head, "client-cache.db");

    free(x.log);
    buf_free(&x.bulk);
    buf_free(&link.c2s);
    srv_free(&s);
    net_free(&net);
    keys_free(&k);
}

/* ------------------------------------------------ filesystem undo / redo */

static void read_file(const char *path, char *out, size_t cap, size_t *len) {
    FILE *f = fopen(path, "rb");
    CHECK(f);
    *len = fread(out, 1, cap, f);
    fclose(f);
}

static void write_file(const char *path, const char *data) {
    FILE *f = fopen(path, "wb");
    CHECK(f && fwrite(data, 1, strlen(data), f) == strlen(data));
    fclose(f);
}

static void test_fs_undo_redo(void) {
    char dir[256], path[512], db[512], search[512], blobs[512];
    snprintf(dir, sizeof(dir), "%s/undo", g_tmp);
    CHECK(mkdir(dir, 0700) == 0);
    snprintf(path, sizeof(path), "%s/main.c", dir);
    snprintf(db, sizeof(db), "%s/journal.db", dir);
    snprintf(search, sizeof(search), "%s/search.db", dir);
    snprintf(blobs, sizeof(blobs), "%s/blobs", dir);
    BorgStore *st;
    OK(borg_store_open(db, search, blobs, 2, &st));
    OK(borg_store_upsert_session(st, "s-undo", NULL, "/root", dir, "claude", "claude-opus-5-5", NULL));

    const char *orig = "int main(void) { return 0; }\n";
    const char *edited = "#include <stdio.h>\nint main(void) { puts(\"hi\"); return 0; }\n";
    write_file(path, orig);
    char pre[65], post[65], cur[65];
    uint8_t existed = 0;
    uint32_t mode = 0;
    OK(borg_store_snapshot_file(st, path, pre, &existed, &mode)); /* pre-edit CAS snapshot */
    CHECK(existed == 1 && strlen(pre) == 64);
    write_file(path, edited);                                     /* the tool's edit */
    OK(borg_store_snapshot_file(st, path, post, &existed, &mode));
    char manifest[700];
    snprintf(manifest, sizeof(manifest), "%s %s %s", path, pre, post);
    uint64_t ckpt = 0;
    BorgCommitResult r;
    OK(borg_store_save_undo_checkpoint(st, "s-undo", "turn-1", (const uint8_t *)manifest, strlen(manifest), &ckpt, &r));

    char buf[256];
    size_t n = 0;
    /* undo: CAS-checked restore of the original bytes */
    OK(borg_store_restore_file_checked(st, path, post, pre, 0, 0, cur));
    OK(borg_store_mark_undo_state(st, "s-undo", ckpt, 0, &r));
    read_file(path, buf, sizeof(buf), &n);
    CHECK(n == strlen(orig) && !memcmp(buf, orig, n));
    /* a concurrent external edit is never clobbered by redo */
    write_file(path, "external\n");
    CHECK(borg_store_restore_file_checked(st, path, pre, post, 0, 0, cur) == BORG_ERR_CONFLICT);
    read_file(path, buf, sizeof(buf), &n);
    CHECK(n == 9 && !memcmp(buf, "external\n", 9) && strcmp(cur, pre) != 0);
    write_file(path, orig);
    /* redo */
    OK(borg_store_restore_file_checked(st, path, pre, post, 0, 0, cur));
    OK(borg_store_mark_undo_state(st, "s-undo", ckpt, 1, &r));
    read_file(path, buf, sizeof(buf), &n);
    CHECK(n == strlen(edited) && !memcmp(buf, edited, n));
    uint8_t list[4096];
    size_t ll = 0;
    uint32_t count = 0;
    OK(borg_store_list_undo_checkpoints(st, "s-undo", list, sizeof(list), &ll, &count));
    CHECK(count == 1);
    borg_store_close(st);
    printf("ok  borg_store undo restores exact original bytes, redo reapplies the edit, CAS refuses to clobber\n");
}

/* ---------------------------------------- Python code-mode worker (borg_sys) */

static void py_send(BorgProc *p, const char *json) {
    size_t n = strlen(json);
    uint8_t h[4] = {(uint8_t)(n >> 24), (uint8_t)(n >> 16), (uint8_t)(n >> 8), (uint8_t)n};
    Buf b = {0};
    buf_add(&b, h, 4);
    buf_add(&b, json, n);
    for (size_t off = 0; off < b.len;) {
        ssize_t w = write((int)p->stdin_fd, b.d + off, b.len - off);
        if (w < 0) {
            CHECK(errno == EAGAIN);
            struct pollfd pf = {.fd = (int)p->stdin_fd, .events = POLLOUT};
            poll(&pf, 1, 1000);
            continue;
        }
        off += (size_t)w;
    }
    buf_free(&b);
}

/* Reads frames from the worker's control stream until one contains `needle` (live output frames
 * are skipped unless `output` is set).
 * Every byte on the stream must belong to a well-formed frame. */
static char *py_wait(BorgProc *p, Buf *rx, const char *needle, bool output, int timeout_ms) {
    uint64_t deadline = borg_mono_ms() + (uint64_t)timeout_ms;
    for (;;) {
        while (rx->len >= 4) {
            size_t n = (size_t)rx->d[0] << 24 | (size_t)rx->d[1] << 16 | (size_t)rx->d[2] << 8 | rx->d[3];
            CHECK(n < (1u << 24));
            if (rx->len < 4 + n) break;
            char *msg = malloc(n + 1);
            CHECK(msg);
            memcpy(msg, rx->d + 4, n);
            msg[n] = 0;
            buf_drop(rx, 4 + n);
            CHECK(msg[0] == '{' && msg[n - 1] == '}');
            if (strstr(msg, needle) && output == !!strstr(msg, "\"type\":\"output\"")) return msg;
            free(msg);
        }
        uint64_t now = borg_mono_ms();
        CHECK(now < deadline);
        struct pollfd pf = {.fd = (int)p->stdout_fd, .events = POLLIN};
        poll(&pf, 1, (int)(deadline - now));
        uint8_t tmp[65536];
        ssize_t r = read((int)p->stdout_fd, tmp, sizeof(tmp));
        if (r < 0) CHECK(errno == EAGAIN);
        CHECK(r != 0); /* EOF: the worker died */
        if (r > 0) buf_add(rx, tmp, (size_t)r);
    }
}

static int count_group_members(int64_t pgid) {
    DIR *d = opendir("/proc");
    CHECK(d);
    int n = 0;
    struct dirent *de;
    while ((de = readdir(d))) {
        if (de->d_name[0] < '0' || de->d_name[0] > '9') continue;
        char path[300], stat[1024];
        snprintf(path, sizeof(path), "/proc/%s/stat", de->d_name);
        FILE *f = fopen(path, "r");
        if (!f) continue;
        size_t len = fread(stat, 1, sizeof(stat) - 1, f);
        fclose(f);
        stat[len] = 0;
        char *rp = strrchr(stat, ')');
        char state;
        long ppid, pgrp;
        if (rp && sscanf(rp + 2, "%c %ld %ld", &state, &ppid, &pgrp) == 3 && pgrp == pgid) n++;
    }
    closedir(d);
    return n;
}

static void test_python_worker(void) {
    const char *worker = getenv("BORG_PY_WORKER");
    if (!worker) worker = BORG_PY_WORKER_DEFAULT;
    CHECK(access(worker, R_OK) == 0);
    const char *argv[] = {"python3", worker, NULL};
    BorgSpawnOpts o;
    memset(&o, 0, sizeof(o));
    o.path = "python3";
    o.argv = argv;
    o.cwd = g_tmp;
    o.flags = BORG_SPAWN_PDEATHSIG;
    o.stdin_mode = BORG_STDIO_PIPE;
    o.stdout_mode = BORG_STDIO_PIPE;
    o.stderr_mode = BORG_STDIO_INHERIT;
    BorgProc p;
    OK(borg_proc_spawn(&o, &p));
    CHECK(p.pgid == (int64_t)p.id.pid && borg_proc_verify_alive(&p.id) == 1);
    Buf rx = {0};
    char *m = py_wait(&p, &rx, "\"type\":\"hello\"", false, 15000);
    CHECK(strstr(m, "\"protocol\":1"));
    free(m);

    /* stdout isolation: print() is captured into the result; raw fd-1 writes never reach the frames. */
    py_send(&p, "{\"type\":\"eval\",\"id\":\"e1\",\"code\":\"import os\\nos.write(1, b'raw-fd1-bytes')\\n"
                "print('hello from cell')\\n2 + 2\"}");
    m = py_wait(&p, &rx, "\"id\":\"e1\"", false, 15000);
    CHECK(strstr(m, "\"ok\":true") && strstr(m, "\"value\":4") && strstr(m, "\"stdout\":\"hello from cell\\n\"") &&
          !strstr(m, "raw-fd1"));
    free(m);

    /* persistent namespace across calls */
    py_send(&p, "{\"type\":\"eval\",\"id\":\"e2\",\"code\":\"x = 41\"}");
    free(py_wait(&p, &rx, "\"id\":\"e2\"", false, 15000));
    py_send(&p, "{\"type\":\"eval\",\"id\":\"e3\",\"code\":\"x + 1\"}");
    m = py_wait(&p, &rx, "\"id\":\"e3\"", false, 15000);
    CHECK(strstr(m, "\"ok\":true") && strstr(m, "\"value\":42"));
    free(m);

    /* soft cancel: SIGINT to the worker's process group interrupts time.sleep(10), worker survives */
    py_send(&p, "{\"type\":\"eval\",\"id\":\"e4\",\"code\":\"import time\\nprint('sleeping', flush=True)\\n"
                "time.sleep(10)\"}");
    m = py_wait(&p, &rx, "sleeping", true, 15000); /* live output frame proves the cell is running */
    free(m);
    uint64_t t0 = borg_mono_ms();
    OK(borg_proc_signal_group(&p.id, p.pgid, SIGINT));
    m = py_wait(&p, &rx, "\"id\":\"e4\"", false, 5000);
    CHECK(strstr(m, "\"ok\":false") && strstr(m, "\"cancelled\":true"));
    free(m);
    uint64_t cancel_ms = borg_mono_ms() - t0;
    CHECK(cancel_ms < 5000 && borg_proc_verify_alive(&p.id) == 1);
    py_send(&p, "{\"type\":\"eval\",\"id\":\"e5\",\"code\":\"x\"}");
    m = py_wait(&p, &rx, "\"id\":\"e5\"", false, 15000);
    CHECK(strstr(m, "\"value\":41"));
    free(m);

    /* clean shutdown, reap, no orphans left in the worker's process group */
    py_send(&p, "{\"type\":\"shutdown\",\"id\":\"bye\"}");
    free(py_wait(&p, &rx, "\"id\":\"bye\"", false, 15000));
    BorgExitStatus es = {0};
    uint64_t deadline = borg_mono_ms() + 10000;
    while (borg_proc_try_wait(&p.id, &es) == 0 && es.state == BORG_PROC_RUNNING) {
        CHECK(borg_mono_ms() < deadline);
        struct timespec ts = {0, 10 * 1000 * 1000};
        nanosleep(&ts, NULL);
    }
    CHECK(es.state == BORG_PROC_EXITED && es.code == 0);
    CHECK(borg_proc_verify_alive(&p.id) == 0 && count_group_members(p.pgid) == 0);
    borg_fd_close(p.stdin_fd);
    borg_fd_close(p.stdout_fd);
    buf_free(&rx);
    printf("ok  python worker via borg_proc_spawn: 2+2=4, stdout isolated, namespace persists, SIGINT cancel in "
           "%llu ms without killing it, clean exit 0, no orphans\n",
           (unsigned long long)cancel_ms);
}

/* ---------------------------------------------------------------- main */

static int rm_entry(const char *path, const struct stat *sb, int flag, struct FTW *ftw) {
    (void)sb;
    (void)flag;
    (void)ftw;
    return remove(path);
}

int main(void) {
    signal(SIGPIPE, SIG_IGN);
    setvbuf(stdout, NULL, _IOLBF, 0);
    const char *base = getenv("TMPDIR");
    snprintf(g_tmp, sizeof(g_tmp), "%s/borg_e2e_XXXXXX", base && *base ? base : "/tmp");
    CHECK(mkdtemp(g_tmp));
    test_fs_undo_redo();
    test_python_worker();
    test_remote_v2_stack();
    CHECK(nftw(g_tmp, rm_entry, 16, FTW_DEPTH | FTW_PHYS) == 0);
    printf("all e2e native tests passed\n");
    return 0;
}
