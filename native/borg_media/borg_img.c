/* borg_img.c - terminal image decode, resize and protocol encoders. */
#include "borg_media.h"

#include <ctype.h>
#include <math.h>
#include <setjmp.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <strings.h>

#include <gif_lib.h>
#include <jpeglib.h>
#include <png.h>
#include <webp/decode.h>

#define MAX_INPUT_BYTES ((size_t)64 * 1024 * 1024)
#define MAX_PIXELS ((uint64_t)64 * 1024 * 1024)
#define MAX_DIM 32768u
#define KITTY_CHUNK 4096

/* ---------- growable output buffer ---------- */

typedef struct {
    uint8_t *d;
    size_t len, cap;
    int err;
} sbuf;

static int sb_reserve(sbuf *s, size_t extra)
{
    if (s->err)
        return 0;
    if (s->len + extra <= s->cap)
        return 1;
    size_t cap = s->cap ? s->cap : 256;
    while (cap < s->len + extra) {
        if (cap > SIZE_MAX / 2) {
            s->err = BORG_E_NOMEM;
            return 0;
        }
        cap *= 2;
    }
    uint8_t *d = realloc(s->d, cap);
    if (!d) {
        s->err = BORG_E_NOMEM;
        return 0;
    }
    s->d = d;
    s->cap = cap;
    return 1;
}

static void sb_put(sbuf *s, const void *p, size_t n)
{
    if (sb_reserve(s, n)) {
        memcpy(s->d + s->len, p, n);
        s->len += n;
    }
}

static void sb_str(sbuf *s, const char *str) { sb_put(s, str, strlen(str)); }

static void sb_ch(sbuf *s, char c) { sb_put(s, &c, 1); }

static void sb_uint(sbuf *s, unsigned long v)
{
    char tmp[24];
    int n = snprintf(tmp, sizeof tmp, "%lu", v);
    sb_put(s, tmp, (size_t)n);
}

static int sb_finish(sbuf *s, borg_buf *out)
{
    if (s->err) {
        free(s->d);
        return s->err;
    }
    out->data = s->d;
    out->len = s->len;
    return BORG_OK;
}

static size_t b64_len(size_t n) { return (n + 2) / 3 * 4; }

static void b64_encode(const uint8_t *in, size_t n, char *out)
{
    static const char tbl[] =
        "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    size_t i = 0, o = 0;
    for (; i + 2 < n; i += 3) {
        uint32_t v = (uint32_t)in[i] << 16 | (uint32_t)in[i + 1] << 8 | in[i + 2];
        out[o++] = tbl[v >> 18];
        out[o++] = tbl[(v >> 12) & 63];
        out[o++] = tbl[(v >> 6) & 63];
        out[o++] = tbl[v & 63];
    }
    if (i < n) {
        uint32_t v = (uint32_t)in[i] << 16 | (i + 1 < n ? (uint32_t)in[i + 1] << 8 : 0);
        out[o++] = tbl[v >> 18];
        out[o++] = tbl[(v >> 12) & 63];
        out[o++] = i + 1 < n ? tbl[(v >> 6) & 63] : '=';
        out[o++] = '=';
    }
}

/* ---------- protocol detection ---------- */

static int eq(const char *a, const char *b) { return a && strcmp(a, b) == 0; }

static int da1_has_sixel(const char *r, size_t n)
{
    if (!r)
        return 0;
    for (size_t i = 0; i + 2 < n; i++) {
        if (r[i] != 0x1b || r[i + 1] != '[' || r[i + 2] != '?')
            continue;
        unsigned v = 0;
        int digits = 0;
        for (size_t j = i + 3; j < n; j++) {
            char c = r[j];
            if (c >= '0' && c <= '9') {
                v = v * 10 + (unsigned)(c - '0');
                if (v > 100000)
                    return 0;
                digits = 1;
            } else if (c == ';' || c == 'c') {
                if (digits && v == 4)
                    return 1;
                if (c == 'c')
                    return 0;
                v = 0;
                digits = 0;
            } else {
                return 0;
            }
        }
        return 0;
    }
    return 0;
}

borg_img_protocol borg_img_detect(const char *requested, const char *term,
                                  const char *term_program, const char *da1_reply,
                                  size_t da1_len)
{
    char req[16] = {0};
    if (requested) {
        while (isspace((unsigned char)*requested))
            requested++;
        size_t i = 0;
        for (; requested[i] && i + 1 < sizeof req; i++)
            req[i] = (char)tolower((unsigned char)requested[i]);
        while (i > 0 && isspace((unsigned char)req[i - 1]))
            req[--i] = 0;
    }
    if (eq(req, "halfblocks") || eq(req, "off") || eq(req, "0") || eq(req, "none"))
        return BORG_IMG_HALFBLOCK;
    if (eq(req, "kitty"))
        return BORG_IMG_KITTY;
    if (eq(req, "sixel"))
        return BORG_IMG_SIXEL;
    if (eq(req, "iterm2") || eq(req, "iterm"))
        return BORG_IMG_ITERM2;
    if (eq(term_program, "WezTerm") || eq(term_program, "iTerm.app"))
        return BORG_IMG_ITERM2;
    if (eq(term, "xterm-ghostty") || eq(term, "xterm-kitty") || eq(term_program, "ghostty") ||
        eq(term_program, "kitty"))
        return BORG_IMG_KITTY;
    if (eq(term, "foot") || eq(term, "foot-extra") || eq(term, "xterm-sixel"))
        return BORG_IMG_SIXEL;
    if (da1_has_sixel(da1_reply, da1_len))
        return BORG_IMG_SIXEL;
    return BORG_IMG_HALFBLOCK;
}

borg_img_protocol borg_img_detect_env(const char *da1_reply, size_t da1_len)
{
    return borg_img_detect(getenv("BORG_IMAGE_PROTOCOL"), getenv("TERM"),
                           getenv("TERM_PROGRAM"), da1_reply, da1_len);
}

const char *borg_img_protocol_name(borg_img_protocol p)
{
    switch (p) {
    case BORG_IMG_KITTY:
        return "kitty";
    case BORG_IMG_ITERM2:
        return "iterm2";
    case BORG_IMG_SIXEL:
        return "sixel";
    case BORG_IMG_HALFBLOCK:
        return "halfblocks";
    }
    return "halfblocks";
}

