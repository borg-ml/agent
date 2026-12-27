/* borg_sys Win32 implementation. See borg_sys.h for the ABI.
 * Link: bcrypt, crypt32, advapi32, ws2_32. */
#ifndef _WIN32_WINNT
#  define _WIN32_WINNT 0x0A00
#endif
#define WIN32_LEAN_AND_MEAN
#define PSAPI_VERSION 2
#include <winsock2.h>
#include <ws2tcpip.h>
#include <windows.h>
#include <bcrypt.h>
#include <dpapi.h>
#include <psapi.h>
#include <sddl.h>

#include <errno.h>
#include <limits.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include "borg_sys.h"
#include "borg_sys_kcrec.h"

#ifndef ENOTSUP
#  define ENOTSUP 129
#endif
#ifndef STATUS_CONTROL_C_EXIT
#  define STATUS_CONTROL_C_EXIT ((DWORD)0xC000013AL)
#endif

#define H(fd) ((HANDLE)(intptr_t)(fd))
#define FDH(h) ((BorgFd)(intptr_t)(h))
/* Exit codes we hand TerminateJobObject: base + POSIX signal number. */
#define BORG_KILL_BASE 0x42530000u

static int werr(DWORD e) {
    switch (e) {
    case ERROR_SUCCESS: return 0;
    case ERROR_FILE_NOT_FOUND:
    case ERROR_PATH_NOT_FOUND:
    case ERROR_INVALID_DRIVE:
    case ERROR_BAD_NETPATH: return -ENOENT;
    case ERROR_ACCESS_DENIED:
    case ERROR_SHARING_VIOLATION: return -EACCES;
    case ERROR_PRIVILEGE_NOT_HELD: return -EPERM;
    case ERROR_FILE_EXISTS:
    case ERROR_ALREADY_EXISTS: return -EEXIST;
    case ERROR_NOT_ENOUGH_MEMORY:
    case ERROR_OUTOFMEMORY: return -ENOMEM;
    case ERROR_INVALID_HANDLE:
    case WSAEBADF:
    case WSAENOTSOCK: return -EBADF;
    case ERROR_INVALID_PARAMETER:
    case ERROR_INVALID_NAME:
    case WSAEINVAL: return -EINVAL;
    case ERROR_LOCK_VIOLATION:
    case WSAEWOULDBLOCK: return -EWOULDBLOCK;
    case ERROR_IO_PENDING:
    case ERROR_IO_INCOMPLETE:
    case ERROR_NO_DATA:
    case ERROR_PIPE_LISTENING: return -EAGAIN;
    case ERROR_BROKEN_PIPE:
    case ERROR_PIPE_NOT_CONNECTED: return -EPIPE;
    case ERROR_PIPE_BUSY: return -EBUSY;
    case ERROR_INSUFFICIENT_BUFFER:
    case ERROR_MORE_DATA: return -ERANGE;
    case ERROR_NOT_SUPPORTED:
    case ERROR_CALL_NOT_IMPLEMENTED: return -ENOTSUP;
    case ERROR_INVALID_DATA: return -EBADMSG;
    case ERROR_DIRECTORY: return -ENOTDIR;
    case ERROR_FILENAME_EXCED_RANGE: return -ENAMETOOLONG;
    case ERROR_DISK_FULL:
    case ERROR_HANDLE_DISK_FULL: return -ENOSPC;
    case ERROR_DIR_NOT_EMPTY: return -ENOTEMPTY;
    default: return -EIO;
    }
}
static int last_err(void) { int e = werr(GetLastError()); return e ? e : -EIO; }

static wchar_t *wide(const char *s) {
    if (!s) return NULL;
    int n = MultiByteToWideChar(CP_UTF8, MB_ERR_INVALID_CHARS, s, -1, NULL, 0);
    if (n <= 0) return NULL;
    wchar_t *w = malloc((size_t)n * sizeof *w);
    if (w && MultiByteToWideChar(CP_UTF8, MB_ERR_INVALID_CHARS, s, -1, w, n) != n) { free(w); w = NULL; }
    return w;
}

static wchar_t *wcat(const wchar_t *a, const wchar_t *b) {
    size_t la = wcslen(a), lb = wcslen(b);
    wchar_t *s = malloc((la + lb + 1) * sizeof *s);
    if (s) { memcpy(s, a, la * sizeof *s); memcpy(s + la, b, (lb + 1) * sizeof *s); }
    return s;
}

uint32_t borg_sys_abi_version(void) { return BORG_SYS_ABI_VERSION; }

static int is_socket(BorgFd fd) {
    if (fd <= 2) return 0;
    int type = 0, len = sizeof(type);
    return getsockopt((SOCKET)(uintptr_t)fd, SOL_SOCKET, SO_TYPE, (char *)&type, &len) == 0 &&
           !GetNamedPipeInfo(H(fd), NULL, NULL, NULL, NULL); /* a reused handle: see borg_libc_win32.c */
}

int borg_fd_close(BorgFd fd) {
    if (fd == BORG_FD_INVALID || fd == 0) return -EBADF;
    if (is_socket(fd)) return closesocket((SOCKET)(uintptr_t)fd) == 0 ? 0 : werr((DWORD)WSAGetLastError());
    return CloseHandle(H(fd)) ? 0 : last_err();
}

/* ---------------------------------------------------------------- clocks */
uint64_t borg_mono_ns(void) {
    static LARGE_INTEGER freq;
    LARGE_INTEGER c;
    if (!freq.QuadPart) QueryPerformanceFrequency(&freq);
    QueryPerformanceCounter(&c);
    uint64_t f = (uint64_t)freq.QuadPart, v = (uint64_t)c.QuadPart;
    return v / f * 1000000000ull + v % f * 1000000000ull / f;
}

uint64_t borg_mono_ms(void) { return borg_mono_ns() / 1000000ull; }

int64_t borg_wall_ms(void) {
    FILETIME ft;
    GetSystemTimePreciseAsFileTime(&ft);
    uint64_t t = ((uint64_t)ft.dwHighDateTime << 32) | ft.dwLowDateTime;
    return (int64_t)((t - 116444736000000000ull) / 10000ull);
}

int borg_csprng(void *buf, size_t len) {
    if (!buf && len) return -EINVAL;
    unsigned char *p = buf;
    while (len) {
        ULONG n = len > 0x40000000u ? 0x40000000u : (ULONG)len;
        if (BCryptGenRandom(NULL, p, n, BCRYPT_USE_SYSTEM_PREFERRED_RNG) != 0) return -EIO;
        p += n;
        len -= n;
    }
    return 0;
}

/* ------------------------------------------------------------------- tty */
struct BorgTty {
    HANDLE in, out;
    DWORD in_mode, out_mode;
    UINT in_cp, out_cp;
};

static SRWLOCK g_tty_lock = SRWLOCK_INIT;
static BorgTty *volatile g_tty_active;
static LPTOP_LEVEL_EXCEPTION_FILTER g_prev_filter;
static INIT_ONCE g_tty_atexit_once = INIT_ONCE_STATIC_INIT;

static void tty_restore(void) {
    BorgTty *t = (BorgTty *)InterlockedExchangePointer((PVOID volatile *)&g_tty_active, NULL);
    if (!t) return;
    SetConsoleMode(t->in, t->in_mode);
    if (t->out) SetConsoleMode(t->out, t->out_mode);
    SetConsoleCP(t->in_cp);
    SetConsoleOutputCP(t->out_cp);
}

static void tty_atexit(void) { tty_restore(); }

static BOOL WINAPI tty_ctrl_handler(DWORD type) {
    (void)type;
    tty_restore();
    return FALSE; /* let the default handler (termination) run */
}

static LONG WINAPI tty_exception_filter(EXCEPTION_POINTERS *ep) {
    tty_restore();
    return g_prev_filter ? g_prev_filter(ep) : EXCEPTION_CONTINUE_SEARCH;
}

static BOOL CALLBACK tty_register_atexit(PINIT_ONCE o, PVOID p, PVOID *c) {
    (void)o; (void)p; (void)c;
    atexit(tty_atexit);
    return TRUE;
}

/* Grail passes Unix standard stream numbers as well as native BorgFd handles. */
static HANDLE tty_handle(BorgFd fd) {
    switch (fd) {
    case 0: return GetStdHandle(STD_INPUT_HANDLE);
    case 1: return GetStdHandle(STD_OUTPUT_HANDLE);
    case 2: return GetStdHandle(STD_ERROR_HANDLE);
    default: return H(fd);
    }
}

