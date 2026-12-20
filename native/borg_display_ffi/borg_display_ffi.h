#ifndef BORG_DISPLAY_FFI_H
#define BORG_DISPLAY_FFI_H

#include <stdint.h>
#include <stddef.h>

#ifdef __cplusplus
extern "C" {
#endif

/* ---- Resource kinds ---- */
enum bd_res_kind {
    BD_RES_NONE = 0,
    BD_RES_SURFACE = 1,
    BD_RES_REGION = 2,
    BD_RES_SUBSURFACE = 3,
    BD_RES_CALLBACK = 4,
    BD_RES_OUTPUT = 5,
    BD_RES_XDG_OUTPUT = 6,
    BD_RES_SEAT = 7,
    BD_RES_POINTER = 8,
    BD_RES_KEYBOARD = 9,
    BD_RES_DATA_SOURCE = 10,
    BD_RES_DATA_DEVICE = 11,
    BD_RES_DATA_OFFER = 12,
    BD_RES_XDG_WM_BASE = 13,
    BD_RES_XDG_POSITIONER = 14,
    BD_RES_XDG_SURFACE = 15,
    BD_RES_XDG_TOPLEVEL = 16,
    BD_RES_XDG_POPUP = 17,
    BD_RES_DMABUF = 18,
    BD_RES_DMABUF_PARAMS = 19,
    BD_RES_DMABUF_FEEDBACK = 20,
    BD_RES_DMABUF_BUFFER = 21,
    BD_RES_VIEWPORT = 22,
    BD_RES_REL_POINTER = 23,
    BD_RES_LOCKED_POINTER = 24,
    BD_RES_CONFINED_POINTER = 25,
    BD_RES_TEXT_INPUT = 26,
    BD_RES_SHM_BUFFER = 27
};

/* ---- Wayland events emitted to Grail ---- */
enum bd_wl_event_kind {
    BD_EV_NONE = 0,
    BD_EV_RESOURCE_DESTROYED = 1,
    BD_EV_CLIENT_DISCONNECTED = 2,

    BD_EV_SURFACE_CREATE = 10,
    BD_EV_SURFACE_ATTACH = 11,
    BD_EV_SURFACE_OFFSET = 12,
    BD_EV_SURFACE_DAMAGE = 13,
    BD_EV_SURFACE_FRAME = 14,
    BD_EV_SURFACE_SET_OPAQUE_REGION = 15,
    BD_EV_SURFACE_SET_INPUT_REGION = 16,
    BD_EV_SURFACE_SET_BUFFER_SCALE = 17,
    BD_EV_SURFACE_SET_BUFFER_TRANSFORM = 18,
    BD_EV_SURFACE_COMMIT = 19,

    BD_EV_REGION_CREATE = 20,
    BD_EV_REGION_ADD = 21,
    BD_EV_REGION_SUBTRACT = 22,

    BD_EV_SUBSURFACE_CREATE = 30,
    BD_EV_SUBSURFACE_SET_POSITION = 31,
    BD_EV_SUBSURFACE_PLACE_ABOVE = 32,
    BD_EV_SUBSURFACE_PLACE_BELOW = 33,
    BD_EV_SUBSURFACE_SET_SYNC = 34,

    BD_EV_OUTPUT_BIND = 40,
    BD_EV_XDG_OUTPUT_CREATE = 41,

    BD_EV_SEAT_BIND = 50,
    BD_EV_SEAT_GET_POINTER = 51,
    BD_EV_SEAT_GET_KEYBOARD = 52,
    BD_EV_POINTER_SET_CURSOR = 53,

    BD_EV_DATA_SOURCE_CREATE = 60,
    BD_EV_DATA_SOURCE_OFFER = 61,
    BD_EV_DATA_DEVICE_CREATE = 62,
    BD_EV_DATA_DEVICE_SET_SELECTION = 63,
    BD_EV_DATA_OFFER_RECEIVE = 64,

    BD_EV_XDG_WM_BASE_BIND = 70,
    BD_EV_XDG_POSITIONER_CREATE = 71,
    BD_EV_XDG_POSITIONER_SET_SIZE = 72,
    BD_EV_XDG_POSITIONER_SET_ANCHOR_RECT = 73,
    BD_EV_XDG_POSITIONER_SET_ANCHOR = 74,
    BD_EV_XDG_POSITIONER_SET_GRAVITY = 75,
    BD_EV_XDG_POSITIONER_SET_CONSTRAINT_ADJ = 76,
    BD_EV_XDG_POSITIONER_SET_OFFSET = 77,
    BD_EV_XDG_SURFACE_CREATE = 78,
    BD_EV_XDG_SURFACE_SET_GEOMETRY = 79,
    BD_EV_XDG_SURFACE_ACK_CONFIGURE = 80,
    BD_EV_XDG_TOPLEVEL_CREATE = 81,
    BD_EV_XDG_TOPLEVEL_SET_PARENT = 82,
    BD_EV_XDG_TOPLEVEL_SET_TITLE = 83,
    BD_EV_XDG_TOPLEVEL_SET_APP_ID = 84,
    BD_EV_XDG_TOPLEVEL_SET_FULLSCREEN = 85,
    BD_EV_XDG_POPUP_CREATE = 86,
    BD_EV_XDG_POPUP_REPOSITION = 87,

    BD_EV_DMABUF_BIND = 90,
    BD_EV_DMABUF_GET_FEEDBACK = 91,
    BD_EV_DMABUF_PARAMS_CREATE = 92,
    BD_EV_DMABUF_PARAMS_ADD = 93,
    BD_EV_DMABUF_PARAMS_CREATE_BUF = 94,

    BD_EV_VIEWPORT_CREATE = 100,
    BD_EV_VIEWPORT_SET_SOURCE = 101,
    BD_EV_VIEWPORT_SET_DESTINATION = 102,

    BD_EV_REL_POINTER_CREATE = 110,

    BD_EV_PTR_CONSTRAINT_CREATE = 120,
    BD_EV_PTR_CONSTRAINT_SET_REGION = 121,
    BD_EV_PTR_CONSTRAINT_SET_HINT = 122,

    BD_EV_TEXT_INPUT_CREATE = 130,
    BD_EV_TEXT_INPUT_COMMIT = 131,

    BD_EV_BUFFER_DESTROYED = 140
};

typedef struct bd_wl_event {
    uint64_t res;
    uint64_t arg_res;
    uint64_t arg_res2;
    uint64_t arg_res3;
    uint64_t client;
    uint64_t u64_0;
    const void *ptr;    /* heap buffer for shm pixels or text; freed by bd_wl_event_release */
    uint64_t ptr_len;
    double   f0;
    double   f1;
    double   f2;
    double   f3;
    int32_t  kind;
    int32_t  res_kind;
    int32_t  i0;
    int32_t  i1;
    int32_t  i2;
    int32_t  i3;
    uint32_t u0;
    uint32_t u1;
    uint32_t u2;
    uint32_t u3;
} bd_wl_event;

typedef struct bd_egl_device_info {
    uint64_t egl_device;
    uint64_t dev_id;
    int32_t  is_software;
    int32_t  has_render_node;
    char     render_node[256];
} bd_egl_device_info;

typedef struct bd_gpu_info {
    uint64_t gpu;
    int32_t  has_robust_context;
    int32_t  has_reset_probe;
    uint32_t dmabuf_format_count;
    uint32_t pad;
    char     gl_renderer[256];
} bd_gpu_info;

typedef struct bd_dmabuf_planes {
    int32_t  fds[4];
    uint32_t offsets[4];
    uint32_t strides[4];
    uint64_t modifiers[4];
} bd_dmabuf_planes;

/* ---- GPU / EGL / GLES2 / DRM helpers ---- */
int32_t bd_egl_enumerate_devices(bd_egl_device_info *out_devs, int32_t max_devs);
int32_t bd_egl_device_count(void);
int32_t bd_egl_device_get(int32_t idx, bd_egl_device_info *out_dev);
int32_t bd_drm_render_node_dev_id(const char *path, uint64_t *out_dev_id);
int32_t bd_gpu_create(uint64_t egl_device, bd_gpu_info *out_info, char *err_buf, size_t err_cap);
void    bd_gpu_destroy(uint64_t gpu);

/* Returns 0 (no reset), >0 (GL reset status e.g. 0x8255), or -1 (probe failure). */
int64_t bd_gpu_reset_status(uint64_t gpu);

/* Formats queried from eglQueryDmaBufFormatsEXT/ModifiersEXT. */
int32_t bd_gpu_dmabuf_format_get(uint64_t gpu, uint32_t idx, uint32_t *out_fourcc, uint64_t *out_modifier);

/* Upload wl_shm pixels (WL_SHM_FORMAT_ARGB8888=0 or XRGB8888=1) to a GL texture.
   If existing_tex != 0, updates it in place; otherwise allocates a new texture handle. */
uint64_t bd_gpu_upload_shm(uint64_t gpu, int32_t width, int32_t height, int32_t stride,
                           uint32_t wl_shm_format, const uint8_t *pixels, uint64_t existing_tex);

/* Import DMA-BUF planes into a GL texture via EGLImageKHR + glEGLImageTargetTexture2DOES. */
uint64_t bd_gpu_import_dmabuf(uint64_t gpu, int32_t width, int32_t height, uint32_t fourcc,
                              uint32_t flags, int32_t num_planes,
                              const bd_dmabuf_planes *planes);

void bd_gpu_destroy_texture(uint64_t gpu, uint64_t tex_handle);

/* Offscreen FBO rendering & readback. */
int32_t bd_gpu_render_begin(uint64_t gpu, int32_t width, int32_t height,
                            float r, float g, float b, float a);
void    bd_gpu_render_tex(uint64_t gpu, uint64_t tex_handle,
                          float src_x, float src_y, float src_w, float src_h,
                          float tex_w, float tex_h,
                          float dst_x, float dst_y, float dst_w, float dst_h,
                          int32_t y_invert, int32_t opaque);
void    bd_gpu_render_solid(uint64_t gpu,
                            float dst_x, float dst_y, float dst_w, float dst_h,
                            float r, float g, float b, float a);
int32_t bd_gpu_render_end_readback(uint64_t gpu, int32_t width, int32_t height,
                                   uint8_t *out_rgba, size_t out_len);

/* ---- Wayland server FFI shim ---- */
uint64_t bd_wl_create(int32_t enable_dmabuf, char *err_buf, size_t err_cap);
void     bd_wl_destroy(uint64_t wl);
int32_t  bd_wl_add_socket(uint64_t wl, const char *socket_name, char *err_buf, size_t err_cap);
int32_t  bd_wl_get_fd(uint64_t wl);
int32_t  bd_wl_dispatch(uint64_t wl, int32_t timeout_ms);
void     bd_wl_flush_clients(uint64_t wl);
uint32_t bd_wl_next_serial(uint64_t wl);

/* Event queue access (events popped after bd_wl_dispatch). */
int32_t bd_wl_pop_event(uint64_t wl, bd_wl_event *out_ev);
void    bd_wl_event_release(bd_wl_event *ev);

/* Query registered global info (for unit tests e.g. zwp_text_input_manager_v3). */
int32_t bd_wl_has_global(uint64_t wl, const char *iface_name, uint32_t *out_version);

/* Server-created resources (dmabuf buffer for non-immed create, data_offer for clipboard). */
uint64_t bd_wl_create_dmabuf_buffer(uint64_t wl, uint64_t params_res);
uint64_t bd_wl_create_data_offer(uint64_t wl, uint64_t data_device_res);
void     bd_wl_destroy_resource(uint64_t wl, uint64_t res);
void     bd_wl_post_error(uint64_t wl, uint64_t res, uint32_t code, const char *msg);

/* Non-variadic Wayland event senders (all safe no-ops if handle is already destroyed). */
void bd_wl_send_callback_done(uint64_t wl, uint64_t cb_res, uint32_t data);
void bd_wl_send_buffer_release(uint64_t wl, uint64_t buf_res);
void bd_wl_send_surface_enter(uint64_t wl, uint64_t surf_res, uint64_t output_res);
void bd_wl_send_surface_leave(uint64_t wl, uint64_t surf_res, uint64_t output_res);

void bd_wl_send_output_info(uint64_t wl, uint64_t output_res,
                            int32_t width, int32_t height, int32_t refresh_mhz,
                            const char *make, const char *model, const char *name);
void bd_wl_send_xdg_output_info(uint64_t wl, uint64_t xdg_out_res, uint64_t output_res,
                                int32_t x, int32_t y, int32_t width, int32_t height,
                                const char *name, const char *description);

void bd_wl_send_seat_info(uint64_t wl, uint64_t seat_res, uint32_t caps, const char *name);

void bd_wl_send_pointer_enter(uint64_t wl, uint64_t ptr_res, uint32_t serial,
                              uint64_t surf_res, double sx, double sy);
void bd_wl_send_pointer_leave(uint64_t wl, uint64_t ptr_res, uint32_t serial, uint64_t surf_res);
void bd_wl_send_pointer_motion(uint64_t wl, uint64_t ptr_res, uint32_t time_ms, double sx, double sy);
void bd_wl_send_pointer_button(uint64_t wl, uint64_t ptr_res, uint32_t serial,
                               uint32_t time_ms, uint32_t button, uint32_t state);
void bd_wl_send_pointer_axis(uint64_t wl, uint64_t ptr_res, uint32_t time_ms,
                             uint32_t axis, double value, int32_t v120, uint32_t source);
void bd_wl_send_pointer_frame(uint64_t wl, uint64_t ptr_res);

void bd_wl_send_rel_pointer_motion(uint64_t wl, uint64_t rel_res, uint64_t utime_us,
                                   double dx, double dy, double dx_unaccel, double dy_unaccel);
void bd_wl_send_locked_pointer_locked(uint64_t wl, uint64_t lock_res);
void bd_wl_send_locked_pointer_unlocked(uint64_t wl, uint64_t lock_res);
void bd_wl_send_confined_pointer_confined(uint64_t wl, uint64_t conf_res);
void bd_wl_send_confined_pointer_unconfined(uint64_t wl, uint64_t conf_res);

void bd_wl_send_keyboard_keymap(uint64_t wl, uint64_t kbd_res, int32_t fd, uint32_t size);
void bd_wl_send_keyboard_repeat_info(uint64_t wl, uint64_t kbd_res, int32_t rate, int32_t delay);
void bd_wl_send_keyboard_enter(uint64_t wl, uint64_t kbd_res, uint32_t serial,
                               uint64_t surf_res, const uint32_t *keys, uint32_t n_keys);
void bd_wl_send_keyboard_leave(uint64_t wl, uint64_t kbd_res, uint32_t serial, uint64_t surf_res);
void bd_wl_send_keyboard_key(uint64_t wl, uint64_t kbd_res, uint32_t serial,
                             uint32_t time_ms, uint32_t key, uint32_t state);
void bd_wl_send_keyboard_modifiers(uint64_t wl, uint64_t kbd_res, uint32_t serial,
                                   uint32_t depressed, uint32_t latched,
                                   uint32_t locked, uint32_t group);

void bd_wl_send_data_offer_offer(uint64_t wl, uint64_t offer_res, const char *mime_type);
void bd_wl_send_data_device_data_offer(uint64_t wl, uint64_t dev_res, uint64_t offer_res);
void bd_wl_send_data_device_selection(uint64_t wl, uint64_t dev_res, uint64_t offer_res);
void bd_wl_send_data_source_send(uint64_t wl, uint64_t src_res, const char *mime_type, int32_t fd);
void bd_wl_send_data_source_cancelled(uint64_t wl, uint64_t src_res);

void bd_wl_send_xdg_toplevel_configure(uint64_t wl, uint64_t toplevel_res,
                                       int32_t width, int32_t height,
                                       const uint32_t *states, uint32_t n_states);
void bd_wl_send_xdg_toplevel_close(uint64_t wl, uint64_t toplevel_res);
void bd_wl_send_xdg_popup_configure(uint64_t wl, uint64_t popup_res,
                                    int32_t x, int32_t y, int32_t width, int32_t height);
void bd_wl_send_xdg_popup_repositioned(uint64_t wl, uint64_t popup_res, uint32_t token);
void bd_wl_send_xdg_surface_configure(uint64_t wl, uint64_t xdg_surf_res, uint32_t serial);

void bd_wl_send_dmabuf_modifier(uint64_t wl, uint64_t dmabuf_res, uint32_t format, uint64_t modifier);
void bd_wl_send_dmabuf_feedback(uint64_t wl, uint64_t fb_res, uint64_t main_dev_id,
                                int32_t table_fd, uint32_t table_size,
                                const uint16_t *indices, uint32_t n_indices);
void bd_wl_send_dmabuf_params_created(uint64_t wl, uint64_t params_res, uint64_t buf_res);
void bd_wl_send_dmabuf_params_failed(uint64_t wl, uint64_t params_res);

void bd_wl_send_text_input_enter(uint64_t wl, uint64_t ti_res, uint64_t surf_res);
void bd_wl_send_text_input_leave(uint64_t wl, uint64_t ti_res, uint64_t surf_res);
void bd_wl_send_text_input_done(uint64_t wl, uint64_t ti_res, uint32_t serial);

#ifdef __cplusplus
}
#endif

#endif /* BORG_DISPLAY_FFI_H */
