/* borg_crypto.c - Borg Remote v2 hybrid PQC + framed AEAD (OpenSSL >= 3.5, zstd). */
#include "borg_crypto.h"

#include <limits.h>
#include <stdbool.h>
#include <stdlib.h>
#include <string.h>

#include <openssl/core_names.h>
#include <openssl/crypto.h>
#include <openssl/err.h>
#include <openssl/evp.h>
#include <openssl/kdf.h>
#include <openssl/params.h>
#include <openssl/rand.h>
#include <zstd.h>

#if OPENSSL_VERSION_NUMBER >= 0x30500000L && !defined(OPENSSL_NO_HPKE) && !defined(OPENSSL_NO_ECX)
#include <openssl/hpke.h>
#define BORG_HAS_HPKE 1
#endif

/* Older 3.x headers lack this parameter name used by the identity code. */
#ifndef OSSL_PKEY_PARAM_ML_DSA_SEED
#define OSSL_PKEY_PARAM_ML_DSA_SEED "seed"
#endif

#define ED_PUB_LEN 32u
#define ED_SIG_LEN 64u
#define ED_SEED_LEN 32u
#define MLDSA_SEED_LEN 32u
#define SLH_PRIV_LEN 64u
#define HASH_LEN 32u
#define NONCE_LEN 32u
#define FRAME_FLAG_KEY_UPDATE 0x04u
#define FRAME_USER_FLAGS (BORG_FRAME_FLAG_ZSTD | BORG_FRAME_FLAG_FIN)
#define EPOCH_HARD_FRAMES (1ull << 32)
#define ZSTD_WINDOW_LOG_MAX 23
#define ROOT_CERT_LABEL "borg-v2-root-cert"
#define DPOP_LABEL "borg-v2-dpop"
#define DPOP_BODY_LEN 68u

/* ------------------------------------------------------------------ utils */

const char *borg_crypto_strerror(int code) {
    switch (code) {
    case BORG_CRYPTO_OK: return "ok";
    case BORG_CRYPTO_ERR_ARG: return "invalid argument";
    case BORG_CRYPTO_ERR_SUITE: return "unsupported or mismatched cipher suite";
    case BORG_CRYPTO_ERR_STATE: return "invalid handshake state";
    case BORG_CRYPTO_ERR_AUTH: return "authentication failed";
    case BORG_CRYPTO_ERR_REPLAY: return "replay detected";
    case BORG_CRYPTO_ERR_SEQ_GAP: return "sequence gap";
    case BORG_CRYPTO_ERR_BUFFER: return "output buffer too small";
    case BORG_CRYPTO_ERR_FORMAT: return "malformed input";
    case BORG_CRYPTO_ERR_LIMIT: return "limit exceeded";
    case BORG_CRYPTO_ERR_EXPIRED: return "token expired";
    case BORG_CRYPTO_ERR_SKEW: return "token issued in the future";
    case BORG_CRYPTO_ERR_NOMEM: return "out of memory";
    case BORG_CRYPTO_ERR_INTERNAL: return "internal crypto failure";
    default: return "unknown error";
    }
}

const char *borg_crypto_version(void) { return "borg_crypto 1.0.0"; }

int borg_suite_is_supported(uint16_t suite) { return suite == BORG_SUITE_STANDARD || suite == BORG_SUITE_HIGH; }

typedef struct {
    const char *kem;
    const char *pq_sig;
    size_t kem_pub_len, kem_ct_len, pq_pub_len, pq_sig_len;
} SuiteParams;

static const SuiteParams SUITE_STANDARD_PARAMS = {"X25519MLKEM768", "ML-DSA-65", 1216, 1120, 1952, 3309};
static const SuiteParams SUITE_HIGH_PARAMS = {"X448MLKEM1024", "ML-DSA-87", 1624, 1624, 2592, 4627};

static const SuiteParams *suite_params(uint16_t suite) {
    if (suite == BORG_SUITE_STANDARD) return &SUITE_STANDARD_PARAMS;
    if (suite == BORG_SUITE_HIGH) return &SUITE_HIGH_PARAMS;
    return NULL;
}

static int ssl_fail(void) {
    ERR_clear_error();
    return BORG_CRYPTO_ERR_INTERNAL;
}

static int need_buffer(size_t need, size_t cap, uint8_t *out, size_t *out_len) {
    if (!out_len) return BORG_CRYPTO_ERR_ARG;
    *out_len = need;
    if (!out || cap < need) return BORG_CRYPTO_ERR_BUFFER;
    return BORG_CRYPTO_OK;
}

static void put_le16(uint8_t *p, uint16_t v) {
    p[0] = (uint8_t)v;
    p[1] = (uint8_t)(v >> 8);
}
static uint16_t get_le16(const uint8_t *p) { return (uint16_t)(p[0] | (p[1] << 8)); }
static void put_le32(uint8_t *p, uint32_t v) {
    for (int i = 0; i < 4; i++) p[i] = (uint8_t)(v >> (8 * i));
}
static void put_le64(uint8_t *p, uint64_t v) {
    for (int i = 0; i < 8; i++) p[i] = (uint8_t)(v >> (8 * i));
}
static uint64_t get_le64(const uint8_t *p) {
    uint64_t v = 0;
    for (int i = 0; i < 8; i++) v |= (uint64_t)p[i] << (8 * i);
    return v;
}
static uint64_t sat_add(uint64_t a, uint64_t b) { return a > UINT64_MAX - b ? UINT64_MAX : a + b; }

void borg_crypto_cleanse(uint8_t *data, size_t len) {
    if (len) OPENSSL_cleanse(data, len);
}

int borg_random_bytes(uint8_t *out, size_t len) {
    if (!out && len) return BORG_CRYPTO_ERR_ARG;
    while (len > 0) {
        int chunk = len > (1u << 30) ? (1 << 30) : (int)len;
        if (RAND_bytes(out, chunk) != 1) return ssl_fail();
        out += chunk;
        len -= (size_t)chunk;
    }
    return BORG_CRYPTO_OK;
}

int borg_psk_generate(uint8_t *out) { return out ? borg_random_bytes(out, BORG_PSK_LEN) : BORG_CRYPTO_ERR_ARG; }

/* ----------------------------------------- Borg Connect invitation box */

#ifdef BORG_HAS_HPKE
static const OSSL_HPKE_SUITE BOX_SUITE = {
    OSSL_HPKE_KEM_ID_X25519, OSSL_HPKE_KDF_ID_HKDF_SHA256, OSSL_HPKE_AEAD_ID_CHACHA_POLY1305
};
static const uint8_t BOX_INFO[] = "borg-connect-invite-v1";
#endif

int borg_connect_box_keypair(uint8_t *pub, size_t pub_len, uint8_t *priv, size_t priv_len) {
    if (!pub || !priv || pub == priv || pub_len != BORG_CONNECT_BOX_KEY_LEN || priv_len != BORG_CONNECT_BOX_KEY_LEN)
        return BORG_CRYPTO_ERR_ARG;
#ifdef BORG_HAS_HPKE
    EVP_PKEY *key = NULL;
    bool ok = OSSL_HPKE_keygen(BOX_SUITE, pub, &pub_len, &key, NULL, 0, NULL, NULL) == 1 &&
              pub_len == BORG_CONNECT_BOX_KEY_LEN && EVP_PKEY_get_raw_private_key(key, priv, &priv_len) == 1 &&
              priv_len == BORG_CONNECT_BOX_KEY_LEN;
    EVP_PKEY_free(key);
    if (!ok) OPENSSL_cleanse(priv, BORG_CONNECT_BOX_KEY_LEN);
    return ok ? BORG_CRYPTO_OK : ssl_fail();
#else
    return BORG_CRYPTO_ERR_SUITE;
#endif
}

int borg_connect_box_seal(const uint8_t *pub, size_t pub_len, const uint8_t *aad, size_t aad_len,
                          const uint8_t *clear, size_t clear_len, uint8_t *box, size_t box_cap, size_t *box_len) {
    if (!pub || pub_len != BORG_CONNECT_BOX_KEY_LEN || (!aad && aad_len) || (!clear && clear_len))
        return BORG_CRYPTO_ERR_ARG;
    if (clear_len > BORG_CONNECT_BOX_MAX_CLEAR || aad_len > INT_MAX) return BORG_CRYPTO_ERR_LIMIT;
    int rc = need_buffer(clear_len + BORG_CONNECT_BOX_OVERHEAD, box_cap, box, box_len);
    if (rc) return rc;
#ifdef BORG_HAS_HPKE
    OSSL_HPKE_CTX *ctx = OSSL_HPKE_CTX_new(OSSL_HPKE_MODE_BASE, BOX_SUITE, OSSL_HPKE_ROLE_SENDER, NULL, NULL);
    size_t enc_len = BORG_CONNECT_BOX_KEY_LEN, ct_len = *box_len - enc_len;
    bool ok = ctx && OSSL_HPKE_encap(ctx, box, &enc_len, pub, pub_len, BOX_INFO, sizeof BOX_INFO - 1) == 1 &&
              enc_len == BORG_CONNECT_BOX_KEY_LEN &&
              OSSL_HPKE_seal(ctx, box + enc_len, &ct_len, aad, aad_len, clear, clear_len) == 1 &&
              enc_len + ct_len == *box_len;
    OSSL_HPKE_CTX_free(ctx);
    if (!ok) *box_len = 0;
    return ok ? BORG_CRYPTO_OK : ssl_fail();
#else
    return BORG_CRYPTO_ERR_SUITE;
#endif
}

int borg_connect_box_open(const uint8_t *priv, size_t priv_len, const uint8_t *aad, size_t aad_len,
                          const uint8_t *box, size_t box_len, uint8_t *clear, size_t clear_cap, size_t *clear_len) {
    if (!priv || priv_len != BORG_CONNECT_BOX_KEY_LEN || (!aad && aad_len) || !box || !clear_len)
        return BORG_CRYPTO_ERR_ARG;
    if (box_len < BORG_CONNECT_BOX_OVERHEAD) return BORG_CRYPTO_ERR_FORMAT;
    size_t len = box_len - BORG_CONNECT_BOX_OVERHEAD;
    if (len > BORG_CONNECT_BOX_MAX_CLEAR || aad_len > INT_MAX) return BORG_CRYPTO_ERR_LIMIT;
    int rc = need_buffer(len, clear_cap, clear, clear_len);
    if (rc && len) return rc;
#ifdef BORG_HAS_HPKE
    EVP_PKEY *key = EVP_PKEY_new_raw_private_key_ex(NULL, "X25519", NULL, priv, priv_len);
    OSSL_HPKE_CTX *ctx = OSSL_HPKE_CTX_new(OSSL_HPKE_MODE_BASE, BOX_SUITE, OSSL_HPKE_ROLE_RECEIVER, NULL, NULL);
    uint8_t empty;
    uint8_t *out = len ? clear : &empty;
    size_t enc_len = BORG_CONNECT_BOX_KEY_LEN;
    bool ok = key && ctx && OSSL_HPKE_decap(ctx, box, enc_len, key, BOX_INFO, sizeof BOX_INFO - 1) == 1 &&
              OSSL_HPKE_open(ctx, out, clear_len, aad, aad_len, box + enc_len, box_len - enc_len) == 1 &&
              *clear_len == len;
    OSSL_HPKE_CTX_free(ctx);
    EVP_PKEY_free(key);
    if (!ok) {
        if (len) OPENSSL_cleanse(clear, len);
        *clear_len = 0;
        ERR_clear_error();
        return BORG_CRYPTO_ERR_AUTH;
    }
    return BORG_CRYPTO_OK;
#else
    return BORG_CRYPTO_ERR_SUITE;
#endif
}

/* ------------------------------------------------------ OpenSSL helpers */

static EVP_PKEY *keygen(const char *alg) {
    EVP_PKEY *k = EVP_PKEY_Q_keygen(NULL, NULL, alg);
    if (!k) ERR_clear_error();
    return k;
}

static EVP_PKEY *raw_pub(const char *alg, const uint8_t *pub, size_t len) {
    EVP_PKEY *k = EVP_PKEY_new_raw_public_key_ex(NULL, alg, NULL, pub, len);
    if (!k) ERR_clear_error();
    return k;
}

static int get_raw_pub(const EVP_PKEY *k, uint8_t *out, size_t want) {
    size_t len = want;
    if (EVP_PKEY_get_raw_public_key(k, out, &len) != 1 || len != want) return ssl_fail();
    return BORG_CRYPTO_OK;
}

