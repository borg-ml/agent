/*
 * borg_sys — Borg OS substrate: clocks, CSPRNG, TTY, process supervision,
 * local IPC, durable files, advisory locks and secret storage.
 *
 * ABI rules (stable, flat, FFI-friendly):
 *   - Every function returning `int` returns 0 (or a documented non-negative
 *     value) on success and a NEGATIVE errno value on failure (`-ENOENT`,
 *     `-EWOULDBLOCK`, ...). On Windows, Win32 errors are mapped onto the CRT
 *     <errno.h> values; unmappable ones become -EIO.
 *   - Strings are NUL-terminated UTF-8. Buffers are (pointer, length).
 *   - `BorgFd` is a POSIX file descriptor, or a Win32 HANDLE on Windows.
 *     `BORG_FD_INVALID` (-1) marks "no descriptor". Release with borg_fd_close.
 *   - All descriptors created here are close-on-exec / non-inheritable.
 */
#ifndef BORG_SYS_H
#define BORG_SYS_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

#if defined(_WIN32)
#  if defined(BORG_SYS_BUILD_SHARED)
#    define BORG_API __declspec(dllexport)
#  else
#    define BORG_API
#  endif
#else
#  define BORG_API __attribute__((visibility("default")))
#endif

#define BORG_SYS_ABI_VERSION 1

typedef int64_t BorgFd;
#define BORG_FD_INVALID ((BorgFd)-1)

#if defined(_WIN32)
/* Signal numbers accepted by borg_proc_signal_group on Windows (POSIX values). */
#  include <signal.h>
#  ifndef SIGHUP
#    define SIGHUP 1
#  endif
#  ifndef SIGQUIT
#    define SIGQUIT 3
#  endif
#  ifndef SIGKILL
#    define SIGKILL 9
#  endif
#  ifndef SIGCONT
#    define SIGCONT 18
#  endif
#  ifndef SIGSTOP
#    define SIGSTOP 19
#  endif
#endif

BORG_API uint32_t borg_sys_abi_version(void);
BORG_API int borg_fd_close(BorgFd fd);

/* ---------------------------------------------------------------- clocks */
BORG_API uint64_t borg_mono_ms(void);
BORG_API uint64_t borg_mono_ns(void);
BORG_API int64_t borg_wall_ms(void);                 /* Unix epoch ms */
BORG_API int borg_csprng(void *buf, size_t len);     /* OS CSPRNG, never weak */

/* ------------------------------------------------------------------- tty */
typedef struct BorgTty BorgTty;

/* Put the terminal `fd` (stdin when BORG_FD_INVALID) into raw mode. Only one
 * raw session may be active per process (-EBUSY otherwise). While active, the
 * original mode is restored on exit(), SIGTERM/SIGHUP/SIGINT/SIGQUIT, fatal
 * signals (SIGSEGV/SIGBUS/SIGABRT/SIGFPE/SIGILL; re-raised afterwards) and on
 * SIGTSTP (raw mode is re-applied on SIGCONT). */
BORG_API int borg_tty_enter_raw(BorgFd fd, BorgTty **out_handle);
/* Restore the saved mode, uninstall handlers and free the handle. */
BORG_API int borg_tty_leave_raw(BorgTty *handle);
/* Register async-signal-safe cleanup bytes (e.g. terminal exit-mode escapes)
 * and a notice (e.g. `borg resume <uuid>`) written to the terminal if the
 * process terminates abnormally while raw mode is still active. Cleared
 * automatically by borg_tty_leave_raw. */
BORG_API int borg_tty_set_exit_cleanup(const void *seq, size_t seq_len,
                                       const void *notice, size_t notice_len);
/* Any out pointer may be NULL. Pixel sizes are 0 when the terminal doesn't say. */
BORG_API int borg_tty_size(BorgFd fd, uint32_t *out_cols, uint32_t *out_rows,
                           uint32_t *out_px_w, uint32_t *out_px_h);
/* Process-wide resize wake source. POSIX: read end of a non-blocking self-pipe
 * that receives one byte per SIGWINCH (poll/epoll/kqueue readable). Windows:
 * an auto-reset event HANDLE signalled when the console size changes.
 * `handle` may be NULL (resize tracking does not require raw mode). The
 * returned descriptor is owned by the library: never close it. */
BORG_API int borg_tty_winch_fd(const BorgTty *handle, BorgFd *out_fd);
/* Write all bytes, retrying EINTR and waiting out EAGAIN; never tears a write
 * into interleaved partial frames from this call's perspective. */
BORG_API int borg_tty_write_all(BorgFd fd, const void *buf, size_t len);
BORG_API int borg_tty_is_tty(BorgFd fd);             /* 1 yes, 0 no */

/* --------------------------------------------------------------- process */
/* A process identity that survives PID reuse: the PID, its kernel start time
 * (Linux: /proc/<pid>/stat starttime ticks; macOS: start time in µs;
 * Windows: creation FILETIME) and a hash of the boot instance (Linux boot_id,
 * macOS kern.bootsessionuuid, Windows boot time). */
