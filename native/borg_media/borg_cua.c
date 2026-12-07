/* borg_cua.c - shared buffers/errors, SHA-256/HMAC, canonical JSON,
 * HumanConfirmationToken binding, consequential-action rule and desktop
 * helper capability probe. Mirrors borg-agent-runtime computer_use.rs. */
#if !defined(_WIN32) && !defined(_GNU_SOURCE)
#define _GNU_SOURCE
#endif
#include "borg_media.h"

#include <ctype.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#ifdef _WIN32
#include <windows.h>
#define PATH_SEP '\\'
#else
#include <sys/stat.h>
#include <unistd.h>
#define PATH_SEP '/'
#endif

#define MAX_ARGS_BYTES ((size_t)1024 * 1024)
#define MAX_DEPTH 64

/* ---------- common ---------- */

int borg_media_abi_version(void) { return BORG_MEDIA_ABI_VERSION; }

const char *borg_media_strerror(int status)
{
    switch (status) {
    case BORG_OK: return "ok";
    case BORG_E_INVAL: return "invalid argument";
    case BORG_E_NOMEM: return "out of memory";
    case BORG_E_FORMAT: return "malformed or unsupported data";
    case BORG_E_IO: return "I/O error";
    case BORG_E_UNSUPPORTED: return "unsupported on this platform";
    case BORG_E_UNAVAILABLE: return "required tool, runtime, model or device unavailable";
    case BORG_E_TIMEOUT: return "timed out";
    case BORG_E_PROTOCOL: return "unexpected response";
    case BORG_E_TOOLARGE: return "input exceeds the safety limit";
    case BORG_E_MISMATCH: return "confirmation does not match this action";
    }
    return "unknown error";
}

void borg_buf_free(borg_buf *buf)
{
    if (!buf)
        return;
    free(buf->data);
    buf->data = NULL;
    buf->len = 0;
}

static int is_file(const char *path)
{
#ifdef _WIN32
    DWORD a = GetFileAttributesA(path);
    return a != INVALID_FILE_ATTRIBUTES && !(a & FILE_ATTRIBUTE_DIRECTORY);
#else
    struct stat st;
    return stat(path, &st) == 0 && S_ISREG(st.st_mode);
#endif
}

static int is_exec(const char *path)
{
#ifdef _WIN32
    return is_file(path);
#else
    return is_file(path) && access(path, X_OK) == 0;
#endif
}

#if !defined(_WIN32)
__attribute__((visibility("hidden")))
#endif
int borg_media_on_path_(const char *program, char *found, size_t cap)
{
    const char *path = getenv("PATH");
    if (!path || !program)
        return 0;
#ifdef _WIN32
    const char sep = ';';
    const char *exts[] = {".exe", ""};
#else
    const char sep = ':';
    const char *exts[] = {""};
#endif
    while (*path) {
        const char *end = strchr(path, sep);
        size_t len = end ? (size_t)(end - path) : strlen(path);
        for (size_t e = 0; len && e < sizeof exts / sizeof *exts; e++) {
            char cand[BORG_MEDIA_PATH_MAX];
            int n = snprintf(cand, sizeof cand, "%.*s%c%s%s", (int)len, path, PATH_SEP, program,
                             exts[e]);
            if (n > 0 && (size_t)n < sizeof cand && is_exec(cand)) {
                if (found)
                    snprintf(found, cap, "%s", cand);
                return 1;
            }
        }
        path = end ? end + 1 : path + len;
    }
    return 0;
}
#define on_path borg_media_on_path_

/* ---------- SHA-256 / HMAC ---------- */

typedef struct {
    uint32_t h[8];
    uint64_t bytes;
    uint8_t block[64];
    size_t fill;
} sha256_ctx;

static const uint32_t K[64] = {
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
    0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
    0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
    0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
    0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
    0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
    0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
    0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
    0xc67178f2};

static uint32_t ror(uint32_t x, int n) { return x >> n | x << (32 - n); }

