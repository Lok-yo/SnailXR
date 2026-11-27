#define _GNU_SOURCE
#include "vaapi_dmabuf_enc.h"

#include <drm/drm_fourcc.h>
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <va/va.h>
#include <va/va_drm.h>
#include <va/va_drmcommon.h>
#include <va/va_enc_h264.h>
#include <va/va_enc_hevc.h>
#if VA_CHECK_VERSION(1, 16, 0)
#include <va/va_enc_av1.h>
#define SNAIL_HAVE_VA_AV1 1
#else
#define SNAIL_HAVE_VA_AV1 0
#endif

#define SNAIL_MAX_SURFACE_RING 4
#define SNAIL_QP_DEFAULT 24

struct SnailVaEnc {
    int drm_fd;
    VADisplay dpy;
    int codec;
    VAProfile profile;
    VAEntrypoint entrypoint;
    uint32_t rc_mode;
    uint32_t packed_hdr_mask;
    uint8_t use_cabac;
    uint8_t use_8x8;

    /* HEVC hardware-queried coding tree / feature caps. */
    uint8_t hevc_log2_max_ctb;
    uint8_t hevc_log2_min_cb;
    uint8_t hevc_log2_max_tb;
    uint8_t hevc_log2_min_tb;
    uint8_t hevc_depth_inter;
    uint8_t hevc_depth_intra;
    uint8_t hevc_amp;
    uint8_t hevc_sao;
    uint8_t hevc_strong_intra_smoothing;
    uint8_t hevc_cu_qp_delta;

    VAConfigID config_id;
    VAContextID context_id;
    VABufferID coded_buf;
    VASurfaceID recon_surfaces[2];
    VASurfaceID input_surfaces[SNAIL_MAX_SURFACE_RING];
    uint32_t ring_len;

    uint32_t gop_pos;
    uint32_t max_gop_frames;
    uint32_t ref_slot;
    uint8_t has_ref;
    uint8_t bitrate_dirty;
    uint16_t frame_num;
    uint16_t poc;
    VAPictureH264 ref_pic;

    int32_t hevc_poc;
    VAPictureHEVC hevc_ref_pic;

    /* AV1: order_hint of the last encoded frame. */
    uint8_t av1_order_hint;

    uint32_t width;
    uint32_t height;
    uint32_t aligned_w;
    uint32_t aligned_h;
    uint32_t fps_num;
    uint32_t bitrate_bps;
    uint32_t coded_buf_size;
};

static void set_err(char *err_buf, size_t err_cap, const char *msg) {
    if (err_buf && err_cap > 0) {
        snprintf(err_buf, err_cap, "%s", msg ? msg : "unknown error");
    }
}

/* Minimal Annex-B RBSP bit-writer for H.264 / HEVC parameter sets and slice headers. */
typedef struct {
    uint8_t data[256];
    size_t byte_len;
    uint8_t cur;
    uint8_t bit_pos;
} BitWriter;

static void bw_init(BitWriter *bw) {
    memset(bw, 0, sizeof(*bw));
}

static void bw_put_bit(BitWriter *bw, uint32_t bit) {
    if (bw->byte_len >= sizeof(bw->data) - 4) {
        return;
    }
    bw->cur = (uint8_t)((bw->cur << 1) | (bit & 1u));
    bw->bit_pos++;
    if (bw->bit_pos == 8) {
        bw->data[bw->byte_len++] = bw->cur;
        bw->cur = 0;
        bw->bit_pos = 0;
    }
}

static void bw_put_bits(BitWriter *bw, uint32_t val, int count) {
    for (int i = count - 1; i >= 0; --i) {
        bw_put_bit(bw, (val >> i) & 1u);
    }
}

static void bw_put_ue(BitWriter *bw, uint32_t val) {
    uint32_t code = val + 1u;
    int leading = 0;
    uint32_t tmp = code;
    while (tmp >>= 1) {
        leading++;
    }
    for (int i = 0; i < leading; ++i) {
        bw_put_bit(bw, 0);
    }
    bw_put_bits(bw, code, leading + 1);
}

static void bw_put_se(BitWriter *bw, int32_t val) {
    uint32_t ue = (val <= 0) ? (uint32_t)(-2 * val) : (uint32_t)(2 * val - 1);
    bw_put_ue(bw, ue);
}

static void bw_rbsp_trailing(BitWriter *bw) {
    bw_put_bit(bw, 1);
    while (bw->bit_pos != 0 && bw->byte_len < sizeof(bw->data) - 4) {
        bw_put_bit(bw, 0);
    }
}

static size_t rbsp_to_annexb(const uint8_t *rbsp, size_t rbsp_len, uint8_t nal_hdr, uint8_t *out, size_t cap) {
    if (cap < 5) return 0;
    size_t pos = 0;
    out[pos++] = 0x00;
    out[pos++] = 0x00;
    out[pos++] = 0x00;
    out[pos++] = 0x01;
    out[pos++] = nal_hdr;
    int zeros = 0;
    for (size_t i = 0; i < rbsp_len && pos + 2 < cap; ++i) {
        uint8_t b = rbsp[i];
        if (zeros >= 2 && b <= 0x03) {
            out[pos++] = 0x03;
            zeros = 0;
        }
        out[pos++] = b;
        zeros = (b == 0x00) ? (zeros + 1) : 0;
    }
    return pos;
}

static size_t rbsp_to_annexb_2hdr(
    const uint8_t *rbsp,
    size_t rbsp_len,
    uint8_t hdr0,
    uint8_t hdr1,
    uint8_t *out,
    size_t cap
) {
    if (cap < 6) return 0;
    size_t pos = 0;
    out[pos++] = 0x00;
    out[pos++] = 0x00;
    out[pos++] = 0x00;
    out[pos++] = 0x01;
    out[pos++] = hdr0;
    out[pos++] = hdr1;
    int zeros = 0;
    for (size_t i = 0; i < rbsp_len && pos + 2 < cap; ++i) {
        uint8_t b = rbsp[i];
        if (zeros >= 2 && b <= 0x03) {
            out[pos++] = 0x03;
            zeros = 0;
        }
        out[pos++] = b;
        zeros = (b == 0x00) ? (zeros + 1) : 0;
    }
    return pos;
}

/* ---------------- H.264 Annex-B parameter sets and slice headers ---------------- */

static size_t build_h264_sps_bt709(const SnailVaEnc *enc, uint8_t *out, size_t cap) {
    BitWriter bw;
    bw_init(&bw);
    uint8_t profile_idc = (enc->profile == VAProfileH264High)
                              ? 100
                              : ((enc->profile == VAProfileH264Main) ? 77 : 66);
    uint8_t constraints = (enc->profile == VAProfileH264ConstrainedBaseline) ? 0xC0u : 0x00u;
    bw_put_bits(&bw, profile_idc, 8);
    bw_put_bits(&bw, constraints, 8);
    bw_put_bits(&bw, 51, 8); /* level_idc 5.1 */
    bw_put_ue(&bw, 0);       /* seq_parameter_set_id */
    if (profile_idc == 100) {
        bw_put_ue(&bw, 1); /* chroma_format_idc = 4:2:0 */
        bw_put_ue(&bw, 0); /* bit_depth_luma_minus8 */
        bw_put_ue(&bw, 0); /* bit_depth_chroma_minus8 */
        bw_put_bit(&bw, 0); /* qpprime_y_zero_transform_bypass_flag */
        bw_put_bit(&bw, 0); /* seq_scaling_matrix_present_flag */
    }
    bw_put_ue(&bw, 0); /* log2_max_frame_num_minus4 -> MaxFrameNum = 16 */
    bw_put_ue(&bw, 0); /* pic_order_cnt_type = 0 */
    bw_put_ue(&bw, 4); /* log2_max_pic_order_cnt_lsb_minus4 -> MaxPicOrderCntLsb = 256 */
    bw_put_ue(&bw, 1); /* max_num_ref_frames */
    bw_put_bit(&bw, 0); /* gaps_in_frame_num_value_allowed_flag */
    bw_put_ue(&bw, (enc->aligned_w / 16u) - 1u);
    bw_put_ue(&bw, (enc->aligned_h / 16u) - 1u);
    bw_put_bit(&bw, 1); /* frame_mbs_only_flag = 1 */
    bw_put_bit(&bw, 1); /* direct_8x8_inference_flag = 1 */

    uint32_t crop_r = (enc->aligned_w - enc->width) / 2u;
    uint32_t crop_b = (enc->aligned_h - enc->height) / 2u;
    if (crop_r > 0 || crop_b > 0) {
        bw_put_bit(&bw, 1);
        bw_put_ue(&bw, 0);
        bw_put_ue(&bw, crop_r);
        bw_put_ue(&bw, 0);
        bw_put_ue(&bw, crop_b);
    } else {
        bw_put_bit(&bw, 0);
    }

    bw_put_bit(&bw, 1); /* vui_parameters_present_flag */
    bw_put_bit(&bw, 0); /* aspect_ratio_info_present_flag */
    bw_put_bit(&bw, 0); /* overscan_info_present_flag */
    bw_put_bit(&bw, 1); /* video_signal_type_present_flag */
    bw_put_bits(&bw, 5, 3); /* video_format = Unspecified */
    bw_put_bit(&bw, 0); /* video_full_range_flag = 0 (TV/Limited range 16..235) */
    bw_put_bit(&bw, 1); /* colour_description_present_flag */
    bw_put_bits(&bw, 1, 8); /* colour_primaries = 1 (BT.709) */
    bw_put_bits(&bw, 1, 8); /* transfer_characteristics = 1 (BT.709) */
    bw_put_bits(&bw, 1, 8); /* matrix_coefficients = 1 (BT.709) */
    bw_put_bit(&bw, 0); /* chroma_loc_info_present_flag */
    bw_put_bit(&bw, 1); /* timing_info_present_flag */
    bw_put_bits(&bw, 1, 32);
    bw_put_bits(&bw, enc->fps_num * 2u, 32);
    bw_put_bit(&bw, 1); /* fixed_frame_rate_flag */
    bw_put_bit(&bw, 0); /* nal_hrd_parameters_present_flag */
    bw_put_bit(&bw, 0); /* vcl_hrd_parameters_present_flag */
    bw_put_bit(&bw, 0); /* pic_struct_present_flag */
    bw_put_bit(&bw, 1); /* bitstream_restriction_flag = 1 */
    bw_put_bit(&bw, 1);
    bw_put_ue(&bw, 0);
    bw_put_ue(&bw, 0);
    bw_put_ue(&bw, 16);
    bw_put_ue(&bw, 16);
    bw_put_ue(&bw, 0); /* max_num_reorder_frames = 0 */
    bw_put_ue(&bw, 1); /* max_dec_frame_buffering = 1 */

    bw_rbsp_trailing(&bw);
    return rbsp_to_annexb(bw.data, bw.byte_len, 0x67, out, cap);
}

static size_t build_h264_pps(const SnailVaEnc *enc, uint8_t *out, size_t cap) {
    BitWriter bw;
    bw_init(&bw);
    bw_put_ue(&bw, 0);
    bw_put_ue(&bw, 0);
    bw_put_bit(&bw, enc->use_cabac ? 1u : 0u);
    bw_put_bit(&bw, 0);
    bw_put_ue(&bw, 0);
    bw_put_ue(&bw, 0);
    bw_put_ue(&bw, 0);
    bw_put_bit(&bw, 0);
    bw_put_bits(&bw, 0, 2);
    bw_put_se(&bw, 0);
    bw_put_se(&bw, 0);
    bw_put_se(&bw, 0);
    bw_put_bit(&bw, 1);
    bw_put_bit(&bw, 0);
    bw_put_bit(&bw, 0);
    if (enc->profile == VAProfileH264High) {
        bw_put_bit(&bw, enc->use_8x8 ? 1u : 0u);
        bw_put_bit(&bw, 0);
        bw_put_se(&bw, 0);
    }
    bw_rbsp_trailing(&bw);
    return rbsp_to_annexb(bw.data, bw.byte_len, 0x68, out, cap);
}

static size_t build_h264_slice_bits(
    const SnailVaEnc *enc,
    int is_idr,
    uint16_t idr_pic_id,
    uint16_t frame_num,
    uint16_t poc,
    uint8_t *out,
    size_t cap,
    uint32_t *out_bits
) {
    BitWriter bw;
    bw_init(&bw);
    bw_put_ue(&bw, 0);
    bw_put_ue(&bw, is_idr ? 7u : 0u);
    bw_put_ue(&bw, 0);
    bw_put_bits(&bw, frame_num & 0xFu, 4);
    if (is_idr) {
        bw_put_ue(&bw, idr_pic_id);
    }
    bw_put_bits(&bw, poc & 0xFFu, 8);
    if (!is_idr) {
        bw_put_bit(&bw, 0);
        bw_put_bit(&bw, 0);
        bw_put_bit(&bw, 0);
        if (enc->use_cabac) {
            bw_put_ue(&bw, 0);
        }
    } else {
        bw_put_bit(&bw, 0);
        bw_put_bit(&bw, 0);
    }
    bw_put_se(&bw, SNAIL_QP_DEFAULT - 26);
    bw_put_ue(&bw, 0);
    bw_put_se(&bw, 0);
    bw_put_se(&bw, 0);
    if (enc->use_cabac) {
        while (bw.bit_pos != 0) {
            bw_put_bit(&bw, 1);
        }
    }

    size_t rbsp_bytes = bw.byte_len;
    uint32_t extra_bits = bw.bit_pos;
    if (bw.bit_pos > 0 && rbsp_bytes < sizeof(bw.data)) {
        bw.data[rbsp_bytes++] = (uint8_t)(bw.cur << (8 - bw.bit_pos));
    }
    size_t pos = 0;
    if (cap < 5 + rbsp_bytes + 8) {
        *out_bits = 0;
        return 0;
    }
    out[pos++] = 0x00;
    out[pos++] = 0x00;
    out[pos++] = 0x00;
    out[pos++] = 0x01;
    out[pos++] = is_idr ? 0x65u : 0x41u;
    int zeros = 0;
    size_t emu_bytes = 0;
    for (size_t i = 0; i < rbsp_bytes; ++i) {
        uint8_t b = bw.data[i];
        if (zeros >= 2 && b <= 0x03) {
            out[pos++] = 0x03;
            emu_bytes++;
            zeros = 0;
        }
        out[pos++] = b;
        zeros = (b == 0x00) ? (zeros + 1) : 0;
    }
    *out_bits = (uint32_t)((5u + (uint32_t)bw.byte_len + (uint32_t)emu_bytes) * 8u + extra_bits);
    return pos;
}

