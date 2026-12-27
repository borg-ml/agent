/* borg_sys POSIX implementation (Linux + macOS). See borg_sys.h for the ABI. */
#if defined(__linux__)
#  define _GNU_SOURCE
#elif defined(__APPLE__)
#  define _DARWIN_C_SOURCE
#endif

#include "borg_sys.h"

#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <netdb.h>
#include <netinet/in.h>
#include <poll.h>
#include <pthread.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/file.h>
#include <sys/ioctl.h>
#include <sys/resource.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/types.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <termios.h>
#include <time.h>
#include <unistd.h>

#if defined(__linux__)
#  include <dirent.h>
#  include <sys/prctl.h>
#  include <sys/random.h>
#  include <sys/syscall.h>
#endif
#if defined(__APPLE__)
#  include <CoreFoundation/CoreFoundation.h>
#  include <Security/Security.h>
#  include <TargetConditionals.h>
#  if !TARGET_OS_IPHONE
#    include <libproc.h> /* iOS keeps processes from each other */
#  endif
#  include <sys/sysctl.h>
#else
#  include <openssl/core_names.h>
#  include <openssl/crypto.h>
#  include <openssl/evp.h>
#  include <openssl/kdf.h>
#  include "borg_sys_kcrec.h"
#endif

extern char **environ;

#define FD(x) ((int)(x))

static int neg_errno(void) { return errno > 0 ? -errno : -EIO; }

static int set_flag(int fd, int get, int set, int flag, int on) {
    int v = fcntl(fd, get);
    if (v < 0) return neg_errno();
    int nv = on ? (v | flag) : (v & ~flag);
    if (nv != v && fcntl(fd, set, nv) < 0) return neg_errno();
    return 0;
}
static int set_nonblock(int fd, int on) { return set_flag(fd, F_GETFL, F_SETFL, O_NONBLOCK, on); }
#if !defined(__linux__)
static int set_cloexec(int fd) { return set_flag(fd, F_GETFD, F_SETFD, FD_CLOEXEC, 1); }
#endif

static int pipe_cloexec(int p[2]) {
#if defined(__linux__)
    return pipe2(p, O_CLOEXEC) ? neg_errno() : 0;
#else
    if (pipe(p)) return neg_errno();
    if (set_cloexec(p[0]) || set_cloexec(p[1])) {
        int e = neg_errno();
        close(p[0]); close(p[1]);
        return e;
    }
    return 0;
#endif
}

static int socket_cloexec(int nonblock) {
#if defined(__linux__)
    int fd = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC | (nonblock ? SOCK_NONBLOCK : 0), 0);
    return fd < 0 ? neg_errno() : fd;
#else
    int fd = socket(AF_UNIX, SOCK_STREAM, 0);
    if (fd < 0) return neg_errno();
    int on = 1;
    (void)setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &on, sizeof on);
    int rc = set_cloexec(fd);
    if (!rc && nonblock) rc = set_nonblock(fd, 1);
    if (rc) { close(fd); return rc; }
    return fd;
#endif
}

#if !defined(__APPLE__)
/* Reads a small file fully into buf (NUL-terminated). Returns length or -errno. */
static ssize_t read_small(const char *path, char *buf, size_t cap) {
    int fd = open(path, O_RDONLY | O_CLOEXEC);
    if (fd < 0) return neg_errno();
    size_t n = 0;
    while (n + 1 < cap) {
        ssize_t r = read(fd, buf + n, cap - 1 - n);
        if (r < 0) {
            if (errno == EINTR) continue;
            int e = neg_errno();
            close(fd);
            return e;
        }
        if (r == 0) break;
        n += (size_t)r;
    }
    close(fd);
    buf[n] = 0;
    return (ssize_t)n;
}
#endif

static char *str_concat(const char *a, const char *b) {
    size_t la = strlen(a), lb = strlen(b);
    char *s = malloc(la + lb + 1);
    if (s) { memcpy(s, a, la); memcpy(s + la, b, lb + 1); }
    return s;
}

uint32_t borg_sys_abi_version(void) { return BORG_SYS_ABI_VERSION; }

int borg_fd_close(BorgFd fd) {
    if (fd < 0 || fd > INT_MAX) return -EBADF;
    /* On Linux and macOS the descriptor is released even when close reports
     * EINTR; retrying could close a descriptor another thread just opened. */
    if (close(FD(fd)) && errno != EINTR) return neg_errno();
    return 0;
}

/* ---------------------------------------------------------------- clocks */
uint64_t borg_mono_ns(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (uint64_t)ts.tv_sec * 1000000000ull + (uint64_t)ts.tv_nsec;
}

uint64_t borg_mono_ms(void) { return borg_mono_ns() / 1000000ull; }

int64_t borg_wall_ms(void) {
    struct timespec ts;
    clock_gettime(CLOCK_REALTIME, &ts);
    return (int64_t)ts.tv_sec * 1000 + ts.tv_nsec / 1000000;
}

int borg_csprng(void *buf, size_t len) {
    if (!buf && len) return -EINVAL;
#if defined(__APPLE__)
    arc4random_buf(buf, len);
    return 0;
#else
    unsigned char *p = buf;
    while (len) {
        ssize_t r = getrandom(p, len, 0);
        if (r < 0) {
            if (errno == EINTR) continue;
            return neg_errno();
        }
        p += r;
        len -= (size_t)r;
    }
    return 0;
#endif
}

/* ------------------------------------------------------------------- tty */
struct BorgTty { int fd; };

static const int k_tty_signals[] = {SIGINT, SIGTERM, SIGHUP, SIGQUIT, SIGTSTP,
                                    SIGSEGV, SIGBUS, SIGABRT, SIGFPE, SIGILL};
#define TTY_NSIG ((int)(sizeof k_tty_signals / sizeof k_tty_signals[0]))

static pthread_mutex_t g_tty_lock = PTHREAD_MUTEX_INITIALIZER;
static volatile sig_atomic_t g_raw_active;
static int g_raw_fd = -1;
static int g_cleanup_fd = -1;
static struct termios g_saved_termios, g_raw_termios;
static struct sigaction g_tty_old[TTY_NSIG];
static int g_tty_installed[TTY_NSIG];
static pthread_once_t g_tty_atexit_once = PTHREAD_ONCE_INIT;

#define TTY_EXIT_SEQ_CAP 256
#define TTY_EXIT_NOTICE_CAP 512
static char g_exit_seq[TTY_EXIT_SEQ_CAP];
static volatile sig_atomic_t g_exit_seq_len;
static char g_exit_notice[TTY_EXIT_NOTICE_CAP];
static volatile sig_atomic_t g_exit_notice_len;

/* Async-signal-safe best-effort write loop. */
static void tty_write_raw_fd(int fd, const char *buf, size_t len) {
    size_t off = 0;
    while (off < len) {
        ssize_t w = write(fd, buf + off, len - off);
        if (w > 0) {
            off += (size_t)w;
        } else if (w < 0 && errno == EINTR) {
            continue;
        } else {
            break;
        }
    }
}

static void tty_restore_termios_only(void) {
    if (g_raw_active) {
        g_raw_active = 0;
        (void)tcsetattr(g_raw_fd, TCSANOW, &g_saved_termios);
    }
}

static void tty_restore_now(void) {
    if (g_raw_active) {
        g_raw_active = 0;
        (void)tcsetattr(g_raw_fd, TCSANOW, &g_saved_termios);
        int out_fd = g_cleanup_fd >= 0 ? g_cleanup_fd : g_raw_fd;
        sig_atomic_t slen = g_exit_seq_len;
        sig_atomic_t nlen = g_exit_notice_len;
        g_exit_seq_len = 0;
        g_exit_notice_len = 0;
        if (out_fd >= 0) {
            if (slen > 0 && slen <= TTY_EXIT_SEQ_CAP)
                tty_write_raw_fd(out_fd, g_exit_seq, (size_t)slen);
            if (nlen > 0 && nlen <= TTY_EXIT_NOTICE_CAP)
                tty_write_raw_fd(out_fd, g_exit_notice, (size_t)nlen);
        }
    }
}

static void tty_atexit(void) { tty_restore_now(); }
static void tty_register_atexit(void) { (void)atexit(tty_atexit); }

static int tty_sig_index(int sig) {
    for (int i = 0; i < TTY_NSIG; i++)
        if (k_tty_signals[i] == sig) return i;
    return -1;
}

static int is_fatal_signal(int sig) {
    return sig == SIGSEGV || sig == SIGBUS || sig == SIGABRT || sig == SIGFPE || sig == SIGILL;
}

