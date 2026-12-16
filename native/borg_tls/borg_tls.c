/* borg_tls.c — see borg_tls.h for the contract. */
#if !defined(_WIN32) && !defined(_POSIX_C_SOURCE)
#define _POSIX_C_SOURCE 200809L
#endif

#include "borg_tls.h"

#include <errno.h>
#include <limits.h>
#include <stdarg.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include <openssl/bio.h>
#include <openssl/err.h>
#include <openssl/evp.h>
#include <openssl/pem.h>
#include <openssl/rand.h>
#include <openssl/ssl.h>
#include <openssl/x509v3.h>

#if defined(_WIN32)
#include <winsock2.h>
#define SOCK_ERRNO() WSAGetLastError()
#define SOCK_WOULD_BLOCK(e) ((e) == WSAEWOULDBLOCK)
#define SOCK_INTR(e) ((e) == WSAEINTR)
#else
#include <sys/socket.h>
#include <sys/types.h>
#define SOCK_ERRNO() errno
#define SOCK_WOULD_BLOCK(e) ((e) == EAGAIN || (e) == EWOULDBLOCK)
#define SOCK_INTR(e) ((e) == EINTR)
#endif

#ifndef MSG_NOSIGNAL
#define MSG_NOSIGNAL 0 /* Apple: SO_NOSIGPIPE is set on attach instead. */
#endif

#if OPENSSL_VERSION_NUMBER < 0x30200000L
#error "borg_tls requires OpenSSL 3.2 or newer"
#endif

#define ERR_CAP 512
#define PQC_GROUPS "X25519MLKEM768:X25519:P-256"
#define CLASSIC_GROUPS "X25519:P-256"
#define TLS12_CIPHERS "ECDHE+AESGCM:ECDHE+CHACHA20"

typedef struct {
    SSL_CTX *ssl_ctx;
    BIO_METHOD *bio_method;
    atomic_int refs;
    unsigned char *alpn;
    size_t alpn_len;
} Ctx;

struct BorgTlsClientCtx { Ctx base; int skip_verify; };
struct BorgTlsServerCtx { Ctx base; };

typedef struct {
    int fd;
    int eof; /* recv() returned 0 */
    int err; /* last hard socket error */
} Sock;

struct BorgTlsConn {
    SSL *ssl;
    Ctx *ctx;
    Sock sock;
    int fatal; /* sticky negative status once the session is unusable */
    char err[ERR_CAP];
};

/* Per-thread error of the last failed constructor (no connection exists). */
static _Thread_local char thread_err[ERR_CAP];

/* ---- errors ------------------------------------------------------------- */

/* Formats a message, appends and drains the OpenSSL error queue. */
static void format_err(char *dst, const char *fmt, va_list ap)
{
    int n = vsnprintf(dst, ERR_CAP, fmt, ap);
    size_t used = n < 0 ? 0 : (size_t)n;
    if (used >= ERR_CAP)
        used = ERR_CAP - 1;
    const char *data = NULL;
    int flags = 0;
    unsigned long e;
    while ((e = ERR_get_error_all(NULL, NULL, NULL, &data, &flags)) != 0) {
        if (used + 3 >= ERR_CAP)
            continue;
        char tmp[256];
        ERR_error_string_n(e, tmp, sizeof tmp);
        int has_data = (flags & ERR_TXT_STRING) && data && *data;
        n = snprintf(dst + used, ERR_CAP - used, "; %s%s%s", tmp, has_data ? " (" : "",
                     has_data ? data : "");
        used += n < 0 ? 0 : (size_t)n;
        if (has_data && used < ERR_CAP - 1)
            used += (size_t)snprintf(dst + used, ERR_CAP - used, ")");
        if (used >= ERR_CAP)
            used = ERR_CAP - 1;
    }
}

static void fail_thread(const char *fmt, ...)
{
    va_list ap;
    va_start(ap, fmt);
    format_err(thread_err, fmt, ap);
    va_end(ap);
}

static int fail_conn(BorgTlsConn *c, int code, const char *fmt, ...)
{
    va_list ap;
    va_start(ap, fmt);
    format_err(c->err, fmt, ap);
    va_end(ap);
    return code;
}