/* ---------------- HEVC (Main Profile) Annex-B headers ---------------- */

static void write_hevc_ptl(BitWriter *bw) {
    bw_put_bits(bw, 0, 2);          /* general_profile_space */
    bw_put_bit(bw, 0);              /* general_tier_flag */
    bw_put_bits(bw, 1, 5);          /* general_profile_idc = 1 (Main) */
    bw_put_bits(bw, 0x40000000u, 32); /* general_profile_compatibility_flag[1] */
    bw_put_bits(bw, 0xB0000000u, 32); /* progressive=1, interlaced=0, non_packed=1, frame_only=1 */
    bw_put_bits(bw, 0, 16);         /* remaining constraint bits */
    bw_put_bits(bw, 153, 8);        /* general_level_idc = 5.1 * 30 */
}

static size_t build_hevc_vps(uint8_t *out, size_t cap) {
    BitWriter bw;
    bw_init(&bw);
    bw_put_bits(&bw, 0, 4);      /* vps_video_parameter_set_id */
    bw_put_bit(&bw, 1);          /* vps_base_layer_internal_flag */
    bw_put_bit(&bw, 1);          /* vps_base_layer_available_flag */
    bw_put_bits(&bw, 0, 6);      /* vps_max_layers_minus1 */
    bw_put_bits(&bw, 0, 3);      /* vps_max_sub_layers_minus1 */
    bw_put_bit(&bw, 1);          /* vps_temporal_id_nesting_flag */
    bw_put_bits(&bw, 0xFFFFu, 16);
    write_hevc_ptl(&bw);
    bw_put_bit(&bw, 0);          /* vps_sub_layer_ordering_info_present_flag */
    bw_put_ue(&bw, 1);           /* vps_max_dec_pic_buffering_minus1 */
    bw_put_ue(&bw, 0);           /* vps_max_num_reorder_pics = 0 */
    bw_put_ue(&bw, 0);           /* vps_max_latency_increase_plus1 */
    bw_put_bits(&bw, 0, 6);      /* vps_max_layer_id */
    bw_put_ue(&bw, 0);           /* vps_num_layer_sets_minus1 */
    bw_put_bit(&bw, 0);          /* vps_timing_info_present_flag */
    bw_put_bit(&bw, 0);          /* vps_extension_flag */
    bw_rbsp_trailing(&bw);
    return rbsp_to_annexb_2hdr(bw.data, bw.byte_len, (uint8_t)(32u << 1), 0x01u, out, cap);
}

static size_t build_hevc_sps_bt709(const SnailVaEnc *enc, uint8_t *out, size_t cap) {
    BitWriter bw;
    bw_init(&bw);
    bw_put_bits(&bw, 0, 4); /* sps_video_parameter_set_id */
    bw_put_bits(&bw, 0, 3); /* sps_max_sub_layers_minus1 */
    bw_put_bit(&bw, 1);     /* sps_temporal_id_nesting_flag */
    write_hevc_ptl(&bw);
    bw_put_ue(&bw, 0);      /* sps_seq_parameter_set_id */
    bw_put_ue(&bw, 1);      /* chroma_format_idc = 4:2:0 */
    bw_put_ue(&bw, enc->aligned_w);
    bw_put_ue(&bw, enc->aligned_h);

    uint32_t crop_r = (enc->aligned_w - enc->width) / 2u;
    uint32_t crop_b = (enc->aligned_h - enc->height) / 2u;
    if (crop_r > 0 || crop_b > 0) {
        bw_put_bit(&bw, 1);
        bw_put_ue(&bw, 0);
        bw_put_ue(&bw, crop_r);
        bw_put_ue(&bw, 0);
        bw_put_ue(&bw, crop_b);
    } else {
        bw_put_bit(&bw, 0);
    }

    bw_put_ue(&bw, 0); /* bit_depth_luma_minus8 */
    bw_put_ue(&bw, 0); /* bit_depth_chroma_minus8 */
    bw_put_ue(&bw, 4); /* log2_max_pic_order_cnt_lsb_minus4 -> MaxPicOrderCntLsb = 256 */
    bw_put_bit(&bw, 0); /* sps_sub_layer_ordering_info_present_flag */
    bw_put_ue(&bw, 1); /* sps_max_dec_pic_buffering_minus1 */
    bw_put_ue(&bw, 0); /* sps_max_num_reorder_pics = 0 */
    bw_put_ue(&bw, 0); /* sps_max_latency_increase_plus1 */

    bw_put_ue(&bw, (uint32_t)(enc->hevc_log2_min_cb - 3u));
    bw_put_ue(&bw, (uint32_t)(enc->hevc_log2_max_ctb - enc->hevc_log2_min_cb));
    bw_put_ue(&bw, (uint32_t)(enc->hevc_log2_min_tb - 2u));
    bw_put_ue(&bw, (uint32_t)(enc->hevc_log2_max_tb - enc->hevc_log2_min_tb));
    bw_put_ue(&bw, enc->hevc_depth_inter);
    bw_put_ue(&bw, enc->hevc_depth_intra);

    bw_put_bit(&bw, 0); /* scaling_list_enabled_flag */
    bw_put_bit(&bw, enc->hevc_amp ? 1u : 0u);
    bw_put_bit(&bw, enc->hevc_sao ? 1u : 0u);
    bw_put_bit(&bw, 0); /* pcm_enabled_flag */
    bw_put_ue(&bw, 0);  /* num_short_term_ref_pic_sets = 0 (inline in P-slice) */
    bw_put_bit(&bw, 0); /* long_term_ref_pics_present_flag */
    bw_put_bit(&bw, 0); /* sps_temporal_mvp_enabled_flag */
    bw_put_bit(&bw, enc->hevc_strong_intra_smoothing ? 1u : 0u);

    /* VUI: BT.709 TV/Limited range + zero-reorder bitstream restriction. */
    bw_put_bit(&bw, 1);     /* vui_parameters_present_flag */
    bw_put_bit(&bw, 0);     /* aspect_ratio_info_present_flag */
    bw_put_bit(&bw, 0);     /* overscan_info_present_flag */
    bw_put_bit(&bw, 1);     /* video_signal_type_present_flag */
    bw_put_bits(&bw, 5, 3); /* video_format = Unspecified */
    bw_put_bit(&bw, 0);     /* video_full_range_flag = 0 */
    bw_put_bit(&bw, 1);     /* colour_description_present_flag */
    bw_put_bits(&bw, 1, 8); /* colour_primaries = 1 (BT.709) */
    bw_put_bits(&bw, 1, 8); /* transfer_characteristics = 1 (BT.709) */
    bw_put_bits(&bw, 1, 8); /* matrix_coeffs = 1 (BT.709) */
    bw_put_bit(&bw, 0);     /* chroma_loc_info_present_flag */
    bw_put_bit(&bw, 0);     /* neutral_chroma_indication_flag */
    bw_put_bit(&bw, 0);     /* field_seq_flag */
    bw_put_bit(&bw, 0);     /* frame_field_info_present_flag */
    bw_put_bit(&bw, 0);     /* default_display_window_flag */
    bw_put_bit(&bw, 1);     /* vui_timing_info_present_flag */
    bw_put_bits(&bw, 1, 32);
    bw_put_bits(&bw, enc->fps_num, 32);
    bw_put_bit(&bw, 0);     /* vui_poc_proportional_to_timing_flag */
    bw_put_bit(&bw, 0);     /* vui_hrd_parameters_present_flag */
    bw_put_bit(&bw, 1);     /* bitstream_restriction_flag */
    bw_put_bit(&bw, 0);     /* tiles_fixed_structure_flag */
    bw_put_bit(&bw, 1);     /* motion_vectors_over_pic_boundaries_flag */
    bw_put_bit(&bw, 1);     /* restricted_ref_pic_lists_flag */
    bw_put_ue(&bw, 0);      /* min_spatial_segmentation_idc */
    bw_put_ue(&bw, 0);      /* max_bytes_per_pic_denom */
    bw_put_ue(&bw, 0);      /* max_bits_per_min_cu_denom */
    bw_put_ue(&bw, 15);     /* log2_max_mv_length_horizontal */
    bw_put_ue(&bw, 15);     /* log2_max_mv_length_vertical */

    bw_put_bit(&bw, 0);     /* sps_extension_present_flag */
    bw_rbsp_trailing(&bw);
    return rbsp_to_annexb_2hdr(bw.data, bw.byte_len, (uint8_t)(33u << 1), 0x01u, out, cap);
}

static uint8_t hevc_diff_cu_qp_delta_depth(const SnailVaEnc *enc) {
    if (!enc->hevc_cu_qp_delta || enc->hevc_log2_max_ctb <= enc->hevc_log2_min_cb) {
        return 0;
    }
    return (uint8_t)(enc->hevc_log2_max_ctb - enc->hevc_log2_min_cb);
}

static int8_t hevc_slice_qp_delta(const SnailVaEnc *enc) {
    /* Under CBR/VBR leave slice_qp_delta at 0 so the driver rate-control loop
     * adjusts QP from pic_init_qp (26) without fighting a fixed negative delta. */
    return (enc->rc_mode == VA_RC_CQP) ? (int8_t)(SNAIL_QP_DEFAULT - 26) : 0;
}

static size_t build_hevc_pps(const SnailVaEnc *enc, uint8_t *out, size_t cap) {
    BitWriter bw;
    bw_init(&bw);
    bw_put_ue(&bw, 0); /* pps_pic_parameter_set_id */
    bw_put_ue(&bw, 0); /* pps_seq_parameter_set_id */
    bw_put_bit(&bw, 0); /* dependent_slice_segments_enabled_flag */
    bw_put_bit(&bw, 0); /* output_flag_present_flag */
    bw_put_bits(&bw, 0, 3); /* num_extra_slice_header_bits */
    bw_put_bit(&bw, 0); /* sign_data_hiding_enabled_flag */
    bw_put_bit(&bw, 0); /* cabac_init_present_flag */
    bw_put_ue(&bw, 0); /* num_ref_idx_l0_default_active_minus1 */
    bw_put_ue(&bw, 0); /* num_ref_idx_l1_default_active_minus1 */
    bw_put_se(&bw, 0); /* init_qp_minus26 */
    bw_put_bit(&bw, 0); /* constrained_intra_pred_flag */
    bw_put_bit(&bw, 0); /* transform_skip_enabled_flag */
    bw_put_bit(&bw, enc->hevc_cu_qp_delta ? 1u : 0u);
    if (enc->hevc_cu_qp_delta) {
        bw_put_ue(&bw, hevc_diff_cu_qp_delta_depth(enc)); /* diff_cu_qp_delta_depth */
    }
    bw_put_se(&bw, 0); /* pps_cb_qp_offset */
    bw_put_se(&bw, 0); /* pps_cr_qp_offset */
    bw_put_bit(&bw, 0); /* pps_slice_chroma_qp_offsets_present_flag */
    bw_put_bit(&bw, 0); /* weighted_pred_flag */
    bw_put_bit(&bw, 0); /* weighted_bipred_flag */
    bw_put_bit(&bw, 0); /* transquant_bypass_enabled_flag */
    bw_put_bit(&bw, 0); /* tiles_enabled_flag */
    bw_put_bit(&bw, 0); /* entropy_coding_sync_enabled_flag */
    bw_put_bit(&bw, 1); /* pps_loop_filter_across_slices_enabled_flag */
    bw_put_bit(&bw, 0); /* deblocking_filter_control_present_flag */
    bw_put_bit(&bw, 0); /* pps_scaling_list_data_present_flag */
    bw_put_bit(&bw, 0); /* lists_modification_present_flag */
    bw_put_ue(&bw, 0); /* log2_parallel_merge_level_minus2 */
    bw_put_bit(&bw, 0); /* slice_segment_header_extension_present_flag */
    bw_put_bit(&bw, 0); /* pps_extension_present_flag */
    bw_rbsp_trailing(&bw);
    return rbsp_to_annexb_2hdr(bw.data, bw.byte_len, (uint8_t)(34u << 1), 0x01u, out, cap);
}

