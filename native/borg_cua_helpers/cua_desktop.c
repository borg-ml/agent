/* Desktop side: compositor window listing (niri, sway, Hyprland, X11 EWMH,
 * wlr foreign-toplevel), screenshots (grim / dms / niri / ImageMagick) and
 * input injection (evdev uinput, wtype / xdotool). */
#define _GNU_SOURCE
#include <ctype.h>
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <linux/uinput.h>
#include <math.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/wait.h>
#include <unistd.h>

#include "cua_helper.h"

#define ABS_MAX_VALUE 65535
#define MAX_COMPOSITOR_WINDOWS 512

/* ---- backend selection ---------------------------------------------------- */

static bool have(const char *program) {
    char *p = cua_which(program);
    free(p);
    return p != NULL;
}

const char *cua_compositor_backend(void) {
    if (cua_env_set("NIRI_SOCKET") && have("niri")) return "niri";
    if (cua_env_set("SWAYSOCK") && have("swaymsg")) return "sway";
    if (cua_env_set("HYPRLAND_INSTANCE_SIGNATURE") && have("hyprctl")) return "hyprland";
    if (cua_env_set("WAYLAND_DISPLAY")) return have("lswt") ? "foreign-toplevel" : NULL;
    if (cua_env_set("DISPLAY") && have("xprop")) return "x11";
    return NULL;
}

const char *cua_typing_tool(void) {
    const char *s = cua_session_type();
    if (!s) return NULL;
    return !strcmp(s, "wayland") ? "wtype" : "xdotool";
}

bool cua_input_requirements(cua_strv *missing) {
    if (access("/dev/uinput", W_OK) != 0)
        cua_strv_push(missing, "/dev/uinput is not writable (add the user to the input group or install a udev rule)");
    const char *tool = cua_typing_tool();
    if (!tool) {
        cua_strv_push(missing, "no Wayland or X11 display session");
    } else if (!have(tool)) {
        char *s = cua_asprintf("%s is not installed (needed for type_text)", tool);
        cua_strv_push(missing, s);
        free(s);
    }
    return missing->n == 0;
}

jv *cua_window_capabilities(const char **backend_out, bool *capture) {
    const char *backend = cua_compositor_backend();
    jv *lim = jv_arr();
    *capture = false;
    if (backend && !strcmp(backend, "niri")) {
        jv_push(lim, jv_str("niri: scope=window uses niri's own window screenshot, which renders only that window's "
                            "surfaces even when it is on another workspace or scrolled off-screen, without changing "
                            "focus. niri also copies each capture to the clipboard and shows a transient notification."));
        jv_push(lim, jv_str("niri: coordinate_space=window and element-targeted pointer ops use niri's IPC geometry, "
                            "which niri exposes only for floating windows; they are refused for tiled windows."));
        *capture = true;
    } else if (backend && (!strcmp(backend, "sway") || !strcmp(backend, "hyprland"))) {
        char *s = cua_asprintf("%s: scope=window crops the composited desktop to the compositor's window geometry "
                               "(grim -g); overlapping windows appear in the crop.", backend);
        jv_push(lim, jv_str(s));
        free(s);
        *capture = have("grim");
    } else if (backend && !strcmp(backend, "x11")) {
        *capture = have("import");
        char *s = cua_asprintf("X11: windows come from EWMH _NET_CLIENT_LIST; scope=window uses ImageMagick import "
                               "-window%s, where overlapping windows can show through without a compositor.",
                               *capture ? "" : " (not installed: install imagemagick)");
        jv_push(lim, jv_str(s));
        free(s);
    } else if (backend && !strcmp(backend, "foreign-toplevel")) {
        jv_push(lim, jv_str("wlr/ext foreign-toplevel via lswt: windows are listed without geometry or pid; "
                            "scope=window is unavailable."));
    } else {
        jv_push(lim, jv_str("No compositor window backend detected (niri, sway, Hyprland, lswt or X11 EWMH): "
                            "list_windows shows only AT-SPI windows and scope=window is unavailable."));
    }
    *backend_out = backend;
    return lim;
}

/* ---- compositor listing --------------------------------------------------- */

static jv *json_of(const char *const *argv, cua_error *e) {
    size_t len;
    char *text = cua_run_text(argv, 3000, &len, e);
    if (!text) return NULL;
    char err[160];
    jv *v = jv_parse(text, len, err, sizeof err);
    free(text);
    if (!v) cua_fail(e, "%s: %s", argv[0], err);
    return v;
}

static double num_or(const jv *v, double def) {
    double d;
    return jv_as_num(v, &d) ? d : def;
}

static const jv *idx(const jv *arr, size_t i) {
    return arr && arr->kind == JV_ARR && i < arr->n ? arr->items[i] : NULL;
}

static jv *rect(double x, double y, double w, double h) {
    jv *r = jv_obj();
    jv_set(r, "x", jv_int(llround(x)));
    jv_set(r, "y", jv_int(llround(y)));
    jv_set(r, "width", jv_int(llround(w)));
    jv_set(r, "height", jv_int(llround(h)));
    return r;
}

static jv *id_text(const char *prefix, const jv *native) {
    char *raw = native && native->kind == JV_STR ? cua_strdup(native->str) : jv_dumps(native);
    char *s = cua_asprintf("%s:%s", prefix, raw);
    free(raw);
    jv *v = jv_str(s);
    free(s);
    return v;
}

static jv *entry_new(const char *backend, const jv *native, const char *prefix) {
    jv *e = jv_obj();
    jv_set(e, "id", id_text(prefix, native));
    jv_set(e, "backend", jv_str(backend));
    jv_set(e, "native_id", jv_clone(native));
    return e;
}

static jv *str_or_null(const jv *v) { return v && v->kind == JV_STR && v->len ? jv_clone(v) : jv_null(); }

static jv *niri_list(cua_error *e) {
    static const char *const wa[] = {"niri", "msg", "--json", "windows", NULL};
    static const char *const sa[] = {"niri", "msg", "--json", "workspaces", NULL};
    static const char *const oa[] = {"niri", "msg", "--json", "outputs", NULL};
    jv *windows = json_of(wa, e);
    if (!windows) return NULL;
    jv *spaces = json_of(sa, e);
    jv *outputs = spaces ? json_of(oa, e) : NULL;
    if (!outputs) {
        jv_free(windows);
        jv_free(spaces);
        return NULL;
    }
    double scale = 0;
    for (size_t i = 0; outputs->kind == JV_OBJ && i < outputs->n; i++) {
        double s = num_or(jv_get(jv_get(outputs->items[i], "logical"), "scale"), 0);
        if (s > scale) scale = s;
    }
    if (scale <= 0) scale = 1;
    jv *result = jv_arr();
    for (size_t i = 0; windows->kind == JV_ARR && i < windows->n && i < MAX_COMPOSITOR_WINDOWS; i++) {
        const jv *w = windows->items[i];
        const jv *space = NULL;
        for (size_t s = 0; spaces->kind == JV_ARR && s < spaces->n; s++)
            if (jv_equal(jv_get(spaces->items[s], "id"), jv_get(w, "workspace_id"))) space = spaces->items[s];
        const char *output_name = space ? jv_getstr(space, "output") : NULL;
        const jv *output = output_name ? jv_get(outputs, output_name) : NULL;
        const jv *logical = output ? jv_get(output, "logical") : NULL;
        if (logical && logical->kind != JV_OBJ) logical = NULL;
        const jv *layout = jv_get(w, "layout");
        double size[2] = {num_or(idx(jv_get(layout, "window_size"), 0), 0),
                          num_or(idx(jv_get(layout, "window_size"), 1), 0)};
        bool active = space && jv_is_true(jv_get(space, "is_active"));
        const jv *tile = jv_get(layout, "tile_pos_in_workspace_view");
        double tx, ty;
        jv *entry = entry_new("niri", jv_get(w, "id"), "niri");
        jv *geometry = NULL;
        if (active && logical && jv_as_num(idx(tile, 0), &tx) && jv_as_num(idx(tile, 1), &ty)) {
            const jv *off = jv_get(layout, "window_offset_in_tile");
            geometry = rect((num_or(jv_get(logical, "x"), 0) + tx + num_or(idx(off, 0), 0)) * scale,
                            (num_or(jv_get(logical, "y"), 0) + ty + num_or(idx(off, 1), 0)) * scale, size[0] * scale,
                            size[1] * scale);
        }
        jv_set(entry, "title", jv_str(jv_getstr(w, "title") ? jv_getstr(w, "title") : ""));
        jv_set(entry, "app_id", str_or_null(jv_get(w, "app_id")));
        long long pid;
        jv_set(entry, "pid", jv_as_int(jv_get(w, "pid"), &pid) ? jv_int(pid) : jv_null());
        const jv *wsname = space ? jv_get(space, "name") : NULL;
        jv_set(entry, "workspace", !space ? jv_null()
                                   : wsname && wsname->kind == JV_STR && wsname->len ? jv_clone(wsname)
                                                                                      : jv_clone(jv_get(space, "idx")));
        jv_set(entry, "output", jv_str(output_name));
        jv_set(entry, "focused", jv_bool(jv_is_true(jv_get(w, "is_focused"))));
        jv_set(entry, "floating", jv_bool(jv_is_true(jv_get(w, "is_floating"))));
        jv_set(entry, "visible", !space || !active ? jv_bool(false) : jv_null());
        jv_set(entry, "geometry", geometry ? geometry : jv_null());
        jv *sz = jv_obj();
        jv_set(sz, "width", jv_int(llround(size[0] * scale)));
        jv_set(sz, "height", jv_int(llround(size[1] * scale)));
        jv_set(entry, "size", sz);
        jv_set(entry, "scale", jv_num(logical ? num_or(jv_get(logical, "scale"), 1) : 1));
        jv_push(result, entry);
    }
    jv_free(windows);
    jv_free(spaces);
    jv_free(outputs);
    return result;
}

