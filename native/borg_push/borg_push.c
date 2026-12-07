/* borg_push.c - Borg Remote v2 pairing URI, push-wake envelope, provider JWTs (OpenSSL >= 3.0). */
#include "borg_push.h"

#include <limits.h>
#include <stdbool.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include <openssl/bio.h>
#include <openssl/bn.h>
#include <openssl/core_names.h>
#include <openssl/crypto.h>
#include <openssl/ec.h>
#include <openssl/err.h>
#include <openssl/evp.h>
#include <openssl/kdf.h>
#include <openssl/params.h>
#include <openssl/pem.h>
#include <openssl/rand.h>

#define PAIR_PREFIX_LEN (sizeof(BORG_PAIR_URI_PREFIX) - 1u)
#define PAIR_FIXED_LEN 92u
#define PAIR_TAG_LEN 4u
#define PAIR_MAX_BIN 672u
#define WAKE_NONCE_LEN 12u
#define WAKE_TAG_LEN 16u
#define WAKE_PT_LEN 43u
#define WAKE_HDR_LEN 17u
#define WAKE_INFO "borg-v2-push-wake-v1"
#define ES256_SIG_LEN 64u
#define FCM_MAX_LIFETIME 3600u

const char *borg_push_strerror(int code) {
    switch (code) {
    case BORG_PUSH_OK: return "ok";
    case BORG_PUSH_ERR_ARG: return "invalid argument";
    case BORG_PUSH_ERR_SUITE: return "unsupported cipher suite";
    case BORG_PUSH_ERR_AUTH: return "authentication failed";
    case BORG_PUSH_ERR_BUFFER: return "output buffer too small";
    case BORG_PUSH_ERR_FORMAT: return "malformed input";
    case BORG_PUSH_ERR_LIMIT: return "limit exceeded";
    case BORG_PUSH_ERR_NOMEM: return "out of memory";
    case BORG_PUSH_ERR_INTERNAL: return "internal crypto failure";
    default: return "unknown error";
    }
}

static size_t bounded_len(const char *s, size_t max) {
    size_t n = 0;
    while (n < max && s[n]) n++;
    return n;
}

static int ssl_fail(void) {
    ERR_clear_error();
    return BORG_PUSH_ERR_INTERNAL;
}

static void put_le16(uint8_t *p, uint16_t v) {
    p[0] = (uint8_t)v;
    p[1] = (uint8_t)(v >> 8);
}
static uint16_t get_le16(const uint8_t *p) { return (uint16_t)(p[0] | (p[1] << 8)); }
static void put_le64(uint8_t *p, uint64_t v) {
    for (int i = 0; i < 8; i++) p[i] = (uint8_t)(v >> (8 * i));
}
static uint64_t get_le64(const uint8_t *p) {
    uint64_t v = 0;
    for (int i = 7; i >= 0; i--) v = (v << 8) | p[i];
    return v;
}

/* Strict UTF-8 (no overlongs, surrogates or > U+10FFFF). allow_ctl = 0 also
 * rejects C0, DEL and C1 controls. NUL is always rejected. */
static bool utf8_ok(const uint8_t *s, size_t n, bool allow_ctl) {
    size_t i = 0;
    while (i < n) {
        uint8_t c = s[i];
        if (c < 0x80) {
            if (c == 0 || (!allow_ctl && (c < 0x20 || c == 0x7f))) return false;
            i++;
            continue;
        }
        size_t need;
        uint32_t cp, min;
        if ((c & 0xe0) == 0xc0) { need = 1; cp = c & 0x1fu; min = 0x80; }
        else if ((c & 0xf0) == 0xe0) { need = 2; cp = c & 0x0fu; min = 0x800; }
        else if ((c & 0xf8) == 0xf0) { need = 3; cp = c & 0x07u; min = 0x10000; }
        else return false;
        if (n - i - 1 < need) return false;
        for (size_t k = 1; k <= need; k++) {
            uint8_t d = s[i + k];
            if ((d & 0xc0) != 0x80) return false;
            cp = (cp << 6) | (d & 0x3fu);
        }
        if (cp < min || cp > 0x10ffff || (cp >= 0xd800 && cp <= 0xdfff)) return false;
        if (!allow_ctl && cp < 0xa0) return false;
        i += need + 1;
    }
    return true;
}

/* ------------------------------------------------------------ base64url */

static const char B64[] = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

size_t borg_b64url_encoded_len(size_t n) { return n / 3 * 4 + (n % 3 ? n % 3 + 1 : 0); }

