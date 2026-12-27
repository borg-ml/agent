/* Only the Grail imports renamed by build-macos.sh use this Linux ABI. */
#ifdef __APPLE__
#define _DARWIN_C_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <netdb.h>
#include <netinet/in.h>
#include <pthread.h>
#include <signal.h>
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/un.h>
#include <unistd.h>

enum {
    GRL_INET6 = 10, GRL_NONBLOCK = 2048, GRL_CLOEXEC = 524288,
    GRL_SOL_SOCKET = 1, GRL_REUSEADDR = 2, GRL_ERROR = 4, GRL_V6ONLY = 26,
    GRL_NOSIGNAL = 16384
};

/* One identity function per pointer kind: Grail gives one C symbol one prototype. */
uintptr_t borg_client_addr(const void *p) { return (uintptr_t)p; }
uintptr_t borg_client_addr_mut(void *p) { return (uintptr_t)p; }
uintptr_t borg_client_addr_str(const char *p) { return (uintptr_t)p; }
uintptr_t borg_client_addr_slot(const void **p) { return (uintptr_t)p; }

/* Grail reads this value immediately after a failed call. Never change the
 * thread's native errno: C libraries and Grail's Darwin runtime use it too. */
int *borg_grl_errno(void) {
    static _Thread_local int value;
    switch (errno) {
    case EAGAIN: value = 11; break;
    case ECONNABORTED: value = 103; break;
    case EALREADY: value = 114; break;
    case EINPROGRESS: value = 115; break;
    default: value = errno; break;
    }
    return &value;
}

static int set_flags(int fd, int flags) {
    if (fd < 0) return -1;
    if ((flags & GRL_CLOEXEC) && fcntl(fd, F_SETFD, FD_CLOEXEC) < 0) goto fail;
    if (flags & GRL_NONBLOCK) {
        int fl = fcntl(fd, F_GETFL);
        if (fl < 0 || fcntl(fd, F_SETFL, fl | O_NONBLOCK) < 0) goto fail;
    }
    return fd;
fail:;
    int error = errno;
    close(fd);
    errno = error;
    return -1;
}

int borg_grl_socket(int family, int type, int protocol) {
    if (family == GRL_INET6) family = AF_INET6;
    return set_flags(socket(family, type & ~(GRL_NONBLOCK | GRL_CLOEXEC), protocol), type);
}

/* Apple arm64 passes variadic arguments on the stack, Grail passes a fixed
 * third argument. net_tunnel only changes O_NONBLOCK; preserve native flags. */
int borg_grl_fcntl(int fd, int cmd, int64_t arg) {
    if (cmd == F_SETFL) {
        int fl = fcntl(fd, F_GETFL);
        if (fl < 0) return -1;
        return fcntl(fd, F_SETFL, (arg & GRL_NONBLOCK) ? fl | O_NONBLOCK : fl & ~O_NONBLOCK);
    }
    return fcntl(fd, cmd); /* F_GETFL or Darwin runtime F_FULLFSYNC */
}

int borg_grl_setsockopt(int fd, int level, int name, const void *value, socklen_t len) {
    if (level == GRL_SOL_SOCKET) {
        level = SOL_SOCKET;
        if (name == GRL_REUSEADDR) name = SO_REUSEADDR;
        else if (name == 9) name = SO_KEEPALIVE;
    } else if (level == IPPROTO_IPV6 && name == GRL_V6ONLY) {
        name = IPV6_V6ONLY;
    }
    return setsockopt(fd, level, name, value, len);
}

int borg_grl_getsockopt(int fd, int level, int name, void *value, socklen_t *len) {
    if (level == GRL_SOL_SOCKET && name == GRL_ERROR)
        return getsockopt(fd, SOL_SOCKET, SO_ERROR, value, len);
    return getsockopt(fd, level, name, value, len);
}

ssize_t borg_grl_send(int fd, const void *data, size_t len, int flags) {
    if (flags & GRL_NOSIGNAL) flags = (flags & ~GRL_NOSIGNAL) | MSG_NOSIGNAL;
    return send(fd, data, len, flags);
}