static void sha_block(sha256_ctx *c, const uint8_t *p)
{
    uint32_t w[64], a[8];
    for (int i = 0; i < 16; i++)
        w[i] = (uint32_t)p[i * 4] << 24 | (uint32_t)p[i * 4 + 1] << 16 |
               (uint32_t)p[i * 4 + 2] << 8 | p[i * 4 + 3];
    for (int i = 16; i < 64; i++) {
        uint32_t s0 = ror(w[i - 15], 7) ^ ror(w[i - 15], 18) ^ (w[i - 15] >> 3);
        uint32_t s1 = ror(w[i - 2], 17) ^ ror(w[i - 2], 19) ^ (w[i - 2] >> 10);
        w[i] = w[i - 16] + s0 + w[i - 7] + s1;
    }
    memcpy(a, c->h, sizeof a);
    for (int i = 0; i < 64; i++) {
        uint32_t t1 = a[7] + (ror(a[4], 6) ^ ror(a[4], 11) ^ ror(a[4], 25)) +
                      ((a[4] & a[5]) ^ (~a[4] & a[6])) + K[i] + w[i];
        uint32_t t2 = (ror(a[0], 2) ^ ror(a[0], 13) ^ ror(a[0], 22)) +
                      ((a[0] & a[1]) ^ (a[0] & a[2]) ^ (a[1] & a[2]));
        memmove(a + 1, a, 7 * sizeof *a);
        a[4] += t1;
        a[0] = t1 + t2;
    }
    for (int i = 0; i < 8; i++)
        c->h[i] += a[i];
}

static void sha_init(sha256_ctx *c)
{
    static const uint32_t iv[8] = {0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a,
                                   0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19};
    memcpy(c->h, iv, sizeof iv);
    c->bytes = 0;
    c->fill = 0;
}

static void sha_update(sha256_ctx *c, const void *data, size_t len)
{
    const uint8_t *p = data;
    c->bytes += len;
    while (len) {
        size_t take = 64 - c->fill < len ? 64 - c->fill : len;
        memcpy(c->block + c->fill, p, take);
        c->fill += take;
        p += take;
        len -= take;
        if (c->fill == 64) {
            sha_block(c, c->block);
            c->fill = 0;
        }
    }
}

static void sha_final(sha256_ctx *c, uint8_t out[32])
{
    uint64_t bits = c->bytes * 8;
    uint8_t pad = 0x80, zero = 0, len[8];
    sha_update(c, &pad, 1);
    while (c->fill != 56)
        sha_update(c, &zero, 1);
    for (int i = 0; i < 8; i++)
        len[i] = (uint8_t)(bits >> (56 - 8 * i));
    sha_update(c, len, 8);
    for (int i = 0; i < 8; i++) {
        out[i * 4] = (uint8_t)(c->h[i] >> 24);
        out[i * 4 + 1] = (uint8_t)(c->h[i] >> 16);
        out[i * 4 + 2] = (uint8_t)(c->h[i] >> 8);
        out[i * 4 + 3] = (uint8_t)c->h[i];
    }
}

void borg_sha256(const uint8_t *data, size_t len, uint8_t out[32])
{
    sha256_ctx c;
    sha_init(&c);
    if (data)
        sha_update(&c, data, len);
    sha_final(&c, out);
}

void borg_hmac_sha256(const uint8_t *key, size_t key_len, const uint8_t *data, size_t len,
                      uint8_t out[32])
{
    uint8_t k[64] = {0}, ipad[64], opad[64], inner[32];
    if (key_len > 64)
        borg_sha256(key, key_len, k);
    else if (key)
        memcpy(k, key, key_len);
    for (int i = 0; i < 64; i++) {
        ipad[i] = k[i] ^ 0x36;
        opad[i] = k[i] ^ 0x5c;
    }
    sha256_ctx c;
    sha_init(&c);
    sha_update(&c, ipad, 64);
    if (data)
        sha_update(&c, data, len);
    sha_final(&c, inner);
    sha_init(&c);
    sha_update(&c, opad, 64);
    sha_update(&c, inner, 32);
    sha_final(&c, out);
}