static void b64_encode_raw(const uint8_t *in, size_t n, char *out) {
    size_t o = 0, i = 0;
    for (; i + 3 <= n; i += 3) {
        uint32_t v = (uint32_t)in[i] << 16 | (uint32_t)in[i + 1] << 8 | in[i + 2];
        out[o++] = B64[v >> 18];
        out[o++] = B64[(v >> 12) & 63];
        out[o++] = B64[(v >> 6) & 63];
        out[o++] = B64[v & 63];
    }
    if (n - i == 1) {
        uint32_t v = (uint32_t)in[i] << 16;
        out[o++] = B64[v >> 18];
        out[o++] = B64[(v >> 12) & 63];
    } else if (n - i == 2) {
        uint32_t v = (uint32_t)in[i] << 16 | (uint32_t)in[i + 1] << 8;
        out[o++] = B64[v >> 18];
        out[o++] = B64[(v >> 12) & 63];
        out[o++] = B64[(v >> 6) & 63];
    }
    out[o] = '\0';
}

int borg_b64url_encode(const uint8_t *in, size_t in_len, char *out, size_t cap, size_t *out_len) {
    if (!out_len || (!in && in_len) || in_len > SIZE_MAX / 2) return BORG_PUSH_ERR_ARG;
    size_t need = borg_b64url_encoded_len(in_len);
    *out_len = need;
    if (!out || cap < need + 1) return BORG_PUSH_ERR_BUFFER;
    b64_encode_raw(in, in_len, out);
    return BORG_PUSH_OK;
}

static int b64_val(char c) {
    if (c >= 'A' && c <= 'Z') return c - 'A';
    if (c >= 'a' && c <= 'z') return c - 'a' + 26;
    if (c >= '0' && c <= '9') return c - '0' + 52;
    if (c == '-') return 62;
    if (c == '_') return 63;
    return -1;
}

static size_t b64_decoded_len(size_t n) { return n / 4 * 3 + (n % 4 ? n % 4 - 1 : 0); }

int borg_b64url_decode(const char *in, size_t in_len, uint8_t *out, size_t cap, size_t *out_len) {
    if (!out_len || (!in && in_len)) return BORG_PUSH_ERR_ARG;
    *out_len = 0;
    if (in_len % 4 == 1) return BORG_PUSH_ERR_FORMAT;
    for (size_t i = 0; i < in_len; i++)
        if (b64_val(in[i]) < 0) return BORG_PUSH_ERR_FORMAT;
    size_t rem = in_len % 4;
    if (rem == 2 && (b64_val(in[in_len - 1]) & 0x0f)) return BORG_PUSH_ERR_FORMAT;
    if (rem == 3 && (b64_val(in[in_len - 1]) & 0x03)) return BORG_PUSH_ERR_FORMAT;
    size_t need = b64_decoded_len(in_len);
    *out_len = need;
    if ((!out && need) || cap < need) return BORG_PUSH_ERR_BUFFER;
    size_t o = 0, i = 0;
    for (; i + 4 <= in_len; i += 4) {
        uint32_t v = (uint32_t)b64_val(in[i]) << 18 | (uint32_t)b64_val(in[i + 1]) << 12 |
                     (uint32_t)b64_val(in[i + 2]) << 6 | (uint32_t)b64_val(in[i + 3]);
        out[o++] = (uint8_t)(v >> 16);
        out[o++] = (uint8_t)(v >> 8);
        out[o++] = (uint8_t)v;
    }
    if (rem >= 2) {
        uint32_t v = (uint32_t)b64_val(in[i]) << 18 | (uint32_t)b64_val(in[i + 1]) << 12;
        if (rem == 3) v |= (uint32_t)b64_val(in[i + 2]) << 6;
        out[o++] = (uint8_t)(v >> 16);
        if (rem == 3) out[o++] = (uint8_t)(v >> 8);
    }
    return BORG_PUSH_OK;
}

/* ------------------------------------------------------------ pairing URI */

typedef enum { FIELD_URL, FIELD_HINT, FIELD_LABEL } FieldKind;