static EVP_PKEY *mldsa_from_seed(const char *alg, const uint8_t *seed) {
    EVP_PKEY *k = NULL;
    EVP_PKEY_CTX *ctx = EVP_PKEY_CTX_new_from_name(NULL, alg, NULL);
    OSSL_PARAM params[2];
    params[0] = OSSL_PARAM_construct_octet_string(OSSL_PKEY_PARAM_ML_DSA_SEED, (void *)seed, MLDSA_SEED_LEN);
    params[1] = OSSL_PARAM_construct_end();
    if (!ctx || EVP_PKEY_fromdata_init(ctx) != 1 || EVP_PKEY_fromdata(ctx, &k, EVP_PKEY_KEYPAIR, params) != 1) {
        EVP_PKEY_free(k);
        k = NULL;
        ERR_clear_error();
    }
    EVP_PKEY_CTX_free(ctx);
    return k;
}

/* Signs msg = prefix || body (prefix may be NULL). */
static int sign2(EVP_PKEY *key, const void *prefix, size_t prefix_len, const uint8_t *body, size_t body_len,
                 uint8_t *sig, size_t expect_len) {
    uint8_t stackbuf[256];
    uint8_t *msg = stackbuf;
    size_t len = prefix_len + body_len;
    if (len > sizeof(stackbuf) && !(msg = malloc(len))) return BORG_CRYPTO_ERR_NOMEM;
    if (prefix_len) memcpy(msg, prefix, prefix_len);
    memcpy(msg + prefix_len, body, body_len);
    int rc = BORG_CRYPTO_OK;
    size_t slen = expect_len;
    EVP_MD_CTX *m = EVP_MD_CTX_new();
    if (!m || EVP_DigestSignInit_ex(m, NULL, NULL, NULL, NULL, key, NULL) != 1 ||
        EVP_DigestSign(m, sig, &slen, msg, len) != 1 || slen != expect_len)
        rc = ssl_fail();
    EVP_MD_CTX_free(m);
    if (msg != stackbuf) free(msg);
    return rc;
}

static bool verify2(EVP_PKEY *key, const void *prefix, size_t prefix_len, const uint8_t *body, size_t body_len,
                    const uint8_t *sig, size_t sig_len) {
    uint8_t stackbuf[256];
    uint8_t *msg = stackbuf;
    size_t len = prefix_len + body_len;
    if (len > sizeof(stackbuf) && !(msg = malloc(len))) return false;
    if (prefix_len) memcpy(msg, prefix, prefix_len);
    memcpy(msg + prefix_len, body, body_len);
    int ok = 0;
    EVP_MD_CTX *m = EVP_MD_CTX_new();
    if (m && EVP_DigestVerifyInit_ex(m, NULL, NULL, NULL, NULL, key, NULL) == 1)
        ok = EVP_DigestVerify(m, sig, sig_len, msg, len);
    EVP_MD_CTX_free(m);
    if (msg != stackbuf) free(msg);
    ERR_clear_error();
    return ok == 1;
}

typedef struct {
    EVP_MD_CTX *m;
} Hash;

static int hash_begin(Hash *h, const char *label) {
    h->m = EVP_MD_CTX_new();
    if (!h->m || EVP_DigestInit_ex(h->m, EVP_sha256(), NULL) != 1 ||
        EVP_DigestUpdate(h->m, label, strlen(label) + 1) != 1) {
        EVP_MD_CTX_free(h->m);
        h->m = NULL;
        return ssl_fail();
    }
    return BORG_CRYPTO_OK;
}
static void hash_add(Hash *h, const void *d, size_t n) {
    if (h->m && EVP_DigestUpdate(h->m, d, n) != 1) {
        EVP_MD_CTX_free(h->m);
        h->m = NULL;
    }
}
static int hash_end(Hash *h, uint8_t out[HASH_LEN]) {
    unsigned int len = HASH_LEN;
    int ok = h->m && EVP_DigestFinal_ex(h->m, out, &len) == 1 && len == HASH_LEN;
    EVP_MD_CTX_free(h->m);
    h->m = NULL;
    return ok ? BORG_CRYPTO_OK : ssl_fail();
}

static int hkdf(int mode, const uint8_t *key, size_t key_len, const uint8_t *salt, size_t salt_len,
                const uint8_t *info, size_t info_len, uint8_t *out, size_t out_len) {
    EVP_KDF *kdf = EVP_KDF_fetch(NULL, "HKDF", NULL);
    EVP_KDF_CTX *kctx = kdf ? EVP_KDF_CTX_new(kdf) : NULL;
    OSSL_PARAM p[6], *q = p;
    *q++ = OSSL_PARAM_construct_utf8_string(OSSL_KDF_PARAM_DIGEST, (char *)"SHA256", 0);
    *q++ = OSSL_PARAM_construct_int(OSSL_KDF_PARAM_MODE, &mode);
    *q++ = OSSL_PARAM_construct_octet_string(OSSL_KDF_PARAM_KEY, (void *)key, key_len);
    if (salt) *q++ = OSSL_PARAM_construct_octet_string(OSSL_KDF_PARAM_SALT, (void *)salt, salt_len);
    if (info) *q++ = OSSL_PARAM_construct_octet_string(OSSL_KDF_PARAM_INFO, (void *)info, info_len);
    *q = OSSL_PARAM_construct_end();
    int ok = kctx && EVP_KDF_derive(kctx, out, out_len, p) == 1;
    EVP_KDF_CTX_free(kctx);
    EVP_KDF_free(kdf);
    return ok ? BORG_CRYPTO_OK : ssl_fail();
}

/* HKDF-Expand(prk, label || ctx) -> 32 bytes */
static int expand(const uint8_t prk[HASH_LEN], const char *label, const uint8_t *ctx, size_t ctx_len,
                  uint8_t out[HASH_LEN]) {
    uint8_t info[96];
    size_t ll = strlen(label);
    if (ll + ctx_len > sizeof(info)) return BORG_CRYPTO_ERR_INTERNAL;
    memcpy(info, label, ll);
    if (ctx_len) memcpy(info + ll, ctx, ctx_len);
    return hkdf(EVP_KDF_HKDF_MODE_EXPAND_ONLY, prk, HASH_LEN, NULL, 0, info, ll + ctx_len, out, HASH_LEN);
}

static int hmac_sha256(const uint8_t key[HASH_LEN], const uint8_t *data, size_t len, uint8_t out[HASH_LEN]) {
    size_t olen = 0;
    if (!EVP_Q_mac(NULL, "HMAC", NULL, "SHA256", NULL, key, HASH_LEN, data, len, out, HASH_LEN, &olen) ||
        olen != HASH_LEN)
        return ssl_fail();
    return BORG_CRYPTO_OK;
}

/* --------------------------------------------------------------- identity */

struct BorgIdentity {
    uint16_t suite;
    bool has_private;
    uint8_t device_id[BORG_DEVICE_ID_LEN];
    EVP_PKEY *ed;
    EVP_PKEY *pq;
    uint8_t ed_pub[ED_PUB_LEN];
    uint8_t pq_pub[2592];
};

static const uint8_t ID_PUB_MAGIC[4] = {'B', 'G', 'I', 'P'};
static const uint8_t ID_PRIV_MAGIC[4] = {'B', 'G', 'I', 'S'};
static const uint8_t ROOT_PRIV_MAGIC[4] = {'B', 'G', 'R', 'S'};
#define SER_HDR_LEN 8u

void borg_identity_free(BorgIdentity *id) {
    if (!id) return;
    EVP_PKEY_free(id->ed);
    EVP_PKEY_free(id->pq);
    OPENSSL_cleanse(id, sizeof(*id));
    free(id);
}

static int identity_fill_pubs(BorgIdentity *id) {
    const SuiteParams *sp = suite_params(id->suite);
    int rc = get_raw_pub(id->ed, id->ed_pub, ED_PUB_LEN);
    return rc ? rc : get_raw_pub(id->pq, id->pq_pub, sp->pq_pub_len);
}

int borg_identity_generate(uint16_t suite, const uint8_t *device_id, BorgIdentity **out) {
    if (!out) return BORG_CRYPTO_ERR_ARG;
    *out = NULL;
    const SuiteParams *sp = suite_params(suite);
    if (!sp) return BORG_CRYPTO_ERR_SUITE;
    BorgIdentity *id = calloc(1, sizeof(*id));
    if (!id) return BORG_CRYPTO_ERR_NOMEM;
    id->suite = suite;
    id->has_private = true;
    int rc = device_id ? (memcpy(id->device_id, device_id, BORG_DEVICE_ID_LEN), BORG_CRYPTO_OK)
                       : borg_random_bytes(id->device_id, BORG_DEVICE_ID_LEN);
    if (!rc) {
        id->ed = keygen("ED25519");
        id->pq = keygen(sp->pq_sig);
        rc = (id->ed && id->pq) ? identity_fill_pubs(id) : BORG_CRYPTO_ERR_INTERNAL;
    }
    if (rc) {
        borg_identity_free(id);
        return rc;
    }
    *out = id;
    return BORG_CRYPTO_OK;
}

uint16_t borg_identity_suite(const BorgIdentity *id) { return id ? id->suite : 0; }
int borg_identity_has_private(const BorgIdentity *id) { return id && id->has_private; }

int borg_identity_device_id(const BorgIdentity *id, uint8_t *out) {
    if (!id || !out) return BORG_CRYPTO_ERR_ARG;
    memcpy(out, id->device_id, BORG_DEVICE_ID_LEN);
    return BORG_CRYPTO_OK;
}

static void ser_header(uint8_t *p, const uint8_t magic[4], uint16_t suite) {
    memcpy(p, magic, 4);
    p[4] = 1;
    p[5] = 0;
    put_le16(p + 6, suite);
}

/* Validates magic/version/reserved; returns suite (0 if invalid magic). */
static int parse_header(const uint8_t *p, size_t len, const uint8_t magic[4], uint16_t *suite) {
    if (len < SER_HDR_LEN || memcmp(p, magic, 4) != 0 || p[4] != 1 || p[5] != 0) return BORG_CRYPTO_ERR_FORMAT;
    *suite = get_le16(p + 6);
    return BORG_CRYPTO_OK;
}

static size_t identity_public_len(uint16_t suite) {
    return SER_HDR_LEN + BORG_DEVICE_ID_LEN + ED_PUB_LEN + suite_params(suite)->pq_pub_len;
}

int borg_identity_serialize_public(const BorgIdentity *id, uint8_t *out, size_t out_cap, size_t *out_len) {
    if (!id) return BORG_CRYPTO_ERR_ARG;
    size_t need = identity_public_len(id->suite);
    int rc = need_buffer(need, out_cap, out, out_len);
    if (rc) return rc;
    ser_header(out, ID_PUB_MAGIC, id->suite);
    uint8_t *p = out + SER_HDR_LEN;
    memcpy(p, id->device_id, BORG_DEVICE_ID_LEN);
    memcpy(p + BORG_DEVICE_ID_LEN, id->ed_pub, ED_PUB_LEN);
    memcpy(p + BORG_DEVICE_ID_LEN + ED_PUB_LEN, id->pq_pub, suite_params(id->suite)->pq_pub_len);
    return BORG_CRYPTO_OK;
}

int borg_identity_deserialize_public(const uint8_t *in, size_t in_len, BorgIdentity **out) {
    if (!in || !out) return BORG_CRYPTO_ERR_ARG;
    *out = NULL;
    uint16_t suite;
    int rc = parse_header(in, in_len, ID_PUB_MAGIC, &suite);
    if (rc) return rc;
    const SuiteParams *sp = suite_params(suite);
    if (!sp) return BORG_CRYPTO_ERR_SUITE;
    if (in_len != identity_public_len(suite)) return BORG_CRYPTO_ERR_FORMAT;
    BorgIdentity *id = calloc(1, sizeof(*id));
    if (!id) return BORG_CRYPTO_ERR_NOMEM;
    const uint8_t *p = in + SER_HDR_LEN;
    id->suite = suite;
    memcpy(id->device_id, p, BORG_DEVICE_ID_LEN);
    memcpy(id->ed_pub, p + BORG_DEVICE_ID_LEN, ED_PUB_LEN);
    memcpy(id->pq_pub, p + BORG_DEVICE_ID_LEN + ED_PUB_LEN, sp->pq_pub_len);
    id->ed = raw_pub("ED25519", id->ed_pub, ED_PUB_LEN);
    id->pq = raw_pub(sp->pq_sig, id->pq_pub, sp->pq_pub_len);
    if (!id->ed || !id->pq) {
        borg_identity_free(id);
        return BORG_CRYPTO_ERR_FORMAT;
    }
    *out = id;
    return BORG_CRYPTO_OK;
}

