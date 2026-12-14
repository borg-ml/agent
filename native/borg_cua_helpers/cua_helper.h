/* borg-cua-linux: Borg's Linux computer-use helper. One JSON request per
 * stdin line (<= 128 KiB), one {"ok":true,"result":...} or
 * {"ok":false,"error":"..."} response per stdout line (<= 8 MiB). */
#ifndef CUA_HELPER_H
#define CUA_HELPER_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <sys/types.h>

#include "cua_a11y.h"
#include "cua_json.h"
#include "cua_png.h"
#include "cua_util.h"

#define CUA_MAX_REQUEST (128u * 1024u)
#define CUA_MAX_RESPONSE (8u * 1024u * 1024u)
#define CUA_MAX_IMAGE (4u * 1024u * 1024u)
#define CUA_MAX_HANDLES 10000u
#define CUA_MAX_TEXT_CHARS 16384u
#define CUA_PRIVATE_PREFIX "pd:"

typedef struct {
    char *window_id;
    char *id;   /* observation_id */
    jv *nodes;  /* array of nodes in breadth-first order */
} cua_observation;

typedef struct {
    pid_t pid;
    bool detached;
    bool exited;
    int code;   /* exit code, or -signal */
} cua_app;

typedef struct cua_display cua_display;

typedef struct cua_helper {
    cua_a11y_backend *a11y;
    bool owns_a11y;
    char epoch[13];
    /* element handles: id <-> backend reference */
    char **handle_ids, **handle_refs;
    size_t handles;
    uint64_t next_id;
    cua_observation *observations;
    size_t nobservations;
    /* desktop compositor state, refreshed by cua_windows() */
    jv *compositor;            /* array of internal compositor entries */
    jv *accessible_compositor; /* object: AT-SPI window id -> compositor entry */
    char *compositor_error;
    /* input */
    int input_fd, mouse_fd;
    int screen_w, screen_h;
    char *human_focus;         /* compositor id focused before Borg moved focus */
    /* private display */
    cua_display *display;
    cua_app *apps;
    size_t napps;
    char *private_pointer;
    /* key_down/key_up: codes held across calls */
    uint16_t held_codes[32];
    size_t nheld_codes;
    /* drag_handle state across calls */
    bool dragging;
    double drag_x, drag_y;
    uint16_t drag_button;
} cua_helper;

/* backend: NULL installs the AT-SPI2 backend (owned); otherwise borrowed. */
cua_helper *cua_helper_new(cua_a11y_backend *backend);
void cua_helper_free(cua_helper *h);

/* One request line (without its newline) -> response JSON (malloc'd, no newline). */
char *cua_handle_line(cua_helper *h, const char *line, size_t len);
/* Serve stdin/stdout until EOF. Returns the process exit status. */
int cua_serve(cua_helper *h, int in_fd, int out_fd);

/* ---- internal, shared between modules ------------------------------------ */

jv *cua_dispatch(cua_helper *h, const jv *args, cua_error *e);

/* argument helpers (Rust parity: integer literals only for bounded ints) */
bool cua_bounded_int(const jv *args, const char *name, long long def, long long lo, long long hi, long long *out,
                     cua_error *e);
bool cua_arg_or_zero(const jv *args, const char *name, double *out); /* absent -> 0 */
const char *cua_window_id(const jv *args, cua_error *e);
bool cua_is_private_id(const char *id);
const char *cua_session_type(void); /* "wayland", "x11" or NULL */
bool cua_text_arg(const jv *args, const char **text, cua_error *e);
jv *cua_attachment(const char *png, size_t len);

/* accessibility (cua_observe.c) */
bool cua_a11y_ready(cua_helper *h, cua_error *e);
bool cua_node_identify(cua_helper *h, const char *ref, char **id, cua_error *e);
const char *cua_handle_ref(cua_helper *h, const char *id);
jv *cua_windows(cua_helper *h, cua_error *e);
jv *cua_observe(cua_helper *h, const jv *args, cua_error *e);
jv *cua_mutate(cua_helper *h, const jv *args, cua_error *e);
jv *cua_secondary_action(cua_helper *h, const jv *args, cua_error *e);
jv *cua_select_text(cua_helper *h, const jv *args, cua_error *e);
/* The validated element ref of an element_id + observation_id pair (malloc'd). */
char *cua_target(cua_helper *h, const jv *args, const char *window_ref, cua_error *e);
jv *cua_settle_and_snapshot(cua_helper *h, const char *window_ref, const char *wid, const char *op, jv *extra,
                            cua_error *e);
void cua_observation_drop(cua_helper *h, const char *window_id);
/* AT-SPI ref of a private window's app (matched by pid then title), or NULL. */
char *cua_private_accessible(cua_helper *h, long pid, const char *title);
/* Resolve a desktop window id: sets *ref (AT-SPI window, malloc'd) or *entry
 * (borrowed compositor entry) for compositor-only windows. */
bool cua_resolve_window(cua_helper *h, const char *wid, char **ref, const jv **entry, cua_error *e);

/* desktop (cua_desktop.c) */
const char *cua_compositor_backend(void);
jv *cua_compositor_list(const char *backend, cua_error *e);
jv *cua_compositor_public(const jv *entry);
void cua_correlate(jv *accessible, const jv *listed, jv *matches);
jv *cua_screenshot(cua_helper *h, const jv *scope, const char *window_id, cua_error *e);
jv *cua_inject(cua_helper *h, const jv *args, cua_error *e);
jv *cua_paste(cua_helper *h, const jv *args, cua_error *e);
jv *cua_key_hold(cua_helper *h, const jv *args, cua_error *e);
jv *cua_type_characters(cua_helper *h, const jv *args, cua_error *e);
jv *cua_drag_handle(cua_helper *h, const jv *args, cua_error *e);
jv *cua_list_apps(const jv *args, cua_error *e);
jv *cua_launch_app(const jv *args, cua_error *e);
bool cua_input_requirements(cua_strv *missing);
const char *cua_typing_tool(void);
jv *cua_window_capabilities(const char **backend, bool *window_capture);
void cua_input_close(cua_helper *h);
bool cua_restore_focus(cua_helper *h, const jv *args);
/* key parsing shared with the private display */
bool cua_parse_keys(const jv *spec, uint16_t *mods, size_t *nmods, uint16_t *key, cua_error *e);
bool cua_button_code(const jv *name, uint16_t *code, cua_error *e);
long long cua_notches(double pixels);

/* private display (cua_display.c) */
jv *cua_start_display(cua_helper *h, const jv *args, cua_error *e);
jv *cua_attach_display(cua_helper *h, const jv *args, cua_error *e);
jv *cua_stop_display(cua_helper *h);
jv *cua_launch(cua_helper *h, const jv *args, cua_error *e);
jv *cua_private_windows(cua_helper *h, bool accessibility, cua_error *e);
jv *cua_display_status(cua_helper *h, jv *info, cua_error *e);
jv *cua_private_screenshot(cua_helper *h, const jv *args, cua_error *e);
jv *cua_private_inject(cua_helper *h, const jv *args, cua_error *e);
jv *cua_private_capabilities(cua_helper *h, cua_error *e);
bool cua_private_running(cua_helper *h);
/* pd: window info: compositor id (borrowed jv in *win), pid, title, bounds */
bool cua_private_window(cua_helper *h, const char *wid, jv **win, cua_error *e);
void cua_reap_apps(cua_helper *h);

#endif
