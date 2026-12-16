/*
 * borg_tls — flat C11 ABI for non-blocking TLS 1.3 (client and server) over
 * caller-owned OS socket descriptors, built on OpenSSL >= 3.2.
 *
 * Threading: contexts are immutable after construction and reference counted;
 * they may be shared by any number of threads and connections. A connection
 * must be driven by one thread at a time (reads and writes on the same
 * connection must be serialized by the caller, e.g. a single event loop).
 *
 * Non-blocking contract: every I/O call returns BORG_TLS_WANT_READ or
 * BORG_TLS_WANT_WRITE when the socket would block. Wait for the indicated
 * readiness on the fd and repeat the same call. A write that returned WANT_*
 * must be retried with the same remaining data (the buffer may move).
 * Before polling for readability, drain borg_tls_pending(): decrypted bytes
 * buffered inside TLS do not make the fd readable.
 *
 * The library never closes the fd and never raises SIGPIPE.
 */
#ifndef BORG_TLS_H
#define BORG_TLS_H

#include <stddef.h>

#if defined(_WIN32)
#define BORG_TLS_API __declspec(dllexport)
#else
#define BORG_TLS_API __attribute__((visibility("default")))
#endif

#ifdef __cplusplus
extern "C" {
#endif

enum {
    BORG_TLS_OK = 0,
    BORG_TLS_WANT_READ = 1,
    BORG_TLS_WANT_WRITE = 2,
    BORG_TLS_EOF = 3, /* peer sent close_notify (clean end of stream) */

    BORG_TLS_ERR = -1,                  /* internal / unclassified failure */
    BORG_TLS_ERR_ARG = -2,              /* invalid argument */
    BORG_TLS_ERR_NOMEM = -3,            /* allocation failure */
    BORG_TLS_ERR_SYSCALL = -4,          /* socket error (errno in message) */
    BORG_TLS_ERR_PROTOCOL = -5,         /* TLS protocol failure or peer alert */
    BORG_TLS_ERR_VERIFY = -6,           /* certificate or hostname verification failed */
    BORG_TLS_ERR_TRUNCATED = -7,        /* transport EOF without close_notify */
    BORG_TLS_ERR_CLOSED = -8,           /* peer closed the session during handshake/write */
    BORG_TLS_ERR_BUFFER_TOO_SMALL = -9  /* output buffer cannot hold the result */
};

typedef struct BorgTlsClientCtx BorgTlsClientCtx;
typedef struct BorgTlsServerCtx BorgTlsServerCtx;
typedef struct BorgTlsConn BorgTlsConn;

/* Copies the last error message for `conn` into buf (always NUL-terminated
 * when cap > 0) and returns the full message length. With conn == NULL it
 * reports the calling thread's last failed constructor (ctx_new, connect_fd,
 * accept_fd, generate_selfsigned). Fatal connection errors are sticky. */
BORG_TLS_API int borg_tls_last_error(const BorgTlsConn *conn, char *buf, size_t cap);

/* ---- Client context ---------------------------------------------------- */

/* ca_file_or_null: PEM bundle to trust exclusively (self-hosted relays,
 * tests); NULL trusts the system default CA store. Peer verification is
 * always enforced. alpn_wire: RFC 7301 wire list ("\x08http/1.1"), or NULL.
 * min_tls13 != 0 refuses TLS 1.2. Key exchange prefers
 * X25519MLKEM768, then X25519, then P-256. Returns NULL on failure. */
BORG_TLS_API BorgTlsClientCtx *borg_tls_client_ctx_new(const char *ca_file_or_null,
                                                       const unsigned char *alpn_wire_or_null,
                                                       size_t alpn_len, int min_tls13);
/* Client TLS 1.3 context that skips outer WebPKI peer certificate verification.
 * Use ONLY when an inner mutual-authentication layer (Borg Remote v2 Hybrid PQC
 * tunnel with SLH-DSA root digest / pinned server identity) authenticates the peer. */
BORG_TLS_API BorgTlsClientCtx *borg_tls_client_ctx_new_unverified(
    const unsigned char *alpn_wire_or_null, size_t alpn_len);
BORG_TLS_API void borg_tls_client_ctx_free(BorgTlsClientCtx *ctx);

/* ---- Server context ---------------------------------------------------- */

/* cert_pem_path holds the leaf followed by any intermediates. TLS 1.2 and
 * 1.3 are accepted; 1.3 with hybrid PQC key exchange is preferred. The
 * server picks the first entry of its own ALPN list that the client offers. */
BORG_TLS_API BorgTlsServerCtx *borg_tls_server_ctx_new(const char *cert_pem_path,
                                                       const char *key_pem_path,
                                                       const unsigned char *alpn_wire_or_null,
                                                       size_t alpn_len);

/* Development/test server with a fresh ML-DSA-65 (fallback Ed25519) self-signed certificate for
 * `cn` (DNS name or IP literal, also placed in subjectAltName). The
 * certificate PEM is written to out_cert_pem (NUL-terminated) so clients can
 * trust it; *out_len receives its length. Fails if cap <= length. */
BORG_TLS_API BorgTlsServerCtx *borg_tls_server_ctx_new_ephemeral_selfsigned(const char *cn,
                                                                            char *out_cert_pem,
                                                                            size_t cap,
                                                                            size_t *out_len);
BORG_TLS_API void borg_tls_server_ctx_free(BorgTlsServerCtx *ctx);

/* Generates a self-signed certificate and unencrypted PKCS#8 key (both PEM,
 * NUL-terminated) for `cn`, e.g. to persist a local relay identity. */
BORG_TLS_API int borg_tls_generate_selfsigned(const char *cn,
                                              char *cert_pem, size_t cert_cap, size_t *cert_len,
                                              char *key_pem, size_t key_cap, size_t *key_len);

/* ---- Connections -------------------------------------------------------- */

/* Attach to a connected non-blocking socket. sni_hostname is required: a DNS
 * name is sent as SNI and strictly verified against the certificate; an IP
 * literal is verified against IP subjectAltNames (no SNI). */
BORG_TLS_API BorgTlsConn *borg_tls_connect_fd(BorgTlsClientCtx *ctx, int fd, const char *sni_hostname);
BORG_TLS_API BorgTlsConn *borg_tls_accept_fd(BorgTlsServerCtx *ctx, int fd);

/* OK when the handshake completed, WANT_READ / WANT_WRITE, or < 0. */
BORG_TLS_API int borg_tls_handshake(BorgTlsConn *conn);

/* OK with *out_n > 0 bytes, WANT_READ / WANT_WRITE, EOF, or < 0. */
BORG_TLS_API int borg_tls_read(BorgTlsConn *conn, void *buf, size_t cap, size_t *out_n);

/* OK with 0 < *out_n <= len bytes accepted (partial writes), WANT_*, or < 0. */
BORG_TLS_API int borg_tls_write(BorgTlsConn *conn, const void *buf, size_t len, size_t *out_n);

/* Decrypted bytes readable right now without touching the socket. */
BORG_TLS_API size_t borg_tls_pending(const BorgTlsConn *conn);

/* Writes the negotiated ALPN protocol (NUL-terminated) and returns its
 * length; 0 when none was negotiated. */
BORG_TLS_API int borg_tls_negotiated_alpn(const BorgTlsConn *conn, char *out_buf, size_t cap);

/* Writes "<version> <cipher> <group>", e.g.
 * "TLSv1.3 TLS_AES_256_GCM_SHA384 X25519MLKEM768", and returns its length. */
BORG_TLS_API int borg_tls_cipher_info(const BorgTlsConn *conn, char *out_buf, size_t cap);

/* Sends close_notify (OK once queued; WANT_* to retry). Calling it again
 * waits for the peer's close_notify; alternatively read until BORG_TLS_EOF. */
BORG_TLS_API int borg_tls_shutdown(BorgTlsConn *conn);

/* Releases the connection without sending anything; the fd stays open. */
BORG_TLS_API void borg_tls_free(BorgTlsConn *conn);

#ifdef __cplusplus
}
#endif

#endif
