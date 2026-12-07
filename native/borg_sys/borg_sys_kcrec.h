/* Internal: plaintext record layout shared by the file-backed keychain stores.
 * Repeated entries of [u32le n][service][u32le n][account][u32le n][secret]. */
#ifndef BORG_SYS_KCREC_H
#define BORG_SYS_KCREC_H

#include <errno.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

#ifndef EBADMSG
#define EBADMSG 74
#endif

static void kc_wipe(void *p, size_t n) {
    volatile unsigned char *v = (volatile unsigned char *)p;
    while (n--) *v++ = 0;
}

static void kc_free(unsigned char *p, size_t n) {
    if (p) { kc_wipe(p, n); free(p); }
}

static uint32_t kc_get32(const unsigned char *p) {
    return (uint32_t)p[0] | (uint32_t)p[1] << 8 | (uint32_t)p[2] << 16 | (uint32_t)p[3] << 24;
}

static unsigned char *kc_put32(unsigned char *p, uint32_t v) {
    p[0] = (unsigned char)v; p[1] = (unsigned char)(v >> 8);
    p[2] = (unsigned char)(v >> 16); p[3] = (unsigned char)(v >> 24);
    return p + 4;
}

/* Reads one length-prefixed field at *off. */
static int kc_field(const unsigned char *buf, size_t len, size_t *off,
                    const unsigned char **out, size_t *out_len) {
    if (len - *off < 4) return -EBADMSG;
    size_t n = kc_get32(buf + *off);
    *off += 4;
    if (len - *off < n) return -EBADMSG;
    *out = buf + *off; *out_len = n; *off += n;
    return 0;
}

/* Locates (service, account). Returns 0 with the entry span and secret, or
 * -ENOENT, or -EBADMSG when the plaintext is malformed. */
static int kc_find(const unsigned char *buf, size_t len, const char *svc, const char *acct,
                   size_t *ent_off, size_t *ent_len, const unsigned char **sec, size_t *sec_len) {
    size_t off = 0, sl = strlen(svc), al = strlen(acct);
    while (off < len) {
        size_t start = off, n1, n2, n3;
        const unsigned char *f1, *f2, *f3;
        int rc;
        if ((rc = kc_field(buf, len, &off, &f1, &n1)) || (rc = kc_field(buf, len, &off, &f2, &n2)) ||
            (rc = kc_field(buf, len, &off, &f3, &n3)))
            return rc;
        if (n1 == sl && n2 == al && !memcmp(f1, svc, sl) && !memcmp(f2, acct, al)) {
            if (ent_off) *ent_off = start;
            if (ent_len) *ent_len = off - start;
            if (sec) *sec = f3;
            if (sec_len) *sec_len = n3;
            return 0;
        }
    }
    return -ENOENT;
}

/* Builds a new plaintext without (service, account) and, when secret != NULL,
 * with the new entry appended. The caller wipes and frees *out. */
static int kc_rewrite(const unsigned char *buf, size_t len, const char *svc, const char *acct,
                      const void *secret, size_t secret_len, unsigned char **out, size_t *out_len) {
    size_t eo = 0, el = 0, sl = strlen(svc), al = strlen(acct);
    int rc = kc_find(buf, len, svc, acct, &eo, &el, NULL, NULL);
    if (rc == -EBADMSG) return rc;
    if (rc == -ENOENT) { eo = len; el = 0; if (!secret) return -ENOENT; }
    if (sl > UINT32_MAX || al > UINT32_MAX || secret_len > UINT32_MAX) return -E2BIG;
    size_t add = secret ? 12 + sl + al + secret_len : 0;
    size_t n = len - el + add;
    unsigned char *p = malloc(n ? n : 1);
    if (!p) return -ENOMEM;
    if (eo) memcpy(p, buf, eo);
    if (len - eo - el) memcpy(p + eo, buf + eo + el, len - eo - el);
    if (secret) {
        unsigned char *w = p + len - el;
        w = kc_put32(w, (uint32_t)sl); memcpy(w, svc, sl); w += sl;
        w = kc_put32(w, (uint32_t)al); memcpy(w, acct, al); w += al;
        w = kc_put32(w, (uint32_t)secret_len);
        if (secret_len) memcpy(w, secret, secret_len);
    }
    *out = p; *out_len = n;
    return 0;
}

#endif
