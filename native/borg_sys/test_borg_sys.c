/* borg_sys verification suite. Exit 0 only when every check passes. */
#if defined(_WIN32)
/* Windows section: run natively or under Wine (build.sh win32-test). */
#include "borg_sys.h"
#include <winsock2.h>
#include <windows.h>
#include <errno.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static int g_failures, g_checks;
#define CHECK(cond) do { g_checks++; if (!(cond)) { g_failures++; fprintf(stderr, "FAIL %s:%d: %s\n", __FILE__, __LINE__, #cond); } } while (0)
#define CHECK_RC(expr, want) do { long long rc_ = (long long)(expr); g_checks++; if (rc_ != (long long)(want)) { g_failures++; fprintf(stderr, "FAIL %s:%d: %s = %lld, want %lld\n", __FILE__, __LINE__, #expr, rc_, (long long)(want)); } } while (0)

static BorgExitStatus wait_exit(const BorgProcId *id, int ms) {
    BorgExitStatus st = {BORG_PROC_RUNNING, 0};
    uint64_t end = borg_mono_ms() + (uint64_t)ms;
    while (borg_mono_ms() < end) {
        if (borg_proc_try_wait(id, &st) || st.state != BORG_PROC_RUNNING) break;
        Sleep(10);
    }
    return st;
}

static size_t read_overlapped(BorgFd fd, char *buf, size_t cap, const char *needle) {
    size_t n = 0;
    HANDLE ev = CreateEventW(NULL, TRUE, FALSE, NULL);
    buf[0] = 0;
    while (n + 1 < cap && !strstr(buf, needle)) {
        OVERLAPPED ov;
        memset(&ov, 0, sizeof ov);
        ov.hEvent = ev;
        DWORD got = 0;
        if (!ReadFile((HANDLE)(intptr_t)fd, buf + n, (DWORD)(cap - 1 - n), NULL, &ov) &&
            GetLastError() != ERROR_IO_PENDING) break;
        if (WaitForSingleObject(ev, 5000) != WAIT_OBJECT_0) { CancelIoEx((HANDLE)(intptr_t)fd, &ov); break; }
        if (!GetOverlappedResult((HANDLE)(intptr_t)fd, &ov, &got, FALSE) || !got) break;
        n += got;
        buf[n] = 0;
    }
    CloseHandle(ev);
    return n;
}

