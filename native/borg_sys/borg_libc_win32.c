/* Grail's lib "c" imports use Linux constants and layouts even in PE images.
 * Build as c.dll with --export-all-symbols -lws2_32 -ladvapi32 -lntdll. Keep the
 * wrappers distinct from Winsock/CRT imports. The borg_ names are also used
 * where Grail would coalesce a symbol with its own ws2_32.dll import. */
#ifndef _WIN32_WINNT
#define _WIN32_WINNT 0x0a00
#endif
#define WIN32_LEAN_AND_MEAN
#include <winsock2.h>
#include <ws2tcpip.h>
#include <windows.h>
#include <winternl.h>
#include <stdint.h>
#include <stddef.h>
#include <stdlib.h>
#include <string.h>

#define POSIX(name) __asm__(".section .drectve\n.ascii \" -export:" #name "=borg_" #name "\"\n.text")

/* Not CRT errno: in particular EAGAIN, EINPROGRESS and ENOTCONN are
 * inspected numerically by Grail. Don't let unrelated CRT calls change it. */
static _Thread_local int posix_error;
__declspec(dllexport) int *__errno_location(void) { return &posix_error; }
static int fail(int error) { posix_error = error; return -1; }

static int linux_error(DWORD e) {
    switch (e) {
    case 0: return 0;
    case ERROR_ACCESS_DENIED: case WSAEACCES: return 13;
    case ERROR_FILE_NOT_FOUND: case ERROR_PATH_NOT_FOUND: return 2;
    case ERROR_INVALID_HANDLE: case WSAEBADF: return 9;
    case ERROR_OPERATION_ABORTED: case WSAEINTR: return 4;
    case ERROR_NOT_ENOUGH_MEMORY: case ERROR_OUTOFMEMORY: return 12;
    case ERROR_INVALID_PARAMETER: case WSAEINVAL: return 22;
    case ERROR_BROKEN_PIPE: case ERROR_PIPE_NOT_CONNECTED: return 32;
    case ERROR_DISK_FULL: return 28;
    case ERROR_NO_DATA: case ERROR_IO_PENDING: case WSAEWOULDBLOCK: return 11;
    case WSAEFAULT: return 14;
    case WSAEMFILE: return 24;
    case WSAENOTSOCK: return 88;
    case WSAEDESTADDRREQ: return 89;
    case WSAEMSGSIZE: return 90;
    case WSAEPROTOTYPE: return 91;
    case WSAENOPROTOOPT: return 92;
    case WSAEPROTONOSUPPORT: return 93;
    case WSAEOPNOTSUPP: return 95;
    case WSAEAFNOSUPPORT: return 97;
    case WSAEADDRINUSE: return 98;
    case WSAEADDRNOTAVAIL: return 99;
    case WSAENETDOWN: return 100;
    case WSAENETUNREACH: return 101;
    case WSAECONNABORTED: return 103;
    case WSAECONNRESET: return 104;
    case WSAENOBUFS: return 105;
    case WSAEISCONN: return 106;
    case WSAENOTCONN: return 107;
    case WSAESHUTDOWN: return 32;
    case WSAETIMEDOUT: return 110;
    case WSAECONNREFUSED: return 111;
    case WSAEHOSTUNREACH: return 113;
    case WSAEALREADY: return 114;
    case WSAEINPROGRESS: return 115;
    default: return 5;
    }
}
static int wsa_result(int rc) {
    return rc == SOCKET_ERROR ? fail(linux_error(WSAGetLastError())) : rc;
}

/* One identity function per pointer kind: Grail gives one C symbol one prototype. */
__declspec(dllexport) uintptr_t borg_client_addr(const void *p) { return (uintptr_t)p; }
__declspec(dllexport) uintptr_t borg_client_addr_mut(void *p) { return (uintptr_t)p; }
__declspec(dllexport) uintptr_t borg_client_addr_str(const char *p) { return (uintptr_t)p; }
__declspec(dllexport) uintptr_t borg_client_addr_slot(const void **p) { return (uintptr_t)p; }
POSIX(memcpy);
__declspec(dllexport) void *borg_memcpy(void *dst, const void *src, size_t n) { return memcpy(dst, src, n); }
POSIX(memmove);
__declspec(dllexport) void *borg_memmove(void *dst, const void *src, size_t n) { return memmove(dst, src, n); }
POSIX(strlen);
__declspec(dllexport) size_t borg_strlen(const char *s) { return strlen(s); }

