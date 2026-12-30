#include "vpx_vp8_shim.h"

#include <limits.h>
#include <stdlib.h>
#include <string.h>

#include "vpx_config.h"
#include "vp8_rtcd.h"
#include "vpx_dsp_rtcd.h"
#include "vpx_scale_rtcd.h"
#include "vpx/vp8cx.h"
#include "vpx/vpx_encoder.h"
#include "vpx/vpx_image.h"

/* Defined in upstream vp8/encoder/onyx_if.c; declared here so the shim avoids
 * including internal vpx_codec_internal.h ahead of public vpx/vp8cx.h. */
extern void vp8_initialize_enc(void);

#define GF_VP8_ERR_INVALID_ARG (-1)
#define GF_VP8_ERR_OOM (-2)
#define GF_VP8_MAX_SIDE 8192U

struct gf_vp8_encoder {
  vpx_codec_ctx_t ctx;
  vpx_image_t img;
  int ctx_initialized;
  int img_initialized;
  unsigned int width;
  unsigned int height;
  unsigned char *out_buf;
  size_t out_cap;
};

void gf_vp8_init_once(void) {
  vp8_rtcd();
  vpx_dsp_rtcd();
  vpx_scale_rtcd();
  vp8_initialize_enc();
}

static int copy_plane_padded(unsigned char *dst,
                             int dst_stride,
                             unsigned int dst_w,
                             unsigned int dst_h,
                             const unsigned char *src,
                             unsigned int src_w,
                             unsigned int src_h) {
  unsigned int row;
  if (dst == NULL || src == NULL || dst_stride <= 0) {
    return GF_VP8_ERR_INVALID_ARG;
  }
  if ((unsigned int)dst_stride < dst_w || dst_w < src_w || dst_h < src_h) {
    return GF_VP8_ERR_INVALID_ARG;
  }
  for (row = 0; row < src_h; ++row) {
    unsigned char *dst_row = dst + ((size_t)row * (size_t)dst_stride);
    const unsigned char *src_row = src + ((size_t)row * (size_t)src_w);
    memcpy(dst_row, src_row, src_w);
    if (dst_w > src_w && src_w > 0) {
      memset(dst_row + src_w, src_row[src_w - 1], dst_w - src_w);
    }
  }
  for (row = src_h; row < dst_h; ++row) {
    unsigned char *dst_row = dst + ((size_t)row * (size_t)dst_stride);
    const unsigned char *prev_row =
        dst + ((size_t)(src_h - 1) * (size_t)dst_stride);
    memcpy(dst_row, prev_row, dst_w);
  }
  return 0;
}

int gf_vp8_open(gf_vp8_encoder **out,
                unsigned int width,
                unsigned int height,
                unsigned int target_kbps,
                unsigned int timebase_num,
                unsigned int timebase_den) {
  gf_vp8_encoder *enc;
  vpx_codec_enc_cfg_t cfg;
  vpx_codec_err_t res;

  if (out == NULL || width < 2 || height < 2 || width > GF_VP8_MAX_SIDE ||
      height > GF_VP8_MAX_SIDE || timebase_num == 0 || timebase_den == 0 ||
      timebase_num > (unsigned int)INT_MAX ||
      timebase_den > (unsigned int)INT_MAX) {
    return GF_VP8_ERR_INVALID_ARG;
  }
  *out = NULL;

  enc = (gf_vp8_encoder *)calloc(1, sizeof(*enc));
  if (enc == NULL) {
    return GF_VP8_ERR_OOM;
  }

  res = vpx_codec_enc_config_default(vpx_codec_vp8_cx(), &cfg, 0);
  if (res != VPX_CODEC_OK) {
    free(enc);
    return (int)res;
  }

  cfg.g_w = width;
  cfg.g_h = height;
  cfg.g_timebase.num = (int)timebase_num;
  cfg.g_timebase.den = (int)timebase_den;
  /* Single-threaded: tasks does not track libvpx's own threads (ADRs 0060, 0130). */
  cfg.g_threads = 1;
  cfg.g_lag_in_frames = 0;
  cfg.rc_end_usage = VPX_CBR;
  cfg.rc_target_bitrate = target_kbps > 0 ? target_kbps : 1500U;
  cfg.g_error_resilient = VPX_ERROR_RESILIENT_DEFAULT;
  cfg.kf_mode = VPX_KF_AUTO;
  cfg.kf_max_dist = 120;

  res = vpx_codec_enc_init(&enc->ctx, vpx_codec_vp8_cx(), &cfg, 0);
  if (res != VPX_CODEC_OK) {
    free(enc);
    return (int)res;
  }
  enc->ctx_initialized = 1;

  res = vpx_codec_control(&enc->ctx, VP8E_SET_CPUUSED, 6);
  if (res != VPX_CODEC_OK) {
    gf_vp8_close(enc);
    return (int)res;
  }
  res = vpx_codec_control(&enc->ctx, VP8E_SET_STATIC_THRESHOLD, 1);
  if (res != VPX_CODEC_OK) {
    gf_vp8_close(enc);
    return (int)res;
  }

  if (vpx_img_alloc(&enc->img, VPX_IMG_FMT_I420, width, height, 16) == NULL) {
    gf_vp8_close(enc);
    return GF_VP8_ERR_OOM;
  }
  enc->img_initialized = 1;
  enc->width = width;
  enc->height = height;

  *out = enc;
  return 0;
}

