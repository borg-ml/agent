#define _GNU_SOURCE
#include "cua_util.h"

#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/random.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

void *cua_malloc(size_t n) {
    void *p = malloc(n ? n : 1);
    if (!p) {
        fputs("borg-cua-linux: out of memory\n", stderr);
        abort();
    }
    return p;
}

void *cua_calloc(size_t n, size_t size) {
    void *p = calloc(n ? n : 1, size ? size : 1);
    if (!p) {
        fputs("borg-cua-linux: out of memory\n", stderr);
        abort();
    }
    return p;
}

void *cua_realloc(void *p, size_t n) {
    void *q = realloc(p, n ? n : 1);
    if (!q) {
        fputs("borg-cua-linux: out of memory\n", stderr);
        abort();
    }
    return q;
}

char *cua_strdup(const char *s) {
    size_t n = strlen(s);
    char *d = cua_malloc(n + 1);
    memcpy(d, s, n + 1);
    return d;
}

#if defined(__GNUC__)
__attribute__((format(printf, 1, 0)))
#endif
static char *cua_vasprintf(const char *fmt, va_list ap) {
    if (!fmt) return cua_strdup("");
    va_list copy;
    va_copy(copy, ap);
    char probe[1];
    int n = vsnprintf(probe, sizeof probe, fmt, copy);
    va_end(copy);
    if (n < 0) return cua_strdup("(format error)");
    char *s = cua_malloc((size_t)n + 1);
    vsnprintf(s, (size_t)n + 1, fmt, ap);
    return s;
}

char *cua_asprintf(const char *fmt, ...) {
    va_list ap;
    va_start(ap, fmt);
    char *s = cua_vasprintf(fmt, ap);
    va_end(ap);
    return s;
}

/* ---- sbuf ----------------------------------------------------------------- */

void sbuf_putn(sbuf *b, const void *data, size_t n) {
    if (b->len + n + 1 > b->cap) {
        size_t cap = b->cap ? b->cap : 64;
        while (cap < b->len + n + 1) cap *= 2;
        b->data = cua_realloc(b->data, cap);
        b->cap = cap;
    }
    if (n) memcpy(b->data + b->len, data, n);
    b->len += n;
    b->data[b->len] = 0;
}

void sbuf_puts(sbuf *b, const char *s) { sbuf_putn(b, s, strlen(s)); }
void sbuf_putc(sbuf *b, char c) { sbuf_putn(b, &c, 1); }

void sbuf_printf(sbuf *b, const char *fmt, ...) {
    va_list ap;
    va_start(ap, fmt);
    char *s = cua_vasprintf(fmt, ap);
    va_end(ap);
    sbuf_puts(b, s);
    free(s);
}

char *sbuf_take(sbuf *b) {
    if (!b->data) sbuf_putn(b, "", 0);
    char *s = b->data;
    b->data = NULL;
    b->len = b->cap = 0;
    return s;
}

void sbuf_free(sbuf *b) {
    free(b->data);
    b->data = NULL;
    b->len = b->cap = 0;
}

/* ---- errors --------------------------------------------------------------- */

bool cua_fail(cua_error *e, const char *fmt, ...) {
    if (!e) return false;
    va_list ap;
    va_start(ap, fmt);
    char *s = cua_vasprintf(fmt, ap);
    va_end(ap);
    free(e->msg);
    e->msg = s;
    return false;
}

void cua_error_clear(cua_error *e) {
    free(e->msg);
    e->msg = NULL;
}

/* ---- UTF-8 ---------------------------------------------------------------- */

size_t cua_utf8_seq_len(const unsigned char *p, size_t avail) {
    if (!avail) return 0;
    unsigned c = p[0];
    if (c < 0x80) return 1;
    size_t n;
    unsigned cp;
    if (c >= 0xC2 && c <= 0xDF) { n = 2; cp = c & 0x1F; }
    else if (c >= 0xE0 && c <= 0xEF) { n = 3; cp = c & 0x0F; }
    else if (c >= 0xF0 && c <= 0xF4) { n = 4; cp = c & 0x07; }
    else return 0;
    if (avail < n) return 0;
    for (size_t i = 1; i < n; i++) {
        if ((p[i] & 0xC0) != 0x80) return 0;
        cp = (cp << 6) | (p[i] & 0x3F);
    }
    if ((n == 3 && (cp < 0x800 || (cp >= 0xD800 && cp <= 0xDFFF))) || (n == 4 && (cp < 0x10000 || cp > 0x10FFFF)))
        return 0;
    return n;
}