/* Grail encodes a little-endian uint16 family. Darwin uses length + family;
 * the remaining address bytes (port, IP, scope or Unix path) are identical. */
static int to_native(struct sockaddr_storage *out, const uint8_t *addr, socklen_t len) {
    if (len < 2 || len > sizeof *out) { errno = EINVAL; return -1; }
    if (addr[0] == AF_UNIX && len > sizeof(struct sockaddr_un)) {
        errno = ENAMETOOLONG;
        return -1;
    }
    memcpy(out, addr, len);
    out->ss_len = (uint8_t)len;
    out->ss_family = addr[0] == GRL_INET6 ? AF_INET6 : addr[0];
    return 0;
}

static void to_grail(uint8_t *addr) {
    addr[0] = addr[1] == AF_INET6 ? GRL_INET6 : addr[1];
    addr[1] = 0;
}

int borg_grl_bind(int fd, const void *addr, socklen_t len) {
    struct sockaddr_storage sa;
    if (to_native(&sa, addr, len) < 0) return -1;
    return bind(fd, (struct sockaddr *)&sa, len);
}

int borg_grl_connect(int fd, const void *addr, socklen_t len) {
    struct sockaddr_storage sa;
    if (to_native(&sa, addr, len) < 0) return -1;
    return connect(fd, (struct sockaddr *)&sa, len);
}

ssize_t borg_grl_sendto(int fd, const void *buf, size_t size, int flags,
                        const void *addr, socklen_t len) {
    struct sockaddr_storage sa;
    if (to_native(&sa, addr, len) < 0) return -1;
    return sendto(fd, buf, size, flags, (struct sockaddr *)&sa, len);
}

int borg_grl_accept4(int fd, void *addr, socklen_t *len, int flags) {
    socklen_t cap = len ? *len : 0;
    int client = accept(fd, addr, len);
    if (client >= 0 && addr && cap >= 2) to_grail(addr);
    return set_flags(client, flags);
}

int borg_grl_getsockname(int fd, void *addr, socklen_t *len) {
    socklen_t cap = *len;
    int rc = getsockname(fd, addr, len);
    if (!rc && cap >= 2) to_grail(addr);
    return rc;
}

int borg_grl_getpeername(int fd, void *addr, socklen_t *len) {
    socklen_t cap = *len;
    int rc = getpeername(fd, addr, len);
    if (!rc && cap >= 2) to_grail(addr);
    return rc;
}

ssize_t borg_grl_recvfrom(int fd, void *buf, size_t size, int flags, void *addr, socklen_t *len) {
    socklen_t cap = len ? *len : 0;
    ssize_t rc = recvfrom(fd, buf, size, flags, addr, len);
    if (rc >= 0 && addr && cap >= 2) to_grail(addr);
    return rc;
}

/* net_tunnel.resolve reads glibc's 48-byte addrinfo records, not Darwin's
 * (ai_addr and ai_canonname are reversed). It consumes at most 16 entries. */
struct grl_addrinfo {
    int flags, family, type, protocol;
    socklen_t len;
    uint8_t *addr;
    char *canonname;
    struct grl_addrinfo *next;
    uint8_t bytes[sizeof(struct sockaddr_in6)];
};
_Static_assert(offsetof(struct grl_addrinfo, addr) == 24 &&
               offsetof(struct grl_addrinfo, next) == 40, "Grail addrinfo layout");

int borg_grl_getaddrinfo(const char *node, const char *service, const uint8_t *hints,
                         struct grl_addrinfo **out) {
    struct addrinfo native = {.ai_flags = hints[0] ? AI_PASSIVE : 0, .ai_socktype = SOCK_STREAM};
    struct addrinfo *list;
    *out = NULL;
    int rc = getaddrinfo(node, service, &native, &list);
    if (rc) return rc;
    struct grl_addrinfo *items = calloc(16, sizeof *items);
    if (!items) {
        freeaddrinfo(list);
        return EAI_MEMORY;
    }
    int n = 0;
    for (struct addrinfo *a = list; a && n < 16; a = a->ai_next) {
        if (a->ai_family != AF_INET && a->ai_family != AF_INET6) continue;
        struct grl_addrinfo *item = &items[n];
        if (a->ai_addrlen > sizeof item->bytes) continue;
        item->len = a->ai_addrlen;
        item->addr = memcpy(item->bytes, a->ai_addr, item->len);
        to_grail(item->addr);
        item->family = item->addr[0];
        if (n) items[n - 1].next = item;
        n++;
    }
    freeaddrinfo(list);
    if (!n) {
        free(items);
        return EAI_NONAME;
    }
    *out = items;
    return 0;
}

