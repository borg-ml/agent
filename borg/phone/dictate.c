/* The UI reads one coherent snapshot: monotonic ms, tap ID, high, mid, low. */
#include <math.h>
#include <stdatomic.h>
#include <stdint.h>

extern uint64_t gui_wl_ticks_ns(void);
static _Atomic uint64_t meter;

static uint32_t now_ms(void)
{
    return (uint32_t)(gui_wl_ticks_ns() / 1000000);
}

__attribute__((visibility("default"))) uint32_t borg_dictate_bands(void)
{
    uint64_t sample = atomic_load(&meter);
    if (!sample) return 0;
    uint32_t age = now_ms() - (uint32_t)(sample >> 32);
    if (age >= 650) return 0;
    uint32_t packed = (uint32_t)(sample & 0xffffffu);
    if (age <= 280) return packed;
    /* Fade out smoothly across recognizer callback gaps instead of snapping to zero. */
    uint32_t scale = 650u - age;
    uint32_t lo = ((packed & 0xffu) * scale) / 370u;
    uint32_t mid = (((packed >> 8) & 0xffu) * scale) / 370u;
    uint32_t hi = (((packed >> 16) & 0xffu) * scale) / 370u;
    return lo | (mid << 8) | (hi << 16);
}

#ifdef __ANDROID__
#include <jni.h>

/* Android's SpeechRecognizer reports recognizer-relative dB (often -2..+10 dB, or negative dBFS
 * on some OEM services). Track the ambient noise floor adaptively and derive slow/instant/onset
 * envelopes so the aurora breathes and lifts responsively across all three visual bands. */
static float android_floor_db = -1.5f;
static float android_span_db = 5.5f;
static float android_env_slow = 0.0f;
static int android_has_floor = 0;

static uint32_t pack_u8(float v)
{
    if (!isfinite(v) || v <= 0.0f) return 0;
    if (v >= 1.0f) return 255;
    return (uint32_t)(v * 255.0f + 0.5f);
}

static uint32_t android_rms_to_bands(float db)
{
    if (!isfinite(db)) {
        android_has_floor = 0;
        android_floor_db = -1.5f;
        android_span_db = 5.5f;
        android_env_slow = 0.0f;
        return 0;
    }
    if (!android_has_floor) {
        android_floor_db = db > -12.0f ? fminf(db, -1.5f) : db;
        android_span_db = 5.5f;
        android_env_slow = 0.0f;
        android_has_floor = 1;
    } else if (db < android_floor_db) {
        android_floor_db += (db - android_floor_db) * 0.35f;
    } else {
        android_floor_db += (db - android_floor_db) * 0.008f;
    }
    float above = fmaxf(0.0f, db - android_floor_db);
    if (above > android_span_db) {
        android_span_db = fminf(36.0f, android_span_db + (above - android_span_db) * 0.15f);
    } else {
        android_span_db = fmaxf(5.5f, android_span_db * 0.995f);
    }
    float norm = fmaxf(0.0f, (above - 0.55f) / android_span_db);
    if (norm > 1.0f) norm = 1.0f;
    float lvl = norm > 0.0f ? powf(norm, 0.72f) : 0.0f;
    android_env_slow += (lvl - android_env_slow) * (lvl > android_env_slow ? 0.25f : 0.10f);
    float lo = fminf(1.0f, android_env_slow * 1.05f);
    float mid = lvl;
    float hi = fminf(1.0f, fmaxf(0.0f, lvl - android_env_slow) * 1.9f + lvl * 0.38f);
    return pack_u8(lo) | (pack_u8(mid) << 8) | (pack_u8(hi) << 16);
}

JNIEXPORT void JNICALL Java_ml_grail_ui_GrailActivity_dictateRms(JNIEnv *env, jclass cls, jfloat db)
{
    (void)env;
    (void)cls;
    uint32_t bands = android_rms_to_bands(db);
    atomic_store(&meter, bands ? ((uint64_t)now_ms() << 32) | bands : 0);
}
#else
/* Each tap captures its own tag. Stop invalidates even an in-flight update. */
uint32_t borg_meter_start(uint64_t gen)
{
    uint32_t tag = (uint32_t)(gen % 255 + 1) << 24;
    atomic_store(&meter, tag);
    return tag;
}

void borg_meter_stop(void)
{
    atomic_store(&meter, 0);
}

/* Two-pole Butterworth crossover. State lasts only for this buffer. */
typedef struct { float g, norm, s1, s2; } crossover;

static crossover split_at(float hz, float rate)
{
    float g = tanf(3.14159265f * hz / rate);
    return (crossover){g, 1 / (1 + g * (1.41421356f + g)), 0, 0};
}

static float split(crossover *f, float x, float *low)
{
    float high = (x - (1.41421356f + f->g) * f->s1 - f->s2) * f->norm;
    float band = f->s1 + f->g * high;
    *low = f->s2 + f->g * band;
    f->s1 += 2 * f->g * high;
    f->s2 += 2 * f->g * band;
    return high;
}

static uint32_t intensity(float power)
{
    float rms = fmaxf(0, sqrtf(power) - 0.0005f);
    return isfinite(rms) ? (uint32_t)(255 * rms / (rms + 0.024f) + 0.5f) : 0;
}

void borg_meter_pcm(uint32_t tag, const float *pcm, uint32_t count, uint32_t stride, float rate)
{
    uint64_t prev = atomic_load(&meter);
    if ((prev & 0xff000000u) != tag) return;
    uint64_t next = ((uint64_t)now_ms() << 32) | tag;
    if (pcm && count && stride && rate >= 8000) {
        crossover bass = split_at(350, rate), treble = split_at(2300, rate);
        float lo = 0, mid = 0, hi = 0;
        if (count > 2048) count = 2048;
        for (uint32_t i = 0; i < count; ++i) {
            float l, m;
            float h = split(&treble, split(&bass, pcm[i * stride], &l), &m);
            lo += l * l;
            mid += m * m;
            hi += h * h;
        }
        next |= intensity(lo / count) | intensity(mid / count) << 8 | intensity(hi / count) << 16;
    }
    atomic_compare_exchange_strong(&meter, &prev, next);
}
#endif