int gf_vp8_encode_i420(gf_vp8_encoder *enc,
                       const unsigned char *y_plane,
                       const unsigned char *u_plane,
                       const unsigned char *v_plane,
                       int64_t pts,
                       unsigned long duration,
                       int force_keyframe,
                       const unsigned char **out_data,
                       size_t *out_len,
                       int *out_is_keyframe) {
  unsigned int chroma_w;
  unsigned int chroma_h;
  unsigned int img_chroma_w;
  unsigned int img_chroma_h;
  vpx_enc_frame_flags_t flags;
  vpx_codec_err_t res;
  vpx_codec_iter_t iter;
  const vpx_codec_cx_pkt_t *pkt;
  size_t total_len;
  int is_keyframe;
  int rc;

  if (enc == NULL || y_plane == NULL || u_plane == NULL || v_plane == NULL ||
      out_data == NULL || out_len == NULL || out_is_keyframe == NULL) {
    return GF_VP8_ERR_INVALID_ARG;
  }

  chroma_w = (enc->width + 1U) / 2U;
  chroma_h = (enc->height + 1U) / 2U;
  img_chroma_w = (enc->img.w + 1U) / 2U;
  img_chroma_h = (enc->img.h + 1U) / 2U;

  rc = copy_plane_padded(enc->img.planes[VPX_PLANE_Y],
                         enc->img.stride[VPX_PLANE_Y], enc->img.w, enc->img.h,
                         y_plane, enc->width, enc->height);
  if (rc != 0) {
    return rc;
  }
  rc = copy_plane_padded(enc->img.planes[VPX_PLANE_U],
                         enc->img.stride[VPX_PLANE_U], img_chroma_w,
                         img_chroma_h, u_plane, chroma_w, chroma_h);
  if (rc != 0) {
    return rc;
  }
  rc = copy_plane_padded(enc->img.planes[VPX_PLANE_V],
                         enc->img.stride[VPX_PLANE_V], img_chroma_w,
                         img_chroma_h, v_plane, chroma_w, chroma_h);
  if (rc != 0) {
    return rc;
  }

  flags = force_keyframe ? VPX_EFLAG_FORCE_KF : 0;
  res = vpx_codec_encode(&enc->ctx, &enc->img, (vpx_codec_pts_t)pts, duration,
                         flags, VPX_DL_REALTIME);
  if (res != VPX_CODEC_OK) {
    return (int)res;
  }

  iter = NULL;
  total_len = 0;
  is_keyframe = 0;
  while ((pkt = vpx_codec_get_cx_data(&enc->ctx, &iter)) != NULL) {
    size_t next_len;
    if (pkt->kind != VPX_CODEC_CX_FRAME_PKT) {
      continue;
    }
    if ((pkt->data.frame.flags & VPX_FRAME_IS_KEY) != 0) {
      is_keyframe = 1;
    }
    if (pkt->data.frame.sz > (size_t)-1 - total_len) {
      return GF_VP8_ERR_OOM;
    }
    next_len = total_len + pkt->data.frame.sz;
    if (next_len > enc->out_cap) {
      size_t new_cap = enc->out_cap == 0 ? 4096U : enc->out_cap;
      unsigned char *grown;
      while (new_cap < next_len) {
        if (new_cap > ((size_t)-1) / 2U) {
          new_cap = next_len;
          break;
        }
        new_cap *= 2U;
      }
      grown = (unsigned char *)realloc(enc->out_buf, new_cap);
      if (grown == NULL) {
        return GF_VP8_ERR_OOM;
      }
      enc->out_buf = grown;
      enc->out_cap = new_cap;
    }
    if (pkt->data.frame.sz > 0) {
      memcpy(enc->out_buf + total_len, pkt->data.frame.buf, pkt->data.frame.sz);
      total_len = next_len;
    }
  }

  *out_data = enc->out_buf;
  *out_len = total_len;
  *out_is_keyframe = is_keyframe;
  return 0;
}

void gf_vp8_close(gf_vp8_encoder *enc) {
  if (enc == NULL) {
    return;
  }
  if (enc->img_initialized) {
    vpx_img_free(&enc->img);
    enc->img_initialized = 0;
  }
  if (enc->ctx_initialized) {
    (void)vpx_codec_destroy(&enc->ctx);
    enc->ctx_initialized = 0;
  }
  free(enc->out_buf);
  enc->out_buf = NULL;
  enc->out_cap = 0;
  free(enc);
}

const char *gf_vp8_err_name(int code) {
  if (code == 0) {
    return "ok";
  }
  if (code == GF_VP8_ERR_INVALID_ARG) {
    return "invalid encoder arguments";
  }
  if (code == GF_VP8_ERR_OOM) {
    return "out of memory";
  }
  return vpx_codec_err_to_string((vpx_codec_err_t)code);
}