static void walk_sway(const jv *node, const char *output, const jv *workspace, double scale, jv *result) {
    const char *type = jv_getstr(node, "type");
    if (type && !strcmp(type, "output")) output = jv_getstr(node, "name");
    if (type && !strcmp(type, "workspace")) workspace = jv_get(node, "name");
    const jv *kids[2] = {jv_get(node, "nodes"), jv_get(node, "floating_nodes")};
    size_t nkids = 0;
    for (int k = 0; k < 2; k++) nkids += kids[k] && kids[k]->kind == JV_ARR ? kids[k]->n : 0;
    bool has_client = false;
    const char *client_keys[] = {"pid", "app_id", "window"};
    for (int k = 0; k < 3; k++) {
        const jv *v = jv_get(node, client_keys[k]);
        if (!jv_is_null(v) && !(v->kind == JV_NUM && v->num == 0) && !(v->kind == JV_STR && !v->len)) has_client = true;
    }
    if (!nkids && type && (!strcmp(type, "con") || !strcmp(type, "floating_con")) && has_client &&
        result->n < MAX_COMPOSITOR_WINDOWS) {
        const jv *outer = jv_get(node, "rect"), *inner = jv_get(node, "window_rect");
        double w = num_or(jv_get(inner, "width"), num_or(jv_get(outer, "width"), 0));
        double hgt = num_or(jv_get(inner, "height"), num_or(jv_get(outer, "height"), 0));
        double x = (num_or(jv_get(outer, "x"), 0) + num_or(jv_get(inner, "x"), 0)) * scale;
        double y = (num_or(jv_get(outer, "y"), 0) + num_or(jv_get(inner, "y"), 0)) * scale;
        jv *entry = entry_new("sway", jv_get(node, "id"), "sway");
        jv_set(entry, "title", jv_str(jv_getstr(node, "name") ? jv_getstr(node, "name") : ""));
        const jv *app = jv_get(node, "app_id");
        jv_set(entry, "app_id", app && app->kind == JV_STR && app->len ? jv_clone(app)
                                                                        : str_or_null(jv_get(jv_get(node, "window_properties"), "class")));
        long long pid;
        jv_set(entry, "pid", jv_as_int(jv_get(node, "pid"), &pid) ? jv_int(pid) : jv_null());
        jv_set(entry, "workspace", workspace ? jv_clone(workspace) : jv_null());
        jv_set(entry, "output", jv_str(output));
        jv_set(entry, "focused", jv_bool(jv_is_true(jv_get(node, "focused"))));
        jv_set(entry, "floating", jv_bool(!strcmp(type, "floating_con")));
        jv_set(entry, "visible", jv_bool(jv_is_true(jv_get(node, "visible"))));
        jv_set(entry, "geometry", w > 0 && hgt > 0 ? rect(x, y, w * scale, hgt * scale) : jv_null());
        jv *sz = jv_obj();
        jv_set(sz, "width", jv_int(llround(w * scale)));
        jv_set(sz, "height", jv_int(llround(hgt * scale)));
        jv_set(entry, "size", sz);
        jv_set(entry, "scale", jv_num(scale));
        jv_push(result, entry);
    }
    for (int k = 0; k < 2; k++)
        for (size_t i = 0; kids[k] && kids[k]->kind == JV_ARR && i < kids[k]->n; i++)
            walk_sway(kids[k]->items[i], output, workspace, scale, result);
}

static jv *sway_list(cua_error *e) {
    static const char *const argv[] = {"swaymsg", "-r", "-t", "get_tree", NULL};
    jv *tree = json_of(argv, e);
    if (!tree) return NULL;
    double scale = 0;
    const jv *outs = jv_get(tree, "nodes");
    for (size_t i = 0; outs && outs->kind == JV_ARR && i < outs->n; i++) {
        double s = num_or(jv_get(outs->items[i], "scale"), 0);
        if (s > scale) scale = s;
    }
    jv *result = jv_arr();
    walk_sway(tree, NULL, NULL, scale > 0 ? scale : 1, result);
    jv_free(tree);
    return result;
}

static jv *hyprland_list(cua_error *e) {
    static const char *const ca[] = {"hyprctl", "-j", "clients", NULL};
    static const char *const ma[] = {"hyprctl", "-j", "monitors", NULL};
    jv *clients = json_of(ca, e);
    if (!clients) return NULL;
    jv *monitors = json_of(ma, e);
    if (!monitors) {
        jv_free(clients);
        return NULL;
    }
    double scale = 0;
    for (size_t i = 0; monitors->kind == JV_ARR && i < monitors->n; i++) {
        double s = num_or(jv_get(monitors->items[i], "scale"), 0);
        if (s > scale) scale = s;
    }
    if (scale <= 0) scale = 1;
    jv *result = jv_arr();
    for (size_t i = 0; clients->kind == JV_ARR && i < clients->n && i < MAX_COMPOSITOR_WINDOWS; i++) {
        const jv *c = clients->items[i];
        if (jv_get(c, "mapped") && !jv_is_true(jv_get(c, "mapped"))) continue;
        const jv *at = jv_get(c, "at"), *size = jv_get(c, "size");
        jv *entry = entry_new("hyprland", jv_get(c, "address"), "hyprland");
        jv_set(entry, "title", jv_str(jv_getstr(c, "title") ? jv_getstr(c, "title") : ""));
        jv_set(entry, "app_id", str_or_null(jv_get(c, "class")));
        long long pid, focus;
        jv_set(entry, "pid", jv_as_int(jv_get(c, "pid"), &pid) && pid > 0 ? jv_int(pid) : jv_null());
        jv_set(entry, "workspace", jv_clone(jv_get(jv_get(c, "workspace"), "name")));
        jv_set(entry, "output", jv_clone(jv_get(c, "monitor")));
        jv_set(entry, "focused", jv_bool(jv_as_int(jv_get(c, "focusHistoryID"), &focus) && focus == 0));
        jv_set(entry, "floating", jv_bool(jv_is_true(jv_get(c, "floating"))));
        jv_set(entry, "visible", jv_bool(!jv_is_true(jv_get(c, "hidden"))));
        double w = num_or(idx(size, 0), 0), hgt = num_or(idx(size, 1), 0);
        jv_set(entry, "geometry", w > 0 && hgt > 0 ? rect(num_or(idx(at, 0), 0) * scale, num_or(idx(at, 1), 0) * scale,
                                                        w * scale, hgt * scale)
                                                   : jv_null());
        jv *sz = jv_obj();
        jv_set(sz, "width", jv_int(llround(w * scale)));
        jv_set(sz, "height", jv_int(llround(hgt * scale)));
        jv_set(entry, "size", sz);
        jv_set(entry, "scale", jv_num(scale));
        jv_push(result, entry);
    }
    jv_free(clients);
    jv_free(monitors);
    return result;
}

/* xprop value after '=' (or after ':' for window-id lists). */
static char *xprop_value(const char *text, const char *prop) {
    const char *p = strstr(text, prop);
    if (!p) return NULL;
    const char *eq = strpbrk(p, "=:");
    if (!eq) return NULL;
    const char *end = strchr(eq, '\n');
    size_t n = end ? (size_t)(end - eq - 1) : strlen(eq + 1);
    char *v = cua_malloc(n + 1);
    memcpy(v, eq + 1, n);
    v[n] = 0;
    return v;
}

static char *xprop_string(const char *raw) {
    const char *q = raw ? strchr(raw, '"') : NULL;
    if (!q) return cua_strdup("");
    sbuf b = {0};
    for (q++; *q && *q != '"'; q++) {
        if (*q == '\\' && q[1]) q++;
        sbuf_putc(&b, *q);
    }
    char *s = sbuf_take(&b);
    char *clean = cua_utf8_lossy(s, strlen(s));
    free(s);
    return clean;
}

static jv *x11_list(cua_error *e) {
    static const char *const root[] = {"xprop", "-root", "_NET_CLIENT_LIST", "_NET_ACTIVE_WINDOW", NULL};
    char *text = cua_run_text(root, 3000, NULL, e);
    if (!text) return NULL;
    char *list = xprop_value(text, "_NET_CLIENT_LIST");
    char *active_raw = xprop_value(text, "_NET_ACTIVE_WINDOW");
    unsigned long active = 0;
    if (active_raw) {
        const char *hex = strstr(active_raw, "0x");
        if (hex) active = strtoul(hex, NULL, 16);
    }
    free(active_raw);
    free(text);
    jv *result = jv_arr();
    char *save = NULL;
    for (char *tok = list ? strtok_r(list, ", ", &save) : NULL; tok && result->n < MAX_COMPOSITOR_WINDOWS;
         tok = strtok_r(NULL, ", ", &save)) {
        if (strncmp(tok, "0x", 2)) continue;
        unsigned long xid = strtoul(tok, NULL, 16);
        char hexid[32];
        snprintf(hexid, sizeof hexid, "%#lx", xid);
        const char *argv[] = {"xprop", "-id", hexid, "_NET_WM_NAME", "WM_NAME", "WM_CLASS", "_NET_WM_PID", NULL};
        cua_error ignored = {0};
        char *props = cua_run_text(argv, 3000, NULL, &ignored);
        cua_error_clear(&ignored);
        if (!props) continue;
        char *name_raw = xprop_value(props, "_NET_WM_NAME");
        if (!name_raw || !strchr(name_raw, '"')) {
            free(name_raw);
            name_raw = xprop_value(props, "WM_NAME");
        }
        char *title = xprop_string(name_raw);
        char *class_raw = xprop_value(props, "WM_CLASS");
        const char *second = class_raw ? strchr(class_raw, ',') : NULL;
        char *app = xprop_string(second ? second : class_raw);
        char *pid_raw = xprop_value(props, "_NET_WM_PID");
        long pid = pid_raw ? strtol(pid_raw, NULL, 10) : 0;
        jv *native = jv_int((long long)xid);
        jv *entry = jv_obj();
        char idbuf[64];
        snprintf(idbuf, sizeof idbuf, "x11:%#lx", xid);
        jv_set(entry, "id", jv_str(idbuf));
        jv_set(entry, "backend", jv_str("x11"));
        jv_set(entry, "native_id", native);
        jv_set(entry, "title", jv_str(title));
        jv_set(entry, "app_id", app[0] ? jv_str(app) : jv_null());
        jv_set(entry, "pid", pid > 0 ? jv_int(pid) : jv_null());
        jv_set(entry, "workspace", jv_null());
        jv_set(entry, "output", jv_null());
        jv_set(entry, "focused", jv_bool(xid == active));
        jv_set(entry, "floating", jv_null());
        jv_set(entry, "visible", jv_null());
        jv_set(entry, "geometry", jv_null());
        jv_set(entry, "size", jv_null());
        jv_set(entry, "scale", jv_num(1));
        if (have("xdotool")) {
            const char *geo[] = {"xdotool", "getwindowgeometry", "--shell", hexid, NULL};
            char *g = cua_run_text(geo, 3000, NULL, &ignored);
            cua_error_clear(&ignored);
            if (g) {
                char *xs = strstr(g, "X="), *ys = strstr(g, "Y="), *ws = strstr(g, "WIDTH="), *hs = strstr(g, "HEIGHT=");
                if (xs && ys && ws && hs)
                    jv_set(entry, "geometry", rect(atof(xs + 2), atof(ys + 2), atof(ws + 6), atof(hs + 7)));
                free(g);
            }
        }
        jv_push(result, entry);
        free(name_raw);
        free(title);
        free(class_raw);
        free(app);
        free(pid_raw);
        free(props);
    }
    free(list);
    return result;
}

