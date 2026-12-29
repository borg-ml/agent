/*
 * borg_crypto.h - Borg Remote v2 hybrid post-quantum cryptography and wire framing.
 *
 * Flat C11 ABI intended for Grail FFI: opaque handles, fixed-width integers,
 * caller-owned buffers, int status codes (BORG_CRYPTO_OK == 0, errors < 0).
 *
 * Buffer convention: every function that writes a variable-size output takes
 * (out, out_cap, out_len). If out_cap is too small it stores the required size
 * in *out_len and returns BORG_CRYPTO_ERR_BUFFER without changing any state, so
 * callers may size-query with out == NULL, out_cap == 0.
 *
 * Objects are not internally synchronised: use one handle per thread or lock
 * externally. Every free function wipes secret material with OPENSSL_cleanse.
 */
#ifndef BORG_CRYPTO_H
#define BORG_CRYPTO_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

#if defined(__GNUC__) && !defined(BORG_CRYPTO_STATIC_ONLY)
#define BORG_CRYPTO_API __attribute__((visibility("default")))
#else
#define BORG_CRYPTO_API
#endif

/* ---------------------------------------------------------------- status */
enum {
    BORG_CRYPTO_OK = 0,
    BORG_CRYPTO_ERR_ARG = -1,        /* NULL/invalid argument */
    BORG_CRYPTO_ERR_SUITE = -2,      /* 0x0000, unknown or mismatched cipher suite */
    BORG_CRYPTO_ERR_STATE = -3,      /* call not valid in current handshake state */
    BORG_CRYPTO_ERR_AUTH = -4,       /* signature, MAC, PSK or AEAD tag verification failed */
    BORG_CRYPTO_ERR_REPLAY = -5,     /* frame seq or DPoP jti already seen */
    BORG_CRYPTO_ERR_SEQ_GAP = -6,    /* frame seq ahead of expected: caller must resync */
    BORG_CRYPTO_ERR_BUFFER = -7,     /* output buffer too small; *out_len holds needed size */
    BORG_CRYPTO_ERR_FORMAT = -8,     /* malformed encoding / wire message */
    BORG_CRYPTO_ERR_LIMIT = -9,      /* size, count or epoch limit exceeded */
    BORG_CRYPTO_ERR_EXPIRED = -10,   /* DPoP token expired beyond allowed skew */
    BORG_CRYPTO_ERR_SKEW = -11,      /* DPoP token issued too far in the future */
    BORG_CRYPTO_ERR_NOMEM = -12,
    BORG_CRYPTO_ERR_INTERNAL = -13   /* OpenSSL / zstd internal failure */
};

BORG_CRYPTO_API const char *borg_crypto_strerror(int code);
BORG_CRYPTO_API const char *borg_crypto_version(void);

/* ---------------------------------------------------------------- suites */
/* 0x0001: X25519MLKEM768 + Ed25519 + ML-DSA-65 + 256-bit PSK + HKDF-SHA256 + ChaCha20-Poly1305
 * 0x0002: X448MLKEM1024  + Ed25519 + ML-DSA-87 + 256-bit PSK + HKDF-SHA256 + ChaCha20-Poly1305
 * 0x0000 (classical only) and every other value are rejected everywhere. */
#define BORG_SUITE_STANDARD 0x0001u
#define BORG_SUITE_HIGH 0x0002u

/* Returns 1 for BORG_SUITE_STANDARD / BORG_SUITE_HIGH, 0 otherwise. */
BORG_CRYPTO_API int borg_suite_is_supported(uint16_t suite);

