#define _GNU_SOURCE
#include <webkit2/webkit2.h>
#include <stdio.h>
#include <unistd.h>
#include <string.h>

// The opaque child inherits this policy. No script message handler, URL scheme,
// or native object is exposed. Preview messages are untrusted display text.
static const char shell[] =
    "<!doctype html><meta charset=utf-8>"
    "<meta http-equiv=Content-Security-Policy content=\"default-src 'none'; "
    "script-src 'unsafe-inline'; style-src 'unsafe-inline'; img-src data:; "
    "form-action 'none'; base-uri 'none'; frame-src 'none'\">"
    "<style>*{margin:0;border:0}iframe{display:block;width:100vw;height:100vh}</style>"
    "<script>let height=innerHeight;const lines=[]; onmessage=e=>{if(e.source!==frames[0])return;"
    "if(Number.isInteger(e.data)&&e.data>0&&e.data<=10000000)height=e.data;if(typeof e.data==='string'"
    "&&lines.length<24)lines.push(e.data.slice(0,256))}</script>"
    "<iframe sandbox=allow-scripts srcdoc=\"%s\"></iframe>";
static const char logs[] =
    "<!doctype html><script>(()=>{let n=0;for(const k of ['debug','log','info','warn','error'])"
    "console[k]=(...a)=>{if(n++<24)parent.postMessage((k+': '+a.join(' ')).slice(0,256),'*')};"
    "addEventListener('error',e=>console.error(e.message));"
    "addEventListener('load',()=>{const measure=()=>parent.postMessage(document.documentElement.scrollHeight,'*');"
    "measure();setTimeout(measure,300)});})();</script>";

static gboolean policy(WebKitWebView *view G_GNUC_UNUSED, WebKitPolicyDecision *d,
                       WebKitPolicyDecisionType type, gpointer data G_GNUC_UNUSED) {
    static const char *const pages[] = {"about:blank", "about:srcdoc"};
    static unsigned step;
    if (step < G_N_ELEMENTS(pages) && type == WEBKIT_POLICY_DECISION_TYPE_NAVIGATION_ACTION) {
        WebKitNavigationAction *a = webkit_navigation_policy_decision_get_navigation_action(
            WEBKIT_NAVIGATION_POLICY_DECISION(d));
        const char *uri = webkit_uri_request_get_uri(webkit_navigation_action_get_request(a));
        if (!webkit_navigation_action_is_redirect(a) && !g_strcmp0(uri, pages[step])) {
            step++;
            webkit_policy_decision_use(d);
            return TRUE;
        }
    }
    webkit_policy_decision_ignore(d);
    return TRUE;
}

static gboolean deny(void) { return TRUE; }

enum { LIVE_WIDTH = 640, LIVE_HEIGHT = 480, LIVE_INTERVAL_MS = 125 };
static gboolean live;
static FILE *report, *output;
static void fail(void) { _exit(1); }
static void close_window(void) { gtk_main_quit(); }

static cairo_status_t append(void *out, const unsigned char *data, unsigned n) {
    GByteArray *png = out;
    if (n > 4 * 1024 * 1024 - png->len) return CAIRO_STATUS_WRITE_ERROR;
    g_byte_array_append(png, data, n);
    return CAIRO_STATUS_SUCCESS;
}

// Monitor the reader even during stdin, a stalled script or a blocked write.
static gpointer watch_reader(gpointer out) {
    GPollFD reader = { fileno(out), G_IO_HUP | G_IO_ERR, 0 };
    TEMP_FAILURE_RETRY(g_poll(&reader, 1, 5 * 60 * 1000));
    _exit(0);
}