static INIT_ONCE startup = INIT_ONCE_STATIC_INIT;
static BOOL CALLBACK start_wsa(PINIT_ONCE once, PVOID arg, PVOID *ctx) {
    (void)once; (void)arg; (void)ctx;
    WSADATA data;
    return WSAStartup(MAKEWORD(2, 2), &data) == 0;
}
static BOOL sockets_ready(void) {
    return InitOnceExecuteOnce(&startup, start_wsa, NULL, NULL);
}

POSIX(gethostname);
__declspec(dllexport) int borg_gethostname(char *out, size_t size) {
    if (!sockets_ready()) return fail(5);
    return wsa_result(gethostname(out, size > INT_MAX ? INT_MAX : (int)size));
}

/* Linux has ai_addr before ai_canonname and AF_INET6=10, not 23. */
struct grail_ai {
    int flags, family, type, protocol;
    uint32_t length;
    struct sockaddr *addr;
    char *canon;
    struct grail_ai *next;
};
_Static_assert(sizeof(struct grail_ai) == 48 && offsetof(struct grail_ai, addr) == 24,
               "Grail net_tunnel addrinfo layout");
static int win_family(int af) { return af == 10 ? AF_INET6 : af; }
static int posix_family(int af) { return af == AF_INET6 ? 10 : af; }

POSIX(freeaddrinfo);
__declspec(dllexport) void borg_freeaddrinfo(struct grail_ai *ai) {
    while (ai) {
        struct grail_ai *next = ai->next;
        free(ai);
        ai = next;
    }
}

POSIX(getaddrinfo);
__declspec(dllexport) int borg_getaddrinfo(const char *host, const char *service, const struct grail_ai *h,
                     struct grail_ai **out) {
    ADDRINFOA hints = {0}, *result;
    *out = NULL;
    if (!sockets_ready()) return -4;
    if (h) {
        hints.ai_family = win_family(h->family);
        hints.ai_socktype = h->type;
        hints.ai_protocol = h->protocol;
        hints.ai_flags = h->flags & (AI_PASSIVE | AI_NUMERICHOST);
    }
    int rc = getaddrinfo(host, service, &hints, &result);
    if (rc) return rc == WSATRY_AGAIN ? -3 : -2;
    struct grail_ai **tail = out;
    for (ADDRINFOA *a = result; a; a = a->ai_next) {
        if (a->ai_family != AF_INET && a->ai_family != AF_INET6) continue;
        struct grail_ai *p = calloc(1, sizeof(*p) + a->ai_addrlen);
        if (!p) {
            borg_freeaddrinfo(*out);
            *out = NULL;
            freeaddrinfo(result);
            return -10;
        }
        p->family = posix_family(a->ai_family);
        p->type = a->ai_socktype;
        p->protocol = a->ai_protocol;
        p->length = (uint32_t)a->ai_addrlen;
        p->addr = memcpy(p + 1, a->ai_addr, p->length);
        p->addr->sa_family = (ADDRESS_FAMILY)p->family;
        *tail = p;
        tail = &p->next;
    }
    freeaddrinfo(result);
    return *out ? 0 : -2;
}

/* Sockets must also work with Grail's own Winsock calls. Windows kernel
 * handles are interoperable through their low 32 bits, as are borg_sys
 * process/IPC handles. Don't substitute CRT fds or an index table. */
#define SOCK(fd) ((SOCKET)(uint32_t)(fd))
enum { NONBLOCK = 2048, CLOEXEC = 524288 };