static void errno_text(int e, char *buf, size_t cap)
{
#if defined(_WIN32)
    snprintf(buf, cap, "WSA error %d", e);
#else
    if (strerror_r(e, buf, cap) != 0)
        snprintf(buf, cap, "errno %d", e);
#endif
}

int borg_tls_last_error(const BorgTlsConn *conn, char *buf, size_t cap)
{
    const char *msg = conn ? conn->err : thread_err;
    size_t len = strlen(msg);
    if (buf && cap > 0) {
        size_t n = len < cap - 1 ? len : cap - 1;
        memcpy(buf, msg, n);
        buf[n] = '\0';
    }
    return len > INT_MAX ? INT_MAX : (int)len;
}

/* ---- socket BIO (send/recv with MSG_NOSIGNAL; never closes the fd) ------- */

/* Use classic BIO_meth_set_write/read returning -1 on errors (matching OpenSSL's
 * bss_sock.c): on OpenSSL 3.5.x, a bwrite_ex callback returning 0 on a hard error
 * like EPIPE can make SSL_write_ex report success instead of SSL_ERROR_SYSCALL. */
static int sock_write(BIO *b, const char *data, int len)
{
    Sock *s = BIO_get_data(b);
    BIO_clear_retry_flags(b);
    if (!data || len <= 0)
        return 0;
    for (;;) {
#if defined(_WIN32)
        int n = send((SOCKET)s->fd, data, len, 0);
#else
        ssize_t n = send(s->fd, data, (size_t)len, MSG_NOSIGNAL);
#endif
        if (n >= 0)
            return (int)n;
        int e = SOCK_ERRNO();
        if (SOCK_INTR(e))
            continue;
        if (SOCK_WOULD_BLOCK(e))
            BIO_set_retry_write(b);
        else
            s->err = e;
        return -1;
    }
}

static int sock_read(BIO *b, char *data, int len)
{
    Sock *s = BIO_get_data(b);
    BIO_clear_retry_flags(b);
    if (!data || len <= 0)
        return 0;
    for (;;) {
#if defined(_WIN32)
        int n = recv((SOCKET)s->fd, data, len, 0);
#else
        ssize_t n = recv(s->fd, data, (size_t)len, 0);
#endif
        if (n > 0)
            return (int)n;
        if (n == 0) {
            s->eof = 1;
            return 0;
        }
        int e = SOCK_ERRNO();
        if (SOCK_INTR(e))
            continue;
        if (SOCK_WOULD_BLOCK(e))
            BIO_set_retry_read(b);
        else
            s->err = e;
        return -1;
    }
}

static long sock_ctrl(BIO *b, int cmd, long num, void *ptr)
{
    (void)num;
    Sock *s = BIO_get_data(b);
    switch (cmd) {
    case BIO_CTRL_FLUSH:
        return 1;
    case BIO_CTRL_EOF:
        return s->eof;
    case BIO_C_GET_FD:
        if (ptr)
            *(int *)ptr = s->fd;
        return s->fd;
    default:
        return 0;
    }
}

/* ---- contexts ----------------------------------------------------------- */

static int alpn_wire_valid(const unsigned char *w, size_t len)
{
    if (len == 0 || len > 0xffff)
        return 0;
    for (size_t i = 0; i < len;) {
        size_t l = w[i];
        if (l == 0 || l > len - i - 1)
            return 0;
        i += 1 + l;
    }
    return 1;
}

static void ctx_release(Ctx *c)
{
    if (!c || atomic_fetch_sub_explicit(&c->refs, 1, memory_order_acq_rel) != 1)
        return;
    SSL_CTX_free(c->ssl_ctx);
    BIO_meth_free(c->bio_method);
    free(c->alpn);
    free(c);
}