static bool field_ok(const uint8_t *s, size_t n, FieldKind kind) {
    if (kind == FIELD_LABEL) return utf8_ok(s, n, false);
    for (size_t i = 0; i < n; i++) {
        uint8_t c = s[i];
        if (kind == FIELD_URL) {
            if (c < 0x21 || c > 0x7e) return false;
        } else if (!((c >= '0' && c <= '9') || (c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z') || c == '.' ||
                     c == ':' || c == '-' || c == '[' || c == ']')) {
            return false;
        }
    }
    return true;
}

typedef struct {
    size_t off; /* offsetof in BorgPairInfo */
    size_t size;
    FieldKind kind;
} PairField;

static const PairField PAIR_FIELDS[4] = {
    {offsetof(BorgPairInfo, relay_url), sizeof(((BorgPairInfo *)0)->relay_url), FIELD_URL},
    {offsetof(BorgPairInfo, lan_hint), sizeof(((BorgPairInfo *)0)->lan_hint), FIELD_HINT},
    {offsetof(BorgPairInfo, tailscale_hint), sizeof(((BorgPairInfo *)0)->tailscale_hint), FIELD_HINT},
    {offsetof(BorgPairInfo, host_label), sizeof(((BorgPairInfo *)0)->host_label), FIELD_LABEL},
};

static int pair_tag(const uint8_t *body, size_t len, uint8_t tag[PAIR_TAG_LEN]) {
    uint8_t md[32];
    if (EVP_Digest(body, len, md, NULL, EVP_sha256(), NULL) != 1) return ssl_fail();
    memcpy(tag, md, PAIR_TAG_LEN);
    return BORG_PUSH_OK;
}

static int suite_ok(uint16_t s) { return s == BORG_PUSH_SUITE_STANDARD || s == BORG_PUSH_SUITE_HIGH; }

int borg_pair_encode_uri(const BorgPairInfo *info, char *out, size_t cap, size_t *out_len) {
    if (!info || !out_len) return BORG_PUSH_ERR_ARG;
    if (info->version != BORG_PAIR_VERSION || info->expires_ms == 0) return BORG_PUSH_ERR_ARG;
    if (!suite_ok(info->suite)) return BORG_PUSH_ERR_SUITE;
    const char *base = (const char *)info;
    size_t lens[4], bin_len = PAIR_FIXED_LEN + PAIR_TAG_LEN;
    for (int i = 0; i < 4; i++) {
        const char *s = base + PAIR_FIELDS[i].off;
        lens[i] = bounded_len(s, PAIR_FIELDS[i].size);
        if (lens[i] == PAIR_FIELDS[i].size || !field_ok((const uint8_t *)s, lens[i], PAIR_FIELDS[i].kind))
            return BORG_PUSH_ERR_ARG;
        bin_len += 1 + lens[i];
    }
    size_t need = PAIR_PREFIX_LEN + borg_b64url_encoded_len(bin_len);
    *out_len = need;
    if (!out || cap < need + 1) return BORG_PUSH_ERR_BUFFER;

    uint8_t bin[PAIR_MAX_BIN];
    put_le16(bin, info->version);
    put_le16(bin + 2, info->suite);
    memcpy(bin + 4, info->host_id, 16);
    memcpy(bin + 20, info->root_pubkey_sha256, 32);
    memcpy(bin + 52, info->psk, 32);
    put_le64(bin + 84, info->expires_ms);
    size_t o = PAIR_FIXED_LEN;
    for (int i = 0; i < 4; i++) {
        bin[o++] = (uint8_t)lens[i];
        memcpy(bin + o, base + PAIR_FIELDS[i].off, lens[i]);
        o += lens[i];
    }
    int rc = pair_tag(bin, o, bin + o);
    if (rc == BORG_PUSH_OK) {
        memcpy(out, BORG_PAIR_URI_PREFIX, PAIR_PREFIX_LEN);
        b64_encode_raw(bin, o + PAIR_TAG_LEN, out + PAIR_PREFIX_LEN);
    }
    OPENSSL_cleanse(bin, sizeof bin);
    return rc;
}

static int pair_parse(const char *uri, size_t uri_len, BorgPairInfo *out, uint8_t *bin) {
    if (uri_len < BORG_PAIR_URI_MIN_LEN || uri_len > BORG_PAIR_URI_MAX_LEN) return BORG_PUSH_ERR_FORMAT;
    if (memcmp(uri, BORG_PAIR_URI_PREFIX, PAIR_PREFIX_LEN) != 0) return BORG_PUSH_ERR_FORMAT;
    size_t n = 0;
    int rc = borg_b64url_decode(uri + PAIR_PREFIX_LEN, uri_len - PAIR_PREFIX_LEN, bin, PAIR_MAX_BIN, &n);
    if (rc != BORG_PUSH_OK) return BORG_PUSH_ERR_FORMAT;
    if (n < PAIR_FIXED_LEN + 4 + PAIR_TAG_LEN) return BORG_PUSH_ERR_FORMAT;
    uint8_t tag[PAIR_TAG_LEN];
    if ((rc = pair_tag(bin, n - PAIR_TAG_LEN, tag)) != BORG_PUSH_OK) return rc;
    if (CRYPTO_memcmp(tag, bin + n - PAIR_TAG_LEN, PAIR_TAG_LEN) != 0) return BORG_PUSH_ERR_AUTH;
    size_t body = n - PAIR_TAG_LEN;

    out->version = get_le16(bin);
    if (out->version != BORG_PAIR_VERSION) return BORG_PUSH_ERR_FORMAT;
    out->suite = get_le16(bin + 2);
    if (!suite_ok(out->suite)) return BORG_PUSH_ERR_SUITE;
    memcpy(out->host_id, bin + 4, 16);
    memcpy(out->root_pubkey_sha256, bin + 20, 32);
    memcpy(out->psk, bin + 52, 32);
    out->expires_ms = get_le64(bin + 84);
    if (out->expires_ms == 0) return BORG_PUSH_ERR_FORMAT;
    size_t o = PAIR_FIXED_LEN;
    char *base = (char *)out;
    for (int i = 0; i < 4; i++) {
        if (o >= body) return BORG_PUSH_ERR_FORMAT;
        size_t len = bin[o++];
        if (len >= PAIR_FIELDS[i].size || len > body - o) return BORG_PUSH_ERR_FORMAT;
        if (!field_ok(bin + o, len, PAIR_FIELDS[i].kind)) return BORG_PUSH_ERR_FORMAT;
        memcpy(base + PAIR_FIELDS[i].off, bin + o, len);
        base[PAIR_FIELDS[i].off + len] = '\0';
        o += len;
    }
    return o == body ? BORG_PUSH_OK : BORG_PUSH_ERR_FORMAT;
}

int borg_pair_decode_uri(const char *uri, size_t uri_len, BorgPairInfo *out) {
    if (!out) return BORG_PUSH_ERR_ARG;
    OPENSSL_cleanse(out, sizeof *out);
    if (!uri) return BORG_PUSH_ERR_ARG;
    uint8_t bin[PAIR_MAX_BIN];
    int rc = pair_parse(uri, uri_len, out, bin);
    OPENSSL_cleanse(bin, sizeof bin);
    if (rc != BORG_PUSH_OK) OPENSSL_cleanse(out, sizeof *out);
    return rc;
}

void borg_pair_info_wipe(BorgPairInfo *info) {
    if (info) OPENSSL_cleanse(info, sizeof *info);
}

/* ------------------------------------------------------ push-wake envelope */

static int wake_key(const uint8_t *psk, const uint8_t *device_id, uint8_t key[32]) {
    EVP_KDF *kdf = EVP_KDF_fetch(NULL, "HKDF", NULL);
    if (!kdf) return ssl_fail();
    EVP_KDF_CTX *kctx = EVP_KDF_CTX_new(kdf);
    EVP_KDF_free(kdf);
    if (!kctx) return ssl_fail();
    OSSL_PARAM p[5];
    p[0] = OSSL_PARAM_construct_utf8_string(OSSL_KDF_PARAM_DIGEST, (char *)"SHA256", 0);
    p[1] = OSSL_PARAM_construct_octet_string(OSSL_KDF_PARAM_KEY, (void *)psk, BORG_PUSH_PSK_LEN);
    p[2] = OSSL_PARAM_construct_octet_string(OSSL_KDF_PARAM_SALT, (void *)device_id, BORG_PUSH_ID_LEN);
    p[3] = OSSL_PARAM_construct_octet_string(OSSL_KDF_PARAM_INFO, (void *)WAKE_INFO, sizeof(WAKE_INFO) - 1);
    p[4] = OSSL_PARAM_construct_end();
    int ok = EVP_KDF_derive(kctx, key, 32, p);
    EVP_KDF_CTX_free(kctx);
    return ok == 1 ? BORG_PUSH_OK : ssl_fail();
}

static bool wake_fields_ok(uint8_t kind, uint8_t priority, uint8_t reserved, uint64_t approval_id) {
    if (kind < BORG_WAKE_APPROVAL_NEEDED || kind > BORG_WAKE_PING) return false;
    if (priority > BORG_WAKE_PRIORITY_NORMAL || reserved != 0) return false;
    return (kind == BORG_WAKE_APPROVAL_NEEDED) == (approval_id != 0);
}

static void wake_aad(const uint8_t *device_id, const uint8_t *host_id, uint8_t aad[33]) {
    aad[0] = BORG_WAKE_VERSION;
    memcpy(aad + 1, device_id, 16);
    memcpy(aad + 17, host_id, 16);
}

int borg_push_seal_wake(const uint8_t psk[32], const uint8_t device_id[16], const BorgPushWakePayload *payload,
                        uint8_t *out, size_t cap, size_t *out_len) {
    if (!psk || !device_id || !payload || !out_len) return BORG_PUSH_ERR_ARG;
    if (payload->version != BORG_WAKE_VERSION ||
        !wake_fields_ok(payload->kind, payload->priority, payload->reserved, payload->approval_id))
        return BORG_PUSH_ERR_ARG;
    *out_len = BORG_WAKE_BLOB_LEN;
    if (!out || cap < BORG_WAKE_BLOB_LEN) return BORG_PUSH_ERR_BUFFER;

    uint8_t key[32], pt[WAKE_PT_LEN], aad[33];
    uint8_t *nonce = out + WAKE_HDR_LEN, *ct = nonce + WAKE_NONCE_LEN, *tag = ct + WAKE_PT_LEN;
    pt[0] = payload->kind;
    pt[1] = payload->priority;
    pt[2] = payload->reserved;
    memcpy(pt + 3, payload->session_id, 16);
    put_le64(pt + 19, payload->seq);
    put_le64(pt + 27, payload->approval_id);
    put_le64(pt + 35, payload->created_ms);
    wake_aad(device_id, payload->host_id, aad);

    int rc = wake_key(psk, device_id, key);
    EVP_CIPHER_CTX *ctx = NULL;
    if (rc == BORG_PUSH_OK && RAND_bytes(nonce, WAKE_NONCE_LEN) != 1) rc = ssl_fail();
    if (rc == BORG_PUSH_OK) {
        int l = 0;
        ctx = EVP_CIPHER_CTX_new();
        if (!ctx || EVP_EncryptInit_ex(ctx, EVP_chacha20_poly1305(), NULL, key, nonce) != 1 ||
            EVP_EncryptUpdate(ctx, NULL, &l, aad, (int)sizeof aad) != 1 ||
            EVP_EncryptUpdate(ctx, ct, &l, pt, (int)WAKE_PT_LEN) != 1 || l != (int)WAKE_PT_LEN ||
            EVP_EncryptFinal_ex(ctx, ct + l, &l) != 1 ||
            EVP_CIPHER_CTX_ctrl(ctx, EVP_CTRL_AEAD_GET_TAG, (int)WAKE_TAG_LEN, tag) != 1)
            rc = ssl_fail();
    }
    EVP_CIPHER_CTX_free(ctx);
    OPENSSL_cleanse(key, sizeof key);
    OPENSSL_cleanse(pt, sizeof pt);
    if (rc == BORG_PUSH_OK) {
        out[0] = BORG_WAKE_VERSION;
        memcpy(out + 1, payload->host_id, 16);
    } else {
        OPENSSL_cleanse(out, BORG_WAKE_BLOB_LEN);
    }
    return rc;
}

int borg_push_open_wake(const uint8_t psk[32], const uint8_t device_id[16], const uint8_t *blob, size_t blob_len,
                        BorgPushWakePayload *out) {
    if (!out) return BORG_PUSH_ERR_ARG;
    memset(out, 0, sizeof *out);
    if (!psk || !device_id || !blob) return BORG_PUSH_ERR_ARG;
    if (blob_len != BORG_WAKE_BLOB_LEN || blob[0] != BORG_WAKE_VERSION) return BORG_PUSH_ERR_FORMAT;

    const uint8_t *host_id = blob + 1, *nonce = blob + WAKE_HDR_LEN, *ct = nonce + WAKE_NONCE_LEN,
                  *tag = ct + WAKE_PT_LEN;
    uint8_t key[32], pt[WAKE_PT_LEN], aad[33];
    wake_aad(device_id, host_id, aad);
    int rc = wake_key(psk, device_id, key);
    EVP_CIPHER_CTX *ctx = NULL;
    if (rc == BORG_PUSH_OK) {
        int l = 0;
        ctx = EVP_CIPHER_CTX_new();
        if (!ctx || EVP_DecryptInit_ex(ctx, EVP_chacha20_poly1305(), NULL, key, nonce) != 1 ||
            EVP_CIPHER_CTX_ctrl(ctx, EVP_CTRL_AEAD_SET_TAG, (int)WAKE_TAG_LEN, (void *)tag) != 1 ||
            EVP_DecryptUpdate(ctx, NULL, &l, aad, (int)sizeof aad) != 1 ||
            EVP_DecryptUpdate(ctx, pt, &l, ct, (int)WAKE_PT_LEN) != 1 || l != (int)WAKE_PT_LEN) {
            rc = ssl_fail();
        } else if (EVP_DecryptFinal_ex(ctx, pt + l, &l) != 1) {
            ERR_clear_error();
            rc = BORG_PUSH_ERR_AUTH;
        }
    }
    EVP_CIPHER_CTX_free(ctx);
    OPENSSL_cleanse(key, sizeof key);
    if (rc == BORG_PUSH_OK) {
        uint64_t approval = get_le64(pt + 27);
        if (!wake_fields_ok(pt[0], pt[1], pt[2], approval)) {
            rc = BORG_PUSH_ERR_FORMAT;
        } else {
            out->version = BORG_WAKE_VERSION;
            out->kind = pt[0];
            out->priority = pt[1];
            out->reserved = pt[2];
            memcpy(out->host_id, host_id, 16);
            memcpy(out->session_id, pt + 3, 16);
            out->seq = get_le64(pt + 19);
            out->approval_id = approval;
            out->created_ms = get_le64(pt + 35);
        }
    }
    OPENSSL_cleanse(pt, sizeof pt);
    return rc;
}

/* ------------------------------------------------------ provider JWTs */

static int no_password(char *buf, int size, int rwflag, void *u) {
    (void)buf, (void)size, (void)rwflag, (void)u;
    return 0;
}

static EVP_PKEY *load_pem(const char *pem, size_t len, bool priv) {
    if (!pem || len == 0 || len > INT_MAX) return NULL;
    BIO *bio = BIO_new_mem_buf(pem, (int)len);
    if (!bio) return NULL;
    EVP_PKEY *k = priv ? PEM_read_bio_PrivateKey(bio, NULL, no_password, NULL)
                       : PEM_read_bio_PUBKEY(bio, NULL, no_password, NULL);
    BIO_free(bio);
    ERR_clear_error();
    return k;
}

static bool key_is_p256(EVP_PKEY *k) {
    char group[64];
    size_t glen = 0;
    if (!EVP_PKEY_is_a(k, "EC") || !EVP_PKEY_get_group_name(k, group, sizeof group, &glen)) {
        ERR_clear_error();
        return false;
    }
    return strcmp(group, "prime256v1") == 0 || strcmp(group, "P-256") == 0;
}

static bool key_is_rsa(EVP_PKEY *k) {
    int bits = EVP_PKEY_get_bits(k);
    return EVP_PKEY_is_a(k, "RSA") && bits >= 2048 && bits <= 8192;
}

/* Escaped JSON string body (without quotes) length, or 0 on invalid input. */
static size_t json_escaped_len(const char *s, size_t n) {
    size_t len = 0;
    for (size_t i = 0; i < n; i++) {
        unsigned char c = (unsigned char)s[i];
        len += c < 0x20 ? 6 : (c == '"' || c == '\\') ? 2 : 1;
    }
    return len;
}

static char *json_escape(const char *s, size_t n, char *o) {
    static const char hex[] = "0123456789abcdef";
    for (size_t i = 0; i < n; i++) {
        unsigned char c = (unsigned char)s[i];
        if (c < 0x20) {
            memcpy(o, "\\u00", 4);
            o[4] = hex[c >> 4];
            o[5] = hex[c & 15];
            o += 6;
        } else if (c == '"' || c == '\\') {
            *o++ = '\\';
            *o++ = (char)c;
        } else {
            *o++ = (char)c;
        }
    }
    return o;
}

typedef struct {
    const char *key;  /* JSON member name */
    const char *str;  /* string value, or NULL for a number */
    uint64_t num;
} JsonMember;

/* Builds {"k":"v",...} into a malloc'd buffer. */
static int json_object(const JsonMember *m, size_t count, char **out, size_t *out_len) {
    size_t total = 2, lens[8];
    for (size_t i = 0; i < count; i++) {
        total += strlen(m[i].key) + 3 + (i ? 1 : 0);
        if (m[i].str) {
            lens[i] = bounded_len(m[i].str, BORG_JWT_MAX_FIELD + 1);
            if (lens[i] > BORG_JWT_MAX_FIELD) return BORG_PUSH_ERR_LIMIT;
            if (!utf8_ok((const uint8_t *)m[i].str, lens[i], true)) return BORG_PUSH_ERR_ARG;
            total += json_escaped_len(m[i].str, lens[i]) + 2;
        } else {
            total += 20;
        }
    }
    char *buf = malloc(total + 1), *o = buf;
    if (!buf) return BORG_PUSH_ERR_NOMEM;
    *o++ = '{';
    for (size_t i = 0; i < count; i++) {
        if (i) *o++ = ',';
        o += sprintf(o, "\"%s\":", m[i].key);
        if (m[i].str) {
            *o++ = '"';
            o = json_escape(m[i].str, lens[i], o);
            *o++ = '"';
        } else {
            o += sprintf(o, "%llu", (unsigned long long)m[i].num);
        }
    }
    *o++ = '}';
    *o = '\0';
    *out = buf;
    *out_len = (size_t)(o - buf);
    return BORG_PUSH_OK;
}

/* DER ECDSA-Sig-Value -> fixed 64-byte big-endian r || s. */
static int ecdsa_der_to_raw(const uint8_t *der, size_t der_len, uint8_t raw[ES256_SIG_LEN]) {
    const unsigned char *p = der;
    ECDSA_SIG *sig = d2i_ECDSA_SIG(NULL, &p, (long)der_len);
    if (!sig) return ssl_fail();
    const BIGNUM *r = NULL, *s = NULL;
    ECDSA_SIG_get0(sig, &r, &s);
    int rc = (p == der + der_len && BN_bn2binpad(r, raw, 32) == 32 && BN_bn2binpad(s, raw + 32, 32) == 32)
                 ? BORG_PUSH_OK
                 : ssl_fail();
    ECDSA_SIG_free(sig);
    return rc;
}

static int ecdsa_raw_to_der(const uint8_t raw[ES256_SIG_LEN], uint8_t **der, size_t *der_len) {
    ECDSA_SIG *sig = ECDSA_SIG_new();
    BIGNUM *r = BN_bin2bn(raw, 32, NULL), *s = BN_bin2bn(raw + 32, 32, NULL);
    if (!sig || !r || !s || ECDSA_SIG_set0(sig, r, s) != 1) {
        ECDSA_SIG_free(sig);
        BN_free(r);
        BN_free(s);
        return ssl_fail();
    }
    unsigned char *buf = NULL;
    int len = i2d_ECDSA_SIG(sig, &buf);
    ECDSA_SIG_free(sig);
    if (len <= 0) return ssl_fail();
    *der = buf;
    *der_len = (size_t)len;
    return BORG_PUSH_OK;
}

static int jwt_sign(EVP_PKEY *key, bool es256, const JsonMember *hdr, size_t nh, const JsonMember *claims,
                    size_t nc, char *out, size_t cap, size_t *out_len) {
    char *hj = NULL, *cj = NULL, *input = NULL;
    uint8_t *sig = NULL;
    size_t hl = 0, cl = 0, sig_len = 0;
    EVP_MD_CTX *md = NULL;
    int rc = json_object(hdr, nh, &hj, &hl);
    if (rc == BORG_PUSH_OK) rc = json_object(claims, nc, &cj, &cl);
    if (rc != BORG_PUSH_OK) goto done;

    size_t raw_sig_len = es256 ? ES256_SIG_LEN : (size_t)EVP_PKEY_get_size(key);
    size_t in_len = borg_b64url_encoded_len(hl) + 1 + borg_b64url_encoded_len(cl);
    size_t need = in_len + 1 + borg_b64url_encoded_len(raw_sig_len);
    *out_len = need;
    if (need > BORG_JWT_MAX_LEN) { rc = BORG_PUSH_ERR_LIMIT; goto done; }
    if (!out || cap < need + 1) { rc = BORG_PUSH_ERR_BUFFER; goto done; }

    input = malloc(in_len + 1);
    if (!input) { rc = BORG_PUSH_ERR_NOMEM; goto done; }
    b64_encode_raw((const uint8_t *)hj, hl, input);
    size_t o = borg_b64url_encoded_len(hl);
    input[o++] = '.';
    b64_encode_raw((const uint8_t *)cj, cl, input + o);

    md = EVP_MD_CTX_new();
    if (!md || EVP_DigestSignInit(md, NULL, EVP_sha256(), NULL, key) != 1 ||
        EVP_DigestSign(md, NULL, &sig_len, (const uint8_t *)input, in_len) != 1) {
        rc = ssl_fail();
        goto done;
    }
    if (!(sig = malloc(sig_len))) { rc = BORG_PUSH_ERR_NOMEM; goto done; }
    if (EVP_DigestSign(md, sig, &sig_len, (const uint8_t *)input, in_len) != 1) { rc = ssl_fail(); goto done; }
    uint8_t raw[ES256_SIG_LEN];
    const uint8_t *final_sig = sig;
    if (es256) {
        if ((rc = ecdsa_der_to_raw(sig, sig_len, raw)) != BORG_PUSH_OK) goto done;
        final_sig = raw;
        sig_len = ES256_SIG_LEN;
    }
    if (sig_len != raw_sig_len) { rc = BORG_PUSH_ERR_INTERNAL; goto done; }
    memcpy(out, input, in_len);
    out[in_len] = '.';
    b64_encode_raw(final_sig, sig_len, out + in_len + 1);
done:
    EVP_MD_CTX_free(md);
    free(sig);
    free(input);
    free(hj);
    free(cj);
    return rc;
}

static bool str_arg_ok(const char *s) { return s && *s; }

int borg_jwt_sign_apns_es256(const char *p8_pem, size_t pem_len, const char *team_id, const char *key_id,
                             uint64_t iat_sec, char *jwt_out, size_t cap, size_t *out_len) {
    if (!out_len || !str_arg_ok(team_id) || !str_arg_ok(key_id) || iat_sec == 0) return BORG_PUSH_ERR_ARG;
    EVP_PKEY *key = load_pem(p8_pem, pem_len, true);
    if (!key) return BORG_PUSH_ERR_FORMAT;
    int rc = BORG_PUSH_ERR_ARG;
    if (key_is_p256(key)) {
        const JsonMember hdr[] = {{"alg", "ES256", 0}, {"kid", key_id, 0}};
        const JsonMember claims[] = {{"iss", team_id, 0}, {"iat", NULL, iat_sec}};
        rc = jwt_sign(key, true, hdr, 2, claims, 2, jwt_out, cap, out_len);
    }
    EVP_PKEY_free(key);
    return rc;
}

int borg_jwt_sign_fcm_rs256(const char *rsa_pem, size_t pem_len, const char *client_email, const char *token_uri,
                            const char *scope, uint64_t iat_sec, uint64_t exp_sec, char *jwt_out, size_t cap,
                            size_t *out_len) {
    if (!out_len || !str_arg_ok(client_email) || !str_arg_ok(token_uri) || !str_arg_ok(scope) || iat_sec == 0 ||
        exp_sec <= iat_sec || exp_sec - iat_sec > FCM_MAX_LIFETIME)
        return BORG_PUSH_ERR_ARG;
    EVP_PKEY *key = load_pem(rsa_pem, pem_len, true);
    if (!key) return BORG_PUSH_ERR_FORMAT;
    int rc = BORG_PUSH_ERR_ARG;
    if (key_is_rsa(key)) {
        const JsonMember hdr[] = {{"alg", "RS256", 0}, {"typ", "JWT", 0}};
        const JsonMember claims[] = {{"iss", client_email, 0},
                                     {"scope", scope, 0},
                                     {"aud", token_uri, 0},
                                     {"iat", NULL, iat_sec},
                                     {"exp", NULL, exp_sec}};
        rc = jwt_sign(key, false, hdr, 2, claims, 5, jwt_out, cap, out_len);
    }
    EVP_PKEY_free(key);
    return rc;
}

static int jwt_verify(const char *pub_pem, size_t pem_len, const char *jwt, size_t jwt_len, bool es256) {
    if (!jwt) return BORG_PUSH_ERR_ARG;
    if (jwt_len > BORG_JWT_MAX_LEN) return BORG_PUSH_ERR_LIMIT;
    const char *d1 = memchr(jwt, '.', jwt_len);
    if (!d1) return BORG_PUSH_ERR_FORMAT;
    const char *d2 = memchr(d1 + 1, '.', jwt_len - (size_t)(d1 + 1 - jwt));
    if (!d2 || d1 == jwt || d2 == d1 + 1 || memchr(d2 + 1, '.', jwt_len - (size_t)(d2 + 1 - jwt)))
        return BORG_PUSH_ERR_FORMAT;
    size_t hlen = (size_t)(d1 - jwt), clen = (size_t)(d2 - d1 - 1), slen = jwt_len - (size_t)(d2 + 1 - jwt);
    const char *want = es256 ? "{\"alg\":\"ES256\"" : "{\"alg\":\"RS256\"";
    uint8_t hdr[BORG_JWT_MAX_LEN], sig[BORG_JWT_MAX_LEN];
    size_t n = 0, sig_len = 0;
    if (borg_b64url_decode(jwt, hlen, hdr, sizeof hdr, &n) != BORG_PUSH_OK || n < strlen(want) ||
        memcmp(hdr, want, strlen(want)) != 0 || borg_b64url_decode(d1 + 1, clen, NULL, 0, &n) == BORG_PUSH_ERR_FORMAT ||
        borg_b64url_decode(d2 + 1, slen, sig, sizeof sig, &sig_len) != BORG_PUSH_OK)
        return BORG_PUSH_ERR_FORMAT;

    EVP_PKEY *key = load_pem(pub_pem, pem_len, false);
    if (!key) return BORG_PUSH_ERR_FORMAT;
    int rc = BORG_PUSH_OK;
    uint8_t *der = NULL;
    size_t der_len = 0;
    if (es256 ? !key_is_p256(key) : !key_is_rsa(key)) {
        rc = BORG_PUSH_ERR_ARG;
    } else if (es256) {
        rc = sig_len == ES256_SIG_LEN ? ecdsa_raw_to_der(sig, &der, &der_len) : BORG_PUSH_ERR_AUTH;
    } else if (sig_len != (size_t)EVP_PKEY_get_size(key)) {
        rc = BORG_PUSH_ERR_AUTH;
    }
    if (rc == BORG_PUSH_OK) {
        EVP_MD_CTX *md = EVP_MD_CTX_new();
        if (!md || EVP_DigestVerifyInit(md, NULL, EVP_sha256(), NULL, key) != 1) {
            rc = ssl_fail();
        } else if (EVP_DigestVerify(md, es256 ? der : sig, es256 ? der_len : sig_len, (const uint8_t *)jwt,
                                    (size_t)(d2 - jwt)) != 1) {
            ERR_clear_error();
            rc = BORG_PUSH_ERR_AUTH;
        }
        EVP_MD_CTX_free(md);
    }
    OPENSSL_free(der);
    EVP_PKEY_free(key);
    return rc;
}

int borg_jwt_verify_es256(const char *pub_pem, size_t pem_len, const char *jwt, size_t jwt_len) {
    return jwt_verify(pub_pem, pem_len, jwt, jwt_len, true);
}

int borg_jwt_verify_rs256(const char *pub_pem, size_t pem_len, const char *jwt, size_t jwt_len) {
    return jwt_verify(pub_pem, pem_len, jwt, jwt_len, false);
}