static size_t build_hevc_slice_bits(
    const SnailVaEnc *enc,
    int is_idr,
    uint32_t poc,
    uint8_t *out,
    size_t cap,
    uint32_t *out_bits
) {
    BitWriter bw;
    bw_init(&bw);
    bw_put_bit(&bw, 1); /* first_slice_segment_in_pic_flag */
    if (is_idr) {
        bw_put_bit(&bw, 0); /* no_output_of_prior_pics_flag */
    }
    bw_put_ue(&bw, 0); /* slice_pic_parameter_set_id */
    bw_put_ue(&bw, is_idr ? 2u : 1u); /* slice_type: 2=I, 1=P */
    if (!is_idr) {
        bw_put_bits(&bw, poc & 0xFFu, 8); /* slice_pic_order_cnt_lsb */
        bw_put_bit(&bw, 0);               /* short_term_ref_pic_set_sps_flag = 0 */
        /* Inline st_ref_pic_set(): 1 negative pic at delta -1. */
        bw_put_ue(&bw, 1);  /* num_negative_pics */
        bw_put_ue(&bw, 0);  /* num_positive_pics */
        bw_put_ue(&bw, 0);  /* delta_poc_s0_minus1 = 0 -> delta -1 */
        bw_put_bit(&bw, 1); /* used_by_curr_pic_s0_flag = 1 */
    }
    if (enc->hevc_sao) {
        bw_put_bit(&bw, 1); /* slice_sao_luma_flag */
        bw_put_bit(&bw, 1); /* slice_sao_chroma_flag */
    }
    if (!is_idr) {
        bw_put_bit(&bw, 0); /* num_ref_idx_active_override_flag */
        bw_put_ue(&bw, 0);  /* five_minus_max_num_merge_cand (max=5) */
    }
    bw_put_se(&bw, hevc_slice_qp_delta(enc)); /* slice_qp_delta */
    bw_put_bit(&bw, 1); /* slice_loop_filter_across_slices_enabled_flag */

    /* ITU-T H.265 7.3.6.1 byte_alignment(): 1 bit followed by 0s to byte boundary.
     * Intel iHD expects the packed HEVC slice header to include byte_alignment()
     * so CABAC slice data begins on a byte boundary. */
    bw_rbsp_trailing(&bw);

    uint8_t nal_type = is_idr ? 19u : 1u; /* IDR_W_RADL : TRAIL_R */
    size_t rbsp_bytes = bw.byte_len;
    if (cap < 6 + rbsp_bytes + 8) {
        *out_bits = 0;
        return 0;
    }
    size_t pos = rbsp_to_annexb_2hdr(
        bw.data, rbsp_bytes, (uint8_t)(nal_type << 1), 0x01u, out, cap
    );
    *out_bits = (uint32_t)(pos * 8u);
    return pos;
}

/* ---------------- Resource lifecycle & VA-API setup ---------------- */

static void destroy_stream_resources(SnailVaEnc *enc) {
    if (!enc || !enc->dpy) return;
    if (enc->coded_buf != VA_INVALID_ID) {
        vaDestroyBuffer(enc->dpy, enc->coded_buf);
        enc->coded_buf = VA_INVALID_ID;
    }
    if (enc->context_id != VA_INVALID_ID) {
        vaDestroyContext(enc->dpy, enc->context_id);
        enc->context_id = VA_INVALID_ID;
    }
    if (enc->config_id != VA_INVALID_ID) {
        vaDestroyConfig(enc->dpy, enc->config_id);
        enc->config_id = VA_INVALID_ID;
    }
    for (int i = 0; i < 2; ++i) {
        if (enc->recon_surfaces[i] != VA_INVALID_SURFACE) {
            vaDestroySurfaces(enc->dpy, &enc->recon_surfaces[i], 1);
            enc->recon_surfaces[i] = VA_INVALID_SURFACE;
        }
    }
    enc->has_ref = 0;
    enc->ref_slot = 0;
    enc->gop_pos = 0;
    enc->frame_num = 0;
    enc->poc = 0;
    enc->hevc_poc = 0;
    enc->av1_order_hint = 0;
    enc->bitrate_dirty = 0;
    if (enc->ring_len > 0) {
        vaDestroySurfaces(enc->dpy, enc->input_surfaces, (int)enc->ring_len);
        for (uint32_t i = 0; i < SNAIL_MAX_SURFACE_RING; ++i) {
            enc->input_surfaces[i] = VA_INVALID_SURFACE;
        }
        enc->ring_len = 0;
    }
}

static int select_profile_entrypoint_for_dpy(
    VADisplay dpy,
    int codec,
    VAProfile *out_profile,
    VAEntrypoint *out_entrypoint,
    char *err_buf,
    size_t err_cap
) {
    int num_profiles = vaMaxNumProfiles(dpy);
    int num_entrypoints = vaMaxNumEntrypoints(dpy);
    if (num_profiles <= 0 || num_entrypoints <= 0) {
        set_err(err_buf, err_cap, "no VA profiles");
        return -1;
    }
    VAProfile *profiles = calloc((size_t)num_profiles, sizeof(VAProfile));
    VAEntrypoint *entrypoints = calloc((size_t)num_entrypoints, sizeof(VAEntrypoint));
    if (!profiles || !entrypoints) {
        free(profiles);
        free(entrypoints);
        set_err(err_buf, err_cap, "oom");
        return -1;
    }

    int count_p = 0;
    if (vaQueryConfigProfiles(dpy, profiles, &count_p) != VA_STATUS_SUCCESS) {
        free(profiles);
        free(entrypoints);
        set_err(err_buf, err_cap, "vaQueryConfigProfiles failed");
        return -1;
    }

    const VAProfile h264_candidates[] = {
        VAProfileH264High,
        VAProfileH264Main,
        VAProfileH264ConstrainedBaseline,
    };
    const VAProfile hevc_candidates[] = {
        VAProfileHEVCMain,
    };
#if SNAIL_HAVE_VA_AV1
    const VAProfile av1_candidates[] = {
        VAProfileAV1Profile0,
    };
#endif
    const VAProfile *candidates = h264_candidates;
    size_t num_candidates = sizeof(h264_candidates) / sizeof(h264_candidates[0]);
    if (codec == SNAIL_VA_CODEC_HEVC) {
        candidates = hevc_candidates;
        num_candidates = sizeof(hevc_candidates) / sizeof(hevc_candidates[0]);
    } else if (codec == SNAIL_VA_CODEC_AV1) {
#if SNAIL_HAVE_VA_AV1
        candidates = av1_candidates;
        num_candidates = sizeof(av1_candidates) / sizeof(av1_candidates[0]);
#else
        free(profiles);
        free(entrypoints);
        set_err(err_buf, err_cap, "libva headers lack VA-API AV1 encode support");
        return -1;
#endif
    }

    const VAEntrypoint ep_candidates[] = {
        VAEntrypointEncSliceLP,
        VAEntrypointEncSlice,
    };

    int found = 0;
    for (size_t c = 0; c < num_candidates && !found; ++c) {
        int has_profile = 0;
        for (int i = 0; i < count_p; ++i) {
            if (profiles[i] == candidates[c]) {
                has_profile = 1;
                break;
            }
        }
        if (!has_profile) continue;
        int count_ep = 0;
        if (vaQueryConfigEntrypoints(dpy, candidates[c], entrypoints, &count_ep) != VA_STATUS_SUCCESS) {
            continue;
        }
        for (size_t e = 0; e < sizeof(ep_candidates) / sizeof(ep_candidates[0]) && !found; ++e) {
            for (int j = 0; j < count_ep; ++j) {
                if (entrypoints[j] == ep_candidates[e]) {
                    *out_profile = candidates[c];
                    *out_entrypoint = ep_candidates[e];
                    found = 1;
                    break;
                }
            }
        }
    }
    free(profiles);
    free(entrypoints);
    if (!found) {
        set_err(
            err_buf,
            err_cap,
            (codec == SNAIL_VA_CODEC_HEVC)  ? "no VA-API HEVC encode entrypoint available"
            : (codec == SNAIL_VA_CODEC_AV1) ? "no VA-API AV1 encode entrypoint available"
                                            : "no VA-API H.264 encode entrypoint available"
        );
        return -1;
    }
    return 0;
}

int snail_va_enc_supports_codec(const char *render_node, int codec) {
    if (!render_node || (codec != SNAIL_VA_CODEC_H264 && codec != SNAIL_VA_CODEC_HEVC &&
                         codec != SNAIL_VA_CODEC_AV1)) {
        return 0;
    }
#if !SNAIL_HAVE_VA_AV1
    if (codec == SNAIL_VA_CODEC_AV1) {
        return 0;
    }
#endif
    int fd = open(render_node, O_RDWR | O_CLOEXEC);
    if (fd < 0) return 0;
    VADisplay dpy = vaGetDisplayDRM(fd);
    if (!dpy) {
        close(fd);
        return 0;
    }
    int maj = 0, min = 0;
    int ok = 0;
    if (vaInitialize(dpy, &maj, &min) == VA_STATUS_SUCCESS) {
        VAProfile prof = VAProfileNone;
        VAEntrypoint ep = VAEntrypointVLD;
        if (select_profile_entrypoint_for_dpy(dpy, codec, &prof, &ep, NULL, 0) == 0) {
            VAConfigAttrib query[2] = {
                {.type = VAConfigAttribRTFormat},
                {.type = VAConfigAttribEncPackedHeaders},
            };
            if (vaGetConfigAttributes(dpy, prof, ep, query, 2) == VA_STATUS_SUCCESS &&
                (query[0].value & VA_RT_FORMAT_YUV420) != 0 &&
                (query[1].value & (VA_ENC_PACKED_HEADER_SEQUENCE | VA_ENC_PACKED_HEADER_PICTURE)) ==
                    (VA_ENC_PACKED_HEADER_SEQUENCE | VA_ENC_PACKED_HEADER_PICTURE)) {
                ok = 1;
            }
        }
    }
    vaTerminate(dpy);
    close(fd);
    return ok;
}