static int take_socket(SOCKET s, int flags) {
    if (s == INVALID_SOCKET) return wsa_result(-1);
    u_long nonblock = !!(flags & NONBLOCK);
    if (s > INT_MAX || ioctlsocket(s, FIONBIO, &nonblock) != 0 ||
        !SetHandleInformation((HANDLE)s, HANDLE_FLAG_INHERIT, 0)) {
        int e = s > INT_MAX ? 24 : linux_error(GetLastError());
        closesocket(s);
        return fail(e);
    }
    return (int)s;
}

POSIX(socket);
__declspec(dllexport) int borg_socket(int af, int type, int protocol) {
    if (!sockets_ready()) return fail(5);
    return take_socket(socket(win_family(af), type & ~(NONBLOCK | CLOEXEC), protocol), type);
}

__declspec(dllexport) int fcntl(int fd, int cmd, int64_t arg) {
    /* net_tunnel uses F_GETFL on a fresh socket then F_SETFL to enable
     * nonblocking mode. Winsock has no FIONBIO getter. */
    if (cmd == 3) return 2; /* O_RDWR */
    if (cmd != 4) return fail(22);
    u_long mode = !!(arg & NONBLOCK);
    return wsa_result(ioctlsocket(SOCK(fd), FIONBIO, &mode));
}

static int win_addr(SOCKADDR_STORAGE *dst, const struct sockaddr *a, int len) {
    if (!a || len < 2 || (size_t)len > sizeof(*dst)) return fail(22);
    memcpy(dst, a, len);
    dst->ss_family = (ADDRESS_FAMILY)win_family(dst->ss_family);
    return 0;
}
static void posix_addr(struct sockaddr *a, const int *len) {
    if (a && len && *len >= 2) a->sa_family = (ADDRESS_FAMILY)posix_family(a->sa_family);
}

POSIX(bind);
__declspec(dllexport) int borg_bind(int fd, const struct sockaddr *a, int len) {
    SOCKADDR_STORAGE addr;
    if (win_addr(&addr, a, len)) return -1;
    return wsa_result(bind(SOCK(fd), (struct sockaddr *)&addr, len));
}
POSIX(connect);
__declspec(dllexport) int borg_connect(int fd, const struct sockaddr *a, int len) {
    SOCKADDR_STORAGE addr;
    if (win_addr(&addr, a, len)) return -1;
    if (!connect(SOCK(fd), (struct sockaddr *)&addr, len)) return 0;
    int e = WSAGetLastError();
    return fail(e == WSAEWOULDBLOCK ? 115 : linux_error(e));
}
POSIX(listen);
__declspec(dllexport) int borg_listen(int fd, int backlog) { return wsa_result(listen(SOCK(fd), backlog)); }
POSIX(shutdown);
__declspec(dllexport) int borg_shutdown(int fd, int how) {
    int sd = how == 0 ? SD_RECEIVE : how == 1 ? SD_SEND : SD_BOTH;
    return wsa_result(shutdown(SOCK(fd), sd));
}

__declspec(dllexport) int accept4(int fd, struct sockaddr *a, int *len, int flags) {
    int client = take_socket(accept(SOCK(fd), a, len), flags);
    if (client >= 0) posix_addr(a, len);
    return client;
}
POSIX(accept);
__declspec(dllexport) int borg_accept(int fd, struct sockaddr *a, int *len) { return accept4(fd, a, len, 0); }

POSIX(getsockname);
__declspec(dllexport) int borg_getsockname(int fd, struct sockaddr *a, int *len) {
    if (getsockname(SOCK(fd), a, len)) return wsa_result(-1);
    posix_addr(a, len);
    return 0;
}
POSIX(getpeername);
__declspec(dllexport) int borg_getpeername(int fd, struct sockaddr *a, int *len) {
    if (getpeername(SOCK(fd), a, len)) return wsa_result(-1);
    posix_addr(a, len);
    return 0;
}