static jv *lswt_list(cua_error *e) {
    static const char *const argv[] = {"lswt", "-j", NULL};
    jv *doc = json_of(argv, e);
    if (!doc) return NULL;
    const jv *tops = doc->kind == JV_ARR ? doc : jv_get(doc, "toplevels");
    jv *result = jv_arr();
    for (size_t i = 0; tops && tops->kind == JV_ARR && i < tops->n && i < MAX_COMPOSITOR_WINDOWS; i++) {
        const jv *t = tops->items[i];
        const jv *ident = jv_get(t, "identifier");
        jv *native = ident && !jv_is_null(ident) ? jv_clone(ident) : jv_int((long long)i);
        jv *entry = entry_new("foreign-toplevel", native, "toplevel");
        jv_free(native);
        jv_set(entry, "title", jv_str(jv_getstr(t, "title") ? jv_getstr(t, "title") : ""));
        jv_set(entry, "app_id", str_or_null(jv_get(t, "app-id")));
        jv_set(entry, "pid", jv_null());
        jv_set(entry, "workspace", jv_null());
        jv_set(entry, "output", jv_null());
        jv_set(entry, "focused", jv_bool(jv_is_true(jv_get(t, "activated"))));
        jv_set(entry, "floating", jv_null());
        jv_set(entry, "visible", jv_null());
        jv_set(entry, "geometry", jv_null());
        jv_set(entry, "size", jv_null());
        jv_set(entry, "scale", jv_num(1));
        jv_push(result, entry);
    }
    jv_free(doc);
    return result;
}

jv *cua_compositor_list(const char *backend, cua_error *e) {
    if (!backend) backend = cua_compositor_backend();
    if (!backend) return jv_arr();
    if (!strcmp(backend, "niri")) return niri_list(e);
    if (!strcmp(backend, "sway")) return sway_list(e);
    if (!strcmp(backend, "hyprland")) return hyprland_list(e);
    if (!strcmp(backend, "x11")) return x11_list(e);
    if (!strcmp(backend, "foreign-toplevel")) return lswt_list(e);
    return jv_arr();
}

jv *cua_compositor_public(const jv *entry) {
    static const char *const keys[] = {"backend", "native_id", "title", "app_id", "pid", "workspace",
                                       "output", "focused", "floating", "visible", "geometry", "size", NULL};
    jv *p = jv_obj();
    for (const char *const *k = keys; *k; k++) {
        const jv *v = jv_get(entry, *k);
        jv_set(p, *k, v ? jv_clone(v) : jv_null());
    }
    return p;
}

/* Title without control/symbol noise: collapse whitespace, drop non-ASCII
 * symbols that apps animate between reads (spinners, bells). */
static char *title_key(const char *title) {
    sbuf b = {0};
    bool space = false;
    const unsigned char *p = (const unsigned char *)title;
    while (*p) {
        size_t n = cua_utf8_seq_len(p, strlen((const char *)p));
        if (!n) n = 1;
        bool symbol = n == 3 && (p[0] == 0xE2 && (p[1] >= 0x80 && p[1] <= 0x9F)) && !(p[1] == 0x80);
        if (n == 4 || symbol) {
            p += n;
            continue;
        }
        if (*p == ' ' || *p == '\t' || *p == '\n') {
            space = b.len > 0;
            p++;
            continue;
        }
        if (space) sbuf_putc(&b, ' ');
        space = false;
        sbuf_putn(&b, p, n);
        p += n;
    }
    return sbuf_take(&b);
}

static bool title_eq(const char *a, const char *b, int pass) {
    if (!a || !b) return false;
    if (pass == 0) return !strcmp(a, b);
    char *ka = title_key(a), *kb = title_key(b);
    bool eq = !strcmp(ka, kb);
    free(ka);
    free(kb);
    return eq;
}

/* Map AT-SPI windows ([{key,pid,title,active}]) to compositor entries by pid,
 * then (normalised) title; ambiguous candidates stay unmatched. */
void cua_correlate(jv *accessible, const jv *listed, jv *matches) {
    size_t n = listed->n;
    bool *used = cua_calloc(n + 1, sizeof *used);
    for (int pass = 0; pass < 2; pass++) {
        for (size_t a = 0; a < accessible->n; a++) {
            const jv *acc = accessible->items[a];
            const char *key = jv_getstr(acc, "key");
            if (jv_get(matches, key)) continue;
            long long pid = 0;
            bool has_pid = jv_as_int(jv_get(acc, "pid"), &pid) && pid != 0;
            size_t same_pid_acc = 0;
            for (size_t o = 0; has_pid && o < accessible->n; o++) {
                long long op;
                if (jv_as_int(jv_get(accessible->items[o], "pid"), &op) && op == pid) same_pid_acc++;
            }
            long chosen = -1;
            size_t pid_count = 0, pid_title = 0, title_count = 0;
            long pid_only = -1, pid_titled = -1, titled = -1, focus_pick = -1;
            size_t focus_count = 0;
            for (size_t c = 0; c < n; c++) {
                if (used[c]) continue;
                const jv *cw = listed->items[c];
                long long cpid;
                bool pid_match = has_pid && jv_as_int(jv_get(cw, "pid"), &cpid) && cpid == pid;
                bool tmatch = title_eq(jv_getstr(acc, "title"), jv_getstr(cw, "title"), pass);
                if (pid_match) {
                    pid_count++;
                    pid_only = (long)c;
                    if (tmatch) {
                        pid_title++;
                        pid_titled = (long)c;
                        if (jv_is_true(jv_get(cw, "focused")) == jv_is_true(jv_get(acc, "active"))) {
                            focus_count++;
                            focus_pick = (long)c;
                        }
                    }
                }
                if (tmatch) {
                    title_count++;
                    titled = (long)c;
                }
            }
            if (pid_count == 1 && same_pid_acc == 1) chosen = pid_only;
            else if (pid_title == 1) chosen = pid_titled;
            else if (pid_title > 1 && focus_count == 1) chosen = focus_pick;
            else if (pid_count == 0 && title_count == 1) chosen = titled;
            if (chosen >= 0) {
                used[chosen] = true;
                jv_set(matches, key, jv_clone(listed->items[chosen]));
            }
        }
    }
    free(used);
}

static const jv *fresh_entry(cua_helper *h, const char *wid, cua_error *e) {
    jv *listed = cua_windows(h, e);
    if (!listed) return NULL;
    jv_free(listed);
    for (size_t i = 0; i < h->compositor->n; i++)
        if (!strcmp(jv_getstr(h->compositor->items[i], "id"), wid)) return h->compositor->items[i];
    return jv_get(h->accessible_compositor, wid);
}

/* ---- screenshots ---------------------------------------------------------- */

/* Full desktop PNG within the attachment bound, *w x *h; *scale < 1 when
 * downscaled. */
static char *desktop_png(size_t *len, int *w, int *h, double *scale, cua_error *e) {
    *scale = 1;
    const char *const *argv;
    static const char *const grim[] = {"grim", "-", NULL};
    static const char *const dms[] = {"dms", "screenshot", "all", "--stdout", "--no-clipboard", "--no-file",
                                      "--no-notify", NULL};
    static const char *const import[] = {"import", "-window", "root", "png:-", NULL};
    if (cua_env_set("WAYLAND_DISPLAY") && have("grim")) argv = grim;
    else if (cua_env_set("WAYLAND_DISPLAY") && have("dms")) argv = dms;
    else if (cua_env_set("DISPLAY") && have("import")) argv = import;
    else {
        cua_fail(e, "desktop capture needs grim (or dms) on a Wayland compositor with wlr-screencopy, or ImageMagick "
                    "import on X11");
        return NULL;
    }
    cua_error inner = {0};
    char *data = cua_run_text(argv, 10000, len, &inner);
    if (!data) {
        cua_fail(e, "desktop capture failed: %s", inner.msg ? inner.msg : "capture failed");
        cua_error_clear(&inner);
        return NULL;
    }
    cua_png_fit(&data, len, CUA_MAX_IMAGE, w, h, scale, e);
    return data;
}

/* niri's screenshot-window also replaces the clipboard. Its text content is
 * saved first and put back afterwards; every step is best effort. */
typedef struct {
    enum { CLIP_UNKNOWN, CLIP_EMPTY, CLIP_SAVED } state;
    char *mime, *data;
    size_t len;
} clipboard;

#define CLIP_MAX ((size_t)2 << 20)

static bool wl_paste(const char *const *argv, size_t max, cua_run *run) {
    cua_error ignored = {0};
    cua_run_opts opts = {.argv = argv, .timeout_ms = 250, .max_output = max};
    *run = (cua_run){0};
    bool ok = cua_run_cmd(&opts, run, &ignored);
    cua_error_clear(&ignored);
    return ok;
}

static clipboard clipboard_save(void) {
    clipboard c = {0};
    if (!cua_env_set("WAYLAND_DISPLAY") || !have("wl-paste") || !have("wl-copy")) return c;
    static const char *const list[] = {"wl-paste", "--list-types", NULL};
    cua_run run;
    if (!wl_paste(list, 65536, &run)) return c;
    if (!run.exited || run.code) {
        if (run.exited && (strstr(run.err, "Nothing is copied") || strstr(run.err, "No selection")))
            c.state = CLIP_EMPTY;
        cua_run_free(&run);
        return c;
    }
    const char *utf8 = NULL, *plain = NULL, *other = NULL;
    char *save = NULL;
    for (char *line = strtok_r(run.out, "\n", &save); line; line = strtok_r(NULL, "\n", &save)) {
        if (!strcmp(line, "text/plain;charset=utf-8")) utf8 = line;
        else if (!strcmp(line, "text/plain")) plain = line;
        else if (!other && strchr(line, '/') && strncmp(line, "image/", 6)) other = line;
    }
    const char *pick = utf8 ? utf8 : plain ? plain : other;
    if (!pick) {
        cua_run_free(&run);
        return c;
    }
    c.mime = cua_strdup(pick);
    cua_run_free(&run);
    const char *get[] = {"wl-paste", "--no-newline", "--type", c.mime, NULL};
    if (wl_paste(get, CLIP_MAX, &run) && run.exited && !run.code) {
        c.state = CLIP_SAVED;
        c.data = run.out;
        c.len = run.out_len;
        run.out = NULL;
    }
    cua_run_free(&run);
    return c;
}

/* wl-copy forks a child that serves the selection and keeps inherited fds
 * open, so it gets /dev/null for output and only the parent is awaited. */
