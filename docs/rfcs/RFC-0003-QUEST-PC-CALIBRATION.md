# RFC-0003: explicit Quest ↔ PC spatial calibration

Status: initial portable/in-process implementation; physical alignment and
real Quest provider activation are not qualified. This RFC changes no network
or local-IPC wire format. The subsequent separate
[RFC-0004](RFC-0004-CALIBRATED-LOCAL-HANDOFF.md) adds a new opt-in local profile
with a host-only separate-process proof, not physical calibration approval.

## Boundary

`snail-runtime` owns a portable, fixed-size rigid transform and calibration
record. An explicit corresponding pair of head poses determines
`T_app_from_quest = T_app_anchor * inverse(T_quest_anchor)`. This is a declared
coordinate alignment, not evidence that two physical reference frames match.
No first-packet auto-calibration, scale fitting, floor inference, or runtime SDK
handle is allowed at this boundary.

Bind the record to the publisher epoch, network session, logical Quest space
and reference-space generation, plus the PC app-space epoch, logical ID and
generation. Clock-mapping revision and spatial revision are independent: an
ordinary newer clock estimate must not change a rigid spatial transform.
Require finite poses, bounded sample age, uncertainty and display-time skew.
Recenter, publisher/session replacement, or target-space replacement revokes
the record. Reinstallation requires a strictly newer spatial revision.

Raw `RuntimeTracking.source`, including headset times and coordinates, remains
unchanged. Calibrated poses occupy a separate result with both space bindings.
Transform head and controller positions, orientations and valid velocities;
do not promote inferred/invalid components to tracked ones.

## Initial consumers

The standalone SnailXR OpenXR provider gains an explicit in-process Rust
installation/handoff interface and one newest-only slot. Its native handles
remain inside the adapter; it supplies logical app-space bindings. XR location
callbacks do no socket/file I/O and never wait for tracking. A prebound
session-scoped atomic revocation capability lets
the producer invalidate it even while XR state is contended. A previous session's
capability cannot invalidate a replacement session. After selecting
calibrated input, unavailable remote data returns empty validity flags, not a
synthetic tracked head. Default synthetic lab mode remains unchanged.

The generic solver is fully rigid. The own provider's initial Quest LOCAL →
translation-only app LOCAL profile separately requires an up-preserving
transform; calibration cannot tilt the world to cancel head pitch/roll.

The server gains a finite observation diagnostic for mapped Quest tracking.
It can report anchor candidates while the operator is absent, but must not
activate or approve calibration. The API layer's `synthetic-v1` profile stays
synthetic-only. Cross-process calibrated-pose transport and persistence need a
separate versioned contract, not relabeling raw `QuestM6` as synthetic poses.
That initial local contract is now implemented by RFC-0004; persistence and
live calibrated Quest/physical gates remain open.

## Gates

1. Pure math and binding/freshness/revocation tests.
2. Controlled headless own-provider ABI: rotated stereo and VIEW/LOCAL spaces,
   stale input, explicit rebind and target destruction, without another runtime.
3. Optional finite Quest → server observation (not physical calibration).
4. Pending operator gate: declared reference pose, alignment verification,
   real recenter/rebind, suspension and PC/session restart.

OpenXR spaces express a pose relative to the requested base space; eye offsets
must rotate with the head rather than remain on the base-space X axis.
See [Khronos space definitions](https://github.com/KhronosGroup/OpenXR-Docs/blob/main/specification/sources/chapters/spaces.adoc).
