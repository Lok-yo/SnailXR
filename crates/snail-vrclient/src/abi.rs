//! Exact Linux x86_64 C ABI structs, packing rules, and constants verified against SteamVR `openvr.h` 2.15.6.

#![allow(
    non_camel_case_types,
    non_upper_case_globals,
    non_snake_case,
    dead_code
)]

use std::ffi::c_void;

pub const K_MAX_TRACKED_DEVICE_COUNT: usize = 64;
pub const K_TRACKED_DEVICE_INDEX_HMD: u32 = 0;
pub const K_TRACKED_DEVICE_INDEX_INVALID: u32 = u32::MAX;
pub const K_CONTROLLER_STATE_AXIS_COUNT: usize = 5;
pub const K_MAX_PROPERTY_STRING_SIZE: usize = 32 * 1024;
pub const K_INVALID_ACTION_HANDLE: u64 = 0;
pub const K_INVALID_ACTION_SET_HANDLE: u64 = 0;
pub const K_INVALID_INPUT_VALUE_HANDLE: u64 = 0;
pub const K_INVALID_OVERLAY_HANDLE: u64 = 0;
pub const K_INVALID_DRIVER_HANDLE: u64 = 0;

pub type TrackedDeviceIndex_t = u32;
pub type PropertyContainerHandle_t = u64;
pub type PropertyTypeTag_t = u32;
pub type DriverId_t = u32;
pub type VRActionHandle_t = u64;
pub type VRActionSetHandle_t = u64;
pub type VRInputValueHandle_t = u64;
pub type VRInputComponentHandle_t = u64;
pub type VROverlayHandle_t = u64;
pub type TrackedCameraHandle_t = u64;
pub type SpatialAnchorHandle_t = u32;
pub type TextureID_t = i32;
pub type BoneIndex_t = i32;

pub type EVREye = i32;
pub const Eye_Left: EVREye = 0;
pub const Eye_Right: EVREye = 1;

pub type ETextureType = i32;
pub const TextureType_Invalid: ETextureType = -1;
pub const TextureType_DirectX: ETextureType = 0;
pub const TextureType_OpenGL: ETextureType = 1;
pub const TextureType_Vulkan: ETextureType = 2;
pub const TextureType_SharedTextureHandle: ETextureType = 8;

pub type EColorSpace = i32;
pub const ColorSpace_Auto: EColorSpace = 0;
pub const ColorSpace_Gamma: EColorSpace = 1;
pub const ColorSpace_Linear: EColorSpace = 2;

pub type ETrackingResult = i32;
pub const TrackingResult_Uninitialized: ETrackingResult = 1;
pub const TrackingResult_Calibrating_InProgress: ETrackingResult = 100;
pub const TrackingResult_Running_OK: ETrackingResult = 200;
pub const TrackingResult_Running_OutOfRange: ETrackingResult = 201;
pub const TrackingResult_Fallback_RotationOnly: ETrackingResult = 300;

pub type ETrackingUniverseOrigin = i32;
pub const TrackingUniverseSeated: ETrackingUniverseOrigin = 0;
pub const TrackingUniverseStanding: ETrackingUniverseOrigin = 1;
pub const TrackingUniverseRawAndUncalibrated: ETrackingUniverseOrigin = 2;

pub type ETrackedDeviceClass = i32;
pub const TrackedDeviceClass_Invalid: ETrackedDeviceClass = 0;
pub const TrackedDeviceClass_HMD: ETrackedDeviceClass = 1;
pub const TrackedDeviceClass_Controller: ETrackedDeviceClass = 2;
pub const TrackedDeviceClass_GenericTracker: ETrackedDeviceClass = 3;
pub const TrackedDeviceClass_TrackingReference: ETrackedDeviceClass = 4;

pub type ETrackedControllerRole = i32;
pub const TrackedControllerRole_Invalid: ETrackedControllerRole = 0;
pub const TrackedControllerRole_LeftHand: ETrackedControllerRole = 1;
pub const TrackedControllerRole_RightHand: ETrackedControllerRole = 2;

pub type EDeviceActivityLevel = i32;
pub const k_EDeviceActivityLevel_Unknown: EDeviceActivityLevel = -1;
pub const k_EDeviceActivityLevel_Idle: EDeviceActivityLevel = 0;
pub const k_EDeviceActivityLevel_UserInteraction: EDeviceActivityLevel = 1;

