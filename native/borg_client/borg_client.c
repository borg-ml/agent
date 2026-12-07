/* borg_client.c - shared Remote v2 client engine (sans-IO, single-threaded, no globals). */
#include "borg_client.h"

#include <stdbool.h>
#include <stdlib.h>
#include <string.h>

#include <sqlite3.h>

#include "borg_crypto.h"

#define RX_CAP (BORG_CLIENT_MAX_UNIT + 2u)
#define HS_RECORD_MAX (2u + BORG_HANDSHAKE_MAX_MSG_LEN)
#define EVENTS_MAX 65536u
#define PING_IDLE_MS 5000u
#define LIVENESS_MIN_MS 12000u
#define PROBE_MS 2500u
#define DPOP_REFRESH_EARLY_MS 60000u
#define ZSTD_MIN_LEN 512u
#define CMD_BODY_MAX 60000u
#define L0_APP_RX_MAX (1u << 20)
#define CREDIT_MAX (1ull << 40)
#define SNAP_MAX_FAILURES 3u
#define SNAP_HDR_LEN (4u + 4u + 16u + 8u + 8u + 4u)
#define CHUNK_HDR_LEN (16u + 12u)

/* ------------------------------------------------------------------ utils */

static void put_le16(uint8_t *p, uint16_t v) {
    p[0] = (uint8_t)v;
    p[1] = (uint8_t)(v >> 8);
}
static void put_le32(uint8_t *p, uint32_t v) {
    for (int i = 0; i < 4; i++) p[i] = (uint8_t)(v >> (8 * i));
}
static void put_le64(uint8_t *p, uint64_t v) {
    for (int i = 0; i < 8; i++) p[i] = (uint8_t)(v >> (8 * i));
}
static uint16_t get_le16(const uint8_t *p) { return (uint16_t)(p[0] | (p[1] << 8)); }
static uint32_t get_le32(const uint8_t *p) {
    return (uint32_t)p[0] | ((uint32_t)p[1] << 8) | ((uint32_t)p[2] << 16) | ((uint32_t)p[3] << 24);
}
static uint64_t get_le64(const uint8_t *p) {
    uint64_t v = 0;
    for (int i = 7; i >= 0; i--) v = (v << 8) | p[i];
    return v;
}
static void wipe(void *p, size_t n) {
    volatile uint8_t *v = p;
    while (n--) *v++ = 0;
}
static uint64_t splitmix64(uint64_t *s) {
    uint64_t z = (*s += 0x9e3779b97f4a7c15ull);
    z = (z ^ (z >> 30)) * 0xbf58476d1ce4e5b9ull;
    z = (z ^ (z >> 27)) * 0x94d049bb133111ebull;
    return z ^ (z >> 31);
}

const char *borg_client_strerror(int code) {
    switch (code) {
    case BORG_CLIENT_OK: return "ok";
    case BORG_CLIENT_IDLE: return "idle";
    case BORG_CLIENT_ERR_ARG: return "invalid argument";
    case BORG_CLIENT_ERR_STATE: return "illegal state transition";
    case BORG_CLIENT_ERR_STALE_GEN: return "stale link generation";
    case BORG_CLIENT_ERR_BUFFER: return "output buffer too small";
    case BORG_CLIENT_ERR_NOMEM: return "out of memory";
    case BORG_CLIENT_ERR_BUSY: return "lane queue full";
    case BORG_CLIENT_ERR_AUTH: return "authentication failed";
    case BORG_CLIENT_ERR_PROTOCOL: return "protocol violation";
    case BORG_CLIENT_ERR_CRYPTO: return "crypto failure";
    case BORG_CLIENT_ERR_DB: return "cache database failure";
    case BORG_CLIENT_ERR_LIMIT: return "limit exceeded";
    case BORG_CLIENT_ERR_NOT_FOUND: return "not found";
    default: return "unknown error";
    }
}

/* --------------------------------------------------------- FSM tables */

#define B(s) (1u << (s))
static const uint32_t LINK_NEXT[6] = {
    [BORG_LINK_DISCONNECTED] = B(BORG_LINK_DIALING),
    [BORG_LINK_DIALING] = B(BORG_LINK_DIALING) | B(BORG_LINK_HANDSHAKING) | B(BORG_LINK_BACKOFF) |
                          B(BORG_LINK_AUTH_BLOCKED) | B(BORG_LINK_DISCONNECTED),
    [BORG_LINK_HANDSHAKING] = B(BORG_LINK_DIALING) | B(BORG_LINK_ONLINE) | B(BORG_LINK_BACKOFF) |
                              B(BORG_LINK_AUTH_BLOCKED) | B(BORG_LINK_DISCONNECTED),
    [BORG_LINK_ONLINE] = B(BORG_LINK_BACKOFF) | B(BORG_LINK_AUTH_BLOCKED) | B(BORG_LINK_DISCONNECTED),
    [BORG_LINK_BACKOFF] = B(BORG_LINK_DIALING) | B(BORG_LINK_DISCONNECTED),
    [BORG_LINK_AUTH_BLOCKED] = B(BORG_LINK_DISCONNECTED),
};
static const uint32_t SYNC_NEXT[4] = {
    [BORG_SYNC_DETACHED] = B(BORG_SYNC_SYNCING_SNAPSHOT),
    [BORG_SYNC_SYNCING_SNAPSHOT] = B(BORG_SYNC_LIVE) | B(BORG_SYNC_NEEDS_RESYNC) | B(BORG_SYNC_DETACHED),
    [BORG_SYNC_LIVE] = B(BORG_SYNC_NEEDS_RESYNC) | B(BORG_SYNC_DETACHED),
    [BORG_SYNC_NEEDS_RESYNC] = B(BORG_SYNC_SYNCING_SNAPSHOT) | B(BORG_SYNC_DETACHED),
};
#undef B

int borg_link_transition_allowed(uint32_t from, uint32_t to) {
    return from < 6 && to < 6 && (LINK_NEXT[from] >> to & 1u);
}
int borg_sync_transition_allowed(uint32_t from, uint32_t to) {
    return from < 4 && to < 4 && (SYNC_NEXT[from] >> to & 1u);
}

/* ------------------------------------------------------------- structs */

typedef struct Msg {
    struct Msg *next;
    size_t len, off; /* off: bytes already emitted (lane 3 chunking) */
    uint16_t stream_id;
    uint8_t kind, flags;
    uint8_t data[];
} Msg;

typedef struct {
    Msg *head, *tail;
    uint64_t bytes;
} Lane;

typedef struct AppMsg {
    struct AppMsg *next;
    uint64_t gen;
    size_t len, wire_len;
    uint16_t stream_id;
    uint8_t lane, kind, flags;
    uint8_t data[];
} AppMsg;

typedef struct {
    uint8_t id[16];
    uint64_t last_seq;
    uint32_t state;
    uint32_t snap_failures;
    bool subscribed;
    uint8_t *snap;
    size_t snap_len, snap_total, snap_raw;
} Session;

enum {
    S_SESS_ENSURE, S_SESS_SEQ, S_SESS_SUB, S_SUMMARY_PUT, S_SUMMARY_GET, S_SESS_LIST, S_BLOCK_PUT, S_BLOCK_DEL,
    S_BLOCK_DEL_ALL, S_BLOCK_GET, S_BLOCK_LIST, S_OB_PUT, S_OB_NEXT, S_OB_MARK, S_OB_DEL, S_OB_COUNT, S_COUNT
};
static const char *const SQL[S_COUNT] = {
    [S_SESS_ENSURE] = "INSERT OR IGNORE INTO sessions(session_id) VALUES(?1)",
    [S_SESS_SEQ] = "UPDATE sessions SET last_applied_seq=?2 WHERE session_id=?1",
    [S_SESS_SUB] = "UPDATE sessions SET subscribed=1 WHERE session_id=?1",
    [S_SUMMARY_PUT] = "INSERT INTO sessions(session_id,summary,summary_updated_ms) VALUES(?1,?2,?3) "
                      "ON CONFLICT(session_id) DO UPDATE SET summary=excluded.summary,"
                      "summary_updated_ms=excluded.summary_updated_ms "
                      "WHERE excluded.summary_updated_ms>=sessions.summary_updated_ms",
    [S_SUMMARY_GET] = "SELECT summary FROM sessions WHERE session_id=?1",
    [S_SESS_LIST] = "SELECT s.session_id,s.last_applied_seq,s.summary_updated_ms,s.subscribed,"
                    "coalesce(length(s.summary),0),"
                    "(SELECT count(*) FROM blocks b WHERE b.session_id=s.session_id) "
                    "FROM sessions s ORDER BY s.summary_updated_ms DESC, s.session_id",
    [S_BLOCK_PUT] = "INSERT INTO blocks(session_id,block_id,seq,data) VALUES(?1,?2,?3,?4) "
                    "ON CONFLICT(session_id,block_id) DO UPDATE SET seq=excluded.seq,data=excluded.data",
    [S_BLOCK_DEL] = "DELETE FROM blocks WHERE session_id=?1 AND block_id=?2",
    [S_BLOCK_DEL_ALL] = "DELETE FROM blocks WHERE session_id=?1",
    [S_BLOCK_GET] = "SELECT data,seq FROM blocks WHERE session_id=?1 AND block_id=?2",
    [S_BLOCK_LIST] = "SELECT block_id FROM blocks WHERE session_id=?1 ORDER BY block_id",
    [S_OB_PUT] = "INSERT INTO outbox(cmd_id,kind,priority,session_id,body,created_ms) VALUES(?1,?2,?3,?4,?5,?6)",
    [S_OB_NEXT] = "SELECT seq,cmd_id,kind,session_id,body FROM outbox WHERE sent_gen!=?1 "
                  "ORDER BY priority,seq LIMIT 1",
    [S_OB_MARK] = "UPDATE outbox SET sent_gen=?2 WHERE seq=?1",
    [S_OB_DEL] = "DELETE FROM outbox WHERE cmd_id=?1",
    [S_OB_COUNT] = "SELECT count(*) FROM outbox",
};

