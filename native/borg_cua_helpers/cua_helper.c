#define _GNU_SOURCE
#include "cua_helper.h"

#include <errno.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

cua_helper *cua_helper_new(cua_a11y_backend *backend) {
    cua_helper *h = cua_calloc(1, sizeof *h);
    h->a11y = backend ? backend : cua_atspi_backend_new();
    h->owns_a11y = backend == NULL;
    cua_random_hex(h->epoch, 12);
    h->input_fd = h->mouse_fd = -1;
    h->compositor = jv_arr();
    h->accessible_compositor = jv_obj();
    return h;
}

void cua_helper_free(cua_helper *h) {
    if (!h) return;
    jv_free(cua_stop_display(h));
    cua_input_close(h);
    for (size_t i = 0; i < h->handles; i++) {
        free(h->handle_ids[i]);
        free(h->handle_refs[i]);
    }
    free(h->handle_ids);
    free(h->handle_refs);
    for (size_t i = 0; i < h->nobservations; i++) {
        free(h->observations[i].window_id);
        free(h->observations[i].id);
        jv_free(h->observations[i].nodes);
    }
    free(h->observations);
    jv_free(h->compositor);
    jv_free(h->accessible_compositor);
    free(h->compositor_error);
    free(h->human_focus);
    free(h->apps);
    free(h->private_pointer);
    if (h->owns_a11y) {
        h->a11y->destroy(h->a11y->ctx);
        free(h->a11y);
    }
    free(h);
}

/* ---- argument helpers ----------------------------------------------------- */

bool cua_bounded_int(const jv *args, const char *name, long long def, long long lo, long long hi, long long *out,
                     cua_error *e) {
    const jv *v = jv_get(args, name);
    if (jv_is_null(v)) {
        *out = def;
        return true;
    }
    long long i;
    if (!jv_as_int(v, &i) || i < lo || i > hi)
        return cua_fail(e, "%s must be an integer between %lld and %lld", name, lo, hi);
    *out = i;
    return true;
}

bool cua_arg_or_zero(const jv *args, const char *name, double *out) {
    const jv *v = jv_get(args, name);
    if (!v) {
        *out = 0;
        return true;
    }
    return jv_as_num(v, out);
}

const char *cua_window_id(const jv *args, cua_error *e) {
    const char *id = jv_getstr(args, "window_id");
    if (!id) cua_fail(e, "window_id is required");
    return id;
}

bool cua_is_private_id(const char *id) { return id && strncmp(id, CUA_PRIVATE_PREFIX, 3) == 0; }

const char *cua_session_type(void) {
    if (cua_env_set("WAYLAND_DISPLAY")) return "wayland";
    if (cua_env_set("DISPLAY")) return "x11";
    return NULL;
}

bool cua_text_arg(const jv *args, const char **text, cua_error *e) {
    const jv *v = jv_get(args, "text");
    if (!v || v->kind != JV_STR || cua_utf8_chars(v->str, v->len) > CUA_MAX_TEXT_CHARS)
        return cua_fail(e, "text must be a string of at most 16384 characters");
    if (strlen(v->str) != v->len) return cua_fail(e, "text must not contain NUL characters");
    *text = v->str;
    return true;
}

jv *cua_attachment(const char *png, size_t len) {
    char *b64 = cua_base64((const unsigned char *)png, len);
    jv *item = jv_obj();
    jv_set(item, "media_type", jv_str("image/png"));
    jv_set(item, "data_base64", jv_str(b64));
    free(b64);
    return jv_push(jv_arr(), item);
}

static void push_strs(jv *arr, const char *const *items) {
    for (; *items; items++) jv_push(arr, jv_str(*items));
}

static bool arr_has(const jv *arr, const char *s) {
    for (size_t i = 0; i < arr->n; i++)
        if (arr->items[i]->kind == JV_STR && !strcmp(arr->items[i]->str, s)) return true;
    return false;
}

/* ---- capabilities --------------------------------------------------------- */

