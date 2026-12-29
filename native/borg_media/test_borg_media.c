/* test_borg_media.c - verification suite for libborg_media. */
#include "borg_media.h"

#include <math.h>
#include <pthread.h>
#include <arpa/inet.h>
#include <netinet/in.h>
#include <poll.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <unistd.h>

#include <jpeglib.h>
#include <webp/encode.h>

static int failures, checks;
#define CHECK(cond)                                                                      \
    do {                                                                                 \
        checks++;                                                                        \
        if (!(cond)) {                                                                   \
            failures++;                                                                  \
            fprintf(stderr, "  FAIL %s:%d: %s\n", __FILE__, __LINE__, #cond);            \
        }                                                                                \
    } while (0)
#define CHECK_RC(expr, want)                                                             \
    do {                                                                                 \
        int rc_ = (expr);                                                                \
        checks++;                                                                        \
        if (rc_ != (want)) {                                                             \
            failures++;                                                                  \
            fprintf(stderr, "  FAIL %s:%d: %s = %d (%s), want %d\n", __FILE__, __LINE__, \
                    #expr, rc_, borg_media_strerror(rc_), want);                         \
        }                                                                                \
    } while (0)

/* ---------- helpers ---------- */

static borg_img synth(uint32_t w, uint32_t h)
{
    borg_img im = {w, h, malloc((size_t)w * h * 4)};
    for (uint32_t y = 0; y < h; y++)
        for (uint32_t x = 0; x < w; x++) {
            uint8_t *p = im.rgba + ((size_t)y * w + x) * 4;
            p[0] = (uint8_t)(x * 255 / (w - 1));
            p[1] = (uint8_t)(y * 255 / (h - 1));
            p[2] = (uint8_t)((x / 8 + y / 8) % 2 ? 220 : 30);
            p[3] = x < w / 8 ? 128 : 255; /* translucent stripe */
        }
    return im;
}

static int b64v(int c)
{
    if (c >= 'A' && c <= 'Z') return c - 'A';
    if (c >= 'a' && c <= 'z') return c - 'a' + 26;
    if (c >= '0' && c <= '9') return c - '0' + 52;
    if (c == '+') return 62;
    if (c == '/') return 63;
    return -1;
}

/* Strict base64 decode; returns length or -1. */
static long b64_decode(const char *s, size_t n, uint8_t *out)
{
    if (n % 4)
        return -1;
    long o = 0;
    for (size_t i = 0; i < n; i += 4) {
        int v[4];
        for (int k = 0; k < 4; k++) {
            v[k] = s[i + k] == '=' && i + 4 == n && k >= 2 ? 0 : b64v(s[i + k]);
            if (v[k] < 0)
                return -1;
        }
        uint32_t t = (uint32_t)v[0] << 18 | (uint32_t)v[1] << 12 | (uint32_t)v[2] << 6 | (uint32_t)v[3];
        out[o++] = (uint8_t)(t >> 16);
        if (s[i + 2] != '=') out[o++] = (uint8_t)(t >> 8);
        if (s[i + 3] != '=') out[o++] = (uint8_t)t;
    }
    return o;
}

static size_t count_sub(const uint8_t *d, size_t n, const char *needle)
{
    size_t k = strlen(needle), c = 0;
    for (size_t i = 0; i + k <= n; i++)
        if (!memcmp(d + i, needle, k))
            c++;
    return c;
}

/* Every ESC must start a CSI ("ESC [") in half-block output. */
static int escapes_are_csi_sgr(const uint8_t *d, size_t n)
{
    for (size_t i = 0; i < n; i++) {
        if (d[i] != 0x1b)
            continue;
        if (i + 1 >= n || d[i + 1] != '[')
            return 0;
        size_t j = i + 2;
        while (j < n && ((d[j] >= '0' && d[j] <= '9') || d[j] == ';'))
            j++;
        if (j >= n || d[j] != 'm')
            return 0;
    }
    return 1;
}

static double mean_abs_rgb_error(const borg_img *a, const uint8_t *rgb, uint32_t bg)
{
    double err = 0;
    size_t n = (size_t)a->width * a->height;
    for (size_t i = 0; i < n; i++) {
        const uint8_t *p = a->rgba + i * 4;
        for (int c = 0; c < 3; c++) {
            unsigned bgc = (bg >> (16 - 8 * c)) & 255;
            double v = (p[c] * p[3] + bgc * (255.0 - p[3])) / 255.0;
            err += fabs(v - rgb[i * 3 + c]);
        }
    }
    return err / (n * 3.0);
}

/* Decode our Sixel back to RGB to verify framing, palette and RLE. */
static int sixel_decode(const uint8_t *d, size_t n, uint32_t w, uint32_t h, uint8_t *rgb, int *bands)
{
    const char *hdr = "\x1bP0;1;0q\"1;1;";
    if (n < 4 || memcmp(d, hdr, strlen(hdr)) || d[n - 2] != 0x1b || d[n - 1] != '\\')
        return 0;
    size_t i = strlen(hdr);
    unsigned pw = 0, ph = 0;
    while (d[i] >= '0' && d[i] <= '9') pw = pw * 10 + (d[i++] - '0');
    if (d[i++] != ';') return 0;
    while (d[i] >= '0' && d[i] <= '9') ph = ph * 10 + (d[i++] - '0');
    if (pw != w || ph != h) return 0;
    uint8_t pal[256][3] = {{0}};
    int color = 0, x = 0, y0 = 0;
    *bands = 0;
    memset(rgb, 0, (size_t)w * h * 3);
    while (i < n - 2) {
        uint8_t c = d[i];
        if (c == '#') {
            unsigned v[5] = {0};
            int k = 0;
            i++;
            for (;;) {
                while (d[i] >= '0' && d[i] <= '9') v[k] = v[k] * 10 + (d[i++] - '0');
                if (d[i] == ';' && k < 4) { k++; i++; } else break;
            }
            if (v[0] > 255) return 0;
            color = (int)v[0];
            if (k == 4) {
                if (v[1] != 2 || v[2] > 100 || v[3] > 100 || v[4] > 100) return 0;
                for (int q = 0; q < 3; q++) pal[color][q] = (uint8_t)((v[2 + q] * 255 + 50) / 100);
            } else if (k != 0) {
                return 0;
            }
            continue;
        }
        if (c == '$') { x = 0; i++; continue; }
        if (c == '-') { x = 0; y0 += 6; (*bands)++; i++; continue; }
        unsigned rep = 1;
        if (c == '!') {
            rep = 0;
            i++;
            while (d[i] >= '0' && d[i] <= '9') rep = rep * 10 + (d[i++] - '0');
            c = d[i];
        }
        if (c < '?' || c > '~') return 0;
        for (unsigned r = 0; r < rep; r++, x++) {
            if ((uint32_t)x >= w) return 0;
            for (int b = 0; b < 6; b++)
                if (((c - '?') >> b) & 1) {
                    if ((uint32_t)(y0 + b) >= h) return 0;
                    memcpy(rgb + ((size_t)(y0 + b) * w + x) * 3, pal[color], 3);
                }
        }
        i++;
    }
    return 1;
}

static int make_jpeg(const borg_img *im, uint8_t **out, unsigned long *len)
{
    struct jpeg_compress_struct ci;
    struct jpeg_error_mgr err;
    ci.err = jpeg_std_error(&err);
    jpeg_create_compress(&ci);
    *out = NULL;
    *len = 0;
    jpeg_mem_dest(&ci, out, len);
    ci.image_width = im->width;
    ci.image_height = im->height;
    ci.input_components = 4;
    ci.in_color_space = JCS_EXT_RGBA;
    jpeg_set_defaults(&ci);
    jpeg_set_quality(&ci, 95, TRUE);
    jpeg_start_compress(&ci, TRUE);
    while (ci.next_scanline < ci.image_height) {
        JSAMPROW row = im->rgba + (size_t)ci.next_scanline * im->width * 4;
        jpeg_write_scanlines(&ci, &row, 1);
    }
    jpeg_finish_compress(&ci);
    jpeg_destroy_compress(&ci);
    return *len > 0;
}

/* ---------- image tests ---------- */

static void test_detect(void)
{
    puts("[img] protocol detection");
    CHECK(borg_img_detect("kitty", NULL, NULL, NULL, 0) == BORG_IMG_KITTY);
    CHECK(borg_img_detect(" Sixel ", NULL, NULL, NULL, 0) == BORG_IMG_SIXEL);
    CHECK(borg_img_detect("iterm", NULL, NULL, NULL, 0) == BORG_IMG_ITERM2);
    CHECK(borg_img_detect("OFF", "xterm-kitty", NULL, NULL, 0) == BORG_IMG_HALFBLOCK);
    CHECK(borg_img_detect(NULL, "xterm-256color", "WezTerm", NULL, 0) == BORG_IMG_ITERM2);
    CHECK(borg_img_detect(NULL, "xterm-256color", "iTerm.app", NULL, 0) == BORG_IMG_ITERM2);
    CHECK(borg_img_detect(NULL, "xterm-ghostty", NULL, NULL, 0) == BORG_IMG_KITTY);
    CHECK(borg_img_detect(NULL, "xterm-256color", "kitty", NULL, 0) == BORG_IMG_KITTY);
    CHECK(borg_img_detect(NULL, "foot", NULL, NULL, 0) == BORG_IMG_SIXEL);
    const char da1_sixel[] = "\x1b[?62;4;6;22c", da1_plain[] = "\x1b[?62;22c";
    const char da1_44[] = "\x1b[?62;44c";
    CHECK(borg_img_detect(NULL, "xterm", NULL, da1_sixel, sizeof da1_sixel - 1) == BORG_IMG_SIXEL);
    CHECK(borg_img_detect(NULL, "xterm", NULL, da1_plain, sizeof da1_plain - 1) == BORG_IMG_HALFBLOCK);
    CHECK(borg_img_detect(NULL, "xterm", NULL, da1_44, sizeof da1_44 - 1) == BORG_IMG_HALFBLOCK);
    CHECK(borg_img_detect(NULL, NULL, NULL, NULL, 0) == BORG_IMG_HALFBLOCK);
    CHECK(!strcmp(borg_img_protocol_name(BORG_IMG_SIXEL), "sixel"));
}

static void test_fit(void)
{
    puts("[img] cell fitting");
    uint32_t c, r;
    CHECK_RC(borg_img_fit_cells(1000, 500, 80, 24, 10, 20, &c, &r), BORG_OK);
    CHECK(c == 80 && r == 20);
    CHECK_RC(borg_img_fit_cells(50, 40, 80, 24, 10, 20, &c, &r), BORG_OK); /* never upscale */
    CHECK(c == 5 && r == 2);
    CHECK_RC(borg_img_fit_cells(400, 4000, 80, 10, 10, 20, &c, &r), BORG_OK); /* row cap */
    CHECK(r == 10 && c == 2);
    CHECK_RC(borg_img_fit_cells(400, 200, 100, 24, 16, 32, &c, &r), BORG_OK); /* HiDPI 1:1 fit */
    CHECK(c == 25 && r == 7);
    borg_img hi = synth(400, 200), fitted = {0};
    CHECK_RC(borg_img_fit(&hi, 100, 24, 16, 32, BORG_IMG_FILTER_LANCZOS3, &fitted, &c, &r), BORG_OK);
    CHECK(fitted.width == 400 && fitted.height == 200 && memcmp(hi.rgba, fitted.rgba, 400u * 200u * 4u) == 0);
    borg_img_free(&fitted);
    borg_img_free(&hi);
    CHECK_RC(borg_img_fit_cells(0, 4, 80, 10, 10, 20, &c, &r), BORG_E_INVAL);
}

static void test_codecs(borg_buf *png_out)
{
    puts("[img] decode PNG/JPEG/GIF/WebP");
    borg_img src = synth(97, 61), dec = {0};
    CHECK_RC(borg_img_encode_png(&src, png_out), BORG_OK);
    CHECK(png_out->len > 8 && !memcmp(png_out->data, "\x89PNG", 4));
    CHECK_RC(borg_img_decode(png_out->data, png_out->len, &dec), BORG_OK);
    CHECK(dec.width == 97 && dec.height == 61);
    CHECK(dec.rgba && !memcmp(dec.rgba, src.rgba, (size_t)97 * 61 * 4)); /* lossless */
    borg_img_free(&dec);

    uint8_t *jpg;
    unsigned long jlen;
    CHECK(make_jpeg(&src, &jpg, &jlen));
    CHECK_RC(borg_img_decode(jpg, jlen, &dec), BORG_OK);
    CHECK(dec.width == 97 && dec.height == 61 && dec.rgba[3] == 255);
    CHECK(abs((int)dec.rgba[(30 * 97 + 50) * 4 + 1] - src.rgba[(30 * 97 + 50) * 4 + 1]) < 24);
    borg_img_free(&dec);
    free(jpg);

    uint8_t *webp = NULL;
    size_t wlen = WebPEncodeLosslessRGBA(src.rgba, 97, 61, 97 * 4, &webp);
    CHECK(wlen > 0);
    CHECK_RC(borg_img_decode(webp, wlen, &dec), BORG_OK);
    CHECK(dec.width == 97 && dec.height == 61 && !memcmp(dec.rgba, src.rgba, (size_t)97 * 61 * 4));
    borg_img_free(&dec);
    WebPFree(webp);

    /* 2x1 GIF89a: palette {red, blue}, index 1 transparent via GCE. */
    static const uint8_t gif[] = {
        'G', 'I', 'F', '8', '9', 'a', 2, 0, 1, 0, 0x80, 0, 0,
        0xFF, 0, 0, 0, 0, 0xFF,                    /* global color table */
        0x21, 0xF9, 4, 0x01, 7, 0, 1, 0,           /* GCE: 70 ms, transparent index 1 */
        0x2C, 0, 0, 0, 0, 2, 0, 1, 0, 0,           /* image descriptor */
        2, 2, 0x44, 0x0A, 0, 0x3B};                /* LZW: clear,0,1,end */
    CHECK_RC(borg_img_decode(gif, sizeof gif, &dec), BORG_OK);
    CHECK(dec.width == 2 && dec.height == 1);
    if (dec.rgba) {
        CHECK(dec.rgba[0] == 255 && dec.rgba[1] == 0 && dec.rgba[3] == 255);
        CHECK(dec.rgba[7] == 0); /* transparent */
    }
    CHECK(!borg_gif_animated(gif, sizeof gif) && !borg_gif_open(gif, sizeof gif));

    /* Append a one-pixel blue delta at x=1, with no transparency this time. */
    const uint8_t delta[] = {0x2C, 1, 0, 0, 0, 1, 0, 1, 0, 0, 2, 2, 0x4C, 1, 0, 0x3B};
    uint8_t anim[sizeof gif - 1 + sizeof delta];
    memcpy(anim, gif, sizeof gif - 1);
    memcpy(anim + sizeof gif - 1, delta, sizeof delta);
    CHECK(borg_gif_animated(anim, sizeof anim) == 1);
    borg_gif *player = borg_gif_open(anim, sizeof anim);
    memset(anim, 0, sizeof anim); /* open owns the input */
    borg_img view = {0};
    CHECK_RC(borg_gif_next(player, &view), 70);
    CHECK(view.width == 2 && view.height == 1 && view.rgba && dec.rgba &&
          !memcmp(view.rgba, dec.rgba, 8));
    CHECK(borg_gif_next(player, &view) > 0);
    const uint8_t red_blue[] = {255, 0, 0, 255, 0, 0, 255, 255};
    CHECK(view.width == 2 && view.height == 1 && view.rgba && !memcmp(view.rgba, red_blue, 8));
    CHECK_RC(borg_gif_next(player, &view), 0);
    borg_gif_free(player);
    borg_img_free(&dec);

    static const uint8_t junk[] = "not an image at all";
    CHECK_RC(borg_img_decode(junk, sizeof junk, &dec), BORG_E_FORMAT);
    CHECK_RC(borg_img_decode(png_out->data, png_out->len / 2, &dec), BORG_E_FORMAT);
    CHECK(dec.rgba == NULL);
    CHECK_RC(borg_img_decode_file("/nonexistent/borg.png", &dec), BORG_E_IO);
    borg_img_free(&src);
}

static void test_resize(void)
{
    puts("[img] Lanczos3 / box resize");
    borg_img flat = {64, 48, malloc(64 * 48 * 4)}, out;
    for (size_t i = 0; i < 64 * 48; i++)
        memcpy(flat.rgba + i * 4, "\x20\x80\xC0\xFF", 4);
    for (int f = 0; f < 2; f++) {
        CHECK_RC(borg_img_resize(&flat, 17, 9, (borg_img_filter)f, &out), BORG_OK);
        int ok = out.width == 17 && out.height == 9;
        for (size_t i = 0; ok && i < 17 * 9; i++)
            ok = !memcmp(out.rgba + i * 4, "\x20\x80\xC0\xFF", 4);
        CHECK(ok); /* flat field stays exact: weights are normalized */
        borg_img_free(&out);
    }
    /* Box downscale by 2 of a 2x2 checker is the exact average. */
    borg_img chk = {2, 2, malloc(16)};
    memcpy(chk.rgba, "\x00\x00\x00\xFF\xFF\xFF\xFF\xFF\xFF\xFF\xFF\xFF\x00\x00\x00\xFF", 16);
    CHECK_RC(borg_img_resize(&chk, 1, 1, BORG_IMG_FILTER_BOX, &out), BORG_OK);
    CHECK(out.rgba && abs(out.rgba[0] - 128) <= 1 && out.rgba[3] == 255);
    borg_img_free(&out);
    /* Fully transparent pixels must not bleed colour (premultiplied alpha). */
    memcpy(chk.rgba, "\xFF\x00\x00\x00\x00\x00\xFF\xFF\xFF\x00\x00\x00\x00\x00\xFF\xFF", 16);
    CHECK_RC(borg_img_resize(&chk, 1, 1, BORG_IMG_FILTER_LANCZOS3, &out), BORG_OK);
    CHECK(out.rgba && out.rgba[0] == 0 && out.rgba[2] == 255);
    borg_img_free(&out);
    borg_img big = synth(640, 400);
    uint32_t c, r;
    CHECK_RC(borg_img_fit(&big, 40, 10, 8, 16, BORG_IMG_FILTER_LANCZOS3, &out, &c, &r), BORG_OK);
    CHECK(c == 32 && r == 10 && out.width == 256 && out.height == 160); /* row cap rescales */
    borg_img_free(&out);
    CHECK_RC(borg_img_resize(&big, 0, 5, BORG_IMG_FILTER_BOX, &out), BORG_E_INVAL);
    borg_img_free(&big);
    borg_img_free(&flat);
    borg_img_free(&chk);
}

static void test_kitty(const borg_img *im)
{
    puts("[img] Kitty graphics protocol");
    for (int png = 1; png >= 0; png--) {
        borg_buf b;
        CHECK_RC(borg_img_encode_kitty(im, 12, 4, 7, png, &b), BORG_OK);
        size_t i = 0, chunks = 0, b64len = 0;
        char *b64 = malloc(b.len);
        int ok = 1, last_m = -1;
        while (ok && i < b.len) {
            ok = i + 3 <= b.len && !memcmp(b.data + i, "\x1b_G", 3);
            if (!ok) break;
            uint8_t *semi = memchr(b.data + i, ';', b.len - i);
            uint8_t *st = semi ? memchr(semi, 0x1b, b.len - (size_t)(semi - b.data)) : NULL;
            ok = semi && st && st + 1 < b.data + b.len && st[1] == '\\';
            if (!ok) break;
            size_t keys_len = (size_t)(semi - b.data) - i - 3;
            char keys[256] = {0};
            memcpy(keys, b.data + i + 3, keys_len < 255 ? keys_len : 255);
            if (chunks == 0) {
                ok = strstr(keys, "a=T") && strstr(keys, png ? "f=100" : "f=32") &&
                     strstr(keys, "i=7") && strstr(keys, "c=12") && strstr(keys, "r=4") &&
                     strstr(keys, "q=2") && (png || (strstr(keys, "s=97") && strstr(keys, "v=61")));
            } else {
                ok = !strncmp(keys, "m=", 2) && keys_len == 3;
            }
            last_m = strstr(keys, "m=1") ? 1 : strstr(keys, "m=0") ? 0 : -1;
            size_t plen = (size_t)(st - semi - 1);
            ok = ok && plen <= 4096 && plen % 4 == 0 && last_m >= 0;
            if (ok && st + 2 < b.data + b.len)
                ok = last_m == 1 && plen == 4096; /* every non-final chunk is full */
            memcpy(b64 + b64len, semi + 1, plen);
            b64len += plen;
            i = (size_t)(st - b.data) + 2;
            chunks++;
        }
        CHECK(ok && last_m == 0 && i == b.len && chunks >= (png ? 1u : 2u));
        uint8_t *raw = malloc(b64len);
        long n = b64_decode(b64, b64len, raw);
        CHECK(n > 0);
        if (png) {
            borg_img d;
            CHECK_RC(borg_img_decode(raw, (size_t)n, &d), BORG_OK);
            CHECK(d.width == im->width && d.height == im->height);
            borg_img_free(&d);
        } else {
            CHECK(n == (long)im->width * im->height * 4 && !memcmp(raw, im->rgba, (size_t)n));
        }
        printf("    %s: %zu bytes, %zu chunks\n", png ? "PNG f=100" : "RGBA f=32", b.len, chunks);
        free(raw);
        free(b64);
        borg_buf_free(&b);
    }
}

static void test_iterm2(const borg_img *im)
{
    puts("[img] iTerm2 inline image");
    borg_buf b;
    CHECK_RC(borg_img_encode_iterm2(im, 12, 4, &b), BORG_OK);
    const char *pre = "\x1b]1337;File=inline=1;size=";
    CHECK(b.len > strlen(pre) && !memcmp(b.data, pre, strlen(pre)) && b.data[b.len - 1] == '\a');
    uint8_t *colon = memchr(b.data, ':', b.len);
    CHECK(colon != NULL);
    if (colon) {
        char meta[256] = {0};
        memcpy(meta, b.data, (size_t)(colon - b.data) < 255 ? (size_t)(colon - b.data) : 255);
        CHECK(strstr(meta, ";width=12;height=4;preserveAspectRatio=1") != NULL);
        unsigned long size = strtoul(meta + strlen(pre), NULL, 10);
        size_t plen = b.len - (size_t)(colon - b.data) - 2;
        uint8_t *raw = malloc(plen);
        long n = b64_decode((char *)colon + 1, plen, raw);
        CHECK(n == (long)size);
        borg_img d;
        CHECK_RC(borg_img_decode(raw, (size_t)n, &d), BORG_OK);
        CHECK(d.width == im->width && d.height == im->height);
        borg_img_free(&d);
        free(raw);
    }
    CHECK(count_sub(b.data, b.len, "\x1b") == 1);
    borg_buf_free(&b);
}

static void test_sixel(const borg_img *im)
{
    puts("[img] Sixel median-cut + RLE");
    borg_buf b;
    const uint32_t bg = 0x101820;
    CHECK_RC(borg_img_encode_sixel(im, 256, bg, &b), BORG_OK);
    uint8_t *rgb = malloc((size_t)im->width * im->height * 3);
    int bands = 0;
    int ok = sixel_decode(b.data, b.len, im->width, im->height, rgb, &bands);
    CHECK(ok);
    CHECK(bands == (int)((im->height + 5) / 6));
    double err = ok ? mean_abs_rgb_error(im, rgb, bg) : 1e9;
    CHECK(err < 6.0);
    CHECK(count_sub(b.data, b.len, "!") > 0); /* RLE used */
    printf("    %zu bytes, %d bands, mean |err| %.2f/255\n", b.len, bands, err);
    borg_buf_free(&b);
    /* Two-colour image quantized to 2 colours reproduces exactly. */
    borg_img two = {13, 7, malloc(13 * 7 * 4)};
    for (size_t i = 0; i < 13 * 7; i++)
        memcpy(two.rgba + i * 4, i % 3 ? "\xFF\x00\x00\xFF" : "\x00\x00\xFF\xFF", 4);
    CHECK_RC(borg_img_encode_sixel(&two, 2, 0, &b), BORG_OK);
    CHECK(sixel_decode(b.data, b.len, 13, 7, rgb, &bands) && bands == 2);
    CHECK(mean_abs_rgb_error(&two, rgb, 0) < 1.5);
    borg_buf_free(&b);
    CHECK_RC(borg_img_encode_sixel(&two, 1, 0, &b), BORG_E_INVAL);
    borg_img_free(&two);
    free(rgb);
}

static void test_halfblock(const borg_img *im)
{
    puts("[img] ANSI truecolor half-block");
    borg_buf b;
    CHECK_RC(borg_img_encode_halfblock(im, 0x000000, &b), BORG_OK);
    size_t rows = (im->height + 1) / 2;
    CHECK(count_sub(b.data, b.len, "\n") == rows);
    CHECK(count_sub(b.data, b.len, "\xe2\x96\x80") == rows * im->width);
    CHECK(count_sub(b.data, b.len, "\x1b[0m\n") == rows);
    CHECK(escapes_are_csi_sgr(b.data, b.len));
    CHECK(b.len && b.data[b.len - 1] == '\n');
    borg_buf_free(&b);
}

typedef struct {
    const borg_buf *png;
    borg_img_protocol proto;
    borg_buf out;
    uint32_t cols, rows;
    int rc;
} render_job;

static void *render_worker(void *arg)
{
    render_job *j = arg;
    j->rc = borg_img_render(j->png->data, j->png->len, j->proto, 30, 8, 9, 18, 0x202020, &j->out,
                            &j->cols, &j->rows);
    return NULL;
}

static void test_render(const borg_buf *png)
{
    puts("[img] one-shot render, concurrent workers");
    render_job jobs[8];
    pthread_t th[8];
    for (int i = 0; i < 8; i++) {
        jobs[i] = (render_job){png, (borg_img_protocol)(i % 4), {0}, 0, 0, -99};
        pthread_create(&th[i], NULL, render_worker, &jobs[i]);
    }
    for (int i = 0; i < 8; i++)
        pthread_join(th[i], NULL);
    for (int i = 0; i < 8; i++) {
        CHECK_RC(jobs[i].rc, BORG_OK);
        CHECK(jobs[i].cols >= 1 && jobs[i].cols <= 30 && jobs[i].rows >= 1 && jobs[i].rows <= 8);
    }
    for (int i = 0; i < 4; i++) /* same input on two threads -> identical bytes */
        CHECK(jobs[i].out.len == jobs[i + 4].out.len &&
              !memcmp(jobs[i].out.data, jobs[i + 4].out.data, jobs[i].out.len));
    render_job *hb = &jobs[BORG_IMG_HALFBLOCK];
    CHECK(count_sub(hb->out.data, hb->out.len, "\n") == hb->rows); /* exact row count */
    CHECK(count_sub(hb->out.data, hb->out.len, "\xe2\x96\x80") == (size_t)hb->rows * hb->cols);
    for (int i = 0; i < 4; i++)
        printf("    %-10s %ux%u cells, %zu bytes\n", borg_img_protocol_name((borg_img_protocol)i),
               jobs[i].cols, jobs[i].rows, jobs[i].out.len);
    for (int i = 0; i < 8; i++)
        borg_buf_free(&jobs[i].out);
}

/* ---------- audio tests ---------- */

static void tone(int16_t *s, size_t n, double amp, double hz)
{
    for (size_t i = 0; i < n; i++)
        s[i] = (int16_t)lrint(amp * 32767.0 * sin(2 * M_PI * hz * (double)i / 16000.0));
}

static void test_wav(void)
{
    puts("[audio] 16 kHz WAV encode/parse");
    int16_t *s = malloc(16000 * sizeof *s);
    tone(s, 16000, 0.5, 440);
    borg_buf w;
    borg_wav_info info;
    CHECK_RC(borg_audio_wav_encode_i16(s, 16000, BORG_AUDIO_SAMPLE_RATE, &w), BORG_OK);
    CHECK(w.len == 44 + 32000 && !memcmp(w.data, "RIFF", 4) && !memcmp(w.data + 8, "WAVEfmt ", 8));
    CHECK_RC(borg_audio_wav_parse(w.data, w.len, &info), BORG_OK);
    CHECK(info.format == 1 && info.channels == 1 && info.sample_rate == 16000 &&
          info.bits_per_sample == 16 && info.data_offset == 44 && info.data_len == 32000);
    CHECK(w.data[44] == (uint8_t)s[0] && w.data[47] == (uint8_t)((uint16_t)s[1] >> 8));
    char path[] = "/tmp/borg_media_test_XXXXXX";
    int fd = mkstemp(path);
    CHECK(fd >= 0);
    close(fd);
    CHECK_RC(borg_audio_wav_write_file(path, s, 16000, 16000), BORG_OK);
    FILE *f = fopen(path, "rb");
    uint8_t *back = malloc(w.len + 1);
    size_t n = f ? fread(back, 1, w.len + 1, f) : 0;
    if (f) fclose(f);
    CHECK(n == w.len && !memcmp(back, w.data, w.len));
    unlink(path);
    free(back);
    borg_buf_free(&w);

    float fs[5] = {0.0f, 0.5f, -2.0f, 2.0f, NAN};
    CHECK_RC(borg_audio_wav_encode_f32(fs, 5, 16000, 1, &w), BORG_OK);
    CHECK_RC(borg_audio_wav_parse(w.data, w.len, &info), BORG_OK);
    CHECK(info.format == 3 && info.bits_per_sample == 32 && info.data_len == 20);
    float back3;
    memcpy(&back3, w.data + info.data_offset + 8, 4);
    CHECK(back3 == -1.0f);
    borg_buf_free(&w);
    CHECK_RC(borg_audio_wav_encode_f32(fs, 5, 16000, 0, &w), BORG_OK);
    CHECK_RC(borg_audio_wav_parse(w.data, w.len, &info), BORG_OK);
    CHECK(info.format == 1 && info.data_len == 10);
    const uint8_t *pcm = w.data + info.data_offset;
    CHECK((int16_t)(pcm[4] | pcm[5] << 8) == -32767 && (int16_t)(pcm[6] | pcm[7] << 8) == 32767 &&
          pcm[8] == 0 && pcm[9] == 0);
    borg_buf_free(&w);
    static const uint8_t bad[] = "RIFF\x04\x00\x00\x00WAVE";
    CHECK_RC(borg_audio_wav_parse(bad, sizeof bad - 1, &info), BORG_E_FORMAT);
    free(s);
}

static void test_levels_vad(void)
{
    puts("[audio] RMS/peak meter and VAD");
    int16_t s[1600];
    borg_audio_level lv;
    tone(s, 1600, 1.0, 1000);
    borg_audio_level_i16(s, 1600, &lv);
    CHECK(fabsf(lv.rms_dbfs - (-3.01f)) < 0.1f && fabsf(lv.peak_dbfs) < 0.05f);
    memset(s, 0, sizeof s);
    borg_audio_level_i16(s, 1600, &lv);
    CHECK(lv.rms_dbfs == -120.0f && lv.peak == 0);
    float f[4] = {0.5f, -0.5f, 0.5f, -0.5f};
    borg_audio_level_f32(f, 4, &lv);
    CHECK(fabsf(lv.rms_dbfs - (-6.02f)) < 0.05f);

    borg_vad vad;
    borg_vad_init(&vad);
    unsigned seed = 12345;
    int frame_speech[150], onset = -1, offset = -1;
    for (int fr = 0; fr < 150; fr++) {
        int16_t fbuf[320];
        for (int i = 0; i < 320; i++) {
            seed = seed * 1103515245u + 12345u;
            int noise = (int)((seed >> 16) % 21) - 10; /* ~ -73 dBFS room noise */
            double sp = fr >= 50 && fr < 100
                            ? 0.1 * 32767 * sin(2 * M_PI * 220 * (fr * 320 + i) / 16000.0) : 0;
            fbuf[i] = (int16_t)(noise + lrint(sp));
        }
        frame_speech[fr] = borg_vad_process_i16(&vad, fbuf, 320);
        if (fr >= 50 && onset < 0 && frame_speech[fr]) onset = fr;
        if (fr >= 100 && offset < 0 && !frame_speech[fr]) offset = fr;
    }
    int silent_before = 1;
    for (int fr = 0; fr < 50; fr++) silent_before &= !frame_speech[fr];
    CHECK(silent_before);
    CHECK(onset >= 50 && onset <= 52); /* attack: 2 frames (40 ms) */
    int held = 1;
    for (int fr = onset; fr < 100; fr++) held &= frame_speech[fr];
    CHECK(held);
    CHECK(offset >= 110 && offset <= 120); /* 300 ms hangover */
    CHECK(vad.noise_floor_dbfs < -60.0f);
    printf("    onset frame %d, release frame %d, noise floor %.1f dBFS\n", onset, offset,
           vad.noise_floor_dbfs);
}

static void test_capture(void)
{
    puts("[audio] microphone capture helper");
    borg_audio_backend b = borg_audio_backend_detect(BORG_AUDIO_BACKEND_AUTO);
    printf("    auto backend: %s\n", borg_audio_backend_name(b));
    if (b == BORG_AUDIO_BACKEND_AUTO) {
        puts("    (no recorder on PATH; skipped)");
        return;
    }
    borg_audio_capture *cap;
    CHECK_RC(borg_audio_capture_start(b, &cap), BORG_OK);
    if (!cap)
        return;
    CHECK(borg_audio_capture_fd(cap) >= 0 && borg_audio_capture_backend(cap) == b);
    int16_t buf[4096];
    long total = 0;
    int rc = 0;
    for (int i = 0; i < 40 && total < 8000; i++) {
        rc = borg_audio_capture_read(cap, buf, 4096, 50);
        if (rc < 0) break;
        total += rc;
    }
    borg_audio_level lv;
    borg_audio_level_i16(buf, rc > 0 ? (size_t)rc : 0, &lv);
    printf("    captured %ld samples in <=2 s, last block %.1f dBFS\n", total, lv.rms_dbfs);
    CHECK(rc >= 0 || rc == BORG_E_IO);
    borg_audio_capture_stop(cap);
}

/* ---------- dictation tests ---------- */

/* Tiny loopback stub server: 200 OK on /health, 500 internal error on
 * /v1/audio/transcriptions (reproduces a GPU-lost parakeet-server). */
typedef struct {
    int lfd;
    unsigned port;
    volatile int stop;
    int health_hits;
    int infer_hits;
} wedged_stub;

static void *wedged_stub_thread(void *arg)
{
    wedged_stub *st = arg;
    while (!st->stop) {
        struct pollfd p = {st->lfd, POLLIN, 0};
        if (poll(&p, 1, 50) <= 0)
            continue;
        int c = accept(st->lfd, NULL, NULL);
        if (c < 0)
            continue;
        char buf[4096];
        size_t got = 0;
        long clen = 0;
        char *hdr_end = NULL;
        struct pollfd cp = {c, POLLIN, 0};
        while (poll(&cp, 1, 500) > 0) {
            ssize_t n = recv(c, buf + got, sizeof buf - 1 - got, 0);
            if (n <= 0)
                break;
            got += (size_t)n;
            buf[got] = 0;
            if (!hdr_end) {
                hdr_end = strstr(buf, "\r\n\r\n");
                if (hdr_end) {
                    const char *cl = strstr(buf, "Content-Length:");
                    if (cl && cl < hdr_end)
                        clen = strtol(cl + 15, NULL, 10);
                }
            }
            if (hdr_end) {
                size_t body_got = got - (size_t)((hdr_end + 4) - buf);
                if ((long)body_got >= clen || got >= sizeof buf - 1)
                    break;
            }
        }
        /* Drain any remaining upload bytes so the client doesn't see EPIPE before reading 500. */
        if (hdr_end && clen > 0) {
            long rem = clen - (long)(got - (size_t)((hdr_end + 4) - buf));
            char sink[4096];
            while (rem > 0 && poll(&cp, 1, 500) > 0) {
                ssize_t n = recv(c, sink, sizeof sink, 0);
                if (n <= 0)
                    break;
                rem -= (long)n;
            }
        }
        const char *resp;
        if (!strncmp(buf, "GET /health", 11)) {
            st->health_hits++;
            resp = "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\n"
                   "Content-Length: 15\r\n\r\n{\"status\":\"ok\"}";
        } else {
            st->infer_hits++;
            resp = "HTTP/1.1 500 Internal Server Error\r\nConnection: close\r\n"
                   "Content-Type: application/json\r\nContent-Length: 74\r\n\r\n"
                   "{\"error\":{\"message\":\"internal transcription error\",\"type\":\"server_error\"}}";
        }
        size_t rlen = strlen(resp), off = 0;
        while (off < rlen) {
            ssize_t w = send(c, resp + off, rlen - off, 0);
            if (w <= 0)
                break;
            off += (size_t)w;
        }
        close(c);
    }
    return NULL;
}

static long read_record_pid(const char *dir, char *url_out, size_t url_cap)
{
    char rec[1200];
    snprintf(rec, sizeof rec, "%s/server.json", dir);
    FILE *f = fopen(rec, "r");
    if (!f)
        return 0;
    char json[4096] = {0};
    size_t n = fread(json, 1, sizeof json - 1, f);
    fclose(f);
    if (!n)
        return 0;
    const char *pp = strstr(json, "\"pid\": ");
    long pid = pp ? strtol(pp + 7, NULL, 10) : 0;
    if (url_out && url_cap) {
        url_out[0] = 0;
        const char *up = strstr(json, "\"base_url\": \"");
        if (up) {
            up += 13;
            const char *eq = strchr(up, '"');
            if (eq && (size_t)(eq - up) < url_cap) {
                memcpy(url_out, up, (size_t)(eq - up));
                url_out[eq - up] = 0;
            }
        }
    }
    return pid;
}

static void write_stub_record(const char *dir, unsigned port, const char *url,
                              const borg_dict_runtime *rt)
{
    char rec[1200];
    snprintf(rec, sizeof rec, "%s/server.json", dir);
    FILE *f = fopen(rec, "wb");
    if (!f)
        return;
    fprintf(f,
            "{\n  \"pid\": 0,\n  \"port\": %u,\n  \"base_url\": \"%s\",\n"
            "  \"server_bin\": \"%s\",\n  \"model_path\": \"%s\",\n"
            "  \"accelerator\": \"%s\"\n}",
            port, url, rt->server_bin, rt->model_path, borg_dict_accel_id(rt->accel));
    fclose(f);
}

static void kill_test_pid(long pid, const char *url)
{
    if (pid > 0)
        kill((pid_t)pid, SIGTERM);
    for (int i = 0; i < 100 && url && url[0] && borg_dict_health(url, 100) == BORG_OK; i++)
        usleep(20000);
}

static void test_dictation(void)
{
    puts("[dict] parakeet.cpp runtime discovery");
    borg_dict_model m;
    borg_dict_accel a;
    for (int i = 0; i < 3; i++) {
        CHECK_RC(borg_dict_model_from_id(borg_dict_model_id((borg_dict_model)i), &m), BORG_OK);
        CHECK(m == (borg_dict_model)i);
        CHECK_RC(borg_dict_accel_from_id(borg_dict_accel_id((borg_dict_accel)i), &a), BORG_OK);
        CHECK(a == (borg_dict_accel)i);
    }
    CHECK_RC(borg_dict_model_from_id("whisper", &m), BORG_E_INVAL);
    CHECK(!strcmp(borg_dict_model_name(BORG_DICT_MODEL_PARAKEET_V2), "parakeet-tdt-0.6b-v2"));

    borg_dict_runtime cpu, gpu;
    CHECK_RC(borg_dict_discover(BORG_DICT_MODEL_PARAKEET_V2, BORG_DICT_ACCEL_AUTO, NULL, &cpu), BORG_OK);
    borg_dict_accel best = borg_dict_pick_accel(BORG_DICT_MODEL_PARAKEET_V2);
    CHECK_RC(borg_dict_discover(BORG_DICT_MODEL_PARAKEET_V2, best, NULL, &gpu), BORG_OK);
    printf("    gpu: nvidia=%d vulkan=%d metal=%d -> best accelerator %s\n", gpu.gpu_nvidia,
           gpu.gpu_vulkan, gpu.gpu_metal, borg_dict_accel_id(best));
    printf("    cpu runtime=%d model=%d server=%s\n", cpu.runtime_installed, cpu.model_installed,
           cpu.server_bin[0] ? cpu.server_bin : "-");
    printf("    %s runtime=%d server=%s\n", borg_dict_accel_id(best), gpu.runtime_installed,
           gpu.server_bin[0] ? gpu.server_bin : "-");
    borg_dict_runtime ov;
    CHECK_RC(borg_dict_discover(BORG_DICT_MODEL_PARAKEET_V2, BORG_DICT_ACCEL_AUTO, "/nonexistent.gguf", &ov), BORG_OK);
    CHECK(!ov.model_installed && !strcmp(ov.model_path, "/nonexistent.gguf"));
#ifdef __linux__
    /* Per-model directory discovery (parakeet-v3) + SONAME symlink self-healing. */
    {
        char tmp[] = "/tmp/borg_media_v3_XXXXXX";
        if (mkdtemp(tmp)) {
            char d1[128], d2[128], d3[128], d4[128], binp[160], libp[160], sonamep[160];
            snprintf(d1, sizeof d1, "%s/borg", tmp);
            snprintf(d2, sizeof d2, "%s/borg/dictation", tmp);
            snprintf(d3, sizeof d3, "%s/borg/dictation/parakeet-v3", tmp);
            snprintf(d4, sizeof d4, "%s/borg/dictation/parakeet-v3/runtime-nvidia", tmp);
            mkdir(d1, 0700);
            mkdir(d2, 0700);
            mkdir(d3, 0700);
            mkdir(d4, 0700);
            snprintf(binp, sizeof binp, "%s/borg/dictation/parakeet-v3/runtime-nvidia/parakeet-server", tmp);
            snprintf(libp, sizeof libp, "%s/borg/dictation/parakeet-v3/runtime-nvidia/libcudart.so.12.9.79", tmp);
            snprintf(sonamep, sizeof sonamep, "%s/borg/dictation/parakeet-v3/runtime-nvidia/libcudart.so.12", tmp);
            FILE *bf = fopen(binp, "wb");
            if (bf) { fputs("#!/bin/sh\nexit 1\n", bf); fclose(bf); chmod(binp, 0755); }
            FILE *lf = fopen(libp, "wb");
            if (lf) { fclose(lf); }
            const char *prev_xdg = getenv("XDG_DATA_HOME");
            char *saved_xdg = prev_xdg ? strdup(prev_xdg) : NULL;
            setenv("XDG_DATA_HOME", tmp, 1);
            borg_dict_runtime v3;
            CHECK_RC(borg_dict_discover(BORG_DICT_MODEL_PARAKEET_V3, BORG_DICT_ACCEL_NVIDIA, binp, &v3), BORG_OK);
            CHECK(v3.runtime_installed && strstr(v3.server_bin, "/parakeet-v3/runtime-nvidia/parakeet-server") != NULL);
            borg_dict_server *s3 = NULL;
            (void)borg_dict_server_open(&v3, 0, 500, &s3);
            if (s3) borg_dict_server_close(s3);
            struct stat lst;
            CHECK(lstat(sonamep, &lst) == 0 && S_ISLNK(lst.st_mode));
            if (saved_xdg) { setenv("XDG_DATA_HOME", saved_xdg, 1); free(saved_xdg); }
            else unsetenv("XDG_DATA_HOME");
            unlink(sonamep); unlink(libp); unlink(binp);
            rmdir(d4); rmdir(d3); rmdir(d2); rmdir(d1); rmdir(tmp);
        }
    }
#endif
    borg_dict_server *srv = NULL;
    CHECK_RC(borg_dict_server_open(&ov, 1, 1000, &srv), BORG_E_UNAVAILABLE);
    CHECK_RC(borg_dict_health("https://127.0.0.1:1", 100), BORG_E_UNSUPPORTED);
    CHECK_RC(borg_dict_health("http://127.0.0.1:1", 200), BORG_E_UNAVAILABLE);

    int16_t *s = malloc(32000 * sizeof *s);
    tone(s, 32000, 0.3, 440);
    borg_buf wav;
    CHECK_RC(borg_audio_wav_encode_i16(s, 32000, 16000, &wav), BORG_OK);
    free(s);
    borg_dict_result res;

    if (gpu.runtime_installed && gpu.model_installed) {
        puts("[dict] warm shared server (reuse or start) + HTTP transcription");
        CHECK_RC(borg_dict_server_open(&gpu, 1, 120000, &srv), BORG_OK);
        if (srv) {
            const char *url = borg_dict_server_base_url(srv);
            CHECK_RC(borg_dict_health(url, 1000), BORG_OK);
            for (int pass = 0; pass < 2; pass++) {
                CHECK_RC(borg_dict_transcribe_wav(url, borg_dict_model_name(gpu.model), NULL,
                                                  wav.data, wav.len, 60000, &res), BORG_OK);
                CHECK(res.http_status == 200 && res.text != NULL);
                CHECK(fabs(res.audio_ms - 2000.0) < 1.0 && res.total_ms > 0);
                printf("    %s %s pass %d: \"%s\" audio %.0f ms, upload %.1f ms, total %.1f ms, RTFx %.1f\n",
                       borg_dict_server_reused(srv) ? "reused" : "started", url, pass,
                       res.text ? res.text : "", res.audio_ms, res.request_ms, res.total_ms, res.rtfx);
                borg_dict_result_free(&res);
            }
            CHECK_RC(borg_dict_transcribe_wav(url, "m", NULL, wav.data, 44, 1000, &res), BORG_E_FORMAT);
            borg_dict_server_close(srv);
        }
    } else {
        puts("    (no GPU/auto parakeet runtime+model installed; warm server test skipped)");
    }
    if (cpu.runtime_installed && cpu.model_installed && getenv("BORG_MEDIA_TEST_NO_SPAWN") == NULL) {
        puts("[dict] ephemeral CPU server lifecycle");
        CHECK_RC(borg_dict_server_open(&cpu, 0, 120000, &srv), BORG_OK);
        if (srv) {
            char url[64];
            snprintf(url, sizeof url, "%s", borg_dict_server_base_url(srv));
            CHECK(!borg_dict_server_reused(srv));
            CHECK_RC(borg_dict_transcribe_wav(url, borg_dict_model_name(cpu.model), NULL, wav.data,
                                              wav.len, 60000, &res), BORG_OK);
            printf("    started %s: \"%s\" total %.1f ms, RTFx %.1f\n", url, res.text ? res.text : "",
                   res.total_ms, res.rtfx);
            borg_dict_result_free(&res);
            borg_dict_server_close(srv);
            CHECK(borg_dict_health(url, 200) != BORG_OK); /* owned server terminated */
        }
        puts("[dict] shared server: start, record server.json, reuse, terminate");
        borg_dict_runtime shared = cpu;
        char dir[] = "/tmp/borg_media_rt_XXXXXX";
        if (mkdtemp(dir)) {
            snprintf(shared.runtime_dir, sizeof shared.runtime_dir, "%s", dir);
            CHECK_RC(borg_dict_server_open(&shared, 1, 120000, &srv), BORG_OK);
            if (srv) {
                CHECK(!borg_dict_server_reused(srv));
                borg_dict_server_close(srv); /* shared: stays warm */
                CHECK_RC(borg_dict_server_open(&shared, 1, 120000, &srv), BORG_OK);
                CHECK(srv && borg_dict_server_reused(srv));
                char url[64] = {0};
                if (srv)
                    snprintf(url, sizeof url, "%s", borg_dict_server_base_url(srv));
                borg_dict_server_close(srv);
                CHECK_RC(borg_dict_health(url, 1000), BORG_OK);
                char rec[1200];
                snprintf(rec, sizeof rec, "%s/server.json", dir);
                FILE *f = fopen(rec, "r");
                char json[4096] = {0};
                if (f) {
                    CHECK(fread(json, 1, sizeof json - 1, f) > 0);
                    fclose(f);
                }
                const char *pp = strstr(json, "\"pid\": ");
                long pid = pp ? strtol(pp + 7, NULL, 10) : 0;
                CHECK(pid > 0 && strstr(json, "\"accelerator\": \"auto\"") && strstr(json, url));
                printf("    shared server pid %ld at %s reused across opens\n", pid, url);
                if (pid > 0)
                    kill((pid_t)pid, SIGTERM);
                for (int i = 0; i < 100 && borg_dict_health(url, 100) == BORG_OK; i++)
                    usleep(20000);
                CHECK(borg_dict_health(url, 100) != BORG_OK);
            }
            char path[1200];
            const char *names[] = {"server.json", "server.lock", "parakeet-server.log"};
            for (int i = 0; i < 3; i++) {
                snprintf(path, sizeof path, "%s/%s", dir, names[i]);
                unlink(path);
            }
            rmdir(dir);
        }
        if (cpu.cli_bin[0]) {
            puts("[dict] cold parakeet-cli transcription");
            char path[] = "/tmp/borg_media_dict_XXXXXX";
            int fd = mkstemp(path);
            if (fd >= 0) {
                CHECK(write(fd, wav.data, wav.len) == (ssize_t)wav.len);
                close(fd);
                CHECK_RC(borg_dict_transcribe_cli(&cpu, path, 60000, &res), BORG_OK);
                CHECK(res.text != NULL && fabs(res.audio_ms - 2000.0) < 1.0);
                printf("    cli: \"%s\" total %.1f ms, RTFx %.1f\n", res.text ? res.text : "",
                       res.total_ms, res.rtfx);
                borg_dict_result_free(&res);
                unlink(path);
            }
        }
    }

    puts("[dict] wedged HTTP 500 server recovery, poisoned-log detection, and GPU->CPU fallback");
    int lfd = socket(AF_INET, SOCK_STREAM, 0);
    CHECK(lfd >= 0);
    if (lfd >= 0) {
        struct sockaddr_in a;
        memset(&a, 0, sizeof a);
        a.sin_family = AF_INET;
        a.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
        socklen_t alen = sizeof a;
        CHECK(bind(lfd, (struct sockaddr *)&a, sizeof a) == 0);
        CHECK(listen(lfd, 16) == 0);
        CHECK(getsockname(lfd, (struct sockaddr *)&a, &alen) == 0);
        wedged_stub st = {lfd, ntohs(a.sin_port), 0, 0, 0};
        pthread_t tid;
        CHECK(pthread_create(&tid, NULL, wedged_stub_thread, &st) == 0);
        char stub_url[64];
        snprintf(stub_url, sizeof stub_url, "http://127.0.0.1:%u", st.port);

        /* Direct call extracts the JSON error message from HTTP 500. */
        CHECK_RC(borg_dict_health(stub_url, 1000), BORG_OK);
        CHECK_RC(borg_dict_transcribe_wav(stub_url, "parakeet-tdt-0.6b-v2", NULL, wav.data,
                                          wav.len, 5000, &res), BORG_E_PROTOCOL);
        CHECK(res.http_status == 500);
        CHECK(!strcmp(borg_dict_result_text(&res), "internal transcription error"));
        borg_dict_result_free(&res);

        if (cpu.runtime_installed && cpu.model_installed && getenv("BORG_MEDIA_TEST_NO_SPAWN") == NULL) {
            char dir[] = "/tmp/borg_media_rec_XXXXXX";
            if (mkdtemp(dir)) {
                borg_dict_runtime rec = cpu;
                snprintf(rec.runtime_dir, sizeof rec.runtime_dir, "%s", dir);
                write_stub_record(dir, st.port, stub_url, &rec);

                /* 1) Managed transcription hits wedged 500 stub, restarts a fresh server, and succeeds. */
                int infer_before = st.infer_hits;
                CHECK_RC(borg_dict_transcribe_managed(&rec, wav.data, wav.len, 60000, 60000, &res),
                         BORG_OK);
                CHECK(st.infer_hits == infer_before + 1);
                CHECK(res.http_status == 200 && res.text != NULL);
                borg_dict_result_free(&res);
                char fresh_url[64] = {0};
                long fresh_pid = read_record_pid(dir, fresh_url, sizeof fresh_url);
                CHECK(fresh_pid > 0 && strcmp(fresh_url, stub_url) != 0);
                CHECK_RC(borg_dict_health(fresh_url, 1000), BORG_OK);
                printf("    recovered from wedged %s -> fresh pid %ld at %s\n", stub_url,
                       fresh_pid, fresh_url);
                kill_test_pid(fresh_pid, fresh_url);

                /* 2) Poisoned parakeet-server.log causes borg_dict_server_open to replace proactively. */
                write_stub_record(dir, st.port, stub_url, &rec);
                char logp[1200];
                snprintf(logp, sizeof logp, "%s/parakeet-server.log", dir);
                FILE *lf = fopen(logp, "wb");
                if (lf) {
                    fprintf(lf,
                            "parakeet-server: listening on %s (model: %s)\n"
                            "radv/amdgpu: The CS has been cancelled because the context is lost.\n"
                            "parakeet-server: inference error: vk::Queue::submit: ErrorDeviceLost\n",
                            stub_url, rec.model_path);
                    fclose(lf);
                }
                CHECK_RC(borg_dict_server_open(&rec, 1, 60000, &srv), BORG_OK);
                if (srv) {
                    CHECK(!borg_dict_server_reused(srv));
                    CHECK(strcmp(borg_dict_server_base_url(srv), stub_url) != 0);
                    borg_dict_server_close(srv);
                }
                fresh_pid = read_record_pid(dir, fresh_url, sizeof fresh_url);
                CHECK(fresh_pid > 0 && strcmp(fresh_url, stub_url) != 0);
                kill_test_pid(fresh_pid, fresh_url);

                /* 3) Broken GPU accelerator automatically falls back to CPU runtime. */
                borg_dict_runtime broken_gpu = cpu;
                broken_gpu.accel = BORG_DICT_ACCEL_VULKAN;
                snprintf(broken_gpu.runtime_dir, sizeof broken_gpu.runtime_dir, "%s", dir);
                snprintf(broken_gpu.server_bin, sizeof broken_gpu.server_bin,
                         "/nonexistent/borg-broken-vulkan-server");
                broken_gpu.cli_bin[0] = 0;
                CHECK_RC(borg_dict_transcribe_managed(&broken_gpu, wav.data, wav.len, 5000, 60000,
                                                      &res), BORG_OK);
                CHECK(res.http_status == 200 && res.text != NULL);
                printf("    broken GPU fell back to CPU cleanly (%.1f ms)\n", res.total_ms);
                borg_dict_result_free(&res);

                char p[1200];
                const char *names[] = {"server.json", "server.lock", "parakeet-server.log"};
                for (int i = 0; i < 3; i++) {
                    snprintf(p, sizeof p, "%s/%s", dir, names[i]);
                    unlink(p);
                }
                rmdir(dir);
            }
        }

        st.stop = 1;
        pthread_join(tid, NULL);
        close(lfd);
    }
    borg_buf_free(&wav);
}

/* ---------- CUA tests ---------- */

static void hex_of(const uint8_t *d, char *out)
{
    borg_cua_hex(d, out);
}

static void test_cua(void)
{
    puts("[cua] capability probe");
    borg_cua_caps c;
    CHECK_RC(borg_cua_probe(NULL, &c), BORG_OK);
#ifdef __linux__
    CHECK(c.platform == BORG_CUA_PLATFORM_LINUX);
    CHECK(c.private_display == c.borg_display);
    CHECK(!c.borg_display || access(c.borg_display_path, X_OK) == 0);
#endif
    printf("    wayland=%d x11=%d bus=%d atspi=%d uinput=%d wtype=%d xdotool=%d borg-display=%d (%s)\n"
           "    grim=%d slurp=%d dms=%d screenshot=%s desktop_input=%d\n",
           c.wayland, c.x11, c.session_bus, c.atspi, c.uinput_writable, c.wtype, c.xdotool,
           c.borg_display, c.borg_display_path, c.grim, c.slurp, c.dms,
           c.screenshot_backend[0] ? c.screenshot_backend : "none", c.desktop_input);

    puts("[cua] SHA-256 / HMAC vectors");
    uint8_t d[32];
    char hex[65];
    borg_sha256((const uint8_t *)"", 0, d);
    hex_of(d, hex);
    CHECK(!strcmp(hex, "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"));
    borg_sha256((const uint8_t *)"abc", 3, d);
    hex_of(d, hex);
    CHECK(!strcmp(hex, "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"));
    const char *v448 = "abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq";
    borg_sha256((const uint8_t *)v448, strlen(v448), d);
    hex_of(d, hex);
    CHECK(!strcmp(hex, "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"));
    const char *msg = "what do ya want for nothing?";
    borg_hmac_sha256((const uint8_t *)"Jefe", 4, (const uint8_t *)msg, strlen(msg), d);
    hex_of(d, hex);
    CHECK(!strcmp(hex, "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"));

    puts("[cua] canonical args");
    const char *raw = " { \"b\" : [1.0, 2E2, -0, 0.000001, 1e-7, 12.50, \"x\\u00e9\\n\\/\"],\n"
                      "   \"a\": {\"z\": true, \"y\": null, \"confirmed\": 1}, \"confirmed\": true,"
                      " \"confirmation_token\": \"t\" } ";
    borg_buf canon;
    CHECK_RC(borg_cua_canonical_args(raw, strlen(raw), &canon), BORG_OK);
    const char *want = "{\"a\":{\"confirmed\":1,\"y\":null,\"z\":true},"
                       "\"b\":[1,200,0,0.000001,1e-7,12.5,\"x\xc3\xa9\\n/\"]}";
    CHECK(canon.len == strlen(want) && !memcmp(canon.data, want, canon.len));
    if (canon.len != strlen(want) || memcmp(canon.data, want, canon.len))
        fprintf(stderr, "    got %.*s\n", (int)canon.len, canon.data);
    borg_buf_free(&canon);
    const char *dup = "{\"a\":1,\"a\":2}", *bad = "{\"a\":01}", *trail = "{} x";
    const char *badutf = "{\"a\":\"\xff\"}", *lone = "{\"a\":\"\\ud800\"}";
    CHECK_RC(borg_cua_canonical_args(dup, strlen(dup), &canon), BORG_E_FORMAT);
    CHECK_RC(borg_cua_canonical_args(bad, strlen(bad), &canon), BORG_E_FORMAT);
    CHECK_RC(borg_cua_canonical_args(trail, strlen(trail), &canon), BORG_E_FORMAT);
    CHECK_RC(borg_cua_canonical_args(badutf, strlen(badutf), &canon), BORG_E_FORMAT);
    CHECK_RC(borg_cua_canonical_args(lone, strlen(lone), &canon), BORG_E_FORMAT);
    char deep[200];
    memset(deep, '[', 100);
    memset(deep + 100, ']', 100);
    CHECK_RC(borg_cua_canonical_args(deep, 200, &canon), BORG_E_TOOLARGE);

    puts("[cua] HumanConfirmationToken binding");
    const char *args1 = "{\"element_id\":\"e42\",\"window_id\":\"pd:3\",\"x\":10.0}";
    const char *args2 = "{ \"x\": 1e1, \"window_id\": \"pd:3\", \"confirmed\": true, \"element_id\": \"e42\" }";
    const char *args3 = "{\"element_id\":\"e43\",\"window_id\":\"pd:3\",\"x\":10}";
    uint8_t h1[32], h2[32], h3[32], hx[32], hy[32];
    CHECK_RC(borg_cua_action_hash("sess-1", "call-9", "click", args1, strlen(args1), h1), BORG_OK);
    CHECK_RC(borg_cua_action_hash("sess-1", "call-9", "click", args2, strlen(args2), h2), BORG_OK);
    CHECK(!memcmp(h1, h2, 32)); /* key order, whitespace, number spelling, confirmed flag */
    CHECK_RC(borg_cua_action_hash("sess-1", "call-9", "click", args3, strlen(args3), h3), BORG_OK);
    CHECK(memcmp(h1, h3, 32));
    CHECK_RC(borg_cua_action_hash("sess-1", "call-9", "set_value", args1, strlen(args1), hx), BORG_OK);
    CHECK(memcmp(h1, hx, 32));
    CHECK_RC(borg_cua_action_hash("sess-2", "call-9", "click", args1, strlen(args1), hx), BORG_OK);
    CHECK(memcmp(h1, hx, 32));
    CHECK_RC(borg_cua_action_hash("ab", "c", "click", NULL, 0, hx), BORG_OK);
    CHECK_RC(borg_cua_action_hash("a", "bc", "click", NULL, 0, hy), BORG_OK);
    CHECK(memcmp(hx, hy, 32)); /* length-prefixed fields */
    CHECK_RC(borg_cua_action_hash("", "c", "click", NULL, 0, hx), BORG_E_INVAL);
    borg_cua_hex(h1, hex);
    printf("    action hash %s\n", hex);

    const uint8_t secret[32] = "runtime-secret-0123456789abcdef";
    uint8_t token[32];
    CHECK_RC(borg_cua_confirm_token(secret, 32, h1, token), BORG_OK);
    CHECK_RC(borg_cua_confirm_verify(secret, 32, "sess-1", "call-9", "click", args2, strlen(args2), token), BORG_OK);
    CHECK_RC(borg_cua_confirm_verify(secret, 32, "sess-1", "call-9", "click", args3, strlen(args3), token), BORG_E_MISMATCH);
    CHECK_RC(borg_cua_confirm_verify(secret, 32, "sess-1", "call-10", "click", args1, strlen(args1), token), BORG_E_MISMATCH);
    uint8_t other[32];
    memcpy(other, secret, 32);
    other[0] ^= 1;
    CHECK_RC(borg_cua_confirm_verify(other, 32, "sess-1", "call-9", "click", args1, strlen(args1), token), BORG_E_MISMATCH);
    token[31] ^= 0x80;
    CHECK_RC(borg_cua_confirm_verify(secret, 32, "sess-1", "call-9", "click", args1, strlen(args1), token), BORG_E_MISMATCH);
    CHECK(memcmp(token, h1, 32)); /* the token is not the public hash */
    CHECK_RC(borg_cua_confirm_token(secret, 8, h1, token), BORG_E_INVAL);

    puts("[cua] consequential-action rule");
    CHECK(borg_cua_action_is_consequential("click", "Send message"));
    CHECK(borg_cua_action_is_consequential("type_text", "Enter PIN"));
    CHECK(borg_cua_action_is_consequential("pointer_click", "delete-all"));
    CHECK(!borg_cua_action_is_consequential("click", "Sender details"));
    CHECK(!borg_cua_action_is_consequential("click", "Pinned tabs"));
    CHECK(!borg_cua_action_is_consequential("observe", "Delete"));
    CHECK(!borg_cua_action_is_consequential("click", "Supprimér"));
}

int main(void)
{
    printf("libborg_media ABI %d\n", borg_media_abi_version());
    borg_buf png = {0};
    test_detect();
    test_fit();
    test_codecs(&png);
    test_resize();
    borg_img im;
    CHECK_RC(borg_img_decode(png.data, png.len, &im), BORG_OK);
    test_kitty(&im);
    test_iterm2(&im);
    test_sixel(&im);
    test_halfblock(&im);
    borg_img_free(&im);
    test_render(&png);
    borg_buf_free(&png);
    test_wav();
    test_levels_vad();
    test_capture();
    test_dictation();
    test_cua();
    printf("%s: %d checks, %d failures\n", failures ? "FAILED" : "PASSED", checks, failures);
    return failures ? 1 : 0;
}