static const char SCHEMA[] =
    "CREATE TABLE IF NOT EXISTS sessions("
    " session_id BLOB PRIMARY KEY NOT NULL,"
    " last_applied_seq INTEGER NOT NULL DEFAULT 0,"
    " subscribed INTEGER NOT NULL DEFAULT 0,"
    " summary BLOB,"
    " summary_updated_ms INTEGER NOT NULL DEFAULT 0) WITHOUT ROWID;"
    "CREATE TABLE IF NOT EXISTS blocks("
    " session_id BLOB NOT NULL,"
    " block_id INTEGER NOT NULL,"
    " seq INTEGER NOT NULL,"
    " data BLOB NOT NULL,"
    " PRIMARY KEY(session_id, block_id)) WITHOUT ROWID;"
    "CREATE TABLE IF NOT EXISTS outbox("
    " seq INTEGER PRIMARY KEY AUTOINCREMENT,"
    " cmd_id BLOB NOT NULL UNIQUE,"
    " kind INTEGER NOT NULL,"
    " priority INTEGER NOT NULL,"
    " session_id BLOB NOT NULL,"
    " body BLOB NOT NULL,"
    " created_ms INTEGER NOT NULL,"
    " sent_gen INTEGER NOT NULL DEFAULT 0);"
    "CREATE INDEX IF NOT EXISTS outbox_order ON outbox(priority, seq);"
    "PRAGMA user_version=1;";

struct BorgClient {
    /* configuration */
    BorgIdentity *self, *server;
    uint8_t psk[BORG_PSK_LEN];
    uint8_t relay_host[16];
    bool has_relay_host;
    uint16_t suite;
    uint64_t rekey_frames, rekey_bytes;
    uint32_t rekey_interval, backoff_base, backoff_max, connect_timeout, dpop_ttl, initial_credit;
    uint32_t lane_cap[4], snap_max, snap_raw_max;

    sqlite3 *db;
    sqlite3_stmt *st[S_COUNT];
    bool in_batch;

    /* link supervisor */
    uint32_t link, route, attempt;
    uint8_t routes, tried;
    bool gen_live; /* the attempt identified by gen still owns a transport */
    uint64_t gen, now, rng;
    uint64_t deadline, retry_at, last_rx, ping_sent, probe_deadline, srtt, epoch_started;
    BorgHandshake *hs;
    BorgAeadChannel *ch;
    uint8_t pending[HS_RECORD_MAX];
    size_t pending_len;
    uint8_t *rx;
    size_t rx_len;
    uint8_t *pt, *scratch;
    char token[BORG_DPOP_MAX_TOKEN_LEN + 1];
    size_t token_len;
    uint64_t token_exp;

    /* QoS */
    Lane lanes[4];
    uint64_t tx_credit[4], rx_credit[4], rx_consumed[4];
    bool outbox_more;
    AppMsg *app_head, *app_tail;
    uint64_t app_l0_bytes;

    /* sync */
    Session *sess;
    size_t nsess, sess_cap;

    /* events */
    BorgClientEvent *ev;
    size_t ev_head, ev_len, ev_cap;

    BorgClientStats stats;
};

/* --------------------------------------------------------------- events */

static void ev_push(BorgClient *c, const BorgClientEvent *e) {
    if (c->ev_len == c->ev_cap) {
        size_t ncap = c->ev_cap ? c->ev_cap * 2 : 64;
        BorgClientEvent *n = ncap <= EVENTS_MAX ? malloc(ncap * sizeof(*n)) : NULL;
        if (!n) {
            c->stats.events_dropped++;
            return;
        }
        for (size_t i = 0; i < c->ev_len; i++) n[i] = c->ev[(c->ev_head + i) % c->ev_cap];
        free(c->ev);
        c->ev = n;
        c->ev_cap = ncap;
        c->ev_head = 0;
    }
    c->ev[(c->ev_head + c->ev_len++) % c->ev_cap] = *e;
}

static BorgClientEvent ev_new(const BorgClient *c, uint32_t type) {
    BorgClientEvent e;
    memset(&e, 0, sizeof(e));
    e.type = type;
    e.link_gen = c->gen;
    e.route = c->route;
    return e;
}

int borg_client_poll_event(BorgClient *c, BorgClientEvent *ev) {
    if (!c || !ev) return BORG_CLIENT_ERR_ARG;
    if (!c->ev_len) return BORG_CLIENT_IDLE;
    *ev = c->ev[c->ev_head];
    c->ev_head = (c->ev_head + 1) % c->ev_cap;
    c->ev_len--;
    return BORG_CLIENT_OK;
}

/* ------------------------------------------------------------------- db */

static sqlite3_stmt *stmt(BorgClient *c, int id) {
    sqlite3_stmt *s = c->st[id];
    sqlite3_reset(s);
    sqlite3_clear_bindings(s);
    return s;
}

static int step_done(sqlite3_stmt *s) {
    int rc = sqlite3_step(s);
    sqlite3_reset(s);
    return rc == SQLITE_DONE ? BORG_CLIENT_OK : BORG_CLIENT_ERR_DB;
}

static int db_exec(BorgClient *c, const char *sql) {
    return sqlite3_exec(c->db, sql, NULL, NULL, NULL) == SQLITE_OK ? BORG_CLIENT_OK : BORG_CLIENT_ERR_DB;
}

/* Mutations made while processing received bytes share one transaction per
 * transport_recv call; each logical mutation is an all-or-nothing savepoint. */
static int mut_begin(BorgClient *c) {
    if (!c->in_batch) {
        if (db_exec(c, "BEGIN")) return BORG_CLIENT_ERR_DB;
        c->in_batch = true;
    }
    return db_exec(c, "SAVEPOINT m");
}
static int mut_end(BorgClient *c, int rc) {
    if (rc == BORG_CLIENT_OK && db_exec(c, "RELEASE m") == BORG_CLIENT_OK) return BORG_CLIENT_OK;
    db_exec(c, "ROLLBACK TO m");
    db_exec(c, "RELEASE m");
    return rc ? rc : BORG_CLIENT_ERR_DB;
}

static int bind_id(sqlite3_stmt *s, int idx, const uint8_t *id) {
    return sqlite3_bind_blob(s, idx, id, 16, SQLITE_TRANSIENT);
}

/* ------------------------------------------------------------- sessions */

static Session *sess_find(BorgClient *c, const uint8_t *id) {
    for (size_t i = 0; i < c->nsess; i++)
        if (!memcmp(c->sess[i].id, id, 16)) return &c->sess[i];
    return NULL;
}

static Session *sess_add(BorgClient *c, const uint8_t *id) {
    Session *s = sess_find(c, id);
    if (s) return s;
    if (c->nsess == c->sess_cap) {
        size_t ncap = c->sess_cap ? c->sess_cap * 2 : 16;
        Session *n = realloc(c->sess, ncap * sizeof(*n));
        if (!n) return NULL;
        c->sess = n;
        c->sess_cap = ncap;
    }
    s = &c->sess[c->nsess++];
    memset(s, 0, sizeof(*s));
    memcpy(s->id, id, 16);
    return s;
}

static void snap_reset(Session *s) {
    free(s->snap);
    s->snap = NULL;
    s->snap_len = s->snap_total = s->snap_raw = 0;
}

static int sync_set(BorgClient *c, Session *s, uint32_t to, int32_t status) {
    if (!borg_sync_transition_allowed(s->state, to)) return BORG_CLIENT_ERR_STATE;
    BorgClientEvent e = ev_new(c, BORG_EV_SYNC_STATE);
    e.prev_state = s->state;
    e.state = to;
    e.status = status;
    e.seq = s->last_seq;
    memcpy(e.session_id, s->id, 16);
    s->state = to;
    if (to != BORG_SYNC_SYNCING_SNAPSHOT) snap_reset(s);
    ev_push(c, &e);
    return BORG_CLIENT_OK;
}

/* ------------------------------------------------------------------ lanes */

static void lane_clear(Lane *l) {
    for (Msg *m = l->head, *n; m; m = n) {
        n = m->next;
        free(m);
    }
    l->head = l->tail = NULL;
    l->bytes = 0;
}

/* Queues a message; engine messages pass bypass_cap (small, protocol-bounded). */
static int lane_push(BorgClient *c, uint32_t lane, uint8_t kind, uint16_t stream_id, const uint8_t *a, size_t alen,
                     const uint8_t *b, size_t blen, bool bypass_cap) {
    Lane *l = &c->lanes[lane];
    size_t len = alen + blen;
    if (!bypass_cap && l->bytes + len > c->lane_cap[lane]) return BORG_CLIENT_ERR_BUSY;
    uint8_t flags = 0;
    size_t clen = 0;
    if (lane != BORG_LANE_BULK && len > ZSTD_MIN_LEN) {
        /* Compress into scratch (bound(64 KiB) fits), keep only if it shrinks. */
        uint8_t *raw = alen && blen ? malloc(len) : NULL;
        if (alen && blen && !raw) return BORG_CLIENT_ERR_NOMEM;
        const uint8_t *src = raw ? raw : (alen ? a : b);
        if (raw) {
            memcpy(raw, a, alen);
            memcpy(raw + alen, b, blen);
        }
        if (borg_zstd_compress(src, len, 3, c->scratch, borg_zstd_compress_bound(BORG_FRAME_MAX_PAYLOAD), &clen) ==
                BORG_CRYPTO_OK &&
            clen < len)
            flags = BORG_FRAME_FLAG_ZSTD;
        free(raw);
    }
    size_t stored = flags ? clen : len;
    Msg *m = malloc(sizeof(*m) + stored + 1);
    if (!m) return BORG_CLIENT_ERR_NOMEM;
    m->next = NULL;
    m->len = stored;
    m->off = 0;
    m->stream_id = stream_id;
    m->kind = kind;
    m->flags = flags;
    if (flags) {
        memcpy(m->data, c->scratch, clen);
    } else {
        if (alen) memcpy(m->data, a, alen);
        if (blen) memcpy(m->data + alen, b, blen);
    }
    if (l->tail)
        l->tail->next = m;
    else
        l->head = m;
    l->tail = m;
    l->bytes += stored;
    return BORG_CLIENT_OK;
}

