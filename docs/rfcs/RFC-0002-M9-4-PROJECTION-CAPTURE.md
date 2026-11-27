# RFC-0002 — M9-4 projection capture and ownership

- Status: API-layer metadata observer host-tested; separate own-provider
  bounded Vulkan capture/finite VAAPI encode locally tested. Foreign-runtime
  interception and cross-process resource handoff remain proposed/unqualified.
- Date: updated 2026-09-30
- Scope: first Linux OpenXR Vulkan stereo application; projection images only.
- Related: [ADR-0007](../decisions/ADR-0007-M9-OPENXR-API-LAYER.md),
  [host prototype](../plans/PCVR_HOST_PROTOTYPE.md),
  [build plan](../plans/SNAILXR_PCVR_BUILD_PLAN.md).

## Implemented preparatory boundary

The Rust API layer observes exact successful `xrEndFrame` submissions without
modifying arguments/result. It scans at most 16 layer pointers, accepts one
plain two-view projection, validates finite poses, ordinary FOV and nonnegative
positive crops, and copies inline metadata into one try-lock newest slot.
No extension pointers are retained or chains followed. Multiple projections,
unsupported chains/layouts and overflowed rectangles are rejected for our
observation only; native rendering is untouched. Crop-vs-image dimensions are
not validated until swapchain metadata exists.

Recorded handle IDs are diagnostic values, not resources. There is no image
index, GPU lease, capture timestamp or captured `FrameId`; the diagnostic
`submission_id` must not become a transport frame identity by accident. A busy
slot drops the observation; it must never become an encoder input queue.

Khronos describes the projection's views/subimages in
[XrCompositionLayerProjection](https://registry.khronos.org/OpenXR/specs/1.1/man/html/XrCompositionLayerProjection.html).
The submission is app content, not the runtime's final composited image.

## Implemented independent own-provider route

[ADR-0008](../decisions/ADR-0008-PCVR-PROVIDER-CAPTURE-ENCODE.md) approves a narrow
experimental SnailXR runtime/provider, not an external runtime hook. It owns
the synthetic HMD/session and native Vulkan images; therefore copying its own
released images at `xrEndFrame` occurs under **runtime ownership**. This is not
permission for the API layer to read a foreign runtime's saved released image.
The API-layer observer above has not gained pixel access.

The own-provider profile now implements fixed swapchain/image lifecycle, full
RGBA8 eye copies into exactly two GPU/readback slots, barriers/fences, source
retention and nonblocking paired admission. No free pair drops the whole new
candidate; completed/unconsumed readback is not overwritten. Frame identity
and PC admission time survive finite off-callback CPU NV12 staging and VAAPI
hardware AVC. Arc A750 verifies actual eye pixels, one intentional overload
drop, twelve balanced copy jobs and six decodable real IDRs. This is copied
in-process laboratory output, not zero-copy, a live frame-resource channel,
foreign-runtime capture or complete stream pose/FOV metadata.

See [the implemented scope, bounds and evidence](../plans/PCVR_PROVIDER_GPU_PLAN.md).
The following A/B foreign-runtime design is **still proposed**. C's cross-
process resource/generation/sync/metadata channel is also still open.

## Proposed next implementation slices

### A. Bounded swapchain lifecycle registry

Intercept successful create/destroy, enumerate, acquire, wait and release;
keep fixed-capacity entries per session/swapchain resource generation. Store
dimensions, format, usage, array size, graphics-binding identity and enumerated
image IDs. Track the legal acquired/waited/released image ordering; do not assume
image zero or infer an image index from `xrEndFrame`. First target only plain
PRIMARY_STEREO Vulkan color images. Unknown handles, capacity exhaustion,
protected/unsupported formats or synchronization uncertainty preserve native
calls and skip capture. Tests must include failed/positive native statuses,
multiple acquired images, handle reuse, array and separate-eye crops, and teardown.

### B. Own captured images, never a runtime's released image

`xrEndFrame` receives subimages after their required releases. A saved swapchain
handle does not grant access to pixels after ownership returns to the runtime.
Review [xrReleaseSwapchainImage](https://registry.khronos.org/OpenXR/specs/1.1/man/html/xrReleaseSwapchainImage.html)
and the selected Vulkan graphics-binding synchronization contract before code.

A conservative first design copies an acquired/waited image into a bounded
SnailXR-owned GPU slot before forwarding its release, after app producer work
is properly ordered. Later projection metadata associates that independently
owned copy with the submitted views. This may require copying more than the
eventual crop because submission follows release. The exact queue/barrier/
semaphore rules require a separate verified Vulkan contract; an implicit fence,
CPU wait or runtime-private compositor hook is not a substitute.

If resources or supported synchronization are unavailable, skip capture and
forward the release on time; never hold a runtime image indefinitely to wait
for the server/encoder. Any inserted GPU copy still affects the runtime queue
and must later be measured; nonblocking CPU code alone is not a latency proof.

### C. Fixed lease and frame-resource handoff

Use a small explicit GPU slot cap (the own-provider experiment chooses two eye
slots for one stereo candidate; the foreign-runtime route is not implemented).
Each owned slot carries session/resource generation, captured `FrameId`, source
capture time/domain, view/crop/FOV, format/device identity, producer sync and
consumer return identity. Allocate the `FrameId` once at actual capture, not
replay/submission, and preserve it through encode/network/decode accounting.

One newest completed candidate replaces only an unconsumed candidate. A slot
leased to the encoder cannot be overwritten until the consumer completion is
established. No free slot means explicit frame drop, never queue growth or
callback wait. Session teardown/disconnect must account for every pending/
leased slot and close each owned exported handle exactly once.

The local frame-resource channel is separate from the small pose protocol and
from the network wire format. Native Vulkan objects are not portable values;
cross-process import/export, device matching and sync need explicit FD/handle
ownership rules. The layer owns app OpenXR/Vulkan interception; the server owns
encoder/network policy. Do not add graphics/socket types to core or timing.

## Required evidence before GPU or PCVR claims

- Mocked lifecycle/lease tests for reuse, out-of-order completion, overload,
  consumer timeout, disconnect and destruction; all ownership balances.
- An authorized later GPU-only capture comparison: expected pixel/crop/format,
  graphics queue behavior, no held released images, bounded slot lifetime.
- Measured producer/capture/consumer tails, CPU/GPU overhead and drop reasons.
- Independently selected HMD provider and validated Quest spatial/time mapping.
- A subsequent authorized complete SnailXR PC→Quest stream, not an external
  runtime's scene or synthetic metadata, before M10 is approved.

Zero-copy, overlay/final compositor output, live codecs/resource transfer and
Quest device tests remain outside these host slices. The separate finite
hardware encoder test does not close any live-stream or Quest gate.
