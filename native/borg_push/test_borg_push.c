/* test_borg_push.c - verification suite for borg_push. */
#include "borg_push.h"

#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include <openssl/bio.h>
#include <openssl/bn.h>
#include <openssl/ec.h>
#include <openssl/evp.h>
#include <openssl/pem.h>
#include <openssl/rand.h>

static int g_pass, g_fail;

#define CHECK(cond, name)                                                       \
    do {                                                                        \
        if (cond) {                                                             \
            g_pass++;                                                           \
        } else {                                                                \
            g_fail++;                                                           \
            fprintf(stderr, "FAIL %s:%d: %s\n", __FILE__, __LINE__, name);      \
        }                                                                       \
    } while (0)
#define CHECK_RC(expr, want, name)                                                                      \
    do {                                                                                                \
        int rc_ = (expr);                                                                               \
        if (rc_ == (want)) {                                                                            \
            g_pass++;                                                                                   \
        } else {                                                                                        \
            g_fail++;                                                                                   \
            fprintf(stderr, "FAIL %s:%d: %s: got %d (%s), want %d\n", __FILE__, __LINE__, name, rc_,     \
                    borg_push_strerror(rc_), (int)(want));                                              \
        }                                                                                               \
    } while (0)
#define OK(expr, name) CHECK_RC(expr, BORG_PUSH_OK, name)

static int all_zero(const void *p, size_t n) {
    const unsigned char *b = p;
    for (size_t i = 0; i < n; i++)
        if (b[i]) return 0;
    return 1;
}

/* ------------------------------------------------------------- base64url */

static void test_b64url(void) {
    uint8_t in[64], back[64];
    char enc[128];
    size_t n = 0, m = 0;
    RAND_bytes(in, sizeof in);
    for (size_t len = 0; len <= sizeof in; len++) {
        OK(borg_b64url_encode(in, len, enc, sizeof enc, &n), "b64 encode");
        CHECK(n == borg_b64url_encoded_len(len) && strlen(enc) == n, "b64 length");
        CHECK(!strpbrk(enc, "+/="), "b64url alphabet");
        OK(borg_b64url_decode(enc, n, back, sizeof back, &m), "b64 decode");
        CHECK(m == len && memcmp(in, back, len) == 0, "b64 roundtrip");
    }
    CHECK_RC(borg_b64url_encode(in, 3, NULL, 0, &n), BORG_PUSH_ERR_BUFFER, "b64 size query");
    CHECK(n == 4, "b64 size query value");
    CHECK_RC(borg_b64url_encode(in, 3, enc, 4, &n), BORG_PUSH_ERR_BUFFER, "b64 needs NUL room");
    CHECK_RC(borg_b64url_decode("QQ==", 4, back, sizeof back, &m), BORG_PUSH_ERR_FORMAT, "b64 rejects padding");
    CHECK_RC(borg_b64url_decode("Q+", 2, back, sizeof back, &m), BORG_PUSH_ERR_FORMAT, "b64 rejects +");
    CHECK_RC(borg_b64url_decode("QR", 2, back, sizeof back, &m), BORG_PUSH_ERR_FORMAT, "b64 non-canonical bits");
    CHECK_RC(borg_b64url_decode("QUJDR", 5, back, sizeof back, &m), BORG_PUSH_ERR_FORMAT, "b64 bad length");
    OK(borg_b64url_decode("QUI", 3, back, sizeof back, &m), "b64 decode QUI");
    CHECK(m == 2 && back[0] == 'A' && back[1] == 'B', "b64 decode value");
}

/* ------------------------------------------------------------ pairing URI */

static void pair_fixture(BorgPairInfo *p) {
    memset(p, 0, sizeof *p);
    p->version = BORG_PAIR_VERSION;
    p->suite = BORG_PUSH_SUITE_STANDARD;
    RAND_bytes(p->host_id, sizeof p->host_id);
    RAND_bytes(p->root_pubkey_sha256, sizeof p->root_pubkey_sha256);
    RAND_bytes(p->psk, sizeof p->psk);
    p->expires_ms = 1790000000123ull;
}

