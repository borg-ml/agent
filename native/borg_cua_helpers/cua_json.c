#include "cua_json.h"

#include <errno.h>
#include <math.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#define JV_MAX_DEPTH 128

static jv *jv_new(jv_kind kind) {
    jv *v = cua_calloc(1, sizeof *v);
    v->kind = kind;
    return v;
}

jv *jv_null(void) { return jv_new(JV_NULL); }
jv *jv_bool(bool b) { jv *v = jv_new(JV_BOOL); v->boolean = b; return v; }
jv *jv_int(long long i) { jv *v = jv_new(JV_NUM); v->is_int = true; v->ival = i; v->num = (double)i; return v; }
jv *jv_num(double d) {
    if (!isfinite(d)) return jv_null();
    jv *v = jv_new(JV_NUM);
    v->num = d;
    return v;
}
jv *jv_strn(const char *s, size_t n) {
    jv *v = jv_new(JV_STR);
    v->str = cua_malloc(n + 1);
    if (n) memcpy(v->str, s, n);
    v->str[n] = 0;
    v->len = n;
    return v;
}
jv *jv_str(const char *s) { return s ? jv_strn(s, strlen(s)) : jv_null(); }
jv *jv_arr(void) { return jv_new(JV_ARR); }
jv *jv_obj(void) { return jv_new(JV_OBJ); }

void jv_free(jv *v) {
    if (!v) return;
    for (size_t i = 0; i < v->n; i++) {
        jv_free(v->items[i]);
        if (v->keys) free(v->keys[i]);
    }
    free(v->items);
    free(v->keys);
    free(v->str);
    free(v);
}

static void jv_grow(jv *v) {
    if (v->n < v->cap) return;
    v->cap = v->cap ? v->cap * 2 : 8;
    v->items = cua_realloc(v->items, v->cap * sizeof *v->items);
    if (v->kind == JV_OBJ) v->keys = cua_realloc(v->keys, v->cap * sizeof *v->keys);
}

jv *jv_push(jv *arr, jv *val) {
    jv_grow(arr);
    arr->items[arr->n++] = val;
    return arr;
}

static long jv_index(const jv *obj, const char *key) {
    if (!obj || obj->kind != JV_OBJ) return -1;
    for (size_t i = 0; i < obj->n; i++)
        if (strcmp(obj->keys[i], key) == 0) return (long)i;
    return -1;
}

jv *jv_set(jv *obj, const char *key, jv *val) {
    long at = jv_index(obj, key);
    if (at >= 0) {
        jv_free(obj->items[at]);
        obj->items[at] = val;
        return obj;
    }
    jv_grow(obj);
    obj->keys[obj->n] = cua_strdup(key);
    obj->items[obj->n++] = val;
    return obj;
}

void jv_merge(jv *target, jv *extra) {
    if (!extra) return;
    if (target && target->kind == JV_OBJ && extra->kind == JV_OBJ) {
        for (size_t i = 0; i < extra->n; i++) {
            jv_set(target, extra->keys[i], extra->items[i]);
            extra->items[i] = NULL;
        }
    }
    jv_free(extra);
}

jv *jv_get(const jv *obj, const char *key) {
    long at = jv_index(obj, key);
    return at < 0 ? NULL : obj->items[at];
}

const char *jv_getstr(const jv *obj, const char *key) {
    jv *v = jv_get(obj, key);
    return v && v->kind == JV_STR ? v->str : NULL;
}

bool jv_is_null(const jv *v) { return !v || v->kind == JV_NULL; }
bool jv_is_true(const jv *v) { return v && v->kind == JV_BOOL && v->boolean; }

bool jv_truthy(const jv *v) {
    if (!v) return false;
    switch (v->kind) {
    case JV_NULL: return false;
    case JV_BOOL: return v->boolean;
    case JV_NUM: return v->num != 0;
    case JV_STR: return v->len > 0;
    default: return v->n > 0;
    }
}

bool jv_as_num(const jv *v, double *out) {
    if (!v || v->kind != JV_NUM || !isfinite(v->num)) return false;
    *out = v->num;
    return true;
}

bool jv_as_int(const jv *v, long long *out) {
    if (!v || v->kind != JV_NUM || !v->is_int) return false;
    *out = v->ival;
    return true;
}

