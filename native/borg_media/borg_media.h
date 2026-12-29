/*
 * borg_media.h - C11 media bridge for Borg (terminal images, audio +
 * parakeet.cpp dictation, computer-use capability/confirmation primitives).
 *
 * ABI rules (Grail FFI):
 *  - Flat C types only: fixed-width integers, `const char *` UTF-8 strings,
 *    caller-owned output structs. No callbacks, no varargs.
 *  - Every function returns an `int` status (BORG_OK = 0, negative errors)
 *    unless documented otherwise.
 *  - No global mutable state: every function is safe to call concurrently
 *    from any thread on distinct objects. Encoders return a finished byte
 *    buffer that a single TTY writer can emit atomically.
 *  - Buffers/images/results allocated by the library are released with the
 *    matching *_free function; *_free(NULL-content) is a no-op.
 */
#ifndef BORG_MEDIA_H
#define BORG_MEDIA_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

#if defined(_WIN32)
#define BORG_MEDIA_API __declspec(dllexport)
#else
#define BORG_MEDIA_API __attribute__((visibility("default")))
#endif

#define BORG_MEDIA_ABI_VERSION 1
#define BORG_MEDIA_PATH_MAX 1024

enum {
    BORG_OK = 0,
    BORG_E_INVAL = -1,       /* bad argument */
    BORG_E_NOMEM = -2,       /* allocation failed */
    BORG_E_FORMAT = -3,      /* undecodable / malformed input */
    BORG_E_IO = -4,          /* file, pipe or socket error */
    BORG_E_UNSUPPORTED = -5, /* not available on this platform/build */
    BORG_E_UNAVAILABLE = -6, /* tool, runtime, model or device not found */
    BORG_E_TIMEOUT = -7,     /* deadline exceeded */
    BORG_E_PROTOCOL = -8,    /* unexpected peer response (HTTP status etc.) */
    BORG_E_TOOLARGE = -9,    /* input exceeds a safety bound */
    BORG_E_MISMATCH = -10    /* confirmation hash/token does not match */
};

BORG_MEDIA_API int borg_media_abi_version(void);
BORG_MEDIA_API const char *borg_media_strerror(int status);

/* Library-owned byte buffer. */
typedef struct {
    uint8_t *data;
    size_t len;
} borg_buf;
BORG_MEDIA_API void borg_buf_free(borg_buf *buf);

/* ======================================================================
 * Terminal image renderer (borg_img_*)
 * ==================================================================== */

typedef enum {
    BORG_IMG_HALFBLOCK = 0, /* ANSI 24-bit fg/bg + U+2580 */
    BORG_IMG_KITTY = 1,     /* APC G ... ST */
    BORG_IMG_ITERM2 = 2,    /* OSC 1337;File=... BEL */
    BORG_IMG_SIXEL = 3      /* DCS q ... ST */
} borg_img_protocol;

typedef enum {
    BORG_IMG_FILTER_BOX = 0,     /* area average: fast, alias-free downscale */
    BORG_IMG_FILTER_LANCZOS3 = 1 /* windowed sinc, premultiplied alpha */
} borg_img_filter;

/* Decoded image: tightly packed straight-alpha RGBA8, stride = width * 4. */
typedef struct {
    uint32_t width;
    uint32_t height;
    uint8_t *rgba;
} borg_img;

/* Protocol selection with Borg's rules: `requested` is BORG_IMAGE_PROTOCOL
 * (kitty|sixel|iterm2|iterm|halfblocks|off|0|none), then TERM/TERM_PROGRAM
 * (WezTerm/iTerm.app -> iTerm2, kitty/ghostty -> Kitty, foot/xterm-sixel ->
 * Sixel), then an optional DA1 reply ("ESC [ ? ... c"; attribute 4 -> Sixel).
 * Any argument may be NULL. Pure function. */
BORG_MEDIA_API borg_img_protocol borg_img_detect(const char *requested, const char *term,
                                                 const char *term_program,
                                                 const char *da1_reply, size_t da1_len);