static void test_pair_uri(void) {
    BorgPairInfo a, b;
    char uri[BORG_PAIR_URI_MAX_LEN + 1], uri2[BORG_PAIR_URI_MAX_LEN + 1];
    size_t n = 0, n2 = 0;

    /* minimal */
    pair_fixture(&a);
    OK(borg_pair_encode_uri(&a, uri, sizeof uri, &n), "pair encode minimal");
    CHECK(n == BORG_PAIR_URI_MIN_LEN && strlen(uri) == n, "pair minimal length");
    CHECK(strncmp(uri, BORG_PAIR_URI_PREFIX, strlen(BORG_PAIR_URI_PREFIX)) == 0, "pair prefix");
    OK(borg_pair_decode_uri(uri, n, &b), "pair decode minimal");
    CHECK(memcmp(&a, &b, sizeof a) == 0, "pair minimal roundtrip");
    OK(borg_pair_encode_uri(&a, uri2, sizeof uri2, &n2), "pair encode again");
    CHECK(n == n2 && memcmp(uri, uri2, n) == 0, "pair deterministic");

    /* full, typical */
    a.suite = BORG_PUSH_SUITE_HIGH;
    strcpy(a.relay_url, "https://relay.borg.example/v2");
    strcpy(a.lan_hint, "192.168.1.42:7443");
    strcpy(a.tailscale_hint, "[fd7a:115c:a1e0::1]:7443");
    strcpy(a.host_label, "Ana\xe2\x80\x99s MacBook \xf0\x9f\x92\xbb");
    OK(borg_pair_encode_uri(&a, uri, sizeof uri, &n), "pair encode full");
    CHECK(n < 271, "pair full fits QR v10 byte mode (L)");
    printf("pairing URI: minimal %u chars, typical full %zu chars\n", (unsigned)BORG_PAIR_URI_MIN_LEN, n);
    OK(borg_pair_decode_uri(uri, n, &b), "pair decode full");
    CHECK(memcmp(&a, &b, sizeof a) == 0, "pair full roundtrip");

    /* max-size fields */
    memset(a.relay_url, 'u', sizeof a.relay_url - 1);
    memset(a.lan_hint, '1', sizeof a.lan_hint - 1);
    memset(a.tailscale_hint, '2', sizeof a.tailscale_hint - 1);
    memset(a.host_label, 'L', sizeof a.host_label - 1);
    OK(borg_pair_encode_uri(&a, uri, sizeof uri, &n), "pair encode max");
    CHECK(n == BORG_PAIR_URI_MAX_LEN, "pair max length");
    OK(borg_pair_decode_uri(uri, n, &b), "pair decode max");
    CHECK(memcmp(&a, &b, sizeof a) == 0, "pair max roundtrip");
    CHECK_RC(borg_pair_encode_uri(&a, NULL, 0, &n2), BORG_PUSH_ERR_BUFFER, "pair size query");
    CHECK(n2 == n, "pair size query value");

    /* encode-side validation */
    pair_fixture(&a);
    memset(a.host_label, 'x', sizeof a.host_label);
    CHECK_RC(borg_pair_encode_uri(&a, uri, sizeof uri, &n), BORG_PUSH_ERR_ARG, "pair unterminated field");
    pair_fixture(&a);
    strcpy(a.host_label, "bad\xc0\xafutf8");
    CHECK_RC(borg_pair_encode_uri(&a, uri, sizeof uri, &n), BORG_PUSH_ERR_ARG, "pair overlong utf8");
    pair_fixture(&a);
    strcpy(a.host_label, "line\nbreak");
    CHECK_RC(borg_pair_encode_uri(&a, uri, sizeof uri, &n), BORG_PUSH_ERR_ARG, "pair control in label");
    pair_fixture(&a);
    strcpy(a.lan_hint, "1.2.3.4:80/x");
    CHECK_RC(borg_pair_encode_uri(&a, uri, sizeof uri, &n), BORG_PUSH_ERR_ARG, "pair bad hint");
    pair_fixture(&a);
    strcpy(a.relay_url, "https://a b");
    CHECK_RC(borg_pair_encode_uri(&a, uri, sizeof uri, &n), BORG_PUSH_ERR_ARG, "pair space in url");
    pair_fixture(&a);
    a.suite = 0;
    CHECK_RC(borg_pair_encode_uri(&a, uri, sizeof uri, &n), BORG_PUSH_ERR_SUITE, "pair classical suite");
    pair_fixture(&a);
    a.version = 1;
    CHECK_RC(borg_pair_encode_uri(&a, uri, sizeof uri, &n), BORG_PUSH_ERR_ARG, "pair bad version");

    /* tamper: every character of the payload */
    pair_fixture(&a);
    strcpy(a.relay_url, "wss://relay.example");
    strcpy(a.host_label, "studio");
    OK(borg_pair_encode_uri(&a, uri, sizeof uri, &n), "pair encode tamper base");
    size_t pre = strlen(BORG_PAIR_URI_PREFIX);
    int all_rejected = 1;
    for (size_t i = pre; i < n; i++) {
        memcpy(uri2, uri, n + 1);
        uri2[i] = uri2[i] == 'A' ? 'B' : 'A';
        int rc = borg_pair_decode_uri(uri2, n, &b);
        if (rc == BORG_PUSH_OK || !all_zero(&b, sizeof b)) all_rejected = 0;
    }
    CHECK(all_rejected, "pair tamper rejected and output wiped");
    memcpy(uri2, uri, n + 1);
    uri2[pre - 2] = '3';
    CHECK_RC(borg_pair_decode_uri(uri2, n, &b), BORG_PUSH_ERR_FORMAT, "pair bad scheme version");
    CHECK_RC(borg_pair_decode_uri("https://x", 9, &b), BORG_PUSH_ERR_FORMAT, "pair bad scheme");
    int trunc_rejected = 1;
    for (size_t len = 0; len < n; len++)
        if (borg_pair_decode_uri(uri, len, &b) == BORG_PUSH_OK) trunc_rejected = 0;
    CHECK(trunc_rejected, "pair truncation rejected");
    memcpy(uri2, uri, n);
    memcpy(uri2 + n, "AAAA", 5);
    CHECK(borg_pair_decode_uri(uri2, n + 4, &b) != BORG_PUSH_OK, "pair trailing data rejected");
    char big[BORG_PAIR_URI_MAX_LEN + 8];
    memset(big, 'A', sizeof big);
    memcpy(big, BORG_PAIR_URI_PREFIX, pre);
    CHECK_RC(borg_pair_decode_uri(big, sizeof big, &b), BORG_PUSH_ERR_FORMAT, "pair oversized rejected");

    /* valid tag over a body that violates field rules is still rejected */
    {
        uint8_t bin[200];
        size_t bl = 0;
        CHECK_RC(borg_b64url_decode(uri + pre, n - pre, bin, sizeof bin, &bl), BORG_PUSH_OK, "pair raw decode");
        size_t label_len_off = bl - 4 - 1 - 6; /* label "studio" is last field */
        bin[label_len_off + 1] = 0x01;          /* control char */
        EVP_Digest(bin, bl - 4, (unsigned char *)uri2 + 600, NULL, EVP_sha256(), NULL);
        memcpy(bin + bl - 4, uri2 + 600, 4);
        size_t m = 0;
        memcpy(uri2, BORG_PAIR_URI_PREFIX, pre);
        OK(borg_b64url_encode(bin, bl, uri2 + pre, sizeof uri2 - pre, &m), "pair reencode");
        CHECK_RC(borg_pair_decode_uri(uri2, pre + m, &b), BORG_PUSH_ERR_FORMAT, "pair retagged bad label");
    }

    /* wipe */
    OK(borg_pair_decode_uri(uri, n, &b), "pair decode for wipe");
    borg_pair_info_wipe(&b);
    CHECK(all_zero(&b, sizeof b), "pair wipe zeroes struct");
    borg_pair_info_wipe(&a);
    borg_pair_info_wipe(NULL);
}