static int ctl_push(BorgClient *c, uint8_t kind, const uint8_t *p, size_t n) {
    return lane_push(c, BORG_LANE_CONTROL, kind, 0, p, n, NULL, 0, true);
}

static void queue_ping(BorgClient *c) {
    uint8_t p[8];
    put_le64(p, c->now);
    if (ctl_push(c, BORG_MSG_PING, p, 8) == BORG_CLIENT_OK) c->ping_sent = c->now;
}

static void maybe_grant(BorgClient *c, uint32_t lane) {
    if (c->link != BORG_LINK_ONLINE || lane == BORG_LANE_CONTROL) return;
    if (c->rx_consumed[lane] < c->initial_credit / 2) return;
    uint8_t p[5];
    uint32_t n = (uint32_t)c->rx_consumed[lane];
    p[0] = (uint8_t)lane;
    put_le32(p + 1, n);
    if (ctl_push(c, BORG_MSG_CREDIT_GRANT, p, 5) == BORG_CLIENT_OK) {
        c->rx_credit[lane] += n;
        c->rx_consumed[lane] = 0;
    }
}

static int request_snapshot(BorgClient *c, Session *s, uint8_t kind) {
    uint8_t p[24];
    memcpy(p, s->id, 16);
    put_le64(p + 16, s->last_seq);
    return ctl_push(c, kind, p, 24);
}

/* --------------------------------------------------------------- outbox */

/* Moves unsent outbox rows (priority asc, FIFO) onto lane 0 while it has room. */
static int outbox_refill(BorgClient *c) {
    c->outbox_more = false;
    if (c->link != BORG_LINK_ONLINE) return BORG_CLIENT_OK;
    for (;;) {
        sqlite3_stmt *s = stmt(c, S_OB_NEXT);
        sqlite3_bind_int64(s, 1, (sqlite3_int64)c->gen);
        int rc = sqlite3_step(s);
        if (rc == SQLITE_DONE) break;
        if (rc != SQLITE_ROW) {
            sqlite3_reset(s);
            return BORG_CLIENT_ERR_DB;
        }
        sqlite3_int64 rowseq = sqlite3_column_int64(s, 0);
        uint8_t head[32];
        const void *id = sqlite3_column_blob(s, 1), *sid = sqlite3_column_blob(s, 3);
        int kind = sqlite3_column_int(s, 2);
        const void *body = sqlite3_column_blob(s, 4);
        size_t blen = (size_t)sqlite3_column_bytes(s, 4);
        if (sqlite3_column_bytes(s, 1) != 16 || sqlite3_column_bytes(s, 3) != 16) {
            sqlite3_reset(s);
            return BORG_CLIENT_ERR_DB;
        }
        memcpy(head, id, 16);
        memcpy(head + 16, sid, 16);
        if (c->lanes[0].bytes + 32 + blen > c->lane_cap[0] && c->lanes[0].head) {
            sqlite3_reset(s);
            c->outbox_more = true;
            break;
        }
        rc = lane_push(c, BORG_LANE_CONTROL, (uint8_t)kind, 0, head, 32, body, blen, true);
        sqlite3_reset(s);
        if (rc) return rc;
        s = stmt(c, S_OB_MARK);
        sqlite3_bind_int64(s, 1, rowseq);
        sqlite3_bind_int64(s, 2, (sqlite3_int64)c->gen);
        if (step_done(s)) return BORG_CLIENT_ERR_DB;
    }
    return BORG_CLIENT_OK;
}

/* ------------------------------------------------------- link supervisor */

static int link_set(BorgClient *c, uint32_t to, int32_t cause) {
    if (!borg_link_transition_allowed(c->link, to)) return BORG_CLIENT_ERR_STATE;
    BorgClientEvent e = ev_new(c, BORG_EV_LINK_STATE);
    e.prev_state = c->link;
    e.state = to;
    e.status = cause;
    c->link = to;
    ev_push(c, &e);
    return BORG_CLIENT_OK;
}

/* Releases everything bound to the current attempt; the FSM state is left to the caller. */
static void teardown(BorgClient *c) {
    if (c->link == BORG_LINK_DIALING || c->link == BORG_LINK_HANDSHAKING || c->link == BORG_LINK_ONLINE) {
        BorgClientEvent e = ev_new(c, BORG_EV_CLOSE_TRANSPORT);
        ev_push(c, &e);
    }
    c->gen_live = false;
    borg_handshake_free(c->hs);
    c->hs = NULL;
    borg_aead_free(c->ch);
    c->ch = NULL;
    c->pending_len = 0;
    c->rx_len = 0;
    c->probe_deadline = 0;
    c->ping_sent = 0;
    for (int i = 0; i < 4; i++) {
        lane_clear(&c->lanes[i]);
        c->rx_consumed[i] = 0;
    }
    c->outbox_more = false;
    for (size_t i = 0; i < c->nsess; i++)
        if (c->sess[i].state != BORG_SYNC_DETACHED) sync_set(c, &c->sess[i], BORG_SYNC_DETACHED, 0);
    wipe(c->token, sizeof(c->token));
    c->token_len = 0;
}

static uint64_t backoff_delay(BorgClient *c) {
    uint64_t d = c->backoff_base;
    for (uint32_t i = 0; i < c->attempt && d < c->backoff_max; i++) d <<= 1;
    if (d > c->backoff_max) d = c->backoff_max;
    return d / 2 + splitmix64(&c->rng) % (d / 2 + 1); /* equal jitter */
}

static int enter_backoff(BorgClient *c, int32_t cause) {
    teardown(c);
    c->retry_at = c->now + backoff_delay(c);
    if (c->attempt < 64) c->attempt++;
    c->tried = 0;
    if (c->link == BORG_LINK_BACKOFF) return BORG_CLIENT_OK; /* no route enabled yet: wait again */
    return link_set(c, BORG_LINK_BACKOFF, cause);
}

static int mint_token(BorgClient *c) {
    uint64_t exp = c->now + c->dpop_ttl;
    size_t n = 0;
    int rc = borg_dpop_sign(c->self, c->relay_host, c->now, exp, NULL, c->token, sizeof(c->token), &n);
    if (rc) return BORG_CLIENT_ERR_CRYPTO;
    c->token_len = n;
    c->token_exp = exp;
    return BORG_CLIENT_OK;
}

/* Starts an attempt on the best enabled route not yet tried in this round. */
static int dial(BorgClient *c, int32_t cause) {
    uint32_t r = 0;
    while (r < BORG_ROUTE_COUNT && (!(c->routes >> r & 1u) || (c->tried >> r & 1u))) r++;
    if (r == BORG_ROUTE_COUNT) return enter_backoff(c, cause);
    teardown(c);
    c->tried |= (uint8_t)(1u << r);
    c->gen++;
    c->gen_live = true;
    c->route = r;
    c->deadline = c->now + c->connect_timeout;
    c->retry_at = 0;
    if (r == BORG_ROUTE_THIN_RELAY && mint_token(c)) {
        c->route = BORG_ROUTE_NONE;
        c->gen_live = false;
        return link_set(c, BORG_LINK_AUTH_BLOCKED, BORG_CLIENT_ERR_CRYPTO);
    }
    int rc = link_set(c, BORG_LINK_DIALING, cause);
    if (rc) return rc;
    BorgClientEvent e = ev_new(c, BORG_EV_DIAL);
    ev_push(c, &e);
    return BORG_CLIENT_OK;
}

static int auth_block(BorgClient *c, int32_t cause) {
    teardown(c);
    return link_set(c, BORG_LINK_AUTH_BLOCKED, cause);
}

/* A transport or protocol failure on the current attempt. */
static int link_fail(BorgClient *c, int32_t cause) {
    if (c->link == BORG_LINK_ONLINE) {
        c->attempt = 0;
        return enter_backoff(c, cause);
    }
    return dial(c, cause); /* next route in this round, else backoff */
}

static int on_online(BorgClient *c) {
    c->attempt = 0;
    c->tried = 0;
    c->last_rx = c->now;
    c->epoch_started = c->now;
    c->srtt = 0;
    c->app_l0_bytes = 0;
    for (int i = 1; i < 4; i++) c->tx_credit[i] = c->rx_credit[i] = c->initial_credit;
    if (borg_aead_set_rekey_limits(c->ch, c->rekey_frames, c->rekey_bytes)) return BORG_CLIENT_ERR_ARG;
    int rc = link_set(c, BORG_LINK_ONLINE, 0);
    if (rc) return rc;
    rc = outbox_refill(c);
    for (size_t i = 0; !rc && i < c->nsess; i++) {
        Session *s = &c->sess[i];
        s->snap_failures = 0;
        if (s->subscribed) rc = request_snapshot(c, s, BORG_MSG_SUBSCRIBE);
    }
    return rc;
}

int borg_client_set_route(BorgClient *c, uint32_t route, int enabled) {
    if (!c || route >= BORG_ROUTE_COUNT) return BORG_CLIENT_ERR_ARG;
    if (route == BORG_ROUTE_THIN_RELAY && enabled && !c->has_relay_host) return BORG_CLIENT_ERR_ARG;
    if (enabled)
        c->routes |= (uint8_t)(1u << route);
    else
        c->routes &= (uint8_t)~(1u << route);
    return BORG_CLIENT_OK;
}

