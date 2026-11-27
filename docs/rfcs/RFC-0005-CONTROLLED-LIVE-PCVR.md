# RFC-0005: controlled own-provider live stereo path

Status: owner requested physical alignment and PCVR streaming, 2026-09-30;
initial implementation in progress. This is a controlled lab application, not
general-game/runtime conformance or M8/M9/M10 qualification.

Latest owner instruction (2026-10-01): Quest connected by ADB; continue the
controlled streaming/alignment integration. Build 37 implements explicit stereo
negotiation, 640×360 native startup, exact decoded-lease metadata and separate
eye projection. Initial clock failures and subsequent BT601 startup/BT709 live
format mismatches are retained. Build 39 diagnosed the exact keys; Build 40
corrects the fixture's explicit color VUI without relaxing Vulkan validation.
Its first remote SBS projection and ADB PC-scene capture passed, but only six
frames sent complete in the finite run. Continuous streaming, physical
approval and general-game/provider qualification remain open. See
[dated Quest follow-up](../plans/CAL5_QUEST_STEREO_RESULTS.md). The 2026-09-30
PC-only/mono-client status remains historical evidence.

## Scope and ownership

Use SnailXR's own Rust/OpenXR application/provider, not Monado/WiVRn. Keep the
existing M6 receiver/clock mapper, CAL-4 explicit local control, Vulkan owned
capture, hardware VAAPI and Quest AVC decoder. The first live composition shares
a PC process between the controlled app and server worker; GPU objects remain
in the app/adapter and only bounded portable encoded frames cross to the server.
Cross-process GPU leases and arbitrary loader-launched games remain separate.

In the implemented same-process lab, the app owner applies the CAL-4 mailbox
reply outside XR callbacks with an exclusive `RemoteInputClaim`. Do not start
the separate-process `CalibrationWorker` concurrently in this composition.
That worker and SXCA socket profile retain their separate CAL-4 host proof;
the live private service is available but has no socket consumer in this lab.

The codec worker owns a bounded `CaptureConsumer` that does not hold the global
provider callback state during pixel mapping/allocation. The app must join it
before destroying its borrowed graphics device. Pool contention causes resource
rejection/capture drop, never a waiting XR callback. This separation was required
after an initial repeated run exposed a native-state contention failure.

Core/protocol/timing/runtime gain no sockets, SDK or codec dependency. The server
must not depend on OpenXR/Vulkan. No major external crate is needed: reuse ash,
libc, the installed GLSL compiler and FFmpeg. No software encoder fallback.

## Explicit head-reference alignment

Only an operator command may define the current fresh tracked head as a PC
reference position and heading. Default laboratory reference is head origin
`[0,0,0]`, forward `-Z`; it is not a floor/height/gravity measurement. Preserve
head pitch/roll, remove yaw with an up-preserving transform, reject vertical
heading degeneracy, and select both anchors atomically from one source sample.
Source/target replacement/recenter still requires explicit new control/revision.
Never weaken the existing freshness, uncertainty or correspondence guards.

Installation, declared correspondence and physical approval are separate:
the user must later confirm visual direction, translation/parallax and recovery.
No unavailable/inferred input becomes a synthetic tracked head.

## Live encoded boundary and timing

One newest raw pose remains in CAL-4; at most one stereo capture, one encoder
input credit and one completed encoded frame exist in the new live path.
An encoder must finish/drain a credit before accepting another. Busy work is
dropped, not queued. XR callbacks perform no process/pipe/network I/O.

Each frame keeps the provider-assigned FrameId, capture PC CLOCK_MONOTONIC time
and the exact raw tracking sample used by the location/render query. Snapshot
provenance must be captured under the same native lock as the view result, not
read from a newer packet after rendering. The server maps/syncs live tracking
against the same absolute host clock; legacy process-relative replay clocks
must not be compared numerically with this native clock.

AVC is initially all-IDR, SPS/PPS plus AUD, no B frames, bounded to 64 KiB per
access unit. Hardware encoding is persistent and explicit. An internal
length-framed FFmpeg pipe avoids waiting for the next AUD to identify a frame;
RIFF/AVI chunks are only private process framing, never a LAN container. Bound
headers/diagnostics/input/output/deadlines and reject malformed or unsolicited
output. Preserve credit identity; no frame IDs invented in the encoder/network.

Send only a frame for the active source session/generation with adequate mapped
Quest deadline slack; discard old encoded work instead of attaching a newer
tracking target. UDP remains <=1,200 bytes with no retry FIFO. Present timestamps
stay Quest-authored. Measured failures are not permission to invent future
targets or increase the 2 ms mapping-uncertainty policy.

Local spatial revisions also stay with pixels/codec credits. Only a newly
accepted explicit control activates a source revision; manual revocation and
replacement reject old encoded work, including checks between fragments. The
revision is local control, not a new wire clock/reference generation.

A mapped observation center slightly later than receipt, within mapping
uncertainty, preserves its unchanged mapping but has **no nonnegative transit
diagnostic**. Count it separately; do not clamp it to zero, rewrite timestamps,
invalidate the spatial correspondence solely for that diagnostic, or accept
centers beyond uncertainty. Runtime freshness/uncertainty limits still apply.