/* Same, reading BORG_IMAGE_PROTOCOL, TERM and TERM_PROGRAM via getenv. */
BORG_MEDIA_API borg_img_protocol borg_img_detect_env(const char *da1_reply, size_t da1_len);
BORG_MEDIA_API const char *borg_img_protocol_name(borg_img_protocol protocol);

/* Cells an image covers at up to max_cols x max_rows (Borg TUI preview rule:
 * never upscale, whole rows rounded down, at least 1x1). */
BORG_MEDIA_API int borg_img_fit_cells(uint32_t img_w, uint32_t img_h, uint32_t max_cols,
                                      uint32_t max_rows, uint32_t cell_px_w, uint32_t cell_px_h,
                                      uint32_t *out_cols, uint32_t *out_rows);

/* Decode PNG, JPEG, GIF (first frame) or WebP, sniffed from magic bytes.
 * Inputs above 64 MiB or 64 Mpx are rejected with BORG_E_TOOLARGE. */
BORG_MEDIA_API int borg_img_decode(const uint8_t *data, size_t len, borg_img *out);
BORG_MEDIA_API int borg_img_decode_file(const char *path, borg_img *out);
BORG_MEDIA_API void borg_img_free(borg_img *img);

/* Streaming GIF playback (64 MiB input, 8 Mi pixels). Probe checks for two
 * image records without copying the input or decoding their pixels. Open
 * owns a compressed copy and returns NULL for still or unsupported input. */
typedef struct borg_gif borg_gif;
BORG_MEDIA_API int borg_gif_animated(const uint8_t *data, size_t len);
BORG_MEDIA_API borg_gif *borg_gif_open(const uint8_t *data, size_t len);
/* First call presents frame one. Returns its duration in ms (100 if unset
 * or zero), 0 after the last pass, or a negative error. The RGBA view is
 * borrowed until next/free; never pass it to borg_img_free. */
BORG_MEDIA_API int borg_gif_next(borg_gif *gif, borg_img *out);
BORG_MEDIA_API void borg_gif_free(borg_gif *gif);

BORG_MEDIA_API int borg_img_resize(const borg_img *src, uint32_t width, uint32_t height,
                                   borg_img_filter filter, borg_img *out);
/* Resize to the pixel size of the fitted cell box (cols*cell_w x rows*cell_h). */
BORG_MEDIA_API int borg_img_fit(const borg_img *src, uint32_t max_cols, uint32_t max_rows,
                                uint32_t cell_px_w, uint32_t cell_px_h, borg_img_filter filter,
                                borg_img *out, uint32_t *out_cols, uint32_t *out_rows);

BORG_MEDIA_API int borg_img_encode_png(const borg_img *img, borg_buf *out);
/* Baseline JPEG at `quality` (1-100); BORG_E_FORMAT when any pixel is translucent. */
BORG_MEDIA_API int borg_img_encode_jpeg(const borg_img *img, int quality, borg_buf *out);

/* Kitty: a=T, q=2, c/r cell box (0 = let the terminal decide), i=image_id
 * when nonzero, payload base64 in 4096-byte chunks with m=1/m=0.
 * png != 0 transmits f=100 PNG, else raw f=32 RGBA with s/v. */
BORG_MEDIA_API int borg_img_encode_kitty(const borg_img *img, uint32_t cols, uint32_t rows,
                                         uint32_t image_id, int png, borg_buf *out);
/* iTerm2: OSC 1337;File=inline=1;size=N;width=<cols>;height=<rows>;
 * preserveAspectRatio=1:<base64 PNG> BEL (fits
 * inside the cell box keeping aspect; 0 = auto). */
BORG_MEDIA_API int borg_img_encode_iterm2(const borg_img *img, uint32_t cols, uint32_t rows,
                                          borg_buf *out);
/* Sixel: DCS 0;1;0 q "1;1;W;H, median-cut palette of <= max_colors (2..256),
 * '!' run-length encoding, ST. Alpha is composited over bg_rgb (0xRRGGBB). */