POSIX(setsockopt);
__declspec(dllexport) int borg_setsockopt(int fd, int level, int opt, const char *value, int size) {
    if (level == 1 && opt == 2) {
        level = SOL_SOCKET;
        opt = SO_REUSEADDR;
    } else if (level == 1 && opt == 9) {
        level = SOL_SOCKET;
        opt = SO_KEEPALIVE;
    } else if (level == IPPROTO_IPV6 && opt == 26) {
        opt = IPV6_V6ONLY;
    } else if (level != IPPROTO_TCP || opt != TCP_NODELAY) return fail(92);
    return wsa_result(setsockopt(SOCK(fd), level, opt, value, size));
}
POSIX(getsockopt);
__declspec(dllexport) int borg_getsockopt(int fd, int level, int opt, void *value, int *size) {
    if (level != 1 || opt != 4) return fail(92);
    int e = 0, n = sizeof(e);
    if (!size || !value || *size < n) return fail(22);
    if (getsockopt(SOCK(fd), SOL_SOCKET, SO_ERROR, (char *)&e, &n)) return wsa_result(-1);
    e = linux_error(e);
    memcpy(value, &e, sizeof(e));
    *size = sizeof(e);
    return 0;
}

static int chunk(size_t size) { return size > INT_MAX ? INT_MAX : (int)size; }
POSIX(sendto);
__declspec(dllexport) int64_t borg_sendto(int fd, const char *buf, size_t size, int flags, const struct sockaddr *a, int len) {
    SOCKADDR_STORAGE addr;
    if (a && win_addr(&addr, a, len)) return -1;
    flags &= ~0x4000; /* MSG_NOSIGNAL */
    return wsa_result(a ? sendto(SOCK(fd), buf, chunk(size), flags, (struct sockaddr *)&addr, len)
                        : send(SOCK(fd), buf, chunk(size), flags));
}
POSIX(recvfrom);
__declspec(dllexport) int64_t borg_recvfrom(int fd, char *buf, size_t size, int flags, struct sockaddr *a, int *len) {
    int rc = recvfrom(SOCK(fd), buf, chunk(size), flags, a, len);
    if (rc >= 0) posix_addr(a, len);
    return wsa_result(rc);
}

static HANDLE handle(int fd) {
    if ((unsigned)fd < 3) return GetStdHandle(STD_INPUT_HANDLE - (DWORD)fd);
    return (HANDLE)(intptr_t)fd;
}
/* Winsock can still answer for a socket whose handle was closed and given to a
 * pipe. Ask the pipe itself before treating it as a socket. */
static int is_socket(int fd) {
    int type, len = sizeof(type);
    return fd > 2 && !getsockopt(SOCK(fd), SOL_SOCKET, SO_TYPE, (char *)&type, &len) &&
           !GetNamedPipeInfo((HANDLE)(intptr_t)fd, NULL, NULL, NULL, NULL);
}

POSIX(close);
__declspec(dllexport) int borg_close(int fd) {
    if (fd < 0) return fail(9);
    if (is_socket(fd)) return wsa_result(closesocket(SOCK(fd)));
    return CloseHandle(handle(fd)) ? 0 : fail(9);
}

/* borg_sys gives Grail byte pipes with FILE_FLAG_OVERLAPPED and PIPE_WAIT.
 * Only submit a transfer that can complete now. In particular never abandon
 * a pending operation referencing a Grail buffer or a stack OVERLAPPED. */
