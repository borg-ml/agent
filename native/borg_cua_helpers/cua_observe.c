/* AT-SPI windows, breadth-first trees, observations and diffs, and the
 * semantic element actions (click / set_value). */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <strings.h>

#include "cua_helper.h"

bool cua_a11y_ready(cua_helper *h, cua_error *e) { return h->a11y->connect(h->a11y->ctx, e); }

#define A (h->a11y)
#define CTX (h->a11y->ctx)

static bool has_state(uint64_t bits, int state) { return (bits >> state) & 1u; }

static bool alive(cua_helper *h, const char *ref) {
    uint64_t bits;
    cua_error e = {0};
    bool ok = A->state(CTX, ref, &bits, &e);
    cua_error_clear(&e);
    return ok && !has_state(bits, CUA_STATE_DEFUNCT);
}

static bool enabled(uint64_t bits) {
    /* GTK4 exposes SENSITIVE without ENABLED for usable widgets. */
    return has_state(bits, CUA_STATE_ENABLED) || has_state(bits, CUA_STATE_SENSITIVE);
}

static int extents_type(void) {
    const char *s = cua_session_type();
    return s && !strcmp(s, "wayland") ? CUA_COORD_WINDOW : CUA_COORD_SCREEN;
}

const char *cua_handle_ref(cua_helper *h, const char *id) {
    for (size_t i = 0; i < h->handles; i++)
        if (!strcmp(h->handle_ids[i], id)) return h->handle_refs[i];
    return NULL;
}

bool cua_node_identify(cua_helper *h, const char *ref, char **id, cua_error *e) {
    for (size_t i = 0; i < h->handles; i++) {
        if (!strcmp(h->handle_refs[i], ref)) {
            *id = cua_strdup(h->handle_ids[i]);
            return true;
        }
    }
    if (h->handles >= CUA_MAX_HANDLES) return cua_fail(e, "element handle limit reached; restart the desktop session");
    if (h->handles % 64 == 0) {
        h->handle_ids = cua_realloc(h->handle_ids, (h->handles + 64) * sizeof *h->handle_ids);
        h->handle_refs = cua_realloc(h->handle_refs, (h->handles + 64) * sizeof *h->handle_refs);
    }
    h->handle_ids[h->handles] = cua_asprintf("%s:%llu", h->epoch, (unsigned long long)++h->next_id);
    h->handle_refs[h->handles] = cua_strdup(ref);
    *id = cua_strdup(h->handle_ids[h->handles++]);
    return true;
}

static jv *describe(cua_helper *h, const char *ref, const char *parent, cua_error *e) {
    char *id = NULL, *name = NULL;
    uint64_t bits;
    unsigned role;
    if (!cua_node_identify(h, ref, &id, e)) return NULL;
    if (!A->state(CTX, ref, &bits, e) || !A->role(CTX, ref, &role, e) || !A->name(CTX, ref, &name, e)) {
        free(id);
        return NULL;
    }
    jv *node = jv_obj();
    jv_set(node, "id", jv_str(id));
    jv_set(node, "parent", jv_str(parent));
    jv_set(node, "role", jv_str(cua_role_name(role)));
    char *short_name = cua_utf8_prefix(name, 1024);
    jv_set(node, "name", jv_str(short_name));
    free(short_name);
    jv_set(node, "enabled", jv_bool(enabled(bits)));
    jv_set(node, "focused", jv_bool(has_state(bits, CUA_STATE_FOCUSED)));
    jv_set(node, "showing", jv_bool(has_state(bits, CUA_STATE_SHOWING)));
    unsigned interfaces = A->interfaces(CTX, ref);
    cua_error ignored = {0};
    int ext[4];
    if ((interfaces & CUA_IF_COMPONENT) && A->extents(CTX, ref, extents_type(), ext, &ignored) && ext[2] > 0 &&
        ext[3] > 0) {
        jv *b = jv_obj();
        jv_set(b, "x", jv_int(ext[0]));
        jv_set(b, "y", jv_int(ext[1]));
        jv_set(b, "width", jv_int(ext[2]));
        jv_set(b, "height", jv_int(ext[3]));
        jv_set(node, "bounds", b);
    }
    char *text = NULL;
    /* Never read the contents of a password field. */
    if (role != CUA_ROLE_PASSWORD_TEXT && (interfaces & CUA_IF_TEXT) && A->text(CTX, ref, &text, &ignored))
        jv_set(node, "text", jv_str(text));
    free(text);
    cua_strv actions = {0};
    if ((interfaces & CUA_IF_ACTION) && A->action_names(CTX, ref, &actions, &ignored)) {
        jv *arr = jv_arr();
        for (size_t i = 0; i < actions.n; i++) jv_push(arr, jv_str(actions.items[i]));
        jv_set(node, "actions", arr);
    }
    cua_strv_free(&actions);
    cua_error_clear(&ignored);
    free(id);
    free(name);
    return node;
}

