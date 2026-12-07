/* PNG screenshots: IHDR size and downscaling to the attachment bound. */
#ifndef CUA_PNG_H
#define CUA_PNG_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#include "cua_util.h"

/* Width and height from the IHDR chunk; false unless data starts like a PNG. */
bool cua_png_size(const char *data, size_t len, int *w, int *h);

#ifndef CUA_NO_PNG
/* Area-downscales a PNG and re-encodes it until it is <= max_bytes (at most 6
 * passes, shorter side >= 320 px). A PNG already within max_bytes passes
 * through untouched: *out is NULL and *out_w, *out_h are its own size.
 * Otherwise *out is a malloc'd PNG of *out_len bytes. False when the input
 * cannot be decoded or does not fit. */
bool cua_png_downscale_to_limit(const uint8_t *in, size_t in_len, size_t max_bytes, uint8_t **out, size_t *out_len,
                                uint32_t *out_w, uint32_t *out_h);
#endif

/* Checks *data is a PNG and brings it within max bytes, replacing *data when
 * it downscales. *w and *h are the final size; *scale is multiplied by the applied
 * factor (final width / captured width). On failure frees *data, sets it NULL. */
bool cua_png_fit(char **data, size_t *len, size_t max, int *w, int *h, double *scale, cua_error *e);

#endif