typedef struct {
    uint32_t pid;
    uint64_t start_ticks;
    uint64_t boot_hash;
} BorgProcId;

BORG_API int borg_proc_self_id(BorgProcId *out_id);
/* -ESRCH when the process doesn't exist or is a zombie. */
BORG_API int borg_proc_inspect(uint32_t pid, BorgProcId *out_id);
/* 1 only when pid + start_ticks + boot_hash name a live (non-zombie) process;
 * 0 when gone or reused; negative on error. */
BORG_API int borg_proc_verify_alive(const BorgProcId *id);

enum {
    BORG_STDIO_INHERIT = 0,
    BORG_STDIO_PIPE = 1,   /* parent end non-blocking (Win32: overlapped named pipe) */
    BORG_STDIO_NULL = 2
};

enum {
    BORG_SPAWN_NEW_SESSION = 1u << 0, /* setsid() instead of setpgid(0,0) */
    BORG_SPAWN_PDEATHSIG = 1u << 1    /* Linux: SIGTERM when spawning thread dies;
                                         Windows: KILL_ON_JOB_CLOSE; macOS: -ENOTSUP */
};

typedef struct {
    const char *path;              /* executable; searched in PATH when no '/' */
    const char *const *argv;       /* NULL-terminated; argv[0] required */
    const char *const *envp;       /* NULL-terminated "K=V"; NULL inherits */
    const char *cwd;               /* NULL inherits */
    uint32_t flags;                /* BORG_SPAWN_* */
    uint32_t stdin_mode, stdout_mode, stderr_mode; /* BORG_STDIO_* */
    uint64_t rlimit_as_bytes;      /* 0 = unchanged (Windows: job memory limit) */
    uint64_t rlimit_nofile;        /* 0 = unchanged (Windows: -ENOTSUP) */
} BorgSpawnOpts;

typedef struct {
    BorgProcId id;
    int64_t pgid;                  /* process group id (== pid on every OS) */
    BorgFd stdin_fd, stdout_fd, stderr_fd; /* BORG_FD_INVALID unless piped */
} BorgProc;

/* The child always leads its own process group (or session), so group signals
 * never reach the parent. Exec failures are reported synchronously. */
BORG_API int borg_proc_spawn(const BorgSpawnOpts *opts, BorgProc *out_proc);
/* Verifies `id` is still the exact live process AND leads `pgid` before
 * signalling the whole group; -ESRCH on identity mismatch, -EPERM when `pgid`
 * isn't the process's group. Only SIGINT, SIGTERM, SIGKILL, SIGHUP, SIGQUIT,
 * SIGCONT, SIGSTOP. Windows: only children of borg_proc_spawn (their process
 * and job handles pin the identity); SIGINT -> CTRL_BREAK to the console
 * group (-ENOTSUP for BORG_SPAWN_NEW_SESSION children, which get no console),
 * SIGCONT/SIGSTOP -> -ENOTSUP, the rest terminate the whole Job Object and
 * borg_proc_try_wait then reports BORG_PROC_SIGNALED(sig). */
BORG_API int borg_proc_signal_group(const BorgProcId *id, int64_t pgid, int sig);
#if defined(__linux__)
/* Signal other groups of an unreaped child session leader (TERM/KILL only).
 * Returns the number of processes signalled via pidfd, or a negative errno. */
BORG_API int borg_proc_signal_subjobs(const BorgProcId *id, int sig);
#endif

enum { BORG_PROC_RUNNING = 0, BORG_PROC_EXITED = 1, BORG_PROC_SIGNALED = 2 };
typedef struct {
    int32_t state;   /* BORG_PROC_* */
    int32_t code;    /* exit code, or terminating signal number */
} BorgExitStatus;
/* Non-blocking reap of a child spawned by borg_proc_spawn. */
BORG_API int borg_proc_try_wait(const BorgProcId *id, BorgExitStatus *out_status);
/* Resident set size in bytes (identity verified first), or negative errno. */
BORG_API int64_t borg_proc_rss_bytes(const BorgProcId *id);

/* ------------------------------------------------------------------- ipc */
/* POSIX: AF_UNIX stream socket at `path`, mode 0600, non-blocking, CLOEXEC.
 * A stale socket is removed only after a refused connect probe, serialized by
 * an advisory lock on "<path>.lock"; a live listener yields -EADDRINUSE and a
 * non-socket file -EEXIST. Windows: `path` names \\.\pipe\<path> with a DACL
 * granting only the current user and remote clients rejected. */
BORG_API int borg_ipc_listen(const char *path, BorgFd *out_fd);
/* Accept one peer; -EAGAIN when none is pending (Win32 client handles are
 * overlapped).  Peers whose effective UID
 * (Windows: user SID) differs from ours are disconnected with -EPERM. */
