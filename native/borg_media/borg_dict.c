/* borg_dict.c - 16 kHz PCM/WAV, level meter, VAD, microphone capture and the
 * parakeet.cpp dictation runtime (discovery, warm shared server, HTTP/CLI
 * transcription). Mirrors crates/borg-dictation. */
#if !defined(_WIN32) && !defined(_GNU_SOURCE)
#define _GNU_SOURCE
#endif
#include "borg_media.h"

#include <ctype.h>
#include <errno.h>
#include <math.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>

#ifdef _WIN32
#include <winsock2.h>
#include <ws2tcpip.h>
#include <windows.h>
typedef SOCKET sock_t;
#define BAD_SOCK INVALID_SOCKET
#define sock_close closesocket
#define PATH_SEP '\\'
#else
#include <dirent.h>
#include <dlfcn.h>
#include <fcntl.h>
#include <netdb.h>
#include <netinet/in.h>
#include <poll.h>
#include <signal.h>
#include <spawn.h>
#include <sys/file.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <unistd.h>
#ifdef __APPLE__
extern char ***_NSGetEnviron(void); /* crt_externs.h, which the iOS SDK lacks */
#define environ (*_NSGetEnviron())
#else
extern char **environ;
#endif
typedef int sock_t;
#define BAD_SOCK (-1)
#define sock_close close
#define PATH_SEP '/'
#endif

#define MAX_AUDIO_BYTES ((size_t)128 * 1024 * 1024)
#define MAX_RESPONSE_BYTES ((size_t)1024 * 1024)
#define CACHE_KEY "parakeet-v2"

/* ======================================================================
 * small utilities
 * ==================================================================== */

static double now_ms(void)
{
#ifdef _WIN32
    LARGE_INTEGER f, c;
    QueryPerformanceFrequency(&f);
    QueryPerformanceCounter(&c);
    return (double)c.QuadPart * 1000.0 / (double)f.QuadPart;
#else
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return ts.tv_sec * 1000.0 + ts.tv_nsec / 1e6;
#endif
}

static void sleep_ms(int ms)
{
#ifdef _WIN32
    Sleep((DWORD)ms);
#else
    struct timespec ts = {ms / 1000, (long)(ms % 1000) * 1000000L};
    nanosleep(&ts, NULL);
#endif
}

static int path_join(char *out, size_t cap, const char *a, const char *b)
{
    size_t la = strlen(a), lb = strlen(b);
    if (la + 1 + lb >= cap)
        return 0;
    memmove(out, a, la); /* out may alias a */
    out[la] = PATH_SEP;
    memcpy(out + la + 1, b, lb + 1);
    return 1;
}

static int is_file(const char *path)
{
#ifdef _WIN32
    DWORD a = GetFileAttributesA(path);
    return a != INVALID_FILE_ATTRIBUTES && !(a & FILE_ATTRIBUTE_DIRECTORY);
#else
    struct stat st;
    return stat(path, &st) == 0 && S_ISREG(st.st_mode);
#endif
}

static long long file_size(const char *path)
{
#ifdef _WIN32
    WIN32_FILE_ATTRIBUTE_DATA d;
    if (!GetFileAttributesExA(path, GetFileExInfoStandard, &d))
        return -1;
    return (long long)d.nFileSizeHigh << 32 | d.nFileSizeLow;
#else
    struct stat st;
    return stat(path, &st) == 0 ? (long long)st.st_size : -1;
#endif
}

static int mkdir_p(const char *path)
{
    char tmp[BORG_MEDIA_PATH_MAX];
    if (snprintf(tmp, sizeof tmp, "%s", path) >= (int)sizeof tmp)
        return BORG_E_INVAL;
    for (char *p = tmp + 1; *p; p++) {
        if (*p != '/' && *p != '\\')
            continue;
        char c = *p;
        *p = 0;
#ifdef _WIN32
        CreateDirectoryA(tmp, NULL);
#else
        mkdir(tmp, 0700);
#endif
        *p = c;
    }
#ifdef _WIN32
    if (!CreateDirectoryA(tmp, NULL) && GetLastError() != ERROR_ALREADY_EXISTS)
        return BORG_E_IO;
#else
    if (mkdir(tmp, 0700) != 0 && errno != EEXIST)
        return BORG_E_IO;
#endif
    return BORG_OK;
}

/* Whole small file into a NUL-terminated heap string. */
static char *read_text(const char *path, size_t limit)
{
    FILE *f = fopen(path, "rb");
    if (!f)
        return NULL;
    char *buf = malloc(limit + 1);
    size_t n = buf ? fread(buf, 1, limit, f) : 0;
    fclose(f);
    if (buf)
        buf[n] = 0;
    return buf;
}

static char *trim(char *s)
{
    while (isspace((unsigned char)*s))
        s++;
    size_t n = strlen(s);
    while (n && isspace((unsigned char)s[n - 1]))
        s[--n] = 0;
    return s;
}

/* Shared with borg_cua.c (hidden symbol). */
int borg_media_on_path_(const char *program, char *found, size_t cap);
#define on_path borg_media_on_path_

/* Minimal JSON helpers for flat objects (server.json, transcription
 * responses). Finds "key": at any depth; adequate for these producers. */
static const char *json_find(const char *json, const char *key)
{
    size_t klen = strlen(key);
    for (const char *p = json; (p = strchr(p, '"')); p++) {
        if (strncmp(p + 1, key, klen) || p[1 + klen] != '"')
            continue;
        const char *q = p + 2 + klen;
        while (isspace((unsigned char)*q))
            q++;
        if (*q != ':')
            continue;
        q++;
        while (isspace((unsigned char)*q))
            q++;
        return q;
    }
    return NULL;
}

static void put_utf8(char **o, unsigned cp)
{
    char *p = *o;
    if (cp < 0x80) {
        *p++ = (char)cp;
    } else if (cp < 0x800) {
        *p++ = (char)(0xC0 | cp >> 6);
        *p++ = (char)(0x80 | (cp & 63));
    } else if (cp < 0x10000) {
        *p++ = (char)(0xE0 | cp >> 12);
        *p++ = (char)(0x80 | ((cp >> 6) & 63));
        *p++ = (char)(0x80 | (cp & 63));
    } else {
        *p++ = (char)(0xF0 | cp >> 18);
        *p++ = (char)(0x80 | ((cp >> 12) & 63));
        *p++ = (char)(0x80 | ((cp >> 6) & 63));
        *p++ = (char)(0x80 | (cp & 63));
    }
    *o = p;
}

static int hex4(const char *s, unsigned *v)
{
    *v = 0;
    for (int i = 0; i < 4; i++) {
        char c = s[i];
        int d = c >= '0' && c <= '9' ? c - '0' : c >= 'a' && c <= 'f' ? c - 'a' + 10
                : c >= 'A' && c <= 'F' ? c - 'A' + 10 : -1;
        if (d < 0)
            return 0;
        *v = *v * 16 + (unsigned)d;
    }
    return 1;
}

/* Heap-allocated unescaped string value, or NULL. */
static char *json_string(const char *json, const char *key)
{
    const char *p = json_find(json, key);
    if (!p || *p != '"')
        return NULL;
    p++;
    char *out = malloc(strlen(p) + 1), *o = out;
    if (!out)
        return NULL;
    while (*p && *p != '"') {
        if (*p != '\\') {
            *o++ = *p++;
            continue;
        }
        p++;
        unsigned cp;
        switch (*p) {
        case 'n': *o++ = '\n'; break;
        case 't': *o++ = '\t'; break;
        case 'r': *o++ = '\r'; break;
        case 'b': *o++ = '\b'; break;
        case 'f': *o++ = '\f'; break;
        case 'u':
            if (!hex4(p + 1, &cp))
                goto bad;
            p += 4;
            if (cp >= 0xD800 && cp < 0xDC00 && p[1] == '\\' && p[2] == 'u') {
                unsigned lo;
                if (hex4(p + 3, &lo) && lo >= 0xDC00 && lo < 0xE000) {
                    cp = 0x10000 + ((cp - 0xD800) << 10) + (lo - 0xDC00);
                    p += 6;
                }
            }
            if (cp >= 0xD800 && cp < 0xE000)
                cp = 0xFFFD;
            put_utf8(&o, cp);
            break;
        case 0:
            goto bad;
        default: *o++ = *p; break;
        }
        p++;
    }
    if (*p != '"')
        goto bad;
    *o = 0;
    return out;
bad:
    free(out);
    return NULL;
}

static int json_uint(const char *json, const char *key, unsigned long *out)
{
    const char *p = json_find(json, key);
    if (!p || !isdigit((unsigned char)*p))
        return 0;
    *out = strtoul(p, NULL, 10);
    return 1;
}

static void json_escape(FILE *f, const char *s)
{
    fputc('"', f);
    for (; *s; s++) {
        unsigned char c = (unsigned char)*s;
        if (c == '"' || c == '\\')
            fprintf(f, "\\%c", c);
        else if (c < 0x20)
            fprintf(f, "\\u%04x", c);
        else
            fputc(c, f);
    }
    fputc('"', f);
}

/* ======================================================================
 * WAV
 * ==================================================================== */

static void le16(uint8_t *p, uint16_t v)
{
    p[0] = (uint8_t)v;
    p[1] = (uint8_t)(v >> 8);
}

static void le32(uint8_t *p, uint32_t v)
{
    for (int i = 0; i < 4; i++)
        p[i] = (uint8_t)(v >> (8 * i));
}

static uint16_t rd16(const uint8_t *p) { return (uint16_t)(p[0] | p[1] << 8); }

static uint32_t rd32(const uint8_t *p)
{
    return (uint32_t)p[0] | (uint32_t)p[1] << 8 | (uint32_t)p[2] << 16 | (uint32_t)p[3] << 24;
}

/* Header for mono audio; returns header length (44 PCM, 58 float). */
static size_t wav_header(uint8_t *h, uint32_t rate, int is_float, uint32_t frames)
{
    uint16_t bits = is_float ? 32 : 16, align = bits / 8;
    uint32_t data = frames * align;
    size_t hdr = is_float ? 58 : 44;
    memcpy(h, "RIFF", 4);
    le32(h + 4, (uint32_t)(hdr - 8 + data));
    memcpy(h + 8, "WAVEfmt ", 8);
    le32(h + 16, is_float ? 18 : 16);
    le16(h + 20, is_float ? 3 : 1);
    le16(h + 22, 1);
    le32(h + 24, rate);
    le32(h + 28, rate * align);
    le16(h + 32, align);
    le16(h + 34, bits);
    uint8_t *p = h + 36;
    if (is_float) {
        le16(p, 0); /* cbSize */
        memcpy(p + 2, "fact", 4);
        le32(p + 6, 4);
        le32(p + 10, frames);
        p += 14;
    }
    memcpy(p, "data", 4);
    le32(p + 4, data);
    return hdr;
}

static int wav_alloc(size_t count, int is_float, uint32_t rate, borg_buf *out, uint8_t **body)
{
    if (!out || !rate)
        return BORG_E_INVAL;
    memset(out, 0, sizeof *out);
    size_t width = is_float ? 4 : 2;
    if (count > (MAX_AUDIO_BYTES - 64) / width)
        return BORG_E_TOOLARGE;
    size_t hdr = is_float ? 58 : 44;
    uint8_t *buf = malloc(hdr + count * width);
    if (!buf)
        return BORG_E_NOMEM;
    wav_header(buf, rate, is_float, (uint32_t)count);
    out->data = buf;
    out->len = hdr + count * width;
    *body = buf + hdr;
    return BORG_OK;
}

int borg_audio_wav_encode_i16(const int16_t *samples, size_t count, uint32_t sample_rate,
                              borg_buf *out)
{
    if (!samples && count)
        return BORG_E_INVAL;
    uint8_t *body;
    int rc = wav_alloc(count, 0, sample_rate, out, &body);
    if (rc)
        return rc;
    for (size_t i = 0; i < count; i++)
        le16(body + i * 2, (uint16_t)samples[i]);
    return BORG_OK;
}