int borg_tty_enter_raw(BorgFd fd, BorgTty **out_handle) {
    if (!out_handle) return -EINVAL;
    *out_handle = NULL;
    HANDLE in = fd == BORG_FD_INVALID ? GetStdHandle(STD_INPUT_HANDLE) : tty_handle(fd);
    DWORD in_mode, out_mode = 0;
    if (!in || in == INVALID_HANDLE_VALUE || !GetConsoleMode(in, &in_mode)) return -ENOTTY;
    HANDLE out = GetStdHandle(STD_OUTPUT_HANDLE);
    if (out == INVALID_HANDLE_VALUE || (out && !GetConsoleMode(out, &out_mode))) out = NULL;
    BorgTty *t = malloc(sizeof *t);
    if (!t) return -ENOMEM;
    t->in = in;
    t->out = out;
    t->in_mode = in_mode;
    t->out_mode = out_mode;
    t->in_cp = GetConsoleCP();
    t->out_cp = GetConsoleOutputCP();
    InitOnceExecuteOnce(&g_tty_atexit_once, tty_register_atexit, NULL, NULL);
    AcquireSRWLockExclusive(&g_tty_lock);
    int rc = 0;
    if (g_tty_active) { rc = -EBUSY; goto out; }
    DWORD raw_in = (in_mode & ~(DWORD)(ENABLE_ECHO_INPUT | ENABLE_LINE_INPUT | ENABLE_PROCESSED_INPUT |
                                       ENABLE_QUICK_EDIT_MODE)) |
                   ENABLE_VIRTUAL_TERMINAL_INPUT | ENABLE_WINDOW_INPUT | ENABLE_EXTENDED_FLAGS;
    if (!SetConsoleMode(in, raw_in)) { rc = last_err(); goto out; }
    if (out && !SetConsoleMode(out, out_mode | ENABLE_PROCESSED_OUTPUT | ENABLE_VIRTUAL_TERMINAL_PROCESSING |
                                        DISABLE_NEWLINE_AUTO_RETURN)) {
        rc = last_err();
        SetConsoleMode(in, in_mode);
        goto out;
    }
    SetConsoleCP(CP_UTF8);
    SetConsoleOutputCP(CP_UTF8);
    g_tty_active = t;
    SetConsoleCtrlHandler(tty_ctrl_handler, TRUE);
    g_prev_filter = SetUnhandledExceptionFilter(tty_exception_filter);
out:
    ReleaseSRWLockExclusive(&g_tty_lock);
    if (rc) free(t);
    else *out_handle = t;
    return rc;
}

int borg_tty_leave_raw(BorgTty *handle) {
    if (!handle) return -EINVAL;
    AcquireSRWLockExclusive(&g_tty_lock);
    int rc = 0;
    if (g_tty_active != handle) {
        rc = -EINVAL;
    } else {
        tty_restore();
        SetConsoleCtrlHandler(tty_ctrl_handler, FALSE);
        SetUnhandledExceptionFilter(g_prev_filter);
        g_prev_filter = NULL;
    }
    ReleaseSRWLockExclusive(&g_tty_lock);
    if (!rc) free(handle);
    return rc;
}

int borg_tty_set_exit_cleanup(const void *seq, size_t seq_len,
                              const void *notice, size_t notice_len) {
    (void)seq; (void)seq_len; (void)notice; (void)notice_len;
    return 0;
}

static HANDLE console_out(HANDLE h, int *owned) {
    CONSOLE_SCREEN_BUFFER_INFO ci;
    *owned = 0;
    if (h && h != INVALID_HANDLE_VALUE && GetConsoleScreenBufferInfo(h, &ci)) return h;
    DWORD m;
    if (h && h != INVALID_HANDLE_VALUE && !GetConsoleMode(h, &m)) return NULL; /* not a console */
    HANDLE c = CreateFileW(L"CONOUT$", GENERIC_READ | GENERIC_WRITE, FILE_SHARE_READ | FILE_SHARE_WRITE,
                           NULL, OPEN_EXISTING, 0, NULL);
    if (c == INVALID_HANDLE_VALUE) return NULL;
    *owned = 1;
    return c;
}

int borg_tty_size(BorgFd fd, uint32_t *out_cols, uint32_t *out_rows, uint32_t *out_px_w,
                  uint32_t *out_px_h) {
    int owned;
    HANDLE h = console_out(tty_handle(fd), &owned);
    if (!h) return -ENOTTY;
    CONSOLE_SCREEN_BUFFER_INFO ci;
    int rc = 0;
    if (!GetConsoleScreenBufferInfo(h, &ci)) {
        rc = last_err();
    } else {
        uint32_t cols = (uint32_t)(ci.srWindow.Right - ci.srWindow.Left + 1);
        uint32_t rows = (uint32_t)(ci.srWindow.Bottom - ci.srWindow.Top + 1);
        CONSOLE_FONT_INFOEX fi;
        memset(&fi, 0, sizeof fi);
        fi.cbSize = sizeof fi;
        uint32_t fw = 0, fh = 0;
        if (GetCurrentConsoleFontEx(h, FALSE, &fi)) {
            fw = (uint32_t)fi.dwFontSize.X;
            fh = (uint32_t)fi.dwFontSize.Y;
        }
        if (out_cols) *out_cols = cols;
        if (out_rows) *out_rows = rows;
        if (out_px_w) *out_px_w = fw * cols;
        if (out_px_h) *out_px_h = fh * rows;
    }
    if (owned) CloseHandle(h);
    return rc;
}

/* Consoles have no SIGWINCH: a watcher thread signals an auto-reset event
 * when the visible window size changes. */
static INIT_ONCE g_winch_once = INIT_ONCE_STATIC_INIT;
static HANDLE g_winch_event;
static int g_winch_err;

static DWORD WINAPI winch_thread(LPVOID arg) {
    HANDLE con = arg;
    SHORT w = -1, h = -1;
    for (;;) {
        CONSOLE_SCREEN_BUFFER_INFO ci;
        if (GetConsoleScreenBufferInfo(con, &ci)) {
            SHORT nw = (SHORT)(ci.srWindow.Right - ci.srWindow.Left + 1);
            SHORT nh = (SHORT)(ci.srWindow.Bottom - ci.srWindow.Top + 1);
            if (w >= 0 && (nw != w || nh != h)) SetEvent(g_winch_event);
            w = nw;
            h = nh;
        }
        Sleep(50);
    }
    return 0;
}

static BOOL CALLBACK winch_init(PINIT_ONCE o, PVOID p, PVOID *c) {
    (void)o; (void)p; (void)c;
    int owned;
    HANDLE con = console_out(GetStdHandle(STD_OUTPUT_HANDLE), &owned);
    if (!con) { g_winch_err = -ENOTTY; return TRUE; }
    g_winch_event = CreateEventW(NULL, FALSE, FALSE, NULL);
    if (!g_winch_event) { g_winch_err = last_err(); return TRUE; }
    HANDLE th = CreateThread(NULL, 64 * 1024, winch_thread, con, STACK_SIZE_PARAM_IS_A_RESERVATION, NULL);
    if (!th) { g_winch_err = last_err(); return TRUE; }
    CloseHandle(th);
    return TRUE;
}

int borg_tty_winch_fd(const BorgTty *handle, BorgFd *out_fd) {
    (void)handle;
    if (!out_fd) return -EINVAL;
    InitOnceExecuteOnce(&g_winch_once, winch_init, NULL, NULL);
    if (g_winch_err) return g_winch_err;
    *out_fd = FDH(g_winch_event);
    return 0;
}

/* Writes through synchronous, overlapped and PIPE_NOWAIT handles alike. */
static int write_handle_all(HANDLE h, const void *buf, size_t len) {
    const unsigned char *p = buf;
    if (!p && len) return -EINVAL;
    OVERLAPPED ov;
    HANDLE ev = NULL;
    int overlapped = 0, rc = 0;
    while (len) {
        DWORD chunk = len > 0x10000000u ? 0x10000000u : (DWORD)len, n = 0;
        BOOL ok;
        if (overlapped) {
            memset(&ov, 0, sizeof ov);
            ov.hEvent = ev;
            ok = WriteFile(h, p, chunk, NULL, &ov);
            if (!ok && GetLastError() == ERROR_IO_PENDING) ok = TRUE;
            if (ok) ok = GetOverlappedResult(h, &ov, &n, TRUE);
        } else {
            ok = WriteFile(h, p, chunk, &n, NULL);
            if (!ok && GetLastError() == ERROR_INVALID_PARAMETER && !ev) {
                /* Handle opened FILE_FLAG_OVERLAPPED. */
                if (!(ev = CreateEventW(NULL, TRUE, FALSE, NULL))) { rc = last_err(); break; }
                overlapped = 1;
                continue;
            }
        }
        if (!ok) { rc = last_err(); break; }
        if (n == 0) { Sleep(1); continue; } /* PIPE_NOWAIT pipe is full */
        p += n;
        len -= n;
    }
    if (ev) CloseHandle(ev);
    return rc;
}

int borg_tty_write_all(BorgFd fd, const void *buf, size_t len) { return write_handle_all(tty_handle(fd), buf, len); }