void borg_cua_hex(const uint8_t digest[32], char out[65])
{
    static const char hex[] = "0123456789abcdef";
    for (int i = 0; i < 32; i++) {
        out[i * 2] = hex[digest[i] >> 4];
        out[i * 2 + 1] = hex[digest[i] & 15];
    }
    out[64] = 0;
}

/* ---------- canonical JSON ---------- */

typedef struct {
    char *d;
    size_t len, cap;
    int err;
} jbuf;

static void jput(jbuf *b, const void *p, size_t n)
{
    if (b->err)
        return;
    if (b->len + n > b->cap) {
        size_t cap = b->cap ? b->cap : 128;
        while (cap < b->len + n)
            cap *= 2;
        char *d = realloc(b->d, cap);
        if (!d) {
            b->err = BORG_E_NOMEM;
            return;
        }
        b->d = d;
        b->cap = cap;
    }
    memcpy(b->d + b->len, p, n);
    b->len += n;
}

static void jch(jbuf *b, char c) { jput(b, &c, 1); }

typedef struct {
    const char *s;
    size_t len, pos;
} jsrc;

static void skip_ws(jsrc *j)
{
    while (j->pos < j->len &&
           (j->s[j->pos] == ' ' || j->s[j->pos] == '\t' || j->s[j->pos] == '\n' ||
            j->s[j->pos] == '\r'))
        j->pos++;
}

static int hexval(char c)
{
    return c >= '0' && c <= '9' ? c - '0' : c >= 'a' && c <= 'f' ? c - 'a' + 10
           : c >= 'A' && c <= 'F' ? c - 'A' + 10 : -1;
}

static int read_u4(jsrc *j, unsigned *v)
{
    if (j->pos + 4 > j->len)
        return 0;
    *v = 0;
    for (int i = 0; i < 4; i++) {
        int h = hexval(j->s[j->pos + (size_t)i]);
        if (h < 0)
            return 0;
        *v = *v << 4 | (unsigned)h;
    }
    j->pos += 4;
    return 1;
}

static void utf8_put(jbuf *b, unsigned cp)
{
    char t[4];
    size_t n;
    if (cp < 0x80) {
        t[0] = (char)cp;
        n = 1;
    } else if (cp < 0x800) {
        t[0] = (char)(0xC0 | cp >> 6);
        t[1] = (char)(0x80 | (cp & 63));
        n = 2;
    } else if (cp < 0x10000) {
        t[0] = (char)(0xE0 | cp >> 12);
        t[1] = (char)(0x80 | ((cp >> 6) & 63));
        t[2] = (char)(0x80 | (cp & 63));
        n = 3;
    } else {
        t[0] = (char)(0xF0 | cp >> 18);
        t[1] = (char)(0x80 | ((cp >> 12) & 63));
        t[2] = (char)(0x80 | ((cp >> 6) & 63));
        t[3] = (char)(0x80 | (cp & 63));
        n = 4;
    }
    jput(b, t, n);
}

/* Length of a valid UTF-8 sequence at p (no overlongs/surrogates), or 0. */
static size_t utf8_valid(const unsigned char *p, size_t avail)
{
    unsigned c = p[0];
    size_t n;
    unsigned cp, min;
    if (c < 0x80)
        return 1;
    if ((c & 0xE0) == 0xC0) {
        n = 2;
        cp = c & 0x1F;
        min = 0x80;
    } else if ((c & 0xF0) == 0xE0) {
        n = 3;
        cp = c & 0x0F;
        min = 0x800;
    } else if ((c & 0xF8) == 0xF0) {
        n = 4;
        cp = c & 0x07;
        min = 0x10000;
    } else {
        return 0;
    }
    if (avail < n)
        return 0;
    for (size_t i = 1; i < n; i++) {
        if ((p[i] & 0xC0) != 0x80)
            return 0;
        cp = cp << 6 | (p[i] & 0x3F);
    }
    if (cp < min || cp > 0x10FFFF || (cp >= 0xD800 && cp < 0xE000))
        return 0;
    return n;
}