int borg_client_start(BorgClient *c, uint64_t now_ms) {
    if (!c) return BORG_CLIENT_ERR_ARG;
    if (c->link != BORG_LINK_DISCONNECTED) return BORG_CLIENT_ERR_STATE;
    if (!c->routes) return BORG_CLIENT_ERR_NOT_FOUND;
    c->now = now_ms;
    c->attempt = 0;
    c->tried = 0;
    return dial(c, 0);
}

int borg_client_stop(BorgClient *c, uint64_t now_ms) {
    if (!c) return BORG_CLIENT_ERR_ARG;
    c->now = now_ms;
    if (c->link == BORG_LINK_DISCONNECTED) return BORG_CLIENT_OK;
    teardown(c);
    c->retry_at = 0;
    return link_set(c, BORG_LINK_DISCONNECTED, 0);
}

int borg_client_notify_network_change(BorgClient *c, uint64_t now_ms) {
    if (!c) return BORG_CLIENT_ERR_ARG;
    c->now = now_ms;
    switch (c->link) {
    case BORG_LINK_BACKOFF:
    case BORG_LINK_DIALING:
    case BORG_LINK_HANDSHAKING:
        c->attempt = 0;
        c->tried = 0;
        return dial(c, 0);
    case BORG_LINK_ONLINE:
        queue_ping(c);
        c->probe_deadline = now_ms + PROBE_MS;
        return BORG_CLIENT_OK;
    default: return BORG_CLIENT_OK;
    }
}

static int check_gen(BorgClient *c, uint64_t gen) {
    if (gen == c->gen && c->gen_live) return BORG_CLIENT_OK;
    c->stats.stale_callbacks++;
    return BORG_CLIENT_ERR_STALE_GEN;
}

int borg_client_transport_connected(BorgClient *c, uint64_t link_gen, uint64_t now_ms) {
    if (!c) return BORG_CLIENT_ERR_ARG;
    int rc = check_gen(c, link_gen);
    if (rc) return rc;
    if (c->link != BORG_LINK_DIALING) return BORG_CLIENT_ERR_STATE;
    c->now = now_ms;
    size_t n = 0;
    if (borg_handshake_new_client(c->suite, c->self, c->server, c->psk, &c->hs) ||
        borg_handshake_client_init(c->hs, c->pending + 2, sizeof(c->pending) - 2, &n)) {
        link_fail(c, BORG_CLIENT_ERR_CRYPTO);
        return BORG_CLIENT_ERR_CRYPTO;
    }
    put_le16(c->pending, (uint16_t)n);
    c->pending_len = n + 2;
    return link_set(c, BORG_LINK_HANDSHAKING, 0);
}

int borg_client_transport_failed(BorgClient *c, uint64_t link_gen, uint32_t error, uint64_t now_ms) {
    if (!c || error > BORG_TRANSPORT_AUTH) return BORG_CLIENT_ERR_ARG;
    int rc = check_gen(c, link_gen);
    if (rc) return rc;
    if (c->link != BORG_LINK_DIALING && c->link != BORG_LINK_HANDSHAKING && c->link != BORG_LINK_ONLINE)
        return BORG_CLIENT_ERR_STATE;
    c->now = now_ms;
    if (error == BORG_TRANSPORT_AUTH) return auth_block(c, BORG_CLIENT_ERR_AUTH);
    return link_fail(c, error == BORG_TRANSPORT_TIMEOUT ? BORG_CLIENT_ERR_LIMIT : BORG_CLIENT_ERR_PROTOCOL);
}

/* ---------------------------------------------------------- sync engine */

static int resync(BorgClient *c, Session *s, int32_t reason) {
    int rc = sync_set(c, s, BORG_SYNC_NEEDS_RESYNC, reason);
    if (rc) return rc;
    c->stats.resyncs++;
    if (s->snap_failures >= SNAP_MAX_FAILURES) return BORG_CLIENT_OK; /* wait for the next link */
    return request_snapshot(c, s, BORG_MSG_SNAPSHOT_REQUEST);
}

static void reject_delta(BorgClient *c, Session *s, const uint8_t *sid, uint64_t seq, int32_t why) {
    BorgClientEvent e = ev_new(c, BORG_EV_DELTA_REJECTED);
    memcpy(e.session_id, s ? s->id : sid, 16);
    e.seq = seq;
    e.status = why;
    e.state = s ? s->state : BORG_SYNC_DETACHED;
    ev_push(c, &e);
}

static int block_write(BorgClient *c, const uint8_t *sid, uint64_t block_id, uint8_t op, uint64_t seq,
                       const uint8_t *data, size_t len) {
    sqlite3_stmt *s = stmt(c, op == BORG_BLOCK_OP_UPSERT ? S_BLOCK_PUT : S_BLOCK_DEL);
    bind_id(s, 1, sid);
    sqlite3_bind_int64(s, 2, (sqlite3_int64)block_id);
    if (op == BORG_BLOCK_OP_UPSERT) {
        sqlite3_bind_int64(s, 3, (sqlite3_int64)seq);
        sqlite3_bind_blob(s, 4, len ? (const void *)data : "", (int)len, SQLITE_STATIC);
    }
    return step_done(s);
}

static int seq_write(BorgClient *c, const uint8_t *sid, uint64_t seq) {
    sqlite3_stmt *s = stmt(c, S_SESS_SEQ);
    bind_id(s, 1, sid);
    sqlite3_bind_int64(s, 2, (sqlite3_int64)seq);
    return step_done(s);
}

static int handle_delta(BorgClient *c, const uint8_t *p, size_t n) {
    if (n < 16 + 8 + 8 + 1) return BORG_CLIENT_ERR_PROTOCOL;
    uint64_t seq = get_le64(p + 16), block_id = get_le64(p + 24);
    uint8_t op = p[32];
    if (op != BORG_BLOCK_OP_UPSERT && op != BORG_BLOCK_OP_DELETE) return BORG_CLIENT_ERR_PROTOCOL;
    Session *s = sess_find(c, p);
    if (!s || s->state != BORG_SYNC_LIVE) {
        /* Never subscribed, or catching up: live deltas are not ordered against the snapshot. */
        c->stats.deltas_rejected++;
        reject_delta(c, s, p, seq, BORG_CLIENT_ERR_STATE);
        return BORG_CLIENT_OK;
    }
    if (seq <= s->last_seq) {
        c->stats.deltas_stale++;
        return BORG_CLIENT_OK;
    }
    if (seq != s->last_seq + 1) {
        reject_delta(c, s, p, seq, BORG_CLIENT_ERR_PROTOCOL);
        return resync(c, s, BORG_CLIENT_ERR_PROTOCOL);
    }
    int rc = mut_begin(c);
    if (!rc) rc = block_write(c, s->id, block_id, op, seq, p + 33, n - 33);
    if (!rc) rc = seq_write(c, s->id, seq);
    rc = mut_end(c, rc);
    if (rc) return resync(c, s, rc);
    s->last_seq = seq;
    c->stats.deltas_applied++;
    BorgClientEvent e = ev_new(c, BORG_EV_BLOCK_UPDATED);
    memcpy(e.session_id, s->id, 16);
    e.block_id = block_id;
    e.seq = seq;
    e.status = op == BORG_BLOCK_OP_DELETE;
    ev_push(c, &e);
    return BORG_CLIENT_OK;
}

static int handle_summary(BorgClient *c, const uint8_t *p, size_t n) {
    if (n < 24) return BORG_CLIENT_ERR_PROTOCOL;
    if (!sess_add(c, p)) return BORG_CLIENT_ERR_NOMEM;
    int rc = mut_begin(c);
    if (!rc) {
        sqlite3_stmt *s = stmt(c, S_SUMMARY_PUT);
        bind_id(s, 1, p);
        sqlite3_bind_blob(s, 2, n > 24 ? (const void *)(p + 24) : "", (int)(n - 24), SQLITE_STATIC);
        sqlite3_bind_int64(s, 3, (sqlite3_int64)get_le64(p + 16));
        rc = step_done(s);
    }
    rc = mut_end(c, rc);
    if (rc) return rc;
    BorgClientEvent e = ev_new(c, BORG_EV_SUMMARY_UPDATED);
    memcpy(e.session_id, p, 16);
    ev_push(c, &e);
    return BORG_CLIENT_OK;
}

/* Validates the whole decompressed snapshot, then hydrates it in one savepoint. */
static int hydrate(BorgClient *c, Session *s, const uint8_t *raw, size_t n, uint64_t *snap_seq, uint32_t *count) {
    if (n < SNAP_HDR_LEN || memcmp(raw, BORG_SNAPSHOT_MAGIC, 4) || raw[4] != 1 || raw[5] | raw[6] | raw[7] ||
        memcmp(raw + 8, s->id, 16))
        return BORG_CLIENT_ERR_PROTOCOL;
    uint64_t base = get_le64(raw + 24), seq = get_le64(raw + 32);
    uint32_t cnt = get_le32(raw + 40);
    if ((base && base != s->last_seq) || seq < base) return BORG_CLIENT_ERR_PROTOCOL;
    size_t off = SNAP_HDR_LEN;
    for (uint32_t i = 0; i < cnt; i++) {
        if (n - off < 13) return BORG_CLIENT_ERR_PROTOCOL;
        uint8_t op = raw[off + 8];
        uint32_t len = get_le32(raw + off + 9);
        if ((op != BORG_BLOCK_OP_UPSERT && op != BORG_BLOCK_OP_DELETE) || n - off - 13 < len)
            return BORG_CLIENT_ERR_PROTOCOL;
        off += 13 + (size_t)len;
    }
    if (off != n) return BORG_CLIENT_ERR_PROTOCOL;

    int rc = mut_begin(c);
    if (!rc && !base) {
        sqlite3_stmt *st = stmt(c, S_BLOCK_DEL_ALL);
        bind_id(st, 1, s->id);
        rc = step_done(st);
    }
    off = SNAP_HDR_LEN;
    for (uint32_t i = 0; !rc && i < cnt; i++) {
        uint32_t len = get_le32(raw + off + 9);
        rc = block_write(c, s->id, get_le64(raw + off), raw[off + 8], seq, raw + off + 13, len);
        off += 13 + (size_t)len;
    }
    if (!rc) rc = seq_write(c, s->id, seq);
    rc = mut_end(c, rc);
    if (rc) return rc;
    *snap_seq = seq;
    *count = cnt;
    return BORG_CLIENT_OK;
}