void borg_grl_freeaddrinfo(struct grl_addrinfo *items) { free(items); }

int borg_grl_pthread_sigmask(int how, const sigset_t *set, sigset_t *old) {
    static const int actions[] = {SIG_BLOCK, SIG_UNBLOCK, SIG_SETMASK};
    if (how < 0 || how > 2) return EINVAL;
    return pthread_sigmask(actions[how], set, old);
}

/* borgd installs one process-lifetime SIGINT/SIGTERM fd before starting
 * workers. Its poll loop stops on readability and reads one 128-byte record.
 * Both ends close on re-exec. A full pipe already guarantees a wakeup. */
static volatile sig_atomic_t signal_writer = -1;

static void notify_stop(int sig) {
    int saved = errno;
    uint32_t record[32] = {(uint32_t)sig};
    (void)write(signal_writer, record, sizeof record);
    errno = saved;
}

int borg_grl_signalfd(int fd, const sigset_t *set, int flags) {
    if (fd != -1 || signal_writer >= 0 || !sigismember(set, SIGINT) || !sigismember(set, SIGTERM)) {
        errno = EINVAL;
        return -1;
    }
    int ends[2];
    if (pipe(ends) < 0) return -1;
    if (set_flags(ends[0], flags) < 0) {
        close(ends[1]);
        return -1;
    }
    if (set_flags(ends[1], GRL_CLOEXEC | GRL_NONBLOCK) < 0) {
        close(ends[0]);
        return -1;
    }
    signal_writer = ends[1];
    struct sigaction action = {.sa_handler = notify_stop, .sa_flags = SA_RESTART};
    sigemptyset(&action.sa_mask);
    struct sigaction prev_int, prev_term;
    if (sigaction(SIGINT, &action, &prev_int) == 0) {
        if (sigaction(SIGTERM, &action, &prev_term) == 0) {
            int rc = pthread_sigmask(SIG_UNBLOCK, set, NULL);
            if (!rc) return ends[0];
            sigaction(SIGTERM, &prev_term, NULL);
            errno = rc;
        }
        sigaction(SIGINT, &prev_int, NULL);
    }
    signal_writer = -1;
    close(ends[0]);
    close(ends[1]);
    return -1;
}

/* Grail's Darwin runtime reads the 144-byte 64-bit-inode struct stat. On macOS
 * x86_64, raw `_stat`/`_lstat` are legacy 32-bit-inode entry points (st_mode at
 * offset 8, st_ino at offset 4). Compiling through <sys/stat.h> binds to
 * `_stat$INODE64`/`_lstat$INODE64` on x86_64 and `_stat`/`_lstat` on arm64. */
_Static_assert(sizeof(struct stat) == 144 &&
               offsetof(struct stat, st_dev) == 0 &&
               offsetof(struct stat, st_mode) == 4 &&
               offsetof(struct stat, st_nlink) == 6 &&
               offsetof(struct stat, st_ino) == 8 &&
               offsetof(struct stat, st_uid) == 16 &&
               offsetof(struct stat, st_gid) == 20 &&
               offsetof(struct stat, st_atimespec) == 32 &&
               offsetof(struct stat, st_mtimespec) == 48 &&
               offsetof(struct stat, st_size) == 96,
               "Grail Darwin struct stat layout");

int borg_grl_stat(const char *path, struct stat *st) { return stat(path, st); }
int borg_grl_lstat(const char *path, struct stat *st) { return lstat(path, st); }
#endif