int borg_audio_wav_encode_f32(const float *samples, size_t count, uint32_t sample_rate,
                              int float_format, borg_buf *out)
{
    if (!samples && count)
        return BORG_E_INVAL;
    uint8_t *body;
    int rc = wav_alloc(count, float_format != 0, sample_rate, out, &body);
    if (rc)
        return rc;
    for (size_t i = 0; i < count; i++) {
        float v = samples[i];
        v = v != v ? 0.0f : v > 1.0f ? 1.0f : v < -1.0f ? -1.0f : v;
        if (float_format) {
            uint32_t bits;
            memcpy(&bits, &v, 4);
            le32(body + i * 4, bits);
        } else {
            le16(body + i * 2, (uint16_t)(int16_t)lrintf(v * 32767.0f));
        }
    }
    return BORG_OK;
}

int borg_audio_wav_write_file(const char *path, const int16_t *samples, size_t count,
                              uint32_t sample_rate)
{
    if (!path)
        return BORG_E_INVAL;
    borg_buf buf;
    int rc = borg_audio_wav_encode_i16(samples, count, sample_rate, &buf);
    if (rc)
        return rc;
    FILE *f = fopen(path, "wb");
    if (!f) {
        borg_buf_free(&buf);
        return BORG_E_IO;
    }
    size_t n = fwrite(buf.data, 1, buf.len, f);
    rc = (fclose(f) == 0 && n == buf.len) ? BORG_OK : BORG_E_IO;
    borg_buf_free(&buf);
    return rc;
}

int borg_audio_wav_parse(const uint8_t *data, size_t len, borg_wav_info *out)
{
    if (!data || !out)
        return BORG_E_INVAL;
    memset(out, 0, sizeof *out);
    if (len < 12 || memcmp(data, "RIFF", 4) || memcmp(data + 8, "WAVE", 4))
        return BORG_E_FORMAT;
    int have_fmt = 0;
    size_t pos = 12;
    while (pos + 8 <= len) {
        uint32_t size = rd32(data + pos + 4);
        const uint8_t *body = data + pos + 8;
        size_t avail = len - pos - 8;
        if (!memcmp(data + pos, "fmt ", 4)) {
            if (size < 16 || avail < 16)
                return BORG_E_FORMAT;
            out->format = rd16(body);
            out->channels = rd16(body + 2);
            out->sample_rate = rd32(body + 4);
            out->bits_per_sample = rd16(body + 14);
            if (out->format == 0xFFFE && size >= 26 && avail >= 26)
                out->format = rd16(body + 24); /* WAVE_FORMAT_EXTENSIBLE subformat */
            have_fmt = 1;
        } else if (!memcmp(data + pos, "data", 4)) {
            if (!have_fmt || !out->channels || !out->sample_rate || !out->bits_per_sample)
                return BORG_E_FORMAT;
            out->data_offset = pos + 8;
            /* Streamed recordings may carry 0 / 0xFFFFFFFF sizes. */
            out->data_len = (size == 0 || size > avail) ? avail : size;
            return BORG_OK;
        }
        if (size > avail)
            return BORG_E_FORMAT;
        pos += 8 + (size_t)size + (size & 1);
    }
    return BORG_E_FORMAT;
}

/* ======================================================================
 * level meter + VAD
 * ==================================================================== */

static float to_db(float v)
{
    float db = v > 1e-6f ? 20.0f * log10f(v) : -120.0f;
    return db < -120.0f ? -120.0f : db;
}

static void finish_level(double sumsq, float peak, size_t count, borg_audio_level *out)
{
    out->rms = count ? (float)sqrt(sumsq / (double)count) : 0.0f;
    out->peak = peak;
    out->rms_dbfs = to_db(out->rms);
    out->peak_dbfs = to_db(out->peak);
}

void borg_audio_level_i16(const int16_t *samples, size_t count, borg_audio_level *out)
{
    if (!out)
        return;
    double sumsq = 0;
    float peak = 0;
    for (size_t i = 0; samples && i < count; i++) {
        float v = samples[i] / 32768.0f;
        float a = fabsf(v);
        sumsq += (double)v * v;
        if (a > peak)
            peak = a;
    }
    finish_level(sumsq, peak, samples ? count : 0, out);
}

void borg_audio_level_f32(const float *samples, size_t count, borg_audio_level *out)
{
    if (!out)
        return;
    double sumsq = 0;
    float peak = 0;
    for (size_t i = 0; samples && i < count; i++) {
        float v = samples[i];
        if (v != v)
            v = 0;
        float a = fabsf(v);
        sumsq += (double)v * v;
        if (a > peak)
            peak = a;
    }
    finish_level(sumsq, peak, samples ? count : 0, out);
}

void borg_vad_init(borg_vad *vad)
{
    if (!vad)
        return;
    memset(vad, 0, sizeof *vad);
    vad->margin_db = 12.0f;
    vad->min_speech_dbfs = -50.0f;
    vad->attack_frames = 2;
    vad->hangover_frames = 15; /* 300 ms at 20 ms frames */
    vad->noise_floor_dbfs = -90.0f;
}

int borg_vad_process_i16(borg_vad *vad, const int16_t *frame, size_t count)
{
    if (!vad)
        return 0;
    borg_audio_level lv;
    borg_audio_level_i16(frame, count, &lv);
    float level = lv.rms_dbfs;
    float gate = vad->noise_floor_dbfs + vad->margin_db;
    if (gate < vad->min_speech_dbfs)
        gate = vad->min_speech_dbfs;
    if (level > gate) {
        if (++vad->above >= vad->attack_frames) {
            vad->speaking = 1;
            vad->hang = vad->hangover_frames;
        }
    } else {
        vad->above = 0;
        /* Track the noise floor: drop fast, rise slowly, never during speech. */
        if (level < vad->noise_floor_dbfs)
            vad->noise_floor_dbfs = level;
        else if (!vad->speaking)
            vad->noise_floor_dbfs += 0.05f * (level - vad->noise_floor_dbfs);
        if (vad->speaking) {
            if (vad->hang)
                vad->hang--;
            else
                vad->speaking = 0;
        }
    }
    return vad->speaking;
}

/* ======================================================================
 * child processes
 * ==================================================================== */

typedef struct {
#ifdef _WIN32
    HANDLE process;
    HANDLE out; /* read end of stdout, or NULL */
    DWORD pid;
#else
    pid_t pid;
    int out; /* read end of stdout, or -1 */
#endif
} child_proc;

#ifdef _WIN32
static void win_quote(char *dst, size_t cap, const char *const argv[])
{
    size_t o = 0;
    for (int i = 0; argv[i] && o + 4 < cap; i++) {
        if (i)
            dst[o++] = ' ';
        dst[o++] = '"';
        for (const char *s = argv[i]; *s && o + 3 < cap; s++) {
            if (*s == '"')
                dst[o++] = '\\';
            dst[o++] = *s;
        }
        dst[o++] = '"';
    }
    dst[o] = 0;
}

/* stdout: 1 = pipe to parent, otherwise log_path (or NUL). */
static int child_spawn(const char *const argv[], int want_pipe, const char *log_path,
                       int detached, child_proc *c)
{
    memset(c, 0, sizeof *c);
    SECURITY_ATTRIBUTES sa = {sizeof sa, NULL, TRUE};
    HANDLE rd = NULL, wr = NULL;
    if (want_pipe) {
        if (!CreatePipe(&rd, &wr, &sa, 1 << 16))
            return BORG_E_IO;
        SetHandleInformation(rd, HANDLE_FLAG_INHERIT, 0);
    } else {
        wr = CreateFileA(log_path ? log_path : "NUL", GENERIC_WRITE, FILE_SHARE_READ, &sa,
                         log_path ? CREATE_ALWAYS : OPEN_EXISTING, 0, NULL);
        if (wr == INVALID_HANDLE_VALUE)
            return BORG_E_IO;
    }
    HANDLE nul = CreateFileA("NUL", GENERIC_READ | GENERIC_WRITE, 0, &sa, OPEN_EXISTING, 0, NULL);
    char cmd[8192];
    win_quote(cmd, sizeof cmd, argv);
    STARTUPINFOA si;
    memset(&si, 0, sizeof si);
    si.cb = sizeof si;
    si.dwFlags = STARTF_USESTDHANDLES;
    si.hStdInput = nul;
    si.hStdOutput = wr;
    si.hStdError = want_pipe ? nul : wr;
    PROCESS_INFORMATION pi;
    DWORD flags = CREATE_NO_WINDOW | (detached ? CREATE_NEW_PROCESS_GROUP : 0);
    BOOL ok = CreateProcessA(NULL, cmd, NULL, NULL, TRUE, flags, NULL, NULL, &si, &pi);
    CloseHandle(wr);
    CloseHandle(nul);
    if (!ok) {
        if (rd)
            CloseHandle(rd);
        return BORG_E_UNAVAILABLE;
    }
    CloseHandle(pi.hThread);
    c->process = pi.hProcess;
    c->pid = pi.dwProcessId;
    c->out = rd;
    return BORG_OK;
}

static int child_alive(child_proc *c)
{
    return c->process && WaitForSingleObject(c->process, 0) == WAIT_TIMEOUT;
}

static void child_kill(child_proc *c, int graceful_ms)
{
    if (!c->process)
        return;
    if (c->out) {
        CloseHandle(c->out);
        c->out = NULL;
    }
    if (WaitForSingleObject(c->process, (DWORD)graceful_ms) == WAIT_TIMEOUT)
        TerminateProcess(c->process, 1);
    WaitForSingleObject(c->process, 2000);
    CloseHandle(c->process);
    c->process = NULL;
}

/* -1 error/EOF, 0 timeout, else bytes. */
static long child_read(child_proc *c, void *buf, size_t max, int timeout_ms)
{
    double deadline = now_ms() + timeout_ms;
    for (;;) {
        DWORD avail = 0;
        if (!PeekNamedPipe(c->out, NULL, 0, NULL, &avail, NULL))
            return -1;
        if (avail) {
            DWORD got = 0;
            if (!ReadFile(c->out, buf, (DWORD)(max < avail ? max : avail), &got, NULL))
                return -1;
            return (long)got;
        }
        if (now_ms() >= deadline)
            return 0;
        Sleep(2);
    }
}
#else
static int cloexec_pipe(int fds[2])
{
#ifdef __linux__
    return pipe2(fds, O_CLOEXEC);
#else
    if (pipe(fds))
        return -1;
    fcntl(fds[0], F_SETFD, FD_CLOEXEC);
    fcntl(fds[1], F_SETFD, FD_CLOEXEC);
    return 0;
#endif
}

/* Detached servers double-fork into their own session so they outlive this
 * process without leaving zombies; pipes are direct posix_spawn children. */