jv *jv_clone(const jv *v) {
    if (!v) return NULL;
    jv *c = jv_new(v->kind);
    c->boolean = v->boolean;
    c->is_int = v->is_int;
    c->ival = v->ival;
    c->num = v->num;
    if (v->kind == JV_STR) {
        jv_free(c);
        return jv_strn(v->str, v->len);
    }
    for (size_t i = 0; i < v->n; i++) {
        if (v->kind == JV_OBJ) jv_set(c, v->keys[i], jv_clone(v->items[i]));
        else jv_push(c, jv_clone(v->items[i]));
    }
    return c;
}

bool jv_equal(const jv *a, const jv *b) {
    if (!a || !b) return a == b;
    if (a->kind != b->kind) return false;
    switch (a->kind) {
    case JV_NULL: return true;
    case JV_BOOL: return a->boolean == b->boolean;
    case JV_NUM:
        if (a->is_int && b->is_int) return a->ival == b->ival;
        return a->num == b->num;
    case JV_STR: return a->len == b->len && memcmp(a->str, b->str, a->len) == 0;
    case JV_ARR:
        if (a->n != b->n) return false;
        for (size_t i = 0; i < a->n; i++)
            if (!jv_equal(a->items[i], b->items[i])) return false;
        return true;
    case JV_OBJ:
        if (a->n != b->n) return false;
        for (size_t i = 0; i < a->n; i++)
            if (!jv_equal(a->items[i], jv_get(b, a->keys[i]))) return false;
        return true;
    }
    return false;
}

/* ---- serialisation -------------------------------------------------------- */

static void dump_string(const char *s, size_t n, sbuf *out) {
    sbuf_putc(out, '"');
    for (size_t i = 0; i < n; i++) {
        unsigned char c = (unsigned char)s[i];
        switch (c) {
        case '"': sbuf_puts(out, "\\\""); break;
        case '\\': sbuf_puts(out, "\\\\"); break;
        case '\n': sbuf_puts(out, "\\n"); break;
        case '\r': sbuf_puts(out, "\\r"); break;
        case '\t': sbuf_puts(out, "\\t"); break;
        case '\b': sbuf_puts(out, "\\b"); break;
        case '\f': sbuf_puts(out, "\\f"); break;
        default:
            if (c < 0x20) sbuf_printf(out, "\\u%04x", c);
            else sbuf_putc(out, (char)c);
        }
    }
    sbuf_putc(out, '"');
}

void jv_dump(const jv *v, sbuf *out) {
    if (!v) {
        sbuf_puts(out, "null");
        return;
    }
    switch (v->kind) {
    case JV_NULL: sbuf_puts(out, "null"); break;
    case JV_BOOL: sbuf_puts(out, v->boolean ? "true" : "false"); break;
    case JV_NUM:
        if (v->is_int) sbuf_printf(out, "%lld", v->ival);
        else if (v->num == floor(v->num) && fabs(v->num) < 1e15) sbuf_printf(out, "%.1f", v->num);
        else sbuf_printf(out, "%.17g", v->num);
        break;
    case JV_STR: dump_string(v->str, v->len, out); break;
    case JV_ARR:
        sbuf_putc(out, '[');
        for (size_t i = 0; i < v->n; i++) {
            if (i) sbuf_putc(out, ',');
            jv_dump(v->items[i], out);
        }
        sbuf_putc(out, ']');
        break;
    case JV_OBJ:
        sbuf_putc(out, '{');
        for (size_t i = 0; i < v->n; i++) {
            if (i) sbuf_putc(out, ',');
            dump_string(v->keys[i], strlen(v->keys[i]), out);
            sbuf_putc(out, ':');
            jv_dump(v->items[i], out);
        }
        sbuf_putc(out, '}');
        break;
    }
}

char *jv_dumps(const jv *v) {
    sbuf out = {0};
    jv_dump(v, &out);
    return sbuf_take(&out);
}

/* ---- parsing -------------------------------------------------------------- */

typedef struct {
    const char *p, *end;
    char *err;
    size_t errlen;
    int depth;
} parser;

static jv *fail(parser *ps, const char *msg) {
    if (ps->err && !ps->err[0]) snprintf(ps->err, ps->errlen, "invalid JSON: %s", msg);
    return NULL;
}