static int handle_snapshot_chunk(BorgClient *c, const uint8_t *p, size_t n, uint8_t flags) {
    if (n < CHUNK_HDR_LEN) return BORG_CLIENT_ERR_PROTOCOL;
    Session *s = sess_find(c, p);
    if (!s || s->state != BORG_SYNC_SYNCING_SNAPSHOT) {
        c->stats.snapshots_rejected++;
        return BORG_CLIENT_OK; /* unsolicited: dropped, cache untouched */
    }
    uint32_t total = get_le32(p + 16), raw_len = get_le32(p + 20), off = get_le32(p + 24);
    size_t dlen = n - CHUNK_HDR_LEN;
    int rc = BORG_CLIENT_OK;
    if (!s->snap) {
        if (off != 0 || total == 0 || total > c->snap_max || raw_len > c->snap_raw_max || raw_len < SNAP_HDR_LEN)
            rc = BORG_CLIENT_ERR_LIMIT;
        else if (!(s->snap = malloc(total)))
            rc = BORG_CLIENT_ERR_NOMEM;
        else {
            s->snap_total = total;
            s->snap_raw = raw_len;
        }
    } else if (total != s->snap_total || raw_len != s->snap_raw || off != s->snap_len) {
        rc = BORG_CLIENT_ERR_PROTOCOL;
    }
    if (!rc && dlen > s->snap_total - s->snap_len) rc = BORG_CLIENT_ERR_PROTOCOL;
    if (!rc) {
        memcpy(s->snap + s->snap_len, p + CHUNK_HDR_LEN, dlen);
        s->snap_len += dlen;
        if (!(flags & BORG_FRAME_FLAG_FIN)) return BORG_CLIENT_OK;
        if (s->snap_len != s->snap_total) rc = BORG_CLIENT_ERR_PROTOCOL;
    }
    uint64_t seq = 0;
    uint32_t count = 0;
    if (!rc) {
        uint8_t *raw = malloc(s->snap_raw);
        size_t got = 0;
        if (!raw)
            rc = BORG_CLIENT_ERR_NOMEM;
        else if (borg_zstd_decompress(s->snap, s->snap_total, raw, s->snap_raw, &got) || got != s->snap_raw)
            rc = BORG_CLIENT_ERR_LIMIT; /* corrupt, or larger/smaller than declared (bomb guard) */
        else
            rc = hydrate(c, s, raw, got, &seq, &count);
        free(raw);
    }
    if (rc) {
        c->stats.snapshots_rejected++;
        s->snap_failures++;
        return resync(c, s, rc);
    }
    s->last_seq = seq;
    s->snap_failures = 0;
    c->stats.snapshots_applied++;
    sync_set(c, s, BORG_SYNC_LIVE, 0);
    BorgClientEvent e = ev_new(c, BORG_EV_SNAPSHOT_APPLIED);
    memcpy(e.session_id, s->id, 16);
    e.seq = seq;
    e.block_id = count;
    ev_push(c, &e);
    return BORG_CLIENT_OK;
}

static int handle_ack(BorgClient *c, const uint8_t *p, size_t n) {
    if (n != 17) return BORG_CLIENT_ERR_PROTOCOL;
    int rc = mut_begin(c);
    if (!rc) {
        sqlite3_stmt *s = stmt(c, S_OB_DEL);
        bind_id(s, 1, p);
        rc = step_done(s);
    }
    rc = mut_end(c, rc);
    if (rc) return rc;
    BorgClientEvent e = ev_new(c, BORG_EV_COMMAND_ACKED);
    memcpy(e.cmd_id, p, 16);
    e.status = p[16];
    ev_push(c, &e);
    return BORG_CLIENT_OK;
}

static int handle_app(BorgClient *c, const BorgFrameHeader *h, const uint8_t *p, size_t n, size_t wire_len) {
    if (h->lane == BORG_LANE_CONTROL) {
        if (c->app_l0_bytes + n > L0_APP_RX_MAX) return BORG_CLIENT_ERR_PROTOCOL;
        c->app_l0_bytes += n;
    }
    AppMsg *m = malloc(sizeof(*m) + n + 1);
    if (!m) return BORG_CLIENT_ERR_NOMEM;
    m->next = NULL;
    m->gen = c->gen;
    m->len = n;
    m->wire_len = wire_len;
    m->stream_id = h->stream_id;
    m->lane = h->lane;
    m->kind = h->kind;
    m->flags = h->flags & (uint8_t)~BORG_FRAME_FLAG_ZSTD;
    if (n) memcpy(m->data, p, n);
    if (c->app_tail)
        c->app_tail->next = m;
    else
        c->app_head = m;
    c->app_tail = m;
    BorgClientEvent e = ev_new(c, BORG_EV_APP_MESSAGE);
    e.state = h->lane;
    e.status = h->kind;
    ev_push(c, &e);
    return BORG_CLIENT_OK;
}

static bool kind_lane_ok(uint8_t kind, uint8_t lane) {
    switch (kind) {
    case BORG_MSG_PING:
    case BORG_MSG_PONG:
    case BORG_MSG_CREDIT_GRANT:
    case BORG_MSG_COMMAND_ACK: return lane == BORG_LANE_CONTROL;
    case BORG_MSG_DELTA:
    case BORG_MSG_SUMMARY: return lane == BORG_LANE_FOCUSED || lane == BORG_LANE_BG_SUMMARY;
    case BORG_MSG_SNAPSHOT_CHUNK: return lane == BORG_LANE_BULK;
    default: return kind >= BORG_MSG_APP_MIN;
    }
}

static int handle_frame(BorgClient *c, const BorgFrameHeader *h, const uint8_t *payload, size_t plen) {
    uint8_t lane = h->lane;
    c->stats.frames_rx[lane]++;
    if (!kind_lane_ok(h->kind, lane)) return BORG_CLIENT_ERR_PROTOCOL;
    if (lane != BORG_LANE_CONTROL) {
        if (plen > c->rx_credit[lane]) return BORG_CLIENT_ERR_PROTOCOL; /* peer ignored flow control */
        c->rx_credit[lane] -= plen;
    }
    const uint8_t *p = payload;
    size_t n = plen;
    if (h->flags & BORG_FRAME_FLAG_ZSTD) {
        if (lane == BORG_LANE_BULK ||
            borg_zstd_decompress(payload, plen, c->scratch, BORG_FRAME_MAX_PAYLOAD, &n) != BORG_CRYPTO_OK)
            return BORG_CLIENT_ERR_PROTOCOL;
        p = c->scratch;
    }
    int rc;
    switch (h->kind) {
    case BORG_MSG_PING:
        if (n != 8) return BORG_CLIENT_ERR_PROTOCOL;
        rc = ctl_push(c, BORG_MSG_PONG, p, n);
        break;
    case BORG_MSG_PONG:
        if (n != 8) return BORG_CLIENT_ERR_PROTOCOL;
        {
            uint64_t t = get_le64(p);
            if (t <= c->now) {
                uint64_t rtt = c->now - t;
                c->srtt = c->srtt ? (7 * c->srtt + rtt) / 8 : rtt;
            }
        }
        rc = BORG_CLIENT_OK;
        break;
    case BORG_MSG_CREDIT_GRANT:
        if (n != 5 || p[0] == BORG_LANE_CONTROL || p[0] > BORG_LANE_BULK) return BORG_CLIENT_ERR_PROTOCOL;
        c->tx_credit[p[0]] += get_le32(p + 1);
        if (c->tx_credit[p[0]] > CREDIT_MAX) c->tx_credit[p[0]] = CREDIT_MAX;
        rc = BORG_CLIENT_OK;
        break;
    case BORG_MSG_COMMAND_ACK: rc = handle_ack(c, p, n); break;
    case BORG_MSG_DELTA: rc = handle_delta(c, p, n); break;
    case BORG_MSG_SUMMARY: rc = handle_summary(c, p, n); break;
    case BORG_MSG_SNAPSHOT_CHUNK: rc = handle_snapshot_chunk(c, p, n, h->flags); break;
    default: return handle_app(c, h, p, n, plen); /* credit returns when the app consumes it */
    }
    if (!rc && lane != BORG_LANE_CONTROL) {
        c->rx_consumed[lane] += plen;
        maybe_grant(c, lane);
    }
    return rc;
}

/* -------------------------------------------------------------- receive */

static bool auth_failure(int crc, const uint8_t *server_hello, size_t len) {
    if (crc == BORG_CRYPTO_ERR_AUTH) return true;
    if (crc != BORG_CRYPTO_ERR_SUITE || len < 2) return false;
    uint16_t s = get_le16(server_hello); /* explicit classical downgrade or a different configured suite */
    return s == 0 || borg_suite_is_supported(s);
}

static int on_server_hello(BorgClient *c, const uint8_t *msg, size_t len) {
    size_t n = 0;
    int crc = borg_handshake_client_finish(c->hs, msg, len, c->pending + 2, sizeof(c->pending) - 2, &n, &c->ch);
    borg_handshake_free(c->hs);
    c->hs = NULL;
    if (crc) {
        if (auth_failure(crc, msg, len)) {
            auth_block(c, BORG_CLIENT_ERR_AUTH);
            return BORG_CLIENT_ERR_AUTH;
        }
        link_fail(c, BORG_CLIENT_ERR_PROTOCOL);
        return BORG_CLIENT_ERR_PROTOCOL;
    }
    put_le16(c->pending, (uint16_t)n);
    c->pending_len = n + 2;
    int rc = on_online(c);
    if (rc) link_fail(c, rc);
    return rc;
}