/* ------------------------------------------------------ push-wake envelope */

static void wake_fixture(BorgPushWakePayload *w, uint8_t kind) {
    memset(w, 0, sizeof *w);
    w->version = BORG_WAKE_VERSION;
    w->kind = kind;
    w->priority = kind == BORG_WAKE_APPROVAL_NEEDED ? BORG_WAKE_PRIORITY_HIGH : BORG_WAKE_PRIORITY_NORMAL;
    RAND_bytes(w->host_id, sizeof w->host_id);
    RAND_bytes(w->session_id, sizeof w->session_id);
    w->seq = 0x0102030405060708ull + kind;
    w->approval_id = kind == BORG_WAKE_APPROVAL_NEEDED ? 0xfedcba9876543210ull : 0;
    w->created_ms = 1790000000000ull;
}

static void test_wake(void) {
    uint8_t psk[32], psk2[32], dev[16], dev2[16];
    RAND_bytes(psk, sizeof psk);
    RAND_bytes(dev, sizeof dev);
    memcpy(psk2, psk, 32);
    psk2[31] ^= 1;
    memcpy(dev2, dev, 16);
    dev2[0] ^= 0x80;

    BorgPushWakePayload w, r;
    uint8_t blob[BORG_WAKE_BLOB_LEN], blob2[BORG_WAKE_BLOB_LEN], t[BORG_WAKE_BLOB_LEN];
    size_t n = 0;
    for (uint8_t kind = BORG_WAKE_APPROVAL_NEEDED; kind <= BORG_WAKE_PING; kind++) {
        wake_fixture(&w, kind);
        OK(borg_push_seal_wake(psk, dev, &w, blob, sizeof blob, &n), "wake seal");
        CHECK(n == BORG_WAKE_BLOB_LEN, "wake blob length");
        OK(borg_push_open_wake(psk, dev, blob, n, &r), "wake open");
        CHECK(memcmp(&w, &r, sizeof w) == 0, "wake roundtrip");
        char b64[BORG_WAKE_B64_LEN + 1];
        size_t bn = 0, dn = 0;
        OK(borg_b64url_encode(blob, n, b64, sizeof b64, &bn), "wake b64");
        CHECK(bn == BORG_WAKE_B64_LEN, "wake b64 length");
        uint8_t back[BORG_WAKE_BLOB_LEN];
        OK(borg_b64url_decode(b64, bn, back, sizeof back, &dn), "wake b64 decode");
        OK(borg_push_open_wake(psk, dev, back, dn, &r), "wake open from b64");
        CHECK(memcmp(&w, &r, sizeof w) == 0, "wake b64 roundtrip");
    }
    printf("push-wake blob: %u bytes, %u base64url chars\n", (unsigned)BORG_WAKE_BLOB_LEN,
           (unsigned)BORG_WAKE_B64_LEN);

    wake_fixture(&w, BORG_WAKE_TURN_DONE);
    OK(borg_push_seal_wake(psk, dev, &w, blob, sizeof blob, &n), "wake seal 1");
    OK(borg_push_seal_wake(psk, dev, &w, blob2, sizeof blob2, &n), "wake seal 2");
    CHECK(memcmp(blob + 17, blob2 + 17, 12) != 0, "wake nonce unique");
    CHECK(memcmp(blob, blob2, sizeof blob) != 0, "wake ciphertext differs");

    CHECK_RC(borg_push_open_wake(psk2, dev, blob, n, &r), BORG_PUSH_ERR_AUTH, "wake wrong psk");
    CHECK(all_zero(&r, sizeof r), "wake output zeroed on failure");
    CHECK_RC(borg_push_open_wake(psk, dev2, blob, n, &r), BORG_PUSH_ERR_AUTH, "wake wrong device_id");
    int all_bits = 1;
    for (size_t i = 1; i < sizeof blob; i++) { /* host_id (AAD), nonce, ciphertext, tag */
        for (int bit = 0; bit < 8; bit++) {
            memcpy(t, blob, sizeof t);
            t[i] ^= (uint8_t)(1u << bit);
            if (borg_push_open_wake(psk, dev, t, sizeof t, &r) != BORG_PUSH_ERR_AUTH) all_bits = 0;
        }
    }
    CHECK(all_bits, "wake every 1-bit flip rejected");
    memcpy(t, blob, sizeof t);
    t[0] = 2;
    CHECK_RC(borg_push_open_wake(psk, dev, t, sizeof t, &r), BORG_PUSH_ERR_FORMAT, "wake bad version");
    CHECK_RC(borg_push_open_wake(psk, dev, blob, n - 1, &r), BORG_PUSH_ERR_FORMAT, "wake short blob");
    CHECK_RC(borg_push_seal_wake(psk, dev, &w, blob, n - 1, &n), BORG_PUSH_ERR_BUFFER, "wake small buffer");
    CHECK(n == BORG_WAKE_BLOB_LEN, "wake size query");

    BorgPushWakePayload bad;
    wake_fixture(&bad, BORG_WAKE_PING);
    bad.kind = 5;
    CHECK_RC(borg_push_seal_wake(psk, dev, &bad, blob, sizeof blob, &n), BORG_PUSH_ERR_ARG, "wake bad kind");
    wake_fixture(&bad, BORG_WAKE_PING);
    bad.approval_id = 9;
    CHECK_RC(borg_push_seal_wake(psk, dev, &bad, blob, sizeof blob, &n), BORG_PUSH_ERR_ARG, "wake stray approval");
    wake_fixture(&bad, BORG_WAKE_APPROVAL_NEEDED);
    bad.approval_id = 0;
    CHECK_RC(borg_push_seal_wake(psk, dev, &bad, blob, sizeof blob, &n), BORG_PUSH_ERR_ARG, "wake missing approval");
    wake_fixture(&bad, BORG_WAKE_PING);
    bad.priority = 2;
    CHECK_RC(borg_push_seal_wake(psk, dev, &bad, blob, sizeof blob, &n), BORG_PUSH_ERR_ARG, "wake bad priority");
}