/* Async-signal-safe: only tcsetattr, sigaction, sigprocmask and raise. */
static void tty_signal_handler(int sig, siginfo_t *info, void *ctx) {
    int saved_errno = errno;
    int i = tty_sig_index(sig);
    if (i < 0) { errno = saved_errno; return; }
    struct sigaction *old = &g_tty_old[i];
    int user = (old->sa_flags & SA_SIGINFO) ? old->sa_sigaction != NULL
                                            : (old->sa_handler != SIG_DFL && old->sa_handler != SIG_IGN);
    if (sig == SIGTSTP && !user) {
        int was_raw = g_raw_active;
        tty_restore_termios_only();
        struct sigaction dfl, mine;
        memset(&dfl, 0, sizeof dfl);
        dfl.sa_handler = SIG_DFL;
        sigaction(SIGTSTP, &dfl, &mine);
        sigset_t s;
        sigemptyset(&s);
        sigaddset(&s, SIGTSTP);
        raise(SIGTSTP);
        sigprocmask(SIG_UNBLOCK, &s, NULL); /* stops here until SIGCONT */
        sigprocmask(SIG_BLOCK, &s, NULL);
        sigaction(SIGTSTP, &mine, NULL);
        if (was_raw) {
            g_raw_active = 1;
            (void)tcsetattr(g_raw_fd, TCSANOW, &g_raw_termios);
        }
        errno = saved_errno;
        return;
    }
    if (user) {
        if (is_fatal_signal(sig)) tty_restore_now();
        if (old->sa_flags & SA_SIGINFO) old->sa_sigaction(sig, info, ctx);
        else old->sa_handler(sig);
        errno = saved_errno;
        return;
    }
    /* Default disposition: restore the terminal, then die the normal way. A
     * synchronous fault re-executes and re-faults under SIG_DFL. */
    tty_restore_now();
    sigaction(sig, old, NULL);
    raise(sig); /* blocked until we return; a hardware fault also re-faults */
    errno = saved_errno;
}

static void tty_uninstall_handlers(void) {
    for (int i = 0; i < TTY_NSIG; i++) {
        if (g_tty_installed[i]) {
            sigaction(k_tty_signals[i], &g_tty_old[i], NULL);
            g_tty_installed[i] = 0;
        }
    }
}

static int tty_install_handlers(void) {
    for (int i = 0; i < TTY_NSIG; i++) {
        struct sigaction cur;
        if (sigaction(k_tty_signals[i], NULL, &cur)) return neg_errno();
        if (!(cur.sa_flags & SA_SIGINFO) && cur.sa_handler == SIG_IGN) continue; /* e.g. nohup */
        struct sigaction sa;
        memset(&sa, 0, sizeof sa);
        sa.sa_sigaction = tty_signal_handler;
        sa.sa_flags = SA_SIGINFO | SA_RESTART;
        sigfillset(&sa.sa_mask);
        if (sigaction(k_tty_signals[i], &sa, &g_tty_old[i])) {
            int e = neg_errno();
            tty_uninstall_handlers();
            return e;
        }
        g_tty_installed[i] = 1;
    }
    return 0;
}

int borg_tty_enter_raw(BorgFd fd, BorgTty **out_handle) {
    if (!out_handle) return -EINVAL;
    *out_handle = NULL;
    int f = fd == BORG_FD_INVALID ? STDIN_FILENO : FD(fd);
    if (!isatty(f)) return -ENOTTY;
    BorgTty *h = malloc(sizeof *h);
    if (!h) return -ENOMEM;
    h->fd = f;
    pthread_once(&g_tty_atexit_once, tty_register_atexit);
    pthread_mutex_lock(&g_tty_lock);
    int rc = 0;
    if (g_raw_active || g_raw_fd >= 0) { rc = -EBUSY; goto out; }
    struct termios saved, raw;
    if (tcgetattr(f, &saved)) { rc = neg_errno(); goto out; }
    raw = saved;
    raw.c_iflag &= ~(tcflag_t)(IGNBRK | BRKINT | PARMRK | ISTRIP | INLCR | IGNCR | ICRNL | IXON);
    raw.c_oflag &= ~(tcflag_t)OPOST;
    raw.c_lflag &= ~(tcflag_t)(ECHO | ECHONL | ICANON | ISIG | IEXTEN);
    raw.c_cflag &= ~(tcflag_t)(CSIZE | PARENB);
    raw.c_cflag |= CS8;
    raw.c_cc[VMIN] = 1;
    raw.c_cc[VTIME] = 0;
    g_saved_termios = saved;
    g_raw_termios = raw;
    g_raw_fd = f;
    g_cleanup_fd = (f == STDIN_FILENO && isatty(STDOUT_FILENO)) ? STDOUT_FILENO : f;
    if ((rc = tty_install_handlers())) { g_raw_fd = -1; g_cleanup_fd = -1; goto out; }
    g_raw_active = 1;
    if (tcsetattr(f, TCSANOW, &raw)) {
        rc = neg_errno();
        g_raw_active = 0;
        tty_uninstall_handlers();
        g_raw_fd = -1;
        goto out;
    }
out:
    pthread_mutex_unlock(&g_tty_lock);
    if (rc) free(h);
    else *out_handle = h;
    return rc;
}

int borg_tty_leave_raw(BorgTty *handle) {
    if (!handle) return -EINVAL;
    pthread_mutex_lock(&g_tty_lock);
    int rc = 0;
    if (g_raw_fd != handle->fd) {
        rc = -EINVAL;
    } else {
        /* Block the handled signals so no handler sees a half-torn state. */
        sigset_t all, old;
        sigfillset(&all);
        pthread_sigmask(SIG_BLOCK, &all, &old);
        g_raw_active = 0;
        g_exit_seq_len = 0;
        g_exit_notice_len = 0;
        if (tcsetattr(g_raw_fd, TCSANOW, &g_saved_termios)) rc = neg_errno();
        tty_uninstall_handlers();
        g_raw_fd = -1;
        g_cleanup_fd = -1;
        pthread_sigmask(SIG_SETMASK, &old, NULL);
    }
    pthread_mutex_unlock(&g_tty_lock);
    if (!rc) free(handle);
    return rc;
}

int borg_tty_set_exit_cleanup(const void *seq, size_t seq_len,
                              const void *notice, size_t notice_len) {
    if ((seq_len > 0 && !seq) || (notice_len > 0 && !notice)) return -EINVAL;
    if (seq_len > TTY_EXIT_SEQ_CAP) seq_len = TTY_EXIT_SEQ_CAP;
    if (notice_len > TTY_EXIT_NOTICE_CAP) notice_len = TTY_EXIT_NOTICE_CAP;
    pthread_mutex_lock(&g_tty_lock);
    g_exit_seq_len = 0;
    g_exit_notice_len = 0;
    if (seq_len > 0) memcpy(g_exit_seq, seq, seq_len);
    if (notice_len > 0) memcpy(g_exit_notice, notice, notice_len);
    g_exit_seq_len = (sig_atomic_t)seq_len;
    g_exit_notice_len = (sig_atomic_t)notice_len;
    pthread_mutex_unlock(&g_tty_lock);
    return 0;
}

int borg_tty_size(BorgFd fd, uint32_t *out_cols, uint32_t *out_rows, uint32_t *out_px_w,
                  uint32_t *out_px_h) {
    struct winsize ws;
    if (ioctl(FD(fd), TIOCGWINSZ, &ws)) return neg_errno();
    if (out_cols) *out_cols = ws.ws_col;
    if (out_rows) *out_rows = ws.ws_row;
    if (out_px_w) *out_px_w = ws.ws_xpixel;
    if (out_px_h) *out_px_h = ws.ws_ypixel;
    return 0;
}

static pthread_once_t g_winch_once = PTHREAD_ONCE_INIT;
static int g_winch_pipe[2] = {-1, -1};
static int g_winch_err;
static struct sigaction g_winch_old;

static void winch_handler(int sig, siginfo_t *info, void *ctx) {
    int saved_errno = errno;
    char b = 'W';
    /* A full pipe already guarantees a pending wakeup. */
    ssize_t r = write(g_winch_pipe[1], &b, 1);
    (void)r;
    if (g_winch_old.sa_flags & SA_SIGINFO) {
        if (g_winch_old.sa_sigaction) g_winch_old.sa_sigaction(sig, info, ctx);
    } else if (g_winch_old.sa_handler != SIG_DFL && g_winch_old.sa_handler != SIG_IGN) {
        g_winch_old.sa_handler(sig);
    }
    errno = saved_errno;
}

static void winch_init(void) {
    int p[2];
    int rc = pipe_cloexec(p);
    if (!rc) rc = set_nonblock(p[0], 1);
    if (!rc) rc = set_nonblock(p[1], 1);
    if (rc) { g_winch_err = rc; return; }
    g_winch_pipe[0] = p[0];
    g_winch_pipe[1] = p[1];
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_sigaction = winch_handler;
    sa.sa_flags = SA_SIGINFO | SA_RESTART;
    sigemptyset(&sa.sa_mask);
    if (sigaction(SIGWINCH, &sa, &g_winch_old)) g_winch_err = neg_errno();
}

int borg_tty_winch_fd(const BorgTty *handle, BorgFd *out_fd) {
    (void)handle;
    if (!out_fd) return -EINVAL;
    pthread_once(&g_winch_once, winch_init);
    if (g_winch_err) return g_winch_err;
    *out_fd = g_winch_pipe[0];
    return 0;
}

