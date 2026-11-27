# ADR-0007 — M9 OpenXR application interception boundary

- Status: Accepted for the initial Linux application boundary; live loader and
  device availability passed only with the external test fixture; production
  device-provider strategy and frame capture remain unvalidated
- Date: 2026-09-29
- Scope: PC OpenXR game interception for SnailXR streaming

2026-09-30 scope update: [ADR-0008](ADR-0008-PCVR-PROVIDER-CAPTURE-ENCODE.md)
separately approves an own **experimental** synthetic provider/runtime and
owned Vulkan capture/finite hardware encoding. This ADR still governs the
external-runtime API layer, which remains metadata-only for frames. The new
adapter does not qualify a real Quest provider, conformance or PCVR streaming.

## Context

SnailXR needs to receive Quest tracking in PC OpenXR applications and capture
the application's submitted views for streaming. An ordinary OpenXR client
app owns only its own session and swapchains; it is not a hook into other
applications. Building a full OpenXR runtime would also require device,
compositor, graphics and loader implementations.

The test PC currently selects a local Monado-based WiVRn runtime. That is an
external test fixture only. Its internal `xrt_device` and compositor
interfaces may explain fixture behavior, but are not SnailXR APIs, integration
targets, or a demonstrated stable plugin contract. SnailXR must not inherit
their architecture or require that runtime; changing the fixture build or
active manifest would add an unwanted coupling point.

## Decision

The first PC application boundary is a **Linux explicit OpenXR API layer**,
`snail-openxr-layer`, loaded between an OpenXR game and the selected runtime.
It forwards calls to the next layer/runtime and will grow to supply remote
tracking and capture submitted projection swapchains. It remains optional and
must be enabled per application or launch environment.

The first slice forwarded calls and recorded counters. The 2026-09-29
host-only prototype now adds an explicitly synthetic local pose worker,
app-enabled time conversion, all-or-native stereo substitution and bounded
projection metadata observation. It does not read pixels, encode video, create
an HMD or stream PC frames to Quest. No new device test was performed.

## Constraints

- `snail-openxr-layer` owns loader ABI and OpenXR handles, depends on portable
  core values and Linux-only `snail-local-ipc`, and owns one background local
  IPC worker. Socket I/O never runs in frame callbacks. It has no network
  transport/protocol, Android, codec or fixture implementation dependency.
- The XR callback path must stay bounded, allocation-free and nonblocking.
- The tracking server and in-process game layer use the bounded local IPC
  contract in RFC-0001. One newest-value slot replaces history; timeout,
  generation change and teardown invalidate stale tracking. Real Quest poses
  require an explicit spatial calibration/profile, absent from this prototype.
- Frame access requires explicit swapchain-image identity, Vulkan device/queue
  ownership, producer/consumer synchronization and release semantics before
  any zero-copy claim or encoder connection.
- An API layer does not create an `XrSystem`, HMD, session, display, or runtime.
  The selected runtime must expose a usable device to the game. If it does not,
  this blocks end-to-end PCVR until a separate, maintainable device-provider
  strategy is chosen. This ADR does not approve a Monado-specific integration
  or runtime of SnailXR's own.
- Do not modify the WiVRn fork or active OpenXR runtime selection as part of
  the API-layer implementation.

## Consequences

This approach can intercept OpenXR applications without binding shared SnailXR
crates to Monado internals. It does not cover games using only OpenVR, native
Vulkan, or another graphics/runtime API. Actual PCVR remains open until one
game session supplies remote poses, the submitted view images reach the
bounded encoder/network path, and the Quest receives and presents those frames.

The shared library compiles and exports the loader negotiation symbol. Live
loader activation and HMD availability were demonstrated with the external
Monado/WiVRn fixture, but this is not a production device-provider decision.
Synthetic pose substitution is now demonstrated by a device-free callback
harness, not a new live fixture run. Pixel access and end-to-end SnailXR
streaming have not been demonstrated. The PCVR current-path inventory and dependency/responsibility
review are now documented. They record that no independent Linux Quest device
provider is selected and that this blocks an M10 product claim. The next M9
work is real-source spatial calibration/device coexistence and GPU resource
ownership before live pose/capture claims. See the
[PCVR build plan](../plans/SNAILXR_PCVR_BUILD_PLAN.md) and the
[runtime responsibility map](../research/PCVR_RUNTIME_RESPONSIBILITIES.md).
The M9-3 contract is implemented for the user-authorized host prototype in
[RFC-0001](../rfcs/RFC-0001-M9-3-POSE-INJECTION.md). The preparatory observer and
proposed GPU capture boundary are in
[RFC-0002](../rfcs/RFC-0002-M9-4-PROJECTION-CAPTURE.md). Neither selects a Quest
device provider or qualifies full streaming; see
[the exact host prototype scope](../plans/PCVR_HOST_PROTOTYPE.md).
The owner's subsequent three initial provider/capture/encode slices are now
implemented with host/loader/GPU evidence in
[the provider/GPU plan](../plans/PCVR_PROVIDER_GPU_PLAN.md). Quest→PC calibration
is next but remains pending; production resource handoff/encoding and real
Quest-backed device qualification remain open.

## References

- [OpenXR loader and API-layer design](https://registry.khronos.org/OpenXR/specs/1.1/loader.html)
- [OpenXR API-layer specification](https://registry.khronos.org/OpenXR/specs/1.1/html/xrspec.html#api-layers)
- [M9 runtime integration plan](../plans/M9_RUNTIME_INTEGRATION_PLAN.md)
