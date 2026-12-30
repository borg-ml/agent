/* borg_store.c: production C11 implementation of borg_store.h. */
#define _GNU_SOURCE
#include "borg_store.h"

#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <openssl/evp.h>
#include <pthread.h>
#include <sqlite3.h>
#include <stdarg.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <strings.h>
#include <sys/stat.h>
#include <time.h>
#include <unistd.h>
#include <zstd.h>

#if defined(_WIN32)
#ifndef WIN32_LEAN_AND_MEAN
#define WIN32_LEAN_AND_MEAN
#endif
#include <windows.h>
#include <direct.h>
#include <io.h>
#include <openssl/rand.h>
#elif defined(__APPLE__)
#include <pthread/qos.h>
#include <sys/sysctl.h>
#else
#include <sys/resource.h>
#include <sys/syscall.h>
#if defined(__linux__)
#include <linux/fs.h>
#include <sys/ioctl.h>
#endif
#endif

/* SQLite accepts UTF-8 directly; use wide paths for all other Windows I/O. */
#ifdef _WIN32
#define STORE_PATH_MAX 4096
typedef struct _stat64 FileStat;
#define file_fstat _fstat64

static int wide_path(const char *path, wchar_t out[STORE_PATH_MAX]) {
    if (MultiByteToWideChar(CP_UTF8, MB_ERR_INVALID_CHARS, path, -1, out, STORE_PATH_MAX)) return 0;
    errno = GetLastError() == ERROR_INSUFFICIENT_BUFFER ? ENAMETOOLONG : EINVAL;
    return -1;
}

static int make_dir(const char *path) {
    wchar_t w[STORE_PATH_MAX];
    return wide_path(path, w) ? -1 : _wmkdir(w);
}

static int file_stat(const char *path, FileStat *sb) {
    wchar_t w[STORE_PATH_MAX];
    return wide_path(path, w) ? -1 : _wstat64(w, sb);
}

static bool file_exists(const char *path) {
    wchar_t w[STORE_PATH_MAX];
    return !wide_path(path, w) && _waccess(w, 0) == 0;
}

static int file_unlink(const char *path) {
    wchar_t w[STORE_PATH_MAX];
    return wide_path(path, w) ? -1 : _wunlink(w);
}

static int open_read(const char *path) {
    wchar_t w[STORE_PATH_MAX];
    if (wide_path(path, w)) return -1;
    /* Readers must not block a concurrent atomic replacement or last-reference deletion. */
    HANDLE h = CreateFileW(w, GENERIC_READ, FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                           NULL, OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL, NULL);
    if (h == INVALID_HANDLE_VALUE) {
        DWORD err = GetLastError();
        errno = err == ERROR_FILE_NOT_FOUND || err == ERROR_PATH_NOT_FOUND ? ENOENT : EIO;
        return -1;
    }
    int fd = _open_osfhandle((intptr_t)h, _O_RDONLY | _O_BINARY | _O_NOINHERIT);
    if (fd < 0) CloseHandle(h);
    return fd;
}
#else
#define STORE_PATH_MAX PATH_MAX
typedef struct stat FileStat;
#define file_fstat fstat
#define file_stat stat
#define file_unlink unlink
static int make_dir(const char *path) { return mkdir(path, 0700); }
static bool file_exists(const char *path) { return access(path, F_OK) == 0; }
static int open_read(const char *path) { return open(path, O_RDONLY | O_CLOEXEC); }
#endif

#define QUEUE_CAP 4096
#define MAX_BATCH 256
#define MAX_READERS 64
#define SEARCH_READERS 2
#ifndef CKPT_INTERVAL_MS
#define CKPT_INTERVAL_MS 30000
#endif
#ifndef CKPT_WAL_BYTES
#define CKPT_WAL_BYTES (32ull << 20)
#endif
#define FTS_SESSION_BATCH 256
#define FTS_EVENT_BATCH 512
#define FTS_IDLE_MS 50
#define ZSTD_LEVEL 3
#define BORG_RETRY_INTERNAL 100
#define NUL32 0xFFFFFFFFu

/* ------------------------------------------------------------------------------------ */
/* Time and small helpers                                                               */

static int64_t wall_ms(void) {
    struct timespec ts;
    clock_gettime(CLOCK_REALTIME, &ts);
    return (int64_t)ts.tv_sec * 1000 + ts.tv_nsec / 1000000;
}

static uint64_t mono_ms(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (uint64_t)ts.tv_sec * 1000u + (uint64_t)ts.tv_nsec / 1000000u;
}

static void deadline_after(struct timespec *ts, uint64_t ms) {
    clock_gettime(CLOCK_MONOTONIC, ts);
    ts->tv_sec += (time_t)(ms / 1000);
    ts->tv_nsec += (long)(ms % 1000) * 1000000L;
    if (ts->tv_nsec >= 1000000000L) {
        ts->tv_sec++;
        ts->tv_nsec -= 1000000000L;
    }
}

static int cond_init_mono(pthread_cond_t *cv) {
#if defined(__APPLE__) || defined(_WIN32)
    return pthread_cond_init(cv, NULL);
#else
    pthread_condattr_t a;
    if (pthread_condattr_init(&a) != 0) return -1;
    pthread_condattr_setclock(&a, CLOCK_MONOTONIC);
    int rc = pthread_cond_init(cv, &a);
    pthread_condattr_destroy(&a);
    return rc;
#endif
}

static int wait_until(pthread_cond_t *cv, pthread_mutex_t *mu, const struct timespec *deadline) {
#if defined(__APPLE__) || defined(_WIN32)
    /* Darwin and winpthreads support relative waits. Keep the same monotonic deadline
     * across spurious wakeups even if the wall clock changes. */
    struct timespec now;
    clock_gettime(CLOCK_MONOTONIC, &now);
    struct timespec left = {deadline->tv_sec - now.tv_sec, deadline->tv_nsec - now.tv_nsec};
    if (left.tv_nsec < 0) {
        left.tv_sec--;
        left.tv_nsec += 1000000000L;
    }
    if (left.tv_sec < 0) return ETIMEDOUT;
    return pthread_cond_timedwait_relative_np(cv, mu, &left);
#else
    return pthread_cond_timedwait(cv, mu, deadline);
#endif
}

static bool valid_id(const char *s) {
    if (!s || !*s) return false;
    return strnlen(s, BORG_ID_MAX + 1) <= BORG_ID_MAX;
}

static bool valid_text(const char *s) { return s && *s; }

static _Thread_local char g_last_error[512];

static void clear_last_error(void) { g_last_error[0] = '\0'; }

#if defined(__GNUC__) || defined(__clang__)
__attribute__((format(printf, 1, 2)))
#endif
static void set_last_error(const char *fmt, ...) {
    va_list ap;
    va_start(ap, fmt);
    vsnprintf(g_last_error, sizeof g_last_error, fmt, ap);
    va_end(ap);
}

static bool errno_is_disk_full(int err) {
#ifdef EDQUOT
    if (err == EDQUOT) return true;
#endif
    return err == ENOSPC;
}

static bool one_of(const char *s, const char *const *set) {
    if (!s) return false;
    for (; *set; set++)
        if (strcmp(s, *set) == 0) return true;
    return false;
}

static const char *const PHASES[] = {"idle", "running", "waiting_approval", "compacting",
                                     "recovering", "closed", NULL};
static const char *const REPLAY_CLASSES[] = {"pure", "idempotent", "external_effect", NULL};
static const char *const PLAN_STATUSES[] = {"pending", "in_progress", "blocked",
                                            "awaiting_review", "completed", NULL};
static const char *const ROLES[] = {"view", "approve", "operate", "owner", "viewer", NULL};

static bool valid_sha_hex(const char *s) {
    if (!s) return false;
    for (int i = 0; i < 64; i++) {
        char c = s[i];
        if (!((c >= '0' && c <= '9') || (c >= 'a' && c <= 'f'))) return false;
    }
    return s[64] == '\0';
}

static bool sha_empty(const char *s) { return !s || !*s; }

static void put_le64(uint8_t *p, uint64_t v) {
    for (int i = 0; i < 8; i++) p[i] = (uint8_t)(v >> (8 * i));
}

/* ------------------------------------------------------------------------------------ */
/* Schema                                                                               */

static const char *const JOURNAL_SCHEMA =
    "CREATE TABLE IF NOT EXISTS sessions ("
    " session_id TEXT PRIMARY KEY,"
    " parent_session_id TEXT NULL REFERENCES sessions(session_id),"
    " team_path TEXT NOT NULL, cwd TEXT NOT NULL, provider TEXT NOT NULL, model TEXT NOT NULL,"
    " phase TEXT NOT NULL CHECK(phase IN ('idle','running','waiting_approval','compacting','recovering','closed')),"
    " head_seq INTEGER NOT NULL DEFAULT 0, catalog_seq INTEGER NOT NULL DEFAULT 0,"
    " snapshot_seq INTEGER NOT NULL DEFAULT 0, snapshot_blob BLOB NULL,"
    " title TEXT NULL, title_frozen INTEGER NOT NULL DEFAULT 0,"
    " created_ms INTEGER NOT NULL, updated_ms INTEGER NOT NULL);"
    "CREATE INDEX IF NOT EXISTS idx_sessions_catalog ON sessions(catalog_seq DESC, updated_ms DESC);"
    "CREATE TABLE IF NOT EXISTS events ("
    " session_id TEXT NOT NULL REFERENCES sessions(session_id), seq INTEGER NOT NULL,"
    " kind INTEGER NOT NULL, turn_id TEXT NULL, created_ms INTEGER NOT NULL, payload BLOB NOT NULL,"
    " PRIMARY KEY (session_id, seq)) WITHOUT ROWID;"
    "CREATE INDEX IF NOT EXISTS idx_events_kind_meta ON events(session_id, kind, seq) WHERE kind >= 41;"
    "CREATE TABLE IF NOT EXISTS commands ("
    " idempotency_key TEXT PRIMARY KEY, session_id TEXT NOT NULL, committed_seq INTEGER NOT NULL,"
    " status INTEGER NOT NULL, reply_blob BLOB NOT NULL, created_ms INTEGER NOT NULL);"
    "CREATE TABLE IF NOT EXISTS effects ("
    " effect_id TEXT PRIMARY KEY, session_id TEXT NOT NULL REFERENCES sessions(session_id),"
    " turn_id TEXT NOT NULL, tool_name TEXT NOT NULL,"
    " replay_class TEXT NOT NULL CHECK(replay_class IN ('pure','idempotent','external_effect')),"
    " state TEXT NOT NULL CHECK(state IN ('intent','executing','settled','in_doubt')),"
    " intent_seq INTEGER NOT NULL, outcome_seq INTEGER NULL,"
    " pre_snapshot_blob BLOB NULL, post_snapshot_blob BLOB NULL,"
    " child_pid INTEGER NULL, child_start_ticks INTEGER NULL, child_boot_id TEXT NULL,"
    " created_ms INTEGER NOT NULL, updated_ms INTEGER NOT NULL);"
    "CREATE INDEX IF NOT EXISTS idx_effects_inflight ON effects(session_id)"
    " WHERE state IN ('intent','executing');"
    "CREATE TABLE IF NOT EXISTS undo_checkpoints ("
    " session_id TEXT NOT NULL REFERENCES sessions(session_id), checkpoint_id INTEGER NOT NULL,"
    " turn_id TEXT NOT NULL, journal_seq INTEGER NOT NULL, manifest_blob BLOB NOT NULL,"
    " active INTEGER NOT NULL DEFAULT 1, PRIMARY KEY (session_id, checkpoint_id)) WITHOUT ROWID;"
    "CREATE TABLE IF NOT EXISTS plan_items ("
    " session_id TEXT NOT NULL REFERENCES sessions(session_id), item_id TEXT NOT NULL,"
    " position INTEGER NOT NULL, content TEXT NOT NULL,"
    " status TEXT NOT NULL CHECK(status IN ('pending','in_progress','blocked','awaiting_review','completed')),"
    " updated_ms INTEGER NOT NULL, PRIMARY KEY (session_id, item_id)) WITHOUT ROWID;"
    "CREATE TABLE IF NOT EXISTS session_attention ("
    " session_id TEXT PRIMARY KEY REFERENCES sessions(session_id),"
    " unread_count INTEGER NOT NULL DEFAULT 0,"
    " last_response_ms INTEGER NOT NULL DEFAULT 0,"
    " last_read_ms INTEGER NOT NULL DEFAULT 0,"
    " needs_attention INTEGER NOT NULL DEFAULT 0,"
    " attention_reason TEXT NOT NULL DEFAULT '',"
    " attention_set_ms INTEGER NOT NULL DEFAULT 0,"
    " updated_ms INTEGER NOT NULL DEFAULT 0) WITHOUT ROWID;"
    "CREATE TABLE IF NOT EXISTS leases ("
    " lease_key TEXT PRIMARY KEY, owner_id TEXT NOT NULL, fence_token INTEGER NOT NULL,"
    " expires_ms INTEGER NOT NULL);"
    "CREATE TABLE IF NOT EXISTS blobs ("
    " sha256 TEXT PRIMARY KEY, raw_size INTEGER NOT NULL, stored_size INTEGER NOT NULL,"
    " codec INTEGER NOT NULL, media_type TEXT NOT NULL, ref_count INTEGER NOT NULL DEFAULT 1,"
    " created_ms INTEGER NOT NULL);"
    "CREATE TABLE IF NOT EXISTS devices ("
    " device_id TEXT PRIMARY KEY, name TEXT NOT NULL, suite_id INTEGER NOT NULL DEFAULT 1,"
    " root_slh_pub BLOB NULL, root_cert_blob BLOB NULL, ed25519_pub BLOB NOT NULL,"
    " mldsa_pub BLOB NOT NULL, psk_keychain_ref TEXT NOT NULL,"
    " role TEXT NOT NULL CHECK(role IN ('view','approve','operate','owner','viewer')),"
    " revoked INTEGER NOT NULL DEFAULT 0,"
    " last_seen_ms INTEGER NOT NULL);"
    "PRAGMA user_version = 2;";

static const char *const SEARCH_SCHEMA =
    "CREATE VIRTUAL TABLE IF NOT EXISTS fts_messages USING fts5("
    " session_id UNINDEXED, seq UNINDEXED, kind UNINDEXED, body,"
    " tokenize='unicode61 remove_diacritics 2');"
    "CREATE TABLE IF NOT EXISTS fts_progress (session_id TEXT PRIMARY KEY,"
    " indexed_seq INTEGER NOT NULL) WITHOUT ROWID;"
    "CREATE TABLE IF NOT EXISTS fts_meta (key TEXT PRIMARY KEY, value INTEGER NOT NULL) WITHOUT ROWID;";

/* ------------------------------------------------------------------------------------ */
/* Statement tables                                                                     */

enum {
    W_BEGIN, W_COMMIT, W_ROLLBACK, W_SAVEPOINT, W_RELEASE, W_ROLLBACK_TO,
    W_SESSION_UPSERT, W_SESSION_GET, W_SESSION_PHASE, W_SESSION_TITLE, W_SESSION_MODEL,
    W_SESSION_SNAPSHOT, W_SESSION_BUMP, W_BUMP_HEAD, W_INS_EVENT,
    W_CMD_GET, W_CMD_INS,
    W_EFF_GET, W_EFF_INS, W_EFF_EXEC, W_EFF_SETTLE,
    W_UNDO_NEXT, W_UNDO_PRUNE, W_UNDO_INS, W_UNDO_GET, W_UNDO_ORDER, W_UNDO_MARK,
    W_BLOB_PUT, W_BLOB_UNREF, W_BLOB_DEL, W_BLOB_EXISTS,
    W_PLAN_UPSERT, W_PLAN_DEL, W_ATTENTION_UPSERT,
    W_LEASE_GET, W_LEASE_PUT,
    W_DEV_REVOKED, W_DEV_UPSERT, W_DEV_REVOKE,
    W_COUNT
};

static const char *const WRITER_SQL[W_COUNT] = {
    [W_BEGIN] = "BEGIN IMMEDIATE",
    [W_COMMIT] = "COMMIT",
    [W_ROLLBACK] = "ROLLBACK",
    [W_SAVEPOINT] = "SAVEPOINT op",
    [W_RELEASE] = "RELEASE op",
    [W_ROLLBACK_TO] = "ROLLBACK TO op",
    [W_SESSION_UPSERT] =
        "INSERT INTO sessions(session_id,parent_session_id,team_path,cwd,provider,model,phase,"
        "catalog_seq,created_ms,updated_ms) VALUES(?1,?2,?3,?4,?5,?6,'idle',?7,?8,?8) "
        "ON CONFLICT(session_id) DO UPDATE SET parent_session_id=excluded.parent_session_id,"
        "team_path=excluded.team_path,cwd=excluded.cwd,provider=excluded.provider,"
        "model=excluded.model,catalog_seq=excluded.catalog_seq,updated_ms=excluded.updated_ms",
    [W_SESSION_GET] = "SELECT title_frozen FROM sessions WHERE session_id=?1",
    [W_SESSION_PHASE] = "UPDATE sessions SET phase=?2,catalog_seq=?3,updated_ms=?4 WHERE session_id=?1",
    [W_SESSION_TITLE] =
        "UPDATE sessions SET title=?2,title_frozen=CASE WHEN ?3 THEN 1 ELSE title_frozen END,"
        "catalog_seq=?4,updated_ms=?5 WHERE session_id=?1 AND (?3 OR title_frozen=0)",
    [W_SESSION_MODEL] =
        "UPDATE sessions SET provider=?2,model=?3,catalog_seq=?4,updated_ms=?5 WHERE session_id=?1",
    [W_SESSION_SNAPSHOT] =
        "UPDATE sessions SET snapshot_seq=?2,snapshot_blob=?3,catalog_seq=?4,updated_ms=?5 "
        "WHERE session_id=?1 AND ?2>=snapshot_seq AND ?2<=head_seq",
    [W_SESSION_BUMP] = "UPDATE sessions SET catalog_seq=?2,updated_ms=?3 WHERE session_id=?1",
    [W_BUMP_HEAD] =
        "UPDATE sessions SET head_seq=head_seq+1,catalog_seq=?2,updated_ms=?3 "
        "WHERE session_id=?1 RETURNING head_seq",
    [W_INS_EVENT] =
        "INSERT INTO events(session_id,seq,kind,turn_id,created_ms,payload) VALUES(?1,?2,?3,?4,?5,?6)",
    [W_CMD_GET] =
        "SELECT session_id,committed_seq,status,reply_blob FROM commands WHERE idempotency_key=?1",
    [W_CMD_INS] =
        "INSERT INTO commands(idempotency_key,session_id,committed_seq,status,reply_blob,created_ms) "
        "VALUES(?1,?2,?3,?4,?5,?6)",
    [W_EFF_GET] =
        "SELECT session_id,state,intent_seq,outcome_seq,turn_id FROM effects WHERE effect_id=?1",
    [W_EFF_INS] =
        "INSERT INTO effects(effect_id,session_id,turn_id,tool_name,replay_class,state,intent_seq,"
        "pre_snapshot_blob,created_ms,updated_ms) VALUES(?1,?2,?3,?4,?5,'intent',?6,?7,?8,?8)",
    [W_EFF_EXEC] =
        "UPDATE effects SET state='executing',child_pid=?2,child_start_ticks=?3,child_boot_id=?4,"
        "updated_ms=?5 WHERE effect_id=?1",
    [W_EFF_SETTLE] =
        "UPDATE effects SET state=?2,outcome_seq=?3,post_snapshot_blob=COALESCE(?4,post_snapshot_blob),"
        "updated_ms=?5 WHERE effect_id=?1",
    [W_UNDO_NEXT] =
        "SELECT COALESCE(MAX(checkpoint_id),0)+1 FROM undo_checkpoints WHERE session_id=?1",
    [W_UNDO_PRUNE] = "DELETE FROM undo_checkpoints WHERE session_id=?1 AND active=0",
    [W_UNDO_INS] =
        "INSERT INTO undo_checkpoints(session_id,checkpoint_id,turn_id,journal_seq,manifest_blob,active) "
        "VALUES(?1,?2,?3,?4,?5,1)",
    [W_UNDO_GET] =
        "SELECT active,journal_seq,turn_id FROM undo_checkpoints WHERE session_id=?1 AND checkpoint_id=?2",
    [W_UNDO_ORDER] =
        "SELECT COUNT(*) FROM undo_checkpoints WHERE session_id=?1 AND "
        "((?3=0 AND active=1 AND checkpoint_id>?2) OR (?3=1 AND active=0 AND checkpoint_id<?2))",
    [W_UNDO_MARK] = "UPDATE undo_checkpoints SET active=?3 WHERE session_id=?1 AND checkpoint_id=?2",
    [W_BLOB_PUT] =
        "INSERT INTO blobs(sha256,raw_size,stored_size,codec,media_type,ref_count,created_ms) "
        "VALUES(?1,?2,?3,?4,?5,1,?6) ON CONFLICT(sha256) DO UPDATE SET ref_count=ref_count+1 "
        "RETURNING ref_count",
    [W_BLOB_UNREF] =
        "UPDATE blobs SET ref_count=ref_count-1 WHERE sha256=?1 AND ref_count>0 RETURNING ref_count",
    [W_BLOB_DEL] = "DELETE FROM blobs WHERE sha256=?1",
    [W_BLOB_EXISTS] = "SELECT 1 FROM blobs WHERE sha256=?1",
    [W_PLAN_UPSERT] =
        "INSERT INTO plan_items(session_id,item_id,position,content,status,updated_ms) "
        "VALUES(?1,?2,?3,?4,?5,?6) ON CONFLICT(session_id,item_id) DO UPDATE SET "
        "position=excluded.position,content=excluded.content,status=excluded.status,"
        "updated_ms=excluded.updated_ms",
    [W_PLAN_DEL] = "DELETE FROM plan_items WHERE session_id=?1 AND item_id=?2",
    [W_ATTENTION_UPSERT] =
        "INSERT INTO session_attention(session_id,unread_count,last_response_ms,last_read_ms,"
        "needs_attention,attention_reason,attention_set_ms,updated_ms) "
        "VALUES(?1,?2,?3,?4,?5,?6,?7,?8) ON CONFLICT(session_id) DO UPDATE SET "
        "unread_count=excluded.unread_count,last_response_ms=excluded.last_response_ms,"
        "last_read_ms=excluded.last_read_ms,needs_attention=excluded.needs_attention,"
        "attention_reason=excluded.attention_reason,attention_set_ms=excluded.attention_set_ms,"
        "updated_ms=excluded.updated_ms",
    [W_LEASE_GET] = "SELECT owner_id,fence_token,expires_ms FROM leases WHERE lease_key=?1",
    [W_LEASE_PUT] =
        "INSERT INTO leases(lease_key,owner_id,fence_token,expires_ms) VALUES(?1,?2,?3,?4) "
        "ON CONFLICT(lease_key) DO UPDATE SET owner_id=excluded.owner_id,"
        "fence_token=excluded.fence_token,expires_ms=excluded.expires_ms",
    [W_DEV_REVOKED] = "SELECT revoked FROM devices WHERE device_id=?1",
    [W_DEV_UPSERT] =
        "INSERT INTO devices(device_id,name,suite_id,root_slh_pub,root_cert_blob,ed25519_pub,"
        "mldsa_pub,psk_keychain_ref,role,revoked,last_seen_ms) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,0,?10) "
        "ON CONFLICT(device_id) DO UPDATE SET name=excluded.name,suite_id=excluded.suite_id,"
        "root_slh_pub=excluded.root_slh_pub,root_cert_blob=excluded.root_cert_blob,"
        "ed25519_pub=excluded.ed25519_pub,mldsa_pub=excluded.mldsa_pub,"
        "psk_keychain_ref=excluded.psk_keychain_ref,role=excluded.role,"
        "last_seen_ms=excluded.last_seen_ms",
    [W_DEV_REVOKE] = "UPDATE devices SET revoked=1 WHERE device_id=?1",
};