/* Consumes complete units from the rx buffer. */
static int rx_process(BorgClient *c) {
    size_t off = 0;
    int rc = BORG_CLIENT_OK;
    uint64_t gen = c->gen;
    while (!rc && gen == c->gen) {
        size_t avail = c->rx_len - off;
        const uint8_t *u = c->rx + off;
        if (c->link == BORG_LINK_HANDSHAKING) {
            if (avail < 2) break;
            size_t len = get_le16(u);
            if (len == 0 || len > BORG_HANDSHAKE_MAX_MSG_LEN) {
                link_fail(c, BORG_CLIENT_ERR_PROTOCOL);
                return BORG_CLIENT_ERR_PROTOCOL;
            }
            if (avail < 2 + len) break;
            off += 2 + len;
            rc = on_server_hello(c, u + 2, len);
        } else if (c->link == BORG_LINK_ONLINE) {
            if (avail < BORG_FRAME_HEADER_LEN) break;
            size_t len = (size_t)get_le16(u + 4) + BORG_FRAME_OVERHEAD;
            if (avail < len) break;
            off += len;
            BorgFrameHeader h;
            size_t plen = 0;
            int crc = borg_aead_open(c->ch, u, len, &h, c->pt, BORG_FRAME_MAX_PAYLOAD, &plen);
            if (crc) {
                rc = crc == BORG_CRYPTO_ERR_AUTH ? BORG_CLIENT_ERR_AUTH
                     : crc == BORG_CRYPTO_ERR_FORMAT || crc == BORG_CRYPTO_ERR_REPLAY ||
                             crc == BORG_CRYPTO_ERR_SEQ_GAP
                         ? BORG_CLIENT_ERR_PROTOCOL
                         : BORG_CLIENT_ERR_CRYPTO;
                link_fail(c, rc); /* stream integrity is gone: drop the link, never the cache */
                return rc;
            }
            c->last_rx = c->now;
            c->probe_deadline = 0;
            rc = handle_frame(c, &h, c->pt, plen);
            if (rc) {
                link_fail(c, rc);
                return rc;
            }
        } else {
            break;
        }
    }
    if (gen != c->gen || c->link < BORG_LINK_HANDSHAKING || c->link > BORG_LINK_ONLINE) return rc;
    memmove(c->rx, c->rx + off, c->rx_len - off);
    c->rx_len -= off;
    return rc;
}

static int batch_commit(BorgClient *c) {
    if (!c->in_batch) return BORG_CLIENT_OK;
    c->in_batch = false;
    if (db_exec(c, "COMMIT") == BORG_CLIENT_OK) return BORG_CLIENT_OK;
    db_exec(c, "ROLLBACK");
    /* Reload persisted cursors; anything LIVE must catch up again. */
    for (size_t i = 0; i < c->nsess; i++) {
        Session *s = &c->sess[i];
        sqlite3_stmt *st;
        if (sqlite3_prepare_v2(c->db, "SELECT last_applied_seq FROM sessions WHERE session_id=?1", -1, &st, NULL) ==
            SQLITE_OK) {
            bind_id(st, 1, s->id);
            if (sqlite3_step(st) == SQLITE_ROW) s->last_seq = (uint64_t)sqlite3_column_int64(st, 0);
            sqlite3_finalize(st);
        }
        if (s->state == BORG_SYNC_LIVE) resync(c, s, BORG_CLIENT_ERR_DB);
    }
    return BORG_CLIENT_ERR_DB;
}

int borg_client_transport_recv(BorgClient *c, uint64_t link_gen, const uint8_t *data, size_t len, uint64_t now_ms) {
    if (!c || (!data && len)) return BORG_CLIENT_ERR_ARG;
    int rc = check_gen(c, link_gen);
    if (rc) return rc;
    if (c->link != BORG_LINK_HANDSHAKING && c->link != BORG_LINK_ONLINE) return BORG_CLIENT_ERR_STATE;
    c->now = now_ms;
    while (len && !rc && link_gen == c->gen &&
           (c->link == BORG_LINK_HANDSHAKING || c->link == BORG_LINK_ONLINE)) {
        size_t n = RX_CAP - c->rx_len < len ? RX_CAP - c->rx_len : len;
        memcpy(c->rx + c->rx_len, data, n);
        c->rx_len += n;
        data += n;
        len -= n;
        rc = rx_process(c);
    }
    int crc = batch_commit(c);
    return rc ? rc : crc;
}

/* ------------------------------------------------------------- transmit */

static bool rekey_due(const BorgClient *c) {
    return c->ch && (borg_aead_needs_rekey(c->ch) || c->now - c->epoch_started >= c->rekey_interval);
}

int borg_client_poll_transmit(BorgClient *c, uint64_t now_ms, uint8_t *out, size_t out_cap, size_t *out_len) {
    if (!c || !out_len || (!out && out_cap)) return BORG_CLIENT_ERR_ARG;
    c->now = now_ms;
    if (c->pending_len) {
        *out_len = c->pending_len;
        if (out_cap < c->pending_len) return BORG_CLIENT_ERR_BUFFER;
        memcpy(out, c->pending, c->pending_len);
        c->pending_len = 0;
        return BORG_CLIENT_OK;
    }
    if (c->link != BORG_LINK_ONLINE) return BORG_CLIENT_IDLE;
    for (uint32_t lane = 0; lane < 4; lane++) {
        Msg *m = c->lanes[lane].head;
        if (!m) continue;
        size_t chunk = m->len - m->off;
        if (lane == BORG_LANE_BULK && chunk > BORG_CLIENT_BULK_CHUNK) chunk = BORG_CLIENT_BULK_CHUNK;
        if (lane != BORG_LANE_CONTROL && c->tx_credit[lane] < chunk) continue; /* credit-blocked: next lane */
        *out_len = chunk + BORG_FRAME_OVERHEAD;
        if (out_cap < *out_len) return BORG_CLIENT_ERR_BUFFER;
        if (rekey_due(c)) {
            if (borg_aead_rekey(c->ch)) {
                link_fail(c, BORG_CLIENT_ERR_CRYPTO);
                return BORG_CLIENT_ERR_CRYPTO;
            }
            c->epoch_started = c->now;
        }
        bool last = m->off + chunk == m->len;
        uint8_t flags = m->flags | (lane == BORG_LANE_BULK && last ? BORG_FRAME_FLAG_FIN : 0);
        size_t n = 0;
        if (borg_aead_seal(c->ch, (uint8_t)lane, m->kind, m->stream_id, flags, m->data + m->off, chunk, out, out_cap,
                           &n)) {
            link_fail(c, BORG_CLIENT_ERR_CRYPTO);
            return BORG_CLIENT_ERR_CRYPTO;
        }
        *out_len = n;
        if (lane != BORG_LANE_CONTROL) c->tx_credit[lane] -= chunk;
        m->off += chunk;
        c->lanes[lane].bytes -= chunk;
        c->stats.frames_tx[lane]++;
        if (last) {
            c->lanes[lane].head = m->next;
            if (!m->next) c->lanes[lane].tail = NULL;
            if (m->kind == BORG_MSG_SUBSCRIBE || m->kind == BORG_MSG_SNAPSHOT_REQUEST) {
                Session *s = sess_find(c, m->data);
                if (s && (s->state == BORG_SYNC_DETACHED || s->state == BORG_SYNC_NEEDS_RESYNC))
                    sync_set(c, s, BORG_SYNC_SYNCING_SNAPSHOT, 0);
            }
            free(m);
            if (lane == BORG_LANE_CONTROL && c->outbox_more) outbox_refill(c);
        }
        return BORG_CLIENT_OK;
    }
    return BORG_CLIENT_IDLE;
}

/* ---------------------------------------------------------------- timers */

static uint64_t liveness_ms(const BorgClient *c) {
    uint64_t t = 8 * c->srtt;
    return t > LIVENESS_MIN_MS ? t : LIVENESS_MIN_MS;
}

int borg_client_tick(BorgClient *c, uint64_t now_ms) {
    if (!c) return BORG_CLIENT_ERR_ARG;
    c->now = now_ms;
    switch (c->link) {
    case BORG_LINK_BACKOFF:
        if (now_ms >= c->retry_at) return dial(c, 0);
        break;
    case BORG_LINK_DIALING:
    case BORG_LINK_HANDSHAKING:
        if (now_ms >= c->deadline) return link_fail(c, BORG_CLIENT_ERR_LIMIT);
        break;
    case BORG_LINK_ONLINE:
        if (now_ms - c->last_rx >= liveness_ms(c) || (c->probe_deadline && now_ms >= c->probe_deadline))
            return link_fail(c, BORG_CLIENT_ERR_LIMIT);
        if (now_ms - c->last_rx >= PING_IDLE_MS && now_ms - c->ping_sent >= PING_IDLE_MS) queue_ping(c);
        if (now_ms - c->epoch_started >= c->rekey_interval) {
            if (borg_aead_rekey(c->ch)) return link_fail(c, BORG_CLIENT_ERR_CRYPTO);
            c->epoch_started = now_ms;
        }
        if (c->route == BORG_ROUTE_THIN_RELAY && now_ms + DPOP_REFRESH_EARLY_MS >= c->token_exp) {
            if (mint_token(c)) return auth_block(c, BORG_CLIENT_ERR_CRYPTO);
            return ctl_push(c, BORG_MSG_TOKEN_REFRESH, (const uint8_t *)c->token, c->token_len);
        }
        break;
    default: break;
    }
    return BORG_CLIENT_OK;
}

static uint64_t min_u64(uint64_t a, uint64_t b) { return a < b ? a : b; }