static int init_stream_resources(
    SnailVaEnc *enc,
    uint32_t width,
    uint32_t height,
    uint32_t fps_num,
    uint32_t bitrate_bps,
    uint32_t ring_len,
    char *err_buf,
    size_t err_cap
) {
    if (width < 64 || height < 64 || width > 16384u || height > 16384u || (width % 4) != 0 ||
        (height % 2) != 0 || fps_num == 0 || ring_len == 0 || ring_len > SNAIL_MAX_SURFACE_RING) {
        set_err(err_buf, err_cap, "invalid VA-API stream parameters");
        return -1;
    }
    if (enc->codec == SNAIL_VA_CODEC_AV1) {
        uint32_t sb_cols = (width + 63u) / 64u;
        uint32_t sb_rows = (height + 63u) / 64u;
        if (sb_cols > 64u || sb_cols * sb_rows > 2304u) {
            set_err(err_buf, err_cap, "AV1 single-tile limit exceeded (max 4096px width / 2304 SBs)");
            return -1;
        }
    }

    enc->width = width;
    enc->height = height;
    enc->aligned_w = (width + 15u) & ~15u;
    enc->aligned_h = (height + 15u) & ~15u;
    enc->fps_num = fps_num;
    enc->bitrate_bps = bitrate_bps;
    uint64_t min_coded64 =
        ((uint64_t)enc->aligned_w * (uint64_t)enc->aligned_h * 3ull) / 2ull + 262144ull;
    uint32_t min_coded = (min_coded64 > UINT32_MAX) ? UINT32_MAX : (uint32_t)min_coded64;
    enc->coded_buf_size = (min_coded > 1048576u) ? min_coded : 1048576u;

    VAConfigAttrib query[5] = {
        {.type = VAConfigAttribRTFormat},
        {.type = VAConfigAttribRateControl},
        {.type = VAConfigAttribEncPackedHeaders},
        {.type = VAConfigAttribEncHEVCFeatures},
        {.type = VAConfigAttribEncHEVCBlockSizes},
    };
    int query_count = (enc->codec == SNAIL_VA_CODEC_HEVC) ? 5 : 3;
    VAStatus st = vaGetConfigAttributes(enc->dpy, enc->profile, enc->entrypoint, query, query_count);
    if (st != VA_STATUS_SUCCESS) {
        set_err(err_buf, err_cap, "vaGetConfigAttributes failed");
        return -1;
    }
    if ((query[0].value & VA_RT_FORMAT_YUV420) == 0) {
        set_err(err_buf, err_cap, "VA_RT_FORMAT_YUV420 unsupported");
        return -1;
    }
    if (bitrate_bps > 0 && (query[1].value & VA_RC_CBR)) {
        enc->rc_mode = VA_RC_CBR;
    } else if (bitrate_bps > 0 && (query[1].value & VA_RC_VBR)) {
        enc->rc_mode = VA_RC_VBR;
    } else {
        enc->rc_mode = VA_RC_CQP;
    }

    uint32_t wanted_packed = VA_ENC_PACKED_HEADER_SEQUENCE | VA_ENC_PACKED_HEADER_PICTURE;
    if ((query[2].value & wanted_packed) != wanted_packed) {
        set_err(err_buf, err_cap, "driver does not support packed parameter headers");
        return -1;
    }
    if (enc->codec != SNAIL_VA_CODEC_AV1 && (query[2].value & VA_ENC_PACKED_HEADER_SLICE)) {
        wanted_packed |= VA_ENC_PACKED_HEADER_SLICE;
    }
    enc->packed_hdr_mask = wanted_packed;

    if (enc->codec == SNAIL_VA_CODEC_HEVC) {
        /* Defaults matching common VAProfileHEVCMain low-power drivers. */
        enc->hevc_log2_max_ctb = 6; /* 64 */
        enc->hevc_log2_min_cb = 3;  /* 8 */
        enc->hevc_log2_max_tb = 5;  /* 32 */
        enc->hevc_log2_min_tb = 2;  /* 4 */
        enc->hevc_depth_inter = 2;
        enc->hevc_depth_intra = 2;
        enc->hevc_amp = 0;
        enc->hevc_sao = 0;
        enc->hevc_strong_intra_smoothing = 0;
        enc->hevc_cu_qp_delta = 0;

        if (query[4].value != VA_ATTRIB_NOT_SUPPORTED) {
            VAConfigAttribValEncHEVCBlockSizes blk;
            blk.value = query[4].value;
            uint8_t max_ctb = (uint8_t)(blk.bits.log2_max_coding_tree_block_size_minus3 + 3u);
            uint8_t min_cb = (uint8_t)(blk.bits.log2_min_luma_coding_block_size_minus3 + 3u);
            uint8_t max_tb = (uint8_t)(blk.bits.log2_max_luma_transform_block_size_minus2 + 2u);
            uint8_t min_tb = (uint8_t)(blk.bits.log2_min_luma_transform_block_size_minus2 + 2u);
            if (max_ctb >= min_cb && max_ctb <= 6u) {
                enc->hevc_log2_max_ctb = max_ctb;
                enc->hevc_log2_min_cb = min_cb;
            }
            if (max_tb >= min_tb && max_tb <= 5u) {
                enc->hevc_log2_max_tb = max_tb;
                enc->hevc_log2_min_tb = min_tb;
            }
            uint8_t di = (uint8_t)blk.bits.max_max_transform_hierarchy_depth_inter;
            uint8_t min_di = (uint8_t)blk.bits.min_max_transform_hierarchy_depth_inter;
            uint8_t da = (uint8_t)blk.bits.max_max_transform_hierarchy_depth_intra;
            uint8_t min_da = (uint8_t)blk.bits.min_max_transform_hierarchy_depth_intra;
            enc->hevc_depth_inter = (di >= 2u && 2u >= min_di) ? 2u : di;
            enc->hevc_depth_intra = (da >= 2u && 2u >= min_da) ? 2u : da;
        }
        if (query[3].value != VA_ATTRIB_NOT_SUPPORTED) {
            VAConfigAttribValEncHEVCFeatures feat;
            feat.value = query[3].value;
            enc->hevc_amp = (feat.bits.amp == VA_FEATURE_REQUIRED) ? 1u : 0u;
            enc->hevc_sao = (feat.bits.sao != VA_FEATURE_NOT_SUPPORTED) ? 1u : 0u;
            enc->hevc_strong_intra_smoothing =
                (feat.bits.strong_intra_smoothing != VA_FEATURE_NOT_SUPPORTED) ? 1u : 0u;
            enc->hevc_cu_qp_delta =
                (feat.bits.cu_qp_delta == VA_FEATURE_REQUIRED ||
                 (feat.bits.cu_qp_delta != VA_FEATURE_NOT_SUPPORTED && enc->rc_mode != VA_RC_CQP))
                    ? 1u
                    : 0u;
        }
    }

    VAConfigAttrib cfg_attribs[3] = {
        {.type = VAConfigAttribRTFormat, .value = VA_RT_FORMAT_YUV420},
        {.type = VAConfigAttribRateControl, .value = enc->rc_mode},
        {.type = VAConfigAttribEncPackedHeaders, .value = enc->packed_hdr_mask},
    };
    st = vaCreateConfig(enc->dpy, enc->profile, enc->entrypoint, cfg_attribs, 3, &enc->config_id);
    if (st != VA_STATUS_SUCCESS) {
        set_err(err_buf, err_cap, "vaCreateConfig failed");
        return -1;
    }

    VASurfaceAttrib surf_attrib = {
        .type = VASurfaceAttribPixelFormat,
        .flags = VA_SURFACE_ATTRIB_SETTABLE,
        .value = {.type = VAGenericValueTypeInteger, .value = {.i = VA_FOURCC_NV12}},
    };
    st = vaCreateSurfaces(enc->dpy, VA_RT_FORMAT_YUV420, enc->aligned_w, enc->aligned_h,
                          enc->input_surfaces, ring_len, &surf_attrib, 1);
    if (st != VA_STATUS_SUCCESS) {
        set_err(err_buf, err_cap, "vaCreateSurfaces (input ring) failed");
        destroy_stream_resources(enc);
        return -1;
    }
    enc->ring_len = ring_len;

    if (enc->codec == SNAIL_VA_CODEC_H264) {
        enc->use_cabac = (enc->profile != VAProfileH264ConstrainedBaseline) ? 1u : 0u;
        enc->use_8x8 = (enc->profile == VAProfileH264High) ? 1u : 0u;
    } else {
        enc->use_cabac = 1u;
        enc->use_8x8 = 0u;
    }

    st = vaCreateSurfaces(enc->dpy, VA_RT_FORMAT_YUV420, enc->aligned_w, enc->aligned_h,
                          enc->recon_surfaces, 2, &surf_attrib, 1);
    if (st != VA_STATUS_SUCCESS) {
        set_err(err_buf, err_cap, "vaCreateSurfaces (recon) failed");
        destroy_stream_resources(enc);
        return -1;
    }
    enc->has_ref = 0;
    enc->ref_slot = 0;
    enc->gop_pos = 0;
    enc->max_gop_frames = 240;
    enc->frame_num = 0;
    enc->poc = 0;
    enc->hevc_poc = 0;
    enc->av1_order_hint = 0;
    enc->bitrate_dirty = 0;

    st = vaCreateContext(enc->dpy, enc->config_id, (int)enc->aligned_w, (int)enc->aligned_h,
                         VA_PROGRESSIVE, enc->input_surfaces, (int)enc->ring_len, &enc->context_id);
    if (st != VA_STATUS_SUCCESS) {
        set_err(err_buf, err_cap, "vaCreateContext failed");
        destroy_stream_resources(enc);
        return -1;
    }

    st = vaCreateBuffer(enc->dpy, enc->context_id, VAEncCodedBufferType,
                        enc->coded_buf_size, 1, NULL, &enc->coded_buf);
    if (st != VA_STATUS_SUCCESS) {
        set_err(err_buf, err_cap, "vaCreateBuffer (coded_buf) failed");
        destroy_stream_resources(enc);
        return -1;
    }
    return 0;
}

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
) {
    if (!render_node || !out_enc ||
        (codec != SNAIL_VA_CODEC_H264 && codec != SNAIL_VA_CODEC_HEVC && codec != SNAIL_VA_CODEC_AV1)) {
        set_err(err_buf, err_cap, "invalid arguments to snail_va_enc_open_with_codec");
        return -1;
    }
    *out_enc = NULL;
    int fd = open(render_node, O_RDWR | O_CLOEXEC);
    if (fd < 0) {
        snprintf(err_buf, err_cap ? err_cap : 0, "open %s: %s", render_node, strerror(errno));
        return -1;
    }
    VADisplay dpy = vaGetDisplayDRM(fd);
    if (!dpy) {
        close(fd);
        set_err(err_buf, err_cap, "vaGetDisplayDRM failed");
        return -1;
    }
    int maj = 0, min = 0;
    if (vaInitialize(dpy, &maj, &min) != VA_STATUS_SUCCESS) {
        vaTerminate(dpy);
        close(fd);
        set_err(err_buf, err_cap, "vaInitialize failed");
        return -1;
    }

    SnailVaEnc *enc = calloc(1, sizeof(*enc));
    if (!enc) {
        vaTerminate(dpy);
        close(fd);
        set_err(err_buf, err_cap, "oom");
        return -1;
    }
    enc->drm_fd = fd;
    enc->dpy = dpy;
    enc->codec = codec;
    enc->config_id = VA_INVALID_ID;
    enc->context_id = VA_INVALID_ID;
    enc->coded_buf = VA_INVALID_ID;
    enc->recon_surfaces[0] = VA_INVALID_SURFACE;
    enc->recon_surfaces[1] = VA_INVALID_SURFACE;
    for (uint32_t i = 0; i < SNAIL_MAX_SURFACE_RING; ++i) {
        enc->input_surfaces[i] = VA_INVALID_SURFACE;
    }

    if (select_profile_entrypoint_for_dpy(
            enc->dpy, enc->codec, &enc->profile, &enc->entrypoint, err_buf, err_cap) != 0 ||
        init_stream_resources(enc, width, height, fps_num, bitrate_bps, ring_len, err_buf, err_cap) != 0) {
        snail_va_enc_close(enc);
        return -1;
    }
    *out_enc = enc;
    return 0;
}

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
) {
    return snail_va_enc_open_with_codec(
        render_node, SNAIL_VA_CODEC_H264, width, height, fps_num, bitrate_bps, ring_len,
        out_enc, err_buf, err_cap
    );
}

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
) {
    if (!enc || (codec != SNAIL_VA_CODEC_H264 && codec != SNAIL_VA_CODEC_HEVC &&
                 codec != SNAIL_VA_CODEC_AV1)
        || width < 64 || height < 64 || width > 16384u || height > 16384u
        || (width % 4u) != 0 || (height % 2u) != 0
        || fps_num == 0 || bitrate_bps == 0
        || ring_len == 0 || ring_len > SNAIL_MAX_SURFACE_RING) {
        set_err(err_buf, err_cap, "invalid reconfigure arguments");
        return -1;
    }
    VAProfile new_profile = enc->profile;
    VAEntrypoint new_ep = enc->entrypoint;
    if (codec != enc->codec) {
        if (select_profile_entrypoint_for_dpy(
                enc->dpy, codec, &new_profile, &new_ep, err_buf, err_cap) != 0) {
            return -1;
        }
    }
    destroy_stream_resources(enc);
    enc->codec = codec;
    enc->profile = new_profile;
    enc->entrypoint = new_ep;
    return init_stream_resources(enc, width, height, fps_num, bitrate_bps, ring_len, err_buf, err_cap);
}

int snail_va_enc_reconfigure(
    SnailVaEnc *enc,
    uint32_t width,
    uint32_t height,
    uint32_t fps_num,
    uint32_t bitrate_bps,
    uint32_t ring_len,
    char *err_buf,
    size_t err_cap
) {
    if (!enc) {
        set_err(err_buf, err_cap, "null SnailVaEnc");
        return -1;
    }
    return snail_va_enc_reconfigure_with_codec(
        enc, enc->codec, width, height, fps_num, bitrate_bps, ring_len, err_buf, err_cap
    );
}

int snail_va_enc_set_bitrate(
    SnailVaEnc *enc,
    uint32_t bitrate_bps,
    char *err_buf,
    size_t err_cap
) {
    if (!enc || bitrate_bps == 0) {
        set_err(err_buf, err_cap, "invalid bitrate update");
        return -1;
    }
    if (enc->bitrate_bps != bitrate_bps) {
        enc->bitrate_bps = bitrate_bps;
        enc->bitrate_dirty = 1;
    }
    return 0;
}

int snail_va_enc_codec(const SnailVaEnc *enc) {
    return enc ? enc->codec : -1;
}

int snail_va_enc_export_surface(
    const SnailVaEnc *enc,
    uint32_t index,
    SnailVaSurfaceExport *out_surface,
    char *err_buf,
    size_t err_cap
) {
    if (!enc || !out_surface || index >= enc->ring_len) {
        set_err(err_buf, err_cap, "invalid surface export arguments");
        return -1;
    }
    VADRMPRIMESurfaceDescriptor desc;
    memset(&desc, 0, sizeof(desc));
    VAStatus st = vaExportSurfaceHandle(
        enc->dpy,
        enc->input_surfaces[index],
        VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME_2,
        VA_EXPORT_SURFACE_READ_WRITE | VA_EXPORT_SURFACE_SEPARATE_LAYERS,
        &desc
    );
    if (st != VA_STATUS_SUCCESS) {
        set_err(err_buf, err_cap, "vaExportSurfaceHandle(DRM_PRIME_2) failed");
        return -1;
    }
    if (desc.num_objects != 1 || desc.num_layers != 2 || desc.objects[0].fd < 0) {
        for (uint32_t i = 0; i < desc.num_objects; ++i) {
            if (desc.objects[i].fd >= 0) close(desc.objects[i].fd);
        }
        set_err(err_buf, err_cap, "unexpected VA surface DRM PRIME layout");
        return -1;
    }
    memset(out_surface, 0, sizeof(*out_surface));
    out_surface->dmabuf_fd = desc.objects[0].fd;
    out_surface->width = enc->width;
    out_surface->height = enc->height;
    out_surface->aligned_width = enc->aligned_w;
    out_surface->aligned_height = enc->aligned_h;
    out_surface->object_size = desc.objects[0].size;
    out_surface->drm_modifier = desc.objects[0].drm_format_modifier;
    out_surface->y_offset = desc.layers[0].offset[0];
    out_surface->y_pitch = desc.layers[0].pitch[0];
    out_surface->uv_offset = desc.layers[1].offset[0];
    out_surface->uv_pitch = desc.layers[1].pitch[0];
    return 0;
}

static int submit_packed_header(
    VADisplay dpy,
    VAContextID ctx,
    VAEncPackedHeaderType type,
    const uint8_t *bytes,
    uint32_t bit_len
) {
    VAEncPackedHeaderParameterBuffer param;
    memset(&param, 0, sizeof(param));
    param.type = type;
    param.bit_length = bit_len;
    param.has_emulation_bytes = 1;

    VABufferID bufs[2] = {VA_INVALID_ID, VA_INVALID_ID};
    if (vaCreateBuffer(dpy, ctx, VAEncPackedHeaderParameterBufferType,
                       sizeof(param), 1, &param, &bufs[0]) != VA_STATUS_SUCCESS) {
        return -1;
    }
    size_t byte_len = (bit_len + 7u) / 8u;
    if (vaCreateBuffer(dpy, ctx, VAEncPackedHeaderDataBufferType,
                       (unsigned int)byte_len, 1, (void *)bytes, &bufs[1]) != VA_STATUS_SUCCESS) {
        vaDestroyBuffer(dpy, bufs[0]);
        return -1;
    }
    VAStatus st = vaRenderPicture(dpy, ctx, bufs, 2);
    vaDestroyBuffer(dpy, bufs[0]);
    vaDestroyBuffer(dpy, bufs[1]);
    return (st == VA_STATUS_SUCCESS) ? 0 : -1;
}