#define SESSION_COLS                                                                    \
    "session_id,parent_session_id,team_path,cwd,provider,model,phase,head_seq,catalog_seq," \
    "snapshot_seq,title,title_frozen,created_ms,updated_ms"
#define SESSION_FMT "SSSSSSSQQQSbqq"
#define EFFECT_COLS                                                                      \
    "effect_id,session_id,turn_id,tool_name,replay_class,state,intent_seq,child_pid,"   \
    "child_start_ticks,child_boot_id,borg_proc_alive(child_pid,child_start_ticks,child_boot_id)," \
    "pre_snapshot_blob,created_ms,updated_ms"
#define EFFECT_FMT "SSSSSSQiQSbBqq"
#define DEVICE_COLS                                                                      \
    "device_id,name,suite_id,root_slh_pub,root_cert_blob,ed25519_pub,mldsa_pub,"        \
    "psk_keychain_ref,role,revoked,last_seen_ms"
#define DEVICE_FMT "SSiBBBBSSbq"

enum {
    R_EVENTS, R_EVENT_KINDS, R_EVENT_KINDS_META, R_SESSION, R_SESSIONS, R_SNAPSHOT, R_INFLIGHT_ALL, R_INFLIGHT_SESSION,
    R_UNDO_LIST, R_PLAN_LIST, R_ATTENTION_GET, R_ATTENTION_LIST, R_DEVICE, R_DEVICES, R_BLOB_INFO, R_MAX_CATALOG,
    R_FTS_CHANGED, R_FTS_EVENTS, R_COUNT
};

static const char *const READER_SQL[R_COUNT] = {
    [R_EVENTS] = "SELECT seq,kind,created_ms,turn_id,payload FROM events "
                 "WHERE session_id=?1 AND seq>?2 ORDER BY seq LIMIT ?3",
    [R_EVENT_KINDS] = "SELECT seq,kind,created_ms,turn_id,payload FROM events "
                      "WHERE session_id=?1 AND seq>?2 AND kind IN (?3,?4) ORDER BY seq LIMIT ?5",
    [R_EVENT_KINDS_META] = "SELECT seq,kind,created_ms,turn_id,payload FROM events "
                           "INDEXED BY idx_events_kind_meta "
                           "WHERE session_id=?1 AND seq>?2 AND kind>=41 AND kind IN (?3,?4) ORDER BY seq LIMIT ?5",
    [R_SESSION] = "SELECT " SESSION_COLS " FROM sessions WHERE session_id=?1",
    [R_SESSIONS] = "SELECT " SESSION_COLS " FROM sessions WHERE catalog_seq>?1 "
                   "ORDER BY catalog_seq LIMIT ?2",
    [R_SNAPSHOT] = "SELECT snapshot_seq,snapshot_blob FROM sessions WHERE session_id=?1",
    [R_INFLIGHT_ALL] = "SELECT " EFFECT_COLS " FROM effects INDEXED BY idx_effects_inflight "
                       "WHERE state IN ('intent','executing') ORDER BY session_id,intent_seq",
    [R_INFLIGHT_SESSION] = "SELECT " EFFECT_COLS " FROM effects INDEXED BY idx_effects_inflight "
                           "WHERE session_id=?1 AND state IN ('intent','executing') ORDER BY intent_seq",
    [R_UNDO_LIST] = "SELECT checkpoint_id,turn_id,journal_seq,active,manifest_blob "
                    "FROM undo_checkpoints WHERE session_id=?1 ORDER BY checkpoint_id",
    [R_PLAN_LIST] = "SELECT item_id,position,content,status,updated_ms FROM plan_items "
                    "WHERE session_id=?1 ORDER BY position,item_id",
    [R_ATTENTION_GET] = "SELECT session_id,unread_count,last_response_ms,last_read_ms,"
                        "needs_attention,attention_reason,attention_set_ms,updated_ms "
                        "FROM session_attention WHERE session_id=?1",
    [R_ATTENTION_LIST] = "SELECT session_id,unread_count,last_response_ms,last_read_ms,"
                         "needs_attention,attention_reason,attention_set_ms,updated_ms "
                         "FROM session_attention ORDER BY session_id",
    [R_DEVICE] = "SELECT " DEVICE_COLS " FROM devices WHERE device_id=?1",
    [R_DEVICES] = "SELECT " DEVICE_COLS " FROM devices WHERE (?1 OR revoked=0) ORDER BY device_id",
    [R_BLOB_INFO] = "SELECT raw_size,stored_size,codec,ref_count FROM blobs WHERE sha256=?1",
    [R_MAX_CATALOG] = "SELECT COALESCE(MAX(catalog_seq),0) FROM sessions",
    [R_FTS_CHANGED] = "SELECT session_id,head_seq,catalog_seq FROM sessions WHERE catalog_seq>?1 "
                      "ORDER BY catalog_seq LIMIT ?2",
    [R_FTS_EVENTS] = "SELECT seq,kind,payload FROM events WHERE session_id=?1 AND seq>?2 AND seq<=?3 "
                     "AND kind BETWEEN 1 AND 15 ORDER BY seq LIMIT ?4",
};

enum { S_SEARCH, S_COUNT };
static const char *const SEARCH_SQL[S_COUNT] = {
    [S_SEARCH] = "SELECT session_id,seq,kind,bm25(fts_messages),"
                 "snippet(fts_messages,3,'[',']','...',16) FROM fts_messages "
                 "WHERE fts_messages MATCH ?1 AND (?2 IS NULL OR session_id=?2) "
                 "ORDER BY bm25(fts_messages) LIMIT ?3",
};

enum { F_PROGRESS_GET, F_PROGRESS_PUT, F_INSERT, F_CURSOR_PUT, F_BEGIN, F_COMMIT, F_ROLLBACK, F_COUNT };
static const char *const FTS_SQL[F_COUNT] = {
    [F_PROGRESS_GET] = "SELECT indexed_seq FROM fts_progress WHERE session_id=?1",
    [F_PROGRESS_PUT] = "INSERT INTO fts_progress(session_id,indexed_seq) VALUES(?1,?2) "
                       "ON CONFLICT(session_id) DO UPDATE SET indexed_seq=excluded.indexed_seq",
    [F_INSERT] = "INSERT INTO fts_messages(session_id,seq,kind,body) VALUES(?1,?2,?3,?4)",
    [F_CURSOR_PUT] = "INSERT INTO fts_meta(key,value) VALUES('catalog_cursor',?1) "
                     "ON CONFLICT(key) DO UPDATE SET value=excluded.value",
    [F_BEGIN] = "BEGIN IMMEDIATE",
    [F_COMMIT] = "COMMIT",
    [F_ROLLBACK] = "ROLLBACK",
};

/* ------------------------------------------------------------------------------------ */
/* Core types                                                                           */

typedef int32_t (*OpFn)(BorgStore *st, void *arg);
typedef void (*PostFn)(BorgStore *st, void *arg);

typedef struct Req {
    OpFn fn;
    PostFn post;
    void *arg;
    int barrier;
    bool no_savepoint;
    int32_t err;
    bool done;
    pthread_mutex_t mu;
    pthread_cond_t cv;
} Req;

typedef struct {
    sqlite3 *db;
    sqlite3_stmt **stmts;
} PoolConn;

/* Reader pool: lock-free slot claim via an atomic free-bitmask; threads only block on the
 * mutex/condvar when every slot is busy. */
typedef struct {
    int n;
    PoolConn *conns;
    const char *const *sql;
    int nsql;
    _Atomic uint64_t free_mask;
    atomic_int waiters;
    pthread_mutex_t mu;
    pthread_cond_t cv;
    bool sync_init;
} Pool;

typedef struct MemBlob {
    char sha[65];
    uint8_t *data;
    size_t len;
    struct MemBlob *next;
} MemBlob;

static _Atomic uint64_t g_mem_store_seq = 0;

struct BorgStore {
    char *db_path;
    char *search_path;
    char *blob_dir;
    atomic_bool memory_only;
    bool started_memory_only;
    atomic_bool mem_blobs_active;
    atomic_bool degraded;
    atomic_bool degraded_disk_full;
    pthread_mutex_t err_mu;
    bool err_mu_init;
    char degraded_reason[512];
    pthread_mutex_t mem_blob_mu;
    bool mem_blob_init;
    MemBlob *mem_blobs;

    sqlite3 *wdb;
    sqlite3_stmt *wstmt[W_COUNT];
    int64_t catalog_seq; /* writer-thread only */
    bool fts_enabled;      /* writer-thread only */

    sqlite3 *ckpt_db;
    sqlite3 *fts_db;
    sqlite3_stmt *fstmt[F_COUNT];

    Pool jpool;
    Pool spool;

    pthread_mutex_t q_mu;
    pthread_cond_t q_not_empty;
    pthread_cond_t q_not_full;
    Req *queue[QUEUE_CAP];
    size_t q_head, q_tail, q_count;
    bool closing;
    bool sync_init;

    pthread_mutex_t bg_mu;
    pthread_cond_t ckpt_cv;
    pthread_cond_t fts_cv;
    pthread_cond_t fts_done_cv;
    atomic_bool bg_stop;
    bool fts_kick;
    uint64_t fts_cursor; /* guarded by bg_mu */
    bool bg_init;

    pthread_t writer_tid, ckpt_tid, fts_tid;
    bool writer_started, ckpt_started, fts_started;

    int64_t page_size;
    _Atomic uint64_t wal_frames;
    _Atomic uint64_t commits;

    _Atomic uint64_t st_batches, st_ops, st_barrier_batches, st_max_batch, st_busy,
        st_checkpoints, st_fts_rows, st_fts_errors;
};

/* ------------------------------------------------------------------------------------ */
/* SQLite helpers                                                                       */

static int32_t map_rc(BorgStore *st, int rc) {
    switch (rc & 0xff) {
    case SQLITE_OK:
    case SQLITE_ROW:
    case SQLITE_DONE:
        return BORG_OK;
    case SQLITE_BUSY:
    case SQLITE_LOCKED:
        if (st) atomic_fetch_add(&st->st_busy, 1);
        return BORG_ERR_BUSY;
    case SQLITE_NOMEM:
        return BORG_ERR_NOMEM;
    case SQLITE_CONSTRAINT:
        return BORG_ERR_CONSTRAINT;
    case SQLITE_CORRUPT:
    case SQLITE_NOTADB:
        return BORG_ERR_CORRUPT;
    case SQLITE_FULL:
        return BORG_ERR_DISK_FULL;
    case SQLITE_IOERR:
    case SQLITE_CANTOPEN:
    case SQLITE_READONLY:
    case SQLITE_PERM:
        return BORG_ERR_IO;
    case SQLITE_TOOBIG:
    case SQLITE_RANGE:
    case SQLITE_MISMATCH:
        return BORG_ERR_INVALID;
    default:
        return BORG_ERR_SQLITE;
    }
}

static void bind_text(sqlite3_stmt *s, int i, const char *v) {
    if (v) sqlite3_bind_text(s, i, v, -1, SQLITE_STATIC);
    else sqlite3_bind_null(s, i);
}

/* Nullable blob: NULL pointer binds SQL NULL. */
static void bind_blob_null(sqlite3_stmt *s, int i, const void *p, size_t n) {
    if (p) sqlite3_bind_blob64(s, i, p, n, SQLITE_STATIC);
    else sqlite3_bind_null(s, i);
}

/* NOT NULL blob: NULL pointer binds an empty blob. */
static void bind_blob(sqlite3_stmt *s, int i, const void *p, size_t n) {
    sqlite3_bind_blob64(s, i, p ? p : "", p ? n : 0, SQLITE_STATIC);
}

static void bind_i64(sqlite3_stmt *s, int i, int64_t v) { sqlite3_bind_int64(s, i, v); }

static sqlite3_stmt *ws(BorgStore *st, int i) {
    sqlite3_stmt *s = st->wstmt[i];
    sqlite3_reset(s);
    sqlite3_clear_bindings(s);
    return s;
}

/* Steps a write statement to completion and resets it. */
static int32_t run(BorgStore *st, sqlite3_stmt *s) {
    int rc = sqlite3_step(s);
    while (rc == SQLITE_ROW) rc = sqlite3_step(s);
    sqlite3_reset(s);
    return rc == SQLITE_DONE ? BORG_OK : map_rc(st, rc);
}

/* Steps a single-row query; returns BORG_OK with the row current, BORG_ERR_NOT_FOUND, or an
 * error (statement reset on non-OK). Caller resets after reading columns. */
static int32_t row(BorgStore *st, sqlite3_stmt *s) {
    int rc = sqlite3_step(s);
    if (rc == SQLITE_ROW) return BORG_OK;
    sqlite3_reset(s);
    return rc == SQLITE_DONE ? BORG_ERR_NOT_FOUND : map_rc(st, rc);
}

static void record_degraded(BorgStore *st, bool is_disk_full, const char *reason) {
    bool had_df = atomic_load(&st->degraded_disk_full);
    atomic_store(&st->degraded, true);
    if (is_disk_full) atomic_store(&st->degraded_disk_full, true);
    if (reason && *reason && st->err_mu_init) {
        pthread_mutex_lock(&st->err_mu);
        if (st->degraded_reason[0] == '\0' || (is_disk_full && !had_df)) {
            snprintf(st->degraded_reason, sizeof st->degraded_reason, "%s", reason);
        }
        pthread_mutex_unlock(&st->err_mu);
    }
}

static void record_sqlite_last_error(const char *op, const char *path, sqlite3 *db, int rc) {
    int ext = db ? sqlite3_extended_errcode(db) : rc;
    int sys = db ? sqlite3_system_errno(db) : 0;
    const char *msg = db ? sqlite3_errmsg(db) : sqlite3_errstr(rc);
    if (path && *path) {
        if (sys > 0) {
            set_last_error("%s(%s): %s (sqlite %d/%d, errno %d: %s)", op, path, msg ? msg : "error",
                           rc, ext, sys, strerror(sys));
        } else {
            set_last_error("%s(%s): %s (sqlite %d/%d)", op, path, msg ? msg : "error", rc, ext);
        }
    } else if (sys > 0) {
        set_last_error("%s: %s (sqlite %d/%d, errno %d: %s)", op, msg ? msg : "error", rc, ext, sys,
                       strerror(sys));
    } else {
        set_last_error("%s: %s (sqlite %d/%d)", op, msg ? msg : "error", rc, ext);
    }
}

static int32_t exec_sql(BorgStore *st, sqlite3 *db, const char *sql) {
    int rc = sqlite3_exec(db, sql, NULL, NULL, NULL);
    if (rc == SQLITE_OK) return BORG_OK;
    int sys = db ? sqlite3_system_errno(db) : 0;
    record_sqlite_last_error("sqlite3_exec", NULL, db, rc);
    if (errno_is_disk_full(sys)) return BORG_ERR_DISK_FULL;
    return map_rc(st, rc);
}

static int32_t init_journal_schema(BorgStore *st) {
    sqlite3 *db = st->wdb;
    int32_t e = exec_sql(st, db, "BEGIN IMMEDIATE");
    if (e != BORG_OK) return e;

    sqlite3_stmt *q = NULL;
    const char *sql = "SELECT user_version, EXISTS(SELECT 1 FROM sqlite_master WHERE name='devices') "
                      "FROM pragma_user_version()";
    int rc = sqlite3_prepare_v2(db, sql, -1, &q, NULL);
    if (rc == SQLITE_OK) rc = sqlite3_step(q);
    int version = rc == SQLITE_ROW ? sqlite3_column_int(q, 0) : -1;
    bool migrate = rc == SQLITE_ROW && version < 2 && sqlite3_column_int(q, 1);
    if (rc != SQLITE_ROW) {
        record_sqlite_last_error("read journal version", st->db_path, db, rc);
        e = rc == SQLITE_DONE ? BORG_ERR_SQLITE : map_rc(st, rc);
    } else if (version < 0 || version > 2) {
        set_last_error("unsupported journal version %d", version);
        e = BORG_ERR_SQLITE;
    }
    sqlite3_finalize(q);

    /* SQLite cannot alter a CHECK in place. Older binaries reset user_version to 1
     * on open, so the copy must also preserve every role already written by v2. */
    if (e == BORG_OK && migrate)
        e = exec_sql(st, db, "ALTER TABLE devices RENAME TO devices_v1");
    if (e == BORG_OK) e = exec_sql(st, db, JOURNAL_SCHEMA);
    if (e == BORG_OK && migrate)
        e = exec_sql(st, db, "INSERT INTO devices(" DEVICE_COLS ") SELECT " DEVICE_COLS
                             " FROM devices_v1; DROP TABLE devices_v1;");
    if (e == BORG_OK) e = exec_sql(st, db, "COMMIT");
    if (e != BORG_OK) (void)sqlite3_exec(db, "ROLLBACK", NULL, NULL, NULL);
    return e;
}

static int32_t apply_common_pragmas(BorgStore *st, sqlite3 *db) {
    const char *sql = atomic_load(&st->memory_only)
                          ? "PRAGMA busy_timeout=5000;PRAGMA temp_store=MEMORY;PRAGMA cache_size=-16384;"
#if defined(__LP64__) || defined(_WIN64)
                          : "PRAGMA busy_timeout=5000;PRAGMA temp_store=MEMORY;"
                            "PRAGMA mmap_size=1073741824;PRAGMA cache_size=-65536;";
#else
                          : "PRAGMA busy_timeout=5000;PRAGMA temp_store=MEMORY;"
                            "PRAGMA mmap_size=268435456;PRAGMA cache_size=-65536;";
#endif
    return exec_sql(st, db, sql);
}

static int32_t open_db(BorgStore *st, const char *path, int flags, sqlite3 **out) {
    int open_flags = flags | SQLITE_OPEN_NOMUTEX | (atomic_load(&st->memory_only) ? SQLITE_OPEN_URI : 0);
    int rc = sqlite3_open_v2(path, out, open_flags, NULL);
    if (rc != SQLITE_OK) {
        int sys = *out ? sqlite3_system_errno(*out) : errno;
        record_sqlite_last_error("sqlite3_open", path, *out, rc);
        if (errno_is_disk_full(sys)) return BORG_ERR_DISK_FULL;
        return map_rc(st, rc);
    }
    sqlite3_extended_result_codes(*out, 0);
    return apply_common_pragmas(st, *out);
}

static void copy_col_text(sqlite3_stmt *s, int col, char *dst, size_t cap) {
    const unsigned char *t = sqlite3_column_text(s, col);
    snprintf(dst, cap, "%s", t ? (const char *)t : "");
}

/* ------------------------------------------------------------------------------------ */
/* Record encoder                                                                       */

typedef struct {
    uint8_t *buf;
    size_t cap;
    size_t len;
} Enc;

static void enc_bytes(Enc *e, const void *p, size_t n) {
    if (n && e->len + n <= e->cap) memcpy(e->buf + e->len, p, n);
    e->len += n;
}

static void enc_u32(Enc *e, uint32_t v) {
    uint8_t b[4] = {(uint8_t)v, (uint8_t)(v >> 8), (uint8_t)(v >> 16), (uint8_t)(v >> 24)};
    enc_bytes(e, b, 4);
}

static void enc_u64(Enc *e, uint64_t v) {
    uint8_t b[8];
    put_le64(b, v);
    enc_bytes(e, b, 8);
}

/* Size (excluding the u32 prefix) of the current row encoded per fmt:
 * S text, B blob (nullable, u32 len + bytes), Q u64, q i64, I u32, i i32, b u8, d f64. */
