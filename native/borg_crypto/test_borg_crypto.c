/* test_borg_crypto.c - verification suite for borg_crypto. */
#define _POSIX_C_SOURCE 200809L
#include "borg_crypto.h"

#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <zstd.h>

#include <openssl/evp.h>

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
                    borg_crypto_strerror(rc_), (int)(want));                                            \
        }                                                                                               \
    } while (0)
#define OK(expr, name) CHECK_RC(expr, BORG_CRYPTO_OK, name)

static void test_connect_box(void) {
    uint8_t pub[32], priv[32], aad[] = {1, 0, 2};
    uint8_t clear[BORG_CONNECT_BOX_MAX_CLEAR + 1] = {42}, box[BORG_CONNECT_BOX_MAX_CLEAR + BORG_CONNECT_BOX_OVERHEAD];
    uint8_t out[BORG_CONNECT_BOX_MAX_CLEAR];
    size_t n = 0, len = 0;
    int rc = borg_connect_box_keypair(pub, sizeof pub, priv, sizeof priv);
#if OPENSSL_VERSION_NUMBER < 0x30500000L || defined(OPENSSL_NO_HPKE) || defined(OPENSSL_NO_ECX)
    CHECK_RC(rc, BORG_CRYPTO_ERR_SUITE, "invitation box unsupported");
    return;
#endif
    OK(rc, "invitation keypair");
    if (rc) return;
    CHECK_RC(borg_connect_box_seal(pub, sizeof pub, aad, sizeof aad, clear, sizeof clear, box, sizeof box, &n),
             BORG_CRYPTO_ERR_LIMIT, "oversize invitation");
    OK(borg_connect_box_seal(pub, sizeof pub, aad, sizeof aad, clear, sizeof out, box, sizeof box, &n),
       "seal invitation");
    CHECK(n == sizeof box, "invitation box size");
    if (n != sizeof box) return;
    CHECK_RC(borg_connect_box_open(priv, sizeof priv - 1, aad, sizeof aad, box, n, out, sizeof out, &len),
             BORG_CRYPTO_ERR_ARG, "short invitation key");
    OK(borg_connect_box_open(priv, sizeof priv, aad, sizeof aad, box, n, out, sizeof out, &len), "open invitation");
    CHECK(len == sizeof out && !memcmp(clear, out, len), "invitation round trip");
    CHECK_RC(borg_connect_box_open(priv, sizeof priv, aad, sizeof aad - 1, box, n, out, sizeof out, &len),
             BORG_CRYPTO_ERR_AUTH, "wrong invitation context");
    CHECK(len == 0 && out[0] == 0, "no cleartext on failed open");
    box[sizeof box - 1] ^= 1;
    CHECK_RC(borg_connect_box_open(priv, sizeof priv, aad, sizeof aad, box, n, out, sizeof out, &len),
             BORG_CRYPTO_ERR_AUTH, "invalid invitation tag");
    CHECK_RC(borg_connect_box_open(priv, sizeof priv, aad, sizeof aad, box, 1, out, sizeof out, &len),
             BORG_CRYPTO_ERR_FORMAT, "short invitation box");
}

static double now_ms(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (double)ts.tv_sec * 1e3 + (double)ts.tv_nsec / 1e6;
}

/* ------------------------------------------------------------- fixtures */

typedef struct {
    uint16_t suite;
    BorgIdentity *host, *client;          /* private */
    BorgIdentity *host_pub, *client_pub;  /* root-verified public views */
    uint8_t psk[BORG_PSK_LEN];
} Pair;

static BorgIdentity *public_view(const BorgIdentity *id) {
    uint8_t buf[BORG_IDENTITY_PUBLIC_MAX_LEN];
    size_t len = 0;
    BorgIdentity *pub = NULL;
    OK(borg_identity_serialize_public(id, buf, sizeof buf, &len), "serialize public");
    OK(borg_identity_deserialize_public(buf, len, &pub), "deserialize public");
    return pub;
}

static void pair_init(Pair *p, uint16_t suite) {
    memset(p, 0, sizeof(*p));
    p->suite = suite;
    OK(borg_identity_generate(suite, NULL, &p->host), "gen host");
    OK(borg_identity_generate(suite, NULL, &p->client), "gen client");
    p->host_pub = public_view(p->host);
    p->client_pub = public_view(p->client);
    OK(borg_psk_generate(p->psk), "psk");
}

static void pair_free(Pair *p) {
    borg_identity_free(p->host);
    borg_identity_free(p->client);
    borg_identity_free(p->host_pub);
    borg_identity_free(p->client_pub);
}

typedef struct {
    uint8_t ch[BORG_HANDSHAKE_MAX_MSG_LEN], sh[BORG_HANDSHAKE_MAX_MSG_LEN], cf[BORG_HANDSHAKE_MAX_MSG_LEN];
    size_t ch_len, sh_len, cf_len;
    BorgHandshake *c, *s;
    BorgAeadChannel *cch, *sch;
} Flight;

typedef enum { TAMPER_NONE, TAMPER_CH, TAMPER_SH, TAMPER_CF } TamperAt;

/* Runs the full 1-RTT handshake. tamper flips one bit at `offset` (negative = from end) of the chosen flight.
 * Returns the first failing rc (or OK). client_psk may differ from the server's. */
static int run_handshake(Pair *p, const uint8_t *client_psk, TamperAt at, long offset, Flight *f) {
    memset(f, 0, sizeof(*f));
    int rc = borg_handshake_new_client(p->suite, p->client, p->host_pub, client_psk ? client_psk : p->psk, &f->c);
    if (rc) return rc;
    if ((rc = borg_handshake_client_init(f->c, f->ch, sizeof f->ch, &f->ch_len))) return rc;
    if (at == TAMPER_CH) f->ch[offset < 0 ? (long)f->ch_len + offset : offset] ^= 0x01;

    /* Server side: look up the client by device id from the hello. */
    uint16_t suite = 0;
    uint8_t dev[16], want[16];
    if ((rc = borg_handshake_peek_client_hello(f->ch, f->ch_len, &suite, dev))) return rc;
    borg_identity_device_id(p->client_pub, want);
    if (memcmp(dev, want, 16) != 0) return BORG_CRYPTO_ERR_AUTH;
    if ((rc = borg_handshake_new_server(p->host, p->client_pub, p->psk, &f->s))) return rc;
    if ((rc = borg_handshake_server_respond(f->s, f->ch, f->ch_len, f->sh, sizeof f->sh, &f->sh_len))) return rc;
    if (at == TAMPER_SH) f->sh[offset < 0 ? (long)f->sh_len + offset : offset] ^= 0x01;
    if ((rc = borg_handshake_client_finish(f->c, f->sh, f->sh_len, f->cf, sizeof f->cf, &f->cf_len, &f->cch))) return rc;
    if (at == TAMPER_CF) f->cf[offset < 0 ? (long)f->cf_len + offset : offset] ^= 0x01;
    return borg_handshake_server_finish(f->s, f->cf, f->cf_len, &f->sch);
}

static void flight_free(Flight *f) {
    borg_handshake_free(f->c);
    borg_handshake_free(f->s);
    borg_aead_free(f->cch);
    borg_aead_free(f->sch);
}

static uint8_t wire[BORG_FRAME_MAX_PAYLOAD + BORG_FRAME_OVERHEAD];
static uint8_t pt[BORG_FRAME_MAX_PAYLOAD];
static uint8_t msg[BORG_FRAME_MAX_PAYLOAD];

static int send_recv(BorgAeadChannel *tx, BorgAeadChannel *rx, uint8_t lane, uint16_t stream, uint8_t flags,
                     size_t len, uint8_t fill) {
    size_t wl = 0, pl = 0;
    BorgFrameHeader h;
    memset(msg, fill, len);
    int rc = borg_aead_seal(tx, lane, 7, stream, flags, msg, len, wire, sizeof wire, &wl);
    if (rc) return rc;
    if ((rc = borg_aead_open(rx, wire, wl, &h, pt, sizeof pt, &pl))) return rc;
    if (pl != len || memcmp(pt, msg, len) != 0 || h.lane != lane || h.stream_id != stream || h.flags != flags ||
        h.kind != 7 || h.payload_len != len || h.version != BORG_FRAME_VERSION)
        return -100;
    return BORG_CRYPTO_OK;
}

/* ---------------------------------------------------------------- tests */

