/* test_borg_tls.c — end-to-end verification of the borg_tls C ABI. */
#define _GNU_SOURCE
#include "borg_tls.h"

#include <openssl/evp.h>

#include <poll.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <time.h>
#include <unistd.h>

#define CHECK(cond)                                                                    \
    do {                                                                               \
        if (!(cond)) {                                                                 \
            fprintf(stderr, "FAIL %s:%d: %s\n", __FILE__, __LINE__, #cond);            \
            exit(1);                                                                   \
        }                                                                              \
    } while (0)

#define CHECK_RC(rc, want, conn)                                                       \
    do {                                                                               \
        int rc_ = (rc);                                                                \
        if (rc_ != (want)) {                                                           \
            char e_[512];                                                              \
            borg_tls_last_error((conn), e_, sizeof e_);                                \
            fprintf(stderr, "FAIL %s:%d: %s = %d, want %d (%s)\n", __FILE__, __LINE__, \
                    #rc, rc_, (int)(want), e_);                                        \
            exit(1);                                                                   \
        }                                                                              \
    } while (0)

static const unsigned char ALPN_CLIENT[] = "\x02h2\x08http/1.1";
static const unsigned char ALPN_SERVER[] = "\x08http/1.1";
#define WIRE_LEN(w) (sizeof(w) - 1)

static char tmp_paths[8][64];
static int tmp_count;

static const char *write_temp(const char *content)
{
    CHECK(tmp_count < 8);
    char *path = tmp_paths[tmp_count++];
    strcpy(path, "/tmp/borg_tls_test_XXXXXX");
    int fd = mkstemp(path);
    CHECK(fd >= 0);
    size_t len = strlen(content);
    CHECK(write(fd, content, len) == (ssize_t)len);
    close(fd);
    return path;
}

static void make_pair(int sv[2], int bufsize)
{
    CHECK(socketpair(AF_UNIX, SOCK_STREAM | SOCK_NONBLOCK | SOCK_CLOEXEC, 0, sv) == 0);
    if (bufsize > 0) {
        for (int i = 0; i < 2; i++) {
            CHECK(setsockopt(sv[i], SOL_SOCKET, SO_SNDBUF, &bufsize, sizeof bufsize) == 0);
            CHECK(setsockopt(sv[i], SOL_SOCKET, SO_RCVBUF, &bufsize, sizeof bufsize) == 0);
        }
    }
}

static short events_for(int status)
{
    return status == BORG_TLS_WANT_WRITE ? POLLOUT : POLLIN;
}

typedef struct {
    int client_rc, server_rc;
    int want_read, want_write;
} HandshakeResult;

/* Drives both handshakes with poll(); stops at the first hard failure. */
static HandshakeResult handshake_pair(BorgTlsConn *client, int cfd, BorgTlsConn *server, int sfd)
{
    HandshakeResult r = {BORG_TLS_WANT_READ, BORG_TLS_WANT_READ, 0, 0};
    for (int rounds = 0; rounds < 1000; rounds++) {
        if (r.server_rc > 0)
            r.server_rc = borg_tls_handshake(server);
        if (r.client_rc > 0)
            r.client_rc = borg_tls_handshake(client);
        int rcs[2] = {r.client_rc, r.server_rc};
        for (int i = 0; i < 2; i++) {
            r.want_read += rcs[i] == BORG_TLS_WANT_READ;
            r.want_write += rcs[i] == BORG_TLS_WANT_WRITE;
        }
        if (r.client_rc < 0 || r.server_rc < 0 || (r.client_rc == 0 && r.server_rc == 0))
            return r;
        struct pollfd p[2] = {{cfd, r.client_rc > 0 ? events_for(r.client_rc) : 0, 0},
                              {sfd, r.server_rc > 0 ? events_for(r.server_rc) : 0, 0}};
        CHECK(poll(p, 2, 5000) > 0); /* no progress within 5 s means deadlock */
    }
    CHECK(!"handshake did not converge");
    return r;
}

/* Reads until data, EOF or error, polling while the socket would block. */
static int read_blocking(BorgTlsConn *c, int fd, void *buf, size_t cap, size_t *n)
{
    for (;;) {
        int rc = borg_tls_read(c, buf, cap, n);
        if (rc != BORG_TLS_WANT_READ && rc != BORG_TLS_WANT_WRITE)
            return rc;
        struct pollfd p = {fd, events_for(rc), 0};
        CHECK(poll(&p, 1, 5000) == 1);
    }
}

static void write_all(BorgTlsConn *c, int fd, const void *buf, size_t len)
{
    size_t off = 0;
    while (off < len) {
        size_t n = 0;
        int rc = borg_tls_write(c, (const char *)buf + off, len - off, &n);
        if (rc == BORG_TLS_OK) {
            off += n;
            continue;
        }
        CHECK(rc == BORG_TLS_WANT_READ || rc == BORG_TLS_WANT_WRITE);
        struct pollfd p = {fd, events_for(rc), 0};
        CHECK(poll(&p, 1, 5000) == 1);
    }
}

typedef struct {
    int sv[2];
    BorgTlsConn *client, *server;
    HandshakeResult hs;
} Session;

static Session open_session(BorgTlsClientCtx *cctx, BorgTlsServerCtx *sctx, const char *host,
                            int bufsize)
{
    Session s;
    make_pair(s.sv, bufsize);
    s.client = borg_tls_connect_fd(cctx, s.sv[0], host);
    s.server = borg_tls_accept_fd(sctx, s.sv[1]);
    CHECK(s.client && s.server);
    s.hs = handshake_pair(s.client, s.sv[0], s.server, s.sv[1]);
    return s;
}

static void close_session(Session *s)
{
    borg_tls_free(s->client);
    borg_tls_free(s->server);
    close(s->sv[0]);
    close(s->sv[1]);
}

static double now_s(void)
{
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (double)ts.tv_sec + (double)ts.tv_nsec / 1e9;
}

/* ---- tests -------------------------------------------------------------- */

static void test_argument_validation(void)
{
    char err[512];
    CHECK(borg_tls_client_ctx_new(NULL, (const unsigned char *)"\x05h2", 3, 1) == NULL);
    CHECK(borg_tls_last_error(NULL, err, sizeof err) > 0 && strstr(err, "ALPN"));
    CHECK(borg_tls_server_ctx_new("/nonexistent/cert.pem", "/nonexistent/key.pem", NULL, 0) ==
          NULL);
    CHECK(borg_tls_last_error(NULL, err, sizeof err) > 0 && strstr(err, "/nonexistent/cert.pem"));
    CHECK(borg_tls_client_ctx_new("/nonexistent/ca.pem", NULL, 0, 1) == NULL);
    CHECK(borg_tls_server_ctx_new_ephemeral_selfsigned("bad,name", NULL, 0, NULL) == NULL);
    char tiny[16];
    size_t need = 0;
    CHECK(borg_tls_server_ctx_new_ephemeral_selfsigned("localhost", tiny, sizeof tiny, &need) ==
          NULL);
    CHECK(need > sizeof tiny);
    BorgTlsClientCtx *cctx = borg_tls_client_ctx_new(NULL, NULL, 0, 1);
    CHECK(cctx);
    CHECK(borg_tls_connect_fd(cctx, 0, NULL) == NULL);
    CHECK(borg_tls_connect_fd(cctx, -1, "example.com") == NULL);
    borg_tls_client_ctx_free(cctx);
    size_t n;
    CHECK(borg_tls_read(NULL, err, sizeof err, &n) == BORG_TLS_ERR_ARG);
    CHECK(borg_tls_write(NULL, err, 1, &n) == BORG_TLS_ERR_ARG);
    CHECK(borg_tls_handshake(NULL) == BORG_TLS_ERR_ARG);
    CHECK(borg_tls_pending(NULL) == 0);
    borg_tls_free(NULL);
    borg_tls_client_ctx_free(NULL);
    borg_tls_server_ctx_free(NULL);
    printf("ok   argument validation and constructor errors\n");
}

/* File-based server with ALPN, explicit WANT_READ transitions, pending(),
 * ALPN, cipher info, clean EOF in both directions. */
static void test_handshake_alpn_pending_eof(const char *cert_path, const char *key_path)
{
    BorgTlsServerCtx *sctx = borg_tls_server_ctx_new(cert_path, key_path, ALPN_SERVER,
                                                     WIRE_LEN(ALPN_SERVER));
    BorgTlsClientCtx *cctx =
        borg_tls_client_ctx_new(cert_path, ALPN_CLIENT, WIRE_LEN(ALPN_CLIENT), 1);
    CHECK(sctx && cctx);

    int sv[2];
    make_pair(sv, 0);
    BorgTlsConn *client = borg_tls_connect_fd(cctx, sv[0], "localhost");
    BorgTlsConn *server = borg_tls_accept_fd(sctx, sv[1]);
    CHECK(client && server);
    /* Contexts are reference counted: connections keep them alive. */
    borg_tls_client_ctx_free(cctx);
    borg_tls_server_ctx_free(sctx);

    /* Nothing sent yet: the server must wait; the client sends ClientHello
     * and must then wait for the ServerHello. */
    CHECK_RC(borg_tls_handshake(server), BORG_TLS_WANT_READ, server);
    CHECK_RC(borg_tls_handshake(client), BORG_TLS_WANT_READ, client);
    CHECK_RC(borg_tls_handshake(client), BORG_TLS_WANT_READ, client);
    HandshakeResult hs = handshake_pair(client, sv[0], server, sv[1]);
    CHECK_RC(hs.client_rc, BORG_TLS_OK, client);
    CHECK_RC(hs.server_rc, BORG_TLS_OK, server);
    CHECK_RC(borg_tls_handshake(client), BORG_TLS_OK, client); /* idempotent */

    char info[128], alpn[32];
    CHECK(borg_tls_cipher_info(client, info, sizeof info) > 0);
    CHECK(strncmp(info, "TLSv1.3 ", 8) == 0);
    CHECK(strstr(info, "X25519MLKEM768") != NULL);
    CHECK(borg_tls_cipher_info(client, info, 4) == BORG_TLS_ERR_BUFFER_TOO_SMALL);
    CHECK(borg_tls_cipher_info(client, info, sizeof info) > 0);
    CHECK(borg_tls_negotiated_alpn(client, alpn, sizeof alpn) == 8 && !strcmp(alpn, "http/1.1"));
    CHECK(borg_tls_negotiated_alpn(server, alpn, sizeof alpn) == 8 && !strcmp(alpn, "http/1.1"));
    CHECK(borg_tls_negotiated_alpn(server, alpn, 8) == BORG_TLS_ERR_BUFFER_TOO_SMALL);
    printf("ok   handshake (%s), ALPN http/1.1, WANT_READ transitions\n", info);

    /* One 1000-byte record: after reading 10 bytes, 990 are buffered and must
     * be readable without the socket becoming readable. */
    unsigned char msg[1000], got[2000];
    for (size_t i = 0; i < sizeof msg; i++)
        msg[i] = (unsigned char)(i * 7 + 3);
    write_all(server, sv[1], msg, sizeof msg);
    size_t n = 0;
    CHECK_RC(read_blocking(client, sv[0], got, 10, &n), BORG_TLS_OK, client);
    CHECK(n == 10);
    CHECK(borg_tls_pending(client) == 990);
    struct pollfd p = {sv[0], POLLIN, 0};
    CHECK(poll(&p, 1, 0) == 0); /* fd is not readable, yet data is pending */
    CHECK_RC(borg_tls_read(client, got + 10, sizeof got - 10, &n), BORG_TLS_OK, client);
    CHECK(n == 990 && memcmp(got, msg, sizeof msg) == 0);
    CHECK(borg_tls_pending(client) == 0);
    CHECK_RC(borg_tls_read(client, got, sizeof got, &n), BORG_TLS_WANT_READ, client);
    printf("ok   borg_tls_pending() exposes 990 buffered bytes without fd readiness\n");

    /* Client half-closes; server sees EOF, can still reply, then closes. */
    CHECK_RC(borg_tls_shutdown(client), BORG_TLS_OK, client);
    CHECK_RC(read_blocking(server, sv[1], got, sizeof got, &n), BORG_TLS_EOF, server);
    CHECK_RC(borg_tls_read(server, got, sizeof got, &n), BORG_TLS_EOF, server);
    write_all(server, sv[1], "bye", 3);
    CHECK_RC(borg_tls_shutdown(server), BORG_TLS_OK, server);
    CHECK_RC(read_blocking(client, sv[0], got, sizeof got, &n), BORG_TLS_OK, client);
    CHECK(n == 3 && memcmp(got, "bye", 3) == 0);
    CHECK_RC(read_blocking(client, sv[0], got, sizeof got, &n), BORG_TLS_EOF, client);
    CHECK_RC(borg_tls_shutdown(client), BORG_TLS_OK, client); /* peer close_notify received */
    printf("ok   close_notify yields BORG_TLS_EOF in both directions\n");

    borg_tls_free(client);
    borg_tls_free(server);
    close(sv[0]);
    close(sv[1]);
}

static void test_verification(void)
{
    char pem[16384], other_pem[16384], err[512];
    size_t len = 0;
    BorgTlsServerCtx *sctx =
        borg_tls_server_ctx_new_ephemeral_selfsigned("localhost", pem, sizeof pem, &len);
    CHECK(sctx && len == strlen(pem) && strstr(pem, "BEGIN CERTIFICATE"));
    const char *ca = write_temp(pem);
    BorgTlsClientCtx *trusting = borg_tls_client_ctx_new(ca, NULL, 0, 1);
    CHECK(trusting);

    /* Positive control for the ephemeral server. */
    Session s = open_session(trusting, sctx, "localhost", 0);
    CHECK_RC(s.hs.client_rc, BORG_TLS_OK, s.client);
    CHECK_RC(s.hs.server_rc, BORG_TLS_OK, s.server);
    char alpn[8];
    CHECK(borg_tls_negotiated_alpn(s.client, alpn, sizeof alpn) == 0 && alpn[0] == '\0');
    close_session(&s);

    /* Trusted certificate, wrong name. */
    s = open_session(trusting, sctx, "evil.example", 0);
    CHECK_RC(s.hs.client_rc, BORG_TLS_ERR_VERIFY, s.client);
    borg_tls_last_error(s.client, err, sizeof err);
    CHECK(strstr(err, "hostname mismatch"));
    CHECK(borg_tls_handshake(s.client) == BORG_TLS_ERR_VERIFY); /* sticky */
    size_t n;
    CHECK(borg_tls_write(s.client, "x", 1, &n) == BORG_TLS_ERR_VERIFY);
    printf("ok   hostname mismatch rejected: %s\n", err);
    close_session(&s);

    /* Partial-label wildcard style names must not match either. */
    s = open_session(trusting, sctx, "localhost.evil.example", 0);
    CHECK_RC(s.hs.client_rc, BORG_TLS_ERR_VERIFY, s.client);
    close_session(&s);

    /* System trust store does not contain the self-signed certificate. */
    BorgTlsClientCtx *system = borg_tls_client_ctx_new(NULL, NULL, 0, 0);
    CHECK(system);
    s = open_session(system, sctx, "localhost", 0);
    CHECK_RC(s.hs.client_rc, BORG_TLS_ERR_VERIFY, s.client);
    borg_tls_last_error(s.client, err, sizeof err);
    printf("ok   untrusted certificate rejected (system store): %s\n", err);
    close_session(&s);
    borg_tls_client_ctx_free(system);

    /* Trusting a different self-signed certificate with the same name. */
    BorgTlsServerCtx *other =
        borg_tls_server_ctx_new_ephemeral_selfsigned("localhost", other_pem, sizeof other_pem, &len);
    CHECK(other);
    borg_tls_server_ctx_free(other);
    BorgTlsClientCtx *wrong_ca = borg_tls_client_ctx_new(write_temp(other_pem), NULL, 0, 1);
    CHECK(wrong_ca);
    s = open_session(wrong_ca, sctx, "localhost", 0);
    CHECK_RC(s.hs.client_rc, BORG_TLS_ERR_VERIFY, s.client);
    /* The server learns about the failure through the client's alert. */
    int src = s.hs.server_rc;
    for (int i = 0; i < 100 && src > 0; i++) {
        struct pollfd p = {s.sv[1], events_for(src), 0};
        CHECK(poll(&p, 1, 5000) == 1);
        src = borg_tls_handshake(s.server);
    }
    CHECK_RC(src, BORG_TLS_ERR_PROTOCOL, s.server);
    borg_tls_last_error(s.server, err, sizeof err);
    printf("ok   untrusted certificate rejected (other CA); server saw: %s\n", err);
    close_session(&s);
    borg_tls_client_ctx_free(wrong_ca);

    borg_tls_client_ctx_free(trusting);
    borg_tls_server_ctx_free(sctx);

    /* IP literal identities are checked against IP subjectAltNames. */
    sctx = borg_tls_server_ctx_new_ephemeral_selfsigned("127.0.0.1", pem, sizeof pem, &len);
    CHECK(sctx);
    trusting = borg_tls_client_ctx_new(write_temp(pem), NULL, 0, 1);
    CHECK(trusting);
    s = open_session(trusting, sctx, "127.0.0.1", 0);
    CHECK_RC(s.hs.client_rc, BORG_TLS_OK, s.client);
    close_session(&s);
    s = open_session(trusting, sctx, "127.0.0.2", 0);
    CHECK_RC(s.hs.client_rc, BORG_TLS_ERR_VERIFY, s.client);
    close_session(&s);
    borg_tls_client_ctx_free(trusting);
    borg_tls_server_ctx_free(sctx);
    printf("ok   IP address identity verified and mismatched IP rejected\n");
}

/* ---- full duplex -------------------------------------------------------- */

#define STREAM_BYTES (16u * 1024 * 1024)

typedef struct {
    BorgTlsConn *conn;
    int fd;
    const unsigned char *out;
    size_t sent, received;
    int write_rc, read_rc;
    EVP_MD_CTX *hash;
    unsigned long want_read, want_write;
} Endpoint;

static void fill_pattern(unsigned char *buf, size_t len, uint64_t seed)
{
    uint64_t x = seed;
    for (size_t i = 0; i < len; i++) {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        buf[i] = (unsigned char)x;
    }
}

static void count_want(Endpoint *e, int rc)
{
    e->want_read += rc == BORG_TLS_WANT_READ;
    e->want_write += rc == BORG_TLS_WANT_WRITE;
}

static void pump(Endpoint *e, unsigned char *scratch, size_t scratch_cap)
{
    while (e->sent < STREAM_BYTES) {
        size_t chunk = STREAM_BYTES - e->sent, n = 0;
        if (chunk > 256 * 1024)
            chunk = 256 * 1024;
        e->write_rc = borg_tls_write(e->conn, e->out + e->sent, chunk, &n);
        if (e->write_rc != BORG_TLS_OK)
            break;
        CHECK(n > 0 && n <= chunk);
        e->sent += n;
    }
    count_want(e, e->write_rc);
    CHECK_RC(e->write_rc >= 0, 1, e->conn);
    while (e->received < STREAM_BYTES) {
        size_t n = 0;
        e->read_rc = borg_tls_read(e->conn, scratch, scratch_cap, &n);
        if (e->read_rc != BORG_TLS_OK)
            break;
        CHECK(EVP_DigestUpdate(e->hash, scratch, n) == 1);
        e->received += n;
    }
    count_want(e, e->read_rc);
    CHECK_RC(e->read_rc == BORG_TLS_OK || e->read_rc == BORG_TLS_WANT_READ ||
                 e->read_rc == BORG_TLS_WANT_WRITE,
             1, e->conn);
    CHECK(e->received <= STREAM_BYTES);
}

static short endpoint_events(const Endpoint *e)
{
    short ev = 0;
    if (e->sent < STREAM_BYTES)
        ev |= events_for(e->write_rc);
    if (e->received < STREAM_BYTES)
        ev |= events_for(e->read_rc);
    return ev;
}

static void test_full_duplex(BorgTlsClientCtx *cctx, BorgTlsServerCtx *sctx)
{
    /* Small kernel buffers force many WANT_WRITE/WANT_READ round trips. */
    Session s = open_session(cctx, sctx, "localhost", 16 * 1024);
    CHECK_RC(s.hs.client_rc, BORG_TLS_OK, s.client);
    CHECK_RC(s.hs.server_rc, BORG_TLS_OK, s.server);

    unsigned char *c2s = malloc(STREAM_BYTES), *s2c = malloc(STREAM_BYTES);
    unsigned char *scratch = malloc(64 * 1024);
    CHECK(c2s && s2c && scratch);
    fill_pattern(c2s, STREAM_BYTES, 0x9e3779b97f4a7c15ull);
    fill_pattern(s2c, STREAM_BYTES, 0xc2b2ae3d27d4eb4full);

    Endpoint ep[2] = {
        {s.client, s.sv[0], c2s, 0, 0, BORG_TLS_OK, BORG_TLS_OK, EVP_MD_CTX_new(), 0, 0},
        {s.server, s.sv[1], s2c, 0, 0, BORG_TLS_OK, BORG_TLS_OK, EVP_MD_CTX_new(), 0, 0},
    };
    for (int i = 0; i < 2; i++)
        CHECK(ep[i].hash && EVP_DigestInit_ex(ep[i].hash, EVP_sha256(), NULL) == 1);

    double start = now_s();
    unsigned long polls = 0;
    for (;;) {
        pump(&ep[0], scratch, 64 * 1024);
        pump(&ep[1], scratch, 64 * 1024);
        int done = 1;
        for (int i = 0; i < 2; i++)
            done &= ep[i].sent == STREAM_BYTES && ep[i].received == STREAM_BYTES;
        if (done)
            break;
        struct pollfd p[2] = {{ep[0].fd, endpoint_events(&ep[0]), 0},
                              {ep[1].fd, endpoint_events(&ep[1]), 0}};
        int pr = poll(p, 2, 10000);
        CHECK(pr > 0); /* timeout would mean a deadlock */
        polls++;
    }
    double secs = now_s() - start;

    unsigned char want_c2s[32], want_s2c[32], got_at_server[32], got_at_client[32];
    unsigned int len;
    CHECK(EVP_Digest(c2s, STREAM_BYTES, want_c2s, &len, EVP_sha256(), NULL) == 1);
    CHECK(EVP_Digest(s2c, STREAM_BYTES, want_s2c, &len, EVP_sha256(), NULL) == 1);
    CHECK(EVP_DigestFinal_ex(ep[1].hash, got_at_server, &len) == 1);
    CHECK(EVP_DigestFinal_ex(ep[0].hash, got_at_client, &len) == 1);
    CHECK(memcmp(want_c2s, got_at_server, 32) == 0);
    CHECK(memcmp(want_s2c, got_at_client, 32) == 0);
    CHECK(ep[0].want_write + ep[1].want_write > 0);
    CHECK(ep[0].want_read + ep[1].want_read > 0);
    printf("ok   full duplex 2 x 16 MiB in %.2fs (%.0f MiB/s aggregate), %lu polls, "
           "WANT_WRITE %lu/%lu, WANT_READ %lu/%lu, SHA-256 match c2s=%02x%02x%02x%02x.. "
           "s2c=%02x%02x%02x%02x..\n",
           secs, 32.0 / secs, polls, ep[0].want_write, ep[1].want_write, ep[0].want_read,
           ep[1].want_read, want_c2s[0], want_c2s[1], want_c2s[2], want_c2s[3], want_s2c[0],
           want_s2c[1], want_s2c[2], want_s2c[3]);

    /* Orderly close after the bulk transfer. */
    size_t n;
    CHECK_RC(borg_tls_shutdown(s.client), BORG_TLS_OK, s.client);
    CHECK_RC(borg_tls_shutdown(s.server), BORG_TLS_OK, s.server);
    CHECK_RC(read_blocking(s.server, s.sv[1], scratch, 64 * 1024, &n), BORG_TLS_EOF, s.server);
    CHECK_RC(read_blocking(s.client, s.sv[0], scratch, 64 * 1024, &n), BORG_TLS_EOF, s.client);

    EVP_MD_CTX_free(ep[0].hash);
    EVP_MD_CTX_free(ep[1].hash);
    free(c2s);
    free(s2c);
    free(scratch);
    close_session(&s);
}

/* EOF without close_notify must not look like a clean end of stream, and a
 * write to a closed peer must fail with an error instead of SIGPIPE. */
static void test_truncation_and_epipe(BorgTlsClientCtx *cctx, BorgTlsServerCtx *sctx)
{
    char buf[256], err[512];
    size_t n;
    Session s = open_session(cctx, sctx, "localhost", 0);
    CHECK_RC(s.hs.client_rc, BORG_TLS_OK, s.client);
    close(s.sv[1]);
    s.sv[1] = -1;
    CHECK_RC(read_blocking(s.client, s.sv[0], buf, sizeof buf, &n), BORG_TLS_ERR_TRUNCATED,
             s.client);
    borg_tls_last_error(s.client, err, sizeof err);
    printf("ok   truncated stream reported as BORG_TLS_ERR_TRUNCATED: %s\n", err);
    borg_tls_free(s.client);
    borg_tls_free(s.server);
    close(s.sv[0]);

    s = open_session(cctx, sctx, "localhost", 0);
    CHECK_RC(s.hs.client_rc, BORG_TLS_OK, s.client);
    close(s.sv[1]);
    s.sv[1] = -1;
    CHECK_RC(borg_tls_write(s.client, "hello", 5, &n), BORG_TLS_ERR_SYSCALL, s.client);
    borg_tls_last_error(s.client, err, sizeof err);
    CHECK(strstr(err, "pipe") || strstr(err, "Pipe"));
    printf("ok   write to closed peer -> BORG_TLS_ERR_SYSCALL without SIGPIPE: %s\n", err);
    borg_tls_free(s.client);
    borg_tls_free(s.server);
    close(s.sv[0]);
}

int main(void)
{
    char cert[16384], key[16384];
    size_t cert_len = 0, key_len = 0;
    CHECK_RC(borg_tls_generate_selfsigned("localhost", cert, sizeof cert, &cert_len, key,
                                          sizeof key, &key_len),
             BORG_TLS_OK, NULL);
    CHECK(cert_len == strlen(cert) && key_len == strlen(key) && strstr(key, "PRIVATE KEY"));
    const char *cert_path = write_temp(cert), *key_path = write_temp(key);

    test_argument_validation();
    test_handshake_alpn_pending_eof(cert_path, key_path);
    test_verification();

    BorgTlsServerCtx *sctx = borg_tls_server_ctx_new(cert_path, key_path, ALPN_SERVER,
                                                     WIRE_LEN(ALPN_SERVER));
    BorgTlsClientCtx *cctx =
        borg_tls_client_ctx_new(cert_path, ALPN_CLIENT, WIRE_LEN(ALPN_CLIENT), 1);
    CHECK(sctx && cctx);
    test_full_duplex(cctx, sctx);
    test_truncation_and_epipe(cctx, sctx);
    borg_tls_client_ctx_free(cctx);
    borg_tls_server_ctx_free(sctx);

    for (int i = 0; i < tmp_count; i++)
        unlink(tmp_paths[i]);
    printf("ALL TESTS PASSED\n");
    return 0;
}