static size_t row_size(sqlite3_stmt *s, const char *fmt) {
    size_t n = 0;
    for (int c = 0; fmt[c]; c++) {
        switch (fmt[c]) {
        case 'S':
        case 'B':
            n += 4;
            if (sqlite3_column_type(s, c) != SQLITE_NULL) {
                if (fmt[c] == 'S') (void)sqlite3_column_text(s, c);
                else (void)sqlite3_column_blob(s, c);
                n += (size_t)sqlite3_column_bytes(s, c);
            }
            break;
        case 'Q': case 'q': case 'd': n += 8; break;
        case 'I': case 'i': n += 4; break;
        case 'b': n += 1; break;
        default: break;
        }
    }
    return n;
}

static void row_encode(Enc *e, sqlite3_stmt *s, const char *fmt, size_t sz) {
    enc_u32(e, (uint32_t)sz);
    for (int c = 0; fmt[c]; c++) {
        switch (fmt[c]) {
        case 'S':
        case 'B':
            if (sqlite3_column_type(s, c) == SQLITE_NULL) {
                enc_u32(e, NUL32);
            } else {
                const void *p = fmt[c] == 'S' ? (const void *)sqlite3_column_text(s, c)
                                              : sqlite3_column_blob(s, c);
                uint32_t n = (uint32_t)sqlite3_column_bytes(s, c);
                enc_u32(e, n);
                enc_bytes(e, p, n);
            }
            break;
        case 'Q': case 'q': enc_u64(e, (uint64_t)sqlite3_column_int64(s, c)); break;
        case 'I': case 'i': enc_u32(e, (uint32_t)sqlite3_column_int64(s, c)); break;
        case 'b': {
            uint8_t v = (uint8_t)sqlite3_column_int(s, c);
            enc_bytes(e, &v, 1);
            break;
        }
        case 'd': {
            double d = sqlite3_column_double(s, c);
            uint64_t bits;
            memcpy(&bits, &d, 8);
            enc_u64(e, bits);
            break;
        }
        default: break;
        }
    }
}

/* Encodes all rows of a bound statement. Paged mode stops at max_rows / budget and reports
 * BORG_OK_MORE; unpaged mode reports BORG_ERR_BUFFER_TOO_SMALL with the full size. */
static int32_t encode_rows(BorgStore *st, sqlite3_stmt *s, const char *fmt, bool paged,
                           uint32_t max_rows, uint32_t max_bytes, uint8_t *out, size_t cap,
                           size_t *out_len, uint32_t *out_count) {
    Enc e = {out, out ? cap : 0, 0};
    size_t budget = e.cap;
    if (paged && max_bytes && max_bytes < budget) budget = max_bytes;
    uint32_t count = 0;
    bool more = false, overflow = false;
    int32_t err = BORG_OK;
    for (;;) {
        int rc = sqlite3_step(s);
        if (rc == SQLITE_DONE) break;
        if (rc != SQLITE_ROW) {
            err = (rc & 0xff) == SQLITE_ERROR ? BORG_ERR_INVALID : map_rc(st, rc);
            break;
        }
        size_t sz = row_size(s, fmt);
        size_t rec = 4 + sz;
        if (paged) {
            if (max_rows && count >= max_rows) { more = true; break; }
            if (count == 0 && rec > e.cap) {
                *out_len = rec;
                sqlite3_reset(s);
                return BORG_ERR_BUFFER_TOO_SMALL;
            }
            if (count > 0 && e.len + rec > budget) { more = true; break; }
        } else if (e.len + rec > e.cap) {
            overflow = true;
        }
        if (overflow) {
            e.len += rec;
        } else {
            row_encode(&e, s, fmt, sz);
        }
        count++;
    }
    sqlite3_reset(s);
    if (err != BORG_OK) return err;
    *out_len = e.len;
    if (out_count) *out_count = count;
    if (overflow) return BORG_ERR_BUFFER_TOO_SMALL;
    return more ? BORG_OK_MORE : BORG_OK;
}

/* ------------------------------------------------------------------------------------ */
/* Reader pool                                                                          */

static int32_t pool_acquire(Pool *p) {
    for (;;) {
        uint64_t m = atomic_load(&p->free_mask);
        while (m) {
            int i = __builtin_ctzll(m);
            if (atomic_compare_exchange_weak(&p->free_mask, &m, m & ~(1ull << i))) return i;
        }
        pthread_mutex_lock(&p->mu);
        atomic_fetch_add(&p->waiters, 1);
        while (atomic_load(&p->free_mask) == 0) pthread_cond_wait(&p->cv, &p->mu);
        atomic_fetch_sub(&p->waiters, 1);
        pthread_mutex_unlock(&p->mu);
    }
}

static void pool_release(Pool *p, int i) {
    atomic_fetch_or(&p->free_mask, 1ull << i);
    if (atomic_load(&p->waiters) > 0) {
        pthread_mutex_lock(&p->mu);
        pthread_cond_broadcast(&p->cv);
        pthread_mutex_unlock(&p->mu);
    }
}

static int32_t pool_stmt(BorgStore *st, Pool *p, int slot, int idx, sqlite3_stmt **out) {
    PoolConn *c = &p->conns[slot];
    if (!c->stmts[idx]) {
        int rc = sqlite3_prepare_v3(c->db, p->sql[idx], -1, SQLITE_PREPARE_PERSISTENT,
                                    &c->stmts[idx], NULL);
        if (rc != SQLITE_OK) return map_rc(st, rc);
    }
    *out = c->stmts[idx];
    return BORG_OK;
}

/* Binds varargs per bfmt: 't' const char* (NULL -> NULL), 'i' int64_t. */
static void bind_va(sqlite3_stmt *s, const char *bfmt, va_list ap) {
    for (int i = 0; bfmt[i]; i++) {
        if (bfmt[i] == 't') bind_text(s, i + 1, va_arg(ap, const char *));
        else bind_i64(s, i + 1, va_arg(ap, int64_t));
    }
}

static int32_t pool_query(BorgStore *st, Pool *p, int idx, const char *fmt, bool paged,
                          uint32_t max_rows, uint32_t max_bytes, uint8_t *out, size_t cap,
                          size_t *out_len, uint32_t *out_count, const char *bfmt, ...) {
    int slot = pool_acquire(p);
    sqlite3_stmt *s;
    int32_t e = pool_stmt(st, p, slot, idx, &s);
    if (e == BORG_OK) {
        va_list ap;
        va_start(ap, bfmt);
        bind_va(s, bfmt, ap);
        va_end(ap);
        e = encode_rows(st, s, fmt, paged, max_rows, max_bytes, out, cap, out_len, out_count);
        sqlite3_clear_bindings(s);
    }
    pool_release(p, slot);
    return e;
}

static void pool_destroy(Pool *p) {
    if (p->conns) {
        for (int i = 0; i < p->n; i++) {
            if (p->conns[i].stmts) {
                for (int j = 0; j < p->nsql; j++) sqlite3_finalize(p->conns[i].stmts[j]);
                free(p->conns[i].stmts);
            }
            sqlite3_close(p->conns[i].db);
        }
        free(p->conns);
        p->conns = NULL;
    }
    if (p->sync_init) {
        pthread_mutex_destroy(&p->mu);
        pthread_cond_destroy(&p->cv);
        p->sync_init = false;
    }
}

static void sql_proc_alive(sqlite3_context *ctx, int argc, sqlite3_value **argv) {
    (void)argc;
    int alive = 0;
    if (sqlite3_value_type(argv[0]) != SQLITE_NULL) {
        int64_t pid = sqlite3_value_int64(argv[0]);
        uint64_t ticks;
        char boot[37];
        const unsigned char *want_boot = sqlite3_value_text(argv[2]);
        if (pid > 0 && pid <= INT32_MAX &&
            borg_store_process_identity((int32_t)pid, &ticks, boot) == BORG_OK)
            alive = ticks == (uint64_t)sqlite3_value_int64(argv[1]) && want_boot &&
                    strcmp((const char *)want_boot, boot) == 0;
    }
    sqlite3_result_int(ctx, alive);
}

static int32_t pool_open(BorgStore *st, Pool *p, const char *path, int n, const char *const *sql,
                         int nsql, bool journal) {
    p->n = n;
    p->sql = sql;
    p->nsql = nsql;
    if (pthread_mutex_init(&p->mu, NULL) != 0) return BORG_ERR_NOMEM;
    if (pthread_cond_init(&p->cv, NULL) != 0) {
        pthread_mutex_destroy(&p->mu);
        return BORG_ERR_NOMEM;
    }
    p->sync_init = true;
    p->conns = calloc((size_t)n, sizeof(PoolConn));
    if (!p->conns) return BORG_ERR_NOMEM;
    for (int i = 0; i < n; i++) {
        p->conns[i].stmts = calloc((size_t)nsql, sizeof(sqlite3_stmt *));
        if (!p->conns[i].stmts) return BORG_ERR_NOMEM;
        int rflags = atomic_load(&st->memory_only) ? SQLITE_OPEN_READWRITE : SQLITE_OPEN_READONLY;
        int32_t e = open_db(st, path, rflags, &p->conns[i].db);
        if (e == BORG_OK && atomic_load(&st->memory_only))
            e = exec_sql(st, p->conns[i].db, "PRAGMA read_uncommitted=ON;PRAGMA query_only=ON;");
        else if (e == BORG_OK)
            e = exec_sql(st, p->conns[i].db, "PRAGMA query_only=ON;");
        if (e == BORG_OK && journal &&
            sqlite3_create_function(p->conns[i].db, "borg_proc_alive", 3, SQLITE_UTF8, NULL,
                                    sql_proc_alive, NULL, NULL) != SQLITE_OK)
            e = BORG_ERR_SQLITE;
        if (e != BORG_OK) return e;
    }
    atomic_store(&p->free_mask, n == 64 ? ~0ull : ((1ull << n) - 1));
    return BORG_OK;
}

/* ------------------------------------------------------------------------------------ */
/* Group-commit writer                                                                  */

static bool wdb_err_needs_failover(sqlite3 *db) {
    if (!db) return false;
    int base = sqlite3_errcode(db) & 0xff;
    return base == SQLITE_FULL || base == SQLITE_IOERR || base == SQLITE_READONLY ||
           base == SQLITE_NOLFS || base == SQLITE_CANTOPEN;
}

static bool wdb_err_is_disk_full(sqlite3 *db) {
    if (!db) return false;
    int base = sqlite3_errcode(db) & 0xff;
    int sys = sqlite3_system_errno(db);
    return base == SQLITE_FULL || errno_is_disk_full(sys);
}

static void format_wdb_error(sqlite3 *db, char *buf, size_t cap) {
    if (!db) {
        snprintf(buf, cap, "sqlite writer error");
        return;
    }
    int rc = sqlite3_errcode(db);
    int ext = sqlite3_extended_errcode(db);
    int sys = sqlite3_system_errno(db);
    const char *msg = sqlite3_errmsg(db);
    if (sys > 0) {
        snprintf(buf, cap, "sqlite write failed: %s (sqlite %d/%d, errno %d: %s)",
                 msg ? msg : "error", rc, ext, sys, strerror(sys));
    } else {
        snprintf(buf, cap, "sqlite write failed: %s (sqlite %d/%d)",
                 msg ? msg : "error", rc, ext);
    }
}

/* Live writer-thread failover from a full/unwritable on-disk journal.db to a private shared-cache
 * :memory: SQLite DB, preserving all readable tables via SQLite's read-only online backup API. */
static int32_t store_failover_to_memory(BorgStore *st, bool is_disk_full, const char *reason) {
    if (atomic_load(&st->memory_only)) return BORG_ERR_IO;
    uint64_t id = atomic_fetch_add(&g_mem_store_seq, 1) + 1;
    char juri[96];
    snprintf(juri, sizeof juri, "file:borg_mem_j_%llu?mode=memory&cache=shared", (unsigned long long)id);

    sqlite3 *mem_db = NULL;
    if (sqlite3_open_v2(juri, &mem_db,
                        SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE | SQLITE_OPEN_URI | SQLITE_OPEN_NOMUTEX,
                        NULL) != SQLITE_OK) {
        if (mem_db) sqlite3_close(mem_db);
        return BORG_ERR_NOMEM;
    }
    sqlite3_extended_result_codes(mem_db, 0);
    (void)sqlite3_exec(st->wdb, "ROLLBACK;", NULL, NULL, NULL);

    /* Copy all readable tables/rows from the full on-disk DB into memory (pure read-only on source). */
    bool copied = false;
    sqlite3_backup *bk = sqlite3_backup_init(mem_db, "main", st->wdb, "main");
    if (bk) {
        int brc = sqlite3_backup_step(bk, -1);
        int frc = sqlite3_backup_finish(bk);
        copied = (brc == SQLITE_DONE && frc == SQLITE_OK);
    }
    if (sqlite3_exec(mem_db,
                     "PRAGMA busy_timeout=5000;PRAGMA temp_store=MEMORY;PRAGMA cache_size=-16384;"
                     "PRAGMA journal_mode=MEMORY;PRAGMA synchronous=OFF;PRAGMA foreign_keys=ON;",
                     NULL, NULL, NULL) != SQLITE_OK) {
        sqlite3_close(mem_db);
        return BORG_ERR_SQLITE;
    }
    if (!copied && sqlite3_exec(mem_db, JOURNAL_SCHEMA, NULL, NULL, NULL) != SQLITE_OK) {
        sqlite3_close(mem_db);
        return BORG_ERR_SQLITE;
    }

    sqlite3_stmt *nwstmt[W_COUNT] = {0};
    for (int i = 0; i < W_COUNT; i++) {
        if (sqlite3_prepare_v3(mem_db, WRITER_SQL[i], -1, SQLITE_PREPARE_PERSISTENT, &nwstmt[i], NULL) !=
            SQLITE_OK) {
            for (int j = 0; j < i; j++) sqlite3_finalize(nwstmt[j]);
            sqlite3_close(mem_db);
            return BORG_ERR_SQLITE;
        }
    }

    /* Acquire every journal reader slot so no concurrent reader touches jpool while we swap DBs. */
    int nreaders = st->jpool.n;
    int held[MAX_READERS];
    for (int i = 0; i < nreaders; i++) held[i] = pool_acquire(&st->jpool);

    sqlite3 *new_readers[MAX_READERS] = {0};
    bool readers_ok = true;
    for (int i = 0; i < nreaders; i++) {
        if (sqlite3_open_v2(juri, &new_readers[i],
                            SQLITE_OPEN_READWRITE | SQLITE_OPEN_URI | SQLITE_OPEN_NOMUTEX, NULL) != SQLITE_OK ||
            sqlite3_exec(new_readers[i],
                         "PRAGMA busy_timeout=5000;PRAGMA temp_store=MEMORY;PRAGMA cache_size=-16384;"
                         "PRAGMA read_uncommitted=ON;PRAGMA query_only=ON;",
                         NULL, NULL, NULL) != SQLITE_OK ||
            sqlite3_create_function(new_readers[i], "borg_proc_alive", 3, SQLITE_UTF8, NULL, sql_proc_alive,
                                    NULL, NULL) != SQLITE_OK) {
            readers_ok = false;
            break;
        }
        sqlite3_extended_result_codes(new_readers[i], 0);
    }
    if (!readers_ok) {
        for (int i = 0; i < nreaders; i++) {
            if (new_readers[i]) sqlite3_close(new_readers[i]);
            pool_release(&st->jpool, held[i]);
        }
        for (int i = 0; i < W_COUNT; i++) sqlite3_finalize(nwstmt[i]);
        sqlite3_close(mem_db);
        return BORG_ERR_SQLITE;
    }

    for (int i = 0; i < nreaders; i++) {
        PoolConn *c = &st->jpool.conns[i];
        if (c->stmts) {
            for (int j = 0; j < st->jpool.nsql; j++) {
                sqlite3_finalize(c->stmts[j]);
                c->stmts[j] = NULL;
            }
        }
        sqlite3_close(c->db);
        c->db = new_readers[i];
    }
    for (int i = 0; i < nreaders; i++) pool_release(&st->jpool, held[i]);

    for (int i = 0; i < W_COUNT; i++) {
        sqlite3_finalize(st->wstmt[i]);
        st->wstmt[i] = nwstmt[i];
    }
    sqlite3_close(st->wdb);
    st->wdb = mem_db;
    char *njuri = strdup(juri);
    if (njuri) {
        free(st->db_path);
        st->db_path = njuri;
    }
    atomic_store(&st->memory_only, true);
    atomic_store(&st->mem_blobs_active, true);
    record_degraded(st, is_disk_full, reason);
    return BORG_OK;
}

static void process_batch(BorgStore *st, Req **batch, size_t n) {
    bool barrier = false;
    for (size_t i = 0; i < n; i++) barrier |= batch[i]->barrier != 0;
    for (int attempt = 0; attempt < 2; attempt++) {
        for (size_t i = 0; i < n; i++) batch[i]->err = BORG_OK;
        int32_t e = run(st, ws(st, W_BEGIN));
        if (e != BORG_OK) {
            if (attempt == 0 && !atomic_load(&st->memory_only) && wdb_err_needs_failover(st->wdb)) {
                bool is_df = wdb_err_is_disk_full(st->wdb);
                char why[512];
                format_wdb_error(st->wdb, why, sizeof why);
                if (store_failover_to_memory(st, is_df, why) == BORG_OK) continue;
            }
            for (size_t i = 0; i < n; i++) batch[i]->err = e;
            break;
        }
        bool need_failover = false;
        bool failover_df = false;
        char failover_why[512] = "";
        bool single_failed = false;
        if (n == 1) {
            Req *r = batch[0];
            r->err = r->fn(st, r->arg);
            if (r->err != BORG_OK) {
                if (!atomic_load(&st->memory_only) && wdb_err_needs_failover(st->wdb)) {
                    need_failover = true;
                    failover_df = wdb_err_is_disk_full(st->wdb);
                    format_wdb_error(st->wdb, failover_why, sizeof failover_why);
                } else {
                    single_failed = true;
                }
            }
        } else {
            for (size_t i = 0; i < n; i++) {
                Req *r = batch[i];
                if (r->no_savepoint) {
                    r->err = r->fn(st, r->arg);
                    if (r->err != BORG_OK && !atomic_load(&st->memory_only) && wdb_err_needs_failover(st->wdb)) {
                        need_failover = true;
                        failover_df = wdb_err_is_disk_full(st->wdb);
                        format_wdb_error(st->wdb, failover_why, sizeof failover_why);
                        break;
                    }
                    continue;
                }
                r->err = run(st, ws(st, W_SAVEPOINT));
                if (r->err != BORG_OK) {
                    if (!atomic_load(&st->memory_only) && wdb_err_needs_failover(st->wdb)) {
                        need_failover = true;
                        failover_df = wdb_err_is_disk_full(st->wdb);
                        format_wdb_error(st->wdb, failover_why, sizeof failover_why);
                        break;
                    }
                    continue;
                }
                r->err = r->fn(st, r->arg);
                if (r->err != BORG_OK) {
                    if (!atomic_load(&st->memory_only) && wdb_err_needs_failover(st->wdb)) {
                        need_failover = true;
                        failover_df = wdb_err_is_disk_full(st->wdb);
                        format_wdb_error(st->wdb, failover_why, sizeof failover_why);
                        break;
                    }
                    run(st, ws(st, W_ROLLBACK_TO));
                }
                run(st, ws(st, W_RELEASE));
            }
        }
        if (single_failed) {
            run(st, ws(st, W_ROLLBACK));
            break;
        }
        if (need_failover) {
            run(st, ws(st, W_ROLLBACK));
            if (attempt == 0 && store_failover_to_memory(st, failover_df, failover_why) == BORG_OK) continue;
            for (size_t i = 0; i < n; i++)
                if (batch[i]->err == BORG_OK) batch[i]->err = failover_df ? BORG_ERR_DISK_FULL : BORG_ERR_IO;
            break;
        }
        e = run(st, ws(st, W_COMMIT));
        if (e != BORG_OK) {
            bool need_fo = !atomic_load(&st->memory_only) && wdb_err_needs_failover(st->wdb);
            bool is_df = need_fo && wdb_err_is_disk_full(st->wdb);
            char why[512] = "";
            if (need_fo) format_wdb_error(st->wdb, why, sizeof why);
            run(st, ws(st, W_ROLLBACK));
            if (attempt == 0 && need_fo && store_failover_to_memory(st, is_df, why) == BORG_OK) continue;
            for (size_t i = 0; i < n; i++)
                if (batch[i]->err == BORG_OK) batch[i]->err = e;
            break;
        }
        atomic_fetch_add(&st->st_batches, 1);
        atomic_fetch_add(&st->commits, 1);
        if (barrier) atomic_fetch_add(&st->st_barrier_batches, 1);
        uint64_t mb = atomic_load(&st->st_max_batch);
        if (n > mb) atomic_store(&st->st_max_batch, n);
        for (size_t i = 0; i < n; i++)
            if (batch[i]->err == BORG_OK && batch[i]->post) batch[i]->post(st, batch[i]->arg);
        break;
    }
    atomic_fetch_add(&st->st_ops, n);
    for (size_t i = 0; i < n; i++) {
        Req *r = batch[i];
        pthread_mutex_lock(&r->mu);
        r->done = true;
        pthread_cond_signal(&r->cv);
        pthread_mutex_unlock(&r->mu);
    }
}

static void *writer_main(void *arg) {
    BorgStore *st = arg;
    Req *batch[MAX_BATCH];
    for (;;) {
        size_t n = 0;
        pthread_mutex_lock(&st->q_mu);
        while (st->q_count == 0 && !st->closing) pthread_cond_wait(&st->q_not_empty, &st->q_mu);
        if (st->q_count == 0) {
            pthread_mutex_unlock(&st->q_mu);
            break;
        }
        while (st->q_count > 0 && n < MAX_BATCH) {
            batch[n++] = st->queue[st->q_head];
            st->q_head = (st->q_head + 1) % QUEUE_CAP;
            st->q_count--;
        }
        pthread_cond_broadcast(&st->q_not_full);
        pthread_mutex_unlock(&st->q_mu);
        process_batch(st, batch, n);
    }
    return NULL;
}