static void skip_ws(parser *ps) {
    while (ps->p < ps->end && (*ps->p == ' ' || *ps->p == '\t' || *ps->p == '\n' || *ps->p == '\r')) ps->p++;
}

static int hex4(const char *p) {
    int v = 0;
    for (int i = 0; i < 4; i++) {
        char c = p[i];
        v <<= 4;
        if (c >= '0' && c <= '9') v |= c - '0';
        else if (c >= 'a' && c <= 'f') v |= c - 'a' + 10;
        else if (c >= 'A' && c <= 'F') v |= c - 'A' + 10;
        else return -1;
    }
    return v;
}

static jv *parse_value(parser *ps);

static char *parse_string_raw(parser *ps, size_t *len) {
    /* ps->p at opening quote */
    ps->p++;
    sbuf out = {0};
    while (1) {
        if (ps->p >= ps->end) {
            sbuf_free(&out);
            fail(ps, "unterminated string");
            return NULL;
        }
        unsigned char c = (unsigned char)*ps->p;
        if (c == '"') {
            ps->p++;
            break;
        }
        if (c < 0x20) {
            sbuf_free(&out);
            fail(ps, "control character in string");
            return NULL;
        }
        if (c == '\\') {
            if (ps->end - ps->p < 2) goto bad_escape;
            char e = ps->p[1];
            ps->p += 2;
            switch (e) {
            case '"': sbuf_putc(&out, '"'); break;
            case '\\': sbuf_putc(&out, '\\'); break;
            case '/': sbuf_putc(&out, '/'); break;
            case 'b': sbuf_putc(&out, '\b'); break;
            case 'f': sbuf_putc(&out, '\f'); break;
            case 'n': sbuf_putc(&out, '\n'); break;
            case 'r': sbuf_putc(&out, '\r'); break;
            case 't': sbuf_putc(&out, '\t'); break;
            case 'u': {
                if (ps->end - ps->p < 4) goto bad_escape;
                int cp = hex4(ps->p);
                if (cp < 0) goto bad_escape;
                ps->p += 4;
                if (cp >= 0xD800 && cp <= 0xDBFF) {
                    if (ps->end - ps->p < 6 || ps->p[0] != '\\' || ps->p[1] != 'u') {
                        sbuf_free(&out);
                        fail(ps, "lone leading surrogate");
                        return NULL;
                    }
                    int lo = hex4(ps->p + 2);
                    if (lo < 0xDC00 || lo > 0xDFFF) {
                        sbuf_free(&out);
                        fail(ps, "invalid surrogate pair");
                        return NULL;
                    }
                    ps->p += 6;
                    cp = 0x10000 + ((cp - 0xD800) << 10) + (lo - 0xDC00);
                } else if (cp >= 0xDC00 && cp <= 0xDFFF) {
                    sbuf_free(&out);
                    fail(ps, "lone trailing surrogate");
                    return NULL;
                }
                cua_utf8_put(&out, (unsigned)cp);
                break;
            }
            default:
                goto bad_escape;
            }
            continue;
        }
        size_t n = cua_utf8_seq_len((const unsigned char *)ps->p, (size_t)(ps->end - ps->p));
        if (!n) {
            sbuf_free(&out);
            fail(ps, "invalid UTF-8");
            return NULL;
        }
        sbuf_putn(&out, ps->p, n);
        ps->p += n;
    }
    *len = out.len;
    return sbuf_take(&out);
bad_escape:
    sbuf_free(&out);
    fail(ps, "invalid escape");
    return NULL;
}

