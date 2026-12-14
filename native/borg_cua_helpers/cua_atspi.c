/* AT-SPI2 over the accessibility bus with plain blocking libdbus calls: no
 * GLib main loop, no client-side cache, 1.5 s per call. */
#include "cua_a11y.h"

#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

void cua_strv_push(cua_strv *v, const char *s) {
    if (v->n == v->cap) {
        v->cap = v->cap ? v->cap * 2 : 8;
        v->items = cua_realloc(v->items, v->cap * sizeof *v->items);
    }
    v->items[v->n++] = cua_strdup(s);
}

void cua_strv_free(cua_strv *v) {
    for (size_t i = 0; i < v->n; i++) free(v->items[i]);
    free(v->items);
    v->items = NULL;
    v->n = v->cap = 0;
}

static const char *const ROLE_NAMES[] = {
    "invalid", "accelerator label", "alert", "animation", "arrow", "calendar", "canvas", "check box",
    "check menu item", "color chooser", "column header", "combo box", "date editor", "desktop icon",
    "desktop frame", "dial", "dialog", "directory pane", "drawing area", "file chooser", "filler",
    "focus traversable", "font chooser", "frame", "glass pane", "html container", "icon", "image",
    "internal frame", "label", "layered pane", "list", "list item", "menu", "menu bar", "menu item",
    "option pane", "page tab", "page tab list", "panel", "password text", "popup menu", "progress bar",
    "button", "radio button", "radio menu item", "root pane", "row header", "scroll bar", "scroll pane",
    "separator", "slider", "spin button", "split pane", "status bar", "table", "table cell",
    "table column header", "table row header", "tearoff menu item", "terminal", "text", "toggle button",
    "tool bar", "tool tip", "tree", "tree table", "unknown", "viewport", "window", "extended", "header",
    "footer", "paragraph", "ruler", "application", "autocomplete", "editbar", "embedded", "entry", "chart",
    "caption", "document frame", "heading", "page", "section", "redundant object", "form", "link",
    "input method window", "table row", "tree item", "document spreadsheet", "document presentation",
    "document text", "document web", "document email", "comment", "list box", "grouping", "image map",
    "notification", "info bar", "level bar", "title bar", "block quote", "audio", "video", "definition",
    "article", "landmark", "log", "marquee", "math", "rating", "timer", "static", "math fraction",
    "math root", "subscript", "superscript", "description list", "description term", "description value",
    "footnote", "content deletion", "content insertion", "mark", "suggestion", "push button menu",
};

const char *cua_role_name(unsigned role) {
    return role < sizeof ROLE_NAMES / sizeof *ROLE_NAMES ? ROLE_NAMES[role] : "unknown";
}

#ifndef CUA_HAVE_DBUS

static bool stub_connect(void *ctx, cua_error *e) {
    (void)ctx;
    return cua_fail(e, "borg-cua-linux was built without dbus-1 (install libdbus-1-dev and rebuild)");
}
static void stub_destroy(void *ctx) { (void)ctx; }

cua_a11y_backend *cua_atspi_backend_new(void) {
    cua_a11y_backend *b = cua_calloc(1, sizeof *b);
    b->connect = stub_connect;
    b->destroy = stub_destroy;
    return b;
}

#else

#include <dbus/dbus.h>

#define CALL_TIMEOUT_MS 1500
#define REGISTRY "org.a11y.atspi.Registry"
#define ROOT_PATH "/org/a11y/atspi/accessible/root"
#define NULL_PATH "/org/a11y/atspi/null"
#define IFACE_ACCESSIBLE "org.a11y.atspi.Accessible"

typedef struct {
    DBusConnection *conn;
} atspi_ctx;

static bool dbus_failed(cua_error *e, DBusError *err, const char *what) {
    bool r = cua_fail(e, "%s: %s", what, err->message ? err->message : "D-Bus error");
    dbus_error_free(err);
    return r;
}

static DBusConnection *open_bus(const char *address, cua_error *e) {
    DBusError err;
    dbus_error_init(&err);
    DBusConnection *conn = dbus_connection_open_private(address, &err);
    if (!conn) {
        dbus_failed(e, &err, "cannot connect to D-Bus");
        return NULL;
    }
    dbus_connection_set_exit_on_disconnect(conn, FALSE);
    if (!dbus_bus_register(conn, &err)) {
        dbus_failed(e, &err, "cannot register on D-Bus");
        dbus_connection_close(conn);
        dbus_connection_unref(conn);
        return NULL;
    }
    return conn;
}