static int pipe_space(HANDLE h) {
    IO_STATUS_BLOCK io;
    FILE_PIPE_LOCAL_INFORMATION info;
    if (NtQueryInformationFile(h, &io, &info, sizeof(info), FilePipeLocalInformation) < 0)
        return -1;
    if (info.NamedPipeState != 3) return -1; /* FILE_PIPE_CONNECTED_STATE */
    return chunk(info.WriteQuotaAvailable);
}
static int pipe_end(DWORD error) {
    return error == ERROR_BROKEN_PIPE || error == ERROR_PIPE_NOT_CONNECTED || error == ERROR_NO_DATA;
}
static int handle_io(int fd, void *buf, size_t size, int writing) {
    if (fd < 0) return fail(9);
    if (size == 0) return 0;
    HANDLE h = handle(fd);
    DWORD n = 0, count = chunk(size);
    OVERLAPPED ov = {0};
    if (fd > 2 && GetFileType(h) == FILE_TYPE_PIPE) {
        DWORD usable;
        if (writing) {
            int space = pipe_space(h);
            if (space < 0) return fail(32);
            usable = (DWORD)space;
        } else if (!PeekNamedPipe(h, NULL, 0, NULL, &usable, NULL)) {
            DWORD error = GetLastError();
            return pipe_end(error) ? 0 : fail(linux_error(error));
        }
        if (!usable) return fail(11);
        if (count > usable) count = usable;
        if (count > 65536u) count = 65536u;
        ov.hEvent = CreateEventW(NULL, TRUE, FALSE, NULL);
        if (!ov.hEvent) return fail(12);
    }
    OVERLAPPED *op = ov.hEvent ? &ov : NULL;
    BOOL ok = writing ? WriteFile(h, buf, count, &n, op) : ReadFile(h, buf, count, &n, op);
    if (!ok && op && GetLastError() == ERROR_IO_PENDING) {
        /* Windows NPFS completes transfers >4 KB asynchronously via ERROR_IO_PENDING even when
         * PeekNamedPipe / WriteQuotaAvailable confirmed the bytes/space are ready. Wait briefly
         * for the kernel copy instead of cancelling immediately at 0 ms (which livelocks >4 KB I/O). */
        if (WaitForSingleObject(ov.hEvent, 250) != WAIT_OBJECT_0) CancelIoEx(h, op);
        ok = GetOverlappedResult(h, op, &n, TRUE);
    }
    DWORD error = GetLastError();
    if (ov.hEvent) CloseHandle(ov.hEvent);
    if (ok) return writing && !n ? fail(11) : (int)n;
    if (pipe_end(error)) return writing ? fail(32) : 0;
    if (error == ERROR_OPERATION_ABORTED) return fail(11);
    return fail(linux_error(error));
}

POSIX(read);
__declspec(dllexport) int64_t borg_read(int fd, char *buf, size_t size) {
    if (is_socket(fd)) return wsa_result(recv(SOCK(fd), buf, chunk(size), 0));
    return handle_io(fd, buf, size, 0);
}
POSIX(write);
__declspec(dllexport) int64_t borg_write(int fd, const char *buf, size_t size) {
    if (is_socket(fd)) return wsa_result(send(SOCK(fd), buf, chunk(size), 0));
    return handle_io(fd, (void *)buf, size, 1);
}
/* The local CUA transport also calls send/recv on IPC endpoints. */
POSIX(send);
__declspec(dllexport) int64_t borg_send(int fd, const char *buf, size_t size, int flags) {
    if (!is_socket(fd)) return handle_io(fd, (void *)buf, size, 1);
    return borg_sendto(fd, buf, size, flags, NULL, 0);
}
POSIX(recv);
__declspec(dllexport) int64_t borg_recv(int fd, char *buf, size_t size, int flags) {
    if (!is_socket(fd)) return handle_io(fd, buf, size, 0);
    return wsa_result(recv(SOCK(fd), buf, chunk(size), flags));
}

/* The Linux pollfd layout differs from WSAPOLLFD in both size and masks. */
struct grail_pollfd { int fd; short events, revents; };
enum { IN_READY = 1, OUT_READY = 4, IO_ERROR = 8, HANGUP = 16, INVALID = 32 };