static void submit_rc_hrd_misc(SnailVaEnc *enc, VABufferID *rc_buf, VABufferID *hrd_buf) {
    if (enc->rc_mode == VA_RC_CQP) {
        return;
    }
    struct {
        VAEncMiscParameterBuffer hdr;
        VAEncMiscParameterRateControl rc;
    } rc_msg;
    memset(&rc_msg, 0, sizeof(rc_msg));
    rc_msg.hdr.type = VAEncMiscParameterTypeRateControl;
    rc_msg.rc.bits_per_second = enc->bitrate_bps;
    rc_msg.rc.target_percentage = 100;
    rc_msg.rc.window_size = 500;
    rc_msg.rc.initial_qp = SNAIL_QP_DEFAULT;
    rc_msg.rc.min_qp = 12;
    if (enc->codec == SNAIL_VA_CODEC_AV1) {
        /* AV1 rate control works on the 0..255 qindex scale. */
        rc_msg.rc.initial_qp = 0;
        rc_msg.rc.min_qp = 1;
        rc_msg.rc.max_qp = 255;
    }
    if (vaCreateBuffer(enc->dpy, enc->context_id, VAEncMiscParameterBufferType,
                       sizeof(rc_msg), 1, &rc_msg, rc_buf) == VA_STATUS_SUCCESS) {
        vaRenderPicture(enc->dpy, enc->context_id, rc_buf, 1);
    }

    struct {
        VAEncMiscParameterBuffer hdr;
        VAEncMiscParameterHRD hrd;
    } hrd_msg;
    memset(&hrd_msg, 0, sizeof(hrd_msg));
    hrd_msg.hdr.type = VAEncMiscParameterTypeHRD;
    uint32_t buf_bits = enc->bitrate_bps / 2u;
    if (buf_bits < 100000u) buf_bits = 100000u;
    hrd_msg.hrd.initial_buffer_fullness = buf_bits / 2u;
    hrd_msg.hrd.buffer_size = buf_bits;
    if (vaCreateBuffer(enc->dpy, enc->context_id, VAEncMiscParameterBufferType,
                       sizeof(hrd_msg), 1, &hrd_msg, hrd_buf) == VA_STATUS_SUCCESS) {
        vaRenderPicture(enc->dpy, enc->context_id, hrd_buf, 1);
    }
}

static void submit_fps_misc(SnailVaEnc *enc, VABufferID *fps_buf) {
    struct {
        VAEncMiscParameterBuffer hdr;
        VAEncMiscParameterFrameRate fps;
    } fps_msg;
    memset(&fps_msg, 0, sizeof(fps_msg));
    fps_msg.hdr.type = VAEncMiscParameterTypeFrameRate;
    fps_msg.fps.framerate = enc->fps_num;
    if (vaCreateBuffer(enc->dpy, enc->context_id, VAEncMiscParameterBufferType,
                       sizeof(fps_msg), 1, &fps_msg, fps_buf) == VA_STATUS_SUCCESS) {
        vaRenderPicture(enc->dpy, enc->context_id, fps_buf, 1);
    }
}

const char *snail_va_enc_profile_name(const SnailVaEnc *enc) {
    if (!enc) return "unknown";
    if (enc->codec == SNAIL_VA_CODEC_HEVC) {
        return "HEVCMain";
    }
    if (enc->codec == SNAIL_VA_CODEC_AV1) {
        return "AV1Main";
    }
    if (enc->profile == VAProfileH264High) {
        return enc->use_cabac ? "H264High+CABAC" : "H264High+CAVLC";
    }
    if (enc->profile == VAProfileH264Main) {
        return enc->use_cabac ? "H264Main+CABAC" : "H264Main+CAVLC";
    }
    return "H264ConstrainedBaseline+CAVLC";
}

static int encode_h264_picture(
    SnailVaEnc *enc,
    uint32_t index,
    uint64_t frame_seq,
    int is_idr,
    int allow_p,
    uint32_t curr_slot,
    char *err_buf,
    size_t err_cap
) {
    uint16_t cur_frame_num = is_idr ? 0u : enc->frame_num;
    uint16_t cur_poc = is_idr ? 0u : enc->poc;
    int rc = 0;
    VABufferID seq_buf = VA_INVALID_ID;
    VABufferID pic_buf = VA_INVALID_ID;
    VABufferID slice_buf = VA_INVALID_ID;
    VABufferID rc_buf = VA_INVALID_ID;
    VABufferID fps_buf = VA_INVALID_ID;
    VABufferID hrd_buf = VA_INVALID_ID;

    if (is_idr) {
        VAEncSequenceParameterBufferH264 seq;
        memset(&seq, 0, sizeof(seq));
        seq.seq_parameter_set_id = 0;
        seq.level_idc = 51;
        uint32_t gop_len = allow_p ? (enc->max_gop_frames ? enc->max_gop_frames : 240u) : 1u;
        seq.intra_period = gop_len;
        seq.intra_idr_period = gop_len;
        seq.ip_period = 1;
        seq.bits_per_second = enc->bitrate_bps;
        seq.max_num_ref_frames = 1;
        seq.picture_width_in_mbs = (uint16_t)(enc->aligned_w / 16u);
        seq.picture_height_in_mbs = (uint16_t)(enc->aligned_h / 16u);
        seq.seq_fields.bits.chroma_format_idc = 1;
        seq.seq_fields.bits.frame_mbs_only_flag = 1;
        seq.seq_fields.bits.direct_8x8_inference_flag = 1;
        seq.seq_fields.bits.log2_max_frame_num_minus4 = 0;
        seq.seq_fields.bits.pic_order_cnt_type = 0;
        seq.seq_fields.bits.log2_max_pic_order_cnt_lsb_minus4 = 4;
        if (enc->aligned_w != enc->width || enc->aligned_h != enc->height) {
            seq.frame_cropping_flag = 1;
            seq.frame_crop_right_offset = (enc->aligned_w - enc->width) / 2u;
            seq.frame_crop_bottom_offset = (enc->aligned_h - enc->height) / 2u;
        }
        seq.vui_parameters_present_flag = 1;
        seq.vui_fields.bits.timing_info_present_flag = 1;
        seq.vui_fields.bits.fixed_frame_rate_flag = 1;
        seq.vui_fields.bits.bitstream_restriction_flag = 1;
        seq.vui_fields.bits.motion_vectors_over_pic_boundaries_flag = 1;
        seq.vui_fields.bits.log2_max_mv_length_horizontal = 16;
        seq.vui_fields.bits.log2_max_mv_length_vertical = 16;
        seq.num_units_in_tick = 1;
        seq.time_scale = enc->fps_num * 2u;

        if (vaCreateBuffer(enc->dpy, enc->context_id, VAEncSequenceParameterBufferType,
                           sizeof(seq), 1, &seq, &seq_buf) != VA_STATUS_SUCCESS ||
            vaRenderPicture(enc->dpy, enc->context_id, &seq_buf, 1) != VA_STATUS_SUCCESS) {
            set_err(err_buf, err_cap, "VAEncSequenceParameterBuffer(H264) failed");
            rc = -1;
            goto cleanup;
        }
        submit_rc_hrd_misc(enc, &rc_buf, &hrd_buf);
        submit_fps_misc(enc, &fps_buf);
        enc->bitrate_dirty = 0;

        uint8_t sps_nal[256];
        size_t sps_len = build_h264_sps_bt709(enc, sps_nal, sizeof(sps_nal));
        if (sps_len == 0 || submit_packed_header(enc->dpy, enc->context_id,
                                                 VAEncPackedHeaderSequence,
                                                 sps_nal, (uint32_t)sps_len * 8u) != 0) {
            set_err(err_buf, err_cap, "submit packed H264 SPS failed");
            rc = -1;
            goto cleanup;
        }

        uint8_t pps_nal[128];
        size_t pps_len = build_h264_pps(enc, pps_nal, sizeof(pps_nal));
        if (pps_len == 0 || submit_packed_header(enc->dpy, enc->context_id,
                                                 VAEncPackedHeaderPicture,
                                                 pps_nal, (uint32_t)pps_len * 8u) != 0) {
            set_err(err_buf, err_cap, "submit packed H264 PPS failed");
            rc = -1;
            goto cleanup;
        }
    } else if (enc->bitrate_dirty) {
        submit_rc_hrd_misc(enc, &rc_buf, &hrd_buf);
        enc->bitrate_dirty = 0;
    }

    VAPictureH264 curr_pic;
    memset(&curr_pic, 0, sizeof(curr_pic));
    curr_pic.picture_id = enc->recon_surfaces[curr_slot];
    curr_pic.frame_idx = cur_frame_num;
    curr_pic.flags = VA_PICTURE_H264_SHORT_TERM_REFERENCE;
    curr_pic.TopFieldOrderCnt = (int32_t)cur_poc;
    curr_pic.BottomFieldOrderCnt = (int32_t)cur_poc;

    VAEncPictureParameterBufferH264 pic;
    memset(&pic, 0, sizeof(pic));
    pic.CurrPic = curr_pic;
    for (int i = 0; i < 16; ++i) {
        pic.ReferenceFrames[i].picture_id = VA_INVALID_SURFACE;
        pic.ReferenceFrames[i].flags = VA_PICTURE_H264_INVALID;
    }
    if (!is_idr) {
        pic.ReferenceFrames[0] = enc->ref_pic;
    }
    pic.coded_buf = enc->coded_buf;
    pic.pic_parameter_set_id = 0;
    pic.seq_parameter_set_id = 0;
    pic.frame_num = cur_frame_num;
    pic.pic_init_qp = 26;
    pic.pic_fields.bits.idr_pic_flag = is_idr ? 1u : 0u;
    pic.pic_fields.bits.reference_pic_flag = 1u;
    pic.pic_fields.bits.entropy_coding_mode_flag = enc->use_cabac;
    pic.pic_fields.bits.transform_8x8_mode_flag = enc->use_8x8;
    pic.pic_fields.bits.deblocking_filter_control_present_flag = 1;

    if (vaCreateBuffer(enc->dpy, enc->context_id, VAEncPictureParameterBufferType,
                       sizeof(pic), 1, &pic, &pic_buf) != VA_STATUS_SUCCESS ||
        vaRenderPicture(enc->dpy, enc->context_id, &pic_buf, 1) != VA_STATUS_SUCCESS) {
        set_err(err_buf, err_cap, "VAEncPictureParameterBuffer(H264) failed");
        rc = -1;
        goto cleanup;
    }

    uint16_t idr_pic_id = is_idr ? (uint16_t)(frame_seq & 0xFFFFu) : 0u;
    if (enc->packed_hdr_mask & VA_ENC_PACKED_HEADER_SLICE) {
        uint8_t slice_nal[128];
        uint32_t slice_bits = 0;
        size_t slice_len = build_h264_slice_bits(
            enc, is_idr, idr_pic_id, cur_frame_num, cur_poc, slice_nal, sizeof(slice_nal), &slice_bits);
        if (slice_len == 0 || submit_packed_header(enc->dpy, enc->context_id,
                                                   VAEncPackedHeaderSlice,
                                                   slice_nal, slice_bits) != 0) {
            set_err(err_buf, err_cap, "submit packed H264 slice header failed");
            rc = -1;
            goto cleanup;
        }
    }

    VAEncSliceParameterBufferH264 slice;
    memset(&slice, 0, sizeof(slice));
    slice.macroblock_address = 0;
    slice.num_macroblocks = (enc->aligned_w / 16u) * (enc->aligned_h / 16u);
    slice.macroblock_info = VA_INVALID_ID;
    slice.slice_type = is_idr ? 2u : 0u;
    slice.pic_parameter_set_id = 0;
    slice.idr_pic_id = idr_pic_id;
    slice.pic_order_cnt_lsb = cur_poc & 0xFFu;
    slice.slice_qp_delta = SNAIL_QP_DEFAULT - 26;
    slice.cabac_init_idc = 0;
    for (int i = 0; i < 32; ++i) {
        slice.RefPicList0[i].picture_id = VA_INVALID_SURFACE;
        slice.RefPicList0[i].flags = VA_PICTURE_H264_INVALID;
        slice.RefPicList1[i].picture_id = VA_INVALID_SURFACE;
        slice.RefPicList1[i].flags = VA_PICTURE_H264_INVALID;
    }
    if (!is_idr) {
        slice.num_ref_idx_l0_active_minus1 = 0;
        slice.RefPicList0[0] = enc->ref_pic;
    }

    if (vaCreateBuffer(enc->dpy, enc->context_id, VAEncSliceParameterBufferType,
                       sizeof(slice), 1, &slice, &slice_buf) != VA_STATUS_SUCCESS ||
        vaRenderPicture(enc->dpy, enc->context_id, &slice_buf, 1) != VA_STATUS_SUCCESS) {
        set_err(err_buf, err_cap, "VAEncSliceParameterBuffer(H264) failed");
        rc = -1;
        goto cleanup;
    }
    (void)index;

cleanup:
    if (seq_buf != VA_INVALID_ID) vaDestroyBuffer(enc->dpy, seq_buf);
    if (rc_buf != VA_INVALID_ID) vaDestroyBuffer(enc->dpy, rc_buf);
    if (hrd_buf != VA_INVALID_ID) vaDestroyBuffer(enc->dpy, hrd_buf);
    if (fps_buf != VA_INVALID_ID) vaDestroyBuffer(enc->dpy, fps_buf);
    if (pic_buf != VA_INVALID_ID) vaDestroyBuffer(enc->dpy, pic_buf);
    if (slice_buf != VA_INVALID_ID) vaDestroyBuffer(enc->dpy, slice_buf);
    if (rc == 0) {
        enc->ref_pic = curr_pic;
        enc->frame_num = (uint16_t)((cur_frame_num + 1u) & 0xFu);
        enc->poc = (uint16_t)((cur_poc + 2u) & 0xFFu);
    }
    return rc;
}