int borg_identity_serialize_private(const BorgIdentity *id, uint8_t *out, size_t out_cap, size_t *out_len) {
    if (!id || !id->has_private) return BORG_CRYPTO_ERR_ARG;
    int rc = need_buffer(BORG_IDENTITY_PRIVATE_LEN, out_cap, out, out_len);
    if (rc) return rc;
    ser_header(out, ID_PRIV_MAGIC, id->suite);
    uint8_t *p = out + SER_HDR_LEN;
    memcpy(p, id->device_id, BORG_DEVICE_ID_LEN);
    size_t el = ED_SEED_LEN, sl = 0;
    if (EVP_PKEY_get_raw_private_key(id->ed, p + 16, &el) != 1 || el != ED_SEED_LEN ||
        EVP_PKEY_get_octet_string_param(id->pq, OSSL_PKEY_PARAM_ML_DSA_SEED, p + 48, MLDSA_SEED_LEN, &sl) != 1 ||
        sl != MLDSA_SEED_LEN) {
        OPENSSL_cleanse(out, BORG_IDENTITY_PRIVATE_LEN);
        return ssl_fail();
    }
    return BORG_CRYPTO_OK;
}

int borg_identity_deserialize_private(const uint8_t *in, size_t in_len, BorgIdentity **out) {
    if (!in || !out) return BORG_CRYPTO_ERR_ARG;
    *out = NULL;
    uint16_t suite;
    int rc = parse_header(in, in_len, ID_PRIV_MAGIC, &suite);
    if (rc) return rc;
    const SuiteParams *sp = suite_params(suite);
    if (!sp) return BORG_CRYPTO_ERR_SUITE;
    if (in_len != BORG_IDENTITY_PRIVATE_LEN) return BORG_CRYPTO_ERR_FORMAT;
    BorgIdentity *id = calloc(1, sizeof(*id));
    if (!id) return BORG_CRYPTO_ERR_NOMEM;
    const uint8_t *p = in + SER_HDR_LEN;
    id->suite = suite;
    id->has_private = true;
    memcpy(id->device_id, p, BORG_DEVICE_ID_LEN);
    id->ed = EVP_PKEY_new_raw_private_key_ex(NULL, "ED25519", NULL, p + 16, ED_SEED_LEN);
    id->pq = mldsa_from_seed(sp->pq_sig, p + 48);
    rc = (id->ed && id->pq) ? identity_fill_pubs(id) : BORG_CRYPTO_ERR_FORMAT;
    if (rc) {
        ERR_clear_error();
        borg_identity_free(id);
        return rc;
    }
    *out = id;
    return BORG_CRYPTO_OK;
}

/* Signs prefix||body with both operational keys: sig_out = ed_sig(64) || pq_sig. */
static int identity_dual_sign(const BorgIdentity *id, const char *prefix, size_t prefix_len, const uint8_t *body,
                              size_t body_len, uint8_t *sig_out) {
    int rc = sign2(id->ed, prefix, prefix_len, body, body_len, sig_out, ED_SIG_LEN);
    return rc ? rc
              : sign2(id->pq, prefix, prefix_len, body, body_len, sig_out + ED_SIG_LEN,
                      suite_params(id->suite)->pq_sig_len);
}

/* Both signatures are always checked (no early exit) and both must pass. */
static bool identity_dual_verify(const BorgIdentity *id, const char *prefix, size_t prefix_len, const uint8_t *body,
                                 size_t body_len, const uint8_t *sigs) {
    bool ed_ok = verify2(id->ed, prefix, prefix_len, body, body_len, sigs, ED_SIG_LEN);
    bool pq_ok = verify2(id->pq, prefix, prefix_len, body, body_len, sigs + ED_SIG_LEN,
                         suite_params(id->suite)->pq_sig_len);
    return ed_ok & pq_ok;
}

/* ------------------------------------------------------------------ root */

struct BorgRootKey {
    EVP_PKEY *key;
};

void borg_root_free(BorgRootKey *root) {
    if (!root) return;
    EVP_PKEY_free(root->key);
    OPENSSL_cleanse(root, sizeof(*root));
    free(root);
}

int borg_root_generate(BorgRootKey **out) {
    if (!out) return BORG_CRYPTO_ERR_ARG;
    *out = NULL;
    BorgRootKey *r = calloc(1, sizeof(*r));
    if (!r) return BORG_CRYPTO_ERR_NOMEM;
    if (!(r->key = keygen("SLH-DSA-SHAKE-128f"))) {
        free(r);
        return BORG_CRYPTO_ERR_INTERNAL;
    }
    *out = r;
    return BORG_CRYPTO_OK;
}

int borg_root_serialize_private(const BorgRootKey *root, uint8_t *out, size_t out_cap, size_t *out_len) {
    if (!root) return BORG_CRYPTO_ERR_ARG;
    int rc = need_buffer(BORG_ROOT_PRIVATE_LEN, out_cap, out, out_len);
    if (rc) return rc;
    ser_header(out, ROOT_PRIV_MAGIC, 0);
    size_t len = SLH_PRIV_LEN;
    if (EVP_PKEY_get_raw_private_key(root->key, out + SER_HDR_LEN, &len) != 1 || len != SLH_PRIV_LEN) {
        OPENSSL_cleanse(out, BORG_ROOT_PRIVATE_LEN);
        return ssl_fail();
    }
    return BORG_CRYPTO_OK;
}

int borg_root_deserialize_private(const uint8_t *in, size_t in_len, BorgRootKey **out) {
    if (!in || !out) return BORG_CRYPTO_ERR_ARG;
    *out = NULL;
    uint16_t tag;
    int rc = parse_header(in, in_len, ROOT_PRIV_MAGIC, &tag);
    if (rc) return rc;
    if (tag != 0 || in_len != BORG_ROOT_PRIVATE_LEN) return BORG_CRYPTO_ERR_FORMAT;
    BorgRootKey *r = calloc(1, sizeof(*r));
    if (!r) return BORG_CRYPTO_ERR_NOMEM;
    r->key = EVP_PKEY_new_raw_private_key_ex(NULL, "SLH-DSA-SHAKE-128f", NULL, in + SER_HDR_LEN, SLH_PRIV_LEN);
    if (!r->key) {
        ERR_clear_error();
        free(r);
        return BORG_CRYPTO_ERR_FORMAT;
    }
    *out = r;
    return BORG_CRYPTO_OK;
}

int borg_root_export_public(const BorgRootKey *root, uint8_t *out, size_t out_cap, size_t *out_len) {
    if (!root) return BORG_CRYPTO_ERR_ARG;
    int rc = need_buffer(BORG_ROOT_PUBLIC_KEY_LEN, out_cap, out, out_len);
    return rc ? rc : get_raw_pub(root->key, out, BORG_ROOT_PUBLIC_KEY_LEN);
}

int borg_root_sign_cert(const BorgRootKey *root, const uint8_t *identity_pub, size_t identity_pub_len,
                        uint8_t *sig_out, size_t sig_cap, size_t *sig_len) {
    if (!root || !identity_pub) return BORG_CRYPTO_ERR_ARG;
    BorgIdentity *check = NULL;
    int rc = borg_identity_deserialize_public(identity_pub, identity_pub_len, &check);
    borg_identity_free(check);
    if (rc) return rc;
    rc = need_buffer(BORG_ROOT_CERT_SIG_LEN, sig_cap, sig_out, sig_len);
    return rc ? rc
              : sign2(root->key, ROOT_CERT_LABEL, sizeof(ROOT_CERT_LABEL), identity_pub, identity_pub_len, sig_out,
                      BORG_ROOT_CERT_SIG_LEN);
}

int borg_root_verify_cert(const uint8_t *root_pub, size_t root_pub_len, const uint8_t *identity_pub,
                          size_t identity_pub_len, const uint8_t *sig, size_t sig_len) {
    if (!root_pub || !identity_pub || !sig) return BORG_CRYPTO_ERR_ARG;
    if (root_pub_len != BORG_ROOT_PUBLIC_KEY_LEN || sig_len != BORG_ROOT_CERT_SIG_LEN) return BORG_CRYPTO_ERR_FORMAT;
    BorgIdentity *check = NULL;
    int rc = borg_identity_deserialize_public(identity_pub, identity_pub_len, &check);
    borg_identity_free(check);
    if (rc) return rc;
    EVP_PKEY *pk = raw_pub("SLH-DSA-SHAKE-128f", root_pub, root_pub_len);
    if (!pk) return BORG_CRYPTO_ERR_FORMAT;
    bool ok = verify2(pk, ROOT_CERT_LABEL, sizeof(ROOT_CERT_LABEL), identity_pub, identity_pub_len, sig, sig_len);
    EVP_PKEY_free(pk);
    return ok ? BORG_CRYPTO_OK : BORG_CRYPTO_ERR_AUTH;
}

/* ------------------------------------------------------------ AEAD channel */

typedef struct {
    EVP_CIPHER_CTX *ctx; /* keyed for the current epoch */
    uint8_t secret[HASH_LEN]; /* current epoch traffic secret (source of key + next secret) */
    uint32_t epoch;
    uint64_t next_seq;
    uint64_t epoch_frames;
    uint64_t epoch_bytes;
} Direction;

struct BorgAeadChannel {
    Direction tx, rx;
    bool tx_announce_epoch;
    uint64_t max_frames, max_bytes;
};

/* Builds an EVP context keyed from secret (key = HKDF-Expand(secret, "borg-v2 key")). */
static EVP_CIPHER_CTX *keyed_ctx(const uint8_t secret[HASH_LEN], int enc) {
    uint8_t key[HASH_LEN];
    EVP_CIPHER_CTX *ctx = NULL;
    if (expand(secret, "borg-v2 key", NULL, 0, key) == BORG_CRYPTO_OK && (ctx = EVP_CIPHER_CTX_new()) &&
        EVP_CipherInit_ex2(ctx, EVP_chacha20_poly1305(), key, NULL, enc, NULL) != 1) {
        EVP_CIPHER_CTX_free(ctx);
        ctx = NULL;
    }
    OPENSSL_cleanse(key, sizeof(key));
    if (!ctx) ERR_clear_error();
    return ctx;
}

static int next_secret(const uint8_t cur[HASH_LEN], uint8_t out[HASH_LEN]) {
    return expand(cur, "borg-v2 rekey", NULL, 0, out);
}

static void direction_wipe(Direction *d) {
    EVP_CIPHER_CTX_free(d->ctx);
    OPENSSL_cleanse(d, sizeof(*d));
}

void borg_aead_free(BorgAeadChannel *ch) {
    if (!ch) return;
    direction_wipe(&ch->tx);
    direction_wipe(&ch->rx);
    OPENSSL_cleanse(ch, sizeof(*ch));
    free(ch);
}

static int channel_new(const uint8_t tx_secret[HASH_LEN], const uint8_t rx_secret[HASH_LEN], BorgAeadChannel **out) {
    BorgAeadChannel *ch = calloc(1, sizeof(*ch));
    if (!ch) return BORG_CRYPTO_ERR_NOMEM;
    memcpy(ch->tx.secret, tx_secret, HASH_LEN);
    memcpy(ch->rx.secret, rx_secret, HASH_LEN);
    ch->tx.ctx = keyed_ctx(tx_secret, 1);
    ch->rx.ctx = keyed_ctx(rx_secret, 0);
    ch->max_frames = BORG_REKEY_MAX_FRAMES;
    ch->max_bytes = BORG_REKEY_MAX_BYTES;
    if (!ch->tx.ctx || !ch->rx.ctx) {
        borg_aead_free(ch);
        return BORG_CRYPTO_ERR_INTERNAL;
    }
    *out = ch;
    return BORG_CRYPTO_OK;
}

static void make_nonce(uint32_t epoch, uint64_t seq, uint8_t nonce[12]) {
    put_le32(nonce, epoch);
    put_le64(nonce + 4, seq);
}