static bool clipboard_put(const char *mime, const char *data, size_t len) {
    const char *set[] = {"wl-copy", "--type", mime, NULL};
    static const char *const clear[] = {"wl-copy", "--clear", NULL};
    const char *const *argv = mime ? set : clear;
    int in[2];
    if (pipe2(in, O_CLOEXEC) != 0) return false;
    pid_t pid = fork();
    if (pid == 0) {
        int null = open("/dev/null", O_RDWR);
        dup2(in[0], 0);
        if (null >= 0) {
            dup2(null, 1);
            dup2(null, 2);
        }
        for (int fd = 3; fd < 1024; fd++) close(fd);
        setsid();
        execvp(argv[0], (char *const *)argv);
        _exit(127);
    }
    close(in[0]);
    int64_t deadline = cua_now_ms() + 1000;
    bool ok = pid > 0;
    if (ok) {
        fcntl(in[1], F_SETFL, O_NONBLOCK);
        size_t done = 0;
        while (done < len && cua_now_ms() < deadline) {
            ssize_t n = write(in[1], data + done, len - done);
            if (n > 0) done += (size_t)n;
            else if (n < 0 && errno != EAGAIN && errno != EINTR) break;
            else cua_sleep_ms(5);
        }
        ok = done == len;
    }
    close(in[1]);
    while (pid > 0 && waitpid(pid, NULL, WNOHANG) == 0) {
        if (cua_now_ms() >= deadline) {
            kill(pid, SIGKILL);
            waitpid(pid, NULL, 0);
            break;
        }
        cua_sleep_ms(5);
    }
    return ok;
}

static void clipboard_restore(clipboard *c) {
    if (c->state == CLIP_SAVED) clipboard_put(c->mime, c->data, c->len);
    else if (c->state == CLIP_EMPTY) clipboard_put(NULL, NULL, 0);
    free(c->mime);
    free(c->data);
}

static char *window_png(const jv *entry, size_t *len, const char **method, cua_error *e) {
    const char *backend = jv_getstr(entry, "backend");
    const jv *native = jv_get(entry, "native_id");
    char *native_text = native && native->kind == JV_STR ? cua_strdup(native->str) : jv_dumps(native);
    char *data = NULL;
    if (!strcmp(backend, "niri")) {
        *method = "niri screenshot-window";
        const char *runtime = getenv("XDG_RUNTIME_DIR");
        char rnd[9];
        cua_random_hex(rnd, 8);
        char *path = cua_asprintf("%s/borg-cua-shot-%s.png", runtime && *runtime ? runtime : "/tmp", rnd);
        const char *argv[] = {"niri", "msg", "action", "screenshot-window", "--id", native_text,
                              "--write-to-disk", "true", "--path", path, NULL};
        clipboard saved = clipboard_save();
        char *out = cua_run_text(argv, 5000, NULL, e);
        if (out) {
            free(out);
            /* niri writes the file asynchronously */
            int64_t deadline = cua_now_ms() + 3000;
            size_t last = (size_t)-1;
            while (cua_now_ms() < deadline) {
                char *d = NULL;
                size_t n = 0;
                if (cua_read_file(path, CUA_MAX_IMAGE * 8, &d, &n) && n > 24 && n == last) {
                    data = d;
                    *len = n;
                    break;
                }
                free(d);
                last = n;
                cua_sleep_ms(50);
            }
            if (!data) cua_fail(e, "niri did not write the window screenshot");
        }
        clipboard_restore(&saved);
        unlink(path);
        free(path);
    } else if (!strcmp(backend, "x11")) {
        *method = "import -window";
        const jv *geo = jv_get(entry, "native_id");
        long long xid = 0;
        jv_as_int(geo, &xid);
        char hexid[32];
        snprintf(hexid, sizeof hexid, "%#llx", xid);
        const char *argv[] = {"import", "-window", hexid, "png:-", NULL};
        if (!have("import")) cua_fail(e, "X11 window capture needs ImageMagick import");
        else data = cua_run_text(argv, 10000, len, e);
    } else {
        *method = "grim -g";
        const jv *g = jv_get(entry, "geometry");
        long long x, y, w, h;
        if (jv_is_null(g) || !jv_as_int(jv_get(g, "x"), &x) || !jv_as_int(jv_get(g, "y"), &y) ||
            !jv_as_int(jv_get(g, "width"), &w) || !jv_as_int(jv_get(g, "height"), &h)) {
            cua_fail(e, "the %s backend reports no geometry for this window, so it cannot be captured", backend);
        } else if (!have("grim")) {
            cua_fail(e, "window capture needs grim");
        } else {
            double scale = num_or(jv_get(entry, "scale"), 1);
            char *region = cua_asprintf("%g,%g %gx%g", x / scale, y / scale, w / scale, h / scale);
            const char *argv[] = {"grim", "-g", region, "-", NULL};
            data = cua_run_text(argv, 5000, len, e);
            free(region);
        }
    }
    free(native_text);
    return data;
}

jv *cua_screenshot(cua_helper *h, const jv *scope, const char *window_id, cua_error *e) {
    const char *s = scope && scope->kind == JV_STR ? scope->str : NULL;
    if (s && !strcmp(s, "window")) {
        if (!window_id) {
            cua_fail(e, "scope=window requires window_id");
            return NULL;
        }
        const jv *found = fresh_entry(h, window_id, e);
        if (!found) {
            if (e->msg) return NULL;
            const char *backend = cua_compositor_backend();
            cua_fail(e, "window capture needs a compositor window backend (niri, sway, Hyprland or X11 EWMH); %s%s",
                     backend ? backend : "none was detected in this session",
                     backend ? " does not list this window" : "");
            return NULL;
        }
        jv *entry = jv_clone(found);
        size_t len = 0;
        const char *method = "";
        char *data = window_png(entry, &len, &method, e);
        int w = 0, hgt = 0;
        double scale = 1;
        if (data) cua_png_fit(&data, &len, CUA_MAX_IMAGE, &w, &hgt, &scale, e);
        if (!data) {
            jv_free(entry);
            return NULL;
        }
        jv *r = jv_obj();
        jv_set(r, "scope", jv_str("window"));
        jv_set(r, "window_id", jv_str(window_id));
        jv_set(r, "width", jv_int(w));
        jv_set(r, "height", jv_int(hgt));
        jv_set(r, "scale", jv_num(scale));
        jv_set(r, "capture_backend", jv_str(method));
        jv_set(r, "notes", jv_arr());
        jv_set(r, "compositor", cua_compositor_public(entry));
        jv_set(r, "coordinate_space", jv_str("window screenshot pixels; pass coordinate_space=window to pointer ops to target them"));
        jv_set(r, "borg_attachments", cua_attachment(data, len));
        if (scale < 1) {
            jv_set(r, "image_scale", jv_num(scale));
            jv_set(r, "note", jv_str("downscaled to fit 4 MiB; divide image x,y by image_scale for pointer ops"));
        }
        free(data);
        jv_free(entry);
        return r;
    }
    if (s && !strcmp(s, "desktop")) {
        size_t len;
        int w = 0, hgt = 0;
        double scale;
        char *data = desktop_png(&len, &w, &hgt, &scale, e);
        if (!data) return NULL;
        h->screen_w = (int)llround(w / scale);
        h->screen_h = (int)llround(hgt / scale);
        jv *r = jv_obj();
        jv_set(r, "scope", jv_str("desktop"));
        jv_set(r, "width", jv_int(w));
        jv_set(r, "height", jv_int(hgt));
        jv_set(r, "coordinate_space", jv_str("screenshot pixels, not AT-SPI screen coordinates"));
        jv_set(r, "borg_attachments", cua_attachment(data, len));
        if (scale < 1) {
            jv_set(r, "image_scale", jv_num(scale));
            jv_set(r, "note", jv_str("downscaled to fit 4 MiB; divide image x,y by image_scale for pointer ops"));
        }
        free(data);
        return r;
    }
    cua_fail(e, "scope must be \"desktop\" or \"window\" (window needs window_id)");
    return NULL;
}

/* ---- keys ----------------------------------------------------------------- */

static int letter_code(char c) {
    static const char *const rows[] = {"qwertyuiop", "asdfghjkl", "zxcvbnm"};
    static const int first[] = {16, 30, 44};
    for (int r = 0; r < 3; r++) {
        const char *p = strchr(rows[r], c);
        if (p && c) return first[r] + (int)(p - rows[r]);
    }
    return 0;
}

static int modifier_code(const char *part) {
    if (!strcmp(part, "ctrl") || !strcmp(part, "control")) return 29;
    if (!strcmp(part, "alt") || !strcmp(part, "option") || !strcmp(part, "opt")) return 56;
    if (!strcmp(part, "shift")) return 42;
    if (!strcmp(part, "cmd") || !strcmp(part, "command") || !strcmp(part, "meta") || !strcmp(part, "super") ||
        !strcmp(part, "win"))
        return 125;
    return 0;
}

static int key_code(const char *part) {
    size_t n = strlen(part);
    if (n == 1) {
        char c = part[0];
        if (c >= 'a' && c <= 'z') return letter_code(c);
        if (c == '0') return 11;
        if (c >= '1' && c <= '9') return 2 + (c - '1');
    }
    if (part[0] == 'f' && n >= 2 && n <= 3) {
        char *end;
        long f = strtol(part + 1, &end, 10);
        if (!*end && part[1] != '0' && f >= 1 && f <= 12) return f <= 10 ? 58 + (int)f : f == 11 ? 87 : 88;
    }
    static const struct { const char *name; int code; } named[] = {
        {"-", 12}, {"=", 13}, {"[", 26}, {"]", 27}, {";", 39}, {"'", 40}, {"`", 41}, {"\\", 43}, {",", 51},
        {".", 52}, {"/", 53}, {"return", 28}, {"enter", 28}, {"tab", 15}, {"space", 57}, {"backspace", 14},
        {"delete", 14}, {"forwarddelete", 111}, {"escape", 1}, {"esc", 1}, {"home", 102}, {"end", 107},
        {"pageup", 104}, {"pagedown", 109}, {"left", 105}, {"right", 106}, {"up", 103}, {"down", 108},
        {"insert", 110},
    };
    for (size_t i = 0; i < sizeof named / sizeof *named; i++)
        if (!strcmp(part, named[i].name)) return named[i].code;
    return 0;
}