static short handle_events(int fd, short events) {
    HANDLE h = handle(fd);
    DWORD type = GetFileType(h), mode;
    short ready = 0;
    if (type == FILE_TYPE_PIPE) {
        if (events & IN_READY) {
            DWORD available;
            if (!PeekNamedPipe(h, NULL, 0, NULL, &available, NULL))
                return pipe_end(GetLastError()) ? HANGUP : IO_ERROR;
            if (available) ready |= IN_READY;
        }
        if (events & OUT_READY) {
            int space = fd > 2 ? pipe_space(h) : 1;
            if (space < 0) return IO_ERROR;
            if (space) ready |= OUT_READY;
        }
        return ready;
    }
    if (type == FILE_TYPE_DISK) return events & (IN_READY | OUT_READY);
    if (type == FILE_TYPE_CHAR && GetConsoleMode(h, &mode)) {
        if (events & OUT_READY) ready |= OUT_READY;
        /* Mouse/focus/window events can wake the console while ReadFile
         * would still block. Window resizing has its own borg_sys event. */
        INPUT_RECORD record;
        DWORD n;
        while ((events & IN_READY) && PeekConsoleInputW(h, &record, 1, &n) && n) {
            if (record.EventType == KEY_EVENT && record.Event.KeyEvent.bKeyDown) return ready | IN_READY;
            if (!ReadConsoleInputW(h, &record, 1, &n)) break;
        }
        return ready;
    }
    /* Listener and winch descriptors are native waitable events. */
    DWORD state = WaitForSingleObject(h, 0);
    if (state == WAIT_FAILED) return INVALID;
    return state == WAIT_OBJECT_0 ? (events & IN_READY) : 0;
}

__declspec(dllexport) int poll(struct grail_pollfd *fds, size_t count, int timeout) {
    if (count > INT_MAX || (count && !fds)) return fail(22);
    ULONGLONG start = GetTickCount64();
    WSAPOLLFD local[32], *ws = count <= 32 ? local : calloc(count, sizeof(*ws));
    if (!ws) return fail(12);
    ULONG sockets = 0;
    int handles = 0, ready = 0;
    for (size_t i = 0; i < count; ++i) {
        struct grail_pollfd *p = &fds[i];
        p->revents = 0;
        if (p->fd < 0) continue;
        if (is_socket(p->fd)) {
            short events = 0;
            if (p->events & IN_READY) events |= POLLRDNORM;
            if (p->events & OUT_READY) events |= POLLWRNORM;
            ws[sockets++] = (WSAPOLLFD){SOCK(p->fd), events, 0};
        } else ++handles;
    }
    for (;;) {
        ULONG j = 0;
        for (size_t i = 0; handles && i < count; ++i) {
            if (fds[i].fd < 0) continue;
            if (j < sockets && ws[j].fd == SOCK(fds[i].fd)) { ++j; continue; }
            fds[i].revents = handle_events(fds[i].fd, fds[i].events);
            if (fds[i].revents) ++ready;
        }
        ULONGLONG elapsed = GetTickCount64() - start;
        int wait = timeout < 0 ? -1 : elapsed >= (DWORD)timeout ? 0 : timeout - (int)elapsed;
        /* WSAPoll cannot wait on pipes/events. Bound the mixed wait while
         * keeping the socket-only and timer-only paths single waits. */
        if (handles && (wait < 0 || wait > 5)) wait = 5;
        if (ready) wait = 0;
        if (sockets) {
            if (WSAPoll(ws, sockets, wait) == SOCKET_ERROR) { ready = wsa_result(-1); break; }
            j = 0;
            for (size_t i = 0; j < sockets; ++i) {
                if (ws[j].fd != SOCK(fds[i].fd)) continue;
                short bits = ws[j++].revents;
                if (bits & POLLRDNORM) fds[i].revents |= IN_READY;
                if (bits & POLLWRNORM) fds[i].revents |= OUT_READY;
                if (bits & POLLERR) fds[i].revents |= IO_ERROR;
                if (bits & POLLHUP) fds[i].revents |= HANGUP;
                if (bits & POLLNVAL) fds[i].revents |= INVALID;
                if (fds[i].revents) ++ready;
            }
        } else if (wait) Sleep((DWORD)wait);
        if (ready || !wait || !handles) break;
    }
    if (ws != local) free(ws);
    return ready;
}

/* borgd masks INT/TERM before creating its one signalfd. A real pipe makes
 * the 128-byte records readable through poll/read and lets borg_fd_close
 * close the read end. Win32 delivers console events on a separate thread. */
static HANDLE signal_writer;
static volatile LONG signal_mask;
static _Thread_local uint64_t blocked;
static uintptr_t pipe_disposition;