static char *session_address(void) {
    const char *addr = getenv("DBUS_SESSION_BUS_ADDRESS");
    if (addr && *addr) return cua_strdup(addr);
    const char *runtime = getenv("XDG_RUNTIME_DIR");
    if (runtime && *runtime) {
        char *path = cua_asprintf("%s/bus", runtime);
        if (cua_exists(path)) {
            char *a = cua_asprintf("unix:path=%s", path);
            free(path);
            return a;
        }
        free(path);
    }
    return NULL;
}

static bool atspi_connect(void *vctx, cua_error *e) {
    atspi_ctx *c = vctx;
    if (c->conn && dbus_connection_get_is_connected(c->conn)) return true;
    if (c->conn) {
        dbus_connection_close(c->conn);
        dbus_connection_unref(c->conn);
        c->conn = NULL;
    }
    char *address = NULL;
    const char *env = getenv("AT_SPI_BUS_ADDRESS");
    if (env && *env) {
        address = cua_strdup(env);
    } else {
        char *session = session_address();
        if (!session) return cua_fail(e, "no D-Bus session bus (DBUS_SESSION_BUS_ADDRESS is unset)");
        DBusConnection *bus = open_bus(session, e);
        free(session);
        if (!bus) return false;
        DBusMessage *msg = dbus_message_new_method_call("org.a11y.Bus", "/org/a11y/bus", "org.a11y.Bus", "GetAddress");
        DBusError err;
        dbus_error_init(&err);
        DBusMessage *reply = msg ? dbus_connection_send_with_reply_and_block(bus, msg, CALL_TIMEOUT_MS, &err) : NULL;
        if (msg) dbus_message_unref(msg);
        const char *got = NULL;
        if (reply && dbus_message_get_args(reply, &err, DBUS_TYPE_STRING, &got, DBUS_TYPE_INVALID) && got && *got)
            address = cua_strdup(got);
        if (reply) dbus_message_unref(reply);
        dbus_connection_close(bus);
        dbus_connection_unref(bus);
        if (!address) {
            if (dbus_error_is_set(&err))
                return dbus_failed(e, &err, "the accessibility bus is unavailable (is at-spi2-core running?)");
            return cua_fail(e, "the accessibility bus is unavailable (is at-spi2-core running?)");
        }
    }
    c->conn = open_bus(address, e);
    free(address);
    if (!c->conn) return cua_fail(e, "cannot connect to the accessibility bus: %s", e->msg ? e->msg : "");
    return true;
}

static void atspi_destroy(void *vctx) {
    atspi_ctx *c = vctx;
    if (c->conn) {
        dbus_connection_close(c->conn);
        dbus_connection_unref(c->conn);
    }
    free(c);
}

/* Split "<name>|<path>" into validated parts (libdbus aborts on invalid ones). */
static bool split_ref(const char *ref, char **name, char **path, cua_error *e) {
    const char *bar = strchr(ref, '|');
    if (!bar) return cua_fail(e, "invalid accessible reference");
    *name = cua_malloc((size_t)(bar - ref) + 1);
    memcpy(*name, ref, (size_t)(bar - ref));
    (*name)[bar - ref] = 0;
    *path = cua_strdup(bar + 1);
    if (!dbus_validate_bus_name(*name, NULL) || !dbus_validate_path(*path, NULL)) {
        free(*name);
        free(*path);
        return cua_fail(e, "invalid accessible reference");
    }
    return true;
}