bool cua_parse_keys(const jv *spec, uint16_t *mods, size_t *nmods, uint16_t *key, cua_error *e) {
    if (!spec || spec->kind != JV_STR) return cua_fail(e, "keys is required");
    char *copy = cua_strdup(spec->str);
    if (!*cua_trim(copy)) {
        free(copy);
        return cua_fail(e, "keys is required");
    }
    if (spec->len > 64) {
        free(copy);
        return cua_fail(e, "keys must be at most 64 characters");
    }
    for (char *p = copy; *p; p++)
        if (*p >= 'A' && *p <= 'Z') *p = (char)(*p - 'A' + 'a');
    *nmods = 0;
    int found = 0;
    char *cursor = copy;
    while (cursor) {
        char *plus = strchr(cursor, '+');
        if (plus) *plus = 0;
        char *part = cua_trim(cursor);
        int m = modifier_code(part), k;
        if (m) {
            bool dup = false;
            for (size_t i = 0; i < *nmods; i++) dup |= mods[i] == m;
            if (!dup) mods[(*nmods)++] = (uint16_t)m;
        } else if (!found && (k = key_code(part))) {
            found = k;
        } else {
            cua_fail(e, "unsupported key \"%s\"; use one non-modifier key per call", part);
            free(copy);
            return false;
        }
        cursor = plus ? plus + 1 : NULL;
    }
    free(copy);
    if (!found) {
        if (!*nmods) return cua_fail(e, "keys must name a key");
        found = mods[--*nmods];
    }
    *key = (uint16_t)found;
    return true;
}

bool cua_button_code(const jv *name, uint16_t *code, cua_error *e) {
    const char *s = jv_is_null(name) ? "left" : name->kind == JV_STR ? name->str : "";
    if (!strcmp(s, "left")) *code = 272;
    else if (!strcmp(s, "right")) *code = 273;
    else if (!strcmp(s, "middle")) *code = 274;
    else return cua_fail(e, "button must be left, right or middle");
    return true;
}

long long cua_notches(double pixels) {
    if (pixels == 0) return 0;
    long long n = llround(fabs(pixels) / 120.0);
    if (n < 1) n = 1;
    return pixels < 0 ? -n : n;
}

/* US-layout evdev key for one ASCII character. */
static bool us_key(unsigned char c, int *code, bool *shift) {
    *shift = false;
    if (c >= 'a' && c <= 'z') { *code = letter_code((char)c); return true; }
    if (c >= 'A' && c <= 'Z') { *code = letter_code((char)(c - 'A' + 'a')); *shift = true; return true; }
    if (c >= '1' && c <= '9') { *code = 2 + (c - '1'); return true; }
    static const char plain[] = "0 \n\t-=[];'`\\,./";
    static const int plain_codes[] = {11, 57, 28, 15, 12, 13, 26, 27, 39, 40, 41, 43, 51, 52, 53};
    static const char shifted[] = ")_+{}:\"~|<>?!@#$%^&*(";
    static const int shifted_codes[] = {11, 12, 13, 26, 27, 39, 40, 41, 43, 51, 52, 53, 2, 3, 4, 5, 6, 7, 8, 9, 10};
    const char *p = c ? strchr(plain, c) : NULL;
    if (p) { *code = plain_codes[p - plain]; return true; }
    p = c ? strchr(shifted, c) : NULL;
    if (p) { *code = shifted_codes[p - shifted]; *shift = true; return true; }
    return false;
}

/* ---- uinput --------------------------------------------------------------- */

static bool emit(int fd, int type, int code, int value) {
    struct input_event ev;
    memset(&ev, 0, sizeof ev);
    ev.type = (unsigned short)type;
    ev.code = (unsigned short)code;
    ev.value = value;
    return write(fd, &ev, sizeof ev) == (ssize_t)sizeof ev;
}

static bool syn(int fd) { return emit(fd, EV_SYN, SYN_REPORT, 0); }

static int uinput_open(const char *name, uint16_t product, bool keyboard, bool absolute, bool relative, cua_error *e) {
    int fd = open("/dev/uinput", O_WRONLY | O_NONBLOCK | O_CLOEXEC);
    if (fd < 0) {
        cua_fail(e, "input injection unavailable: cannot open /dev/uinput: %s", strerror(errno));
        return -1;
    }
    bool ok = ioctl(fd, UI_SET_EVBIT, EV_KEY) == 0 && ioctl(fd, UI_SET_EVBIT, EV_REL) == 0;
    for (int b = 272; b <= 274; b++) ok = ok && ioctl(fd, UI_SET_KEYBIT, b) == 0;
    if (keyboard)
        for (int k = 1; k <= 125; k++) ok = ok && ioctl(fd, UI_SET_KEYBIT, k) == 0;
    ok = ok && ioctl(fd, UI_SET_RELBIT, REL_WHEEL) == 0 && ioctl(fd, UI_SET_RELBIT, REL_HWHEEL) == 0;
    if (relative) ok = ok && ioctl(fd, UI_SET_RELBIT, REL_X) == 0 && ioctl(fd, UI_SET_RELBIT, REL_Y) == 0;
    if (absolute) {
        ok = ok && ioctl(fd, UI_SET_EVBIT, EV_ABS) == 0;
        for (int axis = ABS_X; axis <= ABS_Y && ok; axis++) {
            struct uinput_abs_setup abs;
            memset(&abs, 0, sizeof abs);
            abs.code = (unsigned short)axis;
            abs.absinfo.minimum = 0;
            abs.absinfo.maximum = ABS_MAX_VALUE;
            ok = ioctl(fd, UI_ABS_SETUP, &abs) == 0;
        }
    }
    struct uinput_setup setup;
    memset(&setup, 0, sizeof setup);
    setup.id.bustype = BUS_USB;
    setup.id.vendor = 0x1209;
    setup.id.product = product;
    setup.id.version = 1;
    snprintf(setup.name, sizeof setup.name, "%s", name);
    ok = ok && ioctl(fd, UI_DEV_SETUP, &setup) == 0 && ioctl(fd, UI_DEV_CREATE) == 0;
    if (!ok) {
        cua_fail(e, "cannot create the uinput device: %s", strerror(errno));
        close(fd);
        return -1;
    }
    cua_sleep_ms(500); /* let the compositor's libinput pick the device up */
    return fd;
}

static bool input_device(cua_helper *h, cua_error *e) {
    if (h->input_fd >= 0) return true;
    cua_strv missing = {0};
    if (!cua_input_requirements(&missing)) {
        sbuf b = {0};
        for (size_t i = 0; i < missing.n; i++) {
            if (i) sbuf_puts(&b, "; ");
            sbuf_puts(&b, missing.items[i]);
        }
        cua_fail(e, "input injection unavailable: %s", b.data);
        sbuf_free(&b);
        cua_strv_free(&missing);
        return false;
    }
    cua_strv_free(&missing);
    h->input_fd = uinput_open("Borg virtual input", 0xb0b6, true, true, false, e);
    return h->input_fd >= 0;
}

static bool mouse_device(cua_helper *h, cua_error *e) {
    if (h->mouse_fd >= 0) return true;
    if (access("/dev/uinput", W_OK) != 0)
        return cua_fail(e, "input injection unavailable: /dev/uinput is not writable (add the user to the input group "
                           "or install a udev rule)");
    h->mouse_fd = uinput_open("Borg virtual mouse", 0xb0b7, false, false, true, e);
    return h->mouse_fd >= 0;
}

void cua_input_close(cua_helper *h) {
    if (h->input_fd >= 0) {
        ioctl(h->input_fd, UI_DEV_DESTROY);
        close(h->input_fd);
    }
    if (h->mouse_fd >= 0) {
        ioctl(h->mouse_fd, UI_DEV_DESTROY);
        close(h->mouse_fd);
    }
    h->input_fd = h->mouse_fd = -1;
}

static bool press(cua_helper *h, int code, bool down, cua_error *e) {
    if (!emit(h->input_fd, EV_KEY, code, down) || !syn(h->input_fd))
        return cua_fail(e, "uinput write failed: %s", strerror(errno));
    return true;
}

static bool screen_size(cua_helper *h, cua_error *e) {
    if (h->screen_w > 0 && h->screen_h > 0) return true;
    size_t len;
    int w, hgt;
    double scale;
    char *data = desktop_png(&len, &w, &hgt, &scale, e);
    if (!data) return false;
    free(data);
    h->screen_w = (int)llround(w / scale);
    h->screen_h = (int)llround(hgt / scale);
    return true;
}

static int abs_coordinate(double pixel, int extent) {
    long long v = llround((pixel + 0.5) * (ABS_MAX_VALUE + 1.0) / extent);
    return (int)(v < 0 ? 0 : v > ABS_MAX_VALUE ? ABS_MAX_VALUE : v);
}

static bool move_abs(cua_helper *h, double x, double y, cua_error *e) {
    if (x < 0 || y < 0 || x >= h->screen_w || y >= h->screen_h)
        return cua_fail(e, "point %g,%g is outside the %dx%d desktop", x, y, h->screen_w, h->screen_h);
    int ax = abs_coordinate(x, h->screen_w), ay = abs_coordinate(y, h->screen_h);
    /* Nudge first so libinput sees motion even when the point is unchanged. */
    bool ok = emit(h->input_fd, EV_ABS, ABS_X, ax > 0 ? ax - 1 : ax + 1) && emit(h->input_fd, EV_ABS, ABS_Y, ay) &&
              syn(h->input_fd) && emit(h->input_fd, EV_ABS, ABS_X, ax) && syn(h->input_fd);
    cua_sleep_ms(20);
    return ok || cua_fail(e, "uinput write failed: %s", strerror(errno));
}

/* ---- focus ---------------------------------------------------------------- */

static bool compositor_focus(const jv *entry, cua_error *e) {
    const char *backend = jv_getstr(entry, "backend");
    const jv *native = jv_get(entry, "native_id");
    char *text = native && native->kind == JV_STR ? cua_strdup(native->str) : jv_dumps(native);
    char *out = NULL;
    if (!strcmp(backend, "niri")) {
        const char *argv[] = {"niri", "msg", "action", "focus-window", "--id", text, NULL};
        out = cua_run_text(argv, 3000, NULL, e);
    } else if (!strcmp(backend, "sway")) {
        char *crit = cua_asprintf("[con_id=%s]", text);
        const char *argv[] = {"swaymsg", crit, "focus", NULL};
        out = cua_run_text(argv, 3000, NULL, e);
        free(crit);
    } else if (!strcmp(backend, "hyprland")) {
        char *addr = cua_asprintf("address:%s", text);
        const char *argv[] = {"hyprctl", "dispatch", "focuswindow", addr, NULL};
        out = cua_run_text(argv, 3000, NULL, e);
        free(addr);
    } else if (!strcmp(backend, "x11")) {
        long long xid = 0;
        jv_as_int(native, &xid);
        char hexid[32];
        snprintf(hexid, sizeof hexid, "%lld", xid);
        const char *argv[] = {"xdotool", "windowactivate", "--sync", hexid, NULL};
        out = cua_run_text(argv, 3000, NULL, e);
    } else {
        cua_fail(e, "the %s window backend cannot focus windows", backend);
    }
    free(text);
    free(out);
    return out != NULL;
}

