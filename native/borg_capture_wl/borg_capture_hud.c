/* borg-capture-hud: Wayland layer-shell recording HUD for `borg capture`.
 * Contract: docs/borg/tui_capture_contract.md §7.6. Reads NDJSON state on stdin,
 * writes NDJSON pointer events on stdout; `--render-png` renders offscreen. */
#define _GNU_SOURCE
#include "borg_capture_hud.h"

#include <glib.h>
#include <math.h>
#include <pango/pangocairo.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

/* ---------------------------------------------------------------- JSON --- */

typedef enum { J_NULL, J_BOOL, J_NUM, J_STR, J_ARR, J_OBJ } jtype;
typedef struct jv {
    jtype t;
    bool b;
    double n;
    char *s;
    struct jv *items; /* array items or object values */
    char **keys;      /* object keys */
    int len;
} jv;

typedef struct {
    const char *p, *end;
    int depth;
} jparser;

static void jfree(jv *v) {
    for (int i = 0; i < v->len; i++) {
        jfree(&v->items[i]);
        if (v->keys) free(v->keys[i]);
    }
    free(v->items);
    free(v->keys);
    free(v->s);
}

static void jws(jparser *P) {
    while (P->p < P->end && (*P->p == ' ' || *P->p == '\t' || *P->p == '\n' || *P->p == '\r')) P->p++;
}

static int hex4(const char *p, unsigned *out) {
    *out = 0;
    for (int i = 0; i < 4; i++) {
        char c = p[i];
        unsigned d = c >= '0' && c <= '9' ? (unsigned)(c - '0')
                     : c >= 'a' && c <= 'f' ? (unsigned)(c - 'a' + 10)
                     : c >= 'A' && c <= 'F' ? (unsigned)(c - 'A' + 10)
                                            : 99;
        if (d == 99) return -1;
        *out = *out * 16 + d;
    }
    return 0;
}

static int jstring(jparser *P, char **out) {
    if (P->p >= P->end || *P->p != '"') return -1;
    P->p++;
    GString *g = g_string_new(NULL);
    while (P->p < P->end && *P->p != '"') {
        unsigned char c = (unsigned char)*P->p++;
        if (c < 0x20) goto fail;
        if (c != '\\') {
            g_string_append_c(g, (char)c);
            continue;
        }
        if (P->p >= P->end) goto fail;
        char e = *P->p++;
        switch (e) {
        case '"': case '\\': case '/': g_string_append_c(g, e); break;
        case 'b': g_string_append_c(g, '\b'); break;
        case 'f': g_string_append_c(g, '\f'); break;
        case 'n': g_string_append_c(g, '\n'); break;
        case 'r': g_string_append_c(g, '\r'); break;
        case 't': g_string_append_c(g, '\t'); break;
        case 'u': {
            unsigned cp, lo;
            if (P->end - P->p < 4 || hex4(P->p, &cp) < 0) goto fail;
            P->p += 4;
            if (cp >= 0xD800 && cp <= 0xDBFF) {
                if (P->end - P->p < 6 || P->p[0] != '\\' || P->p[1] != 'u' || hex4(P->p + 2, &lo) < 0 || lo < 0xDC00 ||
                    lo > 0xDFFF)
                    goto fail;
                P->p += 6;
                cp = 0x10000 + ((cp - 0xD800) << 10) + (lo - 0xDC00);
            } else if (cp >= 0xDC00 && cp <= 0xDFFF) {
                goto fail;
            }
            g_string_append_unichar(g, cp ? (gunichar)cp : 0xFFFD);
            break;
        }
        default: goto fail;
        }
    }
    if (P->p >= P->end) goto fail;
    P->p++;
    if (!g_utf8_validate(g->str, (gssize)g->len, NULL)) {
        char *valid = g_utf8_make_valid(g->str, (gssize)g->len);
        *out = strdup(valid);
        g_free(valid);
    } else {
        *out = strdup(g->str);
    }
    g_string_free(g, TRUE);
    return 0;
fail:
    g_string_free(g, TRUE);
    return -1;
}

static int jvalue(jparser *P, jv *v);

static int jcontainer(jparser *P, jv *v, bool obj) {
    char close = obj ? '}' : ']';
    int cap = 0;
    v->t = obj ? J_OBJ : J_ARR;
    P->p++;
    jws(P);
    if (P->p < P->end && *P->p == close) {
        P->p++;
        return 0;
    }
    for (;;) {
        if (v->len == cap) {
            cap = cap ? cap * 2 : 4;
            v->items = realloc(v->items, sizeof *v->items * (size_t)cap);
            if (obj) v->keys = realloc(v->keys, sizeof *v->keys * (size_t)cap);
            if (!v->items || (obj && !v->keys)) return -1;
        }
        char *key = NULL;
        if (obj) {
            jws(P);
            if (jstring(P, &key) < 0) return -1;
            jws(P);
            if (P->p >= P->end || *P->p != ':') {
                free(key);
                return -1;
            }
            P->p++;
        }
        memset(&v->items[v->len], 0, sizeof v->items[0]);
        if (obj) v->keys[v->len] = key;
        v->len++;
        if (jvalue(P, &v->items[v->len - 1]) < 0) return -1;
        jws(P);
        if (P->p < P->end && *P->p == ',') {
            P->p++;
            continue;
        }
        if (P->p < P->end && *P->p == close) {
            P->p++;
            return 0;
        }
        return -1;
    }
}

static int jvalue(jparser *P, jv *v) {
    jws(P);
    if (P->p >= P->end || ++P->depth > 32) return -1;
    int rc = -1;
    size_t left = (size_t)(P->end - P->p);
    char c = *P->p;
    if (c == '{' || c == '[') {
        rc = jcontainer(P, v, c == '{');
    } else if (c == '"') {
        v->t = J_STR;
        rc = jstring(P, &v->s);
    } else if (left >= 4 && !memcmp(P->p, "true", 4)) {
        v->t = J_BOOL, v->b = true, P->p += 4, rc = 0;
    } else if (left >= 5 && !memcmp(P->p, "false", 5)) {
        v->t = J_BOOL, P->p += 5, rc = 0;
    } else if (left >= 4 && !memcmp(P->p, "null", 4)) {
        v->t = J_NULL, P->p += 4, rc = 0;
    } else if (c == '-' || (c >= '0' && c <= '9')) {
        char tmp[64];
        size_t n = 0;
        while (P->p + n < P->end && n < sizeof tmp - 1 && strchr("+-.eE0123456789", P->p[n])) n++;
        memcpy(tmp, P->p, n);
        tmp[n] = 0;
        char *endp;
        v->t = J_NUM;
        v->n = strtod(tmp, &endp);
        if (endp == tmp + n && isfinite(v->n)) P->p += n, rc = 0;
    }
    P->depth--;
    return rc;
}

static const jv *jget(const jv *o, const char *k) {
    for (int i = 0; o->t == J_OBJ && i < o->len; i++)
        if (!strcmp(o->keys[i], k)) return &o->items[i];
    return NULL;
}

static const jv *jget2(const jv *o, const char *a, const char *b) {
    const jv *v = jget(o, a);
    return v ? v : jget(o, b);
}

/* ---------------------------------------------------------------- state -- */

void hud_state_init(hud_state *s) {
    memset(s, 0, sizeof *s);
    s->scroll_switch = true;
}

static void target_free(hud_target *t) {
    free(t->workspace), free(t->title), free(t->status), free(t->prompt), free(t->response);
    memset(t, 0, sizeof *t);
}

void hud_state_free(hud_state *s) {
    for (int i = 0; i < s->n_targets; i++) target_free(&s->targets[i]);
    free(s->summary), free(s->context), free(s->message), free(s->error), free(s->transcript), free(s->thumbnail);
    free(s->scroll_hint);
    hud_state_init(s);
}

/* Present string sets, null clears, absent keeps. */
static void set_str(char **dst, const jv *v) {
    if (!v || (v->t != J_STR && v->t != J_NULL)) return;
    free(*dst);
    *dst = v->t == J_STR ? strdup(v->s) : NULL;
}