int borg_img_fit_cells(uint32_t img_w, uint32_t img_h, uint32_t max_cols, uint32_t max_rows,
                       uint32_t cell_w, uint32_t cell_h, uint32_t *out_cols, uint32_t *out_rows)
{
    if (!img_w || !img_h || !max_cols || !max_rows || !out_cols || !out_rows)
        return BORG_E_INVAL;
    double cw = cell_w ? cell_w : 1, ch = cell_h ? cell_h : 1;
    if ((double)img_w <= (double)max_cols * cw && (double)img_h <= (double)max_rows * ch) {
        /* Image already fits at native 1:1 pixels: reserve ceil cells so it never downscales. */
        double rows = ceil((double)img_h / ch);
        double cols = ceil((double)img_w / cw);
        if (rows < 1) rows = 1;
        if (rows > max_rows) rows = max_rows;
        if (cols < 1) cols = 1;
        if (cols > max_cols) cols = max_cols;
        *out_cols = (uint32_t)cols;
        *out_rows = (uint32_t)rows;
        return BORG_OK;
    }
    double scale = fmin((double)max_cols * cw / img_w, 1.0);
    double rows = floor(img_h * scale / ch);
    if (rows < 1)
        rows = 1;
    if (rows > max_rows)
        rows = max_rows;
    scale = fmin(scale, rows * ch / img_h);
    double cols = ceil(img_w * scale / cw);
    if (cols < 1)
        cols = 1;
    if (cols > max_cols)
        cols = max_cols;
    *out_cols = (uint32_t)cols;
    *out_rows = (uint32_t)rows;
    return BORG_OK;
}

/* ---------- decoding ---------- */

void borg_img_free(borg_img *img)
{
    if (!img)
        return;
    free(img->rgba);
    img->rgba = NULL;
    img->width = img->height = 0;
}

static int check_dims(uint64_t w, uint64_t h)
{
    if (!w || !h)
        return BORG_E_FORMAT;
    if (w > MAX_DIM || h > MAX_DIM || w * h > MAX_PIXELS)
        return BORG_E_TOOLARGE;
    return BORG_OK;
}

static int img_alloc(borg_img *img, uint32_t w, uint32_t h)
{
    img->rgba = malloc((size_t)w * h * 4);
    if (!img->rgba)
        return BORG_E_NOMEM;
    img->width = w;
    img->height = h;
    return BORG_OK;
}

static int decode_png(const uint8_t *data, size_t len, borg_img *out)
{
    png_image im;
    memset(&im, 0, sizeof im);
    im.version = PNG_IMAGE_VERSION;
    if (!png_image_begin_read_from_memory(&im, data, len))
        return BORG_E_FORMAT;
    int rc = check_dims(im.width, im.height);
    if (rc) {
        png_image_free(&im);
        return rc;
    }
    im.format = PNG_FORMAT_RGBA;
    if ((rc = img_alloc(out, im.width, im.height))) {
        png_image_free(&im);
        return rc;
    }
    if (!png_image_finish_read(&im, NULL, out->rgba, 0, NULL)) {
        png_image_free(&im);
        borg_img_free(out);
        return BORG_E_FORMAT;
    }
    return BORG_OK;
}

typedef struct {
    struct jpeg_error_mgr pub;
    jmp_buf jump;
} jpeg_err;

static void jpeg_fail(j_common_ptr cinfo)
{
    longjmp(((jpeg_err *)cinfo->err)->jump, 1);
}

static void jpeg_quiet(j_common_ptr cinfo, int level)
{
    (void)cinfo;
    (void)level;
}

static int decode_jpeg(const uint8_t *data, size_t len, borg_img *out)
{
    struct jpeg_decompress_struct ci;
    jpeg_err jerr;
    uint8_t *volatile pixels = NULL;
    uint8_t *volatile row = NULL;
    ci.err = jpeg_std_error(&jerr.pub);
    jerr.pub.error_exit = jpeg_fail;
    jerr.pub.emit_message = jpeg_quiet;
    if (setjmp(jerr.jump)) {
        jpeg_destroy_decompress(&ci);
        free(pixels);
        free(row);
        return BORG_E_FORMAT;
    }
    jpeg_create_decompress(&ci);
    jpeg_mem_src(&ci, data, (unsigned long)len);
    jpeg_read_header(&ci, TRUE);
    int rc = check_dims(ci.image_width, ci.image_height);
    if (rc) {
        jpeg_destroy_decompress(&ci);
        return rc;
    }
    int cmyk = ci.jpeg_color_space == JCS_CMYK || ci.jpeg_color_space == JCS_YCCK;
    ci.out_color_space = cmyk ? JCS_CMYK : JCS_EXT_RGBA;
    jpeg_start_decompress(&ci);
    uint32_t w = ci.output_width, h = ci.output_height;
    pixels = malloc((size_t)w * h * 4);
    if (!pixels) {
        jpeg_destroy_decompress(&ci);
        return BORG_E_NOMEM;
    }
    while (ci.output_scanline < h) {
        JSAMPROW rp = (JSAMPROW)(pixels + (size_t)ci.output_scanline * w * 4);
        jpeg_read_scanlines(&ci, &rp, 1);
    }
    jpeg_finish_decompress(&ci);
    jpeg_destroy_decompress(&ci);
    if (cmyk) { /* Adobe CMYK JPEGs store inverted ink values. */
        for (size_t i = 0; i < (size_t)w * h; i++) {
            uint8_t *p = pixels + i * 4;
            unsigned k = p[3];
            p[0] = (uint8_t)(p[0] * k / 255);
            p[1] = (uint8_t)(p[1] * k / 255);
            p[2] = (uint8_t)(p[2] * k / 255);
            p[3] = 255;
        }
    }
    out->rgba = pixels;
    out->width = w;
    out->height = h;
    return BORG_OK;
}

typedef struct {
    const uint8_t *data;
    size_t len, pos;
} mem_reader;

static int gif_read(GifFileType *gif, GifByteType *buf, int n)
{
    mem_reader *r = gif->UserData;
    size_t take = r->len - r->pos;
    if ((size_t)n < take)
        take = (size_t)n;
    memcpy(buf, r->data + r->pos, take);
    r->pos += take;
    return (int)take;
}

static int is_gif(const uint8_t *data, size_t len)
{
    return len >= 6 && (!memcmp(data, "GIF87a", 6) || !memcmp(data, "GIF89a", 6));
}