/* Decode a JSON string (j at the opening quote) into raw UTF-8 bytes. */
static int parse_string(jsrc *j, jbuf *raw)
{
    j->pos++;
    while (j->pos < j->len) {
        unsigned char c = (unsigned char)j->s[j->pos];
        if (c == '"') {
            j->pos++;
            return raw->err ? raw->err : BORG_OK;
        }
        if (c < 0x20)
            return BORG_E_FORMAT;
        if (c != '\\') {
            size_t n = utf8_valid((const unsigned char *)j->s + j->pos, j->len - j->pos);
            if (!n)
                return BORG_E_FORMAT;
            jput(raw, j->s + j->pos, n);
            j->pos += n;
            continue;
        }
        if (++j->pos >= j->len)
            return BORG_E_FORMAT;
        char e = j->s[j->pos++];
        unsigned cp;
        switch (e) {
        case '"': jch(raw, '"'); break;
        case '\\': jch(raw, '\\'); break;
        case '/': jch(raw, '/'); break;
        case 'b': jch(raw, '\b'); break;
        case 'f': jch(raw, '\f'); break;
        case 'n': jch(raw, '\n'); break;
        case 'r': jch(raw, '\r'); break;
        case 't': jch(raw, '\t'); break;
        case 'u':
            if (!read_u4(j, &cp))
                return BORG_E_FORMAT;
            if (cp >= 0xD800 && cp < 0xDC00) {
                unsigned lo;
                if (j->pos + 2 > j->len || j->s[j->pos] != '\\' || j->s[j->pos + 1] != 'u')
                    return BORG_E_FORMAT;
                j->pos += 2;
                if (!read_u4(j, &lo) || lo < 0xDC00 || lo >= 0xE000)
                    return BORG_E_FORMAT;
                cp = 0x10000 + ((cp - 0xD800) << 10) + (lo - 0xDC00);
            } else if (cp >= 0xDC00 && cp < 0xE000) {
                return BORG_E_FORMAT;
            }
            utf8_put(raw, cp);
            break;
        default:
            return BORG_E_FORMAT;
        }
    }
    return BORG_E_FORMAT;
}

static void emit_string(jbuf *out, const char *s, size_t n)
{
    jch(out, '"');
    for (size_t i = 0; i < n; i++) {
        unsigned char c = (unsigned char)s[i];
        switch (c) {
        case '"': jput(out, "\\\"", 2); break;
        case '\\': jput(out, "\\\\", 2); break;
        case '\b': jput(out, "\\b", 2); break;
        case '\f': jput(out, "\\f", 2); break;
        case '\n': jput(out, "\\n", 2); break;
        case '\r': jput(out, "\\r", 2); break;
        case '\t': jput(out, "\\t", 2); break;
        default:
            if (c < 0x20) {
                char t[7];
                snprintf(t, sizeof t, "\\u%04x", c);
                jput(out, t, 6);
            } else {
                jch(out, (char)c);
            }
        }
    }
    jch(out, '"');
}