BORG_MEDIA_API int borg_img_encode_sixel(const borg_img *img, uint32_t max_colors,
                                         uint32_t bg_rgb, borg_buf *out);
/* Half-block: ceil(height/2) lines, each "...\x1b[0m\n"; upper pixel is the
 * foreground of U+2580, lower pixel the background. Alpha over bg_rgb. */
BORG_MEDIA_API int borg_img_encode_halfblock(const borg_img *img, uint32_t bg_rgb,
                                             borg_buf *out);

/* One-shot: decode, fit to the cell box with Lanczos3 (aspect preserved,
 * never upscaled) and encode for `protocol`. Kitty sends PNG at the fitted
 * pixel size, iTerm2 names the cell box, Sixel sends the fitted pixels and
 * half-block renders exactly out_cols x out_rows cells (2 px per cell). */
BORG_MEDIA_API int borg_img_render(const uint8_t *data, size_t len, borg_img_protocol protocol,
                                   uint32_t max_cols, uint32_t max_rows, uint32_t cell_px_w,
                                   uint32_t cell_px_h, uint32_t bg_rgb, borg_buf *out,
                                   uint32_t *out_cols, uint32_t *out_rows);

/* ======================================================================
 * Audio (borg_audio_*): 16 kHz mono PCM, WAV, level meter, VAD, capture
 * ==================================================================== */

#define BORG_AUDIO_SAMPLE_RATE 16000

/* WAV writers. f32 input is clamped to [-1, 1]; float_format != 0 stores
 * IEEE float32 (format 3), else 16-bit PCM (format 1). */
BORG_MEDIA_API int borg_audio_wav_encode_i16(const int16_t *samples, size_t count,
                                             uint32_t sample_rate, borg_buf *out);
BORG_MEDIA_API int borg_audio_wav_encode_f32(const float *samples, size_t count,
                                             uint32_t sample_rate, int float_format,
                                             borg_buf *out);
BORG_MEDIA_API int borg_audio_wav_write_file(const char *path, const int16_t *samples,
                                             size_t count, uint32_t sample_rate);

typedef struct {
    uint16_t format; /* 1 = PCM, 3 = IEEE float */
    uint16_t channels;
    uint32_t sample_rate;
    uint16_t bits_per_sample;
    size_t data_offset;
    size_t data_len;
} borg_wav_info;
BORG_MEDIA_API int borg_audio_wav_parse(const uint8_t *data, size_t len, borg_wav_info *out);

/* Level meter over one block. dBFS is floored at -120. */
typedef struct {
    float rms;
    float peak;
    float rms_dbfs;
    float peak_dbfs;
} borg_audio_level;
BORG_MEDIA_API void borg_audio_level_i16(const int16_t *samples, size_t count,
                                         borg_audio_level *out);
BORG_MEDIA_API void borg_audio_level_f32(const float *samples, size_t count,
                                         borg_audio_level *out);

/* Energy VAD with an adaptive noise floor, attack and hangover. Caller-owned
 * state; feed frames in order (e.g. 20 ms = 320 samples). */
typedef struct {
    float margin_db;      /* speech when level > noise_floor + margin */
    float min_speech_dbfs;/* and level > this absolute gate */
    uint32_t attack_frames;
    uint32_t hangover_frames;
    float noise_floor_dbfs; /* state */
    uint32_t above;         /* state */
    uint32_t hang;          /* state */
    int speaking;           /* state */
} borg_vad;
BORG_MEDIA_API void borg_vad_init(borg_vad *vad);
/* Returns 1 while speech is active after this frame, 0 for silence. */
BORG_MEDIA_API int borg_vad_process_i16(borg_vad *vad, const int16_t *frame, size_t count);

/* Microphone capture through a child process that streams raw s16le 16 kHz
 * mono to a pipe (no audio library is linked): pw-record, parec, arecord,
 * then ffmpeg (ALSA / AVFoundation ":0" / DirectShow "audio=default"). */
