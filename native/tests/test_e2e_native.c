/* test_e2e_native.c - cross-library end-to-end test of the Borg native stack.
 *
 * Everything runs for real in this process and its children: loopback TCP sockets wrapped in
 * borg_tls (TLS 1.3, X25519MLKEM768, ML-DSA-65 certificate), borg_crypto's hybrid PQC 1-RTT
 * handshake and AEAD frames carrying Borg Protocol v2 Cap'n Proto messages (proto/gen/c),
 * borg_client's link/sync engines and SQLite cache, and a minimal borgd peer persisting commands,
 * pi-durable effects and RenderBlocks in borg_store. Also covers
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
#include "borg_proto.h"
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
#define BULK_CHUNK 4000u /* BlobChunkCmd / BlobChunkEvt data $maxLen */
#define BULK_CHUNKS 131u
#define BULK_LEN (BULK_CHUNK * BULK_CHUNKS) /* ~512 KiB */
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
    uint8_t lane, kind;
} OutF;

typedef struct {
    OutF *v;
    size_t head, len, cap;
} FQ;

static void fq_push(FQ *q, uint8_t lane, uint8_t kind, const uint8_t *p, size_t n) {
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
}
static bool fq_empty(const FQ *q) { return q->head == q->len; }
static void fq_clear(FQ *q) {
    for (size_t i = q->head; i < q->len; i++) free(q->v[i].p);
    q->head = q->len = 0;
}

/* Finishes a heap builder for `kind` into a Buf. */
static void finish(BorgBuilder *b, uint8_t kind, Buf *out) {
    const uint8_t *p;
    size_t n;
    OK(borg_builder_finish(b, kind, &p, &n));
    out->len = 0;
    buf_add(out, p, n);
    borg_builder_free(b);
}

typedef struct {
    uint64_t id, seq;
    char text[160];
} Blk;

/* Markdown text of a standalone RenderBlock message; false unless it is a valid markdown block. */
static bool block_text(const uint8_t *p, size_t n, char *out, size_t cap) {
    BorgMsg m;
    if (borg_msg_init(&m, p, n) || borg_msg_validate(&m, &borg_render_block_desc)) return false;
    BorgRenderBlock rb = {borg_msg_root(&m)};
    if (borg_render_block_which(rb) != BORG_RENDER_BLOCK_MARKDOWN) return false;
    BorgText t = borg_markdown_text(borg_render_block_markdown(rb));
    if (t.len >= cap) return false;
    memcpy(out, t.ptr, t.len);
    out[t.len] = 0;
    return true;
}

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
    FQ q[4];
    uint64_t credit[4];
    bool subscribed;
    uint32_t snap_id;
    /* behaviour */
    uint32_t withhold_ack_kind; /* drop the CommandAck of the first command of this kind once */
    bool gap_once;              /* resume streaming skips one event -> client seq gap */
    /* observations */
    uint8_t log_lane[4096], log_kind[4096];
    size_t nlog;
    uint8_t cmd_order[16][16];
    size_t ncmds, fresh, dups, acks_sent;
    int hellos, subscribes;
    uint16_t hs_flags; /* flags of the last ClientHello */
    bool hello_resume, last_want;
    uint64_t last_from;
    Buf bulk_rx, approve_token;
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
        s->credit[i] = 0;
    }
    s->subscribed = false;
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
    OK(borg_store_upsert_session(s->st, s->sess, NULL, "/root", g_tmp, "claude", "claude-opus-5-6", NULL));
    OK(borg_store_upsert_session(s->st, s->render, s->sess, "/root", g_tmp, "claude", "claude-opus-5-6", NULL));
    srv_conn_reset(s);
}

static void srv_free(Srv *s) {
    srv_conn_reset(s);
    for (int i = 0; i < 4; i++) free(s->q[i].v);
    buf_free(&s->rx);
    buf_free(&s->wire);
    buf_free(&s->bulk_rx);
    buf_free(&s->approve_token);
    borg_store_close(s->st);
}

/* Queues a daemon -> client message on its kind's lane (compressed when that helps). */
static void srv_queue(Srv *s, uint8_t kind, const Buf *m) {
    const BorgMessageInfo *info = borg_message_info(kind);
    CHECK(info && info->direction == BORG_DIRECTION_DAEMON_TO_CLIENT);
    fq_push(&s->q[info->lane], info->lane, kind, m->d, m->len);
}

/* Strict-priority scheduler: seals frames only while the TLS backlog is small, so a newly queued
 * lane-0/1 frame overtakes the rest of a bulk transfer. Lanes 1..3 honour the client's credit. */
static void srv_sched(Srv *s) {
    static uint8_t w[65536 + BORG_FRAME_OVERHEAD], z[1 << 17];
    while (s->ch && s->wire.len < 16384) {
        FQ *q = NULL;
        for (int lane = 0; lane < 4 && !q; lane++)
            if (!fq_empty(&s->q[lane]) && (lane == 0 || s->credit[lane] >= s->q[lane].v[s->q[lane].head].n))
                q = &s->q[lane];
        if (!q) return;
        OutF f = q->v[q->head++];
        const uint8_t *p = f.p;
        size_t n = f.n, zl = 0;
        uint8_t flags = 0;
        if (f.lane != BORG_LANE_L3_BULK && n > 512 && borg_zstd_compress(p, n, 3, z, sizeof(z), &zl) == 0 && zl < n) {
            p = z;
            n = zl;
            flags = BORG_FRAME_FLAG_ZSTD;
        }
        if (f.lane) s->credit[f.lane] -= n < f.n ? n : f.n;
        size_t wl = 0;
        OK(borg_aead_seal(s->ch, f.lane, f.kind, 0, flags, p, n, w, sizeof(w), &wl));
        buf_add(&s->wire, w, wl);
        free(f.p);
    }
}

/* Folds the render journal after `after` into per-block state and returns head. */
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
            CHECK(block_text(p + 8, plen - 8, b->text, sizeof(b->text))); /* id LE64 | RenderBlock */
            *head = after = seq;
        }
        if (rc == BORG_OK) return n;
    }
}