BORG_API int borg_ipc_accept(BorgFd listen_fd, BorgFd *out_client_fd,
                             uint32_t *out_peer_uid, uint32_t *out_peer_pid);
/* Readiness source for the listener (the fd itself on POSIX; Windows: an
 * event HANDLE signalled when a client connects). Owned by the listener. */
BORG_API int borg_ipc_accept_wait_handle(BorgFd listen_fd, BorgFd *out_handle);
BORG_API int borg_ipc_close_listener(BorgFd listen_fd);
BORG_API int borg_ipc_connect(const char *path, BorgFd *out_fd);
BORG_API int borg_ipc_set_nonblocking(BorgFd fd, int enabled);

/* -------------------------------------------------------------------- fs */
/* Write `<path>.tmp.<pid>.<rand>` with exactly `mode`, fdatasync (macOS:
 * F_FULLFSYNC), rename over `path`, then fsync the parent directory. `path` is
 * never left partial. Windows: FlushFileBuffers + MoveFileEx(WRITE_THROUGH);
 * `mode` is ignored there (the directory's ACL applies). */
BORG_API int borg_fs_write_atomic(const char *path, const void *data, size_t len,
                                  uint32_t mode);
BORG_API int borg_fs_flock_open(const char *path, BorgFd *out_fd);
/* Exclusive, per open file description (Windows: per handle). */
BORG_API int borg_fs_flock_try(BorgFd fd);           /* -EWOULDBLOCK if held */
BORG_API int borg_fs_flock_unlock(BorgFd fd);
BORG_API int borg_fs_mkdir_p(const char *path, uint32_t mode);

/* -------------------------------------------------------------- keychain */
/* macOS: login keychain generic passwords. Windows: DPAPI-protected store in
 * %LOCALAPPDATA%\borg\keychain.dpapi. Linux/other: AES-256-GCM store in
 * $XDG_DATA_HOME/borg/keychain.enc (0600), key derived with HKDF-SHA256 from
 * /etc/machine-id + UID + per-write random salt. The Linux store protects
 * against disclosure off-host and to other users; any process running as the
 * same user on the same machine can decrypt it (as with an unlocked keyring).
 * Tampering is detected (-EBADMSG). */
BORG_API int borg_keychain_set(const char *service, const char *account,
                               const void *secret, size_t secret_len);
/* -ENOENT when absent; -ERANGE when out_cap is too small (out_len = needed). */
BORG_API int borg_keychain_get(const char *service, const char *account,
                               void *out_buf, size_t out_cap, size_t *out_len);
BORG_API int borg_keychain_delete(const char *service, const char *account);

/* -------------------------------------------------------- sleep inhibit */
/* Flags for borg_sleep_inhibit_begin:
 *   BORG_SLEEP_INHIBIT_SYSTEM (1): prevent idle sleep / Modern Standby suspend.
 *   BORG_SLEEP_INHIBIT_LID    (2): also request away-mode / lid-close stay-awake where supported.
 * Returns 0 and writes an opaque handle (> 0) to *out_handle, or -ENOTSUP on
 * platforms that manage sleep inhibition via external helpers (Linux/macOS). */
#define BORG_SLEEP_INHIBIT_SYSTEM 1u
#define BORG_SLEEP_INHIBIT_LID    2u
BORG_API int borg_sleep_inhibit_begin(uint32_t flags, const char *reason, uint64_t *out_handle);
BORG_API int borg_sleep_inhibit_end(uint64_t handle);

/* ----------------------------------------------------- async DNS resolver */
/* Non-blocking hostname resolution with bounded worker concurrency and
 * neutral fixed-width address records (family: 4 = IPv4, 6 = IPv6).
 * Results interleave address families (RFC 8305 style) so a broken first
 * family fails over rapidly to the alternate family. */
#define BORG_RESOLVE_MAX_ADDRS 16u
typedef struct BorgResolvedAddr {
    uint8_t  family;    /* 4 = IPv4 (ip[0..3]), 6 = IPv6 (ip[0..15]) */
    uint8_t  _pad;
    uint16_t port;      /* host byte order */
    uint8_t  ip[16];
    uint32_t scope_id;  /* IPv6 sin6_scope_id */
} BorgResolvedAddr;

/* Starts an async DNS lookup. Returns 0 and sets *out_handle (> 0), or
 * -EINVAL on bad input, -EAGAIN when the bounded worker pool is saturated. */
BORG_API int borg_sys_resolve_start(const char *host, uint16_t port, uint64_t *out_handle);
/* Non-blocking poll: returns 0 if still pending, 1 if complete (writing up to
 * cap entries into out and setting *out_count), or negative errno on failure. */
BORG_API int borg_sys_resolve_poll(uint64_t handle, BorgResolvedAddr *out,
                                   uint32_t cap, uint32_t *out_count);
/* Cancels/releases a resolver handle without blocking the caller. Safe with 0. */
BORG_API void borg_sys_resolve_free(uint64_t handle);

#ifdef __cplusplus
}
#endif
#endif /* BORG_SYS_H */