static int32_t submit_ex(BorgStore *st, OpFn fn, PostFn post, void *arg, int barrier, bool no_savepoint) {
    Req r = {.fn = fn, .post = post, .arg = arg, .barrier = barrier, .no_savepoint = no_savepoint};
    if (pthread_mutex_init(&r.mu, NULL) != 0) return BORG_ERR_NOMEM;
    if (pthread_cond_init(&r.cv, NULL) != 0) {
        pthread_mutex_destroy(&r.mu);
        return BORG_ERR_NOMEM;
    }
    pthread_mutex_lock(&st->q_mu);
    while (st->q_count == QUEUE_CAP && !st->closing) pthread_cond_wait(&st->q_not_full, &st->q_mu);
    if (st->closing) {
        pthread_mutex_unlock(&st->q_mu);
        pthread_cond_destroy(&r.cv);
        pthread_mutex_destroy(&r.mu);
        return BORG_ERR_CLOSED;
    }
    st->queue[st->q_tail] = &r;
    st->q_tail = (st->q_tail + 1) % QUEUE_CAP;
    st->q_count++;
    pthread_cond_signal(&st->q_not_empty);
    pthread_mutex_unlock(&st->q_mu);

    pthread_mutex_lock(&r.mu);
    while (!r.done) pthread_cond_wait(&r.cv, &r.mu);
    pthread_mutex_unlock(&r.mu);
    pthread_cond_destroy(&r.cv);
    pthread_mutex_destroy(&r.mu);
    return r.err;
}

static int32_t submit(BorgStore *st, OpFn fn, PostFn post, void *arg, int barrier) {
    return submit_ex(st, fn, post, arg, barrier, false);
}

static int wal_hook(void *ud, sqlite3 *db, const char *name, int frames) {
    (void)db;
    (void)name;
    atomic_store(&((BorgStore *)ud)->wal_frames, (uint64_t)frames);
    return SQLITE_OK;
}

static int64_t next_catalog(BorgStore *st) { return ++st->catalog_seq; }

/* ------------------------------------------------------------------------------------ */
/* Write operations (run on the writer thread inside the batch transaction)             */

static int32_t append_core(BorgStore *st, const char *sid, uint32_t kind, const char *turn,
                           const uint8_t *p, size_t n, uint64_t *out_seq) {
    int64_t ts = wall_ms();
    sqlite3_stmt *s = ws(st, W_BUMP_HEAD);
    bind_text(s, 1, sid);
    bind_i64(s, 2, next_catalog(st));
    bind_i64(s, 3, ts);
    int32_t e = row(st, s);
    if (e != BORG_OK) return e;
    uint64_t seq = (uint64_t)sqlite3_column_int64(s, 0);
    sqlite3_reset(s);
    s = ws(st, W_INS_EVENT);
    bind_text(s, 1, sid);
    bind_i64(s, 2, (int64_t)seq);
    bind_i64(s, 3, kind);
    bind_text(s, 4, turn);
    bind_i64(s, 5, ts);
    bind_blob(s, 6, p, n);
    e = run(st, s);
    if (e == BORG_OK) *out_seq = seq;
    return e;
}

/* Distinguishes a missing session from a failed precondition after a 0-row UPDATE. */
static int32_t session_missing_or(BorgStore *st, const char *sid, int32_t otherwise) {
    sqlite3_stmt *s = ws(st, W_SESSION_GET);
    bind_text(s, 1, sid);
    int32_t e = row(st, s);
    if (e == BORG_OK) {
        sqlite3_reset(s);
        return otherwise;
    }
    return e;
}

typedef struct {
    const char *sid, *parent, *team, *cwd, *provider, *model, *phase, *title;
    int user_set;
    uint64_t snap_seq;
    const uint8_t *snap;
    size_t snap_len;
    uint64_t catalog;
} SessionArg;

static int32_t op_session_upsert(BorgStore *st, void *arg) {
    SessionArg *a = arg;
    sqlite3_stmt *s = ws(st, W_SESSION_UPSERT);
    a->catalog = (uint64_t)next_catalog(st);
    bind_text(s, 1, a->sid);
    bind_text(s, 2, a->parent);
    bind_text(s, 3, a->team);
    bind_text(s, 4, a->cwd);
    bind_text(s, 5, a->provider);
    bind_text(s, 6, a->model);
    bind_i64(s, 7, (int64_t)a->catalog);
    bind_i64(s, 8, wall_ms());
    int32_t e = run(st, s);
    return e == BORG_ERR_CONSTRAINT ? BORG_ERR_NOT_FOUND : e; /* parent FK */
}

static int32_t update_session(BorgStore *st, SessionArg *a, sqlite3_stmt *s, int cat_idx,
                              int32_t on_zero) {
    a->catalog = (uint64_t)next_catalog(st);
    bind_text(s, 1, a->sid);
    bind_i64(s, cat_idx, (int64_t)a->catalog);
    bind_i64(s, cat_idx + 1, wall_ms());
    int32_t e = run(st, s);
    if (e != BORG_OK) return e;
    if (sqlite3_changes(st->wdb) == 0) return session_missing_or(st, a->sid, on_zero);
    return BORG_OK;
}

static int32_t op_session_phase(BorgStore *st, void *arg) {
    SessionArg *a = arg;
    sqlite3_stmt *s = ws(st, W_SESSION_PHASE);
    bind_text(s, 2, a->phase);
    return update_session(st, a, s, 3, BORG_ERR_STATE);
}

static int32_t op_session_title(BorgStore *st, void *arg) {
    SessionArg *a = arg;
    sqlite3_stmt *s = ws(st, W_SESSION_TITLE);
    bind_text(s, 2, a->title);
    bind_i64(s, 3, a->user_set);
    return update_session(st, a, s, 4, BORG_ERR_STATE);
}

static int32_t op_session_model(BorgStore *st, void *arg) {
    SessionArg *a = arg;
    sqlite3_stmt *s = ws(st, W_SESSION_MODEL);
    bind_text(s, 2, a->provider);
    bind_text(s, 3, a->model);
    return update_session(st, a, s, 4, BORG_ERR_STATE);
}

static int32_t op_session_snapshot(BorgStore *st, void *arg) {
    SessionArg *a = arg;
    sqlite3_stmt *s = ws(st, W_SESSION_SNAPSHOT);
    bind_i64(s, 2, (int64_t)a->snap_seq);
    bind_blob(s, 3, a->snap, a->snap_len);
    return update_session(st, a, s, 4, BORG_ERR_STATE);
}

static int32_t op_session_bump(BorgStore *st, void *arg) {
    SessionArg *a = arg;
    return update_session(st, a, ws(st, W_SESSION_BUMP), 2, BORG_ERR_STATE);
}

typedef struct {
    const char *sid, *turn;
    uint32_t kind;
    const uint8_t *p;
    size_t n;
    uint64_t seq;
} EventArg;

static int32_t op_event(BorgStore *st, void *arg) {
    EventArg *a = arg;
    return append_core(st, a->sid, a->kind, a->turn, a->p, a->n, &a->seq);
}

typedef struct {
    const char *key, *sid, *turn;
    uint32_t kind;
    const uint8_t *p;
    size_t n;
    int32_t status;
    const uint8_t *reply;
    size_t reply_len;
    uint8_t *out_reply;
    size_t out_cap;
    size_t out_reply_len;
    uint64_t seq;
    int32_t out_status;
    bool dup;
} CmdArg;

static void copy_reply(CmdArg *a, const void *p, size_t n) {
    a->out_reply_len = n;
    if (a->out_reply && n) memcpy(a->out_reply, p, n < a->out_cap ? n : a->out_cap);
}

static int32_t op_command(BorgStore *st, void *arg) {
    CmdArg *a = arg;
    sqlite3_stmt *s = ws(st, W_CMD_GET);
    bind_text(s, 1, a->key);
    int32_t e = row(st, s);
    if (e == BORG_OK) {
        const unsigned char *sid = sqlite3_column_text(s, 0);
        if (!sid || strcmp((const char *)sid, a->sid) != 0) {
            sqlite3_reset(s);
            return BORG_ERR_CONFLICT;
        }
        a->seq = (uint64_t)sqlite3_column_int64(s, 1);
        a->out_status = sqlite3_column_int(s, 2);
        const void *rb = sqlite3_column_blob(s, 3);
        copy_reply(a, rb, (size_t)sqlite3_column_bytes(s, 3));
        a->dup = true;
        sqlite3_reset(s);
        return BORG_OK;
    }
    if (e != BORG_ERR_NOT_FOUND) return e;
    e = append_core(st, a->sid, a->kind, a->turn, a->p, a->n, &a->seq);
    if (e != BORG_OK) return e;
    s = ws(st, W_CMD_INS);
    bind_text(s, 1, a->key);
    bind_text(s, 2, a->sid);
    bind_i64(s, 3, (int64_t)a->seq);
    bind_i64(s, 4, a->status);
    bind_blob(s, 5, a->reply, a->reply_len);
    bind_i64(s, 6, wall_ms());
    e = run(st, s);
    if (e != BORG_OK) return e;
    a->out_status = a->status;
    copy_reply(a, a->reply, a->reply_len);
    return BORG_OK;
}

typedef struct {
    const char *effect_id, *sid, *turn, *tool, *replay_class, *new_state, *boot_id;
    const uint8_t *payload, *snap;
    size_t payload_len, snap_len;
    int32_t pid;
    uint64_t ticks;
    uint64_t seq;
    bool dup;
} EffectArg;

typedef struct {
    char sid[BORG_ID_MAX + 1];
    char state[32];
    char turn[BORG_ID_MAX + 1];
    uint64_t intent_seq, outcome_seq;
} EffectRow;

static int32_t effect_get(BorgStore *st, const char *effect_id, EffectRow *r) {
    sqlite3_stmt *s = ws(st, W_EFF_GET);
    bind_text(s, 1, effect_id);
    int32_t e = row(st, s);
    if (e != BORG_OK) return e;
    copy_col_text(s, 0, r->sid, sizeof r->sid);
    copy_col_text(s, 1, r->state, sizeof r->state);
    r->intent_seq = (uint64_t)sqlite3_column_int64(s, 2);
    r->outcome_seq = (uint64_t)sqlite3_column_int64(s, 3);
    copy_col_text(s, 4, r->turn, sizeof r->turn);
    sqlite3_reset(s);
    return BORG_OK;
}

static int32_t op_effect_intent(BorgStore *st, void *arg) {
    EffectArg *a = arg;
    EffectRow r;
    int32_t e = effect_get(st, a->effect_id, &r);
    if (e == BORG_OK) {
        if (strcmp(r.sid, a->sid) != 0) return BORG_ERR_CONFLICT;
        a->seq = r.intent_seq;
        a->dup = true;
        return BORG_OK;
    }
    if (e != BORG_ERR_NOT_FOUND) return e;
    e = append_core(st, a->sid, BORG_EV_EFFECT_INTENT, a->turn, a->payload, a->payload_len, &a->seq);
    if (e != BORG_OK) return e;
    sqlite3_stmt *s = ws(st, W_EFF_INS);
    bind_text(s, 1, a->effect_id);
    bind_text(s, 2, a->sid);
    bind_text(s, 3, a->turn);
    bind_text(s, 4, a->tool);
    bind_text(s, 5, a->replay_class);
    bind_i64(s, 6, (int64_t)a->seq);
    bind_blob_null(s, 7, a->snap, a->snap_len);
    bind_i64(s, 8, wall_ms());
    return run(st, s);
}

static int32_t op_effect_executing(BorgStore *st, void *arg) {
    EffectArg *a = arg;
    EffectRow r;
    int32_t e = effect_get(st, a->effect_id, &r);
    if (e != BORG_OK) return e;
    if (strcmp(r.state, "intent") != 0 && strcmp(r.state, "executing") != 0) return BORG_ERR_STATE;
    e = append_core(st, r.sid, BORG_EV_EFFECT_EXECUTING, r.turn, (const uint8_t *)a->effect_id,
                    strlen(a->effect_id), &a->seq);
    if (e != BORG_OK) return e;
    sqlite3_stmt *s = ws(st, W_EFF_EXEC);
    bind_text(s, 1, a->effect_id);
    if (a->pid > 0) {
        bind_i64(s, 2, a->pid);
        bind_i64(s, 3, (int64_t)a->ticks);
    }
    bind_text(s, 4, a->pid > 0 ? a->boot_id : NULL);
    bind_i64(s, 5, wall_ms());
    return run(st, s);
}

static int32_t op_effect_settle(BorgStore *st, void *arg) {
    EffectArg *a = arg;
    EffectRow r;
    int32_t e = effect_get(st, a->effect_id, &r);
    if (e != BORG_OK) return e;
    if (strcmp(r.state, a->new_state) == 0 &&
        (strcmp(r.state, "settled") == 0 || strcmp(r.state, "in_doubt") == 0)) {
        a->seq = r.outcome_seq;
        a->dup = true;
        return BORG_OK;
    }
    bool from_inflight = strcmp(r.state, "intent") == 0 || strcmp(r.state, "executing") == 0;
    bool resolve = strcmp(r.state, "in_doubt") == 0 && strcmp(a->new_state, "settled") == 0;
    if (!from_inflight && !resolve) return BORG_ERR_STATE;
    e = append_core(st, r.sid, BORG_EV_EFFECT_OUTCOME, r.turn, a->payload, a->payload_len, &a->seq);
    if (e != BORG_OK) return e;
    sqlite3_stmt *s = ws(st, W_EFF_SETTLE);
    bind_text(s, 1, a->effect_id);
    bind_text(s, 2, a->new_state);
    bind_i64(s, 3, (int64_t)a->seq);
    bind_blob_null(s, 4, a->snap, a->snap_len);
    bind_i64(s, 5, wall_ms());
    return run(st, s);
}

typedef struct {
    const char *sid, *turn;
    const uint8_t *manifest;
    size_t manifest_len;
    uint64_t id;
    int active;
    uint64_t seq;
} UndoArg;

static int32_t op_undo_save(BorgStore *st, void *arg) {
    UndoArg *a = arg;
    sqlite3_stmt *s = ws(st, W_UNDO_NEXT);
    bind_text(s, 1, a->sid);
    int32_t e = row(st, s);
    if (e != BORG_OK) return e;
    a->id = (uint64_t)sqlite3_column_int64(s, 0);
    sqlite3_reset(s);
    s = ws(st, W_UNDO_PRUNE);
    bind_text(s, 1, a->sid);
    if ((e = run(st, s)) != BORG_OK) return e;
    uint8_t ev[8];
    put_le64(ev, a->id);
    e = append_core(st, a->sid, BORG_EV_UNDO_CHECKPOINT, a->turn, ev, sizeof ev, &a->seq);
    if (e != BORG_OK) return e;
    s = ws(st, W_UNDO_INS);
    bind_text(s, 1, a->sid);
    bind_i64(s, 2, (int64_t)a->id);
    bind_text(s, 3, a->turn);
    bind_i64(s, 4, (int64_t)a->seq);
    bind_blob(s, 5, a->manifest, a->manifest_len);
    return run(st, s);
}

static int32_t op_undo_mark(BorgStore *st, void *arg) {
    UndoArg *a = arg;
    sqlite3_stmt *s = ws(st, W_UNDO_GET);
    bind_text(s, 1, a->sid);
    bind_i64(s, 2, (int64_t)a->id);
    int32_t e = row(st, s);
    if (e != BORG_OK) return e;
    int cur = sqlite3_column_int(s, 0);
    uint64_t journal_seq = (uint64_t)sqlite3_column_int64(s, 1);
    char turn[BORG_ID_MAX + 1];
    copy_col_text(s, 2, turn, sizeof turn);
    sqlite3_reset(s);
    if (cur == a->active) return BORG_ERR_STATE;
    s = ws(st, W_UNDO_ORDER);
    bind_text(s, 1, a->sid);
    bind_i64(s, 2, (int64_t)a->id);
    bind_i64(s, 3, a->active);
    if ((e = row(st, s)) != BORG_OK) return e;
    int64_t blocking = sqlite3_column_int64(s, 0);
    sqlite3_reset(s);
    if (blocking) return BORG_ERR_STATE;
    s = ws(st, W_UNDO_MARK);
    bind_text(s, 1, a->sid);
    bind_i64(s, 2, (int64_t)a->id);
    bind_i64(s, 3, a->active);
    if ((e = run(st, s)) != BORG_OK) return e;
    uint8_t ev[16];
    put_le64(ev, a->id);
    put_le64(ev + 8, journal_seq);
    return append_core(st, a->sid, a->active ? BORG_EV_REDO_APPLIED : BORG_EV_UNDO_APPLIED, turn,
                       ev, sizeof ev, &a->seq);
}

typedef struct {
    const char *sha, *media;
    char path[STORE_PATH_MAX];
    char alt_path[STORE_PATH_MAX];
    uint64_t raw, stored, refs;
    int codec;
    bool in_mem;
} BlobArg;

static int32_t op_blob_put(BorgStore *st, void *arg) {
    BlobArg *a = arg;
    /* A concurrent unref may have removed the file after the caller's existence check. */
    if (!atomic_load(&st->memory_only) && !a->in_mem && !file_exists(a->path)) return BORG_RETRY_INTERNAL;
    sqlite3_stmt *s = ws(st, W_BLOB_PUT);
    bind_text(s, 1, a->sha);
    bind_i64(s, 2, (int64_t)a->raw);
    bind_i64(s, 3, (int64_t)a->stored);
    bind_i64(s, 4, a->codec);
    bind_text(s, 5, a->media);
    bind_i64(s, 6, wall_ms());
    int32_t e = row(st, s);
    if (e != BORG_OK) return e;
    a->refs = (uint64_t)sqlite3_column_int64(s, 0);
    sqlite3_reset(s);
    return BORG_OK;
}

static int32_t op_blob_unref(BorgStore *st, void *arg) {
    BlobArg *a = arg;
    sqlite3_stmt *s = ws(st, W_BLOB_UNREF);
    bind_text(s, 1, a->sha);
    int32_t e = row(st, s);
    if (e != BORG_OK) return e;
    a->refs = (uint64_t)sqlite3_column_int64(s, 0);
    sqlite3_reset(s);
    if (a->refs == 0) {
        s = ws(st, W_BLOB_DEL);
        bind_text(s, 1, a->sha);
        return run(st, s);
    }
    return BORG_OK;
}

/* Runs after commit: unlink only if no later put in the same batch revived the row. */
static void post_blob_unref(BorgStore *st, void *arg) {
    BlobArg *a = arg;
    if (a->refs != 0) return;
    sqlite3_stmt *s = ws(st, W_BLOB_EXISTS);
    bind_text(s, 1, a->sha);
    int32_t e = row(st, s);
    if (e == BORG_OK) {
        sqlite3_reset(s);
        return;
    }
    if (e != BORG_ERR_NOT_FOUND) return;
    if (atomic_load(&st->mem_blobs_active)) {
        pthread_mutex_lock(&st->mem_blob_mu);
        MemBlob **pp = &st->mem_blobs;
        while (*pp) {
            if (strcmp((*pp)->sha, a->sha) == 0) {
                MemBlob *dead = *pp;
                *pp = dead->next;
                free(dead->data);
                free(dead);
                break;
            }
            pp = &(*pp)->next;
        }
        pthread_mutex_unlock(&st->mem_blob_mu);
    }
    if (!atomic_load(&st->memory_only)) {
        file_unlink(a->path);
        file_unlink(a->alt_path);
    }
}

typedef struct {
    const char *sid, *item, *content, *status;
    int64_t position;
} PlanArg;

static int32_t op_plan_upsert(BorgStore *st, void *arg) {
    PlanArg *a = arg;
    sqlite3_stmt *s = ws(st, W_PLAN_UPSERT);
    bind_text(s, 1, a->sid);
    bind_text(s, 2, a->item);
    bind_i64(s, 3, a->position);
    bind_text(s, 4, a->content);
    bind_text(s, 5, a->status);
    bind_i64(s, 6, wall_ms());
    int32_t e = run(st, s);
    return e == BORG_ERR_CONSTRAINT ? BORG_ERR_NOT_FOUND : e; /* session FK */
}

static int32_t op_plan_delete(BorgStore *st, void *arg) {
    PlanArg *a = arg;
    sqlite3_stmt *s = ws(st, W_PLAN_DEL);
    bind_text(s, 1, a->sid);
    bind_text(s, 2, a->item);
    int32_t e = run(st, s);
    if (e == BORG_OK && sqlite3_changes(st->wdb) == 0) e = BORG_ERR_NOT_FOUND;
    return e;
}

typedef struct {
    const char *sid;
    uint64_t unread_count;
    uint64_t last_response_ms;
    uint64_t last_read_ms;
    int32_t needs_attention;
    const char *reason;
    uint64_t attention_set_ms;
} AttentionArg;

static int32_t op_attention_upsert(BorgStore *st, void *arg) {
    AttentionArg *a = arg;
    sqlite3_stmt *s = ws(st, W_ATTENTION_UPSERT);
    bind_text(s, 1, a->sid);
    bind_i64(s, 2, (int64_t)a->unread_count);
    bind_i64(s, 3, (int64_t)a->last_response_ms);
    bind_i64(s, 4, (int64_t)a->last_read_ms);
    bind_i64(s, 5, a->needs_attention ? 1 : 0);
    bind_text(s, 6, a->reason ? a->reason : "");
    bind_i64(s, 7, (int64_t)a->attention_set_ms);
    bind_i64(s, 8, wall_ms());
    int32_t e = run(st, s);
    return e == BORG_ERR_CONSTRAINT ? BORG_ERR_NOT_FOUND : e;
}

typedef struct {
    const char *key, *owner;
    uint64_t ttl, token, expires;
    int mode; /* 0 acquire, 1 renew, 2 release */
} LeaseArg;

static int64_t add_ttl(int64_t now, uint64_t ttl) {
    return ttl > (uint64_t)(INT64_MAX - now) ? INT64_MAX : now + (int64_t)ttl;
}

