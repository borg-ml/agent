#define _GNU_SOURCE
#include "borg_display_ffi.h"

#include <errno.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/types.h>
#include <unistd.h>

#include <wayland-server.h>
#include "xdg-shell-server-protocol.h"
#include "linux-dmabuf-v1-server-protocol.h"
#include "viewporter-server-protocol.h"
#include "relative-pointer-unstable-v1-server-protocol.h"
#include "pointer-constraints-unstable-v1-server-protocol.h"
#include "text-input-unstable-v3-server-protocol.h"
#include "xdg-output-unstable-v1-server-protocol.h"

typedef struct bd_wl_ctx bd_wl_ctx;

typedef struct bd_res_entry {
    uint64_t            id;
    uint64_t            client_id;
    int32_t             kind;
    struct wl_resource *res;
    struct wl_listener  destroy_listener;
    bd_wl_ctx          *wl;

    /* Only used for BD_RES_SURFACE: pending buffer snapshot on commit. */
    struct wl_resource *pending_buf;
    struct wl_listener  pending_buf_destroy;
    int                 has_pending_attach;
    int                 pending_buf_listened;
} bd_res_entry;

typedef struct bd_client_entry {
    uint64_t           id;
    struct wl_client  *client;
    struct wl_listener destroy_listener;
    bd_wl_ctx         *wl;
} bd_client_entry;

typedef struct bd_global_rec {
    struct wl_global *global;
    const char       *name;
    uint32_t          version;
} bd_global_rec;

struct bd_wl_ctx {
    struct wl_display *display;
    struct wl_listener client_created_listener;

    uint64_t next_id;
    uint64_t next_client_id;

    bd_res_entry **res_list;
    size_t         res_count;
    size_t         res_cap;

    bd_client_entry **clients;
    size_t            client_count;
    size_t            client_cap;

    bd_wl_event *ev_queue;
    size_t       ev_head;
    size_t       ev_tail;
    size_t       ev_cap;

    bd_global_rec globals[20];
    size_t        global_count;
};

static void set_err(char *buf, size_t cap, const char *msg) {
    if (!buf || cap == 0) return;
    snprintf(buf, cap, "%s", msg ? msg : "unknown Wayland error");
}

static void push_event(bd_wl_ctx *wl, const bd_wl_event *ev) {
    if (wl->ev_tail == wl->ev_cap) {
        if (wl->ev_head > 0) {
            size_t live = wl->ev_tail - wl->ev_head;
            if (live > 0) {
                memmove(wl->ev_queue, wl->ev_queue + wl->ev_head, live * sizeof(bd_wl_event));
            }
            wl->ev_head = 0;
            wl->ev_tail = live;
        }
        if (wl->ev_tail == wl->ev_cap) {
            size_t ncap = wl->ev_cap ? wl->ev_cap * 2 : 128;
            bd_wl_event *nq = realloc(wl->ev_queue, ncap * sizeof(bd_wl_event));
            if (!nq) return;
            wl->ev_queue = nq;
            wl->ev_cap = ncap;
        }
    }
    wl->ev_queue[wl->ev_tail++] = *ev;
}

static char *dup_str_bytes(const char *s, uint64_t *out_len) {
    if (!s) {
        if (out_len) *out_len = 0;
        return NULL;
    }
    size_t n = strlen(s);
    char *copy = malloc(n + 1);
    if (!copy) {
        if (out_len) *out_len = 0;
        return NULL;
    }
    memcpy(copy, s, n + 1);
    if (out_len) *out_len = (uint64_t)n;
    return copy;
}

static uint64_t client_id_of(bd_wl_ctx *wl, struct wl_client *client) {
    if (!client) return 0;
    for (size_t i = 0; i < wl->client_count; i++) {
        if (wl->clients[i]->client == client) return wl->clients[i]->id;
    }
    return 0;
}

static bd_res_entry *find_by_res(bd_wl_ctx *wl, struct wl_resource *res) {
    if (!res) return NULL;
    for (size_t i = 0; i < wl->res_count; i++) {
        if (wl->res_list[i]->res == res) return wl->res_list[i];
    }
    return NULL;
}

static bd_res_entry *find_by_id(bd_wl_ctx *wl, uint64_t id) {
    if (!id) return NULL;
    for (size_t i = 0; i < wl->res_count; i++) {
        if (wl->res_list[i]->id == id) return wl->res_list[i];
    }
    return NULL;
}

static struct wl_resource *res_of(bd_wl_ctx *wl, uint64_t id) {
    bd_res_entry *e = find_by_id(wl, id);
    return e ? e->res : NULL;
}

static uint64_t id_of(bd_wl_ctx *wl, struct wl_resource *res) {
    bd_res_entry *e = find_by_res(wl, res);
    return e ? e->id : 0;
}

static void on_pending_buf_destroy(struct wl_listener *listener, void *data) {
    (void)data;
    bd_res_entry *surf = wl_container_of(listener, surf, pending_buf_destroy);
    wl_list_remove(&surf->pending_buf_destroy.link);
    surf->pending_buf_listened = 0;
    surf->pending_buf = NULL;
}

static void clear_pending_buf(bd_res_entry *surf) {
    if (surf->pending_buf_listened) {
        wl_list_remove(&surf->pending_buf_destroy.link);
        surf->pending_buf_listened = 0;
    }
    surf->pending_buf = NULL;
    surf->has_pending_attach = 0;
}

static void on_res_destroy(struct wl_listener *listener, void *data) {
    (void)data;
    bd_res_entry *e = wl_container_of(listener, e, destroy_listener);
    bd_wl_ctx *wl = e->wl;
    wl_list_remove(&e->destroy_listener.link);
    clear_pending_buf(e);

    for (size_t i = 0; i < wl->res_count; i++) {
        if (wl->res_list[i] == e) {
            wl->res_list[i] = wl->res_list[wl->res_count - 1];
            wl->res_count--;
            break;
        }
    }

    bd_wl_event ev;
    memset(&ev, 0, sizeof(ev));
    ev.kind = BD_EV_RESOURCE_DESTROYED;
    ev.res = e->id;
    ev.res_kind = e->kind;
    ev.client = e->client_id;
    push_event(wl, &ev);

    if (e->kind == BD_RES_DMABUF_BUFFER || e->kind == BD_RES_SHM_BUFFER) {
        bd_wl_event bev;
        memset(&bev, 0, sizeof(bev));
        bev.kind = BD_EV_BUFFER_DESTROYED;
        bev.res = e->id;
        bev.client = e->client_id;
        push_event(wl, &bev);
    }
    free(e);
}

static bd_res_entry *track_res(bd_wl_ctx *wl, struct wl_resource *res, int32_t kind) {
    if (!res) return NULL;
    bd_res_entry *existing = find_by_res(wl, res);
    if (existing) return existing;

    bd_res_entry *e = calloc(1, sizeof(bd_res_entry));
    if (!e) return NULL;
    e->id = ++wl->next_id;
    e->client_id = client_id_of(wl, wl_resource_get_client(res));
    e->kind = kind;
    e->res = res;
    e->wl = wl;
    e->destroy_listener.notify = on_res_destroy;
    wl_resource_add_destroy_listener(res, &e->destroy_listener);

    if (wl->res_count == wl->res_cap) {
        size_t ncap = wl->res_cap ? wl->res_cap * 2 : 64;
        bd_res_entry **nl = realloc(wl->res_list, ncap * sizeof(bd_res_entry *));
        if (!nl) {
            wl_list_remove(&e->destroy_listener.link);
            free(e);
            return NULL;
        }
        wl->res_list = nl;
        wl->res_cap = ncap;
    }
    wl->res_list[wl->res_count++] = e;
    return e;
}

static void on_client_destroy(struct wl_listener *listener, void *data) {
    (void)data;
    bd_client_entry *ce = wl_container_of(listener, ce, destroy_listener);
    bd_wl_ctx *wl = ce->wl;
    wl_list_remove(&ce->destroy_listener.link);
    for (size_t i = 0; i < wl->client_count; i++) {
        if (wl->clients[i] == ce) {
            wl->clients[i] = wl->clients[wl->client_count - 1];
            wl->client_count--;
            break;
        }
    }
    bd_wl_event ev;
    memset(&ev, 0, sizeof(ev));
    ev.kind = BD_EV_CLIENT_DISCONNECTED;
    ev.client = ce->id;
    push_event(wl, &ev);
    free(ce);
}

static void on_client_created(struct wl_listener *listener, void *data) {
    bd_wl_ctx *wl = wl_container_of(listener, wl, client_created_listener);
    struct wl_client *client = (struct wl_client *)data;
    bd_client_entry *ce = calloc(1, sizeof(bd_client_entry));
    if (!ce) return;
    ce->id = ++wl->next_client_id;
    ce->client = client;
    ce->wl = wl;
    ce->destroy_listener.notify = on_client_destroy;
    wl_client_add_destroy_listener(client, &ce->destroy_listener);

    if (wl->client_count == wl->client_cap) {
        size_t ncap = wl->client_cap ? wl->client_cap * 2 : 16;
        bd_client_entry **nl = realloc(wl->clients, ncap * sizeof(bd_client_entry *));
        if (!nl) {
            wl_list_remove(&ce->destroy_listener.link);
            free(ce);
            return;
        }
        wl->clients = nl;
        wl->client_cap = ncap;
    }
    wl->clients[wl->client_count++] = ce;
}

static void noop_destroy(struct wl_client *client, struct wl_resource *resource) {
    (void)client;
    wl_resource_destroy(resource);
}

/* ---- wl_region ---- */
static void region_add(struct wl_client *c, struct wl_resource *res,
                       int32_t x, int32_t y, int32_t w, int32_t h) {
    (void)c;
    bd_wl_ctx *wl = wl_resource_get_user_data(res);
    bd_wl_event ev = {0};
    ev.kind = BD_EV_REGION_ADD;
    ev.res = id_of(wl, res);
    ev.i0 = x; ev.i1 = y; ev.i2 = w; ev.i3 = h;
    push_event(wl, &ev);
}

static void region_subtract(struct wl_client *c, struct wl_resource *res,
                            int32_t x, int32_t y, int32_t w, int32_t h) {
    (void)c;
    bd_wl_ctx *wl = wl_resource_get_user_data(res);
    bd_wl_event ev = {0};
    ev.kind = BD_EV_REGION_SUBTRACT;
    ev.res = id_of(wl, res);
    ev.i0 = x; ev.i1 = y; ev.i2 = w; ev.i3 = h;
    push_event(wl, &ev);
}

static const struct wl_region_interface region_impl = {
    .destroy = noop_destroy,
    .add = region_add,
    .subtract = region_subtract,
};

/* ---- wl_surface ---- */
static void surface_attach(struct wl_client *c, struct wl_resource *res,
                           struct wl_resource *buffer, int32_t x, int32_t y) {
    (void)c;
    bd_wl_ctx *wl = wl_resource_get_user_data(res);
    bd_res_entry *se = find_by_res(wl, res);
    uint64_t buf_id = 0;
    int32_t is_shm = 0;
    if (se) {
        clear_pending_buf(se);
        se->has_pending_attach = 1;
        se->pending_buf = buffer;
        if (buffer) {
            if (wl_shm_buffer_get(buffer) != NULL) {
                is_shm = 1;
                bd_res_entry *be = track_res(wl, buffer, BD_RES_SHM_BUFFER);
                if (be) buf_id = be->id;
            } else {
                buf_id = id_of(wl, buffer);
            }
            se->pending_buf_destroy.notify = on_pending_buf_destroy;
            wl_resource_add_destroy_listener(buffer, &se->pending_buf_destroy);
            se->pending_buf_listened = 1;
        }
    }
    bd_wl_event ev = {0};
    ev.kind = BD_EV_SURFACE_ATTACH;
    ev.res = se ? se->id : 0;
    ev.arg_res = buf_id;
    ev.i0 = x;
    ev.i1 = y;
    ev.i2 = is_shm;
    push_event(wl, &ev);
}

static void surface_damage(struct wl_client *c, struct wl_resource *res,
                           int32_t x, int32_t y, int32_t w, int32_t h) {
    (void)c;
    bd_wl_ctx *wl = wl_resource_get_user_data(res);
    bd_wl_event ev = {0};
    ev.kind = BD_EV_SURFACE_DAMAGE;
    ev.res = id_of(wl, res);
    ev.i0 = x; ev.i1 = y; ev.i2 = w; ev.i3 = h;
    push_event(wl, &ev);
}