static bool num(const jv *v, double *out) {
    if (!v || v->t != J_NUM) return false;
    *out = v->n;
    return true;
}

static hud_status_kind kind_of(const char *s) {
    if (!s) return HUD_IDLE;
    if (!strcmp(s, "approval") || !strcmp(s, "failed") || !strcmp(s, "attention") || !strcmp(s, "question"))
        return HUD_ATTENTION;
    if (!strcmp(s, "running")) return HUD_RUNNING;
    if (!strcmp(s, "detached") || !strcmp(s, "stopped")) return HUD_DETACHED;
    return HUD_IDLE;
}

static void apply(hud_state *s, const jv *o) {
    const jv *v;
    double d;
    if ((v = jget(o, "phase")) && v->t == J_STR) {
        static const char *names[] = {"recording", "transcribing", "sending", "sent", "error"};
        for (int i = 0; i < 5; i++)
            if (!g_ascii_strcasecmp(v->s, names[i])) s->phase = (hud_phase)i;
        if (!g_ascii_strcasecmp(v->s, "rec")) s->phase = HUD_RECORDING;
    }
    if ((v = jget(o, "level"))) {
        if (v->t == J_ARR && v->len > 0) v = &v->items[v->len - 1]; /* history: newest sample last */
        if (num(v, &d)) s->level = d < 0 ? 0 : d > 1 ? 1 : d, s->level_fresh = true;
    }
    if ((v = jget(o, "targets")) && v->t == J_ARR) {
        for (int i = 0; i < s->n_targets; i++) target_free(&s->targets[i]);
        s->n_targets = 0;
        for (int i = 0; i < v->len && s->n_targets < HUD_MAX_TARGETS; i++) {
            const jv *t = &v->items[i];
            if (t->t != J_OBJ) continue;
            hud_target *h = &s->targets[s->n_targets++];
            set_str(&h->workspace, jget2(t, "workspace", "workspace_label"));
            set_str(&h->title, jget(t, "title"));
            set_str(&h->status, jget2(t, "status", "status_label"));
            set_str(&h->prompt, jget2(t, "prompt", "latest_prompt"));
            set_str(&h->response, jget2(t, "response", "latest_response"));
            const jv *k = jget(t, "kind");
            h->kind = kind_of(k && k->t == J_STR ? k->s : h->status);
            const jv *f = jget2(t, "focused", "was_last_focused");
            h->focused = f && f->t == J_BOOL && f->b;
        }
    }
    if (num(jget2(o, "selected_idx", "selected"), &d)) s->selected_idx = d < 0 ? 0 : d > 1e6 ? 1000000 : (int)d;
    if (num(jget(o, "elapsed_ms"), &d)) s->elapsed_ms = d < 0 ? 0 : (long long)fmin(d, 1e12);
    if (num(jget(o, "frame_count"), &d)) s->frame_count = d < 0 ? 0 : (int)fmin(d, 1e6);
    if (num(jget(o, "duration_ms"), &d)) s->duration_ms = d < 0 ? 0 : (long long)fmin(d, 1e12);
    set_str(&s->summary, jget(o, "summary"));
    set_str(&s->context, jget(o, "context"));
    set_str(&s->message, jget(o, "message"));
    set_str(&s->error, jget(o, "error"));
    set_str(&s->transcript, jget(o, "transcript"));
    set_str(&s->thumbnail, jget(o, "thumbnail"));
    set_str(&s->scroll_hint, jget(o, "scroll_hint"));
    if ((v = jget(o, "scroll_switch")) && v->t == J_BOOL) s->scroll_switch = v->b;
    if ((v = jget(o, "close")) && v->t == J_BOOL) s->close = v->b;
    if (s->selected_idx >= s->n_targets) s->selected_idx = s->n_targets ? s->n_targets - 1 : 0;
}

int hud_state_apply_json(hud_state *s, const char *json, size_t len) {
    jparser P = {json, json + len, 0};
    jv root = {0};
    int rc = jvalue(&P, &root);
    jws(&P);
    if (rc == 0 && P.p == P.end && root.t == J_OBJ) apply(s, &root);
    else rc = -1;
    jfree(&root);
    return rc;
}

/* --------------------------------------------------------------- render -- */

typedef struct { unsigned char r, g, b, a; } col;
#define RGBA(r, g, b, a) ((col){r, g, b, a})

static const double CX = HUD_SHADOW_PAD, CY = HUD_SHADOW_PAD, PAD_X = 16, RADIUS = 16;

static void source(cairo_t *cr, col c) { cairo_set_source_rgba(cr, c.r / 255.0, c.g / 255.0, c.b / 255.0, c.a / 255.0); }

static void rr_path(cairo_t *cr, double x, double y, double w, double h, double r) {
    r = fmax(0, fmin(r, fmin(w, h) / 2));
    cairo_new_sub_path(cr);
    cairo_arc(cr, x + w - r, y + r, r, -M_PI / 2, 0);
    cairo_arc(cr, x + w - r, y + h - r, r, 0, M_PI / 2);
    cairo_arc(cr, x + r, y + h - r, r, M_PI / 2, M_PI);
    cairo_arc(cr, x + r, y + r, r, M_PI, 3 * M_PI / 2);
    cairo_close_path(cr);
}

static void fill_rr(cairo_t *cr, double x, double y, double w, double h, double r, col c) {
    if (w <= 0 || h <= 0) return;
    rr_path(cr, x, y, w, h, r);
    source(cr, c);
    cairo_fill(cr);
}

static void stroke_rr(cairo_t *cr, double x, double y, double w, double h, double r, double lw, col c) {
    if (w <= 0 || h <= 0) return;
    rr_path(cr, x, y, w, h, r);
    source(cr, c);
    cairo_set_line_width(cr, lw);
    cairo_stroke(cr);
}

static void fill_circle(cairo_t *cr, double x, double y, double r, col c) {
    cairo_new_sub_path(cr);
    cairo_arc(cr, x, y, r, 0, 2 * M_PI);
    source(cr, c);
    cairo_fill(cr);
}

static void set_font(PangoLayout *L, double px, PangoWeight w) {
    PangoFontDescription *d = pango_font_description_from_string("Sans");
    pango_font_description_set_weight(d, w);
    pango_font_description_set_absolute_size(d, px * PANGO_SCALE);
    pango_layout_set_font_description(L, d);
    pango_font_description_free(d);
}

static double measure(PangoLayout *L, const char *s, double px, PangoWeight w) {
    if (!s || !*s) return 0;
    set_font(L, px, w);
    pango_layout_set_width(L, -1);
    pango_layout_set_height(L, -1);
    pango_layout_set_ellipsize(L, PANGO_ELLIPSIZE_NONE);
    pango_layout_set_text(L, s, -1);
    int lw, lh;
    pango_layout_get_size(L, &lw, &lh);
    return lw / (double)PANGO_SCALE;
}

/* Text box at (x,y) of max_w x max_h; single-line text is vertically centred in
 * a line box of `lh`. */
static void text(cairo_t *cr, PangoLayout *L, const char *s, double x, double y, double max_w, double max_h, double px,
                 double lh, PangoWeight w, col c, bool wrap) {
    if (!s || !*s || max_w <= 1 || max_h <= 1) return;
    set_font(L, px, w);
    pango_layout_set_text(L, s, -1);
    pango_layout_set_width(L, (int)(max_w * PANGO_SCALE));
    pango_layout_set_wrap(L, PANGO_WRAP_WORD_CHAR);
    pango_layout_set_height(L, wrap ? (int)(max_h * PANGO_SCALE) : -1);
    pango_layout_set_ellipsize(L, PANGO_ELLIPSIZE_END);
    PangoRectangle ink, logical;
    pango_layout_line_get_extents(pango_layout_get_line_readonly(L, 0), &ink, &logical);
    double line_h = logical.height / (double)PANGO_SCALE;
    cairo_move_to(cr, x, y + (lh - line_h) / 2);
    source(cr, c);
    pango_cairo_show_layout(cr, L);
}

