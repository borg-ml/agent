#define _GNU_SOURCE
#include "borg_display_ffi.h"

#include <assert.h>
#include <errno.h>
#include <fcntl.h>
#include <png.h>
#include <poll.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <unistd.h>

#include <wayland-client.h>
#include "xdg-shell-client-protocol.h"
#include "xdg-output-unstable-v1-client-protocol.h"
#include "relative-pointer-unstable-v1-client-protocol.h"
#include "pointer-constraints-unstable-v1-client-protocol.h"
#include "text-input-unstable-v3-client-protocol.h"

#define CHECK(cond, msg) do { \
    if (!(cond)) { \
        fprintf(stderr, "FAIL (%s:%d): %s\n", __FILE__, __LINE__, (msg)); \
        exit(1); \
    } \
} while (0)

/* ---- 1. Direct C FFI shim tests (Wayland globals + EGL/GLES2 render/readback) ---- */
static void test_ffi_globals_and_gpu(void) {
    char err[256] = {0};
    uint64_t wl = bd_wl_create(0, err, sizeof(err));
    CHECK(wl != 0, err[0] ? err : "bd_wl_create failed");
    uint32_t ver = 0;
    CHECK(bd_wl_has_global(wl, "zwp_text_input_manager_v3", &ver) == 1, "missing text_input_v3");
    CHECK(ver == 1, "text_input_v3 version must be 1");
    CHECK(bd_wl_has_global(wl, "xdg_wm_base", &ver) == 1, "missing xdg_wm_base");
    CHECK(bd_wl_has_global(wl, "zwp_relative_pointer_manager_v1", &ver) == 1, "missing rel_ptr");
    CHECK(bd_wl_has_global(wl, "zwp_pointer_constraints_v1", &ver) == 1, "missing ptr_const");
    CHECK(bd_wl_has_global(wl, "wp_viewporter", &ver) == 1, "missing viewporter");
    CHECK(bd_wl_has_global(wl, "zxdg_output_manager_v1", &ver) == 1, "missing xdg_output");
    bd_wl_destroy(wl);

    int32_t ndevs = bd_egl_device_count();
    CHECK(ndevs > 0, "at least one EGL device must be available");
    bd_egl_device_info dev;
    memset(&dev, 0, sizeof(dev));
    CHECK(bd_egl_device_get(0, &dev) == 0, "bd_egl_device_get(0) failed");

    bd_gpu_info ginfo;
    memset(&ginfo, 0, sizeof(ginfo));
    CHECK(bd_gpu_create(dev.egl_device, &ginfo, err, sizeof(err)) == 0, err);
    CHECK(ginfo.gpu != 0, "gpu handle nonzero");
    CHECK(bd_gpu_reset_status(ginfo.gpu) == 0, "initial GPU reset status must be 0");

    /* Upload a 4x4 ARGB8888 (BGRA in LE) buffer: top half red, bottom half green. */
    uint8_t shm[4 * 4 * 4];
    for (int y = 0; y < 4; y++) {
        for (int x = 0; x < 4; x++) {
            uint8_t *p = shm + (y * 4 + x) * 4;
            if (y < 2) { p[0] = 0; p[1] = 0; p[2] = 250; p[3] = 255; }   /* R=250 */
            else       { p[0] = 0; p[1] = 240; p[2] = 0; p[3] = 255; }   /* G=240 */
        }
    }
    uint64_t tex = bd_gpu_upload_shm(ginfo.gpu, 4, 4, 16, 0, shm, 0);
    CHECK(tex != 0, "bd_gpu_upload_shm failed");

    CHECK(bd_gpu_render_begin(ginfo.gpu, 8, 8, 0.0f, 0.0f, 1.0f, 1.0f) == 0, "render_begin");
    bd_gpu_render_tex(ginfo.gpu, tex, 0.0f, 0.0f, 4.0f, 4.0f, 4.0f, 4.0f,
                      2.0f, 2.0f, 4.0f, 4.0f, 0, 0);
    uint8_t out[8 * 8 * 4];
    memset(out, 0, sizeof(out));
    CHECK(bd_gpu_render_end_readback(ginfo.gpu, 8, 8, out, sizeof(out)) == 0, "render_end");

    /* Background pixel (0,0) = blue */
    CHECK(out[0] < 10 && out[1] < 10 && out[2] > 245 && out[3] == 255, "bg pixel blue");
    /* Top of quad (3,2) = red (verifies Y-down orientation!) */
    uint8_t *top_px = out + (2 * 8 + 3) * 4;
    CHECK(top_px[0] > 235 && top_px[1] < 15 && top_px[2] < 15 && top_px[3] == 255, "quad top red");
    /* Bottom of quad (3,5) = green */
    uint8_t *bot_px = out + (5 * 8 + 3) * 4;
    CHECK(bot_px[0] < 15 && bot_px[1] > 225 && bot_px[2] < 15 && bot_px[3] == 255, "quad bottom green");

    bd_gpu_destroy_texture(ginfo.gpu, tex);
    bd_gpu_destroy(ginfo.gpu);
    printf("ffi_globals_and_gpu: ok\n");
}

