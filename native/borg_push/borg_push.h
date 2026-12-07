/*
 * borg_push.h - Borg Remote v2 pairing URI, E2E push-wake envelope and
 * APNs ES256 / FCM RS256 provider JWT signers.
 *
 * Flat C11 ABI for Grail / Swift / Kotlin / JSI FFI: plain structs, fixed-width
 * integers, caller-owned buffers, int status codes (BORG_PUSH_OK == 0, errors
 * < 0; numeric values match borg_crypto).
 *
 * Buffer convention: functions with (out, cap, out_len) store the required
 * size in *out_len and return BORG_PUSH_ERR_BUFFER when cap is too small, so
 * callers may size-query with out == NULL, cap == 0. Text outputs are NUL
 * terminated: *out_len excludes the NUL and cap must be >= *out_len + 1.
 *
 * Every function is reentrant; no global state.
 */
#ifndef BORG_PUSH_H
#define BORG_PUSH_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

#if defined(__GNUC__) && !defined(BORG_PUSH_STATIC_ONLY)
#define BORG_PUSH_API __attribute__((visibility("default")))
#else
#define BORG_PUSH_API
#endif

enum {
    BORG_PUSH_OK = 0,
    BORG_PUSH_ERR_ARG = -1,      /* NULL / invalid argument or field */
    BORG_PUSH_ERR_SUITE = -2,    /* unknown cipher suite */
    BORG_PUSH_ERR_AUTH = -4,     /* integrity tag, AEAD tag or JWT signature failed */
    BORG_PUSH_ERR_BUFFER = -7,   /* output buffer too small; *out_len holds needed size */
    BORG_PUSH_ERR_FORMAT = -8,   /* malformed URI / blob / JWT / key */
    BORG_PUSH_ERR_LIMIT = -9,    /* input exceeds a size limit */
    BORG_PUSH_ERR_NOMEM = -12,
    BORG_PUSH_ERR_INTERNAL = -13 /* OpenSSL internal failure */
};

BORG_PUSH_API const char *borg_push_strerror(int code);

#define BORG_PUSH_PSK_LEN 32u
#define BORG_PUSH_ID_LEN 16u
#define BORG_PUSH_SUITE_STANDARD 0x0001u /* = BORG_SUITE_STANDARD */
#define BORG_PUSH_SUITE_HIGH 0x0002u     /* = BORG_SUITE_HIGH */

/* ------------------------------------------------------------ base64url */
/* RFC 4648 section 5 alphabet, no padding. Decoding is strict: '=' padding,
 * whitespace, other characters and non-canonical trailing bits are rejected. */
BORG_PUSH_API size_t borg_b64url_encoded_len(size_t bin_len);
BORG_PUSH_API int borg_b64url_encode(const uint8_t *in, size_t in_len, char *out, size_t cap, size_t *out_len);
BORG_PUSH_API int borg_b64url_decode(const char *in, size_t in_len, uint8_t *out, size_t cap, size_t *out_len);

/* ------------------------------------------------------------ pairing URI */
/* URI: "borg-pair://v2/" + base64url(body || tag4), tag4 = SHA-256(body)[0..4].
 * Body (little-endian): version u16 | suite u16 | host_id 16 | root_pubkey_sha256 32 |
 *   psk 32 | expires_ms u64 | 4 x (len u8 | bytes): relay_url, lan_hint,
 *   tailscale_hint, host_label.
 * With no optional fields the URI is 149 characters (QR Version 10 at ECC M
 * holds 213 bytes); a ~30-byte relay URL, two hints and a short label give ~270
 * (Version 10 at ECC L holds 271). Longer fields need a larger QR version.
 * String fields: relay_url printable ASCII without spaces; hints limited to
 * [A-Za-z0-9.:[]-]; host_label UTF-8 without control characters. */
#define BORG_PAIR_VERSION 2u
#define BORG_PAIR_URI_PREFIX "borg-pair://v2/"
#define BORG_PAIR_URI_MIN_LEN 149u
#define BORG_PAIR_URI_MAX_LEN 911u

typedef struct BorgPairInfo {
    uint16_t version; /* BORG_PAIR_VERSION */
    uint16_t suite;   /* BORG_PUSH_SUITE_* */
    uint8_t host_id[16];
    uint8_t root_pubkey_sha256[32]; /* SHA-256 of the host's SLH-DSA root public key */
    uint8_t psk[32];                /* secret: wipe with borg_pair_info_wipe */
    uint64_t expires_ms;            /* unix ms, must be non-zero; caller enforces expiry */
    char relay_url[256];            /* optional, "" when absent */
    char lan_hint[128];             /* optional ip:port */
    char tailscale_hint[128];       /* optional ip:port */
    char host_label[64];            /* optional UTF-8 display name */
} BorgPairInfo;

/* Deterministic: the same info always yields the same URI. The URI contains
 * the PSK; treat and wipe it as a secret. */