int borg_aead_seal(BorgAeadChannel *ch, uint8_t lane, uint8_t kind, uint16_t stream_id, uint8_t flags,
                   const uint8_t *payload, size_t payload_len, uint8_t *out, size_t out_cap, size_t *out_len) {
    if (!ch || (!payload && payload_len) || lane > BORG_LANE_BULK || (flags & ~FRAME_USER_FLAGS)) return BORG_CRYPTO_ERR_ARG;
    if (payload_len > BORG_FRAME_MAX_PAYLOAD ||
        (lane == BORG_LANE_BULK && payload_len > BORG_FRAME_BULK_MAX_PAYLOAD))
        return BORG_CRYPTO_ERR_LIMIT;
    int rc = need_buffer(payload_len + BORG_FRAME_OVERHEAD, out_cap, out, out_len);
    if (rc) return rc;
    Direction *d = &ch->tx;
    if (d->next_seq == UINT64_MAX || d->epoch_frames >= EPOCH_HARD_FRAMES) return BORG_CRYPTO_ERR_LIMIT;
    if (ch->tx_announce_epoch) flags |= FRAME_FLAG_KEY_UPDATE;

    uint8_t *hdr = out;
    hdr[0] = (uint8_t)((BORG_FRAME_VERSION << 4) | flags);
    hdr[1] = lane;
    hdr[2] = kind;
    hdr[3] = 0;
    put_le16(hdr + 4, (uint16_t)payload_len);
    put_le16(hdr + 6, stream_id);
    put_le64(hdr + 8, d->next_seq);

    uint8_t nonce[12];
    make_nonce(d->epoch, d->next_seq, nonce);
    int len = 0, flen = 0;
    uint8_t *ct = out + BORG_FRAME_HEADER_LEN;
    if (EVP_EncryptInit_ex2(d->ctx, NULL, NULL, nonce, NULL) != 1 ||
        EVP_EncryptUpdate(d->ctx, NULL, &len, hdr, BORG_FRAME_HEADER_LEN) != 1 ||
        EVP_EncryptUpdate(d->ctx, ct, &len, payload, (int)payload_len) != 1 ||
        EVP_EncryptFinal_ex(d->ctx, ct + len, &flen) != 1 ||
        EVP_CIPHER_CTX_ctrl(d->ctx, EVP_CTRL_AEAD_GET_TAG, BORG_FRAME_TAG_LEN, ct + payload_len) != 1) {
        OPENSSL_cleanse(out, payload_len + BORG_FRAME_OVERHEAD);
        return ssl_fail();
    }
    d->next_seq++;
    d->epoch_frames++;
    d->epoch_bytes += payload_len;
    ch->tx_announce_epoch = false;
    return BORG_CRYPTO_OK;
}

static bool aead_open_with(EVP_CIPHER_CTX *ctx, uint32_t epoch, uint64_t seq, const uint8_t *wire, size_t plen,
                           uint8_t *pt) {
    uint8_t nonce[12];
    make_nonce(epoch, seq, nonce);
    int len = 0, flen = 0;
    bool ok = EVP_DecryptInit_ex2(ctx, NULL, NULL, nonce, NULL) == 1 &&
              EVP_DecryptUpdate(ctx, NULL, &len, wire, BORG_FRAME_HEADER_LEN) == 1 &&
              EVP_DecryptUpdate(ctx, pt, &len, wire + BORG_FRAME_HEADER_LEN, (int)plen) == 1 &&
              EVP_CIPHER_CTX_ctrl(ctx, EVP_CTRL_AEAD_SET_TAG, BORG_FRAME_TAG_LEN,
                                  (void *)(wire + BORG_FRAME_HEADER_LEN + plen)) == 1 &&
              EVP_DecryptFinal_ex(ctx, pt + len, &flen) == 1;
    if (!ok) ERR_clear_error();
    return ok;
}

int borg_aead_open(BorgAeadChannel *ch, const uint8_t *wire, size_t wire_len, BorgFrameHeader *hdr_out,
                   uint8_t *payload_out, size_t payload_cap, size_t *payload_len) {
    if (!ch || !wire || !hdr_out || !payload_len) return BORG_CRYPTO_ERR_ARG;
    if (wire_len < BORG_FRAME_OVERHEAD) return BORG_CRYPTO_ERR_FORMAT;
    uint8_t version = wire[0] >> 4, flags = wire[0] & 0x0f, lane = wire[1];
    size_t plen = get_le16(wire + 4);
    if (version != BORG_FRAME_VERSION || (flags & ~(FRAME_USER_FLAGS | FRAME_FLAG_KEY_UPDATE)) || wire[3] != 0 ||
        lane > BORG_LANE_BULK || wire_len != plen + BORG_FRAME_OVERHEAD ||
        (lane == BORG_LANE_BULK && plen > BORG_FRAME_BULK_MAX_PAYLOAD))
        return BORG_CRYPTO_ERR_FORMAT;
    int rc = need_buffer(plen, payload_cap, payload_out, payload_len);
    if (rc && plen) return rc;
    if (!payload_out && plen) return BORG_CRYPTO_ERR_ARG;
    uint8_t empty[1];
    uint8_t *pt = plen ? payload_out : empty;

    Direction *d = &ch->rx;
    uint64_t seq = get_le64(wire + 8);
    if (seq < d->next_seq) return BORG_CRYPTO_ERR_REPLAY;
    if (seq > d->next_seq) return BORG_CRYPTO_ERR_SEQ_GAP;

    if (flags & FRAME_FLAG_KEY_UPDATE) {
        if (d->epoch == UINT32_MAX) return BORG_CRYPTO_ERR_LIMIT;
        uint8_t ns[HASH_LEN];
        EVP_CIPHER_CTX *nctx = NULL;
        rc = next_secret(d->secret, ns);
        if (!rc && !(nctx = keyed_ctx(ns, 0))) rc = BORG_CRYPTO_ERR_INTERNAL;
        if (!rc && !aead_open_with(nctx, d->epoch + 1, seq, wire, plen, pt)) rc = BORG_CRYPTO_ERR_AUTH;
        if (rc) {
            EVP_CIPHER_CTX_free(nctx);
            OPENSSL_cleanse(ns, sizeof(ns));
            OPENSSL_cleanse(pt, plen);
            return rc;
        }
        EVP_CIPHER_CTX_free(d->ctx);
        d->ctx = nctx;
        memcpy(d->secret, ns, HASH_LEN);
        OPENSSL_cleanse(ns, sizeof(ns));
        d->epoch++;
        d->epoch_frames = 0;
        d->epoch_bytes = 0;
    } else {
        if (d->epoch_frames >= EPOCH_HARD_FRAMES) return BORG_CRYPTO_ERR_LIMIT;
        if (!aead_open_with(d->ctx, d->epoch, seq, wire, plen, pt)) {
            OPENSSL_cleanse(pt, plen);
            return BORG_CRYPTO_ERR_AUTH;
        }
    }
    d->next_seq++;
    d->epoch_frames++;
    d->epoch_bytes += plen;
    hdr_out->seq = seq;
    hdr_out->stream_id = get_le16(wire + 6);
    hdr_out->payload_len = (uint16_t)plen;
    hdr_out->flags = flags & FRAME_USER_FLAGS;
    hdr_out->lane = lane;
    hdr_out->kind = wire[2];
    hdr_out->version = version;
    *payload_len = plen;
    return BORG_CRYPTO_OK;
}

int borg_aead_needs_rekey(const BorgAeadChannel *ch) {
    return ch && (ch->tx.epoch_frames >= ch->max_frames || ch->tx.epoch_bytes >= ch->max_bytes);
}

int borg_aead_rekey(BorgAeadChannel *ch) {
    if (!ch) return BORG_CRYPTO_ERR_ARG;
    if (ch->tx_announce_epoch) return BORG_CRYPTO_OK;
    if (ch->tx.epoch == UINT32_MAX) return BORG_CRYPTO_ERR_LIMIT;
    uint8_t ns[HASH_LEN];
    int rc = next_secret(ch->tx.secret, ns);
    EVP_CIPHER_CTX *nctx = rc ? NULL : keyed_ctx(ns, 1);
    if (!nctx) {
        OPENSSL_cleanse(ns, sizeof(ns));
        return rc ? rc : BORG_CRYPTO_ERR_INTERNAL;
    }
    EVP_CIPHER_CTX_free(ch->tx.ctx);
    ch->tx.ctx = nctx;
    memcpy(ch->tx.secret, ns, HASH_LEN);
    OPENSSL_cleanse(ns, sizeof(ns));
    ch->tx.epoch++;
    ch->tx.epoch_frames = 0;
    ch->tx.epoch_bytes = 0;
    ch->tx_announce_epoch = true;
    return BORG_CRYPTO_OK;
}

int borg_aead_set_rekey_limits(BorgAeadChannel *ch, uint64_t max_frames, uint64_t max_bytes) {
    if (!ch || max_frames > BORG_REKEY_MAX_FRAMES || max_bytes > BORG_REKEY_MAX_BYTES) return BORG_CRYPTO_ERR_ARG;
    ch->max_frames = max_frames ? max_frames : BORG_REKEY_MAX_FRAMES;
    ch->max_bytes = max_bytes ? max_bytes : BORG_REKEY_MAX_BYTES;
    return BORG_CRYPTO_OK;
}

int borg_aead_epochs(const BorgAeadChannel *ch, uint32_t *tx_epoch, uint32_t *rx_epoch) {
    if (!ch) return BORG_CRYPTO_ERR_ARG;
    if (tx_epoch) *tx_epoch = ch->tx.epoch;
    if (rx_epoch) *rx_epoch = ch->rx.epoch;
    return BORG_CRYPTO_OK;
}

/* -------------------------------------------------------------- handshake */
/* ClientHello  = suite LE16 | flags LE16 (0) | c_nonce 32 | client_device_id 16 | eph_kem_pub
 * ServerHello  = suite LE16 | flags LE16 (0) | s_nonce 32 | kem_ct | ed_sig 64 | pq_sig | s_confirm 32
 * ClientFinish = flags LE32 (0) | ed_sig 64 | pq_sig | c_confirm 32
 * Pairing (flags 1) extends ClientHello and ServerHello as documented in borg_crypto.h. */

typedef enum { HS_CLIENT_NEW, HS_CLIENT_SENT, HS_SERVER_NEW, HS_SERVER_SENT, HS_DONE, HS_FAILED } HsState;

#define CH_FIXED (4u + NONCE_LEN + BORG_DEVICE_ID_LEN)
#define PAIR_CH_MAX (CH_FIXED + 1624u + 2u + BORG_IDENTITY_PUBLIC_MAX_LEN + HASH_LEN)
#define PAIR_AUTH_LABEL "borg-v2-pair-auth"
#define PAIR_TICKET_LABEL "borg-v2-pair-relay-ticket"

/* First-contact pairing state, allocated only for pairing handshakes. */
typedef struct {
    bool client;
    uint8_t root_sha[HASH_LEN];      /* client: expected SHA-256 of the root public key */
    uint8_t root_pub[BORG_ROOT_PUBLIC_KEY_LEN];
    uint8_t cert_sig[BORG_ROOT_CERT_SIG_LEN];
    uint8_t server_pub[BORG_IDENTITY_PUBLIC_MAX_LEN];
    size_t server_pub_len;
    uint8_t client_pub[BORG_IDENTITY_PUBLIC_MAX_LEN]; /* server: verified client identity */
    size_t client_pub_len;
    uint8_t client_hello[PAIR_CH_MAX];
} Pairing;

struct BorgHandshake {
    HsState state;
    uint16_t suite;
    const SuiteParams *sp;
    BorgIdentity *self;
    BorgIdentity *peer;                  /* NULL until a pairing peer is verified */
    Pairing *pair;                       /* non-NULL for pairing handshakes */
    uint8_t psk[BORG_PSK_LEN];
    uint8_t client_id[BORG_DEVICE_ID_LEN];
    uint8_t server_id[BORG_DEVICE_ID_LEN];
    EVP_PKEY *eph;                       /* client ephemeral KEM key */
    uint8_t client_hello[4 + 32 + 16 + 1624];
    size_t client_hello_len;
    uint8_t th2[HASH_LEN];
    uint8_t prk[HASH_LEN];
    uint8_t s_confirm[HASH_LEN];
};