/* Common hardening for both roles. Returns 0 (with thread error) on failure. */
static int ctx_init(Ctx *c, const SSL_METHOD *method, int min_version, const unsigned char *alpn,
                    size_t alpn_len)
{
    atomic_init(&c->refs, 1);
    if (alpn || alpn_len) {
        if (!alpn || !alpn_wire_valid(alpn, alpn_len)) {
            fail_thread("invalid ALPN wire list");
            return 0;
        }
        c->alpn = malloc(alpn_len);
        if (!c->alpn) {
            fail_thread("out of memory");
            return 0;
        }
        memcpy(c->alpn, alpn, alpn_len);
        c->alpn_len = alpn_len;
    }
    c->ssl_ctx = SSL_CTX_new(method);
    if (!c->ssl_ctx) {
        fail_thread("SSL_CTX_new failed");
        return 0;
    }
    if (!SSL_CTX_set_min_proto_version(c->ssl_ctx, min_version) ||
        !SSL_CTX_set_cipher_list(c->ssl_ctx, TLS12_CIPHERS)) {
        fail_thread("cannot configure protocol versions/ciphers");
        return 0;
    }
    if (!SSL_CTX_set1_groups_list(c->ssl_ctx, PQC_GROUPS)) {
        ERR_clear_error(); /* provider without ML-KEM: classic groups only */
        if (!SSL_CTX_set1_groups_list(c->ssl_ctx, CLASSIC_GROUPS)) {
            fail_thread("cannot configure key exchange groups");
            return 0;
        }
    }
    SSL_CTX_set_options(c->ssl_ctx, SSL_OP_NO_COMPRESSION | SSL_OP_NO_RENEGOTIATION);
    SSL_CTX_set_mode(c->ssl_ctx, SSL_MODE_ENABLE_PARTIAL_WRITE | SSL_MODE_ACCEPT_MOVING_WRITE_BUFFER);
    SSL_CTX_clear_mode(c->ssl_ctx, SSL_MODE_AUTO_RETRY);

    c->bio_method = BIO_meth_new(BIO_TYPE_SOURCE_SINK | BIO_TYPE_DESCRIPTOR, "borg_tls_socket");
    if (!c->bio_method || !BIO_meth_set_write(c->bio_method, sock_write) ||
        !BIO_meth_set_read(c->bio_method, sock_read) ||
        !BIO_meth_set_ctrl(c->bio_method, sock_ctrl)) {
        fail_thread("cannot create socket BIO method");
        return 0;
    }
    return 1;
}

static Ctx *ctx_alloc(size_t size)
{
    Ctx *c = calloc(1, size);
    if (!c)
        fail_thread("out of memory");
    return c;
}

BorgTlsClientCtx *borg_tls_client_ctx_new(const char *ca_file_or_null,
                                          const unsigned char *alpn_wire_or_null, size_t alpn_len,
                                          int min_tls13)
{
    ERR_clear_error();
    BorgTlsClientCtx *cc = (BorgTlsClientCtx *)ctx_alloc(sizeof *cc);
    if (!cc)
        return NULL;
    Ctx *c = &cc->base;
    if (!ctx_init(c, TLS_client_method(), min_tls13 ? TLS1_3_VERSION : TLS1_2_VERSION,
                  alpn_wire_or_null, alpn_len))
        goto fail;
    SSL_CTX_set_verify(c->ssl_ctx, SSL_VERIFY_PEER, NULL);
    if (ca_file_or_null) {
        if (!SSL_CTX_load_verify_locations(c->ssl_ctx, ca_file_or_null, NULL)) {
            fail_thread("cannot load CA file '%s'", ca_file_or_null);
            goto fail;
        }
#if defined(_WIN32)
    /* A standalone DLL distribution has no MSYS2 CA bundle. */
    } else if (!SSL_CTX_load_verify_store(c->ssl_ctx, "org.openssl.winstore:")) {
#else
    } else if (!SSL_CTX_set_default_verify_paths(c->ssl_ctx)) {
#endif
        fail_thread("cannot load system CA store");
        goto fail;
    }
    if (c->alpn && SSL_CTX_set_alpn_protos(c->ssl_ctx, c->alpn, (unsigned)c->alpn_len) != 0) {
        fail_thread("cannot set ALPN protocols");
        goto fail;
    }
    return cc;
fail:
    ctx_release(c);
    return NULL;
}