static int encode_hevc_picture(
    SnailVaEnc *enc,
    int is_idr,
    int allow_p,
    uint32_t curr_slot,
    char *err_buf,
    size_t err_cap
) {
    int32_t cur_poc = is_idr ? 0 : enc->hevc_poc;
    int rc = 0;
    VABufferID seq_buf = VA_INVALID_ID;
    VABufferID pic_buf = VA_INVALID_ID;
    VABufferID slice_buf = VA_INVALID_ID;
    VABufferID rc_buf = VA_INVALID_ID;
    VABufferID fps_buf = VA_INVALID_ID;
    VABufferID hrd_buf = VA_INVALID_ID;

    if (is_idr) {
        VAEncSequenceParameterBufferHEVC seq;
        memset(&seq, 0, sizeof(seq));
        seq.general_profile_idc = 1;
        seq.general_level_idc = 153;
        seq.general_tier_flag = 0;
        uint32_t gop_len = allow_p ? (enc->max_gop_frames ? enc->max_gop_frames : 240u) : 1u;
        seq.intra_period = gop_len;
        seq.intra_idr_period = gop_len;
        seq.ip_period = 1;
        seq.bits_per_second = enc->bitrate_bps;
        seq.pic_width_in_luma_samples = (uint16_t)enc->aligned_w;
        seq.pic_height_in_luma_samples = (uint16_t)enc->aligned_h;
        seq.seq_fields.bits.chroma_format_idc = 1;
        seq.seq_fields.bits.strong_intra_smoothing_enabled_flag = enc->hevc_strong_intra_smoothing;
        seq.seq_fields.bits.amp_enabled_flag = enc->hevc_amp;
        seq.seq_fields.bits.sample_adaptive_offset_enabled_flag = enc->hevc_sao;
        seq.seq_fields.bits.low_delay_seq = 1;
        seq.log2_min_luma_coding_block_size_minus3 = (uint8_t)(enc->hevc_log2_min_cb - 3u);
        seq.log2_diff_max_min_luma_coding_block_size =
            (uint8_t)(enc->hevc_log2_max_ctb - enc->hevc_log2_min_cb);
        seq.log2_min_transform_block_size_minus2 = (uint8_t)(enc->hevc_log2_min_tb - 2u);
        seq.log2_diff_max_min_transform_block_size =
            (uint8_t)(enc->hevc_log2_max_tb - enc->hevc_log2_min_tb);
        seq.max_transform_hierarchy_depth_inter = enc->hevc_depth_inter;
        seq.max_transform_hierarchy_depth_intra = enc->hevc_depth_intra;
        seq.vui_parameters_present_flag = 1;
        seq.vui_fields.bits.vui_timing_info_present_flag = 1;
        seq.vui_fields.bits.bitstream_restriction_flag = 1;
        seq.vui_fields.bits.motion_vectors_over_pic_boundaries_flag = 1;
        seq.vui_fields.bits.restricted_ref_pic_lists_flag = 1;
        seq.vui_fields.bits.log2_max_mv_length_horizontal = 15;
        seq.vui_fields.bits.log2_max_mv_length_vertical = 15;
        seq.vui_num_units_in_tick = 1;
        seq.vui_time_scale = enc->fps_num;

        if (vaCreateBuffer(enc->dpy, enc->context_id, VAEncSequenceParameterBufferType,
                           sizeof(seq), 1, &seq, &seq_buf) != VA_STATUS_SUCCESS ||
            vaRenderPicture(enc->dpy, enc->context_id, &seq_buf, 1) != VA_STATUS_SUCCESS) {
            set_err(err_buf, err_cap, "VAEncSequenceParameterBuffer(HEVC) failed");
            rc = -1;
            goto cleanup;
        }
        submit_rc_hrd_misc(enc, &rc_buf, &hrd_buf);
        submit_fps_misc(enc, &fps_buf);
        enc->bitrate_dirty = 0;

        uint8_t vps_nal[128];
        size_t vps_len = build_hevc_vps(vps_nal, sizeof(vps_nal));
        if (vps_len == 0 || submit_packed_header(enc->dpy, enc->context_id,
                                                 VAEncPackedHeaderSequence,
                                                 vps_nal, (uint32_t)vps_len * 8u) != 0) {
            set_err(err_buf, err_cap, "submit packed HEVC VPS failed");
            rc = -1;
            goto cleanup;
        }

        uint8_t sps_nal[256];
        size_t sps_len = build_hevc_sps_bt709(enc, sps_nal, sizeof(sps_nal));
        if (sps_len == 0 || submit_packed_header(enc->dpy, enc->context_id,
                                                 VAEncPackedHeaderSequence,
                                                 sps_nal, (uint32_t)sps_len * 8u) != 0) {
            set_err(err_buf, err_cap, "submit packed HEVC SPS failed");
            rc = -1;
            goto cleanup;
        }

        uint8_t pps_nal[128];
        size_t pps_len = build_hevc_pps(enc, pps_nal, sizeof(pps_nal));
        if (pps_len == 0 || submit_packed_header(enc->dpy, enc->context_id,
                                                 VAEncPackedHeaderPicture,
                                                 pps_nal, (uint32_t)pps_len * 8u) != 0) {
            set_err(err_buf, err_cap, "submit packed HEVC PPS failed");
            rc = -1;
            goto cleanup;
        }
    } else if (enc->bitrate_dirty) {
        submit_rc_hrd_misc(enc, &rc_buf, &hrd_buf);
        enc->bitrate_dirty = 0;
    }

    VAPictureHEVC curr_pic;
    memset(&curr_pic, 0, sizeof(curr_pic));
    curr_pic.picture_id = enc->recon_surfaces[curr_slot];
    curr_pic.pic_order_cnt = cur_poc;
    curr_pic.flags = 0;

    VAEncPictureParameterBufferHEVC pic;
    memset(&pic, 0, sizeof(pic));
    pic.decoded_curr_pic = curr_pic;
    for (int i = 0; i < 15; ++i) {
        pic.reference_frames[i].picture_id = VA_INVALID_SURFACE;
        pic.reference_frames[i].flags = VA_PICTURE_HEVC_INVALID;
    }
    if (!is_idr) {
        VAPictureHEVC ref_entry = enc->hevc_ref_pic;
        ref_entry.flags = VA_PICTURE_HEVC_RPS_ST_CURR_BEFORE;
        pic.reference_frames[0] = ref_entry;
    }
    pic.coded_buf = enc->coded_buf;
    pic.collocated_ref_pic_index = 0xFFu;
    pic.pic_init_qp = 26;
    pic.diff_cu_qp_delta_depth = hevc_diff_cu_qp_delta_depth(enc);
    pic.log2_parallel_merge_level_minus2 = 0;
    pic.num_ref_idx_l0_default_active_minus1 = 0;
    pic.num_ref_idx_l1_default_active_minus1 = 0;
    pic.slice_pic_parameter_set_id = 0;
    pic.nal_unit_type = is_idr ? 19u : 1u;
    pic.pic_fields.bits.idr_pic_flag = is_idr ? 1u : 0u;
    pic.pic_fields.bits.coding_type = is_idr ? 1u : 2u;
    pic.pic_fields.bits.reference_pic_flag = 1u;
    pic.pic_fields.bits.cu_qp_delta_enabled_flag = enc->hevc_cu_qp_delta;
    pic.pic_fields.bits.pps_loop_filter_across_slices_enabled_flag = 1u;

    if (vaCreateBuffer(enc->dpy, enc->context_id, VAEncPictureParameterBufferType,
                       sizeof(pic), 1, &pic, &pic_buf) != VA_STATUS_SUCCESS ||
        vaRenderPicture(enc->dpy, enc->context_id, &pic_buf, 1) != VA_STATUS_SUCCESS) {
        set_err(err_buf, err_cap, "VAEncPictureParameterBuffer(HEVC) failed");
        rc = -1;
        goto cleanup;
    }

    if (enc->packed_hdr_mask & VA_ENC_PACKED_HEADER_SLICE) {
        uint8_t slice_nal[128];
        uint32_t slice_bits = 0;
        size_t slice_len =
            build_hevc_slice_bits(enc, is_idr, (uint32_t)cur_poc, slice_nal, sizeof(slice_nal), &slice_bits);
        if (slice_len == 0 || submit_packed_header(enc->dpy, enc->context_id,
                                                   VAEncPackedHeaderSlice,
                                                   slice_nal, slice_bits) != 0) {
            set_err(err_buf, err_cap, "submit packed HEVC slice header failed");
            rc = -1;
            goto cleanup;
        }
    }

    uint32_t ctb_size = 1u << enc->hevc_log2_max_ctb;
    uint32_t ctb_w = (enc->aligned_w + ctb_size - 1u) / ctb_size;
    uint32_t ctb_h = (enc->aligned_h + ctb_size - 1u) / ctb_size;

    VAEncSliceParameterBufferHEVC slice;
    memset(&slice, 0, sizeof(slice));
    slice.slice_segment_address = 0;
    slice.num_ctu_in_slice = ctb_w * ctb_h;
    slice.slice_type = is_idr ? 2u : 1u;
    slice.slice_pic_parameter_set_id = 0;
    slice.num_ref_idx_l0_active_minus1 = 0;
    slice.num_ref_idx_l1_active_minus1 = 0;
    for (int i = 0; i < 15; ++i) {
        slice.ref_pic_list0[i].picture_id = VA_INVALID_SURFACE;
        slice.ref_pic_list0[i].flags = VA_PICTURE_HEVC_INVALID;
        slice.ref_pic_list1[i].picture_id = VA_INVALID_SURFACE;
        slice.ref_pic_list1[i].flags = VA_PICTURE_HEVC_INVALID;
    }
    if (!is_idr) {
        VAPictureHEVC ref_entry = enc->hevc_ref_pic;
        ref_entry.flags = VA_PICTURE_HEVC_RPS_ST_CURR_BEFORE;
        slice.ref_pic_list0[0] = ref_entry;
    }
    slice.max_num_merge_cand = 5;
    slice.slice_qp_delta = hevc_slice_qp_delta(enc);
    slice.slice_fields.bits.last_slice_of_pic_flag = 1u;
    slice.slice_fields.bits.slice_sao_luma_flag = enc->hevc_sao;
    slice.slice_fields.bits.slice_sao_chroma_flag = enc->hevc_sao;
    slice.slice_fields.bits.slice_loop_filter_across_slices_enabled_flag = 1u;

    if (vaCreateBuffer(enc->dpy, enc->context_id, VAEncSliceParameterBufferType,
                       sizeof(slice), 1, &slice, &slice_buf) != VA_STATUS_SUCCESS ||
        vaRenderPicture(enc->dpy, enc->context_id, &slice_buf, 1) != VA_STATUS_SUCCESS) {
        set_err(err_buf, err_cap, "VAEncSliceParameterBuffer(HEVC) failed");
        rc = -1;
        goto cleanup;
    }

cleanup:
    if (seq_buf != VA_INVALID_ID) vaDestroyBuffer(enc->dpy, seq_buf);
    if (rc_buf != VA_INVALID_ID) vaDestroyBuffer(enc->dpy, rc_buf);
    if (hrd_buf != VA_INVALID_ID) vaDestroyBuffer(enc->dpy, hrd_buf);
    if (fps_buf != VA_INVALID_ID) vaDestroyBuffer(enc->dpy, fps_buf);
    if (pic_buf != VA_INVALID_ID) vaDestroyBuffer(enc->dpy, pic_buf);
    if (slice_buf != VA_INVALID_ID) vaDestroyBuffer(enc->dpy, slice_buf);
    if (rc == 0) {
        enc->hevc_ref_pic = curr_pic;
        enc->hevc_poc = cur_poc + 1;
    }
    return rc;
}

/* ---------------- AV1 (Main profile, 8-bit 4:2:0) OBU headers ----------------
 *
 * Streamers clips (RFC-0010 R10). A deliberately small configuration the
 * Intel iHD low-power encoder accepts: 64×64 superblocks, one tile, no
 * segmentation, restoration, superres or global motion, TX_MODE_SELECT,
 * switchable interpolation, every frame refreshing all eight reference slots
 * and P frames predicting only from the previous frame. The sequence header
 * and the uncompressed frame header are written here; the driver produces
 * the tile group and, in BRC mode, rewrites base_q_idx, the loop filter and
 * CDEF at the offsets reported in the picture parameters. */

#if SNAIL_HAVE_VA_AV1
#define AV1_OBU_SEQUENCE_HEADER 1
#define AV1_OBU_FRAME_HEADER 3
#define AV1_PRIMARY_REF_NONE 7
#define AV1_BASE_QINDEX 128
#define AV1_LF_LEVEL_Y 15
#define AV1_LF_LEVEL_UV 10

static void av1_level_for_stream(
    const SnailVaEnc *enc,
    uint8_t *out_level_idx,
    uint8_t *out_tier
) {
    uint64_t pixels = (uint64_t)enc->width * (uint64_t)enc->height;
    uint64_t disp_rate = pixels * (uint64_t)enc->fps_num;
    uint32_t bps = enc->bitrate_bps;
    if (pixels <= 8912896ull && disp_rate <= 267386880ull && bps <= 30000000u) {
        *out_level_idx = 12; /* 5.0 */
        *out_tier = 0;
    } else if (pixels <= 8912896ull && disp_rate <= 534773760ull && bps <= 40000000u) {
        *out_level_idx = 13; /* 5.1 */
        *out_tier = 0;
    } else if (pixels <= 8912896ull && disp_rate <= 1069547520ull) {
        *out_level_idx = 14; /* 5.2 */
        *out_tier = (bps > 60000000u) ? 1u : 0u;
    } else {
        *out_level_idx = 16; /* 6.0 */
        *out_tier = (bps > 60000000u) ? 1u : 0u;
    }
}

typedef struct {
    uint32_t qindex;
    uint32_t loopfilter;
    uint32_t cdef;
    uint32_t cdef_bits;
    uint32_t header_bits;
} Av1HeaderOffsets;

static uint32_t bw_bits(const BitWriter *bw) {
    return (uint32_t)(bw->byte_len * 8u + bw->bit_pos);
}

/* AV1 tile_log2(blkSize, target). */
static uint32_t av1_tile_log2(uint32_t blk, uint32_t target) {
    uint32_t k = 0;
    while ((blk << k) < target) {
        k++;
    }
    return k;
}