POSIX(signal);
__declspec(dllexport) uintptr_t borg_signal(int sig, uintptr_t action) {
    /* Windows reports broken pipes as IO errors and never raises SIGPIPE. */
    if (sig != 13 || action > 1) { fail(22); return UINTPTR_MAX; }
    return (uintptr_t)InterlockedExchangePointer((PVOID volatile *)&pipe_disposition, (PVOID)action);
}
__declspec(dllexport) int sigemptyset(void *set) { memset(set, 0, 128); return 0; }
__declspec(dllexport) int sigaddset(void *set, int sig) {
    if (sig < 1 || sig > 64) return fail(22);
    ((unsigned char *)set)[(sig - 1) / 8] |= 1u << ((sig - 1) % 8);
    return 0;
}
__declspec(dllexport) int pthread_sigmask(int how, const void *set, void *old) {
    uint64_t bits = 0;
    if (set) memcpy(&bits, set, sizeof(bits));
    if (old) {
        sigemptyset(old);
        memcpy(old, &blocked, sizeof(blocked));
    }
    if (set) {
        if (how == 0) blocked |= bits;
        else if (how == 1) blocked &= ~bits;
        else if (how == 2) blocked = bits;
        else return 22;
    }
    return 0;
}
static BOOL publish_signal(int sig) {
    LONG bit = 1L << (sig - 1);
    /* Coalesce repeated shutdown events; never block the handler on a full pipe. */
    if (!(InterlockedAnd(&signal_mask, ~bit) & bit)) return FALSE;
    DWORD record[32] = {(DWORD)sig}, n;
    return WriteFile(signal_writer, record, sizeof(record), &n, NULL) && n == sizeof(record);
}
static BOOL WINAPI console_signal(DWORD event) {
    if (event == CTRL_C_EVENT) return publish_signal(2);
    if (event == CTRL_BREAK_EVENT || event == CTRL_CLOSE_EVENT ||
        event == CTRL_LOGOFF_EVENT || event == CTRL_SHUTDOWN_EVENT) return publish_signal(15);
    return FALSE;
}
__declspec(dllexport) int signalfd(int fd, const void *set, int flags) {
    if (fd != -1 || (flags & ~(NONBLOCK | CLOEXEC))) return fail(22);
    uint64_t mask;
    memcpy(&mask, set, sizeof(mask));
    HANDLE reader, writer;
    if (!CreatePipe(&reader, &writer, NULL, 4096)) return fail(linux_error(GetLastError()));
    if (!signal_writer && !SetConsoleCtrlHandler(console_signal, TRUE)) {
        CloseHandle(reader);
        CloseHandle(writer);
        return fail(5);
    }
    HANDLE old = InterlockedExchangePointer(&signal_writer, writer);
    if (old) CloseHandle(old);
    InterlockedExchange(&signal_mask, (LONG)(mask & blocked));
    return (int)(intptr_t)reader;
}

POSIX(getpid);
__declspec(dllexport) int borg_getpid(void) { return (int)GetCurrentProcessId(); }
__declspec(dllexport) unsigned getuid(void) {
    /* Same RID returned after full SID comparison by borg_sys IPC. */
    HANDLE token;
    if (!OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &token)) return UINT_MAX;
    union { TOKEN_USER user; BYTE bytes[sizeof(TOKEN_USER) + SECURITY_MAX_SID_SIZE]; } info;
    DWORD n;
    BOOL ok = GetTokenInformation(token, TokenUser, &info, sizeof(info), &n);
    CloseHandle(token);
    if (!ok) return UINT_MAX;
    PSID sid = info.user.User.Sid;
    BYTE count = *GetSidSubAuthorityCount(sid);
    return count ? *GetSidSubAuthority(sid, count - 1) : 0;
}

__declspec(dllexport) int kill(int pid, int sig) {
    if (!pid || pid == INT_MIN || pid == -1 || (sig && sig != 2 && sig != 9 && sig != 15))
        return fail(22);
    if (pid == borg_getpid() && (sig == 2 || sig == 15) && publish_signal(sig)) return 0;
    DWORD id = pid < 0 ? (DWORD)-pid : (DWORD)pid;
    HANDLE proc = OpenProcess(SYNCHRONIZE | (sig == 9 ? PROCESS_TERMINATE : 0), FALSE, id);
    if (!proc) return fail(GetLastError() == ERROR_ACCESS_DENIED ? 1 : 3);
    int result = 0;
    if (WaitForSingleObject(proc, 0) != WAIT_TIMEOUT) result = fail(3);
    else if (sig == 9) {
        if (!TerminateProcess(proc, 128 + sig)) result = fail(1);
    } else if (sig && !GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, id)) result = fail(1);
    CloseHandle(proc);
    return result;
}