/* Send a method call; args are (type, pointer) pairs ending in DBUS_TYPE_INVALID. */
static DBusMessage *call(atspi_ctx *c, const char *ref, const char *iface, const char *method, cua_error *e,
                         int first_type, ...) {
    if (!c->conn && !atspi_connect(c, e)) return NULL;
    char *name, *path;
    if (!split_ref(ref, &name, &path, e)) return NULL;
    DBusMessage *msg = dbus_message_new_method_call(name, path, iface, method);
    free(name);
    free(path);
    if (!msg) {
        cua_fail(e, "out of memory");
        return NULL;
    }
    va_list ap;
    va_start(ap, first_type);
    bool appended = dbus_message_append_args_valist(msg, first_type, ap);
    va_end(ap);
    if (!appended) {
        dbus_message_unref(msg);
        cua_fail(e, "cannot encode D-Bus arguments");
        return NULL;
    }
    DBusError err;
    dbus_error_init(&err);
    DBusMessage *reply = dbus_connection_send_with_reply_and_block(c->conn, msg, CALL_TIMEOUT_MS, &err);
    dbus_message_unref(msg);
    if (!reply) {
        char *what = cua_asprintf("AT-SPI %s.%s failed", strrchr(iface, '.') + 1, method);
        dbus_failed(e, &err, what);
        free(what);
        return NULL;
    }
    return reply;
}

/* Read a Properties.Get reply's variant into iter. */
static DBusMessage *get_property(atspi_ctx *c, const char *ref, const char *iface, const char *prop,
                                 DBusMessageIter *value, cua_error *e) {
    DBusMessage *reply = call(c, ref, "org.freedesktop.DBus.Properties", "Get", e, DBUS_TYPE_STRING, &iface,
                              DBUS_TYPE_STRING, &prop, DBUS_TYPE_INVALID);
    if (!reply) return NULL;
    DBusMessageIter it;
    if (!dbus_message_iter_init(reply, &it) || dbus_message_iter_get_arg_type(&it) != DBUS_TYPE_VARIANT) {
        dbus_message_unref(reply);
        cua_fail(e, "unexpected %s reply", prop);
        return NULL;
    }
    dbus_message_iter_recurse(&it, value);
    return reply;
}

static bool int_property(atspi_ctx *c, const char *ref, const char *iface, const char *prop, long *out,
                         cua_error *e) {
    DBusMessageIter v;
    DBusMessage *reply = get_property(c, ref, iface, prop, &v, e);
    if (!reply) return false;
    bool ok = dbus_message_iter_get_arg_type(&v) == DBUS_TYPE_INT32;
    if (ok) {
        dbus_int32_t n;
        dbus_message_iter_get_basic(&v, &n);
        *out = n;
    }
    dbus_message_unref(reply);
    return ok || cua_fail(e, "unexpected %s type", prop);
}

/* (so) object reference -> "name|path", or NULL for the null object. */
static char *read_objref(DBusMessageIter *it) {
    if (dbus_message_iter_get_arg_type(it) != DBUS_TYPE_STRUCT) return NULL;
    DBusMessageIter s;
    dbus_message_iter_recurse(it, &s);
    const char *name = NULL, *path = NULL;
    if (dbus_message_iter_get_arg_type(&s) != DBUS_TYPE_STRING) return NULL;
    dbus_message_iter_get_basic(&s, &name);
    if (!dbus_message_iter_next(&s) || dbus_message_iter_get_arg_type(&s) != DBUS_TYPE_OBJECT_PATH) return NULL;
    dbus_message_iter_get_basic(&s, &path);
    if (!name || !*name || !path || !strcmp(path, NULL_PATH)) return NULL;
    return cua_asprintf("%s|%s", name, path);
}

static bool atspi_children(void *vctx, const char *ref, size_t limit, cua_strv *out, cua_error *e) {
    atspi_ctx *c = vctx;
    long count = 0;
    if (!int_property(c, ref, IFACE_ACCESSIBLE, "ChildCount", &count, e)) return false;
    if (count < 0) count = 0;
    if ((size_t)count <= limit) {
        cua_error ignored = {0};
        DBusMessage *reply = call(c, ref, IFACE_ACCESSIBLE, "GetChildren", &ignored, DBUS_TYPE_INVALID);
        cua_error_clear(&ignored);
        DBusMessageIter it, arr;
        if (reply && dbus_message_iter_init(reply, &it) && dbus_message_iter_get_arg_type(&it) == DBUS_TYPE_ARRAY) {
            dbus_message_iter_recurse(&it, &arr);
            while (dbus_message_iter_get_arg_type(&arr) == DBUS_TYPE_STRUCT) {
                char *child = read_objref(&arr);
                if (child) {
                    cua_strv_push(out, child);
                    free(child);
                }
                dbus_message_iter_next(&arr);
            }
            dbus_message_unref(reply);
            return true;
        }
        if (reply) dbus_message_unref(reply);
    }
    size_t n = (size_t)count < limit ? (size_t)count : limit;
    for (size_t i = 0; i < n; i++) {
        dbus_int32_t index = (dbus_int32_t)i;
        DBusMessage *reply = call(c, ref, IFACE_ACCESSIBLE, "GetChildAtIndex", e, DBUS_TYPE_INT32, &index,
                                  DBUS_TYPE_INVALID);
        if (!reply) return false;
        DBusMessageIter it;
        char *child = dbus_message_iter_init(reply, &it) ? read_objref(&it) : NULL;
        dbus_message_unref(reply);
        if (!child) return cua_fail(e, "null child");
        cua_strv_push(out, child);
        free(child);
    }
    return true;
}