typedef enum {
    BORG_AUDIO_BACKEND_AUTO = 0,
    BORG_AUDIO_BACKEND_PW_RECORD = 1,
    BORG_AUDIO_BACKEND_PAREC = 2,
    BORG_AUDIO_BACKEND_ARECORD = 3,
    BORG_AUDIO_BACKEND_FFMPEG = 4
} borg_audio_backend;

typedef struct borg_audio_capture borg_audio_capture;
BORG_MEDIA_API const char *borg_audio_backend_name(borg_audio_backend backend);
/* First available backend on PATH for AUTO, else `wanted` if present;
 * BORG_AUDIO_BACKEND_AUTO (0) when none is available. */
BORG_MEDIA_API borg_audio_backend borg_audio_backend_detect(borg_audio_backend wanted);
BORG_MEDIA_API int borg_audio_capture_start(borg_audio_backend backend,
                                            borg_audio_capture **out);
/* Reads up to max samples, waiting at most timeout_ms (0 = poll). Returns
 * the sample count (>= 0), or a negative status; BORG_E_IO after the
 * recorder exits and its pipe is drained. */
BORG_MEDIA_API int borg_audio_capture_read(borg_audio_capture *cap, int16_t *samples,
                                           size_t max, int timeout_ms);
/* POSIX: readable pipe fd for the caller's event loop; -1 on Windows. */
BORG_MEDIA_API int borg_audio_capture_fd(const borg_audio_capture *cap);
BORG_MEDIA_API borg_audio_backend borg_audio_capture_backend(const borg_audio_capture *cap);
/* Terminates the recorder (gracefully, then forcibly) and frees the handle. */
BORG_MEDIA_API void borg_audio_capture_stop(borg_audio_capture *cap);

/* ======================================================================
 * parakeet.cpp dictation (borg_dict_*)
 * Same layout as crates/borg-dictation: models and runtimes under
 * <data>/borg/dictation/parakeet-v2/{runtime,runtime-nvidia,runtime-vulkan}
 * (cache dir as fallback), shared warm server recorded in
 * <runtime>/borg/dictation/server.json and serialized by server.lock.
 * ==================================================================== */

typedef enum {
    BORG_DICT_MODEL_PARAKEET_V2 = 0, /* parakeet-tdt-0.6b-v2 (default) */
    BORG_DICT_MODEL_PARAKEET_V3 = 1, /* parakeet-tdt-0.6b-v3 */
    BORG_DICT_MODEL_LIGHTWEIGHT = 2  /* parakeet-ctc-0.6b */
} borg_dict_model;

typedef enum {
    BORG_DICT_ACCEL_AUTO = 0, /* CPU build (Metal build on Apple Silicon) */
    BORG_DICT_ACCEL_NVIDIA = 1,
    BORG_DICT_ACCEL_VULKAN = 2
} borg_dict_accel;

BORG_MEDIA_API const char *borg_dict_model_id(borg_dict_model model);     /* "parakeet-v2" */
BORG_MEDIA_API const char *borg_dict_model_name(borg_dict_model model);   /* logical name */
BORG_MEDIA_API const char *borg_dict_model_file(borg_dict_model model);   /* gguf file */
BORG_MEDIA_API const char *borg_dict_accel_id(borg_dict_accel accel);     /* "auto" ... */
BORG_MEDIA_API int borg_dict_model_from_id(const char *id, borg_dict_model *out);
BORG_MEDIA_API int borg_dict_accel_from_id(const char *id, borg_dict_accel *out);

typedef struct {
    borg_dict_model model;
    borg_dict_accel accel;
    int model_installed;   /* gguf present with matching size + .sha256 marker */
    int runtime_installed; /* parakeet-server found under the accel subdir */
    int gpu_nvidia;        /* NVIDIA kernel driver loaded */
    int gpu_vulkan;        /* Vulkan loader + DRM render node present */
    int gpu_metal;         /* Apple Silicon */
    char install_dir[BORG_MEDIA_PATH_MAX];
    char runtime_dir[BORG_MEDIA_PATH_MAX];
    char server_bin[BORG_MEDIA_PATH_MAX];
    char cli_bin[BORG_MEDIA_PATH_MAX];
    char model_path[BORG_MEDIA_PATH_MAX];
} borg_dict_runtime;

