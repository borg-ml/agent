/* Agent-private display. Apps run on a Borg-owned headless compositor
 * (borg-display) whose owner control socket carries every input event and
 * capture, so nothing here touches the user's seat, pointer, focus or screen. */
#define _GNU_SOURCE
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <math.h>
#include <poll.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/prctl.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#include "cua_helper.h"

static const char *const SCRUBBED_DISPLAY_ENV[] = {
    "DISPLAY", "WAYLAND_DISPLAY", "WAYLAND_SOCKET", "NIRI_SOCKET", "SWAYSOCK", "HYPRLAND_INSTANCE_SIGNATURE",
    "XAUTHORITY", "DESKTOP_STARTUP_ID", "XDG_ACTIVATION_TOKEN", NULL,
};
static const char DISPLAY_MISSING[] =
    "the private display needs borg-display, which is not installed next to borg or on PATH; update or reinstall "
    "Borg (Linux release archives, `borg update` and `just cli` install it beside borg), or set BORG_DISPLAY_BIN to "
    "a borg-display binary";
static const char RESET_ERROR[] =
    "GPU reset: renderer lost; the private display's GPU context was lost and client buffers may also be lost; "
    "stop_display and relaunch apps";

struct cua_display {
    char display_id[17];
    bool owned;
    char *directory;
    char *wayland_display;
    pid_t pid; /* compositor process when owned */
    int fd;    /* control socket */
    bool closed;
    sbuf pending; /* bytes read past the last response line */
    pid_t x11_pid;
    char *x11_display;
};

/* ---- process helpers ------------------------------------------------------ */

static bool child_running(pid_t pid) {
    if (pid <= 0) return false;
    siginfo_t info;
    memset(&info, 0, sizeof info);
    if (waitid(P_PID, (id_t)pid, &info, WEXITED | WNOHANG | WNOWAIT) != 0) return false;
    return info.si_pid == 0;
}

static void reap(pid_t pid) {
    while (waitpid(pid, NULL, 0) < 0 && errno == EINTR) {
    }
}

static char *display_binary(void) {
    const char *configured = getenv("BORG_DISPLAY_BIN");
    if (configured && *configured && cua_is_executable(configured)) return cua_strdup(configured);
    return cua_which("borg-display");
}

static char *runtime_dir(cua_error *e) {
    const char *dir = getenv("XDG_RUNTIME_DIR");
    if (!dir || !*dir || !cua_is_dir(dir)) {
        cua_fail(e, "XDG_RUNTIME_DIR is required for the private display sockets");
        return NULL;
    }
    return cua_strdup(dir);
}

/* Remove directories of displays whose helper was killed: the compositor
 * deletes its control socket on exit, so only logs remain. */
static void sweep(const char *runtime) {
    DIR *dir = opendir(runtime);
    if (!dir) return;
    struct dirent *entry;
    time_t now = time(NULL);
    while ((entry = readdir(dir))) {
        if (strncmp(entry->d_name, "borg-display-", 13)) continue;
        char *path = cua_asprintf("%s/%s", runtime, entry->d_name);
        char *control = cua_asprintf("%s/control", path);
        struct stat st;
        if (!cua_exists(control) && stat(path, &st) == 0 && S_ISDIR(st.st_mode) && now - st.st_mtime > 60)
            cua_remove_tree(path);
        free(control);
        free(path);
    }
    closedir(dir);
}

static const char *reset_error(cua_display *d) {
    if (!d) return NULL;
    char *log = cua_asprintf("%s/display.log", d->directory);
    char *tail = cua_file_tail(log, 8192);
    bool reset = strstr(tail, "GPU reset: renderer lost") != NULL;
    free(tail);
    free(log);
    return reset ? RESET_ERROR : NULL;
}

static bool display_running(cua_display *d) {
    if (!d || d->closed) return false;
    return !d->owned || child_running(d->pid);
}

bool cua_private_running(cua_helper *h) { return display_running(h->display); }

static bool connect_control(cua_display *d, const char *control, cua_error *e) {
    struct sockaddr_un addr;
    memset(&addr, 0, sizeof addr);
    addr.sun_family = AF_UNIX;
    if (strlen(control) >= sizeof addr.sun_path) return cua_fail(e, "control socket path is too long");
    strcpy(addr.sun_path, control);
    int fd = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0);
    if (fd < 0) return cua_fail(e, "cannot create socket: %s", strerror(errno));
    if (connect(fd, (struct sockaddr *)&addr, sizeof addr) != 0) {
        int err = errno;
        close(fd);
        return cua_fail(e, "cannot connect to the private display control socket: %s", strerror(err));
    }
    struct timeval tv = {20, 0};
    setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof tv);
    setsockopt(fd, SOL_SOCKET, SO_SNDTIMEO, &tv, sizeof tv);
    d->fd = fd;
    d->closed = false;
    return true;
}

static void stop_x11(cua_display *d) {
    if (d->x11_pid > 0) {
        killpg(d->x11_pid, SIGTERM);
        int64_t deadline = cua_now_ms() + 1000;
        while (child_running(d->x11_pid) && cua_now_ms() < deadline) cua_sleep_ms(20);
        killpg(d->x11_pid, SIGKILL);
        reap(d->x11_pid);
        const char *number = d->x11_display + 1;
        char *sock = cua_asprintf("/tmp/.X11-unix/X%s", number), *lock = cua_asprintf("/tmp/.X%s-lock", number);
        unlink(sock);
        unlink(lock);
        free(sock);
        free(lock);
    }
    d->x11_pid = 0;
    free(d->x11_display);
    d->x11_display = NULL;
}

static void display_free(cua_display *d) {
    if (!d) return;
    if (d->fd >= 0) close(d->fd);
    d->fd = -1;
    d->closed = true;
    stop_x11(d);
    if (d->owned && d->pid > 0) {
        /* Closing the owner socket makes the compositor exit. */
        int64_t deadline = cua_now_ms() + 5000;
        while (child_running(d->pid) && cua_now_ms() < deadline) cua_sleep_ms(20);
        kill(d->pid, SIGKILL);
        reap(d->pid);
        cua_remove_tree(d->directory);
    }
    sbuf_free(&d->pending);
    free(d->directory);
    free(d->wayland_display);
    free(d);
}

