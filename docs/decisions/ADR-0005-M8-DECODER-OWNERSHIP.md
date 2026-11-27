# ADR-0005 — M8 decoder admission and output ownership

- Status: Accepted; finite Quest behavior and bounded Android adapter validated
- Date: 2026-09-11
- Scope: portable decoder contract and Quest MediaCodec adapter boundary

## Context

M7 proved bounded network assembly and synthetic presentation, but its final
4 KiB coalescing buffer is not a production compressed-video contract.
MediaCodec is asynchronous: input availability, queued access units, output
availability, output release, flush, and native surface consumption are
different ownership transitions. A `submit(frame) -> Result<()>` interface
would conceal capacity and could permit hidden buffering or blocking.

The architecture review also requires codec-aware recovery and explicit native
image lifetime before any zero-copy claim. Android, MediaCodec, OpenXR, native
buffer indices, and image handles must not enter `snail-core`,
`snail-protocol`, `snail-timing`, or `snail-transport`.

## Decision

Add the dependency-light `snail-codec` contract crate. A backend:

1. exposes input and output capacities plus current retained counts;
2. returns `WouldBlock` immediately when no input slot is available;
3. lends backend-owned input storage through an opaque generation-bound lease;
4. correlates every asynchronous output with the original runtime-neutral
   frame metadata;
5. requires every output lease to be discarded or released to its configured
   surface exactly once;
6. invalidates all leases on flush/reset and rejects stale tokens;
7. exposes counters for admission pressure, completion, discard, and flush;
8. never owns sockets, packet parsing, OpenXR sequencing, or stream policy.

An explicit nonblocking drain request owns EOS admission. `DrainComplete`
cannot be emitted from an implicit convention on the final ordinary access
unit: the backend may need a codec input slot for the EOS marker, so
`request_drain` reports `WouldBlock` and is counted like other admission.

AVC is the first hardware probe. HEVC remains represented for a later measured
profile. AV1 is deliberately deferred. The Android adapter will own concrete
MediaCodec and Surface/AHardwareBuffer details. A separate interop decision is
required before decoded images enter Vulkan/OpenXR; M8-0 makes no zero-copy
claim.

## Ownership path

```text
bounded network assembler
  -> acquire backend input lease
  -> copy one complete encoded access unit into that lease
  -> submit (backend owns input)
  -> poll output completion
  -> output lease (backend/native consumer still owns image)
  -> discard or release-to-surface exactly once
```

The one assembler-to-codec-input copy is explicit. Retaining arbitrary UDP
buffers until MediaCodec accepts them is rejected because it would couple the
RX pool to hidden decoder availability and threaten tracking/control service.

## Recovery

- Loss of a discardable access unit may be observed and skipped.
- Loss of a reference or decoder failure enters one recovery state and sends a
  coalesced, rate-limited keyframe request using the established M7 control
  path.
- Recovery resumes only on an independently decodable access unit for the
  active stream/configuration generation.
- Flush clears decoder references and invalidates every old input/output lease.
- Transport never parses AVC/HEVC syntax to decide dependency.

## Consequences

The API is more explicit than a synchronous decoder trait, and concrete
backends must maintain generational lease accounting. In return, saturation,
teardown, and resource return are testable without Android. A Surface backend
may still contain driver-private buffering; M8 hardware telemetry must measure
submit-to-output latency and observed outstanding work instead of treating the
portable count as proof of total pipeline depth.

## Acceptance evidence

M8-0 host tests showed fixed input capacity, observable nonblocking
rejection, frame correlation through asynchronous completion, exact one-time
release, complete flush accounting, and rejection of stale leases. Build 12
validated 8/8 decode, four bounded retained outputs, flush invalidation, 8/8
recovery, EOS, and clean application teardown. Build 14 moved that behavior
behind `VideoDecoderBackend` with fixed input/output/correlation capacities,
completed explicit drain, flushed exactly one retained input and output,
rejected their stale leases, and stopped with zero retained resources. Native
image ownership continues in ADR-0006.