static void surface_frame(struct wl_client *c, struct wl_resource *res, uint32_t cb_id) {
    bd_wl_ctx *wl = wl_resource_get_user_data(res);
    struct wl_resource *cb = wl_resource_create(c, &wl_callback_interface, 1, cb_id);
    if (!cb) { wl_client_post_no_memory(c); return; }
    bd_res_entry *cbe = track_res(wl, cb, BD_RES_CALLBACK);
    bd_wl_event ev = {0};
    ev.kind = BD_EV_SURFACE_FRAME;
    ev.res = id_of(wl, res);
    ev.arg_res = cbe ? cbe->id : 0;
    push_event(wl, &ev);
}

static void surface_set_opaque_region(struct wl_client *c, struct wl_resource *res,
                                      struct wl_resource *region) {
    (void)c;
    bd_wl_ctx *wl = wl_resource_get_user_data(res);
    bd_wl_event ev = {0};
    ev.kind = BD_EV_SURFACE_SET_OPAQUE_REGION;
    ev.res = id_of(wl, res);
    ev.arg_res = id_of(wl, region);
    push_event(wl, &ev);
}

static void surface_set_input_region(struct wl_client *c, struct wl_resource *res,
                                     struct wl_resource *region) {
    (void)c;
    bd_wl_ctx *wl = wl_resource_get_user_data(res);
    bd_wl_event ev = {0};
    ev.kind = BD_EV_SURFACE_SET_INPUT_REGION;
    ev.res = id_of(wl, res);
    ev.arg_res = id_of(wl, region);
    push_event(wl, &ev);
}

static void surface_commit(struct wl_client *c, struct wl_resource *res) {
    (void)c;
    bd_wl_ctx *wl = wl_resource_get_user_data(res);
    bd_res_entry *se = find_by_res(wl, res);
    bd_wl_event ev = {0};
    ev.kind = BD_EV_SURFACE_COMMIT;
    ev.res = se ? se->id : 0;
    if (se && se->has_pending_attach) {
        ev.i0 = 1;
        if (se->pending_buf) {
            ev.arg_res = id_of(wl, se->pending_buf);
            struct wl_shm_buffer *shm = wl_shm_buffer_get(se->pending_buf);
            if (shm) {
                int32_t w = wl_shm_buffer_get_width(shm);
                int32_t h = wl_shm_buffer_get_height(shm);
                int32_t stride = wl_shm_buffer_get_stride(shm);
                uint32_t fmt = wl_shm_buffer_get_format(shm);
                if (w > 0 && h > 0 && stride >= w * 4) {
                    size_t sz = (size_t)stride * (size_t)h;
                    uint8_t *copy = malloc(sz);
                    if (copy) {
                        wl_shm_buffer_begin_access(shm);
                        memcpy(copy, wl_shm_buffer_get_data(shm), sz);
                        wl_shm_buffer_end_access(shm);
                        ev.i1 = w;
                        ev.i2 = h;
                        ev.i3 = stride;
                        ev.u0 = fmt;
                        ev.ptr = copy;
                        ev.ptr_len = (uint64_t)sz;
                    }
                }
            }
        }
        clear_pending_buf(se);
    }
    push_event(wl, &ev);
}

static void surface_set_buffer_transform(struct wl_client *c, struct wl_resource *res, int32_t tr) {
    (void)c;
    bd_wl_ctx *wl = wl_resource_get_user_data(res);
    bd_wl_event ev = {0};
    ev.kind = BD_EV_SURFACE_SET_BUFFER_TRANSFORM;
    ev.res = id_of(wl, res);
    ev.i0 = tr;
    push_event(wl, &ev);
}

static void surface_set_buffer_scale(struct wl_client *c, struct wl_resource *res, int32_t scale) {
    (void)c;
    bd_wl_ctx *wl = wl_resource_get_user_data(res);
    bd_wl_event ev = {0};
    ev.kind = BD_EV_SURFACE_SET_BUFFER_SCALE;
    ev.res = id_of(wl, res);
    ev.i0 = scale;
    push_event(wl, &ev);
}

static void surface_offset(struct wl_client *c, struct wl_resource *res, int32_t x, int32_t y) {
    (void)c;
    bd_wl_ctx *wl = wl_resource_get_user_data(res);
    bd_wl_event ev = {0};
    ev.kind = BD_EV_SURFACE_OFFSET;
    ev.res = id_of(wl, res);
    ev.i0 = x; ev.i1 = y;
    push_event(wl, &ev);
}

static const struct wl_surface_interface surface_impl = {
    .destroy = noop_destroy,
    .attach = surface_attach,
    .damage = surface_damage,
    .frame = surface_frame,
    .set_opaque_region = surface_set_opaque_region,
    .set_input_region = surface_set_input_region,
    .commit = surface_commit,
    .set_buffer_transform = surface_set_buffer_transform,
    .set_buffer_scale = surface_set_buffer_scale,
    .damage_buffer = surface_damage,
    .offset = surface_offset,
};

/* ---- wl_compositor ---- */
static void compositor_create_surface(struct wl_client *c, struct wl_resource *res, uint32_t id) {
    bd_wl_ctx *wl = wl_resource_get_user_data(res);
    struct wl_resource *s = wl_resource_create(c, &wl_surface_interface, wl_resource_get_version(res), id);
    if (!s) { wl_client_post_no_memory(c); return; }
    wl_resource_set_implementation(s, &surface_impl, wl, NULL);
    bd_res_entry *se = track_res(wl, s, BD_RES_SURFACE);
    bd_wl_event ev = {0};
    ev.kind = BD_EV_SURFACE_CREATE;
    ev.res = se ? se->id : 0;
    ev.client = se ? se->client_id : 0;
    push_event(wl, &ev);
}

static void compositor_create_region(struct wl_client *c, struct wl_resource *res, uint32_t id) {
    bd_wl_ctx *wl = wl_resource_get_user_data(res);
    struct wl_resource *r = wl_resource_create(c, &wl_region_interface, wl_resource_get_version(res), id);
    if (!r) { wl_client_post_no_memory(c); return; }
    wl_resource_set_implementation(r, &region_impl, wl, NULL);
    bd_res_entry *re = track_res(wl, r, BD_RES_REGION);
    bd_wl_event ev = {0};
    ev.kind = BD_EV_REGION_CREATE;
    ev.res = re ? re->id : 0;
    ev.client = re ? re->client_id : 0;
    push_event(wl, &ev);
}

static const struct wl_compositor_interface compositor_impl = {
    .create_surface = compositor_create_surface,
    .create_region = compositor_create_region,
};

static void bind_compositor(struct wl_client *c, void *data, uint32_t version, uint32_t id) {
    bd_wl_ctx *wl = data;
    struct wl_resource *r = wl_resource_create(c, &wl_compositor_interface, version, id);
    if (!r) { wl_client_post_no_memory(c); return; }
    wl_resource_set_implementation(r, &compositor_impl, wl, NULL);
}

/* ---- wl_subcompositor / wl_subsurface ---- */
static void subsurface_set_position(struct wl_client *c, struct wl_resource *res, int32_t x, int32_t y) {
    (void)c;
    bd_wl_ctx *wl = wl_resource_get_user_data(res);
    bd_wl_event ev = {0};
    ev.kind = BD_EV_SUBSURFACE_SET_POSITION;
    ev.res = id_of(wl, res);
    ev.i0 = x; ev.i1 = y;
    push_event(wl, &ev);
}

static void subsurface_place_above(struct wl_client *c, struct wl_resource *res, struct wl_resource *sib) {
    (void)c;
    bd_wl_ctx *wl = wl_resource_get_user_data(res);
    bd_wl_event ev = {0};
    ev.kind = BD_EV_SUBSURFACE_PLACE_ABOVE;
    ev.res = id_of(wl, res);
    ev.arg_res = id_of(wl, sib);
    push_event(wl, &ev);
}

static void subsurface_place_below(struct wl_client *c, struct wl_resource *res, struct wl_resource *sib) {
    (void)c;
    bd_wl_ctx *wl = wl_resource_get_user_data(res);
    bd_wl_event ev = {0};
    ev.kind = BD_EV_SUBSURFACE_PLACE_BELOW;
    ev.res = id_of(wl, res);
    ev.arg_res = id_of(wl, sib);
    push_event(wl, &ev);
}

static void subsurface_set_sync(struct wl_client *c, struct wl_resource *res) {
    (void)c;
    bd_wl_ctx *wl = wl_resource_get_user_data(res);
    bd_wl_event ev = {0};
    ev.kind = BD_EV_SUBSURFACE_SET_SYNC;
    ev.res = id_of(wl, res);
    ev.i0 = 1;
    push_event(wl, &ev);
}

static void subsurface_set_desync(struct wl_client *c, struct wl_resource *res) {
    (void)c;
    bd_wl_ctx *wl = wl_resource_get_user_data(res);
    bd_wl_event ev = {0};
    ev.kind = BD_EV_SUBSURFACE_SET_SYNC;
    ev.res = id_of(wl, res);
    ev.i0 = 0;
    push_event(wl, &ev);
}

static const struct wl_subsurface_interface subsurface_impl = {
    .destroy = noop_destroy,
    .set_position = subsurface_set_position,
    .place_above = subsurface_place_above,
    .place_below = subsurface_place_below,
    .set_sync = subsurface_set_sync,
    .set_desync = subsurface_set_desync,
};

static void subcompositor_get_subsurface(struct wl_client *c, struct wl_resource *res,
                                         uint32_t id, struct wl_resource *surface,
                                         struct wl_resource *parent) {
    bd_wl_ctx *wl = wl_resource_get_user_data(res);
    struct wl_resource *sub = wl_resource_create(c, &wl_subsurface_interface, 1, id);
    if (!sub) { wl_client_post_no_memory(c); return; }
    wl_resource_set_implementation(sub, &subsurface_impl, wl, NULL);
    bd_res_entry *e = track_res(wl, sub, BD_RES_SUBSURFACE);
    bd_wl_event ev = {0};
    ev.kind = BD_EV_SUBSURFACE_CREATE;
    ev.res = e ? e->id : 0;
    ev.arg_res = id_of(wl, surface);
    ev.arg_res2 = id_of(wl, parent);
    ev.client = e ? e->client_id : 0;
    push_event(wl, &ev);
}

static const struct wl_subcompositor_interface subcompositor_impl = {
    .destroy = noop_destroy,
    .get_subsurface = subcompositor_get_subsurface,
};

static void bind_subcompositor(struct wl_client *c, void *data, uint32_t version, uint32_t id) {
    bd_wl_ctx *wl = data;
    struct wl_resource *r = wl_resource_create(c, &wl_subcompositor_interface, version, id);
    if (!r) { wl_client_post_no_memory(c); return; }
    wl_resource_set_implementation(r, &subcompositor_impl, wl, NULL);
}

/* ---- wl_output & zxdg_output_manager_v1 ---- */
static const struct wl_output_interface output_impl = {
    .release = noop_destroy,
};

static void bind_output(struct wl_client *c, void *data, uint32_t version, uint32_t id) {
    bd_wl_ctx *wl = data;
    struct wl_resource *r = wl_resource_create(c, &wl_output_interface, version, id);
    if (!r) { wl_client_post_no_memory(c); return; }
    wl_resource_set_implementation(r, &output_impl, wl, NULL);
    bd_res_entry *e = track_res(wl, r, BD_RES_OUTPUT);
    bd_wl_event ev = {0};
    ev.kind = BD_EV_OUTPUT_BIND;
    ev.res = e ? e->id : 0;
    ev.client = e ? e->client_id : 0;
    ev.u0 = version;
    push_event(wl, &ev);
}

static const struct zxdg_output_v1_interface xdg_output_impl = {
    .destroy = noop_destroy,
};