#define BORG_DEVICE_ID_LEN 16u
#define BORG_PSK_LEN 32u
#define BORG_ROOT_PUBLIC_KEY_LEN 32u      /* SLH-DSA-SHAKE-128f */
#define BORG_ROOT_PRIVATE_LEN 72u
#define BORG_ROOT_CERT_SIG_LEN 17088u
#define BORG_IDENTITY_PRIVATE_LEN 88u
#define BORG_IDENTITY_PUBLIC_MAX_LEN 2648u  /* suite 0x0002 */
#define BORG_HANDSHAKE_MAX_MSG_LEN 8192u
#define BORG_HANDSHAKE_MAX_PAIRING_MSG_LEN 26624u
#define BORG_HS_FLAG_PAIRING 0x0001u
#define BORG_PAIR_RELAY_TICKET_LEN 32u

/* Wipe caller-owned memory using the OpenSSL already linked into Borg. */
BORG_CRYPTO_API void borg_crypto_cleanse(uint8_t *data, size_t len);

/* ---------------------------------------------------------------- random */
/* CSPRNG output (OpenSSL RAND_bytes). */
BORG_CRYPTO_API int borg_random_bytes(uint8_t *out, size_t len);
/* Fresh 256-bit pairing PSK (out must hold BORG_PSK_LEN bytes). */
BORG_CRYPTO_API int borg_psk_generate(uint8_t *out);

/* ----------------------------------------- Borg Connect invitation box */
/* RFC 9180 base mode, X25519/HKDF-SHA256/ChaCha20-Poly1305. Raw keys, info =
 * "borg-connect-invite-v1" (no NUL), box = enc(32) || ciphertext (includes
 * 16-byte tag). Caller supplies expected AAD, authenticates the sender
 * separately and wipes private key and cleartext.
 * OpenSSL < 3.5: ERR_SUITE, no fallback. */
#define BORG_CONNECT_BOX_KEY_LEN 32u
#define BORG_CONNECT_BOX_OVERHEAD 48u
#define BORG_CONNECT_BOX_MAX_CLEAR 4096u
BORG_CRYPTO_API int borg_connect_box_keypair(uint8_t *pub, size_t pub_len, uint8_t *priv, size_t priv_len);
BORG_CRYPTO_API int borg_connect_box_seal(const uint8_t *pub, size_t pub_len, const uint8_t *aad, size_t aad_len,
                                          const uint8_t *clear, size_t clear_len, uint8_t *box, size_t box_cap,
                                          size_t *box_len);
BORG_CRYPTO_API int borg_connect_box_open(const uint8_t *priv, size_t priv_len, const uint8_t *aad, size_t aad_len,
                                          const uint8_t *box, size_t box_len, uint8_t *clear, size_t clear_cap,
                                          size_t *clear_len);

/* ------------------------------------------- device operational identity */
/* Ed25519 + ML-DSA-65 (suite 0x0001) or ML-DSA-87 (suite 0x0002) keypairs bound
 * to a 16-byte device id. A handle is either private (can sign) or public-only. */
typedef struct BorgIdentity BorgIdentity;

/* device_id may be NULL to generate a random one. */
BORG_CRYPTO_API int borg_identity_generate(uint16_t suite, const uint8_t *device_id, BorgIdentity **out);
BORG_CRYPTO_API void borg_identity_free(BorgIdentity *id);
BORG_CRYPTO_API uint16_t borg_identity_suite(const BorgIdentity *id);
BORG_CRYPTO_API int borg_identity_device_id(const BorgIdentity *id, uint8_t *out /* 16 */);
BORG_CRYPTO_API int borg_identity_has_private(const BorgIdentity *id);

/* Private form (keychain storage only): BORG_IDENTITY_PRIVATE_LEN bytes holding
 * device id, Ed25519 seed and ML-DSA seed. Caller must wipe its copy. */
BORG_CRYPTO_API int borg_identity_serialize_private(const BorgIdentity *id, uint8_t *out, size_t out_cap,
                                                   size_t *out_len);
BORG_CRYPTO_API int borg_identity_deserialize_private(const uint8_t *in, size_t in_len, BorgIdentity **out);

/* Public form = operational certificate body signed by the pairing root:
 * "BGIP" | ver | 0 | suite LE16 | device_id | ed25519_pub(32) | ml_dsa_pub. */
