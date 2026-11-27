# ADR-0004 — M7 synthetic video boundary

- Status: Accepted; M7-0 validated on Quest 3S
- Date: 2026-09-07
- Scope: deterministic Quest video-path validation without a production codec

## Context

M4 proved bounded packetization, assembly, feedback, loss accounting, and
pacing in a laboratory. M5/M6 proved the real Quest OpenXR/Vulkan lifecycle and
tracking transport. Joining them directly would risk moving lab policy into
production, creating another queue/thread, or designing MediaCodec ownership
before observing it.

M7 needs a visible end-to-end frame identity but M8, not M7, owns hardware
decoding. The existing protocol already reserves `CodecId::SYNTHETIC_LAB` and
repeats stream, revision, identity, timing, dependency, and fragment placement
metadata in every video packet.

## Decision

M7 uses `SYNTHETIC_LAB` only. The PC sends deterministic opaque bytes and
metadata; Quest validates and assembles them, then derives a fixed visual plan
from the accepted metadata. This is a test codec, not a claim that production
video can be reconstructed without decoding.

The PC generator/packetizer stays in `snail-server`. Quest reception and
bounded assembly stay in `snail-quest`. Vulkan/OpenXR presentation stays in
`snail-openxr-client`. Protocol and transport retain their current independent
roles. M4 lab code is evidence and test reference, not a dependency of either
application.

Quest retains at most two incomplete frames/128 KiB plus one complete
presentation descriptor. A newer complete timely frame replaces an older one.
The OpenXR thread never waits for the worker; the worker never waits for the
OpenXR thread. Stream/session/lifecycle changes release all retained M7 state.
Video loss is observed and reported, not retransmitted automatically.

M7-0 first validates a locally driven, allocation-free pattern inside the real
swapchain. Network integration follows only after that boundary is proven.
The pattern is high contrast and carries moving, frame-ID, and timestamp
markers. `FrameId` is allocated once at the PC starting in M7-1 and is never
renumbered on Quest.

## Consequences

- M7 can separate presentation defects from transport/assembly defects.
- No MediaCodec, shader compiler, texture-upload pipeline, runtime backend, or
  new external dependency is needed.
- The synthetic path cannot prove codec quality, decoder buffering, production
  zero-copy, motion-to-photon latency, or PCVR correctness.
- App-local assembly duplicates a small part of the lab behavior temporarily.
  A shared media boundary is considered only after M8 defines actual decoder
  admission, completion, surface lease, and release/reset contracts.
- Vulkan native handles, fences, and swapchain images remain private to the
  Android/OpenXR adapter.

## Validation

The complete validation order, failure injection, queue inventory, timing
claims, and stop conditions are defined in
[`M7_SYNTHETIC_VIDEO_PLAN.md`](../plans/M7_SYNTHETIC_VIDEO_PLAN.md).