pub type ETrackedDeviceProperty = i32;
pub const Prop_Invalid: ETrackedDeviceProperty = 0;
pub const Prop_TrackingSystemName_String: ETrackedDeviceProperty = 1000;
pub const Prop_ModelNumber_String: ETrackedDeviceProperty = 1001;
pub const Prop_SerialNumber_String: ETrackedDeviceProperty = 1002;
pub const Prop_RenderModelName_String: ETrackedDeviceProperty = 1003;
pub const Prop_WillDriftInYaw_Bool: ETrackedDeviceProperty = 1004;
pub const Prop_ManufacturerName_String: ETrackedDeviceProperty = 1005;
pub const Prop_HardwareRevision_String: ETrackedDeviceProperty = 1007;
pub const Prop_DeviceIsWireless_Bool: ETrackedDeviceProperty = 1010;
pub const Prop_DeviceIsCharging_Bool: ETrackedDeviceProperty = 1011;
pub const Prop_DeviceBatteryPercentage_Float: ETrackedDeviceProperty = 1012;
pub const Prop_ContainsProximitySensor_Bool: ETrackedDeviceProperty = 1025;
pub const Prop_DeviceProvidesBatteryStatus_Bool: ETrackedDeviceProperty = 1026;
pub const Prop_DeviceClass_Int32: ETrackedDeviceProperty = 1029;
pub const Prop_DriverVersion_String: ETrackedDeviceProperty = 1031;
pub const Prop_ResourceRoot_String: ETrackedDeviceProperty = 1035;
pub const Prop_RegisteredDeviceType_String: ETrackedDeviceProperty = 1036;
pub const Prop_InputProfilePath_String: ETrackedDeviceProperty = 1037;
pub const Prop_ActualTrackingSystemName_String: ETrackedDeviceProperty = 1054;
pub const Prop_Audio_DefaultPlaybackDeviceId_String: ETrackedDeviceProperty = 2300;
pub const Prop_Audio_DefaultRecordingDeviceId_String: ETrackedDeviceProperty = 2301;
pub const Prop_ReportsTimeSinceVSync_Bool: ETrackedDeviceProperty = 2000;
pub const Prop_SecondsFromVsyncToPhotons_Float: ETrackedDeviceProperty = 2001;
pub const Prop_DisplayFrequency_Float: ETrackedDeviceProperty = 2002;
pub const Prop_UserIpdMeters_Float: ETrackedDeviceProperty = 2003;
pub const Prop_CurrentUniverseId_Uint64: ETrackedDeviceProperty = 2004;
pub const Prop_IsOnDesktop_Bool: ETrackedDeviceProperty = 2007;
pub const Prop_LensCenterLeftU_Float: ETrackedDeviceProperty = 2022;
pub const Prop_LensCenterLeftV_Float: ETrackedDeviceProperty = 2023;
pub const Prop_LensCenterRightU_Float: ETrackedDeviceProperty = 2024;
pub const Prop_LensCenterRightV_Float: ETrackedDeviceProperty = 2025;
pub const Prop_UserHeadToEyeDepthMeters_Float: ETrackedDeviceProperty = 2026;
pub const Prop_DriverDirectModeSendsVsyncEvents_Bool: ETrackedDeviceProperty = 2043;
pub const Prop_ExpectedControllerCount_Int32: ETrackedDeviceProperty = 2050;
pub const Prop_ExpectedControllerType_String: ETrackedDeviceProperty = 2074;
pub const Prop_HmdTrackingStyle_Int32: ETrackedDeviceProperty = 2075;
pub const Prop_DriverDisplaysIPDChanges_Bool: ETrackedDeviceProperty = 2108;
pub const Prop_AttachedDeviceId_String: ETrackedDeviceProperty = 3000;
pub const Prop_SupportedButtons_Uint64: ETrackedDeviceProperty = 3001;
pub const Prop_Axis0Type_Int32: ETrackedDeviceProperty = 3002;
pub const Prop_Axis1Type_Int32: ETrackedDeviceProperty = 3003;
pub const Prop_Axis2Type_Int32: ETrackedDeviceProperty = 3004;
pub const Prop_ControllerRoleHint_Int32: ETrackedDeviceProperty = 3007;
pub const Prop_ControllerType_String: ETrackedDeviceProperty = 7000;