/* ---- 2. Live Wayland client + control socket integration test against Grail `borg-display` ---- */

typedef struct test_client {
    struct wl_display *dpy;
    struct wl_compositor *comp;
    struct wl_shm *shm;
    struct wl_output *output;
    struct zxdg_output_manager_v1 *output_mgr;
    struct zxdg_output_manager_v1 *output_mgr_v2;
    int saw_logical_size;
    int output_ready;
    int wl_output_done_count;
    int xdg_output_done_count;
    struct wl_seat *seat;
    struct xdg_wm_base *wm_base;
    struct zwp_relative_pointer_manager_v1 *rel_mgr;
    struct zwp_pointer_constraints_v1 *const_mgr;
    struct zwp_text_input_manager_v3 *ti_mgr;

    struct wl_surface *surface;
    struct xdg_surface *xdg_surface;
    struct xdg_toplevel *toplevel;
    struct wl_pointer *pointer;
    struct wl_keyboard *keyboard;
    struct zwp_relative_pointer_v1 *rel_ptr;

    int configured;
    int cfg_w, cfg_h;
    int closed;
    int ptr_entered;
    double ptr_x, ptr_y;
    int rel_events;
    double rel_dx, rel_dy;
    int btn_presses, btn_releases;
    int axis_events;
    int keymap_count;
    int kbd_entered;
    int key_presses, key_releases;
    int saw_text_input_v3;
} test_client;

static void xdg_wm_ping(void *data, struct xdg_wm_base *wm, uint32_t serial) {
    (void)data;
    xdg_wm_base_pong(wm, serial);
}
static const struct xdg_wm_base_listener wm_listener = { .ping = xdg_wm_ping };

static void xdg_surf_cfg(void *data, struct xdg_surface *xs, uint32_t serial) {
    test_client *tc = data;
    xdg_surface_ack_configure(xs, serial);
    tc->configured = 1;
}
static const struct xdg_surface_listener xs_listener = { .configure = xdg_surf_cfg };

static void tl_cfg(void *data, struct xdg_toplevel *tl, int32_t w, int32_t h, struct wl_array *st) {
    (void)tl; (void)st;
    test_client *tc = data;
    tc->cfg_w = w; tc->cfg_h = h;
}
static void tl_close(void *data, struct xdg_toplevel *tl) {
    (void)tl;
    test_client *tc = data;
    tc->closed = 1;
}
static const struct xdg_toplevel_listener tl_listener = {
    .configure = tl_cfg,
    .close = tl_close,
};

static void ptr_enter(void *data, struct wl_pointer *p, uint32_t ser, struct wl_surface *s,
                      wl_fixed_t x, wl_fixed_t y) {
    (void)p; (void)ser; (void)s;
    test_client *tc = data;
    tc->ptr_entered = 1;
    tc->ptr_x = wl_fixed_to_double(x);
    tc->ptr_y = wl_fixed_to_double(y);
}
static void ptr_leave(void *d, struct wl_pointer *p, uint32_t ser, struct wl_surface *s) {
    (void)d; (void)p; (void)ser; (void)s;
}
static void ptr_motion(void *data, struct wl_pointer *p, uint32_t t, wl_fixed_t x, wl_fixed_t y) {
    (void)p; (void)t;
    test_client *tc = data;
    tc->ptr_x = wl_fixed_to_double(x);
    tc->ptr_y = wl_fixed_to_double(y);
}
static void ptr_button(void *data, struct wl_pointer *p, uint32_t ser, uint32_t t, uint32_t btn, uint32_t st) {
    (void)p; (void)ser; (void)t; (void)btn;
    test_client *tc = data;
    if (st == WL_POINTER_BUTTON_STATE_PRESSED) tc->btn_presses++;
    else tc->btn_releases++;
}
static void ptr_axis(void *data, struct wl_pointer *p, uint32_t t, uint32_t axis, wl_fixed_t val) {
    (void)p; (void)t; (void)axis; (void)val;
    test_client *tc = data;
    tc->axis_events++;
}
static void ptr_frame(void *d, struct wl_pointer *p) { (void)d; (void)p; }
static void ptr_axis_src(void *d, struct wl_pointer *p, uint32_t s) { (void)d; (void)p; (void)s; }
static void ptr_axis_stop(void *d, struct wl_pointer *p, uint32_t t, uint32_t a) { (void)d; (void)p; (void)t; (void)a; }
static void ptr_axis_disc(void *d, struct wl_pointer *p, uint32_t a, int32_t v) { (void)d; (void)p; (void)a; (void)v; }
static const struct wl_pointer_listener ptr_listener = {
    .enter = ptr_enter, .leave = ptr_leave, .motion = ptr_motion, .button = ptr_button,
    .axis = ptr_axis, .frame = ptr_frame, .axis_source = ptr_axis_src,
    .axis_stop = ptr_axis_stop, .axis_discrete = ptr_axis_disc,
};