static void srv_commit_msg(Srv *s, uint64_t id, uint64_t seq, const char *text, Buf *m) {
    BorgBuilder b;
    borg_builder_init(&b, NULL, 0);
    BorgRenderBlockCommitBuilder r = borg_render_block_commit_init_root(&b);
    borg_render_block_commit_set_session_id(r, s->sid, 16);
    borg_render_block_commit_set_block_id(r, id);
    borg_render_block_commit_set_seq(r, seq);
    borg_render_block_commit_set_turn_id(r, (uint64_t)s->turn);
    BorgMarkdownBuilder md = borg_render_block_init_markdown(borg_render_block_commit_init_block(r));
    borg_markdown_set_text(md, text, strlen(text));
    finish(&b, BORG_KIND_RENDER_BLOCK_COMMIT, m);
}

/* Durably appends a RenderBlock (id LE64 | canonical RenderBlock message) to the render journal and
 * streams it as a live RenderBlockCommit. */
static uint64_t srv_block(Srv *s, uint64_t id, const char *text, bool live) {
    BorgBuilder b;
    borg_builder_init(&b, NULL, 0);
    BorgRenderBlockBuilder rb = {borg_builder_root(&b, BORG_RENDER_BLOCK_DATA_WORDS, BORG_RENDER_BLOCK_POINTERS)};
    BorgMarkdownBuilder md = borg_render_block_init_markdown(rb);
    borg_markdown_set_text(md, text, strlen(text));
    /* A standalone RenderBlock is not a frame kind: write its segment table directly. */
    CHECK(!b.status && b.used > 8);
    const uint8_t *blk = b.buf;
    size_t blen = b.used;
    put32(b.buf, 0);
    put32(b.buf + 4, (uint32_t)((b.used - 8) / 8));
    Buf ev = {0};
    uint8_t idb[8];
    put64(idb, id);
    buf_add(&ev, idb, 8);
    buf_add(&ev, blk, blen);
    borg_builder_free(&b);
    BorgCommitResult r;
    OK(borg_store_append_event(s->st, s->render, KIND_BLOCK, NULL, ev.d, ev.len, 0, &r));
    buf_free(&ev);
    if (live && s->subscribed) {
        Buf m = {0};
        srv_commit_msg(s, id, r.seq, text, &m);
        srv_queue(s, BORG_KIND_RENDER_BLOCK_COMMIT, &m);
        buf_free(&m);
    }
    return r.seq;
}

/* SnapshotBegin / SnapshotChunk per block newer than `from` / SnapshotEnd on lane 1. */
static void srv_snapshot(Srv *s, uint64_t from) {
    static Blk blocks[MAX_BLOCKS];
    uint64_t head = from;
    size_t nb = srv_fold(s, from, blocks, &head);
    uint32_t id = ++s->snap_id;
    Buf m = {0};
    BorgBuilder b;
    borg_builder_init(&b, NULL, 0);
    BorgSnapshotBeginBuilder sb = borg_snapshot_begin_init_root(&b);
    borg_snapshot_begin_set_session_id(sb, s->sid, 16);
    borg_snapshot_begin_set_snapshot_id(sb, id);
    borg_snapshot_begin_set_block_count(sb, (uint32_t)nb);
    borg_snapshot_begin_set_base_seq(sb, from);
    finish(&b, BORG_KIND_SNAPSHOT_BEGIN, &m);
    srv_queue(s, BORG_KIND_SNAPSHOT_BEGIN, &m);
    for (size_t i = 0; i < nb; i++) {
        borg_builder_init(&b, NULL, 0);
        BorgSnapshotChunkBuilder ch = borg_snapshot_chunk_init_root(&b);
        borg_snapshot_chunk_set_session_id(ch, s->sid, 16);
        borg_snapshot_chunk_set_snapshot_id(ch, id);
        borg_snapshot_chunk_set_index(ch, (uint32_t)i);
        borg_snapshot_chunk_set_block_id(ch, blocks[i].id);
        borg_snapshot_chunk_set_seq(ch, blocks[i].seq);
        BorgMarkdownBuilder md = borg_render_block_init_markdown(borg_snapshot_chunk_init_block(ch));
        borg_markdown_set_text(md, blocks[i].text, strlen(blocks[i].text));
        finish(&b, BORG_KIND_SNAPSHOT_CHUNK, &m);
        srv_queue(s, BORG_KIND_SNAPSHOT_CHUNK, &m);
    }
    borg_builder_init(&b, NULL, 0);
    BorgSnapshotEndBuilder se = borg_snapshot_end_init_root(&b);
    borg_snapshot_end_set_session_id(se, s->sid, 16);
    borg_snapshot_end_set_snapshot_id(se, id);
    borg_snapshot_end_set_last_seq(se, head);
    finish(&b, BORG_KIND_SNAPSHOT_END, &m);
    srv_queue(s, BORG_KIND_SNAPSHOT_END, &m);
    /* borgd keeps the head of every full snapshot it served */
    if (!from && head) OK(borg_store_save_snapshot(s->st, s->render, head, m.d, m.len, NULL));
    buf_free(&m);
}

/* Resume without a snapshot: every journal event after `from`, in order, as commits. */
static void srv_resume(Srv *s, uint64_t from) {
    static uint8_t buf[1 << 18];
    size_t len = 0;
    uint32_t count = 0;
    int32_t rc = borg_store_read_events(s->st, s->render, from, 1000, 0, buf, sizeof(buf), &len, &count);
    CHECK(rc == BORG_OK);
    for (size_t off = 0; off < len;) {
        const uint8_t *r = buf + off + 4;
        off += 4 + get32(buf + off);
        const uint8_t *t = r + 20;
        uint32_t tl = get32(t);
        const uint8_t *pl = t + 4 + (tl == 0xFFFFFFFFu ? 0 : tl);
        char text[160];
        CHECK(block_text(pl + 4 + 8, get32(pl) - 8, text, sizeof(text)));
        if (s->gap_once) { /* this event is "lost" on the way */
            s->gap_once = false;
            continue;
        }
        Buf m = {0};
        srv_commit_msg(s, get64(pl + 4), get64(r), text, &m);
        srv_queue(s, BORG_KIND_RENDER_BLOCK_COMMIT, &m);
        buf_free(&m);
    }
}