pub type ETrackedPropertyError = i32;
pub const TrackedProp_Success: ETrackedPropertyError = 0;
pub const TrackedProp_WrongDataType: ETrackedPropertyError = 1;
pub const TrackedProp_WrongDeviceClass: ETrackedPropertyError = 2;
pub const TrackedProp_BufferTooSmall: ETrackedPropertyError = 3;
pub const TrackedProp_UnknownProperty: ETrackedPropertyError = 4;
pub const TrackedProp_InvalidDevice: ETrackedPropertyError = 5;
pub const TrackedProp_ValueNotProvidedByDevice: ETrackedPropertyError = 7;

pub type EVRControllerAxisType = i32;
pub const k_eControllerAxis_None: EVRControllerAxisType = 0;
pub const k_eControllerAxis_TrackPad: EVRControllerAxisType = 1;
pub const k_eControllerAxis_Joystick: EVRControllerAxisType = 2;
pub const k_eControllerAxis_Trigger: EVRControllerAxisType = 3;

pub type EVRButtonId = i32;
pub const k_EButton_System: EVRButtonId = 0;
pub const k_EButton_ApplicationMenu: EVRButtonId = 1;
pub const k_EButton_Grip: EVRButtonId = 2;
pub const k_EButton_A: EVRButtonId = 7;
pub const k_EButton_ProximitySensor: EVRButtonId = 31;
pub const k_EButton_Axis0: EVRButtonId = 32;
pub const k_EButton_Axis1: EVRButtonId = 33;
pub const k_EButton_Axis2: EVRButtonId = 34;

pub type EVREventType = i32;
pub const VREvent_None: EVREventType = 0;
pub const VREvent_TrackedDeviceActivated: EVREventType = 100;
pub const VREvent_TrackedDeviceDeactivated: EVREventType = 101;
pub const VREvent_TrackedDeviceUpdated: EVREventType = 102;
pub const VREvent_TrackedDeviceUserInteractionStarted: EVREventType = 103;
pub const VREvent_TrackedDeviceUserInteractionEnded: EVREventType = 104;
pub const VREvent_IpdChanged: EVREventType = 400;
pub const VREvent_Quit: EVREventType = 700;
pub const VREvent_ProcessQuit: EVREventType = 701;
pub const VREvent_SeatedZeroPoseReset: EVREventType = 804;
pub const VREvent_StandingZeroPoseReset: EVREventType = 808;
pub const VREvent_SteamVRSectionSettingChanged: EVREventType = 857;
pub const VREvent_Input_BindingsLoaded: EVREventType = 1700;

pub type EVRSubmitFlags = i32;
pub const Submit_Default: EVRSubmitFlags = 0x00;
pub const Submit_LensDistortionAlreadyApplied: EVRSubmitFlags = 0x01;
pub const Submit_VulkanTextureWithArrayData: EVRSubmitFlags = 0x40;

pub type EVRInitError = i32;
pub const VRInitError_None: EVRInitError = 0;
pub const VRInitError_Unknown: EVRInitError = 1;
pub const VRInitError_Init_InterfaceNotFound: EVRInitError = 105;
pub const VRInitError_Init_InvalidInterface: EVRInitError = 106;
pub const VRInitError_Init_HmdNotFound: EVRInitError = 108;
pub const VRInitError_Init_NotInitialized: EVRInitError = 109;
pub const VRInitError_Init_InvalidApplicationType: EVRInitError = 130;

pub type EVRApplicationType = i32;
pub const VRApplication_Other: EVRApplicationType = 0;
pub const VRApplication_Scene: EVRApplicationType = 1;
pub const VRApplication_Overlay: EVRApplicationType = 2;
pub const VRApplication_Background: EVRApplicationType = 3;
pub const VRApplication_Utility: EVRApplicationType = 4;

pub type EVRCompositorError = i32;
pub const VRCompositorError_None: EVRCompositorError = 0;
pub const VRCompositorError_RequestFailed: EVRCompositorError = 1;
pub const VRCompositorError_IncompatibleVersion: EVRCompositorError = 100;
pub const VRCompositorError_InvalidTexture: EVRCompositorError = 102;
pub const VRCompositorError_IsNotSceneApplication: EVRCompositorError = 103;
pub const VRCompositorError_TextureUsesUnsupportedFormat: EVRCompositorError = 105;
pub const VRCompositorError_IndexOutOfRange: EVRCompositorError = 107;
pub const VRCompositorError_AlreadySubmitted: EVRCompositorError = 108;
pub const VRCompositorError_InvalidBounds: EVRCompositorError = 109;

pub type EVRCompositorTimingMode = i32;
pub const VRCompositorTimingMode_Implicit: EVRCompositorTimingMode = 0;

