#define _GNU_SOURCE
#include "nvenc_cuda_enc.h"

#include <dlfcn.h>
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#include <nvEncodeAPI.h>

#define SNAIL_NVENC_AT_LEAST(maj, min) \
    ((NVENCAPI_MAJOR_VERSION > (maj)) \
     || (NVENCAPI_MAJOR_VERSION == (maj) && NVENCAPI_MINOR_VERSION >= (min)))

#define SNAIL_NVENC_MAX_SLOTS 4
#define SNAIL_NVENC_CODEC_H264 0
#define SNAIL_NVENC_CODEC_HEVC 1

/* Minimal CUDA Driver API subset loaded dynamically from libcuda.so.1 so
 * building snail-gpu only needs ffnvcodec-headers (no 3 GB CUDA SDK). */
typedef int CUresult;
typedef int CUdevice;
typedef void *CUcontext;
typedef void *CUexternalMemory;
typedef unsigned long long CUdeviceptr;

typedef struct {
    char bytes[16];
} SnailCuUuid;

#define SNAIL_CUDA_SUCCESS 0
#define SNAIL_CU_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD 1
#define SNAIL_CUDA_EXTERNAL_MEMORY_DEDICATED 0x1

typedef struct {
    unsigned int type;
    union {
        int fd;
        struct {
            void *handle;
            const void *name;
        } win32;
        const void *nvSciBufObject;
    } handle;
    unsigned long long size;
    unsigned int flags;
    unsigned int reserved[16];
} SnailCudaExtMemHandleDesc;

typedef struct {
    unsigned long long offset;
    unsigned long long size;
    unsigned int flags;
    unsigned int reserved[16];
} SnailCudaExtMemBufferDesc;

typedef CUresult (*PfnCuInit)(unsigned int flags);
typedef CUresult (*PfnCuDeviceGetCount)(int *count);
typedef CUresult (*PfnCuDeviceGet)(CUdevice *device, int ordinal);
typedef CUresult (*PfnCuDeviceGetUuid)(SnailCuUuid *uuid, CUdevice dev);
typedef CUresult (*PfnCuCtxCreateV2)(CUcontext *pctx, unsigned int flags, CUdevice dev);
typedef CUresult (*PfnCuCtxDestroyV2)(CUcontext ctx);
typedef CUresult (*PfnCuCtxPushCurrentV2)(CUcontext ctx);
typedef CUresult (*PfnCuCtxPopCurrentV2)(CUcontext *pctx);
typedef CUresult (*PfnCuImportExternalMemory)(
    CUexternalMemory *ext_mem_out,
    const SnailCudaExtMemHandleDesc *mem_handle_desc
);
typedef CUresult (*PfnCuDestroyExternalMemory)(CUexternalMemory ext_mem);
typedef CUresult (*PfnCuExternalMemoryGetMappedBuffer)(
    CUdeviceptr *dev_ptr,
    CUexternalMemory ext_mem,
    const SnailCudaExtMemBufferDesc *buffer_desc
);
typedef CUresult (*PfnCuMemFreeV2)(CUdeviceptr dptr);

typedef NVENCSTATUS (NVENCAPI *PfnNvEncodeAPIGetMaxSupportedVersion)(uint32_t *version);
typedef NVENCSTATUS (NVENCAPI *PfnNvEncodeAPICreateInstance)(
    NV_ENCODE_API_FUNCTION_LIST *function_list
);

typedef struct {
    void *libcuda;
    void *libnvenc;
    PfnCuInit cuInit;
    PfnCuDeviceGetCount cuDeviceGetCount;
    PfnCuDeviceGet cuDeviceGet;
    PfnCuDeviceGetUuid cuDeviceGetUuid;
    PfnCuCtxCreateV2 cuCtxCreate;
    PfnCuCtxDestroyV2 cuCtxDestroy;
    PfnCuCtxPushCurrentV2 cuCtxPushCurrent;
    PfnCuCtxPopCurrentV2 cuCtxPopCurrent;
    PfnCuImportExternalMemory cuImportExternalMemory;
    PfnCuDestroyExternalMemory cuDestroyExternalMemory;
    PfnCuExternalMemoryGetMappedBuffer cuExternalMemoryGetMappedBuffer;
    PfnCuMemFreeV2 cuMemFree;
    PfnNvEncodeAPIGetMaxSupportedVersion nvEncodeAPIGetMaxSupportedVersion;
    PfnNvEncodeAPICreateInstance nvEncodeAPICreateInstance;
} SnailNvApi;

typedef struct {
    int active;
    CUexternalMemory ext_mem;
    CUdeviceptr dev_ptr;
    NV_ENC_REGISTERED_PTR registered;
    uint32_t pitch;
} SnailNvSlot;

struct SnailNvEnc {
    SnailNvApi api;
    CUcontext cu_ctx;
    NV_ENCODE_API_FUNCTION_LIST fn;
    void *encoder;
    NV_ENC_OUTPUT_PTR bitstream_buf;
    NV_ENC_CONFIG enc_cfg;
    NV_ENC_INITIALIZE_PARAMS init_params;
    SnailNvSlot slots[SNAIL_NVENC_MAX_SLOTS];
    uint32_t ring_len;
    int codec;
    uint32_t width;
    uint32_t height;
    uint32_t fps_num;
    uint32_t bitrate_bps;
    uint8_t has_ref;
};