BorgTlsClientCtx *borg_tls_client_ctx_new_unverified(const unsigned char *alpn_wire_or_null,
                                                     size_t alpn_len)
{
    ERR_clear_error();
    BorgTlsClientCtx *cc = (BorgTlsClientCtx *)ctx_alloc(sizeof *cc);
    if (!cc)
        return NULL;
    cc->skip_verify = 1;
    Ctx *c = &cc->base;
    if (!ctx_init(c, TLS_client_method(), TLS1_3_VERSION, alpn_wire_or_null, alpn_len))
        goto fail;
    SSL_CTX_set_verify(c->ssl_ctx, SSL_VERIFY_NONE, NULL);
    if (c->alpn && SSL_CTX_set_alpn_protos(c->ssl_ctx, c->alpn, (unsigned)c->alpn_len) != 0) {
        fail_thread("cannot set ALPN protocols");
        goto fail;
    }
    return cc;
fail:
    ctx_release(c);
    return NULL;
}

void borg_tls_client_ctx_free(BorgTlsClientCtx *ctx)
{
    if (ctx)
        ctx_release(&ctx->base);
}

static int alpn_select(SSL *ssl, const unsigned char **out, unsigned char *outlen,
                       const unsigned char *in, unsigned int inlen, void *arg)
{
    (void)ssl;
    const Ctx *c = arg;
    unsigned char *sel = NULL;
    if (SSL_select_next_proto(&sel, outlen, c->alpn, (unsigned)c->alpn_len, in, inlen) !=
        OPENSSL_NPN_NEGOTIATED)
        return SSL_TLSEXT_ERR_NOACK;
    *out = sel;
    return SSL_TLSEXT_ERR_OK;
}

static BorgTlsServerCtx *server_ctx_create(const unsigned char *alpn, size_t alpn_len)
{
    BorgTlsServerCtx *sc = (BorgTlsServerCtx *)ctx_alloc(sizeof *sc);
    if (!sc)
        return NULL;
    Ctx *c = &sc->base;
    static const unsigned char sid_ctx[] = "borg_tls";
    if (!ctx_init(c, TLS_server_method(), TLS1_2_VERSION, alpn, alpn_len) ||
        !SSL_CTX_set_session_id_context(c->ssl_ctx, sid_ctx, sizeof sid_ctx - 1)) {
        if (!thread_err[0])
            fail_thread("cannot configure server context");
        ctx_release(c);
        return NULL;
    }
    SSL_CTX_set_options(c->ssl_ctx, SSL_OP_CIPHER_SERVER_PREFERENCE);
    if (c->alpn)
        SSL_CTX_set_alpn_select_cb(c->ssl_ctx, alpn_select, c);
    return sc;
}

BorgTlsServerCtx *borg_tls_server_ctx_new(const char *cert_pem_path, const char *key_pem_path,
                                          const unsigned char *alpn_wire_or_null, size_t alpn_len)
{
    ERR_clear_error();
    thread_err[0] = '\0';
    if (!cert_pem_path || !key_pem_path) {
        fail_thread("certificate and key paths are required");
        return NULL;
    }
    BorgTlsServerCtx *sc = server_ctx_create(alpn_wire_or_null, alpn_len);
    if (!sc)
        return NULL;
    SSL_CTX *s = sc->base.ssl_ctx;
    if (SSL_CTX_use_certificate_chain_file(s, cert_pem_path) != 1) {
        fail_thread("cannot load certificate chain '%s'", cert_pem_path);
    } else if (SSL_CTX_use_PrivateKey_file(s, key_pem_path, SSL_FILETYPE_PEM) != 1) {
        fail_thread("cannot load private key '%s'", key_pem_path);
    } else if (SSL_CTX_check_private_key(s) != 1) {
        fail_thread("private key does not match certificate");
    } else {
        return sc;
    }
    ctx_release(&sc->base);
    return NULL;
}

void borg_tls_server_ctx_free(BorgTlsServerCtx *ctx)
{
    if (ctx)
        ctx_release(&ctx->base);
}

/* ---- self-signed certificates ------------------------------------------- */