static void xdg_output_mgr_get(struct wl_client *c, struct wl_resource *res,
                               uint32_t id, struct wl_resource *output) {
    bd_wl_ctx *wl = wl_resource_get_user_data(res);
    uint32_t ver = wl_resource_get_version(res);
    struct wl_resource *xo = wl_resource_create(c, &zxdg_output_v1_interface, ver, id);
    if (!xo) { wl_client_post_no_memory(c); return; }
    wl_resource_set_implementation(xo, &xdg_output_impl, wl, NULL);
    bd_res_entry *e = track_res(wl, xo, BD_RES_XDG_OUTPUT);
    bd_wl_event ev = {0};
    ev.kind = BD_EV_XDG_OUTPUT_CREATE;
    ev.res = e ? e->id : 0;
    ev.arg_res = id_of(wl, output);
    ev.client = e ? e->client_id : 0;
    ev.u0 = ver;
    push_event(wl, &ev);
}

static const struct zxdg_output_manager_v1_interface xdg_output_mgr_impl = {
    .destroy = noop_destroy,
    .get_xdg_output = xdg_output_mgr_get,
};

static void bind_xdg_output_mgr(struct wl_client *c, void *data, uint32_t version, uint32_t id) {
    bd_wl_ctx *wl = data;
    struct wl_resource *r = wl_resource_create(c, &zxdg_output_manager_v1_interface, version, id);
    if (!r) { wl_client_post_no_memory(c); return; }
    wl_resource_set_implementation(r, &xdg_output_mgr_impl, wl, NULL);
}

/* ---- wl_seat / wl_pointer / wl_keyboard / wl_touch ---- */
static void pointer_set_cursor(struct wl_client *c, struct wl_resource *res,
                               uint32_t serial, struct wl_resource *surface,
                               int32_t hx, int32_t hy) {
    (void)c;
    bd_wl_ctx *wl = wl_resource_get_user_data(res);
    bd_wl_event ev = {0};
    ev.kind = BD_EV_POINTER_SET_CURSOR;
    ev.res = id_of(wl, res);
    ev.arg_res = id_of(wl, surface);
    ev.u0 = serial;
    ev.i0 = hx;
    ev.i1 = hy;
    push_event(wl, &ev);
}

static const struct wl_pointer_interface pointer_impl = {
    .set_cursor = pointer_set_cursor,
    .release = noop_destroy,
};

static const struct wl_keyboard_interface keyboard_impl = {
    .release = noop_destroy,
};

static const struct wl_touch_interface touch_impl = {
    .release = noop_destroy,
};

static void seat_get_pointer(struct wl_client *c, struct wl_resource *res, uint32_t id) {
    bd_wl_ctx *wl = wl_resource_get_user_data(res);
    uint32_t ver = wl_resource_get_version(res);
    struct wl_resource *p = wl_resource_create(c, &wl_pointer_interface, ver, id);
    if (!p) { wl_client_post_no_memory(c); return; }
    wl_resource_set_implementation(p, &pointer_impl, wl, NULL);
    bd_res_entry *e = track_res(wl, p, BD_RES_POINTER);
    bd_wl_event ev = {0};
    ev.kind = BD_EV_SEAT_GET_POINTER;
    ev.res = e ? e->id : 0;
    ev.client = e ? e->client_id : 0;
    ev.u0 = ver;
    push_event(wl, &ev);
}

static void seat_get_keyboard(struct wl_client *c, struct wl_resource *res, uint32_t id) {
    bd_wl_ctx *wl = wl_resource_get_user_data(res);
    uint32_t ver = wl_resource_get_version(res);
    struct wl_resource *k = wl_resource_create(c, &wl_keyboard_interface, ver, id);
    if (!k) { wl_client_post_no_memory(c); return; }
    wl_resource_set_implementation(k, &keyboard_impl, wl, NULL);
    bd_res_entry *e = track_res(wl, k, BD_RES_KEYBOARD);
    bd_wl_event ev = {0};
    ev.kind = BD_EV_SEAT_GET_KEYBOARD;
    ev.res = e ? e->id : 0;
    ev.client = e ? e->client_id : 0;
    ev.u0 = ver;
    push_event(wl, &ev);
}

static void seat_get_touch(struct wl_client *c, struct wl_resource *res, uint32_t id) {
    bd_wl_ctx *wl = wl_resource_get_user_data(res);
    struct wl_resource *t = wl_resource_create(c, &wl_touch_interface, wl_resource_get_version(res), id);
    if (!t) { wl_client_post_no_memory(c); return; }
    wl_resource_set_implementation(t, &touch_impl, wl, NULL);
}

static const struct wl_seat_interface seat_impl = {
    .get_pointer = seat_get_pointer,
    .get_keyboard = seat_get_keyboard,
    .get_touch = seat_get_touch,
    .release = noop_destroy,
};

static void bind_seat(struct wl_client *c, void *data, uint32_t version, uint32_t id) {
    bd_wl_ctx *wl = data;
    struct wl_resource *r = wl_resource_create(c, &wl_seat_interface, version, id);
    if (!r) { wl_client_post_no_memory(c); return; }
    wl_resource_set_implementation(r, &seat_impl, wl, NULL);
    bd_res_entry *e = track_res(wl, r, BD_RES_SEAT);
    bd_wl_event ev = {0};
    ev.kind = BD_EV_SEAT_BIND;
    ev.res = e ? e->id : 0;
    ev.client = e ? e->client_id : 0;
    ev.u0 = version;
    push_event(wl, &ev);
}

/* ---- wl_data_device_manager / data_source / data_device / data_offer ---- */
static void data_source_offer(struct wl_client *c, struct wl_resource *res, const char *mime) {
    (void)c;
    bd_wl_ctx *wl = wl_resource_get_user_data(res);
    bd_wl_event ev = {0};
    ev.kind = BD_EV_DATA_SOURCE_OFFER;
    ev.res = id_of(wl, res);
    ev.ptr = dup_str_bytes(mime, &ev.ptr_len);
    push_event(wl, &ev);
}

static void data_source_set_actions(struct wl_client *c, struct wl_resource *res, uint32_t actions) {
    (void)c; (void)res; (void)actions;
}

static const struct wl_data_source_interface data_source_impl = {
    .offer = data_source_offer,
    .destroy = noop_destroy,
    .set_actions = data_source_set_actions,
};

static void data_offer_accept(struct wl_client *c, struct wl_resource *res, uint32_t serial, const char *mime) {
    (void)c; (void)res; (void)serial; (void)mime;
}

static void data_offer_receive(struct wl_client *c, struct wl_resource *res, const char *mime, int32_t fd) {
    (void)c;
    bd_wl_ctx *wl = wl_resource_get_user_data(res);
    bd_wl_event ev = {0};
    ev.kind = BD_EV_DATA_OFFER_RECEIVE;
    ev.res = id_of(wl, res);
    ev.i0 = fd;
    ev.ptr = dup_str_bytes(mime, &ev.ptr_len);
    push_event(wl, &ev);
}

static void data_offer_finish(struct wl_client *c, struct wl_resource *res) {
    (void)c; (void)res;
}

static void data_offer_set_actions(struct wl_client *c, struct wl_resource *res, uint32_t dnd, uint32_t pref) {
    (void)c; (void)res; (void)dnd; (void)pref;
}

static const struct wl_data_offer_interface data_offer_impl = {
    .accept = data_offer_accept,
    .receive = data_offer_receive,
    .destroy = noop_destroy,
    .finish = data_offer_finish,
    .set_actions = data_offer_set_actions,
};

static void data_device_start_drag(struct wl_client *c, struct wl_resource *res,
                                   struct wl_resource *src, struct wl_resource *origin,
                                   struct wl_resource *icon, uint32_t serial) {
    (void)c; (void)res; (void)src; (void)origin; (void)icon; (void)serial;
}

static void data_device_set_selection(struct wl_client *c, struct wl_resource *res,
                                      struct wl_resource *source, uint32_t serial) {
    bd_wl_ctx *wl = wl_resource_get_user_data(res);
    bd_wl_event ev = {0};
    ev.kind = BD_EV_DATA_DEVICE_SET_SELECTION;
    ev.res = id_of(wl, res);
    ev.arg_res = id_of(wl, source);
    ev.u0 = serial;
    ev.client = client_id_of(wl, c);
    push_event(wl, &ev);
}

static const struct wl_data_device_interface data_device_impl = {
    .start_drag = data_device_start_drag,
    .set_selection = data_device_set_selection,
    .release = noop_destroy,
};

static void ddm_create_data_source(struct wl_client *c, struct wl_resource *res, uint32_t id) {
    bd_wl_ctx *wl = wl_resource_get_user_data(res);
    struct wl_resource *s = wl_resource_create(c, &wl_data_source_interface, wl_resource_get_version(res), id);
    if (!s) { wl_client_post_no_memory(c); return; }
    wl_resource_set_implementation(s, &data_source_impl, wl, NULL);
    bd_res_entry *e = track_res(wl, s, BD_RES_DATA_SOURCE);
    bd_wl_event ev = {0};
    ev.kind = BD_EV_DATA_SOURCE_CREATE;
    ev.res = e ? e->id : 0;
    ev.client = e ? e->client_id : 0;
    push_event(wl, &ev);
}

static void ddm_get_data_device(struct wl_client *c, struct wl_resource *res,
                                uint32_t id, struct wl_resource *seat) {
    (void)seat;
    bd_wl_ctx *wl = wl_resource_get_user_data(res);
    struct wl_resource *d = wl_resource_create(c, &wl_data_device_interface, wl_resource_get_version(res), id);
    if (!d) { wl_client_post_no_memory(c); return; }
    wl_resource_set_implementation(d, &data_device_impl, wl, NULL);
    bd_res_entry *e = track_res(wl, d, BD_RES_DATA_DEVICE);
    bd_wl_event ev = {0};
    ev.kind = BD_EV_DATA_DEVICE_CREATE;
    ev.res = e ? e->id : 0;
    ev.client = e ? e->client_id : 0;
    push_event(wl, &ev);
}

static const struct wl_data_device_manager_interface ddm_impl = {
    .create_data_source = ddm_create_data_source,
    .get_data_device = ddm_get_data_device,
};

static void bind_ddm(struct wl_client *c, void *data, uint32_t version, uint32_t id) {
    bd_wl_ctx *wl = data;
    struct wl_resource *r = wl_resource_create(c, &wl_data_device_manager_interface, version, id);
    if (!r) { wl_client_post_no_memory(c); return; }
    wl_resource_set_implementation(r, &ddm_impl, wl, NULL);
}

/* ---- xdg_shell ---- */
static void pos_set_size(struct wl_client *c, struct wl_resource *res, int32_t w, int32_t h) {
    (void)c;
    bd_wl_ctx *wl = wl_resource_get_user_data(res);
    bd_wl_event ev = {0};
    ev.kind = BD_EV_XDG_POSITIONER_SET_SIZE;
    ev.res = id_of(wl, res);
    ev.i0 = w; ev.i1 = h;
    push_event(wl, &ev);
}

static void pos_set_anchor_rect(struct wl_client *c, struct wl_resource *res,
                                int32_t x, int32_t y, int32_t w, int32_t h) {
    (void)c;
    bd_wl_ctx *wl = wl_resource_get_user_data(res);
    bd_wl_event ev = {0};
    ev.kind = BD_EV_XDG_POSITIONER_SET_ANCHOR_RECT;
    ev.res = id_of(wl, res);
    ev.i0 = x; ev.i1 = y; ev.i2 = w; ev.i3 = h;
    push_event(wl, &ev);
}

static void pos_set_anchor(struct wl_client *c, struct wl_resource *res, uint32_t a) {
    (void)c;
    bd_wl_ctx *wl = wl_resource_get_user_data(res);
    bd_wl_event ev = {0};
    ev.kind = BD_EV_XDG_POSITIONER_SET_ANCHOR;
    ev.res = id_of(wl, res);
    ev.u0 = a;
    push_event(wl, &ev);
}

static void pos_set_gravity(struct wl_client *c, struct wl_resource *res, uint32_t g) {
    (void)c;
    bd_wl_ctx *wl = wl_resource_get_user_data(res);
    bd_wl_event ev = {0};
    ev.kind = BD_EV_XDG_POSITIONER_SET_GRAVITY;
    ev.res = id_of(wl, res);
    ev.u0 = g;
    push_event(wl, &ev);
}

static void pos_set_constraint_adj(struct wl_client *c, struct wl_resource *res, uint32_t adj) {
    (void)c;
    bd_wl_ctx *wl = wl_resource_get_user_data(res);
    bd_wl_event ev = {0};
    ev.kind = BD_EV_XDG_POSITIONER_SET_CONSTRAINT_ADJ;
    ev.res = id_of(wl, res);
    ev.u0 = adj;
    push_event(wl, &ev);
}