static int32_t op_lease(BorgStore *st, void *arg) {
    LeaseArg *a = arg;
    int64_t now = wall_ms();
    sqlite3_stmt *s = ws(st, W_LEASE_GET);
    bind_text(s, 1, a->key);
    int32_t e = row(st, s);
    if (e != BORG_OK && e != BORG_ERR_NOT_FOUND) return e;
    bool exists = e == BORG_OK;
    char owner[BORG_ID_MAX + 1] = "";
    uint64_t token = 0;
    int64_t expires = 0;
    if (exists) {
        copy_col_text(s, 0, owner, sizeof owner);
        token = (uint64_t)sqlite3_column_int64(s, 1);
        expires = sqlite3_column_int64(s, 2);
        sqlite3_reset(s);
    }
    bool live = exists && expires > now;
    bool mine = exists && strcmp(owner, a->owner) == 0;
    int64_t new_expires;
    if (a->mode == 0) {
        if (live && !mine) return BORG_ERR_FENCED;
        if (!(live && mine)) token++; /* fresh grant: strictly newer fence */
        new_expires = add_ttl(now, a->ttl);
    } else {
        if (!exists) return BORG_ERR_NOT_FOUND;
        /* An unchanged (owner, token) proves nobody acquired the lease in between. */
        if (!mine || token != a->token || expires == 0) return BORG_ERR_FENCED;
        new_expires = a->mode == 1 ? add_ttl(now, a->ttl) : 0;
    }
    s = ws(st, W_LEASE_PUT);
    bind_text(s, 1, a->key);
    bind_text(s, 2, a->owner);
    bind_i64(s, 3, (int64_t)token);
    bind_i64(s, 4, new_expires);
    if ((e = run(st, s)) != BORG_OK) return e;
    a->token = token;
    a->expires = (uint64_t)new_expires;
    return BORG_OK;
}

typedef struct {
    const char *id, *name, *psk, *role;
    int32_t suite;
    const uint8_t *slh, *cert, *ed, *mldsa;
    size_t slh_len, cert_len, ed_len, mldsa_len;
    int64_t last_seen;
} DeviceArg;

static int32_t op_device_upsert(BorgStore *st, void *arg) {
    DeviceArg *a = arg;
    sqlite3_stmt *s = ws(st, W_DEV_REVOKED);
    bind_text(s, 1, a->id);
    int32_t e = row(st, s);
    if (e == BORG_OK) {
        int revoked = sqlite3_column_int(s, 0);
        sqlite3_reset(s);
        if (revoked) return BORG_ERR_STATE;
    } else if (e != BORG_ERR_NOT_FOUND) {
        return e;
    }
    s = ws(st, W_DEV_UPSERT);
    bind_text(s, 1, a->id);
    bind_text(s, 2, a->name);
    bind_i64(s, 3, a->suite);
    bind_blob_null(s, 4, a->slh, a->slh_len);
    bind_blob_null(s, 5, a->cert, a->cert_len);
    bind_blob(s, 6, a->ed, a->ed_len);
    bind_blob(s, 7, a->mldsa, a->mldsa_len);
    bind_text(s, 8, a->psk);
    bind_text(s, 9, a->role);
    bind_i64(s, 10, a->last_seen);
    return run(st, s);
}

static int32_t op_device_revoke(BorgStore *st, void *arg) {
    DeviceArg *a = arg;
    sqlite3_stmt *s = ws(st, W_DEV_REVOKE);
    bind_text(s, 1, a->id);
    int32_t e = run(st, s);
    if (e == BORG_OK && sqlite3_changes(st->wdb) == 0) e = BORG_ERR_NOT_FOUND;
    return e;
}

/* ------------------------------------------------------------------------------------ */
/* Background PASSIVE checkpointer                                                      */

static void *ckpt_main(void *arg) {
    BorgStore *st = arg;
    uint64_t last_ms = mono_ms(), last_commits = atomic_load(&st->commits), last_frames = 0;
    pthread_mutex_lock(&st->bg_mu);
    while (!atomic_load(&st->bg_stop)) {
        struct timespec dl;
        deadline_after(&dl, 100);
        wait_until(&st->ckpt_cv, &st->bg_mu, &dl);
        if (atomic_load(&st->bg_stop)) break;
        if (atomic_load(&st->memory_only)) continue;
        uint64_t commits = atomic_load(&st->commits);
        uint64_t frames = atomic_load(&st->wal_frames);
        /* WAL growth since the last checkpoint (the WAL restarts from 0 after a reset). Active
         * readers can pin the WAL, so absolute size alone would re-trigger every tick. */
        uint64_t grown = (frames >= last_frames ? frames - last_frames : frames) * (uint64_t)st->page_size;
        uint64_t now = mono_ms();
        if (commits == last_commits) {
            last_ms = now;
            continue;
        }
        if (now - last_ms < CKPT_INTERVAL_MS && grown < CKPT_WAL_BYTES) continue;
        pthread_mutex_unlock(&st->bg_mu);
        int rc = sqlite3_wal_checkpoint_v2(st->ckpt_db, "main", SQLITE_CHECKPOINT_PASSIVE, NULL, NULL);
        if (rc == SQLITE_OK) atomic_fetch_add(&st->st_checkpoints, 1);
        else if ((rc & 0xff) != SQLITE_BUSY) (void)map_rc(st, rc);
        pthread_mutex_lock(&st->bg_mu);
        last_ms = now;
        last_commits = commits;
        last_frames = frames;
    }
    pthread_mutex_unlock(&st->bg_mu);
    return NULL;
}

/* ------------------------------------------------------------------------------------ */
/* Background FTS5 tailer: journal.db (reader pool) -> search.db, never the writer.      */

typedef struct {
    char *sid;
    uint64_t head;
    uint64_t catalog;
} Changed;

typedef struct {
    uint64_t seq;
    uint32_t kind;
    char *body;
    size_t len;
} TextRow;

static sqlite3_stmt *fs(BorgStore *st, int i) {
    sqlite3_stmt *s = st->fstmt[i];
    sqlite3_reset(s);
    sqlite3_clear_bindings(s);
    return s;
}

static int32_t fts_progress(BorgStore *st, const char *sid, uint64_t *out) {
    sqlite3_stmt *s = fs(st, F_PROGRESS_GET);
    bind_text(s, 1, sid);
    int32_t e = row(st, s);
    *out = 0;
    if (e == BORG_OK) {
        *out = (uint64_t)sqlite3_column_int64(s, 0);
        sqlite3_reset(s);
    }
    return e == BORG_ERR_NOT_FOUND ? BORG_OK : e;
}

/* Reads up to FTS_EVENT_BATCH text events of sid in (after, head] into rows. */
static int32_t fts_read_chunk(BorgStore *st, const char *sid, uint64_t after, uint64_t head,
                              TextRow *rows, size_t *n) {
    int slot = pool_acquire(&st->jpool);
    sqlite3_stmt *s;
    int32_t e = pool_stmt(st, &st->jpool, slot, R_FTS_EVENTS, &s);
    *n = 0;
    if (e == BORG_OK) {
        bind_text(s, 1, sid);
        bind_i64(s, 2, (int64_t)after);
        bind_i64(s, 3, (int64_t)head);
        bind_i64(s, 4, FTS_EVENT_BATCH);
        int rc;
        while ((rc = sqlite3_step(s)) == SQLITE_ROW) {
            TextRow *r = &rows[*n];
            const void *p = sqlite3_column_blob(s, 2);
            r->len = (size_t)sqlite3_column_bytes(s, 2);
            r->body = malloc(r->len + 1);
            if (!r->body) {
                e = BORG_ERR_NOMEM;
                break;
            }
            if (r->len) memcpy(r->body, p, r->len);
            r->body[r->len] = '\0';
            r->seq = (uint64_t)sqlite3_column_int64(s, 0);
            r->kind = (uint32_t)sqlite3_column_int(s, 1);
            (*n)++;
        }
        if (e == BORG_OK && rc != SQLITE_DONE) e = map_rc(st, rc);
        sqlite3_reset(s);
        sqlite3_clear_bindings(s);
    }
    pool_release(&st->jpool, slot);
    return e;
}

static int32_t fts_index_session(BorgStore *st, const Changed *c) {
    uint64_t indexed;
    int32_t e = fts_progress(st, c->sid, &indexed);
    TextRow *rows = malloc(sizeof(TextRow) * FTS_EVENT_BATCH);
    if (!rows) return BORG_ERR_NOMEM;
    while (e == BORG_OK && indexed < c->head && !atomic_load(&st->bg_stop)) {
        size_t n;
        e = fts_read_chunk(st, c->sid, indexed, c->head, rows, &n);
        uint64_t next = n == FTS_EVENT_BATCH ? rows[n - 1].seq : c->head;
        if (e == BORG_OK) e = run(st, fs(st, F_BEGIN));
        if (e == BORG_OK) {
            for (size_t i = 0; i < n && e == BORG_OK; i++) {
                sqlite3_stmt *s = fs(st, F_INSERT);
                bind_text(s, 1, c->sid);
                bind_i64(s, 2, (int64_t)rows[i].seq);
                bind_i64(s, 3, rows[i].kind);
                sqlite3_bind_text64(s, 4, rows[i].body, rows[i].len, SQLITE_STATIC, SQLITE_UTF8);
                e = run(st, s);
            }
            if (e == BORG_OK) {
                sqlite3_stmt *s = fs(st, F_PROGRESS_PUT);
                bind_text(s, 1, c->sid);
                bind_i64(s, 2, (int64_t)next);
                e = run(st, s);
            }
            if (e == BORG_OK) e = run(st, fs(st, F_COMMIT));
            if (e != BORG_OK) run(st, fs(st, F_ROLLBACK));
            else atomic_fetch_add(&st->st_fts_rows, n);
        }
        for (size_t i = 0; i < n; i++) free(rows[i].body);
        indexed = next;
    }
    free(rows);
    return e;
}

/* One tailer pass. Returns true when more changed sessions are likely pending. */
static bool fts_pass(BorgStore *st) {
    if (atomic_load(&st->memory_only) && !st->started_memory_only) return false;
    uint64_t cursor;
    pthread_mutex_lock(&st->bg_mu);
    cursor = st->fts_cursor;
    pthread_mutex_unlock(&st->bg_mu);

    Changed *ch = calloc(FTS_SESSION_BATCH, sizeof(Changed));
    if (!ch) return false;
    size_t n = 0;
    int slot = pool_acquire(&st->jpool);
    sqlite3_stmt *s;
    int32_t e = pool_stmt(st, &st->jpool, slot, R_FTS_CHANGED, &s);
    if (e == BORG_OK) {
        bind_i64(s, 1, (int64_t)cursor);
        bind_i64(s, 2, FTS_SESSION_BATCH);
        int rc;
        while ((rc = sqlite3_step(s)) == SQLITE_ROW) {
            const unsigned char *sid = sqlite3_column_text(s, 0);
            ch[n].sid = strdup(sid ? (const char *)sid : "");
            if (!ch[n].sid) {
                e = BORG_ERR_NOMEM;
                break;
            }
            ch[n].head = (uint64_t)sqlite3_column_int64(s, 1);
            ch[n].catalog = (uint64_t)sqlite3_column_int64(s, 2);
            n++;
        }
        if (e == BORG_OK && rc != SQLITE_DONE) e = map_rc(st, rc);
        sqlite3_reset(s);
        sqlite3_clear_bindings(s);
    }
    pool_release(&st->jpool, slot);

    uint64_t new_cursor = cursor;
    for (size_t i = 0; i < n && e == BORG_OK && !atomic_load(&st->bg_stop); i++) {
        e = fts_index_session(st, &ch[i]);
        if (e == BORG_OK) new_cursor = ch[i].catalog;
    }
    if (new_cursor != cursor) {
        sqlite3_stmt *cs = fs(st, F_CURSOR_PUT);
        bind_i64(cs, 1, (int64_t)new_cursor);
        int32_t ce = run(st, cs);
        if (ce == BORG_OK) {
            pthread_mutex_lock(&st->bg_mu);
            st->fts_cursor = new_cursor;
            pthread_mutex_unlock(&st->bg_mu);
        } else if (e == BORG_OK) {
            e = ce;
        }
    }
    if (e != BORG_OK) atomic_fetch_add(&st->st_fts_errors, 1);
    for (size_t i = 0; i < n; i++) free(ch[i].sid);
    free(ch);
    return e == BORG_OK && n == FTS_SESSION_BATCH;
}

static void *fts_main(void *arg) {
    BorgStore *st = arg;
#if defined(_WIN32)
    (void)SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
#elif defined(__APPLE__)
    (void)pthread_set_qos_class_self_np(QOS_CLASS_UTILITY, 0);
#else
    (void)setpriority(PRIO_PROCESS, (id_t)syscall(SYS_gettid), 10);
#endif
    pthread_mutex_lock(&st->bg_mu);
    while (!atomic_load(&st->bg_stop)) {
        st->fts_kick = false;
        pthread_mutex_unlock(&st->bg_mu);
        bool more = fts_pass(st);
        pthread_mutex_lock(&st->bg_mu);
        pthread_cond_broadcast(&st->fts_done_cv);
        if (!more && !st->fts_kick && !atomic_load(&st->bg_stop)) {
            struct timespec dl;
            deadline_after(&dl, FTS_IDLE_MS);
            wait_until(&st->fts_cv, &st->bg_mu, &dl);
        }
    }
    pthread_cond_broadcast(&st->fts_done_cv);
    pthread_mutex_unlock(&st->bg_mu);
    return NULL;
}

/* ------------------------------------------------------------------------------------ */
/* Lifecycle                                                                            */

static int ensure_dir(const char *path) {
    if (make_dir(path) == 0) return 0;
    if (errno != EEXIST) return -1;
    FileStat sb;
    if (file_stat(path, &sb) != 0) return -1;
#ifdef _WIN32
    if ((sb.st_mode & _S_IFDIR) == 0) {
        errno = ENOTDIR;
        return -1;
    }
#else
    if (!S_ISDIR(sb.st_mode)) {
        errno = ENOTDIR;
        return -1;
    }
#endif
    return 0;
}

static int mkdir_p(const char *path) {
    char buf[STORE_PATH_MAX];
    if (snprintf(buf, sizeof buf, "%s", path) >= (int)sizeof buf) {
        errno = ENAMETOOLONG;
        return -1;
    }
    char *start = buf + 1;
#ifdef _WIN32
    for (char *p = buf; *p; p++)
        if (*p == '\\') *p = '/';
    /* Do not try to create drive letters or UNC server/share roots. */
    if (buf[1] == ':' && buf[2] == '/') start = buf + 3;
    else if (buf[0] == '/' && buf[1] == '/') {
        start = strchr(buf + 2, '/');
        if (!start || !(start = strchr(start + 1, '/'))) return file_exists(buf) ? 0 : -1;
        start++;
    }
#endif
    for (char *p = start; *p; p++) {
        if (*p != '/') continue;
        *p = '\0';
        if (ensure_dir(buf) != 0) return -1;
        *p = '/';
    }
    if (ensure_dir(buf) != 0) return -1;
    return 0;
}

static void store_destroy(BorgStore *st) {
    if (st->writer_started || st->ckpt_started || st->fts_started) {
        pthread_mutex_lock(&st->q_mu);
        st->closing = true;
        pthread_cond_broadcast(&st->q_not_empty);
        pthread_cond_broadcast(&st->q_not_full);
        pthread_mutex_unlock(&st->q_mu);
        if (st->writer_started) pthread_join(st->writer_tid, NULL);
        pthread_mutex_lock(&st->bg_mu);
        atomic_store(&st->bg_stop, true);
        pthread_cond_broadcast(&st->ckpt_cv);
        pthread_cond_broadcast(&st->fts_cv);
        pthread_mutex_unlock(&st->bg_mu);
        if (st->ckpt_started) pthread_join(st->ckpt_tid, NULL);
        if (st->fts_started) pthread_join(st->fts_tid, NULL);
    }
    pool_destroy(&st->spool);
    pool_destroy(&st->jpool);
    for (int i = 0; i < F_COUNT; i++) sqlite3_finalize(st->fstmt[i]);
    sqlite3_close(st->fts_db);
    sqlite3_close(st->ckpt_db);
    for (int i = 0; i < W_COUNT; i++) sqlite3_finalize(st->wstmt[i]);
    sqlite3_close(st->wdb); /* last journal connection: checkpoints and removes the WAL */
    if (st->sync_init) {
        pthread_mutex_destroy(&st->q_mu);
        pthread_cond_destroy(&st->q_not_empty);
        pthread_cond_destroy(&st->q_not_full);
    }
    if (st->bg_init) {
        pthread_mutex_destroy(&st->bg_mu);
        pthread_cond_destroy(&st->ckpt_cv);
        pthread_cond_destroy(&st->fts_cv);
        pthread_cond_destroy(&st->fts_done_cv);
    }
    if (st->mem_blob_init) {
        MemBlob *cur = st->mem_blobs;
        while (cur) {
            MemBlob *next = cur->next;
            free(cur->data);
            free(cur);
            cur = next;
        }
        st->mem_blobs = NULL;
        pthread_mutex_destroy(&st->mem_blob_mu);
    }
    if (st->err_mu_init) {
        pthread_mutex_destroy(&st->err_mu);
    }
    free(st->db_path);
    free(st->search_path);
    free(st->blob_dir);
    free(st);
}

static int32_t store_init(BorgStore *st, int readers) {
    if (pthread_mutex_init(&st->q_mu, NULL) != 0) return BORG_ERR_NOMEM;
    pthread_cond_init(&st->q_not_empty, NULL);
    pthread_cond_init(&st->q_not_full, NULL);
    st->sync_init = true;
    if (pthread_mutex_init(&st->bg_mu, NULL) != 0) return BORG_ERR_NOMEM;
    cond_init_mono(&st->ckpt_cv);
    cond_init_mono(&st->fts_cv);
    cond_init_mono(&st->fts_done_cv);
    st->bg_init = true;

    if (pthread_mutex_init(&st->err_mu, NULL) != 0) return BORG_ERR_NOMEM;
    st->err_mu_init = true;
    if (pthread_mutex_init(&st->mem_blob_mu, NULL) != 0) return BORG_ERR_NOMEM;
    st->mem_blob_init = true;
    bool mem = atomic_load(&st->memory_only);
    if (!mem && mkdir_p(st->blob_dir) != 0) {
        int err = errno;
        set_last_error("mkdir_p(%s): %s (errno %d)", st->blob_dir, strerror(err), err);
        return errno_is_disk_full(err) ? BORG_ERR_DISK_FULL : BORG_ERR_IO;
    }
#if defined(__linux__) && defined(FS_IOC_GETFLAGS) && defined(FS_IOC_SETFLAGS) && defined(FS_NOCOW_FL)
    if (!mem) {
        const char *slash = strrchr(st->db_path, '/');
        if (slash && slash > st->db_path && (size_t)(slash - st->db_path) < STORE_PATH_MAX) {
            char dir[STORE_PATH_MAX];
            memcpy(dir, st->db_path, (size_t)(slash - st->db_path));
            dir[slash - st->db_path] = '\0';
            int dfd = open(dir, O_RDONLY | O_DIRECTORY | O_CLOEXEC);
            if (dfd >= 0) {
                int fl = 0;
                if (ioctl(dfd, FS_IOC_GETFLAGS, &fl) == 0 && !(fl & FS_NOCOW_FL)) {
                    fl |= FS_NOCOW_FL;
                    (void)ioctl(dfd, FS_IOC_SETFLAGS, &fl);
                }
                close(dfd);
            }
        }
    }
#endif

    /* Writer connection: owns schema, WAL mode (or memory journal) and all writes. */
    int32_t e = open_db(st, st->db_path, SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE, &st->wdb);
    if (e == BORG_OK) {
        const char *pragmas =
            mem ? "PRAGMA journal_mode=MEMORY;PRAGMA synchronous=OFF;PRAGMA foreign_keys=ON;"
                : "PRAGMA journal_mode=WAL;PRAGMA synchronous=NORMAL;"
                  "PRAGMA wal_autocheckpoint=0;PRAGMA journal_size_limit=67108864;"
                  "PRAGMA foreign_keys=ON;";
        e = exec_sql(st, st->wdb, pragmas);
    }
    if (e == BORG_OK) e = init_journal_schema(st);
    for (int i = 0; e == BORG_OK && i < W_COUNT; i++) {
        int rc = sqlite3_prepare_v3(st->wdb, WRITER_SQL[i], -1, SQLITE_PREPARE_PERSISTENT,
                                    &st->wstmt[i], NULL);
        if (rc != SQLITE_OK) {
            record_sqlite_last_error("sqlite3_prepare(writer)", st->db_path, st->wdb, rc);
            e = map_rc(st, rc);
        }
    }
    if (e != BORG_OK) return e;
    sqlite3_stmt *q;
    if (sqlite3_prepare_v2(st->wdb, "SELECT COALESCE(MAX(catalog_seq),0) FROM sessions", -1, &q,
                           NULL) != SQLITE_OK)
        return BORG_ERR_SQLITE;
    if (sqlite3_step(q) == SQLITE_ROW) st->catalog_seq = sqlite3_column_int64(q, 0);
    sqlite3_finalize(q);
    if (sqlite3_prepare_v2(st->wdb, "PRAGMA page_size", -1, &q, NULL) != SQLITE_OK) return BORG_ERR_SQLITE;
    st->page_size = sqlite3_step(q) == SQLITE_ROW ? sqlite3_column_int64(q, 0) : 4096;
    sqlite3_finalize(q);
    if (!mem) {
        sqlite3_wal_hook(st->wdb, wal_hook, st);
        if ((e = open_db(st, st->db_path, SQLITE_OPEN_READWRITE, &st->ckpt_db)) != BORG_OK) return e;
    }
    if ((e = pool_open(st, &st->jpool, st->db_path, readers, READER_SQL, R_COUNT, true)) != BORG_OK)
        return e;

    /* search.db: written only by the tailer thread (skipped when FTS is disabled). */
    if (st->fts_enabled) {
        e = open_db(st, st->search_path, SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE, &st->fts_db);
        if (e == BORG_OK)
            e = exec_sql(st, st->fts_db,
                         mem ? "PRAGMA journal_mode=MEMORY;PRAGMA synchronous=OFF;"
                             : "PRAGMA journal_mode=WAL;PRAGMA synchronous=NORMAL;");
        if (e == BORG_OK) e = exec_sql(st, st->fts_db, SEARCH_SCHEMA);
        for (int i = 0; e == BORG_OK && i < F_COUNT; i++) {
            int rc = sqlite3_prepare_v3(st->fts_db, FTS_SQL[i], -1, SQLITE_PREPARE_PERSISTENT,
                                        &st->fstmt[i], NULL);
            if (rc != SQLITE_OK) {
                record_sqlite_last_error("sqlite3_prepare(fts)", st->search_path, st->fts_db, rc);
                e = map_rc(st, rc);
            }
        }
        if (e != BORG_OK) return e;
        if (sqlite3_prepare_v2(st->fts_db, "SELECT value FROM fts_meta WHERE key='catalog_cursor'", -1,
                               &q, NULL) != SQLITE_OK)
            return BORG_ERR_SQLITE;
        if (sqlite3_step(q) == SQLITE_ROW) st->fts_cursor = (uint64_t)sqlite3_column_int64(q, 0);
        sqlite3_finalize(q);
        /* A rebuilt journal restarts catalog_seq: re-index from scratch rather than skip it. */
        if (st->fts_cursor > (uint64_t)st->catalog_seq) {
            e = exec_sql(st, st->fts_db, "DELETE FROM fts_messages;DELETE FROM fts_progress;DELETE FROM fts_meta;");
            if (e != BORG_OK) return e;
            st->fts_cursor = 0;
        }
        if ((e = pool_open(st, &st->spool, st->search_path, SEARCH_READERS, SEARCH_SQL, S_COUNT, false)) !=
            BORG_OK)
            return e;
    }

    if (pthread_create(&st->writer_tid, NULL, writer_main, st) != 0) return BORG_ERR_NOMEM;
    st->writer_started = true;
    if (!mem) {
        if (pthread_create(&st->ckpt_tid, NULL, ckpt_main, st) != 0) return BORG_ERR_NOMEM;
        st->ckpt_started = true;
    }
    if (st->fts_enabled) {
        if (pthread_create(&st->fts_tid, NULL, fts_main, st) != 0) return BORG_ERR_NOMEM;
        st->fts_started = true;
    }
    return BORG_OK;
}