static int child_spawn(const char *const argv[], int want_pipe, const char *log_path,
                       int detached, child_proc *c)
{
    memset(c, 0, sizeof *c);
    c->out = -1;
    if (detached) {
        int logfd = open(log_path ? log_path : "/dev/null", O_WRONLY | O_CREAT | O_TRUNC | O_CLOEXEC,
                         0600);
        int nullfd = open("/dev/null", O_RDONLY | O_CLOEXEC);
        int fds[2] = {-1, -1};
        if (logfd < 0 || nullfd < 0 || cloexec_pipe(fds)) {
            if (logfd >= 0)
                close(logfd);
            if (nullfd >= 0)
                close(nullfd);
            return BORG_E_IO;
        }
        long maxfd = sysconf(_SC_OPEN_MAX);
        if (maxfd < 0 || maxfd > 65536)
            maxfd = 65536;
        pid_t mid = fork();
        if (mid == 0) {
            setsid();
            pid_t g = fork();
            if (g == 0) {
                dup2(nullfd, 0);
                dup2(logfd, 1);
                dup2(logfd, 2);
                for (int fd = 3; fd < maxfd; fd++)
                    close(fd);
                execv(argv[0], (char *const *)argv);
                _exit(127);
            }
            ssize_t w = write(fds[1], &g, sizeof g);
            _exit(w == (ssize_t)sizeof g && g > 0 ? 0 : 1);
        }
        close(logfd);
        close(nullfd);
        close(fds[1]);
        pid_t g = -1;
        ssize_t got = mid > 0 ? read(fds[0], &g, sizeof g) : -1;
        close(fds[0]);
        if (mid > 0)
            while (waitpid(mid, NULL, 0) < 0 && errno == EINTR) {
            }
        if (got != (ssize_t)sizeof g || g <= 0)
            return BORG_E_IO;
        c->pid = g;
        return BORG_OK;
    }
    int fds[2] = {-1, -1};
    if (want_pipe && cloexec_pipe(fds))
        return BORG_E_IO;
    posix_spawn_file_actions_t fa;
    posix_spawn_file_actions_init(&fa);
    posix_spawn_file_actions_addopen(&fa, 0, "/dev/null", O_RDONLY, 0);
    if (want_pipe)
        posix_spawn_file_actions_adddup2(&fa, fds[1], 1);
    else
        posix_spawn_file_actions_addopen(&fa, 1, log_path ? log_path : "/dev/null",
                                         O_WRONLY | O_CREAT | O_TRUNC, 0600);
    posix_spawn_file_actions_addopen(&fa, 2, "/dev/null", O_WRONLY, 0);
    pid_t pid;
    int err = posix_spawnp(&pid, argv[0], &fa, NULL, (char *const *)argv, environ);
    posix_spawn_file_actions_destroy(&fa);
    if (want_pipe)
        close(fds[1]);
    if (err) {
        if (want_pipe)
            close(fds[0]);
        return BORG_E_UNAVAILABLE;
    }
    c->pid = pid;
    c->out = want_pipe ? fds[0] : -1;
    return BORG_OK;
}

static int child_alive(child_proc *c)
{
    if (c->pid <= 0)
        return 0;
    int st;
    pid_t r = waitpid(c->pid, &st, WNOHANG);
    if (r == 0)
        return 1;
    if (r < 0 && errno == ECHILD) /* detached (not our child) */
        return kill(c->pid, 0) == 0;
    return 0;
}

static void child_kill(child_proc *c, int graceful_ms)
{
    if (c->out >= 0) {
        close(c->out);
        c->out = -1;
    }
    if (c->pid <= 0)
        return;
    kill(c->pid, SIGTERM);
    double deadline = now_ms() + graceful_ms;
    while (child_alive(c) && now_ms() < deadline)
        sleep_ms(5);
    if (child_alive(c)) {
        kill(c->pid, SIGKILL);
        waitpid(c->pid, NULL, 0);
    }
    c->pid = 0;
}

static long child_read(child_proc *c, void *buf, size_t max, int timeout_ms)
{
    struct pollfd p = {c->out, POLLIN, 0};
    int r;
    while ((r = poll(&p, 1, timeout_ms)) < 0 && errno == EINTR) {
    }
    if (r < 0)
        return -1;
    if (r == 0)
        return 0;
    ssize_t n;
    while ((n = read(c->out, buf, max)) < 0 && errno == EINTR) {
    }
    return n <= 0 ? -1 : (long)n;
}
#endif

/* ======================================================================
 * capture
 * ==================================================================== */

struct borg_audio_capture {
    child_proc child;
    borg_audio_backend backend;
    uint8_t carry; /* odd byte left from the previous read */
    int has_carry;
};

static const char *backend_program(borg_audio_backend b)
{
    switch (b) {
    case BORG_AUDIO_BACKEND_PW_RECORD: return "pw-record";
    case BORG_AUDIO_BACKEND_PAREC: return "parec";
    case BORG_AUDIO_BACKEND_ARECORD: return "arecord";
    case BORG_AUDIO_BACKEND_FFMPEG: return "ffmpeg";
    case BORG_AUDIO_BACKEND_AUTO: break;
    }
    return NULL;
}

const char *borg_audio_backend_name(borg_audio_backend b)
{
    const char *p = backend_program(b);
    return p ? p : "auto";
}

borg_audio_backend borg_audio_backend_detect(borg_audio_backend wanted)
{
    if (wanted != BORG_AUDIO_BACKEND_AUTO) {
        const char *p = backend_program(wanted);
        return p && on_path(p, NULL, 0) ? wanted : BORG_AUDIO_BACKEND_AUTO;
    }
#if defined(__linux__)
    static const borg_audio_backend order[] = {BORG_AUDIO_BACKEND_PW_RECORD,
                                               BORG_AUDIO_BACKEND_PAREC,
                                               BORG_AUDIO_BACKEND_ARECORD,
                                               BORG_AUDIO_BACKEND_FFMPEG};
#else
    static const borg_audio_backend order[] = {BORG_AUDIO_BACKEND_FFMPEG};
#endif
    for (size_t i = 0; i < sizeof order / sizeof *order; i++)
        if (on_path(backend_program(order[i]), NULL, 0))
            return order[i];
    return BORG_AUDIO_BACKEND_AUTO;
}

int borg_audio_capture_start(borg_audio_backend backend, borg_audio_capture **out)
{
    if (!out)
        return BORG_E_INVAL;
    *out = NULL;
    borg_audio_backend b = borg_audio_backend_detect(backend);
    if (b == BORG_AUDIO_BACKEND_AUTO)
        return BORG_E_UNAVAILABLE;
    /* pw-record defaults to 100 ms latency and 4 KiB stdio pipe buffering (128 ms at 16 kHz);
     * stdbuf -o0 + --latency 20ms streams ~10 ms chunks so the live voice meter stays fluid. */
    static const char *const pw_unbuf[] = {"stdbuf", "-o0", "pw-record", "--raw", "--rate", "16000",
                                           "--channels", "1", "--format", "s16", "--latency", "20ms",
                                           "-", NULL};
    static const char *const pw_raw[] = {"pw-record", "--raw", "--rate", "16000", "--channels", "1",
                                         "--format", "s16", "--latency", "20ms", "-", NULL};
    static const char *const pa[] = {"parec", "--rate=16000", "--channels=1",
                                     "--format=s16le", "--raw", "--latency-msec=20", NULL};
    static const char *const ar[] = {"arecord", "-q", "-t", "raw", "-f", "S16_LE",
                                     "-r", "16000", "-c", "1", NULL};
    static const char *const ff[] = {"ffmpeg", "-hide_banner", "-loglevel", "error", "-nostdin",
#if defined(__APPLE__)
                                     "-f", "avfoundation", "-i", ":0",
#elif defined(_WIN32)
                                     "-f", "dshow", "-i", "audio=default",
#else
                                     "-f", "alsa", "-i", "default",
#endif
                                     "-ac", "1", "-ar", "16000", "-f", "s16le",
                                     "-flush_packets", "1", "-", NULL};
    const char *const *argv = b == BORG_AUDIO_BACKEND_PW_RECORD
                                  ? (on_path("stdbuf", NULL, 0) ? pw_unbuf : pw_raw)
                              : b == BORG_AUDIO_BACKEND_PAREC   ? pa
                              : b == BORG_AUDIO_BACKEND_ARECORD ? ar
                                                                : ff;
    borg_audio_capture *cap = calloc(1, sizeof *cap);
    if (!cap)
        return BORG_E_NOMEM;
    int rc = child_spawn(argv, 1, NULL, 0, &cap->child);
    if (rc) {
        free(cap);
        return rc;
    }
    cap->backend = b;
    *out = cap;
    return BORG_OK;
}

int borg_audio_capture_read(borg_audio_capture *cap, int16_t *samples, size_t max, int timeout_ms)
{
    if (!cap || !samples || !max)
        return BORG_E_INVAL;
    if (max > (size_t)1 << 24)
        max = (size_t)1 << 24;
    uint8_t *bytes = (uint8_t *)samples;
    size_t have = 0;
    if (cap->has_carry) {
        bytes[0] = cap->carry;
        have = 1;
        cap->has_carry = 0;
    }
    long n = child_read(&cap->child, bytes + have, max * 2 - have, timeout_ms < 0 ? 0 : timeout_ms);
    if (n < 0 && !have)
        return BORG_E_IO;
    if (n > 0)
        have += (size_t)n;
    if (have & 1) {
        cap->carry = bytes[have - 1];
        cap->has_carry = 1;
        have--;
    }
    /* s16le on the wire; convert in place on big-endian hosts. */
    for (size_t i = 0; i < have / 2; i++) {
        uint16_t v = rd16(bytes + i * 2);
        memcpy(&samples[i], &v, 2);
    }
    return (int)(have / 2);
}

int borg_audio_capture_fd(const borg_audio_capture *cap)
{
#ifdef _WIN32
    (void)cap;
    return -1;
#else
    return cap ? cap->child.out : -1;
#endif
}

borg_audio_backend borg_audio_capture_backend(const borg_audio_capture *cap)
{
    return cap ? cap->backend : BORG_AUDIO_BACKEND_AUTO;
}

void borg_audio_capture_stop(borg_audio_capture *cap)
{
    if (!cap)
        return;
    child_kill(&cap->child, 3000);
    free(cap);
}

/* ======================================================================
 * parakeet.cpp runtime discovery
 * ==================================================================== */

static const struct {
    const char *id, *name, *file, *sha256;
    long long size;
} MODELS[] = {
    {"parakeet-v2", "parakeet-tdt-0.6b-v2", "tdt-0.6b-v2-q4_k.gguf",
     "417e8a8e994ec4bcce7010ab1e205f8b88291a4535ddd3152d24d0e19517bfc8", 638373152LL},
    {"parakeet-v3", "parakeet-tdt-0.6b-v3", "tdt-0.6b-v3-q4_k.gguf",
     "993d73feb4206dadda865ab25bd64b50c48dc4d013c3bf6126a721f28b1d5ee8", 675200864LL},
    {"lightweight", "parakeet-ctc-0.6b", "ctc-0.6b-q4_k.gguf",
     "439499ecceacae8309f6581f45dc2decb17e3d61e5112de4b4e4fece7483fc0e", 609898048LL},
};
static const char *const ACCEL_IDS[] = {"auto", "nvidia", "vulkan"};
static const char *const ACCEL_SUBDIRS[] = {"runtime", "runtime-nvidia", "runtime-vulkan"};

static int model_ok(borg_dict_model m) { return (unsigned)m < 3; }
static int accel_ok(borg_dict_accel a) { return (unsigned)a < 3; }

const char *borg_dict_model_id(borg_dict_model m) { return model_ok(m) ? MODELS[m].id : NULL; }
const char *borg_dict_model_name(borg_dict_model m) { return model_ok(m) ? MODELS[m].name : NULL; }
const char *borg_dict_model_file(borg_dict_model m) { return model_ok(m) ? MODELS[m].file : NULL; }
const char *borg_dict_accel_id(borg_dict_accel a) { return accel_ok(a) ? ACCEL_IDS[a] : NULL; }

int borg_dict_model_from_id(const char *id, borg_dict_model *out)
{
    for (int i = 0; id && out && i < 3; i++)
        if (!strcmp(id, MODELS[i].id)) {
            *out = (borg_dict_model)i;
            return BORG_OK;
        }
    return BORG_E_INVAL;
}

int borg_dict_accel_from_id(const char *id, borg_dict_accel *out)
{
    for (int i = 0; id && out && i < 3; i++)
        if (!strcmp(id, ACCEL_IDS[i])) {
            *out = (borg_dict_accel)i;
            return BORG_OK;
        }
    return BORG_E_INVAL;
}

/* dirs::{data_local_dir, cache_dir, runtime_dir} equivalents. */
enum { DIR_DATA, DIR_CACHE, DIR_RUNTIME };