BORG_CRYPTO_API int borg_identity_serialize_public(const BorgIdentity *id, uint8_t *out, size_t out_cap,
                                                  size_t *out_len);
BORG_CRYPTO_API int borg_identity_deserialize_public(const uint8_t *in, size_t in_len, BorgIdentity **out);

/* ------------------------------------- SLH-DSA-SHAKE-128f pairing root */
typedef struct BorgRootKey BorgRootKey;

BORG_CRYPTO_API int borg_root_generate(BorgRootKey **out);
BORG_CRYPTO_API void borg_root_free(BorgRootKey *root);
BORG_CRYPTO_API int borg_root_serialize_private(const BorgRootKey *root, uint8_t *out, size_t out_cap,
                                               size_t *out_len);
BORG_CRYPTO_API int borg_root_deserialize_private(const uint8_t *in, size_t in_len, BorgRootKey **out);
BORG_CRYPTO_API int borg_root_export_public(const BorgRootKey *root, uint8_t *out, size_t out_cap, size_t *out_len);

/* Sign / verify a serialized public identity (borg_identity_serialize_public). */
BORG_CRYPTO_API int borg_root_sign_cert(const BorgRootKey *root, const uint8_t *identity_pub, size_t identity_pub_len,
                                       uint8_t *sig_out, size_t sig_cap, size_t *sig_len);
BORG_CRYPTO_API int borg_root_verify_cert(const uint8_t *root_pub, size_t root_pub_len, const uint8_t *identity_pub,
                                         size_t identity_pub_len, const uint8_t *sig, size_t sig_len);

/* ------------------------------------------------ framed AEAD channel */
/* Wire frame: 16-byte header (AAD) | ChaCha20-Poly1305 ciphertext | 16-byte tag.
 *   byte 0     : version (high nibble, = 1) | flags (low nibble)
 *   byte 1     : lane 0..3      byte 2: kind      byte 3: reserved (0)
 *   bytes 4..5 : payload_len LE16 (lane 3 capped at 4096)
 *   bytes 6..7 : stream_id LE16
 *   bytes 8..15: seq LE64, assigned by the channel, strictly monotonic per direction
 * Nonce = epoch LE32 || seq LE64. Receivers accept only seq == next expected. */
#define BORG_FRAME_HEADER_LEN 16u
#define BORG_FRAME_TAG_LEN 16u
#define BORG_FRAME_OVERHEAD 32u
#define BORG_FRAME_MAX_PAYLOAD 65535u
#define BORG_FRAME_BULK_MAX_PAYLOAD 4096u
#define BORG_FRAME_VERSION 1u
#define BORG_FRAME_FLAG_ZSTD 0x01u
#define BORG_FRAME_FLAG_FIN 0x02u
#define BORG_LANE_CONTROL 0u
#define BORG_LANE_FOCUSED 1u
#define BORG_LANE_BG_SUMMARY 2u
#define BORG_LANE_BULK 3u
#define BORG_REKEY_MAX_FRAMES (1ull << 28)
#define BORG_REKEY_MAX_BYTES (1ull << 30)

typedef struct BorgAeadChannel BorgAeadChannel;

/* Decoded authenticated header (16 bytes, no padding). */
typedef struct BorgFrameHeader {
    uint64_t seq;
    uint16_t stream_id;
    uint16_t payload_len;
    uint8_t flags; /* BORG_FRAME_FLAG_* */
    uint8_t lane;
    uint8_t kind;
    uint8_t version;
} BorgFrameHeader;

/* Seal one frame. flags may contain only BORG_FRAME_FLAG_ZSTD|BORG_FRAME_FLAG_FIN.
 * Needs out_cap >= payload_len + BORG_FRAME_OVERHEAD. */
BORG_CRYPTO_API int borg_aead_seal(BorgAeadChannel *ch, uint8_t lane, uint8_t kind, uint16_t stream_id, uint8_t flags,
                                  const uint8_t *payload, size_t payload_len, uint8_t *out, size_t out_cap,
                                  size_t *out_len);