static void pos_set_offset(struct wl_client *c, struct wl_resource *res, int32_t x, int32_t y) {
    (void)c;
    bd_wl_ctx *wl = wl_resource_get_user_data(res);
    bd_wl_event ev = {0};
    ev.kind = BD_EV_XDG_POSITIONER_SET_OFFSET;
    ev.res = id_of(wl, res);
    ev.i0 = x; ev.i1 = y;
    push_event(wl, &ev);
}

static void pos_noop0(struct wl_client *c, struct wl_resource *res) { (void)c; (void)res; }
static void pos_noop1(struct wl_client *c, struct wl_resource *res, uint32_t a) { (void)c; (void)res; (void)a; }
static void pos_noop2(struct wl_client *c, struct wl_resource *res, int32_t a, int32_t b) { (void)c; (void)res; (void)a; (void)b; }

static const struct xdg_positioner_interface positioner_impl = {
    .destroy = noop_destroy,
    .set_size = pos_set_size,
    .set_anchor_rect = pos_set_anchor_rect,
    .set_anchor = pos_set_anchor,
    .set_gravity = pos_set_gravity,
    .set_constraint_adjustment = pos_set_constraint_adj,
    .set_offset = pos_set_offset,
    .set_reactive = pos_noop0,
    .set_parent_size = pos_noop2,
    .set_parent_configure = pos_noop1,
};

static void toplevel_set_parent(struct wl_client *c, struct wl_resource *res, struct wl_resource *parent) {
    (void)c;
    bd_wl_ctx *wl = wl_resource_get_user_data(res);
    bd_wl_event ev = {0};
    ev.kind = BD_EV_XDG_TOPLEVEL_SET_PARENT;
    ev.res = id_of(wl, res);
    ev.arg_res = id_of(wl, parent);
    push_event(wl, &ev);
}

static void toplevel_set_title(struct wl_client *c, struct wl_resource *res, const char *title) {
    (void)c;
    bd_wl_ctx *wl = wl_resource_get_user_data(res);
    bd_wl_event ev = {0};
    ev.kind = BD_EV_XDG_TOPLEVEL_SET_TITLE;
    ev.res = id_of(wl, res);
    ev.ptr = dup_str_bytes(title, &ev.ptr_len);
    push_event(wl, &ev);
}

static void toplevel_set_app_id(struct wl_client *c, struct wl_resource *res, const char *app_id) {
    (void)c;
    bd_wl_ctx *wl = wl_resource_get_user_data(res);
    bd_wl_event ev = {0};
    ev.kind = BD_EV_XDG_TOPLEVEL_SET_APP_ID;
    ev.res = id_of(wl, res);
    ev.ptr = dup_str_bytes(app_id, &ev.ptr_len);
    push_event(wl, &ev);
}

static void toplevel_set_fullscreen(struct wl_client *c, struct wl_resource *res, struct wl_resource *output) {
    (void)c; (void)output;
    bd_wl_ctx *wl = wl_resource_get_user_data(res);
    bd_wl_event ev = {0};
    ev.kind = BD_EV_XDG_TOPLEVEL_SET_FULLSCREEN;
    ev.res = id_of(wl, res);
    ev.i0 = 1;
    push_event(wl, &ev);
}

static void toplevel_unset_fullscreen(struct wl_client *c, struct wl_resource *res) {
    (void)c;
    bd_wl_ctx *wl = wl_resource_get_user_data(res);
    bd_wl_event ev = {0};
    ev.kind = BD_EV_XDG_TOPLEVEL_SET_FULLSCREEN;
    ev.res = id_of(wl, res);
    ev.i0 = 0;
    push_event(wl, &ev);
}

static void toplevel_noop_menu(struct wl_client *c, struct wl_resource *r, struct wl_resource *s, uint32_t ser, int32_t x, int32_t y) {
    (void)c; (void)r; (void)s; (void)ser; (void)x; (void)y;
}
static void toplevel_noop_move(struct wl_client *c, struct wl_resource *r, struct wl_resource *s, uint32_t ser) {
    (void)c; (void)r; (void)s; (void)ser;
}
static void toplevel_noop_resize(struct wl_client *c, struct wl_resource *r, struct wl_resource *s, uint32_t ser, uint32_t e) {
    (void)c; (void)r; (void)s; (void)ser; (void)e;
}

static const struct xdg_toplevel_interface toplevel_impl = {
    .destroy = noop_destroy,
    .set_parent = toplevel_set_parent,
    .set_title = toplevel_set_title,
    .set_app_id = toplevel_set_app_id,
    .show_window_menu = toplevel_noop_menu,
    .move = toplevel_noop_move,
    .resize = toplevel_noop_resize,
    .set_max_size = pos_noop2,
    .set_min_size = pos_noop2,
    .set_maximized = pos_noop0,
    .unset_maximized = pos_noop0,
    .set_fullscreen = toplevel_set_fullscreen,
    .unset_fullscreen = toplevel_unset_fullscreen,
    .set_minimized = pos_noop0,
};

static void popup_grab(struct wl_client *c, struct wl_resource *res, struct wl_resource *seat, uint32_t serial) {
    (void)c; (void)res; (void)seat; (void)serial;
}

static void popup_reposition(struct wl_client *c, struct wl_resource *res,
                             struct wl_resource *positioner, uint32_t token) {
    (void)c;
    bd_wl_ctx *wl = wl_resource_get_user_data(res);
    bd_wl_event ev = {0};
    ev.kind = BD_EV_XDG_POPUP_REPOSITION;
    ev.res = id_of(wl, res);
    ev.arg_res = id_of(wl, positioner);
    ev.u0 = token;
    push_event(wl, &ev);
}

static const struct xdg_popup_interface popup_impl = {
    .destroy = noop_destroy,
    .grab = popup_grab,
    .reposition = popup_reposition,
};

static void xdg_surface_get_toplevel(struct wl_client *c, struct wl_resource *res, uint32_t id) {
    bd_wl_ctx *wl = wl_resource_get_user_data(res);
    struct wl_resource *tl = wl_resource_create(c, &xdg_toplevel_interface, wl_resource_get_version(res), id);
    if (!tl) { wl_client_post_no_memory(c); return; }
    wl_resource_set_implementation(tl, &toplevel_impl, wl, NULL);
    bd_res_entry *e = track_res(wl, tl, BD_RES_XDG_TOPLEVEL);
    pid_t pid = 0;
    wl_client_get_credentials(c, &pid, NULL, NULL);
    bd_wl_event ev = {0};
    ev.kind = BD_EV_XDG_TOPLEVEL_CREATE;
    ev.res = e ? e->id : 0;
    ev.arg_res = id_of(wl, res);
    ev.client = e ? e->client_id : 0;
    ev.i0 = (int32_t)pid;
    push_event(wl, &ev);
}

static void xdg_surface_get_popup(struct wl_client *c, struct wl_resource *res,
                                  uint32_t id, struct wl_resource *parent,
                                  struct wl_resource *positioner) {
    bd_wl_ctx *wl = wl_resource_get_user_data(res);
    struct wl_resource *pop = wl_resource_create(c, &xdg_popup_interface, wl_resource_get_version(res), id);
    if (!pop) { wl_client_post_no_memory(c); return; }
    wl_resource_set_implementation(pop, &popup_impl, wl, NULL);
    bd_res_entry *e = track_res(wl, pop, BD_RES_XDG_POPUP);
    bd_wl_event ev = {0};
    ev.kind = BD_EV_XDG_POPUP_CREATE;
    ev.res = e ? e->id : 0;
    ev.arg_res = id_of(wl, res);
    ev.arg_res2 = id_of(wl, parent);
    ev.arg_res3 = id_of(wl, positioner);
    ev.client = e ? e->client_id : 0;
    push_event(wl, &ev);
}

static void xdg_surface_set_window_geometry(struct wl_client *c, struct wl_resource *res,
                                            int32_t x, int32_t y, int32_t w, int32_t h) {
    (void)c;
    bd_wl_ctx *wl = wl_resource_get_user_data(res);
    bd_wl_event ev = {0};
    ev.kind = BD_EV_XDG_SURFACE_SET_GEOMETRY;
    ev.res = id_of(wl, res);
    ev.i0 = x; ev.i1 = y; ev.i2 = w; ev.i3 = h;
    push_event(wl, &ev);
}

static void xdg_surface_ack_configure(struct wl_client *c, struct wl_resource *res, uint32_t serial) {
    (void)c;
    bd_wl_ctx *wl = wl_resource_get_user_data(res);
    bd_wl_event ev = {0};
    ev.kind = BD_EV_XDG_SURFACE_ACK_CONFIGURE;
    ev.res = id_of(wl, res);
    ev.u0 = serial;
    push_event(wl, &ev);
}

static const struct xdg_surface_interface xdg_surface_impl = {
    .destroy = noop_destroy,
    .get_toplevel = xdg_surface_get_toplevel,
    .get_popup = xdg_surface_get_popup,
    .set_window_geometry = xdg_surface_set_window_geometry,
    .ack_configure = xdg_surface_ack_configure,
};

static void wm_base_create_positioner(struct wl_client *c, struct wl_resource *res, uint32_t id) {
    bd_wl_ctx *wl = wl_resource_get_user_data(res);
    struct wl_resource *p = wl_resource_create(c, &xdg_positioner_interface, wl_resource_get_version(res), id);
    if (!p) { wl_client_post_no_memory(c); return; }
    wl_resource_set_implementation(p, &positioner_impl, wl, NULL);
    bd_res_entry *e = track_res(wl, p, BD_RES_XDG_POSITIONER);
    bd_wl_event ev = {0};
    ev.kind = BD_EV_XDG_POSITIONER_CREATE;
    ev.res = e ? e->id : 0;
    ev.client = e ? e->client_id : 0;
    push_event(wl, &ev);
}

static void wm_base_get_xdg_surface(struct wl_client *c, struct wl_resource *res,
                                    uint32_t id, struct wl_resource *surface) {
    bd_wl_ctx *wl = wl_resource_get_user_data(res);
    struct wl_resource *xs = wl_resource_create(c, &xdg_surface_interface, wl_resource_get_version(res), id);
    if (!xs) { wl_client_post_no_memory(c); return; }
    wl_resource_set_implementation(xs, &xdg_surface_impl, wl, NULL);
    bd_res_entry *e = track_res(wl, xs, BD_RES_XDG_SURFACE);
    bd_wl_event ev = {0};
    ev.kind = BD_EV_XDG_SURFACE_CREATE;
    ev.res = e ? e->id : 0;
    ev.arg_res = id_of(wl, surface);
    ev.client = e ? e->client_id : 0;
    push_event(wl, &ev);
}

static void wm_base_pong(struct wl_client *c, struct wl_resource *res, uint32_t serial) {
    (void)c; (void)res; (void)serial;
}

static const struct xdg_wm_base_interface wm_base_impl = {
    .destroy = noop_destroy,
    .create_positioner = wm_base_create_positioner,
    .get_xdg_surface = wm_base_get_xdg_surface,
    .pong = wm_base_pong,
};

static void bind_wm_base(struct wl_client *c, void *data, uint32_t version, uint32_t id) {
    bd_wl_ctx *wl = data;
    struct wl_resource *r = wl_resource_create(c, &xdg_wm_base_interface, version, id);
    if (!r) { wl_client_post_no_memory(c); return; }
    wl_resource_set_implementation(r, &wm_base_impl, wl, NULL);
    bd_res_entry *e = track_res(wl, r, BD_RES_XDG_WM_BASE);
    bd_wl_event ev = {0};
    ev.kind = BD_EV_XDG_WM_BASE_BIND;
    ev.res = e ? e->id : 0;
    ev.client = e ? e->client_id : 0;
    push_event(wl, &ev);
}

/* ---- zwp_linux_dmabuf_v1 ---- */
static const struct wl_buffer_interface dmabuf_buffer_impl = {
    .destroy = noop_destroy,
};

static const struct zwp_linux_dmabuf_feedback_v1_interface dmabuf_feedback_impl = {
    .destroy = noop_destroy,
};