static int base_dir(int kind, char *out, size_t cap)
{
#ifdef _WIN32
    (void)kind;
    const char *v = getenv("LOCALAPPDATA");
    return v && *v && snprintf(out, cap, "%s", v) < (int)cap;
#else
    const char *home = getenv("HOME");
#ifdef __APPLE__
    if (kind == DIR_RUNTIME)
        kind = DIR_CACHE;
    const char *sub = kind == DIR_DATA ? "Library/Application Support" : "Library/Caches";
    return home && *home && snprintf(out, cap, "%s/%s", home, sub) < (int)cap;
#else
    const char *xdg = getenv(kind == DIR_DATA ? "XDG_DATA_HOME"
                             : kind == DIR_CACHE ? "XDG_CACHE_HOME" : "XDG_RUNTIME_DIR");
    if (xdg && xdg[0] == '/')
        return snprintf(out, cap, "%s", xdg) < (int)cap;
    if (kind == DIR_RUNTIME)
        return base_dir(DIR_CACHE, out, cap);
    return home && *home &&
           snprintf(out, cap, "%s/%s", home, kind == DIR_DATA ? ".local/share" : ".cache") <
               (int)cap;
#endif
#endif
}

static int dictation_dir(int kind, const char *key, char *out, size_t cap)
{
    char base[BORG_MEDIA_PATH_MAX];
    if (!base_dir(kind, base, sizeof base))
        return 0;
    int n = kind == DIR_RUNTIME
                ? snprintf(out, cap, "%s%cborg%cdictation", base, PATH_SEP, PATH_SEP)
                : snprintf(out, cap, "%s%cborg%cdictation%c%s", base, PATH_SEP, PATH_SEP, PATH_SEP,
                           key ? key : CACHE_KEY);
    return n > 0 && (size_t)n < cap;
}

static int install_is_complete(const char *dir, borg_dict_model m, char *model_path, size_t cap)
{
    char path[BORG_MEDIA_PATH_MAX], marker[BORG_MEDIA_PATH_MAX + 8];
    if (!path_join(path, sizeof path, dir, MODELS[m].file))
        return 0;
    if (file_size(path) != MODELS[m].size)
        return 0;
    snprintf(marker, sizeof marker, "%s.sha256", path);
    char *text = read_text(marker, 256);
    int ok = text && !strcmp(trim(text), MODELS[m].sha256);
    free(text);
    if (ok)
        snprintf(model_path, cap, "%s", path);
    return ok;
}

/* Recursive search like borg-dictation's find_file. */
static int find_file(const char *root, const char *name, char *out, size_t cap, int depth)
{
    if (depth > 6)
        return 0;
#ifdef _WIN32
    char pattern[BORG_MEDIA_PATH_MAX];
    if (!path_join(pattern, sizeof pattern, root, "*"))
        return 0;
    WIN32_FIND_DATAA fd;
    HANDLE h = FindFirstFileA(pattern, &fd);
    if (h == INVALID_HANDLE_VALUE)
        return 0;
    int found = 0;
    do {
        if (!strcmp(fd.cFileName, ".") || !strcmp(fd.cFileName, ".."))
            continue;
        char path[BORG_MEDIA_PATH_MAX];
        if (!path_join(path, sizeof path, root, fd.cFileName))
            continue;
        if (fd.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY)
            found = find_file(path, name, out, cap, depth + 1);
        else if (!strcmp(fd.cFileName, name)) {
            snprintf(out, cap, "%s", path);
            found = 1;
        }
    } while (!found && FindNextFileA(h, &fd));
    FindClose(h);
    return found;
#else
    DIR *d = opendir(root);
    if (!d)
        return 0;
    int found = 0;
    struct dirent *e;
    while (!found && (e = readdir(d))) {
        if (!strcmp(e->d_name, ".") || !strcmp(e->d_name, ".."))
            continue;
        char path[BORG_MEDIA_PATH_MAX];
        if (!path_join(path, sizeof path, root, e->d_name))
            continue;
        struct stat st;
        if (stat(path, &st))
            continue;
        if (S_ISDIR(st.st_mode))
            found = find_file(path, name, out, cap, depth + 1);
        else if (S_ISREG(st.st_mode) && !strcmp(e->d_name, name)) {
            snprintf(out, cap, "%s", path);
            found = 1;
        }
    }
    closedir(d);
    return found;
#endif
}

#ifdef _WIN32
#define SERVER_NAME "parakeet-server.exe"
#define CLI_NAME "parakeet-cli.exe"
#else
#define SERVER_NAME "parakeet-server"
#define CLI_NAME "parakeet-cli"
#endif

static void probe_gpu(borg_dict_runtime *rt)
{
#if defined(__APPLE__) && defined(__aarch64__)
    rt->gpu_metal = 1;
#elif defined(__linux__)
    rt->gpu_nvidia = is_file("/proc/driver/nvidia/version");
    int render = 0;
    for (int i = 128; i < 136 && !render; i++) {
        char node[32];
        snprintf(node, sizeof node, "/dev/dri/renderD%d", i);
        render = access(node, F_OK) == 0;
    }
    if (render) {
        void *vk = dlopen("libvulkan.so.1", RTLD_LAZY | RTLD_LOCAL);
        if (vk) {
            rt->gpu_vulkan = dlsym(vk, "vkGetInstanceProcAddr") != NULL;
            dlclose(vk);
        }
    }
#elif defined(_WIN32)
    char sys[MAX_PATH], p[MAX_PATH + 32];
    UINT n = GetSystemDirectoryA(sys, MAX_PATH);
    if (n && n < MAX_PATH) {
        snprintf(p, sizeof p, "%s\\nvcuda.dll", sys);
        rt->gpu_nvidia = is_file(p);
        snprintf(p, sizeof p, "%s\\vulkan-1.dll", sys);
        rt->gpu_vulkan = is_file(p);
    }
#else
    (void)rt;
#endif
}

int borg_dict_discover(borg_dict_model model, borg_dict_accel accel,
                       const char *model_path_override, borg_dict_runtime *out)
{
    if (!out || !model_ok(model) || !accel_ok(accel))
        return BORG_E_INVAL;
    memset(out, 0, sizeof *out);
    out->model = model;
    out->accel = accel;
    probe_gpu(out);
    const char *mkey = MODELS[model].id;
    int diff_legacy = strcmp(mkey, CACHE_KEY) != 0;
    char cache[BORG_MEDIA_PATH_MAX], legacy_install[BORG_MEDIA_PATH_MAX],
        legacy_cache[BORG_MEDIA_PATH_MAX];
    int have_install = dictation_dir(DIR_DATA, mkey, out->install_dir, sizeof out->install_dir);
    int have_cache = dictation_dir(DIR_CACHE, mkey, cache, sizeof cache);
    int have_legacy_install =
        diff_legacy && dictation_dir(DIR_DATA, CACHE_KEY, legacy_install, sizeof legacy_install);
    int have_legacy_cache =
        diff_legacy && dictation_dir(DIR_CACHE, CACHE_KEY, legacy_cache, sizeof legacy_cache);
    dictation_dir(DIR_RUNTIME, NULL, out->runtime_dir, sizeof out->runtime_dir);
    const char *roots[4] = {
        have_install ? out->install_dir : NULL,
        have_cache ? cache : NULL,
        have_legacy_install ? legacy_install : NULL,
        have_legacy_cache ? legacy_cache : NULL,
    };
    if (model_path_override && *model_path_override) {
        snprintf(out->model_path, sizeof out->model_path, "%s", model_path_override);
        out->model_installed = is_file(model_path_override);
    } else {
        for (int i = 0; i < 4 && !out->model_installed; i++) {
            if (roots[i] &&
                install_is_complete(roots[i], model, out->model_path, sizeof out->model_path)) {
                out->model_installed = 1;
                if (roots[i] != out->install_dir)
                    snprintf(out->install_dir, sizeof out->install_dir, "%s", roots[i]);
            }
        }
        if (!out->model_installed && have_install)
            path_join(out->model_path, sizeof out->model_path, out->install_dir,
                      MODELS[model].file);
    }
    for (int i = 0; i < 4 && !out->runtime_installed; i++) {
        char dir[BORG_MEDIA_PATH_MAX];
        if (roots[i] && path_join(dir, sizeof dir, roots[i], ACCEL_SUBDIRS[accel]))
            out->runtime_installed =
                find_file(dir, SERVER_NAME, out->server_bin, sizeof out->server_bin, 0);
    }
    if (out->runtime_installed) {
        char dir[BORG_MEDIA_PATH_MAX];
        snprintf(dir, sizeof dir, "%s", out->server_bin);
        char *slash = strrchr(dir, PATH_SEP);
        if (slash) {
            *slash = 0;
            char cli[BORG_MEDIA_PATH_MAX];
            if (path_join(cli, sizeof cli, dir, CLI_NAME) && is_file(cli))
                snprintf(out->cli_bin, sizeof out->cli_bin, "%s", cli);
        }
    }
    return BORG_OK;
}

static const char *env_trim(const char *name, char *buf, size_t cap)
{
    const char *v = getenv(name);
    if (!v)
        return NULL;
    snprintf(buf, cap, "%s", v);
    char *t = trim(buf);
    return *t ? t : NULL;
}

int borg_dict_discover_env(borg_dict_runtime *out)
{
    char mb[64], ab[64], pb[BORG_MEDIA_PATH_MAX];
    borg_dict_model m = BORG_DICT_MODEL_PARAKEET_V2;
    borg_dict_accel a = BORG_DICT_ACCEL_AUTO;
    const char *v;
    if ((v = env_trim("BORG_CLI_DICTATION_MODEL_CHOICE", mb, sizeof mb)))
        borg_dict_model_from_id(v, &m);
    if ((v = env_trim("BORG_CLI_DICTATION_ACCELERATOR", ab, sizeof ab)))
        borg_dict_accel_from_id(v, &a);
    return borg_dict_discover(m, a, env_trim("BORG_CLI_DICTATION_MODEL_PATH", pb, sizeof pb), out);
}

borg_dict_accel borg_dict_pick_accel(borg_dict_model model)
{
    borg_dict_runtime rt;
    if (!borg_dict_discover(model, BORG_DICT_ACCEL_NVIDIA, NULL, &rt) && rt.runtime_installed &&
        rt.gpu_nvidia)
        return BORG_DICT_ACCEL_NVIDIA;
    if (!borg_dict_discover(model, BORG_DICT_ACCEL_VULKAN, NULL, &rt) && rt.runtime_installed &&
        rt.gpu_vulkan)
        return BORG_DICT_ACCEL_VULKAN;
    return BORG_DICT_ACCEL_AUTO;
}

/* ======================================================================
 * minimal HTTP/1.1 client for the local OpenAI-compatible server
 * ==================================================================== */

typedef struct {
    char host[256];
    char port[8];
    char prefix[256];
} http_url;

static int parse_url(const char *url, http_url *u)
{
    memset(u, 0, sizeof *u);
    if (!url || strncmp(url, "http://", 7))
        return BORG_E_UNSUPPORTED;
    const char *p = url + 7, *end = p + strcspn(p, "/");
    const char *colon = memchr(p, ':', (size_t)(end - p));
    if (*p == '[')
        return BORG_E_UNSUPPORTED;
    size_t hl = (size_t)((colon ? colon : end) - p);
    if (!hl || hl >= sizeof u->host)
        return BORG_E_INVAL;
    memcpy(u->host, p, hl);
    if (colon) {
        size_t pl = (size_t)(end - colon - 1);
        if (!pl || pl >= sizeof u->port)
            return BORG_E_INVAL;
        memcpy(u->port, colon + 1, pl);
    } else {
        strcpy(u->port, "80");
    }
    snprintf(u->prefix, sizeof u->prefix, "%s", end);
    size_t n = strlen(u->prefix);
    while (n && u->prefix[n - 1] == '/')
        u->prefix[--n] = 0;
    return BORG_OK;
}