static void srv_ack(Srv *s, const uint8_t *id, bool dup) {
    BorgBuilder b;
    borg_builder_init(&b, NULL, 0);
    BorgCommandAckBuilder a = borg_command_ack_init_root(&b);
    borg_command_ack_set_client_cmd_id(a, id, 16);
    borg_command_ack_set_status(a, dup ? BORG_ACK_STATUS_DUPLICATE : BORG_ACK_STATUS_ACCEPTED);
    Buf m = {0};
    finish(&b, BORG_KIND_COMMAND_ACK, &m);
    srv_queue(s, BORG_KIND_COMMAND_ACK, &m);
    buf_free(&m);
    s->acks_sent++;
}

/* SendPrompt / SteerTurn: atomic idempotent commit, then the pi-durable effect sandwich around
 * the turn, whose RenderBlocks stream live. */
static void srv_turn_command(Srv *s, uint8_t kind, const uint8_t *msg, size_t n, const uint8_t *id, BorgText text) {
    CHECK(s->ncmds < 16);
    memcpy(s->cmd_order[s->ncmds++], id, 16);
    char key[33], eff[40], turn[24], body[96];
    hex(id, 16, key);
    snprintf(eff, sizeof(eff), "eff-%s", key);
    size_t bl = text.len < sizeof(body) - 1 ? text.len : sizeof(body) - 1;
    memcpy(body, text.ptr, bl);
    body[bl] = 0;
    BorgCommitResult r;
    uint8_t reply[16];
    size_t reply_len = 0;
    OK(borg_store_commit_command(s->st, key, s->sess, BORG_EV_COMMAND_COMMIT, NULL, msg, n, 0,
                                 (const uint8_t *)"accepted", 8, &r, reply, sizeof(reply), &reply_len));
    CHECK(reply_len == 8 && !memcmp(reply, "accepted", 8));
    if (r.duplicate) {
        /* Redelivery from the client's durable outbox: the effect is never executed twice. */
        s->dups++;
        BorgCommitResult again;
        snprintf(turn, sizeof(turn), "turn-%d", s->turn);
        OK(borg_store_effect_intent(s->st, eff, s->sess, turn, "agent_turn", "external_effect", (const uint8_t *)body,
                                    bl, NULL, 0, &again));
        CHECK(again.duplicate == 1);
    } else {
        s->fresh++;
        snprintf(turn, sizeof(turn), "turn-%d", ++s->turn);
        BorgCommitResult ri, rx, rs;
        OK(borg_store_effect_intent(s->st, eff, s->sess, turn, "agent_turn", "external_effect", (const uint8_t *)body,
                                    bl, NULL, 0, &ri));
        CHECK(!ri.duplicate);
        OK(borg_store_effect_executing(s->st, eff, 0, 0, NULL, &rx));
        char line[128];
        snprintf(line, sizeof(line), "%s: %s", kind == BORG_KIND_SEND_PROMPT ? "user" : "steer", body);
        srv_block(s, (uint64_t)s->turn * 10 + 1, line, true);
        snprintf(line, sizeof(line), "assistant: done %s", body);
        srv_block(s, (uint64_t)s->turn * 10 + 2, line, true);
        OK(borg_store_effect_settle(s->st, eff, "settled", NULL, 0, (const uint8_t *)"ok", 2, &rs));
    }
    if (s->withhold_ack_kind == kind) {
        s->withhold_ack_kind = 0; /* the ACK is "lost" with the link */
        return;
    }
    srv_ack(s, id, r.duplicate);
}

static void srv_welcome(Srv *s) {
    BorgBuilder b;
    borg_builder_init(&b, NULL, 0);
    BorgWelcomeBuilder w = borg_welcome_init_root(&b);
    uint8_t host[16] = {0xb0, 0x26};
    borg_welcome_set_server_version(w, "borgd-e2e/2", 11);
    borg_welcome_set_host_id(w, host, 16);
    borg_welcome_set_daemon_epoch(w, 1);
    borg_welcome_set_heartbeat_ms(w, 15000);
    borg_welcome_set_initial_credit_bytes(w, 262144);
    borg_welcome_set_resume_token(w, (const uint8_t *)"e2e-resume", 10);
    Buf m = {0};
    finish(&b, BORG_KIND_WELCOME, &m);
    srv_queue(s, BORG_KIND_WELCOME, &m);
    buf_free(&m);
    for (int i = 1; i < 4; i++) s->credit[i] = 262144;
}