/* One NDJSON exchange on the owner control socket. */
static jv *call(cua_display *d, jv *request, cua_error *e) {
    if (!display_running(d)) {
        jv_free(request);
        const char *reset = reset_error(d);
        cua_fail(e, "%s", reset ? reset : "the private display exited; call start_display again");
        return NULL;
    }
    sbuf line = {0};
    jv_dump(request, &line);
    jv_free(request);
    sbuf_putc(&line, '\n');
    size_t off = 0;
    while (off < line.len) {
        ssize_t n = send(d->fd, line.data + off, line.len - off, MSG_NOSIGNAL);
        if (n < 0 && errno == EINTR) continue;
        if (n <= 0) {
            int err = errno;
            sbuf_free(&line);
            d->closed = true;
            const char *reset = reset_error(d);
            cua_fail(e, "%s: %s", reset ? reset : "private display control failed", strerror(err));
            return NULL;
        }
        off += (size_t)n;
    }
    sbuf_free(&line);
    char *nl;
    while (!(nl = d->pending.data ? memchr(d->pending.data, '\n', d->pending.len) : NULL)) {
        if (d->pending.len > CUA_MAX_RESPONSE) {
            d->closed = true;
            cua_fail(e, "private display response exceeds 8 MiB");
            return NULL;
        }
        char chunk[65536];
        ssize_t n = recv(d->fd, chunk, sizeof chunk, 0);
        if (n < 0 && errno == EINTR) continue;
        if (n <= 0) {
            int err = n < 0 ? errno : 0;
            d->closed = true;
            const char *reset = reset_error(d);
            if (err) cua_fail(e, "%s: %s", reset ? reset : "private display control failed", strerror(err));
            else cua_fail(e, "%s", reset ? reset : "the private display exited; call start_display again");
            return NULL;
        }
        sbuf_putn(&d->pending, chunk, (size_t)n);
    }
    size_t len = (size_t)(nl - d->pending.data);
    char perr[160];
    jv *response = jv_parse(d->pending.data, len, perr, sizeof perr);
    memmove(d->pending.data, nl + 1, d->pending.len - len - 1);
    d->pending.len -= len + 1;
    d->pending.data[d->pending.len] = 0;
    if (!response) {
        cua_fail(e, "private display sent %s", perr);
        return NULL;
    }
    if (!jv_is_true(jv_get(response, "ok"))) {
        const char *msg = jv_getstr(response, "error");
        cua_fail(e, "%s", msg ? msg : "private display request failed");
        jv_free(response);
        return NULL;
    }
    jv *result = jv_clone(jv_get(response, "result"));
    jv_free(response);
    return result ? result : jv_null();
}

static jv *req(const char *op) {
    jv *r = jv_obj();
    jv_set(r, "op", jv_str(op));
    return r;
}

static bool simple(cua_display *d, jv *request, cua_error *e) {
    jv *r = call(d, request, e);
    jv_free(r);
    return r != NULL;
}

static bool d_focus(cua_display *d, const jv *window, cua_error *e) {
    jv *r = req("focus");
    jv_set(r, "window", jv_clone(window));
    return simple(d, r, e);
}

static bool d_pointer(cua_display *d, double x, double y, bool relative, cua_error *e) {
    jv *r = req("pointer_move");
    jv_set(r, relative ? "dx" : "x", jv_num(x));
    jv_set(r, relative ? "dy" : "y", jv_num(y));
    return simple(d, r, e);
}

static bool d_code(cua_display *d, const char *op, int code, bool pressed, cua_error *e) {
    jv *r = req(op);
    jv_set(r, "code", jv_int(code));
    jv_set(r, "pressed", jv_bool(pressed));
    return simple(d, r, e);
}

static jv *d_windows(cua_display *d, cua_error *e) {
    jv *r = call(d, req("windows"), e);
    if (!r) return NULL;
    jv *w = jv_get(r, "windows");
    jv *list = w && w->kind == JV_ARR ? jv_clone(w) : jv_arr();
    jv_free(r);
    return list;
}

/* ---- start / attach / stop ------------------------------------------------ */

static void scrub_env(void) {
    for (const char *const *n = SCRUBBED_DISPLAY_ENV; *n; n++) unsetenv(*n);
}

static cua_display *display_start(long long width, long long height, const char *render_node, cua_error *e) {
    char *binary = display_binary();
    if (!binary) {
        cua_fail(e, "%s", DISPLAY_MISSING);
        return NULL;
    }
    char *runtime = runtime_dir(e);
    if (!runtime) {
        free(binary);
        return NULL;
    }
    sweep(runtime);
    cua_display *d = cua_calloc(1, sizeof *d);
    d->fd = -1;
    d->owned = true;
    cua_random_hex(d->display_id, 16);
    d->directory = cua_asprintf("%s/borg-display-%s", runtime, d->display_id);
    free(runtime);
    if (mkdir(d->directory, 0700) != 0) {
        cua_fail(e, "cannot create %s: %s", d->directory, strerror(errno));
        free(binary);
        free(d->directory);
        free(d);
        return NULL;
    }
    char *control = cua_asprintf("%s/control", d->directory);
    char *log = cua_asprintf("%s/display.log", d->directory);
    char *socket_name = cua_asprintf("borg-private-%s", d->display_id);
    char size[48];
    snprintf(size, sizeof size, "%lldx%lld", width, height);
    const char *argv[10] = {binary, "--socket", socket_name, "--control", control, "--size", size, NULL, NULL, NULL};
    if (render_node && *render_node) {
        argv[7] = "--render-node";
        argv[8] = render_node;
    }
    int out[2];
    if (pipe2(out, O_CLOEXEC) != 0) {
        cua_fail(e, "cannot start borg-display: %s", strerror(errno));
        goto fail;
    }
    int logfd = open(log, O_WRONLY | O_CREAT | O_TRUNC | O_CLOEXEC, 0600);
    pid_t pid = fork();
    if (pid == 0) {
        prctl(PR_SET_PDEATHSIG, SIGTERM);
        signal(SIGPIPE, SIG_DFL);
        int devnull = open("/dev/null", O_RDONLY);
        dup2(devnull, 0);
        dup2(out[1], 1);
        if (logfd >= 0) dup2(logfd, 2);
        scrub_env();
        execv(binary, (char *const *)argv);
        _exit(127);
    }
    close(out[1]);
    if (logfd >= 0) close(logfd);
    if (pid < 0) {
        close(out[0]);
        cua_fail(e, "cannot start borg-display: %s", strerror(errno));
        goto fail;
    }
    d->pid = pid;
    /* Read only the readiness line; the rest stays unread. */
    sbuf line = {0};
    int64_t deadline = cua_now_ms() + 15000;
    bool got_line = false;
    while (!got_line && cua_now_ms() < deadline && line.len < 65536) {
        struct pollfd p = {out[0], POLLIN, 0};
        int r = poll(&p, 1, (int)(deadline - cua_now_ms()));
        if (r < 0 && errno == EINTR) continue;
        if (r <= 0) break;
        char c;
        ssize_t n = read(out[0], &c, 1);
        if (n < 0 && errno == EINTR) continue;
        if (n <= 0) break;
        if (c == '\n') got_line = true;
        else sbuf_putc(&line, c);
    }
    char perr[160];
    jv *ready = got_line ? jv_parse(line.data ? line.data : "", line.len, perr, sizeof perr) : NULL;
    sbuf_free(&line);
    if (!ready || !jv_is_true(jv_get(ready, "ready"))) {
        jv_free(ready);
        close(out[0]);
        kill(pid, SIGKILL);
        reap(pid);
        char *tail = cua_file_tail(log, 1024);
        cua_fail(e, "borg-display failed to start: %s", *cua_trim(tail) ? cua_trim(tail) : "no readiness report");
        free(tail);
        cua_remove_tree(d->directory);
        goto fail_nodir;
    }
    close(out[0]);
    const char *wl = jv_getstr(ready, "wayland_display");
    d->wayland_display = cua_strdup(wl && *wl ? wl : socket_name);
    jv_free(ready);
    if (!connect_control(d, control, e)) {
        d->closed = true;
        display_free(d);
        d = NULL;
    }
    free(binary);
    free(control);
    free(log);
    free(socket_name);
    return d;
fail:
    cua_remove_tree(d->directory);
fail_nodir:
    free(binary);
    free(control);
    free(log);
    free(socket_name);
    free(d->directory);
    free(d);
    return NULL;
}