int borg_tty_write_all(BorgFd fd, const void *buf, size_t len) {
    const unsigned char *p = buf;
    if (!p && len) return -EINVAL;
    while (len) {
        ssize_t n = write(FD(fd), p, len);
        if (n > 0) {
            p += n;
            len -= (size_t)n;
            continue;
        }
        if (n < 0 && errno == EINTR) continue;
        if (n < 0 && (errno == EAGAIN || errno == EWOULDBLOCK)) {
            struct pollfd pf = {FD(fd), POLLOUT, 0};
            if (poll(&pf, 1, -1) < 0 && errno != EINTR) return neg_errno();
            continue;
        }
        return n < 0 ? neg_errno() : -EIO;
    }
    return 0;
}

int borg_tty_is_tty(BorgFd fd) { return fd >= 0 && fd <= INT_MAX && isatty(FD(fd)) ? 1 : 0; }

/* --------------------------------------------------------------- process */
static uint64_t fnv1a64(const void *data, size_t n) {
    const unsigned char *p = data;
    uint64_t h = 1469598103934665603ull;
    while (n--) { h ^= *p++; h *= 1099511628211ull; }
    return h;
}

static pthread_once_t g_boot_once = PTHREAD_ONCE_INIT;
static uint64_t g_boot_hash;
static int g_boot_err;

static void boot_init(void) {
#if defined(__linux__)
    char buf[128];
    ssize_t n = read_small("/proc/sys/kernel/random/boot_id", buf, sizeof buf);
    if (n < 0) { g_boot_err = (int)n; return; }
    while (n > 0 && (buf[n - 1] == '\n' || buf[n - 1] == ' ')) n--;
    if (n == 0) { g_boot_err = -EIO; return; }
    g_boot_hash = fnv1a64(buf, (size_t)n);
#elif defined(__APPLE__)
    char buf[128];
    size_t len = sizeof buf;
    if (sysctlbyname("kern.bootsessionuuid", buf, &len, NULL, 0) == 0 && len > 1) {
        g_boot_hash = fnv1a64(buf, strnlen(buf, len));
        return;
    }
    struct timeval tv;
    len = sizeof tv;
    if (sysctlbyname("kern.boottime", &tv, &len, NULL, 0)) { g_boot_err = neg_errno(); return; }
    g_boot_hash = fnv1a64(&tv, sizeof tv);
#else
    g_boot_err = -ENOSYS;
#endif
}

static int boot_hash(uint64_t *out) {
    pthread_once(&g_boot_once, boot_init);
    if (g_boot_err) return g_boot_err;
    *out = g_boot_hash;
    return 0;
}

/* Raw start time and run state, zombies included. state: 'Z' for zombies. */
static int proc_stat_raw(uint32_t pid, uint64_t *start, char *state) {
    if (pid == 0 || pid > INT_MAX) return -ESRCH;
#if defined(__linux__)
    char path[64], buf[2048];
    snprintf(path, sizeof path, "/proc/%u/stat", pid);
    ssize_t n = read_small(path, buf, sizeof buf);
    if (n < 0) return n == -ENOENT ? -ESRCH : (int)n;
    /* comm may contain ')' and spaces: fields start after the LAST ')'. */
    char *p = strrchr(buf, ')');
    if (!p || p[1] != ' ' || !p[2]) return -EIO;
    p += 2;
    *state = *p;
    /* Field 3 is the state; starttime is field 22. */
    for (int field = 3; field < 22; field++) {
        p = strchr(p, ' ');
        if (!p) return -EIO;
        p++;
    }
    char *end;
    errno = 0;
    unsigned long long v = strtoull(p, &end, 10);
    if (errno || end == p) return -EIO;
    *start = v;
    return 0;
#elif defined(__APPLE__) && !TARGET_OS_IPHONE
    struct proc_bsdinfo info;
    int n = proc_pidinfo((int)pid, PROC_PIDTBSDINFO, 0, &info, sizeof info);
    if (n != (int)sizeof info) return errno == EPERM ? -EPERM : -ESRCH;
    *state = info.pbi_status == SZOMB ? 'Z' : 'R';
    *start = (uint64_t)info.pbi_start_tvsec * 1000000ull + (uint64_t)info.pbi_start_tvusec;
    return 0;
#else
    (void)start; (void)state;
    return -ENOSYS;
#endif
}

int borg_proc_inspect(uint32_t pid, BorgProcId *out_id) {
    if (!out_id) return -EINVAL;
    uint64_t boot, start;
    char state;
    int rc = boot_hash(&boot);
    if (rc) return rc;
    if ((rc = proc_stat_raw(pid, &start, &state))) return rc;
    if (state == 'Z' || state == 'X') return -ESRCH;
    memset(out_id, 0, sizeof *out_id);
    out_id->pid = pid;
    out_id->start_ticks = start;
    out_id->boot_hash = boot;
    return 0;
}

int borg_proc_self_id(BorgProcId *out_id) { return borg_proc_inspect((uint32_t)getpid(), out_id); }

int borg_proc_verify_alive(const BorgProcId *id) {
    if (!id) return -EINVAL;
    BorgProcId now;
    uint64_t boot;
    int rc = boot_hash(&boot);
    if (rc) return rc;
    if (boot != id->boot_hash) return 0;
    rc = borg_proc_inspect(id->pid, &now);
    if (rc == -ESRCH) return 0;
    if (rc) return rc;
    return now.start_ticks == id->start_ticks ? 1 : 0;
}

#if defined(__linux__)
/* A shell can create more process groups (notably through GNU timeout). The
 * caller keeps our direct child unreaped until escalation, so its session ID
 * stays reserved even if the shell exits on TERM. Never follow a new session. */
int borg_proc_signal_subjobs(const BorgProcId *id, int sig) {
    if (!id || id->pid <= 1 || id->pid > INT_MAX || (sig != SIGTERM && sig != SIGKILL))
        return -EINVAL;
#if defined(SYS_pidfd_open) && defined(SYS_pidfd_send_signal)
    pid_t sid = (pid_t)id->pid;
    siginfo_t info;
    if (waitid(P_PID, id->pid, &info, WEXITED | WNOHANG | WNOWAIT)) return neg_errno();
    uint64_t boot, start;
    char state;
    if (boot_hash(&boot) || boot != id->boot_hash ||
        proc_stat_raw(id->pid, &start, &state) || start != id->start_ticks) return -ESRCH;
    if (getsid(sid) != sid || sid == getsid(0)) return -EPERM;
    DIR *dir = opendir("/proc");
    if (!dir) return neg_errno();
    int sent = 0;
    struct dirent *entry;
    while ((entry = readdir(dir))) {
        char *end;
        long n = strtol(entry->d_name, &end, 10);
        if (*end || n <= 1 || n > INT_MAX || n == sid) continue;
        pid_t pid = (pid_t)n;
        if (getsid(pid) != sid || getpgid(pid) == sid) continue;
        /* Recheck membership after pinning: never signal a reused numeric PID. */
        int fd = (int)syscall(SYS_pidfd_open, pid, 0);
        if (fd < 0) continue;
        if (getsid(pid) == sid && getpgid(pid) != sid &&
            syscall(SYS_pidfd_send_signal, fd, sig, NULL, 0) == 0) sent++;
        close(fd);
    }
    closedir(dir);
    return sent;
#else
    return -ENOTSUP;
#endif
}
#endif

static int allowed_group_signal(int sig) {
    return sig == SIGINT || sig == SIGTERM || sig == SIGKILL || sig == SIGHUP || sig == SIGQUIT ||
           sig == SIGCONT || sig == SIGSTOP;
}

int borg_proc_signal_group(const BorgProcId *id, int64_t pgid, int sig) {
    if (!id || !allowed_group_signal(sig)) return -EINVAL;
    if (pgid <= 1 || pgid > INT_MAX) return -EINVAL;
    if ((pid_t)pgid == getpgrp()) return -EPERM; /* never our own group */
    int pidfd = -1;
#if defined(__linux__) && defined(SYS_pidfd_open)
    /* Pin the leader first so the re-verification below names the same task. */
    pidfd = (int)syscall(SYS_pidfd_open, (pid_t)id->pid, 0);
    if (pidfd < 0 && errno == ESRCH) return -ESRCH;
#endif
    int rc = borg_proc_verify_alive(id);
    if (rc != 1) { rc = rc == 0 ? -ESRCH : rc; goto out; }
    pid_t g = getpgid((pid_t)id->pid);
    if (g < 0) { rc = errno == ESRCH ? -ESRCH : neg_errno(); goto out; }
    if (g != (pid_t)pgid) { rc = -EPERM; goto out; }
    if (pidfd >= 0) {
        struct pollfd pf = {pidfd, POLLIN, 0};
        if (poll(&pf, 1, 0) > 0) { rc = -ESRCH; goto out; } /* exited meanwhile */
    }
    rc = kill(-(pid_t)pgid, sig) ? neg_errno() : 0;
out:
    if (pidfd >= 0) close(pidfd);
    return rc;
}