static void set_err(char *err_buf, size_t err_cap, const char *msg) {
    if (err_buf && err_cap > 0) {
        snprintf(err_buf, err_cap, "%s", msg ? msg : "unknown error");
    }
}

/* Process-wide cached CUDA / NVENC handles: NVIDIA's libcuda.so.1 maintains
 * process-global driver state and is not safe to dlclose/re-dlopen repeatedly. */
static pthread_mutex_t g_nv_api_mu = PTHREAD_MUTEX_INITIALIZER;
static int g_nv_api_ready = 0;
static SnailNvApi g_nv_api;

static int g_nv_api_failed = 0;
static char g_nv_api_err[192] = {0};

static const char *nvenc_last_error_str(const SnailNvEnc *enc) {
    if (!enc || !enc->fn.nvEncGetLastErrorString) {
        return "";
    }
    const char *msg = enc->fn.nvEncGetLastErrorString(enc->encoder);
    return msg ? msg : "";
}

static void record_api_failure(
    SnailNvApi *api,
    const char *msg,
    char *err_buf,
    size_t err_cap
) {
    set_err(g_nv_api_err, sizeof(g_nv_api_err), msg);
    set_err(err_buf, err_cap, g_nv_api_err);
    g_nv_api_failed = 1;
    /* Keep libcuda/libnvidia-encode pinned (RTLD_NODELETE) or simply avoid
     * dlclose(libcuda.so.1) on failure to prevent NVIDIA driver teardown crashes. */
    (void)api;
}

static int load_api(SnailNvApi *out_api, char *err_buf, size_t err_cap) {
    pthread_mutex_lock(&g_nv_api_mu);
    if (g_nv_api_ready) {
        *out_api = g_nv_api;
        pthread_mutex_unlock(&g_nv_api_mu);
        return 0;
    }
    if (g_nv_api_failed) {
        set_err(err_buf, err_cap, g_nv_api_err);
        pthread_mutex_unlock(&g_nv_api_mu);
        return -1;
    }

    int dl_flags = RTLD_LAZY | RTLD_LOCAL;
#ifdef RTLD_NODELETE
    dl_flags |= RTLD_NODELETE;
#endif
    SnailNvApi tmp;
    memset(&tmp, 0, sizeof(tmp));
    tmp.libcuda = dlopen("libcuda.so.1", dl_flags);
    if (!tmp.libcuda) {
        record_api_failure(&tmp, "libcuda.so.1 not available", err_buf, err_cap);
        pthread_mutex_unlock(&g_nv_api_mu);
        return -1;
    }
    tmp.libnvenc = dlopen("libnvidia-encode.so.1", dl_flags);
    if (!tmp.libnvenc) {
        record_api_failure(&tmp, "libnvidia-encode.so.1 not available", err_buf, err_cap);
        pthread_mutex_unlock(&g_nv_api_mu);
        return -1;
    }

#define LOAD_SYM(lib, field, name) \
    do { \
        tmp.field = dlsym((lib), (name)); \
        if (!tmp.field) { \
            record_api_failure(&tmp, "missing symbol " name, err_buf, err_cap); \
            pthread_mutex_unlock(&g_nv_api_mu); \
            return -1; \
        } \
    } while (0)

    LOAD_SYM(tmp.libcuda, cuInit, "cuInit");
    LOAD_SYM(tmp.libcuda, cuDeviceGetCount, "cuDeviceGetCount");
    LOAD_SYM(tmp.libcuda, cuDeviceGet, "cuDeviceGet");
    LOAD_SYM(tmp.libcuda, cuDeviceGetUuid, "cuDeviceGetUuid");
    LOAD_SYM(tmp.libcuda, cuCtxCreate, "cuCtxCreate_v2");
    LOAD_SYM(tmp.libcuda, cuCtxDestroy, "cuCtxDestroy_v2");
    LOAD_SYM(tmp.libcuda, cuCtxPushCurrent, "cuCtxPushCurrent_v2");
    LOAD_SYM(tmp.libcuda, cuCtxPopCurrent, "cuCtxPopCurrent_v2");
    LOAD_SYM(tmp.libcuda, cuImportExternalMemory, "cuImportExternalMemory");
    LOAD_SYM(tmp.libcuda, cuDestroyExternalMemory, "cuDestroyExternalMemory");
    LOAD_SYM(tmp.libcuda, cuExternalMemoryGetMappedBuffer, "cuExternalMemoryGetMappedBuffer");
    LOAD_SYM(tmp.libcuda, cuMemFree, "cuMemFree_v2");
    LOAD_SYM(
        tmp.libnvenc,
        nvEncodeAPIGetMaxSupportedVersion,
        "NvEncodeAPIGetMaxSupportedVersion"
    );
    LOAD_SYM(tmp.libnvenc, nvEncodeAPICreateInstance, "NvEncodeAPICreateInstance");
#undef LOAD_SYM

    uint32_t max_ver = 0;
    if (tmp.nvEncodeAPIGetMaxSupportedVersion(&max_ver) != NV_ENC_SUCCESS) {
        record_api_failure(
            &tmp, "NvEncodeAPIGetMaxSupportedVersion failed", err_buf, err_cap);
        pthread_mutex_unlock(&g_nv_api_mu);
        return -1;
    }
    uint32_t compiled_ver =
        ((uint32_t)NVENCAPI_MAJOR_VERSION << 4) | (uint32_t)NVENCAPI_MINOR_VERSION;
    if (max_ver < compiled_ver) {
        char ver_msg[192];
        snprintf(
            ver_msg,
            sizeof(ver_msg),
            "NVIDIA driver NVENC version %u.%u (0x%x) is older than compiled headers %u.%u",
            max_ver >> 4,
            max_ver & 0xfu,
            max_ver,
            (unsigned)NVENCAPI_MAJOR_VERSION,
            (unsigned)NVENCAPI_MINOR_VERSION
        );
        record_api_failure(&tmp, ver_msg, err_buf, err_cap);
        pthread_mutex_unlock(&g_nv_api_mu);
        return -1;
    }
    if (tmp.cuInit(0) != SNAIL_CUDA_SUCCESS) {
        record_api_failure(&tmp, "cuInit failed", err_buf, err_cap);
        pthread_mutex_unlock(&g_nv_api_mu);
        return -1;
    }

    g_nv_api = tmp;
    g_nv_api_ready = 1;
    *out_api = g_nv_api;
    pthread_mutex_unlock(&g_nv_api_mu);
    return 0;
}