BORG_PUSH_API int borg_pair_encode_uri(const BorgPairInfo *info, char *out, size_t cap, size_t *out_len);
/* Strict parse; *out is fully wiped on any failure. ERR_AUTH = integrity tag mismatch. */
BORG_PUSH_API int borg_pair_decode_uri(const char *uri, size_t uri_len, BorgPairInfo *out);
/* OPENSSL_cleanse of the whole struct (PSK, ids, hints). */
BORG_PUSH_API void borg_pair_info_wipe(BorgPairInfo *info);

/* ------------------------------------------------------ push-wake envelope */
/* Blob (88 bytes, 118 base64url chars):
 *   version u8 (=1) | host_id 16 | nonce 12 | ChaCha20-Poly1305(pt 43) | tag 16
 *   pt = kind | priority | reserved | session_id 16 | seq LE64 | approval_id LE64 | created_ms LE64
 *   key = HKDF-SHA256(ikm = psk, salt = device_id, info = "borg-v2-push-wake-v1")
 *   AAD = version || device_id || host_id
 * The relay, APNs and FCM see only the version byte and host_id (needed for
 * routing). approval_id must be non-zero exactly for BORG_WAKE_APPROVAL_NEEDED. */
#define BORG_WAKE_VERSION 1u
#define BORG_WAKE_BLOB_LEN 88u
#define BORG_WAKE_B64_LEN 118u

enum {
    BORG_WAKE_APPROVAL_NEEDED = 1,
    BORG_WAKE_TURN_DONE = 2,
    BORG_WAKE_AGENT_BLOCKED = 3,
    BORG_WAKE_PING = 4
};
enum { BORG_WAKE_PRIORITY_HIGH = 0, BORG_WAKE_PRIORITY_NORMAL = 1 };

typedef struct BorgPushWakePayload {
    uint8_t version; /* BORG_WAKE_VERSION */
    uint8_t kind;    /* BORG_WAKE_* */
    uint8_t priority;
    uint8_t reserved; /* must be 0 */
    uint8_t host_id[16];
    uint8_t session_id[16];
    uint64_t seq;
    uint64_t approval_id;
    uint64_t created_ms;
} BorgPushWakePayload;

BORG_PUSH_API int borg_push_seal_wake(const uint8_t psk[32], const uint8_t device_id[16],
                                      const BorgPushWakePayload *payload, uint8_t *out, size_t cap,
                                      size_t *out_len);
/* ERR_AUTH for wrong psk/device_id or any tampering; *out is zeroed on failure. */
BORG_PUSH_API int borg_push_open_wake(const uint8_t psk[32], const uint8_t device_id[16], const uint8_t *blob,
                                      size_t blob_len, BorgPushWakePayload *out);

/* ------------------------------------------------------ provider JWTs */
/* Keys are PEM (PKCS#8 "PRIVATE KEY" as shipped by Apple .p8 and Google
 * service-account JSON, or traditional EC/RSA PEM). Encrypted PEMs are
 * rejected without prompting. String claims must be valid UTF-8, at most
 * BORG_JWT_MAX_FIELD bytes, and are JSON-escaped.
 *
 * APNs:  header {"alg":"ES256","kid":key_id}  claims {"iss":team_id,"iat":iat}
 *        signature = raw r||s (64 bytes, IEEE P1363), key must be P-256.
 * FCM:   header {"alg":"RS256","typ":"JWT"}
 *        claims {"iss":client_email,"scope":scope,"aud":token_uri,"iat":iat,"exp":exp}
 *        requires iat < exp <= iat + 3600, RSA key 2048..8192 bits.
 * Verifiers accept only JWTs whose header starts with the matching
 * {"alg":"ES256" / {"alg":"RS256" member; they return ERR_AUTH on a bad signature. */
#define BORG_JWT_MAX_FIELD 1024u
#define BORG_JWT_MAX_LEN 16384u

BORG_PUSH_API int borg_jwt_sign_apns_es256(const char *p8_pem, size_t pem_len, const char *team_id,
                                           const char *key_id, uint64_t iat_sec, char *jwt_out, size_t cap,
                                           size_t *out_len);
BORG_PUSH_API int borg_jwt_verify_es256(const char *pub_pem, size_t pem_len, const char *jwt, size_t jwt_len);
BORG_PUSH_API int borg_jwt_sign_fcm_rs256(const char *rsa_pem, size_t pem_len, const char *client_email,
                                          const char *token_uri, const char *scope, uint64_t iat_sec,
                                          uint64_t exp_sec, char *jwt_out, size_t cap, size_t *out_len);
BORG_PUSH_API int borg_jwt_verify_rs256(const char *pub_pem, size_t pem_len, const char *jwt, size_t jwt_len);

#ifdef __cplusplus
}
#endif
#endif /* BORG_PUSH_H */
