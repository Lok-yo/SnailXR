# snail-local-ipc

Linux host-only process boundary for SnailXR tracking. It provides a fixed-size
Unix-domain request/reply protocol, a try-lock newest-pose slot, and an
explicit `CLOCK_MONOTONIC` adapter. The request/reply API permits only one
outstanding sample request; it is not a FIFO and does not carry video or GPU
resources.

This Linux adapter depends on portable `snail-core`, `snail-runtime` and
`snail-protocol` values, not OpenXR, and is not used by the Quest Android app.
Neither core nor runtime depends on this crate. It carries two separate opt-in
profiles; neither carries video or native GPU/OpenXR handles.

## Canal C: desktop capture (`capture_ipc`)

UX-10 adds the socket between the privileged `snail-capture` helper and
`snail-server` (ADR-0010). The helper listens on `capture.sock` in the SnailXR
IPC directory (`default_capture_socket()`); the server connects with
`CaptureClient`. Both sides check `SO_PEERCRED`. Messages are 128 bytes over
`SOCK_SEQPACKET`:

| Direction | Message |
|---|---|
| server → helper | `ListOutputs`, `Start { crtc_id, max_fps }`, `Stop` |
| helper → server | `Output` (one per CRTC, with connector name and mode), `OutputsDone` |
| helper → server | `Register` + DMA-BUF fd (`SCM_RIGHTS`): size, DRM fourcc, modifier, offsets/pitches, frame or cursor |
| helper → server | `Unregister`, `Frame` (buffer, vblank time, skipped vblanks, source rect, cursor buffer and position, overlays not included), `Status` |

A buffer is registered once and later frames only name it. The receiver
copies a frame before the compositor's next flip.
`cargo run -p snail-local-ipc --example capture_check` exercises a running
helper.

## Existing synthetic/raw profile

`snail-server` can publish synthetic or explicitly labeled Quest M6 source
samples; the OpenXR layer's worker consumes replies. The synthetic layer
profile deliberately rejects uncalibrated Quest coordinates.

`SXPI` version 1 uses explicit little-endian 60-byte requests and 192-byte replies,
nonzero process epochs, source/session/generation/revision provenance and
explicit invalidation statuses. `invalidate` makes retained state unusable
even when the slot is contended. No unsolicited sends or pose history exist.

Worker code should use `connect_timeout` (bounded nonblocking connect plus
same-UID Linux peer verification) and `request_latest_timeout` (one deadline
for the whole request/reply, including trickled bytes). Legacy synchronous
methods are for callers that supply their own lifetime policy. On framing or
timeout errors, discard the connection. The listener serves finite frames and
supports cancellation between requests; blocking calls never belong in an XR
callback. Native unsafe code is restricted to POSIX clock/connect/peer APIs.

`pose-ipc-lab` tests slow-consumer replacement; `pcvr-lab` tests the actual
layer callbacks against a separate synthetic publisher process. See the
[host prototype](../../docs/plans/PCVR_HOST_PROTOTYPE.md).

## Explicit calibrated-provider profile

`calibration` implements [RFC-0004](../../docs/rfcs/RFC-0004-CALIBRATED-LOCAL-HANDOFF.md):
separate `SXCA` version 1, fixed 64-byte requests and 1,024-byte replies,
little-endian, strict zero-reserved fields. It preserves full raw head and
optional controller pose provenance using the existing bounded tracking v0.4
codec, not a changed LAN protocol. Controller actions are unsupported.

`CalibrationMailbox` holds one newest raw sample and one explicit declared
anchor-pair offer. The consumer supplies its portable target binding and
consumed spatial-revision high-water mark; the publisher owns source identity.
`request_calibration` requires an explicit PC anchor, fresh fully tracked source
and increasing revision. No first-packet alignment or private record serialization
occurs. The provider independently solves/adopts the offer under its own guards.

`CalibrationListener` requires a new socket in a same-user private directory,
checks peer credentials and removes only its own inode. `CalibrationClient`
uses deadline-bounded connect/poll. Connection loss, receiver invalidation and
source/target replacement revoke offers through a lock-independent atomic
serial, including when publication is busy. Consumers discard malformed or
timed-out connections. Observing an invalidation still depends on polling,
I/O and scheduling; there is no instantaneous cross-process revocation claim.

`cargo test -p snail-local-ipc` covers both profiles (18 tests). The own-provider
separate-process proof is `cargo run -p pcvr-lab -- calibration-ipc-check`.
See [CAL-4 evidence and limits](../../docs/plans/CAL4_LOCAL_HANDOFF_RESULTS.md).