/* SQLite's default memory statistics serialize every sqlite3_malloc across all connections
 * on one global mutex, which throttles the writer whenever readers are busy. This only
 * takes effect if SQLite has not been initialized in the process yet. */
static pthread_once_t g_sqlite_tuned = PTHREAD_ONCE_INIT;
static void tune_sqlite(void) { (void)sqlite3_config(SQLITE_CONFIG_MEMSTATUS, 0); }

int32_t borg_store_open(const char *db_path, const char *search_db_path, const char *blob_dir,
                        int32_t reader_count, BorgStore **out_store) {
    clear_last_error();
    if (!out_store) return BORG_ERR_INVALID;
    *out_store = NULL;
    bool mem = valid_text(db_path) && strcmp(db_path, ":memory:") == 0;
    bool fts = valid_text(search_db_path);
    if (!valid_text(db_path) || !valid_text(blob_dir) || reader_count > MAX_READERS ||
        (fts && !mem && strcmp(db_path, search_db_path) == 0))
        return BORG_ERR_INVALID;
    if (reader_count <= 0) reader_count = mem ? 2 : 8;
    pthread_once(&g_sqlite_tuned, tune_sqlite);
    BorgStore *st = calloc(1, sizeof *st);
    if (!st) return BORG_ERR_NOMEM;
    st->fts_enabled = fts;
    if (mem) {
        uint64_t id = atomic_fetch_add(&g_mem_store_seq, 1) + 1;
        char juri[96], suri[96];
        snprintf(juri, sizeof juri, "file:borg_mem_j_%llu?mode=memory&cache=shared", (unsigned long long)id);
        snprintf(suri, sizeof suri, "file:borg_mem_s_%llu?mode=memory&cache=shared", (unsigned long long)id);
        atomic_store(&st->memory_only, true);
        st->started_memory_only = true;
        atomic_store(&st->mem_blobs_active, true);
        atomic_store(&st->degraded, true);
        st->db_path = strdup(juri);
        st->search_path = fts ? strdup(suri) : NULL;
        st->blob_dir = strdup(":memory:");
    } else {
        st->db_path = strdup(db_path);
        st->search_path = fts ? strdup(search_db_path) : NULL;
        st->blob_dir = strdup(blob_dir);
    }
    int32_t e = (st->db_path && (!fts || st->search_path) && st->blob_dir)
                    ? store_init(st, reader_count)
                    : BORG_ERR_NOMEM;
    if (e != BORG_OK) {
        store_destroy(st);
        return e;
    }
    *out_store = st;
    return BORG_OK;
}

void borg_store_close(BorgStore *st) {
    if (st) store_destroy(st);
}

const char *borg_store_strerror(int32_t code) {
    switch (code) {
    case BORG_OK: return "ok";
    case BORG_OK_MORE: return "ok, more rows available";
    case BORG_ERR_INVALID: return "invalid argument";
    case BORG_ERR_NOMEM: return "out of memory";
    case BORG_ERR_IO: return "I/O error";
    case BORG_ERR_SQLITE: return "sqlite error";
    case BORG_ERR_NOT_FOUND: return "not found";
    case BORG_ERR_CONFLICT: return "conflict";
    case BORG_ERR_FENCED: return "lease fenced";
    case BORG_ERR_BUFFER_TOO_SMALL: return "buffer too small";
    case BORG_ERR_CORRUPT: return "corrupt data";
    case BORG_ERR_CLOSED: return "store closed";
    case BORG_ERR_STATE: return "invalid state transition";
    case BORG_ERR_BUSY: return "database busy";
    case BORG_ERR_CONSTRAINT: return "constraint violation";
    case BORG_ERR_TIMEOUT: return "timeout";
    case BORG_ERR_DISK_FULL: return "disk full";
    default: return "unknown error";
    }
}

int32_t borg_store_stats(BorgStore *st, BorgStoreStats *out) {
    if (!st || !out) return BORG_ERR_INVALID;
    out->batches = atomic_load(&st->st_batches);
    out->ops = atomic_load(&st->st_ops);
    out->barrier_batches = atomic_load(&st->st_barrier_batches);
    out->max_batch = atomic_load(&st->st_max_batch);
    out->busy_errors = atomic_load(&st->st_busy);
    out->checkpoints = atomic_load(&st->st_checkpoints);
    out->fts_rows_indexed = atomic_load(&st->st_fts_rows);
    out->fts_errors = atomic_load(&st->st_fts_errors);
    pthread_mutex_lock(&st->bg_mu);
    out->fts_catalog_cursor = st->fts_cursor;
    pthread_mutex_unlock(&st->bg_mu);
    return BORG_OK;
}

int32_t borg_store_is_degraded(const BorgStore *st) {
    if (!st) return 0;
    return atomic_load(&st->degraded) ? 1 : 0;
}

int32_t borg_store_is_disk_full(const BorgStore *st) {
    if (!st) return 0;
    return atomic_load(&st->degraded_disk_full) ? 1 : 0;
}

int32_t borg_store_degraded_reason(BorgStore *st, char *out_buf, size_t out_cap, size_t *out_len) {
    if (!st || (!out_buf && out_cap)) return BORG_ERR_INVALID;
    pthread_mutex_lock(&st->err_mu);
    size_t len = strlen(st->degraded_reason);
    size_t copied = len;
    if (out_buf && out_cap > 0) {
        copied = len < out_cap - 1 ? len : out_cap - 1;
        if (copied) memcpy(out_buf, st->degraded_reason, copied);
        out_buf[copied] = '\0';
    }
    pthread_mutex_unlock(&st->err_mu);
    if (out_len) *out_len = out_cap > 0 ? copied : len;
    return BORG_OK;
}

const char *borg_store_last_error(void) { return g_last_error; }

static void fill_result(BorgCommitResult *out, uint64_t seq, int32_t status, bool dup) {
    if (!out) return;
    memset(out, 0, sizeof *out);
    out->seq = seq;
    out->status = status;
    out->duplicate = dup ? 1 : 0;
}

/* ------------------------------------------------------------------------------------ */
/* Sessions                                                                             */

static int32_t session_write(BorgStore *st, OpFn fn, SessionArg *a, uint64_t *out_catalog) {
    int32_t e = submit(st, fn, NULL, a, 0);
    if (e == BORG_OK && out_catalog) *out_catalog = a->catalog;
    return e;
}

int32_t borg_store_upsert_session(BorgStore *st, const char *session_id, const char *parent,
                                  const char *team_path, const char *cwd, const char *provider,
                                  const char *model, uint64_t *out_catalog_seq) {
    if (!st || !valid_id(session_id) || (parent && !valid_id(parent)) || !valid_text(team_path) ||
        !valid_text(cwd) || !valid_text(provider) || !valid_text(model))
        return BORG_ERR_INVALID;
    SessionArg a = {.sid = session_id, .parent = parent, .team = team_path, .cwd = cwd,
                    .provider = provider, .model = model};
    return session_write(st, op_session_upsert, &a, out_catalog_seq);
}

int32_t borg_store_set_session_phase(BorgStore *st, const char *session_id, const char *phase,
                                     uint64_t *out_catalog_seq) {
    if (!st || !valid_id(session_id) || !one_of(phase, PHASES)) return BORG_ERR_INVALID;
    SessionArg a = {.sid = session_id, .phase = phase};
    return session_write(st, op_session_phase, &a, out_catalog_seq);
}

int32_t borg_store_set_session_title(BorgStore *st, const char *session_id, const char *title,
                                     int32_t user_set, uint64_t *out_catalog_seq) {
    if (!st || !valid_id(session_id) || !title) return BORG_ERR_INVALID;
    SessionArg a = {.sid = session_id, .title = title, .user_set = user_set != 0};
    return session_write(st, op_session_title, &a, out_catalog_seq);
}

int32_t borg_store_set_session_model(BorgStore *st, const char *session_id, const char *provider,
                                     const char *model, uint64_t *out_catalog_seq) {
    if (!st || !valid_id(session_id) || !valid_text(provider) || !valid_text(model))
        return BORG_ERR_INVALID;
    SessionArg a = {.sid = session_id, .provider = provider, .model = model};
    return session_write(st, op_session_model, &a, out_catalog_seq);
}

int32_t borg_store_save_snapshot(BorgStore *st, const char *session_id, uint64_t snapshot_seq,
                                 const uint8_t *snapshot, size_t snapshot_len,
                                 uint64_t *out_catalog_seq) {
    if (!st || !valid_id(session_id) || (!snapshot && snapshot_len) || snapshot_seq > INT64_MAX)
        return BORG_ERR_INVALID;
    size_t bound = ZSTD_compressBound(snapshot_len);
    uint8_t *z = malloc(bound ? bound : 1);
    if (!z) return BORG_ERR_NOMEM;
    size_t zn = ZSTD_compress(z, bound, snapshot ? (const void *)snapshot : "", snapshot_len, ZSTD_LEVEL);
    if (ZSTD_isError(zn)) {
        free(z);
        return BORG_ERR_IO;
    }
    SessionArg a = {.sid = session_id, .snap_seq = snapshot_seq, .snap = z, .snap_len = zn};
    int32_t e = session_write(st, op_session_snapshot, &a, out_catalog_seq);
    free(z);
    return e;
}

int32_t borg_store_get_snapshot(BorgStore *st, const char *session_id, uint64_t *out_snapshot_seq,
                                uint8_t *out_buf, size_t out_cap, size_t *out_len) {
    if (!st || !valid_id(session_id) || !out_len || (!out_buf && out_cap)) return BORG_ERR_INVALID;
    int slot = pool_acquire(&st->jpool);
    sqlite3_stmt *s;
    int32_t e = pool_stmt(st, &st->jpool, slot, R_SNAPSHOT, &s);
    if (e == BORG_OK) {
        bind_text(s, 1, session_id);
        e = row(st, s);
        if (e == BORG_OK) {
            const void *z = sqlite3_column_blob(s, 1);
            size_t zn = (size_t)sqlite3_column_bytes(s, 1);
            if (sqlite3_column_type(s, 1) == SQLITE_NULL) {
                e = BORG_ERR_NOT_FOUND;
            } else {
                unsigned long long raw = ZSTD_getFrameContentSize(z, zn);
                if (raw == ZSTD_CONTENTSIZE_ERROR || raw == ZSTD_CONTENTSIZE_UNKNOWN) {
                    e = BORG_ERR_CORRUPT;
                } else if (raw > out_cap) {
                    *out_len = (size_t)raw;
                    e = BORG_ERR_BUFFER_TOO_SMALL;
                } else {
                    size_t got = ZSTD_decompress(out_buf ? (void *)out_buf : (void *)"", (size_t)raw, z, zn);
                    if (ZSTD_isError(got) || got != raw) {
                        e = BORG_ERR_CORRUPT;
                    } else {
                        *out_len = got;
                        if (out_snapshot_seq) *out_snapshot_seq = (uint64_t)sqlite3_column_int64(s, 0);
                    }
                }
            }
            sqlite3_reset(s);
        }
        sqlite3_clear_bindings(s);
    }
    pool_release(&st->jpool, slot);
    return e;
}

int32_t borg_store_bump_catalog_seq(BorgStore *st, const char *session_id, uint64_t *out_catalog_seq) {
    if (!st || !valid_id(session_id)) return BORG_ERR_INVALID;
    SessionArg a = {.sid = session_id};
    return session_write(st, op_session_bump, &a, out_catalog_seq);
}

static int32_t single_record(int32_t e, uint32_t count) {
    if (e == BORG_OK && count == 0) return BORG_ERR_NOT_FOUND;
    return e;
}

int32_t borg_store_get_session(BorgStore *st, const char *session_id, uint8_t *out_buf,
                               size_t out_cap, size_t *out_len) {
    if (!st || !valid_id(session_id) || !out_len || (!out_buf && out_cap)) return BORG_ERR_INVALID;
    uint32_t count = 0;
    int32_t e = pool_query(st, &st->jpool, R_SESSION, SESSION_FMT, false, 0, 0, out_buf, out_cap,
                           out_len, &count, "t", session_id);
    return single_record(e, count);
}

static int32_t op_session_delete(BorgStore *st, void *arg) {
    const char *sid = (const char *)arg;
    int32_t e = exec_sql(st, st->wdb,
        "CREATE TEMP TABLE IF NOT EXISTS _del_sids(id TEXT PRIMARY KEY); DELETE FROM _del_sids;");
    if (e != BORG_OK) return e;
    sqlite3_stmt *s = NULL;
    int rc = sqlite3_prepare_v2(st->wdb,
        "INSERT OR IGNORE INTO _del_sids(id) "
        "WITH RECURSIVE tree(id) AS ("
        " SELECT session_id FROM sessions WHERE session_id=?1 "
        " UNION ALL "
        " SELECT s.session_id FROM sessions s JOIN tree t ON s.parent_session_id=t.id"
        ") SELECT id FROM tree",
        -1, &s, NULL);
    if (rc != SQLITE_OK) return map_rc(st, rc);
    bind_text(s, 1, sid);
    rc = sqlite3_step(s);
    e = (rc == SQLITE_DONE) ? BORG_OK : map_rc(st, rc);
    sqlite3_finalize(s);
    if (e != BORG_OK) return e;
    static const char *const STMTS[] = {
        "DELETE FROM events WHERE session_id IN (SELECT id FROM _del_sids)",
        "DELETE FROM commands WHERE session_id IN (SELECT id FROM _del_sids)",
        "DELETE FROM effects WHERE session_id IN (SELECT id FROM _del_sids)",
        "DELETE FROM undo_checkpoints WHERE session_id IN (SELECT id FROM _del_sids)",
        "DELETE FROM plan_items WHERE session_id IN (SELECT id FROM _del_sids)",
        "DELETE FROM session_attention WHERE session_id IN (SELECT id FROM _del_sids)",
        "UPDATE sessions SET parent_session_id=NULL WHERE session_id IN (SELECT id FROM _del_sids)",
        "DELETE FROM sessions WHERE session_id IN (SELECT id FROM _del_sids)",
    };
    int deleted = 0;
    for (size_t i = 0; i < sizeof(STMTS) / sizeof(STMTS[0]); i++) {
        e = exec_sql(st, st->wdb, STMTS[i]);
        if (e != BORG_OK) return e;
        if (i == (sizeof(STMTS) / sizeof(STMTS[0])) - 1) deleted = sqlite3_changes(st->wdb);
    }
    exec_sql(st, st->wdb, "DELETE FROM _del_sids");
    return deleted > 0 ? BORG_OK : BORG_ERR_NOT_FOUND;
}

int32_t borg_store_delete_session(BorgStore *st, const char *session_id) {
    if (!st || !valid_id(session_id)) return BORG_ERR_INVALID;
    return submit(st, op_session_delete, NULL, (void *)session_id, 0);
}

int32_t borg_store_list_sessions(BorgStore *st, uint64_t after_catalog_seq, uint32_t max_rows,
                                 uint8_t *out_buf, size_t out_cap, size_t *out_len,
                                 uint32_t *out_count) {
    if (!st || !out_len || !out_count || (!out_buf && out_cap) || after_catalog_seq > INT64_MAX)
        return BORG_ERR_INVALID;
    int64_t limit = max_rows ? (int64_t)max_rows + 1 : -1;
    return pool_query(st, &st->jpool, R_SESSIONS, SESSION_FMT, true, max_rows, 0, out_buf, out_cap,
                      out_len, out_count, "ii", (int64_t)after_catalog_seq, limit);
}

/* ------------------------------------------------------------------------------------ */
/* Events and commands                                                                  */

static bool barrier_kind(uint32_t kind) {
    return kind == BORG_EV_COMMAND_COMMIT || kind == BORG_EV_EFFECT_INTENT ||
           kind == BORG_EV_EFFECT_OUTCOME || kind == BORG_EV_UNDO_CHECKPOINT;
}

int32_t borg_store_append_event(BorgStore *st, const char *session_id, uint32_t kind,
                                const char *turn_id, const uint8_t *payload, size_t payload_len,
                                int32_t durable_barrier, BorgCommitResult *out) {
    if (!st || !valid_id(session_id) || (turn_id && !valid_id(turn_id)) || (!payload && payload_len))
        return BORG_ERR_INVALID;
    EventArg a = {.sid = session_id, .turn = turn_id, .kind = kind, .p = payload, .n = payload_len};
    int32_t e = submit_ex(st, op_event, NULL, &a, durable_barrier || barrier_kind(kind), true);
    if (e == BORG_OK) fill_result(out, a.seq, 0, false);
    return e;
}

int32_t borg_store_read_events(BorgStore *st, const char *session_id, uint64_t after_seq,
                               uint32_t max_rows, uint32_t max_bytes, uint8_t *out_buf,
                               size_t out_cap, size_t *out_len, uint32_t *out_count) {
    if (!st || !valid_id(session_id) || !out_len || !out_count || (!out_buf && out_cap) ||
        after_seq > INT64_MAX)
        return BORG_ERR_INVALID;
    int64_t limit = max_rows ? (int64_t)max_rows + 1 : -1;
    return pool_query(st, &st->jpool, R_EVENTS, "QIqSB", true, max_rows, max_bytes, out_buf, out_cap,
                      out_len, out_count, "tii", session_id, (int64_t)after_seq, limit);
}

int32_t borg_store_read_event_kinds(BorgStore *st, const char *session_id, uint64_t after_seq,
                                    uint32_t kind_a, uint32_t kind_b, uint32_t max_rows,
                                    uint8_t *out_buf, size_t out_cap, size_t *out_len,
                                    uint32_t *out_count) {
    if (!st || !valid_id(session_id) || !out_len || !out_count || (!out_buf && out_cap) ||
        after_seq > INT64_MAX)
        return BORG_ERR_INVALID;
    int64_t limit = max_rows ? (int64_t)max_rows + 1 : -1;
    int stmt_id = (kind_a >= 41 && kind_b >= 41) ? R_EVENT_KINDS_META : R_EVENT_KINDS;
    return pool_query(st, &st->jpool, stmt_id, "QIqSB", true, max_rows, 0, out_buf, out_cap,
                      out_len, out_count, "tiiii", session_id, (int64_t)after_seq,
                      (int64_t)kind_a, (int64_t)kind_b, limit);
}

int32_t borg_store_commit_command(BorgStore *st, const char *idempotency_key, const char *session_id,
                                  uint32_t event_kind, const char *turn_id, const uint8_t *payload,
                                  size_t payload_len, int32_t status, const uint8_t *reply,
                                  size_t reply_len, BorgCommitResult *out, uint8_t *out_reply,
                                  size_t out_reply_cap, size_t *out_reply_len) {
    if (!st || !valid_id(idempotency_key) || !valid_id(session_id) || (turn_id && !valid_id(turn_id)) ||
        (!payload && payload_len) || (!reply && reply_len) || (!out_reply && out_reply_cap))
        return BORG_ERR_INVALID;
    CmdArg a = {.key = idempotency_key, .sid = session_id, .turn = turn_id, .kind = event_kind,
                .p = payload, .n = payload_len, .status = status, .reply = reply,
                .reply_len = reply_len, .out_reply = out_reply, .out_cap = out_reply_cap};
    int32_t e = submit(st, op_command, NULL, &a, 1);
    if (e == BORG_OK) {
        fill_result(out, a.seq, a.out_status, a.dup);
        if (out_reply_len) *out_reply_len = a.out_reply_len;
    }
    return e;
}