/* Locate model + runtime. model_path_override (BORG_CLI_DICTATION_MODEL_PATH
 * semantics) may be NULL. Returns BORG_OK even when not installed; inspect
 * the *_installed flags. */
BORG_MEDIA_API int borg_dict_discover(borg_dict_model model, borg_dict_accel accel,
                                      const char *model_path_override, borg_dict_runtime *out);
/* Same, from BORG_CLI_DICTATION_MODEL_CHOICE / _ACCELERATOR / _MODEL_PATH. */
BORG_MEDIA_API int borg_dict_discover_env(borg_dict_runtime *out);
/* Best accelerator whose runtime is installed and whose hardware is present:
 * NVIDIA, then Vulkan, then AUTO. */
BORG_MEDIA_API borg_dict_accel borg_dict_pick_accel(borg_dict_model model);

typedef struct borg_dict_server borg_dict_server;
/* Reuse the shared healthy server matching (server_bin, model, accel) or
 * start parakeet-server --model M --host 127.0.0.1 --port P. shared != 0
 * leaves it running for other Borg processes (server.json); shared == 0
 * owns an ephemeral server that borg_dict_server_close terminates. */
BORG_MEDIA_API int borg_dict_server_open(const borg_dict_runtime *rt, int shared,
                                         int startup_timeout_ms, borg_dict_server **out);
BORG_MEDIA_API const char *borg_dict_server_base_url(const borg_dict_server *server);
BORG_MEDIA_API int borg_dict_server_reused(const borg_dict_server *server);
BORG_MEDIA_API void borg_dict_server_close(borg_dict_server *server);
/* GET <base_url>/health == 2xx. Plain http://127.0.0.1-style URLs only. */
BORG_MEDIA_API int borg_dict_health(const char *base_url, int timeout_ms);

typedef struct {
    char *text;          /* UTF-8, trimmed; "" when nothing was recognized */
    int http_status;     /* 0 for the CLI path */
    double audio_ms;     /* duration of the submitted audio */
    double request_ms;   /* connect + upload */
    double total_ms;     /* until the transcript was parsed */
    double rtfx;         /* audio_ms / total_ms */
} borg_dict_result;
BORG_MEDIA_API const char *borg_dict_result_text(const borg_dict_result *result);
BORG_MEDIA_API void borg_dict_result_free(borg_dict_result *result);

/* POST <base_url>/v1/audio/transcriptions (OpenAI-compatible multipart,
 * model=<model_name>, response_format=json). api_key may be NULL. */
BORG_MEDIA_API int borg_dict_transcribe_wav(const char *base_url, const char *model_name,
                                            const char *api_key, const uint8_t *wav,
                                            size_t wav_len, int timeout_ms,
                                            borg_dict_result *out);
/* Cold one-shot: parakeet-cli transcribe --model M --input WAV. */
BORG_MEDIA_API int borg_dict_transcribe_cli(const borg_dict_runtime *rt, const char *wav_path,
                                            int timeout_ms, borg_dict_result *out);
/* On busy Linux Vulkan devices with GPU load telemetry, try an ephemeral CPU
 * server first. Otherwise use the shared warm server for `rt`,
 * atomically restart it on server/transport failures (e.g. GPU context loss
 * after a driver reset) and retry the same WAV, then fall back to the CPU
 * runtime (ephemeral server, then parakeet-cli) when an accelerator stays
 * unusable. Caller releases `out` with borg_dict_result_free on both success
 * and error (error responses may populate out->http_status and out->text). */
BORG_MEDIA_API int borg_dict_transcribe_managed(const borg_dict_runtime *rt, const uint8_t *wav,
                                                size_t wav_len, int startup_timeout_ms,
                                                int timeout_ms, borg_dict_result *out);

/* ======================================================================
 * Computer use & capture primitives (borg_cua_*)
 * ==================================================================== */