static void frame(cairo_surface_t *image) {
    static guint32 pixels[LIVE_WIDTH * LIVE_HEIGHT];
    cairo_format_t format = cairo_image_surface_get_format(image);
    if ((format != CAIRO_FORMAT_ARGB32 && format != CAIRO_FORMAT_RGB24) ||
        cairo_image_surface_get_width(image) != LIVE_WIDTH || cairo_image_surface_get_height(image) != LIVE_HEIGHT) fail();
    cairo_surface_flush(image);
    const guint8 *data = cairo_image_surface_get_data(image);
    int stride = cairo_image_surface_get_stride(image);
    gboolean changed = FALSE;
    guint32 *dst = pixels;
    for (int y = 0; y < LIVE_HEIGHT; y++) {
        const guint32 *row = (const guint32 *)(data + y * stride);
        for (int x = 0; x < LIVE_WIDTH; x++) {
            // Cairo's native-endian ARGB is premultiplied. Composite over white.
            guint32 white = format == CAIRO_FORMAT_ARGB32 ? 255 - (row[x] >> 24) : 0;
            guint32 rgb = row[x] + white * 0x010101;
            guint32 rgba = GUINT32_TO_BE((rgb << 8) | 255);
            changed |= *dst != rgba;
            *dst++ = rgba;
        }
    }
    if (changed && (fwrite(pixels, sizeof pixels, 1, output) != 1 || fflush(output))) fail();
}

static gboolean capture(gpointer view);

static void snapshot(GObject *obj, GAsyncResult *res, gpointer meta) {
    cairo_surface_t *image = webkit_web_view_get_snapshot_finish(WEBKIT_WEB_VIEW(obj), res, NULL);
    if (!image) fail();
    if (live) {
        frame(image);
        cairo_surface_destroy(image);
        alarm(10);
        g_timeout_add(LIVE_INTERVAL_MS, capture, obj);
        return;
    }
    GByteArray *png = g_byte_array_new();
    if (cairo_surface_write_to_png_stream(image, append, png) ||
        fwrite(png->data, 1, png->len, output) != png->len || fflush(output) ||
        fprintf(report, "%s\n", (char *)meta) < 0 || fflush(report)) fail();
    _exit(0);
}

static void metadata(GObject *obj, GAsyncResult *res, gpointer data G_GNUC_UNUSED) {
    JSCValue *v = webkit_web_view_evaluate_javascript_finish(WEBKIT_WEB_VIEW(obj), res, NULL);
    if (!v || !jsc_value_is_string(v)) fail();
    webkit_web_view_get_snapshot(WEBKIT_WEB_VIEW(obj), WEBKIT_SNAPSHOT_REGION_VISIBLE,
                                 WEBKIT_SNAPSHOT_OPTIONS_NONE, NULL, snapshot, jsc_value_to_string(v));
}

static gboolean capture(gpointer view) {
    if (live) {
        webkit_web_view_get_snapshot(view, WEBKIT_SNAPSHOT_REGION_VISIBLE,
                                     WEBKIT_SNAPSHOT_OPTIONS_NONE, NULL, snapshot, NULL);
        return G_SOURCE_REMOVE;
    }
    webkit_web_view_evaluate_javascript(view, "JSON.stringify({height,console:lines})",
                                        -1, NULL, NULL, NULL, metadata, NULL);
    return G_SOURCE_REMOVE;
}

static void loaded(WebKitWebView *view, WebKitLoadEvent stage, gpointer data G_GNUC_UNUSED) {
    if (stage == WEBKIT_LOAD_FINISHED) g_timeout_add(live ? LIVE_INTERVAL_MS : 400, capture, view);
}