static int is_ip_literal(const char *name)
{
    ASN1_OCTET_STRING *ip = a2i_IPADDRESS(name);
    if (!ip)
        return 0;
    ASN1_OCTET_STRING_free(ip);
    return 1;
}

static int add_ext(X509 *x, int nid, const char *value)
{
    X509V3_CTX v3;
    X509V3_set_ctx_nodb(&v3);
    X509V3_set_ctx(&v3, x, x, NULL, NULL, 0);
    X509_EXTENSION *ext = X509V3_EXT_conf_nid(NULL, &v3, nid, value);
    int ok = ext && X509_add_ext(x, ext, -1);
    X509_EXTENSION_free(ext);
    return ok;
}

static int make_selfsigned(const char *cn, X509 **out_x, EVP_PKEY **out_k)
{
    *out_x = NULL;
    *out_k = NULL;
    size_t len = cn ? strlen(cn) : 0;
    if (len == 0 || len > 64) {
        fail_thread("common name must be 1..64 characters");
        return 0;
    }
    for (size_t i = 0; i < len; i++) {
        char ch = cn[i];
        if (!((ch >= 'a' && ch <= 'z') || (ch >= 'A' && ch <= 'Z') || (ch >= '0' && ch <= '9') ||
              ch == '.' || ch == '-' || ch == ':' || ch == '*')) {
            fail_thread("common name contains invalid characters");
            return 0;
        }
    }
    char san[80];
    snprintf(san, sizeof san, "%s:%s", is_ip_literal(cn) ? "IP" : "DNS", cn);

    uint64_t serial = 0;
    EVP_PKEY *k = EVP_PKEY_Q_keygen(NULL, NULL, "ML-DSA-65");
    if (!k) {
        ERR_clear_error();
        k = EVP_PKEY_Q_keygen(NULL, NULL, "ED25519");
    }
    X509 *x = X509_new();
    X509_NAME *name = X509_NAME_new();
    int ok = k && x && name && RAND_bytes((unsigned char *)&serial, sizeof serial) == 1 &&
             X509_set_version(x, X509_VERSION_3) &&
             ASN1_INTEGER_set_uint64(X509_get_serialNumber(x), (serial >> 1) | 1) &&
             X509_gmtime_adj(X509_getm_notBefore(x), -3600) &&
             X509_gmtime_adj(X509_getm_notAfter(x), 30L * 24 * 3600) &&
             X509_NAME_add_entry_by_txt(name, "CN", MBSTRING_ASC, (const unsigned char *)cn, -1, -1,
                                        0) &&
             X509_set_subject_name(x, name) && X509_set_issuer_name(x, name) &&
             X509_set_pubkey(x, k) && add_ext(x, NID_basic_constraints, "critical,CA:FALSE") &&
             add_ext(x, NID_key_usage, "critical,digitalSignature") &&
             add_ext(x, NID_ext_key_usage, "serverAuth") &&
             add_ext(x, NID_subject_key_identifier, "hash") &&
             add_ext(x, NID_subject_alt_name, san) && X509_sign(x, k, NULL) > 0;
    X509_NAME_free(name);
    if (!ok) {
        fail_thread("cannot generate self-signed certificate");
        X509_free(x);
        EVP_PKEY_free(k);
        return 0;
    }
    *out_x = x;
    *out_k = k;
    return 1;
}

/* Copies the PEM held by `mem` into dst (NUL-terminated). */
static int copy_pem(BIO *mem, char *dst, size_t cap, size_t *out_len, const char *what)
{
    char *p = NULL;
    long n = BIO_get_mem_data(mem, &p);
    if (n <= 0) {
        fail_thread("cannot encode %s", what);
        return BORG_TLS_ERR;
    }
    if (out_len)
        *out_len = (size_t)n;
    if (!dst)
        return BORG_TLS_OK;
    if (cap <= (size_t)n) {
        fail_thread("%s buffer too small (need %ld bytes plus NUL)", what, n);
        return BORG_TLS_ERR_BUFFER_TOO_SMALL;
    }
    memcpy(dst, p, (size_t)n);
    dst[n] = '\0';
    return BORG_TLS_OK;
}