static void rel_motion(void *data, struct zwp_relative_pointer_v1 *rp, uint32_t hi, uint32_t lo,
                       wl_fixed_t dx, wl_fixed_t dy, wl_fixed_t udx, wl_fixed_t udy) {
    (void)rp; (void)hi; (void)lo; (void)udx; (void)udy;
    test_client *tc = data;
    tc->rel_events++;
    tc->rel_dx += wl_fixed_to_double(dx);
    tc->rel_dy += wl_fixed_to_double(dy);
}
static const struct zwp_relative_pointer_v1_listener rel_listener = {
    .relative_motion = rel_motion,
};

static void kbd_keymap(void *data, struct wl_keyboard *k, uint32_t fmt, int32_t fd, uint32_t sz) {
    (void)k; (void)fmt; (void)sz;
    test_client *tc = data;
    tc->keymap_count++;
    if (fd >= 0) close(fd);
}
static void kbd_enter(void *data, struct wl_keyboard *k, uint32_t ser, struct wl_surface *s, struct wl_array *keys) {
    (void)k; (void)ser; (void)s; (void)keys;
    test_client *tc = data;
    tc->kbd_entered = 1;
}
static void kbd_leave(void *d, struct wl_keyboard *k, uint32_t ser, struct wl_surface *s) { (void)d; (void)k; (void)ser; (void)s; }
static void kbd_key(void *data, struct wl_keyboard *k, uint32_t ser, uint32_t t, uint32_t key, uint32_t st) {
    (void)k; (void)ser; (void)t; (void)key;
    test_client *tc = data;
    if (st == WL_KEYBOARD_KEY_STATE_PRESSED) tc->key_presses++;
    else tc->key_releases++;
}
static void kbd_mods(void *d, struct wl_keyboard *k, uint32_t s, uint32_t dep, uint32_t lat, uint32_t loc, uint32_t grp) {
    (void)d; (void)k; (void)s; (void)dep; (void)lat; (void)loc; (void)grp;
}
static void kbd_repeat(void *d, struct wl_keyboard *k, int32_t r, int32_t dl) { (void)d; (void)k; (void)r; (void)dl; }
static const struct wl_keyboard_listener kbd_listener = {
    .keymap = kbd_keymap, .enter = kbd_enter, .leave = kbd_leave,
    .key = kbd_key, .modifiers = kbd_mods, .repeat_info = kbd_repeat,
};

static int output_event(const void *impl, void *target, uint32_t opcode,
                        const struct wl_message *msg, union wl_argument *args) {
    (void)impl; (void)opcode;
    test_client *tc = wl_proxy_get_user_data(target);
    if (strcmp(msg->name, "logical_size") == 0) {
        tc->saw_logical_size = args[0].i == 320 && args[1].i == 240;
    } else if (target == tc->output && strcmp(msg->name, "done") == 0) {
        tc->wl_output_done_count++;
        if (tc->saw_logical_size) tc->output_ready = 1;
    } else if (target != tc->output && strcmp(msg->name, "done") == 0) {
        tc->xdg_output_done_count++;
    }
    return 0;
}