typedef struct {
    char *ref, *parent;
    size_t depth;
} queued;

/* Breadth-first tree of up to `limit` nodes; *truncated if cut short. */
static jv *tree(cua_helper *h, const char *win, size_t limit, bool *truncated, cua_error *e) {
    jv *nodes = jv_arr();
    size_t cap = 64, head = 0, tail = 0;
    queued *q = cua_malloc(cap * sizeof *q);
    q[tail++] = (queued){cua_strdup(win), NULL, 0};
    bool cut = false, failed = false;
    while (nodes->n < limit && head < tail) {
        queued item = q[head++];
        if (alive(h, item.ref)) {
            jv *node = describe(h, item.ref, item.parent, e);
            if (!node) {
                failed = true;
                free(item.ref);
                free(item.parent);
                break;
            }
            const char *id = jv_getstr(node, "id");
            char *idcopy = cua_strdup(id);
            jv_push(nodes, node);
            size_t children = A->child_count(CTX, item.ref);
            size_t pending = tail - head;
            size_t budget = item.depth < 32 && limit > nodes->n + pending ? limit - (nodes->n + pending) : 0;
            if (children > budget) cut = true;
            if (budget > 0 && children > 0) {
                cua_strv kids = {0};
                cua_error ignored = {0};
                if (A->children(CTX, item.ref, budget, &kids, &ignored)) {
                    for (size_t i = 0; i < kids.n; i++) {
                        if (tail == cap) {
                            /* compact consumed slots before growing */
                            memmove(q, q + head, (tail - head) * sizeof *q);
                            tail -= head;
                            head = 0;
                            if (tail == cap) {
                                cap *= 2;
                                q = cua_realloc(q, cap * sizeof *q);
                            }
                        }
                        q[tail++] = (queued){cua_strdup(kids.items[i]), cua_strdup(idcopy), item.depth + 1};
                    }
                }
                cua_error_clear(&ignored);
                cua_strv_free(&kids);
            }
            free(idcopy);
        }
        free(item.ref);
        free(item.parent);
    }
    if (head < tail) cut = true;
    for (size_t i = head; i < tail; i++) {
        free(q[i].ref);
        free(q[i].parent);
    }
    free(q);
    if (failed) {
        jv_free(nodes);
        return NULL;
    }
    *truncated = cut;
    return nodes;
}

/* ---- windows -------------------------------------------------------------- */

static bool long_in(const long *items, size_t n, long v) {
    for (size_t i = 0; i < n; i++)
        if (items[i] == v) return true;
    return false;
}