int borg_tty_is_tty(BorgFd fd) {
    DWORD m;
    return fd != BORG_FD_INVALID && GetConsoleMode(tty_handle(fd), &m) ? 1 : 0;
}

/* --------------------------------------------------------------- process */
static uint64_t fnv1a64(const void *data, size_t n) {
    const unsigned char *p = data;
    uint64_t h = 1469598103934665603ull;
    while (n--) { h ^= *p++; h *= 1099511628211ull; }
    return h;
}

typedef struct {
    LARGE_INTEGER BootTime, CurrentTime, TimeZoneBias;
    ULONG TimeZoneId, Reserved;
    ULONGLONG BootTimeBias, SleepTimeBias;
} BorgTimeOfDay;
typedef LONG(NTAPI *NtQuerySystemInformationFn)(ULONG, PVOID, ULONG, PULONG);

static INIT_ONCE g_boot_once = INIT_ONCE_STATIC_INIT;
static uint64_t g_boot_hash;

static BOOL CALLBACK boot_init(PINIT_ONCE o, PVOID p, PVOID *c) {
    (void)o; (void)p; (void)c;
    /* BootId increments on every boot and never drifts with clock changes. */
    DWORD boot_id = 0, sz = sizeof boot_id;
    if (RegGetValueW(HKEY_LOCAL_MACHINE,
                     L"SYSTEM\\CurrentControlSet\\Control\\Session Manager\\Memory Management\\PrefetchParameters",
                     L"BootId", RRF_RT_REG_DWORD, NULL, &boot_id, &sz) == ERROR_SUCCESS) {
        g_boot_hash = fnv1a64(&boot_id, sizeof boot_id) ^ 0x426f6f7449640000ull;
        return TRUE;
    }
    BorgTimeOfDay tod;
    memset(&tod, 0, sizeof tod);
    HMODULE nt = GetModuleHandleW(L"ntdll.dll");
    NtQuerySystemInformationFn q =
        nt ? (NtQuerySystemInformationFn)(void (*)(void))GetProcAddress(nt, "NtQuerySystemInformation") : NULL;
    if (q && q(3 /* SystemTimeOfDayInformation */, &tod, sizeof tod, NULL) >= 0) {
        int64_t secs = tod.BootTime.QuadPart / 10000000;
        g_boot_hash = fnv1a64(&secs, sizeof secs);
    } else {
        int64_t secs = (borg_wall_ms() - (int64_t)GetTickCount64()) / 10000; /* 10 s buckets */
        g_boot_hash = fnv1a64(&secs, sizeof secs);
    }
    return TRUE;
}

static uint64_t boot_hash(void) {
    InitOnceExecuteOnce(&g_boot_once, boot_init, NULL, NULL);
    return g_boot_hash;
}

static int handle_start(HANDLE h, uint64_t *start) {
    FILETIME c, e, k, u;
    if (!GetProcessTimes(h, &c, &e, &k, &u)) return last_err();
    *start = ((uint64_t)c.dwHighDateTime << 32) | c.dwLowDateTime;
    return 0;
}

static int open_live(uint32_t pid, DWORD access, HANDLE *out, uint64_t *start) {
    HANDLE h = OpenProcess(access | PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE, FALSE, pid);
    if (!h) {
        DWORD e = GetLastError();
        return e == ERROR_INVALID_PARAMETER ? -ESRCH : werr(e) ? werr(e) : -EIO;
    }
    int rc = WaitForSingleObject(h, 0) == WAIT_TIMEOUT ? handle_start(h, start) : -ESRCH;
    if (rc) CloseHandle(h);
    else *out = h;
    return rc;
}

int borg_proc_inspect(uint32_t pid, BorgProcId *out_id) {
    if (!out_id) return -EINVAL;
    if (pid == 0) return -ESRCH;
    HANDLE h;
    uint64_t start;
    int rc = open_live(pid, 0, &h, &start);
    if (rc) return rc;
    CloseHandle(h);
    out_id->pid = pid;
    out_id->start_ticks = start;
    out_id->boot_hash = boot_hash();
    return 0;
}

int borg_proc_self_id(BorgProcId *out_id) { return borg_proc_inspect(GetCurrentProcessId(), out_id); }

int borg_proc_verify_alive(const BorgProcId *id) {
    if (!id) return -EINVAL;
    if (id->boot_hash != boot_hash()) return 0;
    BorgProcId now;
    int rc = borg_proc_inspect(id->pid, &now);
    if (rc == -ESRCH) return 0;
    if (rc) return rc;
    return now.start_ticks == id->start_ticks ? 1 : 0;
}

/* Children of borg_proc_spawn. Holding the process handle pins the pid, so
 * identity checks through it are free of reuse races. */
typedef struct {
    DWORD pid;
    uint64_t start;
    HANDLE proc, job;
    int no_console, killed_sig, reaped;
} Child;

static SRWLOCK g_child_lock = SRWLOCK_INIT;
static Child *g_children;
static size_t g_nchildren, g_cap_children;

static Child *child_find(const BorgProcId *id) {
    for (size_t i = 0; i < g_nchildren; i++)
        if (g_children[i].pid == id->pid && g_children[i].start == id->start_ticks) return &g_children[i];
    return NULL;
}

static int child_add(const Child *c) {
    AcquireSRWLockExclusive(&g_child_lock);
    int rc = 0;
    if (g_nchildren == g_cap_children) {
        size_t nc = g_cap_children ? g_cap_children * 2 : 16;
        Child *n = realloc(g_children, nc * sizeof *n);
        if (!n) rc = -ENOMEM;
        else { g_children = n; g_cap_children = nc; }
    }
    if (!rc) g_children[g_nchildren++] = *c;
    ReleaseSRWLockExclusive(&g_child_lock);
    return rc;
}

static int job_active(HANDLE job) {
    JOBOBJECT_BASIC_ACCOUNTING_INFORMATION ai;
    if (!QueryInformationJobObject(job, JobObjectBasicAccountingInformation, &ai, sizeof ai, NULL)) return 0;
    return ai.ActiveProcesses != 0;
}

int borg_proc_signal_group(const BorgProcId *id, int64_t pgid, int sig) {
    if (!id) return -EINVAL;
    if (sig != SIGINT && sig != SIGTERM && sig != SIGKILL && sig != SIGHUP && sig != SIGQUIT &&
        sig != SIGCONT && sig != SIGSTOP)
        return -EINVAL;
    if (id->boot_hash != boot_hash()) return -ESRCH;
    AcquireSRWLockExclusive(&g_child_lock);
    int rc = 0;
    Child *c = child_find(id);
    if (!c || c->reaped || WaitForSingleObject(c->proc, 0) != WAIT_TIMEOUT) {
        rc = c ? -ESRCH : (borg_proc_verify_alive(id) == 1 ? -EPERM : -ESRCH);
    } else if (pgid != (int64_t)c->pid) {
        rc = -EPERM;
    } else if (sig == SIGCONT || sig == SIGSTOP) {
        rc = -ENOTSUP;
    } else if (sig == SIGINT) {
        if (c->no_console) rc = -ENOTSUP;
        else if (!GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, c->pid)) rc = last_err();
    } else {
        c->killed_sig = sig;
        if (!TerminateJobObject(c->job, BORG_KILL_BASE + (unsigned)sig)) { rc = last_err(); c->killed_sig = 0; }
    }
    ReleaseSRWLockExclusive(&g_child_lock);
    return rc;
}

int borg_proc_try_wait(const BorgProcId *id, BorgExitStatus *out_status) {
    if (!id || !out_status) return -EINVAL;
    if (id->boot_hash != boot_hash()) return -ESRCH;
    AcquireSRWLockExclusive(&g_child_lock);
    int rc = 0;
    Child *c = child_find(id);
    if (!c) {
        rc = -ESRCH;
    } else if (c->reaped) {
        rc = -ECHILD;
    } else if (WaitForSingleObject(c->proc, 0) == WAIT_TIMEOUT) {
        out_status->state = BORG_PROC_RUNNING;
        out_status->code = 0;
    } else {
        DWORD code = 0;
        GetExitCodeProcess(c->proc, &code);
        if (c->killed_sig && code == BORG_KILL_BASE + (unsigned)c->killed_sig) {
            out_status->state = BORG_PROC_SIGNALED;
            out_status->code = c->killed_sig;
        } else if (code == STATUS_CONTROL_C_EXIT) {
            out_status->state = BORG_PROC_SIGNALED;
            out_status->code = SIGINT;
        } else {
            out_status->state = BORG_PROC_EXITED;
            out_status->code = (int32_t)code;
        }
        CloseHandle(c->proc);
        c->proc = NULL;
        c->reaped = 1;
        /* Keep a job alive while grandchildren still run in it. */
        if (!job_active(c->job)) {
            CloseHandle(c->job);
            *c = g_children[--g_nchildren];
        }
    }
    ReleaseSRWLockExclusive(&g_child_lock);
    return rc;
}