/* First `max` characters, trailing whitespace trimmed, plus "…" when cut. */
static char *trunc_chars(const char *s, long max) {
    if (!s) return g_strdup("");
    if (g_utf8_strlen(s, -1) <= max) return g_strdup(s);
    const char *cut = g_utf8_offset_to_pointer(s, max);
    char *head = g_strndup(s, (gsize)(cut - s));
    g_strchomp(head);
    char *out = g_strconcat(head, "…", NULL);
    g_free(head);
    return out;
}

static void text_trunc(cairo_t *cr, PangoLayout *L, const char *s, long max, double x, double y, double mw, double mh,
                       double px, double lh, PangoWeight w, col c, bool wrap) {
    char *t = trunc_chars(s, max);
    text(cr, L, t, x, y, mw, mh, px, lh, w, c, wrap);
    g_free(t);
}

static const char *summary_of(const hud_state *s, char *buf, size_t n) {
    if (s->summary) return s->summary;
    if (s->frame_count > 1) {
        snprintf(buf, n, "%d frames · %.1fs", s->frame_count, (double)s->duration_ms / 1000.0);
        return buf;
    }
    return s->frame_count == 1 ? "Screenshot captured" : "";
}

static bool has_strip(const hud_state *s) {
    char buf[64];
    return s->thumbnail || *summary_of(s, buf, sizeof buf);
}

static int sel_of(const hud_state *s) {
    return s->n_targets ? (s->selected_idx < s->n_targets ? s->selected_idx : s->n_targets - 1) : 0;
}

/* Sliding window of up to 4 rows centred on the selection. */
static int session_window(int total, int sel, int *rows, int *hidden) {
    int max_rows = total < HUD_MAX_ROWS ? total : HUD_MAX_ROWS;
    int start = 0;
    if (total > max_rows) {
        start = sel - max_rows / 2;
        if (start < 0) start = 0;
        if (start + max_rows > total) start = total - max_rows;
    }
    for (int i = 0; i < max_rows; i++) rows[i] = start + i;
    *hidden = total - max_rows;
    return max_rows;
}

static double selected_card_h(const hud_target *t) {
    double h = 38 + (t->prompt ? 17 : 0) + (t->response ? 17 : 0);
    return h < 48 ? 48 : h;
}

static bool show_list(const hud_state *s) { return s->phase == HUD_RECORDING && s->n_targets > 1; }

int hud_logical_height(const hud_state *s) {
    double h = 46;
    if (has_strip(s)) h += 68;
    switch (s->phase) {
    case HUD_SENT: h += s->transcript ? 82 : 54; break;
    case HUD_ERROR: h += 64; break;
    default:
        if (s->n_targets) {
            int sel = sel_of(s);
            h += 24;
            if (show_list(s)) {
                int rows[HUD_MAX_ROWS], hidden, n = session_window(s->n_targets, sel, rows, &hidden);
                for (int i = 0; i < n; i++) h += (i ? 6 : 0) + (rows[i] == sel ? selected_card_h(&s->targets[sel]) : 38);
                if (hidden > 0) h += 20;
            } else {
                h += selected_card_h(&s->targets[sel]);
            }
        }
        h += 14;
    }
    return (int)ceil(h + 2 * HUD_SHADOW_PAD);
}

cairo_surface_t *hud_load_thumbnail(const char *path) {
    if (!path) return NULL;
    cairo_surface_t *img = cairo_image_surface_create_from_png(path);
    if (cairo_surface_status(img) != CAIRO_STATUS_SUCCESS || cairo_image_surface_get_width(img) <= 0) {
        cairo_surface_destroy(img);
        return NULL;
    }
    return img;
}

static void draw_session(cairo_t *cr, PangoLayout *L, const hud_target *it, double x, double y, double w, double h,
                         bool selected, bool hovered) {
    col bg = selected ? RGBA(99, 102, 241, 38) : hovered ? RGBA(35, 41, 56, 215) : RGBA(24, 28, 38, 195);
    col border = selected ? RGBA(129, 140, 248, 148) : hovered ? RGBA(255, 255, 255, 42) : RGBA(255, 255, 255, 18);
    fill_rr(cr, x, y, w, h, 10, bg);
    stroke_rr(cr, x + 0.5, y + 0.5, w - 1, h - 1, 10, selected ? 1.2 : 0.8, border);
    if (selected) fill_rr(cr, x + 4, y + 8, 3, fmax(h - 16, 10), 1.5, RGBA(129, 140, 248, 255));

    static const col dots[] = {{52, 211, 153, 255}, {251, 191, 36, 255}, {251, 146, 60, 255}, {148, 163, 184, 210}};
    static const col texts[] = {{110, 231, 183, 235}, {253, 224, 71, 235}, {253, 186, 116, 240}, {148, 163, 184, 210}};
    static const char *defaults[] = {"idle", "running", "attention", "detached"};
    double left = selected ? 16 : 13;
    fill_circle(cr, x + left, selected ? y + 16 : y + 12.5, 3.5, dots[it->kind]);

    const char *status = it->status ? it->status : defaults[it->kind];
    char *badge = it->focused && selected ? g_strdup_printf("%s · focused", status) : g_strdup(status);
    double bt_w = measure(L, badge, 9.8, PANGO_WEIGHT_SEMIBOLD);
    double bw = ceil(bt_w + 15), bx = x + w - bw - 10, by = selected ? y + 7.5 : y + 4.5;
    fill_rr(cr, bx, by, bw, 17, 8.5, RGBA(255, 255, 255, 15));
    text(cr, L, badge, bx + (bw - bt_w) / 2, by + 2, bt_w + 4, 14, 9.8, 12.5, PANGO_WEIGHT_SEMIBOLD, texts[it->kind], false);
    g_free(badge);

    double tx = x + left + 10, tw = fmax(bx - tx - 8, 90);
    char *title = g_strdup_printf("%s · %s", it->workspace ? it->workspace : "", it->title ? it->title : "");
    long max_title = (long)fmax(tw / 6.7, 16);
    double pw = w - left - 12;
    if (selected) {
        text_trunc(cr, L, title, max_title, tx, y + 8.5, tw, 17, 12.5, 16, PANGO_WEIGHT_SEMIBOLD, RGBA(248, 250, 252, 255),
                   false);
        double ly = y + 29;
        long max_prev = (long)fmax(pw / 5.9, 24);
        if (it->prompt) {
            char *p = g_strdup_printf("You: %s", it->prompt);
            text_trunc(cr, L, p, max_prev, x + left, ly, pw, 15, 11, 14.5, PANGO_WEIGHT_NORMAL, RGBA(203, 213, 225, 235),
                       false);
            g_free(p);
            ly += 17;
        }
        if (it->response) {
            char *p = g_strdup_printf("Borg: %s", it->response);
            text_trunc(cr, L, p, max_prev, x + left, ly, pw, 15, 11, 14.5, PANGO_WEIGHT_NORMAL, RGBA(148, 163, 184, 210),
                       false);
            g_free(p);
        }
    } else {
        text_trunc(cr, L, title, max_title, tx, y + 5, tw, 15, 11.5, 14.5, PANGO_WEIGHT_MEDIUM, RGBA(203, 213, 225, 225),
                   false);
        char *snip = it->prompt ? g_strdup_printf("You: %s", it->prompt)
                     : it->response ? g_strdup_printf("Borg: %s", it->response)
                                    : NULL;
        if (snip)
            text_trunc(cr, L, snip, (long)fmax(pw / 5.7, 24), x + left, y + 21, pw, 14, 10.5, 13.5, PANGO_WEIGHT_NORMAL,
                       RGBA(148, 163, 184, 185), false);
        g_free(snip);
    }
    g_free(title);
}

