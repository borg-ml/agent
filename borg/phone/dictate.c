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
    if (!sample || now_ms() - (uint32_t)(sample >> 32) >= 250) return 0;
    return sample & 0xffffff;
}

#ifdef __ANDROID__
#include <jni.h>

JNIEXPORT void JNICALL Java_ml_grail_ui_GrailActivity_dictateRms(JNIEnv *env, jclass cls, jfloat db)
{
    (void)env;
    (void)cls;
    /* Recognizer-relative dB, not dBFS. There is no spectrum here. */
    uint32_t level = isfinite(db) && db > 0 ? (uint32_t)(fminf(db, 10) * 25.5f + 0.5f) : 0;
    atomic_store(&meter, level ? ((uint64_t)now_ms() << 32) | level * 0x010101u : 0);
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