jv *cua_windows(cua_helper *h, cua_error *e) {
    long *private_pids = NULL;
    size_t npriv = 0;
    if (cua_private_running(h)) {
        jv *pw = cua_private_windows(h, false, e);
        if (!pw) return NULL;
        private_pids = cua_calloc(pw->n + 1, sizeof *private_pids);
        for (size_t i = 0; i < pw->n; i++) {
            long long pid;
            if (jv_as_int(jv_get(pw->items[i], "pid"), &pid)) private_pids[npriv++] = (long)pid;
        }
        jv_free(pw);
    }
    jv *result = jv_arr();
    jv *accessible = jv_arr(); /* [{key,pid,title,active}] for correlation */
    cua_error ignored = {0};
    if (cua_a11y_ready(h, &ignored)) {
        cua_strv apps = {0};
        A->applications(CTX, &apps, &ignored);
        for (size_t a = 0; a < apps.n; a++) {
            long pid = 0;
            bool has_pid = A->pid(CTX, apps.items[a], &pid);
            if (has_pid && long_in(private_pids, npriv, pid)) continue; /* listed under display=private */
            char *app_name = NULL;
            if (!A->name(CTX, apps.items[a], &app_name, &ignored)) app_name = cua_strdup("");
            cua_strv wins = {0};
            A->children(CTX, apps.items[a], 256, &wins, &ignored);
            for (size_t w = 0; w < wins.n; w++) {
                if (!alive(h, wins.items[w])) continue;
                char *id = NULL, *title = NULL;
                if (!cua_node_identify(h, wins.items[w], &id, e)) {
                    free(app_name);
                    cua_strv_free(&wins);
                    cua_strv_free(&apps);
                    jv_free(result);
                    jv_free(accessible);
                    free(private_pids);
                    return NULL;
                }
                if (!A->name(CTX, wins.items[w], &title, &ignored)) title = cua_strdup("");
                uint64_t bits = 0;
                bool active = A->state(CTX, wins.items[w], &bits, &ignored) && has_state(bits, CUA_STATE_ACTIVE);
                jv *acc = jv_obj();
                jv_set(acc, "key", jv_str(id));
                jv_set(acc, "pid", has_pid ? jv_int(pid) : jv_null());
                jv_set(acc, "title", jv_str(title));
                jv_set(acc, "active", jv_bool(active));
                jv_push(accessible, acc);
                jv *entry = jv_obj();
                jv_set(entry, "id", jv_str(id));
                jv_set(entry, "title", jv_str(title));
                jv_set(entry, "application", jv_str(app_name));
                jv_set(entry, "active", jv_bool(active));
                jv_set(entry, "accessible", jv_bool(true));
                jv_push(result, entry);
                free(id);
                free(title);
            }
            free(app_name);
            cua_strv_free(&wins);
        }
        cua_strv_free(&apps);
    }
    cua_error_clear(&ignored);
    free(private_pids);
    jv_free(h->compositor);
    jv_free(h->accessible_compositor);
    h->accessible_compositor = jv_obj();
    free(h->compositor_error);
    h->compositor_error = NULL;
    cua_error cerr = {0};
    h->compositor = cua_compositor_list(NULL, &cerr);
    if (!h->compositor) {
        /* A broken compositor IPC must not hide accessible windows. */
        h->compositor_error = cua_utf8_prefix(cerr.msg ? cerr.msg : "compositor listing failed", 512);
        h->compositor = jv_arr();
    }
    cua_error_clear(&cerr);
    jv *matches = jv_obj();
    cua_correlate(accessible, h->compositor, matches);
    jv_free(accessible);
    for (size_t i = 0; i < result->n; i++) {
        const char *id = jv_getstr(result->items[i], "id");
        const jv *matched = jv_get(matches, id);
        if (matched) {
            jv_set(result->items[i], "compositor", cua_compositor_public(matched));
            jv_set(h->accessible_compositor, id, jv_clone(matched));
        }
    }
    for (size_t i = 0; i < h->compositor->n; i++) {
        const jv *item = h->compositor->items[i];
        const char *cid = jv_getstr(item, "id");
        bool used = false;
        for (size_t m = 0; m < matches->n; m++)
            if (!strcmp(jv_getstr(matches->items[m], "id"), cid)) used = true;
        if (used) continue;
        jv *entry = jv_obj();
        jv_set(entry, "id", jv_str(cid));
        jv_set(entry, "title", jv_clone(jv_get(item, "title")));
        jv_set(entry, "application", jv_clone(jv_get(item, "app_id")));
        jv_set(entry, "active", jv_clone(jv_get(item, "focused")));
        jv_set(entry, "accessible", jv_bool(false));
        jv_set(entry, "compositor", cua_compositor_public(item));
        jv_push(result, entry);
    }
    jv_free(matches);
    return result;
}

