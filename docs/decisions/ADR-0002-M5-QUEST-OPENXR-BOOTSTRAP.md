# ADR-0002 — M5 Quest OpenXR bootstrap boundary

- Status: Accepted and hardware-validated
- Date: 2026-09-05
- Scope: Quest client bootstrap only

## Context

M5 must prove the Android/OpenXR presentation boundary before Quest tracking,
networking, codecs, or a PC runtime enter the client. Architecture review
findings AR-012 and AR-017 require the platform integration to own native
lifecycle, extension probing, frame-loop order, swapchain acquisition, GPU
completion, release, and teardown. `snail-runtime` describes future PC runtime
integration and is not the Quest application boundary.

The Khronos Android loader must be initialized with Android VM/context data
before instance creation. `XrInstanceCreateInfoAndroidKHR` also requires the
actual Java Activity, not merely the process Application. A graphics binding
is required for a normal Quest session. OpenXR requires a running application
to preserve the frame call order, and a swapchain image must be acquired,
waited, and released in the defined order.

## Decision

Add two one-way workspace members:

```text
snail-quest app → snail-openxr-client integration
```

Neither package is a dependency of any existing shared crate. The integration
owns OpenXR and Vulkan objects. The app owns only NativeActivity startup and
diagnostic logging. Android dependencies are target-specific, so host builds
of the workspace do not link an XR or Android SDK.

M5 enables only `XR_KHR_android_create_instance` and
`XR_KHR_vulkan_enable2`, requests OpenXR 1.0 and Vulkan 1.1, creates one
array swapchain for all primary stereo views, and submits a clear-color
projection layer. Runtime capabilities are probed; vendor/model identity does
not change behavior.

The integration drains NativeActivity input events wherever it polls Android;
leaving `InputAvailable` unread can block system input dispatch even when M5
has no input feature. View poses are submitted only when both orientation and
position validity flags are present. A transient invalid pose ends as an empty
frame before swapchain acquisition and is observable through the skipped-frame
counter.

The APK packages Khronos OpenXR Loader 1.1.62 and dynamically loads it. This is
newer than Meta's documented 1.0.34 minimum and avoids private loader FFI or a
checked-in binary. Gradle owns APK packaging; Cargo owns the Rust cdylib.

The application declares no `INTERNET` permission and has no dependency on
`snail-protocol` or `snail-transport`. M6 may add tracking and networking now
that M5 hardware acceptance is recorded, without moving either concern into
this presentation adapter.

## Dependency justification

- `openxr 0.21.1`: generated high-level bindings and RAII handle ownership;
  replacing it would require a large unsafe FFI surface. The crate is used only
  on Android in this integration.
- `ash 0.38`: Vulkan bindings required to create the runtime-selected device
  and clear swapchain images. No general renderer or shader framework is added.
- `android-activity 0.6.1`: establishes the NativeActivity thread plus the VM
  and context required by OpenXR loader initialization.
- `android_logger 0.15` and `log 0.4`: expose bounded lifecycle/error counters
  to logcat; they are app/integration-only and not in a realtime shared crate.
- `org.khronos.openxr:openxr_loader_for_android:1.1.62`: official loader AAR,
  packaged only in the APK and loaded by standard library name.

No dependency is introduced into core, protocol, timing, telemetry, transport,
runtime, server, or existing labs.

## Ownership and teardown

```text
Android NativeActivity
  owns AndroidApp lifetime
    → OpenXR Entry / Instance / Session / Space / Swapchain
      owns frame wait/begin/end and acquire/wait/release order
        → Vulkan Instance / Device / Queue / views / framebuffers / fences
```

M5 accepts exactly two primary stereo views and at most eight swapchain images.
One command buffer and fence are allocated per accepted swapchain image. There
is no work queue or frame history, and the two projection views are built on
the stack per frame. A per-image fence prevents reuse while work is in flight.
Teardown waits for the Vulkan device, destroys rendering views, then allows
OpenXR handles to drop before Vulkan device/instance destruction. No claim of
decoder-to-swapchain zero-copy is made.

## M5 acceptance gate

Host-verifiable:

- workspace dependency graph remains one-way and Android-target-specific;
- session begin/end and terminal transitions are deterministic;
- rendered and `shouldRender == false` frame orders are tested;
- invalid acquire/wait/release order is rejected without hidden buffering;
- host fmt, Clippy, tests, and documentation pass;
- Android arm64 Rust library and debug APK build.

Quest hardware-verifiable:

- loader identifies the active runtime;
- session reaches `READY` and begins;
- clear-color stereo frames are submitted continuously;
- one suspend/resume produces a bounded stop/begin lifecycle;
- activity destruction exits without OpenXR/Vulkan errors.

Hardware acceptance passed on a Quest 3S with Oculus runtime 207.218.0. The
final run presented 7,532 frames, skipped 14 transition frames, balanced six
session begins with six ends, lost no OpenXR events, survived a deliberate
power suspend/resume, and destroyed the activity without a SnailXR
OpenXR/Vulkan error. An ordinary Android phone is not an equivalent OpenXR
presentation test.

## Deferred

M5 does not implement actions, tracking publication, controller input,
networking, discovery, protocol messages, time conversion, decoder surfaces,
video, audio, SteamVR, late latching, reprojection, SpaceWarp, SnailWarp,
SnailFlow, or SnailScale.
