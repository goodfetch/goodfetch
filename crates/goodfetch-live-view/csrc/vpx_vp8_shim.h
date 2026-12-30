#ifndef GOODFETCH_VPX_VP8_SHIM_H
#define GOODFETCH_VPX_VP8_SHIM_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct gf_vp8_encoder gf_vp8_encoder;

/* Performs libvpx's process-wide one-time initialization (RTCD dispatch and
 * VP8 intra-predictor tables). Because libvpx is built with
 * CONFIG_MULTITHREAD=0, vpx_once.h uses an unsynchronized `static volatile
 * int`; callers must invoke this once under external synchronization (such as
 * Rust's `std::sync::Once`) before any thread calls `gf_vp8_open`. */
void gf_vp8_init_once(void);

/* Opens a single-threaded VP8 encoder (g_threads = 1, CONFIG_MULTITHREAD = 0).
 * Returns 0 on success, negative on shim argument/OOM error, or a positive
 * vpx_codec_err_t code on libvpx failure. */
int gf_vp8_open(gf_vp8_encoder **out,
                unsigned int width,
                unsigned int height,
                unsigned int target_kbps,
                unsigned int timebase_num,
                unsigned int timebase_den);

/* Encodes one I420 frame. Plane lengths must cover at least:
 * - y_plane: height * width bytes
 * - u_plane: ((height + 1) / 2) * ((width + 1) / 2) bytes
 * - v_plane: ((height + 1) / 2) * ((width + 1) / 2) bytes
 * On success (return 0), *out_data points to an internal buffer owned by enc
 * valid until the next gf_vp8_encode_i420 or gf_vp8_close call. */
int gf_vp8_encode_i420(gf_vp8_encoder *enc,
                       const unsigned char *y_plane,
                       const unsigned char *u_plane,
                       const unsigned char *v_plane,
                       int64_t pts,
                       unsigned long duration,
                       int force_keyframe,
                       const unsigned char **out_data,
                       size_t *out_len,
                       int *out_is_keyframe);

/* Destroys the encoder and frees all owned memory. Safe to call with NULL. */
void gf_vp8_close(gf_vp8_encoder *enc);

/* Returns a static NUL-terminated error description for a non-zero status. */
const char *gf_vp8_err_name(int code);

#ifdef __cplusplus
}
#endif

#endif /* GOODFETCH_VPX_VP8_SHIM_H */