static const jv *compositor_entry(cua_helper *h, const char *wid) {
    for (size_t i = 0; i < h->compositor->n; i++)
        if (!strcmp(jv_getstr(h->compositor->items[i], "id"), wid)) return h->compositor->items[i];
    return NULL;
}

bool cua_resolve_window(cua_helper *h, const char *wid, char **ref, const jv **entry, cua_error *e) {
    *ref = NULL;
    *entry = NULL;
    if (cua_is_private_id(wid)) {
        jv *info = NULL;
        if (!cua_private_window(h, wid, &info, e)) return false;
        long long pid = 0;
        bool has_pid = jv_as_int(jv_get(info, "pid"), &pid);
        *ref = has_pid ? cua_private_accessible(h, (long)pid, jv_getstr(info, "title")) : NULL;
        jv_free(info);
        if (!*ref)
            return cua_fail(e, "this private-display window exposes no accessibility tree; use a private screenshot "
                               "with pointer/key input instead");
        return true;
    }
    jv *listed = cua_windows(h, e);
    if (!listed) return false;
    bool found = false;
    for (size_t i = 0; i < listed->n; i++)
        if (!strcmp(jv_getstr(listed->items[i], "id"), wid)) found = true;
    jv_free(listed);
    if (!found) return cua_fail(e, "stale or unknown window_id; list_windows again");
    *entry = compositor_entry(h, wid);
    if (*entry) return true;
    const char *r = cua_handle_ref(h, wid);
    if (!r) return cua_fail(e, "unknown window handle");
    *ref = cua_strdup(r);
    return true;
}

char *cua_private_accessible(cua_helper *h, long pid, const char *title) {
    cua_error e = {0};
    if (!cua_a11y_ready(h, &e)) {
        cua_error_clear(&e);
        return NULL;
    }
    cua_strv apps = {0}, candidates = {0}, titled = {0};
    A->applications(CTX, &apps, &e);
    for (size_t a = 0; a < apps.n; a++) {
        long app_pid;
        if (!A->pid(CTX, apps.items[a], &app_pid) || app_pid != pid) continue;
        cua_strv wins = {0};
        A->children(CTX, apps.items[a], 256, &wins, &e);
        for (size_t w = 0; w < wins.n; w++)
            if (alive(h, wins.items[w])) cua_strv_push(&candidates, wins.items[w]);
        cua_strv_free(&wins);
    }
    for (size_t i = 0; i < candidates.n; i++) {
        char *name = NULL;
        if (A->name(CTX, candidates.items[i], &name, &e) && title && !strcmp(name, title))
            cua_strv_push(&titled, candidates.items[i]);
        free(name);
    }
    cua_strv *chosen = titled.n ? &titled : &candidates;
    char *result = chosen->n == 1 ? cua_strdup(chosen->items[0]) : NULL;
    cua_strv_free(&apps);
    cua_strv_free(&candidates);
    cua_strv_free(&titled);
    cua_error_clear(&e);
    return result;
}

/* ---- observations --------------------------------------------------------- */

static cua_observation *find_observation(cua_helper *h, const char *wid) {
    for (size_t i = 0; i < h->nobservations; i++)
        if (!strcmp(h->observations[i].window_id, wid)) return &h->observations[i];
    return NULL;
}

void cua_observation_drop(cua_helper *h, const char *wid) {
    cua_observation *o = find_observation(h, wid);
    if (!o) return;
    free(o->window_id);
    free(o->id);
    jv_free(o->nodes);
    *o = h->observations[--h->nobservations];
}

static void store_observation(cua_helper *h, const char *wid, const char *id, jv *nodes) {
    cua_observation_drop(h, wid);
    h->observations = cua_realloc(h->observations, (h->nobservations + 1) * sizeof *h->observations);
    h->observations[h->nobservations++] = (cua_observation){cua_strdup(wid), cua_strdup(id), nodes};
}

static const jv *node_by_id(const jv *nodes, const char *id) {
    for (size_t i = 0; nodes && i < nodes->n; i++)
        if (!strcmp(jv_getstr(nodes->items[i], "id"), id)) return nodes->items[i];
    return NULL;
}