static int find_cuda_device(
    const SnailNvApi *api,
    const uint8_t *vk_uuid,
    CUdevice *out_dev,
    char *err_buf,
    size_t err_cap
) {
    int count = 0;
    if (api->cuDeviceGetCount(&count) != SNAIL_CUDA_SUCCESS || count <= 0) {
        set_err(err_buf, err_cap, "no CUDA devices available");
        return -1;
    }
    if (!vk_uuid) {
        if (api->cuDeviceGet(out_dev, 0) != SNAIL_CUDA_SUCCESS) {
            set_err(err_buf, err_cap, "cuDeviceGet(0) failed");
            return -1;
        }
        return 0;
    }
    for (int i = 0; i < count; ++i) {
        CUdevice dev = 0;
        if (api->cuDeviceGet(&dev, i) != SNAIL_CUDA_SUCCESS) {
            continue;
        }
        SnailCuUuid uuid;
        memset(&uuid, 0, sizeof(uuid));
        if (api->cuDeviceGetUuid(&uuid, dev) == SNAIL_CUDA_SUCCESS
            && memcmp(uuid.bytes, vk_uuid, 16) == 0)
        {
            *out_dev = dev;
            return 0;
        }
    }
    set_err(err_buf, err_cap, "no CUDA device matching Vulkan physical device UUID");
    return -1;
}

static GUID codec_guid(int codec) {
    return (codec == SNAIL_NVENC_CODEC_HEVC) ? NV_ENC_CODEC_HEVC_GUID : NV_ENC_CODEC_H264_GUID;
}

static int guid_eq(GUID a, GUID b) {
    return memcmp(&a, &b, sizeof(GUID)) == 0;
}

static int encoder_supports_guid(
    const NV_ENCODE_API_FUNCTION_LIST *fn,
    void *encoder,
    GUID want
) {
    uint32_t count = 0;
    if (fn->nvEncGetEncodeGUIDCount(encoder, &count) != NV_ENC_SUCCESS || count == 0) {
        return 0;
    }
    if (count > 32) {
        count = 32;
    }
    GUID guids[32];
    uint32_t actual = 0;
    if (fn->nvEncGetEncodeGUIDs(encoder, guids, count, &actual) != NV_ENC_SUCCESS) {
        return 0;
    }
    for (uint32_t i = 0; i < actual && i < count; ++i) {
        if (guid_eq(guids[i], want)) {
            return 1;
        }
    }
    return 0;
}

static void fill_vui(NV_ENC_CONFIG_H264_VUI_PARAMETERS *vui) {
    vui->videoSignalTypePresentFlag = 1;
    vui->videoFullRangeFlag = 0; /* limited / tv range */
    vui->colourDescriptionPresentFlag = 1;
#if SNAIL_NVENC_AT_LEAST(12, 1)
    vui->videoFormat = NV_ENC_VUI_VIDEO_FORMAT_UNSPECIFIED;
    vui->colourPrimaries = NV_ENC_VUI_COLOR_PRIMARIES_BT709;
    vui->transferCharacteristics = NV_ENC_VUI_TRANSFER_CHARACTERISTIC_BT709;
    vui->colourMatrix = NV_ENC_VUI_MATRIX_COEFFS_BT709;
#else
    /* ISO/IEC 23001-8 codes: 5 = unspecified, 1 = BT.709. */
    vui->videoFormat = 5u;
    vui->colourPrimaries = 1u;
    vui->transferCharacteristics = 1u;
    vui->colourMatrix = 1u;
#endif
}