/* ------------------------------------------------------ provider JWTs */

typedef struct {
    char *priv, *pub;
    size_t priv_len, pub_len;
} Pem;

static Pem gen_key(EVP_PKEY *k) {
    Pem p = {0};
    BIO *b1 = BIO_new(BIO_s_mem()), *b2 = BIO_new(BIO_s_mem());
    PEM_write_bio_PrivateKey(b1, k, NULL, NULL, 0, NULL, NULL); /* PKCS#8, like an Apple .p8 */
    PEM_write_bio_PUBKEY(b2, k);
    char *d = NULL;
    long l = BIO_get_mem_data(b1, &d);
    p.priv = malloc((size_t)l + 1);
    memcpy(p.priv, d, (size_t)l);
    p.priv[l] = 0;
    p.priv_len = (size_t)l;
    l = BIO_get_mem_data(b2, &d);
    p.pub = malloc((size_t)l + 1);
    memcpy(p.pub, d, (size_t)l);
    p.pub[l] = 0;
    p.pub_len = (size_t)l;
    BIO_free(b1);
    BIO_free(b2);
    EVP_PKEY_free(k);
    return p;
}

static void pem_free(Pem *p) {
    free(p->priv);
    free(p->pub);
}

/* Splits a JWT, decodes header and claims into NUL-terminated strings. */
static int jwt_parts(const char *jwt, char *hdr, char *claims, uint8_t *sig, size_t *sig_len) {
    const char *d1 = strchr(jwt, '.'), *d2 = d1 ? strchr(d1 + 1, '.') : NULL;
    if (!d1 || !d2 || strchr(d2 + 1, '.')) return 0;
    size_t n = 0;
    if (borg_b64url_decode(jwt, (size_t)(d1 - jwt), (uint8_t *)hdr, 1024, &n)) return 0;
    hdr[n] = 0;
    if (borg_b64url_decode(d1 + 1, (size_t)(d2 - d1 - 1), (uint8_t *)claims, 4096, &n)) return 0;
    claims[n] = 0;
    return borg_b64url_decode(d2 + 1, strlen(d2 + 1), sig, 1024, sig_len) == BORG_PUSH_OK;
}