static int export_cert(X509 *x, char *dst, size_t cap, size_t *out_len)
{
    BIO *mem = BIO_new(BIO_s_mem());
    int rc = BORG_TLS_ERR_NOMEM;
    if (!mem)
        fail_thread("out of memory");
    else if (!PEM_write_bio_X509(mem, x))
        fail_thread("cannot encode certificate");
    else
        rc = copy_pem(mem, dst, cap, out_len, "certificate");
    BIO_free(mem);
    return rc < 0 && rc != BORG_TLS_ERR_NOMEM && rc != BORG_TLS_ERR_BUFFER_TOO_SMALL ? BORG_TLS_ERR
                                                                                     : rc;
}

int borg_tls_generate_selfsigned(const char *cn, char *cert_pem, size_t cert_cap, size_t *cert_len,
                                 char *key_pem, size_t key_cap, size_t *key_len)
{
    ERR_clear_error();
    X509 *x;
    EVP_PKEY *k;
    if (!make_selfsigned(cn, &x, &k))
        return BORG_TLS_ERR_ARG;
    int rc = export_cert(x, cert_pem, cert_cap, cert_len);
    if (rc == BORG_TLS_OK) {
        BIO *mem = BIO_new(BIO_s_mem());
        if (!mem) {
            fail_thread("out of memory");
            rc = BORG_TLS_ERR_NOMEM;
        } else if (!PEM_write_bio_PrivateKey(mem, k, NULL, NULL, 0, NULL, NULL)) {
            fail_thread("cannot encode private key");
            rc = BORG_TLS_ERR;
        } else {
            rc = copy_pem(mem, key_pem, key_cap, key_len, "private key");
        }
        BIO_free(mem);
    }
    X509_free(x);
    EVP_PKEY_free(k);
    return rc;
}

BorgTlsServerCtx *borg_tls_server_ctx_new_ephemeral_selfsigned(const char *cn, char *out_cert_pem,
                                                               size_t cap, size_t *out_len)
{
    ERR_clear_error();
    thread_err[0] = '\0';
    X509 *x;
    EVP_PKEY *k;
    if (!make_selfsigned(cn, &x, &k))
        return NULL;
    BorgTlsServerCtx *sc = NULL;
    if (export_cert(x, out_cert_pem, cap, out_len) == BORG_TLS_OK &&
        (sc = server_ctx_create(NULL, 0)) != NULL) {
        SSL_CTX *s = sc->base.ssl_ctx;
        if (SSL_CTX_use_certificate(s, x) != 1 || SSL_CTX_use_PrivateKey(s, k) != 1 ||
            SSL_CTX_check_private_key(s) != 1) {
            fail_thread("cannot install ephemeral certificate");
            ctx_release(&sc->base);
            sc = NULL;
        }
    }
    X509_free(x);
    EVP_PKEY_free(k);
    return sc;
}

/* ---- connections -------------------------------------------------------- */

static BorgTlsConn *conn_new(Ctx *ctx, int fd)
{
#if !defined(_WIN32)
    if (fd < 0) {
        fail_thread("invalid socket fd %d", fd);
        return NULL;
    }
#endif
#if defined(SO_NOSIGPIPE)
    int one = 1;
    (void)setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &one, sizeof one);
#endif
    BorgTlsConn *c = calloc(1, sizeof *c);
    if (!c) {
        fail_thread("out of memory");
        return NULL;
    }
    c->sock.fd = fd;
    c->ssl = SSL_new(ctx->ssl_ctx);
    BIO *bio = c->ssl ? BIO_new(ctx->bio_method) : NULL;
    if (!bio) {
        fail_thread("cannot create TLS connection");
        SSL_free(c->ssl);
        free(c);
        return NULL;
    }
    BIO_set_data(bio, &c->sock);
    BIO_set_init(bio, 1);
    SSL_set_bio(c->ssl, bio, bio);
    atomic_fetch_add_explicit(&ctx->refs, 1, memory_order_relaxed);
    c->ctx = ctx;
    return c;
}

