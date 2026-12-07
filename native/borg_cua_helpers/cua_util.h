/* Shared plumbing for the CUA helper: growable buffers, errors, UTF-8,
 * subprocesses with deadlines, base64 and randomness. */
#ifndef CUA_UTIL_H
#define CUA_UTIL_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <sys/types.h>

#if defined(__GNUC__)
#define CUA_PRINTF(a, b) __attribute__((format(printf, a, b)))
#else
#define CUA_PRINTF(a, b)
#endif

void *cua_malloc(size_t n);
void *cua_calloc(size_t n, size_t size);
void *cua_realloc(void *p, size_t n);
char *cua_strdup(const char *s);
char *cua_asprintf(const char *fmt, ...) CUA_PRINTF(1, 2);

typedef struct {
    char *data;
    size_t len, cap;
} sbuf;

void sbuf_putn(sbuf *b, const void *data, size_t n);
void sbuf_puts(sbuf *b, const char *s);
void sbuf_putc(sbuf *b, char c);
void sbuf_printf(sbuf *b, const char *fmt, ...) CUA_PRINTF(2, 3);
char *sbuf_take(sbuf *b); /* NUL-terminated, never NULL; resets b */
void sbuf_free(sbuf *b);

/* An operation error: a malloc'd message, NULL when none. */
typedef struct {
    char *msg;
} cua_error;

/* Sets the message (replacing any previous one) and returns false. */
bool cua_fail(cua_error *e, const char *fmt, ...) CUA_PRINTF(2, 3);
void cua_error_clear(cua_error *e);

/* UTF-8 helpers. */
size_t cua_utf8_seq_len(const unsigned char *p, size_t avail); /* 0 = invalid */
void cua_utf8_put(sbuf *b, unsigned cp);
size_t cua_utf8_chars(const char *s, size_t len);
/* Valid UTF-8 copy of arbitrary bytes (invalid sequences -> U+FFFD). */
char *cua_utf8_lossy(const char *s, size_t len);
/* First `chars` code points of valid UTF-8 text (malloc'd). */
char *cua_utf8_prefix(const char *s, size_t chars);
/* Last `chars` code points of arbitrary bytes, lossily decoded (malloc'd). */
char *cua_utf8_tail(const char *s, size_t len, size_t chars);
char *cua_trim(char *s);

/* Environment and files. */
bool cua_env_set(const char *name);
char *cua_which(const char *program); /* malloc'd absolute path or NULL */
bool cua_is_executable(const char *path);
bool cua_is_dir(const char *path);
bool cua_exists(const char *path);
/* Reads at most max bytes; returns false if unreadable. */
bool cua_read_file(const char *path, size_t max, char **data, size_t *len);
char *cua_file_tail(const char *path, size_t chars); /* "" when unreadable */
int cua_remove_tree(const char *path);

/* Time. */
int64_t cua_now_ms(void);
void cua_sleep_ms(int64_t ms);

/* Randomness: n lowercase hex digits (n < 64). */
void cua_random_hex(char *out, size_t n);

char *cua_base64(const unsigned char *data, size_t len);

/* Subprocesses. */
typedef struct {
    bool exited;
    int code;       /* exit code, or -signal */
    char *out;      /* stdout bytes (NUL-terminated) */
    size_t out_len;
    char *err;      /* stderr bytes (NUL-terminated) */
    size_t err_len;
} cua_run;

typedef struct {
    const char *const *argv;
    const char *input; /* stdin bytes or NULL for /dev/null */
    size_t input_len;
    const char *const *unset_env; /* NULL-terminated or NULL */
    const char *const *set_env;   /* NAME=VALUE pairs, NULL-terminated or NULL */
    int timeout_ms;
    size_t max_output; /* stdout cap; 0 => 64 MiB */
} cua_run_opts;

/* Runs to completion; kills the child on timeout. */
bool cua_run_cmd(const cua_run_opts *opts, cua_run *run, cua_error *e);
void cua_run_free(cua_run *run);
/* Runs argv; fails unless it exits 0. Returns stdout (malloc'd). */
char *cua_run_text(const char *const *argv, int timeout_ms, size_t *len, cua_error *e);

#endif