pub type EVRSettingsError = i32;
pub const VRSettingsError_None: EVRSettingsError = 0;
pub const VRSettingsError_ReadFailed: EVRSettingsError = 3;
pub const VRSettingsError_UnsetSettingHasNoDefault: EVRSettingsError = 5;

pub type ScreenshotHandle_t = u32;
pub const k_unScreenshotHandleInvalid: ScreenshotHandle_t = 0;

pub type EVRScreenshotType = i32;
pub const VRScreenshotType_None: EVRScreenshotType = 0;

pub type EVRScreenshotPropertyFilenames = i32;

pub type EVRScreenshotError = i32;
pub const VRScreenshotError_None: EVRScreenshotError = 0;
pub const VRScreenshotError_RequestFailed: EVRScreenshotError = 1;
pub const VRScreenshotError_NotFound: EVRScreenshotError = 101;

pub type ChaperoneCalibrationState = i32;
pub const ChaperoneCalibrationState_OK: ChaperoneCalibrationState = 1;

pub type EVRApplicationError = i32;
pub const VRApplicationError_None: EVRApplicationError = 0;
pub const VRApplicationError_UnknownApplication: EVRApplicationError = 104;
pub const VRApplicationError_BufferTooSmall: EVRApplicationError = 200;
pub const VRApplicationError_PropertyNotSet: EVRApplicationError = 201;

pub type EVRApplicationProperty = i32;
pub type EVRSceneApplicationState = i32;
pub const EVRSceneApplicationState_Running: EVRSceneApplicationState = 3;

pub type EVROverlayError = i32;
pub const VROverlayError_None: EVROverlayError = 0;
pub const VROverlayError_UnknownOverlay: EVROverlayError = 10;
pub const VROverlayError_InvalidHandle: EVROverlayError = 11;
pub const VROverlayError_PermissionDenied: EVROverlayError = 12;
pub const VROverlayError_OverlayLimitExceeded: EVROverlayError = 13;
pub const VROverlayError_KeyInUse: EVROverlayError = 17;
pub const VROverlayError_WrongTransformType: EVROverlayError = 18;
pub const VROverlayError_InvalidTrackedDevice: EVROverlayError = 19;
pub const VROverlayError_InvalidParameter: EVROverlayError = 20;
pub const VROverlayError_ArrayTooSmall: EVROverlayError = 22;
pub const VROverlayError_InvalidTexture: EVROverlayError = 24;
pub const VROverlayError_UnableToLoadFile: EVROverlayError = 25;

pub type EVRRenderModelError = i32;
pub const VRRenderModelError_None: EVRRenderModelError = 0;
pub const VRRenderModelError_Loading: EVRRenderModelError = 100;
pub const VRRenderModelError_InvalidArg: EVRRenderModelError = 300;

pub const VRComponentProperty_IsStatic: u32 = 1 << 0;
pub const VRComponentProperty_IsVisible: u32 = 1 << 1;
pub const VRComponentProperty_IsTouched: u32 = 1 << 2;
pub const VRComponentProperty_IsPressed: u32 = 1 << 3;
pub const VRComponentProperty_IsScrolled: u32 = 1 << 4;

pub type EVRInputError = i32;
pub const VRInputError_None: EVRInputError = 0;
pub const VRInputError_NameNotFound: EVRInputError = 1;
pub const VRInputError_WrongType: EVRInputError = 2;
pub const VRInputError_InvalidHandle: EVRInputError = 3;
pub const VRInputError_InvalidParam: EVRInputError = 4;
pub const VRInputError_NoData: EVRInputError = 13;
pub const VRInputError_BufferTooSmall: EVRInputError = 14;

