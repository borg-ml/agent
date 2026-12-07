/* PNG screenshots over the attachment bound are decoded, area-filtered down
 * (keeps UI text legible) and re-encoded with libpng. */
#include <math.h>
#include <stdlib.h>
#include <string.h>

#include "cua_png.h"

#ifndef CUA_NO_PNG
#include <png.h>
#endif

bool cua_png_size(const char *data, size_t len, int *w, int *h) {
    static const unsigned char sig[8] = {0x89, 'P', 'N', 'G', '\r', '\n', 0x1a, '\n'};
    if (len < 24 || memcmp(data, sig, 8)) return false;
    const unsigned char *p = (const unsigned char *)data;
    *w = (int)((unsigned)p[16] << 24 | (unsigned)p[17] << 16 | (unsigned)p[18] << 8 | p[19]);
    *h = (int)((unsigned)p[20] << 24 | (unsigned)p[21] << 16 | (unsigned)p[22] << 8 | p[23]);
    return true;
}

#ifndef CUA_NO_PNG

#define MAX_PIXELS ((size_t)1 << 26) /* 8192 x 8192 */
#define MIN_SIDE 320u
#define MAX_PASSES 6

static uint8_t *decode_rgba(const uint8_t *in, size_t len, uint32_t *w, uint32_t *h) {
    png_image img;
    memset(&img, 0, sizeof img);
    img.version = PNG_IMAGE_VERSION;
    if (!png_image_begin_read_from_memory(&img, in, len)) return NULL;
    img.format = PNG_FORMAT_RGBA;
    if (!img.width || !img.height || (size_t)img.width * img.height > MAX_PIXELS) {
        png_image_free(&img);
        return NULL;
    }
    uint8_t *px = cua_malloc((size_t)img.width * img.height * 4);
    if (!png_image_finish_read(&img, NULL, px, (png_int_32)(img.width * 4), NULL)) {
        png_image_free(&img);
        free(px);
        return NULL;
    }
    *w = img.width;
    *h = img.height;
    return px;
}

/* Source span and coverage weights of each destination sample on one axis. */
typedef struct {
    uint32_t *first, taps;
    float *w;
} axis;

static void axis_init(axis *a, uint32_t src, uint32_t dst) {
    double ratio = (double)src / dst;
    a->taps = (uint32_t)ceil(ratio) + 1;
    a->first = cua_malloc(dst * sizeof *a->first);
    a->w = cua_calloc((size_t)dst * a->taps, sizeof *a->w);
    for (uint32_t i = 0; i < dst; i++) {
        double lo = i * ratio, hi = (i + 1) * ratio;
        a->first[i] = (uint32_t)lo;
        for (uint32_t k = 0; k < a->taps && a->first[i] + k < src; k++) {
            double s0 = a->first[i] + k;
            double cover = fmin(hi, s0 + 1) - fmax(lo, s0);
            if (cover > 0) a->w[(size_t)i * a->taps + k] = (float)(cover / ratio);
        }
    }
}

static void axis_free(axis *a) {
    free(a->first);
    free(a->w);
}

/* Box (area-average) resample of RGBA pixels; rows first, then columns. */
static uint8_t *resample(const uint8_t *src, uint32_t sw, uint32_t sh, uint32_t dw, uint32_t dh) {
    axis ax, ay;
    axis_init(&ax, sw, dw);
    axis_init(&ay, sh, dh);
    float *row = cua_malloc((size_t)sw * 4 * sizeof *row);
    uint8_t *dst = cua_malloc((size_t)dw * dh * 4);
    for (uint32_t j = 0; j < dh; j++) {
        memset(row, 0, (size_t)sw * 4 * sizeof *row);
        for (uint32_t k = 0; k < ay.taps && ay.first[j] + k < sh; k++) {
            float wy = ay.w[(size_t)j * ay.taps + k];
            if (wy <= 0) continue;
            const uint8_t *s = src + (size_t)(ay.first[j] + k) * sw * 4;
            for (size_t c = 0; c < (size_t)sw * 4; c++) row[c] += wy * s[c];
        }
        uint8_t *d = dst + (size_t)j * dw * 4;
        for (uint32_t i = 0; i < dw; i++) {
            float acc[4] = {0, 0, 0, 0};
            for (uint32_t k = 0; k < ax.taps && ax.first[i] + k < sw; k++) {
                float wx = ax.w[(size_t)i * ax.taps + k];
                const float *s = row + (size_t)(ax.first[i] + k) * 4;
                for (int c = 0; c < 4; c++) acc[c] += wx * s[c];
            }
            for (int c = 0; c < 4; c++) {
                float v = acc[c] + 0.5f;
                d[(size_t)i * 4 + c] = (uint8_t)(v < 0 ? 0 : v > 255 ? 255 : v);
            }
        }
    }
    free(row);
    axis_free(&ax);
    axis_free(&ay);
    return dst;
}

typedef struct {
    png_structp png;
    png_infop info;
    png_bytep *rows;
    sbuf out;
} encoder;

