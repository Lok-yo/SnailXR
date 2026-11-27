# snail-core

Shared identifiers, time values, poses, and immutable frame metadata belong here. This is the lowest-level library boundary; it must remain independent of runtime SDKs, platform APIs, networking, and telemetry exporters.

M1 plus the M6 tracking boundary provide these dependency-free base values:

- `FrameId`, `SessionId`, and `ControllerId`;
- `TimestampNs` and `DurationNs`;
- explicit `ClockDomain` values for PC and headset monotonic clocks;
- a runtime-neutral `Pose` with documented units and coordinate convention;
- `PoseSample`, independent per-component tracking validity, and a nonzero
  `ReferenceSpaceGeneration` for runtime adapters;
- a fixed-size `TrackingSnapshot` with head and at most two primary-controller
  poses, before protocol sequence or delivery policy is applied;
- validated numeric `Capabilities` and `StreamConfiguration` values.

`TimestampNs` values from different clock domains cannot be ordered or
subtracted. `snail-timing` performs explicit cross-domain conversion. Stream
capability checks cover only numeric limits;
codec, stereo layout, image format, and discrete mode negotiation are deferred
to later milestones.

This crate has no dependencies. It contains no SteamVR, OpenXR, Android,
networking, codec, telemetry-export, or wall-clock implementation.

From the workspace root, check this package with:

```sh
cargo check -p snail-core
cargo test -p snail-core
```
