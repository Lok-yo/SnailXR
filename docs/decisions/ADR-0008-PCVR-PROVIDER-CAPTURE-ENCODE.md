# ADR-0008 — Independent provider, bounded GPU capture and hardware encode

- Status: accepted for the owner-requested experimental host implementation;
  not a production runtime/provider or end-to-end PCVR qualification.
- Date: 2026-09-30
- Scope: Linux, Rust/OpenXR, one synthetic host application; no real Quest tests.

## Decision and scope

The owner requested device provision, GPU capture and GPU encoding next,
explicitly postponing Quest→PC calibration until those three implementation
slices. An API layer alone cannot provide `XrSystem` or a headset. No generic
public provider interface across independent Linux runtimes has been selected.
For this controlled experiment, implement a small **SnailXR-owned experimental
runtime/provider**, isolated in `snail-openxr-provider`, rather than relying on
the external fixture's private device/compositor APIs. This is a limited update
to ADR-0007's deferred custom-runtime restriction, not a broad runtime rewrite.

The supported host app is deliberately narrow: one synthetic HMD/system,
PRIMARY_STEREO, known reference spaces, plain Vulkan RGBA color swapchains and
explicit finite lifecycle/frame ordering. Unsupported controller actions,
extensions/layouts and general-game requirements remain unsupported. Never
mark conformance or real headset tracking passed from a synthetic provider.
Only an explicitly configured process may select its manifest; do not change
the user's active runtime or patch/install WiVRn/Monado.

`snail-gpu` owns native Vulkan allocation, finite capture slots/fences and the
hardware encoder adapter. The provider owns runtime swapchain images and their
acquire/wait/release lifecycle. Capture into independent SnailXR images happens
under runtime ownership; never read a saved foreign runtime image after release.
The initial laboratory consumer uses explicit GPU readback and CPU NV12 staging
before hardware upload/encode. This is an intermediate copied path, not zero-copy
or a claim that all color conversion runs on the GPU.

Hardware encoding uses an explicitly chosen available backend (initial AVC,
no B-frames, one asynchronous credit, real IDR headers). Reuse installed FFmpeg
as a bounded finite external adapter first, with no new SDK download. Unsupported
hardware must fail; there is no silent CPU codec fallback. FFmpeg work remains
off XR callbacks. GPU export/import and a live low-latency encoder/server worker
still need a separate resource channel and qualification.

## Boundaries and remaining gates

- Portable core/protocol/timing and `snail-runtime::TrackingSink` do not gain
  native handles, graphics ownership, runtime implementation or codec policy.
- New adapters reuse existing `openxr-sys`, `ash` and `libc`; no large Rust/SDK
  dependency family is introduced.
- Slot/image/event caps, generations, exact frame identity, overload drops and
  cleanup are implemented/tested before any live-stream claim.
- Provider conformance/general-app support, GPU-driver failure recovery,
  external GPU resource sharing, real Quest/device session and latency tails
  remain separate qualification work.
- Quest→PC spatial calibration/rebinding is the **next deferred task**. The
  real-pose injection profile stays disabled while this work is pending.

## References

Implementation and host/GPU evidence are recorded in
[the provider/GPU plan](../plans/PCVR_PROVIDER_GPU_PLAN.md). These are the
three initial host slices only; Quest→PC calibration is the next pending task.

- [OpenXR loader/runtime boundary](https://registry.khronos.org/OpenXR/specs/1.1/loader.html)
- [OpenXR Vulkan image layout/ownership contract](https://registry.khronos.org/OpenXR/specs/1.1/man/html/XR_KHR_vulkan_enable-swapchain-image-state.html)
- [Hardware VAAPI encoding and upload](https://ffmpeg.org/ffmpeg-codecs.html#VAAPI-encoders)