enum {
    BORG_CUA_PLATFORM_LINUX = 1,
    BORG_CUA_PLATFORM_MACOS = 2,
    BORG_CUA_PLATFORM_WINDOWS = 3
};

typedef struct {
    int platform;
    int wayland;         /* WAYLAND_DISPLAY set */
    int x11;             /* DISPLAY set */
    int session_bus;     /* D-Bus session bus reachable (AT-SPI2 transport) */
    int atspi;           /* at-spi-bus-launcher installed or AT_SPI_BUS_ADDRESS */
    int uinput_writable; /* /dev/uinput writable (evdev injection) */
    int wtype;
    int xdotool;
    int borg_display;    /* private headless Wayland compositor */
    int grim;
    int slurp;
    int dms;
    int swiftc;          /* macOS AXUIElement helper compiler */
    int screencapture;
    int powershell;      /* powershell or pwsh */
    int desktop_input;   /* uinput + (wtype on Wayland | xdotool on X11) */
    int private_display; /* borg_display usable */
    char borg_display_path[BORG_MEDIA_PATH_MAX];
    char screenshot_backend[16]; /* "dms" | "grim+slurp" | "grim" | "screencapture" | "" */
} borg_cua_caps;

/* exe_dir: directory of the running borg binary (release archives ship
 * borg-display beside it); may be NULL. Order: $BORG_DISPLAY_BIN, exe_dir,
 * PATH. */
BORG_MEDIA_API int borg_cua_probe(const char *exe_dir, borg_cua_caps *out);

/* Whether click/set_value/pointer_click/type_text on an element with this
 * accessible name needs human confirmation (whole-word, case-insensitive,
 * same word list as the Rust runtime). Returns 1 or 0. */
BORG_MEDIA_API int borg_cua_action_is_consequential(const char *op, const char *element_name);

/* Canonical JSON for confirmation binding: sorted keys (UTF-8 byte order),
 * no insignificant whitespace, minimal string escapes, exact decimal number
 * normalization (1.0 -> 1, 1E2 -> 100, -0 -> 0; no float rounding, no
 * locale), duplicate keys and invalid UTF-8 rejected, and the top-level
 * "confirmed"/"confirmation_token" keys removed (they are not the action). */
BORG_MEDIA_API int borg_cua_canonical_args(const char *args_json, size_t len, borg_buf *out);

/* action_hash = SHA-256 over u64be-length-prefixed fields
 * "borg.cua.confirm.v1" || session_id || call_id || op || canonical_args.
 * Length prefixes make field boundaries unambiguous. args_json may be NULL
 * (no arguments: empty canonical string). */
BORG_MEDIA_API int borg_cua_action_hash(const char *session_id, const char *call_id,
                                        const char *op, const char *args_json, size_t args_len,
                                        uint8_t out[32]);
BORG_MEDIA_API void borg_cua_hex(const uint8_t digest[32], char out[65]);

/* HumanConfirmationToken = HMAC-SHA256(runtime_secret, action_hash). Minted
 * by the runtime only after the human confirms; the model never sees the
 * secret, so it cannot forge a token or replay one on different arguments. */
BORG_MEDIA_API int borg_cua_confirm_token(const uint8_t *secret, size_t secret_len,
                                          const uint8_t action_hash[32], uint8_t out[32]);
/* Recomputes the hash and token; constant-time compare. BORG_OK or
 * BORG_E_MISMATCH. */
BORG_MEDIA_API int borg_cua_confirm_verify(const uint8_t *secret, size_t secret_len,
                                           const char *session_id, const char *call_id,
                                           const char *op, const char *args_json,
                                           size_t args_len, const uint8_t token[32]);

BORG_MEDIA_API void borg_sha256(const uint8_t *data, size_t len, uint8_t out[32]);
BORG_MEDIA_API void borg_hmac_sha256(const uint8_t *key, size_t key_len, const uint8_t *data,
                                     size_t len, uint8_t out[32]);

#ifdef __cplusplus
}
#endif
#endif /* BORG_MEDIA_H */