int64_t borg_proc_rss_bytes(const BorgProcId *id) {
    if (!id) return -EINVAL;
    if (id->boot_hash != boot_hash()) return -ESRCH;
    HANDLE h;
    uint64_t start;
    int rc = open_live(id->pid, PROCESS_VM_READ, &h, &start);
    if (rc == -EACCES) rc = open_live(id->pid, 0, &h, &start);
    if (rc) return rc;
    int64_t out = -ESRCH;
    PROCESS_MEMORY_COUNTERS pmc;
    if (start == id->start_ticks) {
        out = GetProcessMemoryInfo(h, &pmc, sizeof pmc) ? (int64_t)pmc.WorkingSetSize : last_err();
    }
    CloseHandle(h);
    return out;
}

/* argv -> command line following the CommandLineToArgvW quoting rules. */
static wchar_t *build_cmdline(const char *const *argv) {
    size_t cap = 1;
    for (size_t i = 0; argv[i]; i++) cap += strlen(argv[i]) * 2 + 3;
    char *s = malloc(cap), *w = s;
    if (!s) return NULL;
    for (size_t i = 0; argv[i]; i++) {
        const char *a = argv[i];
        if (i) *w++ = ' ';
        int quote = !*a || strpbrk(a, " \t\n\v\"") != NULL;
        if (!quote) { size_t l = strlen(a); memcpy(w, a, l); w += l; continue; }
        *w++ = '"';
        for (const char *p = a;; p++) {
            size_t bs = 0;
            while (*p == '\\') { bs++; p++; }
            if (!*p) { while (bs--) { *w++ = '\\'; *w++ = '\\'; } break; }
            if (*p == '"') { bs = bs * 2 + 1; }
            while (bs--) *w++ = '\\';
            *w++ = *p;
        }
        *w++ = '"';
    }
    *w = 0;
    wchar_t *r = wide(s);
    free(s);
    return r;
}

static wchar_t *build_env(const char *const *envp) {
    size_t total = 1;
    wchar_t **parts = NULL;
    size_t n = 0;
    while (envp[n]) n++;
    parts = calloc(n ? n : 1, sizeof *parts);
    if (!parts) return NULL;
    for (size_t i = 0; i < n; i++) {
        if (!(parts[i] = wide(envp[i]))) goto fail;
        total += wcslen(parts[i]) + 1;
    }
    wchar_t *block = malloc((total + 1) * sizeof *block), *p = block;
    if (!block) goto fail;
    for (size_t i = 0; i < n; i++) {
        size_t l = wcslen(parts[i]) + 1;
        memcpy(p, parts[i], l * sizeof *p);
        p += l;
    }
    *p++ = 0;
    if (n == 0) *p = 0;
    for (size_t i = 0; i < n; i++) free(parts[i]);
    free(parts);
    return block;
fail:
    for (size_t i = 0; i < n; i++) free(parts[i]);
    free(parts);
    return NULL;
}

static volatile LONG g_pipe_counter;

/* Parent end: overlapped named pipe; child end: synchronous inheritable. */
static int make_pipe(int child_reads, HANDLE *parent, HANDLE *child) {
    wchar_t name[128];
    uint64_t r;
    int rc = borg_csprng(&r, sizeof r);
    if (rc) return rc;
    swprintf(name, 128, L"\\\\.\\pipe\\borg-sys-%lu-%ld-%016llx", GetCurrentProcessId(),
             InterlockedIncrement(&g_pipe_counter), (unsigned long long)r);
    /* SetNamedPipeHandleState needs FILE_WRITE_ATTRIBUTES, even on stdout
     * and stderr. Only the parent needs duplex access; keep the inherited
     * end synchronous and one-way. */
    HANDLE p = CreateNamedPipeW(name, PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED | FILE_FLAG_FIRST_PIPE_INSTANCE,
                                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS, 1,
                                65536, 65536, 0, NULL);
    if (p == INVALID_HANDLE_VALUE) return last_err();
    SECURITY_ATTRIBUTES sa = {sizeof sa, NULL, TRUE};
    HANDLE c = CreateFileW(name, child_reads ? GENERIC_READ : GENERIC_WRITE, 0, &sa, OPEN_EXISTING, 0, NULL);
    if (c == INVALID_HANDLE_VALUE) {
        int e = last_err();
        CloseHandle(p);
        return e;
    }
    *parent = p;
    *child = c;
    return 0;
}

static wchar_t *resolve_exe_w(const char *path) {
    wchar_t *w = wide(path);
    if (!w) return NULL;
    if (wcspbrk(w, L"\\/:")) {
        DWORD a = GetFileAttributesW(w);
        if (a == INVALID_FILE_ATTRIBUTES || (a & FILE_ATTRIBUTE_DIRECTORY)) { free(w); SetLastError(ERROR_FILE_NOT_FOUND); return NULL; }
        return w;
    }
    DWORD n = SearchPathW(NULL, w, L".exe", 0, NULL, NULL);
    wchar_t *full = n ? malloc(n * sizeof *full) : NULL;
    if (!full || !SearchPathW(NULL, w, L".exe", n, full, NULL)) {
        free(full);
        free(w);
        SetLastError(ERROR_FILE_NOT_FOUND);
        return NULL;
    }
    free(w);
    return full;
}

int borg_proc_spawn(const BorgSpawnOpts *opts, BorgProc *out_proc) {
    if (!opts || !out_proc || !opts->path || !opts->argv || !opts->argv[0]) return -EINVAL;
    const uint32_t modes[3] = {opts->stdin_mode, opts->stdout_mode, opts->stderr_mode};
    for (int i = 0; i < 3; i++)
        if (modes[i] > BORG_STDIO_NULL) return -EINVAL;
    if (opts->flags & ~(uint32_t)(BORG_SPAWN_NEW_SESSION | BORG_SPAWN_PDEATHSIG)) return -EINVAL;
    if (opts->rlimit_nofile) return -ENOTSUP; /* Windows has no per-process handle cap */

    int rc = 0;
    wchar_t *exe = NULL, *cmd = NULL, *env = NULL, *cwd = NULL;
    HANDLE parent[3] = {NULL, NULL, NULL}, child[3] = {NULL, NULL, NULL}, job = NULL;
    LPPROC_THREAD_ATTRIBUTE_LIST attrs = NULL;
    PROCESS_INFORMATION pi = {0};
    static const DWORD std_ids[3] = {STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE};

    if (!(exe = resolve_exe_w(opts->path))) { rc = last_err(); goto out; }
    if (!(cmd = build_cmdline(opts->argv))) { rc = -ENOMEM; goto out; }
    if (opts->envp && !(env = build_env(opts->envp))) { rc = -ENOMEM; goto out; }
    if (opts->cwd && !(cwd = wide(opts->cwd))) { rc = -EINVAL; goto out; }

    for (int i = 0; i < 3; i++) {
        if (modes[i] == BORG_STDIO_PIPE) {
            if ((rc = make_pipe(i == 0, &parent[i], &child[i]))) goto out;
        } else if (modes[i] == BORG_STDIO_NULL) {
            SECURITY_ATTRIBUTES sa = {sizeof sa, NULL, TRUE};
            child[i] = CreateFileW(L"NUL", GENERIC_READ | GENERIC_WRITE, FILE_SHARE_READ | FILE_SHARE_WRITE, &sa,
                                   OPEN_EXISTING, 0, NULL);
            if (child[i] == INVALID_HANDLE_VALUE) { child[i] = NULL; rc = last_err(); goto out; }
        } else {
            HANDLE s = GetStdHandle(std_ids[i]);
            if (s && s != INVALID_HANDLE_VALUE &&
                !DuplicateHandle(GetCurrentProcess(), s, GetCurrentProcess(), &child[i], 0, TRUE,
                                 DUPLICATE_SAME_ACCESS))
                child[i] = NULL;
        }
    }

    /* Inherit exactly the stdio handles, nothing else. */
    HANDLE list[3];
    DWORD nlist = 0;
    for (int i = 0; i < 3; i++) if (child[i]) list[nlist++] = child[i];
    SIZE_T asz = 0;
    InitializeProcThreadAttributeList(NULL, 1, 0, &asz);
    if (!(attrs = malloc(asz)) || !InitializeProcThreadAttributeList(attrs, 1, 0, &asz)) {
        free(attrs);
        attrs = NULL;
        rc = -ENOMEM;
        goto out;
    }
    if (nlist && !UpdateProcThreadAttribute(attrs, 0, PROC_THREAD_ATTRIBUTE_HANDLE_LIST, list,
                                            nlist * sizeof(HANDLE), NULL, NULL)) {
        rc = last_err();
        goto out;
    }

    if (!(job = CreateJobObjectW(NULL, NULL))) { rc = last_err(); goto out; }
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION li;
    memset(&li, 0, sizeof li);
    if (opts->flags & BORG_SPAWN_PDEATHSIG) li.BasicLimitInformation.LimitFlags |= JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    if (opts->rlimit_as_bytes) {
        li.BasicLimitInformation.LimitFlags |= JOB_OBJECT_LIMIT_PROCESS_MEMORY;
        li.ProcessMemoryLimit = (SIZE_T)opts->rlimit_as_bytes;
    }
    if (li.BasicLimitInformation.LimitFlags &&
        !SetInformationJobObject(job, JobObjectExtendedLimitInformation, &li, sizeof li)) {
        rc = last_err();
        goto out;
    }

    STARTUPINFOEXW si;
    memset(&si, 0, sizeof si);
    si.StartupInfo.cb = sizeof si;
    si.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    si.StartupInfo.hStdInput = child[0];
    si.StartupInfo.hStdOutput = child[1];
    si.StartupInfo.hStdError = child[2];
    si.lpAttributeList = attrs;
    DWORD cflags = CREATE_SUSPENDED | CREATE_UNICODE_ENVIRONMENT | EXTENDED_STARTUPINFO_PRESENT |
                   CREATE_NEW_PROCESS_GROUP;
    if (opts->flags & BORG_SPAWN_NEW_SESSION) {
        cflags |= (modes[1] != BORG_STDIO_INHERIT && modes[2] != BORG_STDIO_INHERIT) ? CREATE_NO_WINDOW : DETACHED_PROCESS;
    }
    if (!CreateProcessW(exe, cmd, NULL, NULL, nlist ? TRUE : FALSE, cflags, env, cwd, &si.StartupInfo, &pi)) {
        rc = last_err();
        goto out;
    }
    uint64_t start = 0;
    if (!AssignProcessToJobObject(job, pi.hProcess) || (rc = handle_start(pi.hProcess, &start))) {
        if (!rc) rc = last_err();
        TerminateProcess(pi.hProcess, 1);
        CloseHandle(pi.hProcess);
        CloseHandle(pi.hThread);
        goto out;
    }
    Child c = {pi.dwProcessId, start, pi.hProcess, job, (opts->flags & BORG_SPAWN_NEW_SESSION) != 0, 0, 0};
    if ((rc = child_add(&c))) {
        TerminateProcess(pi.hProcess, 1);
        CloseHandle(pi.hProcess);
        CloseHandle(pi.hThread);
        goto out;
    }
    ResumeThread(pi.hThread);
    CloseHandle(pi.hThread);
    job = NULL; /* owned by the child table */
    out_proc->id.pid = pi.dwProcessId;
    out_proc->id.start_ticks = start;
    out_proc->id.boot_hash = boot_hash();
    out_proc->pgid = pi.dwProcessId;
    out_proc->stdin_fd = parent[0] ? FDH(parent[0]) : BORG_FD_INVALID;
    out_proc->stdout_fd = parent[1] ? FDH(parent[1]) : BORG_FD_INVALID;
    out_proc->stderr_fd = parent[2] ? FDH(parent[2]) : BORG_FD_INVALID;
    parent[0] = parent[1] = parent[2] = NULL;
out:
    for (int i = 0; i < 3; i++) {
        if (parent[i]) CloseHandle(parent[i]);
        if (child[i]) CloseHandle(child[i]);
    }
    if (job) CloseHandle(job);
    if (attrs) { DeleteProcThreadAttributeList(attrs); free(attrs); }
    free(exe);
    free(cmd);
    free(env);
    free(cwd);
    return rc;
}