struct borg_gif {
    mem_reader input;
    GifFileType *file;
    GraphicsControlBlock control;
    int passes; /* 0 = no loop extension, -1 = forever, otherwise passes left */
    int status;
    borg_img canvas;
    GifPixelType *row;
    uint8_t *saved;
    uint8_t bytes[];
};

/* Stop at the next raster. DGifGetImageHeader, unlike DGifGetImageDesc,
 * doesn't append to giflib's SavedImages on every frame. */
static int gif_header(borg_gif *g)
{
    GifFileType *f = g->file;
    GifRecordType type;
    g->control = (GraphicsControlBlock){.TransparentColor = NO_TRANSPARENT_COLOR};
    while (DGifGetRecordType(f, &type) == GIF_OK) {
        if (type == TERMINATE_RECORD_TYPE)
            return 0;
        if (type == IMAGE_DESC_RECORD_TYPE) {
            if (DGifGetImageHeader(f) != GIF_OK)
                return BORG_E_FORMAT;
            const GifImageDesc *im = &f->Image;
            if (!im->Width || !im->Height || im->Left + im->Width > f->SWidth ||
                im->Top + im->Height > f->SHeight || (!im->ColorMap && !f->SColorMap))
                return BORG_E_FORMAT;
            return 1;
        }
        int code;
        GifByteType *block;
        if (type != EXTENSION_RECORD_TYPE || DGifGetExtension(f, &code, &block) != GIF_OK)
            return BORG_E_FORMAT;
        if (code == GRAPHICS_EXT_FUNC_CODE &&
            (!block || DGifExtensionToGCB(block[0], block + 1, &g->control) != GIF_OK))
            return BORG_E_FORMAT;
        int loop = !g->passes && code == APPLICATION_EXT_FUNC_CODE && block && block[0] == 11 &&
                   (!memcmp(block + 1, "NETSCAPE2.0", 11) || !memcmp(block + 1, "ANIMEXTS1.0", 11));
        while (block) {
            if (DGifGetExtensionNext(f, &block) != GIF_OK)
                return BORG_E_FORMAT;
            if (loop && block && block[0] == 3 && block[1] == 1) {
                int repeats = block[2] | block[3] << 8;
                g->passes = repeats ? repeats + 1 : -1;
                loop = 0;
            }
        }
    }
    return BORG_E_FORMAT;
}

int borg_gif_animated(const uint8_t *data, size_t len)
{
    if (!data || len > MAX_INPUT_BYTES || !is_gif(data, len))
        return 0;
    borg_gif g = {.input = {data, len, 0}};
    GifFileType *f = DGifOpen(&g.input, gif_read, NULL);
    g.file = f;
    if (!f)
        return 0;
    int frames = 0;
    /* At most 32 MiB for the canvas and another 32 MiB for restore-previous. */
    if (check_dims(f->SWidth, f->SHeight) || (uint64_t)f->SWidth * f->SHeight > 8 * 1024 * 1024)
        goto done;
    while (frames < 2 && gif_header(&g) > 0) {
        GifByteType *block;
        int bits;
        if (DGifGetCode(f, &bits, &block) != GIF_OK || !block)
            break;
        while (block)
            if (DGifGetCodeNext(f, &block) != GIF_OK)
                goto done;
        frames++;
    }
done:
    DGifCloseFile(f, NULL);
    return frames == 2;
}

static void gif_clear(borg_gif *g, int left, int top, int w, int h)
{
    GifFileType *f = g->file;
    uint8_t bg[4] = {0};
    if (g->control.TransparentColor == NO_TRANSPARENT_COLOR && f->SColorMap &&
        f->SBackGroundColor < f->SColorMap->ColorCount) {
        GifColorType c = f->SColorMap->Colors[f->SBackGroundColor];
        bg[0] = c.Red;
        bg[1] = c.Green;
        bg[2] = c.Blue;
        bg[3] = 255;
    }
    for (int y = top; y < top + h; y++) {
        uint8_t *p = g->canvas.rgba + ((size_t)y * f->SWidth + left) * 4;
        for (int x = 0; x < w; x++)
            memcpy(p + x * 4, bg, 4);
    }
}

static int gif_draw(borg_gif *g)
{
    static const int start[] = {0, 4, 2, 1}, step[] = {8, 8, 4, 2};
    GifFileType *f = g->file;
    const GifImageDesc *im = &f->Image;
    const ColorMapObject *map = im->ColorMap ? im->ColorMap : f->SColorMap;
    for (int pass = 0; pass < (im->Interlace ? 4 : 1); pass++) {
        int dy = im->Interlace ? step[pass] : 1;
        for (int y = start[pass]; y < im->Height; y += dy) {
            if (DGifGetLine(f, g->row, im->Width) != GIF_OK)
                return BORG_E_FORMAT;
            uint8_t *p = g->canvas.rgba + ((size_t)(im->Top + y) * f->SWidth + im->Left) * 4;
            for (int x = 0; x < im->Width; x++, p += 4) {
                int index = g->row[x];
                if (index == g->control.TransparentColor)
                    continue;
                if (index >= map->ColorCount)
                    return BORG_E_FORMAT;
                GifColorType c = map->Colors[index];
                p[0] = c.Red;
                p[1] = c.Green;
                p[2] = c.Blue;
                p[3] = 255;
            }
        }
    }
    return g->control.DelayTime ? g->control.DelayTime * 10 : 100;
}