static jv *capabilities(cua_helper *h, cua_error *e) {
    cua_strv missing = {0};
    cua_input_requirements(&missing);
    const char *backend = NULL;
    bool window_capture = false;
    jv *limitations = cua_window_capabilities(&backend, &window_capture);
    jv *operations = jv_arr();
    static const char *const base_ops[] = {"capabilities", "list_windows", "observe", "screenshot", "click",
                                           "set_value", "perform_secondary_action", "select_text", "list_apps",
                                           "launch_app", NULL};
    push_strs(operations, base_ops);
    char *grim = cua_which("grim");
    bool desktop_capture = grim && cua_env_set("WAYLAND_DISPLAY");
    free(grim);
    if (!desktop_capture)
        jv_push(limitations, jv_str("Desktop screenshots need grim on a Wayland compositor with wlr-screencopy."));
    if (missing.n == 0) {
        static const char *const input_ops[] = {"type_text", "key", "pointer_click", "scroll", "drag",
                                                "pointer_move", "paste", "key_down", "key_up", "type_characters",
                                                "drag_handle", NULL};
        push_strs(operations, input_ops);
        jv_push(limitations, jv_str("Input injection focuses the target window through the compositor when it lists "
                                    "the window (pass restore_focus=true to hand focus back afterwards) and refuses "
                                    "if it did not become focused; events reach the focused window."));
        jv_push(limitations, jv_str("pointer_move emits raw relative motion (REL_X/REL_Y) from a separate Borg virtual "
                                    "mouse; games with pointer lock receive unaccelerated deltas, the visible cursor "
                                    "follows compositor acceleration. key hold_ms (up to 10 s) and pointer_move "
                                    "hold_keys hold keys for games."));
        const char *session = cua_session_type();
        if (session && !strcmp(session, "wayland"))
            jv_push(limitations, jv_str("On Wayland, element-targeted pointer_click/scroll map window-relative AT-SPI "
                                        "extents through the compositor's window position; they are refused when the "
                                        "compositor does not list the window or exposes no position for it."));
    } else {
        sbuf b = {0};
        sbuf_puts(&b, "Input injection unavailable: ");
        for (size_t i = 0; i < missing.n; i++) {
            if (i) sbuf_puts(&b, "; ");
            sbuf_puts(&b, missing.items[i]);
        }
        sbuf_puts(&b, ".");
        char *s = sbuf_take(&b);
        jv_push(limitations, jv_str(s));
        free(s);
    }
    jv *priv = cua_private_capabilities(h, e);
    if (!priv) {
        jv_free(limitations);
        jv_free(operations);
        cua_strv_free(&missing);
        return NULL;
    }
    if (jv_is_true(jv_get(priv, "available"))) {
        static const char *const display_ops[] = {"start_display", "stop_display", "attach_display", "launch", NULL};
        push_strs(operations, display_ops);
        static const char *const private_input[] = {"type_text", "key", "pointer_click", "scroll", "drag",
                                                    "pointer_move", NULL};
        for (const char *const *op = private_input; *op; op++)
            if (!arr_has(operations, *op)) jv_push(operations, jv_str(*op));
        jv_push(limitations, jv_str("Prefer the private display (launch, then display=private / pd: window ids) for "
                                    "app testing: its input and capture never touch the user's desktop. Desktop "
                                    "input goes to the user's focused window."));
    }
    jv *scopes = jv_arr();
    if (desktop_capture) jv_push(scopes, jv_str("desktop"));
    if (window_capture) jv_push(scopes, jv_str("window"));
    cua_error ignored = {0};
    bool desktop_available = cua_a11y_ready(h, &ignored);
    if (!desktop_available) {
        char *s = cua_asprintf("Accessibility (AT-SPI2) unavailable: %s", ignored.msg ? ignored.msg : "unknown error");
        jv_push(limitations, jv_str(s));
        free(s);
    }
    cua_error_clear(&ignored);
    jv *r = jv_obj();
    jv_set(r, "platform", jv_str("linux"));
    jv_set(r, "backend", jv_str("AT-SPI2"));
    jv_set(r, "desktop_available", jv_bool(desktop_available));
    jv_set(r, "session_type", jv_str(cua_session_type()));
    jv_set(r, "operations", operations);
    jv_set(r, "window_backend", jv_str(backend));
    jv_set(r, "capture_scopes", scopes);
    if (missing.n == 0) {
        char *s = cua_asprintf("evdev uinput + %s", cua_typing_tool() ? cua_typing_tool() : "");
        jv_set(r, "input_backend", jv_str(s));
        free(s);
    } else {
        jv_set(r, "input_backend", jv_null());
    }
    jv_set(r, "input_coordinate_space", jv_str("desktop screenshot pixels (top-left origin); coordinate_space=window "
                                               "uses window screenshot pixels"));
    jv_set(r, "limitations", limitations);
    jv_set(r, "private_display", priv);
    cua_strv_free(&missing);
    return r;
}