jv *cua_observe(cua_helper *h, const jv *args, cua_error *e) {
    const char *wid = cua_window_id(args, e);
    if (!wid) return NULL;
    char *ref = NULL;
    const jv *entry = NULL;
    if (!cua_resolve_window(h, wid, &ref, &entry, e)) return NULL;
    jv *entry_copy = entry ? jv_clone(entry) : NULL;
    long long limit;
    if (!jv_is_null(jv_get(args, "max_nodes")) &&
        (!jv_as_int(jv_get(args, "max_nodes"), &limit) || limit < 1 || limit > 1000)) {
        free(ref);
        jv_free(entry_copy);
        cua_fail(e, "max_nodes must be between 1 and 1000");
        return NULL;
    }
    if (jv_is_null(jv_get(args, "max_nodes"))) limit = 300;
    bool truncated = false;
    jv *nodes = ref ? tree(h, ref, (size_t)limit, &truncated, e) : jv_arr();
    free(ref);
    if (!nodes) {
        jv_free(entry_copy);
        return NULL;
    }
    char token[33];
    cua_random_hex(token, 32);
    const char *since = jv_getstr(args, "since");
    if (since && !*since) since = NULL;
    cua_observation *previous = find_observation(h, wid);
    if (since && (!previous || strcmp(previous->id, since))) {
        jv_free(nodes);
        jv_free(entry_copy);
        cua_fail(e, "unknown diff baseline; observe without since");
        return NULL;
    }
    const char *session = cua_session_type();
    const char *space = cua_is_private_id(wid)
                            ? "window-relative AT-SPI coordinates; add the window bounds origin for private display pixels"
                        : session && !strcmp(session, "wayland") ? "AT-SPI window-relative logical coordinates (Wayland)"
                                                                 : "AT-SPI screen logical coordinates";
    jv *result = jv_obj();
    jv_set(result, "window_id", jv_str(wid));
    jv_set(result, "observation_id", jv_str(token));
    jv_set(result, "truncated", jv_bool(truncated));
    jv_set(result, "coordinate_space", jv_str(space));
    if (since) {
        jv *changed = jv_arr(), *removed = jv_arr();
        for (size_t i = 0; i < nodes->n; i++) {
            const jv *old = node_by_id(previous->nodes, jv_getstr(nodes->items[i], "id"));
            if (!old || !jv_equal(old, nodes->items[i])) jv_push(changed, jv_clone(nodes->items[i]));
        }
        for (size_t i = 0; i < previous->nodes->n; i++) {
            const char *id = jv_getstr(previous->nodes->items[i], "id");
            if (!node_by_id(nodes, id)) jv_push(removed, jv_str(id));
        }
        jv_set(result, "changed", changed);
        jv_set(result, "removed", removed);
    } else {
        jv_set(result, "nodes", jv_clone(nodes));
    }
    if (entry_copy) {
        jv_set(result, "accessible", jv_bool(false));
        jv_set(result, "compositor", cua_compositor_public(entry_copy));
        jv_set(result, "note", jv_str("This window exposes no accessibility tree; use screenshot scope=window and "
                                      "coordinate input."));
        jv_free(entry_copy);
    }
    store_observation(h, wid, token, nodes);
    if (jv_truthy(jv_get(args, "screenshot"))) {
        jv *shot;
        if (cua_is_private_id(wid)) {
            const char *scope = jv_getstr(args, "screenshot_scope");
            jv *req = jv_obj();
            jv_set(req, "scope", jv_str(scope && *scope ? scope : "window"));
            jv_set(req, "window_id", jv_str(wid));
            shot = cua_private_screenshot(h, req, e);
            jv_free(req);
        } else {
            shot = cua_screenshot(h, jv_get(args, "screenshot_scope"), wid, e);
        }
        if (!shot) {
            jv_free(result);
            return NULL;
        }
        jv_merge(result, shot);
    }
    return result;
}