static bool atspi_applications(void *vctx, cua_strv *out, cua_error *e) {
    return atspi_children(vctx, REGISTRY "|" ROOT_PATH, 256, out, e);
}

static size_t atspi_child_count(void *vctx, const char *ref) {
    long count = 0;
    cua_error e = {0};
    bool ok = int_property(vctx, ref, IFACE_ACCESSIBLE, "ChildCount", &count, &e);
    cua_error_clear(&e);
    return ok && count > 0 ? (size_t)count : 0;
}

static bool atspi_parent(void *vctx, const char *ref, char **out, cua_error *e) {
    DBusMessageIter v;
    DBusMessage *reply = get_property(vctx, ref, IFACE_ACCESSIBLE, "Parent", &v, e);
    if (!reply) return false;
    *out = read_objref(&v);
    dbus_message_unref(reply);
    return true;
}

static bool atspi_pid(void *vctx, const char *app, long *pid) {
    atspi_ctx *c = vctx;
    cua_error e = {0};
    if (!c->conn && !atspi_connect(c, &e)) {
        cua_error_clear(&e);
        return false;
    }
    char *name, *path;
    if (!split_ref(app, &name, &path, &e)) {
        cua_error_clear(&e);
        return false;
    }
    free(path);
    DBusMessage *msg = dbus_message_new_method_call("org.freedesktop.DBus", "/org/freedesktop/DBus",
                                                    "org.freedesktop.DBus", "GetConnectionUnixProcessID");
    const char *cname = name;
    bool ok = false;
    if (msg && dbus_message_append_args(msg, DBUS_TYPE_STRING, &cname, DBUS_TYPE_INVALID)) {
        DBusError err;
        dbus_error_init(&err);
        DBusMessage *reply = dbus_connection_send_with_reply_and_block(c->conn, msg, CALL_TIMEOUT_MS, &err);
        dbus_uint32_t value = 0;
        if (reply && dbus_message_get_args(reply, &err, DBUS_TYPE_UINT32, &value, DBUS_TYPE_INVALID)) {
            *pid = (long)value;
            ok = true;
        }
        if (reply) dbus_message_unref(reply);
        dbus_error_free(&err);
    }
    if (msg) dbus_message_unref(msg);
    free(name);
    return ok;
}

static bool string_reply(DBusMessage *reply, char **out, cua_error *e, const char *what) {
    if (!reply) return false;
    DBusMessageIter it;
    const char *s = NULL;
    if (dbus_message_iter_init(reply, &it)) {
        if (dbus_message_iter_get_arg_type(&it) == DBUS_TYPE_VARIANT) {
            DBusMessageIter v;
            dbus_message_iter_recurse(&it, &v);
            if (dbus_message_iter_get_arg_type(&v) == DBUS_TYPE_STRING) dbus_message_iter_get_basic(&v, &s);
        } else if (dbus_message_iter_get_arg_type(&it) == DBUS_TYPE_STRING) {
            dbus_message_iter_get_basic(&it, &s);
        }
    }
    if (s) *out = cua_strdup(s);
    dbus_message_unref(reply);
    return s ? true : cua_fail(e, "unexpected %s reply", what);
}

static bool atspi_name(void *vctx, const char *ref, char **out, cua_error *e) {
    const char *iface = IFACE_ACCESSIBLE, *prop = "Name";
    DBusMessage *reply = call(vctx, ref, "org.freedesktop.DBus.Properties", "Get", e, DBUS_TYPE_STRING, &iface,
                              DBUS_TYPE_STRING, &prop, DBUS_TYPE_INVALID);
    return string_reply(reply, out, e, "Name");
}