/* Independent check: raw r||s -> DER via OpenSSL, verify with EVP. */
static int independent_es256(const Pem *k, const char *jwt, const uint8_t *raw) {
    BIO *b = BIO_new_mem_buf(k->pub, (int)k->pub_len);
    EVP_PKEY *pk = PEM_read_bio_PUBKEY(b, NULL, NULL, NULL);
    BIO_free(b);
    ECDSA_SIG *s = ECDSA_SIG_new();
    ECDSA_SIG_set0(s, BN_bin2bn(raw, 32, NULL), BN_bin2bn(raw + 32, 32, NULL));
    unsigned char *der = NULL;
    int dl = i2d_ECDSA_SIG(s, &der);
    EVP_MD_CTX *md = EVP_MD_CTX_new();
    const char *last = strrchr(jwt, '.');
    int ok = EVP_DigestVerifyInit(md, NULL, EVP_sha256(), NULL, pk) == 1 &&
             EVP_DigestVerify(md, der, (size_t)dl, (const uint8_t *)jwt, (size_t)(last - jwt)) == 1;
    EVP_MD_CTX_free(md);
    OPENSSL_free(der);
    ECDSA_SIG_free(s);
    EVP_PKEY_free(pk);
    return ok;
}

static void test_apns(void) {
    Pem k = gen_key(EVP_PKEY_Q_keygen(NULL, NULL, "EC", "P-256"));
    Pem other = gen_key(EVP_PKEY_Q_keygen(NULL, NULL, "EC", "P-256"));
    char jwt[1024], hdr[1024], claims[4096];
    uint8_t sig[1024];
    size_t n = 0, sl = 0;
    int lead_zero = 0, iters = 200, ok_all = 1;
    for (int i = 0; i < iters; i++) {
        if (borg_jwt_sign_apns_es256(k.priv, k.priv_len, "ABCDE12345", "KEYID67890", 1790000000u + (uint64_t)i,
                                     jwt, sizeof jwt, &n) != BORG_PUSH_OK ||
            strlen(jwt) != n || !jwt_parts(jwt, hdr, claims, sig, &sl) || sl != 64 ||
            borg_jwt_verify_es256(k.pub, k.pub_len, jwt, n) != BORG_PUSH_OK || !independent_es256(&k, jwt, sig)) {
            ok_all = 0;
            break;
        }
        if (sig[0] == 0 || sig[32] == 0) lead_zero++;
    }
    CHECK(ok_all, "apns sign/verify x200, 64-byte raw sig, independent verify");
    printf("ES256: %d/%d signatures had a leading-zero r or s byte\n", lead_zero, iters);

    OK(borg_jwt_sign_apns_es256(k.priv, k.priv_len, "ABCDE12345", "KEYID67890", 1790000000u, jwt, sizeof jwt, &n),
       "apns sign");
    CHECK(jwt_parts(jwt, hdr, claims, sig, &sl), "apns three parts");
    CHECK(strcmp(hdr, "{\"alg\":\"ES256\",\"kid\":\"KEYID67890\"}") == 0, "apns header json");
    CHECK(strcmp(claims, "{\"iss\":\"ABCDE12345\",\"iat\":1790000000}") == 0, "apns claims json");
    CHECK_RC(borg_jwt_verify_es256(other.pub, other.pub_len, jwt, n), BORG_PUSH_ERR_AUTH, "apns wrong key");
    int all_rejected = 1;
    for (size_t i = 0; i < n; i++) {
        if (jwt[i] == '.') continue;
        char t[1024];
        memcpy(t, jwt, n + 1);
        t[i] = (char)(t[i] == 'A' ? 'B' : 'A');
        if (borg_jwt_verify_es256(k.pub, k.pub_len, t, n) == BORG_PUSH_OK) all_rejected = 0;
    }
    CHECK(all_rejected, "apns tamper anywhere rejected");
    {
        char t[1024];
        const char *dot = strrchr(jwt, '.');
        size_t pre = (size_t)(dot + 1 - jwt), m = 0, bit_ok = 1;
        CHECK(jwt_parts(jwt, hdr, claims, sig, &sl) && sl == 64, "apns parts for bit flip");
        for (size_t bit = 0; bit < 64 * 8; bit += 5) {
            memcpy(t, jwt, pre);
            sig[bit / 8] ^= (uint8_t)(1u << (bit % 8));
            borg_b64url_encode(sig, 64, t + pre, sizeof t - pre, &m);
            sig[bit / 8] ^= (uint8_t)(1u << (bit % 8));
            if (borg_jwt_verify_es256(k.pub, k.pub_len, t, pre + m) != BORG_PUSH_ERR_AUTH) bit_ok = 0;
        }
        CHECK(bit_ok, "apns 1-bit sig flips rejected with ERR_AUTH");
    }
    CHECK_RC(borg_jwt_sign_apns_es256(k.priv, k.priv_len, "T", "K", 1, NULL, 0, &n), BORG_PUSH_ERR_BUFFER,
             "apns size query");
    CHECK_RC(borg_jwt_verify_rs256(k.pub, k.pub_len, jwt, strlen(jwt)), BORG_PUSH_ERR_FORMAT, "apns alg confusion");
    CHECK_RC(borg_jwt_sign_apns_es256("junk", 4, "T", "K", 1, jwt, sizeof jwt, &n), BORG_PUSH_ERR_FORMAT,
             "apns bad pem");
    OK(borg_jwt_sign_apns_es256(k.priv, k.priv_len, "T\"\\\n", "K", 1, jwt, sizeof jwt, &n), "apns escape sign");
    CHECK(jwt_parts(jwt, hdr, claims, sig, &sl) && strcmp(claims, "{\"iss\":\"T\\\"\\\\\\u000a\",\"iat\":1}") == 0,
          "apns json escaping");
    CHECK_RC(borg_jwt_sign_apns_es256(k.priv, k.priv_len, "T\xff", "K", 1, jwt, sizeof jwt, &n), BORG_PUSH_ERR_ARG,
             "apns invalid utf8");

    Pem p384 = gen_key(EVP_PKEY_Q_keygen(NULL, NULL, "EC", "P-384"));
    CHECK_RC(borg_jwt_sign_apns_es256(p384.priv, p384.priv_len, "T", "K", 1, jwt, sizeof jwt, &n),
             BORG_PUSH_ERR_ARG, "apns rejects P-384");
    pem_free(&p384);
    pem_free(&k);
    pem_free(&other);
}