static int gif_frame(borg_gif *g, int animate)
{
    if (g->file) {
        const GifImageDesc *im = &g->file->Image;
        if (g->control.DisposalMode == DISPOSE_BACKGROUND)
            gif_clear(g, im->Left, im->Top, im->Width, im->Height);
        if (g->control.DisposalMode == DISPOSE_PREVIOUS) {
            uint8_t *tmp = g->canvas.rgba;
            g->canvas.rgba = g->saved;
            g->saved = tmp;
        }
        int rc = gif_header(g);
        if (rc < 0)
            return rc;
        if (!rc) {
            if (g->passes == 0 || g->passes == 1)
                return 0;
            if (g->passes > 1)
                g->passes--;
            DGifCloseFile(g->file, NULL);
            g->file = NULL;
        }
    }
    if (!g->file) {
        g->input.pos = 0;
        g->file = DGifOpen(&g->input, gif_read, NULL);
        if (!g->file)
            return BORG_E_FORMAT;
        int w = g->file->SWidth, h = g->file->SHeight;
        int rc = check_dims(w, h);
        if (rc)
            return rc;
        if (gif_header(g) <= 0)
            return BORG_E_FORMAT;
        if (!g->canvas.rgba) {
            if ((rc = img_alloc(&g->canvas, w, h)))
                return rc;
            g->row = malloc(w);
            if (!g->row)
                return BORG_E_NOMEM;
        }
        if (g->control.TransparentColor != NO_TRANSPARENT_COLOR ||
            g->file->Image.Width != w || g->file->Image.Height != h ||
            (animate && g->control.DisposalMode == DISPOSE_PREVIOUS))
            gif_clear(g, 0, 0, w, h);
    }
    if (animate && g->control.DisposalMode == DISPOSE_PREVIOUS) {
        size_t bytes = (size_t)g->canvas.width * g->canvas.height * 4;
        if (!g->saved)
            g->saved = malloc(bytes);
        if (!g->saved)
            return BORG_E_NOMEM;
        memcpy(g->saved, g->canvas.rgba, bytes);
    }
    return gif_draw(g);
}

borg_gif *borg_gif_open(const uint8_t *data, size_t len)
{
    if (!borg_gif_animated(data, len))
        return NULL;
    borg_gif *g = malloc(sizeof *g + len);
    if (!g)
        return NULL;
    *g = (borg_gif){.input = {g->bytes, len, 0}, .status = 1};
    memcpy(g->bytes, data, len);
    return g;
}

int borg_gif_next(borg_gif *g, borg_img *out)
{
    if (!g || !out)
        return BORG_E_INVAL;
    if (g->status > 0)
        g->status = gif_frame(g, 1);
    *out = g->status > 0 ? g->canvas : (borg_img){0};
    return g->status;
}

static void gif_close(borg_gif *g)
{
    if (g->file)
        DGifCloseFile(g->file, NULL);
    free(g->row);
    free(g->saved);
}

void borg_gif_free(borg_gif *g)
{
    if (!g)
        return;
    gif_close(g);
    borg_img_free(&g->canvas);
    free(g);
}

static int decode_gif(const uint8_t *data, size_t len, borg_img *out)
{
    borg_gif g = {.input = {data, len, 0}};
    int rc = gif_frame(&g, 0);
    gif_close(&g);
    if (rc < 0) {
        borg_img_free(&g.canvas);
        return rc;
    }
    *out = g.canvas;
    return BORG_OK;
}

static int decode_webp(const uint8_t *data, size_t len, borg_img *out)
{
    int w = 0, h = 0;
    if (!WebPGetInfo(data, len, &w, &h))
        return BORG_E_FORMAT;
    int rc = check_dims((uint64_t)w, (uint64_t)h);
    if (rc || (rc = img_alloc(out, (uint32_t)w, (uint32_t)h)))
        return rc;
    size_t size = (size_t)w * (size_t)h * 4;
    if (!WebPDecodeRGBAInto(data, len, out->rgba, size, w * 4)) {
        borg_img_free(out);
        return BORG_E_FORMAT;
    }
    return BORG_OK;
}

int borg_img_decode(const uint8_t *data, size_t len, borg_img *out)
{
    if (!data || !out)
        return BORG_E_INVAL;
    memset(out, 0, sizeof *out);
    if (len > MAX_INPUT_BYTES)
        return BORG_E_TOOLARGE;
    if (len >= 8 && !memcmp(data, "\x89PNG\r\n\x1a\n", 8))
        return decode_png(data, len, out);
    if (len >= 3 && data[0] == 0xFF && data[1] == 0xD8 && data[2] == 0xFF)
        return decode_jpeg(data, len, out);
    if (is_gif(data, len))
        return decode_gif(data, len, out);
    if (len >= 12 && !memcmp(data, "RIFF", 4) && !memcmp(data + 8, "WEBP", 4))
        return decode_webp(data, len, out);
    return BORG_E_FORMAT;
}

int borg_img_decode_file(const char *path, borg_img *out)
{
    if (!path || !out)
        return BORG_E_INVAL;
    memset(out, 0, sizeof *out);
    FILE *f = fopen(path, "rb");
    if (!f)
        return BORG_E_IO;
    uint8_t *buf = NULL;
    size_t len = 0, cap = 0;
    int rc = BORG_OK;
    for (;;) {
        if (len == cap) {
            if (cap >= MAX_INPUT_BYTES) {
                rc = BORG_E_TOOLARGE;
                break;
            }
            cap = cap ? cap * 2 : 65536;
            uint8_t *nb = realloc(buf, cap + 1);
            if (!nb) {
                rc = BORG_E_NOMEM;
                break;
            }
            buf = nb;
        }
        size_t n = fread(buf + len, 1, cap - len, f);
        len += n;
        if (n == 0) {
            if (ferror(f))
                rc = BORG_E_IO;
            break;
        }
    }
    fclose(f);
    if (rc == BORG_OK)
        rc = len > MAX_INPUT_BYTES ? BORG_E_TOOLARGE : borg_img_decode(buf, len, out);
    free(buf);
    return rc;
}

/* ---------- resampling ---------- */

typedef struct {
    int start, count;
    float *w;
} contrib;

static double sinc(double x)
{
    if (fabs(x) < 1e-8)
        return 1.0;
    x *= 3.14159265358979323846;
    return sin(x) / x;
}

static double lanczos3(double x) { return fabs(x) < 3.0 ? sinc(x) * sinc(x / 3.0) : 0.0; }