static bool hex16(const char *s) {
    if (!s || strlen(s) != 16) return false;
    for (; *s; s++)
        if (!((*s >= '0' && *s <= '9') || (*s >= 'a' && *s <= 'f'))) return false;
    return true;
}

jv *cua_display_status(cua_helper *h, jv *info, cua_error *e) {
    jv *r = jv_obj();
    jv_set(r, "display", jv_str("private"));
    if (!cua_private_running(h)) {
        jv_free(info);
        const char *reset = reset_error(h->display);
        jv_set(r, "running", jv_bool(false));
        jv_set(r, "renderer_lost", jv_bool(reset != NULL));
        jv_set(r, "renderer_error", jv_str(reset));
        return r;
    }
    cua_display *d = h->display;
    if (!info) info = call(d, req("info"), e);
    if (!info) {
        jv_free(r);
        return NULL;
    }
    jv_set(r, "running", jv_bool(true));
    jv_set(r, "backend", jv_str("borg-display"));
    jv_set(r, "display_id", jv_str(d->display_id));
    jv_set(r, "owner", jv_bool(d->owned));
    jv_set(r, "wayland_display", jv_str(d->wayland_display));
    jv_set(r, "x11_display", child_running(d->x11_pid) ? jv_str(d->x11_display) : jv_null());
    static const char *const copy[][2] = {
        {"width", "width"}, {"height", "height"}, {"gpu_accelerated", "hardware"}, {"gl_renderer", "gl_renderer"},
        {"render_node", "render_node"}, {"dmabuf", "dmabuf"}, {"renderer_lost", "renderer_lost"},
        {"renderer_error", "renderer_error"}, {"reset_detection", "reset_detection"},
    };
    for (size_t i = 0; i < sizeof copy / sizeof *copy; i++) {
        const jv *v = jv_get(info, copy[i][1]);
        jv_set(r, copy[i][0], v ? jv_clone(v) : jv_null());
    }
    jv *apps = jv_arr();
    cua_reap_apps(h);
    /* session apps in ascending pid order */
    pid_t last = 0;
    for (size_t round = 0; round < h->napps; round++) {
        pid_t next = 0;
        for (size_t i = 0; i < h->napps; i++)
            if (!h->apps[i].exited && h->apps[i].pid > last && (!next || h->apps[i].pid < next)) next = h->apps[i].pid;
        if (!next) break;
        jv_push(apps, jv_int(next));
        last = next;
    }
    jv_set(r, "session_apps", apps);
    jv_set(r, "coordinate_space", jv_str("private display pixels, top-left origin, scale 1"));
    jv_free(info);
    return r;
}

jv *cua_start_display(cua_helper *h, const jv *args, cua_error *e) {
    long long width, height;
    if (!cua_bounded_int(args, "width", 1920, 64, 8192, &width, NULL)) {
        cua_fail(e, "width must be an integer between 64 and 8192");
        return NULL;
    }
    if (!cua_bounded_int(args, "height", 1080, 64, 8192, &height, NULL)) {
        cua_fail(e, "height must be an integer between 64 and 8192");
        return NULL;
    }
    if (cua_private_running(h)) {
        jv *info = call(h->display, req("info"), e);
        if (!info) return NULL;
        long long cw = -1, ch = -1;
        jv_as_int(jv_get(info, "width"), &cw);
        jv_as_int(jv_get(info, "height"), &ch);
        if ((jv_get(args, "width") || jv_get(args, "height")) && (cw != width || ch != height)) {
            cua_fail(e, "the private display is already running at %lldx%lld; stop_display first to change its size",
                     cw, ch);
            jv_free(info);
            return NULL;
        }
        return cua_display_status(h, info, e);
    }
    if (h->display) jv_free(cua_stop_display(h)); /* the compositor died: reap what it left behind */
    const char *node = jv_getstr(args, "render_node");
    if (!node || !*node) node = getenv("BORG_DISPLAY_RENDER_NODE");
    h->display = display_start(width, height, node, e);
    if (!h->display) return NULL;
    return cua_display_status(h, NULL, e);
}

jv *cua_attach_display(cua_helper *h, const jv *args, cua_error *e) {
    if (cua_private_running(h)) {
        cua_fail(e, "this session already uses a private display; stop_display before attaching to another");
        return NULL;
    }
    if (h->display) jv_free(cua_stop_display(h));
    const char *id = jv_getstr(args, "display_id");
    if (!hex16(id)) {
        cua_fail(e, "display_id must be the 16-hex-digit display_id reported by the display's owner");
        return NULL;
    }
    char *runtime = runtime_dir(e);
    if (!runtime) return NULL;
    cua_display *d = cua_calloc(1, sizeof *d);
    d->fd = -1;
    memcpy(d->display_id, id, 17);
    d->directory = cua_asprintf("%s/borg-display-%s", runtime, id);
    d->wayland_display = cua_asprintf("borg-private-%s", id);
    free(runtime);
    char *control = cua_asprintf("%s/control", d->directory);
    bool ok = cua_exists(control) || cua_fail(e, "no running private display has that display_id");
    ok = ok && connect_control(d, control, e);
    free(control);
    if (!ok) {
        d->closed = true;
        display_free(d);
        return NULL;
    }
    h->display = d;
    return cua_display_status(h, NULL, e);
}

void cua_reap_apps(cua_helper *h) {
    for (size_t i = 0; i < h->napps; i++) {
        cua_app *a = &h->apps[i];
        if (a->exited) continue;
        if (!a->detached) {
            /* Observe exit without reaping first: a zombie pins its PGID, so
             * killing leftover group members cannot hit a reused ID. */
            siginfo_t info;
            memset(&info, 0, sizeof info);
            if (waitid(P_PID, (id_t)a->pid, &info, WEXITED | WNOHANG | WNOWAIT) == 0 && info.si_pid == 0) continue;
            killpg(a->pid, SIGKILL);
        }
        int status;
        pid_t r = waitpid(a->pid, &status, WNOHANG);
        if (r == a->pid) {
            a->exited = true;
            a->code = WIFEXITED(status) ? WEXITSTATUS(status) : -WTERMSIG(status);
        } else if (r < 0 && errno == ECHILD) {
            a->exited = true;
        }
    }
    /* drop finished detached apps */
    size_t w = 0;
    for (size_t i = 0; i < h->napps; i++)
        if (!(h->apps[i].exited && h->apps[i].detached)) h->apps[w++] = h->apps[i];
    h->napps = w;
}

static cua_app *find_app(cua_helper *h, pid_t pid) {
    for (size_t i = 0; i < h->napps; i++)
        if (h->apps[i].pid == pid) return &h->apps[i];
    return NULL;
}

static void remove_app(cua_helper *h, pid_t pid) {
    cua_app *a = find_app(h, pid);
    if (a) *a = h->apps[--h->napps];
}

/* SIGTERM each app's process group, wait once for all, then SIGKILL. */
static void terminate_groups(cua_helper *h, pid_t *pids, size_t n, int grace_ms) {
    for (size_t i = 0; i < n; i++)
        if (child_running(pids[i])) killpg(pids[i], SIGTERM);
    int64_t deadline = cua_now_ms() + grace_ms;
    while (cua_now_ms() < deadline) {
        bool any = false;
        for (size_t i = 0; i < n; i++) any |= child_running(pids[i]);
        if (!any) break;
        cua_sleep_ms(50);
    }
    for (size_t i = 0; i < n; i++) {
        killpg(pids[i], SIGKILL);
        reap(pids[i]);
        remove_app(h, pids[i]);
    }
}