/* ---- dispatch ------------------------------------------------------------- */

jv *cua_dispatch(cua_helper *h, const jv *args, cua_error *e) {
    if (!args || args->kind != JV_OBJ) {
        cua_fail(e, "request must be a JSON object");
        return NULL;
    }
    const char *op = jv_getstr(args, "op");
    if (!op) {
        cua_fail(e, "op is required");
        return NULL;
    }
    const jv *display_arg = jv_get(args, "display");
    const char *display = "desktop";
    if (display_arg) {
        if (display_arg->kind != JV_STR || (strcmp(display_arg->str, "desktop") && strcmp(display_arg->str, "private"))) {
            cua_fail(e, "display must be \"desktop\" or \"private\"");
            return NULL;
        }
        display = display_arg->str;
    }
    bool private_display = !strcmp(display, "private");
    bool private_window = cua_is_private_id(jv_getstr(args, "window_id"));
    cua_reap_apps(h);
    if (!strcmp(op, "start_display")) return cua_start_display(h, args, e);
    if (!strcmp(op, "stop_display")) return cua_stop_display(h);
    if (!strcmp(op, "attach_display")) return cua_attach_display(h, args, e);
    if (!strcmp(op, "launch")) return cua_launch(h, args, e);
    if (!strcmp(op, "list_windows") && private_display) {
        jv *windows = cua_private_windows(h, true, e);
        if (!windows) return NULL;
        jv *status = cua_display_status(h, NULL, e);
        if (!status) {
            jv_free(windows);
            return NULL;
        }
        jv *r = jv_obj();
        jv_set(r, "windows", windows);
        jv_set(r, "display", status);
        return r;
    }
    if (!strcmp(op, "screenshot") && (private_display || private_window)) return cua_private_screenshot(h, args, e);
    if (!strcmp(op, "pointer_move") && private_window) return cua_private_inject(h, args, e);
    if (!strcmp(op, "capabilities")) return capabilities(h, e);
    if (!strcmp(op, "list_windows")) {
        jv *windows = cua_windows(h, e);
        if (!windows) return NULL;
        jv *r = jv_obj();
        jv_set(r, "windows", windows);
        jv_set(r, "window_backend", jv_str(cua_compositor_backend()));
        if (h->compositor_error) jv_set(r, "window_backend_error", jv_str(h->compositor_error));
        return r;
    }
    if (!strcmp(op, "screenshot")) {
        const jv *wid = jv_get(args, "window_id");
        if (wid && wid->kind != JV_STR && wid->kind != JV_NULL) {
            cua_fail(e, "window_id must be a string");
            return NULL;
        }
        return cua_screenshot(h, jv_get(args, "scope"), wid && wid->kind == JV_STR ? wid->str : NULL, e);
    }
    if (!strcmp(op, "observe")) return cua_observe(h, args, e);
    if (!strcmp(op, "click") || !strcmp(op, "set_value")) return cua_mutate(h, args, e);
    if (!strcmp(op, "perform_secondary_action")) return cua_secondary_action(h, args, e);
    if (!strcmp(op, "select_text")) return cua_select_text(h, args, e);
    if (!strcmp(op, "paste")) return cua_paste(h, args, e);
    if (!strcmp(op, "key_down") || !strcmp(op, "key_up")) return cua_key_hold(h, args, e);
    if (!strcmp(op, "type_characters")) return cua_type_characters(h, args, e);
    if (!strcmp(op, "drag_handle")) return cua_drag_handle(h, args, e);
    if (!strcmp(op, "list_apps")) return cua_list_apps(args, e);
    if (!strcmp(op, "launch_app")) return cua_launch_app(args, e);
    if (!strcmp(op, "type_text") || !strcmp(op, "key") || !strcmp(op, "pointer_click") || !strcmp(op, "scroll") ||
        !strcmp(op, "drag") || !strcmp(op, "pointer_move")) {
        if (private_window) return cua_private_inject(h, args, e);
        return cua_inject(h, args, e);
    }
    cua_fail(e, "unsupported operation: %s", op);
    return NULL;
}