void hud_draw(cairo_surface_t *target, const hud_state *s, int scale, const hud_anim *a, cairo_surface_t *thumb,
              hud_layout *out) {
    hud_layout lay;
    memset(&lay, 0, sizeof lay);
    cairo_t *cr = cairo_create(target);
    cairo_set_operator(cr, CAIRO_OPERATOR_CLEAR);
    cairo_paint(cr);
    cairo_set_operator(cr, CAIRO_OPERATOR_OVER);
    cairo_scale(cr, scale, scale);
    PangoLayout *L = pango_cairo_create_layout(cr);
    cairo_font_options_t *fo = cairo_font_options_create();
    cairo_font_options_set_antialias(fo, CAIRO_ANTIALIAS_GRAY);
    cairo_font_options_set_hint_metrics(fo, CAIRO_HINT_METRICS_OFF);
    pango_cairo_context_set_font_options(pango_layout_get_context(L), fo);
    cairo_font_options_destroy(fo);
    pango_layout_context_changed(L);

    double H = hud_logical_height(s), card_h = H - 2 * HUD_SHADOW_PAD, t = a->t;
    static const double shadow[6][3] = {{9.5, 4.5, 7}, {7.2, 3.4, 10}, {5.2, 2.5, 13},
                                        {3.5, 1.7, 17}, {2.0, 1.0, 22}, {0.9, 0.5, 28}};
    for (int i = 0; i < 6; i++) {
        double sp = shadow[i][0];
        fill_rr(cr, CX - sp, CY - sp + shadow[i][1], HUD_CARD_W + 2 * sp, card_h + 2 * sp, RADIUS + 0.45 * sp,
                RGBA(0, 0, 0, (unsigned char)shadow[i][2]));
    }
    fill_rr(cr, CX, CY, HUD_CARD_W, card_h, RADIUS, RGBA(17, 20, 27, 242));
    stroke_rr(cr, CX + 0.5, CY + 0.5, HUD_CARD_W - 1, card_h - 1, RADIUS, 1, RGBA(255, 255, 255, 34));

    /* Header */
    static const struct { col bg, dot, label; const char *name; } phases[] = {
        {{239, 68, 68, 42}, {239, 68, 68, 255}, {252, 165, 165, 255}, "REC"},
        {{56, 189, 248, 42}, {56, 189, 248, 255}, {125, 211, 252, 255}, "TRANSCRIBING"},
        {{129, 140, 248, 44}, {129, 140, 248, 255}, {199, 210, 254, 255}, "SENDING"},
        {{34, 197, 94, 44}, {34, 197, 94, 255}, {134, 239, 172, 255}, "SENT"},
        {{244, 63, 94, 46}, {244, 63, 94, 255}, {253, 164, 175, 255}, "ERROR"},
    };
    const double hy = CY + 11;
    bool rec = s->phase == HUD_RECORDING, animating = rec || s->phase == HUD_TRANSCRIBING;
    const char *label = phases[s->phase].name;
    double pill_w = ceil(22 + measure(L, label, 11, PANGO_WEIGHT_BOLD) + 11), pill_x = CX + PAD_X;
    fill_rr(cr, pill_x, hy, pill_w, 24, 12, phases[s->phase].bg);
    col dot = phases[s->phase].dot;
    if (animating) {
        double p = 0.5 + 0.5 * sin(t * 2 * M_PI * 1.15);
        fill_circle(cr, pill_x + 12, hy + 12, 4.5 + 3.2 * p, RGBA(dot.r, dot.g, dot.b, (unsigned char)lround(110 * (1 - 0.65 * p))));
    }
    fill_circle(cr, pill_x + 12, hy + 12, 4, dot);
    text(cr, L, label, pill_x + 22, hy + 4.5, pill_w - 26, 15, 11, 14, PANGO_WEIGHT_BOLD, phases[s->phase].label, false);
    if (rec) {
        long long secs = (long long)fmax(t, 0);
        char timer[32];
        snprintf(timer, sizeof timer, "%lld:%02lld", secs / 60, secs % 60);
        text(cr, L, timer, pill_x + pill_w + 10, hy + 3.5, 96, 18, 12.5, 16, PANGO_WEIGHT_SEMIBOLD, RGBA(226, 232, 240, 235),
             false);
    }
    double right = CX + HUD_CARD_W - PAD_X, cancel_left = right;
    if (rec) {
        double bx = right - 24;
        lay.has_cancel = true;
        lay.cancel = (hud_rect){bx - 4, hy - 4, 32, 32};
        fill_rr(cr, bx, hy, 24, 24, 12, a->hover_cancel ? RGBA(239, 68, 68, 72) : RGBA(255, 255, 255, 16));
        source(cr, a->hover_cancel ? RGBA(254, 202, 202, 255) : RGBA(148, 163, 184, 220));
        cairo_set_line_width(cr, 1.5);
        cairo_set_line_cap(cr, CAIRO_LINE_CAP_ROUND);
        double mx = bx + 12, my = hy + 12;
        cairo_move_to(cr, mx - 4, my - 4), cairo_line_to(cr, mx + 4, my + 4);
        cairo_move_to(cr, mx + 4, my - 4), cairo_line_to(cr, mx - 4, my + 4);
        cairo_stroke(cr);
        cancel_left = bx - 12;
        static const double weights[7] = {0.45, 0.72, 0.92, 1.0, 0.92, 0.72, 0.45};
        double start = cancel_left - (7 * 3 + 6 * 3), mic = a->mic;
        for (int i = 0; i < 7; i++) {
            double wave = 0.5 + 0.5 * sin(t * 7.5 + i * 0.95);
            double amp = fmax(mic * weights[i] * (0.65 + 0.35 * wave), 0.14 * weights[i] * (0.5 + 0.5 * wave));
            amp = fmin(fmax(amp, 0.10), 1.0);
            double bh = 4 + 15 * amp;
            fill_rr(cr, start + i * 6, hy + 12 - bh / 2, 3, bh, 1.5,
                    mic > 0.08 ? RGBA(248, 113, 113, (unsigned char)(150 + mic * 105)) : RGBA(148, 163, 184, 120));
        }
    } else if (s->phase == HUD_TRANSCRIBING) {
        double bx = cancel_left - 68, ph = t * 1.4 - floor(t * 1.4);
        fill_rr(cr, bx, hy + 10, 68, 4, 2, RGBA(255, 255, 255, 22));
        fill_rr(cr, bx + ph * (68 - 24), hy + 10, 24, 4, 2, RGBA(56, 189, 248, 220));
    }

    double y = CY + 46, ix = CX + PAD_X, iw = HUD_CARD_W - 2 * PAD_X;
    /* Preview strip */
    if (has_strip(s)) {
        fill_rr(cr, ix, y, iw, 1, 0.5, RGBA(255, 255, 255, 18));
        double sy = y + 9, tx = ix;
        if (thumb) {
            double w = cairo_image_surface_get_width(thumb), h = cairo_image_surface_get_height(thumb);
            double k = fmax(88 / w, 50 / h);
            cairo_save(cr);
            rr_path(cr, tx, sy, 88, 50, 6);
            cairo_clip(cr);
            cairo_translate(cr, tx + (88 - w * k) / 2, sy + (50 - h * k) / 2);
            cairo_scale(cr, k, k);
            cairo_set_source_surface(cr, thumb, 0, 0);
            cairo_pattern_set_filter(cairo_get_source(cr), CAIRO_FILTER_GOOD);
            cairo_paint(cr);
            cairo_restore(cr);
            stroke_rr(cr, tx, sy, 88, 50, 6, 1, RGBA(255, 255, 255, 36));
            if (s->frame_count > 1) {
                char badge[24];
                snprintf(badge, sizeof badge, "%df", s->frame_count);
                double bx = tx + 88 - 28 - 3, by = sy + 50 - 15 - 3;
                fill_rr(cr, bx, by, 28, 15, 4, RGBA(10, 12, 18, 215));
                text(cr, L, badge, bx + 5, by + 1.5, 20, 13, 10, 12, PANGO_WEIGHT_BOLD, RGBA(253, 224, 71, 255), false);
            }
            tx += 88 + 12;
        }
        double tw = fmax(CX + HUD_CARD_W - PAD_X - tx, 80);
        char buf[64];
        const char *sum = summary_of(s, buf, sizeof buf);
        char *line = s->context ? g_strdup_printf("%s  ·  %s", sum, s->context) : g_strdup(sum);
        text_trunc(cr, L, line, 46, tx, sy + 5, tw, 18, 13, 17, PANGO_WEIGHT_SEMIBOLD, RGBA(241, 245, 249, 250), false);
        g_free(line);
        static const char *hints[] = {"Click MouseForward to stop & send · Right-click to cancel",
                                      "Transcribing speech on local GPU…", "Delivering capture to session…", "", ""};
        text_trunc(cr, L, s->message ? s->message : hints[s->phase], 54, tx, sy + 26, tw, 18, 11.5, 15,
                   PANGO_WEIGHT_NORMAL, RGBA(148, 163, 184, 235), false);
        y += 68;
    }

    /* Body */
    int sel = sel_of(s);
    if (s->phase == HUD_SENT) {
        double bh = s->transcript ? 68 : 40;
        fill_rr(cr, ix, y, iw, bh, 10, RGBA(34, 197, 94, 26));
        stroke_rr(cr, ix, y, iw, bh, 10, 1, RGBA(74, 222, 128, 86));
        fill_rr(cr, ix + 4, y + 9, 3, bh - 18, 1.5, RGBA(34, 197, 94, 245));
        char *line = s->n_targets ? g_strdup_printf("Sent to %s · %s", s->targets[sel].workspace ? s->targets[sel].workspace : "",
                                                    s->targets[sel].title ? s->targets[sel].title : "")
                                  : g_strdup("Delivered to session");
        text_trunc(cr, L, line, 52, ix + 12, y + 10, iw - 22, 18, 12.5, 16, PANGO_WEIGHT_SEMIBOLD, RGBA(187, 247, 208, 255),
                   false);
        g_free(line);
        if (s->transcript) {
            char *cut = trunc_chars(s->transcript, 92);
            char *q = g_strdup_printf("“%s”", cut);
            text(cr, L, q, ix + 12, y + 30, iw - 22, 32, 11.5, 15, PANGO_WEIGHT_NORMAL, RGBA(226, 232, 240, 235), true);
            g_free(q), g_free(cut);
        }
    } else if (s->phase == HUD_ERROR) {
        fill_rr(cr, ix, y, iw, 50, 10, RGBA(244, 63, 94, 30));
        stroke_rr(cr, ix, y, iw, 50, 10, 1, RGBA(251, 113, 133, 90));
        text_trunc(cr, L, s->error ? s->error : "Capture failed", 110, ix + 12, y + 9, iw - 24, 34, 12, 15.5,
                   PANGO_WEIGHT_MEDIUM, RGBA(254, 205, 211, 250), true);
    } else if (s->n_targets) {
        bool list = show_list(s);
        text(cr, L, "SEND TO", ix, y + 4, 100, 15, 10, 13, PANGO_WEIGHT_BOLD, RGBA(148, 163, 184, 195), false);
        if (list) {
            char *hint = g_strdup_printf("%d / %d  ·  %s", sel + 1, s->n_targets,
                                         s->scroll_switch ? (s->scroll_hint ? s->scroll_hint : "Scroll to switch")
                                                          : "Click to switch");
            double hw = fmin(measure(L, hint, 10.5, PANGO_WEIGHT_SEMIBOLD), iw - 80);
            text(cr, L, hint, ix + iw - hw, y + 3.5, hw + 4, 15, 10.5, 13, PANGO_WEIGHT_SEMIBOLD, RGBA(165, 180, 252, 235),
                 false);
            g_free(hint);
        }
        y += 24;
        int rows[HUD_MAX_ROWS] = {sel}, hidden = 0, n = list ? session_window(s->n_targets, sel, rows, &hidden) : 1;
        for (int i = 0; i < n; i++) {
            if (i) y += 6;
            const hud_target *it = &s->targets[rows[i]];
            double rh = rows[i] == sel ? selected_card_h(it) : 38;
            if (list) {
                lay.row_idx[lay.n_rows] = rows[i];
                lay.rows[lay.n_rows++] = (hud_rect){ix, y, iw, rh};
            }
            draw_session(cr, L, it, ix, y, iw, rh, rows[i] == sel, a->hover_row == rows[i]);
            y += rh;
        }
        if (hidden > 0) {
            char *more = g_strdup_printf("+%d more open session(s) — keep scrolling", hidden);
            text(cr, L, more, ix + 4, y + 5, iw, 14, 10.5, 13, PANGO_WEIGHT_NORMAL, RGBA(148, 163, 184, 175), false);
            g_free(more);
        }
    }

    g_object_unref(L);
    cairo_destroy(cr);
    cairo_surface_flush(target);
    if (out) *out = lay;
}

