#ifndef SNAIL_VAAPI_DMABUF_ENC_H
#define SNAIL_VAAPI_DMABUF_ENC_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

#define SNAIL_VA_CODEC_H264 0
#define SNAIL_VA_CODEC_HEVC 1
#define SNAIL_VA_CODEC_AV1 2

typedef struct SnailVaEnc SnailVaEnc;

typedef struct SnailVaSurfaceExport {
    int dmabuf_fd;
    uint32_t width;
    uint32_t height;
    uint32_t aligned_width;
    uint32_t aligned_height;
    uint32_t object_size;
    uint64_t drm_modifier;
    uint32_t y_offset;
    uint32_t y_pitch;
    uint32_t uv_offset;
    uint32_t uv_pitch;
} SnailVaSurfaceExport;

int snail_va_enc_supports_codec(const char *render_node, int codec);

int snail_va_enc_open(
    const char *render_node,
    uint32_t width,
    uint32_t height,
    uint32_t fps_num,
    uint32_t bitrate_bps,
    uint32_t ring_len,
    SnailVaEnc **out_enc,
    char *err_buf,
    size_t err_cap
);

int snail_va_enc_open_with_codec(
    const char *render_node,
    int codec,
    uint32_t width,
    uint32_t height,
    uint32_t fps_num,
    uint32_t bitrate_bps,
    uint32_t ring_len,
    SnailVaEnc **out_enc,
    char *err_buf,
    size_t err_cap
);

int snail_va_enc_reconfigure(
    SnailVaEnc *enc,
    uint32_t width,
    uint32_t height,
    uint32_t fps_num,
    uint32_t bitrate_bps,
    uint32_t ring_len,
    char *err_buf,
    size_t err_cap
);

int snail_va_enc_reconfigure_with_codec(
    SnailVaEnc *enc,
    int codec,
    uint32_t width,
    uint32_t height,
    uint32_t fps_num,
    uint32_t bitrate_bps,
    uint32_t ring_len,
    char *err_buf,
    size_t err_cap
);

int snail_va_enc_set_bitrate(
    SnailVaEnc *enc,
    uint32_t bitrate_bps,
    char *err_buf,
    size_t err_cap
);

int snail_va_enc_codec(const SnailVaEnc *enc);

const char *snail_va_enc_profile_name(const SnailVaEnc *enc);

int snail_va_enc_export_surface(
    const SnailVaEnc *enc,
    uint32_t index,
    SnailVaSurfaceExport *out_surface,
    char *err_buf,
    size_t err_cap
);

int snail_va_enc_encode_surface(
    SnailVaEnc *enc,
    uint32_t index,
    uint64_t idr_seq,
    uint8_t *out_buf,
    size_t out_cap,
    size_t *out_len,
    char *err_buf,
    size_t err_cap
);

int snail_va_enc_encode_surface_gop(
    SnailVaEnc *enc,
    uint32_t index,
    uint64_t frame_seq,
    int allow_p,
    int force_idr,
    uint8_t *out_buf,
    size_t out_cap,
    size_t *out_len,
    int *out_is_idr,
    char *err_buf,
    size_t err_cap
);

void snail_va_enc_close(SnailVaEnc *enc);

#ifdef __cplusplus
}
#endif

#endif