/* Weights mapping `in` source samples to `outn` destination samples. */
static contrib *make_contribs(uint32_t in, uint32_t outn, borg_img_filter filter, float **pool)
{
    double scale = (double)in / outn;
    double fscale = scale > 1.0 ? scale : 1.0;
    double support = filter == BORG_IMG_FILTER_LANCZOS3 ? 3.0 * fscale : 0.5 * fscale + 0.5;
    size_t per = (size_t)ceil(support * 2) + 2;
    contrib *c = calloc(outn, sizeof *c);
    float *w = malloc(sizeof(float) * per * outn);
    if (!c || !w) {
        free(c);
        free(w);
        return NULL;
    }
    for (uint32_t i = 0; i < outn; i++) {
        double center = (i + 0.5) * scale;
        int lo = (int)floor(center - support), hi = (int)ceil(center + support);
        if (lo < 0)
            lo = 0;
        if (hi > (int)in)
            hi = (int)in;
        if (hi - lo > (int)per)
            hi = lo + (int)per;
        float *wi = w + per * i;
        double sum = 0;
        for (int j = lo; j < hi; j++) {
            double v;
            if (filter == BORG_IMG_FILTER_LANCZOS3) {
                v = lanczos3((j + 0.5 - center) / fscale);
            } else { /* exact overlap of [j, j+1) with the destination footprint */
                double a = center - fscale / 2, b = center + fscale / 2;
                v = fmin(b, j + 1.0) - fmax(a, (double)j);
                if (v < 0)
                    v = 0;
            }
            wi[j - lo] = (float)v;
            sum += v;
        }
        if (sum == 0) { /* degenerate: nearest sample */
            int n = (int)center;
            lo = n < (int)in ? n : (int)in - 1;
            hi = lo + 1;
            wi[0] = 1;
            sum = 1;
        }
        for (int j = 0; j < hi - lo; j++)
            wi[j] = (float)(wi[j] / sum);
        c[i].start = lo;
        c[i].count = hi - lo;
        c[i].w = wi;
    }
    *pool = w;
    return c;
}

int borg_img_resize(const borg_img *src, uint32_t width, uint32_t height, borg_img_filter filter,
                    borg_img *out)
{
    if (!src || !src->rgba || !out || !width || !height ||
        (filter != BORG_IMG_FILTER_BOX && filter != BORG_IMG_FILTER_LANCZOS3))
        return BORG_E_INVAL;
    memset(out, 0, sizeof *out);
    int rc = check_dims(width, height);
    if (rc)
        return rc;
    uint32_t sw = src->width, sh = src->height;
    if (sw == width && sh == height) {
        if (img_alloc(out, width, height))
            return BORG_E_NOMEM;
        memcpy(out->rgba, src->rgba, (size_t)width * height * 4);
        return BORG_OK;
    }
    float *wpool = NULL, *hpool = NULL, *tmp = NULL;
    contrib *cx = make_contribs(sw, width, filter, &wpool);
    contrib *cy = make_contribs(sh, height, filter, &hpool);
    tmp = malloc(sizeof(float) * 4 * (size_t)width * sh);
    rc = BORG_E_NOMEM;
    if (!cx || !cy || !tmp || img_alloc(out, width, height))
        goto done;
    /* Horizontal pass into premultiplied float rows. */
    for (uint32_t y = 0; y < sh; y++) {
        const uint8_t *row = src->rgba + (size_t)y * sw * 4;
        float *t = tmp + (size_t)y * width * 4;
        for (uint32_t x = 0; x < width; x++) {
            float r = 0, g = 0, b = 0, a = 0;
            for (int k = 0; k < cx[x].count; k++) {
                const uint8_t *p = row + (size_t)(cx[x].start + k) * 4;
                float wa = cx[x].w[k] * p[3];
                r += wa * p[0];
                g += wa * p[1];
                b += wa * p[2];
                a += wa;
            }
            t[x * 4] = r;
            t[x * 4 + 1] = g;
            t[x * 4 + 2] = b;
            t[x * 4 + 3] = a;
        }
    }
    for (uint32_t y = 0; y < height; y++) {
        uint8_t *o = out->rgba + (size_t)y * width * 4;
        for (uint32_t x = 0; x < width; x++) {
            float r = 0, g = 0, b = 0, a = 0;
            for (int k = 0; k < cy[y].count; k++) {
                const float *t = tmp + ((size_t)(cy[y].start + k) * width + x) * 4;
                float wk = cy[y].w[k];
                r += wk * t[0];
                g += wk * t[1];
                b += wk * t[2];
                a += wk * t[3];
            }
            uint8_t *p = o + (size_t)x * 4;
            if (a <= 0.5f) {
                p[0] = p[1] = p[2] = p[3] = 0;
                continue;
            }
            float v[3] = {r / a, g / a, b / a};
            for (int c = 0; c < 3; c++)
                p[c] = (uint8_t)(v[c] <= 0 ? 0 : v[c] >= 255 ? 255 : v[c] + 0.5f);
            p[3] = (uint8_t)(a >= 255 ? 255 : a + 0.5f);
        }
    }
    rc = BORG_OK;
done:
    if (rc)
        borg_img_free(out);
    free(cx);
    free(cy);
    free(wpool);
    free(hpool);
    free(tmp);
    return rc;
}

int borg_img_fit(const borg_img *src, uint32_t max_cols, uint32_t max_rows, uint32_t cell_px_w,
                 uint32_t cell_px_h, borg_img_filter filter, borg_img *out, uint32_t *out_cols,
                 uint32_t *out_rows)
{
    if (!src || !src->rgba || !out || !out_cols || !out_rows || !cell_px_w || !cell_px_h)
        return BORG_E_INVAL;
    int rc = borg_img_fit_cells(src->width, src->height, max_cols, max_rows, cell_px_w,
                                cell_px_h, out_cols, out_rows);
    if (rc)
        return rc;
    double scale = fmin(fmin((double)max_cols * cell_px_w / src->width, 1.0),
                        (double)*out_rows * cell_px_h / src->height);
    uint32_t w = (uint32_t)lround(src->width * scale), h = (uint32_t)lround(src->height * scale);
    return borg_img_resize(src, w ? w : 1, h ? h : 1, filter, out);
}

/* ---------- encoders ---------- */

static void png_write_mem(png_structp png, png_bytep data, png_size_t len)
{
    sb_put((sbuf *)png_get_io_ptr(png), data, len);
}

static void png_flush_mem(png_structp png)
{
    (void)png;
}