static void reg_global(void *data, struct wl_registry *reg, uint32_t name, const char *iface, uint32_t ver) {
    test_client *tc = data;
    if (strcmp(iface, "wl_compositor") == 0) {
        tc->comp = wl_registry_bind(reg, name, &wl_compositor_interface, ver < 4 ? ver : 4);
    } else if (strcmp(iface, "wl_shm") == 0) {
        tc->shm = wl_registry_bind(reg, name, &wl_shm_interface, 1);
    } else if (strcmp(iface, "wl_output") == 0) {
        tc->output = wl_registry_bind(reg, name, &wl_output_interface, ver < 4 ? ver : 4);
        wl_proxy_add_dispatcher((struct wl_proxy *)tc->output, output_event, NULL, tc);
    } else if (strcmp(iface, "zxdg_output_manager_v1") == 0 && ver >= 3) {
        tc->output_mgr = wl_registry_bind(reg, name, &zxdg_output_manager_v1_interface, 3);
        tc->output_mgr_v2 = wl_registry_bind(reg, name, &zxdg_output_manager_v1_interface, 2);
    } else if (strcmp(iface, "wl_seat") == 0) {
        tc->seat = wl_registry_bind(reg, name, &wl_seat_interface, ver < 5 ? ver : 5);
    } else if (strcmp(iface, "xdg_wm_base") == 0) {
        tc->wm_base = wl_registry_bind(reg, name, &xdg_wm_base_interface, ver < 2 ? ver : 2);
        xdg_wm_base_add_listener(tc->wm_base, &wm_listener, tc);
    } else if (strcmp(iface, "zwp_relative_pointer_manager_v1") == 0) {
        tc->rel_mgr = wl_registry_bind(reg, name, &zwp_relative_pointer_manager_v1_interface, 1);
    } else if (strcmp(iface, "zwp_pointer_constraints_v1") == 0) {
        tc->const_mgr = wl_registry_bind(reg, name, &zwp_pointer_constraints_v1_interface, 1);
    } else if (strcmp(iface, "zwp_text_input_manager_v3") == 0) {
        tc->saw_text_input_v3 = (ver == 1);
        tc->ti_mgr = wl_registry_bind(reg, name, &zwp_text_input_manager_v3_interface, 1);
    }
}
static void reg_remove(void *d, struct wl_registry *r, uint32_t n) { (void)d; (void)r; (void)n; }
static const struct wl_registry_listener reg_listener = {
    .global = reg_global, .global_remove = reg_remove,
};

static int read_line_fd(int fd, char *buf, size_t cap, int timeout_ms) {
    size_t len = 0;
    while (len + 1 < cap) {
        struct pollfd pfd = { .fd = fd, .events = POLLIN };
        int pr = poll(&pfd, 1, timeout_ms);
        if (pr <= 0) return -1;
        char ch = 0;
        ssize_t n = read(fd, &ch, 1);
        if (n <= 0) return -1;
        if (ch == '\n') break;
        buf[len++] = ch;
    }
    buf[len] = '\0';
    return (int)len;
}

static void ctrl_call(int fd, const char *req, char *resp, size_t resp_cap) {
    size_t n = strlen(req);
    CHECK(write(fd, req, n) == (ssize_t)n, "control write req");
    CHECK(write(fd, "\n", 1) == 1, "control write nl");
    CHECK(read_line_fd(fd, resp, resp_cap, 5000) > 0, "control read resp");
}

static uint8_t *read_png_rgba(const char *path, int *out_w, int *out_h) {
    FILE *fp = fopen(path, "rb");
    CHECK(fp != NULL, "fopen png");
    png_structp png = png_create_read_struct(PNG_LIBPNG_VER_STRING, NULL, NULL, NULL);
    png_infop info = png_create_info_struct(png);
    CHECK(png && info, "png read struct");
    CHECK(setjmp(png_jmpbuf(png)) == 0, "png read jmp");
    png_init_io(png, fp);
    png_read_info(png, info);
    int w = (int)png_get_image_width(png, info);
    int h = (int)png_get_image_height(png, info);
    png_byte color = png_get_color_type(png, info);
    png_byte depth = png_get_bit_depth(png, info);
    if (depth == 16) png_set_strip_16(png);
    if (color == PNG_COLOR_TYPE_PALETTE) png_set_palette_to_rgb(png);
    if (color == PNG_COLOR_TYPE_RGB) png_set_filler(png, 0xff, PNG_FILLER_AFTER);
    png_read_update_info(png, info);
    uint8_t *rgba = malloc((size_t)w * (size_t)h * 4);
    png_bytep *rows = malloc((size_t)h * sizeof(png_bytep));
    for (int y = 0; y < h; y++) rows[y] = rgba + (size_t)y * (size_t)w * 4;
    png_read_image(png, rows);
    free(rows);
    png_destroy_read_struct(&png, &info, NULL);
    fclose(fp);
    *out_w = w;
    *out_h = h;
    return rgba;
}