jv *cua_stop_display(cua_helper *h) {
    cua_reap_apps(h);
    pid_t *pids = cua_calloc(h->napps + 1, sizeof *pids);
    size_t n = 0;
    for (size_t i = 0; i < h->napps; i++)
        if (!h->apps[i].detached && !h->apps[i].exited) pids[n++] = h->apps[i].pid;
    /* ascending order for the report */
    for (size_t i = 1; i < n; i++)
        for (size_t j = i; j > 0 && pids[j - 1] > pids[j]; j--) {
            pid_t t = pids[j];
            pids[j] = pids[j - 1];
            pids[j - 1] = t;
        }
    jv *terminated = jv_arr();
    for (size_t i = 0; i < n; i++) jv_push(terminated, jv_int(pids[i]));
    terminate_groups(h, pids, n, 3000);
    free(pids);
    /* detached apps stay running and are no longer tracked */
    h->napps = 0;
    jv *r = jv_obj();
    jv_set(r, "display", jv_str("private"));
    jv_set(r, "running", jv_bool(false));
    free(h->private_pointer);
    h->private_pointer = NULL;
    if (!h->display) {
        jv_set(r, "stopped", jv_bool(false));
        jv_set(r, "terminated_pids", terminated);
        return r;
    }
    bool owned = h->display->owned;
    display_free(h->display);
    h->display = NULL;
    jv_set(r, "stopped", jv_bool(owned));
    jv_set(r, "detached", jv_bool(!owned));
    jv_set(r, "terminated_pids", terminated);
    return r;
}

/* ---- launch --------------------------------------------------------------- */

static bool ensure_x11(cua_helper *h, char **display, cua_error *e) {
    cua_display *d = h->display;
    if (d->x11_pid && child_running(d->x11_pid)) {
        *display = cua_strdup(d->x11_display);
        return true;
    }
    stop_x11(d);
    char *satellite = cua_which("xwayland-satellite");
    if (!satellite)
        return cua_fail(e, "X11 apps on the private display need xwayland-satellite (package xwayland-satellite) and "
                           "Xwayland; launch a Wayland-native app or install it");
    int number = 0;
    for (int n = 100; n < 1000 && !number; n++) {
        char *sock = cua_asprintf("/tmp/.X11-unix/X%d", n), *lock = cua_asprintf("/tmp/.X%d-lock", n);
        if (!cua_exists(sock) && !cua_exists(lock)) number = n;
        free(sock);
        free(lock);
    }
    if (!number) {
        free(satellite);
        return cua_fail(e, "no free X display number");
    }
    char name[16];
    snprintf(name, sizeof name, ":%d", number);
    char *log = cua_asprintf("%s/xwayland.log", d->directory);
    char *wl = cua_asprintf("WAYLAND_DISPLAY=%s", d->wayland_display);
    pid_t pid = fork();
    if (pid == 0) {
        setsid();
        prctl(PR_SET_PDEATHSIG, SIGTERM);
        signal(SIGPIPE, SIG_DFL);
        int fd = open(log, O_WRONLY | O_CREAT | O_TRUNC, 0600), devnull = open("/dev/null", O_RDONLY);
        dup2(devnull, 0);
        if (fd >= 0) {
            dup2(fd, 1);
            dup2(fd, 2);
        }
        scrub_env();
        putenv(wl);
        execl(satellite, satellite, name, (char *)NULL);
        _exit(127);
    }
    free(satellite);
    free(wl);
    if (pid < 0) {
        free(log);
        return cua_fail(e, "cannot start xwayland-satellite: %s", strerror(errno));
    }
    d->x11_pid = pid;
    d->x11_display = cua_strdup(name);
    char *sock = cua_asprintf("/tmp/.X11-unix/X%d", number);
    int64_t deadline = cua_now_ms() + 5000;
    bool up = false;
    while (!(up = cua_exists(sock)) && child_running(pid) && cua_now_ms() < deadline) cua_sleep_ms(50);
    free(sock);
    if (!up) {
        stop_x11(d);
        cua_fail(e, "xwayland-satellite did not start; see %s", log);
        free(log);
        return false;
    }
    free(log);
    *display = cua_strdup(name);
    return true;
}

static bool descends_from(long pid, long ancestor) {
    for (int i = 0; i < 64; i++) {
        if (pid == ancestor) return true;
        char path[64];
        snprintf(path, sizeof path, "/proc/%ld/stat", pid);
        char *stat = NULL;
        size_t len;
        if (!cua_read_file(path, 4096, &stat, &len)) return false;
        char *close_paren = strrchr(stat, ')');
        long parent = 0;
        if (close_paren) {
            char state;
            if (sscanf(close_paren + 1, " %c %ld", &state, &parent) != 2) parent = 0;
        }
        free(stat);
        if (parent <= 1) return false;
        pid = parent;
    }
    return false;
}

static bool is_scrubbed(const char *name) {
    for (const char *const *n = SCRUBBED_DISPLAY_ENV; *n; n++)
        if (!strcmp(*n, name)) return true;
    return false;
}

static int cmp_str(const void *a, const void *b) { return strcmp(*(const char *const *)a, *(const char *const *)b); }