static void test_suite_handshake(uint16_t suite) {
    Pair p;
    pair_init(&p, suite);
    Flight f;
    OK(run_handshake(&p, NULL, TAMPER_NONE, 0, &f), "handshake");
    CHECK(f.cch && f.sch, "channels produced");
    if (!f.cch || !f.sch) {
        flight_free(&f);
        pair_free(&p);
        return;
    }
    static const size_t sizes[] = {0, 1, 63, 512, 4096, 16384, BORG_FRAME_MAX_PAYLOAD};
    for (unsigned lane = 0; lane < 4; lane++)
        for (size_t i = 0; i < sizeof sizes / sizeof sizes[0]; i++) {
            size_t len = lane == BORG_LANE_BULK && sizes[i] > BORG_FRAME_BULK_MAX_PAYLOAD ? 4096 : sizes[i];
            OK(send_recv(f.cch, f.sch, (uint8_t)lane, (uint16_t)(lane * 100 + i), BORG_FRAME_FLAG_ZSTD, len,
                         (uint8_t)i), "c2s frame");
            OK(send_recv(f.sch, f.cch, (uint8_t)lane, (uint16_t)(lane * 100 + i), BORG_FRAME_FLAG_FIN, len,
                         (uint8_t)(i + 1)), "s2c frame");
        }
    /* Directions use independent keys: a c2s frame does not open on the client's own rx side. */
    size_t wl, pl;
    BorgFrameHeader h;
    OK(borg_aead_seal(f.cch, 0, 1, 1, 0, msg, 32, wire, sizeof wire, &wl), "seal");
    CHECK(borg_aead_open(f.cch, wire, wl, &h, pt, sizeof pt, &pl) != BORG_CRYPTO_OK, "reflected frame rejected");
    OK(borg_aead_open(f.sch, wire, wl, &h, pt, sizeof pt, &pl), "frame opens at peer");

    double t0 = now_ms();
    int iters = 40;
    for (int i = 0; i < iters; i++) {
        Flight g;
        OK(run_handshake(&p, NULL, TAMPER_NONE, 0, &g), "bench handshake");
        flight_free(&g);
    }
    double avg = (now_ms() - t0) / iters;
    printf("[handshake 0x%04x] ClientHello=%zu B ServerHello=%zu B ClientFinish=%zu B total=%.2f KiB, "
           "%.3f ms/handshake (both ends), 2x%zu frames OK\n",
           suite, f.ch_len, f.sh_len, f.cf_len, (double)(f.ch_len + f.sh_len + f.cf_len) / 1024.0, avg,
           (size_t)(4 * (sizeof sizes / sizeof sizes[0])));
    flight_free(&f);
    pair_free(&p);
}

static void test_identity_serialization(void) {
    BorgIdentity *id = NULL, *back = NULL, *pubv = NULL;
    uint8_t dev[16] = {1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16}, got[16];
    OK(borg_identity_generate(BORG_SUITE_HIGH, dev, &id), "gen with device id");
    OK(borg_identity_device_id(id, got), "device id");
    CHECK(memcmp(dev, got, 16) == 0, "device id kept");
    uint8_t priv[BORG_IDENTITY_PRIVATE_LEN], pub1[BORG_IDENTITY_PUBLIC_MAX_LEN], pub2[BORG_IDENTITY_PUBLIC_MAX_LEN];
    size_t len = 0, l1 = 0, l2 = 0;
    CHECK_RC(borg_identity_serialize_private(id, NULL, 0, &len), BORG_CRYPTO_ERR_BUFFER, "size query");
    CHECK(len == BORG_IDENTITY_PRIVATE_LEN, "private len");
    OK(borg_identity_serialize_private(id, priv, sizeof priv, &len), "serialize private");
    OK(borg_identity_deserialize_private(priv, len, &back), "deserialize private");
    OK(borg_identity_serialize_public(id, pub1, sizeof pub1, &l1), "pub1");
    OK(borg_identity_serialize_public(back, pub2, sizeof pub2, &l2), "pub2");
    CHECK(l1 == l2 && l1 == BORG_IDENTITY_PUBLIC_MAX_LEN && memcmp(pub1, pub2, l1) == 0, "private roundtrip keeps keys");
    CHECK(borg_identity_has_private(back) && borg_identity_suite(back) == BORG_SUITE_HIGH, "roundtrip suite/private");
    OK(borg_identity_deserialize_public(pub1, l1, &pubv), "pub view");
    CHECK(!borg_identity_has_private(pubv), "public view has no private key");
    priv[6] = 0;
    BorgIdentity *bad = NULL;
    CHECK_RC(borg_identity_deserialize_private(priv, len, &bad), BORG_CRYPTO_ERR_SUITE, "suite 0 private rejected");
    pub1[6] = 0;
    CHECK_RC(borg_identity_deserialize_public(pub1, l1, &bad), BORG_CRYPTO_ERR_SUITE, "suite 0 public rejected");
    CHECK_RC(borg_identity_deserialize_public(pub2, l2 - 1, &bad), BORG_CRYPTO_ERR_FORMAT, "truncated public");
    CHECK_RC(borg_identity_generate(0x0000, NULL, &bad), BORG_CRYPTO_ERR_SUITE, "generate suite 0");
    CHECK_RC(borg_identity_generate(0x0003, NULL, &bad), BORG_CRYPTO_ERR_SUITE, "generate unknown suite");
    /* Deserialized private identity signs DPoP tokens the public view accepts. */
    BorgJtiCache *cache = NULL;
    OK(borg_jti_cache_new(8, &cache), "cache");
    char tok[BORG_DPOP_MAX_TOKEN_LEN];
    size_t tl;
    uint8_t host[16] = {0};
    OK(borg_dpop_sign(back, host, 1000, 61000, NULL, tok, sizeof tok, &tl), "dpop by restored identity");
    OK(borg_dpop_verify(pubv, tok, tl, host, 2000, 0, cache, NULL), "dpop verify restored");
    borg_jti_cache_free(cache);
    borg_identity_free(id);
    borg_identity_free(back);
    borg_identity_free(pubv);
}

static void test_root_certs(void) {
    BorgRootKey *root = NULL, *root2 = NULL, *restored = NULL;
    BorgIdentity *op = NULL, *op_rot = NULL;
    OK(borg_root_generate(&root), "root gen");
    OK(borg_identity_generate(BORG_SUITE_STANDARD, NULL, &op), "op gen");
    uint8_t rpub[32], rpub2[32], body[BORG_IDENTITY_PUBLIC_MAX_LEN], body_rot[BORG_IDENTITY_PUBLIC_MAX_LEN];
    static uint8_t sig[BORG_ROOT_CERT_SIG_LEN], sig_rot[BORG_ROOT_CERT_SIG_LEN], sig_restored[BORG_ROOT_CERT_SIG_LEN];
    size_t rl, bl, bl_rot, sl;
    OK(borg_root_export_public(root, rpub, sizeof rpub, &rl), "root pub");
    OK(borg_identity_serialize_public(op, body, sizeof body, &bl), "op body");
    double t0 = now_ms();
    OK(borg_root_sign_cert(root, body, bl, sig, sizeof sig, &sl), "sign cert");
    double t1 = now_ms();
    OK(borg_root_verify_cert(rpub, rl, body, bl, sig, sl), "verify cert");
    double t2 = now_ms();
    printf("[SLH-DSA-SHAKE-128f root] pub=%zu B sig=%zu B sign=%.2f ms verify=%.2f ms\n", rl, sl, t1 - t0, t2 - t1);
    body[40] ^= 0x01;
    CHECK_RC(borg_root_verify_cert(rpub, rl, body, bl, sig, sl), BORG_CRYPTO_ERR_AUTH, "tampered cert body rejected");
    body[40] ^= 0x01;
    sig[1000] ^= 0x01;
    CHECK_RC(borg_root_verify_cert(rpub, rl, body, bl, sig, sl), BORG_CRYPTO_ERR_AUTH, "tampered SLH-DSA sig rejected");
    sig[1000] ^= 0x01;
    CHECK_RC(borg_root_verify_cert(rpub, rl, body, bl, sig, sl - 1), BORG_CRYPTO_ERR_FORMAT, "short sig rejected");

    /* Operational key rotation under the same root. */
    OK(borg_identity_generate(BORG_SUITE_STANDARD, NULL, &op_rot), "rotated op gen");
    OK(borg_identity_serialize_public(op_rot, body_rot, sizeof body_rot, &bl_rot), "rotated body");
    OK(borg_root_sign_cert(root, body_rot, bl_rot, sig_rot, sizeof sig_rot, &sl), "sign rotated");
    OK(borg_root_verify_cert(rpub, rl, body_rot, bl_rot, sig_rot, sl), "rotated cert verifies");
    CHECK_RC(borg_root_verify_cert(rpub, rl, body_rot, bl_rot, sig, sl), BORG_CRYPTO_ERR_AUTH,
             "old cert sig does not cover rotated identity");

    /* Root rotation: old certs fail under the new root. */
    OK(borg_root_generate(&root2), "root2 gen");
    OK(borg_root_export_public(root2, rpub2, sizeof rpub2, &rl), "root2 pub");
    CHECK_RC(borg_root_verify_cert(rpub2, rl, body, bl, sig, sl), BORG_CRYPTO_ERR_AUTH, "old-root cert rejected by new root");

    /* Root private serialization roundtrip. */
    uint8_t rpriv[BORG_ROOT_PRIVATE_LEN], rpub3[32];
    size_t rpl, rl3;
    OK(borg_root_serialize_private(root, rpriv, sizeof rpriv, &rpl), "root serialize");
    OK(borg_root_deserialize_private(rpriv, rpl, &restored), "root deserialize");
    OK(borg_root_export_public(restored, rpub3, sizeof rpub3, &rl3), "restored pub");
    CHECK(memcmp(rpub, rpub3, 32) == 0, "restored root pub matches");
    OK(borg_root_sign_cert(restored, body, bl, sig_restored, sizeof sig_restored, &sl), "restored root signs");
    OK(borg_root_verify_cert(rpub, rl, body, bl, sig_restored, sl), "restored root cert verifies");
    uint8_t junk[10] = {0};
    CHECK_RC(borg_root_sign_cert(root, junk, sizeof junk, sig, sizeof sig, &sl), BORG_CRYPTO_ERR_FORMAT,
             "root refuses to sign non-identity data");
    borg_root_free(root);
    borg_root_free(root2);
    borg_root_free(restored);
    borg_identity_free(op);
    borg_identity_free(op_rot);
}

