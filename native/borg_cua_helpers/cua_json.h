/* Minimal JSON DOM for the CUA helper: strict RFC 8259 parsing (valid UTF-8,
 * no lone surrogates, bounded depth) and compact serialisation. */
#ifndef CUA_JSON_H
#define CUA_JSON_H

#include <stdbool.h>
#include <stddef.h>

#include "cua_util.h"

typedef enum { JV_NULL, JV_BOOL, JV_NUM, JV_STR, JV_ARR, JV_OBJ } jv_kind;

typedef struct jv {
    jv_kind kind;
    bool boolean;
    bool is_int;      /* integer literal (or built from an integer) */
    long long ival;
    double num;
    char *str;        /* JV_STR: NUL-terminated, may contain NUL (see len) */
    size_t len;
    struct jv **items; /* JV_ARR / JV_OBJ values */
    char **keys;       /* JV_OBJ keys */
    size_t n, cap;
} jv;

/* Parse exactly one JSON value (surrounding whitespace allowed). On failure
 * returns NULL and stores a message in err. */
jv *jv_parse(const char *text, size_t len, char *err, size_t errlen);

jv *jv_null(void);
jv *jv_bool(bool b);
jv *jv_int(long long i);
jv *jv_num(double d);
jv *jv_str(const char *s);          /* NULL => JSON null */
jv *jv_strn(const char *s, size_t n);
jv *jv_arr(void);
jv *jv_obj(void);
jv *jv_clone(const jv *v);
void jv_free(jv *v);

/* Takes ownership of val; replaces an existing key. Returns obj. */
jv *jv_set(jv *obj, const char *key, jv *val);
jv *jv_push(jv *arr, jv *val);
/* Copy every key of extra into target (dict.update); frees extra. */
void jv_merge(jv *target, jv *extra);

jv *jv_get(const jv *obj, const char *key);   /* NULL if absent / not obj */
const char *jv_getstr(const jv *obj, const char *key);
bool jv_is_null(const jv *v);                 /* NULL pointer or JSON null */
bool jv_is_true(const jv *v);
bool jv_truthy(const jv *v);
bool jv_as_num(const jv *v, double *out);     /* finite number */
bool jv_as_int(const jv *v, long long *out);  /* integer literal */
bool jv_equal(const jv *a, const jv *b);

void jv_dump(const jv *v, sbuf *out);
char *jv_dumps(const jv *v); /* malloc'd */

#endif
