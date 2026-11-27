#include <assert.h>
#include <openvr/openvr_capi.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>

// Symbols exported by libopenvr_api.so for flat C table dispatch.
S_API intptr_t VR_GetGenericInterface(const char *pchInterfaceVersion, EVRInitError *peError);
S_API bool VR_IsInterfaceVersionValid(const char *pchInterfaceVersion);

void verify_capi_fntables(void) {
    EVRInitError err = EVRInitError_VRInitError_Unknown;
    assert(VR_IsInterfaceVersionValid("FnTable:IVRSystem_022"));
    assert(VR_IsInterfaceVersionValid("FnTable:IVRCompositor_028"));
    assert(VR_IsInterfaceVersionValid("FnTable:IVRInput_010"));

    struct VR_IVRSystem_FnTable *sys_tbl =
        (struct VR_IVRSystem_FnTable *)VR_GetGenericInterface("FnTable:IVRSystem_026", &err);
    assert(err == EVRInitError_VRInitError_None && sys_tbl != NULL);

    uint32_t w = 0, h = 0;
    sys_tbl->GetRecommendedRenderTargetSize(&w, &h);
    assert(w == 640 && h == 360);

    float display_freq = sys_tbl->GetFloatTrackedDeviceProperty(
        0, ETrackedDeviceProperty_Prop_DisplayFrequency_Float, NULL);
    assert(display_freq >= 60.0f && display_freq <= 120.0f);

    struct HmdMatrix34_t eye_l = sys_tbl->GetEyeToHeadTransform(EVREye_Eye_Left);
    assert(eye_l.m[0][3] < -0.02f && eye_l.m[0][3] > -0.05f);

    struct VR_IVRCompositor_FnTable *comp_tbl =
        (struct VR_IVRCompositor_FnTable *)VR_GetGenericInterface("FnTable:IVRCompositor_029", &err);
    assert(err == EVRInitError_VRInitError_None && comp_tbl != NULL);

    char exts[512] = {0};
    uint32_t req = comp_tbl->GetVulkanDeviceExtensionsRequired(NULL, exts, sizeof(exts));
    assert(req > 10 && strstr(exts, "VK_EXT_external_memory_dma_buf") != NULL);

    struct VR_IVRSettings_FnTable *set_tbl =
        (struct VR_IVRSettings_FnTable *)VR_GetGenericInterface("FnTable:IVRSettings_003", &err);
    assert(err == EVRInitError_VRInitError_None && set_tbl != NULL);
    EVRSettingsError serr = EVRSettingsError_VRSettingsError_None;
    set_tbl->SetFloat("snailxr", "probe_gain", 1.75f, &serr);
    assert(serr == EVRSettingsError_VRSettingsError_None);
    float gain = set_tbl->GetFloat("snailxr", "probe_gain", &serr);
    assert(serr == EVRSettingsError_VRSettingsError_None && gain > 1.74f && gain < 1.76f);
}