static bool atspi_role(void *vctx, const char *ref, unsigned *role, cua_error *e) {
    DBusMessage *reply = call(vctx, ref, IFACE_ACCESSIBLE, "GetRole", e, DBUS_TYPE_INVALID);
    if (!reply) return false;
    dbus_uint32_t r = 0;
    DBusError err;
    dbus_error_init(&err);
    bool ok = dbus_message_get_args(reply, &err, DBUS_TYPE_UINT32, &r, DBUS_TYPE_INVALID);
    dbus_message_unref(reply);
    if (!ok) return dbus_failed(e, &err, "unexpected GetRole reply");
    *role = r;
    return true;
}

static bool atspi_state(void *vctx, const char *ref, uint64_t *bits, cua_error *e) {
    DBusMessage *reply = call(vctx, ref, IFACE_ACCESSIBLE, "GetState", e, DBUS_TYPE_INVALID);
    if (!reply) return false;
    DBusMessageIter it, arr;
    uint64_t value = 0;
    int word = 0;
    if (dbus_message_iter_init(reply, &it) && dbus_message_iter_get_arg_type(&it) == DBUS_TYPE_ARRAY) {
        dbus_message_iter_recurse(&it, &arr);
        while (word < 2 && dbus_message_iter_get_arg_type(&arr) == DBUS_TYPE_UINT32) {
            dbus_uint32_t w;
            dbus_message_iter_get_basic(&arr, &w);
            value |= (uint64_t)w << (32 * word++);
            dbus_message_iter_next(&arr);
        }
    }
    dbus_message_unref(reply);
    *bits = value;
    return true;
}

static unsigned atspi_interfaces(void *vctx, const char *ref) {
    cua_error e = {0};
    DBusMessage *reply = call(vctx, ref, IFACE_ACCESSIBLE, "GetInterfaces", &e, DBUS_TYPE_INVALID);
    cua_error_clear(&e);
    if (!reply) return 0;
    unsigned mask = 0;
    DBusMessageIter it, arr;
    if (dbus_message_iter_init(reply, &it) && dbus_message_iter_get_arg_type(&it) == DBUS_TYPE_ARRAY) {
        dbus_message_iter_recurse(&it, &arr);
        while (dbus_message_iter_get_arg_type(&arr) == DBUS_TYPE_STRING) {
            const char *s;
            dbus_message_iter_get_basic(&arr, &s);
            if (!strcmp(s, "org.a11y.atspi.Component")) mask |= CUA_IF_COMPONENT;
            else if (!strcmp(s, "org.a11y.atspi.Text")) mask |= CUA_IF_TEXT;
            else if (!strcmp(s, "org.a11y.atspi.Action")) mask |= CUA_IF_ACTION;
            dbus_message_iter_next(&arr);
        }
    }
    dbus_message_unref(reply);
    return mask;
}

static bool atspi_extents(void *vctx, const char *ref, int coord, int out[4], cua_error *e) {
    dbus_uint32_t type = (dbus_uint32_t)coord;
    DBusMessage *reply = call(vctx, ref, "org.a11y.atspi.Component", "GetExtents", e, DBUS_TYPE_UINT32, &type,
                              DBUS_TYPE_INVALID);
    if (!reply) return false;
    DBusMessageIter it, s;
    int got = 0;
    if (dbus_message_iter_init(reply, &it) && dbus_message_iter_get_arg_type(&it) == DBUS_TYPE_STRUCT) {
        dbus_message_iter_recurse(&it, &s);
        while (got < 4 && dbus_message_iter_get_arg_type(&s) == DBUS_TYPE_INT32) {
            dbus_int32_t v;
            dbus_message_iter_get_basic(&s, &v);
            out[got++] = v;
            dbus_message_iter_next(&s);
        }
    }
    dbus_message_unref(reply);
    return got == 4 || cua_fail(e, "unexpected GetExtents reply");
}

static bool atspi_text(void *vctx, const char *ref, char **out, cua_error *e) {
    long count = 0;
    if (!int_property(vctx, ref, "org.a11y.atspi.Text", "CharacterCount", &count, e)) return false;
    dbus_int32_t start = 0, end = (dbus_int32_t)(count < 0 ? 0 : count > 2048 ? 2048 : count);
    DBusMessage *reply = call(vctx, ref, "org.a11y.atspi.Text", "GetText", e, DBUS_TYPE_INT32, &start,
                              DBUS_TYPE_INT32, &end, DBUS_TYPE_INVALID);
    return string_reply(reply, out, e, "GetText");
}

