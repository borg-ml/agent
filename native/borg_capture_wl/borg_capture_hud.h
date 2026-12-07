/* borg-capture-hud: Wayland layer-shell HUD for `borg capture` (contract §7.6).
 * The state parser and renderer are exposed for tests and direct FFI.
 *
 * stdin  (NDJSON, each line merges; absent keys keep their value, null clears):
 *   phase recording|transcribing|sending|sent|error, level 0..1 (or array, newest
 *   last), targets[{workspace,title,status,kind?,prompt,response,focused}],
 *   selected_idx, elapsed_ms, frame_count, duration_ms, summary, context,
 *   message (action hint), error, transcript, thumbnail (PNG path),
 *   scroll_switch, scroll_hint, close. EOF or close:true exits.
 * stdout: {"event":"ready"} | {"event":"unavailable","reason":"..."} |
 *   {"event":"select","index":N} | {"event":"wheel","delta":±1} |
 *   {"event":"stop"} (left click on the card) | {"event":"cancel"} (right click
 *   or ✕) | {"event":"hover","over_hud":bool}.
 * `--render-png OUT [--scale N] [--hover-cancel] [--hover-row N]` renders the
 * merged stdin state offscreen at t = elapsed_ms. */
#ifndef BORG_CAPTURE_HUD_H
#define BORG_CAPTURE_HUD_H

#include <cairo.h>
#include <stdbool.h>
#include <stddef.h>

#define HUD_SHADOW_PAD 12
#define HUD_CARD_W 456
#define HUD_SURFACE_W (HUD_CARD_W + 2 * HUD_SHADOW_PAD) /* 480 */
#define HUD_MAX_TARGETS 64
#define HUD_MAX_ROWS 4

typedef enum { HUD_RECORDING, HUD_TRANSCRIBING, HUD_SENDING, HUD_SENT, HUD_ERROR } hud_phase;
typedef enum { HUD_IDLE, HUD_RUNNING, HUD_ATTENTION, HUD_DETACHED } hud_status_kind;

typedef struct {
    char *workspace, *title, *status, *prompt, *response;
    hud_status_kind kind;
    bool focused; /* was the last human-focused session */
} hud_target;

typedef struct {
    hud_phase phase;
    double level;      /* latest microphone level 0..1 */
    bool level_fresh;  /* a sample arrived since the last frame */
    hud_target targets[HUD_MAX_TARGETS];
    int n_targets;
    int selected_idx;
    long long elapsed_ms; /* recording time; also drives animation */
    int frame_count;      /* captured frames (badge "Nf" when > 1) */
    long long duration_ms;
    char *summary, *context, *message, *error, *transcript, *thumbnail, *scroll_hint;
    bool scroll_switch;
    bool close;
} hud_state;

typedef struct { double x, y, w, h; } hud_rect;

typedef struct {
    bool has_cancel;
    hud_rect cancel;
    int n_rows;
    int row_idx[HUD_MAX_ROWS];
    hud_rect rows[HUD_MAX_ROWS];
} hud_layout;

typedef struct {
    double t;   /* seconds */
    double mic; /* smoothed level 0..1 */
    bool hover_cancel;
    int hover_row; /* target index or -1 */
} hud_anim;

void hud_state_init(hud_state *s);
void hud_state_free(hud_state *s);
/* Merge one NDJSON object into `s`; absent keys keep their value. Returns 0,
 * or -1 on malformed JSON (state untouched). */
int hud_state_apply_json(hud_state *s, const char *json, size_t len);

int hud_logical_height(const hud_state *s);
/* Load a PNG thumbnail (NULL on failure). */
cairo_surface_t *hud_load_thumbnail(const char *path);
/* Draw into an ARGB32 surface of (480*scale) x (height*scale) pixels. */
void hud_draw(cairo_surface_t *target, const hud_state *s, int scale, const hud_anim *a, cairo_surface_t *thumb,
              hud_layout *out);

#endif