uint64_t borg_client_next_deadline_ms(const BorgClient *c) {
    if (!c) return UINT64_MAX;
    switch (c->link) {
    case BORG_LINK_BACKOFF: return c->retry_at;
    case BORG_LINK_DIALING:
    case BORG_LINK_HANDSHAKING: return c->deadline;
    case BORG_LINK_ONLINE: {
        uint64_t t = c->last_rx + liveness_ms(c);
        uint64_t idle = c->last_rx + PING_IDLE_MS;
        if (c->ping_sent + PING_IDLE_MS > idle) idle = c->ping_sent + PING_IDLE_MS;
        t = min_u64(t, idle);
        if (c->probe_deadline) t = min_u64(t, c->probe_deadline);
        t = min_u64(t, c->epoch_started + c->rekey_interval);
        if (c->route == BORG_ROUTE_THIN_RELAY) t = min_u64(t, c->token_exp - DPOP_REFRESH_EARLY_MS);
        return t;
    }
    default: return UINT64_MAX;
    }
}

/* --------------------------------------------------------- app traffic */

int borg_client_send(BorgClient *c, uint32_t lane, uint32_t kind, uint16_t stream_id, const uint8_t *payload,
                     size_t len) {
    if (!c || lane > BORG_LANE_BULK || kind < BORG_MSG_APP_MIN || kind > 255 || (!payload && len))
        return BORG_CLIENT_ERR_ARG;
    if (lane != BORG_LANE_BULK && len > BORG_FRAME_MAX_PAYLOAD) return BORG_CLIENT_ERR_LIMIT;
    if (c->link != BORG_LINK_ONLINE) return BORG_CLIENT_ERR_STATE;
    return lane_push(c, lane, (uint8_t)kind, stream_id, payload, len, NULL, 0, false);
}

int borg_client_recv_app(BorgClient *c, uint8_t *lane, uint8_t *kind, uint16_t *stream_id, uint8_t *flags,
                         uint8_t *out, size_t cap, size_t *len) {
    if (!c || !len || (!out && cap)) return BORG_CLIENT_ERR_ARG;
    AppMsg *m = c->app_head;
    if (!m) return BORG_CLIENT_IDLE;
    *len = m->len;
    if (cap < m->len) return BORG_CLIENT_ERR_BUFFER;
    if (m->len) memcpy(out, m->data, m->len);
    if (lane) *lane = m->lane;
    if (kind) *kind = m->kind;
    if (stream_id) *stream_id = m->stream_id;
    if (flags) *flags = m->flags;
    c->app_head = m->next;
    if (!c->app_head) c->app_tail = NULL;
    if (m->gen == c->gen && c->link == BORG_LINK_ONLINE) {
        if (m->lane == BORG_LANE_CONTROL) {
            c->app_l0_bytes -= m->len;
        } else {
            c->rx_consumed[m->lane] += m->wire_len;
            maybe_grant(c, m->lane);
        }
    }
    free(m);
    return BORG_CLIENT_OK;
}

/* --------------------------------------------------------------- outbox */

int borg_client_enqueue_command(BorgClient *c, uint32_t kind, uint8_t priority, const uint8_t *session_id,
                                const uint8_t *body, size_t body_len, uint64_t now_ms, uint8_t *cmd_id_out) {
    static const uint8_t zero[16];
    if (!c || kind < BORG_MSG_CMD_PROMPT || kind > BORG_MSG_CMD_APPROVE || (!body && body_len)) return BORG_CLIENT_ERR_ARG;
    if (body_len > CMD_BODY_MAX) return BORG_CLIENT_ERR_LIMIT;
    c->now = now_ms;
    uint8_t id[16];
    if (borg_random_bytes(id, 16)) return BORG_CLIENT_ERR_CRYPTO;
    for (int i = 0; i < 6; i++) id[i] = (uint8_t)(now_ms >> (40 - 8 * i)); /* UUIDv7: unix_ms BE48 */
    id[6] = (uint8_t)(0x70 | (id[6] & 0x0f));
    id[8] = (uint8_t)(0x80 | (id[8] & 0x3f));
    if (db_exec(c, "PRAGMA synchronous=FULL")) return BORG_CLIENT_ERR_DB;
    sqlite3_stmt *s = stmt(c, S_OB_PUT);
    sqlite3_bind_blob(s, 1, id, 16, SQLITE_STATIC);
    sqlite3_bind_int(s, 2, (int)kind);
    sqlite3_bind_int(s, 3, priority);
    sqlite3_bind_blob(s, 4, session_id ? session_id : zero, 16, SQLITE_STATIC);
    sqlite3_bind_blob(s, 5, body_len ? (const void *)body : "", (int)body_len, SQLITE_STATIC);
    sqlite3_bind_int64(s, 6, (sqlite3_int64)now_ms);
    int rc = step_done(s);
    db_exec(c, "PRAGMA synchronous=NORMAL");
    if (rc) return rc;
    if (cmd_id_out) memcpy(cmd_id_out, id, 16);
    return outbox_refill(c);
}

int borg_client_outbox_count(const BorgClient *c, uint32_t *count) {
    if (!c || !count) return BORG_CLIENT_ERR_ARG;
    sqlite3_stmt *s = c->st[S_OB_COUNT];
    sqlite3_reset(s);
    int rc = sqlite3_step(s);
    if (rc == SQLITE_ROW) *count = (uint32_t)sqlite3_column_int64(s, 0);
    sqlite3_reset(s);
    return rc == SQLITE_ROW ? BORG_CLIENT_OK : BORG_CLIENT_ERR_DB;
}

/* ---------------------------------------------------------------- cache */

int borg_client_subscribe(BorgClient *c, const uint8_t *session_id) {
    if (!c || !session_id) return BORG_CLIENT_ERR_ARG;
    Session *s = sess_add(c, session_id);
    if (!s) return BORG_CLIENT_ERR_NOMEM;
    if (s->subscribed) return BORG_CLIENT_OK;
    sqlite3_stmt *st = stmt(c, S_SESS_ENSURE);
    bind_id(st, 1, session_id);
    if (step_done(st)) return BORG_CLIENT_ERR_DB;
    st = stmt(c, S_SESS_SUB);
    bind_id(st, 1, session_id);
    if (step_done(st)) return BORG_CLIENT_ERR_DB;
    s->subscribed = true;
    if (c->link == BORG_LINK_ONLINE && s->state == BORG_SYNC_DETACHED)
        return request_snapshot(c, s, BORG_MSG_SUBSCRIBE);
    return BORG_CLIENT_OK;
}

int borg_client_list_sessions(BorgClient *c, BorgSessionInfo *out, size_t cap, size_t *count) {
    if (!c || !count || (!out && cap)) return BORG_CLIENT_ERR_ARG;
    sqlite3_stmt *s = stmt(c, S_SESS_LIST);
    size_t n = 0;
    int rc;
    while ((rc = sqlite3_step(s)) == SQLITE_ROW) {
        if (n < cap && sqlite3_column_bytes(s, 0) == 16) {
            BorgSessionInfo *i = &out[n];
            memset(i, 0, sizeof(*i));
            memcpy(i->session_id, sqlite3_column_blob(s, 0), 16);
            i->last_applied_seq = (uint64_t)sqlite3_column_int64(s, 1);
            i->summary_updated_ms = (uint64_t)sqlite3_column_int64(s, 2);
            i->subscribed = (uint32_t)sqlite3_column_int(s, 3);
            i->summary_len = (uint32_t)sqlite3_column_int(s, 4);
            i->block_count = (uint32_t)sqlite3_column_int(s, 5);
            Session *m = sess_find(c, i->session_id);
            i->sync_state = m ? m->state : BORG_SYNC_DETACHED;
        }
        n++;
    }
    sqlite3_reset(s);
    *count = n;
    return rc == SQLITE_DONE ? BORG_CLIENT_OK : BORG_CLIENT_ERR_DB;
}

int borg_client_get_summary(BorgClient *c, const uint8_t *session_id, uint8_t *out, size_t cap, size_t *len) {
    if (!c || !session_id || !len || (!out && cap)) return BORG_CLIENT_ERR_ARG;
    sqlite3_stmt *s = stmt(c, S_SUMMARY_GET);
    bind_id(s, 1, session_id);
    int rc = sqlite3_step(s);
    if (rc != SQLITE_ROW || sqlite3_column_type(s, 0) == SQLITE_NULL) {
        sqlite3_reset(s);
        return rc == SQLITE_ROW || rc == SQLITE_DONE ? BORG_CLIENT_ERR_NOT_FOUND : BORG_CLIENT_ERR_DB;
    }
    size_t n = (size_t)sqlite3_column_bytes(s, 0);
    *len = n;
    rc = cap < n ? BORG_CLIENT_ERR_BUFFER : BORG_CLIENT_OK;
    if (!rc && n) memcpy(out, sqlite3_column_blob(s, 0), n);
    sqlite3_reset(s);
    return rc;
}

int borg_client_list_blocks(BorgClient *c, const uint8_t *session_id, uint64_t *block_ids, size_t cap,
                            size_t *count) {
    if (!c || !session_id || !count || (!block_ids && cap)) return BORG_CLIENT_ERR_ARG;
    sqlite3_stmt *s = stmt(c, S_BLOCK_LIST);
    bind_id(s, 1, session_id);
    size_t n = 0;
    int rc;
    while ((rc = sqlite3_step(s)) == SQLITE_ROW) {
        if (n < cap) block_ids[n] = (uint64_t)sqlite3_column_int64(s, 0);
        n++;
    }
    sqlite3_reset(s);
    *count = n;
    return rc == SQLITE_DONE ? BORG_CLIENT_OK : BORG_CLIENT_ERR_DB;
}