static void dmabuf_params_add(struct wl_client *c, struct wl_resource *res,
                              int32_t fd, uint32_t plane_idx, uint32_t offset,
                              uint32_t stride, uint32_t mod_hi, uint32_t mod_lo) {
    (void)c;
    bd_wl_ctx *wl = wl_resource_get_user_data(res);
    bd_wl_event ev = {0};
    ev.kind = BD_EV_DMABUF_PARAMS_ADD;
    ev.res = id_of(wl, res);
    ev.i0 = fd;
    ev.u0 = plane_idx;
    ev.u1 = offset;
    ev.u2 = stride;
    ev.u64_0 = ((uint64_t)mod_hi << 32) | (uint64_t)mod_lo;
    push_event(wl, &ev);
}

static void dmabuf_params_create(struct wl_client *c, struct wl_resource *res,
                                 int32_t w, int32_t h, uint32_t fmt, uint32_t flags) {
    (void)c;
    bd_wl_ctx *wl = wl_resource_get_user_data(res);
    bd_wl_event ev = {0};
    ev.kind = BD_EV_DMABUF_PARAMS_CREATE_BUF;
    ev.res = id_of(wl, res);
    ev.i0 = w; ev.i1 = h;
    ev.u0 = fmt; ev.u1 = flags; ev.u2 = 0;
    push_event(wl, &ev);
}

static void dmabuf_params_create_immed(struct wl_client *c, struct wl_resource *res,
                                       uint32_t buffer_id, int32_t w, int32_t h,
                                       uint32_t fmt, uint32_t flags) {
    bd_wl_ctx *wl = wl_resource_get_user_data(res);
    struct wl_resource *buf = wl_resource_create(c, &wl_buffer_interface, 1, buffer_id);
    if (!buf) { wl_client_post_no_memory(c); return; }
    wl_resource_set_implementation(buf, &dmabuf_buffer_impl, wl, NULL);
    bd_res_entry *be = track_res(wl, buf, BD_RES_DMABUF_BUFFER);
    bd_wl_event ev = {0};
    ev.kind = BD_EV_DMABUF_PARAMS_CREATE_BUF;
    ev.res = id_of(wl, res);
    ev.arg_res = be ? be->id : 0;
    ev.i0 = w; ev.i1 = h;
    ev.u0 = fmt; ev.u1 = flags; ev.u2 = 1;
    push_event(wl, &ev);
}

static const struct zwp_linux_buffer_params_v1_interface dmabuf_params_impl = {
    .destroy = noop_destroy,
    .add = dmabuf_params_add,
    .create = dmabuf_params_create,
    .create_immed = dmabuf_params_create_immed,
};

static void dmabuf_create_params(struct wl_client *c, struct wl_resource *res, uint32_t id) {
    bd_wl_ctx *wl = wl_resource_get_user_data(res);
    struct wl_resource *p = wl_resource_create(c, &zwp_linux_buffer_params_v1_interface,
                                               wl_resource_get_version(res), id);
    if (!p) { wl_client_post_no_memory(c); return; }
    wl_resource_set_implementation(p, &dmabuf_params_impl, wl, NULL);
    bd_res_entry *e = track_res(wl, p, BD_RES_DMABUF_PARAMS);
    bd_wl_event ev = {0};
    ev.kind = BD_EV_DMABUF_PARAMS_CREATE;
    ev.res = e ? e->id : 0;
    ev.client = e ? e->client_id : 0;
    push_event(wl, &ev);
}

static void dmabuf_get_default_feedback(struct wl_client *c, struct wl_resource *res, uint32_t id) {
    bd_wl_ctx *wl = wl_resource_get_user_data(res);
    uint32_t ver = wl_resource_get_version(res);
    struct wl_resource *fb = wl_resource_create(c, &zwp_linux_dmabuf_feedback_v1_interface, ver, id);
    if (!fb) { wl_client_post_no_memory(c); return; }
    wl_resource_set_implementation(fb, &dmabuf_feedback_impl, wl, NULL);
    bd_res_entry *e = track_res(wl, fb, BD_RES_DMABUF_FEEDBACK);
    bd_wl_event ev = {0};
    ev.kind = BD_EV_DMABUF_GET_FEEDBACK;
    ev.res = e ? e->id : 0;
    ev.client = e ? e->client_id : 0;
    ev.u0 = ver;
    push_event(wl, &ev);
}

static void dmabuf_get_surface_feedback(struct wl_client *c, struct wl_resource *res,
                                        uint32_t id, struct wl_resource *surface) {
    (void)surface;
    dmabuf_get_default_feedback(c, res, id);
}

static const struct zwp_linux_dmabuf_v1_interface dmabuf_impl = {
    .destroy = noop_destroy,
    .create_params = dmabuf_create_params,
    .get_default_feedback = dmabuf_get_default_feedback,
    .get_surface_feedback = dmabuf_get_surface_feedback,
};

static void bind_dmabuf(struct wl_client *c, void *data, uint32_t version, uint32_t id) {
    bd_wl_ctx *wl = data;
    struct wl_resource *r = wl_resource_create(c, &zwp_linux_dmabuf_v1_interface, version, id);
    if (!r) { wl_client_post_no_memory(c); return; }
    wl_resource_set_implementation(r, &dmabuf_impl, wl, NULL);
    bd_res_entry *e = track_res(wl, r, BD_RES_DMABUF);
    bd_wl_event ev = {0};
    ev.kind = BD_EV_DMABUF_BIND;
    ev.res = e ? e->id : 0;
    ev.client = e ? e->client_id : 0;
    ev.u0 = version;
    push_event(wl, &ev);
}

/* ---- wp_viewporter ---- */
static void viewport_set_source(struct wl_client *c, struct wl_resource *res,
                                wl_fixed_t x, wl_fixed_t y, wl_fixed_t w, wl_fixed_t h) {
    (void)c;
    bd_wl_ctx *wl = wl_resource_get_user_data(res);
    bd_wl_event ev = {0};
    ev.kind = BD_EV_VIEWPORT_SET_SOURCE;
    ev.res = id_of(wl, res);
    ev.f0 = wl_fixed_to_double(x);
    ev.f1 = wl_fixed_to_double(y);
    ev.f2 = wl_fixed_to_double(w);
    ev.f3 = wl_fixed_to_double(h);
    push_event(wl, &ev);
}

static void viewport_set_destination(struct wl_client *c, struct wl_resource *res, int32_t w, int32_t h) {
    (void)c;
    bd_wl_ctx *wl = wl_resource_get_user_data(res);
    bd_wl_event ev = {0};
    ev.kind = BD_EV_VIEWPORT_SET_DESTINATION;
    ev.res = id_of(wl, res);
    ev.i0 = w; ev.i1 = h;
    push_event(wl, &ev);
}

static const struct wp_viewport_interface viewport_impl = {
    .destroy = noop_destroy,
    .set_source = viewport_set_source,
    .set_destination = viewport_set_destination,
};

static void viewporter_get_viewport(struct wl_client *c, struct wl_resource *res,
                                    uint32_t id, struct wl_resource *surface) {
    bd_wl_ctx *wl = wl_resource_get_user_data(res);
    struct wl_resource *vp = wl_resource_create(c, &wp_viewport_interface, 1, id);
    if (!vp) { wl_client_post_no_memory(c); return; }
    wl_resource_set_implementation(vp, &viewport_impl, wl, NULL);
    bd_res_entry *e = track_res(wl, vp, BD_RES_VIEWPORT);
    bd_wl_event ev = {0};
    ev.kind = BD_EV_VIEWPORT_CREATE;
    ev.res = e ? e->id : 0;
    ev.arg_res = id_of(wl, surface);
    ev.client = e ? e->client_id : 0;
    push_event(wl, &ev);
}

static const struct wp_viewporter_interface viewporter_impl = {
    .destroy = noop_destroy,
    .get_viewport = viewporter_get_viewport,
};

static void bind_viewporter(struct wl_client *c, void *data, uint32_t version, uint32_t id) {
    bd_wl_ctx *wl = data;
    struct wl_resource *r = wl_resource_create(c, &wp_viewporter_interface, version, id);
    if (!r) { wl_client_post_no_memory(c); return; }
    wl_resource_set_implementation(r, &viewporter_impl, wl, NULL);
}

/* ---- zwp_relative_pointer_manager_v1 ---- */
static const struct zwp_relative_pointer_v1_interface rel_ptr_impl = {
    .destroy = noop_destroy,
};

static void rel_ptr_mgr_get(struct wl_client *c, struct wl_resource *res,
                            uint32_t id, struct wl_resource *pointer) {
    bd_wl_ctx *wl = wl_resource_get_user_data(res);
    struct wl_resource *rp = wl_resource_create(c, &zwp_relative_pointer_v1_interface, 1, id);
    if (!rp) { wl_client_post_no_memory(c); return; }
    wl_resource_set_implementation(rp, &rel_ptr_impl, wl, NULL);
    bd_res_entry *e = track_res(wl, rp, BD_RES_REL_POINTER);
    bd_wl_event ev = {0};
    ev.kind = BD_EV_REL_POINTER_CREATE;
    ev.res = e ? e->id : 0;
    ev.arg_res = id_of(wl, pointer);
    ev.client = e ? e->client_id : 0;
    push_event(wl, &ev);
}

static const struct zwp_relative_pointer_manager_v1_interface rel_ptr_mgr_impl = {
    .destroy = noop_destroy,
    .get_relative_pointer = rel_ptr_mgr_get,
};

static void bind_rel_ptr_mgr(struct wl_client *c, void *data, uint32_t version, uint32_t id) {
    bd_wl_ctx *wl = data;
    struct wl_resource *r = wl_resource_create(c, &zwp_relative_pointer_manager_v1_interface, version, id);
    if (!r) { wl_client_post_no_memory(c); return; }
    wl_resource_set_implementation(r, &rel_ptr_mgr_impl, wl, NULL);
}

/* ---- zwp_pointer_constraints_v1 ---- */
static void locked_set_hint(struct wl_client *c, struct wl_resource *res,
                            wl_fixed_t sx, wl_fixed_t sy) {
    (void)c;
    bd_wl_ctx *wl = wl_resource_get_user_data(res);
    bd_wl_event ev = {0};
    ev.kind = BD_EV_PTR_CONSTRAINT_SET_HINT;
    ev.res = id_of(wl, res);
    ev.f0 = wl_fixed_to_double(sx);
    ev.f1 = wl_fixed_to_double(sy);
    push_event(wl, &ev);
}

static void constraint_set_region(struct wl_client *c, struct wl_resource *res,
                                  struct wl_resource *region) {
    (void)c;
    bd_wl_ctx *wl = wl_resource_get_user_data(res);
    bd_wl_event ev = {0};
    ev.kind = BD_EV_PTR_CONSTRAINT_SET_REGION;
    ev.res = id_of(wl, res);
    ev.arg_res = id_of(wl, region);
    push_event(wl, &ev);
}

static const struct zwp_locked_pointer_v1_interface locked_ptr_impl = {
    .destroy = noop_destroy,
    .set_cursor_position_hint = locked_set_hint,
    .set_region = constraint_set_region,
};

static const struct zwp_confined_pointer_v1_interface confined_ptr_impl = {
    .destroy = noop_destroy,
    .set_region = constraint_set_region,
};

static void ptr_const_lock(struct wl_client *c, struct wl_resource *res,
                           uint32_t id, struct wl_resource *surface,
                           struct wl_resource *pointer, struct wl_resource *region,
                           uint32_t lifetime) {
    bd_wl_ctx *wl = wl_resource_get_user_data(res);
    struct wl_resource *lp = wl_resource_create(c, &zwp_locked_pointer_v1_interface, 1, id);
    if (!lp) { wl_client_post_no_memory(c); return; }
    wl_resource_set_implementation(lp, &locked_ptr_impl, wl, NULL);
    bd_res_entry *e = track_res(wl, lp, BD_RES_LOCKED_POINTER);
    bd_wl_event ev = {0};
    ev.kind = BD_EV_PTR_CONSTRAINT_CREATE;
    ev.res = e ? e->id : 0;
    ev.arg_res = id_of(wl, surface);
    ev.arg_res2 = id_of(wl, pointer);
    ev.arg_res3 = id_of(wl, region);
    ev.u0 = 1;
    ev.u1 = lifetime;
    ev.client = e ? e->client_id : 0;
    push_event(wl, &ev);
}