static void test_rekey(void) {
    Pair p;
    pair_init(&p, BORG_SUITE_STANDARD);
    Flight f;
    OK(run_handshake(&p, NULL, TAMPER_NONE, 0, &f), "handshake");
    BorgAeadChannel *c = f.cch, *s = f.sch;
    size_t wl, pl;
    BorgFrameHeader h;
    uint32_t te, re;

    CHECK(!borg_aead_needs_rekey(c), "fresh channel needs no rekey");
    CHECK_RC(borg_aead_set_rekey_limits(c, BORG_REKEY_MAX_FRAMES + 1, 0), BORG_CRYPTO_ERR_ARG, "limit above default");
    OK(borg_aead_set_rekey_limits(c, 4, 0), "frame limit 4");
    for (int i = 0; i < 4; i++) OK(send_recv(c, s, 1, 1, 0, 100, (uint8_t)i), "epoch0 frame");
    CHECK(borg_aead_needs_rekey(c), "needs rekey after 4 frames");

    /* Keep an epoch-0 frame (already delivered) for later replay. */
    static uint8_t old_wire[200];
    size_t old_len;
    OK(borg_aead_seal(c, 1, 1, 1, 0, msg, 100, old_wire, sizeof old_wire, &old_len), "epoch0 frame kept");
    OK(borg_aead_open(s, old_wire, old_len, &h, pt, sizeof pt, &pl), "epoch0 frame opened");

    OK(borg_aead_rekey(c), "rekey");
    OK(borg_aead_rekey(c), "second rekey before announce is a no-op");
    borg_aead_epochs(c, &te, NULL);
    CHECK(te == 1 && !borg_aead_needs_rekey(c), "tx epoch 1, budget reset");

    /* First frame of epoch 1 announces the update; stripping the announce bit breaks auth. */
    OK(borg_aead_seal(c, 1, 1, 1, 0, msg, 100, wire, sizeof wire, &wl), "epoch1 frame");
    wire[0] ^= 0x04;
    CHECK_RC(borg_aead_open(s, wire, wl, &h, pt, sizeof pt, &pl), BORG_CRYPTO_ERR_AUTH, "stripped key-update rejected");
    wire[0] ^= 0x04;
    OK(borg_aead_open(s, wire, wl, &h, pt, sizeof pt, &pl), "receiver follows epoch 1");
    CHECK(h.flags == 0, "internal key-update flag hidden");
    borg_aead_epochs(s, NULL, &re);
    CHECK(re == 1, "rx epoch 1");
    CHECK_RC(borg_aead_open(s, wire, wl, &h, pt, sizeof pt, &pl), BORG_CRYPTO_ERR_REPLAY, "epoch-start replay rejected");

    /* Old-epoch frames are rejected after rekey: replayed, or re-sequenced to the expected slot. */
    CHECK_RC(borg_aead_open(s, old_wire, old_len, &h, pt, sizeof pt, &pl), BORG_CRYPTO_ERR_REPLAY,
             "old epoch replay rejected");
    old_wire[8] = 6; /* next expected seq */
    CHECK_RC(borg_aead_open(s, old_wire, old_len, &h, pt, sizeof pt, &pl), BORG_CRYPTO_ERR_AUTH,
             "old-epoch frame at current seq rejected");
    old_wire[0] |= 0x04;
    CHECK_RC(borg_aead_open(s, old_wire, old_len, &h, pt, sizeof pt, &pl), BORG_CRYPTO_ERR_AUTH,
             "old-epoch frame posing as epoch start rejected");

    /* Several further epochs in both directions, independently. */
    for (uint32_t e = 2; e <= 5; e++) {
        OK(borg_aead_rekey(c), "rekey c2s");
        for (int i = 0; i < 3; i++) OK(send_recv(c, s, 0, 2, 0, 64, (uint8_t)e), "c2s after rekey");
        if (e % 2) {
            OK(borg_aead_rekey(s), "rekey s2c");
        }
        OK(send_recv(s, c, 0, 2, 0, 64, (uint8_t)e), "s2c");
    }
    borg_aead_epochs(c, &te, &re);
    CHECK(te == 5 && re == 2, "client epochs tx=5 rx=2");
    borg_aead_epochs(s, &te, &re);
    CHECK(te == 2 && re == 5, "server epochs tx=2 rx=5");

    /* Byte budget triggers too. */
    OK(borg_aead_rekey(s), "fresh server epoch");
    OK(borg_aead_set_rekey_limits(s, 0, 1000), "byte limit");
    for (int i = 0; i < 2; i++) OK(send_recv(s, c, 3, 9, 0, 499, 1), "bulk");
    CHECK(!borg_aead_needs_rekey(s), "998 bytes under budget");
    OK(send_recv(s, c, 3, 9, 0, 2, 1), "bulk");
    CHECK(borg_aead_needs_rekey(s), "byte budget reached");
    printf("[rekey] epoch transitions c2s 0->5, s2c 0->2; old-epoch frames rejected\n");
    flight_free(&f);
    pair_free(&p);
}

