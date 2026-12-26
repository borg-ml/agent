/* test_borg_store.c: verification suite and concurrency benchmark for borg_store. */
#define _GNU_SOURCE
#include "borg_store.h"

#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <signal.h>
#include <sqlite3.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/resource.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static char g_root[1024];
static int g_checks;

#define CHECK(cond)                                                                    \
    do {                                                                               \
        g_checks++;                                                                    \
        if (!(cond)) {                                                                 \
            fprintf(stderr, "FAIL %s:%d: %s\n", __FILE__, __LINE__, #cond);            \
            exit(1);                                                                   \
        }                                                                              \
    } while (0)

#define CHECK_RC(expr, want)                                                           \
    do {                                                                               \
        int32_t rc_ = (expr);                                                          \
        g_checks++;                                                                    \
        if (rc_ != (want)) {                                                           \
            fprintf(stderr, "FAIL %s:%d: %s = %d (%s), want %d\n", __FILE__, __LINE__, \
                    #expr, rc_, borg_store_strerror(rc_), (int)(want));                \
            exit(1);                                                                   \
        }                                                                              \
    } while (0)

#define OK(expr) CHECK_RC(expr, BORG_OK)

static uint64_t now_ns(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (uint64_t)ts.tv_sec * 1000000000ull + (uint64_t)ts.tv_nsec;
}

/* ---- record decoder ---------------------------------------------------------------- */

typedef struct {
    const uint8_t *p;
    size_t n, off;
} Cur;

typedef struct {
    const uint8_t *p;
    uint32_t len; /* 0xFFFFFFFF = NULL */
} Str;

static uint32_t rd_u32(Cur *c) {
    CHECK(c->off + 4 <= c->n);
    const uint8_t *b = c->p + c->off;
    c->off += 4;
    return (uint32_t)b[0] | (uint32_t)b[1] << 8 | (uint32_t)b[2] << 16 | (uint32_t)b[3] << 24;
}

static uint64_t rd_u64(Cur *c) {
    uint64_t lo = rd_u32(c);
    uint64_t hi = rd_u32(c);
    return lo | hi << 32;
}

static uint8_t rd_u8(Cur *c) {
    CHECK(c->off + 1 <= c->n);
    return c->p[c->off++];
}

static Str rd_str(Cur *c) {
    Str s = {NULL, rd_u32(c)};
    if (s.len != 0xFFFFFFFFu) {
        CHECK(c->off + s.len <= c->n);
        s.p = c->p + c->off;
        c->off += s.len;
    }
    return s;
}

static bool str_eq(Str s, const char *want) {
    if (!want) return s.len == 0xFFFFFFFFu;
    return s.len == strlen(want) && memcmp(s.p, want, s.len) == 0;
}

/* Enters the next record; returns its end offset. */
static size_t rd_rec(Cur *c) {
    uint32_t len = rd_u32(c);
    CHECK(c->off + len <= c->n);
    return c->off + len;
}

/* ---- fixtures ---------------------------------------------------------------------- */

static void path_in(char *out, size_t cap, const char *dir, const char *name) {
    snprintf(out, cap, "%s/%s/%s", g_root, dir, name);
}

static BorgStore *open_store(const char *dir) {
    char sub[1200], db[1300], search[1300], blobs[1300];
    snprintf(sub, sizeof sub, "%s/%s", g_root, dir);
    mkdir(sub, 0700);
    path_in(db, sizeof db, dir, "journal.db");
    path_in(search, sizeof search, dir, "search.db");
    path_in(blobs, sizeof blobs, dir, "blobs");
    BorgStore *st = NULL;
    OK(borg_store_open(db, search, blobs, 8, &st));
    CHECK(st != NULL);
    return st;
}

static void mk_session(BorgStore *st, const char *sid) {
    OK(borg_store_upsert_session(st, sid, NULL, "/root", "/home/u/proj", "claude", "claude-opus-5-6", NULL));
}

static void write_file(const char *path, const char *text) {
    FILE *f = fopen(path, "wb");
    CHECK(f != NULL);
    CHECK(fwrite(text, 1, strlen(text), f) == strlen(text));
    CHECK(fclose(f) == 0);
}

static bool file_equals(const char *path, const char *text) {
    FILE *f = fopen(path, "rb");
    if (!f) return false;
    char buf[4096];
    size_t n = fread(buf, 1, sizeof buf, f);
    fclose(f);
    return n == strlen(text) && memcmp(buf, text, n) == 0;
}

static uint8_t g_buf[1 << 20];

/* ---- sessions, events, snapshots ----------------------------------------------------- */

static void test_sessions_and_events(void) {
    BorgStore *st = open_store("sessions");
    uint64_t c1 = 0, c2 = 0, c3 = 0;
    OK(borg_store_upsert_session(st, "s1", NULL, "/root", "/w", "claude", "opus", &c1));
    OK(borg_store_upsert_session(st, "s2", "s1", "/root/child", "/w", "codex", "gpt", &c2));
    CHECK(c2 > c1);
    CHECK_RC(borg_store_upsert_session(st, "s3", "missing-parent", "/r", "/w", "p", "m", NULL),
             BORG_ERR_NOT_FOUND);
    OK(borg_store_set_session_phase(st, "s1", "running", &c3));
    CHECK(c3 > c2);
    CHECK_RC(borg_store_set_session_phase(st, "s1", "bogus", NULL), BORG_ERR_INVALID);
    CHECK_RC(borg_store_set_session_phase(st, "nope", "idle", NULL), BORG_ERR_NOT_FOUND);
    OK(borg_store_set_session_title(st, "s1", "auto title", 0, NULL));
    OK(borg_store_set_session_title(st, "s1", "User Title", 1, NULL));
    CHECK_RC(borg_store_set_session_title(st, "s1", "auto again", 0, NULL), BORG_ERR_STATE);
    OK(borg_store_set_session_model(st, "s1", "codex", "gpt-6", NULL));

    size_t len = 0;
    OK(borg_store_get_session(st, "s1", g_buf, sizeof g_buf, &len));
    Cur c = {g_buf, len, 0};
    size_t end = rd_rec(&c);
    CHECK(str_eq(rd_str(&c), "s1"));
    CHECK(str_eq(rd_str(&c), NULL));
    CHECK(str_eq(rd_str(&c), "/root"));
    CHECK(str_eq(rd_str(&c), "/w"));
    CHECK(str_eq(rd_str(&c), "codex"));
    CHECK(str_eq(rd_str(&c), "gpt-6"));
    CHECK(str_eq(rd_str(&c), "running"));
    CHECK(rd_u64(&c) == 0); /* head_seq */
    uint64_t cat = rd_u64(&c);
    CHECK(cat > c3);
    CHECK(rd_u64(&c) == 0);
    CHECK(str_eq(rd_str(&c), "User Title"));
    CHECK(rd_u8(&c) == 1);
    c.off = end;
    CHECK(c.off == len);
    CHECK_RC(borg_store_get_session(st, "nope", g_buf, sizeof g_buf, &len), BORG_ERR_NOT_FOUND);
    CHECK_RC(borg_store_get_session(st, "s1", g_buf, 8, &len), BORG_ERR_BUFFER_TOO_SMALL);
    CHECK(len > 8);

    /* Events: per-session monotonic seq, paged reads bounded by rows and bytes. */
    BorgCommitResult r;
    for (int i = 1; i <= 10; i++) {
        char msg[64];
        snprintf(msg, sizeof msg, "message %d", i);
        OK(borg_store_append_event(st, "s1", BORG_EV_ASSISTANT_TEXT, i % 2 ? "t1" : NULL,
                                   (const uint8_t *)msg, strlen(msg), 0, &r));
        CHECK(r.seq == (uint64_t)i && r.duplicate == 0);
    }
    OK(borg_store_append_event(st, "s2", BORG_EV_USER_TEXT, NULL, NULL, 0, 0, &r));
    CHECK(r.seq == 1);
    CHECK_RC(borg_store_append_event(st, "nope", 1, NULL, (const uint8_t *)"x", 1, 0, &r), BORG_ERR_NOT_FOUND);

    uint32_t count = 0;
    CHECK_RC(borg_store_read_events(st, "s1", 0, 4, 0, g_buf, sizeof g_buf, &len, &count), BORG_OK_MORE);
    CHECK(count == 4);
    c = (Cur){g_buf, len, 0};
    for (uint64_t i = 1; i <= 4; i++) {
        end = rd_rec(&c);
        CHECK(rd_u64(&c) == i);
        CHECK(rd_u32(&c) == BORG_EV_ASSISTANT_TEXT);
        (void)rd_u64(&c);
        CHECK(str_eq(rd_str(&c), i % 2 ? "t1" : NULL));
        char want[64];
        snprintf(want, sizeof want, "message %d", (int)i);
        CHECK(str_eq(rd_str(&c), want));
        CHECK(c.off == end);
    }
    OK(borg_store_read_events(st, "s1", 8, 0, 0, g_buf, sizeof g_buf, &len, &count));
    CHECK(count == 2);
    /* max_bytes admits whole records only, but always at least one. */
    CHECK_RC(borg_store_read_events(st, "s1", 0, 0, 60, g_buf, sizeof g_buf, &len, &count), BORG_OK_MORE);
    CHECK(count == 1 && len <= 60);
    CHECK_RC(borg_store_read_events(st, "s1", 0, 0, 1, g_buf, sizeof g_buf, &len, &count), BORG_OK_MORE);
    CHECK(count == 1);
    CHECK_RC(borg_store_read_events(st, "s1", 0, 0, 0, g_buf, 10, &len, &count), BORG_ERR_BUFFER_TOO_SMALL);
    CHECK(len > 10);

    /* Zstd snapshot: monotonic snapshot_seq bounded by head_seq. */
    uint8_t snap[8192];
    for (size_t i = 0; i < sizeof snap; i++) snap[i] = (uint8_t)(i % 7);
    OK(borg_store_save_snapshot(st, "s1", 10, snap, sizeof snap, NULL));
    CHECK_RC(borg_store_save_snapshot(st, "s1", 11, snap, sizeof snap, NULL), BORG_ERR_STATE);
    CHECK_RC(borg_store_save_snapshot(st, "s1", 9, snap, sizeof snap, NULL), BORG_ERR_STATE);
    uint64_t snap_seq = 0;
    CHECK_RC(borg_store_get_snapshot(st, "s1", &snap_seq, g_buf, 100, &len), BORG_ERR_BUFFER_TOO_SMALL);
    CHECK(len == sizeof snap);
    OK(borg_store_get_snapshot(st, "s1", &snap_seq, g_buf, sizeof g_buf, &len));
    CHECK(snap_seq == 10 && len == sizeof snap && memcmp(g_buf, snap, len) == 0);
    CHECK_RC(borg_store_get_snapshot(st, "s2", &snap_seq, g_buf, sizeof g_buf, &len), BORG_ERR_NOT_FOUND);

    /* Catalog delta sync: only sessions changed after the cursor, in catalog order. */
    uint64_t bumped = 0;
    OK(borg_store_bump_catalog_seq(st, "s2", &bumped));
    OK(borg_store_list_sessions(st, 0, 0, g_buf, sizeof g_buf, &len, &count));
    CHECK(count == 2);
    OK(borg_store_list_sessions(st, bumped - 1, 0, g_buf, sizeof g_buf, &len, &count));
    CHECK(count == 1);
    c = (Cur){g_buf, len, 0};
    rd_rec(&c);
    CHECK(str_eq(rd_str(&c), "s2"));
    OK(borg_store_list_sessions(st, bumped, 0, g_buf, sizeof g_buf, &len, &count));
    CHECK(count == 0);
    CHECK_RC(borg_store_list_sessions(st, 0, 1, g_buf, sizeof g_buf, &len, &count), BORG_OK_MORE);
    CHECK(count == 1);
    borg_store_close(st);
    printf("ok   sessions/events/snapshots/catalog\n");
}

/* ---- command idempotency ------------------------------------------------------------ */

typedef struct {
    BorgStore *st;
    BorgCommitResult r;
    char reply[64];
    size_t reply_len;
    int32_t rc;
} CmdThread;

static void *cmd_thread(void *arg) {
    CmdThread *t = arg;
    char reply[64];
    snprintf(reply, sizeof reply, "reply-from-%p", (void *)t);
    t->rc = borg_store_commit_command(t->st, "0190f5a1-race", "c1", BORG_EV_USER_TEXT, "turn-r",
                                      (const uint8_t *)"race", 4, 0, (const uint8_t *)reply, strlen(reply),
                                      &t->r, (uint8_t *)t->reply, sizeof t->reply, &t->reply_len);
    return NULL;
}

static void test_command_idempotency(void) {
    BorgStore *st = open_store("commands");
    mk_session(st, "c1");
    mk_session(st, "c2");
    BorgCommitResult r1, r2;
    uint8_t reply[64];
    size_t rl = 0;
    const char *key = "0190f5a1-7c2e-7b3a-9d4e-1f2a3b4c5d6e";
    OK(borg_store_commit_command(st, key, "c1", BORG_EV_USER_TEXT, "turn-1", (const uint8_t *)"hello", 5, 0,
                                 (const uint8_t *)"accepted:A", 10, &r1, reply, sizeof reply, &rl));
    CHECK(r1.duplicate == 0 && r1.seq == 1 && rl == 10);
    OK(borg_store_append_event(st, "c1", 30, NULL, (const uint8_t *)"progress", 8, 0, NULL));
    memset(reply, 0, sizeof reply);
    OK(borg_store_commit_command(st, key, "c1", BORG_EV_USER_TEXT, "turn-1", (const uint8_t *)"hello", 5, 1,
                                 (const uint8_t *)"different", 9, &r2, reply, sizeof reply, &rl));
    CHECK(r2.duplicate == 1 && r2.seq == r1.seq && r2.status == 0);
    CHECK(rl == 10 && memcmp(reply, "accepted:A", 10) == 0);
    /* Truncated reply buffer still reports the full cached length. */
    OK(borg_store_commit_command(st, key, "c1", BORG_EV_USER_TEXT, NULL, NULL, 0, 0, NULL, 0, &r2, reply, 3, &rl));
    CHECK(r2.duplicate == 1 && rl == 10 && memcmp(reply, "acc", 3) == 0);
    CHECK_RC(borg_store_commit_command(st, key, "c2", BORG_EV_USER_TEXT, NULL, NULL, 0, 0, NULL, 0, &r2, NULL, 0, &rl),
             BORG_ERR_CONFLICT);
    /* Exactly one event was journaled for the key. */
    uint32_t count = 0;
    size_t len;
    OK(borg_store_read_events(st, "c1", 0, 0, 0, g_buf, sizeof g_buf, &len, &count));
    CHECK(count == 2);

    /* 16 concurrent retries of one key: exactly one commit, all see its seq and reply. */
    enum { N = 16 };
    CmdThread th[N];
    pthread_t tid[N];
    for (int i = 0; i < N; i++) {
        th[i] = (CmdThread){.st = st};
        CHECK(pthread_create(&tid[i], NULL, cmd_thread, &th[i]) == 0);
    }
    int fresh = 0;
    for (int i = 0; i < N; i++) {
        pthread_join(tid[i], NULL);
        CHECK(th[i].rc == BORG_OK);
        fresh += th[i].r.duplicate == 0;
    }
    CHECK(fresh == 1);
    for (int i = 1; i < N; i++) {
        CHECK(th[i].r.seq == th[0].r.seq);
        CHECK(th[i].reply_len == th[0].reply_len && memcmp(th[i].reply, th[0].reply, th[0].reply_len) == 0);
    }
    OK(borg_store_read_events(st, "c1", 0, 0, 0, g_buf, sizeof g_buf, &len, &count));
    CHECK(count == 3);
    BorgStoreStats stats;
    OK(borg_store_stats(st, &stats));
    CHECK(stats.barrier_batches >= 3);
    borg_store_close(st);
    printf("ok   command idempotency (sequential + 16-way concurrent retries)\n");
}

/* ---- effects ------------------------------------------------------------------------ */

typedef struct {
    char id[64];
    char state[16];
    int32_t pid;
    uint8_t alive;
} EffectRec;

static int decode_effects(const uint8_t *buf, size_t len, EffectRec *out, int max) {
    Cur c = {buf, len, 0};
    int n = 0;
    while (c.off < len && n < max) {
        size_t end = rd_rec(&c);
        Str id = rd_str(&c);
        snprintf(out[n].id, sizeof out[n].id, "%.*s", (int)id.len, (const char *)id.p);
        rd_str(&c); /* session */
        rd_str(&c); /* turn */
        rd_str(&c); /* tool */
        rd_str(&c); /* replay class */
        Str state = rd_str(&c);
        snprintf(out[n].state, sizeof out[n].state, "%.*s", (int)state.len, (const char *)state.p);
        rd_u64(&c);
        out[n].pid = (int32_t)rd_u32(&c);
        rd_u64(&c);
        rd_str(&c);
        out[n].alive = rd_u8(&c);
        c.off = end;
        n++;
    }
    return n;
}

static const EffectRec *find_effect(const EffectRec *e, int n, const char *id) {
    for (int i = 0; i < n; i++)
        if (strcmp(e[i].id, id) == 0) return &e[i];
    return NULL;
}

static void test_effects(void) {
    BorgStore *st = open_store("effects");
    mk_session(st, "e1");
    BorgCommitResult r, r2;
    OK(borg_store_effect_intent(st, "eff-1", "e1", "t1", "exec", "external_effect", (const uint8_t *)"rm x", 4,
                                NULL, 0, &r));
    CHECK(r.duplicate == 0 && r.seq == 1);
    OK(borg_store_effect_intent(st, "eff-1", "e1", "t1", "exec", "external_effect", NULL, 0, NULL, 0, &r2));
    CHECK(r2.duplicate == 1 && r2.seq == r.seq);
    CHECK_RC(borg_store_effect_intent(st, "eff-2", "e1", "t1", "exec", "maybe", NULL, 0, NULL, 0, &r),
             BORG_ERR_INVALID);
    OK(borg_store_effect_intent(st, "eff-2", "e1", "t1", "write_file", "idempotent", NULL, 0,
                                (const uint8_t *)"pre", 3, &r));
    uint64_t ticks;
    char boot[37];
    OK(borg_store_process_identity(getpid(), &ticks, boot));
    OK(borg_store_effect_executing(st, "eff-2", getpid(), ticks, boot, &r));
    OK(borg_store_effect_settle(st, "eff-2", "settled", (const uint8_t *)"post", 4, (const uint8_t *)"ok", 2, &r));
    uint64_t settled_seq = r.seq;
    OK(borg_store_effect_settle(st, "eff-2", "settled", NULL, 0, NULL, 0, &r));
    CHECK(r.duplicate == 1 && r.seq == settled_seq);
    CHECK_RC(borg_store_effect_executing(st, "eff-2", 0, 0, NULL, &r), BORG_ERR_STATE);
    CHECK_RC(borg_store_effect_settle(st, "eff-2", "in_doubt", NULL, 0, NULL, 0, &r), BORG_ERR_STATE);
    CHECK_RC(borg_store_effect_settle(st, "missing", "settled", NULL, 0, NULL, 0, &r), BORG_ERR_NOT_FOUND);

    size_t len;
    uint32_t count;
    EffectRec e[8];
    OK(borg_store_recover_inflight(st, NULL, g_buf, sizeof g_buf, &len, &count));
    CHECK(count == 1 && decode_effects(g_buf, len, e, 8) == 1);
    CHECK(strcmp(e[0].id, "eff-1") == 0 && strcmp(e[0].state, "intent") == 0 && e[0].pid == 0);
    /* in_doubt is terminal for recovery; a human can resolve it to settled. */
    OK(borg_store_effect_settle(st, "eff-1", "in_doubt", NULL, 0, NULL, 0, &r));
    OK(borg_store_recover_inflight(st, "e1", g_buf, sizeof g_buf, &len, &count));
    CHECK(count == 0);
    OK(borg_store_effect_settle(st, "eff-1", "settled", NULL, 0, (const uint8_t *)"human", 5, &r));
    borg_store_close(st);
    printf("ok   effect sandwich transitions + recovery listing\n");
}

/* ---- pi-durable crash recovery: real fork() + SIGKILL mid-flight ------------------- */

static void crash_child(int ready_fd) {
    BorgStore *st = open_store("crash");
    mk_session(st, "cs");
    BorgCommitResult r;
    uint64_t ticks;
    char boot[37];
    /* A: external effect executing in this (soon killed) process -> in-flight, child dead. */
    if (borg_store_effect_intent(st, "eff-A", "cs", "t1", "exec", "external_effect",
                                 (const uint8_t *)"make deploy", 11, NULL, 0, &r) != BORG_OK) _exit(2);
    if (borg_store_process_identity(getpid(), &ticks, boot) != BORG_OK) _exit(3);
    if (borg_store_effect_executing(st, "eff-A", getpid(), ticks, boot, &r) != BORG_OK) _exit(4);
    /* B: idempotent intent never started. */
    if (borg_store_effect_intent(st, "eff-B", "cs", "t1", "write_file", "idempotent", NULL, 0,
                                 (const uint8_t *)"pre", 3, &r) != BORG_OK) _exit(5);
    /* C: fully settled -> must not be recovered. */
    if (borg_store_effect_intent(st, "eff-C", "cs", "t1", "read_file", "pure", NULL, 0, NULL, 0, &r) != BORG_OK ||
        borg_store_effect_executing(st, "eff-C", 0, 0, NULL, &r) != BORG_OK ||
        borg_store_effect_settle(st, "eff-C", "settled", NULL, 0, (const uint8_t *)"ok", 2, &r) != BORG_OK)
        _exit(6);
    /* D: detached child that survives the crash (the test parent) -> child_alive=1. */
    if (borg_store_effect_intent(st, "eff-D", "cs", "t1", "exec", "external_effect", NULL, 0, NULL, 0, &r) != BORG_OK ||
        borg_store_process_identity(getppid(), &ticks, boot) != BORG_OK ||
        borg_store_effect_executing(st, "eff-D", getppid(), ticks, boot, &r) != BORG_OK)
        _exit(7);
    if (write(ready_fd, "R", 1) != 1) _exit(8);
    /* Keep the writer busy until SIGKILL lands mid-transaction. */
    uint8_t payload[2048];
    memset(payload, 'k', sizeof payload);
    for (uint64_t i = 0;; i++)
        borg_store_append_event(st, "cs", BORG_EV_ASSISTANT_TEXT, "t2", payload, sizeof payload, (int32_t)(i % 3 == 0), &r);
}

static int64_t sql_int(sqlite3 *db, const char *sql) {
    sqlite3_stmt *s;
    CHECK(sqlite3_prepare_v2(db, sql, -1, &s, NULL) == SQLITE_OK);
    CHECK(sqlite3_step(s) == SQLITE_ROW);
    int64_t v = sqlite3_column_int64(s, 0);
    sqlite3_finalize(s);
    return v;
}

static bool plan_uses_index(sqlite3 *db, const char *sql, const char *index) {
    char q[1024];
    snprintf(q, sizeof q, "EXPLAIN QUERY PLAN %s", sql);
    sqlite3_stmt *s;
    CHECK(sqlite3_prepare_v2(db, q, -1, &s, NULL) == SQLITE_OK);
    bool found = false;
    while (sqlite3_step(s) == SQLITE_ROW) {
        const char *detail = (const char *)sqlite3_column_text(s, 3);
        if (detail && strstr(detail, index)) found = true;
    }
    sqlite3_finalize(s);
    return found;
}

static void test_crash_recovery(void) {
    int fds[2];
    CHECK(pipe(fds) == 0);
    pid_t pid = fork();
    CHECK(pid >= 0);
    if (pid == 0) {
        close(fds[0]);
        crash_child(fds[1]);
        _exit(9);
    }
    close(fds[1]);
    char ready = 0;
    CHECK(read(fds[0], &ready, 1) == 1 && ready == 'R');
    close(fds[0]);
    usleep(150 * 1000); /* let it commit a few hundred group batches */
    CHECK(kill(pid, SIGKILL) == 0);
    int status = 0;
    CHECK(waitpid(pid, &status, 0) == pid);
    CHECK(WIFSIGNALED(status) && WTERMSIG(status) == SIGKILL);

    char db_path[1300];
    path_in(db_path, sizeof db_path, "crash", "journal.db");
    sqlite3 *db;
    CHECK(sqlite3_open_v2(db_path, &db, SQLITE_OPEN_READWRITE, NULL) == SQLITE_OK);
    sqlite3_stmt *s;
    CHECK(sqlite3_prepare_v2(db, "PRAGMA integrity_check", -1, &s, NULL) == SQLITE_OK);
    CHECK(sqlite3_step(s) == SQLITE_ROW && strcmp((const char *)sqlite3_column_text(s, 0), "ok") == 0);
    sqlite3_finalize(s);
    CHECK(sql_int(db, "SELECT COUNT(*) FROM pragma_foreign_key_check") == 0);
    int64_t head = sql_int(db, "SELECT head_seq FROM sessions WHERE session_id='cs'");
    int64_t events = sql_int(db, "SELECT COUNT(*) FROM events WHERE session_id='cs'");
    int64_t max_seq = sql_int(db, "SELECT MAX(seq) FROM events WHERE session_id='cs'");
    CHECK(head == events && head == max_seq && head > 7);
    CHECK(plan_uses_index(db, "SELECT effect_id FROM effects INDEXED BY idx_effects_inflight "
                              "WHERE state IN ('intent','executing')", "idx_effects_inflight"));
    CHECK(plan_uses_index(db, "SELECT effect_id FROM effects WHERE session_id='cs' "
                              "AND state IN ('intent','executing')", "idx_effects_inflight"));
    sqlite3_close(db);

    BorgStore *st = open_store("crash");
    size_t len;
    uint32_t count;
    EffectRec e[8];
    OK(borg_store_recover_inflight(st, NULL, g_buf, sizeof g_buf, &len, &count));
    int n = decode_effects(g_buf, len, e, 8);
    CHECK(count == 3 && n == 3);
    const EffectRec *a = find_effect(e, n, "eff-A");
    const EffectRec *b = find_effect(e, n, "eff-B");
    const EffectRec *d = find_effect(e, n, "eff-D");
    CHECK(a && strcmp(a->state, "executing") == 0 && a->pid == pid && a->alive == 0);
    CHECK(b && strcmp(b->state, "intent") == 0 && b->pid == 0 && b->alive == 0);
    CHECK(d && strcmp(d->state, "executing") == 0 && d->pid == getpid() && d->alive == 1);
    CHECK(!find_effect(e, n, "eff-C"));
    /* Recovery policy: external effect with a dead child -> in_doubt; idempotent -> settle. */
    BorgCommitResult r;
    OK(borg_store_effect_settle(st, "eff-A", "in_doubt", NULL, 0, NULL, 0, &r));
    OK(borg_store_effect_settle(st, "eff-B", "settled", NULL, 0, NULL, 0, &r));
    CHECK(r.seq == (uint64_t)head + 2);
    OK(borg_store_recover_inflight(st, "cs", g_buf, sizeof g_buf, &len, &count));
    CHECK(count == 1);
    borg_store_close(st);
    printf("ok   fork+SIGKILL crash recovery (%lld events survived, integrity ok, 3 in-flight found)\n",
           (long long)head);
}

/* ---- real filesystem + journal undo/redo -------------------------------------------- */

typedef struct {
    char path[1300];
    char pre[65], post[65];
    uint32_t mode;
} ManifestEntry;

static void test_undo_redo(void) {
    BorgStore *st = open_store("undo");
    mk_session(st, "u1");
    char work[1200];
    snprintf(work, sizeof work, "%s/undo/work", g_root);
    mkdir(work, 0700);
    ManifestEntry m[2];
    snprintf(m[0].path, sizeof m[0].path, "%s/a.txt", work);
    snprintf(m[1].path, sizeof m[1].path, "%s/new.txt", work);
    write_file(m[0].path, "original contents\n");
    unlink(m[1].path);

    /* Turn: snapshot pre-state, mutate files, snapshot post-state, commit checkpoint. */
    uint8_t existed;
    OK(borg_store_snapshot_file(st, m[0].path, m[0].pre, &existed, &m[0].mode));
    CHECK(existed == 1 && m[0].mode != 0);
    OK(borg_store_snapshot_file(st, m[1].path, m[1].pre, &existed, &m[1].mode));
    CHECK(existed == 0 && m[1].pre[0] == '\0');
    write_file(m[0].path, "edited by the agent\n");
    write_file(m[1].path, "created by the agent\n");
    OK(borg_store_snapshot_file(st, m[0].path, m[0].post, &existed, NULL));
    OK(borg_store_snapshot_file(st, m[1].path, m[1].post, &existed, NULL));
    char manifest[4096];
    int ml = snprintf(manifest, sizeof manifest, "%s %s %s\n%s - %s\n", m[0].path, m[0].pre, m[0].post,
                      m[1].path, m[1].post);
    uint64_t ckpt = 0;
    BorgCommitResult r;
    OK(borg_store_save_undo_checkpoint(st, "u1", "turn-1", (const uint8_t *)manifest, (size_t)ml, &ckpt, &r));
    CHECK(ckpt == 1 && r.seq == 1);
    CHECK_RC(borg_store_mark_undo_state(st, "u1", 1, 1, &r), BORG_ERR_STATE); /* already active */

    /* Clean undo: on-disk == post, restore pre (new file removed). */
    char cur[65];
    for (int i = 0; i < 2; i++)
        OK(borg_store_restore_file_checked(st, m[i].path, m[i].post, m[i].pre, m[i].mode, 0, cur));
    CHECK(file_equals(m[0].path, "original contents\n"));
    CHECK(access(m[1].path, F_OK) != 0);
    OK(borg_store_mark_undo_state(st, "u1", ckpt, 0, &r));

    /* Redo: on-disk == pre, restore post. */
    for (int i = 0; i < 2; i++)
        OK(borg_store_restore_file_checked(st, m[i].path, m[i].pre, m[i].post, 0, 0, cur));
    CHECK(file_equals(m[0].path, "edited by the agent\n"));
    CHECK(file_equals(m[1].path, "created by the agent\n"));
    OK(borg_store_mark_undo_state(st, "u1", ckpt, 1, &r));

    /* External human edit after the turn: undo must refuse to clobber it. */
    write_file(m[0].path, "human edit after the turn\n");
    char human[65];
    memset(cur, 0, sizeof cur);
    CHECK_RC(borg_store_restore_file_checked(st, m[0].path, m[0].post, m[0].pre, 0, 0, cur), BORG_ERR_CONFLICT);
    CHECK(file_equals(m[0].path, "human edit after the turn\n"));
    CHECK(strlen(cur) == 64 && strcmp(cur, m[0].post) != 0);
    memcpy(human, cur, 65);
    /* Undo of the absent-expected case also conflicts when a file appeared. */
    CHECK_RC(borg_store_restore_file_checked(st, m[1].path, "", m[1].post, 0, 0, cur), BORG_ERR_CONFLICT);
    /* Force restore overrides. */
    OK(borg_store_restore_file_checked(st, m[0].path, m[0].post, m[0].pre, 0, 1, cur));
    CHECK(strcmp(cur, human) == 0);
    CHECK(file_equals(m[0].path, "original contents\n"));

    /* Journal undo ordering: undo newest first; redo oldest first; new turn forks timeline. */
    uint64_t ckpt2 = 0;
    OK(borg_store_save_undo_checkpoint(st, "u1", "turn-2", (const uint8_t *)"m2", 2, &ckpt2, &r));
    CHECK(ckpt2 == 2);
    CHECK_RC(borg_store_mark_undo_state(st, "u1", 1, 0, &r), BORG_ERR_STATE);
    OK(borg_store_mark_undo_state(st, "u1", 2, 0, &r));
    OK(borg_store_mark_undo_state(st, "u1", 1, 0, &r));
    CHECK_RC(borg_store_mark_undo_state(st, "u1", 2, 1, &r), BORG_ERR_STATE);
    OK(borg_store_mark_undo_state(st, "u1", 1, 1, &r));
    size_t len;
    uint32_t count;
    OK(borg_store_list_undo_checkpoints(st, "u1", g_buf, sizeof g_buf, &len, &count));
    CHECK(count == 2);
    Cur c = {g_buf, len, 0};
    rd_rec(&c);
    CHECK(rd_u64(&c) == 1);
    CHECK(str_eq(rd_str(&c), "turn-1"));
    CHECK(rd_u64(&c) == 1);
    CHECK(rd_u8(&c) == 1);
    Str mb = rd_str(&c);
    CHECK(mb.len == (uint32_t)ml && memcmp(mb.p, manifest, (size_t)ml) == 0);
    OK(borg_store_save_undo_checkpoint(st, "u1", "turn-3", (const uint8_t *)"m3", 2, &ckpt2, &r));
    CHECK(ckpt2 == 3);
    OK(borg_store_list_undo_checkpoints(st, "u1", g_buf, sizeof g_buf, &len, &count));
    CHECK(count == 2); /* inactive checkpoint 2 pruned by the fork */
    /* Journal records every undo/redo durably. */
    OK(borg_store_read_events(st, "u1", 0, 0, 0, g_buf, sizeof g_buf, &len, &count));
    CHECK(count == 8);
    borg_store_close(st);
    printf("ok   filesystem + journal undo/redo with CAS conflict detection\n");
}

/* ---- content-addressed blobs -------------------------------------------------------- */

static void flip_byte(const char *path, long off) {
    int fd = open(path, O_RDWR);
    CHECK(fd >= 0);
    uint8_t b;
    CHECK(pread(fd, &b, 1, off) == 1);
    b ^= 0x5a;
    CHECK(pwrite(fd, &b, 1, off) == 1);
    close(fd);
}

static void blob_file(const char *sha, const char *ext, char *out, size_t cap) {
    snprintf(out, cap, "%s/blobs/blobs/%.2s/%s.%s", g_root, sha, sha, ext);
}

static void test_blobs(void) {
    BorgStore *st = open_store("blobs");
    enum { N = 65536 };
    uint8_t *text = malloc(N), *img = malloc(N), *out = malloc(N);
    CHECK(text && img && out);
    for (int i = 0; i < N; i++) text[i] = (uint8_t)("borg journal "[i % 13]);
    uint32_t x = 2463534242u;
    static const uint8_t png_sig[8] = {0x89, 'P', 'N', 'G', '\r', '\n', 0x1a, '\n'};
    for (int i = 0; i < N; i++) {
        x ^= x << 13; x ^= x >> 17; x ^= x << 5;
        img[i] = (uint8_t)x;
    }
    memcpy(img, png_sig, 8);

    char s1[65], s2[65], sp[65], sj[65];
    BorgBlobInfo info;
    OK(borg_store_put_blob(st, text, N, "text/plain", s1));
    OK(borg_store_put_blob(st, text, N, "text/plain", s2));
    CHECK(strcmp(s1, s2) == 0);
    OK(borg_store_blob_info(st, s1, &info));
    CHECK(info.codec == BORG_CODEC_ZSTD && info.ref_count == 2 && info.raw_size == N && info.stored_size < N / 20);
    size_t len;
    CHECK_RC(borg_store_get_blob(st, s1, NULL, 0, &len), BORG_ERR_BUFFER_TOO_SMALL);
    CHECK(len == N);
    OK(borg_store_get_blob(st, s1, out, N, &len));
    CHECK(len == N && memcmp(out, text, N) == 0);

    /* Images bypass zstd even though it would be attempted otherwise. */
    OK(borg_store_put_blob(st, img, N, "image/png", sp));
    OK(borg_store_blob_info(st, sp, &info));
    CHECK(info.codec == BORG_CODEC_RAW && info.stored_size == N && info.ref_count == 1);
    char path[1500];
    blob_file(sp, "raw", path, sizeof path);
    CHECK(access(path, F_OK) == 0);
    uint8_t jpeg[4096];
    memset(jpeg, 0, sizeof jpeg); /* highly compressible, still stored raw */
    jpeg[0] = 0xff; jpeg[1] = 0xd8;
    OK(borg_store_put_blob(st, jpeg, sizeof jpeg, "image/jpeg", sj));
    OK(borg_store_blob_info(st, sj, &info));
    CHECK(info.codec == BORG_CODEC_RAW && info.stored_size == sizeof jpeg);
    OK(borg_store_get_blob(st, sj, out, N, &len));
    CHECK(len == sizeof jpeg && memcmp(out, jpeg, len) == 0);

    /* Empty blob round-trips. */
    char se[65];
    OK(borg_store_put_blob(st, NULL, 0, "text/plain", se));
    CHECK(strcmp(se, "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855") == 0);
    OK(borg_store_get_blob(st, se, NULL, 0, &len));
    CHECK(len == 0);

    /* Corruption detection (raw and zstd). */
    flip_byte(path, 1000);
    CHECK_RC(borg_store_get_blob(st, sp, out, N, &len), BORG_ERR_CORRUPT);
    blob_file(s1, "zst", path, sizeof path);
    struct stat sb;
    CHECK(stat(path, &sb) == 0);
    flip_byte(path, (long)sb.st_size / 2);
    CHECK_RC(borg_store_get_blob(st, s1, out, N, &len), BORG_ERR_CORRUPT);

    /* Reference counting deletes row and file at zero. */
    uint64_t refs;
    OK(borg_store_blob_unref(st, sj, &refs));
    CHECK(refs == 0);
    blob_file(sj, "raw", path, sizeof path);
    CHECK(access(path, F_OK) != 0);
    CHECK_RC(borg_store_get_blob(st, sj, out, N, &len), BORG_ERR_NOT_FOUND);
    CHECK_RC(borg_store_blob_info(st, sj, &info), BORG_ERR_NOT_FOUND);
    CHECK_RC(borg_store_blob_unref(st, sj, &refs), BORG_ERR_NOT_FOUND);
    /* Re-put after deletion recreates it. */
    OK(borg_store_put_blob(st, jpeg, sizeof jpeg, "image/jpeg", sj));
    OK(borg_store_get_blob(st, sj, out, N, &len));
    CHECK_RC(borg_store_get_blob(st, "zz", out, N, &len), BORG_ERR_INVALID);
    free(text);
    free(img);
    free(out);
    borg_store_close(st);
    printf("ok   CAS blobs: dedup, PNG/JPEG raw bypass, zstd, corruption detection, refcount GC\n");
}

/* ---- plans, leases, devices ----------------------------------------------------------- */

static void test_plans_leases_devices(void) {
    BorgStore *st = open_store("misc");
    mk_session(st, "p1");
    OK(borg_store_upsert_plan_item(st, "p1", "b", 2, "second", "pending"));
    OK(borg_store_upsert_plan_item(st, "p1", "a", 1, "first", "in_progress"));
    OK(borg_store_upsert_plan_item(st, "p1", "b", 0, "second moved", "completed"));
    CHECK_RC(borg_store_upsert_plan_item(st, "p1", "c", 3, "x", "done"), BORG_ERR_INVALID);
    CHECK_RC(borg_store_upsert_plan_item(st, "missing", "c", 3, "x", "pending"), BORG_ERR_NOT_FOUND);
    size_t len;
    uint32_t count;
    OK(borg_store_list_plan_items(st, "p1", g_buf, sizeof g_buf, &len, &count));
    CHECK(count == 2);
    Cur c = {g_buf, len, 0};
    size_t end = rd_rec(&c);
    CHECK(str_eq(rd_str(&c), "b"));
    CHECK(rd_u64(&c) == 0);
    CHECK(str_eq(rd_str(&c), "second moved"));
    CHECK(str_eq(rd_str(&c), "completed"));
    c.off = end;
    rd_rec(&c);
    CHECK(str_eq(rd_str(&c), "a"));
    CHECK_RC(borg_store_list_plan_items(st, "p1", g_buf, 16, &len, &count), BORG_ERR_BUFFER_TOO_SMALL);
    CHECK(len > 16);
    OK(borg_store_delete_plan_item(st, "p1", "a"));
    CHECK_RC(borg_store_delete_plan_item(st, "p1", "a"), BORG_ERR_NOT_FOUND);

    /* Fenced leases. */
    uint64_t t1, t2, t3, exp;
    OK(borg_store_acquire_lease(st, "daemon:global", "borgd-A", 60000, &t1, &exp));
    CHECK(t1 == 1);
    OK(borg_store_acquire_lease(st, "daemon:global", "borgd-A", 60000, &t2, &exp));
    CHECK(t2 == t1); /* re-acquire by holder keeps the fence */
    CHECK_RC(borg_store_acquire_lease(st, "daemon:global", "borgd-B", 60000, &t2, &exp), BORG_ERR_FENCED);
    OK(borg_store_renew_lease(st, "daemon:global", "borgd-A", t1, 60000, &exp));
    CHECK_RC(borg_store_renew_lease(st, "daemon:global", "borgd-A", t1 + 7, 60000, &exp), BORG_ERR_FENCED);
    CHECK_RC(borg_store_release_lease(st, "daemon:global", "borgd-B", t1), BORG_ERR_FENCED);
    OK(borg_store_release_lease(st, "daemon:global", "borgd-A", t1));
    CHECK_RC(borg_store_renew_lease(st, "daemon:global", "borgd-A", t1, 60000, &exp), BORG_ERR_FENCED);
    OK(borg_store_acquire_lease(st, "daemon:global", "borgd-B", 30, &t2, &exp));
    CHECK(t2 > t1);
    usleep(60 * 1000); /* B's lease expires */
    OK(borg_store_acquire_lease(st, "daemon:global", "borgd-C", 60000, &t3, &exp));
    CHECK(t3 > t2);
    CHECK_RC(borg_store_renew_lease(st, "daemon:global", "borgd-B", t2, 60000, &exp), BORG_ERR_FENCED);
    CHECK_RC(borg_store_renew_lease(st, "nope", "x", 1, 1, &exp), BORG_ERR_NOT_FOUND);

    /* Hybrid PQC devices. */
    uint8_t ed[32], slh[32], mldsa65[1952], mldsa87[2592], cert[300];
    memset(ed, 1, sizeof ed);
    memset(slh, 2, sizeof slh);
    memset(mldsa65, 3, sizeof mldsa65);
    memset(mldsa87, 4, sizeof mldsa87);
    memset(cert, 5, sizeof cert);
    OK(borg_store_upsert_device(st, "0011223344556677", "laptop", 1, slh, 32, cert, sizeof cert, ed, 32,
                                mldsa65, sizeof mldsa65, "keychain:borg:laptop", "owner", 1000));
    OK(borg_store_upsert_device(st, "8899aabbccddeeff", "phone", 2, NULL, 0, NULL, 0, ed, 32, mldsa87,
                                sizeof mldsa87, "keychain:borg:phone", "viewer", 2000));
    CHECK_RC(borg_store_upsert_device(st, "bad", "x", 1, NULL, 0, NULL, 0, ed, 32, mldsa87, sizeof mldsa87,
                                      "k", "owner", 0), BORG_ERR_INVALID);
    CHECK_RC(borg_store_upsert_device(st, "bad", "x", 1, NULL, 0, NULL, 0, ed, 31, mldsa65, sizeof mldsa65,
                                      "k", "owner", 0), BORG_ERR_INVALID);
    OK(borg_store_upsert_device(st, "0011223344556677", "laptop renamed", 1, slh, 32, cert, sizeof cert, ed, 32,
                                mldsa65, sizeof mldsa65, "keychain:borg:laptop", "owner", 3000));
    OK(borg_store_get_device(st, "0011223344556677", g_buf, sizeof g_buf, &len));
    c = (Cur){g_buf, len, 0};
    rd_rec(&c);
    CHECK(str_eq(rd_str(&c), "0011223344556677"));
    CHECK(str_eq(rd_str(&c), "laptop renamed"));
    CHECK(rd_u32(&c) == 1);
    Str b = rd_str(&c);
    CHECK(b.len == 32 && memcmp(b.p, slh, 32) == 0);
    b = rd_str(&c);
    CHECK(b.len == sizeof cert);
    b = rd_str(&c);
    CHECK(b.len == 32 && memcmp(b.p, ed, 32) == 0);
    b = rd_str(&c);
    CHECK(b.len == 1952 && memcmp(b.p, mldsa65, 1952) == 0);
    CHECK(str_eq(rd_str(&c), "keychain:borg:laptop"));
    CHECK(str_eq(rd_str(&c), "owner"));
    CHECK(rd_u8(&c) == 0);
    CHECK(rd_u64(&c) == 3000);
    OK(borg_store_revoke_device(st, "8899aabbccddeeff"));
    CHECK_RC(borg_store_revoke_device(st, "ffffffffffffffff"), BORG_ERR_NOT_FOUND);
    CHECK_RC(borg_store_upsert_device(st, "8899aabbccddeeff", "phone", 2, NULL, 0, NULL, 0, ed, 32, mldsa87,
                                      sizeof mldsa87, "keychain:borg:phone", "viewer", 4000), BORG_ERR_STATE);
    OK(borg_store_list_devices(st, 0, g_buf, sizeof g_buf, &len, &count));
    CHECK(count == 1);
    OK(borg_store_list_devices(st, 1, g_buf, sizeof g_buf, &len, &count));
    CHECK(count == 2);
    borg_store_close(st);

    /* Fence tokens stay monotonic across restarts. */
    st = open_store("misc");
    uint64_t t4;
    CHECK_RC(borg_store_acquire_lease(st, "daemon:global", "borgd-D", 1000, &t4, &exp), BORG_ERR_FENCED);
    OK(borg_store_release_lease(st, "daemon:global", "borgd-C", t3));
    OK(borg_store_acquire_lease(st, "daemon:global", "borgd-D", 1000, &t4, &exp));
    CHECK(t4 > t3);
    borg_store_close(st);
    printf("ok   plan items, fenced leases (monotonic across restart), PQC devices\n");
}

/* ---- async FTS5 ---------------------------------------------------------------------- */

static void test_search(void) {
    BorgStore *st = open_store("search");
    mk_session(st, "f1");
    mk_session(st, "f2");
    const char *msgs[] = {"the quick brown fox jumps", "lazy dogs sleep all day", "another fox appears"};
    OK(borg_store_append_event(st, "f1", BORG_EV_USER_TEXT, NULL, (const uint8_t *)msgs[0], strlen(msgs[0]), 0, NULL));
    OK(borg_store_append_event(st, "f1", BORG_EV_ASSISTANT_TEXT, NULL, (const uint8_t *)msgs[1], strlen(msgs[1]), 0, NULL));
    OK(borg_store_append_event(st, "f1", 30, NULL, (const uint8_t *)"fox in a binary event", 21, 0, NULL));
    OK(borg_store_append_event(st, "f2", BORG_EV_ASSISTANT_TEXT, NULL, (const uint8_t *)msgs[2], strlen(msgs[2]), 0, NULL));
    OK(borg_store_search_wait(st, 10000));
    size_t len;
    uint32_t count;
    OK(borg_store_search(st, "fox", NULL, 10, g_buf, sizeof g_buf, &len, &count));
    CHECK(count == 2); /* non-text kind 30 is not indexed */
    OK(borg_store_search(st, "fox", "f1", 10, g_buf, sizeof g_buf, &len, &count));
    CHECK(count == 1);
    Cur c = {g_buf, len, 0};
    rd_rec(&c);
    CHECK(str_eq(rd_str(&c), "f1"));
    CHECK(rd_u64(&c) == 1);
    CHECK(rd_u32(&c) == BORG_EV_USER_TEXT);
    rd_u64(&c);
    Str snip = rd_str(&c);
    CHECK(snip.len > 0 && memmem(snip.p, snip.len, "[fox]", 5) != NULL);
    OK(borg_store_search(st, "dogs", "f2", 10, g_buf, sizeof g_buf, &len, &count));
    CHECK(count == 0);
    CHECK_RC(borg_store_search(st, "fox", NULL, 1, g_buf, sizeof g_buf, &len, &count), BORG_OK_MORE);
    CHECK(count == 1);
    CHECK_RC(borg_store_search(st, "\"unterminated", NULL, 10, g_buf, sizeof g_buf, &len, &count),
             BORG_ERR_INVALID);
    borg_store_close(st);
    /* Index progress persists: reopening does not duplicate rows. */
    st = open_store("search");
    OK(borg_store_append_event(st, "f2", BORG_EV_USER_TEXT, NULL, (const uint8_t *)"fox again", 9, 0, NULL));
    OK(borg_store_search_wait(st, 10000));
    OK(borg_store_search(st, "fox", NULL, 10, g_buf, sizeof g_buf, &len, &count));
    CHECK(count == 3);
    borg_store_close(st);
    printf("ok   async FTS5 tailer + search (session filter, paging, syntax errors, restart)\n");
}

/* ---- concurrency stress benchmark ------------------------------------------------------ */

enum { WRITERS = 64, READERS = 8 };

typedef struct {
    BorgStore *st;
    int id;
    int ops;
    uint64_t *lat;
    int errors;
} WArg;

static void *writer_worker(void *arg) {
    WArg *a = arg;
    char sid[32];
    snprintf(sid, sizeof sid, "bench-%02d", a->id);
    uint8_t payload[512];
    memset(payload, 'a' + a->id % 26, sizeof payload);
    for (int i = 0; i < a->ops; i++) {
        uint32_t kind = i % 8 == 0 ? BORG_EV_ASSISTANT_TEXT : 30;
        uint64_t t0 = now_ns();
        int32_t rc = borg_store_append_event(a->st, sid, kind, "turn", payload, sizeof payload, 0, NULL);
        a->lat[i] = now_ns() - t0;
        if (rc != BORG_OK) a->errors++;
    }
    return NULL;
}

typedef struct {
    BorgStore *st;
    int id;
    atomic_bool *stop;
    uint64_t reads, rows, errors, max_ns;
    uint8_t *buf;
} RArg;

static void *reader_worker(void *arg) {
    RArg *a = arg;
    char sid[32];
    while (!atomic_load(a->stop)) {
        snprintf(sid, sizeof sid, "bench-%02d", (int)((a->reads * 7 + (uint64_t)a->id) % WRITERS));
        size_t len;
        uint32_t count;
        uint64_t t0 = now_ns();
        int32_t rc = borg_store_read_events(a->st, sid, 0, 100, 0, a->buf, 1 << 17, &len, &count);
        uint64_t dt = now_ns() - t0;
        if (dt > a->max_ns) a->max_ns = dt;
        if (rc != BORG_OK && rc != BORG_OK_MORE) a->errors++;
        a->rows += count;
        a->reads++;
    }
    return NULL;
}

static int cmp_u64(const void *x, const void *y) {
    uint64_t a = *(const uint64_t *)x, b = *(const uint64_t *)y;
    return (a > b) - (a < b);
}

static void test_stress(int ops, bool strict) {
    BorgStore *st = open_store("stress");
    for (int i = 0; i < WRITERS; i++) {
        char sid[32];
        snprintf(sid, sizeof sid, "bench-%02d", i);
        mk_session(st, sid);
    }
    BorgStoreStats before;
    OK(borg_store_stats(st, &before));
    uint64_t *lat = calloc((size_t)WRITERS * (size_t)ops, sizeof(uint64_t));
    CHECK(lat);
    WArg w[WRITERS];
    RArg rd[READERS];
    pthread_t wt[WRITERS], rt[READERS];
    atomic_bool stop = false;
    for (int i = 0; i < READERS; i++) {
        rd[i] = (RArg){.st = st, .id = i, .stop = &stop, .buf = malloc(1 << 17)};
        CHECK(rd[i].buf);
        CHECK(pthread_create(&rt[i], NULL, reader_worker, &rd[i]) == 0);
    }
    uint64_t t0 = now_ns();
    for (int i = 0; i < WRITERS; i++) {
        w[i] = (WArg){.st = st, .id = i, .ops = ops, .lat = lat + (size_t)i * (size_t)ops};
        CHECK(pthread_create(&wt[i], NULL, writer_worker, &w[i]) == 0);
    }
    int werr = 0;
    for (int i = 0; i < WRITERS; i++) {
        pthread_join(wt[i], NULL);
        werr += w[i].errors;
    }
    double secs = (double)(now_ns() - t0) / 1e9;
    atomic_store(&stop, true);
    uint64_t reads = 0, rows = 0, rerr = 0, rmax = 0;
    for (int i = 0; i < READERS; i++) {
        pthread_join(rt[i], NULL);
        reads += rd[i].reads;
        rows += rd[i].rows;
        rerr += rd[i].errors;
        if (rd[i].max_ns > rmax) rmax = rd[i].max_ns;
        free(rd[i].buf);
    }
    size_t total = (size_t)WRITERS * (size_t)ops;
    qsort(lat, total, sizeof(uint64_t), cmp_u64);
    double tput = (double)total / secs;
    double p50 = (double)lat[total / 2] / 1e6, p99 = (double)lat[total * 99 / 100] / 1e6;
    double pmax = (double)lat[total - 1] / 1e6;
    BorgStoreStats s;
    OK(borg_store_stats(st, &s));
    uint64_t batches = s.batches - before.batches;
    OK(borg_store_search_wait(st, 60000));
    BorgStoreStats s2;
    OK(borg_store_stats(st, &s2));
    printf("     stress: %d writers x %d events = %zu events in %.3fs -> %.0f events/s\n", WRITERS, ops, total,
           secs, tput);
    printf("     write latency ms: p50=%.3f p99=%.3f max=%.3f | batches=%llu avg_batch=%.1f max_batch=%llu\n", p50,
           p99, pmax, (unsigned long long)batches, batches ? (double)total / (double)batches : 0.0,
           (unsigned long long)s.max_batch);
    printf("     readers: %d threads, %llu queries (%.0f q/s), %llu rows, max read %.3f ms, read errors %llu\n",
           READERS, (unsigned long long)reads, (double)reads / secs, (unsigned long long)rows, (double)rmax / 1e6,
           (unsigned long long)rerr);
    printf("     SQLITE_BUSY errors=%llu checkpoints=%llu fts_rows_indexed=%llu fts_errors=%llu write_errors=%d\n",
           (unsigned long long)s2.busy_errors, (unsigned long long)s2.checkpoints,
           (unsigned long long)s2.fts_rows_indexed, (unsigned long long)s2.fts_errors, werr);
    CHECK(werr == 0 && rerr == 0);
    CHECK(s2.busy_errors == 0);
    CHECK(s2.fts_errors == 0);
    CHECK(s2.fts_rows_indexed >= total / 8);
    if (strict) {
        CHECK(tput >= 10000.0);
        CHECK(p99 < 15.0);
    }
    /* Every event landed exactly once. */
    size_t len;
    uint32_t count;
    OK(borg_store_read_events(st, "bench-07", (uint64_t)ops - 1, 0, 0, g_buf, sizeof g_buf, &len, &count));
    CHECK(count == 1);
    OK(borg_store_read_events(st, "bench-07", (uint64_t)ops, 0, 0, g_buf, sizeof g_buf, &len, &count));
    CHECK(count == 0);
    free(lat);
    borg_store_close(st);
    printf("ok   concurrency stress (%s)\n", strict ? "strict: >=10k events/s, p99<15ms" : "reported only");
}

typedef struct {
    sqlite3_file base;
    sqlite3_file *real;
} FullTestFile;

static sqlite3_vfs *g_real_vfs = NULL;
static _Atomic bool g_inject_sqlite_full = false;

static int ft_close(sqlite3_file *f) {
    FullTestFile *tf = (FullTestFile *)f;
    return tf->real->pMethods->xClose(tf->real);
}
static int ft_read(sqlite3_file *f, void *buf, int amt, sqlite3_int64 off) {
    FullTestFile *tf = (FullTestFile *)f;
    return tf->real->pMethods->xRead(tf->real, buf, amt, off);
}
static int ft_write(sqlite3_file *f, const void *buf, int amt, sqlite3_int64 off) {
    FullTestFile *tf = (FullTestFile *)f;
    if (atomic_load(&g_inject_sqlite_full)) return SQLITE_FULL;
    return tf->real->pMethods->xWrite(tf->real, buf, amt, off);
}
static int ft_truncate(sqlite3_file *f, sqlite3_int64 sz) {
    FullTestFile *tf = (FullTestFile *)f;
    return tf->real->pMethods->xTruncate(tf->real, sz);
}
static int ft_sync(sqlite3_file *f, int flags) {
    FullTestFile *tf = (FullTestFile *)f;
    if (atomic_load(&g_inject_sqlite_full)) return SQLITE_FULL;
    return tf->real->pMethods->xSync(tf->real, flags);
}
static int ft_file_size(sqlite3_file *f, sqlite3_int64 *sz) {
    FullTestFile *tf = (FullTestFile *)f;
    return tf->real->pMethods->xFileSize(tf->real, sz);
}
static int ft_lock(sqlite3_file *f, int lvl) {
    FullTestFile *tf = (FullTestFile *)f;
    return tf->real->pMethods->xLock(tf->real, lvl);
}
static int ft_unlock(sqlite3_file *f, int lvl) {
    FullTestFile *tf = (FullTestFile *)f;
    return tf->real->pMethods->xUnlock(tf->real, lvl);
}
static int ft_check_reserved(sqlite3_file *f, int *out) {
    FullTestFile *tf = (FullTestFile *)f;
    return tf->real->pMethods->xCheckReservedLock(tf->real, out);
}
static int ft_file_control(sqlite3_file *f, int op, void *arg) {
    FullTestFile *tf = (FullTestFile *)f;
    return tf->real->pMethods->xFileControl(tf->real, op, arg);
}
static int ft_sector_size(sqlite3_file *f) {
    FullTestFile *tf = (FullTestFile *)f;
    return tf->real->pMethods->xSectorSize(tf->real);
}
static int ft_device_chars(sqlite3_file *f) {
    FullTestFile *tf = (FullTestFile *)f;
    return tf->real->pMethods->xDeviceCharacteristics(tf->real);
}

static const sqlite3_io_methods g_ft_methods = {
    1, ft_close, ft_read, ft_write, ft_truncate, ft_sync, ft_file_size,
    ft_lock, ft_unlock, ft_check_reserved, ft_file_control, ft_sector_size, ft_device_chars,
    NULL, NULL, NULL, NULL, NULL, NULL
};

static int ft_open(sqlite3_vfs *vfs, const char *name, sqlite3_file *file, int flags, int *out_flags) {
    (void)vfs;
    FullTestFile *tf = (FullTestFile *)file;
    tf->real = (sqlite3_file *)(tf + 1);
    int rc = g_real_vfs->xOpen(g_real_vfs, name, tf->real, flags, out_flags);
    if (rc == SQLITE_OK) tf->base.pMethods = &g_ft_methods;
    return rc;
}
static int ft_delete(sqlite3_vfs *v, const char *n, int s) { (void)v; return g_real_vfs->xDelete(g_real_vfs, n, s); }
static int ft_access(sqlite3_vfs *v, const char *n, int f, int *r) { (void)v; return g_real_vfs->xAccess(g_real_vfs, n, f, r); }
static int ft_fullpath(sqlite3_vfs *v, const char *n, int no, char *o) { (void)v; return g_real_vfs->xFullPathname(g_real_vfs, n, no, o); }
static int ft_rand(sqlite3_vfs *v, int nb, char *o) { (void)v; return g_real_vfs->xRandomness(g_real_vfs, nb, o); }
static int ft_sleep(sqlite3_vfs *v, int us) { (void)v; return g_real_vfs->xSleep(g_real_vfs, us); }
static int ft_time(sqlite3_vfs *v, double *t) { (void)v; return g_real_vfs->xCurrentTime(g_real_vfs, t); }

static void test_sqlite_full_vfs(void) {
    g_real_vfs = sqlite3_vfs_find(NULL);
    CHECK(g_real_vfs != NULL);
    sqlite3_vfs wrap = *g_real_vfs;
    wrap.iVersion = 1;
    wrap.szOsFile = (int)sizeof(FullTestFile) + g_real_vfs->szOsFile;
    wrap.zName = "borg_full_test_vfs";
    wrap.xOpen = ft_open;
    wrap.xDelete = ft_delete;
    wrap.xAccess = ft_access;
    wrap.xFullPathname = ft_fullpath;
    wrap.xRandomness = ft_rand;
    wrap.xSleep = ft_sleep;
    wrap.xCurrentTime = ft_time;
    CHECK(sqlite3_vfs_register(&wrap, 1) == SQLITE_OK);

    /* 1. Startup SQLITE_FULL -> BORG_ERR_DISK_FULL + descriptive last_error. */
    char dir[1200], db[1300], blobs[1300];
    snprintf(dir, sizeof dir, "%s/full_vfs", g_root);
    CHECK(mkdir(dir, 0700) == 0);
    snprintf(db, sizeof db, "%s/open_full.db", dir);
    snprintf(blobs, sizeof blobs, "%s/blobs", dir);
    atomic_store(&g_inject_sqlite_full, true);
    BorgStore *st = NULL;
    CHECK_RC(borg_store_open(db, "", blobs, 2, &st), BORG_ERR_DISK_FULL);
    CHECK(st == NULL);
    CHECK(strstr(borg_store_last_error(), "full") != NULL);

    /* 2. Mid-session SQLITE_FULL -> seamless failover with borg_store_is_disk_full(st) == 1. */
    atomic_store(&g_inject_sqlite_full, false);
    snprintf(db, sizeof db, "%s/mid_full.db", dir);
    OK(borg_store_open(db, "", blobs, 2, &st));
    CHECK(borg_store_is_degraded(st) == 0 && borg_store_is_disk_full(st) == 0);
    uint64_t cat = 0;
    OK(borg_store_upsert_session(st, "full-s1", NULL, "/root", "/tmp", "claude", "opus", &cat));
    atomic_store(&g_inject_sqlite_full, true);
    BorgCommitResult r = {0};
    const uint8_t p[] = "hit disk full";
    OK(borg_store_append_event(st, "full-s1", 1, "t1", p, sizeof p - 1, 1, &r));
    CHECK(r.seq == 1);
    CHECK(borg_store_is_degraded(st) == 1);
    CHECK(borg_store_is_disk_full(st) == 1);
    char why[256] = "";
    size_t wlen = 0;
    OK(borg_store_degraded_reason(st, why, sizeof why, &wlen));
    CHECK(wlen > 0 && strstr(why, "full") != NULL);
    borg_store_close(st);

    atomic_store(&g_inject_sqlite_full, false);
    CHECK(sqlite3_vfs_register(g_real_vfs, 1) == SQLITE_OK);
    CHECK(sqlite3_vfs_unregister(&wrap) == SQLITE_OK);
}

static void test_memory_only_store(void) {
    BorgStore *st = NULL;
    OK(borg_store_open(":memory:", ":memory:", ":memory:", 2, &st));
    uint64_t cat = 0;
    OK(borg_store_upsert_session(st, "mem-s1", NULL, "/root", "/tmp", "claude", "opus", &cat));
    BorgCommitResult eres = {0};
    const uint8_t payload[] = "hello memory-only journal";
    OK(borg_store_append_event(st, "mem-s1", 1, "t1", payload, sizeof payload - 1, 0, &eres));
    CHECK(eres.seq == 1);
    size_t len = 0;
    uint32_t count = 0;
    OK(borg_store_read_events(st, "mem-s1", 0, 0, 10, g_buf, sizeof g_buf, &len, &count));
    CHECK(count == 1);
    BorgCommitResult cres = {0};
    OK(borg_store_commit_command(st, "mem-cmd-1", "mem-s1", 1, "t1", payload, sizeof payload - 1, 0,
                                 NULL, 0, &cres, NULL, 0, NULL));
    CHECK(!cres.duplicate);
    OK(borg_store_commit_command(st, "mem-cmd-1", "mem-s1", 1, "t1", payload, sizeof payload - 1, 0,
                                 NULL, 0, &cres, NULL, 0, NULL));
    CHECK(cres.duplicate);
    const uint8_t img[] = {137, 80, 78, 71, 13, 10, 26, 10, 1, 2, 3, 4};
    char sha[65];
    OK(borg_store_put_blob(st, img, sizeof img, "image/png", sha));
    uint8_t got[32];
    size_t got_len = 0;
    OK(borg_store_get_blob(st, sha, got, sizeof got, &got_len));
    CHECK(got_len == sizeof img && memcmp(got, img, sizeof img) == 0);
    uint64_t refs = 99;
    OK(borg_store_blob_unref(st, sha, &refs));
    CHECK(refs == 0);
    CHECK_RC(borg_store_get_blob(st, sha, got, sizeof got, &got_len), BORG_ERR_NOT_FOUND);
    CHECK(borg_store_is_degraded(st) == 1);
    CHECK(borg_store_is_disk_full(st) == 0);
    char reason[256] = "dirty";
    size_t rlen = 99;
    OK(borg_store_degraded_reason(st, reason, sizeof reason, &rlen));
    CHECK(rlen == 0 && reason[0] == '\0');
    borg_store_close(st);

    /* Non-disk-full open failure (regular file blocking blob_dir -> ENOTDIR) must return
     * BORG_ERR_IO (not BORG_ERR_DISK_FULL) and populate borg_store_last_error(). */
    char block_path[1200], bad_db[1300], bad_blobs[1300];
    snprintf(block_path, sizeof block_path, "%s/not_a_dir", g_root);
    FILE *bf = fopen(block_path, "wb");
    CHECK(bf != NULL);
    fclose(bf);
    snprintf(bad_db, sizeof bad_db, "%s/journal.db", block_path);
    snprintf(bad_blobs, sizeof bad_blobs, "%s/blobs", block_path);
    BorgStore *bad = NULL;
    CHECK_RC(borg_store_open(bad_db, "", bad_blobs, 2, &bad), BORG_ERR_IO);
    CHECK(bad == NULL);
    const char *lerr = borg_store_last_error();
    CHECK(lerr != NULL && strstr(lerr, "mkdir_p(") != NULL && strstr(lerr, "errno") != NULL);
    CHECK(strcmp(borg_store_strerror(BORG_ERR_DISK_FULL), "disk full") == 0);
    /* Genuine SQLITE_FULL on open must return BORG_ERR_DISK_FULL (distinct from BORG_ERR_IO). */
    test_sqlite_full_vfs();
    printf("ok   memory-only store + distinct open error reporting\n");
}

static void test_mid_session_db_writer_failover(void) {
    char dir[1200], db[1300], sdb[1300], blobs[1300];
    snprintf(dir, sizeof dir, "%s/failover", g_root);
    CHECK(mkdir(dir, 0700) == 0);
    snprintf(db, sizeof db, "%s/journal.db", dir);
    snprintf(sdb, sizeof sdb, "%s/search.db", dir);
    snprintf(blobs, sizeof blobs, "%s/blobs", dir);

    /* Run in a forked child so RLIMIT_FSIZE simulates a 0-bytes-free filesystem on live open FDs. */
    fflush(stdout);
    pid_t kid = fork();
    CHECK(kid >= 0);
    if (kid == 0) {
        BorgStore *st = NULL;
        OK(borg_store_open(db, sdb, blobs, 4, &st));
        CHECK(borg_store_is_degraded(st) == 0);
        uint64_t cat = 0;
        OK(borg_store_upsert_session(st, "pre-s1", NULL, "/root", "/tmp", "claude", "opus", &cat));
        BorgCommitResult r1 = {0};
        const uint8_t p1[] = "before disk full";
        OK(borg_store_append_event(st, "pre-s1", 1, "t1", p1, sizeof p1 - 1, 1, &r1));
        CHECK(r1.seq == 1);
        const uint8_t pre_blob[] = "pre-failover-blob-data";
        char pre_sha[65];
        OK(borg_store_put_blob(st, pre_blob, sizeof pre_blob - 1, "text/plain", pre_sha));

        /* Enforce a 1-byte file size limit: every subsequent write() on open WAL/DB/blob FDs fails (EFBIG -> SQLITE_IOERR). */
        signal(SIGXFSZ, SIG_IGN);
        struct rlimit rl;
        CHECK(getrlimit(RLIMIT_FSIZE, &rl) == 0);
        rl.rlim_cur = 1;
        CHECK(setrlimit(RLIMIT_FSIZE, &rl) == 0);

        /* Next writes must NOT fail with a DB writer error; writer fails over via sqlite3_backup to :memory:. */
        BorgCommitResult r2 = {0};
        const uint8_t p2[] = "after disk full - still works!";
        OK(borg_store_append_event(st, "pre-s1", 1, "t2", p2, sizeof p2 - 1, 1, &r2));
        CHECK(r2.seq == 2);
        CHECK(borg_store_is_degraded(st) == 1);
        CHECK(borg_store_is_disk_full(st) == 0);
        char why[256] = "";
        size_t wlen = 0;
        OK(borg_store_degraded_reason(st, why, sizeof why, &wlen));
        CHECK(wlen > 0 && strstr(why, "sqlite write failed:") != NULL);
        OK(borg_store_upsert_session(st, "post-s2", NULL, "/root", "/tmp", "claude", "opus", &cat));
        OK(borg_store_upsert_plan_item(st, "pre-s1", "item-1", 0, "Free disk space", "in_progress"));
        size_t len = 0;
        uint32_t count = 0;
        OK(borg_store_read_events(st, "pre-s1", 0, 10, 0, g_buf, sizeof g_buf, &len, &count));
        CHECK(count == 2);
        uint8_t got[64];
        size_t got_len = 0;
        OK(borg_store_get_blob(st, pre_sha, got, sizeof got, &got_len));
        CHECK(got_len == sizeof pre_blob - 1 && memcmp(got, pre_blob, got_len) == 0);
        const uint8_t post_blob[] = "post-failover-mem-blob";
        char post_sha[65];
        OK(borg_store_put_blob(st, post_blob, sizeof post_blob - 1, "image/png", post_sha));
        OK(borg_store_get_blob(st, post_sha, got, sizeof got, &got_len));
        CHECK(got_len == sizeof post_blob - 1 && memcmp(got, post_blob, got_len) == 0);
        borg_store_close(st);
        _exit(0);
    }
    int status = 0;
    CHECK(waitpid(kid, &status, 0) == kid);
    CHECK(WIFEXITED(status) && WEXITSTATUS(status) == 0);
    printf("ok   mid-session DB writer error (RLIMIT_FSIZE) seamlessly fails over via sqlite3_backup to :memory:\n");
}

static void test_session_attention(void) {
    BorgStore *st = open_store("attention");
    uint64_t cat = 0;
    CHECK(borg_store_upsert_session(st, "s-attn-1", NULL, "/root", "/ws", "claude", "opus", &cat) == BORG_OK);
    CHECK(borg_store_set_attention(st, "s-attn-1", 3, 1000, 500, 1, "Need API key decision", 1010) == BORG_OK);
    borg_store_close(st);

    st = open_store("attention");

    uint8_t buf[512];
    size_t n = 0;
    CHECK(borg_store_get_attention(st, "s-attn-1", buf, sizeof buf, &n) == BORG_OK);
    CHECK(n > 0);
    Cur c = {buf, n, 0};
    size_t end = rd_rec(&c);
    CHECK(str_eq(rd_str(&c), "s-attn-1"));
    CHECK(rd_u64(&c) == 3);
    CHECK(rd_u64(&c) == 1000);
    CHECK(rd_u64(&c) == 500);
    CHECK(rd_u8(&c) == 1);
    CHECK(str_eq(rd_str(&c), "Need API key decision"));
    CHECK(rd_u64(&c) == 1010);
    CHECK(rd_u64(&c) > 0);
    CHECK(c.off == end);

    CHECK(borg_store_set_attention(st, "s-attn-1", 0, 1000, 1200, 1, "Need API key decision", 1010) == BORG_OK);
    uint32_t cnt = 0;
    CHECK(borg_store_list_attention(st, buf, sizeof buf, &n, &cnt) == BORG_OK);
    CHECK(cnt == 1);
    CHECK(borg_store_set_attention(st, "no-such-session", 1, 1, 0, 0, "", 0) == BORG_ERR_NOT_FOUND);
    borg_store_close(st);
    printf("ok   session_attention ACID persistence\n");
}

int main(int argc, char **argv) {
    const char *base = argc > 1 ? argv[1] : "./testdata";
    snprintf(g_root, sizeof g_root, "%s/run-%d", base, (int)getpid());
    mkdir(base, 0700);
    CHECK(mkdir(g_root, 0700) == 0);
    const char *ops_env = getenv("BORG_BENCH_OPS");
    int ops = ops_env ? atoi(ops_env) : 500;
    bool strict = getenv("BORG_BENCH_STRICT") && strcmp(getenv("BORG_BENCH_STRICT"), "1") == 0;
    printf("borg_store tests in %s (sqlite %s)\n", g_root, sqlite3_libversion());
    test_sessions_and_events();
    test_command_idempotency();
    test_effects();
    test_crash_recovery();
    test_undo_redo();
    test_blobs();
    test_plans_leases_devices();
    test_session_attention();
    test_search();
    test_memory_only_store();
    test_mid_session_db_writer_failover();
    test_stress(ops, strict);
    printf("ALL PASSED (%d checks)\n", g_checks);
    char cmd[1200];
    snprintf(cmd, sizeof cmd, "rm -rf '%s'", g_root);
    return system(cmd) == 0 ? 0 : 1;
}