char *cua_target(cua_helper *h, const jv *args, const char *window_ref, cua_error *e) {
    const char *wid = cua_window_id(args, e);
    if (!wid) return NULL;
    if (!window_ref) {
        cua_fail(e, "this window exposes no accessibility tree, so it has no elements; use coordinate input (x, y "
                    "with coordinate_space=window) from a window screenshot");
        return NULL;
    }
    cua_observation *observed = find_observation(h, wid);
    const char *obs_id = jv_getstr(args, "observation_id");
    if (!observed || !obs_id || strcmp(obs_id, observed->id)) {
        cua_fail(e, "stale observation_id; observe the window again before acting");
        return NULL;
    }
    const char *key = jv_getstr(args, "element_id");
    if (!key) {
        cua_fail(e, "element_id is required");
        return NULL;
    }
    const jv *node = node_by_id(observed->nodes, key);
    const char *ref = node ? cua_handle_ref(h, key) : NULL;
    if (!ref) {
        cua_fail(e, "element_id was not present in this observation");
        return NULL;
    }
    char *obj = cua_strdup(ref);
    char *cursor = cua_strdup(obj);
    bool found = false;
    for (int i = 0; i < 64; i++) {
        if (!strcmp(cursor, window_ref)) {
            found = true;
            break;
        }
        char *parent = NULL;
        if (!A->parent(CTX, cursor, &parent, e)) break;
        free(cursor);
        cursor = parent;
        if (!cursor) {
            cua_fail(e, "element no longer belongs to this window; observe again");
            break;
        }
    }
    free(cursor);
    if (!found) {
        if (!e->msg) cua_fail(e, "element ancestry is too deep");
        free(obj);
        return NULL;
    }
    jv *node_copy = jv_clone(node);
    const char *parent = jv_getstr(node_copy, "parent");
    bool same = false;
    if (alive(h, obj)) {
        cua_error ignored = {0};
        jv *now = describe(h, obj, parent, &ignored);
        same = now && jv_equal(now, node_copy);
        jv_free(now);
        cua_error_clear(&ignored);
    }
    jv_free(node_copy);
    if (!same) {
        free(obj);
        cua_fail(e, "element changed since observation; observe again");
        return NULL;
    }
    uint64_t bits = 0;
    if (!A->state(CTX, obj, &bits, e) || !enabled(bits)) {
        if (!e->msg) cua_fail(e, "element is disabled");
        free(obj);
        return NULL;
    }
    return obj;
}

jv *cua_settle_and_snapshot(cua_helper *h, const char *window_ref, const char *wid, const char *op, jv *extra,
                            cua_error *e) {
    jv *settled;
    const char *verification;
    if (!window_ref) {
        cua_sleep_ms(50);
        settled = jv_null();
        verification = "No accessibility tree: take screenshot scope=window to verify the effect.";
    } else {
        /* Bounded settling: two matching trees; not a claim that application work finished. */
        int64_t deadline = cua_now_ms() + 1500;
        jv *previous = NULL;
        bool done = false;
        while (cua_now_ms() < deadline) {
            bool truncated;
            jv *current = tree(h, window_ref, 300, &truncated, e);
            if (!current) {
                jv_free(previous);
                jv_free(extra);
                return NULL;
            }
            if (previous && jv_equal(previous, current)) {
                jv_free(current);
                done = true;
                break;
            }
            jv_free(previous);
            previous = current;
            cua_sleep_ms(100);
        }
        jv_free(previous);
        settled = jv_bool(done);
        verification = "Inspect the returned tree for the requested application effect.";
    }
    jv *req = jv_obj();
    jv_set(req, "window_id", jv_str(wid));
    jv *result = cua_observe(h, req, e);
    jv_free(req);
    if (!result) {
        jv_free(settled);
        jv_free(extra);
        return NULL;
    }
    jv_set(result, "action", jv_str(op));
    jv_set(result, "dispatched", jv_bool(true));
    jv_set(result, "tree_settled", settled);
    jv_set(result, "verification", jv_str(verification));
    jv_merge(result, extra);
    return result;
}