static size_t ch_len(const SuiteParams *sp) { return CH_FIXED + sp->kem_pub_len; }
static size_t cf_len(const SuiteParams *sp) { return 4 + ED_SIG_LEN + sp->pq_sig_len + HASH_LEN; }
static size_t pair_ch_len(uint16_t suite) {
    return ch_len(suite_params(suite)) + 2 + identity_public_len(suite) + HASH_LEN;
}
/* ServerHello bytes up to and including server_cert_sig (signed via TH1). */
static size_t pair_sh_prefix_len(uint16_t suite) {
    return 4 + NONCE_LEN + suite_params(suite)->kem_ct_len + BORG_ROOT_PUBLIC_KEY_LEN + 2 +
           identity_public_len(suite) + BORG_ROOT_CERT_SIG_LEN;
}
static size_t hs_sh_prefix_len(const BorgHandshake *hs) {
    return hs->pair ? pair_sh_prefix_len(hs->suite) : 4 + NONCE_LEN + hs->sp->kem_ct_len;
}
static size_t hs_sh_len(const BorgHandshake *hs) {
    return hs_sh_prefix_len(hs) + ED_SIG_LEN + hs->sp->pq_sig_len + HASH_LEN;
}
static uint8_t *hs_ch(BorgHandshake *hs) { return hs->pair ? hs->pair->client_hello : hs->client_hello; }

/* Copies a public-only view of an identity (shares EVP keys by refcount). */
static BorgIdentity *identity_ref(const BorgIdentity *src, bool keep_private) {
    BorgIdentity *id = malloc(sizeof(*id));
    if (!id) return NULL;
    *id = *src;
    id->has_private = keep_private && src->has_private;
    if (EVP_PKEY_up_ref(id->ed) != 1) {
        free(id);
        return NULL;
    }
    if (EVP_PKEY_up_ref(id->pq) != 1) {
        EVP_PKEY_free(id->ed);
        free(id);
        return NULL;
    }
    return id;
}

void borg_handshake_free(BorgHandshake *hs) {
    if (!hs) return;
    borg_identity_free(hs->self);
    borg_identity_free(hs->peer);
    EVP_PKEY_free(hs->eph);
    if (hs->pair) {
        OPENSSL_cleanse(hs->pair, sizeof(*hs->pair));
        free(hs->pair);
    }
    OPENSSL_cleanse(hs, sizeof(*hs));
    free(hs);
}

static int hs_alloc(uint16_t suite, const BorgIdentity *self, const uint8_t *psk, HsState state, bool pairing,
                    BorgHandshake **out) {
    if (!out) return BORG_CRYPTO_ERR_ARG;
    *out = NULL;
    if (!self || !psk || !self->has_private) return BORG_CRYPTO_ERR_ARG;
    if (!borg_suite_is_supported(suite) || self->suite != suite) return BORG_CRYPTO_ERR_SUITE;
    BorgHandshake *hs = calloc(1, sizeof(*hs));
    if (!hs) return BORG_CRYPTO_ERR_NOMEM;
    hs->state = state;
    hs->suite = suite;
    hs->sp = suite_params(suite);
    hs->self = identity_ref(self, true);
    if (pairing && (hs->pair = calloc(1, sizeof(*hs->pair)))) hs->pair->client = state == HS_CLIENT_NEW;
    if (!hs->self || (pairing && !hs->pair)) {
        borg_handshake_free(hs);
        return BORG_CRYPTO_ERR_NOMEM;
    }
    memcpy(hs->psk, psk, BORG_PSK_LEN);
    memcpy(state == HS_CLIENT_NEW ? hs->client_id : hs->server_id, self->device_id, BORG_DEVICE_ID_LEN);
    *out = hs;
    return BORG_CRYPTO_OK;
}

static int hs_new(uint16_t suite, const BorgIdentity *self, const BorgIdentity *peer, const uint8_t *psk,
                  HsState state, BorgHandshake **out) {
    if (out) *out = NULL;
    if (!peer) return BORG_CRYPTO_ERR_ARG;
    BorgHandshake *hs;
    int rc = hs_alloc(suite, self, psk, state, false, &hs);
    if (rc) return rc;
    if (peer->suite != suite)
        rc = BORG_CRYPTO_ERR_SUITE;
    else if (!(hs->peer = identity_ref(peer, false)))
        rc = BORG_CRYPTO_ERR_NOMEM;
    if (rc) {
        borg_handshake_free(hs);
        return rc;
    }
    memcpy(state == HS_CLIENT_NEW ? hs->server_id : hs->client_id, peer->device_id, BORG_DEVICE_ID_LEN);
    *out = hs;
    return BORG_CRYPTO_OK;
}

int borg_handshake_new_client(uint16_t suite, const BorgIdentity *self, const BorgIdentity *server, const uint8_t *psk,
                              BorgHandshake **out) {
    return hs_new(suite, self, server, psk, HS_CLIENT_NEW, out);
}

int borg_handshake_new_server(const BorgIdentity *self, const BorgIdentity *client, const uint8_t *psk,
                              BorgHandshake **out) {
    return hs_new(self ? self->suite : 0, self, client, psk, HS_SERVER_NEW, out);
}

int borg_handshake_new_client_pairing(uint16_t suite, const BorgIdentity *self, const uint8_t *expected_host_id,
                                      const uint8_t *expected_root_pubkey_sha256, const uint8_t *psk,
                                      BorgHandshake **out) {
    if (out) *out = NULL;
    if (!expected_host_id || !expected_root_pubkey_sha256) return BORG_CRYPTO_ERR_ARG;
    BorgHandshake *hs;
    int rc = hs_alloc(suite, self, psk, HS_CLIENT_NEW, true, &hs);
    if (rc) return rc;
    memcpy(hs->server_id, expected_host_id, BORG_DEVICE_ID_LEN);
    memcpy(hs->pair->root_sha, expected_root_pubkey_sha256, HASH_LEN);
    *out = hs;
    return BORG_CRYPTO_OK;
}

int borg_handshake_new_server_pairing(const BorgIdentity *self, const uint8_t *root_pub, size_t root_pub_len,
                                      const uint8_t *server_cert_sig, size_t server_cert_sig_len, const uint8_t *psk,
                                      BorgHandshake **out) {
    if (out) *out = NULL;
    if (!root_pub || !server_cert_sig) return BORG_CRYPTO_ERR_ARG;
    BorgHandshake *hs;
    int rc = hs_alloc(self ? self->suite : 0, self, psk, HS_SERVER_NEW, true, &hs);
    if (rc) return rc;
    Pairing *pr = hs->pair;
    rc = borg_identity_serialize_public(self, pr->server_pub, sizeof(pr->server_pub), &pr->server_pub_len);
    if (!rc) rc = borg_root_verify_cert(root_pub, root_pub_len, pr->server_pub, pr->server_pub_len, server_cert_sig,
                                        server_cert_sig_len);
    if (rc) {
        borg_handshake_free(hs);
        return rc;
    }
    memcpy(pr->root_pub, root_pub, BORG_ROOT_PUBLIC_KEY_LEN);
    memcpy(pr->cert_sig, server_cert_sig, BORG_ROOT_CERT_SIG_LEN);
    *out = hs;
    return BORG_CRYPTO_OK;
}

int borg_handshake_peek_client_hello(const uint8_t *msg, size_t msg_len, uint16_t *suite, uint8_t *client_device_id) {
    if (!msg || !suite || !client_device_id) return BORG_CRYPTO_ERR_ARG;
    if (msg_len < CH_FIXED) return BORG_CRYPTO_ERR_FORMAT;
    uint16_t s = get_le16(msg);
    const SuiteParams *sp = suite_params(s);
    if (!sp) return BORG_CRYPTO_ERR_SUITE;
    if (msg_len != ch_len(sp) || get_le16(msg + 2) != 0) return BORG_CRYPTO_ERR_FORMAT;
    *suite = s;
    memcpy(client_device_id, msg + 4 + NONCE_LEN, BORG_DEVICE_ID_LEN);
    return BORG_CRYPTO_OK;
}

int borg_handshake_peek_client_hello_flags(const uint8_t *msg, size_t msg_len, uint16_t *suite, uint16_t *flags,
                                           uint8_t *client_device_id) {
    if (!msg || !suite || !flags || !client_device_id) return BORG_CRYPTO_ERR_ARG;
    if (msg_len < CH_FIXED) return BORG_CRYPTO_ERR_FORMAT;
    uint16_t s = get_le16(msg), f = get_le16(msg + 2);
    const SuiteParams *sp = suite_params(s);
    if (!sp) return BORG_CRYPTO_ERR_SUITE;
    if (f == 0) {
        if (msg_len != ch_len(sp)) return BORG_CRYPTO_ERR_FORMAT;
    } else if (f == BORG_HS_FLAG_PAIRING) {
        if (msg_len != pair_ch_len(s) || get_le16(msg + ch_len(sp)) != identity_public_len(s))
            return BORG_CRYPTO_ERR_FORMAT;
    } else {
        return BORG_CRYPTO_ERR_FORMAT;
    }
    *suite = s;
    *flags = f;
    memcpy(client_device_id, msg + 4 + NONCE_LEN, BORG_DEVICE_ID_LEN);
    return BORG_CRYPTO_OK;
}

/* HMAC-SHA256(key, SHA256(label NUL || data)). */
static int keyed_digest(const uint8_t key[HASH_LEN], const char *label, const uint8_t *data, size_t len,
                        uint8_t out[HASH_LEN]) {
    Hash h;
    uint8_t d[HASH_LEN];
    int rc = hash_begin(&h, label);
    if (rc) return rc;
    hash_add(&h, data, len);
    rc = hash_end(&h, d);
    return rc ? rc : hmac_sha256(key, d, HASH_LEN, out);
}

int borg_pair_relay_ticket(const uint8_t *host_id, const uint8_t *psk, uint8_t out[BORG_PAIR_RELAY_TICKET_LEN]) {
    if (!host_id || !psk || !out) return BORG_CRYPTO_ERR_ARG;
    return keyed_digest(psk, PAIR_TICKET_LABEL, host_id, BORG_DEVICE_ID_LEN, out);
}

/* Verifies a pairing ClientHello (framing, pair_auth, client identity bound to suite and device id). */
static int pairing_hello_identity(const uint8_t *msg, size_t msg_len, const uint8_t *psk, BorgIdentity **client) {
    uint16_t suite, flags;
    uint8_t dev[BORG_DEVICE_ID_LEN], mac[HASH_LEN];
    int rc = borg_handshake_peek_client_hello_flags(msg, msg_len, &suite, &flags, dev);
    if (rc) return rc;
    if (flags != BORG_HS_FLAG_PAIRING) return BORG_CRYPTO_ERR_FORMAT;
    if ((rc = keyed_digest(psk, PAIR_AUTH_LABEL, msg, msg_len - HASH_LEN, mac))) return rc;
    if (CRYPTO_memcmp(mac, msg + msg_len - HASH_LEN, HASH_LEN) != 0) return BORG_CRYPTO_ERR_AUTH;
    size_t off = ch_len(suite_params(suite)) + 2;
    if (borg_identity_deserialize_public(msg + off, identity_public_len(suite), client)) return BORG_CRYPTO_ERR_AUTH;
    if ((*client)->suite != suite || memcmp((*client)->device_id, dev, BORG_DEVICE_ID_LEN) != 0) {
        borg_identity_free(*client);
        *client = NULL;
        return BORG_CRYPTO_ERR_AUTH;
    }
    return BORG_CRYPTO_OK;
}

int borg_handshake_verify_pairing_hello(const uint8_t *msg, size_t msg_len, const uint8_t *psk,
                                        uint8_t *client_id_pub_out, size_t client_id_pub_cap,
                                        size_t *client_id_pub_len) {
    if (!msg || !psk) return BORG_CRYPTO_ERR_ARG;
    BorgIdentity *client = NULL;
    int rc = pairing_hello_identity(msg, msg_len, psk, &client);
    if (rc) return rc;
    size_t len = identity_public_len(client->suite);
    borg_identity_free(client);
    if (client_id_pub_len) *client_id_pub_len = len;
    if (!client_id_pub_out) return BORG_CRYPTO_OK;
    if (client_id_pub_cap < len) return BORG_CRYPTO_ERR_BUFFER;
    memcpy(client_id_pub_out, msg + msg_len - HASH_LEN - len, len);
    return BORG_CRYPTO_OK;
}

