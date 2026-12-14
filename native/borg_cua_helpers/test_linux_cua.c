/* Tests for borg-cua-linux. Runs in-process against a mock AT-SPI backend
 * and a mock borg-display (this same binary, re-executed with --socket), and
 * out-of-process against the real helper binary for NDJSON framing.
 *   BORG_CUA_BIN  path of the helper binary under test (framing tests) */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <math.h>
#include <poll.h>
#include <signal.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <unistd.h>

#include "cua_helper.h"

#ifdef CUA_HAVE_DBUS
#include <dbus/dbus.h>
#endif
#ifndef CUA_NO_PNG
#include <png.h>
#endif

static int failures, checks;

#define CHECK(cond, ...)                                                   \
    do {                                                                   \
        checks++;                                                          \
        if (!(cond)) {                                                     \
            failures++;                                                    \
            fprintf(stderr, "FAIL %s:%d: %s: ", __FILE__, __LINE__, #cond); \
            fprintf(stderr, __VA_ARGS__);                                  \
            fputc('\n', stderr);                                           \
        }                                                                  \
    } while (0)

/* ---- mock borg-display ---------------------------------------------------- */

static const unsigned char TINY_PNG[] = {
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52, 0x00, 0x00,
    0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f, 0x15, 0xc4, 0x89, 0x00, 0x00, 0x00,
    0x0d, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0xf8, 0xcf, 0xc0, 0xf0, 0x1f, 0x00, 0x05, 0x00, 0x01, 0xff,
    0x89, 0x99, 0x3d, 0x1d, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
};

static void mock_log(const char *dir, const char *line) {
    char *path = cua_asprintf("%s/events.log", dir);
    FILE *f = fopen(path, "a");
    if (f) {
        fprintf(f, "%s\n", line);
        fclose(f);
    }
    free(path);
}

static char *mock_handle(const char *dir, const char *line, size_t len) {
    char err[160];
    jv *r = jv_parse(line, len, err, sizeof err);
    jv *res = jv_obj();
    jv *out = jv_obj();
    const char *op = r ? jv_getstr(r, "op") : NULL;
    if (!op) {
        jv_set(out, "ok", jv_bool(false));
        jv_set(out, "error", jv_str("bad request"));
        goto send;
    }
    char *dumped = jv_dumps(r);
    mock_log(dir, dumped);
    free(dumped);
    if (!strcmp(op, "info")) {
        jv_set(res, "renderer_lost", jv_bool(false));
        jv_set(res, "reset_detection", jv_bool(true));
        jv_set(res, "renderer_error", jv_null());
        jv_set(res, "width", jv_int(640));
        jv_set(res, "height", jv_int(480));
        jv_set(res, "gl_renderer", jv_str("mock"));
        jv_set(res, "render_node", jv_null());
        jv_set(res, "hardware", jv_bool(false));
        jv_set(res, "dmabuf", jv_bool(false));
        jv_set(res, "pointer_constraint", jv_null());
    } else if (!strcmp(op, "windows")) {
        jv *w = jv_obj();
        jv_set(w, "id", jv_int(7));
        jv_set(w, "title", jv_str("Mock"));
        jv_set(w, "app_id", jv_str("mock.app"));
        jv_set(w, "pid", jv_int(1));
        jv *b = jv_obj();
        jv_set(b, "x", jv_int(10));
        jv_set(b, "y", jv_int(20));
        jv_set(b, "width", jv_int(300));
        jv_set(b, "height", jv_int(200));
        jv_set(w, "bounds", b);
        jv_set(w, "focused", jv_bool(true));
        jv_set(res, "windows", jv_push(jv_arr(), w));
    } else if (!strcmp(op, "screenshot")) {
        /* a test-provided big.png stands in for a 4K capture */
        char *big_path = cua_asprintf("%s/big.png", dir), *big = NULL;
        size_t big_len = 0;
        if (!cua_read_file(big_path, (size_t)64 << 20, &big, &big_len)) big_len = 0;
        const char *path = jv_getstr(r, "path");
        int fd = path ? open(path, O_WRONLY | O_CREAT | O_TRUNC, 0600) : -1;
        if (fd >= 0) {
            for (size_t done = 0, total = big_len ? big_len : sizeof TINY_PNG; done < total;) {
                ssize_t n = write(fd, (big_len ? (const unsigned char *)big : TINY_PNG) + done, total - done);
                if (n <= 0) break;
                done += (size_t)n;
            }
            close(fd);
        }
        free(big);
        free(big_path);
        jv_set(res, "width", jv_int(1));
        jv_set(res, "height", jv_int(1));
    } else if (!strcmp(op, "focus")) {
        jv_set(res, "focused", jv_bool(true));
    } else if (!strcmp(op, "type")) {
        jv_set(res, "typed", jv_int(1));
    } else if (strcmp(op, "pointer_move") && strcmp(op, "button") && strcmp(op, "key") && strcmp(op, "axis")) {
        jv_set(out, "ok", jv_bool(false));
        jv_set(out, "error", jv_str("unknown op"));
        goto send;
    }
    jv_set(out, "ok", jv_bool(true));
    jv_set(out, "result", res);
    res = NULL;
send:
    jv_free(res);
    jv_free(r);
    sbuf b = {0};
    jv_dump(out, &b);
    sbuf_putc(&b, '\n');
    jv_free(out);
    return sbuf_take(&b);
}

/* borg-display --socket NAME --control PATH --size WxH */
static int mock_display(int argc, char **argv) {
    const char *control = NULL, *socket_name = NULL;
    for (int i = 1; i + 1 < argc; i++) {
        if (!strcmp(argv[i], "--control")) control = argv[i + 1];
        if (!strcmp(argv[i], "--socket")) socket_name = argv[i + 1];
    }
    if (!control || !socket_name) return 2;
    char *dir = cua_strdup(control);
    *strrchr(dir, '/') = 0;
    int ls = socket(AF_UNIX, SOCK_STREAM, 0);
    struct sockaddr_un addr = {.sun_family = AF_UNIX};
    snprintf(addr.sun_path, sizeof addr.sun_path, "%s", control);
    if (bind(ls, (struct sockaddr *)&addr, sizeof addr) != 0 || listen(ls, 4) != 0) return 3;
    printf("{\"ready\":true,\"reset_detection\":true,\"renderer_lost\":false,\"renderer_error\":null,"
           "\"wayland_display\":\"%s\",\"control\":\"%s\",\"width\":640,\"height\":480,\"gl_renderer\":\"mock\","
           "\"render_node\":null,\"hardware\":false,\"dmabuf\":false}\n",
           socket_name, control);
    fflush(stdout);
    struct pollfd fds[8];
    sbuf bufs[8];
    memset(bufs, 0, sizeof bufs);
    int n = 1, owner = -1;
    fds[0] = (struct pollfd){ls, POLLIN, 0};
    while (1) {
        if (poll(fds, (nfds_t)n, -1) < 0) continue;
        if (fds[0].revents & POLLIN) {
            int c = accept(ls, NULL, NULL);
            if (c >= 0 && n < 8) {
                fds[n] = (struct pollfd){c, POLLIN, 0};
                memset(&bufs[n], 0, sizeof bufs[n]);
                if (owner < 0) owner = c; /* the first connection is the owner */
                n++;
            }
        }
        for (int i = 1; i < n; i++) {
            if (!fds[i].revents) continue;
            char chunk[4096];
            ssize_t got = read(fds[i].fd, chunk, sizeof chunk);
            if (got <= 0) {
                if (fds[i].fd == owner) {
                    /* owner gone: the compositor exits and removes its socket */
                    unlink(control);
                    mock_log(dir, "owner-closed");
                    free(dir);
                    return 0;
                }
                close(fds[i].fd);
                sbuf_free(&bufs[i]);
                fds[i] = fds[n - 1];
                bufs[i] = bufs[n - 1];
                n--;
                i--;
                continue;
            }
            sbuf_putn(&bufs[i], chunk, (size_t)got);
            char *nl;
            while ((nl = memchr(bufs[i].data, '\n', bufs[i].len))) {
                size_t len = (size_t)(nl - bufs[i].data);
                char *reply = mock_handle(dir, bufs[i].data, len);
                ssize_t w = write(fds[i].fd, reply, strlen(reply));
                (void)w;
                free(reply);
                memmove(bufs[i].data, nl + 1, bufs[i].len - len - 1);
                bufs[i].len -= len + 1;
            }
        }
    }
}

/* ---- mock AT-SPI backend -------------------------------------------------- */

typedef struct {
    const char *ref, *parent;
    char name[64];
    unsigned role;
    uint64_t states;
    unsigned ifaces;
    const char *text;
    const char *actions; /* comma separated */
    bool dead;
} mnode;

#define S(x) ((uint64_t)1 << (x))
#define USABLE (S(CUA_STATE_ENABLED) | S(CUA_STATE_SHOWING))

static mnode MOCK[] = {
    {"app|/app", NULL, "Mock App", 75, USABLE, 0, NULL, NULL, false},
    {"app|/win", "app|/app", "Mock Window", 23, USABLE | S(CUA_STATE_ACTIVE), CUA_IF_COMPONENT, NULL, NULL, false},
    {"app|/btn", "app|/win", "Bump", 43, USABLE, CUA_IF_COMPONENT | CUA_IF_ACTION, NULL, "click", false},
    {"app|/entry", "app|/win", "Name", 79, USABLE | S(CUA_STATE_FOCUSED), CUA_IF_TEXT, "abc", "activate", false},
    {"app|/pw", "app|/win", "Password", CUA_ROLE_PASSWORD_TEXT, USABLE, CUA_IF_TEXT, "hunter2", "activate", false},
    {"app|/label", "app|/win", "clicks 0", 29, USABLE, CUA_IF_TEXT, "clicks 0", NULL, false},
};
#define NMOCK (sizeof MOCK / sizeof *MOCK)
static int mock_clicks, mock_set_text_calls;
static char mock_last_text[256];

static mnode *mfind(const char *ref) {
    for (size_t i = 0; i < NMOCK; i++)
        if (!strcmp(MOCK[i].ref, ref) && !MOCK[i].dead) return &MOCK[i];
    return NULL;
}
static bool mgone(const char *ref, cua_error *e) { return cua_fail(e, "mock: no object %s", ref); }
static bool m_connect(void *c, cua_error *e) { (void)c; (void)e; return true; }
static void m_destroy(void *c) { (void)c; }
static bool m_children(void *c, const char *ref, size_t limit, cua_strv *out, cua_error *e) {
    (void)c;
    if (!mfind(ref)) return mgone(ref, e);
    for (size_t i = 0; i < NMOCK && out->n < limit; i++)
        if (MOCK[i].parent && !strcmp(MOCK[i].parent, ref) && !MOCK[i].dead) cua_strv_push(out, MOCK[i].ref);
    return true;
}
static bool m_apps(void *c, cua_strv *out, cua_error *e) { (void)c; (void)e; cua_strv_push(out, "app|/app"); return true; }
static size_t m_count(void *c, const char *ref) {
    cua_strv v = {0};
    m_children(c, ref, 1000, &v, NULL);
    size_t n = v.n;
    cua_strv_free(&v);
    return n;
}
static bool m_parent(void *c, const char *ref, char **out, cua_error *e) {
    (void)c;
    mnode *m = mfind(ref);
    if (!m) return mgone(ref, e);
    *out = m->parent ? cua_strdup(m->parent) : NULL;
    return true;
}
static bool m_pid(void *c, const char *app, long *pid) { (void)c; (void)app; *pid = 4242; return true; }
static bool m_name(void *c, const char *ref, char **out, cua_error *e) {
    (void)c;
    mnode *m = mfind(ref);
    if (!m) return mgone(ref, e);
    *out = cua_strdup(m->name);
    return true;
}
static bool m_role(void *c, const char *ref, unsigned *role, cua_error *e) {
    (void)c;
    mnode *m = mfind(ref);
    if (!m) return mgone(ref, e);
    *role = m->role;
    return true;
}
static bool m_state(void *c, const char *ref, uint64_t *bits, cua_error *e) {
    (void)c;
    mnode *m = mfind(ref);
    if (!m) return mgone(ref, e);
    *bits = m->states;
    return true;
}
static unsigned m_ifaces(void *c, const char *ref) { (void)c; mnode *m = mfind(ref); return m ? m->ifaces : 0; }
static bool m_extents(void *c, const char *ref, int coord, int out[4], cua_error *e) {
    (void)c; (void)coord;
    if (!mfind(ref)) return mgone(ref, e);
    out[0] = 5; out[1] = 6; out[2] = 100; out[3] = 30;
    return true;
}
static bool m_text(void *c, const char *ref, char **out, cua_error *e) {
    (void)c;
    mnode *m = mfind(ref);
    if (!m || !m->text) return cua_fail(e, "no text");
    *out = cua_strdup(m->text);
    return true;
}
static bool m_actions(void *c, const char *ref, cua_strv *out, cua_error *e) {
    (void)c;
    mnode *m = mfind(ref);
    if (!m || !m->actions) return cua_fail(e, "no actions");
    char *copy = cua_strdup(m->actions);
    for (char *tok = strtok(copy, ","); tok; tok = strtok(NULL, ",")) cua_strv_push(out, tok);
    free(copy);
    return true;
}
static bool m_do(void *c, const char *ref, int index, bool *ok, cua_error *e) {
    (void)c; (void)index;
    if (!mfind(ref)) return mgone(ref, e);
    mock_clicks++;
    snprintf(mfind("app|/label")->name, sizeof MOCK[0].name, "clicks %d", mock_clicks);
    *ok = true;
    return true;
}
static bool m_set(void *c, const char *ref, const char *text, bool *ok, cua_error *e) {
    (void)c; (void)ref; (void)e;
    mock_set_text_calls++;
    snprintf(mock_last_text, sizeof mock_last_text, "%s", text);
    *ok = true;
    return true;
}

static int mock_sel_start = -1, mock_sel_end = -1, mock_caret = -1;
static bool m_set_sel(void *c, const char *ref, int start, int end, bool *ok, cua_error *e) {
    (void)c;
    if (!mfind(ref)) return mgone(ref, e);
    mock_sel_start = start;
    mock_sel_end = end;
    *ok = true;
    return true;
}
static bool m_set_caret(void *c, const char *ref, int offset, bool *ok, cua_error *e) {
    (void)c;
    if (!mfind(ref)) return mgone(ref, e);
    mock_caret = offset;
    *ok = true;
    return true;
}

static cua_a11y_backend MOCK_BACKEND = {
    NULL, m_connect, m_destroy, m_apps, m_children, m_count, m_parent, m_pid, m_name, m_role, m_state,
    m_ifaces, m_extents, m_text, m_actions, m_do, m_set, m_set_sel, m_set_caret,
};

/* ---- helpers -------------------------------------------------------------- */

static jv *rpc(cua_helper *h, const char *line) {
    char *resp = cua_handle_line(h, line, strlen(line));
    char err[160];
    jv *v = jv_parse(resp, strlen(resp), err, sizeof err);
    if (!v) fprintf(stderr, "unparsable response: %s\n", resp);
    free(resp);
    return v;
}

static jv *rpcf(cua_helper *h, const char *fmt, ...) CUA_PRINTF(2, 3);
static jv *rpcf(cua_helper *h, const char *fmt, ...) {
    va_list ap;
    va_start(ap, fmt);
    char *line = NULL;
    if (vasprintf(&line, fmt, ap) < 0) line = NULL;
    va_end(ap);
    jv *v = rpc(h, line ? line : "");
    free(line);
    return v;
}

static bool ok(const jv *r) { return r && jv_is_true(jv_get(r, "ok")); }
static const char *errmsg(const jv *r) { const char *s = r ? jv_getstr(r, "error") : NULL; return s ? s : ""; }
static const jv *res(const jv *r) { return jv_get(r, "result"); }

static const jv *node_named(const jv *nodes, const char *name) {
    for (size_t i = 0; nodes && i < nodes->n; i++)
        if (!strcmp(jv_getstr(nodes->items[i], "name"), name)) return nodes->items[i];
    return NULL;
}

/* A clean desktop environment: no compositor, no display session. */
static void isolate_env(void) {
    static const char *const vars[] = {"WAYLAND_DISPLAY", "DISPLAY", "NIRI_SOCKET", "SWAYSOCK",
                                       "HYPRLAND_INSTANCE_SIGNATURE", "BORG_DISPLAY_RENDER_NODE", NULL};
    for (const char *const *v = vars; *v; v++) unsetenv(*v);
}

/* ---- tests ---------------------------------------------------------------- */

static void test_json(void) {
    char err[160];
    const char *good = "{\"a\":[1,-2.5,true,null,\"\\u00e9\\ud83d\\ude00\\n\"],\"b\":{}}";
    jv *v = jv_parse(good, strlen(good), err, sizeof err);
    CHECK(v != NULL, "%s", err);
    char *s = jv_dumps(v);
    CHECK(!strcmp(s, "{\"a\":[1,-2.5,true,null,\"\xc3\xa9\xf0\x9f\x98\x80\\n\"],\"b\":{}}"), "dump %s", s);
    free(s);
    jv_free(v);
    const char *bad[] = {"", "{", "{\"a\":}", "[1,]", "\"\\ud800\"", "\"\xff\"", "01", "{\"a\":1} x", "\"a\nb\"",
                         "nul", "{\"a\" 1}", "[\"\\x\"]"};
    for (size_t i = 0; i < sizeof bad / sizeof *bad; i++) {
        v = jv_parse(bad[i], strlen(bad[i]), err, sizeof err);
        CHECK(!v && !strncmp(err, "invalid JSON", 12), "accepted %s", bad[i]);
        jv_free(v);
    }
    sbuf deep = {0};
    for (int i = 0; i < 200; i++) sbuf_putc(&deep, '[');
    v = jv_parse(deep.data, deep.len, err, sizeof err);
    CHECK(!v && strstr(err, "too deep"), "deep nesting: %s", err);
    sbuf_free(&deep);
}

static void test_protocol(cua_helper *h) {
    jv *r = rpc(h, "not json");
    CHECK(!ok(r) && strstr(errmsg(r), "invalid JSON"), "%s", errmsg(r));
    jv_free(r);
    r = rpc(h, "[1,2]");
    CHECK(!ok(r) && !strcmp(errmsg(r), "request must be a JSON object"), "%s", errmsg(r));
    jv_free(r);
    r = rpc(h, "{}");
    CHECK(!ok(r) && !strcmp(errmsg(r), "op is required"), "%s", errmsg(r));
    jv_free(r);
    r = rpc(h, "{\"op\":\"teleport\"}");
    CHECK(!ok(r) && !strcmp(errmsg(r), "unsupported operation: teleport"), "%s", errmsg(r));
    jv_free(r);
    r = rpc(h, "{\"op\":\"list_windows\",\"display\":\"remote\"}");
    CHECK(!ok(r) && !strcmp(errmsg(r), "display must be \"desktop\" or \"private\""), "%s", errmsg(r));
    jv_free(r);
    r = rpc(h, "{\"op\":\"list_windows\",\"display\":7}");
    CHECK(!ok(r) && strstr(errmsg(r), "display must be"), "%s", errmsg(r));
    jv_free(r);
    /* request bound */
    size_t big = CUA_MAX_REQUEST + 1;
    char *line = cua_malloc(big + 1);
    memset(line, ' ', big);
    memcpy(line, "{\"op\":\"capabilities\"}", 21);
    line[big] = 0;
    char *resp = cua_handle_line(h, line, big);
    CHECK(strstr(resp, "request exceeds 128 KiB") != NULL, "%s", resp);
    free(resp);
    free(line);
    r = rpc(h, "{\"op\":\"screenshot\",\"scope\":\"moon\"}");
    CHECK(!ok(r) && strstr(errmsg(r), "scope must be"), "%s", errmsg(r));
    jv_free(r);
    r = rpc(h, "{\"op\":\"attach_display\",\"display_id\":\"XYZ\"}");
    CHECK(!ok(r) && strstr(errmsg(r), "16-hex-digit"), "%s", errmsg(r));
    jv_free(r);
    r = rpc(h, "{\"op\":\"stop_display\"}");
    CHECK(ok(r) && !jv_is_true(jv_get(res(r), "running")) && !jv_is_true(jv_get(res(r), "stopped")), "stop idle");
    jv_free(r);
}

static void test_capabilities(cua_helper *h) {
    jv *r = rpc(h, "{\"op\":\"capabilities\"}");
    CHECK(ok(r), "%s", errmsg(r));
    const jv *c = res(r);
    CHECK(!strcmp(jv_getstr(c, "platform"), "linux") && !strcmp(jv_getstr(c, "backend"), "AT-SPI2"), "identity");
    CHECK(jv_is_true(jv_get(c, "desktop_available")), "mock a11y should be available");
    static const char *const keys[] = {"session_type", "operations", "window_backend", "capture_scopes",
                                       "input_backend", "input_coordinate_space", "limitations", "private_display"};
    for (size_t i = 0; i < sizeof keys / sizeof *keys; i++) CHECK(jv_get(c, keys[i]) != NULL, "missing %s", keys[i]);
    const jv *ops = jv_get(c, "operations");
    CHECK(ops && ops->kind == JV_ARR && ops->n >= 6, "operations");
    const char *first[] = {"capabilities", "list_windows", "observe", "screenshot", "click", "set_value"};
    for (size_t i = 0; ops && i < 6 && i < ops->n; i++)
        CHECK(!strcmp(ops->items[i]->str, first[i]), "op %zu is %s", i, ops->items[i]->str);
    /* no display session: input ops are not offered for the desktop */
    bool has_type = false, has_launch = false;
    for (size_t i = 0; ops && i < ops->n; i++) {
        has_type |= !strcmp(ops->items[i]->str, "type_text");
        has_launch |= !strcmp(ops->items[i]->str, "launch");
    }
    const jv *pd = jv_get(c, "private_display");
    bool avail = jv_is_true(jv_get(pd, "available"));
    CHECK(has_launch == avail && has_type == avail, "private ops follow availability");
    CHECK(jv_is_null(jv_get(c, "session_type")) && jv_is_null(jv_get(c, "input_backend")), "no session");
    const jv *scopes = jv_get(c, "capture_scopes");
    CHECK(scopes && scopes->kind == JV_ARR && scopes->n == 0, "no capture scopes without a session");
    CHECK(pd && jv_get(pd, "operations") && jv_get(pd, "limitations") && jv_get(pd, "render_nodes"), "private shape");
    bool mentions_input = false;
    const jv *lim = jv_get(c, "limitations");
    for (size_t i = 0; lim && i < lim->n; i++) mentions_input |= strstr(lim->items[i]->str, "Input injection unavailable") != NULL;
    CHECK(mentions_input, "limitations explain missing input");
    jv_free(r);
}

static void test_windows_observe(cua_helper *h) {
    jv *r = rpc(h, "{\"op\":\"list_windows\"}");
    CHECK(ok(r), "%s", errmsg(r));
    const jv *wins = jv_get(res(r), "windows");
    CHECK(wins && wins->n == 1, "one window");
    CHECK(jv_is_null(jv_get(res(r), "window_backend")), "no compositor backend");
    char *wid = cua_strdup(wins && wins->n ? jv_getstr(wins->items[0], "id") : "?");
    CHECK(!strcmp(jv_getstr(wins->items[0], "title"), "Mock Window") &&
              jv_is_true(jv_get(wins->items[0], "accessible")) && jv_is_true(jv_get(wins->items[0], "active")) &&
              !strcmp(jv_getstr(wins->items[0], "application"), "Mock App"),
          "window entry");
    CHECK(!strncmp(wid, h->epoch, 12) && wid[12] == ':', "epoch-scoped id %s", wid);
    jv_free(r);

    r = rpcf(h, "{\"op\":\"observe\",\"window_id\":\"%s\",\"max_nodes\":0}", wid);
    CHECK(!ok(r) && !strcmp(errmsg(r), "max_nodes must be between 1 and 1000"), "%s", errmsg(r));
    jv_free(r);
    r = rpcf(h, "{\"op\":\"observe\",\"window_id\":\"%s\",\"max_nodes\":1001}", wid);
    CHECK(!ok(r), "max_nodes upper bound");
    jv_free(r);
    r = rpc(h, "{\"op\":\"observe\",\"window_id\":\"nope:1\"}");
    CHECK(!ok(r) && !strcmp(errmsg(r), "stale or unknown window_id; list_windows again"), "%s", errmsg(r));
    jv_free(r);

    /* truncation: BFS keeps the window and its first child */
    r = rpcf(h, "{\"op\":\"observe\",\"window_id\":\"%s\",\"max_nodes\":2}", wid);
    CHECK(ok(r) && jv_is_true(jv_get(res(r), "truncated")) && jv_get(res(r), "nodes")->n == 2, "truncated tree");
    jv_free(r);

    r = rpcf(h, "{\"op\":\"observe\",\"window_id\":\"%s\"}", wid);
    CHECK(ok(r), "%s", errmsg(r));
    const jv *nodes = jv_get(res(r), "nodes");
    CHECK(nodes && nodes->n == 5 && !jv_is_true(jv_get(res(r), "truncated")), "full tree");
    CHECK(strlen(jv_getstr(res(r), "observation_id")) == 32, "uuid-simple observation id");
    CHECK(!strcmp(jv_getstr(res(r), "coordinate_space"), "AT-SPI screen logical coordinates"), "coordinate space");
    const jv *root = nodes ? nodes->items[0] : NULL;
    CHECK(root && jv_is_null(jv_get(root, "parent")) && !strcmp(jv_getstr(root, "role"), "frame"), "root node");
    const jv *btn = node_named(nodes, "Bump"), *pw = node_named(nodes, "Password"), *entry = node_named(nodes, "Name");
    CHECK(btn && !strcmp(jv_getstr(btn, "role"), "button") && jv_get(btn, "bounds") &&
              !strcmp(jv_getstr(btn, "parent"), jv_getstr(root, "id")) && jv_get(btn, "actions"),
          "button node");
    CHECK(pw && !strcmp(jv_getstr(pw, "role"), "password text") && !jv_get(pw, "text"), "password text never exposed");
    CHECK(entry && !strcmp(jv_getstr(entry, "text"), "abc") && jv_is_true(jv_get(entry, "focused")), "entry text");
    char *obs = cua_strdup(jv_getstr(res(r), "observation_id"));
    char *btn_id = cua_strdup(jv_getstr(btn, "id")), *pw_id = cua_strdup(jv_getstr(pw, "id"));
    char *entry_id = cua_strdup(jv_getstr(entry, "id")), *label_id = cua_strdup(jv_getstr(node_named(nodes, "clicks 0"), "id"));
    jv_free(r);

    /* diff: unknown baseline */
    r = rpcf(h, "{\"op\":\"observe\",\"window_id\":\"%s\",\"since\":\"deadbeef\"}", wid);
    CHECK(!ok(r) && !strcmp(errmsg(r), "unknown diff baseline; observe without since"), "%s", errmsg(r));
    jv_free(r);
    /* diff: rename one node, remove another */
    snprintf(mfind("app|/label")->name, sizeof MOCK[0].name, "renamed");
    mfind("app|/entry")->dead = true;
    r = rpcf(h, "{\"op\":\"observe\",\"window_id\":\"%s\",\"since\":\"%s\"}", wid, obs);
    CHECK(ok(r), "%s", errmsg(r));
    const jv *changed = jv_get(res(r), "changed"), *removed = jv_get(res(r), "removed");
    CHECK(changed && changed->n == 1 && !strcmp(jv_getstr(changed->items[0], "id"), label_id) &&
              !strcmp(jv_getstr(changed->items[0], "name"), "renamed"),
          "changed holds the full renamed node");
    CHECK(removed && removed->n == 1 && !strcmp(removed->items[0]->str, entry_id), "removed holds the entry id");
    CHECK(!jv_get(res(r), "nodes"), "diff has no nodes");
    free(obs);
    obs = cua_strdup(jv_getstr(res(r), "observation_id"));
    jv_free(r);
    /* the old baseline was replaced */
    r = rpcf(h, "{\"op\":\"observe\",\"window_id\":\"%s\",\"since\":\"%s\"}", wid, obs);
    CHECK(ok(r) && jv_get(res(r), "changed")->n == 0 && jv_get(res(r), "removed")->n == 0, "empty diff");
    free(obs);
    obs = cua_strdup(jv_getstr(res(r), "observation_id"));
    jv_free(r);
    MOCK[3].dead = false; /* app|/entry */
    snprintf(mfind("app|/label")->name, sizeof MOCK[0].name, "clicks 0");

    /* click: needs the latest observation */
    r = rpcf(h, "{\"op\":\"click\",\"window_id\":\"%s\",\"element_id\":\"%s\",\"observation_id\":\"stale\"}", wid, btn_id);
    CHECK(!ok(r) && strstr(errmsg(r), "stale observation_id"), "%s", errmsg(r));
    jv_free(r);
    r = rpcf(h, "{\"op\":\"observe\",\"window_id\":\"%s\"}", wid);
    free(obs);
    obs = cua_strdup(jv_getstr(res(r), "observation_id"));
    jv_free(r);
    r = rpcf(h, "{\"op\":\"click\",\"window_id\":\"%s\",\"element_id\":\"%s\",\"observation_id\":\"%s\"}", wid, btn_id, obs);
    CHECK(ok(r) && mock_clicks == 1, "%s", errmsg(r));
    CHECK(ok(r) && node_named(jv_get(res(r), "nodes"), "clicks 1") && jv_is_true(jv_get(res(r), "dispatched")) &&
              !strcmp(jv_getstr(res(r), "action"), "click") && jv_is_true(jv_get(res(r), "tree_settled")),
          "click result carries the settled re-observation");
    jv_free(r);
    /* the observation was consumed by the effect */
    r = rpcf(h, "{\"op\":\"click\",\"window_id\":\"%s\",\"element_id\":\"%s\",\"observation_id\":\"%s\"}", wid, btn_id, obs);
    CHECK(!ok(r) && strstr(errmsg(r), "stale observation_id") && mock_clicks == 1, "%s", errmsg(r));
    jv_free(r);
    /* no coordinate fallback for elements without a click action */
    r = rpcf(h, "{\"op\":\"observe\",\"window_id\":\"%s\"}", wid);
    free(obs);
    obs = cua_strdup(jv_getstr(res(r), "observation_id"));
    jv_free(r);
    r = rpcf(h, "{\"op\":\"click\",\"window_id\":\"%s\",\"element_id\":\"%s\",\"observation_id\":\"%s\"}", wid, label_id, obs);
    CHECK(!ok(r) && strstr(errmsg(r), "no coordinate fallback performed"), "%s", errmsg(r));
    jv_free(r);

    /* set_value on PasswordText is refused, and consumes the observation */
    r = rpcf(h, "{\"op\":\"observe\",\"window_id\":\"%s\"}", wid);
    free(obs);
    obs = cua_strdup(jv_getstr(res(r), "observation_id"));
    jv_free(r);
    r = rpcf(h, "{\"op\":\"set_value\",\"window_id\":\"%s\",\"element_id\":\"%s\",\"observation_id\":\"%s\",\"text\":\"pw\"}",
             wid, pw_id, obs);
    CHECK(!ok(r) && !strcmp(errmsg(r), "password entry requires a human") && mock_set_text_calls == 0, "%s", errmsg(r));
    jv_free(r);
    r = rpcf(h, "{\"op\":\"set_value\",\"window_id\":\"%s\",\"element_id\":\"%s\",\"observation_id\":\"%s\",\"text\":\"x\"}",
             wid, entry_id, obs);
    CHECK(!ok(r) && strstr(errmsg(r), "stale observation_id"), "%s", errmsg(r));
    jv_free(r);
    /* set_value on a normal entry works, text bound enforced */
    r = rpcf(h, "{\"op\":\"observe\",\"window_id\":\"%s\"}", wid);
    free(obs);
    obs = cua_strdup(jv_getstr(res(r), "observation_id"));
    jv_free(r);
    r = rpcf(h, "{\"op\":\"set_value\",\"window_id\":\"%s\",\"element_id\":\"%s\",\"observation_id\":\"%s\",\"text\":\"h\\u00e9llo\"}",
             wid, entry_id, obs);
    CHECK(ok(r) && mock_set_text_calls == 1 && !strcmp(mock_last_text, "h\xc3\xa9llo"), "%s", errmsg(r));
    jv_free(r);
    /* an element that changed since observation is refused */
    r = rpcf(h, "{\"op\":\"observe\",\"window_id\":\"%s\"}", wid);
    free(obs);
    obs = cua_strdup(jv_getstr(res(r), "observation_id"));
    jv_free(r);
    snprintf(mfind("app|/btn")->name, sizeof MOCK[0].name, "Delete");
    r = rpcf(h, "{\"op\":\"click\",\"window_id\":\"%s\",\"element_id\":\"%s\",\"observation_id\":\"%s\"}", wid, btn_id, obs);
    CHECK(!ok(r) && strstr(errmsg(r), "element changed since observation") && mock_clicks == 1, "%s", errmsg(r));
    jv_free(r);
    snprintf(mfind("app|/btn")->name, sizeof MOCK[0].name, "Bump");
    /* desktop input without a session is reported, not attempted */
    r = rpcf(h, "{\"op\":\"key\",\"window_id\":\"%s\",\"keys\":\"ctrl+s\"}", wid);
    CHECK(!ok(r) && strstr(errmsg(r), "input injection unavailable"), "%s", errmsg(r));
    jv_free(r);
    free(obs);
    free(wid);
    free(btn_id);
    free(pw_id);
    free(entry_id);
    free(label_id);
}

static void test_secondary_select_apps(cua_helper *h) {
    jv *r = rpc(h, "{\"op\":\"list_windows\"}");
    char *wid = cua_strdup(jv_getstr(jv_get(res(r), "windows")->items[0], "id"));
    jv_free(r);
    /* entry gets a second action so secondary actions can be selected */
    mfind("app|/entry")->actions = "activate,menu";

    r = rpcf(h, "{\"op\":\"observe\",\"window_id\":\"%s\"}", wid);
    CHECK(ok(r), "%s", errmsg(r));
    char *obs = cua_strdup(jv_getstr(res(r), "observation_id"));
    const jv *nodes = jv_get(res(r), "nodes");
    char *btn_id = cua_strdup(jv_getstr(node_named(nodes, "Bump"), "id"));
    char *entry_id = cua_strdup(jv_getstr(node_named(nodes, "Name"), "id"));
    char *pw_id = cua_strdup(jv_getstr(node_named(nodes, "Password"), "id"));
    const jv *btn_actions = jv_get(node_named(nodes, "Bump"), "actions");
    CHECK(btn_actions && btn_actions->n == 1 && !strcmp(btn_actions->items[0]->str, "click"), "single action");
    jv_free(r);

    /* secondary action: needs the latest observation and a known action name */
    r = rpcf(h, "{\"op\":\"perform_secondary_action\",\"window_id\":\"%s\",\"element_id\":\"%s\",\"observation_id\":\"stale\",\"action\":\"activate\"}", wid, entry_id);
    CHECK(!ok(r) && strstr(errmsg(r), "stale observation_id"), "%s", errmsg(r));
    jv_free(r);
    r = rpcf(h, "{\"op\":\"perform_secondary_action\",\"window_id\":\"%s\",\"element_id\":\"%s\",\"observation_id\":\"%s\",\"action\":\"explode\"}", wid, entry_id, obs);
    CHECK(!ok(r) && strstr(errmsg(r), "no secondary action \"explode\"") && strstr(errmsg(r), "activate, menu"), "%s", errmsg(r));
    jv_free(r);
    int before = mock_clicks;
    r = rpcf(h, "{\"op\":\"perform_secondary_action\",\"window_id\":\"%s\",\"element_id\":\"%s\",\"observation_id\":\"%s\",\"action\":\"Menu\"}", wid, entry_id, obs);
    CHECK(ok(r) && mock_clicks == before + 1 && !strcmp(jv_getstr(res(r), "action"), "perform_secondary_action") &&
              !strcmp(jv_getstr(res(r), "secondary_action"), "Menu"), "%s", errmsg(r));
    CHECK(ok(r) && jv_get(res(r), "nodes") != NULL, "secondary action returns the settled tree");
    jv_free(r);
    /* the observation was consumed */
    r = rpcf(h, "{\"op\":\"perform_secondary_action\",\"window_id\":\"%s\",\"element_id\":\"%s\",\"observation_id\":\"%s\",\"action\":\"menu\"}", wid, entry_id, obs);
    CHECK(!ok(r) && strstr(errmsg(r), "stale observation_id"), "%s", errmsg(r));
    jv_free(r);

    /* select_text: byte offsets become character offsets, context filters candidates */
    mfind("app|/entry")->text = "hello world hello";
    r = rpcf(h, "{\"op\":\"observe\",\"window_id\":\"%s\"}", wid);
    free(obs);
    obs = cua_strdup(jv_getstr(res(r), "observation_id"));
    free(entry_id);
    entry_id = cua_strdup(jv_getstr(node_named(jv_get(res(r), "nodes"), "Name"), "id"));
    free(pw_id);
    pw_id = cua_strdup(jv_getstr(node_named(jv_get(res(r), "nodes"), "Password"), "id"));
    jv_free(r);
    r = rpcf(h, "{\"op\":\"select_text\",\"window_id\":\"%s\",\"element_id\":\"%s\",\"observation_id\":\"%s\",\"text\":\"world\",\"prefix\":\"llo \"}", wid, entry_id, obs);
    CHECK(ok(r) && (mock_sel_start == 6) && (mock_sel_end == 11) && !strcmp(jv_getstr(res(r), "selection"), "text"), "select by prefix: %s", errmsg(r));
    jv_free(r);
    r = rpcf(h, "{\"op\":\"observe\",\"window_id\":\"%s\"}", wid);
    free(obs);
    obs = cua_strdup(jv_getstr(res(r), "observation_id"));
    jv_free(r);
    r = rpcf(h, "{\"op\":\"select_text\",\"window_id\":\"%s\",\"element_id\":\"%s\",\"observation_id\":\"%s\",\"text\":\"hello\",\"prefix\":\"world \"}", wid, entry_id, obs);
    CHECK(ok(r) && (mock_sel_start == 12) && (mock_sel_end == 17), "second occurrence via prefix: %s", errmsg(r));
    jv_free(r);
    r = rpcf(h, "{\"op\":\"observe\",\"window_id\":\"%s\"}", wid);
    free(obs);
    obs = cua_strdup(jv_getstr(res(r), "observation_id"));
    jv_free(r);
    r = rpcf(h, "{\"op\":\"select_text\",\"window_id\":\"%s\",\"element_id\":\"%s\",\"observation_id\":\"%s\",\"text\":\"hello\",\"selection_type\":\"cursor_after\"}", wid, entry_id, obs);
    CHECK(ok(r) && (mock_caret == 5), "cursor_after: %s (caret %d)", errmsg(r), mock_caret);
    jv_free(r);
    mfind("app|/entry")->text = "h\xc3\xa9llo";
    r = rpcf(h, "{\"op\":\"observe\",\"window_id\":\"%s\"}", wid);
    free(obs);
    obs = cua_strdup(jv_getstr(res(r), "observation_id"));
    jv_free(r);
    r = rpcf(h, "{\"op\":\"select_text\",\"window_id\":\"%s\",\"element_id\":\"%s\",\"observation_id\":\"%s\",\"text\":\"llo\"}", wid, entry_id, obs);
    CHECK(ok(r) && (mock_sel_start == 2) && (mock_sel_end == 5), "unicode offsets are characters: %s (%d..%d)", errmsg(r), mock_sel_start, mock_sel_end);
    jv_free(r);
    mfind("app|/entry")->text = "hello world hello";
    r = rpcf(h, "{\"op\":\"observe\",\"window_id\":\"%s\"}", wid);
    free(obs);
    obs = cua_strdup(jv_getstr(res(r), "observation_id"));
    jv_free(r);
    r = rpcf(h, "{\"op\":\"observe\",\"window_id\":\"%s\"}", wid);
    free(obs);
    obs = cua_strdup(jv_getstr(res(r), "observation_id"));
    jv_free(r);
    r = rpcf(h, "{\"op\":\"select_text\",\"window_id\":\"%s\",\"element_id\":\"%s\",\"observation_id\":\"%s\",\"text\":\"missing\"}", wid, entry_id, obs);
    CHECK(!ok(r) && !strcmp(errmsg(r), "text was not found in the element"), "%s", errmsg(r));
    jv_free(r);
    r = rpcf(h, "{\"op\":\"observe\",\"window_id\":\"%s\"}", wid);
    free(obs);
    obs = cua_strdup(jv_getstr(res(r), "observation_id"));
    jv_free(r);
    r = rpcf(h, "{\"op\":\"select_text\",\"window_id\":\"%s\",\"element_id\":\"%s\",\"observation_id\":\"%s\",\"text\":\"x\",\"selection_type\":\"blocks\"}", wid, entry_id, obs);
    CHECK(!ok(r) && strstr(errmsg(r), "selection_type must be"), "%s", errmsg(r));
    jv_free(r);
    r = rpcf(h, "{\"op\":\"observe\",\"window_id\":\"%s\"}", wid);
    free(obs);
    obs = cua_strdup(jv_getstr(res(r), "observation_id"));
    jv_free(r);
    r = rpcf(h, "{\"op\":\"select_text\",\"window_id\":\"%s\",\"element_id\":\"%s\",\"observation_id\":\"%s\",\"text\":\"hunter2\"}", wid, pw_id, obs);
    CHECK(!ok(r) && !strcmp(errmsg(r), "password entry requires a human"), "%s", errmsg(r));
    jv_free(r);
    (void)btn_id;
    free(obs);
    free(btn_id);
    free(entry_id);
    free(pw_id);
    /* apps: desktop files in XDG_DATA_HOME are listed and launched by path */
    char tmpl[] = "/tmp/borg-cua-apps-XXXXXX";
    char *dir = mkdtemp(tmpl);
    CHECK(dir != NULL, "temp dir");
    if (dir) {
        char apps[512], path[600];
        snprintf(apps, sizeof apps, "%s/applications", dir);
        mkdir(apps, 0755);
        snprintf(path, sizeof path, "%s/demo.desktop", apps);
        FILE *f = fopen(path, "w");
        if (f) {
            fputs("[Desktop Entry]\nType=Application\nName=Demo Editor\nExec=true --flag %U\n", f);
            fclose(f);
        }
        setenv("XDG_DATA_HOME", dir, 1);
        r = rpc(h, "{\"op\":\"list_apps\"}");
        const jv *arr = jv_get(res(r), "apps");
        bool found = false;
        for (size_t i = 0; arr && i < arr->n; i++)
            found |= !strcmp(jv_getstr(arr->items[i], "id"), "demo.desktop") &&
                     !strcmp(jv_getstr(arr->items[i], "name"), "Demo Editor");
        CHECK(ok(r) && found, "list_apps finds the desktop entry: %s", errmsg(r));
        jv_free(r);
        r = rpc(h, "{\"op\":\"launch_app\",\"app\":\"demo\"}");
        CHECK(ok(r) && jv_is_true(jv_get(res(r), "launched")), "launch_app by id: %s", errmsg(r));
        jv_free(r);
        r = rpc(h, "{\"op\":\"launch_app\",\"app\":\"no such app\"}");
        CHECK(!ok(r) && strstr(errmsg(r), "no desktop application matches"), "%s", errmsg(r));
        jv_free(r);
        unsetenv("XDG_DATA_HOME");
    }
    free(wid);
    mfind("app|/entry")->actions = "activate";
    mfind("app|/entry")->text = "abc";
}

static void test_keys(void) {
    uint16_t mods[8], key;
    size_t n;
    cua_error e = {0};
    jv *spec = jv_str("Ctrl+Shift+T");
    CHECK(cua_parse_keys(spec, mods, &n, &key, &e) && n == 2 && mods[0] == 29 && mods[1] == 42 && key == 20, "ctrl+shift+t");
    jv_free(spec);
    spec = jv_str("shift");
    CHECK(cua_parse_keys(spec, mods, &n, &key, &e) && n == 0 && key == 42, "bare modifier is the key");
    jv_free(spec);
    spec = jv_str("a+b");
    CHECK(!cua_parse_keys(spec, mods, &n, &key, &e) && strstr(e.msg, "one non-modifier key"), "two keys");
    jv_free(spec);
    spec = jv_str("f12");
    CHECK(cua_parse_keys(spec, mods, &n, &key, &e) && key == 88, "f12");
    jv_free(spec);
    CHECK(cua_notches(0) == 0 && cua_notches(1) == 1 && cua_notches(-360) == -3, "notches");
    cua_error_clear(&e);
}

static char *read_all(const char *path) {
    char *data = NULL;
    size_t len;
    if (!cua_read_file(path, 1 << 20, &data, &len)) return cua_strdup("");
    return data;
}

/* ---- PNG downscaling ------------------------------------------------------ */

#ifndef CUA_NO_PNG
/* Incompressible RGBA noise: its PNG stays bigger than the raw pixels. */
static char *noise_png(uint32_t w, uint32_t h, size_t *len) {
    uint8_t *px = cua_malloc((size_t)w * h * 4);
    uint32_t x = 0x9e3779b9u;
    for (size_t i = 0; i < (size_t)w * h * 4; i++) {
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        px[i] = (uint8_t)x;
    }
    png_image img;
    memset(&img, 0, sizeof img);
    img.version = PNG_IMAGE_VERSION;
    img.width = w;
    img.height = h;
    img.format = PNG_FORMAT_RGBA;
    png_alloc_size_t n = 0;
    char *out = NULL;
    if (png_image_write_to_memory(&img, NULL, &n, 0, px, 0, NULL)) {
        out = cua_malloc(n);
        if (!png_image_write_to_memory(&img, out, &n, 0, px, 0, NULL)) n = 0;
    }
    free(px);
    *len = n;
    return out;
}

static bool decodes_as(const uint8_t *data, size_t len, uint32_t w, uint32_t h) {
    png_image img;
    memset(&img, 0, sizeof img);
    img.version = PNG_IMAGE_VERSION;
    if (!png_image_begin_read_from_memory(&img, data, len)) return false;
    img.format = PNG_FORMAT_RGBA;
    uint8_t *px = cua_malloc((size_t)img.width * img.height * 4);
    bool ok = png_image_finish_read(&img, NULL, px, 0, NULL) && img.width == w && img.height == h;
    if (!ok) png_image_free(&img);
    free(px);
    return ok;
}
#endif

static void test_png(void) {
    int w, h;
    double scale = 1;
    cua_error e = {0};
    char *tiny = cua_malloc(sizeof TINY_PNG);
    memcpy(tiny, TINY_PNG, sizeof TINY_PNG);
    size_t len = sizeof TINY_PNG;
    CHECK(cua_png_fit(&tiny, &len, CUA_MAX_IMAGE, &w, &h, &scale, &e) && len == sizeof TINY_PNG &&
              !memcmp(tiny, TINY_PNG, len) && w == 1 && h == 1 && scale == 1,
          "small PNG passes through untouched");
    free(tiny);
#ifdef CUA_NO_PNG
    char *big = cua_calloc(1, CUA_MAX_IMAGE + 1);
    memcpy(big, TINY_PNG, sizeof TINY_PNG);
    len = CUA_MAX_IMAGE + 1;
    CHECK(!cua_png_fit(&big, &len, CUA_MAX_IMAGE, &w, &h, &scale, &e) && !big && strstr(e.msg, "without libpng"),
          "oversized PNG is refused without libpng: %s", e.msg ? e.msg : "");
    cua_error_clear(&e);
#else
    uint8_t *out;
    size_t out_len;
    uint32_t ow, oh;
    CHECK(cua_png_downscale_to_limit(TINY_PNG, sizeof TINY_PNG, CUA_MAX_IMAGE, &out, &out_len, &ow, &oh) && !out &&
              out_len == sizeof TINY_PNG && ow == 1 && oh == 1,
          "within-limit PNG is not re-encoded");
    char *big = noise_png(1200, 1000, &len);
    CHECK(big && len > CUA_MAX_IMAGE, "noise PNG is over the limit (%zu bytes)", len);
    if (!big) return;
    CHECK(cua_png_downscale_to_limit((const uint8_t *)big, len, CUA_MAX_IMAGE, &out, &out_len, &ow, &oh) && out,
          "noise PNG downscales");
    if (out) {
        CHECK(out_len <= CUA_MAX_IMAGE && ow < 1200 && oh < 1000 && ow >= 320 && oh >= 320, "%zu bytes, %ux%u",
              out_len, ow, oh);
        CHECK(labs((long)ow * 1000 - (long)oh * 1200) <= 1200, "aspect ratio kept: %ux%u", ow, oh);
        CHECK(decodes_as(out, out_len, ow, oh), "output is a valid %ux%u PNG", ow, oh);
        free(out);
    }
    CHECK(!cua_png_downscale_to_limit((const uint8_t *)big, len, 1000, &out, &out_len, &ow, &oh) && !out,
          "a limit unreachable above the 320 px floor fails");
    scale = 0.5;
    CHECK(cua_png_fit(&big, &len, CUA_MAX_IMAGE, &w, &h, &scale, &e) && len <= CUA_MAX_IMAGE && w < 1200 &&
              fabs(scale - 0.5 * w / 1200.0) < 1e-12 && decodes_as((const uint8_t *)big, len, (uint32_t)w, (uint32_t)h),
          "fit reports the final size and the compounded scale: %s", e.msg ? e.msg : "");
    free(big);
#endif
}

static void test_launch_env(cua_helper *h) {
    jv *r = rpc(h, "{\"op\":\"launch\",\"argv\":[\"true\"],\"env\":{\"WAYLAND_DISPLAY\":\"wayland-0\",\"FOO\":\"1\","
                   "\"DISPLAY\":\":0\",\"XDG_ACTIVATION_TOKEN\":\"t\"}}");
    CHECK(!ok(r) && !strcmp(errmsg(r), "env may not set DISPLAY, WAYLAND_DISPLAY, XDG_ACTIVATION_TOKEN: launched apps "
                                        "always run on the private display"),
          "%s", errmsg(r));
    jv_free(r);
    static const char *const forbidden[] = {"DISPLAY", "WAYLAND_DISPLAY", "WAYLAND_SOCKET", "NIRI_SOCKET", "SWAYSOCK",
                                            "HYPRLAND_INSTANCE_SIGNATURE", "XAUTHORITY", "DESKTOP_STARTUP_ID",
                                            "XDG_ACTIVATION_TOKEN"};
    for (size_t i = 0; i < sizeof forbidden / sizeof *forbidden; i++) {
        r = rpcf(h, "{\"op\":\"launch\",\"argv\":[\"true\"],\"env\":{\"%s\":\"x\"}}", forbidden[i]);
        CHECK(!ok(r) && strstr(errmsg(r), "env may not set") && strstr(errmsg(r), forbidden[i]), "%s", forbidden[i]);
        jv_free(r);
    }
    CHECK(h->display == NULL, "rejected launch must not start a display");
    r = rpc(h, "{\"op\":\"launch\",\"argv\":[]}");
    CHECK(!ok(r) && !strcmp(errmsg(r), "argv must be a non-empty list of strings"), "%s", errmsg(r));
    jv_free(r);
    r = rpc(h, "{\"op\":\"launch\",\"argv\":[\"true\"],\"env\":{\"A\":1}}");
    CHECK(!ok(r) && !strcmp(errmsg(r), "env must map strings to strings"), "%s", errmsg(r));
    jv_free(r);
    r = rpc(h, "{\"op\":\"launch\",\"argv\":[\"true\"],\"wait\":11}");
    CHECK(!ok(r) && strstr(errmsg(r), "wait must be between 0 and 10"), "%s", errmsg(r));
    jv_free(r);
    r = rpc(h, "{\"op\":\"launch\",\"argv\":[\"true\"],\"cwd\":\"/definitely/missing\"}");
    CHECK(!ok(r) && strstr(errmsg(r), "cwd must be an existing directory"), "%s", errmsg(r));
    jv_free(r);
}

static void test_display(cua_helper *h, const char *self) {
    char tmpl[] = "/tmp/borg-cua-test-XXXXXX";
    char *runtime = mkdtemp(tmpl);
    CHECK(runtime != NULL, "mkdtemp");
    if (!runtime) return;
    setenv("XDG_RUNTIME_DIR", runtime, 1);
    unsetenv("BORG_DISPLAY_BIN");
    char *saved_path = cua_strdup(getenv("PATH") ? getenv("PATH") : "/usr/bin:/bin");
    setenv("PATH", "/usr/bin:/bin", 1); /* make sure no real borg-display is found */
    jv *r = rpc(h, "{\"op\":\"start_display\"}");
    if (!cua_exists("/usr/bin/borg-display"))
        CHECK(!ok(r) && strstr(errmsg(r), "borg-display"), "missing binary is reported: %s", errmsg(r));
    jv_free(r);
    setenv("PATH", saved_path, 1);
    free(saved_path);
    setenv("BORG_DISPLAY_BIN", self, 1);

    r = rpc(h, "{\"op\":\"start_display\",\"width\":63}");
    CHECK(!ok(r) && !strcmp(errmsg(r), "width must be an integer between 64 and 8192"), "%s", errmsg(r));
    jv_free(r);
    r = rpc(h, "{\"op\":\"screenshot\",\"display\":\"private\"}");
    CHECK(!ok(r) && strstr(errmsg(r), "not running"), "%s", errmsg(r));
    jv_free(r);
    r = rpc(h, "{\"op\":\"start_display\",\"width\":640,\"height\":480}");
    CHECK(ok(r) && jv_is_true(jv_get(res(r), "running")) && jv_is_true(jv_get(res(r), "owner")), "%s", errmsg(r));
    const char *id = jv_getstr(res(r), "display_id");
    char *display_id = cua_strdup(id ? id : "");
    CHECK(strlen(display_id) == 16, "display id");
    char *dir = cua_asprintf("%s/borg-display-%s", runtime, display_id);
    struct stat st;
    CHECK(stat(dir, &st) == 0 && (st.st_mode & 0777) == 0700, "display dir is 0700");
    char *wl = cua_asprintf("borg-private-%s", display_id);
    CHECK(!strcmp(jv_getstr(res(r), "wayland_display"), wl) && jv_get(res(r), "width")->ival == 640, "status");
    free(wl);
    jv_free(r);
    /* idempotent; a size change requires stop_display */
    r = rpc(h, "{\"op\":\"start_display\"}");
    CHECK(ok(r) && !strcmp(jv_getstr(res(r), "display_id"), display_id), "idempotent start");
    jv_free(r);
    r = rpc(h, "{\"op\":\"start_display\",\"width\":800,\"height\":600}");
    CHECK(!ok(r) && strstr(errmsg(r), "already running at 640x480"), "%s", errmsg(r));
    jv_free(r);

    r = rpc(h, "{\"op\":\"list_windows\",\"display\":\"private\"}");
    CHECK(ok(r), "%s", errmsg(r));
    const jv *wins = jv_get(res(r), "windows");
    CHECK(wins && wins->n == 1 && !strcmp(jv_getstr(wins->items[0], "id"), "pd:7") &&
              !strcmp(jv_getstr(wins->items[0], "display"), "private") &&
              !strcmp(jv_getstr(jv_get(wins->items[0], "compositor"), "backend"), "borg-display") &&
              !jv_is_true(jv_get(wins->items[0], "accessible")),
          "private window listing");
    CHECK(jv_is_true(jv_get(jv_get(res(r), "display"), "running")), "listing includes display status");
    jv_free(r);

    r = rpc(h, "{\"op\":\"screenshot\",\"display\":\"private\"}");
    CHECK(ok(r) && !strcmp(jv_getstr(res(r), "scope"), "desktop"), "%s", errmsg(r));
    const jv *att = jv_get(res(r), "borg_attachments");
    CHECK(att && att->n == 1 && !strcmp(jv_getstr(att->items[0], "media_type"), "image/png") &&
              !strncmp(jv_getstr(att->items[0], "data_base64"), "iVBORw0KGgo", 11),
          "png attachment");
    jv_free(r);
    r = rpc(h, "{\"op\":\"screenshot\",\"scope\":\"window\",\"window_id\":\"pd:7\"}");
    CHECK(ok(r) && !strcmp(jv_getstr(res(r), "scope"), "window") && !strcmp(jv_getstr(res(r), "window_id"), "pd:7"),
          "%s", errmsg(r));
    jv_free(r);
#ifndef CUA_NO_PNG
    {
        size_t big_len;
        char *big = noise_png(1600, 1200, &big_len), *big_path = cua_asprintf("%s/big.png", dir);
        FILE *f = fopen(big_path, "wb");
        CHECK(big && f && fwrite(big, 1, big_len, f) == big_len, "write big.png");
        if (f) fclose(f);
        r = rpc(h, "{\"op\":\"screenshot\",\"display\":\"private\"}");
        const jv *wj = jv_get(res(r), "width"), *sj = jv_get(res(r), "image_scale");
        const jv *a = jv_get(res(r), "borg_attachments");
        const char *b64 = a && a->n == 1 ? jv_getstr(a->items[0], "data_base64") : "";
        CHECK(ok(r) && wj && wj->ival > 1 && wj->ival < 1600 && sj && fabs(sj->num - wj->ival / 1600.0) < 1e-9 &&
                  strlen(b64) / 4 * 3 <= CUA_MAX_IMAGE,
              "oversized private screenshot is downscaled and reported at its final size: %s", errmsg(r));
        jv_free(r);
        unlink(big_path);
        free(big_path);
        free(big);
    }
#endif
    r = rpc(h, "{\"op\":\"screenshot\",\"scope\":\"window\",\"window_id\":\"pd:99\"}");
    CHECK(!ok(r) && strstr(errmsg(r), "stale or unknown private window_id"), "%s", errmsg(r));
    jv_free(r);

    /* private input goes through the control socket */
    r = rpc(h, "{\"op\":\"pointer_click\",\"window_id\":\"pd:7\",\"x\":5,\"y\":6,\"coordinate_space\":\"window\"}");
    CHECK(ok(r) && jv_is_true(jv_get(res(r), "dispatched")) && !jv_is_true(jv_get(res(r), "accessible")), "%s", errmsg(r));
    jv_free(r);
    r = rpc(h, "{\"op\":\"key\",\"window_id\":\"pd:7\",\"keys\":\"ctrl+s\",\"hold_ms\":10001}");
    CHECK(!ok(r) && strstr(errmsg(r), "hold_ms must be an integer between 0 and 10000"), "%s", errmsg(r));
    jv_free(r);
    r = rpc(h, "{\"op\":\"key\",\"window_id\":\"pd:7\",\"keys\":\"ctrl+s\"}");
    CHECK(ok(r), "%s", errmsg(r));
    jv_free(r);
    r = rpc(h, "{\"op\":\"type_text\",\"window_id\":\"pd:7\",\"text\":\"h\\u00e9\"}");
    CHECK(ok(r), "%s", errmsg(r));
    jv_free(r);
    r = rpc(h, "{\"op\":\"scroll\",\"window_id\":\"pd:7\",\"x\":1,\"y\":1,\"dy\":-360}");
    CHECK(ok(r) && jv_get(jv_get(res(r), "notches"), "dy")->ival == -3, "%s", errmsg(r));
    jv_free(r);
    r = rpc(h, "{\"op\":\"pointer_move\",\"window_id\":\"pd:7\",\"dx\":30,\"dy\":-12,\"steps\":3}");
    CHECK(ok(r) && jv_get(res(r), "relative") && jv_get(res(r), "steps")->ival == 3, "%s", errmsg(r));
    jv_free(r);
    r = rpc(h, "{\"op\":\"drag\",\"window_id\":\"pd:7\",\"from_x\":1,\"from_y\":2,\"to_x\":13,\"to_y\":14}");
    CHECK(ok(r), "%s", errmsg(r));
    jv_free(r);
    r = rpc(h, "{\"op\":\"observe\",\"window_id\":\"pd:7\"}");
    CHECK(!ok(r) && strstr(errmsg(r), "exposes no accessibility tree"), "%s", errmsg(r));
    jv_free(r);
    char *events_path = cua_asprintf("%s/events.log", dir);
    char *events = read_all(events_path);
    CHECK(strstr(events, "\"op\":\"pointer_move\",\"x\":15.0,\"y\":26.0") != NULL, "window-relative click point");
    CHECK(strstr(events, "\"op\":\"button\",\"code\":272,\"pressed\":true") != NULL, "button press");
    CHECK(strstr(events, "\"op\":\"key\",\"code\":29,\"pressed\":true") != NULL &&
              strstr(events, "\"op\":\"key\",\"code\":31,\"pressed\":false") != NULL,
          "ctrl+s key events");
    CHECK(strstr(events, "\"op\":\"type\",\"text\":\"h\xc3\xa9\"") != NULL, "unicode type");
    CHECK(strstr(events, "\"op\":\"axis\",\"dx\":0,\"dy\":-3") != NULL, "axis notches");
    CHECK(strstr(events, "\"op\":\"pointer_move\",\"dx\":10.0,\"dy\":-4.0") != NULL, "relative motion steps");
    CHECK(strstr(events, "\"op\":\"focus\",\"window\":7") != NULL, "focus before input");
    free(events);

    /* launch: env scrubbed and redirected to the private display */
    r = rpc(h, "{\"op\":\"launch\",\"argv\":[\"sh\",\"-c\",\"echo $WAYLAND_DISPLAY/$XDG_SESSION_TYPE/${NIRI_SOCKET:-none}/$FOO; exit 4\"],"
               "\"env\":{\"FOO\":\"bar\"},\"wait\":2}");
    CHECK(ok(r) && jv_get(res(r), "exited") && jv_get(res(r), "exited")->ival == 4, "%s", errmsg(r));
    char *expect = cua_asprintf("borg-private-%s/wayland/none/bar\n", display_id);
    CHECK(ok(r) && !strcmp(jv_getstr(res(r), "output_tail"), expect), "output_tail %s", ok(r) ? jv_getstr(res(r), "output_tail") : "");
    free(expect);
    jv_free(r);
    r = rpc(h, "{\"op\":\"launch\",\"argv\":[\"sleep\",\"30\"],\"wait\":0}");
    CHECK(ok(r) && !jv_get(res(r), "exited"), "%s", errmsg(r));
    long long sleeper = ok(r) ? jv_get(res(r), "pid")->ival : 0;
    jv_free(r);
    r = rpc(h, "{\"op\":\"launch\",\"argv\":[\"/nonexistent/app\"]}");
    CHECK(!ok(r) && strstr(errmsg(r), "cannot launch /nonexistent/app"), "%s", errmsg(r));
    jv_free(r);

    /* a second session attaches as a non-owner */
    cua_helper *other = cua_helper_new(&MOCK_BACKEND);
    r = rpcf(other, "{\"op\":\"attach_display\",\"display_id\":\"%s\"}", display_id);
    CHECK(ok(r) && !jv_is_true(jv_get(res(r), "owner")), "%s", errmsg(r));
    jv_free(r);
    r = rpc(other, "{\"op\":\"stop_display\"}");
    CHECK(ok(r) && jv_is_true(jv_get(res(r), "detached")) && !jv_is_true(jv_get(res(r), "stopped")), "detach");
    jv_free(r);
    cua_helper_free(other);
    r = rpc(h, "{\"op\":\"list_windows\",\"display\":\"private\"}");
    CHECK(ok(r), "owner display survives a detach: %s", errmsg(r));
    jv_free(r);

    r = rpc(h, "{\"op\":\"stop_display\"}");
    CHECK(ok(r) && jv_is_true(jv_get(res(r), "stopped")) && !jv_is_true(jv_get(res(r), "running")), "%s", errmsg(r));
    const jv *term = jv_get(res(r), "terminated_pids");
    CHECK(term && term->n == 1 && term->items[0]->ival == sleeper, "session app terminated");
    jv_free(r);
    CHECK(sleeper > 0 && kill((pid_t)sleeper, 0) != 0, "sleeper is gone");
    CHECK(!cua_exists(dir), "display directory removed");
    r = rpc(h, "{\"op\":\"list_windows\",\"display\":\"private\"}");
    CHECK(ok(r) && jv_get(res(r), "windows")->n == 0 && !jv_is_true(jv_get(jv_get(res(r), "display"), "running")),
          "stopped display lists nothing");
    jv_free(r);
    free(events_path);
    free(dir);
    free(display_id);
    cua_remove_tree(runtime);
    unsetenv("BORG_DISPLAY_BIN");
}

/* ---- out-of-process framing ----------------------------------------------- */

static char *run_helper(const char *bin, const char *input, size_t len) {
    int in[2], out[2];
    if (pipe(in) || pipe(out)) return cua_strdup("");
    pid_t pid = fork();
    if (pid == 0) {
        dup2(in[0], 0);
        dup2(out[1], 1);
        close(in[1]);
        close(out[0]);
        /* no session bus: the helper must still answer, never crash */
        unsetenv("DBUS_SESSION_BUS_ADDRESS");
        unsetenv("AT_SPI_BUS_ADDRESS");
        setenv("XDG_RUNTIME_DIR", "/nonexistent", 1);
        execl(bin, bin, (char *)NULL);
        _exit(127);
    }
    close(in[0]);
    close(out[1]);
    signal(SIGPIPE, SIG_IGN);
    size_t off = 0;
    while (off < len) {
        ssize_t n = write(in[1], input + off, len - off);
        if (n <= 0) break;
        off += (size_t)n;
    }
    close(in[1]);
    sbuf b = {0};
    char chunk[65536];
    ssize_t n;
    while ((n = read(out[0], chunk, sizeof chunk)) > 0) sbuf_putn(&b, chunk, (size_t)n);
    close(out[0]);
    int status;
    waitpid(pid, &status, 0);
    CHECK(WIFEXITED(status) && WEXITSTATUS(status) == 0, "helper exit status %d", status);
    return sbuf_take(&b);
}

static void test_framing(const char *bin) {
    if (!bin) {
        fprintf(stderr, "skip framing tests: BORG_CUA_BIN is unset\n");
        return;
    }
    sbuf in = {0};
    sbuf_puts(&in, "{\"op\":\"nope\"}\n");
    sbuf_puts(&in, "{broken\n");
    sbuf_puts(&in, "{\"op\":\"list_windows\",\"display\":\"x\"}\n");
    sbuf_putc(&in, '{');
    for (size_t i = 0; i < 200 * 1024; i++) sbuf_putc(&in, ' ');
    sbuf_puts(&in, "}\n");
    sbuf_puts(&in, "{\"op\":\"capabilities\"}\n");
    sbuf_puts(&in, "{\"op\":\"launch\",\"argv\":[\"x\"],\"env\":{\"SWAYSOCK\":\"s\"}}\n");
    sbuf_puts(&in, "{\"op\":\"observe\",\"window_id\":\"x\",\"max_nodes\":5}\n");
    sbuf_puts(&in, "{\"op\":\"stop_display\"}"); /* final line without newline */
    char *out = run_helper(bin, in.data, in.len);
    sbuf_free(&in);
    const char *expect[] = {
        "{\"ok\":false,\"error\":\"unsupported operation: nope\"}",
        "invalid JSON",
        "display must be",
        "{\"ok\":false,\"error\":\"request exceeds 128 KiB\"}",
        "{\"ok\":true,\"result\":{\"platform\":\"linux\"",
        "env may not set SWAYSOCK",
        "{\"ok\":false,",
        "{\"ok\":true,\"result\":{\"display\":\"private\",\"running\":false",
    };
    size_t lines = 0;
    char *save = NULL;
    for (char *line = strtok_r(out, "\n", &save); line; line = strtok_r(NULL, "\n", &save), lines++) {
        if (lines < sizeof expect / sizeof *expect)
            CHECK(strstr(line, expect[lines]) != NULL, "line %zu: %.200s", lines, line);
        char err[160];
        jv *v = jv_parse(line, strlen(line), err, sizeof err);
        CHECK(v && jv_get(v, "ok"), "line %zu is a response object", lines);
        jv_free(v);
    }
    CHECK(lines == sizeof expect / sizeof *expect, "one response per request (got %zu)", lines);
    free(out);
    /* capabilities without D-Bus reports the limitation instead of failing */
    const char *caps = "{\"op\":\"capabilities\"}\n";
    out = run_helper(bin, caps, strlen(caps));
    CHECK(strstr(out, "\"desktop_available\":false") && strstr(out, "Accessibility (AT-SPI2) unavailable"), "%.300s", out);
    free(out);
}

int main(int argc, char **argv) {
    for (int i = 1; i < argc; i++)
        if (!strcmp(argv[i], "--socket")) return mock_display(argc, argv);
    signal(SIGPIPE, SIG_IGN);
    char self[PATH_MAX];
    ssize_t n = readlink("/proc/self/exe", self, sizeof self - 1);
    if (n <= 0) return 2;
    self[n] = 0;
    isolate_env();
    test_json();
    test_keys();
    test_png();
    cua_helper *h = cua_helper_new(&MOCK_BACKEND);
    test_protocol(h);
    test_capabilities(h);
    test_windows_observe(h);
    test_secondary_select_apps(h);
    test_launch_env(h);
    test_display(h, self);
    cua_helper_free(h);
    test_framing(getenv("BORG_CUA_BIN"));
#ifdef CUA_HAVE_DBUS
    dbus_shutdown();
#endif
    printf("%d checks, %d failures\n", checks, failures);
    return failures ? 1 : 0;
}