static void apply_rate_control(
    NV_ENC_RC_PARAMS *rc,
    uint32_t fps_num,
    uint32_t bitrate_bps
) {
    uint32_t div_fps = (fps_num >= 30u) ? fps_num : 30u;
    uint32_t vbv = bitrate_bps / div_fps;
    if (vbv < 65536u) {
        vbv = 65536u;
    }
    rc->version = NV_ENC_RC_PARAMS_VER;
    rc->rateControlMode = NV_ENC_PARAMS_RC_CBR;
    rc->averageBitRate = bitrate_bps;
    rc->maxBitRate = bitrate_bps;
    rc->vbvBufferSize = vbv;
    rc->vbvInitialDelay = vbv;
    rc->zeroReorderDelay = 1;
    rc->lowDelayKeyFrameScale = 1;
    rc->enableLookahead = 0;
    rc->multiPass = NV_ENC_MULTI_PASS_DISABLED;
}

int snail_nvenc_supports_codec(const uint8_t *vk_uuid, int codec) {
    if (codec != SNAIL_NVENC_CODEC_H264 && codec != SNAIL_NVENC_CODEC_HEVC) {
        return 0;
    }
    SnailNvApi api;
    char err[128];
    if (load_api(&api, err, sizeof(err)) != 0) {
        return 0;
    }
    CUdevice dev = 0;
    if (find_cuda_device(&api, vk_uuid, &dev, err, sizeof(err)) != 0) {
        return 0;
    }
    CUcontext ctx = NULL;
    if (api.cuCtxCreate(&ctx, 0, dev) != SNAIL_CUDA_SUCCESS) {
        return 0;
    }

    NV_ENCODE_API_FUNCTION_LIST fn;
    memset(&fn, 0, sizeof(fn));
    fn.version = NV_ENCODE_API_FUNCTION_LIST_VER;
    int supported = 0;
    if (api.nvEncodeAPICreateInstance(&fn) == NV_ENC_SUCCESS && fn.nvEncOpenEncodeSessionEx) {
        NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS open_params;
        memset(&open_params, 0, sizeof(open_params));
        open_params.version = NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_VER;
        open_params.deviceType = NV_ENC_DEVICE_TYPE_CUDA;
        open_params.device = ctx;
        open_params.apiVersion = NVENCAPI_VERSION;
        void *encoder = NULL;
        if (fn.nvEncOpenEncodeSessionEx(&open_params, &encoder) == NV_ENC_SUCCESS && encoder) {
            supported = encoder_supports_guid(&fn, encoder, codec_guid(codec));
            fn.nvEncDestroyEncoder(encoder);
        }
    }

    CUcontext popped = NULL;
    api.cuCtxPopCurrent(&popped);
    api.cuCtxDestroy(ctx);
    return supported;
}