int main(int argc, char **argv) {
    if (argc != 2) return 2;
    live = !strcmp(argv[1], "--live");
    gboolean preview = !strcmp(argv[1], "--preview");
    if (!preview && !live && strcmp(argv[1], "--view")) return 2;
    // Only the launcher binds this executable at /renderer inside its private root.
    char *exe = g_file_read_link("/proc/self/exe", NULL);
    if (g_strcmp0(exe, "/renderer")) return 1;
    if (preview || live) {
        alarm(10);
        if (preview) report = fdopen(dup(STDERR_FILENO), "we");
        output = fdopen(dup(STDOUT_FILENO), "we");
        if ((preview && !report) || !output || !freopen("/dev/null", "w", stderr) ||
            !freopen("/dev/null", "w", stdout)) return 1;
        if (live) g_thread_unref(g_thread_new("live-reader", watch_reader, output));
    }
    char input[48 * 1024 + 1];
    size_t len = fread(input, 1, sizeof(input), stdin);
    if (!len || len >= sizeof(input) || ferror(stdin) || !g_utf8_validate(input, len, NULL)) return 2;
    input[len] = 0;
    if (!gtk_init_check(NULL, NULL)) return 1;
    WebKitWebContext *ctx;
    if (live) {
        g_autoptr(WebKitWebsiteDataManager) manager = webkit_website_data_manager_new_ephemeral();
        g_autoptr(WebKitMemoryPressureSettings) limits = webkit_memory_pressure_settings_new();
        webkit_memory_pressure_settings_set_memory_limit(limits, 384);
        webkit_memory_pressure_settings_set_kill_threshold(limits, 1);
        webkit_memory_pressure_settings_set_poll_interval(limits, 1);
        ctx = g_object_new(WEBKIT_TYPE_WEB_CONTEXT, "website-data-manager", manager,
                           "memory-pressure-settings", limits, NULL);
    } else ctx = webkit_web_context_new_ephemeral();
    webkit_web_context_set_sandbox_enabled(ctx, TRUE);
    if (!webkit_web_context_get_sandbox_enabled(ctx) || !webkit_web_context_is_ephemeral(ctx)) return 1;
    WebKitWebView *view = WEBKIT_WEB_VIEW(webkit_web_view_new_with_context(ctx));
    WebKitSettings *s = webkit_web_view_get_settings(view);
    webkit_settings_set_hardware_acceleration_policy(s, WEBKIT_HARDWARE_ACCELERATION_POLICY_NEVER);
    webkit_settings_set_enable_webrtc(s, FALSE);
    webkit_settings_set_enable_media(s, FALSE);
    webkit_settings_set_enable_media_stream(s, FALSE);
    webkit_settings_set_enable_webaudio(s, FALSE);
    webkit_settings_set_enable_webgl(s, FALSE);
    webkit_settings_set_enable_fullscreen(s, FALSE);
    webkit_settings_set_enable_html5_local_storage(s, FALSE);
    webkit_settings_set_allow_file_access_from_file_urls(s, FALSE);
    webkit_settings_set_allow_universal_access_from_file_urls(s, FALSE);
    webkit_settings_set_javascript_can_access_clipboard(s, FALSE);
    webkit_web_view_set_is_muted(view, TRUE);
    gtk_drag_dest_unset(GTK_WIDGET(view));
    g_signal_connect(view, "decide-policy", G_CALLBACK(policy), NULL);
    g_signal_connect(view, "context-menu", G_CALLBACK(deny), NULL);
    g_signal_connect(view, "script-dialog", G_CALLBACK(deny), NULL);
    g_signal_connect(view, "permission-request", G_CALLBACK(deny), NULL);
    g_signal_connect(view, "run-file-chooser", G_CALLBACK(deny), NULL);
    g_signal_connect(view, "web-process-terminated", G_CALLBACK(fail), NULL);
    g_signal_connect(ctx, "download-started", G_CALLBACK(fail), NULL);
    if (preview || live) g_signal_connect(view, "load-changed", G_CALLBACK(loaded), NULL);
    GtkWidget *window = gtk_window_new(GTK_WINDOW_TOPLEVEL);
    if (live) gtk_window_set_decorated(GTK_WINDOW(window), FALSE);
    gtk_window_set_title(GTK_WINDOW(window), "Borg — local HTML");
    gtk_window_set_default_size(GTK_WINDOW(window), live ? LIVE_WIDTH : 1024, live ? LIVE_HEIGHT : 768);
    gtk_container_add(GTK_CONTAINER(window), GTK_WIDGET(view));
    g_signal_connect(window, "destroy", G_CALLBACK(close_window), NULL);
    gtk_widget_show_all(window);
    char *src = g_strconcat(preview ? logs : "", input, NULL);
    char *escaped = g_markup_escape_text(src, -1);
    char *page = g_strdup_printf(shell, escaped);
    webkit_web_view_load_html(view, page, NULL);
    gtk_main();
    return 0;
}
