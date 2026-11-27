# snail-vrclient

Standalone Linux OpenVR (`vrclient.so`) runtime adapter for SnailXR.

Exports `VRClientCoreFactory` and `HmdSystemFactory`, serves Vulkan (`VRVulkanTextureData_t`) zero-copy DMA-BUF eye targets over `frame.sock` to `snail-server`, consumes `PoseInputIpc` (`pose.sock`) head/Touch Plus tracking & haptics, exposes measured Quest 3S OpenXR panel FOV defaults (`SNAILXR_FOV_LEFT`/`SNAILXR_FOV_RIGHT`), and closes the Auto-DRS loop via `VREvent_SteamVRSectionSettingChanged` (`857`) and dynamic `GetRecommendedRenderTargetSize`.

Build and optionally activate globally for Steam/Proton:

```sh
./tools/build_vrclient_runtime.sh
./tools/build_vrclient_runtime.sh --activate
```