jv *cua_launch(cua_helper *h, const jv *args, cua_error *e) {
    const jv *argv = jv_get(args, "argv");
    bool argv_ok = argv && argv->kind == JV_ARR && argv->n >= 1 && argv->n <= 256;
    for (size_t i = 0; argv_ok && i < argv->n; i++)
        argv_ok = argv->items[i]->kind == JV_STR && strlen(argv->items[i]->str) == argv->items[i]->len;
    if (!argv_ok) {
        cua_fail(e, "argv must be a non-empty list of strings");
        return NULL;
    }
    const jv *env = jv_get(args, "env");
    if (!jv_is_null(env)) {
        bool ok = env->kind == JV_OBJ;
        for (size_t i = 0; ok && i < env->n; i++)
            ok = env->items[i]->kind == JV_STR && strlen(env->items[i]->str) == env->items[i]->len &&
                 env->keys[i][0] && !strchr(env->keys[i], '=');
        if (!ok) {
            cua_fail(e, "env must map strings to strings");
            return NULL;
        }
        const char **redirected = cua_calloc(env->n + 1, sizeof *redirected);
        size_t nred = 0;
        for (size_t i = 0; i < env->n; i++)
            if (is_scrubbed(env->keys[i])) redirected[nred++] = env->keys[i];
        if (nred) {
            qsort(redirected, nred, sizeof *redirected, cmp_str);
            sbuf b = {0};
            for (size_t i = 0; i < nred; i++) {
                if (i) sbuf_puts(&b, ", ");
                sbuf_puts(&b, redirected[i]);
            }
            cua_fail(e, "env may not set %s: launched apps always run on the private display", b.data);
            sbuf_free(&b);
            free(redirected);
            return NULL;
        }
        free(redirected);
    }
    const jv *cwdv = jv_get(args, "cwd");
    const char *cwd = NULL;
    if (!jv_is_null(cwdv)) {
        if (cwdv->kind != JV_STR || !cua_is_dir(cwdv->str)) {
            cua_fail(e, "cwd must be an existing directory");
            return NULL;
        }
        cwd = cwdv->str;
    }
    double wait = 5;
    const jv *waitv = jv_get(args, "wait");
    if (waitv && (!jv_as_num(waitv, &wait) || wait < 0 || wait > 10)) {
        cua_fail(e, "wait must be between 0 and 10 seconds");
        return NULL;
    }
    bool detached = jv_is_true(jv_get(args, "detached"));
    jv *started = cua_start_display(h, args, e);
    if (!started) return NULL;
    jv_free(started);
    char *x11 = NULL;
    if (jv_is_true(jv_get(args, "x11")) && !ensure_x11(h, &x11, e)) return NULL;
    cua_display *d = h->display;
    char rnd[9];
    cua_random_hex(rnd, 8);
    char *log = cua_asprintf("%s/app-%s.log", d->directory, rnd);
    /* Prepare everything the child needs before fork. */
    char **cargv = cua_calloc(argv->n + 1, sizeof *cargv);
    for (size_t i = 0; i < argv->n; i++) cargv[i] = argv->items[i]->str;
    size_t nenv = 3 + (env && env->kind == JV_OBJ ? env->n : 0);
    char **envs = cua_calloc(nenv + 1, sizeof *envs);
    size_t ne = 0;
    envs[ne++] = cua_asprintf("WAYLAND_DISPLAY=%s", d->wayland_display);
    envs[ne++] = cua_strdup("XDG_SESSION_TYPE=wayland");
    if (x11) envs[ne++] = cua_asprintf("DISPLAY=%s", x11);
    for (size_t i = 0; env && env->kind == JV_OBJ && i < env->n; i++)
        envs[ne++] = cua_asprintf("%s=%s", env->keys[i], env->items[i]->str);
    int report[2];
    pid_t pid = -1;
    int exec_errno = 0;
    if (pipe2(report, O_CLOEXEC) == 0) {
        pid = fork();
        if (pid == 0) {
            setsid();
            if (!detached) prctl(PR_SET_PDEATHSIG, SIGTERM);
            signal(SIGPIPE, SIG_DFL);
            int fd = open(log, O_WRONLY | O_CREAT | O_TRUNC, 0600), devnull = open("/dev/null", O_RDONLY);
            dup2(devnull, 0);
            if (fd >= 0) {
                dup2(fd, 1);
                dup2(fd, 2);
            }
            int code = 0;
            if (cwd && chdir(cwd) != 0) code = errno;
            if (!code) {
                scrub_env();
                for (size_t i = 0; i < ne; i++) putenv(envs[i]);
                execvp(cargv[0], cargv);
                code = errno;
            }
            ssize_t ignored = write(report[1], &code, sizeof code);
            (void)ignored;
            _exit(127);
        }
        close(report[1]);
        if (pid > 0) {
            ssize_t got;
            do got = read(report[0], &exec_errno, sizeof exec_errno); while (got < 0 && errno == EINTR);
            if (got != (ssize_t)sizeof exec_errno) exec_errno = 0;
            else reap(pid);
        } else {
            exec_errno = errno;
        }
        close(report[0]);
    } else {
        exec_errno = errno;
    }
    for (size_t i = 0; i < ne; i++) free(envs[i]);
    free(envs);
    free(cargv);
    free(x11);
    if (pid < 0 || exec_errno) {
        cua_fail(e, "cannot launch %s (spawning %s): %s", argv->items[0]->str, argv->items[0]->str,
                 strerror(exec_errno ? exec_errno : EAGAIN));
        free(log);
        return NULL;
    }
    h->apps = cua_realloc(h->apps, (h->napps + 1) * sizeof *h->apps);
    h->apps[h->napps++] = (cua_app){pid, detached, false, 0};
    int64_t deadline = cua_now_ms() + (int64_t)llround(wait * 1000);
    jv *found = jv_arr();
    while (1) {
        jv *listed = cua_private_windows(h, false, e);
        if (!listed) {
            jv_free(found);
            free(log);
            return NULL;
        }
        for (size_t i = 0; i < listed->n; i++) {
            long long wpid;
            double width;
            const jv *w = listed->items[i];
            if (jv_as_int(jv_get(w, "pid"), &wpid) && descends_from((long)wpid, pid) &&
                jv_as_num(jv_get(jv_get(w, "bounds"), "width"), &width) && width > 0)
                jv_push(found, jv_clone(w));
        }
        jv_free(listed);
        cua_reap_apps(h);
        cua_app *app = find_app(h, pid);
        bool exited = !app || app->exited || (!detached && !child_running(pid));
        if (found->n || exited || cua_now_ms() >= deadline) break;
        cua_sleep_ms(100);
    }
    jv *r = jv_obj();
    jv_set(r, "pid", jv_int(pid));
    jv_set(r, "detached", jv_bool(detached));
    jv_set(r, "log", jv_str(log));
    jv_set(r, "windows", found);
    cua_reap_apps(h);
    cua_app *app = find_app(h, pid);
    bool exited = app && app->exited;
    int code = app ? app->code : 0;
    if (detached || exited) remove_app(h, pid);
    jv *status = cua_display_status(h, NULL, e);
    if (!status) {
        jv_free(r);
        free(log);
        return NULL;
    }
    jv_set(r, "display", status);
    if (exited) {
        jv_set(r, "exited", jv_int(code));
        char *tail = cua_file_tail(log, 2048);
        jv_set(r, "output_tail", jv_str(tail));
        free(tail);
    }
    free(log);
    return r;
}

/* ---- windows, screenshots, input ------------------------------------------ */

jv *cua_private_windows(cua_helper *h, bool accessibility, cua_error *e) {
    if (!cua_private_running(h)) return jv_arr();
    cua_display *d = h->display;
    jv *listed = d_windows(d, e);
    if (!listed) return NULL;
    jv *result = jv_arr();
    for (size_t i = 0; i < listed->n; i++) {
        const jv *w = listed->items[i];
        long long wpid = 0;
        bool is_x11 = d->x11_pid > 0 && jv_as_int(jv_get(w, "pid"), &wpid) && wpid == d->x11_pid;
        /* X11 windows report xwayland-satellite's pid; the client's is unknown. */
        jv *pid = is_x11 ? jv_null() : jv_clone(jv_get(w, "pid"));
        if (!pid) pid = jv_null();
        const jv *rawid = jv_get(w, "id");
        char *idtext = rawid && rawid->kind == JV_STR ? cua_strdup(rawid->str) : jv_dumps(rawid);
        char *id = cua_asprintf(CUA_PRIVATE_PREFIX "%s", idtext);
        free(idtext);
        jv *entry = jv_obj();
        jv_set(entry, "id", jv_str(id));
        free(id);
        const char *keys[][2] = {{"title", "title"}, {"application", "app_id"}, {"app_id", "app_id"}};
        for (int k = 0; k < 3; k++) jv_set(entry, keys[k][0], jv_get(w, keys[k][1]) ? jv_clone(jv_get(w, keys[k][1])) : jv_null());
        jv_set(entry, "pid", jv_clone(pid));
        jv_set(entry, "bounds", jv_get(w, "bounds") ? jv_clone(jv_get(w, "bounds")) : jv_null());
        jv_set(entry, "active", jv_bool(jv_is_true(jv_get(w, "focused"))));
        jv_set(entry, "focused", jv_bool(jv_is_true(jv_get(w, "focused"))));
        jv_set(entry, "display", jv_str("private"));
        jv_set(entry, "x11", jv_bool(is_x11));
        jv *comp = jv_obj();
        jv_set(comp, "backend", jv_str("borg-display"));
        jv_set(comp, "id", rawid ? jv_clone(rawid) : jv_null());
        jv_set(comp, "app_id", jv_get(w, "app_id") ? jv_clone(jv_get(w, "app_id")) : jv_null());
        jv_set(comp, "pid", jv_clone(pid));
        jv_set(comp, "workspace", jv_null());
        jv_set(comp, "output", jv_str("BORG-1"));
        jv_set(comp, "focused", jv_bool(jv_is_true(jv_get(w, "focused"))));
        jv_set(comp, "visible", jv_bool(true));
        jv_set(comp, "geometry", jv_get(w, "bounds") ? jv_clone(jv_get(w, "bounds")) : jv_null());
        jv_set(entry, "compositor", comp);
        if (accessibility) {
            long long p;
            char *ref = jv_as_int(pid, &p) ? cua_private_accessible(h, (long)p, jv_getstr(w, "title")) : NULL;
            jv_set(entry, "accessible", jv_bool(ref != NULL));
            free(ref);
        }
        jv_free(pid);
        jv_push(result, entry);
    }
    jv_free(listed);
    return result;
}