/* OpenSSL 4 split SSL_set1_host() into explicit DNS and IP reference IDs. */
static int set_peer_dns(SSL *ssl, const char *name)
{
#if OPENSSL_VERSION_NUMBER >= 0x40000000L
    return SSL_set1_dnsname(ssl, name);
#else
    return SSL_set1_host(ssl, name);
#endif
}

static int set_peer_ip(SSL *ssl, const char *ip)
{
#if OPENSSL_VERSION_NUMBER >= 0x40000000L
    return SSL_set1_ipaddr(ssl, ip);
#else
    return X509_VERIFY_PARAM_set1_ip_asc(SSL_get0_param(ssl), ip);
#endif
}

BorgTlsConn *borg_tls_connect_fd(BorgTlsClientCtx *ctx, int fd, const char *sni_hostname)
{
    ERR_clear_error();
    size_t len = sni_hostname ? strlen(sni_hostname) : 0;
    if (!ctx || len == 0 || len > 253) {
        fail_thread("client context and a hostname (1..253 chars) are required");
        return NULL;
    }
    BorgTlsConn *c = conn_new(&ctx->base, fd);
    if (!c)
        return NULL;
    SSL_set_connect_state(c->ssl);
    if (!ctx->skip_verify) {
        SSL_set_hostflags(c->ssl, X509_CHECK_FLAG_NO_PARTIAL_WILDCARDS |
                                      X509_CHECK_FLAG_NEVER_CHECK_SUBJECT);
        int ok = is_ip_literal(sni_hostname) ? set_peer_ip(c->ssl, sni_hostname)
                                             : SSL_set_tlsext_host_name(c->ssl, sni_hostname) &&
                                                   set_peer_dns(c->ssl, sni_hostname);
        if (!ok) {
            fail_thread("cannot set peer name '%s'", sni_hostname);
            borg_tls_free(c);
            return NULL;
        }
    } else if (!is_ip_literal(sni_hostname)) {
        SSL_set_tlsext_host_name(c->ssl, sni_hostname);
    }
    return c;
}

BorgTlsConn *borg_tls_accept_fd(BorgTlsServerCtx *ctx, int fd)
{
    ERR_clear_error();
    if (!ctx) {
        fail_thread("server context is required");
        return NULL;
    }
    BorgTlsConn *c = conn_new(&ctx->base, fd);
    if (c)
        SSL_set_accept_state(c->ssl);
    return c;
}

/* Maps a failed SSL_* call to a status; must run before the queue is touched. */
static int map_status(BorgTlsConn *c, int ret, int reading, const char *op)
{
    int code;
    switch (SSL_get_error(c->ssl, ret)) {
    case SSL_ERROR_WANT_READ:
        ERR_clear_error();
        return BORG_TLS_WANT_READ;
    case SSL_ERROR_WANT_WRITE:
        ERR_clear_error();
        return BORG_TLS_WANT_WRITE;
    case SSL_ERROR_ZERO_RETURN:
        ERR_clear_error();
        if (reading)
            return BORG_TLS_EOF;
        return fail_conn(c, BORG_TLS_ERR_CLOSED, "%s: peer closed the TLS session", op);
    case SSL_ERROR_SYSCALL:
        if (c->sock.err) {
            char text[128];
            errno_text(c->sock.err, text, sizeof text);
            code = fail_conn(c, BORG_TLS_ERR_SYSCALL, "%s: socket error: %s", op, text);
        } else if (c->sock.eof) {
            code = fail_conn(c, BORG_TLS_ERR_TRUNCATED,
                             "%s: connection closed without TLS close_notify", op);
        } else {
            code = fail_conn(c, BORG_TLS_ERR, "%s: TLS transport failure", op);
        }
        break;
    case SSL_ERROR_SSL: {
        long v = SSL_get_verify_result(c->ssl);
        if (v != X509_V_OK) {
            code = fail_conn(c, BORG_TLS_ERR_VERIFY, "%s: certificate verification failed: %s",
                             op, X509_verify_cert_error_string(v));
        } else if (ERR_GET_REASON(ERR_peek_error()) == SSL_R_UNEXPECTED_EOF_WHILE_READING) {
            code = fail_conn(c, BORG_TLS_ERR_TRUNCATED,
                             "%s: connection closed without TLS close_notify", op);
        } else {
            code = fail_conn(c, BORG_TLS_ERR_PROTOCOL, "%s: TLS protocol error", op);
        }
        break;
    }
    default:
        code = fail_conn(c, BORG_TLS_ERR, "%s: unexpected TLS state", op);
        break;
    }
    c->fatal = code;
    return code;
}