#ifndef BORG_HUD_NO_MAIN
/* ------------------------------------------------------------- wayland --- */
#include <errno.h>
#include <limits.h>
#include <poll.h>
#include <signal.h>
#include <stdio.h>
#include <sys/mman.h>
#include <time.h>
#include <unistd.h>
#include <wayland-client.h>

#include "wlr-layer-shell-unstable-v1-client-protocol.h"

#define BTN_LEFT 0x110
#define BTN_RIGHT 0x111

typedef struct output {
    struct wl_output *wl;
    uint32_t name;
    int scale;
    bool entered;
    struct output *next;
} output;

typedef struct {
    struct wl_buffer *buf;
    void *data;
    size_t size;
    int w, h;
    bool busy;
} slot;

typedef struct {
    struct wl_display *dpy;
    struct wl_registry *reg;
    struct wl_compositor *comp;
    struct wl_shm *shm;
    struct zwlr_layer_shell_v1 *shell;
    struct wl_seat *seat;
    uint32_t seat_version;
    struct wl_pointer *ptr;
    struct wl_surface *surf;
    struct zwlr_layer_surface_v1 *ls;
    output *outputs;
    slot slots[2];
    bool configured, closed, ready, dirty, quit;
    int height;
    hud_state st;
    hud_layout lay;
    double px, py, mic;
    bool inside, hover_cancel;
    int hover_row;
    int acc120, frame_steps;
    double accpx, frame_px;
    bool frame_discrete;
    cairo_surface_t *thumb;
    char *thumb_path;
    double anchor_s; /* monotonic time at which st.elapsed_ms was received */
    char *line;
    size_t line_len, line_cap;
} app;

static double now_s(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (double)ts.tv_sec + ts.tv_nsec / 1e9;
}

static void emit(app *A, const char *json) {
    if (fputs(json, stdout) < 0 || fputc('\n', stdout) < 0 || fflush(stdout) != 0) A->quit = true;
}

static void emit_unavailable(const char *reason) {
    printf("{\"event\":\"unavailable\",\"reason\":\"%s\"}\n", reason);
    fflush(stdout);
}

/* Apply complete stdin lines; returns false on EOF / close request. */
static bool read_stdin(app *A) {
    char buf[4096];
    ssize_t n = read(STDIN_FILENO, buf, sizeof buf);
    if (n == 0) return false;
    if (n < 0) return errno == EINTR || errno == EAGAIN;
    for (ssize_t i = 0; i < n; i++) {
        if (buf[i] != '\n') {
            if (A->line_len + 1 >= A->line_cap) {
                if (A->line_cap >= (1u << 20)) { /* drop oversized lines */
                    A->line_len = 0;
                    continue;
                }
                A->line_cap = A->line_cap ? A->line_cap * 2 : 4096;
                A->line = realloc(A->line, A->line_cap);
                if (!A->line) return false;
            }
            A->line[A->line_len++] = buf[i];
            continue;
        }
        long long prev = A->st.elapsed_ms;
        A->st.elapsed_ms = LLONG_MIN;
        if (A->line_len && hud_state_apply_json(&A->st, A->line, A->line_len) < 0)
            fprintf(stderr, "borg-capture-hud: ignoring malformed state line\n");
        if (A->st.elapsed_ms == LLONG_MIN) A->st.elapsed_ms = prev;
        else A->anchor_s = now_s();
        A->line_len = 0;
        A->dirty = true;
        if (A->st.close) return false;
    }
    return true;
}

