/* Tests for the borg capture Wayland helpers. Run via ./build.sh test. */
#define _GNU_SOURCE
#include "borg_capture_hud.h"
#include "borg_evdev.h"

#include <errno.h>
#include <fcntl.h>
#include <linux/input.h>
#include <math.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <unistd.h>

static int fails, checks;
#define CHECK(c)                                                           \
    do {                                                                   \
        checks++;                                                          \
        if (!(c)) {                                                        \
            fprintf(stderr, "FAIL %s:%d: %s\n", __FILE__, __LINE__, #c);   \
            fails++;                                                       \
        }                                                                  \
    } while (0)

static char tmp[512];

static void write_file(const char *path, const char *s) {
    FILE *f = fopen(path, "w");
    if (!f) {
        perror(path);
        exit(1);
    }
    fputs(s, f);
    fclose(f);
}

static void mkdirs(const char *path) {
    char buf[1024];
    snprintf(buf, sizeof buf, "%s", path);
    for (char *p = buf + 1; *p; p++)
        if (*p == '/') *p = 0, mkdir(buf, 0755), *p = '/';
    mkdir(buf, 0755);
}

/* ------------------------------------------------------------ evdev ---- */

static void test_bitmask(void) {
    CHECK(sizeof(unsigned long) == 8); /* masks below are 64-bit sysfs words */
    const char *mouse_keys = "1f0000 0 0 0 0\n"; /* BTN_LEFT..BTN_EXTRA */
    CHECK(borg_evdev_bitmask_has_bit(mouse_keys, BORG_BTN_EXTRA));
    CHECK(borg_evdev_bitmask_has_bit(mouse_keys, BORG_BTN_SIDE));
    CHECK(borg_evdev_bitmask_has_bit(mouse_keys, 0x110));
    CHECK(!borg_evdev_bitmask_has_bit(mouse_keys, 0x115));
    CHECK(!borg_evdev_bitmask_has_bit("70000 0 0 0 0", BORG_BTN_EXTRA)); /* 3-button mouse */
    CHECK(!borg_evdev_bitmask_has_bit("120013 803078f900d401 feffffdfffefffff fffffffffffffffe", BORG_BTN_EXTRA));
    CHECK(!borg_evdev_bitmask_has_bit("", BORG_BTN_EXTRA));
    CHECK(!borg_evdev_bitmask_has_bit("0\n", BORG_REL_WHEEL));
    CHECK(borg_evdev_bitmask_has_bit("143", BORG_REL_WHEEL));        /* X Y WHEEL HWHEEL */
    CHECK(borg_evdev_bitmask_has_bit("1943\n", BORG_REL_WHEEL));     /* + WHEEL_HI_RES */
    CHECK(!borg_evdev_bitmask_has_bit("43", BORG_REL_WHEEL));        /* HWHEEL only */
    CHECK(borg_evdev_bitmask_has_bit("1 0", 64));                    /* word boundary */
    CHECK(!borg_evdev_bitmask_has_bit("1 0", 0));
}

static void append_events(const char *path, const struct input_event *ev, int n) {
    int fd = open(path, O_WRONLY | O_APPEND | O_CREAT, 0644);
    CHECK(fd >= 0);
    CHECK(write(fd, ev, sizeof *ev * (size_t)n) == (ssize_t)(sizeof *ev * (size_t)n));
    close(fd);
}

static void fake_device(const char *root, const char *node, const char *keys, const char *rel) {
    char p[1024];
    snprintf(p, sizeof p, "%s/sys/%s/device/capabilities", root, node);
    mkdirs(p);
    snprintf(p, sizeof p, "%s/sys/%s/device/capabilities/key", root, node);
    write_file(p, keys);
    snprintf(p, sizeof p, "%s/sys/%s/device/capabilities/rel", root, node);
    write_file(p, rel);
}

static void test_evdev_discovery(void) {
    char root[600], sys[700], dev[700], p[800];
    snprintf(root, sizeof root, "%s/fake-input-XXXXXX", tmp);
    CHECK(mkdtemp(root) != NULL);
    snprintf(sys, sizeof sys, "%s/sys", root);
    snprintf(dev, sizeof dev, "%s/dev", root);
    mkdirs(dev);
    fake_device(root, "event0", "1f0000 0 0 0 0\n", "143\n"); /* 5-button mouse */
    fake_device(root, "event1", "fffff 0\n", "0\n");          /* keyboard: ignored */
    fake_device(root, "event2", "0\n", "103\n");              /* wheel only */
    fake_device(root, "event3", "180000 0 0 0 0\n", "0\n");   /* side+extra, no /dev node */
    snprintf(p, sizeof p, "%s/mouse0", sys); /* non-event entry */
    mkdirs(p);

    struct input_event backlog[2] = {{.type = EV_REL, .code = REL_WHEEL, .value = 1},
                                     {.type = EV_SYN, .code = SYN_REPORT}};
    snprintf(p, sizeof p, "%s/event0", dev);
    append_events(p, backlog, 2);
    snprintf(p, sizeof p, "%s/event2", dev);
    append_events(p, backlog, 2);

    CHECK(borg_evdev_probe(sys, "event0") == (BORG_EVDEV_SIDE | BORG_EVDEV_EXTRA | BORG_EVDEV_WHEEL));
    CHECK(borg_evdev_probe(sys, "event1") == 0);
    CHECK(borg_evdev_probe(sys, "event2") == BORG_EVDEV_WHEEL);
    CHECK(borg_evdev_probe(sys, "event3") == (BORG_EVDEV_SIDE | BORG_EVDEV_EXTRA));

    borg_evdev ev;
    CHECK(borg_evdev_open(&ev, sys, dev) == 2);
    CHECK(ev.n == 3);
    int missing = 0;
    for (int i = 0; i < ev.n; i++)
        if (!strcmp(ev.dev[i].node, "event3")) missing = ev.dev[i].fd < 0 && ev.dev[i].open_errno == ENOENT;
    CHECK(missing);
    CHECK(borg_evdev_read_wheel(&ev) == 0); /* backlog drained at open */
    CHECK(!borg_evdev_pressed(&ev, BORG_BTN_EXTRA)); /* EVIOCGKEY fails on non-evdev files */

    struct input_event burst[5] = {{.type = EV_REL, .code = REL_WHEEL, .value = 1},
                                   {.type = EV_REL, .code = REL_X, .value = 5},
                                   {.type = EV_REL, .code = REL_WHEEL, .value = 1},
                                   {.type = EV_REL, .code = REL_WHEEL, .value = -1},
                                   {.type = EV_SYN, .code = SYN_REPORT}};
    snprintf(p, sizeof p, "%s/event0", dev);
    append_events(p, burst, 5);
    CHECK(borg_evdev_read_wheel(&ev) == -1); /* up,up,down => previous */
    struct input_event down = {.type = EV_REL, .code = REL_WHEEL, .value = -2};
    snprintf(p, sizeof p, "%s/event2", dev);
    append_events(p, &down, 1);
    CHECK(borg_evdev_read_wheel(&ev) == 1);
    CHECK(borg_evdev_read_wheel(&ev) == 0);
    borg_evdev_close(&ev);
}

/* ----------------------------------------------------------- parser ---- */

static int apply(hud_state *s, const char *json) { return hud_state_apply_json(s, json, strlen(json)); }

static void test_parser(void) {
    hud_state s;
    hud_state_init(&s);
    CHECK(s.phase == HUD_RECORDING && s.scroll_switch && s.n_targets == 0);
    CHECK(apply(&s, "{\"phase\":\"transcribing\",\"level\":0.42,\"elapsed_ms\":4200,\"frame_count\":3,"
                    "\"duration_ms\":1250,\"selected_idx\":1,\"message\":\"caf\\u00e9 \\ud83d\\ude00\\n\","
                    "\"targets\":[{\"workspace\":\"agent\",\"title\":\"T1\",\"status\":\"idle\",\"focused\":true},"
                    "{\"workspace_label\":\"grail\",\"title\":\"T2\",\"status\":\"approval\","
                    "\"latest_prompt\":\"fix it\",\"latest_response\":null},"
                    "{\"title\":\"T3\",\"status\":\"running\",\"kind\":\"detached\"}],\"unknown\":{\"x\":[1,2]}}") == 0);
    CHECK(s.phase == HUD_TRANSCRIBING);
    CHECK(fabs(s.level - 0.42) < 1e-9 && s.level_fresh);
    CHECK(s.elapsed_ms == 4200 && s.frame_count == 3 && s.duration_ms == 1250);
    CHECK(s.message && !strcmp(s.message, "caf\xc3\xa9 \xf0\x9f\x98\x80\n"));
    CHECK(s.n_targets == 3 && s.selected_idx == 1);
    CHECK(!strcmp(s.targets[0].workspace, "agent") && s.targets[0].focused && s.targets[0].kind == HUD_IDLE);
    CHECK(!strcmp(s.targets[1].workspace, "grail") && s.targets[1].kind == HUD_ATTENTION);
    CHECK(!strcmp(s.targets[1].prompt, "fix it") && s.targets[1].response == NULL && !s.targets[1].focused);
    CHECK(s.targets[2].workspace == NULL && s.targets[2].kind == HUD_DETACHED);

    /* Partial updates merge; arrays use the newest sample; values clamp. */
    CHECK(apply(&s, "{\"level\":[0.1,0.2,0.9]}") == 0);
    CHECK(fabs(s.level - 0.9) < 1e-9 && s.n_targets == 3 && s.phase == HUD_TRANSCRIBING);
    CHECK(apply(&s, " {\"level\":7,\"phase\":\"ERROR\",\"error\":\"mic\"} ") == 0);
    CHECK(s.level == 1.0 && s.phase == HUD_ERROR && !strcmp(s.error, "mic"));
    CHECK(apply(&s, "{\"error\":null,\"message\":\"\\u0000\"}") == 0);
    CHECK(s.error == NULL && !strcmp(s.message, "\xef\xbf\xbd"));
    CHECK(apply(&s, "{\"targets\":[{\"title\":\"only\"}],\"scroll_switch\":false}") == 0);
    CHECK(s.n_targets == 1 && s.selected_idx == 0 && !s.scroll_switch);
    CHECK(apply(&s, "{\"message\":\"\xff\xfe\"}") == 0 && s.message && strlen(s.message) > 0); /* made valid UTF-8 */

    /* Malformed lines are rejected without touching state. */
    static const char *bad[] = {"{\"phase\":\"sent\",", "[1,2]", "{} x", "{\"a\":\"\\ud800\"}", "{\"a\":tru}",
                                "{\"a\":\"\x01\"}", "{\"a\" 1}", "", "{\"a\":1e999}", "{\"a\":\"\\q\"}"};
    for (size_t i = 0; i < sizeof bad / sizeof *bad; i++) CHECK(apply(&s, bad[i]) == -1);
    char deep[200];
    memset(deep, '[', sizeof deep - 1);
    deep[sizeof deep - 1] = 0;
    CHECK(apply(&s, deep) == -1);
    CHECK(s.phase == HUD_ERROR && s.n_targets == 1);
    CHECK(apply(&s, "{\"close\":true}") == 0 && s.close);
    hud_state_free(&s);
}

/* ----------------------------------------------------------- render ---- */

typedef struct { int r, g, b, a; } px;

static px pixel(cairo_surface_t *cs, int scale, double lx, double ly) {
    int x = (int)(lx * scale), y = (int)(ly * scale);
    const unsigned char *d = cairo_image_surface_get_data(cs);
    uint32_t v = *(const uint32_t *)(d + (size_t)y * (size_t)cairo_image_surface_get_stride(cs) + (size_t)x * 4);
    px p = {(int)(v >> 16 & 255), (int)(v >> 8 & 255), (int)(v & 255), (int)(v >> 24)};
    if (p.a) p.r = p.r * 255 / p.a, p.g = p.g * 255 / p.a, p.b = p.b * 255 / p.a;
    return p;
}

static bool near(px p, int r, int g, int b, int tol) { return abs(p.r - r) <= tol && abs(p.g - g) <= tol && abs(p.b - b) <= tol; }

static const char *TARGETS =
    "\"targets\":[{\"workspace\":\"abundance\",\"title\":\"Fix waterfall shader\",\"status\":\"idle\",\"focused\":true,"
    "\"prompt\":\"the water looks too plastic at dusk\",\"response\":\"Lowered fresnel roughness floor.\"},"
    "{\"workspace\":\"abundance\",\"title\":\"FPS profiling\",\"status\":\"running\",\"prompt\":\"improve fps\"},"
    "{\"workspace\":\"agent\",\"title\":\"Terrain LOD seams\",\"status\":\"approval\"},"
    "{\"workspace\":\"grail\",\"title\":\"Capture HUD\",\"status\":\"detached\"},"
    "{\"workspace\":\"misc\",\"title\":\"Fifth\",\"status\":\"idle\"},"
    "{\"workspace\":\"misc\",\"title\":\"Sixth\",\"status\":\"idle\"}]";

/* Render `json` at `scale`; returns the reloaded PNG and fills `lay`. */
static cairo_surface_t *render(const char *name, const char *json, int scale, hud_anim an, hud_layout *lay, int *lh) {
    hud_state s;
    hud_state_init(&s);
    CHECK(apply(&s, json) == 0);
    *lh = hud_logical_height(&s);
    cairo_surface_t *thumb = hud_load_thumbnail(s.thumbnail);
    cairo_surface_t *cs = cairo_image_surface_create(CAIRO_FORMAT_ARGB32, HUD_SURFACE_W * scale, *lh * scale);
    hud_draw(cs, &s, scale, &an, thumb, lay);
    char path[700];
    snprintf(path, sizeof path, "%s/%s@%dx.png", tmp, name, scale);
    CHECK(cairo_surface_write_to_png(cs, path) == CAIRO_STATUS_SUCCESS);
    cairo_surface_destroy(cs);
    if (thumb) cairo_surface_destroy(thumb);
    hud_state_free(&s);
    struct stat st;
    CHECK(stat(path, &st) == 0 && st.st_size > 2000);
    cairo_surface_t *png = cairo_image_surface_create_from_png(path);
    CHECK(cairo_surface_status(png) == CAIRO_STATUS_SUCCESS);
    CHECK(cairo_image_surface_get_width(png) == HUD_SURFACE_W * scale);
    CHECK(cairo_image_surface_get_height(png) == *lh * scale);
    return png;
}

/* Count pixels in a logical box that differ strongly from `bg` (text ink). */
static int ink(cairo_surface_t *cs, int scale, double x, double y, double w, double h, px bg) {
    int n = 0;
    for (double yy = y; yy < y + h; yy += 1.0 / scale)
        for (double xx = x; xx < x + w; xx += 1.0 / scale) n += !near(pixel(cs, scale, xx, yy), bg.r, bg.g, bg.b, 40);
    return n;
}

static void test_render(void) {
    static const struct { const char *phase; int r, g, b; } phases[] = {
        {"recording", 239, 68, 68}, {"transcribing", 56, 189, 248}, {"sending", 129, 140, 248},
        {"sent", 34, 197, 94},      {"error", 244, 63, 94}};
    for (int scale = 1; scale <= 2; scale++) {
        for (int i = 0; i < 5; i++) {
            char json[4096];
            snprintf(json, sizeof json,
                     "{\"phase\":\"%s\",\"elapsed_ms\":4200,\"level\":0.7,\"frame_count\":1,\"selected_idx\":2,"
                     "\"transcript\":\"the shadow on that cliff flickers\",\"error\":\"Transcription failed: GPU busy\",%s}",
                     phases[i].phase, TARGETS);
            hud_layout lay;
            int lh;
            hud_anim an = {4.2, 0.7, false, -1};
            cairo_surface_t *png = render(phases[i].phase, json, scale, an, &lay, &lh);
            px corner = pixel(png, scale, 0, 0);
            px card = pixel(png, scale, 20, lh / 2.0);
            px dot = pixel(png, scale, 40, 35); /* pill + 12, header + 12 */
            CHECK(corner.a == 0);
            CHECK(card.a >= 240 && near(card, 17, 20, 27, 3));
            CHECK(dot.a == 255 && near(dot, phases[i].r, phases[i].g, phases[i].b, 2));
            CHECK(ink(png, scale, 50, 27, 30, 15, (px){0}) > 0); /* phase label text drawn */
            bool rec = i == 0;
            CHECK(lay.has_cancel == rec);
            CHECK(lay.n_rows == (rec ? 4 : 0));
            if (rec) {
                CHECK(lay.row_idx[0] == 0 && lay.row_idx[3] == 3); /* window around selection 2 */
                CHECK(lh == 46 + 68 + 24 + 38 * 3 + 48 + 18 + 20 + 14 + 24);
                px bar = pixel(png, scale, 395.5, 35); /* centre waveform bar */
                CHECK(bar.r > 150 && bar.r > bar.b + 60);
            }
            if (i == 3) { /* sent body: green tint */
                px body = pixel(png, scale, 470 - 28, 12 + 46 + 68 + 60);
                CHECK(body.g > body.r + 10 && body.g > body.b);
            }
            if (i == 4) { /* error body: rose tint */
                px body = pixel(png, scale, 470 - 28, 12 + 46 + 68 + 44);
                CHECK(body.r > body.g + 15 && body.r > body.b);
                CHECK(lh == 46 + 68 + 64 + 24);
            }
            cairo_surface_destroy(png);
        }
    }

    /* Hover: ✕ turns red, hovered row lightens. */
    char json[4096];
    snprintf(json, sizeof json, "{\"phase\":\"recording\",\"level\":0,%s}", TARGETS);
    hud_layout lay, lay_h;
    int lh;
    cairo_surface_t *idle = render("rec-idle", json, 1, (hud_anim){0, 0, false, -1}, &lay, &lh);
    cairo_surface_t *hover = render("rec-hover", json, 1, (hud_anim){0, 0, true, 2}, &lay_h, &lh);
    px c0 = pixel(idle, 1, 432, 35), c1 = pixel(hover, 1, 432, 35);
    CHECK(c1.r > c0.r + 20 && c1.r > c1.g + 20);
    CHECK(lay.n_rows == 4 && lay.row_idx[2] == 2);
    hud_rect row = lay.rows[2];
    px r0 = pixel(idle, 1, row.x + 3, row.y + row.h / 2), r1 = pixel(hover, 1, row.x + 3, row.y + row.h / 2);
    CHECK(r1.r > r0.r + 5 && r1.b > r0.b + 5);
    px quiet = pixel(idle, 1, 395.5, 35); /* silent waveform is slate, not red */
    CHECK(abs(quiet.r - quiet.b) < 40 && quiet.b >= quiet.r);
    CHECK(ink(idle, 1, 28, 12 + 46 + 4, 60, 13, pixel(idle, 1, 100, 12 + 46 + 2)) > 0); /* SEND TO */
    cairo_surface_destroy(idle);
    cairo_surface_destroy(hover);

    /* Thumbnail is cropped into the preview strip at HiDPI scale 3. */
    char thumb[700];
    snprintf(thumb, sizeof thumb, "%s/thumb-src.png", tmp);
    cairo_surface_t *img = cairo_image_surface_create(CAIRO_FORMAT_RGB24, 176, 100);
    cairo_t *cr = cairo_create(img);
    cairo_set_source_rgb(cr, 0.95, 0.75, 0.1);
    cairo_paint(cr);
    cairo_destroy(cr);
    CHECK(cairo_surface_write_to_png(img, thumb) == CAIRO_STATUS_SUCCESS);
    cairo_surface_destroy(img);
    snprintf(json, sizeof json, "{\"phase\":\"sending\",\"frame_count\":4,\"duration_ms\":1500,\"thumbnail\":\"%s\"}", thumb);
    cairo_surface_t *t = render("thumb", json, 3, (hud_anim){0, 0, false, -1}, &lay, &lh);
    CHECK(near(pixel(t, 3, 28 + 20, 12 + 46 + 9 + 20), 242, 191, 25, 6));
    CHECK(lh == 46 + 68 + 14 + 24);
    cairo_surface_destroy(t);
}

/* -------------------------------------------------------------- CLI ---- */

static int run(const char *cmd, char *out, size_t cap) {
    FILE *f = popen(cmd, "r");
    if (!f) return -1;
    size_t n = fread(out, 1, cap - 1, f);
    out[n] = 0;
    int st = pclose(f);
    return WIFEXITED(st) ? WEXITSTATUS(st) : -1;
}

static void test_cli(void) {
    const char *hud = getenv("BORG_HUD_BIN"), *evdev = getenv("BORG_EVDEV_BIN");
    CHECK(hud && evdev);
    if (!hud || !evdev) return;
    char cmd[2048], out[8192], state[700], png[700];

    snprintf(cmd, sizeof cmd, "env WAYLAND_DISPLAY= WAYLAND_SOCKET= %s </dev/null", hud);
    CHECK(run(cmd, out, sizeof out) == 0);
    CHECK(!strcmp(out, "{\"event\":\"unavailable\",\"reason\":\"WAYLAND_DISPLAY is not set\"}\n"));
    snprintf(cmd, sizeof cmd, "env WAYLAND_DISPLAY=borg-test-no-such-display WAYLAND_SOCKET= %s </dev/null", hud);
    CHECK(run(cmd, out, sizeof out) == 0);
    CHECK(strstr(out, "\"event\":\"unavailable\"") && strstr(out, "cannot connect"));

    snprintf(state, sizeof state, "%s/state.ndjson", tmp);
    snprintf(png, sizeof png, "%s/cli.png", tmp);
    char lines[4096];
    snprintf(lines, sizeof lines, "{\"phase\":\"recording\",\"elapsed_ms\":65000,\"frame_count\":1}\nnot json\n{%s}\n{\"level\":0.5}\n",
             TARGETS);
    write_file(state, lines);
    snprintf(cmd, sizeof cmd, "%s --render-png %s --scale 2 --hover-row 1 <%s", hud, png, state);
    CHECK(run(cmd, out, sizeof out) == 0);
    CHECK(strstr(out, "\"width\":960") && strstr(out, "\"rows\":4") && strstr(out, "\"cancel\":true") &&
          strstr(out, "\"malformed_lines\":1"));
    cairo_surface_t *p = cairo_image_surface_create_from_png(png);
    CHECK(cairo_surface_status(p) == CAIRO_STATUS_SUCCESS && cairo_image_surface_get_width(p) == 960);
    cairo_surface_destroy(p);
    snprintf(cmd, sizeof cmd, "%s --scale 9 --render-png %s </dev/null 2>/dev/null", hud, png);
    CHECK(run(cmd, out, sizeof out) == 2);

    snprintf(cmd, sizeof cmd, "timeout 5 %s </dev/null", evdev); /* stdin EOF => clean exit */
    CHECK(run(cmd, out, sizeof out) == 0);
    for (char *l = strtok(out, "\n"); l; l = strtok(NULL, "\n"))
        CHECK(!strncmp(l, "{\"btn\":\"", 8) || !strncmp(l, "{\"wheel\":", 9));
    snprintf(cmd, sizeof cmd, "%s --doctor", evdev);
    int rc = run(cmd, out, sizeof out);
    CHECK(rc == 0 || rc == 1);
    CHECK(!strncmp(out, "{\"devices\":[", 12) && strstr(out, "\"grab\":false"));
}

int main(void) {
    const char *t = getenv("BORG_TEST_TMP");
    snprintf(tmp, sizeof tmp, "%s", t ? t : "/tmp/borg-capture-wl-test");
    mkdirs(tmp);
    test_bitmask();
    test_evdev_discovery();
    test_parser();
    test_render();
    test_cli();
    printf("%s: %d checks, %d failures (PNGs in %s)\n", fails ? "FAIL" : "ok", checks, fails, tmp);
    return fails ? 1 : 0;
}