static void srv_summary(Srv *s) {
    BorgBuilder b;
    borg_builder_init(&b, NULL, 0);
    BorgSessionSummaryBuilder r = borg_session_summary_init_root(&b);
    borg_session_summary_set_session_id(r, s->sid, 16);
    borg_session_summary_set_title(r, "build the app", 13);
    borg_session_summary_set_state(r, BORG_TURN_STATE_RUNNING);
    borg_session_summary_set_updated_at_ms(r, 1700000000000ull);
    borg_session_summary_set_cwd(r, g_tmp, strlen(g_tmp));
    Buf m = {0};
    finish(&b, BORG_KIND_SESSION_SUMMARY, &m);
    srv_queue(s, BORG_KIND_SESSION_SUMMARY, &m);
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
    CHECK(s->nlog < sizeof(s->log_lane));
    s->log_lane[s->nlog] = h->lane;
    s->log_kind[s->nlog++] = h->kind;
    /* Every client frame is a schema-valid Cap'n Proto v2 message on its kind's lane. */
    BorgMsg m;
    OK(borg_decode_frame(&m, h->kind, h->lane, p, n));
    CHECK(borg_message_info(h->kind)->direction == BORG_DIRECTION_CLIENT_TO_DAEMON);
    BorgStruct root = borg_msg_root(&m);
    switch (h->kind) {
    case BORG_KIND_HELLO: {
        BorgHello r = {root};
        CHECK(borg_hello_proto_min(r) == 2 && borg_hello_proto_max(r) == 2 && borg_hello_platform(r) == BORG_PLATFORM_TUI);
        s->hellos++;
        s->hello_resume = borg_hello_has_resume_token(r);
        srv_welcome(s);
        break;
    }
    case BORG_KIND_PING: {
        BorgPing r = {root};
        BorgBuilder b;
        borg_builder_init(&b, NULL, 0);
        BorgPongBuilder pb = borg_pong_init_root(&b);
        borg_pong_set_nonce(pb, borg_ping_nonce(r));
        borg_pong_set_echo_sent_at_ms(pb, borg_ping_sent_at_ms(r));
        Buf out = {0};
        finish(&b, BORG_KIND_PONG, &out);
        srv_queue(s, BORG_KIND_PONG, &out);
        buf_free(&out);
        break;
    }
    case BORG_KIND_GRANT_CREDIT: {
        BorgGrantCredit r = {root};
        uint16_t lane = borg_grant_credit_lane(r);
        CHECK(lane >= 1 && lane <= 3);
        s->credit[lane] += borg_grant_credit_credit_bytes(r);
        break;
    }
    case BORG_KIND_SUBSCRIBE_SESSION: {
        BorgSubscribeSession r = {root};
        CHECK(!memcmp(borg_subscribe_session_session_id(r).ptr, s->sid, 16));
        s->subscribes++;
        s->subscribed = true;
        s->last_want = borg_subscribe_session_want_snapshot(r);
        s->last_from = borg_subscribe_session_has_from_seq(r) ? borg_subscribe_session_from_seq(r) : 0;
        if (s->last_want)
            srv_snapshot(s, s->last_from);
        else
            srv_resume(s, s->last_from);
        srv_summary(s);
        break;
    }
    case BORG_KIND_SEND_PROMPT: {
        BorgSendPrompt r = {root};
        srv_turn_command(s, h->kind, p, n, borg_send_prompt_client_cmd_id(r).ptr, borg_send_prompt_text(r));
        break;
    }
    case BORG_KIND_STEER_TURN: {
        BorgSteerTurn r = {root};
        srv_turn_command(s, h->kind, p, n, borg_steer_turn_client_cmd_id(r).ptr, borg_steer_turn_text(r));
        break;
    }
    case BORG_KIND_APPROVE_ACTION: {
        BorgApproveAction r = {root};
        s->approve_token.len = 0;
        BorgData t = borg_approve_action_confirmation_token(r);
        buf_add(&s->approve_token, t.ptr, t.len);
        srv_ack(s, borg_approve_action_client_cmd_id(r).ptr, false);
        break;
    }
    case BORG_KIND_CANCEL_TURN: srv_ack(s, borg_cancel_turn_client_cmd_id((BorgCancelTurn){root}).ptr, false); break;
    case BORG_KIND_BLOB_CHUNK_CMD: {
        BorgBlobChunkCmd r = {root};
        BorgData d = borg_blob_chunk_cmd_data(r);
        if (borg_blob_chunk_cmd_offset(r) == s->bulk_rx.len) buf_add(&s->bulk_rx, d.ptr, d.len); /* dedup replays */
        srv_ack(s, borg_blob_chunk_cmd_client_cmd_id(r).ptr, false);
        break;
    }
    case BORG_KIND_SEARCH_SESSIONS: break;
    default: CHECK(!"unexpected client message");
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
                OK(borg_handshake_peek_client_hello_flags(s->rx.d + 2, n, &suite, &s->hs_flags, dev));
                OK(borg_identity_device_id(s->k->client_pubid, want));
                CHECK(suite == BORG_SUITE_STANDARD && !memcmp(dev, want, 16));
                static uint8_t sh[BORG_HANDSHAKE_MAX_PAIRING_MSG_LEN + 2];
                size_t shl = 0;
                if (s->hs_flags == BORG_HS_FLAG_PAIRING) {
                    /* First contact: PSK-check the scanner before any KEM or signing work, then prove
                     * the host identity with the root certificate. */
                    uint8_t idp[BORG_IDENTITY_PUBLIC_MAX_LEN];
                    size_t il = 0;
                    OK(borg_handshake_verify_pairing_hello(s->rx.d + 2, n, s->k->psk, idp, sizeof(idp), &il));
                    CHECK(il == s->k->client_pub_len && !memcmp(idp, s->k->client_pub, il));
                    OK(borg_handshake_new_server_pairing(s->k->server, s->k->root_pub, s->k->root_pub_len,
                                                         s->k->server_sig, s->k->server_sig_len, s->k->psk, &s->hs));
                } else {
                    OK(borg_handshake_new_server(s->k->server, s->k->client_pubid, s->k->psk, &s->hs));
                }
                OK(borg_handshake_server_respond(s->hs, s->rx.d + 2, n, sh + 2, sizeof(sh) - 2, &shl));
                sh[0] = (uint8_t)shl;
                sh[1] = (uint8_t)(shl >> 8);
                buf_add(&s->wire, sh, shl + 2);
                s->stage = 1;
            } else {
                OK(borg_handshake_server_finish(s->hs, s->rx.d + 2, n, &s->ch));
                if (s->hs_flags == BORG_HS_FLAG_PAIRING) {
                    uint8_t idp[BORG_IDENTITY_PUBLIC_MAX_LEN];
                    size_t il = 0;
                    OK(borg_handshake_export_paired_client(s->hs, idp, sizeof(idp), &il));
                    CHECK(il == s->k->client_pub_len && !memcmp(idp, s->k->client_pub, il));
                }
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
    uint32_t type, state, prev, kind;
    uint64_t seq, block_id;
    int32_t status;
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
    Buf bulk;      /* BlobChunkEvt bytes received by the client */
    Buf approval;  /* last ApprovalRequested message */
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

/* Polls engine events; payload-bearing events are read zero-copy from their Cap'n Proto message. */
static void client_drain(Ctx *x) {
    BorgClientEvent ev;
    while (borg_client_poll_event(x->c, &ev) == BORG_CLIENT_OK) {
        LogE e = {.type = ev.type, .state = ev.state, .prev = ev.prev_state, .kind = ev.kind, .seq = ev.seq,
                  .block_id = ev.block_id, .status = ev.status};
        memcpy(e.cmd, ev.cmd_id, 16);
        if (ev.type == BORG_EV_BLOB_CHUNK) {
            BorgMsg m;
            OK(borg_decode_frame(&m, BORG_KIND_BLOB_CHUNK_EVT, BORG_LANE_L3_BULK, ev.capnp, ev.capnp_len));
            BorgBlobChunkEvt r = borg_blob_chunk_evt_root(&m);
            CHECK(borg_blob_chunk_evt_offset(r) == x->bulk.len);
            BorgData d = borg_blob_chunk_evt_data(r);
            buf_add(&x->bulk, d.ptr, d.len);
        }
        if (ev.type == BORG_EV_APPROVAL_REQUESTED) {
            x->approval.len = 0;
            buf_add(&x->approval, ev.capnp, ev.capnp_len);
        }
        ctx_log(x, &e);
        if (ev.type == BORG_EV_CLOSE_TRANSPORT && x->l->cfd >= 0) link_close_client(x->l);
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

static size_t log_find(const Ctx *x, size_t from, uint32_t type, uint32_t kind) {
    for (size_t i = from; i < x->nlog; i++)
        if (x->log[i].type == type && (!kind || x->log[i].kind == kind)) return i;
    return SIZE_MAX;
}
static size_t log_last(const Ctx *x, size_t from, uint32_t type) {
    size_t last = SIZE_MAX;
    for (size_t i = from; i < x->nlog; i++)
        if (x->log[i].type == type) last = i;
    return last;
}
static size_t find_sync(const Ctx *x, size_t from, uint32_t a, uint32_t b) {
    for (size_t i = from; i < x->nlog; i++)
        if (x->log[i].type == BORG_EV_SYNC_STATE && x->log[i].prev == a && x->log[i].state == b) return i;
    return SIZE_MAX;
}
static size_t count_type(const Ctx *x, size_t from, uint32_t type) {
    size_t n = 0;
    for (size_t i = from; i < x->nlog; i++) n += x->log[i].type == type;
    return n;
}

/* Dials (start or network change) a fresh TCP+TLS link and drives the PQC handshake + Hello/Welcome. */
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
    CHECK(borg_client_link_state(x->c) == BORG_LINK_ONLINE && x->s->stage == 2 && borg_client_ready(x->c));
    CHECK(count_type(x, mark, BORG_EV_WELCOME) == 1);
}

/* The client's SQLite cache must equal the server's borg_store render journal, block for block. */
static size_t check_state_matches(BorgClient *c, Srv *s, uint64_t *head_out) {
    static Blk all[MAX_BLOCKS];
    uint64_t head, last = 0;
    size_t nb = srv_fold(s, 0, all, &head), n = 0;
    const BorgCachedBlock *v;
    OK(borg_client_cached_blocks(c, s->sid, &v, &n, &last));
    CHECK(n == nb && last == head);
    for (size_t i = 0; i < nb; i++) {
        bool found = false;
        for (size_t j = 0; j < n && !found; j++) {
            if (v[j].block_id != all[i].id) continue;
            char text[160];
            CHECK(block_text(v[j].block, v[j].block_len, text, sizeof(text)) && !strcmp(text, all[i].text));
            CHECK(v[j].seq == all[i].seq);
            found = true;
        }
        CHECK(found);
    }
    if (head_out) *head_out = head;
    return n;
}

/* Mid-transfer (>= 64 KiB of the bulk delivered) borgd raises an approval (L0) and streams a focused
 * RenderBlock (L1). */
static void hook_server_preempt(Ctx *x) {
    if (x->bulk.len < 65536) return;
    x->hooked = true;
    uint8_t approval[16] = {0xa1}, token[32];
    OK(borg_random_bytes(token, sizeof(token)));
    BorgBuilder b;
    borg_builder_init(&b, NULL, 0);
    BorgApprovalRequestedBuilder r = borg_approval_requested_init_root(&b);
    borg_approval_requested_set_session_id(r, x->s->sid, 16);
    borg_approval_requested_set_approval_id(r, approval, 16);
    borg_approval_requested_set_turn_id(r, (uint64_t)x->s->turn);
    borg_approval_requested_set_title(r, "run make", 8);
    borg_approval_requested_set_detail(r, "make -j8 in the workspace", 25);
    borg_approval_requested_set_risk(r, BORG_RISK_LEVEL_MEDIUM);
    borg_approval_requested_set_confirmation_token(r, token, sizeof(token));
    borg_approval_requested_set_expires_at_ms(r, x->now + 60000);
    Buf m = {0};
    finish(&b, BORG_KIND_APPROVAL_REQUESTED, &m);
    srv_queue(x->s, BORG_KIND_APPROVAL_REQUESTED, &m);
    buf_free(&m);
    srv_block(x->s, 999, "focused: tool output streaming", true);
}

/* Same in the other direction, through borg_client's own lane scheduler. */
static void hook_client_preempt(Ctx *x) {
    if (x->s->bulk_rx.len < 65536) return;
    x->hooked = true;
    uint8_t req[16] = {0x5e};
    OK(borg_client_cancel_turn(x->c, x->s->sid, 0, 0, x->now, NULL));
    OK(borg_client_search_sessions(x->c, req, "grail", 5, x->now));
}

static size_t srv_log_find(const Srv *s, uint8_t kind, bool last) {
    size_t at = SIZE_MAX;
    for (size_t i = 0; i < s->nlog; i++)
        if (s->log_kind[i] == kind) {
            at = i;
            if (!last) break;
        }
    return at;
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
    cfg.platform = BORG_PLATFORM_TUI;
    cfg.client_version = "grail-tui/2";

    Link link = {.cfd = -1, .sfd = -1};
    Ctx x = {.s = &s, .l = &link, .now = 1000};
    OK(borg_client_new(&cfg, &x.c));

    /* 1. Offline: subscribe, then SendPrompt and SteerTurn land durably in the outbox. */
    uint8_t prompt_id[16], steer_id[16];
    OK(borg_client_subscribe(x.c, s.sid, 1, 0, x.now));
    OK(borg_client_send_prompt(x.c, s.sid, "build the app", NULL, 0, x.now, prompt_id));
    OK(borg_client_steer_turn(x.c, s.sid, 0, "use C11", x.now, steer_id));
    uint32_t outbox = 0;
    OK(borg_client_outbox_count(x.c, &outbox));
    CHECK(outbox == 2 && borg_client_link_state(x.c) == BORG_LINK_DISCONNECTED);

    /* 2. Real TCP + TLS 1.3 (X25519MLKEM768, ML-DSA-65 cert) + hybrid PQC 1-RTT -> ONLINE -> Hello ->
     * Welcome. Lane 0 (SteerTurn, SubscribeSession) overtakes lane 1 (SendPrompt). The prompt's
     * CommandAck is lost with this link, so it must be redelivered later. */
    OK(borg_client_set_route(x.c, BORG_ROUTE_DIRECT_LAN, 1));
    s.withhold_ack_kind = BORG_KIND_SEND_PROMPT;
    go_online(&x, &net);
    uint64_t gen1 = x.gen;
    uint32_t tx_epoch, rx_epoch;
    OK(borg_client_epochs(x.c, &tx_epoch, &rx_epoch));
    CHECK(s.hellos == 1 && !s.hello_resume && s.log_kind[0] == BORG_KIND_HELLO);
    CHECK(s.ncmds == 2 && !memcmp(s.cmd_order[0], steer_id, 16) && !memcmp(s.cmd_order[1], prompt_id, 16));
    CHECK(s.fresh == 2 && s.dups == 0 && s.subscribes == 1 && s.last_want);
    CHECK(find_sync(&x, 0, BORG_SYNC_DETACHED, BORG_SYNC_SNAPSHOT_SYNC) <
          find_sync(&x, 0, BORG_SYNC_SNAPSHOT_SYNC, BORG_SYNC_LIVE));
    CHECK(find_sync(&x, 0, BORG_SYNC_SNAPSHOT_SYNC, BORG_SYNC_LIVE) != SIZE_MAX);
    CHECK(count_type(&x, 0, BORG_EV_SNAPSHOT_APPLIED) == 1 && count_type(&x, 0, BORG_EV_COMMAND_ACK) == 1);
    CHECK(count_type(&x, 0, BORG_EV_RENDER_BLOCK_COMMIT) == 2 && count_type(&x, 0, BORG_EV_SESSION_SUMMARY) == 1);
    OK(borg_client_outbox_count(x.c, &outbox));
    CHECK(outbox == 1); /* SteerTurn acked and retired; SendPrompt still durable */

    /* Live RenderBlockCommits for the running turn. */
    size_t mark = x.nlog;
    srv_block(&s, 11, "user: build the app (edited)", true);
    srv_block(&s, 3, "assistant: streaming...", true);
    srv_block(&s, 3, "assistant: streaming... done", true);
    pump(&x);
    OK(x.link_rc);
    CHECK(count_type(&x, mark, BORG_EV_RENDER_BLOCK_COMMIT) == 3);
    size_t nblocks = check_state_matches(x.c, &s, NULL);
    CHECK(nblocks == 5);

    /* 3. QoS borgd -> client: ~512 KiB of BlobChunkEvt on lane 3, preempted mid-flight by an L0
     * ApprovalRequested and an L1 RenderBlockCommit; the approval is answered with the echoed token. */
    uint8_t *blob = malloc(BULK_LEN), tid[16] = {0x7b};
    CHECK(blob);
    for (size_t i = 0; i < BULK_LEN; i++) blob[i] = (uint8_t)(i * 131 + 17);
    Buf m = {0};
    for (uint32_t i = 0; i < BULK_CHUNKS; i++) {
        BorgBuilder b;
        borg_builder_init(&b, NULL, 0);
        BorgBlobChunkEvtBuilder be = borg_blob_chunk_evt_init_root(&b);
        borg_blob_chunk_evt_set_transfer_id(be, tid, 16);
        borg_blob_chunk_evt_set_offset(be, (uint64_t)i * BULK_CHUNK);
        borg_blob_chunk_evt_set_total_len(be, BULK_LEN);
        borg_blob_chunk_evt_set_data(be, blob + (size_t)i * BULK_CHUNK, BULK_CHUNK);
        finish(&b, BORG_KIND_BLOB_CHUNK_EVT, &m);
        srv_queue(&s, BORG_KIND_BLOB_CHUNK_EVT, &m);
    }
    mark = x.nlog;
    x.hook = hook_server_preempt;
    pump(&x);
    OK(x.link_rc);
    CHECK(x.hooked && x.bulk.len == BULK_LEN && !memcmp(x.bulk.d, blob, BULK_LEN));
    size_t i_last = log_last(&x, mark, BORG_EV_BLOB_CHUNK), i_appr = log_find(&x, mark, BORG_EV_APPROVAL_REQUESTED, 0),
           i_focus = log_find(&x, mark, BORG_EV_RENDER_BLOCK_COMMIT, 0);
    CHECK(i_last != SIZE_MAX && i_appr < i_last && i_focus < i_last && x.log[i_focus].block_id == 999);
    CHECK(x.log[i_appr].bulk_at < BULK_LEN && x.log[i_focus].bulk_at < BULK_LEN);
    BorgMsg am;
    OK(borg_decode_frame(&am, BORG_KIND_APPROVAL_REQUESTED, BORG_LANE_L0_CONTROL, x.approval.d, x.approval.len));
    BorgApprovalRequested ar = borg_approval_requested_root(&am);
    BorgData token = borg_approval_requested_confirmation_token(ar);
    OK(borg_client_approve_action(x.c, s.sid, borg_approval_requested_approval_id(ar).ptr,
                                  BORG_APPROVAL_DECISION_APPROVE_ONCE, token.ptr, token.len, NULL, x.now, NULL));
    pump(&x);
    OK(x.link_rc);
    CHECK(s.approve_token.len == token.len && !memcmp(s.approve_token.d, token.ptr, token.len));
    printf("ok  QoS borgd->client over TLS: L0 ApprovalRequested @%zu KiB, L1 RenderBlockCommit @%zu KiB, bulk end "
           "@%u KiB; ApproveAction echoed the confirmationToken\n",
           x.log[i_appr].bulk_at >> 10, x.log[i_focus].bulk_at >> 10, BULK_LEN >> 10);

    /* 4. QoS client -> borgd: durable BlobChunkCmd upload on lane 3, overtaken by L0 CancelTurn and L1
     * SearchSessions issued mid-transfer. */
    x.hook = hook_client_preempt;
    x.hooked = false;
    s.nlog = 0;
    for (uint32_t i = 0; i < BULK_CHUNKS; i++) {
        uint8_t id[16];
        OK(borg_client_generate_uuidv7(id, x.now));
        BorgBuilder b;
        borg_builder_init(&b, NULL, 0);
        BorgBlobChunkCmdBuilder bc = borg_blob_chunk_cmd_init_root(&b);
        borg_blob_chunk_cmd_set_client_cmd_id(bc, id, 16);
        borg_blob_chunk_cmd_set_transfer_id(bc, tid, 16);
        borg_blob_chunk_cmd_set_offset(bc, (uint64_t)i * BULK_CHUNK);
        borg_blob_chunk_cmd_set_data(bc, blob + (size_t)i * BULK_CHUNK, BULK_CHUNK);
        finish(&b, BORG_KIND_BLOB_CHUNK_CMD, &m);
        OK(borg_client_enqueue_command(x.c, BORG_KIND_BLOB_CHUNK_CMD, id, m.d, m.len, x.now));
    }
    pump(&x);
    OK(x.link_rc);
    CHECK(x.hooked && s.bulk_rx.len == BULK_LEN && !memcmp(s.bulk_rx.d, blob, BULK_LEN));
    size_t j_last = srv_log_find(&s, BORG_KIND_BLOB_CHUNK_CMD, true), j_cancel = srv_log_find(&s, BORG_KIND_CANCEL_TURN, false),
           j_search = srv_log_find(&s, BORG_KIND_SEARCH_SESSIONS, false);
    CHECK(j_last != SIZE_MAX && j_cancel < j_last && j_search < j_last);
    CHECK(s.log_lane[j_cancel] == BORG_LANE_L0_CONTROL && s.log_lane[j_search] == BORG_LANE_L1_FOCUSED);
    OK(borg_client_outbox_count(x.c, &outbox));
    CHECK(outbox == 1); /* every chunk + the cancel retired; the prompt still waits for its ack */
    printf("ok  QoS client->borgd over TLS: L0 CancelTurn frame #%zu, L1 SearchSessions frame #%zu, last bulk frame "
           "#%zu\n",
           j_cancel, j_search, j_last);
    x.hook = NULL;
    free(blob);
    buf_free(&m);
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
        srv_block(&s, 100 + (uint64_t)(i % 7), text, false);
    }

    /* 6. Reconnect on a new link_gen with the resume token; the session resumes LIVE from its cached
     * seq, borgd loses one replayed event -> seq gap -> NEEDS_RESYNC -> incremental snapshot -> LIVE. */
    s.gap_once = true;
    x.now += 60000;
    mark = x.nlog;
    go_online(&x, &net);
    CHECK(x.gen > gen1 && s.hello_resume);
    CHECK(borg_client_transport_recv(x.c, gen1, (const uint8_t *)"x", 1, x.now) == BORG_CLIENT_ERR_STALE_GEN);
    size_t a = find_sync(&x, mark, BORG_SYNC_DETACHED, BORG_SYNC_LIVE);
    size_t b = find_sync(&x, a, BORG_SYNC_LIVE, BORG_SYNC_NEEDS_RESYNC);
    size_t c = find_sync(&x, b, BORG_SYNC_NEEDS_RESYNC, BORG_SYNC_SNAPSHOT_SYNC);
    size_t d = find_sync(&x, c, BORG_SYNC_SNAPSHOT_SYNC, BORG_SYNC_LIVE);
    CHECK(a != SIZE_MAX && b != SIZE_MAX && c != SIZE_MAX && d != SIZE_MAX);
    size_t i_resync = log_find(&x, mark, BORG_EV_RESYNC_REQUIRED, 0);
    CHECK(i_resync != SIZE_MAX && x.log[i_resync].status == BORG_RESYNC_REASON_SEQ_GAP);
    CHECK(s.subscribes == 3 && s.last_want && s.last_from == last_before);
    BorgClientStats stats;
    OK(borg_client_stats(x.c, &stats));
    CHECK(stats.resyncs == 1 && stats.snapshots_applied == 2);
    uint64_t head = 0;
    nblocks = check_state_matches(x.c, &s, &head);
    OK(borg_client_sync_state(x.c, s.sid, &state, NULL));
    CHECK(state == BORG_SYNC_LIVE && head == last_before + 20);

    /* The prompt was redelivered from the durable outbox: borgd dedups it atomically, never re-executes. */
    CHECK(s.ncmds == 3 && !memcmp(s.cmd_order[2], prompt_id, 16) && s.fresh == 2 && s.dups == 1);
    OK(borg_client_outbox_count(x.c, &outbox));
    CHECK(outbox == 0);
    size_t i_ack = log_find(&x, mark, BORG_EV_COMMAND_ACK, 0);
    CHECK(i_ack != SIZE_MAX && !memcmp(x.log[i_ack].cmd, prompt_id, 16));
    CHECK(x.log[i_ack].kind == BORG_KIND_COMMAND_ACK);
    size_t commits, intents, outcomes;
    count_store_kinds(&s, &commits, &intents, &outcomes);
    CHECK(commits == 2 && intents == 2 && outcomes == 2);
    size_t inflight_len = 0;
    uint32_t inflight = 99;
    uint8_t ibuf[4096];
    OK(borg_store_recover_inflight(s.st, s.sess, ibuf, sizeof(ibuf), &inflight_len, &inflight));
    CHECK(inflight == 0);
    /* borgd persisted the SnapshotEnd of the full snapshot it served (Cap'n Proto). */
    static uint8_t snap[1 << 16];
    uint64_t snap_seq = 0;
    size_t snap_len = 0;
    OK(borg_store_get_snapshot(s.st, s.render, &snap_seq, snap, sizeof(snap), &snap_len));
    BorgMsg sm;
    OK(borg_decode_frame(&sm, BORG_KIND_SNAPSHOT_END, BORG_LANE_L1_FOCUSED, snap, snap_len));
    CHECK(borg_snapshot_end_last_seq(borg_snapshot_end_root(&sm)) == snap_seq);
    printf("ok  Borg Protocol v2 (Cap'n Proto) over TCP+TLS1.3(X25519MLKEM768, ML-DSA-65)+PQC 1-RTT: Hello/Welcome, "
           "lane-priority outbox flush, idempotent redelivery (commits=%zu), effect sandwich settled, resume -> gap -> "
           "NEEDS_RESYNC -> LIVE @seq %llu (gen %llu -> %llu, epochs %u/%u)\n",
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
    const BorgCachedSession *cs;
    size_t nsess = 0;
    OK(borg_client_cached_sessions(cold, &cs, &nsess));
    CHECK(nsess == 1 && !memcmp(cs[0].session_id, s.sid, 16) && cs[0].last_applied_seq == head && cs[0].subscribed &&
          cs[0].turn_state == BORG_TURN_STATE_RUNNING);
    OK(borg_decode_frame(&sm, BORG_KIND_SESSION_SUMMARY, BORG_LANE_L2_BG_SUMMARY, cs[0].summary, cs[0].summary_len));
    CHECK(borg_session_summary_title(borg_session_summary_root(&sm)).len == 13);
    CHECK(check_state_matches(cold, &s, NULL) == nblocks);
    OK(borg_client_outbox_count(cold, &outbox));
    CHECK(outbox == 0);
    borg_client_free(cold);
    printf("ok  cold start: summary + %zu cached RenderBlocks @seq %llu reloaded offline from %s\n", nblocks,
           (unsigned long long)head, "client-cache.db");

    free(x.log);
    buf_free(&x.bulk);
    buf_free(&x.approval);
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
    OK(borg_store_upsert_session(st, "s-undo", NULL, "/root", dir, "claude", "claude-opus-5-6", NULL));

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
#if defined(__linux__)
    o.flags = BORG_SPAWN_PDEATHSIG;
#endif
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

/* First contact from the pairing QR alone (host id, root key digest, PSK) over real TCP + TLS 1.3:
 * root-certified pairing handshake -> Welcome -> snapshot; the reopened cache is already paired and
 * reconnects with the lean flags=0 handshake. */
static void test_first_contact_pairing(void) {
    Keys k;
    keys_init(&k);
    Net net;
    net_init(&net);
    char srvdir[256], db[256];
    snprintf(srvdir, sizeof(srvdir), "%s/borgd-pair", g_tmp);
    snprintf(db, sizeof(db), "%s/pair-cache.db", g_tmp);
    CHECK(mkdir(srvdir, 0700) == 0);
    Srv s;
    srv_init(&s, &k, srvdir);
    srv_block(&s, 1, "assistant: hello from the paired host", false);

    uint8_t host_id[16], root_sha[32];
    unsigned int dl = 32;
    OK(borg_identity_device_id(k.server, host_id));
    CHECK(EVP_Digest(k.root_pub, k.root_pub_len, root_sha, &dl, EVP_sha256(), NULL) == 1);
    BorgClientConfig cfg;
    memset(&cfg, 0, sizeof(cfg));
    cfg.db_path = db;
    cfg.identity_private = k.client_priv;
    cfg.identity_private_len = k.client_priv_len;
    cfg.psk = k.psk;
    cfg.jitter_seed = 9;
    cfg.platform = BORG_PLATFORM_TUI;

    Link link = {.cfd = -1, .sfd = -1};
    Ctx x = {.s = &s, .l = &link, .now = 1000};
    OK(borg_client_new_pairing(&cfg, host_id, root_sha, &x.c));
    char ticket[64];
    size_t tl = 0;
    CHECK(borg_client_is_paired(x.c) == 0);
    OK(borg_client_pair_relay_ticket(x.c, ticket, sizeof(ticket), &tl));
    CHECK(tl == 43);
    OK(borg_client_subscribe(x.c, s.sid, 1, 0, x.now));
    OK(borg_client_set_route(x.c, BORG_ROUTE_DIRECT_LAN, 1));
    go_online(&x, &net);
    CHECK(s.hs_flags == BORG_HS_FLAG_PAIRING && s.hellos == 1 && borg_client_is_paired(x.c) == 1);
    CHECK(count_type(&x, 0, BORG_EV_SNAPSHOT_APPLIED) == 1);
    CHECK(borg_client_pair_relay_ticket(x.c, ticket, sizeof(ticket), &tl) == BORG_CLIENT_ERR_NOT_FOUND);
    OK(borg_client_stop(x.c, x.now));
    client_drain(&x);
    link_close_client(&link);
    link_close_server(&link);
    borg_client_free(x.c);

    OK(borg_client_new_pairing(&cfg, host_id, root_sha, &x.c));
    CHECK(borg_client_is_paired(x.c) == 1);
    OK(borg_client_set_route(x.c, BORG_ROUTE_DIRECT_LAN, 1));
    x.nlog = 0;
    go_online(&x, &net);
    CHECK(s.hs_flags == 0 && s.hellos == 2);
    CHECK(check_state_matches(x.c, &s, NULL) == 1);
    OK(borg_client_stop(x.c, x.now));
    client_drain(&x);
    link_close_client(&link);
    link_close_server(&link);
    borg_client_free(x.c);
    printf("ok  first contact from QR data: root-certified pairing handshake over TCP+TLS 1.3 -> Welcome + snapshot "
           "-> persisted -> flags=0 reconnect\n");

    free(x.log);
    buf_free(&x.bulk);
    buf_free(&x.approval);
    buf_free(&link.c2s);
    srv_free(&s);
    net_free(&net);
    keys_free(&k);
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
    test_first_contact_pairing();
    CHECK(nftw(g_tmp, rm_entry, 16, FTW_DEPTH | FTW_PHYS) == 0);
    printf("all e2e native tests passed\n");
    return 0;
}