/* ------------------------------------------------------------------- ipc */
typedef struct Listener {
    struct Listener *next;
    HANDLE pipe, spare;
    HANDLE event;
    OVERLAPPED ov;
    int pending;
    wchar_t *name;
    PSECURITY_DESCRIPTOR sd;
} Listener;

/* The daemon polls the listener itself as an i32. Return its waitable event
 * HANDLE, not a pointer to the private OVERLAPPED state. */
static SRWLOCK listeners_lock = SRWLOCK_INIT;
static Listener *listeners;

static Listener **listener_slot(BorgFd fd) {
    Listener **slot = &listeners;
    while (*slot && (*slot)->event != H(fd)) slot = &(*slot)->next;
    return slot;
}

static int user_sid(HANDLE token, TOKEN_USER **out) { /* *out: malloc'd */
    DWORD n = 0;
    GetTokenInformation(token, TokenUser, NULL, 0, &n);
    TOKEN_USER *tu = n ? malloc(n) : NULL;
    if (!tu || !GetTokenInformation(token, TokenUser, tu, n, &n)) { free(tu); return -EACCES; }
    *out = tu;
    return 0;
}

static int process_user(DWORD pid, TOKEN_USER **out) {
    HANDLE p = pid == GetCurrentProcessId() ? GetCurrentProcess()
                                            : OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, FALSE, pid);
    if (!p) return -EPERM;
    HANDLE tok;
    int rc = OpenProcessToken(p, TOKEN_QUERY, &tok) ? 0 : -EPERM;
    if (!rc) {
        rc = user_sid(tok, out);
        CloseHandle(tok);
    }
    if (pid != GetCurrentProcessId()) CloseHandle(p);
    return rc;
}

/* 1 when `pid` runs as our user, 0 when not, <0 on error. */
static int same_user(DWORD pid, uint32_t *rid) {
    TOKEN_USER *me = NULL, *them = NULL;
    int rc = process_user(GetCurrentProcessId(), &me);
    if (!rc) rc = process_user(pid, &them);
    if (!rc) {
        rc = EqualSid(me->User.Sid, them->User.Sid) ? 1 : 0;
        if (rid) {
            PUCHAR cnt = GetSidSubAuthorityCount(them->User.Sid);
            *rid = *cnt ? *GetSidSubAuthority(them->User.Sid, *cnt - 1u) : 0;
        }
    } else if (rc == -EPERM) {
        rc = 0; /* can't even open it: certainly not ours to trust */
    }
    free(me);
    free(them);
    return rc;
}

static wchar_t *pipe_name(const char *path) {
    if (!path || !*path) return NULL;
    if (!strncmp(path, "\\\\.\\pipe\\", 9)) return wide(path);
    wchar_t *w = wide(path);
    if (!w) return NULL;
    /* Keep simple pipe names intact. Filesystem paths may exceed the pipe
     * limit, and replacing separators with '_' aliases distinct endpoints. */
    wchar_t name[40];
    const wchar_t *suffix = w;
    if (wcspbrk(w, L"\\/:") || wcslen(w) > 247) {
        for (wchar_t *p = w; *p; p++) if (*p == L'/') *p = L'\\';
        uint64_t h = fnv1a64(w, wcslen(w) * sizeof *w);
        swprintf(name, 40, L"borg-path-%016llx", (unsigned long long)h);
        suffix = name;
    }
    wchar_t *n = wcat(L"\\\\.\\pipe\\", suffix);
    free(w);
    return n;
}

/* A client's waiting read counts against WriteQuotaAvailable. With a 64 KB
 * buffer, a 64 KB read leaves 0, so borg_libc_win32 saw a full pipe and never
 * wrote the reply. Stay well above the read sizes clients use: this is a limit,
 * Windows takes the memory only for bytes that wait. */
#define IPC_OUT_BUFFER (64 * 1024 * 1024)

static HANDLE listener_pipe(Listener *l, int first) {
    SECURITY_ATTRIBUTES sa = {sizeof sa, l->sd, FALSE};
    return CreateNamedPipeW(l->name,
                            PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED | (first ? FILE_FLAG_FIRST_PIPE_INSTANCE : 0),
                            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                            PIPE_UNLIMITED_INSTANCES, IPC_OUT_BUFFER, 65536, 0, &sa);
}

static int listener_instance(Listener *l, int first) {
    l->pipe = l->spare ? l->spare : listener_pipe(l, first);
    l->spare = NULL;
    if (l->pipe == INVALID_HANDLE_VALUE) {
        l->pipe = NULL;
        DWORD e = GetLastError();
        return first && e == ERROR_ACCESS_DENIED ? -EADDRINUSE : werr(e);
    }
    memset(&l->ov, 0, sizeof l->ov);
    l->ov.hEvent = l->event;
    ResetEvent(l->event);
    DWORD e = ConnectNamedPipe(l->pipe, &l->ov) ? ERROR_PIPE_CONNECTED : GetLastError();
    l->pending = e == ERROR_IO_PENDING;
    if (e == ERROR_PIPE_CONNECTED || e == ERROR_NO_DATA) {
        /* A client may have already closed. Keep the listener ready so
         * accept can reject the stale peer and advance to the next pipe. */
        SetEvent(l->event);
    } else if (!l->pending) {
        CloseHandle(l->pipe);
        l->pipe = NULL;
        return werr(e);
    }
    /* A status probe can connect and immediately issue a separate RPC before
     * the daemon wakes. A second instance can take it without blocking the
     * client; ConnectNamedPipe reports ERROR_PIPE_CONNECTED on promotion. */
    l->spare = listener_pipe(l, 0);
    if (l->spare == INVALID_HANDLE_VALUE) l->spare = NULL;
    return 0;
}

