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
static FILE *report, *output;
static void fail(void) { _exit(1); }
static void close_window(void) { gtk_main_quit(); }

static cairo_status_t append(void *out, const unsigned char *data, unsigned n) {
    GByteArray *png = out;
    if (n > 4 * 1024 * 1024 - png->len) return CAIRO_STATUS_WRITE_ERROR;
    g_byte_array_append(png, data, n);
    return CAIRO_STATUS_SUCCESS;
}

static void snapshot(GObject *obj, GAsyncResult *res, gpointer meta) {
    cairo_surface_t *image = webkit_web_view_get_snapshot_finish(WEBKIT_WEB_VIEW(obj), res, NULL);
    if (!image) fail();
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
    webkit_web_view_evaluate_javascript(view, "JSON.stringify({height,console:lines})",
                                        -1, NULL, NULL, NULL, metadata, NULL);
    return G_SOURCE_REMOVE;
}

static void loaded(WebKitWebView *view, WebKitLoadEvent stage, gpointer data G_GNUC_UNUSED) {
    if (stage == WEBKIT_LOAD_FINISHED) g_timeout_add(400, capture, view);
}

int main(int argc, char **argv) {
    if (argc != 2 || (strcmp(argv[1], "--preview") && strcmp(argv[1], "--view"))) return 2;
    // Only the launcher binds this executable at /renderer inside its private root.
    char *exe = g_file_read_link("/proc/self/exe", NULL);
    if (g_strcmp0(exe, "/renderer")) return 1;
    gboolean preview = !strcmp(argv[1], "--preview");
    if (preview) {
        alarm(10);
        report = fdopen(dup(STDERR_FILENO), "we");
        output = fdopen(dup(STDOUT_FILENO), "we");
        if (!report || !output || !freopen("/dev/null", "w", stderr) || !freopen("/dev/null", "w", stdout)) return 1;
    }
    char input[48 * 1024 + 1];
    size_t len = fread(input, 1, sizeof(input), stdin);
    if (!len || len >= sizeof(input) || ferror(stdin) || !g_utf8_validate(input, len, NULL)) return 2;
    input[len] = 0;
    if (!gtk_init_check(NULL, NULL)) return 1;
    WebKitWebContext *ctx = webkit_web_context_new_ephemeral();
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
    if (preview) g_signal_connect(view, "load-changed", G_CALLBACK(loaded), NULL);
    GtkWidget *window = gtk_window_new(GTK_WINDOW_TOPLEVEL);
    gtk_window_set_title(GTK_WINDOW(window), "Borg — local HTML");
    gtk_window_set_default_size(GTK_WINDOW(window), 1024, 768);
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
