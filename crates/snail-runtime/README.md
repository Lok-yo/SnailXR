# snail-runtime

Portable PC runtime tracking input lives here. `RuntimeTracking` preserves the
original headset tracking snapshot and the mapped PC times, with mapping
revision and uncertainty. `TrackingSink` admits a sample immediately or reports
`Busy`/`Unavailable`; it must never wait on a compositor or frame callback.
`clear_tracking` invalidates poses when the network session or spatial
generation ends. `MockRuntime` is the SDK-free reference implementation.

The server composes the receiver with a sink; this does not make it the owner
of an application's OpenXR calls. Native adapters own their SDK state and
depend on this crate, never the reverse. Local pose IPC and the experimental
own provider are separate adapters. Frame capture and GPU-resource ownership
remain separate contracts. This crate depends only on `snail-core`; it has no
SteamVR/OpenXR SDK, socket, codec, OS-clock, or Android dependency.

## Explicit Quest ↔ PC calibration

`CalibrationRecord::solve` consumes a fresh, fully tracked Quest head and an
explicit caller-declared corresponding `AppAnchor`. It solves a rigid
rotation/translation, not scale, floor height or physical approval. Source
publisher epoch/session/logical space/generation and target app-space
epoch/logical ID/generation are immutable bindings. No native handles are
portable IDs; no first-packet automatic calibration is provided.

`CalibrationSlot` retains one transform and one newest calibrated sample.
It preserves raw `RuntimeTracking` separately, rotates valid velocities, and
preserves component validity/prediction. Malformed valid controller components
drop that controller; absent/invalid components are not promoted to tracked.
Source or target identity changes revoke calibration; reinstallation requires
a strictly newer spatial revision. Clock revisions can increase independently.
Stale, uncertain, future or display-mismatched data cannot be consumed.

The caller supplies PC timestamps and owns lifecycle notifications. Expiry of
a sample clears it; a disconnect/lost mapping must explicitly call `revoke`.
Default guards are 50 ms sample age, 2 ms mapping uncertainty, 2 ms future
observation, 30 ms display skew/future evaluation horizon and 20 ms anchor correspondence skew. These
are admission limits, not measured latency guarantees. No pose extrapolation,
persistence or calibration wire format is included.
See [the calibration runbook](../../docs/plans/QUEST_PC_CALIBRATION_PLAN.md).

## Dynamic render-target contract (`drs`)

`DynamicRenderTargetSink`, `RenderTargetGeometry`, and `RenderTimingFeedback`
decouple PCVR frame timing feedback and dynamic per-eye resolution updates
from any OpenVR or Vulkan symbol inside `snail-runtime`. Native adapters
(`snail-vrclient`) and host GPU loops (`snail-server`) exchange these values
over `snail-local-ipc` while keeping Quest's encoded stream canvas independent.

From the workspace root, check this package with:

```sh
cargo check -p snail-runtime
cargo test -p snail-runtime
```