int borg_img_encode_png(const borg_img *img, borg_buf *out)
{
    if (!img || !img->rgba || !out)
        return BORG_E_INVAL;
    memset(out, 0, sizeof *out);
    volatile int opaque = 1;
    size_t px = (size_t)img->width * img->height;
    for (size_t i = 0; i < px; i++) {
        if (img->rgba[i * 4 + 3] != 255) {
            opaque = 0;
            break;
        }
    }
    png_structp png = png_create_write_struct(PNG_LIBPNG_VER_STRING, NULL, NULL, NULL);
    if (!png)
        return BORG_E_NOMEM;
    png_infop info = png_create_info_struct(png);
    if (!info) {
        png_destroy_write_struct(&png, NULL);
        return BORG_E_NOMEM;
    }
    size_t stride = (size_t)img->width * (opaque ? 3 : 4);
    uint8_t *row = malloc(stride);
    if (!row) {
        png_destroy_write_struct(&png, &info);
        return BORG_E_NOMEM;
    }
    sbuf s = {0};
    if (setjmp(png_jmpbuf(png))) {
        free(row);
        png_destroy_write_struct(&png, &info);
        free(s.d);
        return BORG_E_FORMAT;
    }
    png_set_write_fn(png, &s, png_write_mem, png_flush_mem);
    png_set_IHDR(png, info, img->width, img->height, 8,
                 opaque ? PNG_COLOR_TYPE_RGB : PNG_COLOR_TYPE_RGBA, PNG_INTERLACE_NONE,
                 PNG_COMPRESSION_TYPE_DEFAULT, PNG_FILTER_TYPE_DEFAULT);
    png_set_compression_level(png, 3);
    png_write_info(png, info);
    for (uint32_t y = 0; y < img->height; y++) {
        const uint8_t *src = img->rgba + (size_t)y * img->width * 4;
        if (opaque) {
            for (uint32_t x = 0; x < img->width; x++) {
                row[x * 3] = src[x * 4];
                row[x * 3 + 1] = src[x * 4 + 1];
                row[x * 3 + 2] = src[x * 4 + 2];
            }
        } else {
            memcpy(row, src, stride);
        }
        png_write_row(png, row);
    }
    png_write_end(png, NULL);
    free(row);
    png_destroy_write_struct(&png, &info);
    return sb_finish(&s, out);
}

int borg_img_encode_jpeg(const borg_img *img, int quality, borg_buf *out)
{
    if (!img || !img->rgba || !out || quality < 1 || quality > 100)
        return BORG_E_INVAL;
    memset(out, 0, sizeof *out);
    size_t px = (size_t)img->width * img->height;
    for (size_t i = 0; i < px; i++)
        if (img->rgba[i * 4 + 3] != 255)
            return BORG_E_FORMAT;
    uint8_t *row = malloc((size_t)img->width * 3);
    if (!row)
        return BORG_E_NOMEM;
    struct jpeg_compress_struct ci;
    jpeg_err jerr;
    unsigned char *buf = NULL;
    unsigned long len = 0;
    ci.err = jpeg_std_error(&jerr.pub);
    jerr.pub.error_exit = jpeg_fail;
    jerr.pub.emit_message = jpeg_quiet;
    if (setjmp(jerr.jump)) {
        jpeg_destroy_compress(&ci);
        free(row);
        free(buf);
        return BORG_E_FORMAT;
    }
    jpeg_create_compress(&ci);
    jpeg_mem_dest(&ci, &buf, &len);
    ci.image_width = img->width;
    ci.image_height = img->height;
    ci.input_components = 3;
    ci.in_color_space = JCS_RGB;
    jpeg_set_defaults(&ci);
    jpeg_set_quality(&ci, quality, TRUE);
    jpeg_start_compress(&ci, TRUE);
    while (ci.next_scanline < ci.image_height) {
        const uint8_t *src = img->rgba + (size_t)ci.next_scanline * img->width * 4;
        for (uint32_t x = 0; x < img->width; x++) {
            row[x * 3] = src[x * 4];
            row[x * 3 + 1] = src[x * 4 + 1];
            row[x * 3 + 2] = src[x * 4 + 2];
        }
        JSAMPROW rp = row;
        jpeg_write_scanlines(&ci, &rp, 1);
    }
    jpeg_finish_compress(&ci);
    jpeg_destroy_compress(&ci);
    free(row);
    out->data = buf;
    out->len = len;
    return BORG_OK;
}

static void emit_chunked_kitty(sbuf *s, const char *b64, size_t n, const char *first_keys)
{
    size_t off = 0;
    int first = 1;
    do {
        size_t take = n - off < KITTY_CHUNK ? n - off : KITTY_CHUNK;
        int more = off + take < n;
        sb_str(s, "\x1b_G");
        if (first) {
            sb_str(s, first_keys);
            sb_ch(s, ',');
        }
        sb_str(s, more ? "m=1;" : "m=0;");
        sb_put(s, b64 + off, take);
        sb_str(s, "\x1b\\");
        off += take;
        first = 0;
    } while (off < n);
}

int borg_img_encode_kitty(const borg_img *img, uint32_t cols, uint32_t rows, uint32_t image_id,
                          int png, borg_buf *out)
{
    if (!img || !img->rgba || !out)
        return BORG_E_INVAL;
    memset(out, 0, sizeof *out);
    borg_buf payload = {0};
    const uint8_t *raw = img->rgba;
    size_t raw_len = (size_t)img->width * img->height * 4;
    if (png) {
        int rc = borg_img_encode_png(img, &payload);
        if (rc)
            return rc;
        raw = payload.data;
        raw_len = payload.len;
    }
    char *b64 = malloc(b64_len(raw_len) + 1);
    if (!b64) {
        borg_buf_free(&payload);
        return BORG_E_NOMEM;
    }
    b64_encode(raw, raw_len, b64);
    char keys[160];
    int k = png ? snprintf(keys, sizeof keys, "a=T,f=100,C=1,q=2")
                : snprintf(keys, sizeof keys, "a=T,f=32,s=%u,v=%u,C=1,q=2", img->width, img->height);
    if (image_id)
        k += snprintf(keys + k, sizeof keys - (size_t)k, ",i=%u", image_id);
    if (cols && rows)
        snprintf(keys + k, sizeof keys - (size_t)k, ",c=%u,r=%u", cols, rows);
    sbuf s = {0};
    emit_chunked_kitty(&s, b64, b64_len(raw_len), keys);
    free(b64);
    borg_buf_free(&payload);
    return sb_finish(&s, out);
}

int borg_img_encode_iterm2(const borg_img *img, uint32_t cols, uint32_t rows, borg_buf *out)
{
    if (!img || !img->rgba || !out)
        return BORG_E_INVAL;
    memset(out, 0, sizeof *out);
    borg_buf png = {0};
    int rc = borg_img_encode_png(img, &png);
    if (rc)
        return rc;
    sbuf s = {0};
    sb_str(&s, "\x1b]1337;File=inline=1;size=");
    sb_uint(&s, (unsigned long)png.len);
    if (cols && rows) {
        sb_str(&s, ";width=");
        sb_uint(&s, cols);
        sb_str(&s, ";height=");
        sb_uint(&s, rows);
        sb_str(&s, ";preserveAspectRatio=1");
    }
    sb_ch(&s, ':');
    if (sb_reserve(&s, b64_len(png.len))) {
        b64_encode(png.data, png.len, (char *)s.d + s.len);
        s.len += b64_len(png.len);
    }
    sb_ch(&s, '\a');
    borg_buf_free(&png);
    return sb_finish(&s, out);
}