/* Exact decimal normalization: value = digits x 10^exp. */
static int parse_number(jsrc *j, jbuf *out)
{
    const char *s = j->s;
    size_t p = j->pos, n = j->len;
    int neg = 0;
    if (p < n && s[p] == '-') {
        neg = 1;
        p++;
    }
    if (p >= n || !isdigit((unsigned char)s[p]))
        return BORG_E_FORMAT;
    if (s[p] == '0' && p + 1 < n && isdigit((unsigned char)s[p + 1]))
        return BORG_E_FORMAT;
    char digits[512];
    size_t nd = 0;
    long exp = 0;
    for (; p < n && isdigit((unsigned char)s[p]); p++) {
        if (nd || s[p] != '0') {
            if (nd >= sizeof digits)
                return BORG_E_TOOLARGE;
            digits[nd++] = s[p];
        }
    }
    if (p < n && s[p] == '.') {
        p++;
        if (p >= n || !isdigit((unsigned char)s[p]))
            return BORG_E_FORMAT;
        for (; p < n && isdigit((unsigned char)s[p]); p++) {
            if (nd || s[p] != '0') {
                if (nd >= sizeof digits)
                    return BORG_E_TOOLARGE;
                digits[nd++] = s[p];
            }
            exp--;
        }
    }
    if (p < n && (s[p] == 'e' || s[p] == 'E')) {
        p++;
        int eneg = 0;
        if (p < n && (s[p] == '+' || s[p] == '-'))
            eneg = s[p++] == '-';
        if (p >= n || !isdigit((unsigned char)s[p]))
            return BORG_E_FORMAT;
        long e = 0;
        for (; p < n && isdigit((unsigned char)s[p]); p++) {
            e = e * 10 + (s[p] - '0');
            if (e > 100000)
                return BORG_E_TOOLARGE;
        }
        exp += eneg ? -e : e;
    }
    j->pos = p;
    while (nd && digits[nd - 1] == '0') {
        nd--;
        exp++;
    }
    if (!nd) {
        jch(out, '0');
        return BORG_OK;
    }
    if (neg)
        jch(out, '-');
    long point = (long)nd + exp; /* decimal point position from the left */
    if (exp >= 0 && point <= 21) {
        jput(out, digits, nd);
        for (long i = 0; i < exp; i++)
            jch(out, '0');
    } else if (point > 0 && point <= 21) {
        jput(out, digits, (size_t)point);
        jch(out, '.');
        jput(out, digits + point, nd - (size_t)point);
    } else if (point <= 0 && point > -6) {
        jput(out, "0.", 2);
        for (long i = 0; i < -point; i++)
            jch(out, '0');
        jput(out, digits, nd);
    } else {
        jch(out, digits[0]);
        if (nd > 1) {
            jch(out, '.');
            jput(out, digits + 1, nd - 1);
        }
        char t[24];
        int tn = snprintf(t, sizeof t, "e%+ld", point - 1);
        jput(out, t, (size_t)tn);
    }
    return BORG_OK;
}

typedef struct {
    jbuf key;
    jbuf value;
} member;

static int member_cmp(const void *a, const void *b)
{
    const member *x = a, *y = b;
    size_t n = x->key.len < y->key.len ? x->key.len : y->key.len;
    int c = n ? memcmp(x->key.d, y->key.d, n) : 0;
    return c ? c : (x->key.len > y->key.len) - (x->key.len < y->key.len);
}

static int is_key(const jbuf *k, const char *s)
{
    return k->len == strlen(s) && !memcmp(k->d, s, k->len);
}

static int parse_value(jsrc *j, jbuf *out, int depth);

static int parse_object(jsrc *j, jbuf *out, int depth)
{
    member *m = NULL;
    size_t nm = 0, cap = 0;
    int rc = BORG_OK;
    j->pos++;
    skip_ws(j);
    if (j->pos < j->len && j->s[j->pos] == '}') {
        j->pos++;
    } else {
        for (;;) {
            skip_ws(j);
            if (j->pos >= j->len || j->s[j->pos] != '"') {
                rc = BORG_E_FORMAT;
                break;
            }
            if (nm == cap) {
                cap = cap ? cap * 2 : 8;
                member *nmv = realloc(m, cap * sizeof *m);
                if (!nmv) {
                    rc = BORG_E_NOMEM;
                    break;
                }
                m = nmv;
            }
            memset(&m[nm], 0, sizeof *m);
            nm++;
            if ((rc = parse_string(j, &m[nm - 1].key)))
                break;
            skip_ws(j);
            if (j->pos >= j->len || j->s[j->pos] != ':') {
                rc = BORG_E_FORMAT;
                break;
            }
            j->pos++;
            if ((rc = parse_value(j, &m[nm - 1].value, depth + 1)))
                break;
            skip_ws(j);
            if (j->pos < j->len && j->s[j->pos] == ',') {
                j->pos++;
                continue;
            }
            if (j->pos < j->len && j->s[j->pos] == '}') {
                j->pos++;
                break;
            }
            rc = BORG_E_FORMAT;
            break;
        }
    }
    if (!rc && nm > 1) {
        qsort(m, nm, sizeof *m, member_cmp);
        for (size_t i = 1; i < nm && !rc; i++)
            if (!member_cmp(&m[i - 1], &m[i]))
                rc = BORG_E_FORMAT; /* duplicate keys are ambiguous across parsers */
    }
    if (!rc) {
        jch(out, '{');
        int first = 1;
        for (size_t i = 0; i < nm; i++) {
            if (depth == 0 &&
                (is_key(&m[i].key, "confirmed") || is_key(&m[i].key, "confirmation_token")))
                continue;
            if (!first)
                jch(out, ',');
            first = 0;
            emit_string(out, m[i].key.d, m[i].key.len);
            jch(out, ':');
            jput(out, m[i].value.d, m[i].value.len);
        }
        jch(out, '}');
    }
    for (size_t i = 0; i < nm; i++) {
        free(m[i].key.d);
        free(m[i].value.d);
    }
    free(m);
    return rc ? rc : out->err;
}