/* ------------------------------------------------------------------------------------ */
/* Effects                                                                              */

int32_t borg_store_effect_intent(BorgStore *st, const char *effect_id, const char *session_id,
                                 const char *turn_id, const char *tool_name, const char *replay_class,
                                 const uint8_t *intent_payload, size_t intent_len,
                                 const uint8_t *pre_snapshot, size_t pre_snapshot_len,
                                 BorgCommitResult *out) {
    if (!st || !valid_id(effect_id) || !valid_id(session_id) || !valid_id(turn_id) ||
        !valid_text(tool_name) || !one_of(replay_class, REPLAY_CLASSES) ||
        (!intent_payload && intent_len) || (!pre_snapshot && pre_snapshot_len))
        return BORG_ERR_INVALID;
    EffectArg a = {.effect_id = effect_id, .sid = session_id, .turn = turn_id, .tool = tool_name,
                   .replay_class = replay_class, .payload = intent_payload, .payload_len = intent_len,
                   .snap = pre_snapshot, .snap_len = pre_snapshot_len};
    int32_t e = submit(st, op_effect_intent, NULL, &a, 1);
    if (e == BORG_OK) fill_result(out, a.seq, 0, a.dup);
    return e;
}

int32_t borg_store_effect_executing(BorgStore *st, const char *effect_id, int32_t child_pid,
                                    uint64_t child_start_ticks, const char *child_boot_id,
                                    BorgCommitResult *out) {
    if (!st || !valid_id(effect_id) || child_pid < 0 || child_start_ticks > INT64_MAX ||
        (child_boot_id && !valid_id(child_boot_id)))
        return BORG_ERR_INVALID;
    /* Not a barrier: after power loss the child is gone and boot_id differs anyway. */
    EffectArg a = {.effect_id = effect_id, .pid = child_pid, .ticks = child_start_ticks,
                   .boot_id = child_boot_id};
    int32_t e = submit(st, op_effect_executing, NULL, &a, 0);
    if (e == BORG_OK) fill_result(out, a.seq, 0, false);
    return e;
}

int32_t borg_store_effect_settle(BorgStore *st, const char *effect_id, const char *new_state,
                                 const uint8_t *post_snapshot, size_t post_snapshot_len,
                                 const uint8_t *outcome_payload, size_t outcome_len,
                                 BorgCommitResult *out) {
    static const char *const SETTLE_STATES[] = {"settled", "in_doubt", NULL};
    if (!st || !valid_id(effect_id) || !one_of(new_state, SETTLE_STATES) ||
        (!post_snapshot && post_snapshot_len) || (!outcome_payload && outcome_len))
        return BORG_ERR_INVALID;
    EffectArg a = {.effect_id = effect_id, .new_state = new_state, .snap = post_snapshot,
                   .snap_len = post_snapshot_len, .payload = outcome_payload, .payload_len = outcome_len};
    int32_t e = submit(st, op_effect_settle, NULL, &a, 1);
    if (e == BORG_OK) fill_result(out, a.seq, 0, a.dup);
    return e;
}

int32_t borg_store_recover_inflight(BorgStore *st, const char *session_id, uint8_t *out_buf,
                                    size_t out_cap, size_t *out_len, uint32_t *out_count) {
    if (!st || (session_id && !valid_id(session_id)) || !out_len || !out_count || (!out_buf && out_cap))
        return BORG_ERR_INVALID;
    if (session_id)
        return pool_query(st, &st->jpool, R_INFLIGHT_SESSION, EFFECT_FMT, false, 0, 0, out_buf, out_cap,
                          out_len, out_count, "t", session_id);
    return pool_query(st, &st->jpool, R_INFLIGHT_ALL, EFFECT_FMT, false, 0, 0, out_buf, out_cap,
                      out_len, out_count, "");
}

#if defined(_WIN32)
/* Use the boot session GUID, not wall time minus uptime (which drifts between calls).
 * Older NT implementations may expose only SystemTimeOfDayInformation's boot FILETIME. */
static int32_t windows_boot_id(char out[37]) {
    typedef LONG (NTAPI *QueryInfo)(ULONG, PVOID, ULONG, PULONG);
    QueryInfo query = (QueryInfo)(void *)GetProcAddress(GetModuleHandleW(L"ntdll.dll"),
                                                        "NtQuerySystemInformation");
    if (!query) return BORG_ERR_IO;
    struct { GUID id; ULONG firmware; ULONGLONG flags; } boot;
    ULONG size;
    if (query(90 /* SystemBootEnvironmentInformation */, &boot, sizeof boot, &size) >= 0 &&
        size >= sizeof(GUID)) {
        const BYTE *p = boot.id.Data4;
        snprintf(out, 37, "%08lx-%04x-%04x-%02x%02x-%02x%02x%02x%02x%02x%02x",
                 boot.id.Data1, boot.id.Data2, boot.id.Data3,
                 p[0], p[1], p[2], p[3], p[4], p[5], p[6], p[7]);
    } else {
        ULONGLONG times[6];
        if (query(3, times, sizeof times, &size) < 0 || size < sizeof times[0] || !times[0])
            return BORG_ERR_IO;
        snprintf(out, 37, "00000000-0000-0000-%04x-%012llx", (unsigned)(times[0] >> 48),
                 times[0] & 0xffffffffffffull);
    }
    return BORG_OK;
}
#elif !defined(__APPLE__)
static int read_small_file(const char *path, char *buf, size_t cap) {
    int fd = open(path, O_RDONLY | O_CLOEXEC);
    if (fd < 0) return -1;
    ssize_t n = read(fd, buf, cap - 1);
    close(fd);
    if (n < 0) return -1;
    buf[n] = '\0';
    return (int)n;
}
#endif

int32_t borg_store_process_identity(int32_t pid, uint64_t *out_start_ticks, char out_boot_id[37]) {
    if (pid <= 0 || !out_start_ticks || !out_boot_id) return BORG_ERR_INVALID;
#if defined(_WIN32)
    HANDLE process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE, FALSE, (DWORD)pid);
    if (!process) return GetLastError() == ERROR_INVALID_PARAMETER ? BORG_ERR_NOT_FOUND : BORG_ERR_IO;
    FILETIME start, end, kernel, user;
    BOOL ok = GetProcessTimes(process, &start, &end, &kernel, &user);
    DWORD state = WaitForSingleObject(process, 0);
    CloseHandle(process);
    if (state == WAIT_OBJECT_0) return BORG_ERR_NOT_FOUND;
    if (!ok || state != WAIT_TIMEOUT) return BORG_ERR_IO;
    *out_start_ticks = ((uint64_t)start.dwHighDateTime << 32) | start.dwLowDateTime;
    return windows_boot_id(out_boot_id);
#elif defined(__APPLE__)
    int mib[] = {CTL_KERN, KERN_PROC, KERN_PROC_PID, pid};
    struct kinfo_proc proc;
    size_t len = sizeof proc;
    if (sysctl(mib, 4, &proc, &len, NULL, 0) != 0)
        return errno == ESRCH ? BORG_ERR_NOT_FOUND : BORG_ERR_IO;
    if (!len) return BORG_ERR_NOT_FOUND;
    if (len != sizeof proc) return BORG_ERR_IO;
    if (proc.kp_proc.p_stat == SZOMB) return BORG_ERR_NOT_FOUND;
    struct timeval start = proc.kp_proc.p_starttime;
    len = 37;
    if (sysctlbyname("kern.bootsessionuuid", out_boot_id, &len, NULL, 0) != 0 || len < 36)
        return BORG_ERR_IO;
    out_boot_id[36] = '\0';
    *out_start_ticks = (uint64_t)start.tv_sec * 1000000 + start.tv_usec;
    return BORG_OK;
#else
    char path[64], buf[1024];
    snprintf(path, sizeof path, "/proc/%d/stat", (int)pid);
    if (read_small_file(path, buf, sizeof buf) < 0) return BORG_ERR_NOT_FOUND;
    char *p = strrchr(buf, ')');
    if (!p) return BORG_ERR_IO;
    p++;
    /* Fields after "comm)": state is field 3, starttime field 22. */
    char state = 0;
    unsigned long long ticks = 0;
    char *save = NULL;
    int field = 3;
    for (char *tok = strtok_r(p, " ", &save); tok; tok = strtok_r(NULL, " ", &save), field++) {
        if (field == 3) state = tok[0];
        if (field == 22) {
            ticks = strtoull(tok, NULL, 10);
            break;
        }
    }
    if (field != 22) return BORG_ERR_IO;
    if (state == 'Z' || state == 'X' || state == 'x') return BORG_ERR_NOT_FOUND;
    char boot[64];
    if (read_small_file("/proc/sys/kernel/random/boot_id", boot, sizeof boot) < 36) return BORG_ERR_IO;
    memcpy(out_boot_id, boot, 36);
    out_boot_id[36] = '\0';
    *out_start_ticks = ticks;
    return BORG_OK;
#endif
}

/* ------------------------------------------------------------------------------------ */
/* Hashing and atomic file I/O                                                          */

static void hex_digest(const unsigned char *d, char out[65]) {
    static const char hx[] = "0123456789abcdef";
    for (int i = 0; i < 32; i++) {
        out[2 * i] = hx[d[i] >> 4];
        out[2 * i + 1] = hx[d[i] & 15];
    }
    out[64] = '\0';
}

static int32_t sha256_hex(const void *data, size_t len, char out[65]) {
    unsigned char d[EVP_MAX_MD_SIZE];
    unsigned int dl = 0;
    if (EVP_Digest(len ? data : "", len, d, &dl, EVP_sha256(), NULL) != 1 || dl != 32) return BORG_ERR_IO;
    hex_digest(d, out);
    return BORG_OK;
}

/* Streams path through SHA-256. *exists=0 (and BORG_OK) when the file is missing. */
static int32_t file_sha256(const char *path, char out[65], bool *exists, mode_t *mode) {
    *exists = false;
    out[0] = '\0';
    int fd = open_read(path);
    if (fd < 0) return errno == ENOENT ? BORG_OK : BORG_ERR_IO;
    FileStat sb;
    if (file_fstat(fd, &sb) != 0 || !S_ISREG(sb.st_mode)) {
        close(fd);
        return BORG_ERR_IO;
    }
    if (mode) *mode = sb.st_mode & 07777;
    EVP_MD_CTX *ctx = EVP_MD_CTX_new();
    int32_t e = ctx && EVP_DigestInit_ex(ctx, EVP_sha256(), NULL) == 1 ? BORG_OK : BORG_ERR_NOMEM;
    uint8_t buf[65536];
    while (e == BORG_OK) {
        ssize_t n = read(fd, buf, sizeof buf);
        if (n < 0 && errno == EINTR) continue;
        if (n < 0) e = BORG_ERR_IO;
        if (n <= 0) break;
        if (EVP_DigestUpdate(ctx, buf, (size_t)n) != 1) e = BORG_ERR_IO;
    }
    unsigned char d[EVP_MAX_MD_SIZE];
    unsigned int dl = 0;
    if (e == BORG_OK && (EVP_DigestFinal_ex(ctx, d, &dl) != 1 || dl != 32)) e = BORG_ERR_IO;
    EVP_MD_CTX_free(ctx);
    close(fd);
    if (e == BORG_OK) {
        hex_digest(d, out);
        *exists = true;
    }
    return e;
}

static int32_t read_all(const char *path, uint8_t **out, size_t *out_len) {
    int fd = open_read(path);
    if (fd < 0) return errno == ENOENT ? BORG_ERR_NOT_FOUND : BORG_ERR_IO;
    FileStat sb;
    if (file_fstat(fd, &sb) != 0) {
        close(fd);
        return BORG_ERR_IO;
    }
    size_t n = (size_t)sb.st_size, off = 0;
    uint8_t *buf = malloc(n ? n : 1);
    if (!buf) {
        close(fd);
        return BORG_ERR_NOMEM;
    }
    while (off < n) {
        ssize_t r = read(fd, buf + off, n - off > INT_MAX ? INT_MAX : n - off);
        if (r < 0 && errno == EINTR) continue;
        if (r <= 0) break;
        off += (size_t)r;
    }
    close(fd);
    if (off != n) {
        free(buf);
        return BORG_ERR_IO;
    }
    *out = buf;
    *out_len = n;
    return BORG_OK;
}

#ifdef _WIN32
/* Write a sibling with exclusive creation. Windows has no directory fsync;
 * flush file data before a same-volume write-through rename. */
static int32_t write_atomic(const char *path, const void *data, size_t len, mode_t mode) {
    wchar_t final[STORE_PATH_MAX], tmp[STORE_PATH_MAX];
    if (wide_path(path, final)) return BORG_ERR_INVALID;
    uint64_t nonce;
    if (RAND_bytes((unsigned char *)&nonce, sizeof nonce) != 1) return BORG_ERR_IO;
    if (swprintf(tmp, STORE_PATH_MAX, L"%ls.borg-tmp.%016llx", final,
                 (unsigned long long)nonce) < 0) return BORG_ERR_INVALID;
    int fd = _wopen(tmp, _O_WRONLY | _O_CREAT | _O_EXCL | _O_BINARY | _O_NOINHERIT,
                    _S_IREAD | _S_IWRITE);
    if (fd < 0) return errno_is_disk_full(errno) ? BORG_ERR_DISK_FULL : BORG_ERR_IO;
    const uint8_t *p = data;
    int err = 0;
    while (len) {
        int n = _write(fd, p, len > INT_MAX ? INT_MAX : (unsigned)len);
        if (n <= 0) {
            err = n < 0 ? errno : EIO;
            break;
        }
        p += n;
        len -= n;
    }
    if (!err && _commit(fd)) err = errno;
    if (_close(fd) && !err) err = errno;
    if (!err && !(mode & 0222) && _wchmod(tmp, _S_IREAD)) err = errno;
    if (!err && MoveFileExW(tmp, final, MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH))
        return BORG_OK;
    if (!err) {
        DWORD code = GetLastError();
        err = code == ERROR_DISK_FULL ? ENOSPC : code == ERROR_ACCESS_DENIED ? EACCES : EIO;
    }
    if (!(mode & 0222)) _wchmod(tmp, _S_IREAD | _S_IWRITE);
    _wunlink(tmp);
    errno = err;
    return errno_is_disk_full(err) ? BORG_ERR_DISK_FULL : BORG_ERR_IO;
}
#else
static int fsync_dir(const char *dir) {
    int fd = open(dir, O_RDONLY | O_DIRECTORY | O_CLOEXEC);
    if (fd < 0) return -1;
    int rc = fsync(fd);
    int saved = errno;
    close(fd);
    errno = saved;
    return rc;
}

static void dir_of(const char *path, char *out, size_t cap) {
    const char *slash = strrchr(path, '/');
    if (!slash) snprintf(out, cap, ".");
    else if (slash == path) snprintf(out, cap, "/");
    else snprintf(out, cap, "%.*s", (int)(slash - path), path);
}

static int sync_data(int fd) {
#ifdef __APPLE__
    if (fcntl(fd, F_FULLFSYNC) == 0) return 0;
    return fsync(fd);
#else
    return fdatasync(fd);
#endif
}

static int32_t write_atomic(const char *final_path, const void *data, size_t len, mode_t mode) {
    char dir[STORE_PATH_MAX], tmp[STORE_PATH_MAX];
    dir_of(final_path, dir, sizeof dir);
    const char *base = strrchr(final_path, '/');
    base = base ? base + 1 : final_path;
    if (snprintf(tmp, sizeof tmp, "%s/.%s.borg-tmp.XXXXXX", dir, base) >= (int)sizeof tmp)
        return BORG_ERR_INVALID;
    int fd = mkostemp(tmp, O_CLOEXEC);
    if (fd < 0) {
        int err = errno;
        return errno_is_disk_full(err) ? BORG_ERR_DISK_FULL : BORG_ERR_IO;
    }
    const uint8_t *p = data;
    size_t off = 0;
    int saved = 0;
    int32_t e = BORG_OK;
    while (off < len) {
        ssize_t w = write(fd, p + off, len - off);
        if (w < 0 && errno == EINTR) continue;
        if (w < 0) {
            saved = errno;
            e = errno_is_disk_full(saved) ? BORG_ERR_DISK_FULL : BORG_ERR_IO;
            break;
        }
        off += (size_t)w;
    }
    if (e == BORG_OK && (fchmod(fd, mode) != 0 || sync_data(fd) != 0)) {
        saved = errno;
        e = errno_is_disk_full(saved) ? BORG_ERR_DISK_FULL : BORG_ERR_IO;
    }
    if (close(fd) != 0 && e == BORG_OK) {
        saved = errno;
        e = errno_is_disk_full(saved) ? BORG_ERR_DISK_FULL : BORG_ERR_IO;
    }
    if (e == BORG_OK && rename(tmp, final_path) != 0) {
        saved = errno;
        e = errno_is_disk_full(saved) ? BORG_ERR_DISK_FULL : BORG_ERR_IO;
    }
    if (e != BORG_OK) {
        unlink(tmp);
        errno = saved;
        return e;
    }
    if (fsync_dir(dir) != 0) {
        int err = errno;
        return errno_is_disk_full(err) ? BORG_ERR_DISK_FULL : BORG_ERR_IO;
    }
    return BORG_OK;
}
#endif

/* ------------------------------------------------------------------------------------ */
/* Content-addressed blobs                                                              */

static bool precompressed_media(const char *m) {
    static const char *const raw[] = {"image/png", "image/jpeg", "image/webp", "image/gif", NULL};
    for (int i = 0; raw[i]; i++) {
        size_t n = strlen(raw[i]);
        if (strncasecmp(m, raw[i], n) == 0 && (m[n] == '\0' || m[n] == ';')) return true;
    }
    return false;
}

static int32_t blob_paths(BorgStore *st, const char *sha, char *zst, char *raw, bool create_dir) {
    char sub[STORE_PATH_MAX];
    if (snprintf(sub, sizeof sub, "%s/%.2s", st->blob_dir, sha) >= (int)sizeof sub) return BORG_ERR_INVALID;
    if (snprintf(zst, STORE_PATH_MAX, "%s/%s.zst", sub, sha) >= STORE_PATH_MAX) return BORG_ERR_INVALID;
    if (snprintf(raw, STORE_PATH_MAX, "%s/%s.raw", sub, sha) >= STORE_PATH_MAX) return BORG_ERR_INVALID;
    if (create_dir) {
        if (make_dir(sub) == 0) {
#ifndef _WIN32
            if (fsync_dir(st->blob_dir) != 0) {
                int err = errno;
                return errno_is_disk_full(err) ? BORG_ERR_DISK_FULL : BORG_ERR_IO;
            }
#endif
        } else if (errno != EEXIST) {
            int err = errno;
            return errno_is_disk_full(err) ? BORG_ERR_DISK_FULL : BORG_ERR_IO;
        }
    }
    return BORG_OK;
}

static bool disk_unwritable(int err) {
#ifdef EDQUOT
    if (err == EDQUOT) return true;
#endif
    return err == ENOSPC || err == EROFS || err == EACCES;
}

int32_t borg_store_put_blob(BorgStore *st, const uint8_t *data, size_t len, const char *media_type,
                            char out_sha256[65]) {
    if (!st || (!data && len) || !valid_text(media_type) || strlen(media_type) > 255 || !out_sha256)
        return BORG_ERR_INVALID;
    char sha[65];
    int32_t e = sha256_hex(data, len, sha);
    if (e != BORG_OK) return e;
    bool store_in_mem = atomic_load(&st->memory_only);
    bool blob_failover = false;
    bool blob_df = false;
    char blob_why[512] = "";
    if (!store_in_mem) {
        for (int attempt = 0; attempt < 4; attempt++) {
            BlobArg a = {.sha = sha, .media = media_type, .raw = len};
            if ((e = blob_paths(st, sha, a.path, a.alt_path, true)) != BORG_OK) {
                int berr = errno;
                if ((e == BORG_ERR_IO || e == BORG_ERR_DISK_FULL) && disk_unwritable(berr)) {
                    store_in_mem = true;
                    blob_failover = true;
                    blob_df = (e == BORG_ERR_DISK_FULL) || errno_is_disk_full(berr);
                    snprintf(blob_why, sizeof blob_why, "blob mkdir failed: %s (errno %d)",
                             strerror(berr), berr);
                    break;
                }
                return e;
            }
            FileStat sb;
            if (file_stat(a.path, &sb) == 0) {
                a.codec = BORG_CODEC_ZSTD;
                a.stored = (uint64_t)sb.st_size;
            } else if (file_stat(a.alt_path, &sb) == 0) {
                a.codec = BORG_CODEC_RAW;
                a.stored = (uint64_t)sb.st_size;
            } else {
                uint8_t *z = NULL;
                size_t zn = 0;
                if (!precompressed_media(media_type)) {
                    size_t bound = ZSTD_compressBound(len);
                    z = malloc(bound ? bound : 1);
                    if (!z) return BORG_ERR_NOMEM;
                    zn = ZSTD_compress(z, bound, data ? (const void *)data : "", len, ZSTD_LEVEL);
                    if (ZSTD_isError(zn) || zn >= len) { /* incompressible: keep raw */
                        free(z);
                        z = NULL;
                    }
                }
                a.codec = z ? BORG_CODEC_ZSTD : BORG_CODEC_RAW;
                a.stored = z ? zn : len;
                e = write_atomic(z ? a.path : a.alt_path, z ? (const void *)z : (const void *)data,
                                 (size_t)a.stored, 0600);
                int werr = errno;
                free(z);
                if (e != BORG_OK) {
                    if ((e == BORG_ERR_IO || e == BORG_ERR_DISK_FULL) &&
                        (disk_unwritable(werr) || werr == EFBIG)) {
                        store_in_mem = true;
                        blob_failover = true;
                        blob_df = (e == BORG_ERR_DISK_FULL) || errno_is_disk_full(werr);
                        snprintf(blob_why, sizeof blob_why, "blob write failed: %s (errno %d)",
                                 strerror(werr), werr);
                        break;
                    }
                    return e;
                }
            }
            if (a.codec == BORG_CODEC_RAW) { /* op_blob_put checks a.path */
                char tmp[STORE_PATH_MAX];
                memcpy(tmp, a.path, STORE_PATH_MAX);
                memcpy(a.path, a.alt_path, STORE_PATH_MAX);
                memcpy(a.alt_path, tmp, STORE_PATH_MAX);
            }
            e = submit(st, op_blob_put, NULL, &a, 0);
            if (e == BORG_RETRY_INTERNAL) continue;
            if (e == BORG_OK) memcpy(out_sha256, sha, 65);
            return e;
        }
        if (!store_in_mem) return BORG_ERR_IO;
    }
    pthread_mutex_lock(&st->mem_blob_mu);
    bool exists = false;
    for (MemBlob *b = st->mem_blobs; b; b = b->next) {
        if (strcmp(b->sha, sha) == 0) {
            exists = true;
            break;
        }
    }
    if (!exists) {
        MemBlob *nb = calloc(1, sizeof *nb);
        if (!nb) {
            pthread_mutex_unlock(&st->mem_blob_mu);
            return BORG_ERR_NOMEM;
        }
        if (len) {
            nb->data = malloc(len);
            if (!nb->data) {
                free(nb);
                pthread_mutex_unlock(&st->mem_blob_mu);
                return BORG_ERR_NOMEM;
            }
            memcpy(nb->data, data, len);
        }
        memcpy(nb->sha, sha, 65);
        nb->len = len;
        nb->next = st->mem_blobs;
        st->mem_blobs = nb;
    }
    pthread_mutex_unlock(&st->mem_blob_mu);
    atomic_store(&st->mem_blobs_active, true);
    if (blob_failover) {
        record_degraded(st, blob_df, blob_why);
    } else {
        atomic_store(&st->degraded, true);
    }
    BlobArg a = {.sha = sha, .media = media_type, .raw = len, .stored = len, .codec = BORG_CODEC_RAW, .in_mem = true};
    e = submit(st, op_blob_put, NULL, &a, 0);
    if (e == BORG_OK) memcpy(out_sha256, sha, 65);
    return e;
}