static void composite(const uint8_t *p, uint32_t bg, uint8_t rgb[3])
{
    unsigned a = p[3];
    unsigned bgc[3] = {(bg >> 16) & 255, (bg >> 8) & 255, bg & 255};
    for (int c = 0; c < 3; c++)
        rgb[c] = (uint8_t)((p[c] * a + bgc[c] * (255 - a) + 127) / 255);
}

/* Median cut over a 15-bit histogram. */
typedef struct {
    uint32_t key;
    uint32_t count;
    uint64_t sum[3];
} hcolor;

typedef struct {
    int lo, hi; /* range into the hcolor array */
} cbox;

static int cmp_r(const void *a, const void *b)
{
    return (int)(((const hcolor *)a)->key >> 10) - (int)(((const hcolor *)b)->key >> 10);
}
static int cmp_g(const void *a, const void *b)
{
    return (int)((((const hcolor *)a)->key >> 5) & 31) - (int)((((const hcolor *)b)->key >> 5) & 31);
}
static int cmp_b(const void *a, const void *b)
{
    return (int)(((const hcolor *)a)->key & 31) - (int)(((const hcolor *)b)->key & 31);
}

static int box_channel_range(const hcolor *h, cbox b, int *channel)
{
    int mn[3] = {31, 31, 31}, mx[3] = {0, 0, 0};
    for (int i = b.lo; i < b.hi; i++) {
        int v[3] = {(int)(h[i].key >> 10), (int)((h[i].key >> 5) & 31), (int)(h[i].key & 31)};
        for (int c = 0; c < 3; c++) {
            if (v[c] < mn[c])
                mn[c] = v[c];
            if (v[c] > mx[c])
                mx[c] = v[c];
        }
    }
    int best = 0;
    for (int c = 1; c < 3; c++)
        if (mx[c] - mn[c] > mx[best] - mn[best])
            best = c;
    *channel = best;
    return mx[best] - mn[best];
}

static void sixel_run(sbuf *s, int ch, int run)
{
    if (run <= 0)
        return;
    if (run > 3) {
        sb_ch(s, '!');
        sb_uint(s, (unsigned long)run);
        sb_ch(s, (char)ch);
    } else {
        for (int i = 0; i < run; i++)
            sb_ch(s, (char)ch);
    }
}

int borg_img_encode_sixel(const borg_img *img, uint32_t max_colors, uint32_t bg_rgb, borg_buf *out)
{
    if (!img || !img->rgba || !out || max_colors < 2 || max_colors > 256)
        return BORG_E_INVAL;
    memset(out, 0, sizeof *out);
    uint32_t w = img->width, h = img->height;
    size_t npx = (size_t)w * h;
    int rc = BORG_E_NOMEM;
    uint8_t *rgb = malloc(npx * 3);
    uint8_t *idx = malloc(npx);
    hcolor *hist = calloc(32768, sizeof *hist);
    int16_t *map = malloc(sizeof(int16_t) * 32768);
    cbox boxes[256];
    uint8_t pal[256][3];
    sbuf s = {0};
    if (!rgb || !idx || !hist || !map)
        goto done;
    for (size_t i = 0; i < npx; i++) {
        uint8_t *c = rgb + i * 3;
        composite(img->rgba + i * 4, bg_rgb, c);
        uint32_t key = (uint32_t)(c[0] >> 3) << 10 | (uint32_t)(c[1] >> 3) << 5 | (c[2] >> 3);
        hist[key].key = key;
        hist[key].count++;
        for (int k = 0; k < 3; k++)
            hist[key].sum[k] += c[k];
    }
    int n = 0;
    for (int i = 0; i < 32768; i++)
        if (hist[i].count)
            hist[n++] = hist[i];
    int nboxes = 1;
    boxes[0] = (cbox){0, n};
    while ((uint32_t)nboxes < max_colors) {
        int pick = -1, pick_ch = 0;
        uint64_t best = 0;
        for (int b = 0; b < nboxes; b++) {
            if (boxes[b].hi - boxes[b].lo < 2)
                continue;
            int ch;
            uint64_t range = (uint64_t)box_channel_range(hist, boxes[b], &ch);
            uint64_t pop = 0;
            for (int i = boxes[b].lo; i < boxes[b].hi; i++)
                pop += hist[i].count;
            uint64_t score = range * pop;
            if (range > 0 && score > best) {
                best = score;
                pick = b;
                pick_ch = ch;
            }
        }
        if (pick < 0)
            break;
        cbox b = boxes[pick];
        qsort(hist + b.lo, (size_t)(b.hi - b.lo), sizeof *hist,
              pick_ch == 0 ? cmp_r : pick_ch == 1 ? cmp_g : cmp_b);
        uint64_t total = 0, acc = 0;
        for (int i = b.lo; i < b.hi; i++)
            total += hist[i].count;
        int split = b.lo + 1;
        for (int i = b.lo; i < b.hi - 1; i++) {
            acc += hist[i].count;
            split = i + 1;
            if (acc * 2 >= total)
                break;
        }
        boxes[pick].hi = split;
        boxes[nboxes++] = (cbox){split, b.hi};
    }
    for (int b = 0; b < nboxes; b++) {
        uint64_t sum[3] = {0, 0, 0}, cnt = 0;
        for (int i = boxes[b].lo; i < boxes[b].hi; i++) {
            for (int k = 0; k < 3; k++)
                sum[k] += hist[i].sum[k];
            cnt += hist[i].count;
            map[hist[i].key] = (int16_t)b;
        }
        for (int k = 0; k < 3; k++)
            pal[b][k] = (uint8_t)(cnt ? (sum[k] + cnt / 2) / cnt : 0);
    }
    for (size_t i = 0; i < npx; i++) {
        const uint8_t *c = rgb + i * 3;
        idx[i] = (uint8_t)map[(c[0] >> 3) << 10 | (c[1] >> 3) << 5 | (c[2] >> 3)];
    }
    sb_str(&s, "\x1bP0;1;0q\"1;1;");
    sb_uint(&s, w);
    sb_ch(&s, ';');
    sb_uint(&s, h);
    for (int b = 0; b < nboxes; b++) {
        sb_ch(&s, '#');
        sb_uint(&s, (unsigned long)b);
        sb_str(&s, ";2;");
        for (int k = 0; k < 3; k++) {
            if (k)
                sb_ch(&s, ';');
            sb_uint(&s, (unsigned long)((pal[b][k] * 100 + 127) / 255));
        }
    }
    for (uint32_t y0 = 0; y0 < h; y0 += 6) {
        uint8_t used[256] = {0};
        uint32_t y1 = y0 + 6 < h ? y0 + 6 : h;
        for (uint32_t y = y0; y < y1; y++)
            for (uint32_t x = 0; x < w; x++)
                used[idx[(size_t)y * w + x]] = 1;
        int first = 1;
        for (int c = 0; c < nboxes; c++) {
            if (!used[c])
                continue;
            if (!first)
                sb_ch(&s, '$');
            first = 0;
            sb_ch(&s, '#');
            sb_uint(&s, (unsigned long)c);
            int run_ch = -1, run = 0, pending_blank = 0;
            for (uint32_t x = 0; x < w; x++) {
                int bits = 0;
                for (uint32_t y = y0; y < y1; y++)
                    if (idx[(size_t)y * w + x] == c)
                        bits |= 1 << (y - y0);
                int ch = '?' + bits;
                if (ch == run_ch) {
                    run++;
                    continue;
                }
                if (run_ch == '?')
                    pending_blank += run; /* defer: trailing blanks are dropped */
                else {
                    if (run_ch >= 0) {
                        sixel_run(&s, '?', pending_blank);
                        pending_blank = 0;
                    }
                    sixel_run(&s, run_ch, run);
                }
                run_ch = ch;
                run = 1;
            }
            if (run_ch != '?') {
                sixel_run(&s, '?', pending_blank);
                sixel_run(&s, run_ch, run);
            }
        }
        sb_ch(&s, '-');
    }
    sb_str(&s, "\x1b\\");
    rc = BORG_OK;
done:
    free(rgb);
    free(idx);
    free(hist);
    free(map);
    if (rc) {
        free(s.d);
        return rc;
    }
    return sb_finish(&s, out);
}