static void listener_free(Listener *l) {
    if (l->spare) CloseHandle(l->spare);
    if (l->pipe) {
        if (l->pending) {
            DWORD n;
            CancelIoEx(l->pipe, &l->ov);
            GetOverlappedResult(l->pipe, &l->ov, &n, TRUE);
        }
        CloseHandle(l->pipe);
    }
    if (l->event) CloseHandle(l->event);
    if (l->sd) LocalFree(l->sd);
    free(l->name);
    free(l);
}

int borg_ipc_listen(const char *path, BorgFd *out_fd) {
    if (!out_fd) return -EINVAL;
    Listener *l = calloc(1, sizeof *l);
    if (!l) return -ENOMEM;
    int rc = 0;
    TOKEN_USER *me = NULL;
    wchar_t *sid = NULL;
    if (!(l->name = pipe_name(path))) { rc = -EINVAL; goto fail; }
    if (wcslen(l->name) > 256) { rc = -ENAMETOOLONG; goto fail; }
    if ((rc = process_user(GetCurrentProcessId(), &me))) goto fail;
    if (!ConvertSidToStringSidW(me->User.Sid, &sid)) { rc = last_err(); goto fail; }
    wchar_t sddl[256];
    swprintf(sddl, 256, L"D:P(A;;GA;;;%ls)", sid); /* only our user, nothing inherited */
    if (!ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl, SDDL_REVISION_1, &l->sd, NULL)) {
        rc = last_err();
        goto fail;
    }
    if (!(l->event = CreateEventW(NULL, TRUE, FALSE, NULL))) { rc = last_err(); goto fail; }
    /* FILE_FLAG_FIRST_PIPE_INSTANCE is the race-free guard; this probe (which
     * doesn't consume an instance) also covers hosts that don't enforce it. */
    if (WaitNamedPipeW(l->name, 1) || GetLastError() != ERROR_FILE_NOT_FOUND) { rc = -EADDRINUSE; goto fail; }
    if ((rc = listener_instance(l, 1))) goto fail;
    LocalFree(sid);
    free(me);
    AcquireSRWLockExclusive(&listeners_lock);
    l->next = listeners;
    listeners = l;
    *out_fd = FDH(l->event);
    ReleaseSRWLockExclusive(&listeners_lock);
    return 0;
fail:
    if (sid) LocalFree(sid);
    free(me);
    listener_free(l);
    return rc;
}

static int listener_accept(Listener *l, BorgFd *out_client_fd, uint32_t *out_peer_uid,
                           uint32_t *out_peer_pid) {
    if (!l->pipe) {
        int rc = listener_instance(l, 0);
        if (rc) return rc;
    }
    if (l->pending) {
        DWORD n;
        if (!GetOverlappedResult(l->pipe, &l->ov, &n, FALSE)) {
            DWORD e = GetLastError();
            if (e == ERROR_IO_INCOMPLETE) return -EAGAIN;
            /* Client vanished before we saw it: recycle the instance. */
            CloseHandle(l->pipe);
            l->pipe = NULL;
            int rc = listener_instance(l, 0);
            return rc ? rc : -EAGAIN;
        }
        l->pending = 0;
    }
    HANDLE client = l->pipe;
    ULONG pid = 0;
    uint32_t rid = 0;
    int same = GetNamedPipeClientProcessId(client, &pid) ? same_user(pid, &rid) : last_err();
    l->pipe = NULL;
    int next = listener_instance(l, 0);
    if (same != 1) {
        DisconnectNamedPipe(client);
        CloseHandle(client);
        return same < 0 ? same : -EPERM;
    }
    (void)next; /* a failed re-arm is retried by the next accept */
    *out_client_fd = FDH(client);
    if (out_peer_uid) *out_peer_uid = rid;
    if (out_peer_pid) *out_peer_pid = pid;
    return 0;
}

int borg_ipc_accept(BorgFd listen_fd, BorgFd *out_client_fd, uint32_t *out_peer_uid,
                    uint32_t *out_peer_pid) {
    if (!out_client_fd) return -EINVAL;
    AcquireSRWLockExclusive(&listeners_lock);
    Listener *l = *listener_slot(listen_fd);
    int rc = l ? listener_accept(l, out_client_fd, out_peer_uid, out_peer_pid) : -EBADF;
    ReleaseSRWLockExclusive(&listeners_lock);
    return rc;
}

int borg_ipc_accept_wait_handle(BorgFd listen_fd, BorgFd *out_handle) {
    if (!out_handle) return -EINVAL;
    AcquireSRWLockShared(&listeners_lock);
    int valid = *listener_slot(listen_fd) != NULL;
    ReleaseSRWLockShared(&listeners_lock);
    if (!valid) return -EBADF;
    *out_handle = listen_fd;
    return 0;
}

int borg_ipc_close_listener(BorgFd listen_fd) {
    AcquireSRWLockExclusive(&listeners_lock);
    Listener **slot = listener_slot(listen_fd);
    Listener *l = *slot;
    if (l) *slot = l->next;
    ReleaseSRWLockExclusive(&listeners_lock);
    if (!l) return -EBADF;
    listener_free(l);
    return 0;
}

int borg_ipc_connect(const char *path, BorgFd *out_fd) {
    if (!out_fd) return -EINVAL;
    wchar_t *name = pipe_name(path);
    if (!name) return -EINVAL;
    /* A busy listener is live. Let the TUI retry on its own deadline. */
    HANDLE h = CreateFileW(name, GENERIC_READ | GENERIC_WRITE, 0, NULL, OPEN_EXISTING,
                           FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION, NULL);
    DWORD e = GetLastError();
    free(name);
    if (h == INVALID_HANDLE_VALUE) return e == ERROR_PIPE_BUSY ? -EAGAIN : werr(e);
    /* Refuse a server squatting on the name under another account. */
    ULONG spid = 0;
    int same = GetNamedPipeServerProcessId(h, &spid) ? same_user(spid, NULL) : last_err();
    if (same != 1) {
        CloseHandle(h);
        return same < 0 ? same : -EPERM;
    }
    *out_fd = FDH(h);
    return 0;
}

int borg_ipc_set_nonblocking(BorgFd fd, int enabled) {
    if (is_socket(fd)) {
        u_long mode = enabled ? 1 : 0;
        return ioctlsocket((SOCKET)(uintptr_t)fd, FIONBIO, &mode) == 0 ? 0 : werr((DWORD)WSAGetLastError());
    }
    /* Keep OVERLAPPED named pipes in PIPE_WAIT mode; borg_libc_win32 implements non-blocking
     * I/O via PeekNamedPipe / WriteQuotaAvailable + OVERLAPPED. Mixing PIPE_NOWAIT with
     * FILE_FLAG_OVERLAPPED causes spurious ERROR_NO_DATA disconnects on multi-chunk transfers. */
    DWORD mode = PIPE_READMODE_BYTE | PIPE_WAIT;
    return SetNamedPipeHandleState(H(fd), &mode, NULL, NULL) ? 0 : last_err();
}

/* -------------------------------------------------------------------- fs */
static int write_file_all(HANDLE h, const void *data, size_t len) {
    const unsigned char *p = data;
    while (len) {
        DWORD n = 0, chunk = len > 0x40000000u ? 0x40000000u : (DWORD)len;
        if (!WriteFile(h, p, chunk, &n, NULL)) return last_err();
        p += n;
        len -= n;
    }
    return 0;
}

int borg_fs_write_atomic(const char *path, const void *data, size_t len, uint32_t mode) {
    (void)mode;
    if (!path || !*path || (!data && len)) return -EINVAL;
    uint64_t r;
    int rc = borg_csprng(&r, sizeof r);
    if (rc) return rc;
    size_t tl = strlen(path) + 64;
    char *tmp = malloc(tl);
    if (!tmp) return -ENOMEM;
    snprintf(tmp, tl, "%s.tmp.%lu.%016llx", path, GetCurrentProcessId(), (unsigned long long)r);
    wchar_t *wt = wide(tmp), *wp = wide(path);
    free(tmp);
    if (!wt || !wp) { free(wt); free(wp); return -EINVAL; }
    HANDLE h = CreateFileW(wt, GENERIC_WRITE, 0, NULL, CREATE_NEW, FILE_ATTRIBUTE_NORMAL, NULL);
    if (h == INVALID_HANDLE_VALUE) { rc = last_err(); goto done; }
    if ((rc = write_file_all(h, data, len)) == 0 && !FlushFileBuffers(h)) rc = last_err();
    CloseHandle(h);
    if (!rc && !MoveFileExW(wt, wp, MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH)) rc = last_err();
    if (rc) DeleteFileW(wt);
done:
    free(wt);
    free(wp);
    return rc;
}