static int parse_value(jsrc *j, jbuf *out, int depth)
{
    if (depth > MAX_DEPTH)
        return BORG_E_TOOLARGE;
    skip_ws(j);
    if (j->pos >= j->len)
        return BORG_E_FORMAT;
    char c = j->s[j->pos];
    if (c == '{')
        return parse_object(j, out, depth);
    if (c == '[') {
        j->pos++;
        jch(out, '[');
        skip_ws(j);
        if (j->pos < j->len && j->s[j->pos] == ']') {
            j->pos++;
            jch(out, ']');
            return out->err;
        }
        for (int first = 1;; first = 0) {
            if (!first)
                jch(out, ',');
            int rc = parse_value(j, out, depth + 1);
            if (rc)
                return rc;
            skip_ws(j);
            if (j->pos < j->len && j->s[j->pos] == ',') {
                j->pos++;
                continue;
            }
            if (j->pos < j->len && j->s[j->pos] == ']') {
                j->pos++;
                jch(out, ']');
                return out->err;
            }
            return BORG_E_FORMAT;
        }
    }
    if (c == '"') {
        jbuf raw = {0};
        int rc = parse_string(j, &raw);
        if (!rc)
            emit_string(out, raw.d, raw.len);
        free(raw.d);
        return rc ? rc : out->err;
    }
    static const char *const lits[] = {"true", "false", "null"};
    for (int i = 0; i < 3; i++) {
        size_t n = strlen(lits[i]);
        if (j->len - j->pos >= n && !memcmp(j->s + j->pos, lits[i], n)) {
            j->pos += n;
            jput(out, lits[i], n);
            return out->err;
        }
    }
    return parse_number(j, out);
}

int borg_cua_canonical_args(const char *args_json, size_t len, borg_buf *out)
{
    if (!out || (!args_json && len))
        return BORG_E_INVAL;
    memset(out, 0, sizeof *out);
    if (len > MAX_ARGS_BYTES)
        return BORG_E_TOOLARGE;
    jbuf b = {0};
    int rc = BORG_OK;
    if (args_json) {
        jsrc j = {args_json, len, 0};
        rc = parse_value(&j, &b, 0);
        skip_ws(&j);
        if (!rc && j.pos != j.len)
            rc = BORG_E_FORMAT;
    }
    if (rc) {
        free(b.d);
        return rc;
    }
    out->data = (uint8_t *)b.d;
    out->len = b.len;
    return BORG_OK;
}

/* ---------- confirmation binding ---------- */

#define CONFIRM_DOMAIN "borg.cua.confirm.v1"

static void sha_field(sha256_ctx *c, const void *p, size_t n)
{
    uint8_t len[8];
    for (int i = 0; i < 8; i++)
        len[i] = (uint8_t)((uint64_t)n >> (56 - 8 * i));
    sha_update(c, len, 8);
    if (n)
        sha_update(c, p, n);
}