static void ptr_const_confine(struct wl_client *c, struct wl_resource *res,
                              uint32_t id, struct wl_resource *surface,
                              struct wl_resource *pointer, struct wl_resource *region,
                              uint32_t lifetime) {
    bd_wl_ctx *wl = wl_resource_get_user_data(res);
    struct wl_resource *cp = wl_resource_create(c, &zwp_confined_pointer_v1_interface, 1, id);
    if (!cp) { wl_client_post_no_memory(c); return; }
    wl_resource_set_implementation(cp, &confined_ptr_impl, wl, NULL);
    bd_res_entry *e = track_res(wl, cp, BD_RES_CONFINED_POINTER);
    bd_wl_event ev = {0};
    ev.kind = BD_EV_PTR_CONSTRAINT_CREATE;
    ev.res = e ? e->id : 0;
    ev.arg_res = id_of(wl, surface);
    ev.arg_res2 = id_of(wl, pointer);
    ev.arg_res3 = id_of(wl, region);
    ev.u0 = 0;
    ev.u1 = lifetime;
    ev.client = e ? e->client_id : 0;
    push_event(wl, &ev);
}

static const struct zwp_pointer_constraints_v1_interface ptr_const_impl = {
    .destroy = noop_destroy,
    .lock_pointer = ptr_const_lock,
    .confine_pointer = ptr_const_confine,
};

static void bind_ptr_const(struct wl_client *c, void *data, uint32_t version, uint32_t id) {
    bd_wl_ctx *wl = data;
    struct wl_resource *r = wl_resource_create(c, &zwp_pointer_constraints_v1_interface, version, id);
    if (!r) { wl_client_post_no_memory(c); return; }
    wl_resource_set_implementation(r, &ptr_const_impl, wl, NULL);
}

/* ---- zwp_text_input_manager_v3 ---- */
static void ti_noop0(struct wl_client *c, struct wl_resource *r) { (void)c; (void)r; }
static void ti_noop_surr(struct wl_client *c, struct wl_resource *r, const char *t, int32_t a, int32_t b) {
    (void)c; (void)r; (void)t; (void)a; (void)b;
}
static void ti_noop1(struct wl_client *c, struct wl_resource *r, uint32_t a) { (void)c; (void)r; (void)a; }
static void ti_noop2u(struct wl_client *c, struct wl_resource *r, uint32_t a, uint32_t b) { (void)c; (void)r; (void)a; (void)b; }
static void ti_noop4(struct wl_client *c, struct wl_resource *r, int32_t a, int32_t b, int32_t cc, int32_t d) {
    (void)c; (void)r; (void)a; (void)b; (void)cc; (void)d;
}
static void ti_commit(struct wl_client *c, struct wl_resource *res) {
    (void)c;
    bd_wl_ctx *wl = wl_resource_get_user_data(res);
    bd_wl_event ev = {0};
    ev.kind = BD_EV_TEXT_INPUT_COMMIT;
    ev.res = id_of(wl, res);
    push_event(wl, &ev);
}

static const struct zwp_text_input_v3_interface text_input_impl = {
    .destroy = noop_destroy,
    .enable = ti_noop0,
    .disable = ti_noop0,
    .set_surrounding_text = ti_noop_surr,
    .set_text_change_cause = ti_noop1,
    .set_content_type = ti_noop2u,
    .set_cursor_rectangle = ti_noop4,
    .commit = ti_commit,
};

static void ti_mgr_get(struct wl_client *c, struct wl_resource *res,
                       uint32_t id, struct wl_resource *seat) {
    (void)seat;
    bd_wl_ctx *wl = wl_resource_get_user_data(res);
    struct wl_resource *ti = wl_resource_create(c, &zwp_text_input_v3_interface, 1, id);
    if (!ti) { wl_client_post_no_memory(c); return; }
    wl_resource_set_implementation(ti, &text_input_impl, wl, NULL);
    bd_res_entry *e = track_res(wl, ti, BD_RES_TEXT_INPUT);
    bd_wl_event ev = {0};
    ev.kind = BD_EV_TEXT_INPUT_CREATE;
    ev.res = e ? e->id : 0;
    ev.client = e ? e->client_id : 0;
    push_event(wl, &ev);
}

static const struct zwp_text_input_manager_v3_interface text_input_mgr_impl = {
    .destroy = noop_destroy,
    .get_text_input = ti_mgr_get,
};

static void bind_text_input_mgr(struct wl_client *c, void *data, uint32_t version, uint32_t id) {
    bd_wl_ctx *wl = data;
    struct wl_resource *r = wl_resource_create(c, &zwp_text_input_manager_v3_interface, version, id);
    if (!r) { wl_client_post_no_memory(c); return; }
    wl_resource_set_implementation(r, &text_input_mgr_impl, wl, NULL);
}

/* ---- Global registration helper ---- */
static int add_global(bd_wl_ctx *wl, const struct wl_interface *iface, uint32_t max_ver,
                      wl_global_bind_func_t bind) {
    uint32_t ver = (uint32_t)iface->version < max_ver ? (uint32_t)iface->version : max_ver;
    struct wl_global *g = wl_global_create(wl->display, iface, (int)ver, wl, bind);
    if (!g) return -1;
    if (wl->global_count < sizeof(wl->globals) / sizeof(wl->globals[0])) {
        wl->globals[wl->global_count].global = g;
        wl->globals[wl->global_count].name = iface->name;
        wl->globals[wl->global_count].version = ver;
        wl->global_count++;
    }
    return 0;
}

uint64_t bd_wl_create(int32_t enable_dmabuf, char *err_buf, size_t err_cap) {
    bd_wl_ctx *wl = calloc(1, sizeof(bd_wl_ctx));
    if (!wl) {
        set_err(err_buf, err_cap, "out of memory");
        return 0;
    }
    wl->display = wl_display_create();
    if (!wl->display) {
        free(wl);
        set_err(err_buf, err_cap, "wl_display_create failed");
        return 0;
    }
    wl->client_created_listener.notify = on_client_created;
    wl_display_add_client_created_listener(wl->display, &wl->client_created_listener);

    if (wl_display_init_shm(wl->display) != 0) {
        wl_display_destroy(wl->display);
        free(wl);
        set_err(err_buf, err_cap, "wl_display_init_shm failed");
        return 0;
    }

    int ok = 0;
    ok |= add_global(wl, &wl_compositor_interface, 5, bind_compositor);
    ok |= add_global(wl, &wl_subcompositor_interface, 1, bind_subcompositor);
    ok |= add_global(wl, &wl_output_interface, 4, bind_output);
    ok |= add_global(wl, &zxdg_output_manager_v1_interface, 3, bind_xdg_output_mgr);
    ok |= add_global(wl, &wl_seat_interface, 7, bind_seat);
    ok |= add_global(wl, &wl_data_device_manager_interface, 3, bind_ddm);
    ok |= add_global(wl, &xdg_wm_base_interface, 5, bind_wm_base);
    ok |= add_global(wl, &wp_viewporter_interface, 1, bind_viewporter);
    ok |= add_global(wl, &zwp_relative_pointer_manager_v1_interface, 1, bind_rel_ptr_mgr);
    ok |= add_global(wl, &zwp_pointer_constraints_v1_interface, 1, bind_ptr_const);
    ok |= add_global(wl, &zwp_text_input_manager_v3_interface, 1, bind_text_input_mgr);
    if (enable_dmabuf) {
        ok |= add_global(wl, &zwp_linux_dmabuf_v1_interface, 4, bind_dmabuf);
    }
    if (ok != 0) {
        bd_wl_destroy((uint64_t)(uintptr_t)wl);
        set_err(err_buf, err_cap, "registering Wayland globals failed");
        return 0;
    }
    return (uint64_t)(uintptr_t)wl;
}

void bd_wl_destroy(uint64_t wl_handle) {
    bd_wl_ctx *wl = (bd_wl_ctx *)(uintptr_t)wl_handle;
    if (!wl) return;
    if (wl->display) {
        wl_display_destroy_clients(wl->display);
        wl_list_remove(&wl->client_created_listener.link);
        wl_display_destroy(wl->display);
    }
    for (size_t i = wl->ev_head; i < wl->ev_tail; i++) {
        bd_wl_event_release(&wl->ev_queue[i]);
    }
    free(wl->ev_queue);
    for (size_t i = 0; i < wl->res_count; i++) free(wl->res_list[i]);
    free(wl->res_list);
    for (size_t i = 0; i < wl->client_count; i++) free(wl->clients[i]);
    free(wl->clients);
    free(wl);
}

int32_t bd_wl_add_socket(uint64_t wl_handle, const char *socket_name, char *err_buf, size_t err_cap) {
    bd_wl_ctx *wl = (bd_wl_ctx *)(uintptr_t)wl_handle;
    if (!wl || !socket_name || !socket_name[0]) {
        set_err(err_buf, err_cap, "socket name is required");
        return -1;
    }
    if (wl_display_add_socket(wl->display, socket_name) != 0) {
        if (err_buf && err_cap > 0) {
            snprintf(err_buf, err_cap, "binding Wayland socket %s failed: %s", socket_name, strerror(errno));
        }
        return -1;
    }
    return 0;
}

int32_t bd_wl_get_fd(uint64_t wl_handle) {
    bd_wl_ctx *wl = (bd_wl_ctx *)(uintptr_t)wl_handle;
    if (!wl || !wl->display) return -1;
    return wl_event_loop_get_fd(wl_display_get_event_loop(wl->display));
}

int32_t bd_wl_dispatch(uint64_t wl_handle, int32_t timeout_ms) {
    bd_wl_ctx *wl = (bd_wl_ctx *)(uintptr_t)wl_handle;
    if (!wl || !wl->display) return -1;
    return wl_event_loop_dispatch(wl_display_get_event_loop(wl->display), timeout_ms);
}

void bd_wl_flush_clients(uint64_t wl_handle) {
    bd_wl_ctx *wl = (bd_wl_ctx *)(uintptr_t)wl_handle;
    if (!wl || !wl->display) return;
    wl_display_flush_clients(wl->display);
}

uint32_t bd_wl_next_serial(uint64_t wl_handle) {
    bd_wl_ctx *wl = (bd_wl_ctx *)(uintptr_t)wl_handle;
    if (!wl || !wl->display) return 1;
    return wl_display_next_serial(wl->display);
}

int32_t bd_wl_pop_event(uint64_t wl_handle, bd_wl_event *out_ev) {
    bd_wl_ctx *wl = (bd_wl_ctx *)(uintptr_t)wl_handle;
    if (!wl || !out_ev || wl->ev_head >= wl->ev_tail) return 0;
    *out_ev = wl->ev_queue[wl->ev_head++];
    if (wl->ev_head == wl->ev_tail) {
        wl->ev_head = 0;
        wl->ev_tail = 0;
    }
    return 1;
}

void bd_wl_event_release(bd_wl_event *ev) {
    if (!ev) return;
    if (ev->ptr) {
        free((void *)(uintptr_t)ev->ptr);
        ev->ptr = NULL;
        ev->ptr_len = 0;
    }
}

int32_t bd_wl_has_global(uint64_t wl_handle, const char *iface_name, uint32_t *out_version) {
    bd_wl_ctx *wl = (bd_wl_ctx *)(uintptr_t)wl_handle;
    if (!wl || !iface_name) return 0;
    for (size_t i = 0; i < wl->global_count; i++) {
        if (strcmp(wl->globals[i].name, iface_name) == 0) {
            if (out_version) *out_version = wl->globals[i].version;
            return 1;
        }
    }
    return 0;
}

uint64_t bd_wl_create_dmabuf_buffer(uint64_t wl_handle, uint64_t params_res_id) {
    bd_wl_ctx *wl = (bd_wl_ctx *)(uintptr_t)wl_handle;
    if (!wl) return 0;
    struct wl_resource *params = res_of(wl, params_res_id);
    if (!params) return 0;
    struct wl_client *c = wl_resource_get_client(params);
    struct wl_resource *buf = wl_resource_create(c, &wl_buffer_interface, 1, 0);
    if (!buf) return 0;
    wl_resource_set_implementation(buf, &dmabuf_buffer_impl, wl, NULL);
    bd_res_entry *e = track_res(wl, buf, BD_RES_DMABUF_BUFFER);
    return e ? e->id : 0;
}