static void av1_superblocks(const SnailVaEnc *enc, uint32_t *sb_cols, uint32_t *sb_rows) {
    uint32_t mi_cols = 2u * ((enc->width + 7u) >> 3);
    uint32_t mi_rows = 2u * ((enc->height + 7u) >> 3);
    *sb_cols = (mi_cols + 15u) >> 4;
    *sb_rows = (mi_rows + 15u) >> 4;
}

/* OBU header (no extension, with size) + `payload` with a minimal leb128 size. */
static size_t av1_wrap_obu(uint8_t type, const uint8_t *payload, size_t len, uint8_t *out, size_t cap) {
    uint8_t leb[8];
    size_t n = 0;
    size_t v = len;
    do {
        uint8_t byte = (uint8_t)(v & 0x7fu);
        v >>= 7;
        if (v) byte |= 0x80u;
        leb[n++] = byte;
    } while (v && n < sizeof(leb));
    if (1 + n + len > cap) return 0;
    out[0] = (uint8_t)(type << 3) | 0x02u; /* obu_has_size_field */
    memcpy(out + 1, leb, n);
    memcpy(out + 1 + n, payload, len);
    return 1 + n + len;
}

static size_t build_av1_sequence_header(const SnailVaEnc *enc, uint8_t *out, size_t cap) {
    uint8_t level_idx = 12;
    uint8_t tier = 0;
    av1_level_for_stream(enc, &level_idx, &tier);
    BitWriter bw;
    bw_init(&bw);
    bw_put_bits(&bw, 0, 3);              /* seq_profile: Main */
    bw_put_bit(&bw, 0);                  /* still_picture */
    bw_put_bit(&bw, 0);                  /* reduced_still_picture_header */
    bw_put_bit(&bw, 0);                  /* timing_info_present_flag */
    bw_put_bit(&bw, 0);                  /* initial_display_delay_present_flag */
    bw_put_bits(&bw, 0, 5);              /* operating_points_cnt_minus_1 */
    bw_put_bits(&bw, 0, 12);             /* operating_point_idc[0] */
    bw_put_bits(&bw, level_idx, 5);      /* seq_level_idx[0] */
    bw_put_bit(&bw, tier);               /* seq_tier[0] (level > 7) */
    bw_put_bits(&bw, 15, 4);             /* frame_width_bits_minus_1 */
    bw_put_bits(&bw, 15, 4);             /* frame_height_bits_minus_1 */
    bw_put_bits(&bw, enc->width - 1u, 16);
    bw_put_bits(&bw, enc->height - 1u, 16);
    bw_put_bit(&bw, 0); /* frame_id_numbers_present_flag */
    bw_put_bit(&bw, 0); /* use_128x128_superblock */
    bw_put_bit(&bw, 0); /* enable_filter_intra */
    bw_put_bit(&bw, 0); /* enable_intra_edge_filter */
    bw_put_bit(&bw, 0); /* enable_interintra_compound */
    bw_put_bit(&bw, 0); /* enable_masked_compound */
    bw_put_bit(&bw, 0); /* enable_warped_motion */
    bw_put_bit(&bw, 0); /* enable_dual_filter */
    bw_put_bit(&bw, 1); /* enable_order_hint */
    bw_put_bit(&bw, 0); /* enable_jnt_comp */
    bw_put_bit(&bw, 0); /* enable_ref_frame_mvs */
    bw_put_bit(&bw, 0); /* seq_choose_screen_content_tools */
    bw_put_bit(&bw, 0); /* seq_force_screen_content_tools */
    bw_put_bits(&bw, 7, 3); /* order_hint_bits_minus_1 */
    bw_put_bit(&bw, 0); /* enable_superres */
    bw_put_bit(&bw, 1); /* enable_cdef */
    bw_put_bit(&bw, 0); /* enable_restoration */
    /* color_config(): 8-bit 4:2:0, BT.709 limited range. */
    bw_put_bit(&bw, 0);     /* high_bitdepth */
    bw_put_bit(&bw, 0);     /* mono_chrome */
    bw_put_bit(&bw, 1);     /* color_description_present_flag */
    bw_put_bits(&bw, 1, 8); /* color_primaries: BT.709 */
    bw_put_bits(&bw, 1, 8); /* transfer_characteristics: BT.709 */
    bw_put_bits(&bw, 1, 8); /* matrix_coefficients: BT.709 */
    bw_put_bit(&bw, 0);     /* color_range: limited */
    bw_put_bits(&bw, 0, 2); /* chroma_sample_position: unknown */
    bw_put_bit(&bw, 0);     /* separate_uv_delta_q */
    bw_put_bit(&bw, 0);     /* film_grain_params_present */
    bw_rbsp_trailing(&bw);
    return av1_wrap_obu(AV1_OBU_SEQUENCE_HEADER, bw.data, bw.byte_len, out, cap);
}

/* OBU_FRAME_HEADER with a fixed 4-byte obu_size the driver can patch. */
static size_t build_av1_frame_header(
    const SnailVaEnc *enc,
    int is_key,
    uint8_t order_hint,
    Av1HeaderOffsets *off,
    uint8_t *out,
    size_t cap
) {
    BitWriter bw;
    bw_init(&bw);
    bw_put_bits(&bw, (AV1_OBU_FRAME_HEADER << 3) | 0x02u, 8); /* obu header, has size */
    bw_put_bits(&bw, 0, 32);                                  /* obu_size, patched below */
    uint32_t payload_start = bw_bits(&bw);

    bw_put_bit(&bw, 0);                      /* show_existing_frame */
    bw_put_bits(&bw, is_key ? 0u : 1u, 2);   /* frame_type: KEY / INTER */
    bw_put_bit(&bw, 1);                      /* show_frame */
    if (!is_key) {
        bw_put_bit(&bw, 0); /* error_resilient_mode (implied 1 for shown key frames) */
    }
    bw_put_bit(&bw, 0);              /* disable_cdf_update */
    bw_put_bit(&bw, 0);              /* frame_size_override_flag */
    bw_put_bits(&bw, order_hint, 8); /* order_hint */
    if (!is_key) {
        bw_put_bits(&bw, AV1_PRIMARY_REF_NONE, 3); /* primary_ref_frame */
        bw_put_bits(&bw, 0xFFu, 8);                /* refresh_frame_flags */
        bw_put_bit(&bw, 0);                        /* frame_refs_short_signaling */
        for (int i = 0; i < 7; ++i) {
            bw_put_bits(&bw, 0, 3); /* ref_frame_idx[i]: the previous frame */
        }
        bw_put_bit(&bw, 0); /* render_and_frame_size_different */
        bw_put_bit(&bw, 0); /* allow_high_precision_mv */
        bw_put_bit(&bw, 1); /* is_filter_switchable */
        bw_put_bit(&bw, 0); /* is_motion_mode_switchable */
    } else {
        bw_put_bit(&bw, 0); /* render_and_frame_size_different */
    }
    bw_put_bit(&bw, 0); /* disable_frame_end_update_cdf */

    /* tile_info(): uniform spacing, a single tile. */
    uint32_t sb_cols, sb_rows;
    av1_superblocks(enc, &sb_cols, &sb_rows);
    uint32_t max_tile_width_sb = 4096u >> 6;
    uint32_t max_tile_area_sb = (4096u * 2304u) >> 12;
    uint32_t min_log2_tile_cols = av1_tile_log2(max_tile_width_sb, sb_cols);
    uint32_t max_log2_tile_cols = av1_tile_log2(1, sb_cols < 64u ? sb_cols : 64u);
    uint32_t max_log2_tile_rows = av1_tile_log2(1, sb_rows < 64u ? sb_rows : 64u);
    uint32_t min_log2_tiles = av1_tile_log2(max_tile_area_sb, sb_rows * sb_cols);
    if (min_log2_tiles < min_log2_tile_cols) min_log2_tiles = min_log2_tile_cols;
    bw_put_bit(&bw, 1); /* uniform_tile_spacing_flag */
    uint32_t tile_cols_log2 = min_log2_tile_cols;
    if (tile_cols_log2 < max_log2_tile_cols) {
        bw_put_bit(&bw, 0); /* increment_tile_cols_log2 */
    }
    uint32_t tile_rows_log2 = (min_log2_tiles > tile_cols_log2) ? min_log2_tiles - tile_cols_log2 : 0u;
    if (tile_rows_log2 < max_log2_tile_rows) {
        bw_put_bit(&bw, 0); /* increment_tile_rows_log2 */
    }

    /* quantization_params() */
    off->qindex = bw_bits(&bw);
    bw_put_bits(&bw, AV1_BASE_QINDEX, 8); /* base_q_idx */
    bw_put_bit(&bw, 0);                   /* DeltaQYDc delta_coded */
    bw_put_bit(&bw, 0);                   /* DeltaQUDc delta_coded */
    bw_put_bit(&bw, 0);                   /* DeltaQUAc delta_coded */
    bw_put_bit(&bw, 0);                   /* using_qmatrix */
    bw_put_bit(&bw, 0);                   /* segmentation_enabled */
    bw_put_bit(&bw, 0);                   /* delta_q_present (base_q_idx > 0) */

    /* loop_filter_params() */
    off->loopfilter = bw_bits(&bw);
    bw_put_bits(&bw, AV1_LF_LEVEL_Y, 6);  /* loop_filter_level[0] */
    bw_put_bits(&bw, AV1_LF_LEVEL_Y, 6);  /* loop_filter_level[1] */
    bw_put_bits(&bw, AV1_LF_LEVEL_UV, 6); /* loop_filter_level[2] */
    bw_put_bits(&bw, AV1_LF_LEVEL_UV, 6); /* loop_filter_level[3] */
    bw_put_bits(&bw, 0, 3);               /* loop_filter_sharpness */
    bw_put_bit(&bw, 0);                   /* loop_filter_delta_enabled */

    /* cdef_params(): one strength set, zero strengths (BRC fills them). */
    off->cdef = bw_bits(&bw);
    bw_put_bits(&bw, 0, 2); /* cdef_damping_minus_3 */
    bw_put_bits(&bw, 0, 2); /* cdef_bits */
    bw_put_bits(&bw, 0, 4); /* cdef_y_pri_strength[0] */
    bw_put_bits(&bw, 0, 2); /* cdef_y_sec_strength[0] */
    bw_put_bits(&bw, 0, 4); /* cdef_uv_pri_strength[0] */
    bw_put_bits(&bw, 0, 2); /* cdef_uv_sec_strength[0] */
    off->cdef_bits = bw_bits(&bw) - off->cdef;

    bw_put_bit(&bw, 1); /* tx_mode_select: TX_MODE_SELECT */
    if (!is_key) {
        bw_put_bit(&bw, 0); /* reference_select */
    }
    bw_put_bit(&bw, 0); /* reduced_tx_set */
    if (!is_key) {
        for (int i = 0; i < 7; ++i) {
            bw_put_bit(&bw, 0); /* is_global[ref] */
        }
    }
    bw_rbsp_trailing(&bw);
    off->header_bits = bw_bits(&bw);

    uint32_t payload = (bw_bits(&bw) - payload_start) / 8u;
    /* Non-minimal 4-byte leb128, so the driver can rewrite it in place. */
    bw.data[1] = (uint8_t)(0x80u | (payload & 0x7fu));
    bw.data[2] = (uint8_t)(0x80u | ((payload >> 7) & 0x7fu));
    bw.data[3] = (uint8_t)(0x80u | ((payload >> 14) & 0x7fu));
    bw.data[4] = (uint8_t)((payload >> 21) & 0x7fu);
    if (bw.byte_len > cap) return 0;
    memcpy(out, bw.data, bw.byte_len);
    return bw.byte_len;
}

static int submit_packed_raw(
    VADisplay dpy,
    VAContextID ctx,
    VAEncPackedHeaderType type,
    const uint8_t *bytes,
    uint32_t bit_len
) {
    VAEncPackedHeaderParameterBuffer param;
    memset(&param, 0, sizeof(param));
    param.type = type;
    param.bit_length = bit_len;
    param.has_emulation_bytes = 0;
    VABufferID bufs[2] = {VA_INVALID_ID, VA_INVALID_ID};
    if (vaCreateBuffer(dpy, ctx, VAEncPackedHeaderParameterBufferType,
                       sizeof(param), 1, &param, &bufs[0]) != VA_STATUS_SUCCESS) {
        return -1;
    }
    if (vaCreateBuffer(dpy, ctx, VAEncPackedHeaderDataBufferType,
                       (bit_len + 7u) / 8u, 1, (void *)bytes, &bufs[1]) != VA_STATUS_SUCCESS) {
        vaDestroyBuffer(dpy, bufs[0]);
        return -1;
    }
    VAStatus st = vaRenderPicture(dpy, ctx, bufs, 2);
    vaDestroyBuffer(dpy, bufs[0]);
    vaDestroyBuffer(dpy, bufs[1]);
    return (st == VA_STATUS_SUCCESS) ? 0 : -1;
}