static int hs_fail(BorgHandshake *hs, int rc) {
    hs->state = HS_FAILED;
    EVP_PKEY_free(hs->eph);
    hs->eph = NULL;
    OPENSSL_cleanse(hs->psk, sizeof(hs->psk));
    OPENSSL_cleanse(hs->prk, sizeof(hs->prk));
    return rc;
}

/* TH1 over identities, the whole ClientHello and the ServerHello prefix up to the KEM ciphertext
 * (pairing: up to and including the server certificate). */
static int transcript1(BorgHandshake *hs, const uint8_t *sh_prefix, size_t sh_prefix_len, uint8_t th1[HASH_LEN]) {
    Hash h;
    int rc = hash_begin(&h, "borg-v2-sh");
    if (rc) return rc;
    hash_add(&h, hs->client_id, BORG_DEVICE_ID_LEN);
    hash_add(&h, hs->server_id, BORG_DEVICE_ID_LEN);
    hash_add(&h, hs_ch(hs), hs->client_hello_len);
    hash_add(&h, sh_prefix, sh_prefix_len);
    return hash_end(&h, th1);
}

static int transcript2(const uint8_t th1[HASH_LEN], const uint8_t *server_sigs, size_t sigs_len, uint8_t th2[HASH_LEN]) {
    Hash h;
    int rc = hash_begin(&h, "borg-v2-cf");
    if (rc) return rc;
    hash_add(&h, th1, HASH_LEN);
    hash_add(&h, server_sigs, sigs_len);
    return hash_end(&h, th2);
}

static int transcript3(const uint8_t th2[HASH_LEN], const uint8_t s_confirm[HASH_LEN], const uint8_t *cf_prefix,
                       size_t cf_prefix_len, uint8_t th3[HASH_LEN]) {
    Hash h;
    int rc = hash_begin(&h, "borg-v2-fin");
    if (rc) return rc;
    hash_add(&h, th2, HASH_LEN);
    hash_add(&h, s_confirm, HASH_LEN);
    hash_add(&h, cf_prefix, cf_prefix_len);
    return hash_end(&h, th3);
}

/* PRK = HKDF-Extract(salt = TH2, IKM = kem_ss || psk); also derives the server confirmation. */
static int key_schedule(BorgHandshake *hs, const uint8_t *ss, size_t ss_len) {
    uint8_t ikm[128 + BORG_PSK_LEN], fin[HASH_LEN];
    if (ss_len > 128) return BORG_CRYPTO_ERR_INTERNAL;
    memcpy(ikm, ss, ss_len);
    memcpy(ikm + ss_len, hs->psk, BORG_PSK_LEN);
    int rc = hkdf(EVP_KDF_HKDF_MODE_EXTRACT_ONLY, ikm, ss_len + BORG_PSK_LEN, hs->th2, HASH_LEN, NULL, 0, hs->prk,
                  HASH_LEN);
    if (!rc) rc = expand(hs->prk, "borg-v2 s finished", NULL, 0, fin);
    if (!rc) rc = hmac_sha256(fin, hs->th2, HASH_LEN, hs->s_confirm);
    OPENSSL_cleanse(ikm, sizeof(ikm));
    OPENSSL_cleanse(fin, sizeof(fin));
    return rc;
}

static int client_confirm(const BorgHandshake *hs, const uint8_t th3[HASH_LEN], uint8_t out[HASH_LEN]) {
    uint8_t fin[HASH_LEN];
    int rc = expand(hs->prk, "borg-v2 c finished", NULL, 0, fin);
    if (!rc) rc = hmac_sha256(fin, th3, HASH_LEN, out);
    OPENSSL_cleanse(fin, sizeof(fin));
    return rc;
}

static int make_channel(const BorgHandshake *hs, const uint8_t th3[HASH_LEN], bool client, BorgAeadChannel **out) {
    uint8_t c2s[HASH_LEN], s2c[HASH_LEN];
    int rc = expand(hs->prk, "borg-v2 c2s traffic", th3, HASH_LEN, c2s);
    if (!rc) rc = expand(hs->prk, "borg-v2 s2c traffic", th3, HASH_LEN, s2c);
    if (!rc) rc = client ? channel_new(c2s, s2c, out) : channel_new(s2c, c2s, out);
    OPENSSL_cleanse(c2s, sizeof(c2s));
    OPENSSL_cleanse(s2c, sizeof(s2c));
    return rc;
}

int borg_handshake_client_init(BorgHandshake *hs, uint8_t *out, size_t out_cap, size_t *out_len) {
    if (!hs) return BORG_CRYPTO_ERR_ARG;
    if (hs->state != HS_CLIENT_NEW) return BORG_CRYPTO_ERR_STATE;
    const SuiteParams *sp = hs->sp;
    size_t len = hs->pair ? pair_ch_len(hs->suite) : ch_len(sp);
    int rc = need_buffer(len, out_cap, out, out_len);
    if (rc) return rc;
    uint8_t *p = hs_ch(hs);
    put_le16(p, hs->suite);
    put_le16(p + 2, hs->pair ? BORG_HS_FLAG_PAIRING : 0);
    rc = borg_random_bytes(p + 4, NONCE_LEN);
    if (rc) return hs_fail(hs, rc);
    memcpy(p + 4 + NONCE_LEN, hs->client_id, BORG_DEVICE_ID_LEN);
    if (!(hs->eph = keygen(sp->kem))) return hs_fail(hs, BORG_CRYPTO_ERR_INTERNAL);
    uint8_t *enc = NULL;
    size_t enc_len = EVP_PKEY_get1_encoded_public_key(hs->eph, &enc);
    if (enc_len != sp->kem_pub_len) {
        OPENSSL_free(enc);
        return hs_fail(hs, ssl_fail());
    }
    memcpy(p + CH_FIXED, enc, enc_len);
    OPENSSL_free(enc);
    if (hs->pair) {
        size_t id_len = identity_public_len(hs->suite), n = 0;
        uint8_t *q = p + ch_len(sp);
        put_le16(q, (uint16_t)id_len);
        rc = borg_identity_serialize_public(hs->self, q + 2, id_len, &n);
        if (!rc) rc = keyed_digest(hs->psk, PAIR_AUTH_LABEL, p, len - HASH_LEN, p + len - HASH_LEN);
        if (rc) return hs_fail(hs, rc);
    }
    hs->client_hello_len = len;
    memcpy(out, p, len);
    hs->state = HS_CLIENT_SENT;
    return BORG_CRYPTO_OK;
}

int borg_handshake_server_respond(BorgHandshake *hs, const uint8_t *client_hello, size_t hello_len, uint8_t *out,
                                  size_t out_cap, size_t *out_len) {
    if (!hs || !client_hello) return BORG_CRYPTO_ERR_ARG;
    if (hs->state != HS_SERVER_NEW) return BORG_CRYPTO_ERR_STATE;
    const SuiteParams *sp = hs->sp;
    size_t need = hs_sh_len(hs);
    int rc = need_buffer(need, out_cap, out, out_len);
    if (rc) return rc;

    uint16_t suite;
    uint8_t dev[BORG_DEVICE_ID_LEN];
    if (hello_len < 2 || get_le16(client_hello) != hs->suite) return hs_fail(hs, BORG_CRYPTO_ERR_SUITE);
    if (hs->pair) {
        /* PSK-authenticated before any KEM or signing work. */
        rc = pairing_hello_identity(client_hello, hello_len, hs->psk, &hs->peer);
        if (rc) return hs_fail(hs, rc);
        memcpy(hs->client_id, hs->peer->device_id, BORG_DEVICE_ID_LEN);
        hs->pair->client_pub_len = identity_public_len(hs->suite);
        memcpy(hs->pair->client_pub, client_hello + ch_len(sp) + 2, hs->pair->client_pub_len);
    } else {
        rc = borg_handshake_peek_client_hello(client_hello, hello_len, &suite, dev);
        if (rc) return hs_fail(hs, rc);
        if (CRYPTO_memcmp(dev, hs->client_id, BORG_DEVICE_ID_LEN) != 0) return hs_fail(hs, BORG_CRYPTO_ERR_AUTH);
    }
    memcpy(hs_ch(hs), client_hello, hello_len);
    hs->client_hello_len = hello_len;

    /* Encapsulate to the client's ephemeral hybrid KEM key. */
    EVP_PKEY *peer_eph = NULL;
    EVP_PKEY_CTX *ictx = EVP_PKEY_CTX_new_from_name(NULL, sp->kem, NULL);
    OSSL_PARAM params[2];
    params[0] = OSSL_PARAM_construct_octet_string(OSSL_PKEY_PARAM_PUB_KEY, (void *)(client_hello + CH_FIXED),
                                                  sp->kem_pub_len);
    params[1] = OSSL_PARAM_construct_end();
    if (!ictx || EVP_PKEY_fromdata_init(ictx) != 1 ||
        EVP_PKEY_fromdata(ictx, &peer_eph, EVP_PKEY_PUBLIC_KEY, params) != 1)
        rc = BORG_CRYPTO_ERR_FORMAT;
    EVP_PKEY_CTX_free(ictx);
    ERR_clear_error();
    if (rc) return hs_fail(hs, rc);

    uint8_t *p = out;
    put_le16(p, hs->suite);
    put_le16(p + 2, hs->pair ? BORG_HS_FLAG_PAIRING : 0);
    uint8_t *ct = p + 4 + NONCE_LEN;
    uint8_t ss[128];
    size_t ct_len = sp->kem_ct_len, ss_len = sizeof(ss);
    rc = borg_random_bytes(p + 4, NONCE_LEN);
    EVP_PKEY_CTX *ectx = rc ? NULL : EVP_PKEY_CTX_new_from_pkey(NULL, peer_eph, NULL);
    if (!rc && (!ectx || EVP_PKEY_encapsulate_init(ectx, NULL) != 1 ||
                EVP_PKEY_encapsulate(ectx, ct, &ct_len, ss, &ss_len) != 1 || ct_len != sp->kem_ct_len))
        rc = ssl_fail();
    EVP_PKEY_CTX_free(ectx);
    EVP_PKEY_free(peer_eph);

    if (hs->pair) { /* root_pub | server_id_pub_len | server_id_pub | server_cert_sig */
        Pairing *pr = hs->pair;
        uint8_t *q = ct + sp->kem_ct_len;
        memcpy(q, pr->root_pub, BORG_ROOT_PUBLIC_KEY_LEN);
        q += BORG_ROOT_PUBLIC_KEY_LEN;
        put_le16(q, (uint16_t)pr->server_pub_len);
        memcpy(q + 2, pr->server_pub, pr->server_pub_len);
        memcpy(q + 2 + pr->server_pub_len, pr->cert_sig, BORG_ROOT_CERT_SIG_LEN);
    }
    uint8_t th1[HASH_LEN];
    size_t prefix_len = hs_sh_prefix_len(hs);
    uint8_t *sigs = p + prefix_len;
    size_t sigs_len = ED_SIG_LEN + sp->pq_sig_len;
    if (!rc) rc = transcript1(hs, p, prefix_len, th1);
    if (!rc) rc = identity_dual_sign(hs->self, NULL, 0, th1, HASH_LEN, sigs);
    if (!rc) rc = transcript2(th1, sigs, sigs_len, hs->th2);
    if (!rc) rc = key_schedule(hs, ss, ss_len);
    OPENSSL_cleanse(ss, sizeof(ss));
    if (rc) {
        OPENSSL_cleanse(out, need);
        return hs_fail(hs, rc);
    }
    memcpy(sigs + sigs_len, hs->s_confirm, HASH_LEN);
    hs->state = HS_SERVER_SENT;
    return BORG_CRYPTO_OK;
}

/* Pairing ServerHello: checks the root key against the QR digest, the root-signed certificate and
 * the certified host id, then adopts the certified identity as the peer. */