CAL-5 operator `s` may format a bounded latest-input snapshot outside callbacks
to explain uncertainty, freshness and tracked-state rejection. This snapshot
does not reserve an anchor; explicit `c` still selects/validates under the
mailbox lock. After the first live Quest uncertainty failures, an experimental
500 µs RTT slack was withdrawn: rejected probes starved the accepted-only
history and the mapping expired. Preserve that failed evidence.

The current finite lab instead reduces the server receive wait from 1 ms to
250 µs. Leave the original estimator, four-sample minimum, 2 ms RTT slack,
mapping lifetime and 2 ms calibration guard unchanged. Higher wakeup/CPU cost,
mapping under load and recovery remain qualification work; this is not a
production networking optimization or a permission to enlarge deadlines.

## Stereo laboratory profile

Existing protocol v0.4 already supports side-by-side layout. Add an explicit
AVC SBS 640x360, 30 Hz maximum lab profile (two 320x360 eyes). Preserve mono M8
320x180 behavior. Quest must negotiate/validate this profile, correlate its
metadata with each decoded native lease and blit only that eye's half.

Both app and client use the declared provider lab FOV +/-0.7 rad and 64 mm eye
separation for this profile. Submit projection poses from the **rendered raw
Quest head pose**, not a newer head pose, so image provenance is not discarded.
These nominal values are not measured Quest optics/IPD. Per-device view/FOV
negotiation and controller actions remain open before general PCVR approval.

Render an actual pose-dependent 3D calibration scene into provider-owned images
using Vulkan, then capture/convert/encode/send those pixels. Existing GPU copies,
readback, CPU BT709 NV12 and hardware upload remain explicit; not zero-copy.
The decoder retains its native/fence/return ownership and bounded slots.

The controlled color contract is BT709 matrix/primaries/transfer, limited
range, declared in both actual hardware SPS VUI and the separate synthetic
startup fixture. Startup prepares one immutable conversion from the **queried**
native buffer. Live admission still requires its exact format, external format,
features, components, model, range and chroma offsets; no decoder/driver override
or fallback to a guessed matrix is allowed. Build 39 observed only model 3
(BT601) vs. 2 (BT709) differing. Build 40 fixes the source fixture metadata,
not the comparison. Genuine format changes still fail closed; a broader
renegotiation/prepared-program lifecycle needs a separate design outside XR
callbacks. Bounded FFprobe verifies the first actual lab encoder IDR's VUI.

## Gates

### 2026-10-01 continuity experiment (physical work deferred)

The owner now prioritizes continuous streaming and defers physical alignment.
Keep the explicit laboratory head reference; do not interpret it as approval.
PC stage diagnostics use bounded 512-entry signed histories outside callbacks.
The initial measurement had 7.83 ms median target lead **before** rendering,
less than the unchanged 8 ms send reserve plus original mapping uncertainty.
After single-pass integer NV12 staging, measured render-to-encoded p95 was
5.131 ms in the retained window; median staging fell from 1.587 to 0.434 ms.
These are successive runs, not a controlled network A/B experiment.

The controlled app may wait at most 12 ms, polling its existing latest-input
mailbox with positive 250 µs sleeps, for a genuinely fresh sample. It holds no
acquired swapchain image during this wait. Require the unchanged calibration
policy and target lead exceeding original uncertainty + 8 ms send reserve +
5.2 ms experimental capture/encode allowance. Recheck the exact located sample
before rendering. Timeout means an empty frame, not a delayed queue. Start-to-
start rendering stays capped at 30 Hz. This changes only laboratory capture
scheduling, not provider timing, Quest prediction or wire metadata. Exceptional
pipeline costs still cause the existing downstream deadline drop.

The worker may finish its one owned capture/credit at shutdown with the existing
200 ms capture and 2 s codec limits, discarding output after source stop. Join it
before GPU destruction. Positive 250 µs polling reduces the measured deliberate
worker sleep; CPU/wakeup costs remain to be measured. No additional queue.

On Quest, a second zero-wait native/GPU poll after xrWaitFrame can observe work
completed during pacing. Recompute retirement capacity and retain exact keys,
native leases and fences. Debug-only Activity.finish() via an explicit intent
provides a cleanup-report test without force-stopping the process. Neither change
is evidence of sustained delivery until the hardware run records it.

1. Pure reference math/explicit control tests, partial validity and revocation.
2. Bounded persistent encoder framing/credit/deadline tests; real VAAPI output
   and source FrameId preservation in a finite hardware check.
3. Source/live packetizer tests: identity, timing domains, generation/session,
   expiry, overload and unchanged replay profiles; no native GPU in host tests.
4. Own-provider GPU scene and exact rendered-pose provenance; stereo/crop tests.
5. Quest build, bounded real source/session/decode run and graceful cleanup.
6. User-present physical reference, visible stereo/head motion/parallax and
   explicit recovery. Keep all unexecuted/failed gates marked not approved.

## Primary framing references

- [AVI/RIFF chunk sizes and compressed-video stream chunks](https://learn.microsoft.com/en-us/windows/win32/directshow/avi-riff-file-reference)
- [FFmpeg muxer documentation](https://ffmpeg.org/ffmpeg-formats.html)
- [OpenXR projection-view pose/FOV contract](https://registry.khronos.org/OpenXR/specs/1.1/man/html/XrCompositionLayerProjectionView.html)