int borg_proc_try_wait(const BorgProcId *id, BorgExitStatus *out_status) {
    if (!id || !out_status || id->pid == 0 || id->pid > INT_MAX) return -EINVAL;
    uint64_t boot, start;
    char state;
    int rc = boot_hash(&boot);
    if (rc) return rc;
    if (boot != id->boot_hash) return -ESRCH;
    /* An unreaped child (zombie included) keeps its pid, so a start-time
     * mismatch means `id` names something we must not reap. */
    if (proc_stat_raw(id->pid, &start, &state) == 0 && start != id->start_ticks) return -ESRCH;
    int status;
    pid_t r;
    do r = waitpid((pid_t)id->pid, &status, WNOHANG);
    while (r < 0 && errno == EINTR);
    if (r < 0) return neg_errno();
    if (r == 0) {
        out_status->state = BORG_PROC_RUNNING;
        out_status->code = 0;
    } else if (WIFEXITED(status)) {
        out_status->state = BORG_PROC_EXITED;
        out_status->code = WEXITSTATUS(status);
    } else if (WIFSIGNALED(status)) {
        out_status->state = BORG_PROC_SIGNALED;
        out_status->code = WTERMSIG(status);
    } else {
        out_status->state = BORG_PROC_RUNNING;
        out_status->code = 0;
    }
    return 0;
}

int64_t borg_proc_rss_bytes(const BorgProcId *id) {
    if (!id) return -EINVAL;
    int alive = borg_proc_verify_alive(id);
    if (alive != 1) return alive == 0 ? -ESRCH : alive;
    int64_t bytes;
#if defined(__linux__)
    char path[64], buf[256];
    snprintf(path, sizeof path, "/proc/%u/statm", id->pid);
    ssize_t n = read_small(path, buf, sizeof buf);
    if (n < 0) return n == -ENOENT ? -ESRCH : n;
    unsigned long long size, resident;
    if (sscanf(buf, "%llu %llu", &size, &resident) != 2) return -EIO;
    long page = sysconf(_SC_PAGESIZE);
    bytes = (int64_t)(resident * (unsigned long long)(page > 0 ? page : 4096));
#elif defined(__APPLE__) && !TARGET_OS_IPHONE
    struct proc_taskinfo ti;
    if (proc_pidinfo((int)id->pid, PROC_PIDTASKINFO, 0, &ti, sizeof ti) != (int)sizeof ti)
        return errno == EPERM ? -EPERM : -ESRCH;
    bytes = (int64_t)ti.pti_resident_size;
#else
    return -ENOSYS;
#endif
    /* The pid could have been recycled while we read it. */
    alive = borg_proc_verify_alive(id);
    if (alive != 1) return alive == 0 ? -ESRCH : alive;
    return bytes;
}

/* Resolves `file` against PATH like execvp, before fork (no malloc after). */
static char *resolve_exe(const char *file) {
    if (strchr(file, '/')) return strdup(file);
    const char *path = getenv("PATH");
    if (!path || !*path) path = "/usr/local/bin:/usr/bin:/bin";
    size_t fl = strlen(file);
    while (*path) {
        const char *colon = strchr(path, ':');
        size_t dl = colon ? (size_t)(colon - path) : strlen(path);
        char *cand = malloc(dl + fl + 3);
        if (!cand) return NULL;
        if (dl == 0) memcpy(cand, ".", (dl = 1));
        else memcpy(cand, path, dl);
        cand[dl] = '/';
        memcpy(cand + dl + 1, file, fl + 1);
        struct stat st;
        if (stat(cand, &st) == 0 && S_ISREG(st.st_mode) && access(cand, X_OK) == 0) return cand;
        free(cand);
        if (!colon) break;
        path = colon + 1;
    }
    errno = ENOENT;
    return NULL;
}

static void child_fail(int errfd, int stage_errno) {
    int e = stage_errno ? stage_errno : EIO;
    ssize_t r;
    do r = write(errfd, &e, sizeof e);
    while (r < 0 && errno == EINTR);
    _exit(127);
}

static int clamp_rlimit(int resource, uint64_t want) {
    struct rlimit cur;
    if (getrlimit(resource, &cur)) return errno;
    rlim_t v = (rlim_t)want;
    if (cur.rlim_max != RLIM_INFINITY && v > cur.rlim_max) v = cur.rlim_max;
    struct rlimit nl = {v, v};
    return setrlimit(resource, &nl) ? errno : 0;
}

/* Runs in the forked child: async-signal-safe calls only. */
static void child_exec(const char *exe, const BorgSpawnOpts *o, char *const *envp, const int src[3],
                       int errfd, pid_t parent) {
    for (int s = 1; s < NSIG; s++) {
        if (s == SIGKILL || s == SIGSTOP) continue;
        struct sigaction dfl;
        memset(&dfl, 0, sizeof dfl);
        dfl.sa_handler = SIG_DFL;
        (void)sigaction(s, &dfl, NULL);
    }
    if (o->flags & BORG_SPAWN_NEW_SESSION) {
        if (setsid() < 0) child_fail(errfd, errno);
    } else if (setpgid(0, 0)) {
        child_fail(errfd, errno);
    }
#if defined(__linux__)
    if (o->flags & BORG_SPAWN_PDEATHSIG) {
        if (prctl(PR_SET_PDEATHSIG, SIGTERM)) child_fail(errfd, errno);
        if (getppid() != parent) _exit(127); /* parent already gone */
    }
#else
    (void)parent;
#endif
    int e;
    if (o->rlimit_as_bytes && (e = clamp_rlimit(RLIMIT_AS, o->rlimit_as_bytes))) child_fail(errfd, e);
    if (o->rlimit_nofile && (e = clamp_rlimit(RLIMIT_NOFILE, o->rlimit_nofile))) child_fail(errfd, e);
    if (o->cwd && chdir(o->cwd)) child_fail(errfd, errno);
    /* Lift sources above 2 first so dup2 into 0..2 can't clobber another. */
    int hi[3];
    for (int i = 0; i < 3; i++) {
        hi[i] = -1;
        if (src[i] >= 0 && (hi[i] = fcntl(src[i], F_DUPFD_CLOEXEC, 3)) < 0) child_fail(errfd, errno);
    }
    for (int i = 0; i < 3; i++)
        if (hi[i] >= 0 && dup2(hi[i], i) < 0) child_fail(errfd, errno);
#if defined(__linux__) && defined(SYS_close_range)
    /* Belt and braces against descriptors leaked without CLOEXEC. */
    (void)syscall(SYS_close_range, 3u, ~0u, 4u /* CLOSE_RANGE_CLOEXEC */);
#endif
    sigset_t none;
    sigemptyset(&none);
    sigprocmask(SIG_SETMASK, &none, NULL);
    execve(exe, (char *const *)o->argv, envp);
    child_fail(errfd, errno);
}

int borg_proc_spawn(const BorgSpawnOpts *opts, BorgProc *out_proc) {
    if (!opts || !out_proc || !opts->path || !opts->argv || !opts->argv[0]) return -EINVAL;
    const uint32_t modes[3] = {opts->stdin_mode, opts->stdout_mode, opts->stderr_mode};
    for (int i = 0; i < 3; i++)
        if (modes[i] > BORG_STDIO_NULL) return -EINVAL;
    if (opts->flags & ~(uint32_t)(BORG_SPAWN_NEW_SESSION | BORG_SPAWN_PDEATHSIG)) return -EINVAL;
#if !defined(__linux__)
    if (opts->flags & BORG_SPAWN_PDEATHSIG) return -ENOTSUP;
#endif
    char *exe = resolve_exe(opts->path);
    if (!exe) return neg_errno();
    int pipes[3][2] = {{-1, -1}, {-1, -1}, {-1, -1}};
    int src[3] = {-1, -1, -1}, devnull = -1, errp[2] = {-1, -1}, rc = 0;
    for (int i = 0; i < 3; i++) {
        if (modes[i] == BORG_STDIO_PIPE) {
            if ((rc = pipe_cloexec(pipes[i]))) goto fail;
            src[i] = i == 0 ? pipes[i][0] : pipes[i][1];
        } else if (modes[i] == BORG_STDIO_NULL) {
            if (devnull < 0 && (devnull = open("/dev/null", O_RDWR | O_CLOEXEC)) < 0) {
                rc = neg_errno();
                goto fail;
            }
            src[i] = devnull;
        }
    }
    if ((rc = pipe_cloexec(errp))) goto fail;
    char *const *envp = opts->envp ? (char *const *)opts->envp : environ;
    pid_t parent = getpid();
    sigset_t all, old;
    sigfillset(&all);
    pthread_sigmask(SIG_SETMASK, &all, &old);
    pid_t pid = fork();
    if (pid == 0) child_exec(exe, opts, envp, src, errp[1], parent);
    int fork_errno = errno;
    pthread_sigmask(SIG_SETMASK, &old, NULL);
    if (pid < 0) { rc = -fork_errno; goto fail; }
    close(errp[1]);
    errp[1] = -1;
    int child_errno = 0;
    ssize_t n;
    do n = read(errp[0], &child_errno, sizeof child_errno);
    while (n < 0 && errno == EINTR);
    if (n == (ssize_t)sizeof child_errno) {
        int st;
        while (waitpid(pid, &st, 0) < 0 && errno == EINTR) {}
        rc = -child_errno;
        goto fail;
    }
    uint64_t start = 0, boot = 0;
    char state;
    if ((rc = boot_hash(&boot)) || (rc = proc_stat_raw((uint32_t)pid, &start, &state))) {
        kill(pid, SIGKILL);
        int st;
        while (waitpid(pid, &st, 0) < 0 && errno == EINTR) {}
        goto fail;
    }
    for (int i = 0; i < 3; i++) {
        if (modes[i] != BORG_STDIO_PIPE) continue;
        int child_end = i == 0 ? 0 : 1;
        close(pipes[i][child_end]);
        pipes[i][child_end] = -1;
        (void)set_nonblock(pipes[i][!child_end], 1);
    }
    out_proc->id.pid = (uint32_t)pid;
    out_proc->id.start_ticks = start;
    out_proc->id.boot_hash = boot;
    out_proc->pgid = pid;
    out_proc->stdin_fd = modes[0] == BORG_STDIO_PIPE ? pipes[0][1] : BORG_FD_INVALID;
    out_proc->stdout_fd = modes[1] == BORG_STDIO_PIPE ? pipes[1][0] : BORG_FD_INVALID;
    out_proc->stderr_fd = modes[2] == BORG_STDIO_PIPE ? pipes[2][0] : BORG_FD_INVALID;
    close(errp[0]);
    if (devnull >= 0) close(devnull);
    free(exe);
    return 0;
fail:
    for (int i = 0; i < 3; i++)
        for (int j = 0; j < 2; j++)
            if (pipes[i][j] >= 0) close(pipes[i][j]);
    if (errp[0] >= 0) close(errp[0]);
    if (errp[1] >= 0) close(errp[1]);
    if (devnull >= 0) close(devnull);
    free(exe);
    return rc;
}