static void test_handshake_negative(uint16_t suite) {
    Pair p;
    pair_init(&p, suite);
    Flight f;
    uint8_t wrong_psk[32];
    memcpy(wrong_psk, p.psk, 32);
    wrong_psk[0] ^= 0x40;
    CHECK_RC(run_handshake(&p, wrong_psk, TAMPER_NONE, 0, &f), BORG_CRYPTO_ERR_AUTH, "wrong PSK rejected");
    CHECK(!f.cch && !f.sch, "no channel on wrong PSK");
    flight_free(&f);

    const long kem_ct_off = 4 + 32 + 10;
    const long ed_sig_off_sh = 4 + 32 + (suite == BORG_SUITE_STANDARD ? 1120 : 1624) + 5;
    const long pq_sig_off_sh = ed_sig_off_sh + 64 + 100;
    CHECK_RC(run_handshake(&p, NULL, TAMPER_SH, kem_ct_off, &f), BORG_CRYPTO_ERR_AUTH, "tampered KEM ct rejected");
    flight_free(&f);
    CHECK_RC(run_handshake(&p, NULL, TAMPER_SH, ed_sig_off_sh, &f), BORG_CRYPTO_ERR_AUTH, "tampered server Ed25519 sig");
    flight_free(&f);
    CHECK_RC(run_handshake(&p, NULL, TAMPER_SH, pq_sig_off_sh, &f), BORG_CRYPTO_ERR_AUTH, "tampered server ML-DSA sig");
    flight_free(&f);
    CHECK_RC(run_handshake(&p, NULL, TAMPER_SH, 10, &f), BORG_CRYPTO_ERR_AUTH, "tampered server nonce");
    flight_free(&f);
    CHECK_RC(run_handshake(&p, NULL, TAMPER_SH, -3, &f), BORG_CRYPTO_ERR_AUTH, "tampered server confirm");
    flight_free(&f);
    CHECK_RC(run_handshake(&p, NULL, TAMPER_CH, -20, &f), BORG_CRYPTO_ERR_AUTH, "tampered client KEM pub (MITM)");
    flight_free(&f);
    CHECK_RC(run_handshake(&p, NULL, TAMPER_CH, 4 + 32 + 1, &f), BORG_CRYPTO_ERR_AUTH, "unknown client device");
    flight_free(&f);
    CHECK_RC(run_handshake(&p, NULL, TAMPER_CF, 4 + 3, &f), BORG_CRYPTO_ERR_AUTH, "tampered client Ed25519 sig");
    flight_free(&f);
    CHECK_RC(run_handshake(&p, NULL, TAMPER_CF, 4 + 64 + 200, &f), BORG_CRYPTO_ERR_AUTH, "tampered client ML-DSA sig");
    flight_free(&f);
    CHECK_RC(run_handshake(&p, NULL, TAMPER_CF, -1, &f), BORG_CRYPTO_ERR_AUTH, "tampered client confirm");
    flight_free(&f);
    CHECK_RC(run_handshake(&p, NULL, TAMPER_CF, 0, &f), BORG_CRYPTO_ERR_FORMAT, "nonzero client finish flags");
    flight_free(&f);

    /* Wrong peer identity (impostor host with valid-looking keys). */
    BorgIdentity *impostor = NULL;
    OK(borg_identity_generate(suite, NULL, &impostor), "impostor");
    BorgIdentity *saved = p.host;
    p.host = impostor;
    CHECK_RC(run_handshake(&p, NULL, TAMPER_NONE, 0, &f), BORG_CRYPTO_ERR_AUTH, "impostor host rejected");
    flight_free(&f);
    p.host = saved;
    borg_identity_free(impostor);

    /* Downgrade: 0x0000 / unknown / mismatched suites. */
    BorgHandshake *hs = NULL;
    CHECK_RC(borg_handshake_new_client(0x0000, p.client, p.host_pub, p.psk, &hs), BORG_CRYPTO_ERR_SUITE,
             "client suite 0x0000 rejected");
    CHECK_RC(borg_handshake_new_client(0x0003, p.client, p.host_pub, p.psk, &hs), BORG_CRYPTO_ERR_SUITE,
             "client unknown suite rejected");
    uint16_t other = suite == BORG_SUITE_STANDARD ? BORG_SUITE_HIGH : BORG_SUITE_STANDARD;
    CHECK_RC(borg_handshake_new_client(other, p.client, p.host_pub, p.psk, &hs), BORG_CRYPTO_ERR_SUITE,
             "suite/identity mismatch rejected");
    for (int variant = 0; variant < 3; variant++) {
        uint16_t forged = variant == 0 ? 0x0000 : variant == 1 ? 0xFFFF : other;
        memset(&f, 0, sizeof f);
        OK(borg_handshake_new_client(suite, p.client, p.host_pub, p.psk, &f.c), "client");
        OK(borg_handshake_client_init(f.c, f.ch, sizeof f.ch, &f.ch_len), "init");
        OK(borg_handshake_new_server(p.host, p.client_pub, p.psk, &f.s), "server");
        uint8_t ch2[BORG_HANDSHAKE_MAX_MSG_LEN];
        memcpy(ch2, f.ch, f.ch_len);
        ch2[0] = (uint8_t)forged;
        ch2[1] = (uint8_t)(forged >> 8);
        uint16_t ps;
        uint8_t dv[16];
        if (variant < 2)
            CHECK_RC(borg_handshake_peek_client_hello(ch2, f.ch_len, &ps, dv), BORG_CRYPTO_ERR_SUITE, "peek downgrade");
        CHECK_RC(borg_handshake_server_respond(f.s, ch2, f.ch_len, f.sh, sizeof f.sh, &f.sh_len),
                 BORG_CRYPTO_ERR_SUITE,
                 "server rejects downgraded ClientHello");
        borg_handshake_free(f.s);
        f.s = NULL;
        OK(borg_handshake_new_server(p.host, p.client_pub, p.psk, &f.s), "server2");
        OK(borg_handshake_server_respond(f.s, f.ch, f.ch_len, f.sh, sizeof f.sh, &f.sh_len), "respond");
        f.sh[0] = (uint8_t)forged;
        f.sh[1] = (uint8_t)(forged >> 8);
        CHECK_RC(borg_handshake_client_finish(f.c, f.sh, f.sh_len, f.cf, sizeof f.cf, &f.cf_len, &f.cch),
                 BORG_CRYPTO_ERR_SUITE, "client rejects downgraded ServerHello");
        flight_free(&f);
    }

    /* Out-of-order / wrong-role state transitions. */
    memset(&f, 0, sizeof f);
    OK(borg_handshake_new_client(suite, p.client, p.host_pub, p.psk, &f.c), "client");
    OK(borg_handshake_new_server(p.host, p.client_pub, p.psk, &f.s), "server");
    CHECK_RC(borg_handshake_client_finish(f.c, f.sh, 100, f.cf, sizeof f.cf, &f.cf_len, &f.cch), BORG_CRYPTO_ERR_STATE,
             "client_finish before init");
    CHECK_RC(borg_handshake_server_finish(f.s, f.cf, 100, &f.sch), BORG_CRYPTO_ERR_STATE, "server_finish before respond");
    CHECK_RC(borg_handshake_server_respond(f.c, f.ch, 100, f.sh, sizeof f.sh, &f.sh_len), BORG_CRYPTO_ERR_STATE,
             "client cannot respond");
    CHECK_RC(borg_handshake_client_init(f.s, f.ch, sizeof f.ch, &f.ch_len), BORG_CRYPTO_ERR_STATE,
             "server cannot client_init");
    size_t need = 0;
    CHECK_RC(borg_handshake_client_init(f.c, f.ch, 10, &need), BORG_CRYPTO_ERR_BUFFER, "small buffer");
    CHECK(need == (suite == BORG_SUITE_STANDARD ? 1268u : 1676u), "ClientHello size reported");
    OK(borg_handshake_client_init(f.c, f.ch, sizeof f.ch, &f.ch_len), "init after size query");
    CHECK_RC(borg_handshake_client_init(f.c, f.ch, sizeof f.ch, &f.ch_len), BORG_CRYPTO_ERR_STATE, "init twice");
    OK(borg_handshake_server_respond(f.s, f.ch, f.ch_len, f.sh, sizeof f.sh, &f.sh_len), "respond");
    CHECK_RC(borg_handshake_server_respond(f.s, f.ch, f.ch_len, f.sh, sizeof f.sh, &f.sh_len), BORG_CRYPTO_ERR_STATE,
             "respond twice");
    CHECK_RC(borg_handshake_server_finish(f.c, f.cf, 100, &f.sch), BORG_CRYPTO_ERR_STATE, "client cannot server_finish");
    OK(borg_handshake_client_finish(f.c, f.sh, f.sh_len, f.cf, sizeof f.cf, &f.cf_len, &f.cch), "finish");
    BorgAeadChannel *again = NULL;
    CHECK_RC(borg_handshake_client_finish(f.c, f.sh, f.sh_len, f.cf, sizeof f.cf, &f.cf_len, &again),
             BORG_CRYPTO_ERR_STATE, "finish twice");
    CHECK(again == NULL, "no channel from repeated finish");
    OK(borg_handshake_server_finish(f.s, f.cf, f.cf_len, &f.sch), "server finish");
    CHECK_RC(borg_handshake_server_finish(f.s, f.cf, f.cf_len, &f.sch), BORG_CRYPTO_ERR_STATE, "server finish twice");
    flight_free(&f);

    /* Failure is terminal. */
    CHECK_RC(run_handshake(&p, NULL, TAMPER_SH, ed_sig_off_sh, &f), BORG_CRYPTO_ERR_AUTH, "tamper");
    CHECK_RC(borg_handshake_client_finish(f.c, f.sh, f.sh_len, f.cf, sizeof f.cf, &f.cf_len, &f.cch),
             BORG_CRYPTO_ERR_STATE, "failed handshake is terminal");
    flight_free(&f);
    pair_free(&p);
}

static void test_aead_negative(void) {
    Pair p;
    pair_init(&p, BORG_SUITE_STANDARD);
    Flight f;
    OK(run_handshake(&p, NULL, TAMPER_NONE, 0, &f), "handshake");
    BorgAeadChannel *c = f.cch, *s = f.sch;
    size_t wl, pl;
    BorgFrameHeader h;
    memset(msg, 0xA5, 256);
    OK(borg_aead_seal(c, 0, 3, 42, 0, msg, 256, wire, sizeof wire, &wl), "seal");
    static const int hdr_bytes[] = {0, 1, 2, 6, 7, 8};
    for (size_t i = 0; i < sizeof hdr_bytes / sizeof hdr_bytes[0]; i++) {
        uint8_t bit = hdr_bytes[i] == 0 ? 0x01 : hdr_bytes[i] == 1 ? 0x02 : hdr_bytes[i] == 8 ? 0x00 : 0x10;
        if (!bit) continue;
        wire[hdr_bytes[i]] ^= bit;
        CHECK_RC(borg_aead_open(s, wire, wl, &h, pt, sizeof pt, &pl), BORG_CRYPTO_ERR_AUTH, "AAD header tamper");
        wire[hdr_bytes[i]] ^= bit;
    }
    wire[1] = 4;
    CHECK_RC(borg_aead_open(s, wire, wl, &h, pt, sizeof pt, &pl), BORG_CRYPTO_ERR_FORMAT, "lane 4 rejected");
    wire[1] = 0;
    wire[3] = 1;
    CHECK_RC(borg_aead_open(s, wire, wl, &h, pt, sizeof pt, &pl), BORG_CRYPTO_ERR_FORMAT, "reserved byte rejected");
    wire[3] = 0;
    wire[0] ^= 0x20;
    CHECK_RC(borg_aead_open(s, wire, wl, &h, pt, sizeof pt, &pl), BORG_CRYPTO_ERR_FORMAT, "bad version rejected");
    wire[0] ^= 0x20;
    wire[50] ^= 0x01;
    CHECK_RC(borg_aead_open(s, wire, wl, &h, pt, sizeof pt, &pl), BORG_CRYPTO_ERR_AUTH, "ciphertext tamper");
    for (size_t i = 0; i < 256; i++)
        if (pt[i]) {
            CHECK(0, "plaintext wiped after failed open");
            break;
        }
    wire[50] ^= 0x01;
    wire[wl - 1] ^= 0x80;
    CHECK_RC(borg_aead_open(s, wire, wl, &h, pt, sizeof pt, &pl), BORG_CRYPTO_ERR_AUTH, "tag tamper");
    wire[wl - 1] ^= 0x80;
    CHECK_RC(borg_aead_open(s, wire, wl - 1, &h, pt, sizeof pt, &pl), BORG_CRYPTO_ERR_FORMAT, "truncated frame");
    CHECK_RC(borg_aead_open(s, wire, wl, &h, pt, 10, &pl), BORG_CRYPTO_ERR_BUFFER, "small payload buffer");
    OK(borg_aead_open(s, wire, wl, &h, pt, sizeof pt, &pl), "legit frame after failures");
    CHECK(h.seq == 0 && h.stream_id == 42 && h.kind == 3 && pl == 256, "header decoded");
    CHECK_RC(borg_aead_open(s, wire, wl, &h, pt, sizeof pt, &pl), BORG_CRYPTO_ERR_REPLAY, "frame replay rejected");

    static uint8_t w1[300], w2[300];
    size_t l1, l2;
    OK(borg_aead_seal(c, 0, 3, 42, 0, msg, 100, w1, sizeof w1, &l1), "seal seq1");
    OK(borg_aead_seal(c, 0, 3, 42, 0, msg, 100, w2, sizeof w2, &l2), "seal seq2");
    CHECK_RC(borg_aead_open(s, w2, l2, &h, pt, sizeof pt, &pl), BORG_CRYPTO_ERR_SEQ_GAP, "seq gap detected");
    OK(borg_aead_open(s, w1, l1, &h, pt, sizeof pt, &pl), "seq1");
    OK(borg_aead_open(s, w2, l2, &h, pt, sizeof pt, &pl), "seq2");
    CHECK_RC(borg_aead_open(s, w1, l1, &h, pt, sizeof pt, &pl), BORG_CRYPTO_ERR_REPLAY, "older replay rejected");

    CHECK_RC(borg_aead_seal(c, 3, 0, 1, 0, msg, 4097, wire, sizeof wire, &wl), BORG_CRYPTO_ERR_LIMIT,
             "bulk lane 4 KiB cap");
    CHECK_RC(borg_aead_seal(c, 4, 0, 1, 0, msg, 10, wire, sizeof wire, &wl), BORG_CRYPTO_ERR_ARG, "lane 4 seal");
    CHECK_RC(borg_aead_seal(c, 0, 0, 1, 0x04, msg, 10, wire, sizeof wire, &wl), BORG_CRYPTO_ERR_ARG,
             "internal flag not settable");
    CHECK_RC(borg_aead_seal(c, 0, 0, 1, 0, msg, 10, wire, 41, &wl), BORG_CRYPTO_ERR_BUFFER, "small wire buffer");
    CHECK(wl == 42, "wire size reported");
    OK(send_recv(c, s, 0, 1, 0, 10, 3), "channel intact after rejected seals");

    printf("[aead] header/ciphertext/tag tamper, replay, gap, bulk cap, format checks OK\n");
    flight_free(&f);
    pair_free(&p);
}