static int cur_scale(app *A) {
    int any = 1, entered = 0;
    for (output *o = A->outputs; o; o = o->next) {
        if (o->scale > any) any = o->scale;
        if (o->entered && o->scale > entered) entered = o->scale;
    }
    int s = entered ? entered : any;
    return s < 1 ? 1 : s > 4 ? 4 : s;
}

static void buffer_release(void *data, struct wl_buffer *b) {
    (void)b;
    ((slot *)data)->busy = false;
}
static const struct wl_buffer_listener buffer_listener = {.release = buffer_release};

static void slot_free(slot *sl) {
    if (sl->buf) wl_buffer_destroy(sl->buf);
    if (sl->data) munmap(sl->data, sl->size);
    memset(sl, 0, sizeof *sl);
}

static bool slot_alloc(app *A, slot *sl, int w, int h) {
    sl->size = (size_t)w * (size_t)h * 4;
    int fd = memfd_create("borg-capture-hud", MFD_CLOEXEC);
    if (fd < 0) return false;
    if (ftruncate(fd, (off_t)sl->size) < 0 ||
        (sl->data = mmap(NULL, sl->size, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0)) == MAP_FAILED) {
        sl->data = NULL;
        close(fd);
        return false;
    }
    struct wl_shm_pool *pool = wl_shm_create_pool(A->shm, fd, (int32_t)sl->size);
    sl->buf = wl_shm_pool_create_buffer(pool, 0, w, h, w * 4, WL_SHM_FORMAT_ARGB8888);
    wl_shm_pool_destroy(pool);
    close(fd);
    wl_buffer_add_listener(sl->buf, &buffer_listener, sl);
    sl->w = w, sl->h = h;
    return true;
}

static void set_input_region(app *A, int h) {
    struct wl_region *r = wl_compositor_create_region(A->comp);
    wl_region_add(r, HUD_SHADOW_PAD, HUD_SHADOW_PAD, HUD_CARD_W, h - 2 * HUD_SHADOW_PAD > 1 ? h - 2 * HUD_SHADOW_PAD : 1);
    wl_surface_set_input_region(A->surf, r);
    wl_region_destroy(r);
}

static bool in_rect(hud_rect r, double x, double y) { return x >= r.x && x <= r.x + r.w && y >= r.y && y <= r.y + r.h; }

static void update_hover(app *A) {
    bool c = A->inside && A->lay.has_cancel && in_rect(A->lay.cancel, A->px, A->py);
    int row = -1;
    for (int i = 0; A->inside && !c && i < A->lay.n_rows; i++)
        if (in_rect(A->lay.rows[i], A->px, A->py)) row = A->lay.row_idx[i];
    if (c != A->hover_cancel || row != A->hover_row) A->hover_cancel = c, A->hover_row = row, A->dirty = true;
}

static void render(app *A) {
    int scale = cur_scale(A), h = hud_logical_height(&A->st);
    if (h != A->height) {
        A->height = h;
        zwlr_layer_surface_v1_set_size(A->ls, HUD_SURFACE_W, (uint32_t)h);
        set_input_region(A, h);
    }
    if ((A->st.thumbnail == NULL) != (A->thumb_path == NULL) ||
        (A->st.thumbnail && strcmp(A->st.thumbnail, A->thumb_path) != 0)) {
        if (A->thumb) cairo_surface_destroy(A->thumb);
        free(A->thumb_path);
        A->thumb_path = A->st.thumbnail ? strdup(A->st.thumbnail) : NULL;
        A->thumb = hud_load_thumbnail(A->thumb_path);
    }
    slot *sl = !A->slots[0].busy ? &A->slots[0] : !A->slots[1].busy ? &A->slots[1] : NULL;
    if (!sl) return; /* both buffers held by the compositor; retry next tick */
    int pw = HUD_SURFACE_W * scale, ph = h * scale;
    if (sl->w != pw || sl->h != ph) {
        slot_free(sl);
        if (!slot_alloc(A, sl, pw, ph)) return;
    }
    if (A->st.phase == HUD_RECORDING) { /* §7.6 level smoothing */
        double raw = A->st.level;
        A->mic = !A->st.level_fresh ? A->mic * 0.86 : raw > A->mic ? 0.42 * A->mic + 0.58 * raw : 0.78 * A->mic + 0.22 * raw;
    } else {
        A->mic = 0;
    }
    A->st.level_fresh = false;
    hud_anim an = {A->st.elapsed_ms / 1000.0 + (now_s() - A->anchor_s), A->mic, A->hover_cancel, A->hover_row};
    cairo_surface_t *cs = cairo_image_surface_create_for_data(sl->data, CAIRO_FORMAT_ARGB32, pw, ph, pw * 4);
    hud_draw(cs, &A->st, scale, &an, A->thumb, &A->lay);
    cairo_surface_destroy(cs);
    wl_surface_set_buffer_scale(A->surf, scale);
    wl_surface_attach(A->surf, sl->buf, 0, 0);
    wl_surface_damage_buffer(A->surf, 0, 0, pw, ph);
    wl_surface_commit(A->surf);
    sl->busy = true;
    A->dirty = false;
    update_hover(A);
    if (!A->ready) A->ready = true, emit(A, "{\"event\":\"ready\"}");
}

/* Listeners */
static void out_geometry(void *d, struct wl_output *o, int32_t x, int32_t y, int32_t pw, int32_t ph, int32_t sp,
                         const char *make, const char *model, int32_t tr) {
    (void)d, (void)o, (void)x, (void)y, (void)pw, (void)ph, (void)sp, (void)make, (void)model, (void)tr;
}
static void out_mode(void *d, struct wl_output *o, uint32_t f, int32_t w, int32_t h, int32_t r) {
    (void)d, (void)o, (void)f, (void)w, (void)h, (void)r;
}
static void out_done(void *d, struct wl_output *o) { (void)d, (void)o; }
static void out_text(void *d, struct wl_output *o, const char *s) { (void)d, (void)o, (void)s; }
static void seat_name(void *d, struct wl_seat *s, const char *n) { (void)d, (void)s, (void)n; }
static void ptr_source(void *d, struct wl_pointer *p, uint32_t s) { (void)d, (void)p, (void)s; }
static void ptr_stop(void *d, struct wl_pointer *p, uint32_t t, uint32_t a) { (void)d, (void)p, (void)t, (void)a; }

static void out_scale(void *data, struct wl_output *wl, int32_t factor) {
    app *A = data;
    for (output *o = A->outputs; o; o = o->next)
        if (o->wl == wl) o->scale = factor, A->dirty = true;
}
static const struct wl_output_listener output_listener = {
    .geometry = out_geometry, .mode = out_mode, .done = out_done, .scale = out_scale, .name = out_text,
    .description = out_text};

static void surf_enter(void *data, struct wl_surface *s, struct wl_output *wl) {
    (void)s;
    app *A = data;
    for (output *o = A->outputs; o; o = o->next)
        if (o->wl == wl) o->entered = true, A->dirty = true;
}
static void surf_leave(void *data, struct wl_surface *s, struct wl_output *wl) {
    (void)s;
    app *A = data;
    for (output *o = A->outputs; o; o = o->next)
        if (o->wl == wl) o->entered = false, A->dirty = true;
}
static const struct wl_surface_listener surface_listener = {.enter = surf_enter, .leave = surf_leave};