/* ------------------------------------------------------------------- ipc */
static int unix_addr(const char *path, struct sockaddr_un *sa, socklen_t *len) {
    if (!path || !*path) return -EINVAL;
    size_t n = strlen(path);
    if (n >= sizeof sa->sun_path) return -ENAMETOOLONG;
    memset(sa, 0, sizeof *sa);
    sa->sun_family = AF_UNIX;
    memcpy(sa->sun_path, path, n + 1);
    *len = (socklen_t)(offsetof(struct sockaddr_un, sun_path) + n + 1);
    return 0;
}

static int flock_retry(int fd, int op) {
    while (flock(fd, op)) {
        if (errno != EINTR) return errno == EWOULDBLOCK ? -EWOULDBLOCK : neg_errno();
    }
    return 0;
}

/* Connect probe: 1 live listener, 0 refused (stale), <0 other error. */
static int unix_probe(const struct sockaddr_un *sa, socklen_t len) {
    int fd = socket_cloexec(0);
    if (fd < 0) return fd;
    int rc;
    do rc = connect(fd, (const struct sockaddr *)sa, len);
    while (rc && errno == EINTR);
    int e = rc ? errno : 0;
    close(fd);
    if (!rc) return 1;
    if (e == ECONNREFUSED) return 0;
    if (e == ENOENT) return 0;
    if (e == EAGAIN) return 1; /* Linux: backlog full means someone listens */
    return -e;
}

int borg_ipc_listen(const char *path, BorgFd *out_fd) {
    if (!out_fd) return -EINVAL;
    struct sockaddr_un sa;
    socklen_t salen;
    int rc = unix_addr(path, &sa, &salen);
    if (rc) return rc;
    char *lock_path = str_concat(path, ".lock");
    if (!lock_path) return -ENOMEM;
    int lock = open(lock_path, O_RDWR | O_CREAT | O_CLOEXEC | O_NOFOLLOW, 0600);
    free(lock_path);
    if (lock < 0) return neg_errno();
    int fd = -1;
    if ((rc = flock_retry(lock, LOCK_EX))) goto out;
    struct stat st;
    if (lstat(path, &st) == 0) {
        if (!S_ISSOCK(st.st_mode)) { rc = -EEXIST; goto out; }
        if (st.st_uid != geteuid()) { rc = -EPERM; goto out; }
        int live = unix_probe(&sa, salen);
        if (live < 0) { rc = live; goto out; }
        if (live) { rc = -EADDRINUSE; goto out; }
        if (unlink(path) && errno != ENOENT) { rc = neg_errno(); goto out; }
    } else if (errno != ENOENT) {
        rc = neg_errno();
        goto out;
    }
    if ((fd = socket_cloexec(1)) < 0) { rc = fd; goto out; }
    (void)fchmod(fd, 0600); /* Linux creates the inode from the socket's mode */
    if (bind(fd, (struct sockaddr *)&sa, salen)) { rc = neg_errno(); goto out; }
    if (chmod(path, 0600) || listen(fd, 128)) {
        rc = neg_errno();
        unlink(path);
        goto out;
    }
    *out_fd = fd;
    fd = -1;
out:
    if (fd >= 0) close(fd);
    close(lock); /* releases the startup lock */
    return rc;
}

int borg_ipc_accept(BorgFd listen_fd, BorgFd *out_client_fd, uint32_t *out_peer_uid,
                    uint32_t *out_peer_pid) {
    if (!out_client_fd) return -EINVAL;
    int c;
    for (;;) {
#if defined(__linux__)
        c = accept4(FD(listen_fd), NULL, NULL, SOCK_NONBLOCK | SOCK_CLOEXEC);
#else
        c = accept(FD(listen_fd), NULL, NULL);
#endif
        if (c >= 0) break;
        if (errno == EINTR) continue;
        if (errno == EWOULDBLOCK) return -EAGAIN;
        return neg_errno();
    }
    int rc = 0;
    uid_t uid;
    pid_t pid = 0;
#if defined(__linux__)
    struct ucred cred;
    socklen_t cl = sizeof cred;
    if (getsockopt(c, SOL_SOCKET, SO_PEERCRED, &cred, &cl)) { rc = neg_errno(); goto fail; }
    uid = cred.uid;
    pid = cred.pid;
#else
    gid_t gid;
    if ((rc = set_cloexec(c)) || (rc = set_nonblock(c, 1))) goto fail;
    int on = 1;
    (void)setsockopt(c, SOL_SOCKET, SO_NOSIGPIPE, &on, sizeof on);
    if (getpeereid(c, &uid, &gid)) { rc = neg_errno(); goto fail; }
#  if defined(LOCAL_PEERPID)
    socklen_t pl = sizeof pid;
    if (getsockopt(c, SOL_LOCAL, LOCAL_PEERPID, &pid, &pl)) pid = 0;
#  endif
#endif
    if (uid != geteuid()) { rc = -EPERM; goto fail; }
    *out_client_fd = c;
    if (out_peer_uid) *out_peer_uid = (uint32_t)uid;
    if (out_peer_pid) *out_peer_pid = (uint32_t)pid;
    return 0;
fail:
    close(c);
    return rc;
}

int borg_ipc_accept_wait_handle(BorgFd listen_fd, BorgFd *out_handle) {
    if (!out_handle || listen_fd < 0) return -EINVAL;
    *out_handle = listen_fd;
    return 0;
}

int borg_ipc_close_listener(BorgFd listen_fd) { return borg_fd_close(listen_fd); }

int borg_ipc_connect(const char *path, BorgFd *out_fd) {
    if (!out_fd) return -EINVAL;
    struct sockaddr_un sa;
    socklen_t salen;
    int rc = unix_addr(path, &sa, &salen);
    if (rc) return rc;
    int fd = socket_cloexec(0);
    if (fd < 0) return fd;
    if (connect(fd, (struct sockaddr *)&sa, salen)) {
        if (errno != EINTR) { rc = neg_errno(); goto fail; }
        /* Interrupted: the connect continues asynchronously. */
        struct pollfd pf = {fd, POLLOUT, 0};
        while (poll(&pf, 1, -1) < 0)
            if (errno != EINTR) { rc = neg_errno(); goto fail; }
        int err = 0;
        socklen_t el = sizeof err;
        if (getsockopt(fd, SOL_SOCKET, SO_ERROR, &err, &el)) { rc = neg_errno(); goto fail; }
        if (err) { rc = -err; goto fail; }
    }
    if ((rc = set_nonblock(fd, 1))) goto fail;
    *out_fd = fd;
    return 0;
fail:
    close(fd);
    return rc;
}

int borg_ipc_set_nonblocking(BorgFd fd, int enabled) {
    if (fd < 0 || fd > INT_MAX) return -EBADF;
    return set_nonblock(FD(fd), enabled != 0);
}

/* -------------------------------------------------------------------- fs */
static int write_full(int fd, const void *data, size_t len) {
    const unsigned char *p = data;
    while (len) {
        ssize_t n = write(fd, p, len);
        if (n < 0) {
            if (errno == EINTR) continue;
            return neg_errno();
        }
        p += n;
        len -= (size_t)n;
    }
    return 0;
}