static char *error_response(const char *msg) {
    jv *r = jv_obj();
    jv_set(r, "ok", jv_bool(false));
    char *clean = cua_utf8_lossy(msg, strlen(msg));
    jv_set(r, "error", jv_str(clean));
    free(clean);
    char *s = jv_dumps(r);
    jv_free(r);
    return s;
}

char *cua_handle_line(cua_helper *h, const char *line, size_t len) {
    if (len > CUA_MAX_REQUEST) return error_response("request exceeds 128 KiB");
    char perr[160];
    jv *args = jv_parse(line, len, perr, sizeof perr);
    if (!args) return error_response(perr);
    cua_error e = {0};
    jv *result = cua_dispatch(h, args, &e);
    jv_free(args);
    if (!result) {
        char *s = error_response(e.msg ? e.msg : "operation failed");
        cua_error_clear(&e);
        return s;
    }
    cua_error_clear(&e);
    sbuf b = {0};
    sbuf_puts(&b, "{\"ok\":true,\"result\":");
    jv_dump(result, &b);
    sbuf_putc(&b, '}');
    jv_free(result);
    if (b.len > CUA_MAX_RESPONSE) {
        sbuf_free(&b);
        return error_response("response exceeds 8 MiB");
    }
    return sbuf_take(&b);
}

static bool write_all(int fd, const char *data, size_t len) {
    while (len) {
        ssize_t n = write(fd, data, len);
        if (n < 0 && errno == EINTR) continue;
        if (n <= 0) return false;
        data += n;
        len -= (size_t)n;
    }
    return true;
}

static bool respond(int out_fd, char *response) {
    size_t n = strlen(response);
    bool ok = write_all(out_fd, response, n) && write_all(out_fd, "\n", 1);
    free(response);
    return ok;
}

int cua_serve(cua_helper *h, int in_fd, int out_fd) {
    sbuf line = {0};
    bool overflow = false;
    char chunk[65536];
    while (1) {
        ssize_t n = read(in_fd, chunk, sizeof chunk);
        if (n < 0 && errno == EINTR) continue;
        if (n <= 0) break;
        const char *p = chunk, *end = chunk + n;
        while (p < end) {
            const char *nl = memchr(p, '\n', (size_t)(end - p));
            size_t take = (size_t)((nl ? nl : end) - p);
            if (!overflow) {
                if (line.len + take > CUA_MAX_REQUEST) {
                    overflow = true;
                    sbuf_free(&line);
                } else {
                    sbuf_putn(&line, p, take);
                }
            }
            if (!nl) break;
            p = nl + 1;
            char *response = overflow ? error_response("request exceeds 128 KiB")
                                      : cua_handle_line(h, line.data ? line.data : "", line.len);
            overflow = false;
            sbuf_free(&line);
            if (!respond(out_fd, response)) return 1;
        }
    }
    if (overflow || line.len) {
        char *response = overflow ? error_response("request exceeds 128 KiB")
                                  : cua_handle_line(h, line.data, line.len);
        sbuf_free(&line);
        if (!respond(out_fd, response)) return 1;
    }
    sbuf_free(&line);
    return 0;
}