int32_t borg_store_get_blob(BorgStore *st, const char *sha256, uint8_t *out_buf, size_t out_cap,
                            size_t *out_len) {
    if (!st || !valid_sha_hex(sha256) || !out_len || (!out_buf && out_cap)) return BORG_ERR_INVALID;
    if (atomic_load(&st->mem_blobs_active)) {
        pthread_mutex_lock(&st->mem_blob_mu);
        MemBlob *found = NULL;
        for (MemBlob *b = st->mem_blobs; b; b = b->next) {
            if (strcmp(b->sha, sha256) == 0) {
                found = b;
                break;
            }
        }
        if (found) {
            *out_len = found->len;
            if (found->len > out_cap) {
                pthread_mutex_unlock(&st->mem_blob_mu);
                return BORG_ERR_BUFFER_TOO_SMALL;
            }
            if (found->len) memcpy(out_buf, found->data, found->len);
            pthread_mutex_unlock(&st->mem_blob_mu);
            return BORG_OK;
        }
        pthread_mutex_unlock(&st->mem_blob_mu);
        if (st->started_memory_only) return BORG_ERR_NOT_FOUND;
    }
    char zpath[STORE_PATH_MAX], rpath[STORE_PATH_MAX];
    int32_t e = blob_paths(st, sha256, zpath, rpath, false);
    if (e != BORG_OK) return e;
    uint8_t *file = NULL;
    size_t fn = 0;
    bool zstd = true;
    e = read_all(zpath, &file, &fn);
    if (e == BORG_ERR_NOT_FOUND) {
        zstd = false;
        e = read_all(rpath, &file, &fn);
    }
    if (e != BORG_OK) return e;
    size_t raw = fn;
    if (zstd) {
        unsigned long long cs = ZSTD_getFrameContentSize(file, fn);
        if (cs == ZSTD_CONTENTSIZE_ERROR || cs == ZSTD_CONTENTSIZE_UNKNOWN || cs > SIZE_MAX) {
            free(file);
            return BORG_ERR_CORRUPT;
        }
        raw = (size_t)cs;
    }
    *out_len = raw;
    if (raw > out_cap) {
        free(file);
        return BORG_ERR_BUFFER_TOO_SMALL;
    }
    if (zstd) {
        size_t got = ZSTD_decompress(out_buf ? (void *)out_buf : (void *)"", raw, file, fn);
        if (ZSTD_isError(got) || got != raw) e = BORG_ERR_CORRUPT;
    } else if (raw) {
        memcpy(out_buf, file, raw);
    }
    free(file);
    if (e != BORG_OK) return e;
    char actual[65];
    if ((e = sha256_hex(out_buf, raw, actual)) != BORG_OK) return e;
    return strcmp(actual, sha256) == 0 ? BORG_OK : BORG_ERR_CORRUPT;
}

int32_t borg_store_blob_info(BorgStore *st, const char *sha256, BorgBlobInfo *out) {
    if (!st || !valid_sha_hex(sha256) || !out) return BORG_ERR_INVALID;
    int slot = pool_acquire(&st->jpool);
    sqlite3_stmt *s;
    int32_t e = pool_stmt(st, &st->jpool, slot, R_BLOB_INFO, &s);
    if (e == BORG_OK) {
        bind_text(s, 1, sha256);
        e = row(st, s);
        if (e == BORG_OK) {
            memset(out, 0, sizeof *out);
            out->raw_size = (uint64_t)sqlite3_column_int64(s, 0);
            out->stored_size = (uint64_t)sqlite3_column_int64(s, 1);
            out->codec = sqlite3_column_int(s, 2);
            out->ref_count = (uint64_t)sqlite3_column_int64(s, 3);
            sqlite3_reset(s);
        }
        sqlite3_clear_bindings(s);
    }
    pool_release(&st->jpool, slot);
    return e;
}

int32_t borg_store_blob_unref(BorgStore *st, const char *sha256, uint64_t *out_ref_count) {
    if (!st || !valid_sha_hex(sha256)) return BORG_ERR_INVALID;
    BlobArg a = {.sha = sha256};
    int32_t e = BORG_OK;
    if (!atomic_load(&st->memory_only)) {
        e = blob_paths(st, sha256, a.path, a.alt_path, false);
        if (e != BORG_OK) return e;
    }
    e = submit(st, op_blob_unref, post_blob_unref, &a, 0);
    if (e == BORG_OK && out_ref_count) *out_ref_count = a.refs;
    return e;
}

/* Fetches a whole blob into a malloc'd buffer. */
static int32_t blob_fetch(BorgStore *st, const char *sha, uint8_t **out, size_t *out_len) {
    size_t need = 0;
    int32_t e = borg_store_get_blob(st, sha, NULL, 0, &need);
    if (e == BORG_OK) {
        *out = malloc(1);
        *out_len = 0;
        return *out ? BORG_OK : BORG_ERR_NOMEM;
    }
    if (e != BORG_ERR_BUFFER_TOO_SMALL) return e;
    uint8_t *buf = malloc(need);
    if (!buf) return BORG_ERR_NOMEM;
    e = borg_store_get_blob(st, sha, buf, need, out_len);
    if (e != BORG_OK) {
        free(buf);
        return e;
    }
    *out = buf;
    return BORG_OK;
}

/* ------------------------------------------------------------------------------------ */
/* Undo / redo                                                                          */

int32_t borg_store_save_undo_checkpoint(BorgStore *st, const char *session_id, const char *turn_id,
                                        const uint8_t *manifest, size_t manifest_len,
                                        uint64_t *out_checkpoint_id, BorgCommitResult *out) {
    if (!st || !valid_id(session_id) || !valid_id(turn_id) || (!manifest && manifest_len))
        return BORG_ERR_INVALID;
    UndoArg a = {.sid = session_id, .turn = turn_id, .manifest = manifest, .manifest_len = manifest_len};
    int32_t e = submit(st, op_undo_save, NULL, &a, 1);
    if (e == BORG_OK) {
        if (out_checkpoint_id) *out_checkpoint_id = a.id;
        fill_result(out, a.seq, 0, false);
    }
    return e;
}

int32_t borg_store_list_undo_checkpoints(BorgStore *st, const char *session_id, uint8_t *out_buf,
                                         size_t out_cap, size_t *out_len, uint32_t *out_count) {
    if (!st || !valid_id(session_id) || !out_len || !out_count || (!out_buf && out_cap))
        return BORG_ERR_INVALID;
    return pool_query(st, &st->jpool, R_UNDO_LIST, "QSQbB", false, 0, 0, out_buf, out_cap, out_len,
                      out_count, "t", session_id);
}

int32_t borg_store_mark_undo_state(BorgStore *st, const char *session_id, uint64_t checkpoint_id,
                                   int32_t active, BorgCommitResult *out) {
    if (!st || !valid_id(session_id) || (active != 0 && active != 1) || checkpoint_id > INT64_MAX)
        return BORG_ERR_INVALID;
    UndoArg a = {.sid = session_id, .id = checkpoint_id, .active = active};
    int32_t e = submit(st, op_undo_mark, NULL, &a, 1);
    if (e == BORG_OK) fill_result(out, a.seq, 0, false);
    return e;
}

int32_t borg_store_snapshot_file(BorgStore *st, const char *path, char out_sha256[65],
                                 uint8_t *out_existed, uint32_t *out_mode) {
    if (!st || !valid_text(path) || !out_sha256) return BORG_ERR_INVALID;
    uint8_t *data = NULL;
    size_t n = 0;
    int32_t e = read_all(path, &data, &n);
    if (e == BORG_ERR_NOT_FOUND) {
        out_sha256[0] = '\0';
        if (out_existed) *out_existed = 0;
        if (out_mode) *out_mode = 0;
        return BORG_OK;
    }
    if (e != BORG_OK) return e;
    FileStat sb;
    if (file_stat(path, &sb) != 0) {
        free(data);
        return BORG_ERR_IO;
    }
    e = borg_store_put_blob(st, data, n, "application/octet-stream", out_sha256);
    free(data);
    if (e != BORG_OK) return e;
    if (out_existed) *out_existed = 1;
    if (out_mode) *out_mode = (uint32_t)(sb.st_mode & 07777);
    return BORG_OK;
}

int32_t borg_store_restore_file_checked(BorgStore *st, const char *path, const char *expected,
                                        const char *restore, uint32_t mode, int32_t force,
                                        char out_current_sha256[65]) {
    if (!st || !valid_text(path) || (!sha_empty(expected) && !valid_sha_hex(expected)) ||
        (!sha_empty(restore) && !valid_sha_hex(restore)) || mode > 07777)
        return BORG_ERR_INVALID;
    char cur[65];
    bool exists;
    mode_t cur_mode = 0644;
    int32_t e = file_sha256(path, cur, &exists, &cur_mode);
    if (e != BORG_OK) return e;
    if (out_current_sha256) memcpy(out_current_sha256, cur, 65);
    bool matches = sha_empty(expected) ? !exists : (exists && strcmp(cur, expected) == 0);
    if (!matches && !force) return BORG_ERR_CONFLICT;

    if (sha_empty(restore)) {
        if (!exists) return BORG_OK;
        if (file_unlink(path) != 0 && errno != ENOENT) return BORG_ERR_IO;
#ifdef _WIN32
        return BORG_OK;
#else
        char dir[STORE_PATH_MAX];
        dir_of(path, dir, sizeof dir);
        return fsync_dir(dir) == 0 ? BORG_OK : BORG_ERR_IO;
#endif
    }
    if (exists && strcmp(cur, restore) == 0 && (mode == 0 || mode == (uint32_t)cur_mode)) return BORG_OK;
    uint8_t *data;
    size_t n;
    if ((e = blob_fetch(st, restore, &data, &n)) != BORG_OK) return e;
    e = write_atomic(path, data, n, mode ? (mode_t)mode : cur_mode);
    free(data);
    return e;
}

/* ------------------------------------------------------------------------------------ */
/* Plans, leases, devices                                                               */

int32_t borg_store_upsert_plan_item(BorgStore *st, const char *session_id, const char *item_id,
                                    int64_t position, const char *content, const char *status) {
    if (!st || !valid_id(session_id) || !valid_id(item_id) || !content || !one_of(status, PLAN_STATUSES))
        return BORG_ERR_INVALID;
    PlanArg a = {.sid = session_id, .item = item_id, .position = position, .content = content,
                 .status = status};
    return submit(st, op_plan_upsert, NULL, &a, 0);
}

int32_t borg_store_delete_plan_item(BorgStore *st, const char *session_id, const char *item_id) {
    if (!st || !valid_id(session_id) || !valid_id(item_id)) return BORG_ERR_INVALID;
    PlanArg a = {.sid = session_id, .item = item_id};
    return submit(st, op_plan_delete, NULL, &a, 0);
}

int32_t borg_store_list_plan_items(BorgStore *st, const char *session_id, uint8_t *out_buf,
                                   size_t out_cap, size_t *out_len, uint32_t *out_count) {
    if (!st || !valid_id(session_id) || !out_len || !out_count || (!out_buf && out_cap))
        return BORG_ERR_INVALID;
    return pool_query(st, &st->jpool, R_PLAN_LIST, "SqSSq", false, 0, 0, out_buf, out_cap, out_len,
                      out_count, "t", session_id);
}

int32_t borg_store_set_attention(BorgStore *st, const char *session_id, uint64_t unread_count,
                                 uint64_t last_response_ms, uint64_t last_read_ms,
                                 int32_t needs_attention, const char *attention_reason,
                                 uint64_t attention_set_ms) {
    if (!st || !valid_id(session_id)) return BORG_ERR_INVALID;
    AttentionArg a = {
        .sid = session_id,
        .unread_count = unread_count,
        .last_response_ms = last_response_ms,
        .last_read_ms = last_read_ms,
        .needs_attention = needs_attention ? 1 : 0,
        .reason = attention_reason ? attention_reason : "",
        .attention_set_ms = attention_set_ms,
    };
    return submit(st, op_attention_upsert, NULL, &a, 1);
}

int32_t borg_store_get_attention(BorgStore *st, const char *session_id, uint8_t *out_buf,
                                 size_t out_cap, size_t *out_len) {
    if (!st || !valid_id(session_id) || !out_len || (!out_buf && out_cap))
        return BORG_ERR_INVALID;
    uint32_t n = 0;
    return pool_query(st, &st->jpool, R_ATTENTION_GET, "SqqqbSqq", true, 0, 0, out_buf, out_cap,
                      out_len, &n, "t", session_id);
}

int32_t borg_store_list_attention(BorgStore *st, uint8_t *out_buf, size_t out_cap,
                                  size_t *out_len, uint32_t *out_count) {
    if (!st || !out_len || !out_count || (!out_buf && out_cap))
        return BORG_ERR_INVALID;
    return pool_query(st, &st->jpool, R_ATTENTION_LIST, "SqqqbSqq", false, 0, 0, out_buf, out_cap,
                      out_len, out_count, "");
}

int32_t borg_store_acquire_lease(BorgStore *st, const char *lease_key, const char *owner_id,
                                 uint64_t ttl_ms, uint64_t *out_fence_token, uint64_t *out_expires_ms) {
    if (!st || !valid_id(lease_key) || !valid_id(owner_id) || ttl_ms == 0) return BORG_ERR_INVALID;
    LeaseArg a = {.key = lease_key, .owner = owner_id, .ttl = ttl_ms, .mode = 0};
    int32_t e = submit(st, op_lease, NULL, &a, 1);
    if (e == BORG_OK) {
        if (out_fence_token) *out_fence_token = a.token;
        if (out_expires_ms) *out_expires_ms = a.expires;
    }
    return e;
}

int32_t borg_store_renew_lease(BorgStore *st, const char *lease_key, const char *owner_id,
                               uint64_t fence_token, uint64_t ttl_ms, uint64_t *out_expires_ms) {
    if (!st || !valid_id(lease_key) || !valid_id(owner_id) || ttl_ms == 0 || fence_token > INT64_MAX)
        return BORG_ERR_INVALID;
    LeaseArg a = {.key = lease_key, .owner = owner_id, .ttl = ttl_ms, .token = fence_token, .mode = 1};
    int32_t e = submit(st, op_lease, NULL, &a, 0);
    if (e == BORG_OK && out_expires_ms) *out_expires_ms = a.expires;
    return e;
}

int32_t borg_store_release_lease(BorgStore *st, const char *lease_key, const char *owner_id,
                                 uint64_t fence_token) {
    if (!st || !valid_id(lease_key) || !valid_id(owner_id) || fence_token > INT64_MAX)
        return BORG_ERR_INVALID;
    LeaseArg a = {.key = lease_key, .owner = owner_id, .token = fence_token, .mode = 2};
    return submit(st, op_lease, NULL, &a, 0);
}

int32_t borg_store_upsert_device(BorgStore *st, const char *device_id, const char *name, int32_t suite_id,
                                 const uint8_t *root_slh_pub, size_t root_slh_pub_len,
                                 const uint8_t *root_cert, size_t root_cert_len,
                                 const uint8_t *ed25519_pub, size_t ed25519_pub_len,
                                 const uint8_t *mldsa_pub, size_t mldsa_pub_len,
                                 const char *psk_keychain_ref, const char *role, int64_t last_seen_ms) {
    size_t mldsa_want = suite_id == 1 ? 1952 : suite_id == 2 ? 2592 : 0;
    if (!st || !valid_id(device_id) || !valid_text(name) || !mldsa_want ||
        (root_slh_pub ? root_slh_pub_len != 32 : root_slh_pub_len != 0) || (!root_cert && root_cert_len) ||
        !ed25519_pub || ed25519_pub_len != 32 || !mldsa_pub || mldsa_pub_len != mldsa_want ||
        !valid_text(psk_keychain_ref) || !one_of(role, ROLES))
        return BORG_ERR_INVALID;
    DeviceArg a = {.id = device_id, .name = name, .suite = suite_id, .slh = root_slh_pub,
                   .slh_len = root_slh_pub_len, .cert = root_cert, .cert_len = root_cert_len,
                   .ed = ed25519_pub, .ed_len = ed25519_pub_len, .mldsa = mldsa_pub,
                   .mldsa_len = mldsa_pub_len, .psk = psk_keychain_ref, .role = role,
                   .last_seen = last_seen_ms};
    return submit(st, op_device_upsert, NULL, &a, 0);
}

int32_t borg_store_get_device(BorgStore *st, const char *device_id, uint8_t *out_buf, size_t out_cap,
                              size_t *out_len) {
    if (!st || !valid_id(device_id) || !out_len || (!out_buf && out_cap)) return BORG_ERR_INVALID;
    uint32_t count = 0;
    int32_t e = pool_query(st, &st->jpool, R_DEVICE, DEVICE_FMT, false, 0, 0, out_buf, out_cap, out_len,
                           &count, "t", device_id);
    return single_record(e, count);
}

int32_t borg_store_list_devices(BorgStore *st, int32_t include_revoked, uint8_t *out_buf, size_t out_cap,
                                size_t *out_len, uint32_t *out_count) {
    if (!st || !out_len || !out_count || (!out_buf && out_cap)) return BORG_ERR_INVALID;
    return pool_query(st, &st->jpool, R_DEVICES, DEVICE_FMT, false, 0, 0, out_buf, out_cap, out_len,
                      out_count, "i", (int64_t)(include_revoked != 0));
}

int32_t borg_store_revoke_device(BorgStore *st, const char *device_id) {
    if (!st || !valid_id(device_id)) return BORG_ERR_INVALID;
    DeviceArg a = {.id = device_id};
    return submit(st, op_device_revoke, NULL, &a, 1);
}

/* ------------------------------------------------------------------------------------ */
/* Search                                                                               */

int32_t borg_store_search(BorgStore *st, const char *query, const char *session_id, uint32_t limit,
                          uint8_t *out_buf, size_t out_cap, size_t *out_len, uint32_t *out_count) {
    if (!st || !valid_text(query) || (session_id && !valid_id(session_id)) || !out_len || !out_count ||
        (!out_buf && out_cap))
        return BORG_ERR_INVALID;
    if (!st->fts_enabled) {
        *out_len = 0;
        *out_count = 0;
        return BORG_OK;
    }
    int64_t lim = limit ? (int64_t)limit + 1 : -1;
    return pool_query(st, &st->spool, S_SEARCH, "SQIdS", true, limit, 0, out_buf, out_cap, out_len,
                      out_count, "tti", query, session_id, lim);
}

int32_t borg_store_search_wait(BorgStore *st, uint32_t timeout_ms) {
    if (!st) return BORG_ERR_INVALID;
    if (!st->fts_enabled) return BORG_OK;
    int slot = pool_acquire(&st->jpool);
    sqlite3_stmt *s;
    uint64_t target = 0;
    int32_t e = pool_stmt(st, &st->jpool, slot, R_MAX_CATALOG, &s);
    if (e == BORG_OK && (e = row(st, s)) == BORG_OK) {
        target = (uint64_t)sqlite3_column_int64(s, 0);
        sqlite3_reset(s);
    }
    pool_release(&st->jpool, slot);
    if (e != BORG_OK) return e;
    struct timespec dl;
    deadline_after(&dl, timeout_ms);
    pthread_mutex_lock(&st->bg_mu);
    while (st->fts_cursor < target && !atomic_load(&st->bg_stop)) {
        st->fts_kick = true;
        pthread_cond_signal(&st->fts_cv);
        if (wait_until(&st->fts_done_cv, &st->bg_mu, &dl) == ETIMEDOUT) {
            e = st->fts_cursor < target ? BORG_ERR_TIMEOUT : BORG_OK;
            break;
        }
    }
    pthread_mutex_unlock(&st->bg_mu);
    return e;
}
