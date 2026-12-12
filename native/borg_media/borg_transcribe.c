/* File-only entry point for Borg's managed dictation backend. */
#include "borg_media.h"

#include <stdio.h>

int main(int argc, char **argv)
{
    if (argc != 2) {
        fprintf(stderr, "usage: borg-transcribe FILE.wav\n");
        return 2;
    }
    FILE *f = fopen(argv[1], "rb");
    if (!f) {
        perror(argv[1]);
        return 1;
    }
    /* Five minutes, as in tool_dictation, plus room for WAV headers. */
    enum { MAX_PCM = 16000 * 2 * 300 };
    static uint8_t wav[MAX_PCM + 65536];
    size_t len = fread(wav, 1, sizeof wav, f);
    int complete = feof(f) && !ferror(f);
    fclose(f);
    borg_wav_info info;
    if (!complete || borg_audio_wav_parse(wav, len, &info) != BORG_OK || info.format != 1 ||
        info.channels != 1 || info.sample_rate != 16000 || info.bits_per_sample != 16 ||
        !info.data_len || info.data_len % 2 || info.data_len > MAX_PCM) {
        fprintf(stderr, "expected 16 kHz mono PCM16 WAV (up to five minutes)\n");
        return 1;
    }

    borg_dict_runtime base, gpu;
    const borg_dict_runtime *rt = &base;
    int rc = borg_dict_discover_env(&base);
    if (rc == BORG_OK && base.accel == BORG_DICT_ACCEL_AUTO) {
        borg_dict_accel accel = borg_dict_pick_accel(base.model);
        if (accel != base.accel) {
            rc = borg_dict_discover(base.model, accel, base.model_path, &gpu);
            rt = &gpu;
        }
    }
    borg_dict_result result = {0};
    if (rc == BORG_OK)
        rc = borg_dict_transcribe_managed(rt, wav, len, 30000, 60000, &result);
    if (rc == BORG_OK)
        puts(borg_dict_result_text(&result));
    else
        fprintf(stderr, "borg-transcribe: %s %s\n", borg_media_strerror(rc),
                borg_dict_result_text(&result));
    borg_dict_result_free(&result);
    return rc != BORG_OK;
}