int main(void) {
    char tmp[MAX_PATH], dir[MAX_PATH + 64], file[MAX_PATH + 96];
    GetTempPathA(sizeof tmp, tmp);
    snprintf(dir, sizeof dir, "%sborg_sys_test_%lu\\a\\b", tmp, GetCurrentProcessId());

    printf("== clocks + csprng\n");
    uint64_t a = borg_mono_ns();
    Sleep(2);
    CHECK(borg_mono_ns() > a);
    CHECK(borg_wall_ms() > 1700000000000LL);
    unsigned char r1[32], r2[32];
    CHECK_RC(borg_csprng(r1, sizeof r1), 0);
    CHECK_RC(borg_csprng(r2, sizeof r2), 0);
    CHECK(memcmp(r1, r2, sizeof r1) != 0);

    printf("== process identity + supervision\n");
    BorgProcId self;
    CHECK_RC(borg_proc_self_id(&self), 0);
    CHECK(self.pid == GetCurrentProcessId() && self.start_ticks != 0);
    CHECK_RC(borg_proc_verify_alive(&self), 1);
    CHECK(borg_proc_rss_bytes(&self) > 0);

    const char *argv1[] = {"cmd.exe", "/c", "echo out-line& exit 7", NULL};
    BorgSpawnOpts o;
    memset(&o, 0, sizeof o);
    o.path = "cmd.exe";
    o.argv = argv1;
    o.stdout_mode = BORG_STDIO_PIPE;
    o.stdin_mode = BORG_STDIO_NULL;
    o.stderr_mode = BORG_STDIO_NULL;
    o.flags = BORG_SPAWN_PDEATHSIG;
    o.rlimit_as_bytes = 1ull << 30;
    BorgProc p;
    CHECK_RC(borg_proc_spawn(&o, &p), 0);
    char out[256];
    read_overlapped(p.stdout_fd, out, sizeof out, "out-line");
    CHECK(strstr(out, "out-line") != NULL);
    BorgExitStatus st = wait_exit(&p.id, 10000);
    CHECK(st.state == BORG_PROC_EXITED && st.code == 7);
    CHECK_RC(borg_proc_try_wait(&p.id, &st), -ESRCH);
    borg_fd_close(p.stdout_fd);

    const char *argv2[] = {"cmd.exe", "/c", "ping -n 30 127.0.0.1 >NUL", NULL};
    o.argv = argv2;
    o.stdout_mode = BORG_STDIO_NULL;
    CHECK_RC(borg_proc_spawn(&o, &p), 0);
    CHECK(p.pgid == (int64_t)p.id.pid);
    CHECK_RC(borg_proc_verify_alive(&p.id), 1);
    CHECK(borg_proc_rss_bytes(&p.id) > 0);
    BorgProcId forged = p.id;
    forged.start_ticks += 1;
    CHECK_RC(borg_proc_verify_alive(&forged), 0);
    CHECK_RC(borg_proc_signal_group(&forged, p.pgid, SIGKILL), -ESRCH);
    CHECK_RC(borg_proc_signal_group(&p.id, p.pgid + 1, SIGKILL), -EPERM);
    CHECK_RC(borg_proc_signal_group(&self, self.pid, SIGKILL), -EPERM); /* not our child */
    CHECK_RC(borg_proc_signal_group(&p.id, p.pgid, SIGTERM), 0);
    st = wait_exit(&p.id, 10000);
    CHECK(st.state == BORG_PROC_SIGNALED && st.code == SIGTERM);
    CHECK_RC(borg_proc_verify_alive(&p.id), 0);
    o.path = "C:\\nonexistent\\nope.exe";
    CHECK_RC(borg_proc_spawn(&o, &p), -ENOENT);
    o.path = "cmd.exe";
    o.rlimit_nofile = 64;
    CHECK_RC(borg_proc_spawn(&o, &p), -ENOTSUP);

    printf("== ipc: named pipe\n");
    char name[64];
    snprintf(name, sizeof name, "borg-sys-test-%lu", GetCurrentProcessId());
    BorgFd l, l2, c, s, wh;
    CHECK_RC(borg_ipc_listen(name, &l), 0);
    CHECK_RC(borg_ipc_listen(name, &l2), -EADDRINUSE);
    uint32_t uid = 0, pid = 0;
    CHECK_RC(borg_ipc_accept(l, &s, &uid, &pid), -EAGAIN);
    CHECK_RC(borg_ipc_accept_wait_handle(l, &wh), 0);
    CHECK_RC(borg_ipc_connect(name, &c), 0);
    CHECK(WaitForSingleObject((HANDLE)(intptr_t)wh, 2000) == WAIT_OBJECT_0);
    CHECK_RC(borg_ipc_accept(l, &s, &uid, &pid), 0);
    CHECK(pid == GetCurrentProcessId());
    CHECK_RC(borg_tty_write_all(c, "ping", 4), 0);
    char buf[16];
    CHECK(read_overlapped(s, buf, sizeof buf, "ping") == 4);
    CHECK_RC(borg_tty_write_all(s, "pong", 4), 0);
    CHECK(read_overlapped(c, buf, sizeof buf, "pong") == 4);
    borg_fd_close(c);
    borg_fd_close(s);
    CHECK_RC(borg_ipc_close_listener(l), 0);

    printf("== ipc: winsock nonblocking\n");
    WSADATA wsa;
    CHECK(WSAStartup(MAKEWORD(2, 2), &wsa) == 0);
    SOCKET ls = socket(AF_INET, SOCK_STREAM, IPPROTO_TCP);
    CHECK(ls != INVALID_SOCKET);
    struct sockaddr_in sa;
    memset(&sa, 0, sizeof sa);
    sa.sin_family = AF_INET;
    sa.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    CHECK(bind(ls, (struct sockaddr *)&sa, sizeof sa) == 0);
    int slen = sizeof sa;
    CHECK(getsockname(ls, (struct sockaddr *)&sa, &slen) == 0);
    CHECK(listen(ls, 4) == 0);
    CHECK_RC(borg_ipc_set_nonblocking((BorgFd)(uintptr_t)ls, 1), 0);
    CHECK(accept(ls, NULL, NULL) == INVALID_SOCKET && WSAGetLastError() == WSAEWOULDBLOCK);
    SOCKET cs = socket(AF_INET, SOCK_STREAM, IPPROTO_TCP);
    CHECK(cs != INVALID_SOCKET);
    CHECK(connect(cs, (struct sockaddr *)&sa, sizeof sa) == 0);
    SOCKET as = accept(ls, NULL, NULL);
    CHECK(as != INVALID_SOCKET);
    CHECK_RC(borg_ipc_set_nonblocking((BorgFd)(uintptr_t)cs, 1), 0);
    CHECK(recv(cs, buf, sizeof buf, 0) == SOCKET_ERROR && WSAGetLastError() == WSAEWOULDBLOCK);
    CHECK_RC(borg_ipc_set_nonblocking((BorgFd)(uintptr_t)cs, 0), 0);
    CHECK_RC(borg_fd_close((BorgFd)(uintptr_t)as), 0);
    CHECK_RC(borg_fd_close((BorgFd)(uintptr_t)cs), 0);
    CHECK_RC(borg_fd_close((BorgFd)(uintptr_t)ls), 0);
    WSACleanup();

    printf("== fs: mkdir_p + write_atomic + flock\n");
    CHECK_RC(borg_fs_mkdir_p(dir, 0700), 0);
    CHECK_RC(borg_fs_mkdir_p(dir, 0700), 0);
    snprintf(file, sizeof file, "%s\\data.bin", dir);
    CHECK_RC(borg_fs_write_atomic(file, "first", 5, 0600), 0);
    CHECK_RC(borg_fs_write_atomic(file, "second!", 7, 0600), 0);
    FILE *f = fopen(file, "rb");
    CHECK(f && fread(buf, 1, sizeof buf, f) == 7 && !memcmp(buf, "second!", 7));
    if (f) fclose(f);
    snprintf(file, sizeof file, "%s\\lease.lock", dir);
    BorgFd la, lb;
    CHECK_RC(borg_fs_flock_open(file, &la), 0);
    CHECK_RC(borg_fs_flock_open(file, &lb), 0);
    CHECK_RC(borg_fs_flock_try(la), 0);
    CHECK_RC(borg_fs_flock_try(lb), -EWOULDBLOCK);
    CHECK_RC(borg_fs_flock_unlock(la), 0);
    CHECK_RC(borg_fs_flock_try(lb), 0);
    borg_fd_close(la);
    borg_fd_close(lb);

    printf("== sleep_inhibit\n");
    uint64_t sh = 0;
    CHECK_RC(borg_sleep_inhibit_begin(0, "bad", &sh), -EINVAL);
    CHECK_RC(borg_sleep_inhibit_begin(BORG_SLEEP_INHIBIT_SYSTEM, "test active", &sh), 0);
    CHECK(sh != 0);
    CHECK_RC(borg_sleep_inhibit_end(sh), 0);
    sh = 0;
    CHECK_RC(borg_sleep_inhibit_begin(BORG_SLEEP_INHIBIT_SYSTEM | BORG_SLEEP_INHIBIT_LID, "test lid", &sh), 0);
    CHECK(sh != 0);
    CHECK_RC(borg_sleep_inhibit_end(sh), 0);
    CHECK_RC(borg_sleep_inhibit_end(0), 0);

    printf("== keychain: DPAPI store\n");
    char appdata[MAX_PATH + 32];
    snprintf(appdata, sizeof appdata, "%sborg_sys_test_%lu", tmp, GetCurrentProcessId());
    SetEnvironmentVariableA("LOCALAPPDATA", appdata);
    const char *secret = "sk-SUPER-SECRET-TOKEN-0123456789";
    size_t n = 0;
    CHECK_RC(borg_keychain_get("borg", "claude", buf, sizeof buf, &n), -ENOENT);
    CHECK_RC(borg_keychain_set("borg", "claude", secret, strlen(secret)), 0);
    CHECK_RC(borg_keychain_set("borg", "codex", "other", 5), 0);
    char big[64];
    CHECK_RC(borg_keychain_get("borg", "claude", big, sizeof big, &n), 0);
    CHECK(n == strlen(secret) && !memcmp(big, secret, n));
    CHECK_RC(borg_keychain_set("borg", "claude", "rotated", 7), 0);
    CHECK_RC(borg_keychain_get("borg", "claude", big, sizeof big, &n), 0);
    CHECK(n == 7 && !memcmp(big, "rotated", 7));
    snprintf(file, sizeof file, "%s\\borg\\keychain.dpapi", appdata);
    f = fopen(file, "rb");
    static char data[1 << 16];
    size_t dl = f ? fread(data, 1, sizeof data, f) : 0;
    if (f) fclose(f);
    CHECK(dl > 8);
    int leaked = 0;
    for (size_t i = 0; i + 7 <= dl; i++) if (!memcmp(data + i, "rotated", 7) || !memcmp(data + i, "claude", 6)) leaked = 1;
    CHECK(!leaked);
    CHECK_RC(borg_keychain_delete("borg", "claude"), 0);
    CHECK_RC(borg_keychain_get("borg", "claude", big, sizeof big, &n), -ENOENT);
    CHECK_RC(borg_keychain_get("borg", "codex", big, sizeof big, &n), 0);

    printf("== tty\n");
    CHECK_RC(borg_tty_is_tty(BORG_FD_INVALID), 0);

    char cmd[MAX_PATH + 64];
    snprintf(cmd, sizeof cmd, "rmdir /s /q \"%sborg_sys_test_%lu\"", tmp, GetCurrentProcessId());
    system(cmd);
    printf("%s: %d checks, %d failures\n", g_failures ? "FAILED" : "PASSED", g_checks, g_failures);
    return g_failures ? 1 : 0;
}