/* Open one frame. On any failure payload_out is wiped and channel state is unchanged.
 * Returns ERR_REPLAY for old seq, ERR_SEQ_GAP for future seq, ERR_AUTH on tag failure.
 * A frame that begins the peer's next key epoch is recognised and followed automatically. */
BORG_CRYPTO_API int borg_aead_open(BorgAeadChannel *ch, const uint8_t *wire, size_t wire_len,
                                  BorgFrameHeader *hdr_out, uint8_t *payload_out, size_t payload_cap,
                                  size_t *payload_len);
/* 1 when the send direction reached the frame or byte budget of its epoch. */
BORG_CRYPTO_API int borg_aead_needs_rekey(const BorgAeadChannel *ch);
/* Advance the send direction to the next epoch: key and rekey secret are derived
 * from the current rekey secret via HKDF-SHA256 and the old ones are wiped. The
 * next sealed frame announces the epoch so the peer follows; until then repeated
 * calls are no-ops. */
BORG_CRYPTO_API int borg_aead_rekey(BorgAeadChannel *ch);
/* Lower the per-epoch rekey budget (0 = default; above default -> ERR_ARG). */
BORG_CRYPTO_API int borg_aead_set_rekey_limits(BorgAeadChannel *ch, uint64_t max_frames, uint64_t max_bytes);
BORG_CRYPTO_API int borg_aead_epochs(const BorgAeadChannel *ch, uint32_t *tx_epoch, uint32_t *rx_epoch);
BORG_CRYPTO_API void borg_aead_free(BorgAeadChannel *ch);

/* --------------------------------------- 1-RTT authenticated handshake */
/* Both peers hold their own private identity, the peer's root-verified public
 * identity and the 256-bit pairing PSK.
 *   client: borg_handshake_client_init   -> ClientHello
 *   server: borg_handshake_server_respond(ClientHello) -> ServerHello
 *   client: borg_handshake_client_finish(ServerHello) -> ClientFinish + channel
 *   server: borg_handshake_server_finish(ClientFinish) -> channel
 * *channel_out is written only on success. Out-of-order or wrong-role calls
 * return BORG_CRYPTO_ERR_STATE. Any
 * verification failure moves the handshake to a terminal failed state.
 * Transcript: TH1 = SHA256(ids, ClientHello, suite/nonce/KEM ct) signed by server
 * (Ed25519 + ML-DSA); TH2 = SHA256(TH1, server sigs) signed by client;
 * PRK = HKDF-Extract(TH2, kem_ss || psk); both sides prove PSK knowledge with
 * HMAC confirmations; traffic secrets are expanded with the final transcript. */
typedef struct BorgHandshake BorgHandshake;

BORG_CRYPTO_API int borg_handshake_new_client(uint16_t suite, const BorgIdentity *self, const BorgIdentity *server,
                                             const uint8_t *psk, BorgHandshake **out);
BORG_CRYPTO_API int borg_handshake_new_server(const BorgIdentity *self, const BorgIdentity *client,
                                             const uint8_t *psk, BorgHandshake **out);
/* Stateless ClientHello inspection so a server can look up the client's identity and PSK. */
BORG_CRYPTO_API int borg_handshake_peek_client_hello(const uint8_t *msg, size_t msg_len, uint16_t *suite,
                                                    uint8_t *client_device_id /* 16 */);
BORG_CRYPTO_API int borg_handshake_client_init(BorgHandshake *hs, uint8_t *out, size_t out_cap, size_t *out_len);
BORG_CRYPTO_API int borg_handshake_server_respond(BorgHandshake *hs, const uint8_t *client_hello, size_t hello_len,
                                                 uint8_t *out, size_t out_cap, size_t *out_len);
BORG_CRYPTO_API int borg_handshake_client_finish(BorgHandshake *hs, const uint8_t *server_hello, size_t hello_len,
                                                uint8_t *out, size_t out_cap, size_t *out_len,
                                                BorgAeadChannel **channel_out);