int borg_cua_action_hash(const char *session_id, const char *call_id, const char *op,
                         const char *args_json, size_t args_len, uint8_t out[32])
{
    if (!session_id || !call_id || !op || !out || !*session_id || !*call_id || !*op)
        return BORG_E_INVAL;
    borg_buf canon;
    int rc = borg_cua_canonical_args(args_json, args_json ? args_len : 0, &canon);
    if (rc)
        return rc;
    sha256_ctx c;
    sha_init(&c);
    sha_field(&c, CONFIRM_DOMAIN, sizeof CONFIRM_DOMAIN - 1);
    sha_field(&c, session_id, strlen(session_id));
    sha_field(&c, call_id, strlen(call_id));
    sha_field(&c, op, strlen(op));
    sha_field(&c, canon.data, canon.len);
    sha_final(&c, out);
    borg_buf_free(&canon);
    return BORG_OK;
}

int borg_cua_confirm_token(const uint8_t *secret, size_t secret_len, const uint8_t action_hash[32],
                           uint8_t out[32])
{
    if (!secret || secret_len < 16 || !action_hash || !out)
        return BORG_E_INVAL; /* a short secret would be guessable */
    borg_hmac_sha256(secret, secret_len, action_hash, 32, out);
    return BORG_OK;
}

int borg_cua_confirm_verify(const uint8_t *secret, size_t secret_len, const char *session_id,
                            const char *call_id, const char *op, const char *args_json,
                            size_t args_len, const uint8_t token[32])
{
    if (!token)
        return BORG_E_INVAL;
    uint8_t hash[32], expect[32];
    int rc = borg_cua_action_hash(session_id, call_id, op, args_json, args_len, hash);
    if (rc)
        return rc;
    if ((rc = borg_cua_confirm_token(secret, secret_len, hash, expect)))
        return rc;
    volatile uint8_t diff = 0;
    for (int i = 0; i < 32; i++)
        diff |= (uint8_t)(expect[i] ^ token[i]);
    return diff ? BORG_E_MISMATCH : BORG_OK;
}

/* ---------- consequential actions ---------- */

static const char *const CONSEQUENTIAL_WORDS[] = {
    "send", "submit", "post", "publish", "share", "reply", "tweet", "buy", "purchase",
    "pay", "checkout", "order", "subscribe", "donate", "transfer", "withdraw", "delete",
    "remove", "erase", "discard", "uninstall", "format", "reset", "wipe", "empty",
    "confirm", "agree", "accept", "apply", "install", "sign", "authorize", "approve",
    "grant", "allow", "revoke", "permission", "permissions", "privacy", "security",
    "password", "passcode", "pin", "unlock", "login", "logout", "card", "cvv", "iban"};

int borg_cua_action_is_consequential(const char *op, const char *name)
{
    if (!op || !name)
        return 0;
    if (strcmp(op, "click") && strcmp(op, "set_value") && strcmp(op, "pointer_click") &&
        strcmp(op, "type_text"))
        return 0;
    const unsigned char *p = (const unsigned char *)name;
    while (*p) {
        /* Non-ASCII bytes count as word characters, like Rust's
         * char::is_alphanumeric on UTF-8 letters. */
        while (*p && !(isalnum(*p) || *p >= 0x80))
            p++;
        char word[32];
        size_t n = 0;
        int fits = 1;
        while (*p && (isalnum(*p) || *p >= 0x80)) {
            if (n + 1 < sizeof word)
                word[n++] = (char)(*p < 0x80 ? tolower(*p) : *p);
            else
                fits = 0;
            p++;
        }
        word[n] = 0;
        if (!n || !fits)
            continue;
        for (size_t i = 0; i < sizeof CONSEQUENTIAL_WORDS / sizeof *CONSEQUENTIAL_WORDS; i++)
            if (!strcmp(word, CONSEQUENTIAL_WORDS[i]))
                return 1;
    }
    return 0;
}

/* ---------- capability probe ---------- */

#if defined(__linux__)
static int env_set(const char *name)
{
    const char *v = getenv(name);
    return v && *v;
}