jv *cua_mutate(cua_helper *h, const jv *args, cua_error *e) {
    const char *wid = cua_window_id(args, e);
    if (!wid) return NULL;
    const char *op = jv_getstr(args, "op");
    char *window_ref = NULL;
    const jv *entry = NULL;
    if (!cua_resolve_window(h, wid, &window_ref, &entry, e)) return NULL;
    char *obj = cua_target(h, args, window_ref, e);
    if (!obj) {
        free(window_ref);
        return NULL;
    }
    /* Consume the observation BEFORE issuing an effect, including failed effects. */
    cua_observation_drop(h, wid);
    bool ok = false;
    if (!strcmp(op, "click")) {
        cua_strv names = {0};
        cua_error ignored = {0};
        A->action_names(CTX, obj, &names, &ignored);
        cua_error_clear(&ignored);
        int index = -1;
        for (size_t i = 0; i < names.n && index < 0; i++)
            if (!strcasecmp(names.items[i], "click") || !strcasecmp(names.items[i], "press") ||
                !strcasecmp(names.items[i], "activate"))
                index = (int)i;
        cua_strv_free(&names);
        if (index < 0) cua_fail(e, "element has no semantic click action; no coordinate fallback performed");
        else if (A->do_action(CTX, obj, index, &ok, e) && !ok) cua_fail(e, "AT-SPI action was rejected");
    } else {
        const char *text;
        unsigned role;
        if (!cua_text_arg(args, &text, e)) {
        } else if (!A->role(CTX, obj, &role, e)) {
        } else if (role == CUA_ROLE_PASSWORD_TEXT) {
            cua_fail(e, "password entry requires a human");
        } else if (A->set_text(CTX, obj, text, &ok, e) && !ok) {
            cua_fail(e, "AT-SPI rejected text replacement");
        }
    }
    free(obj);
    if (!ok) {
        free(window_ref);
        return NULL;
    }
    bool restored = cua_restore_focus(h, args);
    jv *extra = jv_obj();
    jv_set(extra, "restored_focus", jv_bool(restored));
    jv *result = cua_settle_and_snapshot(h, window_ref, wid, op, extra, e);
    free(window_ref);
    return result;
}


/* ---- secondary actions and text selection --------------------------------- */

jv *cua_secondary_action(cua_helper *h, const jv *args, cua_error *e) {
    const char *wid = cua_window_id(args, e);
    if (!wid) return NULL;
    char *window_ref = NULL;
    const jv *entry = NULL;
    if (!cua_resolve_window(h, wid, &window_ref, &entry, e)) return NULL;
    char *obj = cua_target(h, args, window_ref, e);
    if (!obj) {
        free(window_ref);
        return NULL;
    }
    const char *action = jv_getstr(args, "action");
    if (!action || !*action) {
        free(obj);
        free(window_ref);
        cua_fail(e, "action is required");
        return NULL;
    }
    cua_strv names = {0};
    if (!A->action_names(CTX, obj, &names, e)) {
        cua_strv_free(&names);
        free(obj);
        free(window_ref);
        return NULL;
    }
    int index = -1;
    for (size_t i = 0; i < names.n && index < 0; i++)
        if (!strcasecmp(names.items[i], action)) index = (int)i;
    if (index < 0) {
        sbuf b = {0};
        for (size_t i = 0; i < names.n; i++) {
            if (i) sbuf_puts(&b, ", ");
            sbuf_puts(&b, names.items[i]);
        }
        cua_fail(e, "element has no secondary action \"%s\" (available: %s)", action, b.len ? b.data : "none");
        sbuf_free(&b);
        cua_strv_free(&names);
        free(obj);
        free(window_ref);
        return NULL;
    }
    cua_strv_free(&names);
    /* Consume the observation BEFORE issuing an effect. */
    cua_observation_drop(h, wid);
    bool ok = false;
    if (!A->do_action(CTX, obj, index, &ok, e)) {
        free(obj);
        free(window_ref);
        return NULL;
    }
    free(obj);
    if (!ok) {
        cua_fail(e, "AT-SPI action was rejected");
        free(window_ref);
        return NULL;
    }
    bool restored = cua_restore_focus(h, args);
    jv *extra = jv_obj();
    jv_set(extra, "restored_focus", jv_bool(restored));
    jv_set(extra, "secondary_action", jv_str(action));
    jv *result = cua_settle_and_snapshot(h, window_ref, wid, "perform_secondary_action", extra, e);
    free(window_ref);
    return result;
}