BORG_CRYPTO_API int borg_handshake_server_finish(BorgHandshake *hs, const uint8_t *client_finish, size_t finish_len,
                                                BorgAeadChannel **channel_out);
BORG_CRYPTO_API void borg_handshake_free(BorgHandshake *hs);

/* First-contact pairing (flags = BORG_HS_FLAG_PAIRING). The client knows only what the
 * pairing QR carries (host id, SHA-256 of the root public key, PSK); the server proves its
 * identity with the root-signed certificate inside the ServerHello:
 *   ClientHello  = suite | flags (1) | c_nonce 32 | client_device_id 16 | eph_kem_pub
 *                  | client_id_pub_len LE16 | client_id_pub | pair_auth 32
 *     pair_auth  = HMAC-SHA256(psk, SHA256("borg-v2-pair-auth\0" || ClientHello before pair_auth))
 *   ServerHello  = suite | flags (1) | s_nonce 32 | kem_ct | root_pub 32 | server_id_pub_len LE16
 *                  | server_id_pub | server_cert_sig 17088 | ed_sig 64 | pq_sig | s_confirm 32
 *                  (TH1 covers everything up to and including server_cert_sig)
 *   ClientFinish = flags LE32 (1) | ed_sig 64 | pq_sig | c_confirm 32
 * Normal handshakes keep flags = 0 and BORG_HANDSHAKE_MAX_MSG_LEN. */
/* Like borg_handshake_peek_client_hello but also accepts pairing hellos and reports flags. */
BORG_CRYPTO_API int borg_handshake_peek_client_hello_flags(const uint8_t *msg, size_t msg_len, uint16_t *suite,
                                                          uint16_t *flags, uint8_t *client_device_id /* 16 */);
/* Cheap pre-KEM check of a pairing ClientHello: framing, pair_auth under psk and a client
 * identity matching the hello's suite and device id. client_id_pub_out may be NULL (verify only);
 * *client_id_pub_len (if non-NULL) receives the identity length. */
BORG_CRYPTO_API int borg_handshake_verify_pairing_hello(const uint8_t *msg, size_t msg_len, const uint8_t *psk,
                                                       uint8_t *client_id_pub_out, size_t client_id_pub_cap,
                                                       size_t *client_id_pub_len);
/* Client side: the server identity is learned from (and root-verified in) the ServerHello. */
BORG_CRYPTO_API int borg_handshake_new_client_pairing(uint16_t suite, const BorgIdentity *self,
                                                     const uint8_t *expected_host_id /* 16 */,
                                                     const uint8_t *expected_root_pubkey_sha256 /* 32 */,
                                                     const uint8_t *psk, BorgHandshake **out);
/* Server side: root_pub / server_cert_sig must certify self (checked here). */
BORG_CRYPTO_API int borg_handshake_new_server_pairing(const BorgIdentity *self, const uint8_t *root_pub,
                                                     size_t root_pub_len, const uint8_t *server_cert_sig,
                                                     size_t server_cert_sig_len, const uint8_t *psk,
                                                     BorgHandshake **out);
/* After a completed client pairing: the verified root public key, server identity and cert.
 * Any NULL out or short cap returns ERR_BUFFER with every required length written. */
BORG_CRYPTO_API int borg_handshake_export_paired_server(const BorgHandshake *hs, uint8_t *root_pub_out,
                                                       size_t root_pub_cap, size_t *root_pub_len,
                                                       uint8_t *server_id_pub_out, size_t server_id_pub_cap,
                                                       size_t *server_id_pub_len, uint8_t *server_cert_sig_out,
                                                       size_t server_cert_sig_cap, size_t *server_cert_sig_len);
/* After a completed server pairing: the client's public identity. */
BORG_CRYPTO_API int borg_handshake_export_paired_client(const BorgHandshake *hs, uint8_t *client_id_pub_out,
                                                       size_t client_id_pub_cap, size_t *client_id_pub_len);