uint64_t bd_wl_create_data_offer(uint64_t wl_handle, uint64_t data_device_res_id) {
    bd_wl_ctx *wl = (bd_wl_ctx *)(uintptr_t)wl_handle;
    if (!wl) return 0;
    struct wl_resource *dd = res_of(wl, data_device_res_id);
    if (!dd) return 0;
    struct wl_client *c = wl_resource_get_client(dd);
    struct wl_resource *offer = wl_resource_create(c, &wl_data_offer_interface,
                                                   wl_resource_get_version(dd), 0);
    if (!offer) return 0;
    wl_resource_set_implementation(offer, &data_offer_impl, wl, NULL);
    bd_res_entry *e = track_res(wl, offer, BD_RES_DATA_OFFER);
    return e ? e->id : 0;
}

void bd_wl_destroy_resource(uint64_t wl_handle, uint64_t res_id) {
    bd_wl_ctx *wl = (bd_wl_ctx *)(uintptr_t)wl_handle;
    if (!wl) return;
    struct wl_resource *r = res_of(wl, res_id);
    if (r) wl_resource_destroy(r);
}

void bd_wl_post_error(uint64_t wl_handle, uint64_t res_id, uint32_t code, const char *msg) {
    bd_wl_ctx *wl = (bd_wl_ctx *)(uintptr_t)wl_handle;
    if (!wl) return;
    struct wl_resource *r = res_of(wl, res_id);
    if (r) wl_resource_post_error(r, code, "%s", msg ? msg : "protocol error");
}

/* ---- Non-variadic event senders ---- */
void bd_wl_send_callback_done(uint64_t wl_h, uint64_t cb_id, uint32_t data) {
    bd_wl_ctx *wl = (bd_wl_ctx *)(uintptr_t)wl_h;
    struct wl_resource *r = wl ? res_of(wl, cb_id) : NULL;
    if (!r) return;
    wl_callback_send_done(r, data);
    wl_resource_destroy(r);
}

void bd_wl_send_buffer_release(uint64_t wl_h, uint64_t buf_id) {
    bd_wl_ctx *wl = (bd_wl_ctx *)(uintptr_t)wl_h;
    struct wl_resource *r = wl ? res_of(wl, buf_id) : NULL;
    if (r) wl_buffer_send_release(r);
}

void bd_wl_send_surface_enter(uint64_t wl_h, uint64_t surf_id, uint64_t out_id) {
    bd_wl_ctx *wl = (bd_wl_ctx *)(uintptr_t)wl_h;
    struct wl_resource *s = wl ? res_of(wl, surf_id) : NULL;
    struct wl_resource *o = wl ? res_of(wl, out_id) : NULL;
    if (s && o && wl_resource_get_client(s) == wl_resource_get_client(o)) {
        wl_surface_send_enter(s, o);
    }
}

void bd_wl_send_surface_leave(uint64_t wl_h, uint64_t surf_id, uint64_t out_id) {
    bd_wl_ctx *wl = (bd_wl_ctx *)(uintptr_t)wl_h;
    struct wl_resource *s = wl ? res_of(wl, surf_id) : NULL;
    struct wl_resource *o = wl ? res_of(wl, out_id) : NULL;
    if (s && o && wl_resource_get_client(s) == wl_resource_get_client(o)) {
        wl_surface_send_leave(s, o);
    }
}

void bd_wl_send_output_info(uint64_t wl_h, uint64_t out_id,
                            int32_t width, int32_t height, int32_t refresh_mhz,
                            const char *make, const char *model, const char *name) {
    bd_wl_ctx *wl = (bd_wl_ctx *)(uintptr_t)wl_h;
    struct wl_resource *r = wl ? res_of(wl, out_id) : NULL;
    if (!r) return;
    int ver = wl_resource_get_version(r);
    wl_output_send_geometry(r, 0, 0, 0, 0, WL_OUTPUT_SUBPIXEL_UNKNOWN,
                            make ? make : "Borg", model ? model : "Private display",
                            WL_OUTPUT_TRANSFORM_NORMAL);
    wl_output_send_mode(r, WL_OUTPUT_MODE_CURRENT | WL_OUTPUT_MODE_PREFERRED,
                        width, height, refresh_mhz);
    if (ver >= WL_OUTPUT_SCALE_SINCE_VERSION) {
        wl_output_send_scale(r, 1);
    }
    if (ver >= WL_OUTPUT_NAME_SINCE_VERSION && name) {
        wl_output_send_name(r, name);
    }
    if (ver >= WL_OUTPUT_DESCRIPTION_SINCE_VERSION && model) {
        wl_output_send_description(r, model);
    }
    if (ver >= WL_OUTPUT_DONE_SINCE_VERSION) {
        wl_output_send_done(r);
    }
}

void bd_wl_send_xdg_output_info(uint64_t wl_h, uint64_t xo_id, uint64_t out_id,
                                int32_t x, int32_t y, int32_t width, int32_t height,
                                const char *name, const char *description) {
    bd_wl_ctx *wl = (bd_wl_ctx *)(uintptr_t)wl_h;
    bd_res_entry *xe = wl ? find_by_id(wl, xo_id) : NULL;
    if (!xe || xe->kind != BD_RES_XDG_OUTPUT || !xe->res) return;
    struct wl_resource *r = xe->res;
    int ver = wl_resource_get_version(r);
    zxdg_output_v1_send_logical_position(r, x, y);
    zxdg_output_v1_send_logical_size(r, width, height);
    if (ver >= ZXDG_OUTPUT_V1_NAME_SINCE_VERSION && name) {
        zxdg_output_v1_send_name(r, name);
    }
    if (ver >= ZXDG_OUTPUT_V1_DESCRIPTION_SINCE_VERSION && description) {
        zxdg_output_v1_send_description(r, description);
    }
    if (ver < 3) {
        zxdg_output_v1_send_done(r);
    } else {
        bd_res_entry *oe = find_by_id(wl, out_id);
        if (oe && oe->kind == BD_RES_OUTPUT && oe->res &&
            wl_resource_get_client(oe->res) == wl_resource_get_client(r) &&
            wl_resource_get_version(oe->res) >= WL_OUTPUT_DONE_SINCE_VERSION) {
            wl_output_send_done(oe->res);
        }
    }
}

void bd_wl_send_seat_info(uint64_t wl_h, uint64_t seat_id, uint32_t caps, const char *name) {
    bd_wl_ctx *wl = (bd_wl_ctx *)(uintptr_t)wl_h;
    struct wl_resource *r = wl ? res_of(wl, seat_id) : NULL;
    if (!r) return;
    wl_seat_send_capabilities(r, caps);
    if (wl_resource_get_version(r) >= WL_SEAT_NAME_SINCE_VERSION && name) {
        wl_seat_send_name(r, name);
    }
}

void bd_wl_send_pointer_enter(uint64_t wl_h, uint64_t ptr_id, uint32_t serial,
                              uint64_t surf_id, double sx, double sy) {
    bd_wl_ctx *wl = (bd_wl_ctx *)(uintptr_t)wl_h;
    struct wl_resource *p = wl ? res_of(wl, ptr_id) : NULL;
    struct wl_resource *s = wl ? res_of(wl, surf_id) : NULL;
    if (p && s) wl_pointer_send_enter(p, serial, s, wl_fixed_from_double(sx), wl_fixed_from_double(sy));
}

void bd_wl_send_pointer_leave(uint64_t wl_h, uint64_t ptr_id, uint32_t serial, uint64_t surf_id) {
    bd_wl_ctx *wl = (bd_wl_ctx *)(uintptr_t)wl_h;
    struct wl_resource *p = wl ? res_of(wl, ptr_id) : NULL;
    struct wl_resource *s = wl ? res_of(wl, surf_id) : NULL;
    if (p && s) wl_pointer_send_leave(p, serial, s);
}

void bd_wl_send_pointer_motion(uint64_t wl_h, uint64_t ptr_id, uint32_t time_ms, double sx, double sy) {
    bd_wl_ctx *wl = (bd_wl_ctx *)(uintptr_t)wl_h;
    struct wl_resource *p = wl ? res_of(wl, ptr_id) : NULL;
    if (p) wl_pointer_send_motion(p, time_ms, wl_fixed_from_double(sx), wl_fixed_from_double(sy));
}

void bd_wl_send_pointer_button(uint64_t wl_h, uint64_t ptr_id, uint32_t serial,
                               uint32_t time_ms, uint32_t button, uint32_t state) {
    bd_wl_ctx *wl = (bd_wl_ctx *)(uintptr_t)wl_h;
    struct wl_resource *p = wl ? res_of(wl, ptr_id) : NULL;
    if (p) wl_pointer_send_button(p, serial, time_ms, button, state);
}

void bd_wl_send_pointer_axis(uint64_t wl_h, uint64_t ptr_id, uint32_t time_ms,
                             uint32_t axis, double value, int32_t v120, uint32_t source) {
    bd_wl_ctx *wl = (bd_wl_ctx *)(uintptr_t)wl_h;
    struct wl_resource *p = wl ? res_of(wl, ptr_id) : NULL;
    if (!p) return;
    int ver = wl_resource_get_version(p);
    if (ver >= WL_POINTER_AXIS_SOURCE_SINCE_VERSION) {
        wl_pointer_send_axis_source(p, source);
    }
    if (v120 != 0) {
        if (ver >= WL_POINTER_AXIS_VALUE120_SINCE_VERSION) {
            wl_pointer_send_axis_value120(p, axis, v120);
        } else if (ver >= WL_POINTER_AXIS_DISCRETE_SINCE_VERSION) {
            wl_pointer_send_axis_discrete(p, axis, v120 / 120);
        }
    }
    wl_pointer_send_axis(p, time_ms, axis, wl_fixed_from_double(value));
}

void bd_wl_send_pointer_frame(uint64_t wl_h, uint64_t ptr_id) {
    bd_wl_ctx *wl = (bd_wl_ctx *)(uintptr_t)wl_h;
    struct wl_resource *p = wl ? res_of(wl, ptr_id) : NULL;
    if (p && wl_resource_get_version(p) >= WL_POINTER_FRAME_SINCE_VERSION) {
        wl_pointer_send_frame(p);
    }
}

void bd_wl_send_rel_pointer_motion(uint64_t wl_h, uint64_t rel_id, uint64_t utime_us,
                                   double dx, double dy, double dx_unaccel, double dy_unaccel) {
    bd_wl_ctx *wl = (bd_wl_ctx *)(uintptr_t)wl_h;
    struct wl_resource *r = wl ? res_of(wl, rel_id) : NULL;
    if (!r) return;
    zwp_relative_pointer_v1_send_relative_motion(
        r, (uint32_t)(utime_us >> 32), (uint32_t)(utime_us & 0xffffffffu),
        wl_fixed_from_double(dx), wl_fixed_from_double(dy),
        wl_fixed_from_double(dx_unaccel), wl_fixed_from_double(dy_unaccel));
}

void bd_wl_send_locked_pointer_locked(uint64_t wl_h, uint64_t lock_id) {
    bd_wl_ctx *wl = (bd_wl_ctx *)(uintptr_t)wl_h;
    struct wl_resource *r = wl ? res_of(wl, lock_id) : NULL;
    if (r) zwp_locked_pointer_v1_send_locked(r);
}

void bd_wl_send_locked_pointer_unlocked(uint64_t wl_h, uint64_t lock_id) {
    bd_wl_ctx *wl = (bd_wl_ctx *)(uintptr_t)wl_h;
    struct wl_resource *r = wl ? res_of(wl, lock_id) : NULL;
    if (r) zwp_locked_pointer_v1_send_unlocked(r);
}

void bd_wl_send_confined_pointer_confined(uint64_t wl_h, uint64_t conf_id) {
    bd_wl_ctx *wl = (bd_wl_ctx *)(uintptr_t)wl_h;
    struct wl_resource *r = wl ? res_of(wl, conf_id) : NULL;
    if (r) zwp_confined_pointer_v1_send_confined(r);
}

void bd_wl_send_confined_pointer_unconfined(uint64_t wl_h, uint64_t conf_id) {
    bd_wl_ctx *wl = (bd_wl_ctx *)(uintptr_t)wl_h;
    struct wl_resource *r = wl ? res_of(wl, conf_id) : NULL;
    if (r) zwp_confined_pointer_v1_send_unconfined(r);
}