bool cua_private_window(cua_helper *h, const char *wid, jv **out, cua_error *e) {
    if (!cua_private_running(h)) {
        const char *reset = reset_error(h->display);
        return cua_fail(e, "%s", reset ? reset : "the private display is not running; call start_display or launch");
    }
    jv *listed = cua_private_windows(h, false, e);
    if (!listed) return false;
    for (size_t i = 0; i < listed->n; i++) {
        const jv *w = listed->items[i];
        if (strcmp(jv_getstr(w, "id"), wid)) continue;
        jv *info = jv_obj();
        jv_set(info, "id", jv_clone(jv_get(jv_get(w, "compositor"), "id")));
        jv_set(info, "title", jv_str(jv_getstr(w, "title") ? jv_getstr(w, "title") : ""));
        jv_set(info, "pid", jv_clone(jv_get(w, "pid")));
        jv_set(info, "bounds", jv_clone(jv_get(w, "bounds")));
        jv_free(listed);
        *out = info;
        return true;
    }
    jv_free(listed);
    return cua_fail(e, "stale or unknown private window_id; list_windows with display=private again");
}

jv *cua_private_screenshot(cua_helper *h, const jv *args, cua_error *e) {
    if (!cua_private_running(h)) {
        const char *reset = reset_error(h->display);
        cua_fail(e, "%s", reset ? reset : "the private display is not running; call start_display or launch");
        return NULL;
    }
    const char *scope = jv_getstr(args, "scope");
    const jv *wid = scope && !strcmp(scope, "window") ? jv_get(args, "window_id") : NULL;
    if (jv_is_null(wid)) wid = NULL;
    jv *window = NULL;
    if (wid) {
        if (wid->kind != JV_STR || !cua_is_private_id(wid->str)) {
            cua_fail(e, "window capture on the private display needs a pd: window_id");
            return NULL;
        }
        jv *info;
        if (!cua_private_window(h, wid->str, &info, e)) return NULL;
        window = jv_clone(jv_get(info, "id"));
        jv_free(info);
    }
    cua_display *d = h->display;
    char rnd[9];
    cua_random_hex(rnd, 8);
    char *path = cua_asprintf("%s/shot-%s.png", d->directory, rnd);
    jv *request = req("screenshot");
    jv_set(request, "path", jv_str(path));
    jv_set(request, "cursor", jv_bool(jv_is_true(jv_get(args, "cursor"))));
    if (window) jv_set(request, "window", window);
    jv *shot = call(d, request, e);
    char *data = NULL;
    size_t len = 0;
    bool read_ok = shot && cua_read_file(path, CUA_MAX_IMAGE + 1, &data, &len);
    unlink(path);
    free(path);
    if (!shot) return NULL;
    if (!read_ok) {
        jv_free(shot);
        cua_fail(e, "the private display did not write the screenshot");
        return NULL;
    }
    if (len > CUA_MAX_IMAGE) {
        free(data);
        jv_free(shot);
        cua_fail(e, "private display screenshot exceeds 4 MiB; capture a single window (scope=window) or use a "
                    "smaller display size");
        return NULL;
    }
    jv *r = jv_obj();
    jv_set(r, "scope", jv_str(wid ? "window" : "desktop"));
    jv_set(r, "display", jv_str("private"));
    jv_set(r, "width", jv_get(shot, "width") ? jv_clone(jv_get(shot, "width")) : jv_null());
    jv_set(r, "height", jv_get(shot, "height") ? jv_clone(jv_get(shot, "height")) : jv_null());
    jv_set(r, "coordinate_space", jv_str(wid ? "window pixels; pass coordinate_space=window to pointer ops"
                                             : "private display pixels; use these x,y for pointer ops on pd: windows"));
    jv_set(r, "borg_attachments", cua_attachment(data, len));
    if (wid) jv_set(r, "window_id", jv_clone(wid));
    if (jv_get(shot, "cursor")) jv_set(r, "cursor", jv_clone(jv_get(shot, "cursor")));
    free(data);
    jv_free(shot);
    return r;
}

/* A private display pixel: an observed element's centre or x,y (display or
 * window pixels); *coordinate is false for element targets. */
static bool private_point(cua_helper *h, const jv *args, const jv *info, const char *window_ref, const char *kx,
                          const char *ky, double *x, double *y, bool *coordinate, cua_error *e) {
    const jv *b = jv_get(info, "bounds");
    double ox = 0, oy = 0;
    jv_as_num(jv_get(b, "x"), &ox);
    jv_as_num(jv_get(b, "y"), &oy);
    if (!jv_is_null(jv_get(args, "element_id")) && !strcmp(kx, "x")) {
        if (!window_ref)
            return cua_fail(e, "this private window has no accessibility tree; use x,y from a private screenshot");
        char *obj = cua_target(h, args, window_ref, e);
        if (!obj) return false;
        int ext[4];
        uint64_t bits = 0;
        bool ok = h->a11y->extents(h->a11y->ctx, obj, CUA_COORD_WINDOW, ext, e);
        cua_error ignored = {0};
        bool showing = h->a11y->state(h->a11y->ctx, obj, &bits, &ignored) && ((bits >> CUA_STATE_SHOWING) & 1);
        cua_error_clear(&ignored);
        free(obj);
        if (!ok) return false;
        if (ext[2] <= 0 || ext[3] <= 0 || !showing) return cua_fail(e, "element has no on-screen bounds");
        *x = ox + ext[0] + ext[2] / 2.0;
        *y = oy + ext[1] + ext[3] / 2.0;
        *coordinate = false;
        return true;
    }
    if (!jv_as_num(jv_get(args, kx), x) || !jv_as_num(jv_get(args, ky), y))
        return cua_fail(e, "pointer ops need element_id + observation_id or %s + %s", kx, ky);
    *coordinate = true;
    const jv *space = jv_get(args, "coordinate_space");
    if (!space || (space->kind == JV_STR && !strcmp(space->str, "desktop"))) return true;
    if (space->kind == JV_STR && !strcmp(space->str, "window")) {
        *x += ox;
        *y += oy;
        return true;
    }
    return cua_fail(e, "coordinate_space must be \"desktop\" or \"window\"");
}