int borg_client_get_block(BorgClient *c, const uint8_t *session_id, uint64_t block_id, uint8_t *out, size_t cap,
                          size_t *len, uint64_t *seq) {
    if (!c || !session_id || !len || (!out && cap)) return BORG_CLIENT_ERR_ARG;
    sqlite3_stmt *s = stmt(c, S_BLOCK_GET);
    bind_id(s, 1, session_id);
    sqlite3_bind_int64(s, 2, (sqlite3_int64)block_id);
    int rc = sqlite3_step(s);
    if (rc != SQLITE_ROW) {
        sqlite3_reset(s);
        return rc == SQLITE_DONE ? BORG_CLIENT_ERR_NOT_FOUND : BORG_CLIENT_ERR_DB;
    }
    size_t n = (size_t)sqlite3_column_bytes(s, 0);
    *len = n;
    if (seq) *seq = (uint64_t)sqlite3_column_int64(s, 1);
    rc = cap < n ? BORG_CLIENT_ERR_BUFFER : BORG_CLIENT_OK;
    if (!rc && n) memcpy(out, sqlite3_column_blob(s, 0), n);
    sqlite3_reset(s);
    return rc;
}

int borg_client_sync_state(const BorgClient *c, const uint8_t *session_id, uint32_t *state,
                           uint64_t *last_applied_seq) {
    if (!c || !session_id) return BORG_CLIENT_ERR_ARG;
    for (size_t i = 0; i < c->nsess; i++)
        if (!memcmp(c->sess[i].id, session_id, 16)) {
            if (state) *state = c->sess[i].state;
            if (last_applied_seq) *last_applied_seq = c->sess[i].last_seq;
            return BORG_CLIENT_OK;
        }
    return BORG_CLIENT_ERR_NOT_FOUND;
}

/* -------------------------------------------------------- introspection */

uint32_t borg_client_link_state(const BorgClient *c) { return c ? c->link : BORG_LINK_DISCONNECTED; }
uint64_t borg_client_link_gen(const BorgClient *c) { return c ? c->gen : 0; }
uint32_t borg_client_route(const BorgClient *c) { return c ? c->route : BORG_ROUTE_NONE; }
uint64_t borg_client_retry_at_ms(const BorgClient *c) {
    return c && c->link == BORG_LINK_BACKOFF ? c->retry_at : 0;
}

int borg_client_epochs(const BorgClient *c, uint32_t *tx_epoch, uint32_t *rx_epoch) {
    if (!c) return BORG_CLIENT_ERR_ARG;
    if (!c->ch) return BORG_CLIENT_ERR_STATE;
    return borg_aead_epochs(c->ch, tx_epoch, rx_epoch) ? BORG_CLIENT_ERR_CRYPTO : BORG_CLIENT_OK;
}

int borg_client_relay_token(const BorgClient *c, char *out, size_t cap, size_t *out_len) {
    if (!c || !out_len || (!out && cap)) return BORG_CLIENT_ERR_ARG;
    if (!c->token_len) return BORG_CLIENT_ERR_NOT_FOUND;
    *out_len = c->token_len;
    if (cap <= c->token_len) return BORG_CLIENT_ERR_BUFFER;
    memcpy(out, c->token, c->token_len + 1);
    return BORG_CLIENT_OK;
}

int borg_client_stats(const BorgClient *c, BorgClientStats *out) {
    if (!c || !out) return BORG_CLIENT_ERR_ARG;
    *out = c->stats;
    out->tx_credit[0] = UINT64_MAX;
    for (int i = 0; i < 4; i++) {
        out->bytes_queued[i] = c->lanes[i].bytes;
        if (i) out->tx_credit[i] = c->tx_credit[i];
    }
    out->srtt_ms = c->srtt;
    return BORG_CLIENT_OK;
}

/* ------------------------------------------------------------ lifecycle */

static int db_open(BorgClient *c, const char *path) {
    if (sqlite3_open_v2(path, &c->db, SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE | SQLITE_OPEN_NOMUTEX, NULL) !=
        SQLITE_OK)
        return BORG_CLIENT_ERR_DB;
    if (db_exec(c, "PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA temp_store=MEMORY;") ||
        db_exec(c, SCHEMA) || db_exec(c, "UPDATE outbox SET sent_gen=0 WHERE sent_gen!=0"))
        return BORG_CLIENT_ERR_DB;
    for (int i = 0; i < S_COUNT; i++)
        if (sqlite3_prepare_v3(c->db, SQL[i], -1, SQLITE_PREPARE_PERSISTENT, &c->st[i], NULL) != SQLITE_OK)
            return BORG_CLIENT_ERR_DB;
    sqlite3_stmt *s;
    if (sqlite3_prepare_v2(c->db, "SELECT session_id,last_applied_seq,subscribed FROM sessions", -1, &s, NULL) !=
        SQLITE_OK)
        return BORG_CLIENT_ERR_DB;
    int rc;
    while ((rc = sqlite3_step(s)) == SQLITE_ROW) {
        if (sqlite3_column_bytes(s, 0) != 16) continue;
        Session *m = sess_add(c, sqlite3_column_blob(s, 0));
        if (!m) {
            rc = SQLITE_NOMEM;
            break;
        }
        m->last_seq = (uint64_t)sqlite3_column_int64(s, 1);
        m->subscribed = sqlite3_column_int(s, 2) != 0;
    }
    sqlite3_finalize(s);
    return rc == SQLITE_DONE ? BORG_CLIENT_OK : BORG_CLIENT_ERR_DB;
}

#define DEF(v, d) ((v) ? (v) : (d))

int borg_client_new(const BorgClientConfig *cfg, BorgClient **out) {
    if (!cfg || !out || !cfg->db_path || !cfg->identity_private || !cfg->server_identity_public || !cfg->psk)
        return BORG_CLIENT_ERR_ARG;
    uint16_t suite = DEF(cfg->suite, (uint16_t)BORG_SUITE_STANDARD);
    if (!borg_suite_is_supported(suite) || cfg->dpop_ttl_ms > BORG_DPOP_MAX_LIFETIME_MS ||
        (cfg->dpop_ttl_ms && cfg->dpop_ttl_ms < 2 * DPOP_REFRESH_EARLY_MS) ||
        cfg->rekey_max_frames > BORG_REKEY_MAX_FRAMES || cfg->rekey_max_bytes > BORG_REKEY_MAX_BYTES)
        return BORG_CLIENT_ERR_ARG;
    *out = NULL;
    BorgClient *c = calloc(1, sizeof(*c));
    if (!c) return BORG_CLIENT_ERR_NOMEM;
    int rc = BORG_CLIENT_OK;
    c->rx = malloc(RX_CAP);
    c->pt = malloc(BORG_FRAME_MAX_PAYLOAD + 1);
    c->scratch = malloc(borg_zstd_compress_bound(BORG_FRAME_MAX_PAYLOAD) + 1);
    if (!c->rx || !c->pt || !c->scratch) rc = BORG_CLIENT_ERR_NOMEM;
    if (!rc && (borg_identity_deserialize_private(cfg->identity_private, cfg->identity_private_len, &c->self) ||
                borg_identity_deserialize_public(cfg->server_identity_public, cfg->server_identity_public_len,
                                                 &c->server)))
        rc = BORG_CLIENT_ERR_ARG;
    if (!rc && (borg_identity_suite(c->self) != suite || borg_identity_suite(c->server) != suite))
        rc = BORG_CLIENT_ERR_ARG;
    if (!rc && cfg->root_public &&
        borg_root_verify_cert(cfg->root_public, cfg->root_public_len, cfg->server_identity_public,
                              cfg->server_identity_public_len, cfg->server_cert_sig, cfg->server_cert_sig_len))
        rc = BORG_CLIENT_ERR_AUTH;
    if (rc) {
        borg_client_free(c);
        return rc;
    }
    memcpy(c->psk, cfg->psk, BORG_PSK_LEN);
    if (cfg->relay_host_id) {
        memcpy(c->relay_host, cfg->relay_host_id, 16);
        c->has_relay_host = true;
    }
    c->suite = suite;
    c->rekey_frames = cfg->rekey_max_frames;
    c->rekey_bytes = cfg->rekey_max_bytes;
    c->rekey_interval = DEF(cfg->rekey_interval_ms, 3600000u);
    c->backoff_base = DEF(cfg->backoff_base_ms, 500u);
    c->backoff_max = DEF(cfg->backoff_max_ms, 30000u);
    c->connect_timeout = DEF(cfg->connect_timeout_ms, 10000u);
    c->dpop_ttl = DEF(cfg->dpop_ttl_ms, 600000u);
    c->initial_credit = DEF(cfg->initial_credit, 262144u);
    static const uint32_t lane_caps[4] = {65536u, 1u << 20, 1u << 20, 16u << 20};
    for (int i = 0; i < 4; i++) c->lane_cap[i] = DEF(cfg->lane_queue_cap[i], lane_caps[i]);
    c->snap_max = DEF(cfg->max_snapshot_bytes, 16u << 20);
    c->snap_raw_max = DEF(cfg->max_snapshot_raw_bytes, 64u << 20);
    c->rng = cfg->jitter_seed;
    if (!c->rng && borg_random_bytes((uint8_t *)&c->rng, sizeof(c->rng))) rc = BORG_CLIENT_ERR_CRYPTO;
    c->route = BORG_ROUTE_NONE;
    if (!rc) rc = db_open(c, cfg->db_path);
    if (rc) {
        borg_client_free(c);
        return rc;
    }
    *out = c;
    return BORG_CLIENT_OK;
}

void borg_client_free(BorgClient *c) {
    if (!c) return;
    borg_handshake_free(c->hs);
    borg_aead_free(c->ch);
    borg_identity_free(c->self);
    borg_identity_free(c->server);
    for (int i = 0; i < 4; i++) lane_clear(&c->lanes[i]);
    for (AppMsg *m = c->app_head, *n; m; m = n) {
        n = m->next;
        free(m);
    }
    for (size_t i = 0; i < c->nsess; i++) free(c->sess[i].snap);
    free(c->sess);
    for (int i = 0; i < S_COUNT; i++) sqlite3_finalize(c->st[i]);
    sqlite3_close(c->db);
    if (c->pt) wipe(c->pt, BORG_FRAME_MAX_PAYLOAD + 1);
    free(c->rx);
    free(c->pt);
    free(c->scratch);
    free(c->ev);
    wipe(c, sizeof(*c));
    free(c);
}