int snail_nvenc_open(
    const uint8_t *vk_uuid,
    int codec,
    uint32_t width,
    uint32_t height,
    uint32_t fps_num,
    uint32_t bitrate_bps,
    uint32_t ring_len,
    SnailNvEnc **out_enc,
    char *err_buf,
    size_t err_cap
) {
    if (!out_enc || (codec != SNAIL_NVENC_CODEC_H264 && codec != SNAIL_NVENC_CODEC_HEVC)
        || width == 0 || height == 0 || (width & 1u) || (height & 1u)
        || fps_num == 0 || bitrate_bps == 0 || ring_len == 0 || ring_len > SNAIL_NVENC_MAX_SLOTS)
    {
        set_err(err_buf, err_cap, "invalid NVENC open parameters");
        return -1;
    }
    *out_enc = NULL;

    SnailNvEnc *enc = (SnailNvEnc *)calloc(1, sizeof(SnailNvEnc));
    if (!enc) {
        set_err(err_buf, err_cap, "out of memory");
        return -1;
    }
    enc->codec = codec;
    enc->width = width;
    enc->height = height;
    enc->fps_num = fps_num;
    enc->bitrate_bps = bitrate_bps;
    enc->ring_len = ring_len;

    if (load_api(&enc->api, err_buf, err_cap) != 0) {
        free(enc);
        return -1;
    }

    CUdevice dev = 0;
    if (find_cuda_device(&enc->api, vk_uuid, &dev, err_buf, err_cap) != 0) {
        free(enc);
        return -1;
    }
    if (enc->api.cuCtxCreate(&enc->cu_ctx, 0, dev) != SNAIL_CUDA_SUCCESS) {
        set_err(err_buf, err_cap, "cuCtxCreate_v2 failed");
        free(enc);
        return -1;
    }

    int ctx_pushed = 1;
    enc->fn.version = NV_ENCODE_API_FUNCTION_LIST_VER;
    if (enc->api.nvEncodeAPICreateInstance(&enc->fn) != NV_ENC_SUCCESS) {
        set_err(err_buf, err_cap, "NvEncodeAPICreateInstance failed");
        goto fail;
    }

    NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS open_params;
    memset(&open_params, 0, sizeof(open_params));
    open_params.version = NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_VER;
    open_params.deviceType = NV_ENC_DEVICE_TYPE_CUDA;
    open_params.device = enc->cu_ctx;
    open_params.apiVersion = NVENCAPI_VERSION;
    if (enc->fn.nvEncOpenEncodeSessionEx(&open_params, &enc->encoder) != NV_ENC_SUCCESS) {
        set_err(err_buf, err_cap, "nvEncOpenEncodeSessionEx(CUDA) failed");
        goto fail;
    }

    GUID encode_guid = codec_guid(codec);
    if (!encoder_supports_guid(&enc->fn, enc->encoder, encode_guid)) {
        set_err(err_buf, err_cap, "requested codec not supported by NVENC device");
        goto fail;
    }

    GUID preset_guid = NV_ENC_PRESET_P2_GUID;
    NV_ENC_PRESET_CONFIG preset_cfg;
    memset(&preset_cfg, 0, sizeof(preset_cfg));
    preset_cfg.version = NV_ENC_PRESET_CONFIG_VER;
    preset_cfg.presetCfg.version = NV_ENC_CONFIG_VER;
    if (enc->fn.nvEncGetEncodePresetConfigEx(
            enc->encoder,
            encode_guid,
            preset_guid,
            NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY,
            &preset_cfg
        ) != NV_ENC_SUCCESS)
    {
        set_err(err_buf, err_cap, "nvEncGetEncodePresetConfigEx failed");
        goto fail;
    }

    enc->enc_cfg = preset_cfg.presetCfg;
    enc->enc_cfg.version = NV_ENC_CONFIG_VER;
    enc->enc_cfg.gopLength = NVENC_INFINITE_GOPLENGTH;
    enc->enc_cfg.frameIntervalP = 1; /* IPP only, zero B-frames */
    apply_rate_control(&enc->enc_cfg.rcParams, fps_num, bitrate_bps);

    if (codec == SNAIL_NVENC_CODEC_HEVC) {
        enc->enc_cfg.profileGUID = NV_ENC_HEVC_PROFILE_MAIN_GUID;
        NV_ENC_CONFIG_HEVC *hevc = &enc->enc_cfg.encodeCodecConfig.hevcConfig;
        hevc->idrPeriod = NVENC_INFINITE_GOPLENGTH;
        hevc->outputAUD = 1;
        hevc->repeatSPSPPS = 1;
        hevc->disableSPSPPS = 0;
        hevc->chromaFormatIDC = 1;
        hevc->maxNumRefFramesInDPB = 1;
#if SNAIL_NVENC_AT_LEAST(12, 2)
        hevc->inputBitDepth = NV_ENC_BIT_DEPTH_8;
        hevc->outputBitDepth = NV_ENC_BIT_DEPTH_8;
#else
        hevc->pixelBitDepthMinus8 = 0;
#endif
        fill_vui(&hevc->hevcVUIParameters);
    } else {
        enc->enc_cfg.profileGUID = NV_ENC_H264_PROFILE_HIGH_GUID;
        NV_ENC_CONFIG_H264 *h264 = &enc->enc_cfg.encodeCodecConfig.h264Config;
        h264->idrPeriod = NVENC_INFINITE_GOPLENGTH;
        h264->outputAUD = 1;
        h264->repeatSPSPPS = 1;
        h264->disableSPSPPS = 0;
        h264->chromaFormatIDC = 1;
        h264->maxNumRefFrames = 1;
        h264->entropyCodingMode = NV_ENC_H264_ENTROPY_CODING_MODE_CABAC;
#if SNAIL_NVENC_AT_LEAST(12, 2)
        h264->inputBitDepth = NV_ENC_BIT_DEPTH_8;
        h264->outputBitDepth = NV_ENC_BIT_DEPTH_8;
#endif
        fill_vui(&h264->h264VUIParameters);
    }

    memset(&enc->init_params, 0, sizeof(enc->init_params));
    enc->init_params.version = NV_ENC_INITIALIZE_PARAMS_VER;
    enc->init_params.encodeGUID = encode_guid;
    enc->init_params.presetGUID = preset_guid;
    enc->init_params.tuningInfo = NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY;
    enc->init_params.encodeWidth = width;
    enc->init_params.encodeHeight = height;
    enc->init_params.darWidth = width;
    enc->init_params.darHeight = height;
    enc->init_params.frameRateNum = fps_num;
    enc->init_params.frameRateDen = 1;
    enc->init_params.enableEncodeAsync = 0;
    enc->init_params.enablePTD = 1;
#if SNAIL_NVENC_AT_LEAST(12, 2)
    enc->init_params.splitEncodeMode = NV_ENC_SPLIT_DISABLE_MODE;
#endif
    enc->init_params.encodeConfig = &enc->enc_cfg;

    NVENCSTATUS st = enc->fn.nvEncInitializeEncoder(enc->encoder, &enc->init_params);
    if (st != NV_ENC_SUCCESS) {
        if (err_buf && err_cap > 0) {
            snprintf(
                err_buf,
                err_cap,
                "nvEncInitializeEncoder failed (%d): %s",
                (int)st,
                nvenc_last_error_str(enc)
            );
        }
        goto fail;
    }

    NV_ENC_CREATE_BITSTREAM_BUFFER bs;
    memset(&bs, 0, sizeof(bs));
    bs.version = NV_ENC_CREATE_BITSTREAM_BUFFER_VER;
    if (enc->fn.nvEncCreateBitstreamBuffer(enc->encoder, &bs) != NV_ENC_SUCCESS) {
        set_err(err_buf, err_cap, "nvEncCreateBitstreamBuffer failed");
        goto fail;
    }
    enc->bitstream_buf = bs.bitstreamBuffer;

    CUcontext popped = NULL;
    enc->api.cuCtxPopCurrent(&popped);
    *out_enc = enc;
    return 0;

fail:
    if (ctx_pushed) {
        CUcontext popped = NULL;
        enc->api.cuCtxPopCurrent(&popped);
    }
    snail_nvenc_close(enc);
    return -1;
}

