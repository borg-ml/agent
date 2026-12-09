/* borg_client.c - shared Borg Protocol v2 client engine (sans-IO, single-threaded, no globals). */
#ifndef _WIN32
#ifndef _POSIX_C_SOURCE
#define _POSIX_C_SOURCE 200809L
#endif
#include <errno.h>
#include <signal.h>
#include <unistd.h>
#else
#include <windows.h>
#endif

#include "borg_client.h"

#include <stdbool.h>
#include <stdlib.h>
#include <string.h>

#include <openssl/evp.h>
#include <openssl/rand.h>
#include <sqlite3.h>

#include "borg_crypto.h"

#define RX_CAP (BORG_CLIENT_MAX_UNIT + 2u)
#define HS_RECORD_MAX (2u + BORG_HANDSHAKE_MAX_MSG_LEN)
#define EVENTS_MAX 65536u
#define DB_BUSY_TIMEOUT_MS 5000
#define PING_IDLE_MS 5000u /* keepalive before Welcome negotiates heartbeatMs */
#define HEARTBEAT_MIN_MS 1000u
#define LIVENESS_MIN_MS 12000u
#define PROBE_MS 2500u
#define DPOP_REFRESH_EARLY_MS 60000u
#define ZSTD_MIN_LEN 512u
#define CREDIT_WINDOW_MAX (64u << 20)
#define SNAP_MAX_FAILURES 3u
#define SNAP_MAX_BLOCKS (1u << 20)
#define COPY_DEPTH_MAX 64u
#define TOKEN_REFRESH_MAX BORG_DPOP_MAX_TOKEN_LEN /* 6400u: TokenRefresh.dpopToken $maxLen */

/* ------------------------------------------------------------------ utils */