void cua_utf8_put(sbuf *b, unsigned cp) {
    char out[4];
    size_t n;
    if (cp < 0x80) { out[0] = (char)cp; n = 1; }
    else if (cp < 0x800) { out[0] = (char)(0xC0 | (cp >> 6)); out[1] = (char)(0x80 | (cp & 0x3F)); n = 2; }
    else if (cp < 0x10000) {
        out[0] = (char)(0xE0 | (cp >> 12)); out[1] = (char)(0x80 | ((cp >> 6) & 0x3F));
        out[2] = (char)(0x80 | (cp & 0x3F)); n = 3;
    } else {
        out[0] = (char)(0xF0 | (cp >> 18)); out[1] = (char)(0x80 | ((cp >> 12) & 0x3F));
        out[2] = (char)(0x80 | ((cp >> 6) & 0x3F)); out[3] = (char)(0x80 | (cp & 0x3F)); n = 4;
    }
    sbuf_putn(b, out, n);
}

size_t cua_utf8_chars(const char *s, size_t len) {
    size_t count = 0;
    for (size_t i = 0; i < len; i++)
        if (((unsigned char)s[i] & 0xC0) != 0x80) count++;
    return count;
}

char *cua_utf8_lossy(const char *s, size_t len) {
    sbuf out = {0};
    const unsigned char *p = (const unsigned char *)s;
    size_t i = 0;
    while (i < len) {
        size_t n = cua_utf8_seq_len(p + i, len - i);
        if (n && p[i] != 0) {
            sbuf_putn(&out, p + i, n);
            i += n;
        } else {
            cua_utf8_put(&out, 0xFFFD);
            i++;
        }
    }
    return sbuf_take(&out);
}

char *cua_utf8_prefix(const char *s, size_t chars) {
    size_t i = 0, count = 0, len = strlen(s);
    while (i < len) {
        if (((unsigned char)s[i] & 0xC0) != 0x80) {
            if (count == chars) break;
            count++;
        }
        i++;
    }
    char *d = cua_malloc(i + 1);
    memcpy(d, s, i);
    d[i] = 0;
    return d;
}

char *cua_utf8_tail(const char *s, size_t len, size_t chars) {
    char *text = cua_utf8_lossy(s, len);
    size_t n = strlen(text), total = cua_utf8_chars(text, n);
    if (total <= chars) return text;
    size_t skip = total - chars, i = 0, count = 0;
    for (; i < n; i++) {
        if (((unsigned char)text[i] & 0xC0) != 0x80) {
            if (count == skip) break;
            count++;
        }
    }
    char *d = cua_strdup(text + i);
    free(text);
    return d;
}

char *cua_trim(char *s) {
    while (*s == ' ' || *s == '\n' || *s == '\t' || *s == '\r') s++;
    size_t n = strlen(s);
    while (n && (s[n - 1] == ' ' || s[n - 1] == '\n' || s[n - 1] == '\t' || s[n - 1] == '\r')) s[--n] = 0;
    return s;
}

/* ---- environment and files ------------------------------------------------ */

bool cua_env_set(const char *name) {
    const char *v = getenv(name);
    return v && *v;
}

bool cua_is_executable(const char *path) {
    struct stat st;
    return stat(path, &st) == 0 && S_ISREG(st.st_mode) && (st.st_mode & 0111);
}

bool cua_is_dir(const char *path) {
    struct stat st;
    return stat(path, &st) == 0 && S_ISDIR(st.st_mode);
}

bool cua_exists(const char *path) {
    struct stat st;
    return lstat(path, &st) == 0;
}