static bool atspi_action_names(void *vctx, const char *ref, cua_strv *out, cua_error *e) {
    long count = 0;
    if (!int_property(vctx, ref, "org.a11y.atspi.Action", "NActions", &count, e)) return false;
    for (long i = 0; i < count && i < 64; i++) {
        dbus_int32_t index = (dbus_int32_t)i;
        /* GetName is the machine-readable name ("click"); GetActions is localised. */
        DBusMessage *reply = call(vctx, ref, "org.a11y.atspi.Action", "GetName", e, DBUS_TYPE_INT32, &index,
                                  DBUS_TYPE_INVALID);
        char *name = NULL;
        if (!string_reply(reply, &name, e, "GetName")) return false;
        cua_strv_push(out, name);
        free(name);
    }
    return true;
}

static bool bool_reply(DBusMessage *reply, bool *ok, cua_error *e, const char *what) {
    if (!reply) return false;
    dbus_bool_t b = FALSE;
    DBusError err;
    dbus_error_init(&err);
    bool parsed = dbus_message_get_args(reply, &err, DBUS_TYPE_BOOLEAN, &b, DBUS_TYPE_INVALID);
    dbus_message_unref(reply);
    if (!parsed) return dbus_failed(e, &err, what);
    *ok = b;
    return true;
}

static bool atspi_do_action(void *vctx, const char *ref, int index, bool *ok, cua_error *e) {
    dbus_int32_t i = index;
    return bool_reply(call(vctx, ref, "org.a11y.atspi.Action", "DoAction", e, DBUS_TYPE_INT32, &i, DBUS_TYPE_INVALID),
                      ok, e, "unexpected DoAction reply");
}

static bool atspi_set_text(void *vctx, const char *ref, const char *text, bool *ok, cua_error *e) {
    if (!dbus_validate_utf8(text, NULL)) return cua_fail(e, "text must be valid UTF-8 without NUL");
    return bool_reply(call(vctx, ref, "org.a11y.atspi.EditableText", "SetTextContents", e, DBUS_TYPE_STRING, &text,
                           DBUS_TYPE_INVALID),
                      ok, e, "unexpected SetTextContents reply");
}

static bool atspi_set_selection(void *vctx, const char *ref, int start, int end, bool *ok, cua_error *e) {
    dbus_int32_t sel = 0, s = start, t = end;
    DBusMessage *reply = call(vctx, ref, "org.a11y.atspi.Text", "SetSelection", e, DBUS_TYPE_INT32, &sel,
                              DBUS_TYPE_INT32, &s, DBUS_TYPE_INT32, &t, DBUS_TYPE_INVALID);
    return bool_reply(reply, ok, e, "unexpected SetSelection reply");
}

static bool atspi_set_caret(void *vctx, const char *ref, int offset, bool *ok, cua_error *e) {
    dbus_int32_t o = offset;
    DBusMessage *reply = call(vctx, ref, "org.a11y.atspi.Text", "SetCaretOffset", e, DBUS_TYPE_INT32, &o,
                              DBUS_TYPE_INVALID);
    return bool_reply(reply, ok, e, "unexpected SetCaretOffset reply");
}


cua_a11y_backend *cua_atspi_backend_new(void) {
    cua_a11y_backend *b = cua_calloc(1, sizeof *b);
    atspi_ctx *c = cua_calloc(1, sizeof *c);
    b->ctx = c;
    b->connect = atspi_connect;
    b->destroy = atspi_destroy;
    b->applications = atspi_applications;
    b->children = atspi_children;
    b->child_count = atspi_child_count;
    b->parent = atspi_parent;
    b->pid = atspi_pid;
    b->name = atspi_name;
    b->role = atspi_role;
    b->state = atspi_state;
    b->interfaces = atspi_interfaces;
    b->extents = atspi_extents;
    b->text = atspi_text;
    b->action_names = atspi_action_names;
    b->do_action = atspi_do_action;
    b->set_text = atspi_set_text;
    b->set_selection = atspi_set_selection;
    b->set_caret = atspi_set_caret;
    return b;
}

#endif