static void test_dpop(uint16_t suite) {
    BorgIdentity *dev = NULL, *dev_pub = NULL, *other = NULL;
    OK(borg_identity_generate(suite, NULL, &dev), "dpop identity");
    dev_pub = public_view(dev);
    OK(borg_identity_generate(suite, NULL, &other), "other identity");
    BorgJtiCache *cache = NULL;
    OK(borg_jti_cache_new(1024, &cache), "jti cache");
    uint8_t host[16], wrong_host[16], jti[16], did[16], did2[16];
    borg_random_bytes(host, 16);
    memcpy(wrong_host, host, 16);
    wrong_host[0] ^= 1;
    const uint64_t now = 1800000000000ull, S = 1000;
    static char tok[BORG_DPOP_MAX_TOKEN_LEN];
    size_t tl;
    BorgDpopClaims cl;

    OK(borg_dpop_sign(dev, host, now, now + 60 * S, jti, tok, sizeof tok, &tl), "sign");
    CHECK(strlen(tok) == tl && strspn(tok, "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_") == tl,
          "base64url token");
    OK(borg_dpop_peek_device_id(tok, tl, did), "peek");
    borg_identity_device_id(dev, did2);
    CHECK(memcmp(did, did2, 16) == 0, "peek device id");
    OK(borg_dpop_verify(dev_pub, tok, tl, host, now, 0, cache, &cl), "valid token");
    CHECK(cl.iat_ms == now && cl.exp_ms == now + 60 * S && memcmp(cl.jti, jti, 16) == 0 && cl.suite == suite &&
              memcmp(cl.host_id, host, 16) == 0 && memcmp(cl.device_id, did2, 16) == 0,
          "claims");
    CHECK_RC(borg_dpop_verify(dev_pub, tok, tl, host, now + S, 0, cache, &cl), BORG_CRYPTO_ERR_REPLAY,
             "jti replay rejected");

    OK(borg_dpop_sign(dev, host, now + 290 * S, now + 350 * S, NULL, tok, sizeof tok, &tl), "sign +290");
    OK(borg_dpop_verify(dev_pub, tok, tl, host, now, 0, cache, NULL), "+290s skew accepted");
    OK(borg_dpop_sign(dev, host, now - 290 * S, now - 230 * S, NULL, tok, sizeof tok, &tl), "sign -290");
    OK(borg_dpop_verify(dev_pub, tok, tl, host, now, 0, cache, NULL), "-290s skew accepted");
    OK(borg_dpop_sign(dev, host, now + 310 * S, now + 370 * S, NULL, tok, sizeof tok, &tl), "sign +310");
    CHECK_RC(borg_dpop_verify(dev_pub, tok, tl, host, now, 0, cache, NULL), BORG_CRYPTO_ERR_SKEW, "+310s rejected");
    CHECK_RC(borg_dpop_verify(dev_pub, tok, tl, host, now, 400 * S, cache, NULL), BORG_CRYPTO_OK,
             "+310s accepted with configured 400s window");
    OK(borg_dpop_sign(dev, host, now + 200 * S, now + 260 * S, NULL, tok, sizeof tok, &tl), "sign +200");
    CHECK_RC(borg_dpop_verify(dev_pub, tok, tl, host, now, 100 * S, cache, NULL), BORG_CRYPTO_ERR_SKEW,
             "+200s rejected with configured 100s window");
    OK(borg_dpop_sign(dev, host, now - 400 * S, now - 340 * S, NULL, tok, sizeof tok, &tl), "sign expired");
    CHECK_RC(borg_dpop_verify(dev_pub, tok, tl, host, now, 0, cache, NULL), BORG_CRYPTO_ERR_EXPIRED, "expired rejected");

    OK(borg_dpop_sign(dev, host, now, now + 60 * S, NULL, tok, sizeof tok, &tl), "sign");
    CHECK_RC(borg_dpop_verify(dev_pub, tok, tl, wrong_host, now, 0, cache, NULL), BORG_CRYPTO_ERR_AUTH, "wrong host");
    BorgIdentity *other_pub = public_view(other);
    CHECK_RC(borg_dpop_verify(other_pub, tok, tl, host, now, 0, cache, NULL), BORG_CRYPTO_ERR_AUTH, "wrong device");
    tok[tl - 10] = tok[tl - 10] == 'A' ? 'B' : 'A';
    CHECK_RC(borg_dpop_verify(dev_pub, tok, tl, host, now, 0, cache, NULL), BORG_CRYPTO_ERR_AUTH, "tampered ML-DSA sig");
    tok[tl - 10] = tok[tl - 10] == 'A' ? 'B' : 'A';
    size_t ed_char = (68 * 4) / 3 + 10;
    tok[ed_char] = tok[ed_char] == 'A' ? 'B' : 'A';
    CHECK_RC(borg_dpop_verify(dev_pub, tok, tl, host, now, 0, cache, NULL), BORG_CRYPTO_ERR_AUTH, "tampered Ed25519 sig");
    tok[ed_char] = tok[ed_char] == 'A' ? 'B' : 'A';
    tok[75] = tok[75] == 'A' ? 'B' : 'A'; /* inside jti */
    CHECK_RC(borg_dpop_verify(dev_pub, tok, tl, host, now, 0, cache, NULL), BORG_CRYPTO_ERR_AUTH, "tampered body");
    tok[75] = tok[75] == 'A' ? 'B' : 'A';
    CHECK_RC(borg_dpop_verify(dev_pub, tok, tl - 1, host, now, 0, cache, NULL), BORG_CRYPTO_ERR_FORMAT, "truncated");
    tok[3] = '=';
    CHECK_RC(borg_dpop_verify(dev_pub, tok, tl, host, now, 0, cache, NULL), BORG_CRYPTO_ERR_FORMAT, "invalid base64url");
    CHECK_RC(borg_dpop_sign(dev, host, now, now + 3601 * S, NULL, tok, sizeof tok, &tl), BORG_CRYPTO_ERR_ARG,
             "lifetime cap");
    CHECK_RC(borg_dpop_sign(dev_pub, host, now, now + S, NULL, tok, sizeof tok, &tl), BORG_CRYPTO_ERR_ARG,
             "public identity cannot sign");
    CHECK_RC(borg_dpop_verify(dev_pub, tok, tl, host, now, 0, NULL, NULL), BORG_CRYPTO_ERR_ARG, "cache required");

    /* Replay set capacity: fail closed when full of live jtis, recover once they expire. */
    BorgJtiCache *small = NULL;
    OK(borg_jti_cache_new(2, &small), "small cache");
    for (int i = 0; i < 2; i++) {
        OK(borg_dpop_sign(dev, host, now, now + 10 * S, NULL, tok, sizeof tok, &tl), "sign");
        OK(borg_dpop_verify(dev_pub, tok, tl, host, now, 0, small, NULL), "fill");
    }
    OK(borg_dpop_sign(dev, host, now + 300 * S, now + 360 * S, NULL, tok, sizeof tok, &tl), "sign");
    CHECK_RC(borg_dpop_verify(dev_pub, tok, tl, host, now, 0, small, NULL), BORG_CRYPTO_ERR_LIMIT, "full cache fails closed");
    OK(borg_dpop_verify(dev_pub, tok, tl, host, now + 311 * S, 0, small, NULL), "expired jtis pruned");
    printf("[dpop 0x%04x] token=%zu chars; valid, +/-290s skew, +310s, expired, replay, tamper, capacity OK\n", suite, tl);
    borg_jti_cache_free(small);
    borg_jti_cache_free(cache);
    borg_identity_free(dev);
    borg_identity_free(dev_pub);
    borg_identity_free(other);
    borg_identity_free(other_pub);
}