static void sgr_rgb(sbuf *s, int bg, const uint8_t c[3])
{
    sb_str(s, bg ? "\x1b[48;2;" : "\x1b[38;2;");
    sb_uint(s, c[0]);
    sb_ch(s, ';');
    sb_uint(s, c[1]);
    sb_ch(s, ';');
    sb_uint(s, c[2]);
    sb_ch(s, 'm');
}

int borg_img_encode_halfblock(const borg_img *img, uint32_t bg_rgb, borg_buf *out)
{
    if (!img || !img->rgba || !out)
        return BORG_E_INVAL;
    memset(out, 0, sizeof *out);
    uint32_t w = img->width, h = img->height;
    sbuf s = {0};
    const uint8_t bgp[4] = {(uint8_t)(bg_rgb >> 16), (uint8_t)(bg_rgb >> 8), (uint8_t)bg_rgb, 255};
    for (uint32_t y = 0; y < h; y += 2) {
        int have = 0;
        uint8_t fg_prev[3] = {0}, bg_prev[3] = {0};
        for (uint32_t x = 0; x < w; x++) {
            uint8_t top[3], bot[3];
            composite(img->rgba + ((size_t)y * w + x) * 4, bg_rgb, top);
            composite(y + 1 < h ? img->rgba + ((size_t)(y + 1) * w + x) * 4 : bgp, bg_rgb, bot);
            if (!have || memcmp(top, fg_prev, 3)) {
                sgr_rgb(&s, 0, top);
                memcpy(fg_prev, top, 3);
            }
            if (!have || memcmp(bot, bg_prev, 3)) {
                sgr_rgb(&s, 1, bot);
                memcpy(bg_prev, bot, 3);
            }
            have = 1;
            sb_str(&s, "\xe2\x96\x80");
        }
        sb_str(&s, "\x1b[0m\n");
    }
    return sb_finish(&s, out);
}

int borg_img_render(const uint8_t *data, size_t len, borg_img_protocol protocol, uint32_t max_cols,
                    uint32_t max_rows, uint32_t cell_px_w, uint32_t cell_px_h, uint32_t bg_rgb,
                    borg_buf *out, uint32_t *out_cols, uint32_t *out_rows)
{
    if (!out || !out_cols || !out_rows)
        return BORG_E_INVAL;
    memset(out, 0, sizeof *out);
    borg_img src = {0}, fitted = {0};
    int rc = borg_img_decode(data, len, &src);
    if (rc)
        return rc;
    uint32_t cols = 0, rows = 0;
    if (protocol == BORG_IMG_HALFBLOCK) {
        rc = borg_img_fit_cells(src.width, src.height, max_cols, max_rows, cell_px_w ? cell_px_w : 1,
                                cell_px_h ? cell_px_h : 2, &cols, &rows);
        if (!rc)
            rc = borg_img_resize(&src, cols, rows * 2, BORG_IMG_FILTER_LANCZOS3, &fitted);
    } else {
        rc = borg_img_fit(&src, max_cols, max_rows, cell_px_w, cell_px_h, BORG_IMG_FILTER_LANCZOS3,
                          &fitted, &cols, &rows);
    }
    borg_img_free(&src);
    if (rc)
        return rc;
    switch (protocol) {
    case BORG_IMG_KITTY:
        rc = borg_img_encode_kitty(&fitted, cols, rows, 0, 1, out);
        break;
    case BORG_IMG_ITERM2:
        rc = borg_img_encode_iterm2(&fitted, cols, rows, out);
        break;
    case BORG_IMG_SIXEL:
        rc = borg_img_encode_sixel(&fitted, 256, bg_rgb, out);
        break;
    case BORG_IMG_HALFBLOCK:
        rc = borg_img_encode_halfblock(&fitted, bg_rgb, out);
        break;
    default:
        rc = BORG_E_INVAL;
    }
    borg_img_free(&fitted);
    if (!rc) {
        *out_cols = cols;
        *out_rows = rows;
    }
    return rc;
}