static void begin_op(BorgTlsConn *c)
{
    ERR_clear_error();
    c->sock.err = 0;
}

int borg_tls_handshake(BorgTlsConn *conn)
{
    if (!conn)
        return BORG_TLS_ERR_ARG;
    if (conn->fatal)
        return conn->fatal;
    begin_op(conn);
    int r = SSL_do_handshake(conn->ssl);
    return r == 1 ? BORG_TLS_OK : map_status(conn, r, 0, "handshake");
}

int borg_tls_read(BorgTlsConn *conn, void *buf, size_t cap, size_t *out_n)
{
    if (out_n)
        *out_n = 0;
    if (!conn || !out_n || (!buf && cap))
        return BORG_TLS_ERR_ARG;
    if (conn->fatal)
        return conn->fatal;
    if (cap == 0)
        return BORG_TLS_OK;
    begin_op(conn);
    size_t n = 0;
    int r = SSL_read_ex(conn->ssl, buf, cap, &n);
    if (r == 1) {
        *out_n = n;
        return BORG_TLS_OK;
    }
    return map_status(conn, r, 1, "read");
}

int borg_tls_write(BorgTlsConn *conn, const void *buf, size_t len, size_t *out_n)
{
    if (out_n)
        *out_n = 0;
    if (!conn || !out_n || (!buf && len))
        return BORG_TLS_ERR_ARG;
    if (conn->fatal)
        return conn->fatal;
    if (len == 0)
        return BORG_TLS_OK;
    begin_op(conn);
    size_t n = 0;
    int r = SSL_write_ex(conn->ssl, buf, len, &n);
    if (r == 1) {
        *out_n = n;
        return BORG_TLS_OK;
    }
    return map_status(conn, r, 0, "write");
}

size_t borg_tls_pending(const BorgTlsConn *conn)
{
    if (!conn || conn->fatal)
        return 0;
    int n = SSL_pending(conn->ssl);
    return n > 0 ? (size_t)n : 0;
}

int borg_tls_negotiated_alpn(const BorgTlsConn *conn, char *out_buf, size_t cap)
{
    if (!conn || (!out_buf && cap))
        return BORG_TLS_ERR_ARG;
    const unsigned char *p = NULL;
    unsigned int len = 0;
    SSL_get0_alpn_selected(conn->ssl, &p, &len);
    if (cap <= len)
        return BORG_TLS_ERR_BUFFER_TOO_SMALL;
    if (len)
        memcpy(out_buf, p, len);
    out_buf[len] = '\0';
    return (int)len;
}

int borg_tls_cipher_info(const BorgTlsConn *conn, char *out_buf, size_t cap)
{
    if (!conn || (!out_buf && cap))
        return BORG_TLS_ERR_ARG;
    const char *cipher = SSL_get_cipher_name(conn->ssl);
    const char *group = SSL_get0_group_name(conn->ssl);
    int n = snprintf(out_buf, cap, "%s %s %s", SSL_get_version(conn->ssl),
                     cipher ? cipher : "(none)", group ? group : "(none)");
    if (n < 0)
        return BORG_TLS_ERR;
    return (size_t)n < cap ? n : BORG_TLS_ERR_BUFFER_TOO_SMALL;
}

int borg_tls_shutdown(BorgTlsConn *conn)
{
    if (!conn)
        return BORG_TLS_ERR_ARG;
    if (conn->fatal)
        return conn->fatal;
    begin_op(conn);
    int r = SSL_shutdown(conn->ssl);
    return r >= 0 ? BORG_TLS_OK : map_status(conn, r, 0, "shutdown");
}

void borg_tls_free(BorgTlsConn *conn)
{
    if (!conn)
        return;
    SSL_free(conn->ssl);
    ctx_release(conn->ctx);
    free(conn);
}