int borg_fs_flock_open(const char *path, BorgFd *out_fd) {
    if (!path || !out_fd) return -EINVAL;
    wchar_t *w = wide(path);
    if (!w) return -EINVAL;
    HANDLE h = CreateFileW(w, GENERIC_READ | GENERIC_WRITE, FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                           NULL, OPEN_ALWAYS, FILE_ATTRIBUTE_NORMAL, NULL);
    free(w);
    if (h == INVALID_HANDLE_VALUE) return last_err();
    *out_fd = FDH(h);
    return 0;
}

static int lock_handle(HANDLE h, DWORD flags) {
    OVERLAPPED ov;
    memset(&ov, 0, sizeof ov);
    return LockFileEx(h, flags, 0, MAXDWORD, MAXDWORD, &ov) ? 0 : last_err();
}

int borg_fs_flock_try(BorgFd fd) {
    return lock_handle(H(fd), LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY);
}

int borg_fs_flock_unlock(BorgFd fd) {
    OVERLAPPED ov;
    memset(&ov, 0, sizeof ov);
    return UnlockFileEx(H(fd), 0, MAXDWORD, MAXDWORD, &ov) ? 0 : last_err();
}

int borg_fs_mkdir_p(const char *path, uint32_t mode) {
    (void)mode;
    wchar_t *w = wide(path);
    if (!w || !*w) { free(w); return -EINVAL; }
    for (wchar_t *p = w; *p; p++) if (*p == L'/') *p = L'\\';
    size_t n = wcslen(w), i = 0;
    /* Skip the root: "C:\", "\\server\share\" or a leading "\". */
    if (n >= 2 && w[1] == L':') i = 2;
    else if (n >= 2 && w[0] == L'\\' && w[1] == L'\\') {
        int seps = 0;
        for (i = 2; i < n && seps < 2; i++) if (w[i] == L'\\') seps++;
    }
    int rc = 0;
    for (; i <= n && !rc; i++) {
        if (w[i] != L'\\' && w[i] != 0) continue;
        if (i == 0 || w[i - 1] == L'\\' || w[i - 1] == L':') continue;
        wchar_t c = w[i];
        w[i] = 0;
        if (!CreateDirectoryW(w, NULL)) {
            DWORD e = GetLastError();
            if (e != ERROR_ALREADY_EXISTS) rc = werr(e);
            else {
                DWORD a = GetFileAttributesW(w);
                if (a == INVALID_FILE_ATTRIBUTES) rc = last_err();
                else if (!(a & FILE_ATTRIBUTE_DIRECTORY)) rc = -ENOTDIR;
            }
        }
        w[i] = c;
    }
    free(w);
    return rc;
}

/* -------------------------------------------------------------- keychain */
#define KCW_MAGIC "BORGKCW1"
#define KCW_MAX_FILE (64u << 20)
static const char kcw_entropy[] = "borg-keychain-v1";

typedef struct {
    char *file;
    HANDLE lock;
} KcStore;

static void kc_close(KcStore *s) {
    if (s->lock) CloseHandle(s->lock);
    free(s->file);
}

static int kc_open(KcStore *s, int exclusive) {
    s->file = NULL;
    s->lock = NULL;
    wchar_t *base = NULL;
    DWORD n = GetEnvironmentVariableW(L"LOCALAPPDATA", NULL, 0);
    if (!n) return -ENOENT;
    if (!(base = malloc(n * sizeof *base)) || !GetEnvironmentVariableW(L"LOCALAPPDATA", base, n)) {
        free(base);
        return -ENOENT;
    }
    int u8 = WideCharToMultiByte(CP_UTF8, 0, base, -1, NULL, 0, NULL, NULL);
    char *b8 = u8 > 0 ? malloc((size_t)u8 + 32) : NULL;
    if (!b8 || WideCharToMultiByte(CP_UTF8, 0, base, -1, b8, u8, NULL, NULL) != u8) {
        free(base);
        free(b8);
        return -EINVAL;
    }
    free(base);
    strcat(b8, "\\borg");
    int rc = borg_fs_mkdir_p(b8, 0700);
    size_t l = strlen(b8);
    char *lock = malloc(l + 20);
    s->file = malloc(l + 20);
    if (rc || !lock || !s->file) {
        free(b8);
        free(lock);
        kc_close(s);
        return rc ? rc : -ENOMEM;
    }
    snprintf(lock, l + 20, "%s\\keychain.lock", b8);
    snprintf(s->file, l + 20, "%s\\keychain.dpapi", b8);
    free(b8);
    BorgFd fd;
    rc = borg_fs_flock_open(lock, &fd);
    free(lock);
    if (rc) { kc_close(s); return rc; }
    s->lock = H(fd);
    if ((rc = lock_handle(s->lock, exclusive ? LOCKFILE_EXCLUSIVE_LOCK : 0))) { kc_close(s); return rc; }
    return 0;
}

static int kc_load(const KcStore *s, unsigned char **pt, size_t *pt_len) {
    *pt = NULL;
    *pt_len = 0;
    wchar_t *w = wide(s->file);
    if (!w) return -EINVAL;
    HANDLE h = CreateFileW(w, GENERIC_READ, FILE_SHARE_READ, NULL, OPEN_EXISTING, 0, NULL);
    free(w);
    if (h == INVALID_HANDLE_VALUE) return GetLastError() == ERROR_FILE_NOT_FOUND ? 0 : last_err();
    LARGE_INTEGER sz;
    unsigned char *blob = NULL;
    int rc = 0;
    if (!GetFileSizeEx(h, &sz)) { rc = last_err(); goto out; }
    if (sz.QuadPart > KCW_MAX_FILE) { rc = -EFBIG; goto out; }
    DWORD len = (DWORD)sz.QuadPart, got = 0;
    if (!(blob = malloc(len ? len : 1))) { rc = -ENOMEM; goto out; }
    while (got < len) {
        DWORD n = 0;
        if (!ReadFile(h, blob + got, len - got, &n, NULL)) { rc = last_err(); goto out; }
        if (!n) { rc = -EIO; goto out; }
        got += n;
    }
    if (len < 8 || memcmp(blob, KCW_MAGIC, 8)) { rc = -EBADMSG; goto out; }
    DATA_BLOB in = {len - 8, blob + 8}, ent = {sizeof kcw_entropy - 1, (BYTE *)kcw_entropy}, outb = {0, NULL};
    if (!CryptUnprotectData(&in, NULL, &ent, NULL, NULL, CRYPTPROTECT_UI_FORBIDDEN, &outb)) {
        rc = -EBADMSG;
        goto out;
    }
    *pt = malloc(outb.cbData ? outb.cbData : 1);
    if (*pt) {
        memcpy(*pt, outb.pbData, outb.cbData);
        *pt_len = outb.cbData;
    } else {
        rc = -ENOMEM;
    }
    SecureZeroMemory(outb.pbData, outb.cbData);
    LocalFree(outb.pbData);
out:
    free(blob);
    CloseHandle(h);
    return rc;
}

static int kc_store(const KcStore *s, const unsigned char *pt, size_t len) {
    if (len > KCW_MAX_FILE) return -E2BIG;
    DATA_BLOB in = {(DWORD)len, (BYTE *)pt}, ent = {sizeof kcw_entropy - 1, (BYTE *)kcw_entropy}, outb = {0, NULL};
    if (!CryptProtectData(&in, L"borg keychain", &ent, NULL, NULL, CRYPTPROTECT_UI_FORBIDDEN, &outb))
        return last_err();
    unsigned char *blob = malloc((size_t)outb.cbData + 8);
    int rc = -ENOMEM;
    if (blob) {
        memcpy(blob, KCW_MAGIC, 8);
        memcpy(blob + 8, outb.pbData, outb.cbData);
        rc = borg_fs_write_atomic(s->file, blob, (size_t)outb.cbData + 8, 0600);
        free(blob);
    }
    LocalFree(outb.pbData);
    return rc;
}