static jv *point_json(double x, double y) {
    jv *p = jv_obj();
    jv_set(p, "x", jv_num(x));
    jv_set(p, "y", jv_num(y));
    return p;
}

static bool private_pointer_move(cua_helper *h, const jv *args, const jv *info, const char *window_ref, jv *extra,
                                 cua_error *e) {
    double dx, dy;
    if (!cua_arg_or_zero(args, "dx", &dx) || !cua_arg_or_zero(args, "dy", &dy) || fabs(dx) > 10000 ||
        fabs(dy) > 10000)
        return cua_fail(e, "pointer_move dx/dy are limited to 10000 pixels");
    long long steps, duration;
    if (!cua_bounded_int(args, "steps", 1, 1, 1000, &steps, e) ||
        !cua_bounded_int(args, "duration_ms", 0, 0, 10000, &duration, e))
        return false;
    uint16_t codes[9];
    size_t ncodes = 0;
    if (!jv_is_null(jv_get(args, "hold_keys"))) {
        uint16_t key;
        if (!cua_parse_keys(jv_get(args, "hold_keys"), codes, &ncodes, &key, e)) return false;
        codes[ncodes++] = key;
    }
    cua_display *d = h->display;
    const jv *wid = jv_get(info, "id");
    if (!d_focus(d, wid, e)) return false;
    /* Motion reaches only the surface under the pointer: enter the window (at
     * x, y when given, else its centre) before moving relatively. */
    bool given = !jv_is_null(jv_get(args, "x")) || !jv_is_null(jv_get(args, "y"));
    char *wid_text = jv_dumps(wid);
    bool place = given || !h->private_pointer || strcmp(h->private_pointer, wid_text);
    double px = 0, py = 0;
    bool coordinate;
    if (given) {
        if (!private_point(h, args, info, window_ref, "x", "y", &px, &py, &coordinate, e)) {
            free(wid_text);
            return false;
        }
    } else if (place) {
        const jv *b = jv_get(info, "bounds");
        double bx = 0, by = 0, bw = 0, bh = 0;
        jv_as_num(jv_get(b, "x"), &bx);
        jv_as_num(jv_get(b, "y"), &by);
        jv_as_num(jv_get(b, "width"), &bw);
        jv_as_num(jv_get(b, "height"), &bh);
        px = bx + bw / 2;
        py = by + bh / 2;
    }
    if (place) {
        if (!d_pointer(d, px, py, false, e)) {
            free(wid_text);
            return false;
        }
        jv_set(extra, "placement", point_json(px, py));
        /* Games lock the pointer only once it enters them. */
        int64_t deadline = cua_now_ms() + 300;
        while (cua_now_ms() < deadline) {
            jv *i = call(d, req("info"), e);
            if (!i) {
                free(wid_text);
                return false;
            }
            bool locked = !jv_is_null(jv_get(i, "pointer_constraint"));
            jv_free(i);
            if (locked) break;
            cua_sleep_ms(20);
        }
    }
    bool ok = true;
    for (size_t i = 0; i < ncodes && ok; i++) ok = d_code(d, "key", codes[i], true, e);
    for (long long s = 0; s < steps && ok; s++) {
        ok = d_pointer(d, dx / (double)steps, dy / (double)steps, true, e);
        cua_sleep_ms(duration / steps);
    }
    cua_error ignored = {0};
    for (size_t i = ncodes; i-- > 0;) d_code(d, "key", codes[i], false, ok ? e : &ignored);
    cua_error_clear(&ignored);
    if (!ok) {
        free(wid_text);
        return false;
    }
    jv *i = call(d, req("info"), e);
    if (!i) {
        free(wid_text);
        return false;
    }
    if (place) {
        free(h->private_pointer);
        h->private_pointer = wid_text;
    } else {
        free(wid_text);
    }
    jv *rel = jv_obj();
    jv_set(rel, "dx", jv_num(dx));
    jv_set(rel, "dy", jv_num(dy));
    jv_set(extra, "relative", rel);
    jv_set(extra, "steps", jv_int(steps));
    jv_set(extra, "hold_keys", jv_get(args, "hold_keys") ? jv_clone(jv_get(args, "hold_keys")) : jv_null());
    jv_set(extra, "pointer_constraint", jv_get(i, "pointer_constraint") ? jv_clone(jv_get(i, "pointer_constraint")) : jv_null());
    jv_free(i);
    return true;
}