static void ls_configure(void *data, struct zwlr_layer_surface_v1 *ls, uint32_t serial, uint32_t w, uint32_t h) {
    (void)w, (void)h;
    app *A = data;
    zwlr_layer_surface_v1_ack_configure(ls, serial);
    A->configured = true;
    A->dirty = true;
}
static void ls_closed(void *data, struct zwlr_layer_surface_v1 *ls) {
    (void)ls;
    ((app *)data)->closed = true;
}
static const struct zwlr_layer_surface_v1_listener layer_listener = {.configure = ls_configure, .closed = ls_closed};

static void flush_scroll(app *A) {
    int steps = 0;
    if (A->frame_discrete) {
        steps += A->frame_steps;
        for (; A->acc120 >= 120; A->acc120 -= 120) steps++;
        for (; A->acc120 <= -120; A->acc120 += 120) steps--;
    } else if (fabs(A->frame_px) > 1e-9) {
        A->accpx += A->frame_px;
        for (; A->accpx >= 14; A->accpx -= 14) steps++;
        for (; A->accpx <= -14; A->accpx += 14) steps--;
    }
    A->frame_discrete = false, A->frame_steps = 0, A->frame_px = 0;
    int n = A->st.n_targets;
    if (!steps || !A->st.scroll_switch || A->st.phase != HUD_RECORDING || n <= 1) return;
    A->st.selected_idx = (((A->st.selected_idx + steps) % n) + n) % n;
    for (int i = 0; i < abs(steps); i++)
        emit(A, steps > 0 ? "{\"event\":\"wheel\",\"delta\":1}" : "{\"event\":\"wheel\",\"delta\":-1}");
    A->dirty = true;
}

static void ptr_enter(void *data, struct wl_pointer *p, uint32_t serial, struct wl_surface *s, wl_fixed_t x, wl_fixed_t y) {
    (void)p, (void)serial, (void)s;
    app *A = data;
    A->inside = true, A->px = wl_fixed_to_double(x), A->py = wl_fixed_to_double(y);
    emit(A, "{\"event\":\"hover\",\"over_hud\":true}");
    update_hover(A);
}
static void ptr_leave(void *data, struct wl_pointer *p, uint32_t serial, struct wl_surface *s) {
    (void)p, (void)serial, (void)s;
    app *A = data;
    A->inside = false;
    emit(A, "{\"event\":\"hover\",\"over_hud\":false}");
    update_hover(A);
}
static void ptr_motion(void *data, struct wl_pointer *p, uint32_t time, wl_fixed_t x, wl_fixed_t y) {
    (void)p, (void)time;
    app *A = data;
    A->px = wl_fixed_to_double(x), A->py = wl_fixed_to_double(y);
    update_hover(A);
}
static void ptr_button(void *data, struct wl_pointer *p, uint32_t serial, uint32_t time, uint32_t button, uint32_t state) {
    (void)p, (void)serial, (void)time;
    app *A = data;
    if (state != WL_POINTER_BUTTON_STATE_PRESSED) return;
    if (button == BTN_RIGHT || (button == BTN_LEFT && A->hover_cancel)) {
        emit(A, "{\"event\":\"cancel\"}");
    } else if (button == BTN_LEFT && A->hover_row >= 0 && A->st.phase == HUD_RECORDING) {
        char ev[64];
        snprintf(ev, sizeof ev, "{\"event\":\"select\",\"index\":%d}", A->hover_row);
        A->st.selected_idx = A->hover_row;
        A->dirty = true;
        emit(A, ev);
    } else if (button == BTN_LEFT && A->st.phase == HUD_RECORDING) {
        emit(A, "{\"event\":\"stop\"}");
    }
}
static void ptr_axis(void *data, struct wl_pointer *p, uint32_t time, uint32_t axis, wl_fixed_t value) {
    (void)p, (void)time;
    app *A = data;
    if (axis != WL_POINTER_AXIS_VERTICAL_SCROLL) return;
    A->frame_px += wl_fixed_to_double(value);
    if (A->seat_version < 5) flush_scroll(A); /* no wl_pointer.frame before v5 */
}
static void ptr_frame(void *data, struct wl_pointer *p) {
    (void)p;
    flush_scroll(data);
}
static void ptr_discrete(void *data, struct wl_pointer *p, uint32_t axis, int32_t discrete) {
    (void)p;
    app *A = data;
    if (axis == WL_POINTER_AXIS_VERTICAL_SCROLL && !A->frame_discrete) A->frame_discrete = true, A->frame_steps += discrete;
}
static void ptr_value120(void *data, struct wl_pointer *p, uint32_t axis, int32_t v120) {
    (void)p;
    app *A = data;
    if (axis == WL_POINTER_AXIS_VERTICAL_SCROLL) A->frame_discrete = true, A->acc120 += v120;
}
static const struct wl_pointer_listener pointer_listener = {
    .enter = ptr_enter, .leave = ptr_leave, .motion = ptr_motion, .button = ptr_button, .axis = ptr_axis,
    .frame = ptr_frame, .axis_source = ptr_source, .axis_stop = ptr_stop, .axis_discrete = ptr_discrete,
    .axis_value120 = ptr_value120};

static void seat_caps(void *data, struct wl_seat *seat, uint32_t caps) {
    app *A = data;
    if ((caps & WL_SEAT_CAPABILITY_POINTER) && !A->ptr) {
        A->ptr = wl_seat_get_pointer(seat);
        wl_pointer_add_listener(A->ptr, &pointer_listener, A);
    }
}
static const struct wl_seat_listener seat_listener = {.capabilities = seat_caps, .name = seat_name};

static uint32_t min_u(uint32_t a, uint32_t b) { return a < b ? a : b; }

static void reg_global(void *data, struct wl_registry *reg, uint32_t name, const char *iface, uint32_t version) {
    app *A = data;
    if (!strcmp(iface, wl_compositor_interface.name) && !A->comp && version >= 4) {
        A->comp = wl_registry_bind(reg, name, &wl_compositor_interface, 4);
    } else if (!strcmp(iface, wl_shm_interface.name) && !A->shm) {
        A->shm = wl_registry_bind(reg, name, &wl_shm_interface, 1);
    } else if (!strcmp(iface, zwlr_layer_shell_v1_interface.name) && !A->shell) {
        A->shell = wl_registry_bind(reg, name, &zwlr_layer_shell_v1_interface, min_u(version, 4));
    } else if (!strcmp(iface, wl_seat_interface.name) && !A->seat) {
        A->seat_version = min_u(version, 8);
        A->seat = wl_registry_bind(reg, name, &wl_seat_interface, A->seat_version);
        wl_seat_add_listener(A->seat, &seat_listener, A);
    } else if (!strcmp(iface, wl_output_interface.name) && version >= 2) {
        output *o = calloc(1, sizeof *o);
        if (!o) return;
        o->wl = wl_registry_bind(reg, name, &wl_output_interface, min_u(version, 4));
        o->name = name, o->scale = 1, o->next = A->outputs, A->outputs = o;
        wl_output_add_listener(o->wl, &output_listener, A);
    }
}
static void reg_remove(void *data, struct wl_registry *reg, uint32_t name) {
    (void)reg;
    app *A = data;
    for (output **pp = &A->outputs; *pp; pp = &(*pp)->next)
        if ((*pp)->name == name) {
            output *o = *pp;
            *pp = o->next;
            wl_output_destroy(o->wl);
            free(o);
            A->dirty = true;
            return;
        }
}
static const struct wl_registry_listener registry_listener = {.global = reg_global, .global_remove = reg_remove};