static int data_sync(int fd) {
#if defined(__APPLE__)
    /* fsync on macOS doesn't flush the drive cache; F_FULLFSYNC does. */
    if (fcntl(fd, F_FULLFSYNC) == 0) return 0;
    return fsync(fd) ? neg_errno() : 0;
#else
    return fdatasync(fd) ? neg_errno() : 0;
#endif
}

static int fsync_parent(const char *path) {
    const char *slash = strrchr(path, '/');
    char *dir;
    if (!slash) dir = strdup(".");
    else if (slash == path) dir = strdup("/");
    else dir = strndup(path, (size_t)(slash - path));
    if (!dir) return -ENOMEM;
    int fd = open(dir, O_RDONLY | O_DIRECTORY | O_CLOEXEC);
    free(dir);
    if (fd < 0) return neg_errno();
    int rc = fsync(fd) && errno != EINVAL && errno != ENOTSUP ? neg_errno() : 0;
    close(fd);
    return rc;
}

int borg_fs_write_atomic(const char *path, const void *data, size_t len, uint32_t mode) {
    if (!path || !*path || (!data && len)) return -EINVAL;
    uint64_t r;
    int rc = borg_csprng(&r, sizeof r);
    if (rc) return rc;
    size_t tl = strlen(path) + 64;
    char *tmp = malloc(tl);
    if (!tmp) return -ENOMEM;
    snprintf(tmp, tl, "%s.tmp.%ld.%016llx", path, (long)getpid(), (unsigned long long)r);
    mode_t m = (mode_t)(mode & 07777);
    int fd = open(tmp, O_WRONLY | O_CREAT | O_EXCL | O_CLOEXEC | O_NOFOLLOW, m);
    if (fd < 0) { rc = neg_errno(); free(tmp); return rc; }
    if (fchmod(fd, m) || (rc = write_full(fd, data, len)) || (rc = data_sync(fd))) {
        if (!rc) rc = neg_errno();
        close(fd);
        goto fail;
    }
    if (close(fd)) { rc = neg_errno(); goto fail; }
    if (rename(tmp, path)) { rc = neg_errno(); goto fail; }
    free(tmp);
    return fsync_parent(path);
fail:
    unlink(tmp);
    free(tmp);
    return rc;
}

int borg_fs_flock_open(const char *path, BorgFd *out_fd) {
    if (!path || !out_fd) return -EINVAL;
    int fd = open(path, O_RDWR | O_CREAT | O_CLOEXEC | O_NOFOLLOW, 0600);
    if (fd < 0) return neg_errno();
    *out_fd = fd;
    return 0;
}

int borg_fs_flock_try(BorgFd fd) { return flock_retry(FD(fd), LOCK_EX | LOCK_NB); }

int borg_fs_flock_unlock(BorgFd fd) { return flock_retry(FD(fd), LOCK_UN); }

int borg_fs_mkdir_p(const char *path, uint32_t mode) {
    if (!path || !*path) return -EINVAL;
    char *p = strdup(path);
    if (!p) return -ENOMEM;
    int rc = 0;
    size_t n = strlen(p);
    for (size_t i = 1; i <= n && !rc; i++) {
        if (p[i] != '/' && p[i] != 0) continue;
        if (p[i - 1] == '/') continue; /* repeated separator */
        char c = p[i];
        p[i] = 0;
        if (mkdir(p, (mode_t)(mode & 07777))) {
            struct stat st;
            if (errno != EEXIST) rc = neg_errno();
            else if (stat(p, &st)) rc = neg_errno();
            else if (!S_ISDIR(st.st_mode)) rc = -ENOTDIR;
        }
        p[i] = c;
    }
    free(p);
    return rc;
}

/* -------------------------------------------------------------- keychain */
static int kc_check_names(const char *service, const char *account) {
    return service && account && *service && *account ? 0 : -EINVAL;
}

#if defined(__APPLE__)
static int kc_status(OSStatus st) {
    switch (st) {
    case errSecSuccess: return 0;
    case errSecItemNotFound: return -ENOENT;
    case errSecAuthFailed:
    case errSecInteractionNotAllowed:
    case errSecUserCanceled: return -EACCES;
    case errSecDuplicateItem: return -EEXIST;
    default: return -EIO;
    }
}

static CFMutableDictionaryRef kc_query(const char *service, const char *account) {
    CFMutableDictionaryRef q = CFDictionaryCreateMutable(NULL, 0, &kCFTypeDictionaryKeyCallBacks,
                                                         &kCFTypeDictionaryValueCallBacks);
    CFStringRef s = CFStringCreateWithCString(NULL, service, kCFStringEncodingUTF8);
    CFStringRef a = CFStringCreateWithCString(NULL, account, kCFStringEncodingUTF8);
    if (!q || !s || !a) {
        if (q) CFRelease(q);
        if (s) CFRelease(s);
        if (a) CFRelease(a);
        return NULL;
    }
    CFDictionarySetValue(q, kSecClass, kSecClassGenericPassword);
    CFDictionarySetValue(q, kSecAttrService, s);
    CFDictionarySetValue(q, kSecAttrAccount, a);
    CFRelease(s);
    CFRelease(a);
    return q;
}

int borg_keychain_set(const char *service, const char *account, const void *secret,
                      size_t secret_len) {
    int rc = kc_check_names(service, account);
    if (rc) return rc;
    if (!secret && secret_len) return -EINVAL;
    if (secret_len > LONG_MAX) return -E2BIG;
    CFMutableDictionaryRef q = kc_query(service, account);
    if (!q) return -ENOMEM;
    CFDataRef data = CFDataCreate(NULL, secret, (CFIndex)secret_len);
    CFMutableDictionaryRef upd = CFDictionaryCreateMutable(NULL, 0, &kCFTypeDictionaryKeyCallBacks,
                                                           &kCFTypeDictionaryValueCallBacks);
    if (!data || !upd) { rc = -ENOMEM; goto out; }
    CFDictionarySetValue(upd, kSecValueData, data);
    OSStatus st = SecItemUpdate(q, upd);
    if (st == errSecItemNotFound) {
        CFDictionarySetValue(q, kSecValueData, data);
        CFDictionarySetValue(q, kSecAttrAccessible, kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly);
        st = SecItemAdd(q, NULL);
    }
    rc = kc_status(st);
out:
    if (data) CFRelease(data);
    if (upd) CFRelease(upd);
    CFRelease(q);
    return rc;
}

int borg_keychain_get(const char *service, const char *account, void *out_buf, size_t out_cap,
                      size_t *out_len) {
    int rc = kc_check_names(service, account);
    if (rc) return rc;
    if (!out_len || (!out_buf && out_cap)) return -EINVAL;
    CFMutableDictionaryRef q = kc_query(service, account);
    if (!q) return -ENOMEM;
    CFDictionarySetValue(q, kSecReturnData, kCFBooleanTrue);
    CFDictionarySetValue(q, kSecMatchLimit, kSecMatchLimitOne);
    CFTypeRef res = NULL;
    rc = kc_status(SecItemCopyMatching(q, &res));
    CFRelease(q);
    if (rc) return rc;
    if (!res || CFGetTypeID(res) != CFDataGetTypeID()) {
        if (res) CFRelease(res);
        return -EIO;
    }
    size_t n = (size_t)CFDataGetLength((CFDataRef)res);
    *out_len = n;
    if (n > out_cap) rc = -ERANGE;
    else if (n) memcpy(out_buf, CFDataGetBytePtr((CFDataRef)res), n);
    CFRelease(res);
    return rc;
}

int borg_keychain_delete(const char *service, const char *account) {
    int rc = kc_check_names(service, account);
    if (rc) return rc;
    CFMutableDictionaryRef q = kc_query(service, account);
    if (!q) return -ENOMEM;
    rc = kc_status(SecItemDelete(q));
    CFRelease(q);
    return rc;
}

#else /* OpenSSL AES-256-GCM file store */

#define KC_MAGIC "BORGKC01"
#define KC_SALT 16
#define KC_NONCE 12
#define KC_TAG 16
#define KC_HDR (8 + KC_SALT + KC_NONCE)
#define KC_MAX_FILE (64u << 20)

typedef struct {
    char *file;
    int lock;
} KcStore;

static void kc_close(KcStore *s) {
    if (s->lock >= 0) close(s->lock);
    free(s->file);
}

static int kc_open(KcStore *s, int exclusive) {
    s->file = NULL;
    s->lock = -1;
    const char *xdg = getenv("XDG_DATA_HOME");
    char *base;
    if (xdg && xdg[0] == '/') {
        base = strdup(xdg);
    } else {
        const char *home = getenv("HOME");
        if (!home || home[0] != '/') return -ENOENT;
        base = str_concat(home, "/.local/share");
    }
    if (!base) return -ENOMEM;
    char *dir = str_concat(base, "/borg");
    free(base);
    if (!dir) return -ENOMEM;
    int rc = borg_fs_mkdir_p(dir, 0700);
    char *lock = rc ? NULL : str_concat(dir, "/keychain.lock");
    s->file = rc ? NULL : str_concat(dir, "/keychain.enc");
    free(dir);
    if (rc) return rc;
    if (!lock || !s->file) { free(lock); kc_close(s); return -ENOMEM; }
    s->lock = open(lock, O_RDWR | O_CREAT | O_CLOEXEC | O_NOFOLLOW, 0600);
    free(lock);
    if (s->lock < 0) { rc = neg_errno(); kc_close(s); return rc; }
    if ((rc = flock_retry(s->lock, exclusive ? LOCK_EX : LOCK_SH))) { kc_close(s); return rc; }
    return 0;
}