static int pairing_server_identity(BorgHandshake *hs, const uint8_t *server_hello) {
    Pairing *pr = hs->pair;
    const uint8_t *root_pub = server_hello + 4 + NONCE_LEN + hs->sp->kem_ct_len;
    const uint8_t *id_pub = root_pub + BORG_ROOT_PUBLIC_KEY_LEN + 2;
    size_t id_len = identity_public_len(hs->suite);
    const uint8_t *cert = id_pub + id_len;
    uint8_t digest[HASH_LEN];
    unsigned int dlen = HASH_LEN;
    if (EVP_Digest(root_pub, BORG_ROOT_PUBLIC_KEY_LEN, digest, &dlen, EVP_sha256(), NULL) != 1) return ssl_fail();
    if (CRYPTO_memcmp(digest, pr->root_sha, HASH_LEN) != 0) return BORG_CRYPTO_ERR_AUTH;
    if (borg_root_verify_cert(root_pub, BORG_ROOT_PUBLIC_KEY_LEN, id_pub, id_len, cert, BORG_ROOT_CERT_SIG_LEN))
        return BORG_CRYPTO_ERR_AUTH;
    if (borg_identity_deserialize_public(id_pub, id_len, &hs->peer)) return BORG_CRYPTO_ERR_AUTH;
    if (hs->peer->suite != hs->suite || CRYPTO_memcmp(hs->peer->device_id, hs->server_id, BORG_DEVICE_ID_LEN) != 0)
        return BORG_CRYPTO_ERR_AUTH;
    memcpy(pr->root_pub, root_pub, BORG_ROOT_PUBLIC_KEY_LEN);
    memcpy(pr->server_pub, id_pub, id_len);
    pr->server_pub_len = id_len;
    memcpy(pr->cert_sig, cert, BORG_ROOT_CERT_SIG_LEN);
    return BORG_CRYPTO_OK;
}

int borg_handshake_client_finish(BorgHandshake *hs, const uint8_t *server_hello, size_t hello_len, uint8_t *out,
                                 size_t out_cap, size_t *out_len, BorgAeadChannel **channel_out) {
    if (!hs || !server_hello || !channel_out) return BORG_CRYPTO_ERR_ARG;
    if (hs->state != HS_CLIENT_SENT) return BORG_CRYPTO_ERR_STATE;
    const SuiteParams *sp = hs->sp;
    size_t need = cf_len(sp);
    int rc = need_buffer(need, out_cap, out, out_len);
    if (rc) return rc;

    if (hello_len < 4) return hs_fail(hs, BORG_CRYPTO_ERR_FORMAT);
    uint16_t suite = get_le16(server_hello);
    if (suite != hs->suite) return hs_fail(hs, BORG_CRYPTO_ERR_SUITE); /* downgrade / unknown / mismatch */
    uint16_t flags = hs->pair ? BORG_HS_FLAG_PAIRING : 0;
    size_t prefix_len = hs_sh_prefix_len(hs);
    if (hello_len != hs_sh_len(hs) || get_le16(server_hello + 2) != flags ||
        (hs->pair && get_le16(server_hello + prefix_len - BORG_ROOT_CERT_SIG_LEN - identity_public_len(suite) - 2) !=
                         identity_public_len(suite)))
        return hs_fail(hs, BORG_CRYPTO_ERR_FORMAT);
    if (hs->pair && (rc = pairing_server_identity(hs, server_hello))) return hs_fail(hs, rc);

    const uint8_t *ct = server_hello + 4 + NONCE_LEN;
    const uint8_t *sigs = server_hello + prefix_len;
    size_t sigs_len = ED_SIG_LEN + sp->pq_sig_len;
    const uint8_t *s_confirm = sigs + sigs_len;

    uint8_t th1[HASH_LEN];
    rc = transcript1(hs, server_hello, prefix_len, th1);
    if (rc) return hs_fail(hs, rc);
    if (!identity_dual_verify(hs->peer, NULL, 0, th1, HASH_LEN, sigs)) return hs_fail(hs, BORG_CRYPTO_ERR_AUTH);

    uint8_t ss[128];
    size_t ss_len = sizeof(ss);
    EVP_PKEY_CTX *dctx = EVP_PKEY_CTX_new_from_pkey(NULL, hs->eph, NULL);
    if (!dctx || EVP_PKEY_decapsulate_init(dctx, NULL) != 1 ||
        EVP_PKEY_decapsulate(dctx, ss, &ss_len, ct, sp->kem_ct_len) != 1)
        rc = ssl_fail();
    EVP_PKEY_CTX_free(dctx);
    EVP_PKEY_free(hs->eph);
    hs->eph = NULL;
    if (!rc) rc = transcript2(th1, sigs, sigs_len, hs->th2);
    if (!rc) rc = key_schedule(hs, ss, ss_len);
    OPENSSL_cleanse(ss, sizeof(ss));
    if (rc) return hs_fail(hs, rc);
    /* Server proved knowledge of kem_ss and the pairing PSK. */
    if (CRYPTO_memcmp(s_confirm, hs->s_confirm, HASH_LEN) != 0) return hs_fail(hs, BORG_CRYPTO_ERR_AUTH);

    uint8_t th3[HASH_LEN];
    put_le32(out, flags);
    size_t cf_prefix_len = 4 + ED_SIG_LEN + sp->pq_sig_len;
    rc = identity_dual_sign(hs->self, NULL, 0, hs->th2, HASH_LEN, out + 4);
    if (!rc) rc = transcript3(hs->th2, hs->s_confirm, out, cf_prefix_len, th3);
    if (!rc) rc = client_confirm(hs, th3, out + cf_prefix_len);
    if (!rc) rc = make_channel(hs, th3, true, channel_out);
    if (rc) {
        OPENSSL_cleanse(out, need);
        return hs_fail(hs, rc);
    }
    hs_fail(hs, BORG_CRYPTO_OK); /* wipe secrets */
    hs->state = HS_DONE;
    return BORG_CRYPTO_OK;
}

int borg_handshake_server_finish(BorgHandshake *hs, const uint8_t *client_finish, size_t finish_len,
                                 BorgAeadChannel **channel_out) {
    if (!hs || !client_finish || !channel_out) return BORG_CRYPTO_ERR_ARG;
    if (hs->state != HS_SERVER_SENT) return BORG_CRYPTO_ERR_STATE;
    const SuiteParams *sp = hs->sp;
    uint32_t flags = hs->pair ? BORG_HS_FLAG_PAIRING : 0;
    if (finish_len != cf_len(sp) || client_finish[0] != (uint8_t)flags ||
        client_finish[1] | client_finish[2] | client_finish[3])
        return hs_fail(hs, BORG_CRYPTO_ERR_FORMAT);
    size_t cf_prefix_len = 4 + ED_SIG_LEN + sp->pq_sig_len;
    bool sig_ok = identity_dual_verify(hs->peer, NULL, 0, hs->th2, HASH_LEN, client_finish + 4);
    uint8_t th3[HASH_LEN], expect[HASH_LEN];
    int rc = transcript3(hs->th2, hs->s_confirm, client_finish, cf_prefix_len, th3);
    if (!rc) rc = client_confirm(hs, th3, expect);
    if (!rc && (!sig_ok | (CRYPTO_memcmp(expect, client_finish + cf_prefix_len, HASH_LEN) != 0)))
        rc = BORG_CRYPTO_ERR_AUTH;
    if (!rc) rc = make_channel(hs, th3, false, channel_out);
    OPENSSL_cleanse(expect, sizeof(expect));
    if (rc) return hs_fail(hs, rc);
    hs_fail(hs, BORG_CRYPTO_OK);
    hs->state = HS_DONE;
    return BORG_CRYPTO_OK;
}

int borg_handshake_export_paired_server(const BorgHandshake *hs, uint8_t *root_pub_out, size_t root_pub_cap,
                                        size_t *root_pub_len, uint8_t *server_id_pub_out, size_t server_id_pub_cap,
                                        size_t *server_id_pub_len, uint8_t *server_cert_sig_out,
                                        size_t server_cert_sig_cap, size_t *server_cert_sig_len) {
    if (!hs || !root_pub_len || !server_id_pub_len || !server_cert_sig_len) return BORG_CRYPTO_ERR_ARG;
    if (!hs->pair || !hs->pair->client || hs->state != HS_DONE) return BORG_CRYPTO_ERR_STATE;
    const Pairing *pr = hs->pair;
    int r1 = need_buffer(BORG_ROOT_PUBLIC_KEY_LEN, root_pub_cap, root_pub_out, root_pub_len);
    int r2 = need_buffer(pr->server_pub_len, server_id_pub_cap, server_id_pub_out, server_id_pub_len);
    int r3 = need_buffer(BORG_ROOT_CERT_SIG_LEN, server_cert_sig_cap, server_cert_sig_out, server_cert_sig_len);
    if (r1 || r2 || r3) return BORG_CRYPTO_ERR_BUFFER;
    memcpy(root_pub_out, pr->root_pub, BORG_ROOT_PUBLIC_KEY_LEN);
    memcpy(server_id_pub_out, pr->server_pub, pr->server_pub_len);
    memcpy(server_cert_sig_out, pr->cert_sig, BORG_ROOT_CERT_SIG_LEN);
    return BORG_CRYPTO_OK;
}

int borg_handshake_export_paired_client(const BorgHandshake *hs, uint8_t *client_id_pub_out, size_t client_id_pub_cap,
                                        size_t *client_id_pub_len) {
    if (!hs) return BORG_CRYPTO_ERR_ARG;
    if (!hs->pair || hs->pair->client || hs->state != HS_DONE) return BORG_CRYPTO_ERR_STATE;
    int rc = need_buffer(hs->pair->client_pub_len, client_id_pub_cap, client_id_pub_out, client_id_pub_len);
    if (rc) return rc;
    memcpy(client_id_pub_out, hs->pair->client_pub, hs->pair->client_pub_len);
    return BORG_CRYPTO_OK;
}

/* -------------------------------------------------------------- base64url */

static const char B64[] = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

static size_t b64_len(size_t n) { return (n / 3) * 4 + (n % 3 ? n % 3 + 1 : 0); }

static void b64url_encode(const uint8_t *in, size_t n, char *out) {
    size_t i = 0, o = 0;
    for (; i + 3 <= n; i += 3) {
        uint32_t v = (uint32_t)in[i] << 16 | (uint32_t)in[i + 1] << 8 | in[i + 2];
        out[o++] = B64[v >> 18];
        out[o++] = B64[(v >> 12) & 63];
        out[o++] = B64[(v >> 6) & 63];
        out[o++] = B64[v & 63];
    }
    if (n - i == 1) {
        out[o++] = B64[in[i] >> 2];
        out[o++] = B64[(in[i] & 3) << 4];
    } else if (n - i == 2) {
        uint32_t v = (uint32_t)in[i] << 8 | in[i + 1];
        out[o++] = B64[v >> 10];
        out[o++] = B64[(v >> 4) & 63];
        out[o++] = B64[(v & 15) << 2];
    }
    out[o] = '\0';
}

static int b64_val(char c) {
    if (c >= 'A' && c <= 'Z') return c - 'A';
    if (c >= 'a' && c <= 'z') return c - 'a' + 26;
    if (c >= '0' && c <= '9') return c - '0' + 52;
    if (c == '-') return 62;
    if (c == '_') return 63;
    return -1;
}

/* Strict canonical decode (no padding, no stray bits). Returns decoded length or -1. */
static long b64url_decode(const char *in, size_t n, uint8_t *out, size_t cap) {
    if (n % 4 == 1) return -1;
    size_t outn = n / 4 * 3 + (n % 4 ? n % 4 - 1 : 0);
    if (outn > cap) return -1;
    uint32_t acc = 0;
    int bits = 0;
    size_t o = 0;
    for (size_t i = 0; i < n; i++) {
        int v = b64_val(in[i]);
        if (v < 0) return -1;
        acc = (acc << 6) | (uint32_t)v;
        bits += 6;
        if (bits >= 8) {
            bits -= 8;
            out[o++] = (uint8_t)(acc >> bits);
        }
    }
    if (acc & ((1u << bits) - 1)) return -1;
    return (long)o;
}

/* -------------------------------------------------------------- jti cache */

typedef struct {
    uint8_t jti[BORG_DPOP_JTI_LEN];
    uint64_t expires_ms;
    bool used;
} JtiSlot;

struct BorgJtiCache {
    JtiSlot *slots;
    size_t mask;
    size_t count;
    size_t max_entries;
};

#define JTI_MAX_ENTRIES (1u << 24)

int borg_jti_cache_new(size_t max_entries, BorgJtiCache **out) {
    if (!out || max_entries == 0 || max_entries > JTI_MAX_ENTRIES) return BORG_CRYPTO_ERR_ARG;
    *out = NULL;
    size_t size = 16;
    while (size < max_entries * 2) size <<= 1;
    BorgJtiCache *c = calloc(1, sizeof(*c));
    if (!c || !(c->slots = calloc(size, sizeof(JtiSlot)))) {
        free(c);
        return BORG_CRYPTO_ERR_NOMEM;
    }
    c->mask = size - 1;
    c->max_entries = max_entries;
    *out = c;
    return BORG_CRYPTO_OK;
}