char *cua_which(const char *program) {
    if (strchr(program, '/')) return cua_is_executable(program) ? cua_strdup(program) : NULL;
    const char *path = getenv("PATH");
    if (!path) return NULL;
    char *copy = cua_strdup(path), *save = NULL;
    for (char *dir = strtok_r(copy, ":", &save); dir; dir = strtok_r(NULL, ":", &save)) {
        char *full = cua_asprintf("%s/%s", dir, program);
        if (cua_is_executable(full)) {
            free(copy);
            return full;
        }
        free(full);
    }
    free(copy);
    return NULL;
}

bool cua_read_file(const char *path, size_t max, char **data, size_t *len) {
    int fd = open(path, O_RDONLY | O_CLOEXEC);
    if (fd < 0) return false;
    sbuf b = {0};
    char chunk[65536];
    while (b.len < max) {
        size_t want = max - b.len < sizeof chunk ? max - b.len : sizeof chunk;
        ssize_t n = read(fd, chunk, want);
        if (n < 0 && errno == EINTR) continue;
        if (n <= 0) break;
        sbuf_putn(&b, chunk, (size_t)n);
    }
    close(fd);
    *len = b.len;
    *data = sbuf_take(&b);
    return true;
}

char *cua_file_tail(const char *path, size_t chars) {
    int fd = open(path, O_RDONLY | O_CLOEXEC);
    if (fd < 0) return cua_strdup("");
    off_t size = lseek(fd, 0, SEEK_END);
    off_t start = size > (off_t)(chars * 4) ? size - (off_t)(chars * 4) : 0;
    lseek(fd, start, SEEK_SET);
    sbuf b = {0};
    char chunk[8192];
    ssize_t n;
    while ((n = read(fd, chunk, sizeof chunk)) > 0) sbuf_putn(&b, chunk, (size_t)n);
    close(fd);
    char *tail = cua_utf8_tail(b.data ? b.data : "", b.len, chars);
    sbuf_free(&b);
    return tail;
}

int cua_remove_tree(const char *path) {
    DIR *dir = opendir(path);
    if (!dir) return unlink(path);
    struct dirent *entry;
    while ((entry = readdir(dir))) {
        if (!strcmp(entry->d_name, ".") || !strcmp(entry->d_name, "..")) continue;
        char *child = cua_asprintf("%s/%s", path, entry->d_name);
        struct stat st;
        if (lstat(child, &st) == 0 && S_ISDIR(st.st_mode)) cua_remove_tree(child);
        else unlink(child);
        free(child);
    }
    closedir(dir);
    return rmdir(path);
}

/* ---- time and randomness -------------------------------------------------- */

int64_t cua_now_ms(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (int64_t)ts.tv_sec * 1000 + ts.tv_nsec / 1000000;
}

void cua_sleep_ms(int64_t ms) {
    if (ms <= 0) return;
    struct timespec ts = {(time_t)(ms / 1000), (long)(ms % 1000) * 1000000L};
    while (nanosleep(&ts, &ts) != 0 && errno == EINTR) {
    }
}

void cua_random_hex(char *out, size_t n) {
    unsigned char bytes[32];
    size_t need = (n + 1) / 2, got = 0;
    if (need > sizeof bytes) need = sizeof bytes;
    while (got < need) {
        ssize_t r = getrandom(bytes + got, need - got, 0);
        if (r < 0 && errno == EINTR) continue;
        if (r <= 0) {
            /* No entropy source: fall back to time/pid mixing. */
            uint64_t x = (uint64_t)cua_now_ms() ^ ((uint64_t)getpid() << 32) ^ (uint64_t)(uintptr_t)out;
            for (; got < need; got++) {
                x ^= x << 13; x ^= x >> 7; x ^= x << 17;
                bytes[got] = (unsigned char)x;
            }
            break;
        }
        got += (size_t)r;
    }
    static const char hex[] = "0123456789abcdef";
    for (size_t i = 0; i < n && i / 2 < sizeof bytes; i++)
        out[i] = hex[i % 2 ? bytes[i / 2] & 15 : bytes[i / 2] >> 4];
    out[n] = 0;
}