static wchar_t *wide(const char *utf8) {
    int n = MultiByteToWideChar(CP_UTF8, MB_ERR_INVALID_CHARS, utf8, -1, NULL, 0);
    if (!n) return NULL;
    wchar_t *out = malloc(n * sizeof(*out));
    if (out) MultiByteToWideChar(CP_UTF8, MB_ERR_INVALID_CHARS, utf8, -1, out, n);
    return out;
}

/* Resolve existing files and directories through junctions and symlinks. */
__declspec(dllexport) char *realpath(const char *path, char *out) {
    wchar_t *name = wide(path);
    if (!name) { fail(22); return NULL; }
    HANDLE h = CreateFileW(name, 0, FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                           NULL, OPEN_EXISTING, FILE_FLAG_BACKUP_SEMANTICS, NULL);
    free(name);
    if (h == INVALID_HANDLE_VALUE) { fail(linux_error(GetLastError())); return NULL; }
    wchar_t full[4104];
    DWORD n = GetFinalPathNameByHandleW(h, full, 4104, FILE_NAME_NORMALIZED);
    DWORD err = GetLastError();
    CloseHandle(h);
    if (!n || n >= 4104) { fail(n ? 36 : linux_error(err)); return NULL; }
    name = full;
    if (!wcsncmp(name, L"\\\\?\\UNC\\", 8)) {
        name += 6;
        name[0] = L'\\';
    } else if (!wcsncmp(name, L"\\\\?\\", 4)) name += 4;
    for (wchar_t *p = name; *p; ++p) if (*p == L'\\') *p = L'/';
    if (!out || !WideCharToMultiByte(CP_UTF8, WC_ERR_INVALID_CHARS, name, -1, out, 4096, NULL, NULL)) {
        fail(36);
        return NULL;
    }
    return out;
}

/* Quote according to the Windows CRT argv rules (including empty arguments,
 * backslashes before a quote, and trailing backslashes). */
static int command_line(wchar_t *line, const char *const *argv) {
    size_t used = 0;
    for (size_t i = 0; argv[i]; ++i) {
        wchar_t *arg = wide(argv[i]);
        if (!arg) return fail(22);
        if (used + 2 * wcslen(arg) + 4 > 32767) { free(arg); return fail(7); }
        if (i) line[used++] = L' ';
        line[used++] = L'"';
        size_t slashes = 0;
        for (wchar_t *p = arg;; ++p) {
            if (*p == L'\\') { ++slashes; continue; }
            if (!*p || *p == L'"') slashes = 2 * slashes + (*p == L'"');
            while (slashes) { line[used++] = L'\\'; --slashes; }
            if (!*p) break;
            line[used++] = *p;
        }
        line[used++] = L'"';
        free(arg);
    }
    line[used] = 0;
    return 0;
}
POSIX(execv);
__declspec(dllexport) int borg_execv(const char *path, const char *const *argv) {
    wchar_t *exe = wide(path), *line = malloc(32767 * sizeof(*line));
    int rc = 0;
    if (!exe || !line) rc = fail(12);
    else if (command_line(line, argv)) rc = -1;
    else {
        STARTUPINFOW si = {0};
        PROCESS_INFORMATION pi;
        si.cb = sizeof(si);
        if (CreateProcessW(exe, line, NULL, NULL, FALSE, 0, NULL, NULL, &si, &pi)) {
            CloseHandle(pi.hThread);
            CloseHandle(pi.hProcess);
            ExitProcess(0);
        }
        rc = fail(linux_error(GetLastError()));
    }
    free(line);
    free(exe);
    return rc;
}