/* Character (code point) offset of a byte offset inside valid UTF-8. */
static int cp_offset(const char *s, size_t byte_off) {
    size_t n = 0;
    for (size_t i = 0; i < byte_off;) {
        size_t l = cua_utf8_seq_len((const unsigned char *)s + i, byte_off - i);
        i += l ? l : 1;
        n++;
    }
    return (int)n;
}

/* First occurrence of `needle` in `hay` whose immediate context matches prefix/suffix. */
static const char *find_with_context(const char *hay, const char *needle, const char *prefix, const char *suffix) {
    size_t plen = prefix ? strlen(prefix) : 0, slen = suffix ? strlen(suffix) : 0, hlen = strlen(hay);
    for (const char *p = strstr(hay, needle); p; p = strstr(p + 1, needle)) {
        size_t off = (size_t)(p - hay), nlen = strlen(needle);
        if (plen && (off < plen || strncmp(p - plen, prefix, plen))) continue;
        if (slen && (off + nlen + slen > hlen || strncmp(p + nlen, suffix, slen))) continue;
        return p;
    }
    return NULL;
}

jv *cua_select_text(cua_helper *h, const jv *args, cua_error *e) {
    const char *wid = cua_window_id(args, e);
    if (!wid) return NULL;
    char *window_ref = NULL;
    const jv *entry = NULL;
    if (!cua_resolve_window(h, wid, &window_ref, &entry, e)) return NULL;
    char *obj = cua_target(h, args, window_ref, e);
    if (!obj) {
        free(window_ref);
        return NULL;
    }
    unsigned sel_role = 0;
    if (A->role(CTX, obj, &sel_role, e) && sel_role == CUA_ROLE_PASSWORD_TEXT) {
        free(obj);
        free(window_ref);
        cua_fail(e, "password entry requires a human");
        return NULL;
    }
    const jv *tv = jv_get(args, "text");
    if (!tv || tv->kind != JV_STR || !*tv->str) {
        free(obj);
        free(window_ref);
        cua_fail(e, "text is required");
        return NULL;
    }
    const char *selection = jv_getstr(args, "selection_type");
    if (!selection || !*selection) selection = "text";
    if (strcmp(selection, "text") && strcmp(selection, "cursor_before") && strcmp(selection, "cursor_after")) {
        free(obj);
        free(window_ref);
        cua_fail(e, "selection_type must be text, cursor_before or cursor_after");
        return NULL;
    }
    char *content = NULL;
    if (!A->text(CTX, obj, &content, e)) {
        if (!e->msg) cua_fail(e, "element has no text");
        free(obj);
        free(window_ref);
        return NULL;
    }
    const char *found = find_with_context(content, tv->str, jv_getstr(args, "prefix"), jv_getstr(args, "suffix"));
    if (!found) {
        free(content);
        free(obj);
        free(window_ref);
        cua_fail(e, "text was not found in the element");
        return NULL;
    }
    int start = cp_offset(content, (size_t)(found - content));
    int end = start + (int)cua_utf8_chars(tv->str, strlen(tv->str));
    free(content);
    cua_observation_drop(h, wid);
    bool ok = false;
    if (!strcmp(selection, "text")) {
        if (!A->set_selection) cua_fail(e, "this accessibility backend cannot select text");
        else if (A->set_selection(CTX, obj, start, end, &ok, e) && !ok) cua_fail(e, "AT-SPI rejected the selection");
    } else {
        int offset = !strcmp(selection, "cursor_before") ? start : end;
        if (!A->set_caret) cua_fail(e, "this accessibility backend cannot move the caret");
        else if (A->set_caret(CTX, obj, offset, &ok, e) && !ok) cua_fail(e, "AT-SPI rejected the caret move");
    }
    free(obj);
    if (!ok || e->msg) {
        free(window_ref);
        return NULL;
    }
    bool restored = cua_restore_focus(h, args);
    jv *extra = jv_obj();
    jv_set(extra, "restored_focus", jv_bool(restored));
    jv_set(extra, "selection", jv_str(selection));
    jv *r = cua_settle_and_snapshot(h, window_ref, wid, "select_text", extra, e);
    free(window_ref);
    return r;
}