/* HKDF-SHA256(ikm = machine-id || "\0uid:" || uid, salt, info). */
static int kc_derive(const unsigned char *salt, unsigned char key[32]) {
    char mid[256];
    ssize_t n = read_small("/etc/machine-id", mid, sizeof mid);
    if (n <= 0) n = read_small("/var/lib/dbus/machine-id", mid, sizeof mid);
    if (n < 0) return (int)n;
    while (n > 0 && (mid[n - 1] == '\n' || mid[n - 1] == ' ')) n--;
    if (n == 0) return -ENOENT;
    char ikm[320];
    int il = snprintf(ikm, sizeof ikm, "%.*s%cuid:%lu", (int)n, mid, 0, (unsigned long)geteuid());
    if (il < 0 || (size_t)il >= sizeof ikm) return -EIO;
    int rc = -EIO;
    EVP_KDF *kdf = EVP_KDF_fetch(NULL, "HKDF", NULL);
    EVP_KDF_CTX *ctx = kdf ? EVP_KDF_CTX_new(kdf) : NULL;
    if (ctx) {
        char digest[] = "SHA256";
        char info[] = "borg-keychain-v1";
        OSSL_PARAM params[] = {
            OSSL_PARAM_construct_utf8_string(OSSL_KDF_PARAM_DIGEST, digest, 0),
            OSSL_PARAM_construct_octet_string(OSSL_KDF_PARAM_KEY, ikm, (size_t)il),
            OSSL_PARAM_construct_octet_string(OSSL_KDF_PARAM_SALT, (void *)salt, KC_SALT),
            OSSL_PARAM_construct_octet_string(OSSL_KDF_PARAM_INFO, info, sizeof info - 1),
            OSSL_PARAM_construct_end(),
        };
        if (EVP_KDF_derive(ctx, key, 32, params) == 1) rc = 0;
    }
    EVP_KDF_CTX_free(ctx);
    EVP_KDF_free(kdf);
    OPENSSL_cleanse(ikm, sizeof ikm);
    return rc;
}

/* in: blob of len; out: malloc'd plaintext. */
static int kc_decrypt(const unsigned char *blob, size_t len, unsigned char **out, size_t *out_len) {
    if (len < KC_HDR + KC_TAG || memcmp(blob, KC_MAGIC, 8)) return -EBADMSG;
    unsigned char key[32];
    int rc = kc_derive(blob + 8, key);
    if (rc) return rc;
    size_t ct_len = len - KC_HDR - KC_TAG;
    unsigned char *pt = malloc(ct_len ? ct_len : 1);
    EVP_CIPHER_CTX *c = EVP_CIPHER_CTX_new();
    int l1 = 0, l2 = 0;
    rc = -EBADMSG;
    if (pt && c && EVP_DecryptInit_ex(c, EVP_aes_256_gcm(), NULL, key, blob + 8 + KC_SALT) == 1 &&
        EVP_DecryptUpdate(c, NULL, &l1, blob, KC_HDR) == 1 &&
        EVP_DecryptUpdate(c, pt, &l1, blob + KC_HDR, (int)ct_len) == 1 &&
        EVP_CIPHER_CTX_ctrl(c, EVP_CTRL_GCM_SET_TAG, KC_TAG, (void *)(blob + len - KC_TAG)) == 1 &&
        EVP_DecryptFinal_ex(c, pt + l1, &l2) == 1) {
        *out = pt;
        *out_len = (size_t)(l1 + l2);
        pt = NULL;
        rc = 0;
    } else if (!pt || !c) {
        rc = -ENOMEM;
    }
    EVP_CIPHER_CTX_free(c);
    kc_free(pt, ct_len);
    OPENSSL_cleanse(key, sizeof key);
    return rc;
}

static int kc_encrypt(const unsigned char *pt, size_t len, unsigned char **out, size_t *out_len) {
    if (len > (size_t)INT_MAX - KC_HDR - KC_TAG) return -E2BIG;
    size_t total = KC_HDR + len + KC_TAG;
    unsigned char *blob = malloc(total);
    if (!blob) return -ENOMEM;
    memcpy(blob, KC_MAGIC, 8);
    int rc = borg_csprng(blob + 8, KC_SALT + KC_NONCE);
    unsigned char key[32];
    if (rc || (rc = kc_derive(blob + 8, key))) { free(blob); return rc; }
    EVP_CIPHER_CTX *c = EVP_CIPHER_CTX_new();
    int l1 = 0, l2 = 0;
    rc = -EIO;
    if (c && EVP_EncryptInit_ex(c, EVP_aes_256_gcm(), NULL, key, blob + 8 + KC_SALT) == 1 &&
        EVP_EncryptUpdate(c, NULL, &l1, blob, KC_HDR) == 1 &&
        EVP_EncryptUpdate(c, blob + KC_HDR, &l1, pt, (int)len) == 1 &&
        EVP_EncryptFinal_ex(c, blob + KC_HDR + l1, &l2) == 1 &&
        EVP_CIPHER_CTX_ctrl(c, EVP_CTRL_GCM_GET_TAG, KC_TAG, blob + KC_HDR + len) == 1) {
        *out = blob;
        *out_len = total;
        blob = NULL;
        rc = 0;
    }
    EVP_CIPHER_CTX_free(c);
    free(blob);
    OPENSSL_cleanse(key, sizeof key);
    return rc;
}

/* Loads and decrypts the store; a missing file is an empty store. */
static int kc_load(const KcStore *s, unsigned char **pt, size_t *pt_len) {
    *pt = NULL;
    *pt_len = 0;
    int fd = open(s->file, O_RDONLY | O_CLOEXEC | O_NOFOLLOW);
    if (fd < 0) return errno == ENOENT ? 0 : neg_errno();
    struct stat st;
    int rc = 0;
    unsigned char *blob = NULL;
    if (fstat(fd, &st)) { rc = neg_errno(); goto out; }
    /* Refuse a store someone else owns or could read. */
    if (!S_ISREG(st.st_mode) || st.st_uid != geteuid() || (st.st_mode & 077)) { rc = -EPERM; goto out; }
    if ((uint64_t)st.st_size > KC_MAX_FILE) { rc = -EFBIG; goto out; }
    size_t len = (size_t)st.st_size, got = 0;
    if (!(blob = malloc(len ? len : 1))) { rc = -ENOMEM; goto out; }
    while (got < len) {
        ssize_t r = read(fd, blob + got, len - got);
        if (r < 0 && errno == EINTR) continue;
        if (r <= 0) { rc = r < 0 ? neg_errno() : -EIO; goto out; }
        got += (size_t)r;
    }
    rc = kc_decrypt(blob, len, pt, pt_len);
out:
    free(blob);
    close(fd);
    return rc;
}

static int kc_store(const KcStore *s, const unsigned char *pt, size_t len) {
    unsigned char *blob;
    size_t bl;
    int rc = kc_encrypt(pt, len, &blob, &bl);
    if (rc) return rc;
    rc = borg_fs_write_atomic(s->file, blob, bl, 0600);
    free(blob);
    return rc;
}

static int kc_mutate(const char *service, const char *account, const void *secret, size_t secret_len) {
    KcStore s;
    int rc = kc_open(&s, 1);
    if (rc) return rc;
    unsigned char *pt = NULL, *np = NULL;
    size_t pl = 0, nl = 0;
    if (!(rc = kc_load(&s, &pt, &pl)) &&
        !(rc = kc_rewrite(pt, pl, service, account, secret, secret_len, &np, &nl)))
        rc = kc_store(&s, np, nl);
    kc_free(pt, pl);
    kc_free(np, nl);
    kc_close(&s);
    return rc;
}

int borg_keychain_set(const char *service, const char *account, const void *secret,
                      size_t secret_len) {
    int rc = kc_check_names(service, account);
    if (rc) return rc;
    if (!secret && secret_len) return -EINVAL;
    return kc_mutate(service, account, secret ? secret : "", secret_len);
}

int borg_keychain_get(const char *service, const char *account, void *out_buf, size_t out_cap,
                      size_t *out_len) {
    int rc = kc_check_names(service, account);
    if (rc) return rc;
    if (!out_len || (!out_buf && out_cap)) return -EINVAL;
    KcStore s;
    if ((rc = kc_open(&s, 0))) return rc;
    unsigned char *pt = NULL;
    size_t pl = 0;
    const unsigned char *sec;
    size_t sl;
    if (!(rc = kc_load(&s, &pt, &pl)) && !(rc = kc_find(pt, pl, service, account, NULL, NULL, &sec, &sl))) {
        *out_len = sl;
        if (sl > out_cap) rc = -ERANGE;
        else if (sl) memcpy(out_buf, sec, sl);
    }
    kc_free(pt, pl);
    kc_close(&s);
    return rc;
}