int snail_nvenc_register_slot(
    SnailNvEnc *enc,
    uint32_t index,
    int opaque_fd,
    uint64_t mem_size,
    uint64_t buffer_bytes,
    uint32_t pitch,
    int dedicated,
    char *err_buf,
    size_t err_cap
) {
    if (!enc || index >= enc->ring_len || opaque_fd < 0 || pitch < enc->width || (pitch & 3u)
        || buffer_bytes < (uint64_t)pitch * (uint64_t)(enc->height + enc->height / 2u))
    {
        if (opaque_fd >= 0) {
            close(opaque_fd);
        }
        set_err(err_buf, err_cap, "invalid NVENC slot registration arguments");
        return -1;
    }
    SnailNvSlot *slot = &enc->slots[index];
    if (slot->active) {
        close(opaque_fd);
        set_err(err_buf, err_cap, "NVENC slot already registered");
        return -1;
    }

    if (enc->api.cuCtxPushCurrent(enc->cu_ctx) != SNAIL_CUDA_SUCCESS) {
        close(opaque_fd);
        set_err(err_buf, err_cap, "cuCtxPushCurrent_v2 failed");
        return -1;
    }

    SnailCudaExtMemHandleDesc hdesc;
    memset(&hdesc, 0, sizeof(hdesc));
    hdesc.type = SNAIL_CU_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD;
    hdesc.handle.fd = opaque_fd;
    hdesc.size = (unsigned long long)mem_size;
    hdesc.flags = dedicated ? SNAIL_CUDA_EXTERNAL_MEMORY_DEDICATED : 0u;

    CUexternalMemory ext_mem = NULL;
    CUresult cu_rc = enc->api.cuImportExternalMemory(&ext_mem, &hdesc);
    if (cu_rc != SNAIL_CUDA_SUCCESS) {
        close(opaque_fd);
        CUcontext popped = NULL;
        enc->api.cuCtxPopCurrent(&popped);
        if (err_buf && err_cap > 0) {
            snprintf(err_buf, err_cap, "cuImportExternalMemory(OPAQUE_FD) failed (%d)", cu_rc);
        }
        return -1;
    }
    /* CUDA took ownership of opaque_fd on success. */

    SnailCudaExtMemBufferDesc bdesc;
    memset(&bdesc, 0, sizeof(bdesc));
    bdesc.offset = 0;
    bdesc.size = (unsigned long long)buffer_bytes;
    bdesc.flags = 0;

    CUdeviceptr dev_ptr = 0;
    cu_rc = enc->api.cuExternalMemoryGetMappedBuffer(&dev_ptr, ext_mem, &bdesc);
    if (cu_rc != SNAIL_CUDA_SUCCESS || dev_ptr == 0) {
        enc->api.cuDestroyExternalMemory(ext_mem);
        CUcontext popped = NULL;
        enc->api.cuCtxPopCurrent(&popped);
        if (err_buf && err_cap > 0) {
            snprintf(err_buf, err_cap, "cuExternalMemoryGetMappedBuffer failed (%d)", cu_rc);
        }
        return -1;
    }

    NV_ENC_REGISTER_RESOURCE reg;
    memset(&reg, 0, sizeof(reg));
    reg.version = NV_ENC_REGISTER_RESOURCE_VER;
    reg.resourceType = NV_ENC_INPUT_RESOURCE_TYPE_CUDADEVICEPTR;
    reg.width = enc->width;
    reg.height = enc->height;
    reg.pitch = pitch;
    reg.resourceToRegister = (void *)(uintptr_t)dev_ptr;
    reg.bufferFormat = NV_ENC_BUFFER_FORMAT_NV12;
    reg.bufferUsage = NV_ENC_INPUT_IMAGE;

    NVENCSTATUS st = enc->fn.nvEncRegisterResource(enc->encoder, &reg);
    if (st != NV_ENC_SUCCESS || !reg.registeredResource) {
        /* CUDA spec requires freeing the mapped device pointer before destroying ext_mem. */
        enc->api.cuMemFree(dev_ptr);
        enc->api.cuDestroyExternalMemory(ext_mem);
        CUcontext popped = NULL;
        enc->api.cuCtxPopCurrent(&popped);
        if (err_buf && err_cap > 0) {
            snprintf(err_buf, err_cap, "nvEncRegisterResource(CUDADEVICEPTR) failed (%d)", (int)st);
        }
        return -1;
    }
    CUcontext popped = NULL;
    enc->api.cuCtxPopCurrent(&popped);

    slot->active = 1;
    slot->ext_mem = ext_mem;
    slot->dev_ptr = dev_ptr;
    slot->registered = reg.registeredResource;
    slot->pitch = pitch;
    return 0;
}