static void put_le16(uint8_t *p, uint16_t v) {
    p[0] = (uint8_t)v;
    p[1] = (uint8_t)(v >> 8);
}
static uint16_t get_le16(const uint8_t *p) { return (uint16_t)(p[0] | (p[1] << 8)); }
static void put_le32(uint8_t *p, uint32_t v) {
    for (int i = 0; i < 4; i++) p[i] = (uint8_t)(v >> (8 * i));
}
static void put_le64(uint8_t *p, uint64_t v) {
    for (int i = 0; i < 8; i++) p[i] = (uint8_t)(v >> (8 * i));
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
static uint64_t min_u64(uint64_t a, uint64_t b) { return a < b ? a : b; }

/* Codec failures: size limits stay LIMIT, everything else is a protocol violation. */
static int proto_rc(int rc) {
    return rc == BORG_PROTO_OK ? BORG_CLIENT_OK : rc == BORG_PROTO_ERR_LIMIT ? BORG_CLIENT_ERR_LIMIT
                                                                             : BORG_CLIENT_ERR_PROTOCOL;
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
    [BORG_SYNC_DETACHED] = B(BORG_SYNC_SNAPSHOT_SYNC) | B(BORG_SYNC_LIVE),
    [BORG_SYNC_SNAPSHOT_SYNC] = B(BORG_SYNC_LIVE) | B(BORG_SYNC_NEEDS_RESYNC) | B(BORG_SYNC_DETACHED),
    [BORG_SYNC_LIVE] = B(BORG_SYNC_NEEDS_RESYNC) | B(BORG_SYNC_SNAPSHOT_SYNC) | B(BORG_SYNC_DETACHED),
    [BORG_SYNC_NEEDS_RESYNC] = B(BORG_SYNC_SNAPSHOT_SYNC) | B(BORG_SYNC_DETACHED),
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
    size_t len;
    uint8_t kind, flags;
    uint8_t data[];
} Msg;

typedef struct {
    Msg *head, *tail;
    uint64_t bytes;
    bool more; /* outbox rows for this lane were skipped because the lane was full */
} Lane;

typedef struct {
    uint64_t block_id, seq, created_ms;
    uint8_t *data;
    size_t len;
} SnapBlock;

typedef struct {
    uint8_t id[16];
    uint64_t last_seq;
    uint32_t state;
    uint32_t snap_failures;
    bool subscribed;
    /* snapshot reassembly (SNAPSHOT_SYNC) */
    bool snap_active;
    uint32_t snap_id, snap_count, snap_next;
    uint64_t snap_base;
    SnapBlock *snap;
    size_t snap_bytes;
} Session;

typedef struct {
    BorgClientEvent e;
    uint8_t *buf;    /* owned copy of e.capnp */
    uint64_t gen;    /* link the receive credit below belongs to */
    uint32_t credit; /* frame bytes returned to the daemon when the app polls this event */
    uint8_t lane;
} EvItem;

enum {
    S_SESS_ENSURE, S_SESS_SEQ, S_SESS_SUB, S_SUMMARY_PUT, S_SESS_LIST, S_BLOCK_PUT, S_BLOCK_GET, S_BLOCK_DEL_ALL,
    S_BLOCK_LIST, S_OB_PUT, S_OB_NEXT, S_OB_CLAIM, S_OB_RELEASE, S_OB_DEL, S_OB_DROP, S_OB_COUNT, S_META_PUT, S_COUNT
};
static const char *const SQL[S_COUNT] = {
    [S_SESS_ENSURE] = "INSERT OR IGNORE INTO sessions(session_id) VALUES(?1)",
    [S_SESS_SEQ] = "UPDATE sessions SET last_applied_seq=?2 WHERE session_id=?1",
    [S_SESS_SUB] = "UPDATE sessions SET subscribed=?2 WHERE session_id=?1",
    [S_SUMMARY_PUT] = "INSERT INTO sessions(session_id,updated_at_ms,state,unread,pending_approvals,archived,title,"
                      "summary) VALUES(?1,?2,?3,?4,?5,?6,?7,?8) ON CONFLICT(session_id) DO UPDATE SET "
                      "updated_at_ms=excluded.updated_at_ms,state=excluded.state,unread=excluded.unread,"
                      "pending_approvals=excluded.pending_approvals,archived=excluded.archived,"
                      "title=excluded.title,summary=excluded.summary "
                      "WHERE excluded.updated_at_ms>=sessions.updated_at_ms",
    [S_SESS_LIST] = "SELECT session_id,last_applied_seq,updated_at_ms,subscribed,state,unread,pending_approvals,"
                    "archived,summary FROM sessions ORDER BY updated_at_ms DESC, session_id",
    [S_BLOCK_PUT] = "INSERT INTO blocks(session_id,block_id,seq,block,created_ms) VALUES(?1,?2,?3,?4,?5) "
                    "ON CONFLICT(session_id,block_id) DO UPDATE SET seq=excluded.seq,block=excluded.block,"
                    "created_ms=CASE WHEN excluded.created_ms>0 THEN excluded.created_ms ELSE blocks.created_ms END",
    [S_BLOCK_GET] = "SELECT block FROM blocks WHERE session_id=?1 AND block_id=?2",
    [S_BLOCK_DEL_ALL] = "DELETE FROM blocks WHERE session_id=?1",
    [S_BLOCK_LIST] = "SELECT block_id,seq,block,created_ms FROM blocks WHERE session_id=?1 ORDER BY block_id",
    [S_OB_PUT] = "INSERT OR IGNORE INTO outbox(cmd_id,kind,payload,created_ms,sent_gen) VALUES(?1,?2,?3,?4,?5)",
    [S_OB_NEXT] = "SELECT seq,kind,payload,sent_gen FROM outbox WHERE seq>?1 ORDER BY seq LIMIT 1",
    [S_OB_CLAIM] = "UPDATE outbox SET sent_gen=?2 WHERE seq=?1 AND sent_gen=?3",
    [S_OB_RELEASE] = "UPDATE outbox SET sent_gen=0 WHERE sent_gen=?1",
    [S_OB_DEL] = "DELETE FROM outbox WHERE cmd_id=?1",
    [S_OB_DROP] = "DELETE FROM outbox WHERE seq=?1",
    [S_OB_COUNT] = "SELECT sent_gen FROM outbox",
    [S_META_PUT] = "INSERT OR REPLACE INTO meta(k,v) VALUES(?1,?2)",
};

#define SCHEMA_VERSION 3
static const char SCHEMA[] =
    "CREATE TABLE IF NOT EXISTS sessions("
    " session_id BLOB PRIMARY KEY NOT NULL,"
    " subscribed INTEGER NOT NULL DEFAULT 0,"
    " last_applied_seq INTEGER NOT NULL DEFAULT 0,"
    " updated_at_ms INTEGER NOT NULL DEFAULT 0,"
    " state INTEGER NOT NULL DEFAULT 0,"
    " unread INTEGER NOT NULL DEFAULT 0,"
    " pending_approvals INTEGER NOT NULL DEFAULT 0,"
    " archived INTEGER NOT NULL DEFAULT 0,"
    " title TEXT,"
    " summary BLOB) WITHOUT ROWID;"
    "CREATE INDEX IF NOT EXISTS sessions_recent ON sessions(updated_at_ms DESC);"
    "CREATE TABLE IF NOT EXISTS blocks("
    " session_id BLOB NOT NULL,"
    " block_id INTEGER NOT NULL,"
    " seq INTEGER NOT NULL,"
    " block BLOB NOT NULL,"
    " created_ms INTEGER NOT NULL DEFAULT 0,"
    " PRIMARY KEY(session_id, block_id)) WITHOUT ROWID;"
    "CREATE TABLE IF NOT EXISTS outbox("
    " seq INTEGER PRIMARY KEY AUTOINCREMENT,"
    " cmd_id BLOB NOT NULL UNIQUE,"
    " kind INTEGER NOT NULL,"
    " payload BLOB NOT NULL,"
    " created_ms INTEGER NOT NULL,"
    " sent_gen INTEGER NOT NULL DEFAULT 0);"
    "CREATE TABLE IF NOT EXISTS meta(k TEXT PRIMARY KEY NOT NULL, v BLOB) WITHOUT ROWID;"
    "PRAGMA user_version=3;";

struct BorgClient {
    /* configuration */
    BorgIdentity *self, *server;
    uint8_t psk[BORG_PSK_LEN];
    uint8_t relay_host[16];
    bool has_relay_host;
    bool has_expected_pair;           /* opened by borg_client_new_pairing */
    uint8_t expected_host_id[16], expected_root_sha256[32];
    uint16_t suite, platform;
    uint32_t render_caps;
    char client_version[65], device_name[129];
    uint64_t rekey_frames, rekey_bytes;
    uint32_t rekey_interval, backoff_base, backoff_max, connect_timeout, dpop_ttl, initial_credit;
    uint32_t lane_cap[4], snap_max;

    sqlite3 *db;
    sqlite3_stmt *st[S_COUNT];
    bool in_batch;
    bool memory_only;
    int64_t owner_id;
    int64_t ob_cursor[4];
    bool ob_has_owned;

    /* link supervisor */
    uint32_t link, route, attempt;
    uint8_t routes, tried;
    bool gen_live; /* the attempt identified by gen still owns a transport */
    uint64_t gen, now, rng;
    uint64_t deadline, retry_at, last_rx, ping_sent, ping_nonce, probe_deadline, srtt, epoch_started;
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

    /* application session (after Welcome) */
    bool welcomed, peer_fatal;
    uint32_t heartbeat, window;
    uint64_t daemon_epoch;
    uint8_t resume_token[64];
    size_t resume_len;

    /* QoS */
    Lane lanes[4];
    uint64_t rx_credit[4], rx_consumed[4], rx_frames[4];
    uint32_t frame_credit; /* credit of the frame being processed, not yet attached to an event */
    uint8_t frame_lane;

    /* sync */
    Session *sess;
    size_t nsess, sess_cap;
    bool has_focus, focus_nonempty;
    uint8_t focus_id[16];

    /* events */
    EvItem *ev;
    size_t ev_head, ev_len, ev_cap;
    uint8_t *ev_cur; /* capnp of the last polled event */

    /* cache views */
    BorgCachedSession *view_sess;
    uint8_t *view_sess_data;
    BorgCachedBlock *view_blocks;
    uint8_t *view_blocks_data;

    BorgClientStats stats;
};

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

static bool db_err_is_disk_full(const BorgClient *c) {
    if (!c || !c->db) return false;
    int base = sqlite3_errcode(c->db) & 0xff;
    return base == SQLITE_FULL || base == SQLITE_IOERR || base == SQLITE_READONLY ||
           base == SQLITE_CANTOPEN || base == SQLITE_NOLFS;
}

/* 2: owned by c, 1: unowned/legacy or owned by a dead process (claimable), 0: owned by another live client. */
static int outbox_owner_state(const BorgClient *c, int64_t row_owner) {
    if (row_owner == c->owner_id) return 2;
    if (row_owner <= 0 || ((uint64_t)row_owner >> 32) == 0) return 1;
#ifndef _WIN32
    uint32_t pid = (uint32_t)((uint64_t)row_owner >> 32);
    if (pid != (uint32_t)getpid() && kill((pid_t)pid, 0) == -1 && errno == ESRCH) return 1;
#endif
    return 0;
}

/* Switches an active file-backed client DB to an in-memory SQLite DB when disk writes hit
 * SQLITE_FULL / SQLITE_IOERR (e.g. 0 bytes free on disk), preserving readable state in RAM. */
static int db_switch_to_memory(BorgClient *c) {
    if (!c || c->memory_only || !db_err_is_disk_full(c)) return BORG_CLIENT_ERR_DB;
    if (c->in_batch) {
        sqlite3_exec(c->db, "ROLLBACK", NULL, NULL, NULL);
        c->in_batch = false;
    }
    sqlite3 *mem = NULL;
    if (sqlite3_open_v2(":memory:", &mem, SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE | SQLITE_OPEN_NOMUTEX, NULL) !=
        SQLITE_OK) {
        if (mem) sqlite3_close(mem);
        return BORG_CLIENT_ERR_DB;
    }
    if (sqlite3_exec(mem, "PRAGMA temp_store=MEMORY;", NULL, NULL, NULL) != SQLITE_OK ||
        sqlite3_exec(mem, SCHEMA, NULL, NULL, NULL) != SQLITE_OK) {
        sqlite3_close(mem);
        return BORG_CLIENT_ERR_DB;
    }
    sqlite3_stmt *nst[S_COUNT] = {0};
    for (int i = 0; i < S_COUNT; i++) {
        if (sqlite3_prepare_v3(mem, SQL[i], -1, SQLITE_PREPARE_PERSISTENT, &nst[i], NULL) != SQLITE_OK) {
            for (int j = 0; j < i; j++) sqlite3_finalize(nst[j]);
            sqlite3_close(mem);
            return BORG_CLIENT_ERR_DB;
        }
    }
    /* Best-effort copy of readable meta, sessions, blocks, and outbox rows into memory. */
    sqlite3_stmt *q = NULL;
    if (sqlite3_prepare_v2(c->db, "SELECT k,v FROM meta", -1, &q, NULL) == SQLITE_OK) {
        while (sqlite3_step(q) == SQLITE_ROW) {
            sqlite3_stmt *ins = nst[S_META_PUT];
            sqlite3_reset(ins);
            sqlite3_clear_bindings(ins);
            sqlite3_bind_text(ins, 1, (const char *)sqlite3_column_text(q, 0), sqlite3_column_bytes(q, 0),
                              SQLITE_TRANSIENT);
            const void *vb = sqlite3_column_blob(q, 1);
            sqlite3_bind_blob(ins, 2, vb ? vb : "", sqlite3_column_bytes(q, 1), SQLITE_TRANSIENT);
            sqlite3_step(ins);
            sqlite3_reset(ins);
        }
        sqlite3_finalize(q);
    }
    if (c->resume_len) {
        sqlite3_stmt *ins = nst[S_META_PUT];
        sqlite3_reset(ins);
        sqlite3_clear_bindings(ins);
        sqlite3_bind_text(ins, 1, "resume_token", -1, SQLITE_STATIC);
        sqlite3_bind_blob(ins, 2, c->resume_token, (int)c->resume_len, SQLITE_TRANSIENT);
        sqlite3_step(ins);
        sqlite3_reset(ins);
    }
    if (sqlite3_prepare_v2(c->db,
                           "SELECT session_id,subscribed,last_applied_seq,updated_at_ms,state,unread,"
                           "pending_approvals,archived,title,summary FROM sessions",
                           -1, &q, NULL) == SQLITE_OK) {
        sqlite3_stmt *ins = NULL;
        if (sqlite3_prepare_v2(mem,
                               "INSERT OR REPLACE INTO sessions(session_id,subscribed,last_applied_seq,updated_at_ms,"
                               "state,unread,pending_approvals,archived,title,summary) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
                               -1, &ins, NULL) == SQLITE_OK) {
            while (sqlite3_step(q) == SQLITE_ROW) {
                sqlite3_reset(ins);
                sqlite3_clear_bindings(ins);
                sqlite3_bind_blob(ins, 1, sqlite3_column_blob(q, 0), sqlite3_column_bytes(q, 0), SQLITE_TRANSIENT);
                sqlite3_bind_int64(ins, 2, sqlite3_column_int64(q, 1));
                sqlite3_bind_int64(ins, 3, sqlite3_column_int64(q, 2));
                sqlite3_bind_int64(ins, 4, sqlite3_column_int64(q, 3));
                sqlite3_bind_int64(ins, 5, sqlite3_column_int64(q, 4));
                sqlite3_bind_int64(ins, 6, sqlite3_column_int64(q, 5));
                sqlite3_bind_int64(ins, 7, sqlite3_column_int64(q, 6));
                sqlite3_bind_int64(ins, 8, sqlite3_column_int64(q, 7));
                const unsigned char *tt = sqlite3_column_text(q, 8);
                if (tt) sqlite3_bind_text(ins, 9, (const char *)tt, sqlite3_column_bytes(q, 8), SQLITE_TRANSIENT);
                else sqlite3_bind_null(ins, 9);
                const void *sb = sqlite3_column_blob(q, 9);
                if (sb) sqlite3_bind_blob(ins, 10, sb, sqlite3_column_bytes(q, 9), SQLITE_TRANSIENT);
                else sqlite3_bind_null(ins, 10);
                sqlite3_step(ins);
            }
            sqlite3_finalize(ins);
        }
        sqlite3_finalize(q);
    }
    if (sqlite3_prepare_v2(c->db, "SELECT session_id,block_id,seq,block,created_ms FROM blocks", -1, &q, NULL) ==
        SQLITE_OK) {
        while (sqlite3_step(q) == SQLITE_ROW) {
            sqlite3_stmt *ins = nst[S_BLOCK_PUT];
            sqlite3_reset(ins);
            sqlite3_clear_bindings(ins);
            sqlite3_bind_blob(ins, 1, sqlite3_column_blob(q, 0), sqlite3_column_bytes(q, 0), SQLITE_TRANSIENT);
            sqlite3_bind_int64(ins, 2, sqlite3_column_int64(q, 1));
            sqlite3_bind_int64(ins, 3, sqlite3_column_int64(q, 2));
            const void *bb = sqlite3_column_blob(q, 3);
            sqlite3_bind_blob(ins, 4, bb ? bb : "", sqlite3_column_bytes(q, 3), SQLITE_TRANSIENT);
            sqlite3_bind_int64(ins, 5, sqlite3_column_int64(q, 4));
            sqlite3_step(ins);
            sqlite3_reset(ins);
        }
        sqlite3_finalize(q);
    }
    if (sqlite3_prepare_v2(c->db, "SELECT seq,cmd_id,kind,payload,created_ms,sent_gen FROM outbox ORDER BY seq", -1,
                           &q, NULL) == SQLITE_OK) {
        sqlite3_stmt *ins = NULL;
        if (sqlite3_prepare_v2(mem,
                               "INSERT OR IGNORE INTO outbox(seq,cmd_id,kind,payload,created_ms,sent_gen) "
                               "VALUES(?1,?2,?3,?4,?5,?6)",
                               -1, &ins, NULL) == SQLITE_OK) {
            while (sqlite3_step(q) == SQLITE_ROW) {
                if (outbox_owner_state(c, sqlite3_column_int64(q, 5)) == 0) continue;
                sqlite3_reset(ins);
                sqlite3_clear_bindings(ins);
                sqlite3_bind_int64(ins, 1, sqlite3_column_int64(q, 0));
                sqlite3_bind_blob(ins, 2, sqlite3_column_blob(q, 1), sqlite3_column_bytes(q, 1), SQLITE_TRANSIENT);
                sqlite3_bind_int(ins, 3, sqlite3_column_int(q, 2));
                const void *pb = sqlite3_column_blob(q, 3);
                sqlite3_bind_blob(ins, 4, pb ? pb : "", sqlite3_column_bytes(q, 3), SQLITE_TRANSIENT);
                sqlite3_bind_int64(ins, 5, sqlite3_column_int64(q, 4));
                sqlite3_bind_int64(ins, 6, c->owner_id);
                sqlite3_step(ins);
            }
            sqlite3_finalize(ins);
        }
        sqlite3_finalize(q);
    }
    /* Ensure every in-RAM session cursor/subscription exists in the memory DB. */
    for (size_t i = 0; i < c->nsess; i++) {
        sqlite3_stmt *e1 = nst[S_SESS_ENSURE];
        sqlite3_reset(e1);
        sqlite3_bind_blob(e1, 1, c->sess[i].id, 16, SQLITE_TRANSIENT);
        sqlite3_step(e1);
        sqlite3_reset(e1);
        sqlite3_stmt *e2 = nst[S_SESS_SEQ];
        sqlite3_reset(e2);
        sqlite3_bind_blob(e2, 1, c->sess[i].id, 16, SQLITE_TRANSIENT);
        sqlite3_bind_int64(e2, 2, (sqlite3_int64)c->sess[i].last_seq);
        sqlite3_step(e2);
        sqlite3_reset(e2);
        sqlite3_stmt *e3 = nst[S_SESS_SUB];
        sqlite3_reset(e3);
        sqlite3_bind_blob(e3, 1, c->sess[i].id, 16, SQLITE_TRANSIENT);
        sqlite3_bind_int(e3, 2, c->sess[i].subscribed ? 1 : 0);
        sqlite3_step(e3);
        sqlite3_reset(e3);
    }
    for (int i = 0; i < S_COUNT; i++) {
        sqlite3_finalize(c->st[i]);
        c->st[i] = nst[i];
    }
    sqlite3_close(c->db);
    c->db = mem;
    c->memory_only = true;
    return BORG_CLIENT_OK;
}

/* Mutations made while processing received bytes share one transaction per
 * transport_recv call; each logical mutation is an all-or-nothing savepoint. */
static int mut_begin(BorgClient *c) {
    if (!c->in_batch) {
        if (db_exec(c, "BEGIN IMMEDIATE")) return BORG_CLIENT_ERR_DB;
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

static void bind_id(sqlite3_stmt *s, int idx, const uint8_t *id) { sqlite3_bind_blob(s, idx, id, 16, SQLITE_TRANSIENT); }

static int block_put(BorgClient *c, const uint8_t *sid, uint64_t block_id, uint64_t seq, const uint8_t *b, size_t n,
                     uint64_t created_ms) {
    sqlite3_stmt *s = stmt(c, S_BLOCK_PUT);
    bind_id(s, 1, sid);
    sqlite3_bind_int64(s, 2, (sqlite3_int64)block_id);
    sqlite3_bind_int64(s, 3, (sqlite3_int64)seq);
    sqlite3_bind_blob(s, 4, b, (int)n, SQLITE_STATIC);
    sqlite3_bind_int64(s, 5, (sqlite3_int64)created_ms);
    return step_done(s);
}

static int seq_write(BorgClient *c, const uint8_t *sid, uint64_t seq) {
    sqlite3_stmt *s = stmt(c, S_SESS_SEQ);
    bind_id(s, 1, sid);
    sqlite3_bind_int64(s, 2, (sqlite3_int64)seq);
    return step_done(s);
}

/* ------------------------------------------------------------ credit */

static int push_built(BorgClient *c, BorgBuilder *b, uint8_t kind);

/* Returns n bytes of lane receive window to the daemon once half of it is consumed. */
static void return_credit(BorgClient *c, uint64_t gen, uint8_t lane, uint32_t n) {
    if (!n || lane == BORG_LANE_L0_CONTROL || lane > BORG_LANE_L3_BULK || gen != c->gen || !c->welcomed) return;
    c->rx_consumed[lane] += n;
    c->rx_frames[lane]++;
    if (c->rx_consumed[lane] < c->window / 2) return;
    BorgBuilder b;
    borg_builder_init(&b, NULL, 0);
    BorgGrantCreditBuilder g = borg_grant_credit_init_root(&b);
    borg_grant_credit_set_lane(g, lane);
    borg_grant_credit_set_credit_bytes(g, (uint32_t)c->rx_consumed[lane]);
    borg_grant_credit_set_credit_frames(g, (uint32_t)c->rx_frames[lane]);
    if (push_built(c, &b, BORG_KIND_GRANT_CREDIT) == BORG_CLIENT_OK) {
        c->rx_credit[lane] += c->rx_consumed[lane];
        c->rx_consumed[lane] = 0;
        c->rx_frames[lane] = 0;
    }
}

/* --------------------------------------------------------------- events */

/* Queues an event with a copy of its Cap'n Proto payload. The credit of the frame being
 * processed rides on the first event it produces and returns when the app polls it. */
static void ev_push(BorgClient *c, const BorgClientEvent *e, const uint8_t *capnp, size_t n) {
    EvItem it;
    memset(&it, 0, sizeof(it));
    it.e = *e;
    it.gen = c->gen;
    if (c->frame_credit) {
        it.credit = c->frame_credit;
        it.lane = c->frame_lane;
        c->frame_credit = 0;
    }
    if (n) {
        if (!(it.buf = malloc(n))) goto drop;
        memcpy(it.buf, capnp, n);
        it.e.capnp_len = n;
    }
    if (c->ev_len == c->ev_cap) {
        size_t ncap = c->ev_cap ? c->ev_cap * 2 : 64;
        EvItem *nv = ncap <= EVENTS_MAX ? malloc(ncap * sizeof(*nv)) : NULL;
        if (!nv) goto drop;
        for (size_t i = 0; i < c->ev_len; i++) nv[i] = c->ev[(c->ev_head + i) % c->ev_cap];
        free(c->ev);
        c->ev = nv;
        c->ev_cap = ncap;
        c->ev_head = 0;
    }
    c->ev[(c->ev_head + c->ev_len++) % c->ev_cap] = it;
    return;
drop:
    free(it.buf);
    c->stats.events_dropped++;
    return_credit(c, it.gen, it.lane, it.credit);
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
    free(c->ev_cur);
    c->ev_cur = NULL;
    if (!c->ev_len) return BORG_CLIENT_IDLE;
    EvItem it = c->ev[c->ev_head];
    c->ev_head = (c->ev_head + 1) % c->ev_cap;
    c->ev_len--;
    c->ev_cur = it.buf;
    *ev = it.e;
    ev->capnp = it.buf;
    return_credit(c, it.gen, it.lane, it.credit);
    return BORG_CLIENT_OK;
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
    for (uint32_t i = 0; i < s->snap_next; i++) free(s->snap[i].data);
    free(s->snap);
    s->snap = NULL;
    s->snap_active = false;
    s->snap_next = s->snap_count = 0;
    s->snap_bytes = 0;
}

static int sync_set(BorgClient *c, Session *s, uint32_t to, int32_t status) {
    snap_reset(s);
    if (s->state == to) return BORG_CLIENT_OK;
    if (!borg_sync_transition_allowed(s->state, to)) return BORG_CLIENT_ERR_STATE;
    BorgClientEvent e = ev_new(c, BORG_EV_SYNC_STATE);
    e.prev_state = s->state;
    e.state = to;
    e.status = status;
    e.seq = s->last_seq;
    memcpy(e.session_id, s->id, 16);
    s->state = to;
    ev_push(c, &e, NULL, 0);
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
    l->more = false;
}

/* Validates a client->daemon message against its kind (schema, lane, size) and queues it on
 * the kind's lane. Engine messages pass bypass_cap (small, protocol-bounded). */
static int lane_push(BorgClient *c, uint8_t kind, const uint8_t *p, size_t len, bool bypass_cap) {
    const BorgMessageInfo *info = borg_message_info(kind);
    if (!info || info->direction != BORG_DIRECTION_CLIENT_TO_DAEMON) return BORG_CLIENT_ERR_ARG;
    BorgMsg m;
    int rc = proto_rc(borg_decode_frame(&m, kind, info->lane, p, len));
    if (rc) return rc;
    Lane *l = &c->lanes[info->lane];
    if (!bypass_cap && l->bytes + len > c->lane_cap[info->lane]) return BORG_CLIENT_ERR_BUSY;
    uint8_t flags = 0;
    size_t clen = 0;
    if (info->lane != BORG_LANE_L3_BULK && len > ZSTD_MIN_LEN &&
        borg_zstd_compress(p, len, 3, c->scratch, borg_zstd_compress_bound(BORG_FRAME_MAX_PAYLOAD), &clen) ==
            BORG_CRYPTO_OK &&
        clen < len)
        flags = BORG_FRAME_FLAG_ZSTD;
    size_t stored = flags ? clen : len;
    Msg *msg = malloc(sizeof(*msg) + stored);
    if (!msg) return BORG_CLIENT_ERR_NOMEM;
    msg->next = NULL;
    msg->len = stored;
    msg->kind = kind;
    msg->flags = flags;
    memcpy(msg->data, flags ? c->scratch : p, stored);
    if (l->tail)
        l->tail->next = msg;
    else
        l->head = msg;
    l->tail = msg;
    l->bytes += stored;
    return BORG_CLIENT_OK;
}

/* Finishes (and validates) a heap builder and queues it bypassing the lane cap. */
static int push_built(BorgClient *c, BorgBuilder *b, uint8_t kind) {
    const uint8_t *p = NULL;
    size_t n = 0;
    int rc = proto_rc(borg_builder_finish(b, kind, &p, &n));
    if (!rc) rc = lane_push(c, kind, p, n, true);
    borg_builder_free(b);
    return rc;
}

static void queue_ping(BorgClient *c) {
    BorgBuilder b;
    borg_builder_init(&b, NULL, 0);
    BorgPingBuilder p = borg_ping_init_root(&b);
    borg_ping_set_nonce(p, ++c->ping_nonce);
    borg_ping_set_sent_at_ms(p, c->now);
    if (push_built(c, &b, BORG_KIND_PING) == BORG_CLIENT_OK) c->ping_sent = c->now;
}

static int queue_hello(BorgClient *c) {
    BorgBuilder b;
    borg_builder_init(&b, NULL, 0);
    BorgHelloBuilder h = borg_hello_init_root(&b);
    borg_hello_set_proto_min(h, BORG_PROTO_VERSION);
    borg_hello_set_proto_max(h, BORG_PROTO_VERSION);
    borg_hello_set_platform(h, c->platform);
    borg_hello_set_client_version(h, c->client_version, strlen(c->client_version));
    borg_hello_set_render_caps(h, c->render_caps);
    if (c->device_name[0]) borg_hello_set_device_name(h, c->device_name, strlen(c->device_name));
    if (c->resume_len) {
        /* Resuming: the newest event seq applied to any cached session. */
        uint64_t last = 0;
        for (size_t i = 0; i < c->nsess; i++)
            if (c->sess[i].last_seq > last) last = c->sess[i].last_seq;
        borg_hello_set_resume_token(h, c->resume_token, c->resume_len);
        borg_hello_set_has_last_event_seq(h, true);
        borg_hello_set_last_event_seq(h, last);
    }
    return push_built(c, &b, BORG_KIND_HELLO);
}

/* SubscribeSession on L0, then the sync FSM: SNAPSHOT_SYNC, or LIVE when resuming without one. */
static int send_subscribe(BorgClient *c, Session *s, bool want_snapshot, uint64_t from_seq) {
    BorgBuilder b;
    borg_builder_init(&b, NULL, 0);
    BorgSubscribeSessionBuilder r = borg_subscribe_session_init_root(&b);
    borg_subscribe_session_set_session_id(r, s->id, 16);
    borg_subscribe_session_set_want_snapshot(r, want_snapshot);
    borg_subscribe_session_set_has_from_seq(r, !want_snapshot || from_seq);
    borg_subscribe_session_set_from_seq(r, from_seq);
    int rc = push_built(c, &b, BORG_KIND_SUBSCRIBE_SESSION);
    if (rc) return rc;
    return sync_set(c, s, want_snapshot ? BORG_SYNC_SNAPSHOT_SYNC : BORG_SYNC_LIVE, 0);
}

static int send_focus(BorgClient *c) {
    static const uint8_t zero_id[16] = {0};
    BorgBuilder b;
    borg_builder_init(&b, NULL, 0);
    BorgFocusSessionBuilder r = borg_focus_session_init_root(&b);
    borg_focus_session_set_session_id(r, c->focus_nonempty ? c->focus_id : zero_id, 16);
    return push_built(c, &b, BORG_KIND_FOCUS_SESSION);
}

/* --------------------------------------------------------------- outbox */

static void ob_advance_ready(BorgClient *c, int64_t seq) {
    for (int i = 0; i < 4; i++)
        if (!c->lanes[i].more && c->ob_cursor[i] < seq) c->ob_cursor[i] = seq;
}

/* Moves unsent outbox rows (FIFO) onto their kind's lane; a full lane is skipped (and
 * refilled as it drains) so a backlog of bulk commands never holds back a lane-0 Cancel.
 * Rows owned by another live client sharing the cache DB are skipped without stealing. */
static int outbox_refill(BorgClient *c) {
    if (c->link != BORG_LINK_ONLINE || !c->welcomed) return BORG_CLIENT_OK;
    for (int i = 0; i < 4; i++)
        if (c->lanes[i].more && !c->lanes[i].head) c->lanes[i].more = false;
    int64_t cursor = INT64_MAX;
    for (int i = 0; i < 4; i++)
        if (!c->lanes[i].more && c->ob_cursor[i] < cursor) cursor = c->ob_cursor[i];
    if (cursor == INT64_MAX) return BORG_CLIENT_OK;
    for (;;) {
        sqlite3_stmt *s = stmt(c, S_OB_NEXT);
        sqlite3_bind_int64(s, 1, cursor);
        int rc = sqlite3_step(s);
        if (rc == SQLITE_DONE) {
            sqlite3_reset(s);
            break;
        }
        if (rc != SQLITE_ROW) {
            sqlite3_reset(s);
            return BORG_CLIENT_ERR_DB;
        }
        int64_t seq = sqlite3_column_int64(s, 0);
        int kind = sqlite3_column_int(s, 1);
        const uint8_t *p = sqlite3_column_blob(s, 2);
        size_t n = (size_t)sqlite3_column_bytes(s, 2);
        int64_t row_owner = sqlite3_column_int64(s, 3);
        cursor = seq;

        int own = outbox_owner_state(c, row_owner);
        if (own == 0) {
            sqlite3_reset(s);
            ob_advance_ready(c, seq);
            continue;
        }
        const BorgMessageInfo *info = kind > 0 && kind < 256 ? borg_message_info((uint8_t)kind) : NULL;
        if (info && (c->lanes[info->lane].more || seq <= c->ob_cursor[info->lane])) {
            sqlite3_reset(s);
            ob_advance_ready(c, seq);
            continue;
        }
        if (info && c->lanes[info->lane].head && c->lanes[info->lane].bytes + n > c->lane_cap[info->lane]) {
            sqlite3_reset(s);
            c->lanes[info->lane].more = true;
            ob_advance_ready(c, seq);
            continue;
        }
        if (own == 1) {
            uint8_t *copy = malloc(n ? n : 1);
            if (!copy) {
                sqlite3_reset(s);
                return BORG_CLIENT_ERR_NOMEM;
            }
            if (n) memcpy(copy, p, n);
            sqlite3_reset(s);
            int claimed = 0;
            for (int attempt = 0; attempt < 2; attempt++) {
                sqlite3_stmt *cs = stmt(c, S_OB_CLAIM);
                sqlite3_bind_int64(cs, 1, seq);
                sqlite3_bind_int64(cs, 2, c->owner_id);
                sqlite3_bind_int64(cs, 3, row_owner);
                int crc = step_done(cs);
                if (!crc) {
                    claimed = sqlite3_changes(c->db);
                    break;
                }
                if (attempt != 0 || db_switch_to_memory(c) != BORG_CLIENT_OK) {
                    free(copy);
                    return BORG_CLIENT_ERR_DB;
                }
            }
            if (!claimed) {
                free(copy);
                ob_advance_ready(c, seq);
                continue;
            }
            c->ob_has_owned = true;
            rc = info && info->mutating ? lane_push(c, (uint8_t)kind, copy, n, true) : BORG_CLIENT_ERR_PROTOCOL;
            free(copy);
        } else {
            rc = info && info->mutating ? lane_push(c, (uint8_t)kind, p, n, true) : BORG_CLIENT_ERR_PROTOCOL;
            sqlite3_reset(s);
        }
        if (rc == BORG_CLIENT_ERR_NOMEM) return rc;
        if (rc) {
            /* A row that no longer validates is dropped from the outbox. */
            for (int attempt = 0; attempt < 2; attempt++) {
                sqlite3_stmt *ds = stmt(c, S_OB_DROP);
                sqlite3_bind_int64(ds, 1, seq);
                if (!step_done(ds)) break;
                if (attempt != 0 || db_switch_to_memory(c) != BORG_CLIENT_OK) return BORG_CLIENT_ERR_DB;
            }
        }
        ob_advance_ready(c, seq);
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
    ev_push(c, &e, NULL, 0);
    return BORG_CLIENT_OK;
}

/* Releases everything bound to the current attempt; the FSM state is left to the caller. */
static void teardown(BorgClient *c) {
    if (c->link == BORG_LINK_DIALING || c->link == BORG_LINK_HANDSHAKING || c->link == BORG_LINK_ONLINE) {
        BorgClientEvent e = ev_new(c, BORG_EV_CLOSE_TRANSPORT);
        ev_push(c, &e, NULL, 0);
    }
    c->gen_live = false;
    c->welcomed = false;
    c->peer_fatal = false;
    borg_handshake_free(c->hs);
    c->hs = NULL;
    borg_aead_free(c->ch);
    c->ch = NULL;
    c->pending_len = 0;
    c->rx_len = 0;
    c->probe_deadline = 0;
    c->ping_sent = 0;
    c->frame_credit = 0;
    for (int i = 0; i < 4; i++) {
        lane_clear(&c->lanes[i]);
        c->ob_cursor[i] = 0;
        c->rx_credit[i] = c->rx_consumed[i] = c->rx_frames[i] = 0;
    }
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
    ev_push(c, &e, NULL, 0);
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

/* ClientFinish sent: the AEAD channel is up. Hello goes first on lane 0; everything else
 * (outbox replay, subscriptions) waits for Welcome. */
static int on_online(BorgClient *c) {
    c->attempt = 0;
    c->tried = 0;
    c->last_rx = c->now;
    c->epoch_started = c->now;
    c->srtt = 0;
    c->heartbeat = PING_IDLE_MS;
    c->window = c->initial_credit;
    if (borg_aead_set_rekey_limits(c->ch, c->rekey_frames, c->rekey_bytes)) return BORG_CLIENT_ERR_ARG;
    int rc = link_set(c, BORG_LINK_ONLINE, 0);
    if (rc) return rc;
    return queue_hello(c);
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
    int hrc = c->server ? borg_handshake_new_client(c->suite, c->self, c->server, c->psk, &c->hs)
                        : borg_handshake_new_client_pairing(c->suite, c->self, c->expected_host_id,
                                                            c->expected_root_sha256, c->psk, &c->hs);
    if (hrc || borg_handshake_client_init(c->hs, c->pending + 2, sizeof(c->pending) - 2, &n)) {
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

/* ------------------------------------------------ RenderBlock canonical copy */

/* A single-segment Cap'n Proto message under construction: 8-byte segment table, then words.
 * Received RenderBlocks are deep-copied out of their frame message into one of these, so the
 * cache stores standalone canonical RenderBlock messages that every renderer reads zero-copy
 * (unknown fields and variants from a newer daemon are preserved). */
typedef struct {
    uint8_t *buf;
    size_t cap;
    uint32_t used; /* words */
    int err;       /* BORG_PROTO_ERR_* */
} Arena;

#define ARENA_MAX_WORDS ((BORG_PROTO_MAX_FRAME_PAYLOAD - 8u) / 8u)

static uint8_t *aw(const Arena *a, uint32_t w) { return a->buf + 8 + (size_t)w * 8u; }

static uint32_t ar_alloc(Arena *a, uint64_t words) {
    if (a->err) return UINT32_MAX;
    if (words > ARENA_MAX_WORDS - a->used) {
        a->err = BORG_PROTO_ERR_LIMIT;
        return UINT32_MAX;
    }
    size_t need = 8 + ((size_t)a->used + (size_t)words) * 8u;
    if (need > a->cap) {
        size_t ncap = a->cap ? a->cap : 256;
        while (ncap < need) ncap *= 2;
        uint8_t *n = realloc(a->buf, ncap);
        if (!n) {
            a->err = BORG_PROTO_ERR_BUFFER;
            return UINT32_MAX;
        }
        memset(n + a->cap, 0, ncap - a->cap);
        a->buf = n;
        a->cap = ncap;
    }
    uint32_t at = a->used;
    a->used += (uint32_t)words;
    return at;
}

static void wr_ptr(Arena *a, uint32_t slot, uint32_t at, uint32_t type, uint32_t hi) {
    int64_t off = (int64_t)at - (int64_t)slot - 1;
    put_le64(aw(a, slot), (uint64_t)hi << 32 | (uint32_t)((uint32_t)off << 2 | type));
}

static uint64_t src_word(const BorgMsg *m, uint32_t seg, uint64_t idx) { return get_le64(m->seg[seg] + idx * 8u); }
static bool src_in(const BorgMsg *m, uint32_t seg, int64_t at, uint64_t words) {
    return at >= 0 && (uint64_t)at <= m->seg_words[seg] && words <= m->seg_words[seg] - (uint64_t)at;
}

/* Resolves the pointer at (seg, idx), following far pointers; *at is the content word index. */
static int src_resolve(const BorgMsg *m, uint32_t *seg, uint64_t idx, uint64_t *ptr, int64_t *at) {
    uint64_t p = src_word(m, *seg, idx);
    if ((p & 3u) != 2u) {
        *ptr = p;
        *at = (int64_t)idx + 1 + (int64_t)((int32_t)(uint32_t)p >> 2);
        return BORG_PROTO_OK;
    }
    uint32_t sid = (uint32_t)(p >> 32);
    uint64_t pad = (uint32_t)p >> 3;
    if (sid >= m->seg_count || !src_in(m, sid, (int64_t)pad, (p & 4u) ? 2 : 1)) return BORG_PROTO_ERR_BOUNDS;
    uint64_t q = src_word(m, sid, pad);
    if (!(p & 4u)) {
        if ((q & 3u) == 2u) return BORG_PROTO_ERR_FORMAT;
        *seg = sid;
        *ptr = q;
        *at = (int64_t)pad + 1 + (int64_t)((int32_t)(uint32_t)q >> 2);
        return BORG_PROTO_OK;
    }
    uint64_t tag = src_word(m, sid, pad + 1);
    if ((q & 7u) != 2u || (tag & 3u) == 2u || (uint32_t)(q >> 32) >= m->seg_count) return BORG_PROTO_ERR_FORMAT;
    *seg = (uint32_t)(q >> 32);
    *ptr = tag;
    *at = (int64_t)((uint32_t)q >> 3);
    return BORG_PROTO_OK;
}

static int copy_ptr(Arena *a, const BorgMsg *m, uint32_t seg, uint64_t idx, uint32_t slot, unsigned depth);

static int copy_struct(Arena *a, const BorgMsg *m, uint32_t seg, uint64_t data, uint16_t dw, uint16_t pc,
                       uint32_t slot, unsigned depth) {
    uint32_t at = ar_alloc(a, (uint64_t)dw + pc);
    if (a->err) return a->err;
    if (dw) memcpy(aw(a, at), m->seg[seg] + data * 8u, (size_t)dw * 8u);
    /* Zero-sized structs point at their own pointer word (offset -1), as libcapnp does. */
    wr_ptr(a, slot, dw + pc ? at : slot, 0, (uint32_t)pc << 16 | dw);
    for (uint32_t i = 0; i < pc; i++) {
        int rc = copy_ptr(a, m, seg, data + dw + i, at + dw + i, depth + 1);
        if (rc) return rc;
    }
    return BORG_PROTO_OK;
}

static int copy_ptr(Arena *a, const BorgMsg *m, uint32_t seg, uint64_t idx, uint32_t slot, unsigned depth) {
    static const uint8_t bits[6] = {0, 1, 8, 16, 32, 64};
    if (depth > COPY_DEPTH_MAX) return BORG_PROTO_ERR_NESTING;
    if (!src_word(m, seg, idx)) return BORG_PROTO_OK;
    uint64_t p;
    int64_t at;
    int rc = src_resolve(m, &seg, idx, &p, &at);
    if (rc) return rc;
    if ((p & 3u) == 0) {
        uint16_t dw = (uint16_t)(p >> 32), pc = (uint16_t)(p >> 48);
        if (!src_in(m, seg, at, (uint64_t)dw + pc)) return BORG_PROTO_ERR_BOUNDS;
        return copy_struct(a, m, seg, (uint64_t)at, dw, pc, slot, depth);
    }
    if ((p & 3u) != 1u) return BORG_PROTO_ERR_FORMAT;
    uint32_t es = (uint32_t)(p >> 32) & 7u;
    uint64_t count = p >> 35;
    if (es == 7) {
        if (!src_in(m, seg, at, count + 1)) return BORG_PROTO_ERR_BOUNDS;
        uint64_t tag = src_word(m, seg, (uint64_t)at);
        uint64_t n = (uint32_t)tag >> 2;
        uint16_t dw = (uint16_t)(tag >> 32), pc = (uint16_t)(tag >> 48);
        uint64_t per = (uint64_t)dw + pc, words = n * per;
        if ((tag & 3u) || words > count) return BORG_PROTO_ERR_BOUNDS;
        uint32_t to = ar_alloc(a, words + 1);
        if (a->err) return a->err;
        put_le64(aw(a, to), tag);
        wr_ptr(a, slot, to, 1, (uint32_t)(words << 3) | 7u);
        for (uint64_t i = 0; i < n; i++) {
            uint64_t src = (uint64_t)at + 1 + i * per;
            uint32_t dst = to + 1 + (uint32_t)(i * per);
            if (dw) memcpy(aw(a, dst), m->seg[seg] + src * 8u, (size_t)dw * 8u);
            for (uint32_t k = 0; k < pc; k++)
                if ((rc = copy_ptr(a, m, seg, src + dw + k, dst + dw + k, depth + 1))) return rc;
        }
        return BORG_PROTO_OK;
    }
    if (es == 6) {
        if (!src_in(m, seg, at, count)) return BORG_PROTO_ERR_BOUNDS;
        uint32_t to = ar_alloc(a, count);
        if (a->err) return a->err;
        wr_ptr(a, slot, to, 1, (uint32_t)(count << 3) | 6u);
        for (uint64_t i = 0; i < count; i++)
            if ((rc = copy_ptr(a, m, seg, (uint64_t)at + i, to + (uint32_t)i, depth + 1))) return rc;
        return BORG_PROTO_OK;
    }
    uint64_t words = (count * bits[es] + 63) / 64;
    if (!src_in(m, seg, at, words)) return BORG_PROTO_ERR_BOUNDS;
    uint32_t to = ar_alloc(a, words);
    if (a->err) return a->err;
    if (words) memcpy(aw(a, to), m->seg[seg] + (uint64_t)at * 8u, (size_t)words * 8u);
    wr_ptr(a, slot, to, 1, (uint32_t)(count << 3) | es);
    return BORG_PROTO_OK;
}

/* Writes the segment table and validates the arena as a RenderBlock; *out takes the buffer. */
static int arena_finish(Arena *a, int rc, uint8_t **out, size_t *out_len) {
    if (!rc) rc = a->err;
    size_t n = 8 + (size_t)a->used * 8u;
    if (!rc) {
        put_le32(a->buf, 0);
        put_le32(a->buf + 4, a->used);
        BorgMsg m;
        rc = borg_msg_init(&m, a->buf, n);
        if (!rc) rc = borg_msg_validate(&m, &borg_render_block_desc);
    }
    if (rc) {
        free(a->buf);
        return proto_rc(rc);
    }
    *out = a->buf;
    *out_len = n;
    return BORG_CLIENT_OK;
}

/* Deep-copies the RenderBlock struct s (from a validated message) into a standalone message. */
static int block_copy(BorgStruct s, uint8_t **out, size_t *out_len) {
    Arena a = {NULL, 0, 0, 0};
    uint32_t root = ar_alloc(&a, 1);
    int rc = a.err ? a.err : copy_struct(&a, s.msg, s.seg, s.data, s.data_words, s.ptr_count, root, 0);
    return arena_finish(&a, rc, out, out_len);
}

/* Re-reads the variant struct of a RenderBlock held in an arena (single segment). */
static BorgStruct arena_variant(const Arena *a, BorgMsg *m) {
    put_le32(a->buf, 0);
    put_le32(a->buf + 4, a->used);
    BorgStruct none = {NULL, 0, 0, 0, 0, 0};
    if (borg_msg_init(m, a->buf, 8 + (size_t)a->used * 8u)) return none;
    return borg_rd_struct(borg_msg_root(m), 0);
}

/* appendText: the text of markdown / thinking / toolCallCard.outputPreview grows by `add`. */
static int block_append_text(const uint8_t *blk, size_t n, BorgText add, uint8_t **out, size_t *out_len) {
    BorgMsg m;
    if (borg_msg_init(&m, blk, n)) return BORG_CLIENT_ERR_PROTOCOL;
    BorgRenderBlock rb = {borg_msg_root(&m)};
    uint16_t which = borg_render_block_which(rb);
    uint32_t slot = which == BORG_RENDER_BLOCK_TOOL_CALL_CARD ? 4u : 0u;
    BorgStruct v = borg_rd_struct(rb.s, 0);
    if ((which != BORG_RENDER_BLOCK_MARKDOWN && which != BORG_RENDER_BLOCK_THINKING &&
         which != BORG_RENDER_BLOCK_TOOL_CALL_CARD) ||
        slot >= v.ptr_count)
        return BORG_CLIENT_ERR_PROTOCOL;
    BorgText old = borg_rd_text(v, slot);
    Arena a = {NULL, 0, 0, 0};
    uint32_t root = ar_alloc(&a, 1);
    int rc = a.err ? a.err : copy_struct(&a, rb.s.msg, rb.s.seg, rb.s.data, rb.s.data_words, rb.s.ptr_count, root, 0);
    if (!rc) {
        BorgMsg cm;
        uint32_t slot_word = arena_variant(&a, &cm).ptrs + slot;
        uint64_t len = (uint64_t)old.len + add.len + 1;
        uint32_t at = ar_alloc(&a, (len + 7) / 8);
        if (!a.err) {
            memcpy(aw(&a, at), old.ptr, old.len);
            memcpy(aw(&a, at) + old.len, add.ptr, add.len);
            wr_ptr(&a, slot_word, at, 1, (uint32_t)(len << 3) | 2u);
        }
    }
    return arena_finish(&a, rc, out, out_len);
}

/* setToolStatus: patches toolCallCard.status in a copy of the block. */
static int block_set_tool_status(const uint8_t *blk, size_t n, uint16_t status, uint8_t **out, size_t *out_len) {
    BorgMsg m;
    if (borg_msg_init(&m, blk, n)) return BORG_CLIENT_ERR_PROTOCOL;
    BorgRenderBlock rb = {borg_msg_root(&m)};
    if (borg_render_block_which(rb) != BORG_RENDER_BLOCK_TOOL_CALL_CARD) return BORG_CLIENT_ERR_PROTOCOL;
    Arena a = {NULL, 0, 0, 0};
    uint32_t root = ar_alloc(&a, 1);
    int rc = a.err ? a.err : copy_struct(&a, rb.s.msg, rb.s.seg, rb.s.data, rb.s.data_words, rb.s.ptr_count, root, 0);
    if (!rc) {
        BorgMsg cm;
        BorgStruct v = arena_variant(&a, &cm);
        if (v.data_words < 1)
            rc = BORG_PROTO_ERR_VALUE;
        else
            put_le16(aw(&a, v.data), status);
    }
    return arena_finish(&a, rc, out, out_len);
}

/* ---------------------------------------------------------- sync engine */

static int resync(BorgClient *c, Session *s, int32_t reason, const uint8_t *capnp, size_t n) {
    if (s->state != BORG_SYNC_NEEDS_RESYNC) {
        int rc = sync_set(c, s, BORG_SYNC_NEEDS_RESYNC, reason);
        if (rc) return rc;
    }
    c->stats.resyncs++;
    BorgClientEvent e = ev_new(c, BORG_EV_RESYNC_REQUIRED);
    memcpy(e.session_id, s->id, 16);
    e.seq = s->last_seq;
    e.status = reason;
    e.kind = n ? BORG_KIND_RESYNC_REQUIRED : 0;
    e.state = s->state;
    ev_push(c, &e, capnp, n);
    if (s->snap_failures >= SNAP_MAX_FAILURES || !c->welcomed) return BORG_CLIENT_OK; /* next link retries */
    return send_subscribe(c, s, true, s->last_seq);
}

static int snapshot_failed(BorgClient *c, Session *s) {
    c->stats.snapshots_rejected++;
    s->snap_failures++;
    return resync(c, s, BORG_RESYNC_REASON_UNSPECIFIED, NULL, 0);
}

/* Frames of a snapshot that was abandoned (rejected, superseded) or never begun are dropped. */
static int snap_stray(BorgClient *c) {
    c->stats.snapshots_rejected++;
    return BORG_CLIENT_OK;
}

/* Snapshot frames for a session that did not ask for one are dropped. */
static Session *snap_target(BorgClient *c, const uint8_t *sid) {
    Session *s = sess_find(c, sid);
    if (s && s->state == BORG_SYNC_SNAPSHOT_SYNC) return s;
    c->stats.snapshots_rejected++;
    return NULL;
}

static int on_snapshot_begin(BorgClient *c, const BorgMsg *m) {
    BorgSnapshotBegin r = borg_snapshot_begin_root(m);
    Session *s = snap_target(c, borg_snapshot_begin_session_id(r).ptr);
    if (!s) return BORG_CLIENT_OK;
    snap_reset(s);
    uint32_t count = borg_snapshot_begin_block_count(r);
    if (count > SNAP_MAX_BLOCKS) return snapshot_failed(c, s);
    s->snap_active = true;
    s->snap_id = borg_snapshot_begin_snapshot_id(r);
    s->snap_count = count;
    s->snap_base = borg_snapshot_begin_base_seq(r);
    if (count && !(s->snap = calloc(count, sizeof(*s->snap)))) return BORG_CLIENT_ERR_NOMEM;
    return BORG_CLIENT_OK;
}

static int on_snapshot_chunk(BorgClient *c, const BorgMsg *m) {
    BorgSnapshotChunk r = borg_snapshot_chunk_root(m);
    Session *s = snap_target(c, borg_snapshot_chunk_session_id(r).ptr);
    if (!s) return BORG_CLIENT_OK;
    if (!s->snap_active || borg_snapshot_chunk_snapshot_id(r) != s->snap_id) return snap_stray(c);
    if (borg_snapshot_chunk_index(r) != s->snap_next || s->snap_next >= s->snap_count ||
        !borg_snapshot_chunk_has_block(r))
        return snapshot_failed(c, s);
    SnapBlock *b = &s->snap[s->snap_next];
    if (block_copy(borg_snapshot_chunk_block(r).s, &b->data, &b->len)) return snapshot_failed(c, s);
    s->snap_next++;
    b->block_id = borg_snapshot_chunk_block_id(r);
    b->seq = borg_snapshot_chunk_seq(r);
    b->created_ms = borg_snapshot_chunk_created_at_ms(r);
    s->snap_bytes += b->len;
    if (s->snap_bytes > c->snap_max) return snapshot_failed(c, s);
    return BORG_CLIENT_OK;
}

/* Commits every buffered block and the new cursor in one transaction, then goes LIVE. */
static int on_snapshot_end(BorgClient *c, const BorgMsg *m) {
    BorgSnapshotEnd r = borg_snapshot_end_root(m);
    Session *s = snap_target(c, borg_snapshot_end_session_id(r).ptr);
    if (!s) return BORG_CLIENT_OK;
    uint64_t last = borg_snapshot_end_last_seq(r);
    if (!s->snap_active || borg_snapshot_end_snapshot_id(r) != s->snap_id) return snap_stray(c);
    if (s->snap_next != s->snap_count || last < s->snap_base || (s->snap_base && s->snap_base != s->last_seq))
        return snapshot_failed(c, s);
    for (int attempt = 0; attempt < 2; attempt++) {
        int rc = mut_begin(c);
        if (!rc && !s->snap_base) {
            sqlite3_stmt *st = stmt(c, S_BLOCK_DEL_ALL);
            bind_id(st, 1, s->id);
            rc = step_done(st);
        }
        for (uint32_t i = 0; !rc && i < s->snap_count; i++)
            rc = block_put(c, s->id, s->snap[i].block_id, s->snap[i].seq, s->snap[i].data, s->snap[i].len,
                           s->snap[i].created_ms);
        if (!rc) rc = seq_write(c, s->id, last);
        rc = mut_end(c, rc);
        if (!rc) break;
        if (attempt == 0 && db_switch_to_memory(c) == BORG_CLIENT_OK) continue;
        return snapshot_failed(c, s);
    }
    uint32_t count = s->snap_count;
    s->last_seq = last;
    s->snap_failures = 0;
    c->stats.snapshots_applied++;
    sync_set(c, s, BORG_SYNC_LIVE, 0);
    BorgClientEvent e = ev_new(c, BORG_EV_SNAPSHOT_APPLIED);
    memcpy(e.session_id, s->id, 16);
    e.seq = last;
    e.block_id = count;
    ev_push(c, &e, NULL, 0);
    return BORG_CLIENT_OK;
}

static int cached_block(BorgClient *c, const uint8_t *sid, uint64_t block_id, uint8_t **out, size_t *len) {
    sqlite3_stmt *s = stmt(c, S_BLOCK_GET);
    bind_id(s, 1, sid);
    sqlite3_bind_int64(s, 2, (sqlite3_int64)block_id);
    int rc = sqlite3_step(s);
    if (rc == SQLITE_ROW) {
        *len = (size_t)sqlite3_column_bytes(s, 0);
        *out = malloc(*len ? *len : 1);
        if (*out) memcpy(*out, sqlite3_column_blob(s, 0), *len);
        rc = *out ? BORG_CLIENT_OK : BORG_CLIENT_ERR_NOMEM;
    } else {
        rc = rc == SQLITE_DONE ? BORG_CLIENT_ERR_NOT_FOUND : BORG_CLIENT_ERR_DB;
    }
    sqlite3_reset(s);
    return rc;
}

/* The block a RenderBlockDelta leaves in the cache (NULL: unknown op without a block, no change). */
static int delta_block(BorgClient *c, const uint8_t *sid, BorgRenderBlockDelta r, uint8_t **out, size_t *len) {
    uint8_t *base = NULL;
    size_t blen = 0;
    int rc = BORG_CLIENT_OK;
    *out = NULL;
    if (borg_render_block_delta_has_block(r))
        rc = block_copy(borg_render_block_delta_block(r).s, &base, &blen);
    uint16_t op = borg_render_block_delta_op(r);
    if (rc || op == BORG_DELTA_OP_REPLACE) {
        if (!rc && !base) rc = BORG_CLIENT_ERR_PROTOCOL;
        *out = base;
        *len = blen;
        return rc;
    }
    if (op != BORG_DELTA_OP_APPEND_TEXT && op != BORG_DELTA_OP_SET_TOOL_STATUS) {
        *out = base; /* unknown op from a newer daemon: keep a carried block, else just advance seq */
        *len = blen;
        return BORG_CLIENT_OK;
    }
    if (!base && (rc = cached_block(c, sid, borg_render_block_delta_block_id(r), &base, &blen))) return rc;
    if (op == BORG_DELTA_OP_APPEND_TEXT)
        rc = borg_render_block_delta_has_text(r)
                 ? block_append_text(base, blen, borg_render_block_delta_text(r), out, len)
                 : BORG_CLIENT_ERR_PROTOCOL;
    else
        rc = borg_render_block_delta_has_tool_status(r)
                 ? block_set_tool_status(base, blen, borg_render_block_delta_tool_status(r), out, len)
                 : BORG_CLIENT_ERR_PROTOCOL;
    free(base);
    return rc;
}

/* RenderBlockDelta / RenderBlockCommit: LIVE only, strictly seq == last_applied_seq + 1. */
static int on_live(BorgClient *c, uint8_t kind, const BorgMsg *m, const uint8_t *capnp, size_t n) {
    bool commit = kind == BORG_KIND_RENDER_BLOCK_COMMIT;
    BorgRenderBlockDelta d = borg_render_block_delta_root(m);
    BorgRenderBlockCommit cm = borg_render_block_commit_root(m);
    const uint8_t *sid = commit ? borg_render_block_commit_session_id(cm).ptr : borg_render_block_delta_session_id(d).ptr;
    uint64_t seq = commit ? borg_render_block_commit_seq(cm) : borg_render_block_delta_seq(d);
    uint64_t block_id = commit ? borg_render_block_commit_block_id(cm) : borg_render_block_delta_block_id(d);
    Session *s = sess_find(c, sid);
    if (!s || s->state != BORG_SYNC_LIVE) {
        /* Never subscribed, or catching up: live deltas are not ordered against the snapshot. */
        c->stats.deltas_rejected++;
        BorgClientEvent e = ev_new(c, BORG_EV_DELTA_REJECTED);
        memcpy(e.session_id, sid, 16);
        e.seq = seq;
        e.block_id = block_id;
        e.kind = kind;
        e.state = s ? s->state : BORG_SYNC_DETACHED;
        ev_push(c, &e, NULL, 0);
        return BORG_CLIENT_OK;
    }
    if (seq <= s->last_seq) {
        c->stats.deltas_stale++;
        return BORG_CLIENT_OK;
    }
    if (seq != s->last_seq + 1) return resync(c, s, BORG_RESYNC_REASON_SEQ_GAP, NULL, 0);
    uint8_t *blk = NULL;
    size_t blen = 0;
    int rc;
    if (commit)
        rc = borg_render_block_commit_has_block(cm) ? block_copy(borg_render_block_commit_block(cm).s, &blk, &blen)
                                                    : BORG_CLIENT_ERR_PROTOCOL;
    else
        rc = delta_block(c, s->id, d, &blk, &blen);
    if (rc == BORG_CLIENT_ERR_NOMEM) return rc;
    uint64_t created_ms = commit ? borg_render_block_commit_created_at_ms(cm) : 0;
    if (!rc) {
        for (int attempt = 0; attempt < 2; attempt++) {
            rc = mut_begin(c);
            if (!rc && blk) rc = block_put(c, s->id, block_id, seq, blk, blen, created_ms);
            if (!rc) rc = seq_write(c, s->id, seq);
            rc = mut_end(c, rc);
            if (!rc || attempt != 0 || db_switch_to_memory(c) != BORG_CLIENT_OK) break;
        }
    }
    free(blk);
    if (rc) return resync(c, s, BORG_RESYNC_REASON_UNSPECIFIED, NULL, 0); /* cannot apply: catch up */
    s->last_seq = seq;
    c->stats.deltas_applied++;
    BorgClientEvent e = ev_new(c, commit ? BORG_EV_RENDER_BLOCK_COMMIT : BORG_EV_RENDER_BLOCK_DELTA);
    memcpy(e.session_id, s->id, 16);
    e.block_id = block_id;
    e.seq = seq;
    e.kind = kind;
    if (commit) e.turn_id = borg_render_block_commit_turn_id(cm);
    ev_push(c, &e, capnp, n);
    return BORG_CLIENT_OK;
}

static int on_resync_required(BorgClient *c, const BorgMsg *m, const uint8_t *capnp, size_t n) {
    BorgResyncRequired r = borg_resync_required_root(m);
    int32_t reason = borg_resync_required_reason(r);
    bool one = borg_resync_required_has_session_id(r);
    const uint8_t *sid = borg_resync_required_session_id(r).ptr;
    for (size_t i = 0; i < c->nsess; i++) {
        Session *s = &c->sess[i];
        if ((one && memcmp(s->id, sid, 16)) || !s->subscribed || s->state == BORG_SYNC_DETACHED) continue;
        s->snap_failures = 0;
        int rc = resync(c, s, reason, capnp, n);
        if (rc) return rc;
    }
    return BORG_CLIENT_OK;
}

static int on_summary(BorgClient *c, const BorgMsg *m, const uint8_t *capnp, size_t n) {
    BorgSessionSummary r = borg_session_summary_root(m);
    const uint8_t *sid = borg_session_summary_session_id(r).ptr;
    if (!sess_add(c, sid)) return BORG_CLIENT_ERR_NOMEM;
    BorgText title = borg_session_summary_title(r);
    int rc = BORG_CLIENT_OK;
    for (int attempt = 0; attempt < 2; attempt++) {
        rc = mut_begin(c);
        if (!rc) {
            sqlite3_stmt *s = stmt(c, S_SUMMARY_PUT);
            bind_id(s, 1, sid);
            sqlite3_bind_int64(s, 2, (sqlite3_int64)borg_session_summary_updated_at_ms(r));
            sqlite3_bind_int(s, 3, borg_session_summary_state(r));
            sqlite3_bind_int64(s, 4, borg_session_summary_unread(r));
            sqlite3_bind_int(s, 5, borg_session_summary_pending_approvals(r));
            sqlite3_bind_int(s, 6, borg_session_summary_archived(r));
            sqlite3_bind_text(s, 7, title.ptr, (int)title.len, SQLITE_STATIC);
            sqlite3_bind_blob(s, 8, capnp, (int)n, SQLITE_STATIC);
            rc = step_done(s);
        }
        rc = mut_end(c, rc);
        if (!rc || attempt != 0 || db_switch_to_memory(c) != BORG_CLIENT_OK) break;
    }
    if (rc) return rc;
    BorgClientEvent e = ev_new(c, BORG_EV_SESSION_SUMMARY);
    memcpy(e.session_id, sid, 16);
    e.state = borg_session_summary_state(r);
    e.kind = BORG_KIND_SESSION_SUMMARY;
    ev_push(c, &e, capnp, n);
    return BORG_CLIENT_OK;
}

static int on_ack(BorgClient *c, const BorgMsg *m, const uint8_t *capnp, size_t n) {
    BorgCommandAck r = borg_command_ack_root(m);
    const uint8_t *id = borg_command_ack_client_cmd_id(r).ptr;
    uint16_t status = borg_command_ack_status(r);
    if (status <= BORG_ACK_STATUS_REJECTED) { /* unknown (newer) statuses keep the command pending */
        int rc = BORG_CLIENT_OK;
        for (int attempt = 0; attempt < 2; attempt++) {
            rc = mut_begin(c);
            if (!rc) {
                sqlite3_stmt *s = stmt(c, S_OB_DEL);
                bind_id(s, 1, id);
                rc = step_done(s);
            }
            rc = mut_end(c, rc);
            if (!rc || attempt != 0 || db_switch_to_memory(c) != BORG_CLIENT_OK) break;
        }
        if (rc) return rc;
    }
    BorgClientEvent e = ev_new(c, BORG_EV_COMMAND_ACK);
    memcpy(e.cmd_id, id, 16);
    e.ack_status = status;
    e.seq = borg_command_ack_applied_seq(r);
    if (borg_command_ack_has_result_id(r)) memcpy(e.result_id, borg_command_ack_result_id(r).ptr, 16);
    e.has_error_code = borg_command_ack_has_error_code(r);
    e.error_code = borg_command_ack_error_code(r);
    e.kind = BORG_KIND_COMMAND_ACK;
    ev_push(c, &e, capnp, n);
    return BORG_CLIENT_OK;
}

static int on_welcome(BorgClient *c, const BorgMsg *m, const uint8_t *capnp, size_t n) {
    BorgWelcome w = borg_welcome_root(m);
    if (c->welcomed || borg_welcome_proto_version(w) != BORG_PROTO_VERSION) return BORG_CLIENT_ERR_PROTOCOL;
    uint32_t hb = borg_welcome_heartbeat_ms(w), win = borg_welcome_initial_credit_bytes(w);
    if (win > CREDIT_WINDOW_MAX) return BORG_CLIENT_ERR_PROTOCOL;
    c->heartbeat = hb < HEARTBEAT_MIN_MS ? HEARTBEAT_MIN_MS : hb;
    c->window = win ? win : c->initial_credit;
    for (int i = 1; i < 4; i++) c->rx_credit[i] = c->window;
    c->daemon_epoch = borg_welcome_daemon_epoch(w);
    BorgData tok = borg_welcome_resume_token(w);
    if (borg_welcome_has_resume_token(w) && tok.len <= sizeof(c->resume_token)) {
        int rc = BORG_CLIENT_OK;
        for (int attempt = 0; attempt < 2; attempt++) {
            rc = mut_begin(c);
            if (!rc) {
                sqlite3_stmt *s = stmt(c, S_META_PUT);
                sqlite3_bind_text(s, 1, "resume_token", -1, SQLITE_STATIC);
                sqlite3_bind_blob(s, 2, tok.ptr ? (const void *)tok.ptr : "", (int)tok.len, SQLITE_STATIC);
                rc = step_done(s);
            }
            rc = mut_end(c, rc);
            if (!rc || attempt != 0 || db_switch_to_memory(c) != BORG_CLIENT_OK) break;
        }
        if (rc) return rc;
        if (tok.len) memcpy(c->resume_token, tok.ptr, tok.len);
        c->resume_len = tok.len;
    }
    c->welcomed = true;
    BorgClientEvent e = ev_new(c, BORG_EV_WELCOME);
    e.heartbeat_ms = c->heartbeat;
    e.initial_credit = c->window;
    e.daemon_epoch = c->daemon_epoch;
    e.kind = BORG_KIND_WELCOME;
    ev_push(c, &e, capnp, n);
    int rc = outbox_refill(c);
    for (size_t i = 0; !rc && i < c->nsess; i++) {
        Session *s = &c->sess[i];
        s->snap_failures = 0;
        if (s->subscribed) rc = send_subscribe(c, s, s->last_seq == 0, s->last_seq);
    }
    if (!rc && c->has_focus) rc = send_focus(c);
    return rc;
}

/* Every other daemon event: surfaced with its validated message and the commonly needed ids. */
static int on_event(BorgClient *c, uint8_t kind, const BorgMsg *m, const uint8_t *capnp, size_t n) {
    static const uint32_t TYPES[] = {
        [BORG_KIND_APPROVAL_REQUESTED - 64] = BORG_EV_APPROVAL_REQUESTED,
        [BORG_KIND_TURN_STATE_CHANGED - 64] = BORG_EV_TURN_STATE_CHANGED,
        [BORG_KIND_SUBAGENT_TREE_DELTA - 64] = BORG_EV_SUBAGENT_TREE_DELTA,
        [BORG_KIND_BLOB_CHUNK_EVT - 64] = BORG_EV_BLOB_CHUNK,
        [BORG_KIND_TRANSCRIPT_RESULT - 64] = BORG_EV_TRANSCRIPT_RESULT,
        [BORG_KIND_PUSH_WAKE_EVENT - 64] = BORG_EV_PUSH_WAKE,
        [BORG_KIND_PROTOCOL_ERROR - 64] = BORG_EV_PROTOCOL_ERROR,
        [BORG_KIND_SEARCH_RESULTS - 64] = BORG_EV_SEARCH_RESULTS,
    };
    BorgClientEvent e = ev_new(c, TYPES[kind - 64]);
    e.kind = kind;
    BorgStruct root = borg_msg_root(m);
    switch (kind) {
    case BORG_KIND_APPROVAL_REQUESTED: {
        BorgApprovalRequested r = {root};
        memcpy(e.session_id, borg_approval_requested_session_id(r).ptr, 16);
        memcpy(e.approval_id, borg_approval_requested_approval_id(r).ptr, 16);
        e.turn_id = borg_approval_requested_turn_id(r);
        e.risk = borg_approval_requested_risk(r);
        e.expires_at_ms = borg_approval_requested_expires_at_ms(r);
        break;
    }
    case BORG_KIND_TURN_STATE_CHANGED: {
        BorgTurnStateChanged r = {root};
        memcpy(e.session_id, borg_turn_state_changed_session_id(r).ptr, 16);
        e.turn_id = borg_turn_state_changed_turn_id(r);
        e.state = borg_turn_state_changed_state(r);
        break;
    }
    case BORG_KIND_SUBAGENT_TREE_DELTA:
        memcpy(e.session_id, borg_subagent_tree_delta_session_id((BorgSubagentTreeDelta){root}).ptr, 16);
        break;
    case BORG_KIND_TRANSCRIPT_RESULT:
        memcpy(e.cmd_id, borg_transcript_result_client_cmd_id((BorgTranscriptResult){root}).ptr, 16);
        break;
    case BORG_KIND_PUSH_WAKE_EVENT: {
        BorgPushWakeEvent r = {root};
        if (borg_push_wake_event_has_session_id(r)) memcpy(e.session_id, borg_push_wake_event_session_id(r).ptr, 16);
        break;
    }
    case BORG_KIND_PROTOCOL_ERROR: {
        BorgProtocolError r = {root};
        e.has_error_code = 1;
        e.error_code = borg_protocol_error_code(r);
        e.status = borg_protocol_error_fatal(r);
        if (borg_protocol_error_has_client_cmd_id(r)) memcpy(e.cmd_id, borg_protocol_error_client_cmd_id(r).ptr, 16);
        if (e.status) c->peer_fatal = true;
        break;
    }
    default: break;
    }
    ev_push(c, &e, capnp, n);
    return c->peer_fatal ? BORG_CLIENT_ERR_PROTOCOL : BORG_CLIENT_OK;
}

static int on_pong(BorgClient *c, const BorgMsg *m) {
    BorgPong r = borg_pong_root(m);
    uint64_t t = borg_pong_echo_sent_at_ms(r);
    if (borg_pong_nonce(r) == c->ping_nonce && t <= c->now) {
        uint64_t rtt = c->now - t;
        c->srtt = c->srtt ? (7 * c->srtt + rtt) / 8 : rtt;
    }
    return BORG_CLIENT_OK;
}

static void local_violation(BorgClient *c, int32_t rc, uint8_t kind, uint8_t lane) {
    BorgClientEvent e = ev_new(c, BORG_EV_PROTOCOL_ERROR);
    e.status = rc;
    e.kind = kind;
    e.lane = lane;
    ev_push(c, &e, NULL, 0);
}

/* One decrypted frame: kind direction and lane, receive credit, bounded Zstd, full schema
 * validation, then dispatch. Any violation is fatal to the link. */
static int handle_frame(BorgClient *c, const BorgFrameHeader *h, const uint8_t *payload, size_t plen) {
    uint8_t lane = h->lane, kind = h->kind;
    const BorgMessageInfo *info = borg_message_info(kind);
    if (lane > BORG_LANE_L3_BULK || !info || info->direction != BORG_DIRECTION_DAEMON_TO_CLIENT || lane != info->lane)
        return BORG_CLIENT_ERR_PROTOCOL;
    c->stats.frames_rx[lane]++;
    if (!c->welcomed && kind != BORG_KIND_WELCOME && kind != BORG_KIND_PROTOCOL_ERROR) return BORG_CLIENT_ERR_PROTOCOL;
    if (lane != BORG_LANE_L0_CONTROL) {
        if (plen > c->rx_credit[lane]) return BORG_CLIENT_ERR_PROTOCOL; /* peer ignored flow control */
        c->rx_credit[lane] -= plen;
        c->frame_credit = (uint32_t)plen;
        c->frame_lane = lane;
    }
    const uint8_t *p = payload;
    size_t n = plen;
    if (h->flags & BORG_FRAME_FLAG_ZSTD) {
        /* Decompression is bounded by the 64 KiB frame limit (amplification bombs fail here). */
        if (lane == BORG_LANE_L3_BULK ||
            borg_zstd_decompress(payload, plen, c->scratch, BORG_PROTO_MAX_FRAME_PAYLOAD, &n) != BORG_CRYPTO_OK)
            return BORG_CLIENT_ERR_PROTOCOL;
        p = c->scratch;
    }
    BorgMsg m;
    int rc = borg_decode_frame(&m, kind, lane, p, n);
    if (rc) return BORG_CLIENT_ERR_PROTOCOL;
    switch (kind) {
    case BORG_KIND_WELCOME: rc = on_welcome(c, &m, p, n); break;
    case BORG_KIND_PONG: rc = on_pong(c, &m); break;
    case BORG_KIND_SESSION_SUMMARY: rc = on_summary(c, &m, p, n); break;
    case BORG_KIND_RENDER_BLOCK_DELTA:
    case BORG_KIND_RENDER_BLOCK_COMMIT: rc = on_live(c, kind, &m, p, n); break;
    case BORG_KIND_SNAPSHOT_BEGIN: rc = on_snapshot_begin(c, &m); break;
    case BORG_KIND_SNAPSHOT_CHUNK: rc = on_snapshot_chunk(c, &m); break;
    case BORG_KIND_SNAPSHOT_END: rc = on_snapshot_end(c, &m); break;
    case BORG_KIND_RESYNC_REQUIRED: rc = on_resync_required(c, &m, p, n); break;
    case BORG_KIND_COMMAND_ACK: rc = on_ack(c, &m, p, n); break;
    default: rc = on_event(c, kind, &m, p, n); break;
    }
    if (c->frame_credit) { /* no event carried it: the frame is consumed now */
        uint32_t credit = c->frame_credit;
        c->frame_credit = 0;
        return_credit(c, c->gen, lane, credit);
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

static int meta_put_blob(BorgClient *c, const char *k, const uint8_t *v, size_t n) {
    sqlite3_stmt *s = stmt(c, S_META_PUT);
    sqlite3_bind_text(s, 1, k, -1, SQLITE_STATIC);
    sqlite3_bind_blob(s, 2, v, (int)n, SQLITE_STATIC);
    return step_done(s);
}

/* First contact completed: adopt the root-verified host identity and persist the pairing bundle
 * atomically, so later opens reconnect with the normal handshake. */
static int adopt_pairing(BorgClient *c) {
    uint8_t root[BORG_ROOT_PUBLIC_KEY_LEN], id[BORG_IDENTITY_PUBLIC_MAX_LEN], sig[BORG_ROOT_CERT_SIG_LEN];
    size_t rl = 0, il = 0, sl = 0;
    if (borg_handshake_export_paired_server(c->hs, root, sizeof root, &rl, id, sizeof id, &il, sig, sizeof sig, &sl) ||
        borg_identity_deserialize_public(id, il, &c->server))
        return BORG_CLIENT_ERR_CRYPTO;
    int rc = db_exec(c, "BEGIN IMMEDIATE");
    if (!rc) {
        sqlite3_stmt *s = stmt(c, S_META_PUT);
        sqlite3_bind_text(s, 1, "paired_suite", -1, SQLITE_STATIC);
        sqlite3_bind_int(s, 2, c->suite);
        rc = step_done(s);
        if (!rc) rc = meta_put_blob(c, "paired_host_id", c->expected_host_id, 16);
        if (!rc) rc = meta_put_blob(c, "paired_root_sha256", c->expected_root_sha256, 32);
        if (!rc) rc = meta_put_blob(c, "paired_root_pub", root, rl);
        if (!rc) rc = meta_put_blob(c, "paired_server_id_pub", id, il);
        if (!rc) rc = meta_put_blob(c, "paired_server_cert_sig", sig, sl);
        if (!rc) rc = db_exec(c, "COMMIT");
        if (rc) db_exec(c, "ROLLBACK");
    }
    if (rc) {
        borg_identity_free(c->server);
        c->server = NULL;
    }
    return rc;
}

static int on_server_hello(BorgClient *c, const uint8_t *msg, size_t len) {
    size_t n = 0;
    int crc = borg_handshake_client_finish(c->hs, msg, len, c->pending + 2, sizeof(c->pending) - 2, &n, &c->ch);
    int rc = !crc && !c->server ? adopt_pairing(c) : BORG_CLIENT_OK;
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
    if (rc) {
        link_fail(c, rc);
        return rc;
    }
    put_le16(c->pending, (uint16_t)n);
    c->pending_len = n + 2;
    rc = on_online(c);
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
            /* The certificate-carrying pairing ServerHello is accepted only before pairing. */
            size_t max = c->server ? BORG_HANDSHAKE_MAX_MSG_LEN : BORG_HANDSHAKE_MAX_PAIRING_MSG_LEN;
            if (len == 0 || len > max) {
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
                if (rc == BORG_CLIENT_ERR_PROTOCOL && !c->peer_fatal) local_violation(c, rc, h.kind, h.lane);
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
    if (db_switch_to_memory(c) == BORG_CLIENT_OK) return BORG_CLIENT_OK;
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
        if (s->state == BORG_SYNC_LIVE) resync(c, s, BORG_RESYNC_REASON_UNSPECIFIED, NULL, 0);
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
    for (uint8_t lane = 0; lane < 4; lane++) {
        Lane *l = &c->lanes[lane];
        Msg *m = l->head;
        if (!m) continue;
        *out_len = m->len + BORG_FRAME_OVERHEAD;
        if (out_cap < *out_len) return BORG_CLIENT_ERR_BUFFER;
        if (borg_frame_check(m->kind, lane, m->len)) return BORG_CLIENT_ERR_PROTOCOL; /* lane_push guarantees it */
        if (rekey_due(c)) {
            if (borg_aead_rekey(c->ch)) {
                link_fail(c, BORG_CLIENT_ERR_CRYPTO);
                return BORG_CLIENT_ERR_CRYPTO;
            }
            c->epoch_started = c->now;
        }
        size_t n = 0;
        if (borg_aead_seal(c->ch, lane, m->kind, 0, m->flags, m->data, m->len, out, out_cap, &n)) {
            link_fail(c, BORG_CLIENT_ERR_CRYPTO);
            return BORG_CLIENT_ERR_CRYPTO;
        }
        *out_len = n;
        c->stats.frames_tx[lane]++;
        l->bytes -= m->len;
        l->head = m->next;
        if (!l->head) l->tail = NULL;
        free(m);
        if (l->more && l->bytes <= c->lane_cap[lane] / 2) {
            l->more = false;
            outbox_refill(c);
        }
        return BORG_CLIENT_OK;
    }
    return BORG_CLIENT_IDLE;
}

/* ---------------------------------------------------------------- timers */

static uint64_t liveness_ms(const BorgClient *c) {
    uint64_t t = 8 * c->srtt;
    if (t < 2ull * c->heartbeat) t = 2ull * c->heartbeat;
    return t > LIVENESS_MIN_MS ? t : LIVENESS_MIN_MS;
}

static int queue_token_refresh(BorgClient *c) {
    if (c->token_len > TOKEN_REFRESH_MAX) return BORG_CLIENT_ERR_LIMIT;
    BorgBuilder b;
    borg_builder_init(&b, NULL, 0);
    BorgTokenRefreshBuilder r = borg_token_refresh_init_root(&b);
    borg_token_refresh_set_dpop_token(r, c->token, c->token_len);
    return push_built(c, &b, BORG_KIND_TOKEN_REFRESH);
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
        if (now_ms - c->last_rx >= c->heartbeat && now_ms - c->ping_sent >= c->heartbeat) queue_ping(c);
        if (now_ms - c->epoch_started >= c->rekey_interval) {
            if (borg_aead_rekey(c->ch)) return link_fail(c, BORG_CLIENT_ERR_CRYPTO);
            c->epoch_started = now_ms;
        }
        if (c->route == BORG_ROUTE_THIN_RELAY && now_ms + DPOP_REFRESH_EARLY_MS >= c->token_exp) {
            if (mint_token(c)) return auth_block(c, BORG_CLIENT_ERR_CRYPTO);
            return queue_token_refresh(c);
        }
        break;
    default: break;
    }
    return BORG_CLIENT_OK;
}

uint64_t borg_client_next_deadline_ms(const BorgClient *c) {
    if (!c) return UINT64_MAX;
    switch (c->link) {
    case BORG_LINK_BACKOFF: return c->retry_at;
    case BORG_LINK_DIALING:
    case BORG_LINK_HANDSHAKING: return c->deadline;
    case BORG_LINK_ONLINE: {
        uint64_t t = c->last_rx + liveness_ms(c);
        uint64_t idle = c->last_rx + c->heartbeat;
        if (c->ping_sent + c->heartbeat > idle) idle = c->ping_sent + c->heartbeat;
        t = min_u64(t, idle);
        if (c->probe_deadline) t = min_u64(t, c->probe_deadline);
        t = min_u64(t, c->epoch_started + c->rekey_interval);
        if (c->route == BORG_ROUTE_THIN_RELAY) t = min_u64(t, c->token_exp - DPOP_REFRESH_EARLY_MS);
        return t;
    }
    default: return UINT64_MAX;
    }
}

/* --------------------------------------------------------------- outbox */

int borg_client_generate_uuidv7(uint8_t out_id[16], uint64_t now_ms) {
    if (!out_id) return BORG_CLIENT_ERR_ARG;
    if (RAND_bytes(out_id, 16) != 1) return BORG_CLIENT_ERR_CRYPTO;
    for (int i = 0; i < 6; i++) out_id[i] = (uint8_t)(now_ms >> (40 - 8 * i)); /* unix_ts_ms, big-endian */
    out_id[6] = (uint8_t)(0x70 | (out_id[6] & 0x0f));
    out_id[8] = (uint8_t)(0x80 | (out_id[8] & 0x3f));
    return BORG_CLIENT_OK;
}

int borg_client_enqueue_command(BorgClient *c, uint32_t kind, const uint8_t *client_cmd_id, const uint8_t *capnp,
                                size_t capnp_len, uint64_t now_ms) {
    if (!c || !capnp || kind > 255) return BORG_CLIENT_ERR_ARG;
    const BorgMessageInfo *info = borg_message_info((uint8_t)kind);
    if (!info || info->direction != BORG_DIRECTION_CLIENT_TO_DAEMON) return BORG_CLIENT_ERR_ARG;
    switch (kind) { /* driven by the engine itself */
    case BORG_KIND_HELLO:
    case BORG_KIND_SUBSCRIBE_SESSION:
    case BORG_KIND_UNSUBSCRIBE_SESSION:
    case BORG_KIND_GRANT_CREDIT:
    case BORG_KIND_PING:
    case BORG_KIND_TOKEN_REFRESH: return BORG_CLIENT_ERR_ARG;
    default: break;
    }
    BorgMsg m;
    int rc = proto_rc(borg_decode_frame(&m, (uint8_t)kind, info->lane, capnp, capnp_len));
    if (rc) return rc;
    c->now = now_ms;
    if (!info->mutating) {
        if (c->link != BORG_LINK_ONLINE || !c->welcomed) return BORG_CLIENT_ERR_STATE;
        return lane_push(c, (uint8_t)kind, capnp, capnp_len, false);
    }
    BorgData id = borg_rd_data(borg_msg_root(&m), 0); /* clientCmdId @0 of every mutating command */
    if (!client_cmd_id || id.len != 16 || memcmp(id.ptr, client_cmd_id, 16)) return BORG_CLIENT_ERR_ARG;
    int inserted = 0;
    bool sync_full = !c->memory_only && info->lane != BORG_LANE_L3_BULK;
    for (int attempt = 0; attempt < 2; attempt++) {
        rc = sync_full ? db_exec(c, "PRAGMA synchronous=FULL") : BORG_CLIENT_OK;
        if (!rc) {
            sqlite3_stmt *s = stmt(c, S_OB_PUT);
            sqlite3_bind_blob(s, 1, client_cmd_id, 16, SQLITE_STATIC);
            sqlite3_bind_int(s, 2, (int)kind);
            sqlite3_bind_blob(s, 3, capnp, (int)capnp_len, SQLITE_STATIC);
            sqlite3_bind_int64(s, 4, (sqlite3_int64)now_ms);
            sqlite3_bind_int64(s, 5, c->owner_id);
            rc = step_done(s);
            if (!rc) inserted = sqlite3_changes(c->db);
        }
        if (!rc) {
            if (sync_full && !c->memory_only) db_exec(c, "PRAGMA synchronous=NORMAL");
            break;
        }
        int switched = attempt == 0 ? db_switch_to_memory(c) : BORG_CLIENT_ERR_DB;
        if (switched != BORG_CLIENT_OK) {
            if (sync_full && !c->memory_only) db_exec(c, "PRAGMA synchronous=NORMAL");
            return rc;
        }
        sync_full = false;
    }
    if (!inserted) return BORG_CLIENT_OK; /* same clientCmdId already pending */
    c->ob_has_owned = true;
    return outbox_refill(c);
}

int borg_client_outbox_count(const BorgClient *c, uint32_t *count) {
    if (!c || !count) return BORG_CLIENT_ERR_ARG;
    sqlite3_stmt *s = c->st[S_OB_COUNT];
    sqlite3_reset(s);
    sqlite3_clear_bindings(s);
    uint32_t n = 0;
    int rc;
    while ((rc = sqlite3_step(s)) == SQLITE_ROW) {
        if (outbox_owner_state(c, sqlite3_column_int64(s, 0)) != 0) n++;
    }
    sqlite3_reset(s);
    if (rc != SQLITE_DONE) return BORG_CLIENT_ERR_DB;
    *count = n;
    return BORG_CLIENT_OK;
}

/* ----------------------------------------------------- typed commands */

/* Finishes a heap builder and hands it to enqueue_command; *cmd_id_out on success. */
static int submit(BorgClient *c, BorgBuilder *b, uint8_t kind, const uint8_t *id, uint64_t now_ms,
                  uint8_t *cmd_id_out) {
    const uint8_t *p = NULL;
    size_t n = 0;
    int rc = proto_rc(borg_builder_finish(b, kind, &p, &n));
    if (!rc) rc = borg_client_enqueue_command(c, kind, id, p, n, now_ms);
    borg_builder_free(b);
    if (!rc && cmd_id_out && id) memcpy(cmd_id_out, id, 16);
    return rc;
}

#define TXT(set, r, s) \
    do {               \
        if (s) set(r, s, strlen(s)); \
    } while (0)

int borg_client_send_prompt(BorgClient *c, const uint8_t *session_id, const char *text,
                            const uint8_t *attachment_ids, size_t attachment_count, uint64_t now_ms,
                            uint8_t *cmd_id_out) {
    uint8_t id[16];
    if (!c || !session_id || !text || (attachment_count && !attachment_ids) || attachment_count > 16)
        return BORG_CLIENT_ERR_ARG;
    if (borg_client_generate_uuidv7(id, now_ms)) return BORG_CLIENT_ERR_CRYPTO;
    BorgBuilder b;
    borg_builder_init(&b, NULL, 0);
    BorgSendPromptBuilder r = borg_send_prompt_init_root(&b);
    borg_send_prompt_set_client_cmd_id(r, id, 16);
    borg_send_prompt_set_session_id(r, session_id, 16);
    borg_send_prompt_set_text(r, text, strlen(text));
    if (attachment_count) {
        BorgListBuilder l = borg_send_prompt_init_attachments(r, (uint32_t)attachment_count);
        for (size_t i = 0; i < attachment_count; i++) borg_data_list_set(l, (uint32_t)i, attachment_ids + 32 * i, 32);
    }
    return submit(c, &b, BORG_KIND_SEND_PROMPT, id, now_ms, cmd_id_out);
}

int borg_client_steer_turn(BorgClient *c, const uint8_t *session_id, uint64_t turn_id, const char *text,
                           uint64_t now_ms, uint8_t *cmd_id_out) {
    uint8_t id[16];
    if (!c || !session_id || !text) return BORG_CLIENT_ERR_ARG;
    if (borg_client_generate_uuidv7(id, now_ms)) return BORG_CLIENT_ERR_CRYPTO;
    BorgBuilder b;
    borg_builder_init(&b, NULL, 0);
    BorgSteerTurnBuilder r = borg_steer_turn_init_root(&b);
    borg_steer_turn_set_client_cmd_id(r, id, 16);
    borg_steer_turn_set_session_id(r, session_id, 16);
    borg_steer_turn_set_turn_id(r, turn_id);
    borg_steer_turn_set_text(r, text, strlen(text));
    return submit(c, &b, BORG_KIND_STEER_TURN, id, now_ms, cmd_id_out);
}

int borg_client_cancel_turn(BorgClient *c, const uint8_t *session_id, int has_turn_id, uint64_t turn_id,
                            uint64_t now_ms, uint8_t *cmd_id_out) {
    uint8_t id[16];
    if (!c || !session_id) return BORG_CLIENT_ERR_ARG;
    if (borg_client_generate_uuidv7(id, now_ms)) return BORG_CLIENT_ERR_CRYPTO;
    BorgBuilder b;
    borg_builder_init(&b, NULL, 0);
    BorgCancelTurnBuilder r = borg_cancel_turn_init_root(&b);
    borg_cancel_turn_set_client_cmd_id(r, id, 16);
    borg_cancel_turn_set_session_id(r, session_id, 16);
    borg_cancel_turn_set_has_turn_id(r, has_turn_id != 0);
    borg_cancel_turn_set_turn_id(r, turn_id);
    return submit(c, &b, BORG_KIND_CANCEL_TURN, id, now_ms, cmd_id_out);
}

int borg_client_approve_action(BorgClient *c, const uint8_t *session_id, const uint8_t *approval_id,
                               uint32_t decision, const uint8_t *confirmation_token, size_t token_len,
                               const char *note, uint64_t now_ms, uint8_t *cmd_id_out) {
    uint8_t id[16];
    if (!c || !session_id || !approval_id || !confirmation_token || decision > UINT16_MAX) return BORG_CLIENT_ERR_ARG;
    if (borg_client_generate_uuidv7(id, now_ms)) return BORG_CLIENT_ERR_CRYPTO;
    BorgBuilder b;
    borg_builder_init(&b, NULL, 0);
    BorgApproveActionBuilder r = borg_approve_action_init_root(&b);
    borg_approve_action_set_client_cmd_id(r, id, 16);
    borg_approve_action_set_session_id(r, session_id, 16);
    borg_approve_action_set_approval_id(r, approval_id, 16);
    borg_approve_action_set_decision(r, (uint16_t)decision);
    borg_approve_action_set_confirmation_token(r, confirmation_token, token_len);
    TXT(borg_approve_action_set_note, r, note);
    return submit(c, &b, BORG_KIND_APPROVE_ACTION, id, now_ms, cmd_id_out);
}

static int undo_redo(BorgClient *c, uint8_t kind, const uint8_t *session_id, const uint8_t *checkpoint_id,
                     uint64_t now_ms, uint8_t *cmd_id_out) {
    uint8_t id[16];
    if (!c || !session_id || !checkpoint_id) return BORG_CLIENT_ERR_ARG;
    if (borg_client_generate_uuidv7(id, now_ms)) return BORG_CLIENT_ERR_CRYPTO;
    BorgBuilder b;
    borg_builder_init(&b, NULL, 0);
    /* UndoTo and RedoTo share one layout. */
    BorgUndoToBuilder r = borg_undo_to_init_root(&b);
    borg_undo_to_set_client_cmd_id(r, id, 16);
    borg_undo_to_set_session_id(r, session_id, 16);
    borg_undo_to_set_checkpoint_id(r, checkpoint_id, 16);
    return submit(c, &b, kind, id, now_ms, cmd_id_out);
}

int borg_client_undo_turn(BorgClient *c, const uint8_t *session_id, const uint8_t *checkpoint_id, uint64_t now_ms,
                          uint8_t *cmd_id_out) {
    return undo_redo(c, BORG_KIND_UNDO_TO, session_id, checkpoint_id, now_ms, cmd_id_out);
}

int borg_client_redo_turn(BorgClient *c, const uint8_t *session_id, const uint8_t *checkpoint_id, uint64_t now_ms,
                          uint8_t *cmd_id_out) {
    return undo_redo(c, BORG_KIND_REDO_TO, session_id, checkpoint_id, now_ms, cmd_id_out);
}

int borg_client_create_session(BorgClient *c, const char *cwd, const char *title, const char *provider,
                               const char *model, const char *effort, uint64_t now_ms, uint8_t *cmd_id_out) {
    uint8_t id[16];
    if (!c || !cwd) return BORG_CLIENT_ERR_ARG;
    if (borg_client_generate_uuidv7(id, now_ms)) return BORG_CLIENT_ERR_CRYPTO;
    BorgBuilder b;
    borg_builder_init(&b, NULL, 0);
    BorgCreateSessionBuilder r = borg_create_session_init_root(&b);
    borg_create_session_set_client_cmd_id(r, id, 16);
    borg_create_session_set_cwd(r, cwd, strlen(cwd));
    TXT(borg_create_session_set_title, r, title);
    TXT(borg_create_session_set_provider, r, provider);
    TXT(borg_create_session_set_model, r, model);
    TXT(borg_create_session_set_effort, r, effort);
    return submit(c, &b, BORG_KIND_CREATE_SESSION, id, now_ms, cmd_id_out);
}

int borg_client_configure_session(BorgClient *c, const uint8_t *session_id, const char *provider, const char *model,
                                  const char *effort, const char *title, int archived, uint64_t now_ms,
                                  uint8_t *cmd_id_out) {
    uint8_t id[16];
    if (!c || !session_id || archived < -1 || archived > 1) return BORG_CLIENT_ERR_ARG;
    if (borg_client_generate_uuidv7(id, now_ms)) return BORG_CLIENT_ERR_CRYPTO;
    BorgBuilder b;
    borg_builder_init(&b, NULL, 0);
    BorgConfigureSessionBuilder r = borg_configure_session_init_root(&b);
    borg_configure_session_set_client_cmd_id(r, id, 16);
    borg_configure_session_set_session_id(r, session_id, 16);
    TXT(borg_configure_session_set_provider, r, provider);
    TXT(borg_configure_session_set_model, r, model);
    TXT(borg_configure_session_set_effort, r, effort);
    TXT(borg_configure_session_set_title, r, title);
    borg_configure_session_set_has_archived(r, archived >= 0);
    borg_configure_session_set_archived(r, archived == 1);
    return submit(c, &b, BORG_KIND_CONFIGURE_SESSION, id, now_ms, cmd_id_out);
}

int borg_client_register_push_token(BorgClient *c, uint32_t provider, const uint8_t *token, size_t token_len,
                                    const char *app_id, int sandbox, uint64_t now_ms, uint8_t *cmd_id_out) {
    uint8_t id[16];
    if (!c || !token || !app_id || provider > UINT16_MAX) return BORG_CLIENT_ERR_ARG;
    if (borg_client_generate_uuidv7(id, now_ms)) return BORG_CLIENT_ERR_CRYPTO;
    BorgBuilder b;
    borg_builder_init(&b, NULL, 0);
    BorgRegisterPushTokenBuilder r = borg_register_push_token_init_root(&b);
    borg_register_push_token_set_client_cmd_id(r, id, 16);
    borg_register_push_token_set_provider(r, (uint16_t)provider);
    borg_register_push_token_set_token(r, token, token_len);
    borg_register_push_token_set_app_id(r, app_id, strlen(app_id));
    borg_register_push_token_set_sandbox(r, sandbox != 0);
    return submit(c, &b, BORG_KIND_REGISTER_PUSH_TOKEN, id, now_ms, cmd_id_out);
}

int borg_client_list_sessions(BorgClient *c, uint32_t limit, uint64_t cursor, int include_archived, const char *query,
                              uint64_t now_ms) {
    if (!c) return BORG_CLIENT_ERR_ARG;
    BorgBuilder b;
    borg_builder_init(&b, NULL, 0);
    BorgListSessionsBuilder r = borg_list_sessions_init_root(&b);
    borg_list_sessions_set_limit(r, limit ? limit : 50);
    borg_list_sessions_set_cursor(r, cursor);
    borg_list_sessions_set_include_archived(r, include_archived != 0);
    TXT(borg_list_sessions_set_query, r, query);
    return submit(c, &b, BORG_KIND_LIST_SESSIONS, NULL, now_ms, NULL);
}

int borg_client_search_sessions(BorgClient *c, const uint8_t *request_id, const char *query, uint32_t limit,
                                uint64_t now_ms) {
    if (!c || !request_id || !query) return BORG_CLIENT_ERR_ARG;
    BorgBuilder b;
    borg_builder_init(&b, NULL, 0);
    BorgSearchSessionsBuilder r = borg_search_sessions_init_root(&b);
    borg_search_sessions_set_request_id(r, request_id, 16);
    borg_search_sessions_set_query(r, query, strlen(query));
    borg_search_sessions_set_limit(r, limit ? limit : 20);
    return submit(c, &b, BORG_KIND_SEARCH_SESSIONS, NULL, now_ms, NULL);
}

/* --------------------------------------------------------- session sync */

static int set_subscribed(BorgClient *c, const uint8_t *sid, bool on) {
    for (int attempt = 0; attempt < 2; attempt++) {
        sqlite3_stmt *st = stmt(c, S_SESS_ENSURE);
        bind_id(st, 1, sid);
        int rc = step_done(st);
        if (!rc) {
            st = stmt(c, S_SESS_SUB);
            bind_id(st, 1, sid);
            sqlite3_bind_int(st, 2, on);
            rc = step_done(st);
        }
        if (!rc) return BORG_CLIENT_OK;
        if (attempt != 0 || db_switch_to_memory(c) != BORG_CLIENT_OK) return BORG_CLIENT_ERR_DB;
    }
    return BORG_CLIENT_ERR_DB;
}

int borg_client_subscribe(BorgClient *c, const uint8_t *session_id, int want_snapshot, uint64_t from_seq,
                          uint64_t now_ms) {
    if (!c || !session_id) return BORG_CLIENT_ERR_ARG;
    Session *s = sess_add(c, session_id);
    if (!s) return BORG_CLIENT_ERR_NOMEM;
    if (s->state != BORG_SYNC_DETACHED) return BORG_CLIENT_ERR_STATE;
    if (from_seq && from_seq != s->last_seq) return BORG_CLIENT_ERR_ARG;
    c->now = now_ms;
    if (!s->subscribed) {
        if (set_subscribed(c, session_id, true)) return BORG_CLIENT_ERR_DB;
        s->subscribed = true;
    }
    if (c->link != BORG_LINK_ONLINE || !c->welcomed) return BORG_CLIENT_OK; /* resumed after Welcome */
    s->snap_failures = 0;
    bool resume = !want_snapshot && from_seq == s->last_seq;
    return send_subscribe(c, s, !resume, from_seq);
}

int borg_client_unsubscribe(BorgClient *c, const uint8_t *session_id, uint64_t now_ms) {
    if (!c || !session_id) return BORG_CLIENT_ERR_ARG;
    Session *s = sess_find(c, session_id);
    if (!s || !s->subscribed) return BORG_CLIENT_ERR_NOT_FOUND;
    c->now = now_ms;
    if (set_subscribed(c, session_id, false)) return BORG_CLIENT_ERR_DB;
    s->subscribed = false;
    int rc = BORG_CLIENT_OK;
    if (c->link == BORG_LINK_ONLINE && c->welcomed) {
        BorgBuilder b;
        borg_builder_init(&b, NULL, 0);
        BorgUnsubscribeSessionBuilder r = borg_unsubscribe_session_init_root(&b);
        borg_unsubscribe_session_set_session_id(r, session_id, 16);
        rc = push_built(c, &b, BORG_KIND_UNSUBSCRIBE_SESSION);
    }
    if (s->state != BORG_SYNC_DETACHED) sync_set(c, s, BORG_SYNC_DETACHED, 0);
    return rc;
}

int borg_client_focus(BorgClient *c, const uint8_t *session_id, uint64_t now_ms) {
    if (!c) return BORG_CLIENT_ERR_ARG;
    c->now = now_ms;
    c->has_focus = true;
    if (session_id) {
        c->focus_nonempty = true;
        memcpy(c->focus_id, session_id, 16);
    } else {
        c->focus_nonempty = false;
        memset(c->focus_id, 0, sizeof(c->focus_id));
    }
    if (c->link != BORG_LINK_ONLINE || !c->welcomed) return BORG_CLIENT_OK;
    return send_focus(c);
}

int borg_client_request_snapshot(BorgClient *c, const uint8_t *session_id, uint64_t from_seq, uint64_t now_ms) {
    if (!c || !session_id) return BORG_CLIENT_ERR_ARG;
    Session *s = sess_find(c, session_id);
    if (!s || !s->subscribed) return BORG_CLIENT_ERR_NOT_FOUND;
    if (from_seq && from_seq != s->last_seq) return BORG_CLIENT_ERR_ARG;
    if (c->link != BORG_LINK_ONLINE || !c->welcomed) return BORG_CLIENT_ERR_STATE;
    c->now = now_ms;
    s->snap_failures = 0;
    return send_subscribe(c, s, true, from_seq);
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

/* ------------------------------------------------- cold-start cache reads */

/* Appends a blob to a growable byte buffer; returns its offset (SIZE_MAX on OOM). */
static size_t blob_add(uint8_t **buf, size_t *len, size_t *cap, const void *p, size_t n) {
    if (*len + n > *cap) {
        size_t ncap = *cap ? *cap : 4096;
        while (ncap < *len + n) ncap *= 2;
        uint8_t *nb = realloc(*buf, ncap);
        if (!nb) return SIZE_MAX;
        *buf = nb;
        *cap = ncap;
    }
    size_t off = *len;
    if (n) memcpy(*buf + off, p, n);
    *len += n;
    return off;
}

int borg_client_cached_sessions(BorgClient *c, const BorgCachedSession **out, size_t *count) {
    if (!c || !out || !count) return BORG_CLIENT_ERR_ARG;
    free(c->view_sess);
    free(c->view_sess_data);
    c->view_sess = NULL;
    c->view_sess_data = NULL;
    *out = NULL;
    *count = 0;
    BorgCachedSession *v = NULL;
    size_t n = 0, vcap = 0, dlen = 0, dcap = 0;
    uint8_t *data = NULL;
    sqlite3_stmt *s = stmt(c, S_SESS_LIST);
    int rc;
    while ((rc = sqlite3_step(s)) == SQLITE_ROW) {
        if (sqlite3_column_bytes(s, 0) != 16) continue;
        if (n == vcap) {
            vcap = vcap ? vcap * 2 : 16;
            BorgCachedSession *nv = realloc(v, vcap * sizeof(*nv));
            if (!nv) break;
            v = nv;
        }
        BorgCachedSession *e = &v[n];
        memset(e, 0, sizeof(*e));
        memcpy(e->session_id, sqlite3_column_blob(s, 0), 16);
        e->last_applied_seq = (uint64_t)sqlite3_column_int64(s, 1);
        e->updated_at_ms = (uint64_t)sqlite3_column_int64(s, 2);
        e->subscribed = (uint32_t)sqlite3_column_int(s, 3);
        e->turn_state = (uint32_t)sqlite3_column_int(s, 4);
        e->unread = (uint32_t)sqlite3_column_int64(s, 5);
        e->pending_approvals = (uint32_t)sqlite3_column_int(s, 6);
        e->archived = (uint32_t)sqlite3_column_int(s, 7);
        Session *m = sess_find(c, e->session_id);
        e->sync_state = m ? m->state : BORG_SYNC_DETACHED;
        e->summary_len = (size_t)sqlite3_column_bytes(s, 8);
        size_t off = e->summary_len ? blob_add(&data, &dlen, &dcap, sqlite3_column_blob(s, 8), e->summary_len) : 0;
        if (off == SIZE_MAX) break;
        e->summary = (const uint8_t *)(uintptr_t)off; /* rebased below, once data stops moving */
        n++;
    }
    sqlite3_reset(s);
    if (rc != SQLITE_DONE) {
        free(v);
        free(data);
        return rc == SQLITE_ROW ? BORG_CLIENT_ERR_NOMEM : BORG_CLIENT_ERR_DB;
    }
    for (size_t i = 0; i < n; i++) v[i].summary = v[i].summary_len ? data + (uintptr_t)v[i].summary : NULL;
    c->view_sess = v;
    c->view_sess_data = data;
    *out = v;
    *count = n;
    return BORG_CLIENT_OK;
}

int borg_client_cached_blocks(BorgClient *c, const uint8_t *session_id, const BorgCachedBlock **out, size_t *count,
                              uint64_t *last_applied_seq) {
    if (!c || !session_id || !out || !count) return BORG_CLIENT_ERR_ARG;
    free(c->view_blocks);
    free(c->view_blocks_data);
    c->view_blocks = NULL;
    c->view_blocks_data = NULL;
    *out = NULL;
    *count = 0;
    BorgCachedBlock *v = NULL;
    size_t n = 0, vcap = 0, dlen = 0, dcap = 0;
    uint8_t *data = NULL;
    sqlite3_stmt *s = stmt(c, S_BLOCK_LIST);
    bind_id(s, 1, session_id);
    int rc;
    while ((rc = sqlite3_step(s)) == SQLITE_ROW) {
        if (n == vcap) {
            vcap = vcap ? vcap * 2 : 64;
            BorgCachedBlock *nv = realloc(v, vcap * sizeof(*nv));
            if (!nv) break;
            v = nv;
        }
        BorgCachedBlock *e = &v[n];
        e->block_id = (uint64_t)sqlite3_column_int64(s, 0);
        e->seq = (uint64_t)sqlite3_column_int64(s, 1);
        e->block_len = (size_t)sqlite3_column_bytes(s, 2);
        e->created_ms = (uint64_t)sqlite3_column_int64(s, 3);
        size_t off = blob_add(&data, &dlen, &dcap, sqlite3_column_blob(s, 2), e->block_len);
        if (off == SIZE_MAX) break;
        e->block = (const uint8_t *)(uintptr_t)off;
        n++;
    }
    sqlite3_reset(s);
    if (rc != SQLITE_DONE) {
        free(v);
        free(data);
        return rc == SQLITE_ROW ? BORG_CLIENT_ERR_NOMEM : BORG_CLIENT_ERR_DB;
    }
    for (size_t i = 0; i < n; i++) v[i].block = data + (uintptr_t)v[i].block;
    c->view_blocks = v;
    c->view_blocks_data = data;
    *out = v;
    *count = n;
    if (last_applied_seq) {
        Session *m = sess_find(c, session_id);
        *last_applied_seq = m ? m->last_seq : 0;
    }
    return BORG_CLIENT_OK;
}

/* -------------------------------------------------------- introspection */

uint32_t borg_client_link_state(const BorgClient *c) { return c ? c->link : BORG_LINK_DISCONNECTED; }
uint64_t borg_client_link_gen(const BorgClient *c) { return c ? c->gen : 0; }
uint32_t borg_client_route(const BorgClient *c) { return c ? c->route : BORG_ROUTE_NONE; }
int borg_client_ready(const BorgClient *c) { return c && c->link == BORG_LINK_ONLINE && c->welcomed; }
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

int borg_client_is_paired(const BorgClient *c) { return c && c->server; }

int borg_client_pair_relay_ticket(const BorgClient *c, char *out, size_t cap, size_t *out_len) {
    static const char B64[] = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    if (!c || !out_len || (!out && cap)) return BORG_CLIENT_ERR_ARG;
    if (c->server || !c->has_expected_pair) return BORG_CLIENT_ERR_NOT_FOUND;
    uint8_t raw[BORG_PAIR_RELAY_TICKET_LEN + 1] = {0}; /* zero pad for the final 2-byte group */
    *out_len = (BORG_PAIR_RELAY_TICKET_LEN * 4 + 2) / 3;
    if (cap <= *out_len) return BORG_CLIENT_ERR_BUFFER;
    if (borg_pair_relay_ticket(c->expected_host_id, c->psk, raw)) return BORG_CLIENT_ERR_CRYPTO;
    size_t o = 0;
    for (size_t i = 0; i < BORG_PAIR_RELAY_TICKET_LEN; i += 3) {
        uint32_t v = (uint32_t)raw[i] << 16 | (uint32_t)raw[i + 1] << 8 | raw[i + 2];
        for (int k = 18; k >= 0 && o < *out_len; k -= 6) out[o++] = B64[(v >> k) & 63];
    }
    out[o] = '\0';
    wipe(raw, sizeof(raw));
    return BORG_CLIENT_OK;
}

int borg_client_stats(const BorgClient *c, BorgClientStats *out) {
    if (!c || !out) return BORG_CLIENT_ERR_ARG;
    *out = c->stats;
    for (int i = 0; i < 4; i++) {
        out->bytes_queued[i] = c->lanes[i].bytes;
        out->rx_credit[i] = i ? c->rx_credit[i] : UINT64_MAX;
    }
    out->srtt_ms = c->srtt;
    return BORG_CLIENT_OK;
}

/* ------------------------------------------------------------ lifecycle */

static int db_read_user_version(sqlite3 *db, int *out) {
    sqlite3_stmt *s = NULL;
    if (sqlite3_prepare_v2(db, "PRAGMA user_version", -1, &s, NULL) != SQLITE_OK) return BORG_CLIENT_ERR_DB;
    int version = sqlite3_step(s) == SQLITE_ROW ? sqlite3_column_int(s, 0) : -1;
    sqlite3_finalize(s);
    if (version < 0) return BORG_CLIENT_ERR_DB;
    *out = version;
    return BORG_CLIENT_OK;
}

static int db_open(BorgClient *c, const char *path) {
    c->memory_only = strcmp(path, ":memory:") == 0;
    if (sqlite3_open_v2(path, &c->db, SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE | SQLITE_OPEN_NOMUTEX, NULL) !=
        SQLITE_OK)
        return BORG_CLIENT_ERR_DB;
    sqlite3_busy_timeout(c->db, DB_BUSY_TIMEOUT_MS);
    if (db_exec(c, "PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA temp_store=MEMORY;"))
        return BORG_CLIENT_ERR_DB;
    int version = 0;
    if (db_read_user_version(c->db, &version)) return BORG_CLIENT_ERR_DB;
    if (version != SCHEMA_VERSION) {
        if (db_exec(c, "BEGIN IMMEDIATE")) return BORG_CLIENT_ERR_DB;
        int vrc = db_read_user_version(c->db, &version);
        if (!vrc && version == 2) {
            vrc = db_exec(c, "ALTER TABLE blocks ADD COLUMN created_ms INTEGER NOT NULL DEFAULT 0;"
                             "UPDATE sessions SET last_applied_seq=0;"
                             "PRAGMA user_version=3;");
            if (!vrc) version = SCHEMA_VERSION;
        }
        /* A cache from another wire format is disposable: start clean. */
        if (!vrc && version != 0 && version != SCHEMA_VERSION)
            vrc = db_exec(c, "DROP TABLE IF EXISTS sessions; DROP TABLE IF EXISTS blocks; DROP TABLE IF EXISTS outbox;"
                             "DROP TABLE IF EXISTS meta;");
        if (!vrc && version != SCHEMA_VERSION) vrc = db_exec(c, SCHEMA);
        if (!vrc) vrc = db_exec(c, "COMMIT");
        if (vrc) {
            db_exec(c, "ROLLBACK");
            return BORG_CLIENT_ERR_DB;
        }
    }
    sqlite3_stmt *s;
    for (int i = 0; i < S_COUNT; i++)
        if (sqlite3_prepare_v3(c->db, SQL[i], -1, SQLITE_PREPARE_PERSISTENT, &c->st[i], NULL) != SQLITE_OK)
            return BORG_CLIENT_ERR_DB;
    if (sqlite3_prepare_v2(c->db, "SELECT v FROM meta WHERE k='resume_token'", -1, &s, NULL) != SQLITE_OK)
        return BORG_CLIENT_ERR_DB;
    if (sqlite3_step(s) == SQLITE_ROW && (size_t)sqlite3_column_bytes(s, 0) <= sizeof(c->resume_token)) {
        c->resume_len = (size_t)sqlite3_column_bytes(s, 0);
        if (c->resume_len) memcpy(c->resume_token, sqlite3_column_blob(s, 0), c->resume_len);
    }
    sqlite3_finalize(s);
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

static size_t meta_copy(sqlite3_stmt *s, uint8_t *dst, size_t cap) {
    size_t n = (size_t)sqlite3_column_bytes(s, 1);
    if (n > cap) return 0;
    if (n) memcpy(dst, sqlite3_column_blob(s, 1), n);
    return n;
}

/* A persisted pairing bundle is adopted only when it still matches the QR data and verifies. */
static int load_paired(BorgClient *c) {
    sqlite3_stmt *s;
    if (sqlite3_prepare_v2(c->db, "SELECT k,v FROM meta WHERE k GLOB 'paired_*'", -1, &s, NULL) != SQLITE_OK)
        return BORG_CLIENT_ERR_DB;
    uint8_t host[16], sha[32], root[BORG_ROOT_PUBLIC_KEY_LEN], id[BORG_IDENTITY_PUBLIC_MAX_LEN],
        sig[BORG_ROOT_CERT_SIG_LEN], digest[32];
    size_t hl = 0, shl = 0, rl = 0, il = 0, sl = 0;
    int suite = 0, rc;
    while ((rc = sqlite3_step(s)) == SQLITE_ROW) {
        const char *k = (const char *)sqlite3_column_text(s, 0);
        if (!strcmp(k, "paired_suite")) suite = sqlite3_column_int(s, 1);
        else if (!strcmp(k, "paired_host_id")) hl = meta_copy(s, host, sizeof(host));
        else if (!strcmp(k, "paired_root_sha256")) shl = meta_copy(s, sha, sizeof(sha));
        else if (!strcmp(k, "paired_root_pub")) rl = meta_copy(s, root, sizeof(root));
        else if (!strcmp(k, "paired_server_id_pub")) il = meta_copy(s, id, sizeof(id));
        else if (!strcmp(k, "paired_server_cert_sig")) sl = meta_copy(s, sig, sizeof(sig));
    }
    sqlite3_finalize(s);
    if (rc != SQLITE_DONE) return BORG_CLIENT_ERR_DB;
    unsigned int dl = sizeof(digest);
    if (suite != c->suite || hl != sizeof(host) || shl != sizeof(sha) || rl != sizeof(root) || !il ||
        sl != sizeof(sig) || memcmp(host, c->expected_host_id, 16) || memcmp(sha, c->expected_root_sha256, 32) ||
        EVP_Digest(root, rl, digest, &dl, EVP_sha256(), NULL) != 1 || memcmp(digest, c->expected_root_sha256, 32) ||
        borg_root_verify_cert(root, rl, id, il, sig, sl) != BORG_CRYPTO_OK ||
        borg_identity_deserialize_public(id, il, &c->server) != BORG_CRYPTO_OK)
        return BORG_CLIENT_OK; /* first contact */
    uint8_t dev[16];
    borg_identity_device_id(c->server, dev);
    if (borg_identity_suite(c->server) != c->suite || memcmp(dev, c->expected_host_id, 16)) {
        borg_identity_free(c->server);
        c->server = NULL;
    }
    return BORG_CLIENT_OK;
}

static int client_open(const BorgClientConfig *cfg, const uint8_t *host_id, const uint8_t *root_sha,
                       BorgClient **out) {
    const char *version = DEF(cfg->client_version, "borg_client/2");
    uint16_t suite = DEF(cfg->suite, (uint16_t)BORG_SUITE_STANDARD);
    if (!borg_suite_is_supported(suite) || cfg->dpop_ttl_ms > BORG_DPOP_MAX_LIFETIME_MS ||
        (cfg->dpop_ttl_ms && cfg->dpop_ttl_ms < 2 * DPOP_REFRESH_EARLY_MS) ||
        cfg->rekey_max_frames > BORG_REKEY_MAX_FRAMES || cfg->rekey_max_bytes > BORG_REKEY_MAX_BYTES ||
        cfg->initial_credit > CREDIT_WINDOW_MAX || strlen(version) > 64 ||
        (cfg->device_name && strlen(cfg->device_name) > 128))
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
                (!host_id && borg_identity_deserialize_public(cfg->server_identity_public,
                                                              cfg->server_identity_public_len, &c->server))))
        rc = BORG_CLIENT_ERR_ARG;
    if (!rc && (borg_identity_suite(c->self) != suite || (c->server && borg_identity_suite(c->server) != suite)))
        rc = BORG_CLIENT_ERR_ARG;
    if (!rc && !host_id && cfg->root_public &&
        borg_root_verify_cert(cfg->root_public, cfg->root_public_len, cfg->server_identity_public,
                              cfg->server_identity_public_len, cfg->server_cert_sig, cfg->server_cert_sig_len))
        rc = BORG_CLIENT_ERR_AUTH;
    if (rc) {
        borg_client_free(c);
        return rc;
    }
    memcpy(c->psk, cfg->psk, BORG_PSK_LEN);
    if (host_id) {
        c->has_expected_pair = true;
        memcpy(c->expected_host_id, host_id, 16);
        memcpy(c->expected_root_sha256, root_sha, 32);
    }
    if (cfg->relay_host_id || host_id) {
        memcpy(c->relay_host, cfg->relay_host_id ? cfg->relay_host_id : host_id, 16);
        c->has_relay_host = true;
    }
    c->suite = suite;
    c->platform = cfg->platform;
    c->render_caps = cfg->render_caps;
    memcpy(c->client_version, version, strlen(version) + 1);
    if (cfg->device_name) memcpy(c->device_name, cfg->device_name, strlen(cfg->device_name) + 1);
    c->rekey_frames = cfg->rekey_max_frames;
    c->rekey_bytes = cfg->rekey_max_bytes;
    c->rekey_interval = DEF(cfg->rekey_interval_ms, 3600000u);
    c->backoff_base = DEF(cfg->backoff_base_ms, 500u);
    c->backoff_max = DEF(cfg->backoff_max_ms, 30000u);
    c->connect_timeout = DEF(cfg->connect_timeout_ms, 10000u);
    c->dpop_ttl = DEF(cfg->dpop_ttl_ms, 600000u);
    c->initial_credit = DEF(cfg->initial_credit, 262144u);
    c->heartbeat = PING_IDLE_MS;
    static const uint32_t lane_caps[4] = {65536u, 1u << 20, 1u << 20, 16u << 20};
    for (int i = 0; i < 4; i++) c->lane_cap[i] = DEF(cfg->lane_queue_cap[i], lane_caps[i]);
    c->snap_max = DEF(cfg->max_snapshot_bytes, 64u << 20);
    c->rng = cfg->jitter_seed;
    if (!c->rng && borg_random_bytes((uint8_t *)&c->rng, sizeof(c->rng))) rc = BORG_CLIENT_ERR_CRYPTO;
    uint32_t owner_nonce = 0;
    if (!rc && borg_random_bytes((uint8_t *)&owner_nonce, sizeof(owner_nonce))) rc = BORG_CLIENT_ERR_CRYPTO;
    if (!rc) {
#ifdef _WIN32
        uint32_t pid = (uint32_t)GetCurrentProcessId() & 0x7fffffffu;
#else
        uint32_t pid = (uint32_t)getpid() & 0x7fffffffu;
#endif
        if (!pid) pid = 1u;
        c->owner_id = ((int64_t)pid << 32) | (int64_t)(owner_nonce | 1u);
    }
    c->route = BORG_ROUTE_NONE;
    if (!rc) rc = db_open(c, cfg->db_path);
    if (!rc && host_id) rc = load_paired(c);
    if (rc) {
        borg_client_free(c);
        return rc;
    }
    *out = c;
    return BORG_CLIENT_OK;
}

int borg_client_new(const BorgClientConfig *cfg, BorgClient **out) {
    if (!cfg || !out || !cfg->db_path || !cfg->identity_private || !cfg->server_identity_public || !cfg->psk)
        return BORG_CLIENT_ERR_ARG;
    return client_open(cfg, NULL, NULL, out);
}

int borg_client_new_pairing(const BorgClientConfig *cfg, const uint8_t *expected_host_id,
                            const uint8_t *expected_root_pubkey_sha256, BorgClient **out) {
    if (!cfg || !out || !cfg->db_path || !cfg->identity_private || cfg->server_identity_public || !cfg->psk ||
        !expected_host_id || !expected_root_pubkey_sha256)
        return BORG_CLIENT_ERR_ARG;
    return client_open(cfg, expected_host_id, expected_root_pubkey_sha256, out);
}

void borg_client_free(BorgClient *c) {
    if (!c) return;
    borg_handshake_free(c->hs);
    borg_aead_free(c->ch);
    borg_identity_free(c->self);
    borg_identity_free(c->server);
    for (int i = 0; i < 4; i++) lane_clear(&c->lanes[i]);
    for (size_t i = 0; i < c->nsess; i++) snap_reset(&c->sess[i]);
    free(c->sess);
    for (size_t i = 0; i < c->ev_len; i++) free(c->ev[(c->ev_head + i) % c->ev_cap].buf);
    free(c->ev);
    free(c->ev_cur);
    free(c->view_sess);
    free(c->view_sess_data);
    free(c->view_blocks);
    free(c->view_blocks_data);
    if (c->db && !c->memory_only && c->ob_has_owned && c->st[S_OB_RELEASE]) {
        if (c->in_batch) {
            sqlite3_exec(c->db, "ROLLBACK", NULL, NULL, NULL);
            c->in_batch = false;
        }
        sqlite3_stmt *s = stmt(c, S_OB_RELEASE);
        sqlite3_bind_int64(s, 1, c->owner_id);
        (void)step_done(s);
    }
    for (int i = 0; i < S_COUNT; i++) sqlite3_finalize(c->st[i]);
    sqlite3_close(c->db);
    if (c->pt) wipe(c->pt, BORG_FRAME_MAX_PAYLOAD + 1);
    free(c->rx);
    free(c->pt);
    free(c->scratch);
    wipe(c, sizeof(*c));
    free(c);
}