static void write_mem(png_structp png, png_bytep data, size_t n) {
    sbuf_putn(&((encoder *)png_get_io_ptr(png))->out, data, n);
}

static void flush_mem(png_structp png) {
    (void)png;
}

/* Kept apart so nothing live in the caller spans the setjmp. */
static bool encode_rows(encoder *c, uint32_t w, uint32_t h, bool opaque) {
    if (setjmp(png_jmpbuf(c->png))) return false;
    png_set_write_fn(c->png, c, write_mem, flush_mem);
    png_set_compression_level(c->png, 6);
    png_set_IHDR(c->png, c->info, w, h, 8, opaque ? PNG_COLOR_TYPE_RGB : PNG_COLOR_TYPE_RGBA, PNG_INTERLACE_NONE,
                 PNG_COMPRESSION_TYPE_DEFAULT, PNG_FILTER_TYPE_DEFAULT);
    png_write_info(c->png, c->info);
    if (opaque) png_set_filler(c->png, 0, PNG_FILLER_AFTER); /* drop the constant alpha byte */
    png_write_image(c->png, c->rows);
    png_write_end(c->png, NULL);
    return true;
}

static bool encode_rgba(uint8_t *px, uint32_t w, uint32_t h, bool opaque, uint8_t **out, size_t *out_len) {
    encoder c = {0};
    c.png = png_create_write_struct(PNG_LIBPNG_VER_STRING, NULL, NULL, NULL);
    c.info = c.png ? png_create_info_struct(c.png) : NULL;
    bool ok = c.info != NULL;
    if (ok) {
        c.rows = cua_malloc(h * sizeof *c.rows);
        for (uint32_t y = 0; y < h; y++) c.rows[y] = px + (size_t)y * w * 4;
        ok = encode_rows(&c, w, h, opaque);
    }
    png_destroy_write_struct(&c.png, &c.info);
    free(c.rows);
    if (!ok) {
        sbuf_free(&c.out);
        return false;
    }
    *out_len = c.out.len;
    *out = (uint8_t *)sbuf_take(&c.out);
    return true;
}

bool cua_png_downscale_to_limit(const uint8_t *in, size_t in_len, size_t max_bytes, uint8_t **out, size_t *out_len,
                                uint32_t *out_w, uint32_t *out_h) {
    int w, h;
    *out = NULL;
    *out_len = in_len;
    if (!cua_png_size((const char *)in, in_len, &w, &h) || w <= 0 || h <= 0) return false;
    *out_w = (uint32_t)w;
    *out_h = (uint32_t)h;
    if (in_len <= max_bytes) return true;
    uint32_t sw, sh;
    uint8_t *px = decode_rgba(in, in_len, &sw, &sh);
    if (!px) return false;
    bool opaque = true;
    for (size_t i = 3; opaque && i < (size_t)sw * sh * 4; i += 4) opaque = px[i] == 255;
    uint32_t shorter = sw < sh ? sw : sh;
    double floor = shorter > MIN_SIDE ? (double)MIN_SIDE / shorter : 1, total = 1;
    size_t current = in_len;
    bool fitted = false;
    for (int pass = 0; pass < MAX_PASSES && !fitted && total > floor; pass++) {
        double f = 0.85 * sqrt((double)max_bytes / (double)current);
        total *= f < 0.35 ? 0.35 : f > 0.85 ? 0.85 : f;
        if (total < floor) total = floor;
        uint32_t dw = (uint32_t)fmax(1, lround(sw * total)), dh = (uint32_t)fmax(1, lround(sh * total));
        uint8_t *small = resample(px, sw, sh, dw, dh), *png;
        size_t n;
        bool encoded = encode_rgba(small, dw, dh, opaque, &png, &n);
        free(small);
        if (!encoded) break;
        if (n <= max_bytes) {
            *out = png;
            *out_len = n;
            *out_w = dw;
            *out_h = dh;
            fitted = true;
        } else {
            free(png);
            current = n;
        }
    }
    free(px);
    return fitted;
}

#endif

bool cua_png_fit(char **data, size_t *len, size_t max, int *w, int *h, double *scale, cua_error *e) {
    if (!cua_png_size(*data, *len, w, h) || *w <= 0 || *h <= 0) {
        free(*data);
        *data = NULL;
        return cua_fail(e, "capture did not return a PNG");
    }
    if (*len <= max) return true;
#ifdef CUA_NO_PNG
    (void)scale;
    cua_fail(e, "screenshot is %zu bytes, over the %zu-byte limit, and this helper was built without libpng so it "
                "cannot downscale it", *len, max);
#else
    uint8_t *out;
    size_t n;
    uint32_t ow, oh;
    if (cua_png_downscale_to_limit((const uint8_t *)*data, *len, max, &out, &n, &ow, &oh) && out) {
        free(*data);
        *scale *= (double)ow / *w;
        *data = (char *)out;
        *len = n;
        *w = (int)ow;
        *h = (int)oh;
        return true;
    }
    cua_fail(e, "screenshot is %zu bytes, over the %zu-byte limit, and could not be downscaled to fit", *len, max);
#endif
    free(*data);
    *data = NULL;
    return false;
}