static char *focused_id(cua_error *e) {
    jv *listed = cua_compositor_list(NULL, e);
    if (!listed) return NULL;
    char *id = NULL;
    for (size_t i = 0; i < listed->n && !id; i++)
        if (jv_is_true(jv_get(listed->items[i], "focused"))) id = cua_strdup(jv_getstr(listed->items[i], "id"));
    jv_free(listed);
    return id;
}

/* Focus the target window and verify it; refuses when focus did not move. */
static bool focus_window(cua_helper *h, const jv *entry, const char *window_ref, cua_error *e) {
    if (!entry) {
        uint64_t bits = 0;
        if (window_ref && h->a11y->state(h->a11y->ctx, window_ref, &bits, e) && ((bits >> CUA_STATE_ACTIVE) & 1))
            return true;
        cua_error_clear(e);
        return cua_fail(e, "cannot focus the window: the compositor does not list it and it is not the active "
                           "window; refusing to inject input");
    }
    const char *target = jv_getstr(entry, "id");
    cua_error ignored = {0};
    char *current = focused_id(&ignored);
    cua_error_clear(&ignored);
    if (current && !strcmp(current, target)) {
        free(current);
        return true;
    }
    free(h->human_focus);
    h->human_focus = current;
    if (!compositor_focus(entry, e)) return false;
    int64_t deadline = cua_now_ms() + 1000;
    while (cua_now_ms() < deadline) {
        char *now = focused_id(&ignored);
        cua_error_clear(&ignored);
        bool ok = now && !strcmp(now, target);
        free(now);
        if (ok) return true;
        cua_sleep_ms(50);
    }
    return cua_fail(e, "the target window did not become focused; refusing to inject input");
}

bool cua_restore_focus(cua_helper *h, const jv *args) {
    if (!jv_is_true(jv_get(args, "restore_focus")) || !h->human_focus) return false;
    cua_error e = {0};
    jv *listed = cua_compositor_list(NULL, &e);
    bool restored = false;
    for (size_t i = 0; listed && i < listed->n && !restored; i++)
        if (!strcmp(jv_getstr(listed->items[i], "id"), h->human_focus))
            restored = compositor_focus(listed->items[i], &e);
    jv_free(listed);
    cua_error_clear(&e);
    free(h->human_focus);
    h->human_focus = NULL;
    return restored;
}

/* ---- injection ------------------------------------------------------------ */

static bool type_with_tool(const char *text, cua_error *e) {
    const char *tool = cua_typing_tool();
    if (!tool || !have(tool)) {
        cua_strv missing = {0};
        cua_input_requirements(&missing);
        cua_fail(e, "input injection unavailable: %s", missing.n ? missing.items[missing.n - 1] : "no typing tool");
        cua_strv_free(&missing);
        return false;
    }
    cua_run run;
    bool wtype = !strcmp(tool, "wtype");
    const char *wargv[] = {"wtype", "-d", "5", "--", text, NULL};
    const char *xargv[] = {"xdotool", "type", "--delay", "5", "--file", "/dev/stdin", NULL};
    cua_run_opts opts = {.argv = wtype ? wargv : xargv, .timeout_ms = 60000};
    if (!wtype) {
        opts.input = text;
        opts.input_len = strlen(text);
    }
    if (!cua_run_cmd(&opts, &run, e)) return false;
    bool ok = run.exited && run.code == 0;
    if (!ok) {
        char *detail = cua_utf8_lossy(run.err, run.err_len);
        cua_fail(e, "%s failed: %s", tool, cua_trim(detail));
        free(detail);
    }
    cua_run_free(&run);
    return ok;
}

static bool type_virtual(cua_helper *h, const char *text, cua_error *e) {
    for (const unsigned char *p = (const unsigned char *)text; *p; p++) {
        int code;
        bool shift;
        if (!us_key(*p, &code, &shift))
            return cua_fail(e, "this window has no accessibility tree, so text is typed with US-layout keys; "
                               "character U+%04X is not on that layout", *p);
    }
    for (const unsigned char *p = (const unsigned char *)text; *p; p++) {
        int code;
        bool shift;
        us_key(*p, &code, &shift);
        if ((shift && !press(h, 42, true, e)) || !press(h, code, true, e) || !press(h, code, false, e) ||
            (shift && !press(h, 42, false, e)))
            return false;
        cua_sleep_ms(5);
    }
    return true;
}

/* A desktop pixel for x/y keys (desktop or window coordinate space). */
static bool point_from_args(const jv *args, const jv *entry, const char *kx, const char *ky, double *x, double *y,
                            cua_error *e) {
    if (!jv_as_num(jv_get(args, kx), x) || !jv_as_num(jv_get(args, ky), y))
        return cua_fail(e, "pointer ops need element_id + observation_id or %s + %s", kx, ky);
    const jv *space = jv_get(args, "coordinate_space");
    if (!space || (space->kind == JV_STR && !strcmp(space->str, "desktop"))) return true;
    if (space->kind != JV_STR || strcmp(space->str, "window"))
        return cua_fail(e, "coordinate_space must be \"desktop\" or \"window\"");
    const jv *g = entry ? jv_get(entry, "geometry") : NULL;
    double gx, gy;
    if (jv_is_null(g) || !jv_as_num(jv_get(g, "x"), &gx) || !jv_as_num(jv_get(g, "y"), &gy))
        return cua_fail(e, "coordinate_space=window needs the window position, which the compositor does not report "
                           "for this window");
    *x += gx;
    *y += gy;
    return true;
}

static bool element_point(cua_helper *h, const char *obj, const jv *entry, double *x, double *y, cua_error *e) {
    const char *session = cua_session_type();
    bool wayland = session && !strcmp(session, "wayland");
    int ext[4];
    if (!h->a11y->extents(h->a11y->ctx, obj, wayland ? CUA_COORD_WINDOW : CUA_COORD_SCREEN, ext, e)) return false;
    if (ext[2] <= 0 || ext[3] <= 0) return cua_fail(e, "element has no on-screen bounds");
    double cx = ext[0] + ext[2] / 2.0, cy = ext[1] + ext[3] / 2.0;
    if (!wayland) {
        *x = cx;
        *y = cy;
        return true;
    }
    const jv *g = entry ? jv_get(entry, "geometry") : NULL;
    double gx, gy, scale = entry ? num_or(jv_get(entry, "scale"), 1) : 1;
    if (jv_is_null(g) || !jv_as_num(jv_get(g, "x"), &gx) || !jv_as_num(jv_get(g, "y"), &gy))
        return cua_fail(e, "the compositor reports no position for this window, so element-targeted pointer input "
                           "is refused on Wayland; use semantic click/set_value");
    *x = gx + cx * scale;
    *y = gy + cy * scale;
    return true;
}