static int wait_sock(sock_t s, int write, double deadline)
{
    int ms = (int)(deadline - now_ms());
    if (ms <= 0)
        return BORG_E_TIMEOUT;
#ifdef _WIN32
    WSAPOLLFD p = {s, (SHORT)(write ? POLLWRNORM : POLLRDNORM), 0};
    int r = WSAPoll(&p, 1, ms);
#else
    struct pollfd p = {s, (short)(write ? POLLOUT : POLLIN), 0};
    int r;
    while ((r = poll(&p, 1, ms)) < 0 && errno == EINTR) {
    }
#endif
    return r > 0 ? BORG_OK : r == 0 ? BORG_E_TIMEOUT : BORG_E_IO;
}

static int sock_connect(const http_url *u, double deadline, sock_t *out)
{
    struct addrinfo hints, *res = NULL;
    memset(&hints, 0, sizeof hints);
    hints.ai_family = AF_UNSPEC;
    hints.ai_socktype = SOCK_STREAM;
    if (getaddrinfo(u->host, u->port, &hints, &res) || !res)
        return BORG_E_UNAVAILABLE;
    int rc = BORG_E_UNAVAILABLE;
    for (struct addrinfo *ai = res; ai; ai = ai->ai_next) {
        sock_t s = socket(ai->ai_family, ai->ai_socktype, ai->ai_protocol);
        if (s == BAD_SOCK)
            continue;
#ifdef _WIN32
        u_long nb = 1;
        ioctlsocket(s, FIONBIO, &nb);
        int r = connect(s, ai->ai_addr, (int)ai->ai_addrlen);
        int pending = r != 0 && WSAGetLastError() == WSAEWOULDBLOCK;
#else
        fcntl(s, F_SETFL, fcntl(s, F_GETFL) | O_NONBLOCK);
        fcntl(s, F_SETFD, FD_CLOEXEC);
        int r = connect(s, ai->ai_addr, ai->ai_addrlen);
        int pending = r != 0 && errno == EINPROGRESS;
#endif
        if (r == 0 || (pending && (rc = wait_sock(s, 1, deadline)) == BORG_OK)) {
            int err = 0;
            socklen_t len = sizeof err;
            getsockopt(s, SOL_SOCKET, SO_ERROR, (char *)&err, &len);
            if (!err) {
                *out = s;
                freeaddrinfo(res);
                return BORG_OK;
            }
            rc = BORG_E_UNAVAILABLE;
        }
        sock_close(s);
        if (rc == BORG_E_TIMEOUT)
            break;
    }
    freeaddrinfo(res);
    return rc;
}

static int sock_send_all(sock_t s, const void *data, size_t len, double deadline)
{
    const char *p = data;
    while (len) {
        int rc = wait_sock(s, 1, deadline);
        if (rc)
            return rc;
        int chunk = len > (1 << 20) ? (1 << 20) : (int)len;
#ifdef _WIN32
        int n = send(s, p, chunk, 0);
        if (n < 0 && WSAGetLastError() == WSAEWOULDBLOCK)
            continue;
#elif defined(MSG_NOSIGNAL)
        ssize_t n = send(s, p, (size_t)chunk, MSG_NOSIGNAL);
        if (n < 0 && (errno == EAGAIN || errno == EINTR))
            continue;
#else
        ssize_t n = send(s, p, (size_t)chunk, 0);
        if (n < 0 && (errno == EAGAIN || errno == EINTR))
            continue;
#endif
        if (n <= 0)
            return BORG_E_IO;
        p += n;
        len -= (size_t)n;
    }
    return BORG_OK;
}

typedef struct {
    int status;
    char *body; /* NUL-terminated */
    size_t body_len;
} http_response;

static int dechunk(char *body, size_t len, size_t *out_len)
{
    size_t r = 0, w = 0;
    for (;;) {
        char *end;
        if (r >= len)
            return BORG_E_PROTOCOL;
        unsigned long n = strtoul(body + r, &end, 16);
        char *nl = strstr(end, "\r\n");
        if (!nl || end == body + r)
            return BORG_E_PROTOCOL;
        r = (size_t)(nl - body) + 2;
        if (n == 0)
            break;
        if (n > len - r)
            return BORG_E_PROTOCOL;
        memmove(body + w, body + r, n);
        w += n;
        r += n + 2;
    }
    body[w] = 0;
    *out_len = w;
    return BORG_OK;
}

static int http_request(const char *base_url, const char *method, const char *path,
                        const char *headers, const void *const *parts, const size_t *part_lens,
                        int nparts, int timeout_ms, http_response *resp, double *sent_ms)
{
    memset(resp, 0, sizeof *resp);
    http_url u;
    int rc = parse_url(base_url, &u);
    if (rc)
        return rc;
#ifdef _WIN32
    WSADATA wsa;
    if (WSAStartup(MAKEWORD(2, 2), &wsa))
        return BORG_E_IO;
#endif
    double start = now_ms(), deadline = start + (timeout_ms > 0 ? timeout_ms : 120000);
    sock_t s = BAD_SOCK;
    char *buf = NULL;
    size_t total = 0;
    for (int i = 0; i < nparts; i++)
        total += part_lens[i];
    char head[2048];
    int hn = snprintf(head, sizeof head,
                      "%s %s%s HTTP/1.1\r\nHost: %s:%s\r\nConnection: close\r\n"
                      "Accept: application/json\r\nContent-Length: %zu\r\n%s\r\n",
                      method, u.prefix, path, u.host, u.port, total, headers ? headers : "");
    if (hn <= 0 || (size_t)hn >= sizeof head) {
        rc = BORG_E_INVAL;
        goto out;
    }
    if ((rc = sock_connect(&u, deadline, &s)))
        goto out;
    if ((rc = sock_send_all(s, head, (size_t)hn, deadline)))
        goto out;
    for (int i = 0; i < nparts; i++)
        if ((rc = sock_send_all(s, parts[i], part_lens[i], deadline)))
            goto out;
    if (sent_ms)
        *sent_ms = now_ms() - start;
    size_t cap = 16384, len = 0;
    buf = malloc(cap + 1);
    if (!buf) {
        rc = BORG_E_NOMEM;
        goto out;
    }
    for (;;) {
        if ((rc = wait_sock(s, 0, deadline)))
            goto out;
        if (len == cap) {
            if (cap >= MAX_RESPONSE_BYTES + 16384) {
                rc = BORG_E_TOOLARGE;
                goto out;
            }
            cap *= 2;
            char *nb = realloc(buf, cap + 1);
            if (!nb) {
                rc = BORG_E_NOMEM;
                goto out;
            }
            buf = nb;
        }
        int n = (int)recv(s, buf + len, (int)(cap - len), 0);
        if (n == 0)
            break;
        if (n < 0) {
#ifdef _WIN32
            if (WSAGetLastError() == WSAEWOULDBLOCK)
                continue;
#else
            if (errno == EAGAIN || errno == EINTR)
                continue;
#endif
            rc = BORG_E_IO;
            goto out;
        }
        len += (size_t)n;
    }
    buf[len] = 0;
    char *hdr_end = strstr(buf, "\r\n\r\n");
    int status = 0;
    if (!hdr_end || sscanf(buf, "HTTP/%*d.%*d %d", &status) != 1) {
        rc = BORG_E_PROTOCOL;
        goto out;
    }
    *hdr_end = 0;
    int chunked = 0;
    long clen = -1;
    for (char *line = strstr(buf, "\r\n"); line && *line; line = strstr(line + 2, "\r\n")) {
        char *h = line + 2;
        char *eol = strstr(h, "\r\n");
        size_t hlen = eol ? (size_t)(eol - h) : strlen(h);
        if (hlen >= 18 && !strncasecmp(h, "transfer-encoding:", 18)) {
            char saved = h[hlen];
            h[hlen] = 0;
            if (strstr(h, "chunked") || strstr(h, "CHUNKED"))
                chunked = 1;
            h[hlen] = saved;
        } else if (hlen >= 15 && !strncasecmp(h, "content-length:", 15)) {
            clen = strtol(h + 15, NULL, 10);
        }
    }
    char *body = hdr_end + 4;
    size_t blen = len - (size_t)(body - buf);
    if (chunked) {
        if ((rc = dechunk(body, blen, &blen)))
            goto out;
    } else if (clen >= 0) {
        if (blen < (size_t)clen) {
            rc = BORG_E_IO;
            goto out;
        }
        if ((size_t)clen < blen)
            blen = (size_t)clen;
    }
    if (blen > MAX_RESPONSE_BYTES) {
        rc = BORG_E_TOOLARGE;
        goto out;
    }
    resp->status = status;
    resp->body = malloc(blen + 1);
    if (!resp->body) {
        rc = BORG_E_NOMEM;
        goto out;
    }
    memcpy(resp->body, body, blen);
    resp->body[blen] = 0;
    resp->body_len = blen;
    rc = BORG_OK;
out:
    if (s != BAD_SOCK)
        sock_close(s);
    free(buf);
#ifdef _WIN32
    WSACleanup();
#endif
    return rc;
}

int borg_dict_health(const char *base_url, int timeout_ms)
{
    http_response r;
    int rc = http_request(base_url, "GET", "/health", NULL, NULL, NULL, 0,
                          timeout_ms > 0 ? timeout_ms : 250, &r, NULL);
    if (rc)
        return rc;
    free(r.body);
    return r.status >= 200 && r.status < 300 ? BORG_OK : BORG_E_PROTOCOL;
}

const char *borg_dict_result_text(const borg_dict_result *r)
{
    return (r && r->text) ? r->text : "";
}

void borg_dict_result_free(borg_dict_result *r)
{
    if (!r)
        return;
    free(r->text);
    memset(r, 0, sizeof *r);
}

/* borg-dictation's transcription_response_text: JSON -> "text" or
 * "transcription" (trimmed, "" if absent); non-JSON -> trimmed body. */
static char *transcript_text(const char *body)
{
    while (isspace((unsigned char)*body))
        body++;
    char *text = NULL;
    if (*body == '{') {
        text = json_string(body, "text");
        if (!text || !*trim(text)) {
            free(text);
            text = json_string(body, "transcription");
        }
        if (!text)
            text = calloc(1, 1);
    } else {
        text = malloc(strlen(body) + 1);
        if (text)
            strcpy(text, body);
    }
    if (!text)
        return NULL;
    char *t = trim(text);
    memmove(text, t, strlen(t) + 1);
    return text;
}

/* Extract a concise diagnostic from a non-2xx HTTP response body. */
static char *error_text(const char *body)
{
    while (isspace((unsigned char)*body))
        body++;
    char *text = NULL;
    if (*body == '{') {
        text = json_string(body, "message");
        if (!text || !*trim(text)) {
            free(text);
            text = json_string(body, "error");
        }
        if (!text || !*trim(text)) {
            free(text);
            text = json_string(body, "detail");
        }
    }
    if (!text || !*trim(text)) {
        free(text);
        size_t len = strlen(body);
        if (len > 512)
            len = 512;
        text = malloc(len + 1);
        if (!text)
            return NULL;
        memcpy(text, body, len);
        text[len] = 0;
    }
    char *t = trim(text);
    memmove(text, t, strlen(t) + 1);
    return text;
}

static double wav_duration_ms(const uint8_t *wav, size_t len)
{
    borg_wav_info info;
    if (borg_audio_wav_parse(wav, len, &info))
        return 0;
    double frame = (double)info.channels * info.bits_per_sample / 8.0;
    return frame > 0 ? info.data_len / frame * 1000.0 / info.sample_rate : 0;
}