jv *cua_private_inject(cua_helper *h, const jv *args, cua_error *e) {
    const char *op = jv_getstr(args, "op");
    const char *wid = cua_window_id(args, e);
    if (!wid) return NULL;
    jv *info = NULL;
    if (!cua_private_window(h, wid, &info, e)) return NULL;
    long long pid;
    char *window_ref = jv_as_int(jv_get(info, "pid"), &pid) ? cua_private_accessible(h, (long)pid, jv_getstr(info, "title")) : NULL;
    jv *extra = jv_obj();
    jv_set(extra, "display", jv_str("private"));
    jv *result = NULL;
    cua_display *d = h->display;
    const jv *cid = jv_get(info, "id");
    bool pointer = !strcmp(op, "pointer_click") || !strcmp(op, "scroll");
    double x = 0, y = 0;
    bool coordinate = true;
    /* Element targets are validated against the observation before it is consumed. */
    if (pointer && !private_point(h, args, info, window_ref, "x", "y", &x, &y, &coordinate, e)) goto done;
    cua_observation_drop(h, wid);
    if (!strcmp(op, "type_text")) {
        const char *text;
        if (!cua_text_arg(args, &text, e) || !d_focus(d, cid, e)) goto done;
        jv *r = req("type");
        jv_set(r, "text", jv_str(text));
        if (!simple(d, r, e)) goto done;
    } else if (!strcmp(op, "key")) {
        uint16_t mods[8], key;
        size_t nmods;
        long long hold;
        if (!cua_parse_keys(jv_get(args, "keys"), mods, &nmods, &key, e) ||
            !cua_bounded_int(args, "hold_ms", 0, 0, 10000, &hold, e) || !d_focus(d, cid, e))
            goto done;
        bool ok = true;
        for (size_t i = 0; i < nmods && ok; i++) ok = d_code(d, "key", mods[i], true, e);
        ok = ok && d_code(d, "key", key, true, e);
        if (ok) cua_sleep_ms(hold);
        ok = ok && d_code(d, "key", key, false, e);
        for (size_t i = nmods; i-- > 0 && ok;) ok = d_code(d, "key", mods[i], false, e);
        if (!ok) goto done;
        jv_set(extra, "keys", jv_clone(jv_get(args, "keys")));
    } else if (!strcmp(op, "pointer_move")) {
        if (!private_pointer_move(h, args, info, window_ref, extra, e)) goto done;
    } else if (pointer) {
        if (!d_focus(d, cid, e) || !d_pointer(d, x, y, false, e)) goto done;
        jv_set(extra, "coordinate_click", jv_bool(coordinate));
        jv_set(extra, "point", point_json(x, y));
        if (!strcmp(op, "pointer_click")) {
            long long count = 1;
            const jv *cv = jv_get(args, "count");
            if (cv && (!jv_as_int(cv, &count) || count < 1 || count > 2)) {
                cua_fail(e, "count must be 1 or 2");
                goto done;
            }
            uint16_t button;
            if (!cua_button_code(jv_get(args, "button"), &button, e)) goto done;
            for (long long i = 0; i < count; i++) {
                if (!d_code(d, "button", button, true, e) || !d_code(d, "button", button, false, e)) goto done;
                cua_sleep_ms(30);
            }
        } else {
            double dx, dy;
            if (!cua_arg_or_zero(args, "dx", &dx) || !cua_arg_or_zero(args, "dy", &dy) || fabs(dx) > 10000 ||
                fabs(dy) > 10000) {
                cua_fail(e, "scroll distance is limited to 10000 pixels");
                goto done;
            }
            long long nx = cua_notches(dx), ny = cua_notches(dy);
            jv *r = req("axis");
            jv_set(r, "dx", jv_int(nx));
            jv_set(r, "dy", jv_int(ny));
            if (!simple(d, r, e)) goto done;
            jv *n = jv_obj();
            jv_set(n, "dx", jv_int(nx));
            jv_set(n, "dy", jv_int(ny));
            jv_set(extra, "units", jv_str("wheel notches of about 120 pixels"));
            jv_set(extra, "notches", n);
        }
        free(h->private_pointer);
        h->private_pointer = jv_dumps(cid);
    } else if (!strcmp(op, "drag")) {
        double fx, fy, tx, ty;
        uint16_t button;
        if (!private_point(h, args, info, window_ref, "from_x", "from_y", &fx, &fy, &coordinate, e) ||
            !private_point(h, args, info, window_ref, "to_x", "to_y", &tx, &ty, &coordinate, e) ||
            !cua_button_code(jv_get(args, "button"), &button, e) || !d_focus(d, cid, e) ||
            !d_pointer(d, fx, fy, false, e) || !d_code(d, "button", button, true, e))
            goto done;
        for (int step = 1; step <= 12; step++) {
            double t = step / 12.0;
            if (!d_pointer(d, fx + (tx - fx) * t, fy + (ty - fy) * t, false, e)) goto done;
            cua_sleep_ms(20);
        }
        if (!d_code(d, "button", button, false, e)) goto done;
        jv_set(extra, "from", point_json(fx, fy));
        jv_set(extra, "to", point_json(tx, ty));
    } else {
        cua_fail(e, "unsupported operation: %s", op);
        goto done;
    }
    cua_sleep_ms(100);
    jv *listed = d_windows(d, e);
    if (!listed) goto done;
    bool open = false;
    for (size_t i = 0; i < listed->n; i++) open |= jv_equal(jv_get(listed->items[i], "id"), cid);
    jv_free(listed);
    if (open && window_ref) {
        result = cua_settle_and_snapshot(h, window_ref, wid, op, extra, e);
        extra = NULL;
        goto done;
    }
    result = jv_obj();
    jv_set(result, "window_id", jv_str(wid));
    jv_set(result, "action", jv_str(op));
    jv_set(result, "dispatched", jv_bool(true));
    if (!open) {
        jv_set(result, "window_closed", jv_bool(true));
        jv_set(result, "verification", jv_str("The window closed after the action; list_windows with display=private."));
    } else {
        jv_set(result, "accessible", jv_bool(false));
        jv_set(result, "verification", jv_str("This window exposes no accessibility tree; take a private screenshot to verify."));
    }
    jv_merge(result, extra);
    extra = NULL;
done:
    jv_free(extra);
    jv_free(info);
    free(window_ref);
    return result;
}

jv *cua_private_capabilities(cua_helper *h, cua_error *e) {
    char *binary = display_binary();
    jv *nodes = jv_arr();
    DIR *dri = opendir("/dev/dri");
    if (dri) {
        cua_strv found = {0};
        struct dirent *entry;
        while ((entry = readdir(dri)))
            if (!strncmp(entry->d_name, "renderD", 7)) {
                char *p = cua_asprintf("/dev/dri/%s", entry->d_name);
                cua_strv_push(&found, p);
                free(p);
            }
        closedir(dri);
        qsort(found.items, found.n, sizeof *found.items, cmp_str);
        for (size_t i = 0; i < found.n; i++) jv_push(nodes, jv_str(found.items[i]));
        cua_strv_free(&found);
    }
    jv *s = jv_obj();
    jv_set(s, "available", jv_bool(binary && cua_env_set("XDG_RUNTIME_DIR")));
    jv_set(s, "backend", jv_str("borg-display (Borg-owned headless Wayland compositor)"));
    jv_set(s, "binary", jv_str(binary));
    jv_set(s, "render_nodes", nodes);
    char *sat = cua_which("xwayland-satellite");
    jv_set(s, "x11", sat ? jv_str("xwayland-satellite") : jv_null());
    free(sat);
    jv_set(s, "input_backend", jv_str("private seat through the display's control socket (never uinput or the user's focus)"));
    static const char *const ops[] = {"start_display", "stop_display", "attach_display", "launch", "list_windows",
                                      "observe", "screenshot", "click", "set_value", "type_text", "key",
                                      "pointer_click", "pointer_move", "scroll", "drag", NULL};
    jv *opv = jv_arr();
    for (const char *const *o = ops; *o; o++) jv_push(opv, jv_str(*o));
    jv_set(s, "operations", opv);
    jv_set(s, "gpu_accelerated", jv_null());
    jv_set(s, "gpu_note", jv_str("Measured when the display starts: true means hardware EGL on a render node plus "
                                 "dmabuf for Vulkan/GL clients; false means Mesa software rendering."));
    jv *alts = jv_arr();
    static const char *const alternatives[] = {"sway", "cage", "labwc", "weston", NULL};
    for (const char *const *a = alternatives; *a; a++) {
        char *p = cua_which(*a);
        if (p) jv_push(alts, jv_str(*a));
        free(p);
    }
    jv_set(s, "detected_alternative_compositors", alts);
    static const char *const lim[] = {
        "Private apps share the user's session D-Bus and accessibility bus; single-instance apps that are already "
        "running on the desktop (browsers, some terminals) may open their window there instead, so launch a separate "
        "instance or profile.",
        "type_text types any Unicode text; characters outside the default layout go through a temporary keymap.",
        "Games and editor viewports can lock or confine the pointer (pointer-constraints); pointer_move dx/dy then "
        "arrive as exact relative motion while the pointer stays put.",
        "GTK4 reports element extents as 0,0; prefer semantic click/set_value or x,y from a private screenshot.",
        "Screenshots include the pointer only with cursor=true. X11 apps need launch x11=true and xwayland-satellite.",
        "Screenshots larger than 4 MiB are refused (this helper does not re-encode PNGs); capture a window instead.",
        "Detached apps are not killed at teardown but lose their display when it stops.",
        NULL,
    };
    jv *limv = jv_arr();
    for (const char *const *l = lim; *l; l++) jv_push(limv, jv_str(*l));
    jv_set(s, "limitations", limv);
    if (!binary) jv_set(s, "reason", jv_str(DISPLAY_MISSING));
    free(binary);
    if (h->display) {
        jv *running = cua_display_status(h, NULL, e);
        if (!running) {
            jv_free(s);
            return NULL;
        }
        jv_merge(s, running);
    }
    return s;
}