static int session_bus_reachable(void)
{
    const char *addr = getenv("DBUS_SESSION_BUS_ADDRESS");
    if (addr && !strncmp(addr, "unix:path=", 10)) {
        char path[BORG_MEDIA_PATH_MAX];
        snprintf(path, sizeof path, "%.*s", (int)strcspn(addr + 10, ",;"), addr + 10);
        return access(path, F_OK) == 0;
    }
    if (addr && *addr)
        return 1; /* abstract or tcp transports cannot be stat'ed */
    const char *rt = getenv("XDG_RUNTIME_DIR");
    char path[BORG_MEDIA_PATH_MAX];
    return rt && snprintf(path, sizeof path, "%s/bus", rt) < (int)sizeof path &&
           access(path, F_OK) == 0;
}


static void find_borg_display(const char *exe_dir, borg_cua_caps *c)
{
    const char *env = getenv("BORG_DISPLAY_BIN");
    if (env && *env && is_exec(env)) {
        snprintf(c->borg_display_path, sizeof c->borg_display_path, "%s", env);
        c->borg_display = 1;
        return;
    }
    if (exe_dir && *exe_dir) {
        char cand[BORG_MEDIA_PATH_MAX];
        int n = snprintf(cand, sizeof cand, "%s/borg-display", exe_dir);
        if (n > 0 && (size_t)n < sizeof cand && is_exec(cand)) {
            snprintf(c->borg_display_path, sizeof c->borg_display_path, "%s", cand);
            c->borg_display = 1;
            return;
        }
    }
    c->borg_display = on_path("borg-display", c->borg_display_path, sizeof c->borg_display_path);
}
#endif

int borg_cua_probe(const char *exe_dir, borg_cua_caps *out)
{
    if (!out)
        return BORG_E_INVAL;
    memset(out, 0, sizeof *out);
#if defined(__linux__)
    out->platform = BORG_CUA_PLATFORM_LINUX;
    out->wayland = env_set("WAYLAND_DISPLAY");
    out->x11 = env_set("DISPLAY");
    out->session_bus = session_bus_reachable();
    static const char *const launchers[] = {
        "/usr/lib/at-spi-bus-launcher", "/usr/libexec/at-spi-bus-launcher",
        "/usr/lib/at-spi2-core/at-spi-bus-launcher",
        "/usr/lib/x86_64-linux-gnu/at-spi-bus-launcher",
        "/usr/lib/aarch64-linux-gnu/at-spi-bus-launcher"};
    out->atspi = env_set("AT_SPI_BUS_ADDRESS");
    for (size_t i = 0; !out->atspi && i < sizeof launchers / sizeof *launchers; i++)
        out->atspi = is_exec(launchers[i]);
    out->uinput_writable = access("/dev/uinput", W_OK) == 0;
    out->wtype = on_path("wtype", NULL, 0);
    out->xdotool = on_path("xdotool", NULL, 0);
    out->grim = on_path("grim", NULL, 0);
    out->slurp = on_path("slurp", NULL, 0);
    out->dms = on_path("dms", NULL, 0);
    find_borg_display(exe_dir, out);
    out->private_display = out->borg_display;
    out->desktop_input = out->uinput_writable &&
                         ((out->wayland && out->wtype) || (out->x11 && out->xdotool));
    const char *shot = out->dms ? "dms" : out->grim && out->slurp ? "grim+slurp"
                                         : out->grim             ? "grim" : "";
    snprintf(out->screenshot_backend, sizeof out->screenshot_backend, "%s", shot);
#elif defined(__APPLE__)
    (void)exe_dir;
    out->platform = BORG_CUA_PLATFORM_MACOS;
    out->swiftc = on_path("swiftc", NULL, 0);
    out->screencapture = is_exec("/usr/sbin/screencapture") || on_path("screencapture", NULL, 0);
    out->desktop_input = out->swiftc;
    if (out->screencapture)
        snprintf(out->screenshot_backend, sizeof out->screenshot_backend, "screencapture");
#elif defined(_WIN32)
    (void)exe_dir;
    out->platform = BORG_CUA_PLATFORM_WINDOWS;
    out->powershell = on_path("pwsh", NULL, 0) || on_path("powershell", NULL, 0);
    out->desktop_input = out->powershell;
#else
    (void)exe_dir;
    return BORG_E_UNSUPPORTED;
#endif
    return BORG_OK;
}