int borg_dict_transcribe_wav(const char *base_url, const char *model_name, const char *api_key,
                             const uint8_t *wav, size_t wav_len, int timeout_ms,
                             borg_dict_result *out)
{
    if (!base_url || !model_name || !wav || !out)
        return BORG_E_INVAL;
    memset(out, 0, sizeof *out);
    if (wav_len <= 44)
        return BORG_E_FORMAT; /* "dictation recording is empty" */
    if (wav_len > MAX_AUDIO_BYTES)
        return BORG_E_TOOLARGE;
    if (strpbrk(model_name, "\r\n") || (api_key && strpbrk(api_key, "\r\n")))
        return BORG_E_INVAL;
    double start = now_ms();
    char boundary[64];
    snprintf(boundary, sizeof boundary, "borgmedia%016llx%08lx",
             (unsigned long long)(uintptr_t)wav ^ (unsigned long long)wav_len,
             (unsigned long)((unsigned long long)(start * 1000.0) & 0xffffffffUL));
    char pre[256], post[1024], headers[1024];
    int pn = snprintf(pre, sizeof pre,
                      "--%s\r\nContent-Disposition: form-data; name=\"file\"; "
                      "filename=\"dictation.wav\"\r\nContent-Type: audio/wav\r\n\r\n",
                      boundary);
    int qn = snprintf(post, sizeof post,
                      "\r\n--%s\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\n%s"
                      "\r\n--%s\r\nContent-Disposition: form-data; name=\"response_format\""
                      "\r\n\r\njson\r\n--%s--\r\n",
                      boundary, model_name, boundary, boundary);
    int hn = snprintf(headers, sizeof headers,
                      "Content-Type: multipart/form-data; boundary=%s\r\n%s%s%s", boundary,
                      api_key ? "Authorization: Bearer " : "", api_key ? api_key : "",
                      api_key ? "\r\n" : "");
    if (pn <= 0 || qn <= 0 || hn <= 0 || (size_t)qn >= sizeof post || (size_t)hn >= sizeof headers)
        return BORG_E_INVAL;
    const void *parts[3] = {pre, wav, post};
    size_t lens[3] = {(size_t)pn, wav_len, (size_t)qn};
    http_response resp;
    int rc = http_request(base_url, "POST", "/v1/audio/transcriptions", headers, parts, lens, 3,
                          timeout_ms > 0 ? timeout_ms : 120000, &resp, &out->request_ms);
    if (rc)
        return rc;
    out->http_status = resp.status;
    if (resp.status < 200 || resp.status >= 300) {
        out->text = error_text(resp.body); /* server diagnostic */
        free(resp.body);
        return BORG_E_PROTOCOL;
    }
    out->text = transcript_text(resp.body);
    free(resp.body);
    if (!out->text)
        return BORG_E_NOMEM;
    out->total_ms = now_ms() - start;
    out->audio_ms = wav_duration_ms(wav, wav_len);
    out->rtfx = out->total_ms > 0 ? out->audio_ms / out->total_ms : 0;
    return BORG_OK;
}

/* Ensure SONAME symlinks (e.g. libcudart.so.12 -> libcudart.so.12.9.79) exist
 * beside bundled Linux parakeet binaries so $ORIGIN RUNPATH resolves them even
 * when an older installer stripped tarball symlinks. */
static void ensure_runtime_soname_links(const char *bin_path)
{
#ifdef __linux__
    if (!bin_path || !*bin_path)
        return;
    char dir[BORG_MEDIA_PATH_MAX];
    if (snprintf(dir, sizeof dir, "%s", bin_path) >= (int)sizeof dir)
        return;
    char *slash = strrchr(dir, '/');
    if (!slash || slash == dir)
        return;
    *slash = 0;
    DIR *d = opendir(dir);
    if (!d)
        return;
    struct dirent *e;
    while ((e = readdir(d))) {
        const char *name = e->d_name;
        if (strncmp(name, "lib", 3))
            continue;
        const char *so = strstr(name, ".so.");
        if (!so)
            continue;
        const char *p = so + 4;
        if (!isdigit((unsigned char)*p))
            continue;
        while (isdigit((unsigned char)*p))
            p++;
        if (*p != '.' || !p[1])
            continue;
        size_t slen = (size_t)(p - name);
        if (slen == 0 || slen >= 256)
            continue;
        char soname[256];
        memcpy(soname, name, slen);
        soname[slen] = 0;
        char link_path[BORG_MEDIA_PATH_MAX];
        if (!path_join(link_path, sizeof link_path, dir, soname))
            continue;
        struct stat st;
        if (lstat(link_path, &st) != 0 && errno == ENOENT) {
            if (symlink(name, link_path) != 0) {
                /* Best-effort: read-only dirs or concurrent creators are fine. */
            }
        }
    }
    closedir(d);
#else
    (void)bin_path;
#endif
}

int borg_dict_transcribe_cli(const borg_dict_runtime *rt, const char *wav_path, int timeout_ms,
                             borg_dict_result *out)
{
    if (!rt || !wav_path || !out)
        return BORG_E_INVAL;
    memset(out, 0, sizeof *out);
    if (!rt->cli_bin[0] || !rt->model_installed)
        return BORG_E_UNAVAILABLE;
    ensure_runtime_soname_links(rt->cli_bin);
    long long size = file_size(wav_path);
    if (size <= 44)
        return BORG_E_FORMAT;
    if ((unsigned long long)size > MAX_AUDIO_BYTES)
        return BORG_E_TOOLARGE;
    double start = now_ms(), deadline = start + (timeout_ms > 0 ? timeout_ms : 120000);
    const char *argv[] = {rt->cli_bin, "transcribe", "--model", rt->model_path,
                          "--input", wav_path, "--json", NULL};
    child_proc c;
    int rc = child_spawn(argv, 1, NULL, 0, &c);
    if (rc)
        return rc;
    size_t cap = 4096, len = 0;
    char *buf = malloc(cap + 1);
    rc = buf ? BORG_OK : BORG_E_NOMEM;
    while (!rc) {
        int left = (int)(deadline - now_ms());
        if (left <= 0) {
            rc = BORG_E_TIMEOUT;
            break;
        }
        if (len == cap) {
            if (cap >= MAX_RESPONSE_BYTES) {
                rc = BORG_E_TOOLARGE;
                break;
            }
            char *nb = realloc(buf, cap * 2 + 1);
            if (!nb) {
                rc = BORG_E_NOMEM;
                break;
            }
            buf = nb;
            cap *= 2;
        }
        long n = child_read(&c, buf + len, cap - len, left);
        if (n < 0)
            break;
        len += (size_t)n;
    }
    int exit_ok = 0;
#ifdef _WIN32
    if (!rc && WaitForSingleObject(c.process, (DWORD)(deadline > now_ms() ? deadline - now_ms() : 0)) ==
                   WAIT_OBJECT_0) {
        DWORD code = 1;
        GetExitCodeProcess(c.process, &code);
        exit_ok = code == 0;
    }
#else
    if (!rc) {
        int st = 0;
        close(c.out);
        c.out = -1;
        while (waitpid(c.pid, &st, 0) < 0 && errno == EINTR) {
        }
        c.pid = 0;
        exit_ok = WIFEXITED(st) && WEXITSTATUS(st) == 0;
    }
#endif
    child_kill(&c, 0);
    if (!rc && !exit_ok)
        rc = BORG_E_PROTOCOL;
    if (!rc) {
        buf[len] = 0;
        out->text = transcript_text(buf);
        rc = out->text ? BORG_OK : BORG_E_NOMEM;
    }
    free(buf);
    if (rc)
        return rc;
    out->total_ms = now_ms() - start;
    out->request_ms = out->total_ms;
    FILE *f = fopen(wav_path, "rb");
    if (f) {
        uint8_t hdr[512];
        size_t n = fread(hdr, 1, sizeof hdr, f);
        fclose(f);
        borg_wav_info info;
        if (!borg_audio_wav_parse(hdr, n, &info)) {
            double frame = (double)info.channels * info.bits_per_sample / 8.0;
            size_t data = (size_t)size - info.data_offset;
            out->audio_ms = frame > 0 ? data / frame * 1000.0 / info.sample_rate : 0;
        }
    }
    out->rtfx = out->total_ms > 0 ? out->audio_ms / out->total_ms : 0;
    return BORG_OK;
}

/* ======================================================================
 * warm shared server
 * ==================================================================== */

struct borg_dict_server {
    child_proc child; /* zero when reused or shared */
    int owned;
    int reused;
    char base_url[64];
};

typedef struct {
    unsigned long pid, port;
    char *base_url, *server_bin, *model_path, *accel;
} server_record;

static void record_free(server_record *r)
{
    free(r->base_url);
    free(r->server_bin);
    free(r->model_path);
    free(r->accel);
    memset(r, 0, sizeof *r);
}

static int record_read(const char *runtime_dir, server_record *r)
{
    memset(r, 0, sizeof *r);
    char path[BORG_MEDIA_PATH_MAX];
    if (!path_join(path, sizeof path, runtime_dir, "server.json"))
        return 0;
    char *text = read_text(path, 64 * 1024);
    if (!text)
        return 0;
    int ok = json_uint(text, "pid", &r->pid) && json_uint(text, "port", &r->port) &&
             (r->base_url = json_string(text, "base_url")) &&
             (r->server_bin = json_string(text, "server_bin")) &&
             (r->model_path = json_string(text, "model_path")) &&
             (r->accel = json_string(text, "accelerator"));
    free(text);
    if (!ok)
        record_free(r);
    return ok;
}

static int record_matches(const server_record *r, const borg_dict_runtime *rt)
{
    return r->server_bin && !strcmp(r->server_bin, rt->server_bin) &&
           !strcmp(r->model_path, rt->model_path) && !strcmp(r->accel, ACCEL_IDS[rt->accel]);
}

static int record_write(const char *runtime_dir, unsigned long pid, unsigned port,
                        const char *base_url, const borg_dict_runtime *rt)
{
    char path[BORG_MEDIA_PATH_MAX], tmp[BORG_MEDIA_PATH_MAX + 32];
    if (!path_join(path, sizeof path, runtime_dir, "server.json"))
        return BORG_E_INVAL;
    snprintf(tmp, sizeof tmp, "%s.%lu.tmp", path, pid);
    FILE *f = fopen(tmp, "wb");
    if (!f)
        return BORG_E_IO;
    fprintf(f, "{\n  \"pid\": %lu,\n  \"port\": %u,\n  \"base_url\": ", pid, port);
    json_escape(f, base_url);
    fputs(",\n  \"server_bin\": ", f);
    json_escape(f, rt->server_bin);
    fputs(",\n  \"model_path\": ", f);
    json_escape(f, rt->model_path);
    fputs(",\n  \"accelerator\": ", f);
    json_escape(f, ACCEL_IDS[rt->accel]);
    fputs("\n}", f);
    if (fclose(f))
        return BORG_E_IO;
#ifdef _WIN32
    return MoveFileExA(tmp, path, MOVEFILE_REPLACE_EXISTING) ? BORG_OK : BORG_E_IO;
#else
    return rename(tmp, path) ? BORG_E_IO : BORG_OK;
#endif
}

#ifdef __linux__
static const char *path_basename(const char *path)
{
    if (!path || !*path)
        return "parakeet-server";
    const char *s1 = strrchr(path, '/');
    const char *s2 = strrchr(path, '\\');
    const char *sep = s1 > s2 ? s1 : s2;
    return (sep && sep[1]) ? sep + 1 : path;
}
#endif

static void record_unlink(const char *runtime_dir)
{
    if (!runtime_dir || !*runtime_dir)
        return;
    char path[BORG_MEDIA_PATH_MAX];
    if (path_join(path, sizeof path, runtime_dir, "server.json"))
        remove(path);
}