void snail_nvenc_clear_slots(SnailNvEnc *enc) {
    if (!enc) {
        return;
    }
    int pushed = (enc->cu_ctx && enc->api.cuCtxPushCurrent(enc->cu_ctx) == SNAIL_CUDA_SUCCESS);
    for (uint32_t i = 0; i < SNAIL_NVENC_MAX_SLOTS; ++i) {
        SnailNvSlot *slot = &enc->slots[i];
        if (!slot->active) {
            continue;
        }
        if (enc->encoder && slot->registered && enc->fn.nvEncUnregisterResource) {
            enc->fn.nvEncUnregisterResource(enc->encoder, slot->registered);
        }
        if (slot->dev_ptr && enc->api.cuMemFree) {
            enc->api.cuMemFree(slot->dev_ptr);
        }
        if (slot->ext_mem && enc->api.cuDestroyExternalMemory) {
            enc->api.cuDestroyExternalMemory(slot->ext_mem);
        }
        memset(slot, 0, sizeof(*slot));
    }
    if (pushed) {
        CUcontext popped = NULL;
        enc->api.cuCtxPopCurrent(&popped);
    }
}

int snail_nvenc_set_bitrate(
    SnailNvEnc *enc,
    uint32_t bitrate_bps,
    char *err_buf,
    size_t err_cap
) {
    if (!enc || bitrate_bps == 0) {
        set_err(err_buf, err_cap, "invalid NVENC bitrate");
        return -1;
    }
    if (enc->bitrate_bps == bitrate_bps) {
        return 0;
    }
    if (enc->api.cuCtxPushCurrent(enc->cu_ctx) != SNAIL_CUDA_SUCCESS) {
        set_err(err_buf, err_cap, "cuCtxPushCurrent_v2 failed");
        return -1;
    }
    NV_ENC_CONFIG next_cfg = enc->enc_cfg;
    apply_rate_control(&next_cfg.rcParams, enc->fps_num, bitrate_bps);
    NV_ENC_RECONFIGURE_PARAMS reconf;
    memset(&reconf, 0, sizeof(reconf));
    reconf.version = NV_ENC_RECONFIGURE_PARAMS_VER;
    reconf.reInitEncodeParams = enc->init_params;
    reconf.reInitEncodeParams.encodeConfig = &next_cfg;

    NVENCSTATUS st = enc->fn.nvEncReconfigureEncoder(enc->encoder, &reconf);
    CUcontext popped = NULL;
    enc->api.cuCtxPopCurrent(&popped);
    if (st != NV_ENC_SUCCESS) {
        if (err_buf && err_cap > 0) {
            snprintf(err_buf, err_cap, "nvEncReconfigureEncoder(bitrate) failed (%d)", (int)st);
        }
        return -1;
    }
    enc->enc_cfg = next_cfg;
    enc->init_params.encodeConfig = &enc->enc_cfg;
    enc->bitrate_bps = bitrate_bps;
    return 0;
}

