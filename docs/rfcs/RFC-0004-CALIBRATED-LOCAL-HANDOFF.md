# RFC-0004: explicit calibrated-provider local handoff

Status: initial CAL-4 host implementation and separate-process own-provider
proof passed, 2026-09-30. This is a separate opt-in profile, not a change to
pose IPC v1, network v0.4 or physical calibration approval.

## Ownership and flow

The Linux `snail-local-ipc::calibration` adapter owns fixed frames, a single
newest raw tracking slot and one explicit calibration offer. It depends on
portable `snail-runtime` values and reuses the bounded v0.4 tracking codec;
runtime/core acquire no OS or SDK dependency. The existing synthetic/raw IPC
and API-layer admission are unchanged.

The server serves one provider connection at a time in a dedicated bounded
worker. The provider supplies its own target epoch/logical LOCAL space/generation
in each poll; source publisher epoch/session/space/generation come from the
server. A composition root must explicitly request a correspondence with a
PC `AppAnchor` and increasing spatial revision. The server captures and
checks a fresh fully tracked source anchor; no first-packet auto-alignment,
cached diagnostic anchor, persistence or native handle serialization occurs.

An offer sends the declared pair, not a serialization of the private
`CalibrationRecord`. The provider rechecks/solves it at receipt, enforces its
up-preserving profile and installs it for the exact negotiated native target.
Raw source observations/pose/target times and PC receipt/mapped times, mapping
revision/uncertainty, validity, velocities and both optional controllers are
preserved. This profile carries controller poses, not controller actions;
nonzero button/trigger/grip/thumbstick fields are rejected. Ordinary samples
are distinct from control and are never relabeled.

## Bounded wire and lifecycle

The separate magic is `SXCA`, profile version 1. Requests are 64 bytes and
responses 1,024 bytes, little-endian, zero-reserved padding. Each request has
one complete deadline-bounded reply; partial/malformed frames close the stream.
Polling carries target binding and consumed spatial revision (a high-water
mark, not a claim that installation succeeded). A new offer must exceed that
mark. No sample/control FIFO, catch-up burst or unbounded message is allowed.

The socket must be new inside a same-user owner-only directory; both peers
check Linux credentials. Cleanup removes only the socket inode that was bound.
These controls limit accidental/local cross-user access, not malicious code
running as the same user or the unauthenticated M6 LAN protocol.

An atomic mailbox invalidation revision survives contended publication. Target
replacement, source identity change, receiver clear and connection loss clear
offers; explicit fresh reinstallation is required. The provider prebinds its
session revocation capability and notifies it on invalidation/disconnect before
using a new reply. XR callbacks still do no socket I/O, join or sleep. Starting
this explicit consumer selects remote input immediately, so missing initial
calibration/data yields empty validity rather than a synthetic tracked head.
Only one consumer owns a provider session. Each start gets a distinct claim;
stopping an old worker cannot release or invalidate its replacement. A destroyed
target ends its consumer; a new target requires a new explicit consumer/control.
Target ownership is checked even during failed reconnect and busy replies;
termination must not depend on the publisher sending usable data.

Cross-process invalidation is observed by the worker, not instantaneously:
poll/I/O/scheduler delay remains, while callback freshness guards fail closed.
Bounded connect/exchange timeouts, one worker and newest-only `Busy` retries
do not promise a hard real-time scheduler. Shutdown cancels/unparks and joins
on the owning control path, never in XR frame callbacks.

## Qualification

Host tests must exercise strict framing/version/reserved bytes, full tracking
provenance, deadline/truncation handling, newest-only replacement, explicit
control/revision acknowledgement, lock-independent invalidation, source/target
replacement and replay rejection. A separate-process declared fixture must
reach the real own-provider locate callbacks and lose validity after publisher
death without synthetic fallback. Declared fixtures are not physical Quest
calibration, optics, controller actions, a loader/game integration or PCVR video.

These initial host checks passed, including ten fresh-process repetitions of
`pcvr-lab calibration-ipc-check`, all 268 workspace tests and warnings-denied
workspace/all-targets/all-features Clippy. The direct command also passed with
real private Unix sockets. [The CAL-4 results](../plans/CAL4_LOCAL_HANDOFF_RESULTS.md)
record the commands, boundaries and remaining gates. The bounded-I/O tests
use scheduling tolerance; these are not measured latency guarantees.

`m9-calibration-ipc` publishes raw receiver-validated input only. A composition
root must invoke explicit correspondence control; an operator-facing command
has not been implemented. `CalibrationWorker::start` is an explicit Rust
control API in the controlled own-provider application. The runtime manifest
does not start it automatically for arbitrary loader-launched games.

CAL-5 operator alignment/recenter/restart/suspend and the CAL-3 graceful Quest
exit follow-up remain hardware gates. Real game/runtime startup and persistent
GPU-resource/encoder/server handoff remain later work.