static int managed_pid_alive(unsigned long pid, const char *expected_bin)
{
    if (!pid)
        return 0;
#ifdef __linux__
    char path[64];
    snprintf(path, sizeof path, "/proc/%lu/stat", pid);
    char *stat_txt = read_text(path, 512);
    if (!stat_txt)
        return 0;
    const char *rp = strrchr(stat_txt, ')');
    int zombie = rp && rp[1] == ' ' && (rp[2] == 'Z' || rp[2] == 'X');
    free(stat_txt);
    if (zombie)
        return 0;
    snprintf(path, sizeof path, "/proc/%lu/cmdline", pid);
    FILE *f = fopen(path, "rb");
    if (!f)
        return 0;
    char cmd[4096];
    size_t n = fread(cmd, 1, sizeof cmd - 1, f);
    fclose(f);
    for (size_t i = 0; i < n; i++)
        if (!cmd[i])
            cmd[i] = ' ';
    cmd[n] = 0;
    const char *name = path_basename(expected_bin);
    return strstr(cmd, name) != NULL ||
           (expected_bin && *expected_bin && strstr(cmd, expected_bin) != NULL);
#elif defined(_WIN32)
    (void)expected_bin;
    HANDLE h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, FALSE, (DWORD)pid);
    if (!h)
        return 0;
    DWORD code = 0;
    int alive = GetExitCodeProcess(h, &code) && code == STILL_ACTIVE;
    CloseHandle(h);
    return alive;
#else
    (void)expected_bin;
    return kill((pid_t)pid, 0) == 0;
#endif
}

/* Release VRAM held by a previous managed server. On Linux, signals only when
 * /proc/<pid>/cmdline still names the server binary so a recycled PID is never
 * touched; escalates SIGTERM -> SIGKILL if a wedged GPU driver stalls exit. */
static void terminate_managed(unsigned long pid, const char *expected_bin)
{
    if (!pid)
        return;
#ifdef __linux__
    if (!managed_pid_alive(pid, expected_bin))
        return;
    kill((pid_t)pid, SIGTERM);
    double deadline = now_ms() + 1500.0;
    while (now_ms() < deadline) {
        if (!managed_pid_alive(pid, expected_bin))
            return;
        sleep_ms(20);
    }
    if (managed_pid_alive(pid, expected_bin)) {
        kill((pid_t)pid, SIGKILL);
        double kill_deadline = now_ms() + 500.0;
        while (now_ms() < kill_deadline && managed_pid_alive(pid, expected_bin))
            sleep_ms(20);
    }
#elif defined(_WIN32)
    (void)expected_bin;
    HANDLE h = OpenProcess(PROCESS_TERMINATE | SYNCHRONIZE, FALSE, (DWORD)pid);
    if (h) {
        TerminateProcess(h, 1);
        WaitForSingleObject(h, 2000);
        CloseHandle(h);
    }
#else
    (void)expected_bin;
#endif
}

static int log_has_fatal_device_loss(const char *s)
{
    return strstr(s, "ErrorDeviceLost") != NULL || strstr(s, "VK_ERROR_DEVICE_LOST") != NULL ||
           strstr(s, "context is lost") != NULL || strstr(s, "cudaError") != NULL;
}

/* Detects a running shared parakeet-server whose GPU device context has already
 * been lost (e.g. after an AMDGPU reset), even though /health still returns 200. */
static int server_log_poisoned(const char *runtime_dir, const char *base_url)
{
    if (!runtime_dir || !*runtime_dir || !base_url || !*base_url)
        return 0;
    char path[BORG_MEDIA_PATH_MAX];
    if (!path_join(path, sizeof path, runtime_dir, "parakeet-server.log"))
        return 0;
    FILE *f = fopen(path, "rb");
    if (!f)
        return 0;
    char head[4097];
    size_t hn = fread(head, 1, sizeof head - 1, f);
    head[hn] = 0;
    int matches_url = strstr(head, base_url) != NULL;
    int poisoned = matches_url && log_has_fatal_device_loss(head);
    if (matches_url && !poisoned) {
        if (fseek(f, 0, SEEK_END) == 0) {
            long sz = ftell(f);
            if (sz > (long)(sizeof head - 1)) {
                long tail_len = sz > 16384 ? 16384 : sz;
                if (fseek(f, sz - tail_len, SEEK_SET) == 0) {
                    char *tail = malloc((size_t)tail_len + 1);
                    if (tail) {
                        size_t tn = fread(tail, 1, (size_t)tail_len, f);
                        tail[tn] = 0;
                        poisoned = log_has_fatal_device_loss(tail);
                        free(tail);
                    }
                }
            }
        }
    }
    fclose(f);
    return poisoned;
}

static unsigned free_port(void)
{
    unsigned port = 0;
#ifdef _WIN32
    WSADATA wsa;
    if (WSAStartup(MAKEWORD(2, 2), &wsa))
        return 0;
#endif
    sock_t s = socket(AF_INET, SOCK_STREAM, 0);
    if (s != BAD_SOCK) {
        struct sockaddr_in a;
        memset(&a, 0, sizeof a);
        a.sin_family = AF_INET;
        a.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
        socklen_t len = sizeof a;
        if (!bind(s, (struct sockaddr *)&a, sizeof a) &&
            !getsockname(s, (struct sockaddr *)&a, &len))
            port = ntohs(a.sin_port);
        sock_close(s);
    }
#ifdef _WIN32
    WSACleanup();
#endif
    return port;
}

typedef struct {
#ifdef _WIN32
    HANDLE h;
#else
    int fd;
#endif
} file_lock;

static int lock_acquire(const char *runtime_dir, file_lock *l)
{
    char path[BORG_MEDIA_PATH_MAX];
    if (!path_join(path, sizeof path, runtime_dir, "server.lock"))
        return BORG_E_INVAL;
#ifdef _WIN32
    l->h = CreateFileA(path, GENERIC_READ | GENERIC_WRITE, FILE_SHARE_READ | FILE_SHARE_WRITE,
                       NULL, OPEN_ALWAYS, 0, NULL);
    if (l->h == INVALID_HANDLE_VALUE)
        return BORG_E_IO;
    OVERLAPPED ov;
    memset(&ov, 0, sizeof ov);
    if (!LockFileEx(l->h, LOCKFILE_EXCLUSIVE_LOCK, 0, 1, 0, &ov)) {
        CloseHandle(l->h);
        return BORG_E_IO;
    }
#else
    l->fd = open(path, O_RDWR | O_CREAT | O_CLOEXEC, 0600);
    if (l->fd < 0)
        return BORG_E_IO;
    int r;
    while ((r = flock(l->fd, LOCK_EX)) < 0 && errno == EINTR) {
    }
    if (r) {
        close(l->fd);
        return BORG_E_IO;
    }
#endif
    return BORG_OK;
}

static void lock_release(file_lock *l)
{
#ifdef _WIN32
    CloseHandle(l->h);
#else
    close(l->fd);
#endif
}

static int record_is_usable(const char *runtime_dir, const server_record *r,
                            const borg_dict_runtime *rt, const char *avoid_url,
                            size_t url_cap)
{
    if (!record_matches(r, rt) || strlen(r->base_url) >= url_cap)
        return 0;
    if (avoid_url && !strcmp(r->base_url, avoid_url))
        return 0;
    if (r->pid && !managed_pid_alive(r->pid, r->server_bin))
        return 0;
    if (server_log_poisoned(runtime_dir, r->base_url))
        return 0;
    return borg_dict_health(r->base_url, 250) == BORG_OK;
}

static int try_reuse(const char *runtime_dir, const borg_dict_runtime *rt, const char *avoid_url,
                     borg_dict_server *srv, unsigned long *stale_pid, char *stale_bin,
                     size_t stale_bin_cap)
{
    server_record r;
    if (!record_read(runtime_dir, &r))
        return 0;
    int ok = record_is_usable(runtime_dir, &r, rt, avoid_url, sizeof srv->base_url);
    if (ok) {
        snprintf(srv->base_url, sizeof srv->base_url, "%s", r.base_url);
    } else {
        if (stale_pid)
            *stale_pid = r.pid;
        if (stale_bin && stale_bin_cap)
            snprintf(stale_bin, stale_bin_cap, "%s", r.server_bin ? r.server_bin : "");
    }
    record_free(&r);
    return ok;
}

static int log_has_bind_error(const char *log_path)
{
    if (!log_path)
        return 0;
    char *txt = read_text(log_path, 8192);
    if (!txt)
        return 0;
    int hit = strstr(txt, "Address already in use") != NULL ||
              strstr(txt, "address already in use") != NULL ||
              strstr(txt, "failed to bind") != NULL || strstr(txt, "bind failed") != NULL;
    free(txt);
    return hit;
}

static int server_spawn_wait(const borg_dict_runtime *rt, int shared, int startup_timeout_ms,
                             borg_dict_server *srv, unsigned *out_port)
{
    ensure_runtime_soname_links(rt->server_bin);
    char log_path[BORG_MEDIA_PATH_MAX];
    const char *lp = NULL;
    if (shared) {
        if (!path_join(log_path, sizeof log_path, rt->runtime_dir, "parakeet-server.log"))
            return BORG_E_INVAL;
        lp = log_path;
    }
    for (int attempt = 0; attempt < 2; attempt++) {
        unsigned port = free_port();
        if (!port)
            return BORG_E_IO;
        char port_s[8];
        snprintf(port_s, sizeof port_s, "%u", port);
        snprintf(srv->base_url, sizeof srv->base_url, "http://127.0.0.1:%u", port);
        const char *argv[] = {rt->server_bin, "--model", rt->model_path, "--host", "127.0.0.1",
                              "--port", port_s, NULL};
        int rc = child_spawn(argv, 0, lp, 1, &srv->child);
        if (rc)
            return rc;
        double start = now_ms();
        double deadline = start + (startup_timeout_ms > 0 ? startup_timeout_ms : 120000);
        rc = BORG_E_TIMEOUT;
        while (now_ms() < deadline) {
            if (borg_dict_health(srv->base_url, 250) == BORG_OK) {
                rc = BORG_OK;
                break;
            }
            if (!child_alive(&srv->child)) {
                rc = BORG_E_UNAVAILABLE; /* see parakeet-server.log */
                break;
            }
            sleep_ms(25);
        }
        if (rc == BORG_OK) {
            *out_port = port;
            return BORG_OK;
        }
        double elapsed = now_ms() - start;
        child_kill(&srv->child, 1000);
        /* Retry once with a new port on an ephemeral port-bind collision. */
        if (attempt == 0 && rc == BORG_E_UNAVAILABLE && elapsed < 1000.0 &&
            (!lp || log_has_bind_error(lp)))
            continue;
        return rc;
    }
    return BORG_E_UNAVAILABLE;
}

static int server_open_impl(const borg_dict_runtime *rt, int shared, const char *avoid_url,
                            int startup_timeout_ms, borg_dict_server **out)
{
    if (!rt || !out)
        return BORG_E_INVAL;
    *out = NULL;
    if (!rt->runtime_installed || !rt->model_installed)
        return BORG_E_UNAVAILABLE;
    borg_dict_server *srv = calloc(1, sizeof *srv);
    if (!srv)
        return BORG_E_NOMEM;
    if (shared && !avoid_url && rt->runtime_dir[0] &&
        try_reuse(rt->runtime_dir, rt, NULL, srv, NULL, NULL, 0)) {
        srv->reused = 1;
        *out = srv;
        return BORG_OK;
    }
    if (shared && (!rt->runtime_dir[0] || mkdir_p(rt->runtime_dir))) {
        free(srv);
        return BORG_E_IO;
    }
    file_lock lock = {0};
    int locked = 0, rc;
    if (shared) {
        if ((rc = lock_acquire(rt->runtime_dir, &lock))) {
            free(srv);
            return rc;
        }
        locked = 1;
        unsigned long stale = 0;
        char stale_bin[BORG_MEDIA_PATH_MAX] = {0};
        /* Re-check under the lock so concurrent Borg processes share one server
         * (and concurrent restarts after a failure do not kill a peer's fresh server). */
        if (try_reuse(rt->runtime_dir, rt, avoid_url, srv, &stale, stale_bin, sizeof stale_bin)) {
            lock_release(&lock);
            srv->reused = 1;
            *out = srv;
            return BORG_OK;
        }
        if (stale)
            terminate_managed(stale, stale_bin);
        record_unlink(rt->runtime_dir);
    }
    unsigned port = 0;
    if ((rc = server_spawn_wait(rt, shared, startup_timeout_ms, srv, &port)))
        goto fail;
    if (shared) {
#ifdef _WIN32
        unsigned long pid = srv->child.pid;
        CloseHandle(srv->child.process);
#else
        unsigned long pid = (unsigned long)srv->child.pid;
#endif
        memset(&srv->child, 0, sizeof srv->child);
        record_write(rt->runtime_dir, pid, port, srv->base_url, rt);
        lock_release(&lock);
    } else {
        srv->owned = 1;
    }
    *out = srv;
    return BORG_OK;
fail:
    if (locked)
        lock_release(&lock);
    free(srv);
    return rc;
}

