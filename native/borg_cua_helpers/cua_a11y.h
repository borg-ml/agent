/* Accessibility backend interface. Objects are referenced by opaque strings
 * ("<bus name>|<object path>" for AT-SPI2); outputs are malloc'd. The
 * production backend speaks AT-SPI2 over libdbus; tests install a mock. */
#ifndef CUA_A11Y_H
#define CUA_A11Y_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#include "cua_util.h"

typedef struct {
    char **items;
    size_t n, cap;
} cua_strv;

void cua_strv_push(cua_strv *v, const char *s);
void cua_strv_free(cua_strv *v);

/* AT-SPI constants used by the helper (atspi-constants.h). */
enum {
    CUA_STATE_ACTIVE = 1,
    CUA_STATE_DEFUNCT = 6,
    CUA_STATE_ENABLED = 8,
    CUA_STATE_FOCUSED = 12,
    CUA_STATE_SENSITIVE = 24,
    CUA_STATE_SHOWING = 25,
};
enum { CUA_ROLE_PASSWORD_TEXT = 40 };
enum { CUA_COORD_SCREEN = 0, CUA_COORD_WINDOW = 1 };
enum { CUA_IF_COMPONENT = 1, CUA_IF_TEXT = 2, CUA_IF_ACTION = 4 };

/* The AT-SPI role name ("push button", "password text", ...). */
const char *cua_role_name(unsigned role);

typedef struct cua_a11y_backend {
    void *ctx;
    bool (*connect)(void *ctx, cua_error *e); /* idempotent */
    void (*destroy)(void *ctx);
    bool (*applications)(void *ctx, cua_strv *out, cua_error *e);
    bool (*children)(void *ctx, const char *ref, size_t limit, cua_strv *out, cua_error *e);
    size_t (*child_count)(void *ctx, const char *ref); /* 0 on error */
    bool (*parent)(void *ctx, const char *ref, char **out, cua_error *e); /* *out NULL: none */
    bool (*pid)(void *ctx, const char *app, long *pid);
    bool (*name)(void *ctx, const char *ref, char **out, cua_error *e);
    bool (*role)(void *ctx, const char *ref, unsigned *role, cua_error *e);
    bool (*state)(void *ctx, const char *ref, uint64_t *bits, cua_error *e);
    unsigned (*interfaces)(void *ctx, const char *ref);
    bool (*extents)(void *ctx, const char *ref, int coord, int out[4], cua_error *e);
    bool (*text)(void *ctx, const char *ref, char **out, cua_error *e);
    bool (*action_names)(void *ctx, const char *ref, cua_strv *out, cua_error *e);
    bool (*do_action)(void *ctx, const char *ref, int index, bool *ok, cua_error *e);
    bool (*set_text)(void *ctx, const char *ref, const char *text, bool *ok, cua_error *e);
    /* org.a11y.atspi.Text: selection [start, end) in characters, or caret offset. */
    bool (*set_selection)(void *ctx, const char *ref, int start, int end, bool *ok, cua_error *e);
    bool (*set_caret)(void *ctx, const char *ref, int offset, bool *ok, cua_error *e);
} cua_a11y_backend;

/* AT-SPI2 over the accessibility bus (libdbus), or a stub that reports why
 * it is unavailable when built without dbus-1. Caller frees with destroy. */
cua_a11y_backend *cua_atspi_backend_new(void);

#endif
