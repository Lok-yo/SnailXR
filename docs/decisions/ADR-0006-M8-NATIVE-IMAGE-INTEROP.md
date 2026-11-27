# ADR-0006 — M8 native decoded-image ownership

- Status: Accepted and validated for observed Quest behavior; conditional
  acquire-fence import remains unexercised
- Date: 2026-09-12
- Scope: Quest MediaCodec output to Vulkan/OpenXR boundary

## Context

The portable decoder contract ends at an output lease. Quest presentation must
turn MediaCodec surface output into an image that Vulkan can consume without
letting Android handles leak into `snail-codec` or portable OpenXR sequencing.
The path also needs an explicit capacity, synchronization, and release order;
otherwise a nominal zero-copy implementation can conceal driver queues, reuse
an image while the GPU still reads it, or retain decoder surfaces indefinitely.

Build 16 proved that the Quest 3S can send the finite AVC fixture through this
native ownership edge:

```text
MediaCodec output index
  -> release(render=true)
  -> AImageReader Surface (PRIVATE, GPU sampled, maxImages=3)
  -> acquireLatestImageAsync
  -> AImage + optional acquire fence
  -> borrowed AHardwareBuffer
```

The returned hardware allocation is vendor-private. A logical 320x180 image
was backed by a 320x192 allocation with stride 384 and format `0x7fa30c06`.
Consequently, neither visible dimensions nor CPU YUV layout may be inferred
from allocation dimensions, stride, or the format integer. The raw dataspace
258 is not assigned by the public API 34 NDK `ADataSpace` enumeration and must
not be relabeled as a standard/range by guesswork.

The device inventory reports an Adreno 740 and exposes the Vulkan Android
hardware-buffer external-memory, sampler YCbCr conversion, foreign queue
family, and KHR external memory/semaphore/fence FD extensions. These are
necessary building blocks, not evidence that the observed opaque format has
the required import or sampling features.

## Decision

The Quest adapter will own an `AImageReader` with `AIMAGE_FORMAT_PRIVATE`,
`AHARDWAREBUFFER_USAGE_GPU_SAMPLED_IMAGE`, and a fixed three-image acquisition
bound. It uses latest-image semantics for realtime presentation; dropping an
older queued image is preferable to increasing motion-to-photon latency.

For every acquired image, the adapter must:

1. keep the `AImage` live while using the borrowed `AHardwareBuffer`;
2. query the actual Vulkan Android hardware-buffer format properties rather
   than map the vendor format integer itself;
3. import with Android external memory and use sampler YCbCr conversion when
   the returned external-format properties require it;
4. make the acquire fence, when present, a GPU dependency before sampling;
5. retain the image until the last GPU read has a release sync fence; and
6. return it exactly once with `AImage_deleteAsync(image, release_fence_fd)`.

The acquire-fence FD is not the eventual release fence after GPU access. Build
16 had no acquire fence and did not access pixels, so returning that unchanged
dependency was sufficient only for the metadata probe. Production code must
export the completion of its own GPU read as the release fence.

The initial implementation will retain `AImage` ownership through GPU
completion rather than take an extra long-lived hardware-buffer reference. If
a cache of imported external objects later requires
`AHardwareBuffer_acquire`, it must also install the image-reader buffer-removed
listener and balance every extra reference explicitly.

## Fallback

If the device cannot sample the imported external format with the required
features, a bounded GPU conversion/copy into a SnailXR-owned Vulkan image is
allowed. That path must identify the conversion, count one copy per converted
frame, time it, and release the source image only after the copy completes. A
CPU plane copy is not the default fallback for `PRIVATE` images and must not be
introduced into the OpenXR frame thread.

## Boundaries

- Android reader/image/buffer handles remain inside the Quest platform
  adapter.
- Vulkan imports and synchronization remain inside the Quest renderer
  integration.
- `snail-codec` continues to expose runtime-neutral leases and counters only.
- The OpenXR sequencing API receives a runtime-neutral ready/reuse/fallback
  selection; it does not own MediaCodec or `AImageReader` state.
- Network arrival never waits for image or GPU availability.

## Consequences

The three-image reader bound is explicit but does not describe MediaCodec's
private internal buffering. Decoder submit-to-output, reader acquisition,
GPU wait, conversion/copy, presentation, and image return therefore require
separate telemetry. Latest-image acquisition can intentionally discard stale
decoded frames and must expose that count.

No zero-copy claim is accepted yet. The label requires a device run proving
external import and sampling with no intermediate image copy, correct
acquire/release synchronization, bounded delayed consumption, and clean
teardown with zero retained images.

## Acceptance evidence

Build 16 acquired and returned one native decoded image, preserved its PTS,
and completed codec/reader teardown before OpenXR startup. Build 17 retained
the image only through the OpenXR-selected Vulkan device query. The driver
returned `VK_FORMAT_UNDEFINED`, external format 506, sampled-image/linear-YCbCr
features, YCbCr 601, narrow range, and midpoint chroma offsets. This selects the
external-format conversion route without guessing from Android dataspace 258.
Build 18 created and bound the external-format image through a dedicated AHB
allocation, selected memory type 1, and created its matching YCbCr conversion,
image view, and sampler. It destroyed those objects before returning the image
and OpenXR subsequently ran and closed cleanly. Build 19 then sampled a center
texel through the driver YCbCr conversion, overwrote a host-visible sentinel,
returned ownership to the foreign queue, and exported the GPU completion as a
release `SYNC_FD` passed to `AImage_deleteAsync`. Its source image had no
acquire fence, so M8-3 remains open until that import branch and bounded
delayed-consumption behavior pass on hardware. Build 20 then retained all three
allowed images, observed the documented rejection of a fourth acquisition,
sampled and returned all three with release fences, and ended with zero
retained leases. No tested frame supplied an acquire fence; the failure-safe
conditional import remains required for future producers. M8-3 is complete for
the observed Quest path without making a production zero-copy claim.