#else /* POSIX */
#define _GNU_SOURCE
#include "borg_sys.h"

#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <pthread.h>
#include <pty.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <termios.h>
#include <unistd.h>

static int g_failures, g_checks;

#define CHECK(cond)                                                                        \
    do {                                                                                   \
        g_checks++;                                                                        \
        if (!(cond)) {                                                                     \
            g_failures++;                                                                  \
            fprintf(stderr, "FAIL %s:%d: %s\n", __FILE__, __LINE__, #cond);                \
        }                                                                                  \
    } while (0)
#define CHECK_RC(expr, want)                                                               \
    do {                                                                                   \
        long long rc_ = (long long)(expr);                                                 \
        g_checks++;                                                                        \
        if (rc_ != (long long)(want)) {                                                    \
            g_failures++;                                                                  \
            fprintf(stderr, "FAIL %s:%d: %s = %lld (%s), want %lld\n", __FILE__, __LINE__, \
                    #expr, rc_, rc_ < 0 ? strerror((int)-rc_) : "", (long long)(want));    \
        }                                                                                  \
    } while (0)

static char g_tmp[256];

static void section(const char *name) { printf("== %s\n", name); fflush(stdout); }

/* Reads from a non-blocking fd until `needle` is seen or timeout. */
static size_t drain_until(int fd, char *buf, size_t cap, const char *needle, int timeout_ms) {
    size_t n = 0;
    uint64_t deadline = borg_mono_ms() + (uint64_t)timeout_ms;
    buf[0] = 0;
    while (borg_mono_ms() < deadline && !strstr(buf, needle) && n + 1 < cap) {
        ssize_t r = read(fd, buf + n, cap - 1 - n);
        if (r > 0) { n += (size_t)r; buf[n] = 0; continue; }
        if (r == 0) break;
        if (errno != EAGAIN && errno != EINTR) break;
        struct pollfd pf = {fd, POLLIN, 0};
        poll(&pf, 1, 50);
    }
    return n;
}

static BorgExitStatus wait_exit(const BorgProcId *id, int timeout_ms) {
    BorgExitStatus st = {BORG_PROC_RUNNING, 0};
    uint64_t deadline = borg_mono_ms() + (uint64_t)timeout_ms;
    while (borg_mono_ms() < deadline) {
        if (borg_proc_try_wait(id, &st) || st.state != BORG_PROC_RUNNING) break;
        usleep(5000);
    }
    return st;
}

static void test_clocks(void) {
    section("clocks + csprng");
    uint64_t a = borg_mono_ns();
    usleep(2000);
    uint64_t b = borg_mono_ns();
    CHECK(b > a && b - a >= 1000000);
    CHECK(borg_mono_ms() >= a / 1000000);
    CHECK(borg_wall_ms() > 1700000000000LL);
    unsigned char r1[64] = {0}, r2[64] = {0};
    CHECK_RC(borg_csprng(r1, sizeof r1), 0);
    CHECK_RC(borg_csprng(r2, sizeof r2), 0);
    CHECK(memcmp(r1, r2, sizeof r1) != 0);
    CHECK_RC(borg_csprng(NULL, 1), -EINVAL);
    CHECK(borg_sys_abi_version() == BORG_SYS_ABI_VERSION);
}

static void test_proc(void) {
    section("process identity + supervision");
    BorgProcId self, again;
    CHECK_RC(borg_proc_self_id(&self), 0);
    CHECK(self.pid == (uint32_t)getpid() && self.start_ticks > 0 && self.boot_hash != 0);
    CHECK_RC(borg_proc_inspect((uint32_t)getpid(), &again), 0);
    CHECK(memcmp(&self, &again, sizeof self) == 0);
    CHECK_RC(borg_proc_verify_alive(&self), 1);
    CHECK_RC(borg_proc_inspect(0x7ffffff0u, &again), -ESRCH);

    /* Spawn: piped stdio, rlimits, own process group. */
    const char *argv[] = {"sh", "-c",
                          "echo out-line; echo err-line >&2; ulimit -n; ulimit -v; "
                          "echo ready; exec sleep 30",
                          NULL};
    BorgSpawnOpts o;
    memset(&o, 0, sizeof o);
    o.path = "sh";
    o.argv = argv;
    o.stdin_mode = BORG_STDIO_PIPE;
    o.stdout_mode = BORG_STDIO_PIPE;
    o.stderr_mode = BORG_STDIO_PIPE;
    o.rlimit_as_bytes = 1ull << 30;
    o.rlimit_nofile = 64;
    BorgProc p;
#if defined(__linux__)
    o.flags = BORG_SPAWN_PDEATHSIG;
#else
    o.flags = BORG_SPAWN_PDEATHSIG;
    CHECK_RC(borg_proc_spawn(&o, &p), -ENOTSUP);
    o.flags = 0;
#endif
    CHECK_RC(borg_proc_spawn(&o, &p), 0);
    CHECK(p.pgid == (int64_t)p.id.pid);
    CHECK(getpgid((pid_t)p.id.pid) == (pid_t)p.id.pid);
    CHECK(fcntl((int)p.stdout_fd, F_GETFL) & O_NONBLOCK);
    CHECK(fcntl((int)p.stderr_fd, F_GETFL) & O_NONBLOCK);
    CHECK(fcntl((int)p.stdin_fd, F_GETFL) & O_NONBLOCK);
    CHECK(fcntl((int)p.stdout_fd, F_GETFD) & FD_CLOEXEC);

    char out[512], err[256];
    drain_until((int)p.stdout_fd, out, sizeof out, "ready", 5000);
    drain_until((int)p.stderr_fd, err, sizeof err, "err-line", 5000);
    CHECK(strstr(out, "out-line\n64\n1048576\nready\n") != NULL);
    CHECK(strstr(err, "err-line") != NULL);
    /* Drained pipe stays non-blocking: an empty read must not block. */
    char tmp;
    errno = 0;
    CHECK(read((int)p.stdout_fd, &tmp, 1) == -1 && errno == EAGAIN);

    CHECK_RC(borg_proc_verify_alive(&p.id), 1);
    int64_t rss = borg_proc_rss_bytes(&p.id);
    CHECK(rss > 0);
    printf("   child pid=%u start_ticks=%llu rss=%lld bytes\n", p.id.pid,
           (unsigned long long)p.id.start_ticks, (long long)rss);
    int64_t self_rss = borg_proc_rss_bytes(&self);
    CHECK(self_rss > 0);

    /* PID-reuse protection: a forged identity must never be signalled. */
    BorgProcId forged = p.id;
    forged.start_ticks += 1;
    CHECK_RC(borg_proc_verify_alive(&forged), 0);
    CHECK_RC(borg_proc_signal_group(&forged, p.pgid, SIGKILL), -ESRCH);
    CHECK(borg_proc_rss_bytes(&forged) == -ESRCH);
    forged = p.id;
    forged.boot_hash ^= 1;
    CHECK_RC(borg_proc_signal_group(&forged, p.pgid, SIGKILL), -ESRCH);
    BorgExitStatus st;
    CHECK_RC(borg_proc_try_wait(&forged, &st), -ESRCH);
    /* Right process, wrong group (ours): refused. */
    CHECK_RC(borg_proc_signal_group(&p.id, getpgrp(), SIGKILL), -EPERM);
    CHECK_RC(borg_proc_signal_group(&p.id, p.pgid, 9999), -EINVAL);
    CHECK_RC(borg_proc_try_wait(&p.id, &st), 0);
    CHECK(st.state == BORG_PROC_RUNNING);
    CHECK_RC(borg_proc_verify_alive(&p.id), 1);

    /* Soft SIGINT to the group, then reap. */
    CHECK_RC(borg_proc_signal_group(&p.id, p.pgid, SIGINT), 0);
    st = wait_exit(&p.id, 5000);
    CHECK(st.state == BORG_PROC_SIGNALED && st.code == SIGINT);
    CHECK_RC(borg_proc_verify_alive(&p.id), 0);
    CHECK_RC(borg_proc_signal_group(&p.id, p.pgid, SIGTERM), -ESRCH);
    CHECK(borg_proc_rss_bytes(&p.id) == -ESRCH);
    /* EOF after exit. */
    char eofbuf[16];
    CHECK(read((int)p.stdout_fd, eofbuf, sizeof eofbuf) == 0);
    borg_fd_close(p.stdin_fd);
    borg_fd_close(p.stdout_fd);
    borg_fd_close(p.stderr_fd);

    /* Exit code, stdin pipe, cwd, env, /dev/null stdio, new session. */
    const char *argv2[] = {"/bin/sh", "-c", "read x; test \"$x\" = hi && test \"$PWD\" = / && "
                           "test \"$BORG_T\" = 1 && test \"$(ps -o sid= -p $$ | tr -d ' ')\" = $$ && exit 7",
                           NULL};
    const char *envp[] = {"BORG_T=1", "PATH=/usr/bin:/bin", NULL};
    memset(&o, 0, sizeof o);
    o.path = "/bin/sh";
    o.argv = argv2;
    o.envp = envp;
    o.cwd = "/";
    o.flags = BORG_SPAWN_NEW_SESSION;
    o.stdin_mode = BORG_STDIO_PIPE;
    o.stdout_mode = BORG_STDIO_NULL;
    o.stderr_mode = BORG_STDIO_NULL;
    CHECK_RC(borg_proc_spawn(&o, &p), 0);
    CHECK(p.stdout_fd == BORG_FD_INVALID && p.stderr_fd == BORG_FD_INVALID);
    CHECK_RC(borg_tty_write_all(p.stdin_fd, "hi\n", 3), 0);
    borg_fd_close(p.stdin_fd);
    st = wait_exit(&p.id, 5000);
    CHECK(st.state == BORG_PROC_EXITED && st.code == 7);

    /* Exec failure is synchronous and leaves no child behind. */
    const char *argv3[] = {"nope", NULL};
    memset(&o, 0, sizeof o);
    o.path = "/nonexistent/borg-nope";
    o.argv = argv3;
    CHECK_RC(borg_proc_spawn(&o, &p), -ENOENT);
    o.path = "borg-definitely-not-on-path";
    CHECK_RC(borg_proc_spawn(&o, &p), -ENOENT);
    CHECK(waitpid(-1, NULL, WNOHANG) == -1 && errno == ECHILD);
}

static void test_ipc(void) {
    section("ipc: AF_UNIX + SO_PEERCRED");
    char path[300], lockp[310];
    snprintf(path, sizeof path, "%s/ipc.sock", g_tmp);
    snprintf(lockp, sizeof lockp, "%s/ipc.sock.lock", g_tmp);
    BorgFd lfd, cfd, sfd, wh;
    CHECK_RC(borg_ipc_listen(path, &lfd), 0);
    struct stat st;
    CHECK(lstat(path, &st) == 0 && S_ISSOCK(st.st_mode) && (st.st_mode & 0777) == 0600);
    CHECK(fcntl((int)lfd, F_GETFL) & O_NONBLOCK);
    CHECK(fcntl((int)lfd, F_GETFD) & FD_CLOEXEC);
    CHECK_RC(borg_ipc_listen(path, &wh), -EADDRINUSE); /* live listener untouched */
    uint32_t uid = 0, pid = 0;
    /* The liveness probe leaves one already-closed connection: it reads EOF. */
    CHECK_RC(borg_ipc_accept(lfd, &sfd, &uid, &pid), 0);
    char eof;
    CHECK(read((int)sfd, &eof, 1) == 0);
    borg_fd_close(sfd);
    CHECK_RC(borg_ipc_accept(lfd, &sfd, &uid, &pid), -EAGAIN);
    CHECK_RC(borg_ipc_accept_wait_handle(lfd, &wh), 0);
    CHECK(wh == lfd);
    CHECK_RC(borg_ipc_connect(path, &cfd), 0);
    CHECK(fcntl((int)cfd, F_GETFL) & O_NONBLOCK);
    struct pollfd pf = {(int)wh, POLLIN, 0};
    CHECK(poll(&pf, 1, 2000) == 1);
    CHECK_RC(borg_ipc_accept(lfd, &sfd, &uid, &pid), 0);
    CHECK(uid == (uint32_t)geteuid());
    CHECK(pid == (uint32_t)getpid());
    CHECK(fcntl((int)sfd, F_GETFL) & O_NONBLOCK);
    CHECK(fcntl((int)sfd, F_GETFD) & FD_CLOEXEC);

    char buf[16];
    errno = 0;
    CHECK(read((int)sfd, buf, sizeof buf) == -1 && errno == EAGAIN);
    CHECK_RC(borg_tty_write_all(cfd, "ping", 4), 0);
    CHECK(drain_until((int)sfd, buf, sizeof buf, "ping", 2000) == 4);
    CHECK_RC(borg_tty_write_all(sfd, "pong", 4), 0);
    CHECK(drain_until((int)cfd, buf, sizeof buf, "pong", 2000) == 4 && !strcmp(buf, "pong"));
    CHECK_RC(borg_ipc_set_nonblocking(cfd, 0), 0);
    CHECK(!(fcntl((int)cfd, F_GETFL) & O_NONBLOCK));
    CHECK_RC(borg_ipc_set_nonblocking(cfd, 1), 0);

    /* Peer credentials come from the kernel, not from the peer: a forked
     * child connecting reports its own pid. */
    pid_t kid = fork();
    if (kid == 0) {
        BorgFd k;
        int ok = borg_ipc_connect(path, &k) == 0;
        if (ok) { char b; struct pollfd kp = {(int)k, POLLIN, 0}; poll(&kp, 1, 3000); ssize_t r = read((int)k, &b, 1); (void)r; }
        _exit(ok ? 0 : 1);
    }
    BorgFd s2 = BORG_FD_INVALID;
    pf.revents = 0;
    CHECK(poll(&pf, 1, 3000) == 1);
    CHECK_RC(borg_ipc_accept(lfd, &s2, &uid, &pid), 0);
    CHECK(pid == (uint32_t)kid && uid == (uint32_t)geteuid());
    borg_fd_close(s2);
    int ks;
    waitpid(kid, &ks, 0);
    CHECK(WIFEXITED(ks) && WEXITSTATUS(ks) == 0);

    if (geteuid() == 0) {
        /* As root we can produce a foreign-uid peer: it must be rejected. */
        kid = fork();
        if (kid == 0) {
            BorgFd k;
            if (setuid(65534) || borg_ipc_connect(path, &k)) _exit(1);
            char b;
            ssize_t r = read((int)k, &b, 1);
            (void)r;
            _exit(0);
        }
        pf.revents = 0;
        CHECK(poll(&pf, 1, 3000) == 1);
        CHECK_RC(borg_ipc_accept(lfd, &s2, &uid, &pid), -EPERM);
        waitpid(kid, &ks, 0);
    } else {
        printf("   (foreign-UID rejection runs only as root: needs a second uid)\n");
    }

    borg_fd_close(cfd);
    borg_fd_close(sfd);
    CHECK_RC(borg_ipc_close_listener(lfd), 0);
    /* The socket file is now stale: the probe proves it and listen reclaims it. */
    CHECK(lstat(path, &st) == 0);
    CHECK_RC(borg_ipc_connect(path, &cfd), -ECONNREFUSED);
    CHECK_RC(borg_ipc_listen(path, &lfd), 0);
    CHECK_RC(borg_ipc_close_listener(lfd), 0);
    /* A non-socket at the path is never deleted. */
    unlink(path);
    CHECK_RC(borg_fs_write_atomic(path, "keep", 4, 0600), 0);
    CHECK_RC(borg_ipc_listen(path, &lfd), -EEXIST);
    CHECK(lstat(path, &st) == 0 && S_ISREG(st.st_mode));
    unlink(path);
    unlink(lockp);
    char longp[200];
    memset(longp, 'a', sizeof longp - 1);
    longp[0] = '/';
    longp[sizeof longp - 1] = 0;
    CHECK_RC(borg_ipc_listen(longp, &lfd), -ENAMETOOLONG);
}

static void test_fs(void) {
    section("fs: mkdir_p + write_atomic + flock");
    char dir[300], file[340];
    snprintf(dir, sizeof dir, "%s/a/b//c", g_tmp);
    CHECK_RC(borg_fs_mkdir_p(dir, 0700), 0);
    CHECK_RC(borg_fs_mkdir_p(dir, 0700), 0);
    struct stat st;
    CHECK(stat(dir, &st) == 0 && S_ISDIR(st.st_mode));
    snprintf(file, sizeof file, "%s/data.bin", dir);
    CHECK_RC(borg_fs_write_atomic(file, "first", 5, 0640), 0);
    CHECK(stat(file, &st) == 0 && (st.st_mode & 0777) == 0640 && st.st_size == 5);
    CHECK_RC(borg_fs_write_atomic(file, "second!", 7, 0600), 0);
    char buf[32] = {0};
    int fd = open(file, O_RDONLY);
    CHECK(read(fd, buf, sizeof buf) == 7 && !memcmp(buf, "second!", 7));
    close(fd);
    CHECK(stat(file, &st) == 0 && (st.st_mode & 0777) == 0600);
    CHECK_RC(borg_fs_write_atomic(file, NULL, 0, 0600), 0);
    CHECK(stat(file, &st) == 0 && st.st_size == 0);
    /* No temp files left behind. */
    char cmd[400];
    snprintf(cmd, sizeof cmd, "test -z \"$(ls -A '%s' | grep -v '^data.bin$')\"", dir);
    CHECK(system(cmd) == 0);
    snprintf(cmd, sizeof cmd, "%s/missing/x", g_tmp);
    CHECK_RC(borg_fs_write_atomic(cmd, "x", 1, 0600), -ENOENT);
    CHECK_RC(borg_fs_mkdir_p(file, 0700), -ENOTDIR);

    char lockp[340];
    snprintf(lockp, sizeof lockp, "%s/lease.lock", g_tmp);
    BorgFd a, b;
    CHECK_RC(borg_fs_flock_open(lockp, &a), 0);
    CHECK_RC(borg_fs_flock_open(lockp, &b), 0);
    CHECK_RC(borg_fs_flock_try(a), 0);
    CHECK_RC(borg_fs_flock_try(b), -EWOULDBLOCK);
    pid_t kid = fork();
    if (kid == 0) {
        BorgFd c;
        _exit(borg_fs_flock_open(lockp, &c) == 0 && borg_fs_flock_try(c) == -EWOULDBLOCK ? 0 : 1);
    }
    int ks;
    waitpid(kid, &ks, 0);
    CHECK(WIFEXITED(ks) && WEXITSTATUS(ks) == 0);
    CHECK_RC(borg_fs_flock_unlock(a), 0);
    CHECK_RC(borg_fs_flock_try(b), 0);
    CHECK_RC(borg_fs_flock_try(a), -EWOULDBLOCK);
    borg_fd_close(b); /* closing releases the lease */
    CHECK_RC(borg_fs_flock_try(a), 0);
    borg_fd_close(a);
}

static int file_contains(const char *path, const void *needle, size_t n) {
    FILE *f = fopen(path, "rb");
    if (!f) return -1;
    static unsigned char data[1 << 16];
    size_t len = fread(data, 1, sizeof data, f);
    fclose(f);
    for (size_t i = 0; i + n <= len; i++)
        if (!memcmp(data + i, needle, n)) return 1;
    return 0;
}

static void test_keychain(void) {
    section("keychain: AES-256-GCM store");
    char xdg[300], file[340];
    snprintf(xdg, sizeof xdg, "%s/xdg", g_tmp);
    setenv("XDG_DATA_HOME", xdg, 1);
    snprintf(file, sizeof file, "%s/borg/keychain.enc", xdg);
    const char *s1 = "sk-ant-SUPER-SECRET-TOKEN-0123456789";
    const char *s2 = "rotated-SECRET-value-abcdef";
    char buf[128];
    size_t n = 0;
    CHECK_RC(borg_keychain_get("borg", "claude", buf, sizeof buf, &n), -ENOENT);
    CHECK_RC(borg_keychain_set("borg", "claude", s1, strlen(s1)), 0);
    CHECK_RC(borg_keychain_set("borg", "codex", "other", 5), 0);
    CHECK_RC(borg_keychain_set("borg2", "claude", "third", 5), 0);
    CHECK_RC(borg_keychain_get("borg", "claude", buf, sizeof buf, &n), 0);
    CHECK(n == strlen(s1) && !memcmp(buf, s1, n));
    struct stat st;
    CHECK(stat(file, &st) == 0 && (st.st_mode & 0777) == 0600);
    char kdir[320];
    snprintf(kdir, sizeof kdir, "%s/borg", xdg);
    CHECK(stat(kdir, &st) == 0 && (st.st_mode & 0777) == 0700);
    CHECK(file_contains(file, s1, strlen(s1)) == 0);
    CHECK(file_contains(file, "claude", 6) == 0);
    CHECK(file_contains(file, "SECRET", 6) == 0);

    CHECK_RC(borg_keychain_set("borg", "claude", s2, strlen(s2)), 0);
    CHECK_RC(borg_keychain_get("borg", "claude", buf, sizeof buf, &n), 0);
    CHECK(n == strlen(s2) && !memcmp(buf, s2, n));
    CHECK(file_contains(file, s2, strlen(s2)) == 0);
    CHECK_RC(borg_keychain_get("borg", "claude", buf, 3, &n), -ERANGE);
    CHECK(n == strlen(s2));
    CHECK_RC(borg_keychain_get("borg", "codex", buf, sizeof buf, &n), 0);
    CHECK(n == 5 && !memcmp(buf, "other", 5));
    CHECK_RC(borg_keychain_set("borg", "empty", NULL, 0), 0);
    CHECK_RC(borg_keychain_get("borg", "empty", NULL, 0, &n), 0);
    CHECK(n == 0);

    CHECK_RC(borg_keychain_delete("borg", "claude"), 0);
    CHECK_RC(borg_keychain_get("borg", "claude", buf, sizeof buf, &n), -ENOENT);
    CHECK_RC(borg_keychain_delete("borg", "claude"), -ENOENT);
    CHECK_RC(borg_keychain_get("borg2", "claude", buf, sizeof buf, &n), 0);
    CHECK(n == 5 && !memcmp(buf, "third", 5));
    CHECK_RC(borg_keychain_set("", "x", "y", 1), -EINVAL);

    /* Tampering is detected, never silently accepted. */
    int fd = open(file, O_RDWR);
    unsigned char c;
    CHECK(pread(fd, &c, 1, 40) == 1);
    c ^= 0x55;
    CHECK(pwrite(fd, &c, 1, 40) == 1);
    CHECK_RC(borg_keychain_get("borg2", "claude", buf, sizeof buf, &n), -EBADMSG);
    c ^= 0x55;
    CHECK(pwrite(fd, &c, 1, 40) == 1);
    close(fd);
    CHECK_RC(borg_keychain_get("borg2", "claude", buf, sizeof buf, &n), 0);
    /* A store readable by others is refused rather than trusted. */
    chmod(file, 0644);
    CHECK_RC(borg_keychain_get("borg2", "claude", buf, sizeof buf, &n), -EPERM);
    chmod(file, 0600);
    CHECK_RC(borg_keychain_get("borg2", "claude", buf, sizeof buf, &n), 0);
}

static void test_winch(void) {
    section("tty: SIGWINCH self-pipe");
    BorgFd w, w2;
    CHECK_RC(borg_tty_winch_fd(NULL, &w), 0);
    CHECK_RC(borg_tty_winch_fd(NULL, &w2), 0);
    CHECK(w == w2);
    char b;
    errno = 0;
    CHECK(read((int)w, &b, 1) == -1 && errno == EAGAIN);
    struct pollfd pf = {(int)w, POLLIN, 0};
    CHECK(poll(&pf, 1, 0) == 0);
    CHECK(raise(SIGWINCH) == 0);
    CHECK(poll(&pf, 1, 1000) == 1 && (pf.revents & POLLIN));
    CHECK(read((int)w, &b, 1) == 1 && b == 'W');
    /* Many signals coalesce harmlessly; drain leaves the pipe empty. */
    for (int i = 0; i < 5; i++) raise(SIGWINCH);
    int got = 0;
    while (read((int)w, &b, 1) == 1) got++;
    CHECK(got >= 1);
}

typedef struct { int fd; size_t got; unsigned char sum; } Sink;
static void *sink_thread(void *arg) {
    Sink *s = arg;
    unsigned char buf[4096];
    for (;;) {
        ssize_t r = read(s->fd, buf, sizeof buf);
        if (r <= 0) break;
        for (ssize_t i = 0; i < r; i++) s->sum ^= buf[i] ^ (unsigned char)((s->got + (size_t)i) * 31u);
        s->got += (size_t)r;
        if (s->got % 65536 < 4096) usleep(1000); /* slow reader forces EAGAIN */
    }
    return NULL;
}

static void test_tty(void) {
    section("tty: raw mode (pty) + size + write_all");
    int p[2];
    CHECK(pipe(p) == 0);
    CHECK_RC(borg_tty_is_tty(p[0]), 0);
    uint32_t cols = 0, rows = 0, pw = 0, ph = 0;
    CHECK_RC(borg_tty_size(p[0], &cols, &rows, &pw, &ph), -ENOTTY);
    BorgTty *h = NULL;
    CHECK_RC(borg_tty_enter_raw(p[0], &h), -ENOTTY);
    CHECK(h == NULL);

    /* write_all through a non-blocking pipe with a slow reader: every byte
     * arrives exactly once and in order. */
    const size_t total = 4u << 20;
    unsigned char *big = malloc(total);
    unsigned char want = 0;
    for (size_t i = 0; i < total; i++) {
        big[i] = (unsigned char)(i * 7u + 3u);
        want ^= big[i] ^ (unsigned char)(i * 31u);
    }
    fcntl(p[1], F_SETFL, O_NONBLOCK);
    Sink s = {p[0], 0, 0};
    pthread_t th;
    pthread_create(&th, NULL, sink_thread, &s);
    CHECK_RC(borg_tty_write_all(p[1], big, total), 0);
    close(p[1]);
    pthread_join(th, NULL);
    close(p[0]);
    CHECK(s.got == total && s.sum == want);
    free(big);

    int master, slave;
    struct winsize ws = {40, 100, 800, 640};
    if (openpty(&master, &slave, NULL, NULL, &ws)) {
        printf("   SKIP pty tests: openpty: %s\n", strerror(errno));
        return;
    }
    CHECK_RC(borg_tty_is_tty(slave), 1);
    CHECK_RC(borg_tty_size(slave, &cols, &rows, &pw, &ph), 0);
    CHECK(cols == 100 && rows == 40 && pw == 800 && ph == 640);
    struct termios before, during, after;
    tcgetattr(slave, &before);
    CHECK(before.c_lflag & ICANON);
    CHECK_RC(borg_tty_enter_raw(slave, &h), 0);
    CHECK(h != NULL);
    BorgTty *h2 = NULL;
    CHECK_RC(borg_tty_enter_raw(slave, &h2), -EBUSY);
    tcgetattr(slave, &during);
    CHECK(!(during.c_lflag & (ICANON | ECHO | ISIG)) && !(during.c_iflag & ICRNL));
    struct sigaction sa;
    sigaction(SIGTERM, NULL, &sa);
    CHECK(sa.sa_flags & SA_SIGINFO); /* restoration handler armed */
    CHECK_RC(borg_tty_leave_raw(h), 0);
    tcgetattr(slave, &after);
    CHECK(after.c_lflag == before.c_lflag && after.c_iflag == before.c_iflag &&
          after.c_oflag == before.c_oflag);
    sigaction(SIGTERM, NULL, &sa);
    CHECK(sa.sa_handler == SIG_DFL);

    /* A child killed by SIGTERM while raw leaves the terminal cooked. */
    pid_t kid = fork();
    if (kid == 0) {
        BorgTty *k;
        if (borg_tty_enter_raw(slave, &k)) _exit(3);
        raise(SIGTERM);
        _exit(4);
    }
    int ks;
    waitpid(kid, &ks, 0);
    CHECK(WIFSIGNALED(ks) && WTERMSIG(ks) == SIGTERM);
    tcgetattr(slave, &after);
    CHECK(after.c_lflag == before.c_lflag);
    /* Same for exit() without leave_raw (atexit restoration). */
    kid = fork();
    if (kid == 0) {
        BorgTty *k;
        if (borg_tty_enter_raw(slave, &k)) _exit(3);
        exit(0);
    }
    waitpid(kid, &ks, 0);
    CHECK(WIFEXITED(ks) && WEXITSTATUS(ks) == 0);
    tcgetattr(slave, &after);
    CHECK(after.c_lflag == before.c_lflag);

    /* SIGABRT while raw restores cooked mode AND writes registered exit cleanup + resume command. */
    fcntl(master, F_SETFL, O_NONBLOCK);
    kid = fork();
    if (kid == 0) {
        BorgTty *k;
        if (borg_tty_enter_raw(slave, &k)) _exit(3);
        const char *seq = "\x1b[?1049l";
        const char *note = "\nCopy and paste the line below to resume:\nborg resume 01950000-0000-7000-8000-000000000001\n";
        if (borg_tty_set_exit_cleanup(seq, strlen(seq), note, strlen(note))) _exit(4);
        abort();
    }
    waitpid(kid, &ks, 0);
    CHECK(WIFSIGNALED(ks) && WTERMSIG(ks) == SIGABRT);
    tcgetattr(slave, &after);
    CHECK(after.c_lflag == before.c_lflag);
    char pty_out[512];
    drain_until(master, pty_out, sizeof pty_out, "borg resume 01950000-0000-7000-8000-000000000001", 2000);
    CHECK(strstr(pty_out, "\x1b[?1049l") != NULL);
    CHECK(strstr(pty_out, "borg resume 01950000-0000-7000-8000-000000000001") != NULL);
    close(slave);
    close(master);
}

int main(void) {
    signal(SIGPIPE, SIG_IGN);
    snprintf(g_tmp, sizeof g_tmp, "/tmp/borg_sys_test.XXXXXX");
    if (!mkdtemp(g_tmp)) { perror("mkdtemp"); return 2; }
    test_clocks();
    test_proc();
    test_ipc();
    test_fs();
    test_keychain();
    {
        printf("== sleep_inhibit\n");
        uint64_t sh = 123;
        CHECK_RC(borg_sleep_inhibit_begin(0, "bad", &sh), -EINVAL);
        CHECK(sh == 0);
        CHECK_RC(borg_sleep_inhibit_begin(BORG_SLEEP_INHIBIT_SYSTEM, "posix", &sh), -ENOTSUP);
        CHECK(sh == 0);
        CHECK_RC(borg_sleep_inhibit_end(0), 0);
        CHECK_RC(borg_sleep_inhibit_end(1), -EINVAL);
    }
    {
        printf("== async_resolve\n");
        uint64_t rh = 99;
        CHECK_RC(borg_sys_resolve_start("", 443, &rh), -EINVAL);
        CHECK(rh == 0);
        CHECK_RC(borg_sys_resolve_start("127.0.0.1", 0, &rh), -EINVAL);
        CHECK(rh == 0);
        CHECK_RC(borg_sys_resolve_start("127.0.0.1", 9443, &rh), 0);
        CHECK(rh != 0);
        BorgResolvedAddr addrs[BORG_RESOLVE_MAX_ADDRS];
        uint32_t cnt = 0;
        int pr = 0;
        for (int tries = 0; tries < 200 && pr == 0; tries++) {
            pr = borg_sys_resolve_poll(rh, addrs, BORG_RESOLVE_MAX_ADDRS, &cnt);
            if (pr == 0) usleep(5000);
        }
        CHECK(pr == 1);
        CHECK(cnt >= 1);
        CHECK(addrs[0].family == 4 && addrs[0].port == 9443);
        CHECK(addrs[0].ip[0] == 127 && addrs[0].ip[1] == 0 && addrs[0].ip[2] == 0 && addrs[0].ip[3] == 1);
        borg_sys_resolve_free(rh);

        /* localhost resolves to loopback IPv4 or IPv6 */
        CHECK_RC(borg_sys_resolve_start("localhost", 8443, &rh), 0);
        pr = 0; cnt = 0;
        for (int tries = 0; tries < 200 && pr == 0; tries++) {
            pr = borg_sys_resolve_poll(rh, addrs, BORG_RESOLVE_MAX_ADDRS, &cnt);
            if (pr == 0) usleep(5000);
        }
        CHECK(pr == 1 && cnt >= 1 && addrs[0].port == 8443);
        borg_sys_resolve_free(rh);

        /* Immediate cancel before completion must not leak or crash under ASan/LSan. */
        CHECK_RC(borg_sys_resolve_start("127.0.0.1", 443, &rh), 0);
        borg_sys_resolve_free(rh);
        borg_sys_resolve_free(0);
        usleep(20000); /* let detached worker finish before LSan exit check */
    }
    test_winch();
    test_tty();
    char cmd[300];
    snprintf(cmd, sizeof cmd, "rm -rf '%s'", g_tmp);
    if (system(cmd)) fprintf(stderr, "warning: could not remove %s\n", g_tmp);
    printf("%s: %d checks, %d failures\n", g_failures ? "FAILED" : "PASSED", g_checks, g_failures);
    return g_failures ? 1 : 0;
}
#endif
