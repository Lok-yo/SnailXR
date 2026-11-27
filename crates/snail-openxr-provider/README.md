# snail-openxr-provider

Experimental SnailXR-owned OpenXR runtime/provider for a controlled Linux host
application. Default input is synthetic; explicit calibrated input and a
bounded host-local consumer now pass own-provider ABI tests. This is not Monado/WiVRn integration,
a conformant general-purpose runtime, or a connected real Quest device bridge.
It owns its system/session, finite lifecycle state and Vulkan swapchain resources.

The profile intentionally omits controller actions, qualified real headset
input, physical calibration, compositor/overlay behavior and broad game compatibility. Native
OpenXR types and Vulkan objects remain in this adapter. Unsupported functions
or layouts fail explicitly; synthetic poses are never advertised as Quest data.

The local manifest is opt-in for an explicit process launch only. No installer,
global runtime switch, active-runtime symlink update, or external runtime copy
is performed. Host laboratory tests call the provider's own negotiation ABI;
the explicit `loader-check` also loads its cdylib through Khronos's loader.

Caps: one instance/session, eight spaces, two compatible RGBA8 swapchains,
three images each, sixteen events, two capture slots for one stereo candidate.
Runtime ownership after release permits copying its own images in `xrEndFrame`;
this does not permit reading images released to another runtime. Fences retain
source owners, admission is stereo-paired and full capacity drops the new frame.
No CPU readback or encoder is run inside frame callbacks. Native graphics
initialization/teardown may wait; GPU hang/latency qualification remains open.

The controlled live profile uses `RemoteInputClaim` on its app owner, applying
CAL-4 mailbox input outside callbacks rather than concurrently running the
socket worker against rendering state. `last_view_tracking` keeps the exact
raw/calibrated sample used by a successful LOCAL query, not a later pose.
An explicitly owned `CaptureConsumer` detaches bounded readback from callback
state; the app must join/drop it before destroying the borrowed Vulkan context.
Callback pool contention is a resource rejection/drop, not a wait. These are
native same-process lab APIs, not portable/wire GPU handles or loader/game
qualification. See [CAL-5 PC results](../../docs/plans/CAL5_PC_LIVE_RESULTS.md).
The exercised profile uses one XR application thread, LOCAL/VIEW translation
offsets and full-eye plain stereo projection only, not general OpenXR support.

```sh
cargo build -p snail-openxr-provider -p pcvr-lab
cargo run -p pcvr-lab -- provider-check
cargo run -p pcvr-lab -- calibration-check
cargo run -p pcvr-lab -- calibration-ipc-check
cargo run -p pcvr-lab -- loader-check
```

The manifest references `target/debug/libsnail_openxr_provider.so` relative to
its own directory. Never register it as the global active runtime from these
lab commands. See [the exact scope/evidence](../../docs/plans/PCVR_PROVIDER_GPU_PLAN.md).

## Calibrated input boundary

`app_space_binding` maps live session/LOCAL handles to an adapter-minted random
session epoch and monotonic logical space ID, not a serialized native handle.
`install_calibration` requires an explicitly solved portable record bound to
that exact space. `submit_calibrated_tracking` uses a newest-only portable
slot and nonblocking state lock. `calibration_status` exposes admission state.
An owning control worker obtains `calibration_revocation_handle` once before
starting; its session-scoped signal invalidates input without acquiring XR
state, so contention cannot lose a disconnect/lost-mapping notification. Old
handles cannot invalidate a new session. Callbacks drain the atomic revision
before using poses; revision exhaustion disables input without wrapping.
`revoke_calibration` is only a try-only convenience call: contention is an
error, not a successful invalidation. Use the prebound signal for lifecycle
notifications that must survive contention.

This initial Quest LOCAL → translation-only app LOCAL profile requires a
gravity/up-preserving calibration (yaw plus translation); it rejects a record
that tilts the world to cancel head pitch/roll. Generic portable rigid math
still supports full rotation for explicitly compatible coordinate frames.

After installing calibrated input, stale/invalid/revoked data returns empty
XR validity flags; it never silently becomes a synthetic tracked head.
Valid inferred components stay inferred. LOCAL/VIEW queries compose full head
rotation, base transforms, translation offsets and the nominal eye separation.
Destroying the bound space or stopping the session revokes the record. This
provider has no native LOCAL recenter implementation; Quest generation changes
revoke input and require explicit fresh rebind. Nominal IPD/FOV remain lab
values, not measured Quest optics. No sockets or calibration files are accessed
in XR location callbacks. The Rust input interface is not an exported OpenXR
extension; the existing API layer stays synthetic-only.

## Explicit local input worker

`CalibrationWorker::start(session, target, config)` selects calibrated remote
input immediately, negotiates the native target's portable binding over the
separate `SXCA` profile and rechecks explicit correspondence offers before
installation. Before a valid offer/sample, view/location flags are empty, not
synthetic. Socket connect/poll/serialization and stop/join stay on the owning
control/worker paths, never in XR callbacks. The worker keeps only the newest
eligible pose and notifies the prebound atomic revocation signal before trying
the XR state lock after connection/source invalidation.

There is one consumer per session. Target destruction terminates it; replacement
requires an explicit new worker and control. An old worker's stop cannot revoke
or release a replacement worker's claim. Target checks also run during reconnect
and busy replies; an unreachable publisher cannot retain a destroyed target's
claim. Fixed reports count connection/control,
admission and revocation events; they do not measure physical tracking latency.

This is an explicit Rust API for a controlled application sharing this provider's
state. The manifest does not automatically start a network worker for games;
a separately loaded cdylib cannot share an independently linked rlib's state.
The ten-repeat headless IPC proof uses declared host fixtures, not a real Quest,
loader/game worker activation, physical alignment or PCVR video. Nominal optics
and unsupported controller actions remain unchanged.

See [CAL-4 results](../../docs/plans/CAL4_LOCAL_HANDOFF_RESULTS.md) and
[the versioned contract](../../docs/rfcs/RFC-0004-CALIBRATED-LOCAL-HANDOFF.md).

See [calibration scope/gates](../../docs/plans/QUEST_PC_CALIBRATION_PLAN.md).