static int encode_av1_picture(
    SnailVaEnc *enc,
    int is_idr,
    int allow_p,
    uint32_t curr_slot,
    char *err_buf,
    size_t err_cap
) {
    int rc = 0;
    VABufferID seq_buf = VA_INVALID_ID;
    VABufferID pic_buf = VA_INVALID_ID;
    VABufferID tile_buf = VA_INVALID_ID;
    VABufferID rc_buf = VA_INVALID_ID;
    VABufferID fps_buf = VA_INVALID_ID;
    VABufferID hrd_buf = VA_INVALID_ID;
    uint8_t order_hint = is_idr ? 0u : (uint8_t)(enc->av1_order_hint + 1u);
    /* Bytes of packed sequence header placed before the frame header (the
     * driver counts byte_offset_frame_hdr_obu_size from the first one). */
    uint32_t packed_before = 0;

    if (is_idr) {
        uint8_t level_idx = 12;
        uint8_t tier = 0;
        av1_level_for_stream(enc, &level_idx, &tier);
        VAEncSequenceParameterBufferAV1 seq;
        memset(&seq, 0, sizeof(seq));
        seq.seq_profile = 0;
        seq.seq_level_idx = level_idx;
        seq.seq_tier = tier;
        uint32_t gop_len = allow_p ? (enc->max_gop_frames ? enc->max_gop_frames : 240u) : 1u;
        seq.intra_period = gop_len;
        seq.ip_period = 1;
        seq.bits_per_second = enc->bitrate_bps;
        seq.order_hint_bits_minus_1 = 7;
        seq.seq_fields.bits.enable_order_hint = 1;
        seq.seq_fields.bits.enable_cdef = 1;
        seq.seq_fields.bits.bit_depth_minus8 = 0;
        if (vaCreateBuffer(enc->dpy, enc->context_id, VAEncSequenceParameterBufferType,
                           sizeof(seq), 1, &seq, &seq_buf) != VA_STATUS_SUCCESS ||
            vaRenderPicture(enc->dpy, enc->context_id, &seq_buf, 1) != VA_STATUS_SUCCESS) {
            set_err(err_buf, err_cap, "VAEncSequenceParameterBuffer(AV1) failed");
            rc = -1;
            goto cleanup;
        }
        submit_rc_hrd_misc(enc, &rc_buf, &hrd_buf);
        submit_fps_misc(enc, &fps_buf);
        enc->bitrate_dirty = 0;

        uint8_t sh[64];
        size_t sh_len = build_av1_sequence_header(enc, sh, sizeof(sh));
        if (sh_len == 0 || submit_packed_raw(enc->dpy, enc->context_id, VAEncPackedHeaderSequence,
                                             sh, (uint32_t)sh_len * 8u) != 0) {
            set_err(err_buf, err_cap, "submit packed AV1 sequence header failed");
            rc = -1;
            goto cleanup;
        }
        packed_before = (uint32_t)sh_len;
    } else if (enc->bitrate_dirty) {
        submit_rc_hrd_misc(enc, &rc_buf, &hrd_buf);
        enc->bitrate_dirty = 0;
    }

    Av1HeaderOffsets off;
    memset(&off, 0, sizeof(off));
    uint8_t fh[128];
    size_t fh_len = build_av1_frame_header(enc, is_idr, order_hint, &off, fh, sizeof(fh));
    if (fh_len == 0) {
        set_err(err_buf, err_cap, "AV1 frame header too long");
        rc = -1;
        goto cleanup;
    }

    uint32_t sb_cols, sb_rows;
    av1_superblocks(enc, &sb_cols, &sb_rows);
    int brc = (enc->rc_mode != VA_RC_CQP);

    VAEncPictureParameterBufferAV1 pic;
    memset(&pic, 0, sizeof(pic));
    pic.frame_width_minus_1 = (uint16_t)(enc->width - 1u);
    pic.frame_height_minus_1 = (uint16_t)(enc->height - 1u);
    pic.reconstructed_frame = enc->recon_surfaces[curr_slot];
    pic.coded_buf = enc->coded_buf;
    for (int i = 0; i < 8; ++i) {
        pic.reference_frames[i] = is_idr ? VA_INVALID_SURFACE : enc->recon_surfaces[enc->ref_slot];
    }
    for (int i = 0; i < 7; ++i) {
        pic.ref_frame_idx[i] = 0;
    }
    pic.primary_ref_frame = AV1_PRIMARY_REF_NONE;
    pic.order_hint = order_hint;
    pic.refresh_frame_flags = 0xFF;
    if (!is_idr) {
        pic.ref_frame_ctrl_l0.fields.search_idx0 = 1; /* LAST_FRAME */
    }
    pic.picture_flags.bits.frame_type = is_idr ? 0u : 1u;
    pic.picture_flags.bits.error_resilient_mode = is_idr ? 1u : 0u;
    pic.picture_flags.bits.enable_frame_obu = 0;
    pic.superres_scale_denominator = 8;
    pic.interpolation_filter = 4; /* SWITCHABLE */
    pic.filter_level[0] = AV1_LF_LEVEL_Y;
    pic.filter_level[1] = AV1_LF_LEVEL_Y;
    pic.filter_level_u = AV1_LF_LEVEL_UV;
    pic.filter_level_v = AV1_LF_LEVEL_UV;
    pic.ref_deltas[0] = 1;
    pic.ref_deltas[4] = -1;
    pic.ref_deltas[6] = -1;
    pic.ref_deltas[7] = -1;
    pic.base_qindex = AV1_BASE_QINDEX;
    pic.min_base_qindex = 1;
    pic.max_base_qindex = 255;
    pic.mode_control_flags.bits.tx_mode = 2; /* TX_MODE_SELECT */
    pic.tile_cols = 1;
    pic.tile_rows = 1;
    pic.width_in_sbs_minus_1[0] = (uint16_t)(sb_cols - 1u);
    pic.height_in_sbs_minus_1[0] = (uint16_t)(sb_rows - 1u);
    pic.bit_offset_qindex = brc ? off.qindex : 0u;
    pic.bit_offset_loopfilter_params = brc ? off.loopfilter : 0u;
    pic.bit_offset_cdef_params = brc ? off.cdef : 0u;
    pic.size_in_bits_cdef_params = brc ? off.cdef_bits : 0u;
    pic.byte_offset_frame_hdr_obu_size = brc ? packed_before + 1u : 0u;
    pic.size_in_bits_frame_hdr_obu = brc ? off.header_bits : 0u;
    pic.tile_group_obu_hdr_info.bits.obu_has_size_field = 1;

    if (vaCreateBuffer(enc->dpy, enc->context_id, VAEncPictureParameterBufferType,
                       sizeof(pic), 1, &pic, &pic_buf) != VA_STATUS_SUCCESS ||
        vaRenderPicture(enc->dpy, enc->context_id, &pic_buf, 1) != VA_STATUS_SUCCESS) {
        set_err(err_buf, err_cap, "VAEncPictureParameterBuffer(AV1) failed");
        rc = -1;
        goto cleanup;
    }
    if (submit_packed_raw(enc->dpy, enc->context_id, VAEncPackedHeaderPicture, fh,
                          (uint32_t)fh_len * 8u) != 0) {
        set_err(err_buf, err_cap, "submit packed AV1 frame header failed");
        rc = -1;
        goto cleanup;
    }

    VAEncTileGroupBufferAV1 tile;
    memset(&tile, 0, sizeof(tile));
    tile.tg_start = 0;
    tile.tg_end = 0;
    if (vaCreateBuffer(enc->dpy, enc->context_id, VAEncSliceParameterBufferType,
                       sizeof(tile), 1, &tile, &tile_buf) != VA_STATUS_SUCCESS ||
        vaRenderPicture(enc->dpy, enc->context_id, &tile_buf, 1) != VA_STATUS_SUCCESS) {
        set_err(err_buf, err_cap, "VAEncTileGroupBuffer(AV1) failed");
        rc = -1;
        goto cleanup;
    }

cleanup:
    if (seq_buf != VA_INVALID_ID) vaDestroyBuffer(enc->dpy, seq_buf);
    if (rc_buf != VA_INVALID_ID) vaDestroyBuffer(enc->dpy, rc_buf);
    if (hrd_buf != VA_INVALID_ID) vaDestroyBuffer(enc->dpy, hrd_buf);
    if (fps_buf != VA_INVALID_ID) vaDestroyBuffer(enc->dpy, fps_buf);
    if (pic_buf != VA_INVALID_ID) vaDestroyBuffer(enc->dpy, pic_buf);
    if (tile_buf != VA_INVALID_ID) vaDestroyBuffer(enc->dpy, tile_buf);
    if (rc == 0) {
        enc->av1_order_hint = order_hint;
    }
    return rc;
}
#else
static int encode_av1_picture(
    SnailVaEnc *enc,
    int is_idr,
    int allow_p,
    uint32_t curr_slot,
    char *err_buf,
    size_t err_cap
) {
    (void)enc;
    (void)is_idr;
    (void)allow_p;
    (void)curr_slot;
    set_err(err_buf, err_cap, "libva headers lack VA-API AV1 encode support");
    return -1;
}
#endif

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
) {
    if (!enc || index >= enc->ring_len || !out_buf || !out_len || out_cap == 0) {
        set_err(err_buf, err_cap, "invalid encode arguments");
        return -1;
    }
    *out_len = 0;

    int is_idr = (!allow_p || force_idr || !enc->has_ref ||
                  (enc->max_gop_frames > 0 && enc->gop_pos >= enc->max_gop_frames))
                     ? 1
                     : 0;
    uint32_t curr_slot = (enc->has_ref && !is_idr) ? (enc->ref_slot ^ 1u) : 0u;
    if (out_is_idr) {
        *out_is_idr = is_idr;
    }

    if (vaBeginPicture(enc->dpy, enc->context_id, enc->input_surfaces[index]) != VA_STATUS_SUCCESS) {
        set_err(err_buf, err_cap, "vaBeginPicture failed");
        return -1;
    }

    int pic_rc;
    if (enc->codec == SNAIL_VA_CODEC_HEVC) {
        pic_rc = encode_hevc_picture(enc, is_idr, allow_p, curr_slot, err_buf, err_cap);
    } else if (enc->codec == SNAIL_VA_CODEC_AV1) {
        pic_rc = encode_av1_picture(enc, is_idr, allow_p, curr_slot, err_buf, err_cap);
    } else {
        pic_rc = encode_h264_picture(enc, index, frame_seq, is_idr, allow_p, curr_slot, err_buf, err_cap);
    }
    if (pic_rc != 0) {
        vaEndPicture(enc->dpy, enc->context_id);
        return -1;
    }

    if (vaEndPicture(enc->dpy, enc->context_id) != VA_STATUS_SUCCESS) {
        set_err(err_buf, err_cap, "vaEndPicture failed");
        return -1;
    }

    if (vaSyncSurface(enc->dpy, enc->input_surfaces[index]) != VA_STATUS_SUCCESS) {
        set_err(err_buf, err_cap, "vaSyncSurface failed");
        return -1;
    }

    VACodedBufferSegment *seg_list = NULL;
    if (vaMapBuffer(enc->dpy, enc->coded_buf, (void **)&seg_list) != VA_STATUS_SUCCESS) {
        set_err(err_buf, err_cap, "vaMapBuffer(coded_buf) failed");
        return -1;
    }

    static const uint8_t h264_aud_nal[6] = {0x00, 0x00, 0x00, 0x01, 0x09, 0xF0};
    static const uint8_t hevc_aud_nal[7] = {0x00, 0x00, 0x00, 0x01, 0x46, 0x01, 0x50};
    const uint8_t *aud_nal = (enc->codec == SNAIL_VA_CODEC_HEVC) ? hevc_aud_nal : h264_aud_nal;
    size_t aud_len = (enc->codec == SNAIL_VA_CODEC_HEVC) ? sizeof(hevc_aud_nal) : sizeof(h264_aud_nal);

    /* AV1 has no access unit delimiter NAL: the OBUs go out as they are. */
    int has_aud = (enc->codec == SNAIL_VA_CODEC_AV1) ? 1 : 0;
    if (!has_aud && seg_list && seg_list->buf && seg_list->size >= 5) {
        const uint8_t *b = (const uint8_t *)seg_list->buf;
        size_t hdr_off = 0;
        if (b[0] == 0 && b[1] == 0 && b[2] == 0 && b[3] == 1) {
            hdr_off = 4;
        } else if (b[0] == 0 && b[1] == 0 && b[2] == 1) {
            hdr_off = 3;
        }
        if (hdr_off > 0 && seg_list->size > hdr_off) {
            if (enc->codec == SNAIL_VA_CODEC_HEVC) {
                has_aud = (((b[hdr_off] >> 1) & 0x3Fu) == 35u);
            } else {
                has_aud = ((b[hdr_off] & 0x1Fu) == 9u);
            }
        }
    }

    size_t total = 0;
    if (!has_aud) {
        if (aud_len > out_cap) {
            vaUnmapBuffer(enc->dpy, enc->coded_buf);
            set_err(err_buf, err_cap, "encoded AU exceeded caller output buffer capacity");
            return -1;
        }
        memcpy(out_buf, aud_nal, aud_len);
        total += aud_len;
    }
    for (VACodedBufferSegment *seg = seg_list; seg != NULL; seg = (VACodedBufferSegment *)seg->next) {
        if (total + seg->size > out_cap) {
            vaUnmapBuffer(enc->dpy, enc->coded_buf);
            set_err(err_buf, err_cap, "encoded AU exceeded caller output buffer capacity");
            return -1;
        }
        memcpy(out_buf + total, seg->buf, seg->size);
        total += seg->size;
    }
    vaUnmapBuffer(enc->dpy, enc->coded_buf);
    *out_len = total;

    /* Advance reference chain only after bitstream extraction succeeded. */
    enc->has_ref = 1;
    enc->ref_slot = curr_slot;
    enc->gop_pos = is_idr ? 1u : (enc->gop_pos + 1u);
    return 0;
}

int snail_va_enc_encode_surface(
    SnailVaEnc *enc,
    uint32_t index,
    uint64_t idr_seq,
    uint8_t *out_buf,
    size_t out_cap,
    size_t *out_len,
    char *err_buf,
    size_t err_cap
) {
    int dummy_is_idr = 1;
    return snail_va_enc_encode_surface_gop(
        enc, index, idr_seq, 0, 1, out_buf, out_cap, out_len, &dummy_is_idr, err_buf, err_cap);
}

void snail_va_enc_close(SnailVaEnc *enc) {
    if (!enc) return;
    destroy_stream_resources(enc);
    if (enc->dpy) {
        vaTerminate(enc->dpy);
        enc->dpy = NULL;
    }
    if (enc->drm_fd >= 0) {
        close(enc->drm_fd);
        enc->drm_fd = -1;
    }
    free(enc);
}