static void test_zstd(void) {
    size_t big = 64u << 20;
    uint8_t *src = calloc(1, big);
    size_t bound = borg_zstd_compress_bound(big), clen = 0, dlen = 0;
    uint8_t *comp = malloc(bound);
    OK(borg_zstd_compress(src, big, 19, comp, bound, &clen), "compress 64 MiB zeros");
    size_t cap = 1u << 20;
    uint8_t *out = malloc(cap);
    double t0 = now_ms();
    CHECK_RC(borg_zstd_decompress(comp, clen, out, cap, &dlen), BORG_CRYPTO_ERR_LIMIT, "bomb (declared size) capped");
    CHECK(now_ms() - t0 < 100.0, "bomb rejected fast");

    /* Bomb without declared content size exercises the streaming cap. */
    ZSTD_CCtx *cc = ZSTD_createCCtx();
    size_t slen = 0;
    {
        ZSTD_outBuffer o = {comp, bound, 0};
        ZSTD_CCtx_setParameter(cc, ZSTD_c_compressionLevel, 3);
        for (size_t off = 0; off < big; off += 1u << 20) {
            ZSTD_inBuffer in = {src + off, 1u << 20, 0};
            while (in.pos < in.size) ZSTD_compressStream2(cc, &o, &in, ZSTD_e_continue);
        }
        ZSTD_inBuffer none = {NULL, 0, 0};
        while (ZSTD_compressStream2(cc, &o, &none, ZSTD_e_end) != 0) {
        }
        slen = o.pos;
    }
    CHECK(ZSTD_getFrameContentSize(comp, slen) == ZSTD_CONTENTSIZE_UNKNOWN, "stream frame has unknown size");
    CHECK_RC(borg_zstd_decompress(comp, slen, out, cap, &dlen), BORG_CRYPTO_ERR_LIMIT, "streaming bomb capped");
    /* Oversized window (long-distance, windowLog 27) is refused. */
    ZSTD_CCtx_reset(cc, ZSTD_reset_session_and_parameters);
    ZSTD_CCtx_setParameter(cc, ZSTD_c_windowLog, 27);
    ZSTD_CCtx_setParameter(cc, ZSTD_c_contentSizeFlag, 0);
    size_t wlen = ZSTD_compress2(cc, comp, bound, src, big);
    CHECK_RC(borg_zstd_decompress(comp, wlen, out, cap, &dlen), BORG_CRYPTO_ERR_LIMIT, "window > 8 MiB refused");
    ZSTD_freeCCtx(cc);

    /* Exact-fit, cap-1, truncation, garbage. */
    for (size_t i = 0; i < 100000; i++) src[i] = (uint8_t)((i * 31) ^ (i >> 7));
    OK(borg_zstd_compress(src, 100000, 6, comp, bound, &clen), "compress");
    OK(borg_zstd_decompress(comp, clen, out, 100000, &dlen), "exact cap");
    CHECK(dlen == 100000 && memcmp(out, src, dlen) == 0, "roundtrip");
    CHECK_RC(borg_zstd_decompress(comp, clen, out, 99999, &dlen), BORG_CRYPTO_ERR_LIMIT, "cap-1 rejected");
    CHECK_RC(borg_zstd_decompress(comp, clen - 5, out, cap, &dlen), BORG_CRYPTO_ERR_FORMAT, "truncated rejected");
    comp[0] ^= 0xFF;
    CHECK_RC(borg_zstd_decompress(comp, clen, out, cap, &dlen), BORG_CRYPTO_ERR_FORMAT, "garbage rejected");
    uint8_t tiny[4];
    CHECK_RC(borg_zstd_compress(src, 100000, 3, tiny, sizeof tiny, &dlen), BORG_CRYPTO_ERR_BUFFER, "compress buffer");
    printf("[zstd] 64 MiB bomb -> %zu B rejected at 1 MiB cap (declared + streaming), window cap, roundtrip OK\n", slen);
    free(src);
    free(comp);
    free(out);
}

/* ------------------------------------------------------- pairing handshake */

typedef struct {
    Pair p;
    BorgRootKey *root;
    uint8_t root_pub[BORG_ROOT_PUBLIC_KEY_LEN], root_sha[32], cert[BORG_ROOT_CERT_SIG_LEN], host_id[16];
    uint8_t client_id_pub[BORG_IDENTITY_PUBLIC_MAX_LEN];
    size_t client_id_pub_len;
} PairFix;

typedef struct {
    uint8_t ch[BORG_HANDSHAKE_MAX_PAIRING_MSG_LEN], sh[BORG_HANDSHAKE_MAX_PAIRING_MSG_LEN],
        cf[BORG_HANDSHAKE_MAX_MSG_LEN];
    size_t ch_len, sh_len, cf_len;
    BorgHandshake *c, *s;
    BorgAeadChannel *cch, *sch;
} PFlight;

static void pairfix_init(PairFix *x, uint16_t suite) {
    memset(x, 0, sizeof(*x));
    pair_init(&x->p, suite);
    uint8_t host_pub[BORG_IDENTITY_PUBLIC_MAX_LEN];
    size_t hl = 0, n = 0;
    unsigned int dl = 32;
    OK(borg_root_generate(&x->root), "root gen");
    OK(borg_root_export_public(x->root, x->root_pub, sizeof x->root_pub, &n), "root pub");
    OK(borg_identity_serialize_public(x->p.host, host_pub, sizeof host_pub, &hl), "host pub");
    OK(borg_root_sign_cert(x->root, host_pub, hl, x->cert, sizeof x->cert, &n), "host cert");
    OK(borg_identity_device_id(x->p.host, x->host_id), "host id");
    OK(borg_identity_serialize_public(x->p.client, x->client_id_pub, sizeof x->client_id_pub, &x->client_id_pub_len),
       "client pub");
    CHECK(EVP_Digest(x->root_pub, sizeof x->root_pub, x->root_sha, &dl, EVP_sha256(), NULL) == 1, "root sha");
}

static void pairfix_free(PairFix *x) {
    pair_free(&x->p);
    borg_root_free(x->root);
}

static void pflight_free(PFlight *f) {
    borg_handshake_free(f->c);
    borg_handshake_free(f->s);
    borg_aead_free(f->cch);
    borg_aead_free(f->sch);
}

/* Pairing flight as borgd runs it: peek flags, PSK-check the hello, then respond. NULL overrides
 * use the fixture values; tamper flips one bit like run_handshake. */
static int run_pairing(PairFix *x, const uint8_t *client_psk, const uint8_t *host_id, const uint8_t *root_sha,
                       TamperAt at, long offset, PFlight *f) {
    memset(f, 0, sizeof(*f));
    int rc = borg_handshake_new_client_pairing(x->p.suite, x->p.client, host_id ? host_id : x->host_id,
                                               root_sha ? root_sha : x->root_sha, client_psk ? client_psk : x->p.psk,
                                               &f->c);
    if (rc) return rc;
    if ((rc = borg_handshake_client_init(f->c, f->ch, sizeof f->ch, &f->ch_len))) return rc;
    if (at == TAMPER_CH) f->ch[offset < 0 ? (long)f->ch_len + offset : offset] ^= 0x01;
    uint16_t suite = 0, flags = 0;
    uint8_t dev[16];
    if ((rc = borg_handshake_peek_client_hello_flags(f->ch, f->ch_len, &suite, &flags, dev))) return rc;
    if (flags != BORG_HS_FLAG_PAIRING) return BORG_CRYPTO_ERR_FORMAT;
    if ((rc = borg_handshake_verify_pairing_hello(f->ch, f->ch_len, x->p.psk, NULL, 0, NULL))) return rc;
    if ((rc = borg_handshake_new_server_pairing(x->p.host, x->root_pub, sizeof x->root_pub, x->cert, sizeof x->cert,
                                                x->p.psk, &f->s)))
        return rc;
    if ((rc = borg_handshake_server_respond(f->s, f->ch, f->ch_len, f->sh, sizeof f->sh, &f->sh_len))) return rc;
    if (at == TAMPER_SH) f->sh[offset < 0 ? (long)f->sh_len + offset : offset] ^= 0x01;
    if ((rc = borg_handshake_client_finish(f->c, f->sh, f->sh_len, f->cf, sizeof f->cf, &f->cf_len, &f->cch))) return rc;
    if (at == TAMPER_CF) f->cf[offset < 0 ? (long)f->cf_len + offset : offset] ^= 0x01;
    return borg_handshake_server_finish(f->s, f->cf, f->cf_len, &f->sch);
}