static jv *parse_number(parser *ps) {
    const char *start = ps->p;
    bool integer = true;
    if (ps->p < ps->end && *ps->p == '-') ps->p++;
    if (ps->p >= ps->end) return fail(ps, "invalid number");
    if (*ps->p == '0') ps->p++;
    else if (*ps->p >= '1' && *ps->p <= '9') while (ps->p < ps->end && *ps->p >= '0' && *ps->p <= '9') ps->p++;
    else return fail(ps, "invalid number");
    if (ps->p < ps->end && *ps->p == '.') {
        integer = false;
        ps->p++;
        if (ps->p >= ps->end || *ps->p < '0' || *ps->p > '9') return fail(ps, "invalid number");
        while (ps->p < ps->end && *ps->p >= '0' && *ps->p <= '9') ps->p++;
    }
    if (ps->p < ps->end && (*ps->p == 'e' || *ps->p == 'E')) {
        integer = false;
        ps->p++;
        if (ps->p < ps->end && (*ps->p == '+' || *ps->p == '-')) ps->p++;
        if (ps->p >= ps->end || *ps->p < '0' || *ps->p > '9') return fail(ps, "invalid number");
        while (ps->p < ps->end && *ps->p >= '0' && *ps->p <= '9') ps->p++;
    }
    size_t n = (size_t)(ps->p - start);
    char buf[64];
    if (n >= sizeof buf) {
        /* very long literal: parse as double via heap copy */
        char *tmp = cua_malloc(n + 1);
        memcpy(tmp, start, n);
        tmp[n] = 0;
        double d = strtod(tmp, NULL);
        free(tmp);
        if (!isfinite(d)) return fail(ps, "number out of range");
        return jv_num(d);
    }
    memcpy(buf, start, n);
    buf[n] = 0;
    if (integer) {
        errno = 0;
        long long i = strtoll(buf, NULL, 10);
        if (errno == 0) return jv_int(i);
    }
    double d = strtod(buf, NULL);
    if (!isfinite(d)) return fail(ps, "number out of range");
    return jv_num(d);
}

static bool literal(parser *ps, const char *word) {
    size_t n = strlen(word);
    if ((size_t)(ps->end - ps->p) < n || memcmp(ps->p, word, n) != 0) return false;
    ps->p += n;
    return true;
}

static jv *parse_value(parser *ps) {
    skip_ws(ps);
    if (ps->p >= ps->end) return fail(ps, "unexpected end of input");
    char c = *ps->p;
    if (c == '{' || c == '[') {
        if (++ps->depth > JV_MAX_DEPTH) return fail(ps, "nesting too deep");
        bool object = c == '{';
        jv *v = object ? jv_obj() : jv_arr();
        ps->p++;
        skip_ws(ps);
        if (ps->p < ps->end && *ps->p == (object ? '}' : ']')) {
            ps->p++;
            ps->depth--;
            return v;
        }
        while (1) {
            skip_ws(ps);
            char *key = NULL;
            if (object) {
                size_t klen;
                if (ps->p >= ps->end || *ps->p != '"') { jv_free(v); return fail(ps, "expected object key"); }
                key = parse_string_raw(ps, &klen);
                if (!key) { jv_free(v); return NULL; }
                if (strlen(key) != klen) { free(key); jv_free(v); return fail(ps, "NUL in object key"); }
                skip_ws(ps);
                if (ps->p >= ps->end || *ps->p != ':') { free(key); jv_free(v); return fail(ps, "expected ':'"); }
                ps->p++;
            }
            jv *item = parse_value(ps);
            if (!item) { free(key); jv_free(v); return NULL; }
            if (object) {
                jv_set(v, key, item); /* duplicate keys: last wins */
                free(key);
            } else {
                jv_push(v, item);
            }
            skip_ws(ps);
            if (ps->p < ps->end && *ps->p == ',') { ps->p++; continue; }
            if (ps->p < ps->end && *ps->p == (object ? '}' : ']')) { ps->p++; break; }
            jv_free(v);
            return fail(ps, object ? "expected ',' or '}'" : "expected ',' or ']'");
        }
        ps->depth--;
        return v;
    }
    if (c == '"') {
        size_t len;
        char *s = parse_string_raw(ps, &len);
        if (!s) return NULL;
        jv *v = jv_new(JV_STR);
        v->str = s;
        v->len = len;
        return v;
    }
    if (c == '-' || (c >= '0' && c <= '9')) return parse_number(ps);
    if (literal(ps, "true")) return jv_bool(true);
    if (literal(ps, "false")) return jv_bool(false);
    if (literal(ps, "null")) return jv_null();
    return fail(ps, "unexpected character");
}

jv *jv_parse(const char *text, size_t len, char *err, size_t errlen) {
    parser ps = {text, text + len, err, errlen, 0};
    if (err && errlen) err[0] = 0;
    jv *v = parse_value(&ps);
    if (!v) return NULL;
    skip_ws(&ps);
    if (ps.p != ps.end) {
        jv_free(v);
        return fail(&ps, "trailing characters");
    }
    return v;
}