pub type EHiddenAreaMeshType = i32;
pub type EVRDistortionChannel = u32;
pub type EVRFirmwareError = i32;
pub const VRFirmwareError_None: EVRFirmwareError = 0;
pub type EVRSkeletalTransformSpace = i32;
pub const VRSkeletalTransformSpace_Model: EVRSkeletalTransformSpace = 0;
pub const VRSkeletalTransformSpace_Parent: EVRSkeletalTransformSpace = 1;
pub type EVRSkeletalMotionRange = i32;
pub const VRSkeletalMotionRange_WithController: EVRSkeletalMotionRange = 0;
pub const VRSkeletalMotionRange_WithoutController: EVRSkeletalMotionRange = 1;
pub type EVRSkeletalReferencePose = i32;
pub const VRSkeletalReferencePose_BindPose: EVRSkeletalReferencePose = 0;
pub const VRSkeletalReferencePose_OpenHand: EVRSkeletalReferencePose = 1;
pub const VRSkeletalReferencePose_Fist: EVRSkeletalReferencePose = 2;
pub const VRSkeletalReferencePose_GripLimit: EVRSkeletalReferencePose = 3;
pub type EVRSkeletalTrackingLevel = i32;
pub const VRSkeletalTracking_Estimated: EVRSkeletalTrackingLevel = 0;
pub type EVRSummaryType = i32;
pub const VRSummaryType_FromAnimation: EVRSummaryType = 0;
pub const VRSummaryType_FromDevice: EVRSummaryType = 1;
pub type EGamepadTextInputMode = i32;
pub type EGamepadTextInputLineMode = i32;
pub type VRMessageOverlayResponse = i32;
pub type EVROverlayIntersectionMaskPrimitiveType = i32;
pub type VROverlayFlags = i32;
pub type VROverlayTransformType = i32;
pub const VROverlayTransform_Invalid: VROverlayTransformType = -1;
pub const VROverlayTransform_Absolute: VROverlayTransformType = 0;
pub const VROverlayTransform_TrackedDeviceRelative: VROverlayTransformType = 1;
pub const VROverlayTransform_TrackedComponent: VROverlayTransformType = 3;
pub const VROverlayTransform_Cursor: VROverlayTransformType = 4;
pub const VROverlayTransform_Mountable: VROverlayTransformType = 7;
pub const VROverlayTransform_Projection: VROverlayTransformType = 8;
pub const VROverlayTransform_Subview: VROverlayTransformType = 9;
pub type VROverlayInputMethod = i32;
pub type EDeviceType = i32;
pub const DeviceType_Invalid: EDeviceType = -1;
pub const DeviceType_DirectX11: EDeviceType = 0;
pub const DeviceType_Vulkan: EDeviceType = 1;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct HmdMatrix34_t {
    pub m: [[f32; 4]; 3],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct HmdMatrix33_t {
    pub m: [[f32; 3]; 3],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct HmdMatrix44_t {
    pub m: [[f32; 4]; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct HmdVector3_t {
    pub v: [f32; 3],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct HmdVector4_t {
    pub v: [f32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct HmdVector2_t {
    pub v: [f32; 2],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct HmdColor_t {
    pub r: f32,
    pub g: f32,
    pub b: f32,
    pub a: f32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct HmdQuad_t {
    pub vCorners: [HmdVector3_t; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct HmdRect2_t {
    pub vTopLeft: HmdVector2_t,
    pub vBottomRight: HmdVector2_t,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct HmdQuaternionf_t {
    pub w: f32,
    pub x: f32,
    pub y: f32,
    pub z: f32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct VRBoneTransform_t {
    pub position: HmdVector4_t,
    pub orientation: HmdQuaternionf_t,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct VREyeTrackingData_t {
    pub bActive: bool,
    pub bValid: bool,
    pub bTracked: bool,
    pub vGazeOrigin: HmdVector3_t,
    pub vGazeTarget: HmdVector3_t,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct DistortionCoordinates_t {
    pub rfRed: [f32; 2],
    pub rfGreen: [f32; 2],
    pub rfBlue: [f32; 2],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct DistortionCoordinate_t {
    pub u: f32,
    pub v: f32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct HiddenAreaMesh_t {
    pub pVertexData: *const HmdVector2_t,
    pub unTriangleCount: u32,
}

impl Default for HiddenAreaMesh_t {
    fn default() -> Self {
        Self {
            pVertexData: std::ptr::null(),
            unTriangleCount: 0,
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct Texture_t {
    pub handle: *mut c_void,
    pub eType: ETextureType,
    pub eColorSpace: EColorSpace,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct VRTextureBounds_t {
    pub uMin: f32,
    pub vMin: f32,
    pub uMax: f32,
    pub vMax: f32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct VRNativeDevice_t {
    pub handle: *mut c_void,
    pub eType: EDeviceType,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct VROverlayView_t {
    pub overlayHandle: VROverlayHandle_t,
    pub texture: Texture_t,
    pub textureBounds: VRTextureBounds_t,
}

impl Default for VROverlayView_t {
    fn default() -> Self {
        Self {
            overlayHandle: K_INVALID_OVERLAY_HANDLE,
            texture: Texture_t {
                handle: std::ptr::null_mut(),
                eType: TextureType_Invalid,
                eColorSpace: ColorSpace_Auto,
            },
            textureBounds: VRTextureBounds_t {
                uMin: 0.0,
                vMin: 0.0,
                uMax: 1.0,
                vMax: 1.0,
            },
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct VRVulkanTextureData_t {
    pub m_nImage: u64,
    pub m_pDevice: *mut c_void,
    pub m_pPhysicalDevice: *mut c_void,
    pub m_pInstance: *mut c_void,
    pub m_pQueue: *mut c_void,
    pub m_nQueueFamilyIndex: u32,
    pub m_nWidth: u32,
    pub m_nHeight: u32,
    pub m_nFormat: u32,
    pub m_nSampleCount: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct VRVulkanTextureArrayData_t {
    pub base: VRVulkanTextureData_t,
    pub m_unArrayIndex: u32,
    pub m_unArraySize: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct TrackedDevicePose_t {
    pub mDeviceToAbsoluteTracking: HmdMatrix34_t,
    pub vVelocity: HmdVector3_t,
    pub vAngularVelocity: HmdVector3_t,
    pub eTrackingResult: ETrackingResult,
    pub bPoseIsValid: bool,
    pub bDeviceIsConnected: bool,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub union VREvent_Data_t {
    pub reserved: [u64; 6],
    pub raw: [u8; 48],
}

impl Default for VREvent_Data_t {
    fn default() -> Self {
        Self { reserved: [0; 6] }
    }
}

#[repr(C, packed(4))]
#[derive(Clone, Copy, Default)]
pub struct VREvent_t {
    pub eventType: u32,
    pub trackedDeviceIndex: TrackedDeviceIndex_t,
    pub eventAgeSeconds: f32,
    pub data: VREvent_Data_t,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct VRControllerAxis_t {
    pub x: f32,
    pub y: f32,
}

#[repr(C, packed(4))]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct VRControllerState001_t {
    pub unPacketNum: u32,
    pub ulButtonPressed: u64,
    pub ulButtonTouched: u64,
    pub rAxis: [VRControllerAxis_t; K_CONTROLLER_STATE_AXIS_COUNT],
}

#[repr(C, packed(4))]
#[derive(Clone, Copy, Debug, Default)]
pub struct Compositor_FrameTiming {
    pub m_nSize: u32,
    pub m_nFrameIndex: u32,
    pub m_nNumFramePresents: u32,
    pub m_nNumMisPresented: u32,
    pub m_nNumDroppedFrames: u32,
    pub m_nReprojectionFlags: u32,
    pub m_flSystemTimeInSeconds: f64,
    pub m_flPreSubmitGpuMs: f32,
    pub m_flPostSubmitGpuMs: f32,
    pub m_flTotalRenderGpuMs: f32,
    pub m_flCompositorRenderGpuMs: f32,
    pub m_flCompositorRenderCpuMs: f32,
    pub m_flCompositorIdleCpuMs: f32,
    pub m_flClientFrameIntervalMs: f32,
    pub m_flPresentCallCpuMs: f32,
    pub m_flWaitForPresentCpuMs: f32,
    pub m_flSubmitFrameMs: f32,
    pub m_flWaitGetPosesCalledMs: f32,
    pub m_flNewPosesReadyMs: f32,
    pub m_flNewFrameReadyMs: f32,
    pub m_flCompositorUpdateStartMs: f32,
    pub m_flCompositorUpdateEndMs: f32,
    pub m_flCompositorRenderStartMs: f32,
    pub m_HmdPose: TrackedDevicePose_t,
    pub m_nNumVSyncsReadyForUse: u32,
    pub m_nNumVSyncsToFirstView: u32,
    pub m_flTransferLatencyMs: f32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct Compositor_CumulativeStats {
    pub m_nPid: u32,
    pub m_nNumFramePresents: u32,
    pub m_nNumDroppedFrames: u32,
    pub m_nNumReprojectedFrames: u32,
    pub m_nNumFramePresentsOnStartup: u32,
    pub m_nNumDroppedFramesOnStartup: u32,
    pub m_nNumReprojectedFramesOnStartup: u32,
    pub m_nNumLoading: u32,
    pub m_nNumFramePresentsLoading: u32,
    pub m_nNumDroppedFramesLoading: u32,
    pub m_nNumReprojectedFramesLoading: u32,
    pub m_nNumTimedOut: u32,
    pub m_nNumFramePresentsTimedOut: u32,
    pub m_nNumDroppedFramesTimedOut: u32,
    pub m_nNumReprojectedFramesTimedOut: u32,
    pub m_flSumCompositorCPUTimeMS: f64,
    pub m_flSumCompositorGPUTimeMS: f64,
    pub m_flSumTargetFrameTimes: f64,
    pub m_flSumApplicationCPUTimeMS: f64,
    pub m_flSumApplicationGPUTimeMS: f64,
    pub m_nNumFramesWithDepth: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct Compositor_BenchmarkResults {
    pub m_flMegaPixelsPerSecond: f32,
    pub m_flHmdRecommendedMegaPixelsPerSecond: f32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct InputAnalogActionData_t {
    pub bActive: bool,
    pub activeOrigin: VRInputValueHandle_t,
    pub x: f32,
    pub y: f32,
    pub z: f32,
    pub deltaX: f32,
    pub deltaY: f32,
    pub deltaZ: f32,
    pub fUpdateTime: f32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct InputDigitalActionData_t {
    pub bActive: bool,
    pub activeOrigin: VRInputValueHandle_t,
    pub bState: bool,
    pub bChanged: bool,
    pub fUpdateTime: f32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct InputPoseActionData_t {
    pub bActive: bool,
    pub activeOrigin: VRInputValueHandle_t,
    pub pose: TrackedDevicePose_t,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct InputSkeletalActionData_t {
    pub bActive: bool,
    pub activeOrigin: VRInputValueHandle_t,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct InputOriginInfo_t {
    pub devicePath: VRInputValueHandle_t,
    pub trackedDeviceIndex: TrackedDeviceIndex_t,
    pub rchRenderModelComponentName: [i8; 128],
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct InputBindingInfo_t {
    pub rchDevicePathName: [i8; 128],
    pub rchInputPathName: [i8; 128],
    pub rchModeName: [i8; 128],
    pub rchSlotName: [i8; 128],
    pub rchInputSourceType: [i8; 32],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct VRActiveActionSet_t {
    pub ulActionSet: VRActionSetHandle_t,
    pub ulRestrictedToDevice: VRInputValueHandle_t,
    pub ulSecondaryActionSet: VRActionSetHandle_t,
    pub unPadding: u32,
    pub nPriority: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct VRSkeletalSummaryData_t {
    pub flFingerCurl: [f32; 5],
    pub flFingerSplay: [f32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct RenderModel_Vertex_t {
    pub vPosition: HmdVector3_t,
    pub vNormal: HmdVector3_t,
    pub rfTextureCoord: [f32; 2],
}

#[repr(C, packed(4))]
#[derive(Clone, Copy, Debug)]
pub struct RenderModel_TextureMap_t {
    pub unWidth: u16,
    pub unHeight: u16,
    pub rubTextureMapData: *const u8,
    pub format: i32,
    pub unMipLevels: u16,
}

#[repr(C, packed(4))]
#[derive(Clone, Copy, Debug)]
pub struct RenderModel_t {
    pub rVertexData: *const RenderModel_Vertex_t,
    pub unVertexCount: u32,
    pub rIndexData: *const u16,
    pub unTriangleCount: u32,
    pub diffuseTextureId: TextureID_t,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct RenderModel_ComponentState_t {
    pub mTrackingToComponentRenderModel: HmdMatrix34_t,
    pub mTrackingToComponentLocal: HmdMatrix34_t,
    pub uProperties: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct RenderModel_ControllerMode_State_t {
    pub bScrollWheelVisible: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::{align_of, size_of};

    #[test]
    fn openvr_struct_layouts_match_linux_x86_64_cpp_headers() {
        assert_eq!(
            (size_of::<HmdMatrix34_t>(), align_of::<HmdMatrix34_t>()),
            (48, 4)
        );
        assert_eq!(
            (size_of::<HmdMatrix44_t>(), align_of::<HmdMatrix44_t>()),
            (64, 4)
        );
        assert_eq!((size_of::<HmdColor_t>(), align_of::<HmdColor_t>()), (16, 4));
        assert_eq!((size_of::<HmdQuad_t>(), align_of::<HmdQuad_t>()), (48, 4));
        assert_eq!(
            (
                size_of::<DistortionCoordinates_t>(),
                align_of::<DistortionCoordinates_t>()
            ),
            (24, 4)
        );
        assert_eq!(
            (
                size_of::<DistortionCoordinate_t>(),
                align_of::<DistortionCoordinate_t>()
            ),
            (8, 4)
        );
        assert_eq!(
            (
                size_of::<HiddenAreaMesh_t>(),
                align_of::<HiddenAreaMesh_t>()
            ),
            (16, 8)
        );
        assert_eq!((size_of::<Texture_t>(), align_of::<Texture_t>()), (16, 8));
        assert_eq!(
            (
                size_of::<VRTextureBounds_t>(),
                align_of::<VRTextureBounds_t>()
            ),
            (16, 4)
        );
        assert_eq!(
            (
                size_of::<VRNativeDevice_t>(),
                align_of::<VRNativeDevice_t>()
            ),
            (16, 8)
        );
        assert_eq!(
            (size_of::<VROverlayView_t>(), align_of::<VROverlayView_t>()),
            (40, 8)
        );
        assert_eq!(
            (
                size_of::<VRVulkanTextureData_t>(),
                align_of::<VRVulkanTextureData_t>()
            ),
            (64, 8)
        );
        assert_eq!(
            (
                size_of::<VRVulkanTextureArrayData_t>(),
                align_of::<VRVulkanTextureArrayData_t>()
            ),
            (72, 8)
        );
        assert_eq!(
            (
                size_of::<TrackedDevicePose_t>(),
                align_of::<TrackedDevicePose_t>()
            ),
            (80, 4)
        );
        assert_eq!(
            (size_of::<VREvent_Data_t>(), align_of::<VREvent_Data_t>()),
            (48, 8)
        );
        assert_eq!((size_of::<VREvent_t>(), align_of::<VREvent_t>()), (60, 4));
        assert_eq!(
            (
                size_of::<VRControllerAxis_t>(),
                align_of::<VRControllerAxis_t>()
            ),
            (8, 4)
        );
        assert_eq!(
            (
                size_of::<VRControllerState001_t>(),
                align_of::<VRControllerState001_t>()
            ),
            (60, 4)
        );
        assert_eq!(
            (
                size_of::<Compositor_FrameTiming>(),
                align_of::<Compositor_FrameTiming>()
            ),
            (188, 4)
        );
        assert_eq!(
            (
                size_of::<Compositor_CumulativeStats>(),
                align_of::<Compositor_CumulativeStats>()
            ),
            (112, 8)
        );
        assert_eq!(
            (
                size_of::<InputAnalogActionData_t>(),
                align_of::<InputAnalogActionData_t>()
            ),
            (48, 8)
        );
        assert_eq!(
            (
                size_of::<InputDigitalActionData_t>(),
                align_of::<InputDigitalActionData_t>()
            ),
            (24, 8)
        );
        assert_eq!(
            (
                size_of::<InputPoseActionData_t>(),
                align_of::<InputPoseActionData_t>()
            ),
            (96, 8)
        );
        assert_eq!(
            (
                size_of::<InputSkeletalActionData_t>(),
                align_of::<InputSkeletalActionData_t>()
            ),
            (16, 8)
        );
        assert_eq!(
            (
                size_of::<InputOriginInfo_t>(),
                align_of::<InputOriginInfo_t>()
            ),
            (144, 8)
        );
        assert_eq!(
            (
                size_of::<InputBindingInfo_t>(),
                align_of::<InputBindingInfo_t>()
            ),
            (544, 1)
        );
        assert_eq!(
            (
                size_of::<VRActiveActionSet_t>(),
                align_of::<VRActiveActionSet_t>()
            ),
            (32, 8)
        );
        assert_eq!(
            (
                size_of::<RenderModel_Vertex_t>(),
                align_of::<RenderModel_Vertex_t>()
            ),
            (32, 4)
        );
        assert_eq!(
            (
                size_of::<RenderModel_TextureMap_t>(),
                align_of::<RenderModel_TextureMap_t>()
            ),
            (20, 4)
        );
        assert_eq!(
            (size_of::<RenderModel_t>(), align_of::<RenderModel_t>()),
            (28, 4)
        );
        assert_eq!(
            (
                size_of::<RenderModel_ComponentState_t>(),
                align_of::<RenderModel_ComponentState_t>()
            ),
            (100, 4)
        );
        assert_eq!(
            (
                size_of::<VREyeTrackingData_t>(),
                align_of::<VREyeTrackingData_t>()
            ),
            (28, 4)
        );
    }
}