static void test_pairing(uint16_t suite) {
    PairFix x;
    pairfix_init(&x, suite);
    static PFlight f;
    double t0 = now_ms();
    OK(run_pairing(&x, NULL, NULL, NULL, TAMPER_NONE, 0, &f), "pairing handshake");
    double ms = now_ms() - t0;
    CHECK(f.cch && f.sch, "pairing channels produced");
    for (unsigned lane = 0; lane < 4 && f.cch && f.sch; lane++) {
        OK(send_recv(f.cch, f.sch, (uint8_t)lane, 1, 0, 1000, 0x11), "pairing c2s frame");
        OK(send_recv(f.sch, f.cch, (uint8_t)lane, 2, 0, 4096, 0x22), "pairing s2c frame");
    }
    CHECK(f.sh_len > BORG_HANDSHAKE_MAX_MSG_LEN && f.sh_len <= BORG_HANDSHAKE_MAX_PAIRING_MSG_LEN,
          "pairing ServerHello within pairing cap");
    CHECK(f.ch_len <= BORG_HANDSHAKE_MAX_MSG_LEN, "pairing ClientHello within normal cap");
    CHECK(f.cf[0] == BORG_HS_FLAG_PAIRING && !(f.cf[1] | f.cf[2] | f.cf[3]), "ClientFinish carries pairing flag");

    uint16_t s = 0, flags = 0;
    uint8_t dev[16], cid[16];
    OK(borg_handshake_peek_client_hello_flags(f.ch, f.ch_len, &s, &flags, dev), "peek pairing hello");
    OK(borg_identity_device_id(x.p.client, cid), "client id");
    CHECK(s == suite && flags == BORG_HS_FLAG_PAIRING && memcmp(dev, cid, 16) == 0, "peek reports pairing hello");
    CHECK_RC(borg_handshake_peek_client_hello(f.ch, f.ch_len, &s, dev), BORG_CRYPTO_ERR_FORMAT,
             "legacy peek rejects pairing hello");
    uint8_t got[BORG_IDENTITY_PUBLIC_MAX_LEN];
    size_t gl = 0;
    CHECK_RC(borg_handshake_verify_pairing_hello(f.ch, f.ch_len, x.p.psk, got, 10, &gl), BORG_CRYPTO_ERR_BUFFER,
             "verify hello short buffer");
    OK(borg_handshake_verify_pairing_hello(f.ch, f.ch_len, x.p.psk, got, sizeof got, &gl), "verify hello");
    CHECK(gl == x.client_id_pub_len && memcmp(got, x.client_id_pub, gl) == 0, "verify hello yields client identity");

    /* Exports: size query, then the verified bundle. */
    uint8_t rp[32], sp[BORG_IDENTITY_PUBLIC_MAX_LEN], sig[BORG_ROOT_CERT_SIG_LEN], cp[BORG_IDENTITY_PUBLIC_MAX_LEN];
    size_t rl = 0, sl = 0, gsl = 0, cl = 0;
    CHECK_RC(borg_handshake_export_paired_server(f.c, NULL, 0, &rl, NULL, 0, &sl, NULL, 0, &gsl),
             BORG_CRYPTO_ERR_BUFFER, "export server size query");
    CHECK(rl == 32 && sl == x.client_id_pub_len && gsl == BORG_ROOT_CERT_SIG_LEN, "export server sizes");
    OK(borg_handshake_export_paired_server(f.c, rp, sizeof rp, &rl, sp, sizeof sp, &sl, sig, sizeof sig, &gsl),
       "export server");
    uint8_t host_pub[BORG_IDENTITY_PUBLIC_MAX_LEN];
    size_t hl = 0;
    OK(borg_identity_serialize_public(x.p.host, host_pub, sizeof host_pub, &hl), "host pub");
    CHECK(memcmp(rp, x.root_pub, 32) == 0 && sl == hl && memcmp(sp, host_pub, hl) == 0 &&
              memcmp(sig, x.cert, sizeof sig) == 0,
          "exported server bundle matches");
    OK(borg_root_verify_cert(rp, rl, sp, sl, sig, gsl), "exported bundle verifies");
    OK(borg_handshake_export_paired_client(f.s, cp, sizeof cp, &cl), "export client");
    CHECK(cl == x.client_id_pub_len && memcmp(cp, x.client_id_pub, cl) == 0, "exported client matches");
    CHECK_RC(borg_handshake_export_paired_client(f.c, cp, sizeof cp, &cl), BORG_CRYPTO_ERR_STATE,
             "client handshake has no paired client");
    CHECK_RC(borg_handshake_export_paired_server(f.s, rp, sizeof rp, &rl, sp, sizeof sp, &sl, sig, sizeof sig, &gsl),
             BORG_CRYPTO_ERR_STATE, "server handshake has no paired server");

    /* The exported identities drive the normal 0-cert handshake from now on. */
    Pair q = x.p;
    q.host_pub = NULL;
    q.client_pub = NULL;
    OK(borg_identity_deserialize_public(sp, sl, &q.host_pub), "load paired server");
    OK(borg_identity_deserialize_public(cp, cl, &q.client_pub), "load paired client");
    Flight g;
    OK(run_handshake(&q, NULL, TAMPER_NONE, 0, &g), "normal handshake after pairing");
    if (g.cch && g.sch) OK(send_recv(g.cch, g.sch, 0, 1, 0, 64, 0x33), "normal frame after pairing");
    CHECK(g.ch_len < f.ch_len && g.sh_len < BORG_HANDSHAKE_MAX_MSG_LEN, "normal handshake is lean");
    CHECK_RC(borg_handshake_export_paired_server(g.c, rp, sizeof rp, &rl, sp, sizeof sp, &sl, sig, sizeof sig, &gsl),
             BORG_CRYPTO_ERR_STATE, "normal handshake exports nothing");
    flight_free(&g);
    borg_identity_free(q.host_pub);
    borg_identity_free(q.client_pub);
    printf("[pairing 0x%04x] ClientHello=%zu B ServerHello=%zu B ClientFinish=%zu B, %.2f ms (both ends, incl. "
           "SLH-DSA verify)\n",
           suite, f.ch_len, f.sh_len, f.cf_len, ms);
    pflight_free(&f);
    pairfix_free(&x);
}