int snail_nvenc_encode_slot_gop(
    SnailNvEnc *enc,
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
    if (!enc || index >= enc->ring_len || !enc->slots[index].active || !out_buf || !out_len
        || !out_is_idr)
    {
        set_err(err_buf, err_cap, "invalid NVENC encode arguments");
        return -1;
    }
    *out_len = 0;
    *out_is_idr = 0;

    if (enc->api.cuCtxPushCurrent(enc->cu_ctx) != SNAIL_CUDA_SUCCESS) {
        set_err(err_buf, err_cap, "cuCtxPushCurrent_v2 failed");
        return -1;
    }

    SnailNvSlot *slot = &enc->slots[index];
    NV_ENC_MAP_INPUT_RESOURCE map_in;
    memset(&map_in, 0, sizeof(map_in));
    map_in.version = NV_ENC_MAP_INPUT_RESOURCE_VER;
    map_in.registeredResource = slot->registered;
    NVENCSTATUS st = enc->fn.nvEncMapInputResource(enc->encoder, &map_in);
    if (st != NV_ENC_SUCCESS) {
        CUcontext popped = NULL;
        enc->api.cuCtxPopCurrent(&popped);
        if (err_buf && err_cap > 0) {
            snprintf(err_buf, err_cap, "nvEncMapInputResource failed (%d)", (int)st);
        }
        return -1;
    }

    int emit_idr = (!allow_p) || force_idr || !enc->has_ref;
    NV_ENC_PIC_PARAMS pic;
    memset(&pic, 0, sizeof(pic));
    pic.version = NV_ENC_PIC_PARAMS_VER;
    pic.inputWidth = enc->width;
    pic.inputHeight = enc->height;
    pic.inputPitch = slot->pitch;
    pic.encodePicFlags = emit_idr ? (NV_ENC_PIC_FLAG_FORCEIDR | NV_ENC_PIC_FLAG_OUTPUT_SPSPPS) : 0u;
    pic.frameIdx = (uint32_t)(frame_seq & 0xffffffffu);
    pic.inputTimeStamp = frame_seq;
    pic.inputBuffer = map_in.mappedResource;
    pic.outputBitstream = enc->bitstream_buf;
    pic.bufferFmt = map_in.mappedBufferFmt;
    pic.pictureStruct = NV_ENC_PIC_STRUCT_FRAME;

    st = enc->fn.nvEncEncodePicture(enc->encoder, &pic);
    if (st != NV_ENC_SUCCESS) {
        enc->fn.nvEncUnmapInputResource(enc->encoder, map_in.mappedResource);
        CUcontext popped = NULL;
        enc->api.cuCtxPopCurrent(&popped);
        if (err_buf && err_cap > 0) {
            snprintf(
                err_buf,
                err_cap,
                "nvEncEncodePicture failed (%d): %s",
                (int)st,
                nvenc_last_error_str(enc)
            );
        }
        return -1;
    }

    NV_ENC_LOCK_BITSTREAM lock;
    memset(&lock, 0, sizeof(lock));
    lock.version = NV_ENC_LOCK_BITSTREAM_VER;
    lock.outputBitstream = enc->bitstream_buf;
    st = enc->fn.nvEncLockBitstream(enc->encoder, &lock);
    if (st != NV_ENC_SUCCESS) {
        enc->fn.nvEncUnmapInputResource(enc->encoder, map_in.mappedResource);
        CUcontext popped = NULL;
        enc->api.cuCtxPopCurrent(&popped);
        if (err_buf && err_cap > 0) {
            snprintf(err_buf, err_cap, "nvEncLockBitstream failed (%d)", (int)st);
        }
        return -1;
    }

    int rc = 0;
    if ((size_t)lock.bitstreamSizeInBytes > out_cap) {
        set_err(err_buf, err_cap, "NVENC encoded AU exceeds scratch capacity");
        rc = -1;
    } else {
        memcpy(out_buf, lock.bitstreamBufferPtr, lock.bitstreamSizeInBytes);
        *out_len = lock.bitstreamSizeInBytes;
        *out_is_idr =
            (lock.pictureType == NV_ENC_PIC_TYPE_IDR
             || (emit_idr && lock.pictureType == NV_ENC_PIC_TYPE_I))
                ? 1
                : 0;
        enc->has_ref = 1;
    }

    enc->fn.nvEncUnlockBitstream(enc->encoder, enc->bitstream_buf);
    enc->fn.nvEncUnmapInputResource(enc->encoder, map_in.mappedResource);
    CUcontext popped = NULL;
    enc->api.cuCtxPopCurrent(&popped);
    return rc;
}

int snail_nvenc_session_supports_codec(const SnailNvEnc *enc, int codec) {
    if (!enc || !enc->encoder || !enc->cu_ctx
        || (codec != SNAIL_NVENC_CODEC_H264 && codec != SNAIL_NVENC_CODEC_HEVC))
    {
        return 0;
    }
    if (enc->api.cuCtxPushCurrent(enc->cu_ctx) != SNAIL_CUDA_SUCCESS) {
        return 0;
    }
    int supported = encoder_supports_guid(&enc->fn, enc->encoder, codec_guid(codec));
    CUcontext popped = NULL;
    enc->api.cuCtxPopCurrent(&popped);
    return supported;
}

const char *snail_nvenc_profile_name(const SnailNvEnc *enc) {
    if (!enc) {
        return "nvenc-unknown";
    }
    return (enc->codec == SNAIL_NVENC_CODEC_HEVC) ? "nvenc-hevc-main" : "nvenc-h264-high";
}

void snail_nvenc_close(SnailNvEnc *enc) {
    if (!enc) {
        return;
    }
    snail_nvenc_clear_slots(enc);
    int pushed = (enc->cu_ctx && enc->api.cuCtxPushCurrent(enc->cu_ctx) == SNAIL_CUDA_SUCCESS);
    if (enc->encoder && enc->bitstream_buf && enc->fn.nvEncDestroyBitstreamBuffer) {
        enc->fn.nvEncDestroyBitstreamBuffer(enc->encoder, enc->bitstream_buf);
        enc->bitstream_buf = NULL;
    }
    if (enc->encoder && enc->fn.nvEncDestroyEncoder) {
        enc->fn.nvEncDestroyEncoder(enc->encoder);
        enc->encoder = NULL;
    }
    if (pushed) {
        CUcontext popped = NULL;
        enc->api.cuCtxPopCurrent(&popped);
    }
    if (enc->cu_ctx && enc->api.cuCtxDestroy) {
        enc->api.cuCtxDestroy(enc->cu_ctx);
        enc->cu_ctx = NULL;
    }
    free(enc);
}