static void test_fcm(void) {
    Pem k = gen_key(EVP_PKEY_Q_keygen(NULL, NULL, "RSA", (size_t)2048));
    Pem ec = gen_key(EVP_PKEY_Q_keygen(NULL, NULL, "EC", "P-256"));
    char jwt[2048], hdr[1024], claims[4096];
    uint8_t sig[1024];
    size_t n = 0, sl = 0;
    const char *email = "borg-push@borg-prod.iam.gserviceaccount.com";
    const char *aud = "https://oauth2.googleapis.com/token";
    const char *scope = "https://www.googleapis.com/auth/firebase.messaging";
    OK(borg_jwt_sign_fcm_rs256(k.priv, k.priv_len, email, aud, scope, 1790000000u, 1790003600u, jwt, sizeof jwt, &n),
       "fcm sign");
    CHECK(strlen(jwt) == n, "fcm length");
    CHECK(jwt_parts(jwt, hdr, claims, sig, &sl) && sl == 256, "fcm parts + 256-byte sig");
    CHECK(strcmp(hdr, "{\"alg\":\"RS256\",\"typ\":\"JWT\"}") == 0, "fcm header json");
    CHECK(strcmp(claims,
                 "{\"iss\":\"borg-push@borg-prod.iam.gserviceaccount.com\","
                 "\"scope\":\"https://www.googleapis.com/auth/firebase.messaging\","
                 "\"aud\":\"https://oauth2.googleapis.com/token\",\"iat\":1790000000,\"exp\":1790003600}") == 0,
          "fcm claims json");
    OK(borg_jwt_verify_rs256(k.pub, k.pub_len, jwt, n), "fcm verify");
    {
        BIO *b = BIO_new_mem_buf(k.pub, (int)k.pub_len);
        EVP_PKEY *pk = PEM_read_bio_PUBKEY(b, NULL, NULL, NULL);
        EVP_MD_CTX *md = EVP_MD_CTX_new();
        const char *last = strrchr(jwt, '.');
        CHECK(EVP_DigestVerifyInit(md, NULL, EVP_sha256(), NULL, pk) == 1 &&
                  EVP_DigestVerify(md, sig, sl, (const uint8_t *)jwt, (size_t)(last - jwt)) == 1,
              "fcm independent verify");
        EVP_MD_CTX_free(md);
        EVP_PKEY_free(pk);
        BIO_free(b);
    }
    int all_rejected = 1;
    for (size_t i = 0; i < n; i += 7) {
        if (jwt[i] == '.') continue;
        char t[2048];
        memcpy(t, jwt, n + 1);
        t[i] = (char)(t[i] == 'A' ? 'B' : 'A');
        if (borg_jwt_verify_rs256(k.pub, k.pub_len, t, n) == BORG_PUSH_OK) all_rejected = 0;
    }
    CHECK(all_rejected, "fcm tamper rejected");
    CHECK_RC(borg_jwt_verify_es256(ec.pub, ec.pub_len, jwt, n), BORG_PUSH_ERR_FORMAT, "fcm alg confusion");
    CHECK_RC(borg_jwt_sign_fcm_rs256(k.priv, k.priv_len, email, aud, scope, 100, 100 + 3601, jwt, sizeof jwt, &n),
             BORG_PUSH_ERR_ARG, "fcm lifetime > 1h");
    CHECK_RC(borg_jwt_sign_fcm_rs256(k.priv, k.priv_len, email, aud, scope, 100, 100, jwt, sizeof jwt, &n),
             BORG_PUSH_ERR_ARG, "fcm exp <= iat");
    CHECK_RC(borg_jwt_sign_fcm_rs256(ec.priv, ec.priv_len, email, aud, scope, 100, 200, jwt, sizeof jwt, &n),
             BORG_PUSH_ERR_ARG, "fcm rejects EC key");
    CHECK_RC(borg_jwt_sign_fcm_rs256(k.priv, k.priv_len, email, aud, scope, 100, 200, jwt, 10, &n),
             BORG_PUSH_ERR_BUFFER, "fcm small buffer");
    pem_free(&k);
    pem_free(&ec);
}

int main(void) {
    test_b64url();
    test_pair_uri();
    test_wake();
    test_apns();
    test_fcm();
    printf("%d passed, %d failed\n", g_pass, g_fail);
    return g_fail ? 1 : 0;
}