void borg_jti_cache_free(BorgJtiCache *cache) {
    if (!cache) return;
    OPENSSL_cleanse(cache->slots, (cache->mask + 1) * sizeof(JtiSlot));
    free(cache->slots);
    free(cache);
}

/* jti is random, so its first 8 bytes are a uniform hash. */
static JtiSlot *jti_probe(BorgJtiCache *c, const uint8_t *jti) {
    size_t i = (size_t)get_le64(jti) & c->mask;
    while (c->slots[i].used && memcmp(c->slots[i].jti, jti, BORG_DPOP_JTI_LEN) != 0) i = (i + 1) & c->mask;
    return &c->slots[i];
}

static int jti_prune(BorgJtiCache *c, uint64_t now_ms) {
    size_t size = c->mask + 1;
    JtiSlot *old = c->slots;
    if (!(c->slots = calloc(size, sizeof(JtiSlot)))) {
        c->slots = old;
        return BORG_CRYPTO_ERR_NOMEM;
    }
    c->count = 0;
    for (size_t i = 0; i < size; i++) {
        if (old[i].used && old[i].expires_ms >= now_ms) {
            *jti_probe(c, old[i].jti) = old[i];
            c->count++;
        }
    }
    free(old);
    return BORG_CRYPTO_OK;
}

static int jti_check_insert(BorgJtiCache *c, const uint8_t *jti, uint64_t expires_ms, uint64_t now_ms) {
    JtiSlot *s = jti_probe(c, jti);
    if (s->used) {
        if (s->expires_ms >= now_ms) return BORG_CRYPTO_ERR_REPLAY;
        s->expires_ms = expires_ms;
        return BORG_CRYPTO_OK;
    }
    if (c->count >= c->max_entries) {
        int rc = jti_prune(c, now_ms);
        if (rc) return rc;
        if (c->count >= c->max_entries) return BORG_CRYPTO_ERR_LIMIT; /* fail closed */
        s = jti_probe(c, jti);
    }
    memcpy(s->jti, jti, BORG_DPOP_JTI_LEN);
    s->expires_ms = expires_ms;
    s->used = true;
    c->count++;
    return BORG_CRYPTO_OK;
}

/* ------------------------------------------------------------------ DPoP */

static size_t dpop_raw_len(const SuiteParams *sp) { return DPOP_BODY_LEN + ED_SIG_LEN + sp->pq_sig_len; }

int borg_dpop_sign(const BorgIdentity *id, const uint8_t *host_id, uint64_t iat_ms, uint64_t exp_ms, uint8_t *jti_out,
                   char *token_out, size_t token_cap, size_t *token_len) {
    if (!id || !host_id || !id->has_private || !token_len) return BORG_CRYPTO_ERR_ARG;
    if (exp_ms <= iat_ms || exp_ms - iat_ms > BORG_DPOP_MAX_LIFETIME_MS) return BORG_CRYPTO_ERR_ARG;
    const SuiteParams *sp = suite_params(id->suite);
    size_t raw_len = dpop_raw_len(sp), enc_len = b64_len(raw_len);
    *token_len = enc_len;
    if (!token_out || token_cap < enc_len + 1) return BORG_CRYPTO_ERR_BUFFER;
    uint8_t *raw = malloc(raw_len);
    if (!raw) return BORG_CRYPTO_ERR_NOMEM;
    raw[0] = 1;
    raw[1] = 0;
    put_le16(raw + 2, id->suite);
    memcpy(raw + 4, id->device_id, BORG_DEVICE_ID_LEN);
    memcpy(raw + 20, host_id, BORG_DEVICE_ID_LEN);
    put_le64(raw + 36, iat_ms);
    put_le64(raw + 44, exp_ms);
    int rc = borg_random_bytes(raw + 52, BORG_DPOP_JTI_LEN);
    if (!rc) rc = identity_dual_sign(id, DPOP_LABEL, sizeof(DPOP_LABEL), raw, DPOP_BODY_LEN, raw + DPOP_BODY_LEN);
    if (!rc) {
        b64url_encode(raw, raw_len, token_out);
        if (jti_out) memcpy(jti_out, raw + 52, BORG_DPOP_JTI_LEN);
    }
    free(raw);
    return rc;
}

static int dpop_decode(const char *token, size_t token_len, uint8_t **raw_out, size_t *raw_len) {
    if (token_len > BORG_DPOP_MAX_TOKEN_LEN) return BORG_CRYPTO_ERR_FORMAT;
    uint8_t *raw = malloc(token_len);
    if (!raw) return BORG_CRYPTO_ERR_NOMEM;
    long n = b64url_decode(token, token_len, raw, token_len);
    if (n < (long)DPOP_BODY_LEN || raw[0] != 1 || raw[1] != 0) {
        free(raw);
        return BORG_CRYPTO_ERR_FORMAT;
    }
    *raw_out = raw;
    *raw_len = (size_t)n;
    return BORG_CRYPTO_OK;
}

int borg_dpop_peek_device_id(const char *token, size_t token_len, uint8_t *device_id_out) {
    if (!token || !device_id_out) return BORG_CRYPTO_ERR_ARG;
    uint8_t *raw;
    size_t n;
    int rc = dpop_decode(token, token_len, &raw, &n);
    if (rc) return rc;
    memcpy(device_id_out, raw + 4, BORG_DEVICE_ID_LEN);
    free(raw);
    return BORG_CRYPTO_OK;
}

int borg_dpop_verify(const BorgIdentity *signer, const char *token, size_t token_len, const uint8_t *expected_host_id,
                     uint64_t now_ms, uint64_t max_skew_ms, BorgJtiCache *replay_cache, BorgDpopClaims *claims_out) {
    if (!signer || !token || !expected_host_id || !replay_cache || max_skew_ms > BORG_DPOP_MAX_SKEW_MS)
        return BORG_CRYPTO_ERR_ARG;
    if (!max_skew_ms) max_skew_ms = BORG_DPOP_DEFAULT_SKEW_MS;
    uint8_t *raw;
    size_t n;
    int rc = dpop_decode(token, token_len, &raw, &n);
    if (rc) return rc;
    uint16_t suite = get_le16(raw + 2);
    uint64_t iat = get_le64(raw + 36), exp = get_le64(raw + 44);
    const SuiteParams *sp = suite_params(suite);
    if (!sp || suite != signer->suite) rc = BORG_CRYPTO_ERR_SUITE;
    else if (n != dpop_raw_len(sp)) rc = BORG_CRYPTO_ERR_FORMAT;
    else if (CRYPTO_memcmp(raw + 4, signer->device_id, BORG_DEVICE_ID_LEN) != 0 ||
             CRYPTO_memcmp(raw + 20, expected_host_id, BORG_DEVICE_ID_LEN) != 0)
        rc = BORG_CRYPTO_ERR_AUTH;
    else if (exp <= iat || exp - iat > BORG_DPOP_MAX_LIFETIME_MS) rc = BORG_CRYPTO_ERR_FORMAT;
    else if (iat > sat_add(now_ms, max_skew_ms)) rc = BORG_CRYPTO_ERR_SKEW;
    else if (now_ms > sat_add(exp, max_skew_ms)) rc = BORG_CRYPTO_ERR_EXPIRED;
    else if (!identity_dual_verify(signer, DPOP_LABEL, sizeof(DPOP_LABEL), raw, DPOP_BODY_LEN, raw + DPOP_BODY_LEN))
        rc = BORG_CRYPTO_ERR_AUTH;
    else rc = jti_check_insert(replay_cache, raw + 52, sat_add(exp, max_skew_ms), now_ms);
    if (!rc && claims_out) {
        memset(claims_out, 0, sizeof(*claims_out));
        claims_out->iat_ms = iat;
        claims_out->exp_ms = exp;
        memcpy(claims_out->device_id, raw + 4, BORG_DEVICE_ID_LEN);
        memcpy(claims_out->host_id, raw + 20, BORG_DEVICE_ID_LEN);
        memcpy(claims_out->jti, raw + 52, BORG_DPOP_JTI_LEN);
        claims_out->suite = suite;
    }
    free(raw);
    return rc;
}

/* ------------------------------------------------------------------ zstd */

size_t borg_zstd_compress_bound(size_t src_len) { return ZSTD_compressBound(src_len); }

int borg_zstd_compress(const uint8_t *src, size_t src_len, int level, uint8_t *dst, size_t dst_cap, size_t *dst_len) {
    if ((!src && src_len) || !dst || !dst_len) return BORG_CRYPTO_ERR_ARG;
    level = level < 1 ? 1 : level > 19 ? 19 : level;
    ZSTD_CCtx *c = ZSTD_createCCtx();
    if (!c) return BORG_CRYPTO_ERR_NOMEM;
    int rc = BORG_CRYPTO_OK;
    if (ZSTD_isError(ZSTD_CCtx_setParameter(c, ZSTD_c_compressionLevel, level)) ||
        ZSTD_isError(ZSTD_CCtx_setParameter(c, ZSTD_c_checksumFlag, 1))) {
        rc = BORG_CRYPTO_ERR_INTERNAL;
    } else {
        size_t r = ZSTD_compress2(c, dst, dst_cap, src, src_len);
        if (ZSTD_isError(r)) {
            *dst_len = ZSTD_compressBound(src_len);
            rc = ZSTD_getErrorCode(r) == ZSTD_error_dstSize_tooSmall ? BORG_CRYPTO_ERR_BUFFER : BORG_CRYPTO_ERR_INTERNAL;
        } else {
            *dst_len = r;
        }
    }
    ZSTD_freeCCtx(c);
    return rc;
}

int borg_zstd_decompress(const uint8_t *src, size_t src_len, uint8_t *dst, size_t dst_cap, size_t *dst_len) {
    if (!src || !dst_len || (!dst && dst_cap)) return BORG_CRYPTO_ERR_ARG;
    *dst_len = 0;
    unsigned long long declared = ZSTD_getFrameContentSize(src, src_len);
    if (declared == ZSTD_CONTENTSIZE_ERROR) return BORG_CRYPTO_ERR_FORMAT;
    if (declared != ZSTD_CONTENTSIZE_UNKNOWN && declared > dst_cap) return BORG_CRYPTO_ERR_LIMIT;
    ZSTD_DCtx *d = ZSTD_createDCtx();
    if (!d) return BORG_CRYPTO_ERR_NOMEM;
    int rc = BORG_CRYPTO_OK;
    if (ZSTD_isError(ZSTD_DCtx_setParameter(d, ZSTD_d_windowLogMax, ZSTD_WINDOW_LOG_MAX))) rc = BORG_CRYPTO_ERR_INTERNAL;
    ZSTD_inBuffer in = {src, src_len, 0};
    ZSTD_outBuffer out = {dst, dst_cap, 0};
    size_t ret = 1;
    while (!rc) {
        ret = ZSTD_decompressStream(d, &out, &in);
        if (ZSTD_isError(ret)) {
            rc = ZSTD_getErrorCode(ret) == ZSTD_error_frameParameter_windowTooLarge ? BORG_CRYPTO_ERR_LIMIT
                                                                                     : BORG_CRYPTO_ERR_FORMAT;
            break;
        }
        if (ret == 0 && in.pos == in.size) break; /* complete frame(s), all input consumed */
        if (out.pos == out.size) {
            /* Output cap reached: any further byte means the payload exceeds the cap. */
            uint8_t probe;
            ZSTD_outBuffer extra = {&probe, 1, 0};
            ret = ZSTD_decompressStream(d, &extra, &in);
            if (ZSTD_isError(ret)) rc = BORG_CRYPTO_ERR_FORMAT;
            else if (extra.pos) rc = BORG_CRYPTO_ERR_LIMIT;
            else if (ret == 0 && in.pos == in.size) break;
            else if (in.pos == in.size) rc = BORG_CRYPTO_ERR_FORMAT; /* truncated */
            continue;
        }
        if (in.pos == in.size) rc = BORG_CRYPTO_ERR_FORMAT; /* truncated frame */
    }
    ZSTD_freeDCtx(d);
    if (rc) {
        if (dst) OPENSSL_cleanse(dst, out.pos);
        return rc;
    }
    *dst_len = out.pos;
    return BORG_CRYPTO_OK;
}