static void server_invalidate(const char *runtime_dir, const char *bad_base_url)
{
    if (!runtime_dir || !*runtime_dir)
        return;
    file_lock lock = {0};
    if (lock_acquire(runtime_dir, &lock) != BORG_OK)
        return;
    server_record r;
    if (record_read(runtime_dir, &r)) {
        int match = !bad_base_url || !strcmp(r.base_url, bad_base_url) ||
                    !managed_pid_alive(r.pid, r.server_bin) ||
                    server_log_poisoned(runtime_dir, r.base_url) ||
                    borg_dict_health(r.base_url, 250) != BORG_OK;
        if (match) {
            terminate_managed(r.pid, r.server_bin);
            record_unlink(runtime_dir);
        }
        record_free(&r);
    }
    lock_release(&lock);
}

int borg_dict_server_open(const borg_dict_runtime *rt, int shared, int startup_timeout_ms,
                          borg_dict_server **out)
{
    return server_open_impl(rt, shared, NULL, startup_timeout_ms, out);
}

const char *borg_dict_server_base_url(const borg_dict_server *s) { return s ? s->base_url : NULL; }

int borg_dict_server_reused(const borg_dict_server *s) { return s ? s->reused : 0; }

void borg_dict_server_close(borg_dict_server *s)
{
    if (!s)
        return;
    if (s->owned)
        child_kill(&s->child, 2000);
    free(s);
}

static int is_recoverable_error(int rc, int http_status, int was_reused)
{
    switch (rc) {
    case BORG_E_UNAVAILABLE:
    case BORG_E_IO:
    case BORG_E_TIMEOUT:
        return 1;
    case BORG_E_PROTOCOL:
        if (was_reused)
            return 1;
        return http_status == 0 || http_status >= 500 || http_status == 408 || http_status == 429;
    default:
        return 0;
    }
}

static void keep_error_result(int *last_rc, borg_dict_result *last, int rc, borg_dict_result *cur)
{
    int cur_has_detail = cur->http_status != 0 || (cur->text && cur->text[0]);
    int last_has_detail = last->http_status != 0 || (last->text && last->text[0]);
    if (*last_rc == BORG_OK || cur_has_detail || !last_has_detail) {
        borg_dict_result_free(last);
        *last = *cur;
        memset(cur, 0, sizeof *cur);
        *last_rc = rc;
    } else {
        borg_dict_result_free(cur);
    }
}

static int transcribe_via_cli_fallback(const borg_dict_runtime *rt, const uint8_t *wav,
                                       size_t wav_len, int timeout_ms, borg_dict_result *out)
{
    if (!rt || !rt->cli_bin[0] || !rt->model_installed)
        return BORG_E_UNAVAILABLE;
    char dir[BORG_MEDIA_PATH_MAX];
    if (rt->runtime_dir[0] && mkdir_p(rt->runtime_dir) == BORG_OK) {
        snprintf(dir, sizeof dir, "%s", rt->runtime_dir);
    } else {
#ifdef _WIN32
        const char *tmp = getenv("TEMP");
        snprintf(dir, sizeof dir, "%s", tmp && *tmp ? tmp : ".");
#else
        snprintf(dir, sizeof dir, "/tmp");
#endif
    }
    char path[BORG_MEDIA_PATH_MAX];
#ifdef _WIN32
    int n = snprintf(path, sizeof path, "%s\\borg-dict-cli-%lu-%lu.wav", dir,
                     (unsigned long)GetCurrentProcessId(), (unsigned long)GetTickCount());
    if (n <= 0 || (size_t)n >= sizeof path)
        return BORG_E_INVAL;
    FILE *f = fopen(path, "wb");
    if (!f)
        return BORG_E_IO;
#else
    int n = snprintf(path, sizeof path, "%s/borg-dict-cli-XXXXXX", dir);
    if (n <= 0 || (size_t)n >= sizeof path)
        return BORG_E_INVAL;
    int fd = mkstemp(path);
    if (fd < 0)
        return BORG_E_IO;
    FILE *f = fdopen(fd, "wb");
    if (!f) {
        close(fd);
        remove(path);
        return BORG_E_IO;
    }
#endif
    size_t written = fwrite(wav, 1, wav_len, f);
    int closed = fclose(f);
    if (written != wav_len || closed != 0) {
        remove(path);
        return BORG_E_IO;
    }
    int rc = borg_dict_transcribe_cli(rt, path, timeout_ms, out);
    remove(path);
    return rc;
}

static int vulkan_busy(void)
{
#ifdef __linux__
    /* Only delay a hot first reading; a brief spike need not divert dictation. */
    for (int i = 128; i < 136; i++) {
        char path[80];
        snprintf(path, sizeof path, "/sys/class/drm/renderD%d/device/gpu_busy_percent", i);
        for (int sample = 0; sample < 2; sample++) {
            FILE *f = fopen(path, "r");
            if (!f)
                break;
            int load;
            int hot = fscanf(f, "%d", &load) == 1 && load >= 90 && load <= 100;
            fclose(f);
            if (!hot)
                break;
            if (sample)
                return 1;
            sleep_ms(25);
        }
    }
#endif
    return 0;
}

static int transcribe_cpu(const borg_dict_runtime *cpu, const uint8_t *wav, size_t wav_len,
                          int startup_timeout_ms, int timeout_ms, borg_dict_result *out)
{
    borg_dict_server *srv = NULL;
    int rc = server_open_impl(cpu, 0, NULL, startup_timeout_ms, &srv);
    if (rc != BORG_OK)
        return rc;
    rc = borg_dict_transcribe_wav(srv->base_url, borg_dict_model_name(cpu->model), NULL,
                                  wav, wav_len, timeout_ms, out);
    borg_dict_server_close(srv);
    return rc;
}

int borg_dict_transcribe_managed(const borg_dict_runtime *rt, const uint8_t *wav, size_t wav_len,
                                 int startup_timeout_ms, int timeout_ms, borg_dict_result *out)
{
    if (!rt || !wav || !out)
        return BORG_E_INVAL;
    memset(out, 0, sizeof *out);
    if (wav_len <= 44)
        return BORG_E_FORMAT;
    if (wav_len > MAX_AUDIO_BYTES)
        return BORG_E_TOOLARGE;
    if (!rt->model_installed)
        return BORG_E_UNAVAILABLE;
    const char *model_name = borg_dict_model_name(rt->model);
    if (!model_name)
        return BORG_E_INVAL;

    int last_rc = BORG_E_UNAVAILABLE;
    borg_dict_result last = {0};

    borg_dict_runtime cpu_rt;
    int have_cpu = rt->accel != BORG_DICT_ACCEL_AUTO &&
                   borg_dict_discover(rt->model, BORG_DICT_ACCEL_AUTO, rt->model_path,
                                      &cpu_rt) == BORG_OK &&
                   cpu_rt.runtime_installed && cpu_rt.model_installed;
    if (have_cpu && rt->runtime_dir[0])
        snprintf(cpu_rt.runtime_dir, sizeof cpu_rt.runtime_dir, "%s", rt->runtime_dir);
    int cpu_first = have_cpu && rt->accel == BORG_DICT_ACCEL_VULKAN && vulkan_busy();
    if (cpu_first) {
        /* Do not evict the shared GPU server for a transient load spike. */
        if (transcribe_cpu(&cpu_rt, wav, wav_len, startup_timeout_ms, timeout_ms, out) == BORG_OK)
            return BORG_OK;
        borg_dict_result_free(out);
    }

    /* Tier 1 + Tier 2: preferred runtime's shared server, restarting once if a
     * previously running server failed (e.g. Vulkan ErrorDeviceLost after a GPU
     * reset, crash, or hang). */
    if (rt->runtime_installed) {
        borg_dict_server *srv = NULL;
        int open_rc = server_open_impl(rt, 1, NULL, startup_timeout_ms, &srv);
        if (open_rc == BORG_OK && srv) {
            int reused = srv->reused;
            char bad_url[64];
            snprintf(bad_url, sizeof bad_url, "%s", srv->base_url);
            borg_dict_result attempt = {0};
            int rc = borg_dict_transcribe_wav(bad_url, model_name, NULL, wav, wav_len, timeout_ms,
                                              &attempt);
            borg_dict_server_close(srv);
            if (rc == BORG_OK) {
                *out = attempt;
                return BORG_OK;
            }
            if (!is_recoverable_error(rc, attempt.http_status, reused)) {
                *out = attempt;
                return rc;
            }
            keep_error_result(&last_rc, &last, rc, &attempt);

            if (reused) {
                borg_dict_server *fresh = NULL;
                int restart_rc = server_open_impl(rt, 1, bad_url, startup_timeout_ms, &fresh);
                if (restart_rc == BORG_OK && fresh) {
                    char fresh_url[64];
                    snprintf(fresh_url, sizeof fresh_url, "%s", fresh->base_url);
                    borg_dict_result attempt2 = {0};
                    int rc2 = borg_dict_transcribe_wav(fresh_url, model_name, NULL, wav, wav_len,
                                                       timeout_ms, &attempt2);
                    borg_dict_server_close(fresh);
                    if (rc2 == BORG_OK) {
                        borg_dict_result_free(&last);
                        *out = attempt2;
                        return BORG_OK;
                    }
                    if (!is_recoverable_error(rc2, attempt2.http_status, 0)) {
                        borg_dict_result_free(&last);
                        *out = attempt2;
                        return rc2;
                    }
                    keep_error_result(&last_rc, &last, rc2, &attempt2);
                    server_invalidate(rt->runtime_dir, fresh_url);
                } else {
                    if (last_rc == BORG_OK)
                        last_rc = restart_rc;
                }
            } else {
                /* A freshly started preferred server failed inference: drop it so
                 * server.json does not stay pinned to a broken instance. */
                server_invalidate(rt->runtime_dir, bad_url);
            }
        } else {
            last_rc = open_rc;
            server_invalidate(rt->runtime_dir, NULL);
        }
    }

    /* Tier 3: try the CPU server after a GPU failure unless we already tried it. */
    if (have_cpu && !cpu_first) {
        borg_dict_result attempt3 = {0};
        int rc3 = transcribe_cpu(&cpu_rt, wav, wav_len, startup_timeout_ms, timeout_ms, &attempt3);
        if (rc3 == BORG_OK) {
            borg_dict_result_free(&last);
            *out = attempt3;
            return BORG_OK;
        }
        keep_error_result(&last_rc, &last, rc3, &attempt3);
    }

    /* Tier 4: last-resort one-shot parakeet-cli fallback (CPU first, else rt). */
    const borg_dict_runtime *cli_rt =
        (have_cpu && cpu_rt.cli_bin[0]) ? &cpu_rt : (rt->cli_bin[0] ? rt : NULL);
    if (cli_rt) {
        borg_dict_result attempt4 = {0};
        int rc4 = transcribe_via_cli_fallback(cli_rt, wav, wav_len, timeout_ms, &attempt4);
        if (rc4 == BORG_OK) {
            borg_dict_result_free(&last);
            *out = attempt4;
            return BORG_OK;
        }
        borg_dict_result_free(&attempt4);
    }

    *out = last;
    return last_rc;
}