jv *cua_inject(cua_helper *h, const jv *args, cua_error *e) {
    const char *op = jv_getstr(args, "op");
    const char *wid = cua_window_id(args, e);
    if (!wid) return NULL;
    char *window_ref = NULL;
    const jv *found = NULL;
    if (!cua_resolve_window(h, wid, &window_ref, &found, e)) return NULL;
    jv *entry = found ? jv_clone(found) : jv_clone(jv_get(h->accessible_compositor, wid));
    jv *extra = jv_obj();
    jv *result = NULL;
    char *element = NULL;
    bool pointer = !strcmp(op, "pointer_click") || !strcmp(op, "scroll");
    /* Element targets are validated against the observation before it is consumed. */
    if (pointer && !jv_is_null(jv_get(args, "element_id"))) {
        element = cua_target(h, args, window_ref, e);
        if (!element) goto done;
    }
    cua_observation_drop(h, wid);
    if (!input_device(h, e)) goto done;
    if (!strcmp(op, "pointer_move") && !mouse_device(h, e)) goto done;
    if (!focus_window(h, entry, window_ref, e)) goto done;
    if (!strcmp(op, "type_text")) {
        const char *text;
        if (!cua_text_arg(args, &text, e)) goto done;
        if (!(window_ref ? type_with_tool(text, e) : type_virtual(h, text, e))) goto done;
        jv_set(extra, "typing", jv_str(window_ref ? cua_typing_tool() : "uinput US layout"));
    } else if (!strcmp(op, "key")) {
        uint16_t mods[8], key;
        size_t nmods;
        long long hold;
        if (!cua_parse_keys(jv_get(args, "keys"), mods, &nmods, &key, e) ||
            !cua_bounded_int(args, "hold_ms", 0, 0, 10000, &hold, e))
            goto done;
        if (hold < 20) hold = 20;
        for (size_t i = 0; i < nmods; i++)
            if (!press(h, mods[i], true, e)) goto done;
        if (!press(h, key, true, e)) goto done;
        cua_sleep_ms(hold);
        bool ok = press(h, key, false, e);
        for (size_t i = nmods; i-- > 0;) ok = press(h, mods[i], false, e) && ok;
        if (!ok) goto done;
        jv_set(extra, "keys", jv_clone(jv_get(args, "keys")));
    } else if (pointer) {
        double x = 0, y = 0;
        bool place = element || !jv_is_null(jv_get(args, "x")) || !jv_is_null(jv_get(args, "y"));
        if (element ? !element_point(h, element, entry, &x, &y, e)
                    : place && !point_from_args(args, entry, "x", "y", &x, &y, e))
            goto done;
        if (place) {
            if (!screen_size(h, e) || !move_abs(h, x, y, e)) goto done;
            jv *pt = jv_obj();
            jv_set(pt, "x", jv_num(x));
            jv_set(pt, "y", jv_num(y));
            jv_set(extra, "point", pt);
            jv_set(extra, "coordinate_click", jv_bool(!element));
        }
        if (!strcmp(op, "pointer_click")) {
            long long count = 1;
            const jv *cv = jv_get(args, "count");
            if (cv && (!jv_as_int(cv, &count) || count < 1 || count > 2)) {
                cua_fail(e, "count must be 1 or 2");
                goto done;
            }
            if (!place) {
                cua_fail(e, "pointer ops need element_id + observation_id or x + y");
                goto done;
            }
            uint16_t button;
            if (!cua_button_code(jv_get(args, "button"), &button, e)) goto done;
            for (long long i = 0; i < count; i++) {
                if (!press(h, button, true, e) || !press(h, button, false, e)) goto done;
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
            /* Positive dy scrolls content down: a negative wheel value. */
            if ((ny && !emit(h->input_fd, EV_REL, REL_WHEEL, (int)-ny)) ||
                (nx && !emit(h->input_fd, EV_REL, REL_HWHEEL, (int)nx)) || !syn(h->input_fd)) {
                cua_fail(e, "uinput write failed: %s", strerror(errno));
                goto done;
            }
            jv *n = jv_obj();
            jv_set(n, "dx", jv_int(nx));
            jv_set(n, "dy", jv_int(ny));
            jv_set(extra, "units", jv_str("wheel notches of about 120 pixels"));
            jv_set(extra, "notches", n);
        }
    } else if (!strcmp(op, "drag")) {
        double fx, fy, tx, ty;
        uint16_t button;
        if (!point_from_args(args, entry, "from_x", "from_y", &fx, &fy, e) ||
            !point_from_args(args, entry, "to_x", "to_y", &tx, &ty, e) ||
            !cua_button_code(jv_get(args, "button"), &button, e) || !screen_size(h, e) || !move_abs(h, fx, fy, e) ||
            !press(h, button, true, e))
            goto done;
        for (int step = 1; step <= 12; step++) {
            double t = step / 12.0;
            if (!move_abs(h, fx + (tx - fx) * t, fy + (ty - fy) * t, e)) {
                press(h, button, false, e);
                goto done;
            }
        }
        if (!press(h, button, false, e)) goto done;
        jv *from = jv_obj(), *to = jv_obj();
        jv_set(from, "x", jv_num(fx));
        jv_set(from, "y", jv_num(fy));
        jv_set(to, "x", jv_num(tx));
        jv_set(to, "y", jv_num(ty));
        jv_set(extra, "from", from);
        jv_set(extra, "to", to);
    } else { /* pointer_move */
        double dx, dy;
        long long steps, duration;
        if (!cua_arg_or_zero(args, "dx", &dx) || !cua_arg_or_zero(args, "dy", &dy) || fabs(dx) > 10000 ||
            fabs(dy) > 10000) {
            cua_fail(e, "pointer_move dx/dy are limited to 10000 pixels");
            goto done;
        }
        if (!cua_bounded_int(args, "steps", 1, 1, 1000, &steps, e) ||
            !cua_bounded_int(args, "duration_ms", 0, 0, 10000, &duration, e))
            goto done;
        uint16_t held[9];
        size_t nheld = 0;
        if (!jv_is_null(jv_get(args, "hold_keys"))) {
            uint16_t key;
            if (!cua_parse_keys(jv_get(args, "hold_keys"), held, &nheld, &key, e)) goto done;
            held[nheld++] = key;
        }
        for (size_t i = 0; i < nheld; i++)
            if (!press(h, held[i], true, e)) goto done;
        double ax = 0, ay = 0;
        bool ok = true;
        for (long long s = 1; s <= steps && ok; s++) {
            int mx = (int)llround(dx * s / steps - ax), my = (int)llround(dy * s / steps - ay);
            ax += mx;
            ay += my;
            ok = (!mx || emit(h->mouse_fd, EV_REL, REL_X, mx)) && (!my || emit(h->mouse_fd, EV_REL, REL_Y, my)) &&
                 syn(h->mouse_fd);
            cua_sleep_ms(duration / steps);
        }
        for (size_t i = nheld; i-- > 0;) ok = press(h, held[i], false, e) && ok;
        if (!ok) {
            if (!e->msg) cua_fail(e, "uinput write failed: %s", strerror(errno));
            goto done;
        }
        jv *rel = jv_obj();
        jv_set(rel, "dx", jv_num(dx));
        jv_set(rel, "dy", jv_num(dy));
        jv_set(extra, "relative", rel);
        jv_set(extra, "steps", jv_int(steps));
        jv_set(extra, "hold_keys", jv_clone(jv_get(args, "hold_keys")));
    }
    jv_set(extra, "restored_focus", jv_bool(cua_restore_focus(h, args)));
    if (window_ref) {
        result = cua_settle_and_snapshot(h, window_ref, wid, op, extra, e);
        extra = NULL;
    } else {
        cua_sleep_ms(50);
        result = jv_obj();
        jv_set(result, "window_id", jv_str(wid));
        jv_set(result, "action", jv_str(op));
        jv_set(result, "dispatched", jv_bool(true));
        jv_set(result, "accessible", jv_bool(false));
        jv_set(result, "verification", jv_str("This window exposes no accessibility tree; take screenshot scope=window "
                                              "to verify the effect."));
        jv_merge(result, extra);
        extra = NULL;
    }
done:
    jv_free(extra);
    jv_free(entry);
    free(window_ref);
    free(element);
    return result;
}


/* ---- paste, key_down/key_up, type_characters, drag_handle ---------------- */

/* Focuses the target window (when one is given) and returns its cloned
 * compositor entry; *window_ref is set for accessible windows. */
static jv *focus_for_inject(cua_helper *h, const jv *args, char **window_ref, const char **wid, cua_error *e) {
    *wid = cua_window_id(args, e);
    if (!*wid) return NULL;
    const jv *found = NULL;
    *window_ref = NULL;
    if (!cua_resolve_window(h, *wid, window_ref, &found, e)) return NULL;
    jv *entry = found ? jv_clone(found) : jv_clone(jv_get(h->accessible_compositor, *wid));
    if (!input_device(h, e) || !focus_window(h, entry, *window_ref, e)) {
        jv_free(entry);
        free(*window_ref);
        *window_ref = NULL;
        return NULL;
    }
    return entry;
}

jv *cua_paste(cua_helper *h, const jv *args, cua_error *e) {
    const char *text;
    if (!cua_text_arg(args, &text, e)) return NULL;
    if (!have("wl-copy") || !have("wl-paste"))
        return cua_fail(e, "paste needs wl-copy and wl-paste on PATH"), NULL;
    char *window_ref = NULL;
    const char *wid = NULL;
    jv *entry = focus_for_inject(h, args, &window_ref, &wid, e);
    if (!entry) return NULL;
    cua_observation_drop(h, wid);
    clipboard saved = clipboard_save();
    jv *result = NULL;
    if (!clipboard_put("text/plain;charset=utf-8", text, strlen(text))) {
        cua_fail(e, "wl-copy did not accept the text");
    } else {
        cua_sleep_ms(30);
        bool ok = press(h, 29, true, e) && press(h, letter_code('v'), true, e) && press(h, letter_code('v'), false, e) &&
                  press(h, 29, false, e);
        if (!ok && !e->msg) cua_fail(e, "uinput write failed: %s", strerror(errno));
        if (ok) {
            jv *extra = jv_obj();
            jv_set(extra, "pasted", jv_int((long long)strlen(text)));
            jv_set(extra, "restored_focus", jv_bool(cua_restore_focus(h, args)));
            if (window_ref) {
                result = cua_settle_and_snapshot(h, window_ref, wid, "paste", extra, e);
                extra = NULL;
            } else {
                cua_sleep_ms(50);
                result = jv_obj();
                jv_set(result, "window_id", jv_str(wid));
                jv_set(result, "action", jv_str("paste"));
                jv_set(result, "dispatched", jv_bool(true));
                jv_set(result, "accessible", jv_bool(false));
                jv_merge(result, extra);
                extra = NULL;
            }
            jv_free(extra);
        }
    }
    clipboard_restore(&saved);
    jv_free(entry);
    free(window_ref);
    return result;
}

static void held_remove(cua_helper *h, const uint16_t *codes, size_t n) {
    for (size_t k = 0; k < n; k++) {
        for (size_t i = 0; i < h->nheld_codes; i++) {
            if (h->held_codes[i] == codes[k]) {
                h->held_codes[i] = h->held_codes[--h->nheld_codes];
                break;
            }
        }
    }
}

jv *cua_key_hold(cua_helper *h, const jv *args, cua_error *e) {
    const char *op = jv_getstr(args, "op");
    bool down = !strcmp(op, "key_down");
    uint16_t mods[8], key;
    size_t nmods;
    if (!cua_parse_keys(jv_get(args, "keys"), mods, &nmods, &key, e)) return NULL;
    char *window_ref = NULL;
    const char *wid = NULL;
    jv *entry = focus_for_inject(h, args, &window_ref, &wid, e);
    if (!entry) return NULL;
    cua_observation_drop(h, wid);
    bool ok = true;
    if (down) {
        for (size_t i = 0; i < nmods && ok; i++) ok = press(h, mods[i], true, e);
        if (ok) ok = press(h, key, true, e);
        if (ok) {
            for (size_t i = 0; i < nmods && h->nheld_codes < 32; i++) h->held_codes[h->nheld_codes++] = mods[i];
            if (h->nheld_codes < 32) h->held_codes[h->nheld_codes++] = key;
        }
    } else {
        ok = press(h, key, false, e);
        for (size_t i = nmods; i-- > 0;) ok = press(h, mods[i], false, e) && ok;
        held_remove(h, mods, nmods);
        held_remove(h, &key, 1);
    }
    if (!ok && !e->msg) cua_fail(e, "uinput write failed: %s", strerror(errno));
    jv *result = NULL;
    if (ok) {
        jv *extra = jv_obj();
        jv_set(extra, "keys", jv_clone(jv_get(args, "keys")));
        jv_set(extra, "held", jv_bool(down));
        jv_set(extra, "restored_focus", jv_bool(cua_restore_focus(h, args)));
        if (window_ref) {
            result = cua_settle_and_snapshot(h, window_ref, wid, op, extra, e);
            extra = NULL;
        } else {
            cua_sleep_ms(30);
            result = jv_obj();
            jv_set(result, "window_id", jv_str(wid));
            jv_set(result, "action", jv_str(op));
            jv_set(result, "dispatched", jv_bool(true));
            jv_set(result, "accessible", jv_bool(false));
            jv_merge(result, extra);
            extra = NULL;
        }
        jv_free(extra);
    }
    jv_free(entry);
    free(window_ref);
    return result;
}

/* Printable keys at the current focus, without activating any window. */
jv *cua_type_characters(cua_helper *h, const jv *args, cua_error *e) {
    (void)h;
    const char *text;
    if (!cua_text_arg(args, &text, e)) return NULL;
    if (!jv_is_null(jv_get(args, "window_id"))) {
        const char *wid = cua_window_id(args, e);
        if (!wid) return NULL;
    }
    size_t n = cua_utf8_chars(text, strlen(text));
    if (n && !type_with_tool(text, e)) return NULL;
    jv *r = jv_obj();
    jv_set(r, "typed", jv_int((long long)n));
    return r;
}

jv *cua_drag_handle(cua_helper *h, const jv *args, cua_error *e) {
    const char *action = jv_getstr(args, "action");
    if (!action) return cua_fail(e, "action is required (start, move_to or end)"), NULL;
    double x, y;
    if (!strcmp(action, "end")) {
        bool was = h->dragging;
        if (was) press(h, h->drag_button, false, e);
        h->dragging = false;
        jv *r = jv_obj();
        jv_set(r, "dragging", jv_bool(false));
        jv_set(r, "released", jv_bool(was));
        return r;
    }
    if (strcmp(action, "start") && strcmp(action, "move_to"))
        return cua_fail(e, "action must be start, move_to or end"), NULL;
    if (strcmp(action, "move_to") && !jv_as_num(jv_get(args, "x"), &x))
        return cua_fail(e, "x is required"), NULL;
    if (strcmp(action, "move_to") && !jv_as_num(jv_get(args, "y"), &y))
        return cua_fail(e, "y is required"), NULL;
    if (!strcmp(action, "move_to") && (!jv_as_num(jv_get(args, "x"), &x) || !jv_as_num(jv_get(args, "y"), &y)))
        return cua_fail(e, "x and y are required"), NULL;
    if (!input_device(h, e) || !screen_size(h, e) || !move_abs(h, x, y, e)) return NULL;
    if (!strcmp(action, "start")) {
        uint16_t button;
        if (!cua_button_code(jv_get(args, "button"), &button, e)) return NULL;
        if (h->dragging) press(h, h->drag_button, false, e);
        if (!press(h, button, true, e)) return cua_fail(e, "uinput write failed: %s", strerror(errno)), NULL;
        h->dragging = true;
        h->drag_x = x;
        h->drag_y = y;
        h->drag_button = button;
    } else if (!h->dragging) {
        return cua_fail(e, "drag_handle must be started before moving"), NULL;
    }
    h->drag_x = x;
    h->drag_y = y;
    jv *r = jv_obj();
    jv *pt = jv_obj();
    jv_set(pt, "x", jv_num(x));
    jv_set(pt, "y", jv_num(y));
    jv_set(r, "point", pt);
    jv_set(r, "dragging", jv_bool(true));
    if (jv_truthy(jv_get(args, "screenshot"))) {
        size_t len = 0;
        int w = 0, hgt = 0;
        double scale = 1;
        char *png = desktop_png(&len, &w, &hgt, &scale, e);
        if (!png) {
            jv_free(r);
            return NULL;
        }
        jv_set(r, "width", jv_int(w));
        jv_set(r, "height", jv_int(hgt));
        jv_set(r, "borg_attachments", cua_attachment(png, len));
        free(png);
    }
    return r;
}

/* ---- application discovery and launch ------------------------------------ */

typedef struct {
    char *id, *name, *exec;
} desktop_entry;

static void parse_desktop_entry(const char *path, const char *id, desktop_entry *out) {
    FILE *f = fopen(path, "r");
    if (!f) return;
    char line[2048];
    bool in_entry = false, application = false, hidden = false;
    char name[512] = "", exec[1536] = "";
    while (fgets(line, sizeof line, f)) {
        size_t n = strlen(line);
        while (n && (line[n - 1] == '\n' || line[n - 1] == '\r')) line[--n] = 0;
        if (line[0] == '[') {
            in_entry = !strcmp(line, "[Desktop Entry]");
            continue;
        }
        if (!in_entry) continue;
        if (!strncmp(line, "Name=", 5)) snprintf(name, sizeof name, "%.*s", (int)(sizeof name - 1), line + 5);
        else if (!strncmp(line, "Exec=", 5)) snprintf(exec, sizeof exec, "%.*s", (int)(sizeof exec - 1), line + 5);
        else if (!strncmp(line, "Type=", 5)) application = !strcmp(line + 5, "Application");
        else if (!strncmp(line, "NoDisplay=", 10)) hidden = !strcmp(line + 10, "true");
        else if (!strncmp(line, "Hidden=", 7)) hidden = !strcmp(line + 7, "true");
    }
    fclose(f);
    if (!application || hidden || !name[0] || !exec[0]) return;
    out->id = cua_strdup(id);
    out->name = cua_strdup(name);
    out->exec = cua_strdup(exec);
}

static void scan_app_dir(const char *dir, desktop_entry **list, size_t *n) {
    DIR *d = opendir(dir);
    if (!d) return;
    for (struct dirent *e; (e = readdir(d));) {
        size_t len = strlen(e->d_name);
        if (len < 8 || strcmp(e->d_name + len - 8, ".desktop")) continue;
        if (*n >= 4096) break;
        char path[1200];
        snprintf(path, sizeof path, "%.800s/%.390s", dir, e->d_name);
        desktop_entry ent = {0};
        parse_desktop_entry(path, e->d_name, &ent);
        if (!ent.id) continue;
        bool dup = false;
        for (size_t i = 0; i < *n && !dup; i++) dup = !strcmp((*list)[i].id, ent.id);
        if (dup) {
            free(ent.id);
            free(ent.name);
            free(ent.exec);
            continue;
        }
        *list = cua_realloc(*list, (*n + 1) * sizeof **list);
        (*list)[(*n)++] = ent;
    }
    closedir(d);
}

static desktop_entry *desktop_entries(size_t *count) {
    desktop_entry *list = NULL;
    *count = 0;
    const char *home = getenv("HOME");
    char data_home[1024] = "";
    const char *xdg = getenv("XDG_DATA_HOME");
    if (xdg && *xdg) snprintf(data_home, sizeof data_home, "%.900s", xdg);
    else if (home && *home) snprintf(data_home, sizeof data_home, "%.900s/.local/share", home);
    char dirs[6][1024];
    size_t nd = 0;
    if (data_home[0]) {
        snprintf(dirs[nd++], 1024, "%.900s/applications", data_home);
        snprintf(dirs[nd++], 1024, "%.900s/flatpak/exports/share/applications", data_home);
    }
    snprintf(dirs[nd++], 1024, "/usr/local/share/applications");
    snprintf(dirs[nd++], 1024, "/usr/share/applications");
    snprintf(dirs[nd++], 1024, "/var/lib/flatpak/exports/share/applications");
    for (size_t i = 0; i < nd; i++) scan_app_dir(dirs[i], &list, count);
    return list;
}

jv *cua_list_apps(const jv *args, cua_error *e) {
    (void)args;
    (void)e;
    size_t n = 0;
    desktop_entry *list = desktop_entries(&n);
    jv *arr = jv_arr();
    for (size_t i = 0; i < n; i++) {
        jv *o = jv_obj();
        jv_set(o, "id", jv_str(list[i].id));
        jv_set(o, "name", jv_str(list[i].name));
        jv_push(arr, o);
        free(list[i].id);
        free(list[i].name);
        free(list[i].exec);
    }
    free(list);
    jv *r = jv_obj();
    jv_set(r, "apps", arr);
    return r;
}

static const desktop_entry *find_app(desktop_entry *list, size_t n, const char *app) {
    char want[512];
    snprintf(want, sizeof want, "%.*s", (int)(sizeof want - 1), app);
    size_t wl = strlen(want);
    if (wl > 8 && !strcmp(want + wl - 8, ".desktop")) want[wl - 8] = 0;
    for (size_t i = 0; i < n; i++) {
        const char *id = list[i].id;
        size_t il = strlen(id);
        if (!strcasecmp(id, app) || (il > 8 && !strcasecmp(id, want))) return &list[i];
    }
    for (size_t i = 0; i < n; i++)
        if (!strcasecmp(list[i].name, app)) return &list[i];
    for (size_t i = 0; i < n; i++)
        if (strcasestr(list[i].name, app)) return &list[i];
    return NULL;
}

/* Splits a desktop Exec line into argv (quotes respected, field codes dropped). */
static size_t split_exec(const char *exec, char **argv, size_t max) {
    size_t n = 0;
    const char *p = exec;
    while (*p && n + 1 < max) {
        while (*p == ' ' || *p == '\t') p++;
        if (!*p) break;
        sbuf b = {0};
        while (*p && *p != ' ' && *p != '\t') {
            if (*p == '"' || *p == '\'') {
                char q = *p++;
                while (*p && *p != q) {
                    if (*p == '\\' && p[1]) p++;
                    sbuf_putc(&b, *p++);
                }
                if (*p == q) p++;
            } else if (*p == '\\' && p[1]) {
                sbuf_putc(&b, p[1]);
                p += 2;
            } else {
                sbuf_putc(&b, *p++);
            }
        }
        char *tok = sbuf_take(&b);
        if (tok[0] == '%' && tok[1] && !tok[2]) {
            free(tok);
            continue;
        }
        argv[n++] = tok;
    }
    argv[n] = NULL;
    return n;
}

jv *cua_launch_app(const jv *args, cua_error *e) {
    const char *app = jv_getstr(args, "app");
    if (!app || !*app) return cua_fail(e, "app is required"), NULL;
    char *argv_buf[64];
    size_t argc = 0;
    if (strchr(app, '/')) {
        argv_buf[argc++] = cua_strdup(app);
        argv_buf[argc] = NULL;
    } else {
        size_t n = 0;
        desktop_entry *list = desktop_entries(&n);
        const desktop_entry *ent = find_app(list, n, app);
        if (!ent) {
            for (size_t i = 0; i < n; i++) {
                free(list[i].id);
                free(list[i].name);
                free(list[i].exec);
            }
            free(list);
            return cua_fail(e, "no desktop application matches \"%s\"; use list_apps", app), NULL;
        }
        argc = split_exec(ent->exec, argv_buf, 64);
        if (!argc) {
            for (size_t i = 0; i < n; i++) {
                free(list[i].id);
                free(list[i].name);
                free(list[i].exec);
            }
            free(list);
            return cua_fail(e, "the application's Exec line is empty"), NULL;
        }
        /* keep argv alive after list is freed */
        for (size_t i = 0; i < n; i++) {
            free(list[i].id);
            free(list[i].name);
            free(list[i].exec);
        }
        free(list);
    }
    pid_t pid = fork();
    if (pid == 0) {
        int null = open("/dev/null", O_RDWR);
        if (null >= 0) {
            dup2(null, 0);
            dup2(null, 1);
            dup2(null, 2);
        }
        setsid();
        execvp(argv_buf[0], (char *const *)argv_buf);
        _exit(127);
    }
    for (size_t i = 0; i < argc; i++) free(argv_buf[i]);
    if (pid < 0) return cua_fail(e, "cannot fork: %s", strerror(errno)), NULL;
    jv *r = jv_obj();
    jv_set(r, "launched", jv_bool(true));
    jv_set(r, "pid", jv_int((long long)pid));
    jv_set(r, "app", jv_str(app));
    return r;
}