/* Dispatch Wayland events for up to `timeout_ms`; also reads stdin when asked. */
static bool pump(app *A, int timeout_ms, bool with_stdin) {
    while (wl_display_prepare_read(A->dpy) != 0)
        if (wl_display_dispatch_pending(A->dpy) < 0) return false;
    wl_display_flush(A->dpy);
    struct pollfd p[2] = {{wl_display_get_fd(A->dpy), POLLIN, 0}, {STDIN_FILENO, POLLIN, 0}};
    int n = poll(p, with_stdin ? 2 : 1, timeout_ms);
    if (n > 0 && (p[0].revents & POLLIN)) {
        if (wl_display_read_events(A->dpy) < 0) return false;
    } else {
        wl_display_cancel_read(A->dpy);
        if (n > 0 && (p[0].revents & (POLLERR | POLLHUP))) return false;
    }
    if (wl_display_dispatch_pending(A->dpy) < 0) return false;
    if (with_stdin && n > 0 && (p[1].revents & (POLLIN | POLLHUP | POLLERR)) && !read_stdin(A)) A->quit = true;
    return true;
}

static void teardown(app *A) {
    if (A->ptr) wl_pointer_destroy(A->ptr);
    if (A->ls) zwlr_layer_surface_v1_destroy(A->ls);
    if (A->surf) wl_surface_destroy(A->surf);
    for (int i = 0; i < 2; i++) slot_free(&A->slots[i]);
    while (A->outputs) {
        output *o = A->outputs;
        A->outputs = o->next;
        wl_output_destroy(o->wl);
        free(o);
    }
    if (A->seat) wl_seat_destroy(A->seat);
    if (A->shell) zwlr_layer_shell_v1_destroy(A->shell);
    if (A->shm) wl_shm_destroy(A->shm);
    if (A->comp) wl_compositor_destroy(A->comp);
    if (A->reg) wl_registry_destroy(A->reg);
    if (A->dpy) {
        wl_display_flush(A->dpy);
        wl_display_disconnect(A->dpy);
    }
    if (A->thumb) cairo_surface_destroy(A->thumb);
    free(A->thumb_path);
    free(A->line);
    hud_state_free(&A->st);
}

static int run_wayland(void) {
    static app S;
    app *A = &S;
    hud_state_init(&A->st);
    A->hover_row = -1;
    A->anchor_s = now_s();
    const char *why = NULL;
    const char *disp = getenv("WAYLAND_DISPLAY"), *sock = getenv("WAYLAND_SOCKET");
    if ((!disp || !*disp) && (!sock || !*sock)) why = "WAYLAND_DISPLAY is not set";
    else if (!(A->dpy = wl_display_connect(NULL))) why = "cannot connect to the Wayland display";
    if (!why) {
        A->reg = wl_display_get_registry(A->dpy);
        wl_registry_add_listener(A->reg, &registry_listener, A);
        if (wl_display_roundtrip(A->dpy) < 0 || wl_display_roundtrip(A->dpy) < 0) why = "Wayland roundtrip failed";
        else if (!A->comp || !A->shm) why = "compositor lacks wl_compositor v4 or wl_shm";
        else if (!A->shell) why = "compositor lacks zwlr_layer_shell_v1";
    }
    if (why) {
        emit_unavailable(why);
        teardown(A);
        return 0;
    }
    /* Take any initial state already queued so the first size is right. */
    for (struct pollfd p = {STDIN_FILENO, POLLIN, 0}; !A->quit && poll(&p, 1, 0) > 0;)
        if (!read_stdin(A)) A->quit = true;

    A->surf = wl_compositor_create_surface(A->comp);
    wl_surface_add_listener(A->surf, &surface_listener, A);
    A->ls = zwlr_layer_shell_v1_get_layer_surface(A->shell, A->surf, NULL, ZWLR_LAYER_SHELL_V1_LAYER_OVERLAY,
                                                  "borg-capture-hud");
    zwlr_layer_surface_v1_add_listener(A->ls, &layer_listener, A);
    zwlr_layer_surface_v1_set_anchor(A->ls, ZWLR_LAYER_SURFACE_V1_ANCHOR_TOP);
    zwlr_layer_surface_v1_set_margin(A->ls, 10, 0, 0, 0);
    zwlr_layer_surface_v1_set_exclusive_zone(A->ls, 0);
    zwlr_layer_surface_v1_set_keyboard_interactivity(A->ls, ZWLR_LAYER_SURFACE_V1_KEYBOARD_INTERACTIVITY_NONE);
    A->height = hud_logical_height(&A->st);
    zwlr_layer_surface_v1_set_size(A->ls, HUD_SURFACE_W, (uint32_t)A->height);
    set_input_region(A, A->height);
    wl_surface_commit(A->surf);

    double deadline = now_s() + 2.0;
    while (!A->configured && !A->closed) {
        int left = (int)((deadline - now_s()) * 1000);
        if (left <= 0 || !pump(A, left, false)) break;
    }
    if (!A->configured || A->closed) {
        emit_unavailable(A->closed ? "layer surface closed by compositor" : "no layer-surface configure within 2000 ms");
        teardown(A);
        return 0;
    }

    double last_frame = 0;
    while (!A->quit && !A->closed) {
        bool animating = A->st.phase == HUD_RECORDING || A->st.phase == HUD_TRANSCRIBING;
        if (A->dirty || (animating && now_s() - last_frame >= 0.033)) {
            render(A);
            last_frame = now_s();
        }
        if (!pump(A, animating ? 28 : 40, true)) break;
    }
    if (A->closed) emit_unavailable("layer surface closed by compositor");
    teardown(A);
    return 0;
}

/* ------------------------------------------------------------ headless --- */

static int render_png(const char *out, int scale, bool hover_cancel, int hover_row) {
    hud_state st;
    hud_state_init(&st);
    char *line = NULL;
    size_t cap = 0;
    ssize_t n;
    int bad = 0;
    while ((n = getline(&line, &cap, stdin)) > 0) {
        while (n > 0 && (line[n - 1] == '\n' || line[n - 1] == '\r')) n--;
        if (n > 0 && hud_state_apply_json(&st, line, (size_t)n) < 0) bad++;
    }
    free(line);
    cairo_surface_t *thumb = hud_load_thumbnail(st.thumbnail);
    int h = hud_logical_height(&st);
    cairo_surface_t *cs = cairo_image_surface_create(CAIRO_FORMAT_ARGB32, HUD_SURFACE_W * scale, h * scale);
    hud_anim an = {st.elapsed_ms / 1000.0, st.level, hover_cancel, hover_row};
    hud_layout lay;
    hud_draw(cs, &st, scale, &an, thumb, &lay);
    cairo_status_t rc = cairo_surface_write_to_png(cs, out);
    printf("{\"event\":\"rendered\",\"path\":\"%s\",\"width\":%d,\"height\":%d,\"logical_height\":%d,\"scale\":%d,"
           "\"rows\":%d,\"cancel\":%s,\"malformed_lines\":%d}\n",
           out, HUD_SURFACE_W * scale, h * scale, h, scale, lay.n_rows, lay.has_cancel ? "true" : "false", bad);
    cairo_surface_destroy(cs);
    if (thumb) cairo_surface_destroy(thumb);
    hud_state_free(&st);
    return rc == CAIRO_STATUS_SUCCESS ? 0 : 1;
}

int main(int argc, char **argv) {
    const char *png = NULL;
    int scale = 1, hover_row = -1;
    bool hover_cancel = false;
    for (int i = 1; i < argc; i++) {
        if (!strcmp(argv[i], "--render-png") && i + 1 < argc) png = argv[++i];
        else if (!strcmp(argv[i], "--scale") && i + 1 < argc) scale = atoi(argv[++i]);
        else if (!strcmp(argv[i], "--hover-row") && i + 1 < argc) hover_row = atoi(argv[++i]);
        else if (!strcmp(argv[i], "--hover-cancel")) hover_cancel = true;
        else {
            fprintf(stderr, "usage: borg-capture-hud [--render-png OUT.png [--scale 1-4] [--hover-cancel] [--hover-row N]]\n");
            return 2;
        }
    }
    if (scale < 1 || scale > 4) {
        fprintf(stderr, "borg-capture-hud: --scale must be 1..4\n");
        return 2;
    }
    signal(SIGPIPE, SIG_IGN);
    return png ? render_png(png, scale, hover_cancel, hover_row) : run_wayland();
}
#endif