static int kc_check_names(const char *service, const char *account) {
    return service && account && *service && *account ? 0 : -EINVAL;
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
    size_t pl = 0, sl;
    const unsigned char *sec;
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

/* ========================================================= sleep inhibit */
typedef struct {
    HANDLE req;
    uint32_t set_mask;
    int used_es;
} WinSleepGuard;

/* Dynamically resolve PowerCreateRequest / PowerSetRequest / PowerClearRequest from kernel32.dll
 * so both MinGW UCRT64/CLANGARM64 and older SDK headers compile cleanly without extra link libs. */
typedef HANDLE (WINAPI *FnPowerCreateRequest)(REASON_CONTEXT *);
typedef BOOL (WINAPI *FnPowerSetClearRequest)(HANDLE, POWER_REQUEST_TYPE);

int borg_sleep_inhibit_begin(uint32_t flags, const char *reason, uint64_t *out_handle) {
    if (!out_handle) return -EINVAL;
    *out_handle = 0;
    if (!(flags & BORG_SLEEP_INHIBIT_SYSTEM) ||
        (flags & ~(uint32_t)(BORG_SLEEP_INHIBIT_SYSTEM | BORG_SLEEP_INHIBIT_LID)))
        return -EINVAL;

    WinSleepGuard *g = calloc(1, sizeof *g);
    if (!g) return -ENOMEM;

    HMODULE k32 = GetModuleHandleW(L"kernel32.dll");
    FnPowerCreateRequest p_create = k32 ? (FnPowerCreateRequest)(void *)GetProcAddress(k32, "PowerCreateRequest") : NULL;
    FnPowerSetClearRequest p_set = k32 ? (FnPowerSetClearRequest)(void *)GetProcAddress(k32, "PowerSetRequest") : NULL;
    if (p_create && p_set) {
        wchar_t *wreason = wide((reason && *reason) ? reason : "Borg is running active work");
        if (wreason) {
            REASON_CONTEXT ctx;
            memset(&ctx, 0, sizeof ctx);
            ctx.Version = POWER_REQUEST_CONTEXT_VERSION;
            ctx.Flags = POWER_REQUEST_CONTEXT_SIMPLE_STRING;
            ctx.Reason.SimpleReasonString = wreason;
            HANDLE h = p_create(&ctx);
            free(wreason);
            if (h && h != INVALID_HANDLE_VALUE) {
                /* 1 = PowerRequestSystemRequired, 2 = PowerRequestAwayModeRequired,
                 * 3 = PowerRequestExecutionRequired (Modern Standby S0ix). */
                if (p_set(h, (POWER_REQUEST_TYPE)1)) g->set_mask |= 1u << 1;
                if (p_set(h, (POWER_REQUEST_TYPE)3)) g->set_mask |= 1u << 3;
                if ((flags & BORG_SLEEP_INHIBIT_LID) && p_set(h, (POWER_REQUEST_TYPE)2))
                    g->set_mask |= 1u << 2;
                if (g->set_mask) {
                    g->req = h;
                } else {
                    CloseHandle(h);
                }
            }
        }
    }

    EXECUTION_STATE es = ES_CONTINUOUS | ES_SYSTEM_REQUIRED;
    if (flags & BORG_SLEEP_INHIBIT_LID) es |= ES_AWAYMODE_REQUIRED;
    if (SetThreadExecutionState(es) != 0) {
        g->used_es = 1;
    }

    if (!g->req && !g->used_es) {
        free(g);
        return -EIO;
    }
    *out_handle = (uint64_t)(uintptr_t)g;
    return 0;
}

int borg_sleep_inhibit_end(uint64_t handle) {
    if (!handle) return 0;
    WinSleepGuard *g = (WinSleepGuard *)(uintptr_t)handle;
    if (g->req) {
        HMODULE k32 = GetModuleHandleW(L"kernel32.dll");
        FnPowerSetClearRequest p_clear = k32 ? (FnPowerSetClearRequest)(void *)GetProcAddress(k32, "PowerClearRequest") : NULL;
        if (p_clear) {
            for (int t = 1; t <= 3; t++) {
                if (g->set_mask & (1u << t)) p_clear(g->req, (POWER_REQUEST_TYPE)t);
            }
        }
        CloseHandle(g->req);
    }
    if (g->used_es) {
        SetThreadExecutionState(ES_CONTINUOUS);
    }
    free(g);
    return 0;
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

static INIT_ONCE g_resolve_once = INIT_ONCE_STATIC_INIT;
static CRITICAL_SECTION g_resolve_cs;
static int g_resolve_inflight = 0;

static BOOL CALLBACK resolve_init_once(PINIT_ONCE once, PVOID param, PVOID *ctx) {
    (void)once; (void)param; (void)ctx;
    InitializeCriticalSection(&g_resolve_cs);
    WSADATA wd;
    (void)WSAStartup(MAKEWORD(2, 2), &wd);
    return TRUE;
}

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

static DWORD WINAPI resolve_worker_win32(LPVOID arg) {
    BorgResolveJob *job = (BorgResolveJob *)arg;
    char port_s[16];
    snprintf(port_s, sizeof port_s, "%u", (unsigned)job->port);
    ADDRINFOA hints;
    memset(&hints, 0, sizeof hints);
    hints.ai_family = AF_UNSPEC;
    hints.ai_socktype = SOCK_STREAM;
    ADDRINFOA *res = NULL;
    int rc = getaddrinfo(job->host, port_s, &hints, &res);

    BorgResolvedAddr v4[BORG_RESOLVE_MAX_ADDRS];
    BorgResolvedAddr v6[BORG_RESOLVE_MAX_ADDRS];
    uint32_t n4 = 0, n6 = 0;
    uint8_t first_fam = 0;
    int err = 0;

    if (rc != 0 || !res) {
        err = (rc == WSATRY_AGAIN) ? -EAGAIN : -ENOENT;
    } else {
        for (ADDRINFOA *ai = res; ai; ai = ai->ai_next) {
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
    EnterCriticalSection(&g_resolve_cs);
    if (!job->cancelled) {
        job->err = err;
        job->count = nm;
        if (nm > 0) memcpy(job->addrs, merged, nm * sizeof(BorgResolvedAddr));
        job->done = 1;
    }
    if (g_resolve_inflight > 0) g_resolve_inflight--;
    job->refs--;
    if (job->refs <= 0) do_free = 1;
    LeaveCriticalSection(&g_resolve_cs);

    if (do_free) free(job);
    return 0;
}

int borg_sys_resolve_start(const char *host, uint16_t port, uint64_t *out_handle) {
    if (out_handle) *out_handle = 0;
    if (!host || !host[0] || port == 0 || !out_handle) return -EINVAL;
    size_t hlen = strlen(host);
    if (hlen >= sizeof(((BorgResolveJob *)0)->host)) return -ENAMETOOLONG;
    InitOnceExecuteOnce(&g_resolve_once, resolve_init_once, NULL, NULL);

    EnterCriticalSection(&g_resolve_cs);
    if (g_resolve_inflight >= BORG_RESOLVE_MAX_INFLIGHT) {
        LeaveCriticalSection(&g_resolve_cs);
        return -EAGAIN;
    }
    g_resolve_inflight++;
    LeaveCriticalSection(&g_resolve_cs);

    BorgResolveJob *job = (BorgResolveJob *)calloc(1, sizeof *job);
    if (!job) {
        EnterCriticalSection(&g_resolve_cs);
        if (g_resolve_inflight > 0) g_resolve_inflight--;
        LeaveCriticalSection(&g_resolve_cs);
        return -ENOMEM;
    }
    job->refs = 2;
    job->port = port;
    memcpy(job->host, host, hlen + 1);

    HANDLE th = CreateThread(NULL, 0, resolve_worker_win32, job, 0, NULL);
    if (!th) {
        free(job);
        EnterCriticalSection(&g_resolve_cs);
        if (g_resolve_inflight > 0) g_resolve_inflight--;
        LeaveCriticalSection(&g_resolve_cs);
        return last_err();
    }
    CloseHandle(th);
    *out_handle = (uint64_t)(uintptr_t)job;
    return 0;
}

int borg_sys_resolve_poll(uint64_t handle, BorgResolvedAddr *out, uint32_t cap, uint32_t *out_count) {
    if (!handle || !out_count || (!out && cap > 0)) return -EINVAL;
    *out_count = 0;
    BorgResolveJob *job = (BorgResolveJob *)(uintptr_t)handle;
    InitOnceExecuteOnce(&g_resolve_once, resolve_init_once, NULL, NULL);
    EnterCriticalSection(&g_resolve_cs);
    if (!job->done) {
        LeaveCriticalSection(&g_resolve_cs);
        return 0;
    }
    int err = job->err;
    uint32_t n = job->count;
    if (err == 0) {
        if (n > cap) n = cap;
        if (n > 0) memcpy(out, job->addrs, n * sizeof(BorgResolvedAddr));
        *out_count = n;
    }
    LeaveCriticalSection(&g_resolve_cs);
    return err == 0 ? 1 : err;
}

void borg_sys_resolve_free(uint64_t handle) {
    if (!handle) return;
    BorgResolveJob *job = (BorgResolveJob *)(uintptr_t)handle;
    int do_free = 0;
    InitOnceExecuteOnce(&g_resolve_once, resolve_init_once, NULL, NULL);
    EnterCriticalSection(&g_resolve_cs);
    job->cancelled = 1;
    job->refs--;
    if (job->refs <= 0) do_free = 1;
    LeaveCriticalSection(&g_resolve_cs);
    if (do_free) free(job);
}