/* Relay admission ticket for a not-yet-paired client:
 * HMAC-SHA256(psk, SHA256("borg-v2-pair-relay-ticket\0" || host_id)). */
BORG_CRYPTO_API int borg_pair_relay_ticket(const uint8_t *host_id /* 16 */, const uint8_t *psk,
                                          uint8_t out[BORG_PAIR_RELAY_TICKET_LEN]);

/* ------------------------------------------------- relay DPoP tokens */
/* Token = base64url(no padding) of
 *   ver(1)=1 | 0 | suite LE16 | device_id(16) | host_id(16) | iat_ms LE64 | exp_ms LE64 | jti(16)
 *   | Ed25519 sig(64) | ML-DSA sig
 * Both signatures cover "borg-v2-dpop\0" || the 68-byte body. */
#define BORG_DPOP_JTI_LEN 16u
#define BORG_DPOP_DEFAULT_SKEW_MS 300000ull
#define BORG_DPOP_MAX_SKEW_MS 3600000ull
#define BORG_DPOP_MAX_LIFETIME_MS 3600000ull
#define BORG_DPOP_MAX_TOKEN_LEN 6400u

typedef struct BorgDpopClaims {
    uint64_t iat_ms;
    uint64_t exp_ms;
    uint8_t device_id[16];
    uint8_t host_id[16];
    uint8_t jti[16];
    uint16_t suite;
    uint16_t reserved[3];
} BorgDpopClaims;

typedef struct BorgJtiCache BorgJtiCache;

/* Replay set holding up to max_entries live jtis; expired ones are pruned lazily. */
BORG_CRYPTO_API int borg_jti_cache_new(size_t max_entries, BorgJtiCache **out);
BORG_CRYPTO_API void borg_jti_cache_free(BorgJtiCache *cache);

/* Signs with a private identity; a random jti is generated (copied to jti_out if
 * non-NULL). token_out receives a NUL-terminated string; *token_len excludes NUL. */
BORG_CRYPTO_API int borg_dpop_sign(const BorgIdentity *id, const uint8_t *host_id, uint64_t iat_ms, uint64_t exp_ms,
                                  uint8_t *jti_out, char *token_out, size_t token_cap, size_t *token_len);
/* Unauthenticated device id lookup so a relay can select the signer identity. */
BORG_CRYPTO_API int borg_dpop_peek_device_id(const char *token, size_t token_len, uint8_t *device_id_out);
/* Verifies format, suite, device/host binding, both signatures, the time window
 * (iat <= now + skew, now <= exp + skew, 0 < exp - iat <= max lifetime) and
 * finally records the jti in the replay cache. max_skew_ms 0 = default. */
BORG_CRYPTO_API int borg_dpop_verify(const BorgIdentity *signer, const char *token, size_t token_len,
                                    const uint8_t *expected_host_id, uint64_t now_ms, uint64_t max_skew_ms,
                                    BorgJtiCache *replay_cache, BorgDpopClaims *claims_out);

/* ------------------------------------------------------------- zstd */
BORG_CRYPTO_API size_t borg_zstd_compress_bound(size_t src_len);
/* level is clamped to 1..19 (window <= 8 MiB, matching the decoder limit). */
BORG_CRYPTO_API int borg_zstd_compress(const uint8_t *src, size_t src_len, int level, uint8_t *dst, size_t dst_cap,
                                      size_t *dst_len);
/* dst_cap is a hard output cap: output that would exceed it returns ERR_LIMIT
 * without allocating more (decompression bomb guard). Window is limited to 8 MiB. */
BORG_CRYPTO_API int borg_zstd_decompress(const uint8_t *src, size_t src_len, uint8_t *dst, size_t dst_cap,
                                        size_t *dst_len);

#ifdef __cplusplus
}
#endif

#endif /* BORG_CRYPTO_H */