char *cua_base64(const unsigned char *data, size_t len) {
    static const char table[] = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    size_t out_len = 4 * ((len + 2) / 3);
    char *out = cua_malloc(out_len + 1), *p = out;
    size_t i = 0;
    for (; i + 2 < len; i += 3) {
        unsigned v = (unsigned)data[i] << 16 | (unsigned)data[i + 1] << 8 | data[i + 2];
        *p++ = table[v >> 18]; *p++ = table[(v >> 12) & 63]; *p++ = table[(v >> 6) & 63]; *p++ = table[v & 63];
    }
    if (i < len) {
        unsigned v = (unsigned)data[i] << 16 | (i + 1 < len ? (unsigned)data[i + 1] << 8 : 0);
        *p++ = table[v >> 18];
        *p++ = table[(v >> 12) & 63];
        *p++ = i + 1 < len ? table[(v >> 6) & 63] : '=';
        *p++ = '=';
    }
    *p = 0;
    return out;
}

/* ---- subprocesses --------------------------------------------------------- */

void cua_run_free(cua_run *run) {
    free(run->out);
    free(run->err);
    run->out = run->err = NULL;
}

bool cua_run_cmd(const cua_run_opts *opts, cua_run *run, cua_error *e) {
    memset(run, 0, sizeof *run);
    const char *program = opts->argv[0];
    int in[2] = {-1, -1}, out[2], err[2];
    if (opts->input && pipe2(in, O_CLOEXEC) != 0) return cua_fail(e, "cannot run %s: %s", program, strerror(errno));
    if (pipe2(out, O_CLOEXEC) != 0) {
        if (in[0] >= 0) { close(in[0]); close(in[1]); }
        return cua_fail(e, "cannot run %s: %s", program, strerror(errno));
    }
    if (pipe2(err, O_CLOEXEC) != 0) {
        if (in[0] >= 0) { close(in[0]); close(in[1]); }
        close(out[0]); close(out[1]);
        return cua_fail(e, "cannot run %s: %s", program, strerror(errno));
    }
    int report[2];
    if (pipe2(report, O_CLOEXEC) != 0) {
        if (in[0] >= 0) { close(in[0]); close(in[1]); }
        close(out[0]); close(out[1]); close(err[0]); close(err[1]);
        return cua_fail(e, "cannot run %s: %s", program, strerror(errno));
    }
    pid_t pid = fork();
    if (pid < 0) {
        if (in[0] >= 0) { close(in[0]); close(in[1]); }
        close(out[0]); close(out[1]); close(err[0]); close(err[1]); close(report[0]); close(report[1]);
        return cua_fail(e, "cannot run %s: %s", program, strerror(errno));
    }
    if (pid == 0) {
        signal(SIGPIPE, SIG_DFL);
        int devnull = open("/dev/null", O_RDONLY);
        dup2(opts->input ? in[0] : devnull, 0);
        dup2(out[1], 1);
        dup2(err[1], 2);
        if (opts->unset_env)
            for (const char *const *n = opts->unset_env; *n; n++) unsetenv(*n);
        if (opts->set_env)
            for (const char *const *kv = opts->set_env; *kv; kv++) putenv((char *)*kv);
        execvp(program, (char *const *)opts->argv);
        int code = errno;
        ssize_t ignored = write(report[1], &code, sizeof code);
        (void)ignored;
        _exit(127);
    }
    close(report[1]);
    if (opts->input) close(in[0]);
    close(out[1]);
    close(err[1]);
    int exec_errno = 0;
    ssize_t got;
    do got = read(report[0], &exec_errno, sizeof exec_errno); while (got < 0 && errno == EINTR);
    close(report[0]);
    if (got == (ssize_t)sizeof exec_errno) {
        if (opts->input) close(in[1]);
        close(out[0]);
        close(err[0]);
        waitpid(pid, NULL, 0);
        return cua_fail(e, "cannot run %s: %s", program, strerror(exec_errno));
    }
    size_t max_out = opts->max_output ? opts->max_output : (size_t)64 << 20;
    sbuf ob = {0}, eb = {0};
    size_t written = 0;
    int wfd = opts->input ? in[1] : -1;
    if (wfd >= 0) fcntl(wfd, F_SETFL, O_NONBLOCK);
    if (wfd >= 0 && opts->input_len == 0) { close(wfd); wfd = -1; }
    int64_t deadline = cua_now_ms() + (opts->timeout_ms > 0 ? opts->timeout_ms : 15000);
    bool timed_out = false, overflow = false;
    int ofd = out[0], efd = err[0];
    while (ofd >= 0 || efd >= 0 || wfd >= 0) {
        struct pollfd fds[3];
        int nf = 0;
        if (ofd >= 0) fds[nf++] = (struct pollfd){ofd, POLLIN, 0};
        if (efd >= 0) fds[nf++] = (struct pollfd){efd, POLLIN, 0};
        if (wfd >= 0) fds[nf++] = (struct pollfd){wfd, POLLOUT, 0};
        int64_t left = deadline - cua_now_ms();
        if (left <= 0) { timed_out = true; break; }
        int r = poll(fds, (nfds_t)nf, (int)(left > 1000 ? 1000 : left));
        if (r < 0 && errno == EINTR) continue;
        if (r < 0) break;
        for (int i = 0; i < nf; i++) {
            if (!fds[i].revents) continue;
            if (fds[i].fd == wfd) {
                ssize_t n = write(wfd, opts->input + written, opts->input_len - written);
                if (n > 0) written += (size_t)n;
                if (n < 0 && errno != EAGAIN && errno != EINTR) written = opts->input_len;
                if (written >= opts->input_len) { close(wfd); wfd = -1; }
                continue;
            }
            char chunk[65536];
            ssize_t n = read(fds[i].fd, chunk, sizeof chunk);
            if (n < 0 && (errno == EINTR || errno == EAGAIN)) continue;
            if (n <= 0) {
                close(fds[i].fd);
                if (fds[i].fd == ofd) ofd = -1; else efd = -1;
                continue;
            }
            if (fds[i].fd == ofd) {
                if (ob.len + (size_t)n > max_out) overflow = true;
                else sbuf_putn(&ob, chunk, (size_t)n);
            } else if (eb.len < 65536) {
                sbuf_putn(&eb, chunk, (size_t)n);
            }
        }
        if (overflow) break;
    }
    if (wfd >= 0) close(wfd);
    if (ofd >= 0) close(ofd);
    if (efd >= 0) close(efd);
    if (timed_out || overflow) kill(pid, SIGKILL);
    int status = 0;
    while (waitpid(pid, &status, 0) < 0 && errno == EINTR) {
    }
    if (timed_out || overflow) {
        sbuf_free(&ob);
        sbuf_free(&eb);
        if (overflow) return cua_fail(e, "%s produced too much output", program);
        return cua_fail(e, "%s timed out after %d s", program, (opts->timeout_ms + 999) / 1000);
    }
    run->exited = WIFEXITED(status);
    run->code = WIFEXITED(status) ? WEXITSTATUS(status) : -WTERMSIG(status);
    run->out_len = ob.len;
    run->out = sbuf_take(&ob);
    run->err_len = eb.len;
    run->err = sbuf_take(&eb);
    return true;
}

char *cua_run_text(const char *const *argv, int timeout_ms, size_t *len, cua_error *e) {
    cua_run run;
    cua_run_opts opts = {.argv = argv, .timeout_ms = timeout_ms};
    if (!cua_run_cmd(&opts, &run, e)) return NULL;
    if (!run.exited || run.code != 0) {
        char *detail = cua_utf8_lossy(run.err, run.err_len);
        char *trimmed = cua_utf8_prefix(cua_trim(detail), 1024);
        cua_fail(e, "%s failed: %s", argv[0], trimmed[0] ? trimmed : (run.exited ? "nonzero exit" : "killed by signal"));
        free(trimmed);
        free(detail);
        cua_run_free(&run);
        return NULL;
    }
    free(run.err);
    if (len) *len = run.out_len;
    return run.out;
}