int borg_keychain_delete(const char *service, const char *account) {
    int rc = kc_check_names(service, account);
    if (rc) return rc;
    return kc_mutate(service, account, NULL, 0);
}
#endif

/* ========================================================= sleep inhibit */
int borg_sleep_inhibit_begin(uint32_t flags, const char *reason, uint64_t *out_handle) {
    (void)reason;
    if (!out_handle) return -EINVAL;
    *out_handle = 0;
    if (!(flags & BORG_SLEEP_INHIBIT_SYSTEM) ||
        (flags & ~(uint32_t)(BORG_SLEEP_INHIBIT_SYSTEM | BORG_SLEEP_INHIBIT_LID)))
        return -EINVAL;
    return -ENOTSUP;
}

int borg_sleep_inhibit_end(uint64_t handle) {
    return handle == 0 ? 0 : -EINVAL;
}

/* =================================================== async DNS resolver */
#define BORG_RESOLVE_MAX_INFLIGHT 8

typedef struct BorgResolveJob {
    int refs;
    int done;
    int err;
    int cancelled;
    uint32_t count;
    uint16_t port;
    char host[256];
    BorgResolvedAddr addrs[BORG_RESOLVE_MAX_ADDRS];
} BorgResolveJob;

static pthread_mutex_t g_resolve_mu = PTHREAD_MUTEX_INITIALIZER;
static int g_resolve_inflight = 0;

static int resolve_addr_eq(const BorgResolvedAddr *a, const BorgResolvedAddr *b) {
    if (a->family != b->family || a->port != b->port || a->scope_id != b->scope_id) return 0;
    size_t n = a->family == 4 ? 4u : 16u;
    return memcmp(a->ip, b->ip, n) == 0;
}

static void resolve_push_unique(BorgResolvedAddr *arr, uint32_t *cnt, const BorgResolvedAddr *cand) {
    if (*cnt >= BORG_RESOLVE_MAX_ADDRS) return;
    for (uint32_t i = 0; i < *cnt; i++) {
        if (resolve_addr_eq(&arr[i], cand)) return;
    }
    arr[(*cnt)++] = *cand;
}

static void *resolve_worker(void *arg) {
    BorgResolveJob *job = (BorgResolveJob *)arg;
    char port_s[16];
    snprintf(port_s, sizeof port_s, "%u", (unsigned)job->port);
    struct addrinfo hints;
    memset(&hints, 0, sizeof hints);
    hints.ai_family = AF_UNSPEC;
    hints.ai_socktype = SOCK_STREAM;
    struct addrinfo *res = NULL;
    int rc = getaddrinfo(job->host, port_s, &hints, &res);

    BorgResolvedAddr v4[BORG_RESOLVE_MAX_ADDRS];
    BorgResolvedAddr v6[BORG_RESOLVE_MAX_ADDRS];
    uint32_t n4 = 0, n6 = 0;
    uint8_t first_fam = 0;
    int err = 0;

    if (rc != 0 || !res) {
        err = (rc == EAI_AGAIN) ? -EAGAIN : -ENOENT;
    } else {
        for (struct addrinfo *ai = res; ai; ai = ai->ai_next) {
            BorgResolvedAddr rec;
            memset(&rec, 0, sizeof rec);
            rec.port = job->port;
            if (ai->ai_family == AF_INET && ai->ai_addr && ai->ai_addrlen >= sizeof(struct sockaddr_in)) {
                const struct sockaddr_in *s4 = (const struct sockaddr_in *)ai->ai_addr;
                rec.family = 4;
                memcpy(rec.ip, &s4->sin_addr, 4);
                if (!first_fam) first_fam = 4;
                resolve_push_unique(v4, &n4, &rec);
            } else if (ai->ai_family == AF_INET6 && ai->ai_addr && ai->ai_addrlen >= sizeof(struct sockaddr_in6)) {
                const struct sockaddr_in6 *s6 = (const struct sockaddr_in6 *)ai->ai_addr;
                rec.family = 6;
                memcpy(rec.ip, &s6->sin6_addr, 16);
                rec.scope_id = s6->sin6_scope_id;
                if (!first_fam) first_fam = 6;
                resolve_push_unique(v6, &n6, &rec);
            }
        }
        freeaddrinfo(res);
        if (n4 == 0 && n6 == 0) err = -ENOENT;
    }

    BorgResolvedAddr merged[BORG_RESOLVE_MAX_ADDRS];
    uint32_t nm = 0;
    if (err == 0) {
        /* RFC 8305 style interleaving: keep OS preferred family first, then alternate. */
        uint32_t i4 = 0, i6 = 0;
        int take6 = (first_fam == 6);
        while (nm < BORG_RESOLVE_MAX_ADDRS && (i4 < n4 || i6 < n6)) {
            if (take6) {
                if (i6 < n6) merged[nm++] = v6[i6++];
                else if (i4 < n4) merged[nm++] = v4[i4++];
            } else {
                if (i4 < n4) merged[nm++] = v4[i4++];
                else if (i6 < n6) merged[nm++] = v6[i6++];
            }
            take6 = !take6;
        }
    }

    int do_free = 0;
    pthread_mutex_lock(&g_resolve_mu);
    if (!job->cancelled) {
        job->err = err;
        job->count = nm;
        if (nm > 0) memcpy(job->addrs, merged, nm * sizeof(BorgResolvedAddr));
        job->done = 1;
    }
    if (g_resolve_inflight > 0) g_resolve_inflight--;
    job->refs--;
    if (job->refs <= 0) do_free = 1;
    pthread_mutex_unlock(&g_resolve_mu);

    if (do_free) free(job);
    return NULL;
}

int borg_sys_resolve_start(const char *host, uint16_t port, uint64_t *out_handle) {
    if (out_handle) *out_handle = 0;
    if (!host || !host[0] || port == 0 || !out_handle) return -EINVAL;
    size_t hlen = strlen(host);
    if (hlen >= sizeof(((BorgResolveJob *)0)->host)) return -ENAMETOOLONG;

    pthread_mutex_lock(&g_resolve_mu);
    if (g_resolve_inflight >= BORG_RESOLVE_MAX_INFLIGHT) {
        pthread_mutex_unlock(&g_resolve_mu);
        return -EAGAIN;
    }
    g_resolve_inflight++;
    pthread_mutex_unlock(&g_resolve_mu);

    BorgResolveJob *job = (BorgResolveJob *)calloc(1, sizeof *job);
    if (!job) {
        pthread_mutex_lock(&g_resolve_mu);
        if (g_resolve_inflight > 0) g_resolve_inflight--;
        pthread_mutex_unlock(&g_resolve_mu);
        return -ENOMEM;
    }
    job->refs = 2;
    job->port = port;
    memcpy(job->host, host, hlen + 1);

    pthread_t th;
    pthread_attr_t attr;
    int arc = pthread_attr_init(&attr);
    if (arc == 0) {
        (void)pthread_attr_setdetachstate(&attr, PTHREAD_CREATE_DETACHED);
    }
    int prc = pthread_create(&th, arc == 0 ? &attr : NULL, resolve_worker, job);
    if (arc == 0) pthread_attr_destroy(&attr);
    if (prc != 0) {
        free(job);
        pthread_mutex_lock(&g_resolve_mu);
        if (g_resolve_inflight > 0) g_resolve_inflight--;
        pthread_mutex_unlock(&g_resolve_mu);
        return -prc;
    }
    *out_handle = (uint64_t)(uintptr_t)job;
    return 0;
}

int borg_sys_resolve_poll(uint64_t handle, BorgResolvedAddr *out, uint32_t cap, uint32_t *out_count) {
    if (!handle || !out_count || (!out && cap > 0)) return -EINVAL;
    *out_count = 0;
    BorgResolveJob *job = (BorgResolveJob *)(uintptr_t)handle;
    pthread_mutex_lock(&g_resolve_mu);
    if (!job->done) {
        pthread_mutex_unlock(&g_resolve_mu);
        return 0;
    }
    int err = job->err;
    uint32_t n = job->count;
    if (err == 0) {
        if (n > cap) n = cap;
        if (n > 0) memcpy(out, job->addrs, n * sizeof(BorgResolvedAddr));
        *out_count = n;
    }
    pthread_mutex_unlock(&g_resolve_mu);
    return err == 0 ? 1 : err;
}

void borg_sys_resolve_free(uint64_t handle) {
    if (!handle) return;
    BorgResolveJob *job = (BorgResolveJob *)(uintptr_t)handle;
    int do_free = 0;
    pthread_mutex_lock(&g_resolve_mu);
    job->cancelled = 1;
    job->refs--;
    if (job->refs <= 0) do_free = 1;
    pthread_mutex_unlock(&g_resolve_mu);
    if (do_free) free(job);
}