static void pump_client(struct wl_display *dpy, int rounds) {
    for (int i = 0; i < rounds; i++) {
        wl_display_roundtrip(dpy);
    }
}

static void test_live_compositor(void) {
    const char *bin = getenv("BORG_DISPLAY_BIN");
    char fallback[512];
    if (!bin || !bin[0]) {
        snprintf(fallback, sizeof(fallback), "../../borg/build/borg-display");
        if (access(fallback, X_OK) == 0) bin = fallback;
    }
    if (!bin || access(bin, X_OK) != 0) {
        printf("live_compositor: skipped (set BORG_DISPLAY_BIN to run)\n");
        return;
    }

    char tmpdir[] = "/tmp/bd-test-XXXXXX";
    CHECK(mkdtemp(tmpdir) != NULL, "mkdtemp");
    setenv("XDG_RUNTIME_DIR", tmpdir, 1);

    char ctrl_path[96];
    snprintf(ctrl_path, sizeof(ctrl_path), "%s/control", tmpdir);
    const char *sock_name = "borg-private-test";

    int pipefd[2];
    CHECK(pipe(pipefd) == 0, "pipe");
    pid_t pid = fork();
    CHECK(pid >= 0, "fork");
    if (pid == 0) {
        close(pipefd[0]);
        dup2(pipefd[1], STDOUT_FILENO);
        close(pipefd[1]);
        execl(bin, "borg-display", "--socket", sock_name, "--control", ctrl_path, "--size", "320x240", (char *)NULL);
        _exit(127);
    }
    close(pipefd[1]);

    char ready[4096];
    CHECK(read_line_fd(pipefd[0], ready, sizeof(ready), 5000) > 0, "read readiness JSON");
    close(pipefd[0]);
    CHECK(strstr(ready, "\"ready\":true") != NULL, "ready:true in stdout");
    CHECK(strstr(ready, "\"width\":320") != NULL && strstr(ready, "\"height\":240") != NULL, "320x240 in ready");

    /* Check control socket mode == 0600 */
    struct stat st;
    CHECK(stat(ctrl_path, &st) == 0, "stat control socket");
    CHECK((st.st_mode & 0777) == 0600, "control socket must be 0600");

    /* Connect owner control socket */
    int cfd = socket(AF_UNIX, SOCK_STREAM, 0);
    CHECK(cfd >= 0, "socket");
    struct sockaddr_un addr;
    memset(&addr, 0, sizeof(addr));
    addr.sun_family = AF_UNIX;
    snprintf(addr.sun_path, sizeof(addr.sun_path), "%s", ctrl_path);
    CHECK(connect(cfd, (struct sockaddr *)&addr, sizeof(addr)) == 0, "connect control");

    char resp[8192];
    ctrl_call(cfd, "{\"op\":\"info\"}", resp, sizeof(resp));
    CHECK(strstr(resp, "\"ok\":true") != NULL && strstr(resp, "\"renderer_lost\":false") != NULL, "info ok");

    /* Connect real wayland-client */
    test_client tc;
    memset(&tc, 0, sizeof(tc));
    tc.dpy = wl_display_connect(sock_name);
    CHECK(tc.dpy != NULL, "wl_display_connect");
    struct wl_registry *reg = wl_display_get_registry(tc.dpy);
    wl_registry_add_listener(reg, &reg_listener, &tc);
    pump_client(tc.dpy, 2);
    CHECK(tc.comp && tc.shm && tc.seat && tc.wm_base, "core globals bound");
    CHECK(tc.saw_text_input_v3 == 1, "client saw zwp_text_input_manager_v3 v1");
    CHECK(tc.rel_mgr && tc.const_mgr, "relative_pointer & pointer_constraints bound");

    CHECK(tc.output && tc.output_mgr && tc.output_mgr_v2, "wl_output and xdg-output v3/v2 bound");
    CHECK(tc.wl_output_done_count == 1, "initial wl_output.done on bind");
    struct zxdg_output_v1 *xdg_output = zxdg_output_manager_v1_get_xdg_output(tc.output_mgr, tc.output);
    wl_proxy_add_dispatcher((struct wl_proxy *)xdg_output, output_event, NULL, &tc);
    pump_client(tc.dpy, 2);
    CHECK(tc.output_ready && tc.wl_output_done_count == 2 && tc.xdg_output_done_count == 0,
          "wl_output.done (not xdg_output.done) after xdg-output v3 logical size");
    struct zxdg_output_v1 *xdg_output_v2 = zxdg_output_manager_v1_get_xdg_output(tc.output_mgr_v2, tc.output);
    wl_proxy_add_dispatcher((struct wl_proxy *)xdg_output_v2, output_event, NULL, &tc);
    pump_client(tc.dpy, 2);
    CHECK(tc.xdg_output_done_count == 1 && tc.wl_output_done_count == 2,
          "xdg_output.done (not wl_output.done) for xdg-output v2");

    tc.pointer = wl_seat_get_pointer(tc.seat);
    wl_pointer_add_listener(tc.pointer, &ptr_listener, &tc);
    tc.rel_ptr = zwp_relative_pointer_manager_v1_get_relative_pointer(tc.rel_mgr, tc.pointer);
    zwp_relative_pointer_v1_add_listener(tc.rel_ptr, &rel_listener, &tc);
    tc.keyboard = wl_seat_get_keyboard(tc.seat);
    wl_keyboard_add_listener(tc.keyboard, &kbd_listener, &tc);

    tc.surface = wl_compositor_create_surface(tc.comp);
    tc.xdg_surface = xdg_wm_base_get_xdg_surface(tc.wm_base, tc.surface);
    xdg_surface_add_listener(tc.xdg_surface, &xs_listener, &tc);
    tc.toplevel = xdg_surface_get_toplevel(tc.xdg_surface);
    xdg_toplevel_add_listener(tc.toplevel, &tl_listener, &tc);
    xdg_toplevel_set_title(tc.toplevel, "Borg Test App");
    xdg_toplevel_set_app_id(tc.toplevel, "borg.test");
    wl_surface_commit(tc.surface);
    pump_client(tc.dpy, 3);
    CHECK(tc.configured == 1 && tc.cfg_w == 320 && tc.cfg_h == 240, "initial maximized configure 320x240");
    CHECK(tc.keymap_count >= 1 && tc.kbd_entered == 1, "keyboard keymap & enter delivered");

    /* Create a 160x120 wl_shm dialog-sized buffer (top-left red, bottom-right green) -> gets centered at (80, 60)! */
    int bw = 160, bh = 120, stride = bw * 4;
    size_t bsize = (size_t)stride * (size_t)bh;
    int mfd = memfd_create("test-shm", MFD_CLOEXEC);
    CHECK(mfd >= 0 && ftruncate(mfd, (off_t)bsize) == 0, "shm memfd");
    uint8_t *pixels = mmap(NULL, bsize, PROT_READ | PROT_WRITE, MAP_SHARED, mfd, 0);
    CHECK(pixels != MAP_FAILED, "mmap shm");
    for (int y = 0; y < bh; y++) {
        for (int x = 0; x < bw; x++) {
            uint8_t *p = pixels + (size_t)y * (size_t)stride + (size_t)x * 4;
            if (x < bw / 2 && y < bh / 2) { p[0] = 0; p[1] = 0; p[2] = 240; p[3] = 255; }   /* red */
            else if (x >= bw / 2 && y >= bh / 2) { p[0] = 0; p[1] = 230; p[2] = 0; p[3] = 255; } /* green */
            else { p[0] = 200; p[1] = 200; p[2] = 200; p[3] = 255; }
        }
    }
    struct wl_shm_pool *pool = wl_shm_create_pool(tc.shm, mfd, (int32_t)bsize);
    struct wl_buffer *buf = wl_shm_pool_create_buffer(pool, 0, bw, bh, stride, WL_SHM_FORMAT_XRGB8888);
    wl_surface_attach(tc.surface, buf, 0, 0);
    wl_surface_commit(tc.surface);
    pump_client(tc.dpy, 2);

    /* Test `windows` & `focus` */
    ctrl_call(cfd, "{\"op\":\"windows\"}", resp, sizeof(resp));
    CHECK(strstr(resp, "\"title\":\"Borg Test App\"") != NULL, "windows title");
    CHECK(strstr(resp, "\"app_id\":\"borg.test\"") != NULL, "windows app_id");
    CHECK(strstr(resp, "\"x\":80") != NULL && strstr(resp, "\"y\":60") != NULL, "window centered at (80,60)");
    CHECK(strstr(resp, "\"width\":160") != NULL && strstr(resp, "\"height\":120") != NULL, "window 160x120");
    CHECK(strstr(resp, "\"focused\":true") != NULL, "window focused");

    ctrl_call(cfd, "{\"op\":\"focus\",\"window\":1}", resp, sizeof(resp));
    CHECK(strstr(resp, "\"focused\":1") != NULL, "focus ok");

    /* Test `pointer_move` abs + rel + `button` + `axis` */
    ctrl_call(cfd, "{\"op\":\"pointer_move\",\"x\":100,\"y\":80}", resp, sizeof(resp));
    CHECK(strstr(resp, "\"ok\":true") != NULL, "pointer_move abs ok");
    ctrl_call(cfd, "{\"op\":\"pointer_move\",\"dx\":10,\"dy\":5}", resp, sizeof(resp));
    CHECK(strstr(resp, "\"ok\":true") != NULL, "pointer_move rel ok");
    ctrl_call(cfd, "{\"op\":\"button\",\"code\":272,\"pressed\":true}", resp, sizeof(resp));
    ctrl_call(cfd, "{\"op\":\"button\",\"code\":272,\"pressed\":false}", resp, sizeof(resp));
    ctrl_call(cfd, "{\"op\":\"axis\",\"dx\":0,\"dy\":2}", resp, sizeof(resp));
    pump_client(tc.dpy, 2);
    CHECK(tc.ptr_entered == 1, "pointer entered window");
    CHECK(tc.ptr_x > 29.0 && tc.ptr_x < 31.0 && tc.ptr_y > 24.0 && tc.ptr_y < 26.0, "pointer local coords (30,25)");
    CHECK(tc.rel_events >= 1 && tc.rel_dx > 9.5 && tc.rel_dy > 4.5, "relative pointer event received");
    CHECK(tc.btn_presses == 1 && tc.btn_releases == 1, "button press+release received");
    CHECK(tc.axis_events >= 1, "axis event received");

    /* Test `key` and `type` (ASCII + Unicode temporary keymap!) */
    ctrl_call(cfd, "{\"op\":\"key\",\"code\":30,\"pressed\":true}", resp, sizeof(resp));
    ctrl_call(cfd, "{\"op\":\"key\",\"code\":30,\"pressed\":false}", resp, sizeof(resp));
    ctrl_call(cfd, "{\"op\":\"type\",\"text\":\"Hi!\"}", resp, sizeof(resp));
    CHECK(strstr(resp, "\"typed\":3") != NULL, "type ASCII returned 3");
    int km_before_unicode = tc.keymap_count;
    ctrl_call(cfd, "{\"op\":\"type\",\"text\":\"é€\"}", resp, sizeof(resp));
    CHECK(strstr(resp, "\"typed\":2") != NULL, "type Unicode returned 2");
    pump_client(tc.dpy, 2);
    CHECK(tc.keymap_count >= km_before_unicode + 2, "temporary Unicode keymap uploaded & restored");
    CHECK(tc.key_presses >= 6 && tc.key_releases >= 6, "key events delivered");

    /* Test `screenshot` full display with cursor crosshair + single window */
    char shot_full[256], shot_win[256], req[512];
    snprintf(shot_full, sizeof(shot_full), "%s/full.png", tmpdir);
    snprintf(shot_win, sizeof(shot_win), "%s/win.png", tmpdir);

    snprintf(req, sizeof(req), "{\"op\":\"screenshot\",\"path\":\"%s\",\"cursor\":true}", shot_full);
    ctrl_call(cfd, req, resp, sizeof(resp));
    CHECK(strstr(resp, "\"ok\":true") != NULL && strstr(resp, "\"drawn\":\"crosshair\"") != NULL, "full screenshot ok");

    int fw = 0, fh = 0;
    uint8_t *fpx = read_png_rgba(shot_full, &fw, &fh);
    CHECK(fw == 320 && fh == 240, "full png 320x240");
    /* Pointer is at (110, 85) -> hot pixel of white crosshair = (255,255,255) */
    uint8_t *hot = fpx + (85 * 320 + 110) * 4;
    CHECK(hot[0] == 255 && hot[1] == 255 && hot[2] == 255, "crosshair center white");
    /* Black outline at (110-7, 85) = (103, 85) */
    uint8_t *outl = fpx + (85 * 320 + 103) * 4;
    CHECK(outl[0] == 0 && outl[1] == 0 && outl[2] == 0, "crosshair outline black");
    /* Top-left of centered window (85, 65) = red */
    uint8_t *wred = fpx + (65 * 320 + 85) * 4;
    CHECK(wred[0] > 230 && wred[1] < 15 && wred[2] < 15, "full png window top-left red");
    /* Bottom-right of centered window (220, 160) = green */
    uint8_t *wgrn = fpx + (160 * 320 + 220) * 4;
    CHECK(wgrn[0] < 15 && wgrn[1] > 220 && wgrn[2] < 15, "full png window bottom-right green");
    free(fpx);

    snprintf(req, sizeof(req), "{\"op\":\"screenshot\",\"window\":1,\"path\":\"%s\"}", shot_win);
    ctrl_call(cfd, req, resp, sizeof(resp));
    CHECK(strstr(resp, "\"width\":160") != NULL && strstr(resp, "\"height\":120") != NULL, "window screenshot 160x120");
    int ww = 0, wh = 0;
    uint8_t *wpx = read_png_rgba(shot_win, &ww, &wh);
    CHECK(ww == 160 && wh == 120, "window png 160x120");
    uint8_t *wr = wpx + (10 * 160 + 10) * 4;
    CHECK(wr[0] > 230 && wr[1] < 15 && wr[2] < 15, "window png red quadrant");
    uint8_t *wg = wpx + (100 * 160 + 140) * 4;
    CHECK(wg[0] < 15 && wg[1] > 220 && wg[2] < 15, "window png green quadrant");
    free(wpx);

    /* Test `close` */
    ctrl_call(cfd, "{\"op\":\"close\",\"window\":1}", resp, sizeof(resp));
    CHECK(strstr(resp, "\"closing\":1") != NULL, "close ok");
    pump_client(tc.dpy, 2);
    CHECK(tc.closed == 1, "xdg_toplevel.close received by client");

    /* Clean up Wayland client */
    wl_buffer_destroy(buf);
    wl_shm_pool_destroy(pool);
    munmap(pixels, bsize);
    close(mfd);
    xdg_toplevel_destroy(tc.toplevel);
    xdg_surface_destroy(tc.xdg_surface);
    wl_surface_destroy(tc.surface);
    zwp_relative_pointer_v1_destroy(tc.rel_ptr);
    wl_pointer_destroy(tc.pointer);
    wl_keyboard_destroy(tc.keyboard);
    if (tc.ti_mgr) zwp_text_input_manager_v3_destroy(tc.ti_mgr);
    if (tc.const_mgr) zwp_pointer_constraints_v1_destroy(tc.const_mgr);
    if (tc.rel_mgr) zwp_relative_pointer_manager_v1_destroy(tc.rel_mgr);
    xdg_wm_base_destroy(tc.wm_base);
    zxdg_output_v1_destroy(xdg_output_v2);
    zxdg_output_v1_destroy(xdg_output);
    zxdg_output_manager_v1_destroy(tc.output_mgr_v2);
    zxdg_output_manager_v1_destroy(tc.output_mgr);
    if (wl_output_get_version(tc.output) >= WL_OUTPUT_RELEASE_SINCE_VERSION) {
        wl_output_release(tc.output);
    } else {
        wl_output_destroy(tc.output);
    }
    wl_seat_destroy(tc.seat);
    wl_shm_destroy(tc.shm);
    wl_compositor_destroy(tc.comp);
    wl_registry_destroy(reg);
    wl_display_disconnect(tc.dpy);

    /* Owner disconnect must exit borg-display cleanly and unlink control socket! */
    close(cfd);
    int status = 0;
    int waited = 0;
    for (int i = 0; i < 100; i++) {
        pid_t w = waitpid(pid, &status, WNOHANG);
        if (w == pid) { waited = 1; break; }
        usleep(20000);
    }
    if (!waited) {
        kill(pid, SIGKILL);
        waitpid(pid, &status, 0);
    }
    CHECK(waited == 1, "borg-display exited on owner disconnect");
    CHECK(WIFEXITED(status) && WEXITSTATUS(status) == 0, "borg-display exited with status 0");
    CHECK(access(ctrl_path, F_OK) != 0, "control socket unlinked on exit");

    unlink(shot_full);
    unlink(shot_win);
    rmdir(tmpdir);
    printf("live_compositor: ok (all 10 control ops, Wayland protocols, PNG pixels & owner exit verified!)\n");
}

int main(void) {
    test_ffi_globals_and_gpu();
    test_live_compositor();
    return 0;
}