static void test_pairing_negative(uint16_t suite) {
    PairFix x;
    pairfix_init(&x, suite);
    static PFlight f, h;
    OK(run_pairing(&x, NULL, NULL, NULL, TAMPER_NONE, 0, &f), "reference pairing");
    long sigs_len = (long)f.cf_len - 4 - 32;
    long prefix = (long)f.sh_len - sigs_len - 32;
    long cert_off = prefix - (long)BORG_ROOT_CERT_SIG_LEN;
    long id_off = cert_off - (long)x.client_id_pub_len; /* host and client identities share a length */
    long root_off = id_off - 2 - 32;
    long normal_ch_len = (long)f.ch_len - 2 - (long)x.client_id_pub_len - 32;
    pflight_free(&f);

    uint8_t other[32];
    memcpy(other, x.root_sha, 32);
    other[5] ^= 0x80;
    CHECK_RC(run_pairing(&x, NULL, NULL, other, TAMPER_NONE, 0, &f), BORG_CRYPTO_ERR_AUTH, "wrong root sha rejected");
    CHECK(!f.cch && !f.sch, "no channel on wrong root sha");
    pflight_free(&f);
    CHECK_RC(run_pairing(&x, NULL, NULL, NULL, TAMPER_SH, root_off + 7, &f), BORG_CRYPTO_ERR_AUTH,
             "substituted root key rejected");
    pflight_free(&f);
    CHECK_RC(run_pairing(&x, NULL, NULL, NULL, TAMPER_SH, cert_off + 1000, &f), BORG_CRYPTO_ERR_AUTH,
             "tampered SLH-DSA cert sig rejected");
    pflight_free(&f);
    CHECK_RC(run_pairing(&x, NULL, NULL, NULL, TAMPER_SH, id_off + 40, &f), BORG_CRYPTO_ERR_AUTH,
             "tampered server identity rejected");
    pflight_free(&f);
    CHECK_RC(run_pairing(&x, NULL, NULL, NULL, TAMPER_SH, id_off - 2, &f), BORG_CRYPTO_ERR_FORMAT,
             "bad server identity length rejected");
    pflight_free(&f);
    CHECK_RC(run_pairing(&x, NULL, NULL, NULL, TAMPER_SH, prefix + 3, &f), BORG_CRYPTO_ERR_AUTH,
             "tampered server signature rejected");
    pflight_free(&f);
    CHECK_RC(run_pairing(&x, NULL, NULL, NULL, TAMPER_SH, -1, &f), BORG_CRYPTO_ERR_AUTH, "tampered s_confirm rejected");
    pflight_free(&f);
    uint8_t wrong_host[16];
    memcpy(wrong_host, x.host_id, 16);
    wrong_host[0] ^= 1;
    CHECK_RC(run_pairing(&x, NULL, wrong_host, NULL, TAMPER_NONE, 0, &f), BORG_CRYPTO_ERR_AUTH,
             "wrong expected host id rejected");
    pflight_free(&f);

    /* Wrong PSK: rejected by the cheap pre-check and by server_respond itself. */
    uint8_t wrong_psk[BORG_PSK_LEN];
    memcpy(wrong_psk, x.p.psk, sizeof wrong_psk);
    wrong_psk[31] ^= 0x40;
    CHECK_RC(run_pairing(&x, wrong_psk, NULL, NULL, TAMPER_NONE, 0, &f), BORG_CRYPTO_ERR_AUTH,
             "wrong PSK rejected by verify_pairing_hello");
    OK(borg_handshake_new_server_pairing(x.p.host, x.root_pub, 32, x.cert, sizeof x.cert, x.p.psk, &f.s),
       "pairing server");
    CHECK_RC(borg_handshake_server_respond(f.s, f.ch, f.ch_len, f.sh, sizeof f.sh, &f.sh_len), BORG_CRYPTO_ERR_AUTH,
             "wrong PSK rejected by server_respond");
    pflight_free(&f);

    CHECK_RC(run_pairing(&x, NULL, NULL, NULL, TAMPER_CH, normal_ch_len + 2 + 60, &f), BORG_CRYPTO_ERR_AUTH,
             "tampered client identity rejected");
    pflight_free(&f);
    CHECK_RC(run_pairing(&x, NULL, NULL, NULL, TAMPER_CH, -3, &f), BORG_CRYPTO_ERR_AUTH, "tampered pair_auth rejected");
    pflight_free(&f);
    CHECK_RC(run_pairing(&x, NULL, NULL, NULL, TAMPER_CH, 4 + 32 + 3, &f), BORG_CRYPTO_ERR_AUTH,
             "tampered client device id rejected");
    pflight_free(&f);
    CHECK_RC(run_pairing(&x, NULL, NULL, NULL, TAMPER_CF, 0, &f), BORG_CRYPTO_ERR_FORMAT,
             "ClientFinish without pairing flag rejected");
    pflight_free(&f);
    CHECK_RC(run_pairing(&x, NULL, NULL, NULL, TAMPER_CF, -1, &f), BORG_CRYPTO_ERR_AUTH, "tampered c_confirm rejected");
    pflight_free(&f);

    /* Cross-mode confusion. */
    OK(run_pairing(&x, NULL, NULL, NULL, TAMPER_NONE, 0, &f), "pairing again");
    Flight g;
    OK(run_handshake(&x.p, NULL, TAMPER_NONE, 0, &g), "normal reference");
    uint16_t s, fl;
    uint8_t dev[16];
    OK(borg_handshake_peek_client_hello_flags(g.ch, g.ch_len, &s, &fl, dev), "peek flags on normal hello");
    CHECK(fl == 0 && s == suite, "normal hello flags 0");
    CHECK_RC(borg_handshake_peek_client_hello_flags(f.ch, f.ch_len - 1, &s, &fl, dev), BORG_CRYPTO_ERR_FORMAT,
             "truncated pairing hello");
    CHECK_RC(borg_handshake_verify_pairing_hello(g.ch, g.ch_len, x.p.psk, NULL, 0, NULL), BORG_CRYPTO_ERR_FORMAT,
             "normal hello is not a pairing hello");
    OK(borg_handshake_new_server(x.p.host, x.p.client_pub, x.p.psk, &h.s), "normal server");
    CHECK_RC(borg_handshake_server_respond(h.s, f.ch, f.ch_len, h.sh, sizeof h.sh, &h.sh_len), BORG_CRYPTO_ERR_FORMAT,
             "pairing hello rejected by normal server");
    borg_handshake_free(h.s);
    OK(borg_handshake_new_server_pairing(x.p.host, x.root_pub, 32, x.cert, sizeof x.cert, x.p.psk, &h.s),
       "pairing server");
    CHECK_RC(borg_handshake_server_respond(h.s, g.ch, g.ch_len, h.sh, sizeof h.sh, &h.sh_len), BORG_CRYPTO_ERR_FORMAT,
             "normal hello rejected by pairing server");
    borg_handshake_free(h.s);
    h.s = NULL;
    OK(borg_handshake_new_client(suite, x.p.client, x.p.host_pub, x.p.psk, &h.c), "normal client");
    OK(borg_handshake_client_init(h.c, h.ch, sizeof h.ch, &h.ch_len), "normal client init");
    CHECK_RC(borg_handshake_client_finish(h.c, f.sh, f.sh_len, h.cf, sizeof h.cf, &h.cf_len, &h.cch),
             BORG_CRYPTO_ERR_FORMAT, "pairing ServerHello rejected by normal client");
    pflight_free(&h);
    flight_free(&g);
    pflight_free(&f);

    /* The server refuses to start with a certificate that does not certify it. */
    BorgHandshake *bad = NULL;
    uint8_t cert[BORG_ROOT_CERT_SIG_LEN];
    memcpy(cert, x.cert, sizeof cert);
    cert[77] ^= 1;
    CHECK_RC(borg_handshake_new_server_pairing(x.p.host, x.root_pub, 32, cert, sizeof cert, x.p.psk, &bad),
             BORG_CRYPTO_ERR_AUTH, "pairing server rejects bad cert");
    CHECK_RC(borg_handshake_new_server_pairing(x.p.client, x.root_pub, 32, x.cert, sizeof x.cert, x.p.psk, &bad),
             BORG_CRYPTO_ERR_AUTH, "pairing server rejects another identity's cert");
    CHECK_RC(borg_handshake_new_server_pairing(x.p.host, x.root_pub, 31, x.cert, sizeof x.cert, x.p.psk, &bad),
             BORG_CRYPTO_ERR_FORMAT, "pairing server rejects short root key");
    CHECK(!bad, "no pairing server handle on failure");

    /* Relay ticket. */
    uint8_t t1[BORG_PAIR_RELAY_TICKET_LEN], t2[BORG_PAIR_RELAY_TICKET_LEN], t3[BORG_PAIR_RELAY_TICKET_LEN];
    OK(borg_pair_relay_ticket(x.host_id, x.p.psk, t1), "ticket");
    OK(borg_pair_relay_ticket(x.host_id, x.p.psk, t2), "ticket again");
    CHECK(memcmp(t1, t2, sizeof t1) == 0, "ticket deterministic");
    OK(borg_pair_relay_ticket(x.host_id, wrong_psk, t3), "ticket other psk");
    CHECK(memcmp(t1, t3, sizeof t1) != 0, "ticket depends on PSK");
    OK(borg_pair_relay_ticket(wrong_host, x.p.psk, t3), "ticket other host");
    CHECK(memcmp(t1, t3, sizeof t1) != 0, "ticket depends on host id");
    CHECK_RC(borg_pair_relay_ticket(NULL, x.p.psk, t3), BORG_CRYPTO_ERR_ARG, "ticket NULL host");
    printf("[pairing 0x%04x] root/cert/host/PSK/pair_auth/identity tamper, cross-mode confusion, relay ticket OK\n",
           suite);
    pairfix_free(&x);
}

static void bench_aead(void) {
    Pair p;
    pair_init(&p, BORG_SUITE_STANDARD);
    Flight f;
    OK(run_handshake(&p, NULL, TAMPER_NONE, 0, &f), "handshake");
    static const size_t sizes[] = {1024, 16384};
    for (size_t k = 0; k < 2; k++) {
#ifdef BORG_BENCH_ENFORCE
        size_t total = 512u << 20;
#else
        size_t total = 32u << 20; /* sanitizer builds: smoke only */
#endif
        size_t len = sizes[k], frames = total / len, wl, pl;
        BorgFrameHeader h;
        memset(msg, 0x5A, len);
        int bad = 0;
        double t0 = now_ms();
        for (size_t i = 0; i < frames; i++) {
            bad |= borg_aead_seal(f.cch, 1, 2, 7, 0, msg, len, wire, sizeof wire, &wl);
            bad |= borg_aead_open(f.sch, wire, wl, &h, pt, sizeof pt, &pl);
        }
        double secs = (now_ms() - t0) / 1e3;
        double mbs = (double)(frames * len) / (1024.0 * 1024.0) / secs;
        CHECK(bad == 0, "bench frames ok");
        printf("[bench AEAD ChaCha20-Poly1305] %zu x %zu B seal+open: %.0f frames/s, %.1f MB/s (single core)\n", frames,
               len, (double)frames / secs, mbs);
#ifdef BORG_BENCH_ENFORCE
        CHECK(mbs >= 500.0, "AEAD throughput >= 500 MB/s");
#endif
    }
    flight_free(&f);
    pair_free(&p);
}

int main(void) {
    printf("=== %s ===\n", borg_crypto_version());
    CHECK(!borg_suite_is_supported(0x0000) && borg_suite_is_supported(1) && borg_suite_is_supported(2) &&
              !borg_suite_is_supported(3),
          "suite table");
    test_connect_box();
    test_suite_handshake(BORG_SUITE_STANDARD);
    test_suite_handshake(BORG_SUITE_HIGH);
    test_identity_serialization();
    test_root_certs();
    test_rekey();
    test_handshake_negative(BORG_SUITE_STANDARD);
    test_handshake_negative(BORG_SUITE_HIGH);
    test_pairing(BORG_SUITE_STANDARD);
    test_pairing(BORG_SUITE_HIGH);
    test_pairing_negative(BORG_SUITE_STANDARD);
    test_pairing_negative(BORG_SUITE_HIGH);
    test_aead_negative();
    test_dpop(BORG_SUITE_STANDARD);
    test_dpop(BORG_SUITE_HIGH);
    test_zstd();
    bench_aead();
    printf("%d checks passed, %d failed\n", g_pass, g_fail);
    return g_fail ? 1 : 0;
}