void bd_wl_send_keyboard_keymap(uint64_t wl_h, uint64_t kbd_id, int32_t fd, uint32_t size) {
    bd_wl_ctx *wl = (bd_wl_ctx *)(uintptr_t)wl_h;
    struct wl_resource *k = wl ? res_of(wl, kbd_id) : NULL;
    if (k) wl_keyboard_send_keymap(k, WL_KEYBOARD_KEYMAP_FORMAT_XKB_V1, fd, size);
}

void bd_wl_send_keyboard_repeat_info(uint64_t wl_h, uint64_t kbd_id, int32_t rate, int32_t delay) {
    bd_wl_ctx *wl = (bd_wl_ctx *)(uintptr_t)wl_h;
    struct wl_resource *k = wl ? res_of(wl, kbd_id) : NULL;
    if (k && wl_resource_get_version(k) >= WL_KEYBOARD_REPEAT_INFO_SINCE_VERSION) {
        wl_keyboard_send_repeat_info(k, rate, delay);
    }
}

void bd_wl_send_keyboard_enter(uint64_t wl_h, uint64_t kbd_id, uint32_t serial,
                               uint64_t surf_id, const uint32_t *keys, uint32_t n_keys) {
    bd_wl_ctx *wl = (bd_wl_ctx *)(uintptr_t)wl_h;
    struct wl_resource *k = wl ? res_of(wl, kbd_id) : NULL;
    struct wl_resource *s = wl ? res_of(wl, surf_id) : NULL;
    if (!k || !s) return;
    struct wl_array arr;
    wl_array_init(&arr);
    if (keys && n_keys > 0) {
        void *p = wl_array_add(&arr, (size_t)n_keys * sizeof(uint32_t));
        if (p) memcpy(p, keys, (size_t)n_keys * sizeof(uint32_t));
    }
    wl_keyboard_send_enter(k, serial, s, &arr);
    wl_array_release(&arr);
}

void bd_wl_send_keyboard_leave(uint64_t wl_h, uint64_t kbd_id, uint32_t serial, uint64_t surf_id) {
    bd_wl_ctx *wl = (bd_wl_ctx *)(uintptr_t)wl_h;
    struct wl_resource *k = wl ? res_of(wl, kbd_id) : NULL;
    struct wl_resource *s = wl ? res_of(wl, surf_id) : NULL;
    if (k && s) wl_keyboard_send_leave(k, serial, s);
}

void bd_wl_send_keyboard_key(uint64_t wl_h, uint64_t kbd_id, uint32_t serial,
                             uint32_t time_ms, uint32_t key, uint32_t state) {
    bd_wl_ctx *wl = (bd_wl_ctx *)(uintptr_t)wl_h;
    struct wl_resource *k = wl ? res_of(wl, kbd_id) : NULL;
    if (k) wl_keyboard_send_key(k, serial, time_ms, key, state);
}

void bd_wl_send_keyboard_modifiers(uint64_t wl_h, uint64_t kbd_id, uint32_t serial,
                                   uint32_t depressed, uint32_t latched,
                                   uint32_t locked, uint32_t group) {
    bd_wl_ctx *wl = (bd_wl_ctx *)(uintptr_t)wl_h;
    struct wl_resource *k = wl ? res_of(wl, kbd_id) : NULL;
    if (k) wl_keyboard_send_modifiers(k, serial, depressed, latched, locked, group);
}

void bd_wl_send_data_offer_offer(uint64_t wl_h, uint64_t offer_id, const char *mime) {
    bd_wl_ctx *wl = (bd_wl_ctx *)(uintptr_t)wl_h;
    struct wl_resource *r = wl ? res_of(wl, offer_id) : NULL;
    if (r && mime) wl_data_offer_send_offer(r, mime);
}

void bd_wl_send_data_device_data_offer(uint64_t wl_h, uint64_t dev_id, uint64_t offer_id) {
    bd_wl_ctx *wl = (bd_wl_ctx *)(uintptr_t)wl_h;
    struct wl_resource *d = wl ? res_of(wl, dev_id) : NULL;
    struct wl_resource *o = wl ? res_of(wl, offer_id) : NULL;
    if (d && o) wl_data_device_send_data_offer(d, o);
}

void bd_wl_send_data_device_selection(uint64_t wl_h, uint64_t dev_id, uint64_t offer_id) {
    bd_wl_ctx *wl = (bd_wl_ctx *)(uintptr_t)wl_h;
    struct wl_resource *d = wl ? res_of(wl, dev_id) : NULL;
    struct wl_resource *o = (wl && offer_id) ? res_of(wl, offer_id) : NULL;
    if (d) wl_data_device_send_selection(d, o);
}

void bd_wl_send_data_source_send(uint64_t wl_h, uint64_t src_id, const char *mime, int32_t fd) {
    bd_wl_ctx *wl = (bd_wl_ctx *)(uintptr_t)wl_h;
    struct wl_resource *s = wl ? res_of(wl, src_id) : NULL;
    if (s && mime) wl_data_source_send_send(s, mime, fd);
}

void bd_wl_send_data_source_cancelled(uint64_t wl_h, uint64_t src_id) {
    bd_wl_ctx *wl = (bd_wl_ctx *)(uintptr_t)wl_h;
    struct wl_resource *s = wl ? res_of(wl, src_id) : NULL;
    if (s) wl_data_source_send_cancelled(s);
}

void bd_wl_send_xdg_toplevel_configure(uint64_t wl_h, uint64_t tl_id,
                                       int32_t width, int32_t height,
                                       const uint32_t *states, uint32_t n_states) {
    bd_wl_ctx *wl = (bd_wl_ctx *)(uintptr_t)wl_h;
    struct wl_resource *tl = wl ? res_of(wl, tl_id) : NULL;
    if (!tl) return;
    struct wl_array arr;
    wl_array_init(&arr);
    if (states && n_states > 0) {
        void *p = wl_array_add(&arr, (size_t)n_states * sizeof(uint32_t));
        if (p) memcpy(p, states, (size_t)n_states * sizeof(uint32_t));
    }
    xdg_toplevel_send_configure(tl, width, height, &arr);
    wl_array_release(&arr);
}

void bd_wl_send_xdg_toplevel_close(uint64_t wl_h, uint64_t tl_id) {
    bd_wl_ctx *wl = (bd_wl_ctx *)(uintptr_t)wl_h;
    struct wl_resource *tl = wl ? res_of(wl, tl_id) : NULL;
    if (tl) xdg_toplevel_send_close(tl);
}

void bd_wl_send_xdg_popup_configure(uint64_t wl_h, uint64_t pop_id,
                                    int32_t x, int32_t y, int32_t width, int32_t height) {
    bd_wl_ctx *wl = (bd_wl_ctx *)(uintptr_t)wl_h;
    struct wl_resource *p = wl ? res_of(wl, pop_id) : NULL;
    if (p) xdg_popup_send_configure(p, x, y, width, height);
}

void bd_wl_send_xdg_popup_repositioned(uint64_t wl_h, uint64_t pop_id, uint32_t token) {
    bd_wl_ctx *wl = (bd_wl_ctx *)(uintptr_t)wl_h;
    struct wl_resource *p = wl ? res_of(wl, pop_id) : NULL;
    if (p && wl_resource_get_version(p) >= XDG_POPUP_REPOSITIONED_SINCE_VERSION) {
        xdg_popup_send_repositioned(p, token);
    }
}

void bd_wl_send_xdg_surface_configure(uint64_t wl_h, uint64_t xs_id, uint32_t serial) {
    bd_wl_ctx *wl = (bd_wl_ctx *)(uintptr_t)wl_h;
    struct wl_resource *xs = wl ? res_of(wl, xs_id) : NULL;
    if (xs) xdg_surface_send_configure(xs, serial);
}

void bd_wl_send_dmabuf_modifier(uint64_t wl_h, uint64_t dmabuf_id, uint32_t format, uint64_t modifier) {
    bd_wl_ctx *wl = (bd_wl_ctx *)(uintptr_t)wl_h;
    struct wl_resource *r = wl ? res_of(wl, dmabuf_id) : NULL;
    if (!r) return;
    int ver = wl_resource_get_version(r);
    if (ver >= 4) return;
    if (ver >= ZWP_LINUX_DMABUF_V1_MODIFIER_SINCE_VERSION) {
        zwp_linux_dmabuf_v1_send_modifier(r, format, (uint32_t)(modifier >> 32), (uint32_t)(modifier & 0xffffffffu));
    } else {
        zwp_linux_dmabuf_v1_send_format(r, format);
    }
}

void bd_wl_send_dmabuf_feedback(uint64_t wl_h, uint64_t fb_id, uint64_t main_dev_id,
                                int32_t table_fd, uint32_t table_size,
                                const uint16_t *indices, uint32_t n_indices) {
    bd_wl_ctx *wl = (bd_wl_ctx *)(uintptr_t)wl_h;
    struct wl_resource *r = wl ? res_of(wl, fb_id) : NULL;
    if (!r) return;
    dev_t dev = (dev_t)main_dev_id;
    struct wl_array dev_arr;
    wl_array_init(&dev_arr);
    void *dp = wl_array_add(&dev_arr, sizeof(dev));
    if (dp) memcpy(dp, &dev, sizeof(dev));

    struct wl_array idx_arr;
    wl_array_init(&idx_arr);
    if (indices && n_indices > 0) {
        void *ip = wl_array_add(&idx_arr, (size_t)n_indices * sizeof(uint16_t));
        if (ip) memcpy(ip, indices, (size_t)n_indices * sizeof(uint16_t));
    }

    zwp_linux_dmabuf_feedback_v1_send_format_table(r, table_fd, table_size);
    zwp_linux_dmabuf_feedback_v1_send_main_device(r, &dev_arr);
    zwp_linux_dmabuf_feedback_v1_send_tranche_target_device(r, &dev_arr);
    zwp_linux_dmabuf_feedback_v1_send_tranche_flags(r, 0);
    zwp_linux_dmabuf_feedback_v1_send_tranche_formats(r, &idx_arr);
    zwp_linux_dmabuf_feedback_v1_send_tranche_done(r);
    zwp_linux_dmabuf_feedback_v1_send_done(r);

    wl_array_release(&dev_arr);
    wl_array_release(&idx_arr);
}

void bd_wl_send_dmabuf_params_created(uint64_t wl_h, uint64_t params_id, uint64_t buf_id) {
    bd_wl_ctx *wl = (bd_wl_ctx *)(uintptr_t)wl_h;
    struct wl_resource *p = wl ? res_of(wl, params_id) : NULL;
    struct wl_resource *b = wl ? res_of(wl, buf_id) : NULL;
    if (p && b) zwp_linux_buffer_params_v1_send_created(p, b);
}

void bd_wl_send_dmabuf_params_failed(uint64_t wl_h, uint64_t params_id) {
    bd_wl_ctx *wl = (bd_wl_ctx *)(uintptr_t)wl_h;
    struct wl_resource *p = wl ? res_of(wl, params_id) : NULL;
    if (p) zwp_linux_buffer_params_v1_send_failed(p);
}

void bd_wl_send_text_input_enter(uint64_t wl_h, uint64_t ti_id, uint64_t surf_id) {
    bd_wl_ctx *wl = (bd_wl_ctx *)(uintptr_t)wl_h;
    struct wl_resource *t = wl ? res_of(wl, ti_id) : NULL;
    struct wl_resource *s = wl ? res_of(wl, surf_id) : NULL;
    if (t && s) zwp_text_input_v3_send_enter(t, s);
}

void bd_wl_send_text_input_leave(uint64_t wl_h, uint64_t ti_id, uint64_t surf_id) {
    bd_wl_ctx *wl = (bd_wl_ctx *)(uintptr_t)wl_h;
    struct wl_resource *t = wl ? res_of(wl, ti_id) : NULL;
    struct wl_resource *s = wl ? res_of(wl, surf_id) : NULL;
    if (t && s) zwp_text_input_v3_send_leave(t, s);
}

void bd_wl_send_text_input_done(uint64_t wl_h, uint64_t ti_id, uint32_t serial) {
    bd_wl_ctx *wl = (bd_wl_ctx *)(uintptr_t)wl_h;
    struct wl_resource *t = wl ? res_of(wl, ti_id) : NULL;
    if (t) zwp_text_input_v3_send_done(t, serial);
}
