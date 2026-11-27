# RFC-0001 — M9-3 tracking pose injection

- Status: P2-A/P2-B accepted and implemented. P2-C implemented and host-tested:
  server/local worker wiring, app-enabled time conversion, freshness/lifecycle/
  space gates and all-or-native stereo substitution. P2-D live fixture proof
  and P2-E real-source/provider/calibration gates remain open.
- Date: 2026-09-28; implementation update 2026-09-29
- Scope: one Linux OpenXR Vulkan application; head pose only
- Related: [M9 plan](../plans/M9_RUNTIME_INTEGRATION_PLAN.md),
  [PCVR build plan](../plans/SNAILXR_PCVR_BUILD_PLAN.md),
  [runtime responsibilities](../research/PCVR_RUNTIME_RESPONSIBILITIES.md),
  [ADR-0007](../decisions/ADR-0007-M9-OPENXR-API-LAYER.md)

## Summary

Define a small, latest-only path from `snail-server` to the OpenXR API layer
already loaded in a game's process. The server owns network/session validation
and the newest Quest sample. A background layer worker receives one local
sample at a time and replaces a fixed in-process slot. `xrLocateViews` reads
that slot without waiting; on any missing, stale, invalid, unsupported, or
contended condition, the layer returns the runtime's original views unchanged.

The selected first local channel is a versioned fixed-size Unix-domain
request/reply protocol with at most one request outstanding. P2-B implements
that contract and a synthetic separate-process test. It avoids an unbounded
pose FIFO and the shared-memory synchronization/ABI burden. A small pose copy
is acceptable; zero-copy is relevant to the later GPU frame-resource path, not
a few pose fields.

The first experiment must use a clearly labeled **synthetic pose already in a
known app base space**. It can validate the local channel, clock conversion,
layer math, and fallback behavior. It cannot prove that Quest `LOCAL` is aligned
to a PC runtime's `LOCAL`, that real M6 tracking can coexist with the selected
device provider, or that SnailXR provides an HMD. Those remain separate gates.

## Current evidence and problem

- `snail-server` validates Quest tracking and retains one newest
  `LatestTracking` value. Its current `RuntimeTrackingBridge` sends that value
  to the in-process `MockRuntime` or, in `m9-ipc-tracking`, the bounded local
  IPC sink. Quest samples retain their source label and coordinates; the
  synthetic injection profile rejects them without calibration.
- `snail-runtime::TrackingSink` is an in-process handoff contract. It is not a
  cross-process protocol, OpenXR backend, or device provider; do not stretch it
  to own sockets or layer lifecycle.
- `snail-openxr-layer` is runtime-native by default. The opt-in synthetic
  profile now connects a bounded worker, checks enabled-extension conversion,
  registered `LOCAL` space/session/time/source/revisions and substitutes both
  eye poses atomically as a pair. Every unsupported or failed condition leaves
  downstream output unchanged. The actual callbacks are tested on the host.
- The runtime used in the recorded live test was the external Monado/WiVRn
  fixture. It remains test infrastructure only. The OpenXR runtime remains
  user-selected.
- A separate Linux Quest device-provider path is still unresolved and blocks
  an end-to-end product claim. An API layer cannot create the `XrSystem` or HMD
  required to start a game session.

## Proposed ownership and dependency direction

The following ownership boundaries are implemented for local IPC. Only a
synthetic app-space source is injectable; the real Quest→app spatial bridge
and independent device provider are not implemented.

```text
Quest SnailXR client
  └─ M6 tracking over existing network protocol
       ↓
snail-server
  ├─ validates session, sequence, source time, clock mapping and generation
  ├─ owns exactly one newest tracking value
  └─ serves it over a local, bounded IPC connection
       ↓
snail-openxr-layer background worker
  ├─ validates one IPC reply at a time
  └─ replaces one fixed in-process pose slot
       ↓ try_lock + copy; otherwise native fallback
OpenXR application's xrLocateViews interception
  └─ applies head transform to runtime-provided stereo views
       ↓
user-selected external OpenXR runtime and compositor
```

| Component | Owns | Does not own |
|---|---|---|
| Quest OpenXR client | Source pose, Quest `LOCAL` generation, headset clock provenance, existing M6 network send | PC runtime handles or app-space handles |
| `snail-server` (target ownership) | Wire validation, PC clock mapping/uncertainty, network session, newest-only source state, local IPC serving | OpenXR calls, game process state, graphics resources |
| `snail-local-ipc` (P2-B primitives implemented) | Linux-local message schema, Unix socket framing, connection lifecycle and bounds | Network wire protocol, runtime selection, pose-space policy, image transport |
| `snail-openxr-layer` (P2-C target) | Loader ABI, app `XrSpace` metadata, enabled time-conversion function, event observation, pose transform and native fallback | Network sockets in frame callbacks, decoder/encoder, device provision |
| External OpenXR runtime | `XrSystem`, runtime-native view/FOV/IPD, session, swapchains and compositor | SnailXR local IPC or Quest-to-PC pose policy |

P2-A accepted a narrowly scoped, Linux-only `snail-local-ipc` boundary for
P2-B. It depends on `snail-core` for runtime-neutral value types. The intended
dependency graph is one-way: `snail-server → snail-local-ipc → snail-core` and
`snail-openxr-layer → snail-local-ipc → snail-core`. Do not make `snail-core`,
`snail-protocol`, `snail-timing`, or `snail-runtime` depend on the layer or on
Android/Linux OpenXR. Keep the Quest↔PC network format in `snail-protocol`;
local IPC is a different process boundary and must not be smuggled into that
wire format. M6 tracking can now be published explicitly as `QuestM6`; the
layer worker is an IPC client but does not treat those coordinates as app space.

### P2-B implementation boundary (2026-09-28)

`snail-local-ipc` v1 provides fixed 60-byte requests and 192-byte responses,
explicit little-endian encoding, server epochs, owner-only socket permissions,
sample/invalidation statuses, and a try-lock newest-pose slot. `pose-ipc-lab`
runs a synthetic publisher and slower consumer as separate processes; its
integration test observes sequence gaps and confirms replacement rather than
FIFO retention. The host clock adapter reads absolute Linux
`CLOCK_MONOTONIC`; M6 server stamps now use that same host epoch required for
later `XR_KHR_convert_timespec_time` conversion.

The original P2-B slice deliberately did not connect the M6 receiver/runtime bridge to
the socket, connect the layer as a client, hook spaces/events, convert
requested `XrTime`, or substitute `xrLocateViews`. No OpenXR callback or Quest
runtime is involved in the P2-B test. The later P2-C host implementation now
connects the server/worker/callbacks; P2-D live evidence remains absent.

### P2-C implemented host boundary (2026-09-29)

The user requested the first Rust/OpenXR implementation without real Quest
tests. `pcvr-lab host-check` negotiates the production layer and exercises its
actual callbacks against a synthetic downstream runtime and a separate finite
publisher process. Its distinct `XrTime` epoch catches missing conversion;
restarts, fallback paths, lifecycle and recenter are verified without loading
the selected OS runtime. No live app, Quest or GPU was tested.

Injection requires `SNAILXR_POSE_PROFILE=synthetic-v1`, an explicit socket and
the app-enabled standard conversion extension. The initial guard defaults are
50 ms sample/reply age, 30 ms display skew, 2 ms uncertainty/future tolerance;
these are experimental host guards, not measured product defaults. There is
no extrapolation or automatic rebind after a reference-space change. Event
hooks also avoid waiting: losing critical metadata disables instance injection.
The callback revalidates space/session metadata after conversion before commit.

The server has one local worker; the layer one IPC worker and one inline
cached sample. Connect/complete-exchange deadlines bound even trickled bytes;
same-UID credentials and private directories constrain local access. Frame
callbacks perform no socket operations, allocation, logging or lock waits.
Native conversion/runtime execution time still requires later live measurement.
The [prototype runbook](../plans/PCVR_HOST_PROTOTYPE.md) records exact configuration,
implemented bounds, reproducible host checks and unclosed device gates.

## Local IPC and backpressure

### Recommended first contract

- Use a local Unix-domain stream connection with a fixed-size, versioned
  request and fixed-size response. The proposed socket path is explicitly
  configured for a controlled launch (for example,
  `SNAILXR_POSE_SOCKET`); never infer or change the active OpenXR runtime.
- The layer worker issues one `GET_LATEST(after_epoch, after_sequence)` request
  and waits for exactly one response before issuing another. The server returns
  the receiver's current newest admissible sample, not a history item. A
  response may be marked `UNCHANGED`, `INVALIDATED`, or `NO_SAMPLE`.
- The first prototype may poll at a configurable interval on this worker. Try
  several modest intervals and measure pose age, CPU use, and scheduling delay;
  do not treat any interval or freshness threshold as a product default before
  evidence. A later event-driven one-credit/wait-for-new-value scheme is an
  optimization only if measurement justifies it.
- There is at most one request and one response in flight for the connection.
  The server never sends unsolicited pose packets and never queues retries.
  If a response is late, the layer's slot may still be read, but its timestamp
  gate decides whether it is usable. If IPC is disconnected or malformed, the
  slot is invalidated and views remain runtime-native.
- The worker owns blocking connect/read/reconnect operations and all socket
  syscalls. It runs outside OpenXR callbacks. Server-side IPC work must not
  block the Quest UDP receiver or media sender; isolate it to one bounded
  per-client worker or equivalent. Copy the receiver's newest sample and
  release receiver synchronization before encoding or writing the response.
- One game process/connection is the initial scope. Multiple simultaneous
  clients, discovery, access across user accounts, and network-exposed IPC are
  deferred.

This is a bounded request/reply channel, not a pose stream FIFO. With one
outstanding request, the kernel socket buffer cannot accumulate a sequence of
pose updates. The server's existing latest slot absorbs source updates while a
reply is pending; the next reply contains the newest one. Do not add a
reliable-delivery retry queue for poses.

### Message contents

Use explicit fixed-width fields and a fixed schema version/size. Do not expose
Rust `usize`, pointers, OpenXR handles, Android types, default-layout enums, or
the in-memory layout of a Rust struct across processes. Validate finite
quaternions/positions, flags, timestamp domains, sequence/session identity,
and version before publication.

The head-only response needs, at minimum:

- protocol magic/version/length and response status;
- server/network-session epoch, source tracking sequence, and Quest reference
  space generation;
- headset observed/pose/target times retained as provenance, plus their
  mapped PC `CLOCK_MONOTONIC` times;
- clock-mapping revision and uncertainty (distinct from spatial calibration);
- pose position, orientation, validity flags, and predicted/source flags;
- source-space identifier and a separate spatial-transform/calibration
  revision; and
- an explicit validity/invalidation reason or equivalent state.

`RuntimeTracking::mapping_revision` describes a **clock** mapping and must not
be repurposed as a coordinate-space calibration revision. No numeric timestamp
may be reinterpreted as `XrTime` merely because both use nanoseconds. A
server-generated epoch prevents a sample retained across disconnect/restart
from being mistaken for the current session. Local filesystem permissions
should restrict the socket to the intended user; message validation remains
mandatory even for same-user IPC.

## Layer callback and pose transform

### Threading invariant

The layer's IPC worker parses and validates outside the frame thread, then
replaces one fixed-size process-local latest-pose slot. `xrLocateViews` uses a
nonblocking `try_lock`/copy of that slot. If it contends, the callback does
not retry, wait, allocate, connect, read a socket, log synchronously, or touch
network/codec/GPU state; it leaves the runtime output untouched. This local
slot is not an additional queue: publishing a new sample replaces the old
one.

If the worker or server is restarted, the old slot is invalidated by epoch and
timeout checks. Reconnect is worker-only. No frame callback waits for a
reconnect or for session control.

### Scope and interception prerequisites

Initial substitution is supported only when all of these are true:

1. the app requested `XR_VIEW_CONFIGURATION_TYPE_PRIMARY_STEREO` and the
   downstream `xrLocateViews` succeeded with exactly two views;
2. downstream view state and both eye poses contain finite, valid position
   and orientation data;
3. the input `XrSpace` is a registered app `XR_REFERENCE_SPACE_TYPE_LOCAL`
   reference space whose `poseInReferenceSpace` the layer recorded;
4. the controlled app enabled `XR_KHR_convert_timespec_time`, the runtime
   advertised it, and the layer obtained the downstream conversion function;
5. the newest pose matches the active server/session epoch, generation,
   sequence, clock-mapping revision, spatial-transform revision, and
   experimentally accepted age/uncertainty limits; and
6. for real Quest samples, the Quest-`LOCAL` to runtime-`LOCAL` transform is
explicit and calibrated. Identity is never inferred from the word `LOCAL`.

The layer must not silently add `XR_KHR_convert_timespec_time` to the app's
`enabledExtensionNames`. Runtime support alone is insufficient: Khronos
requires the extension to be enabled before either conversion command is
called. If the app did not enable it, the layer forwards the app unchanged and
uses native runtime views.

The isolated synthetic test profile is the sole exception: its source declares
that the pose is already expressed in the exact controlled app base space and
is tagged `SYNTHETIC`. It bypasses Quest-space calibration only for that test
and cannot count as M6/Quest tracking or close the provider gate.

The layer now extends its dispatch/interception set to include app reference
space create/destroy and `xrPollEvent` observation, in addition to the existing
`xrLocateViews`/session hooks. This records metadata only: the callback still
forwards the original output unchanged. Space handles stay inside the layer
process. If the finite registry is full or a requested base space is
unknown/unsupported, future injection must reject that call rather than
allocating unbounded metadata or guessing. An observed change currently
invalidates that registered space from `changeTime` until it is destroyed;
re-enabling it requires a future compatible generation/transform path.

### Coordinate math

Use transform notation `T_A_from_B` (coordinates in B mapped into A), with
composition `T_A_from_B · T_B_from_C = T_A_from_C`. Let:

- `T_runtimeLocal_from_questLocal` be a separately validated spatial
  calibration supplied by a future device/provider path;
- `T_runtimeLocal_from_appSpace` be the app's recorded
  `poseInReferenceSpace` for its supported `LOCAL` space;
- `T_questLocal_from_remoteView` be the received Quest head pose; and
- `T_appSpace_from_runtimeEye_i` be each eye pose returned by the runtime;
  `xrLocateViews` already expresses these views in the requested app space.

Then form the remote cyclopean pose in app space:

```text
T_appSpace_from_remoteView =
    inverse(T_runtimeLocal_from_appSpace)
  · T_runtimeLocal_from_questLocal
  · T_questLocal_from_remoteView
```

From the two successful runtime eye views, reconstruct the runtime cyclopean
pose and each eye's relative transform directly in that app space. Use a
normalized midpoint orientation and midpoint position; reject non-finite or
degenerate input. Then:

```text
delta = T_appSpace_from_remoteView
      · inverse(T_appSpace_from_runtimeView)

T_appSpace_from_newEye_i = delta · T_appSpace_from_runtimeEye_i
```

Only each `XrView.pose` is changed. Preserve runtime FOV, `XrView.next` chains,
view count, and all view-state flags. This keeps the runtime's stereo
separation and per-eye cant while replacing the head transform. If the two
views cannot yield a valid center or any check fails, do not partially modify
one eye: forward both original views.

This formula is implemented and checked by pure tests and a mocked callback
harness. It still requires a controlled live app gate; it does not claim that
the Quest and PC runtime spaces are already aligned. Khronos specifies that
`XrReferenceSpaceCreateInfo::poseInReferenceSpace` locates the new origin
within the selected type's natural reference frame, while `xrLocateViews`
returns each view in the caller's requested space
([reference-space create info](https://registry.khronos.org/OpenXR/specs/1.1/man/html/XrReferenceSpaceCreateInfo.html),
[view locate info](https://registry.khronos.org/OpenXR/specs/1.1/man/html/XrViewLocateInfo.html)).

## Clock, freshness, and recenter behavior

- `snail-server` maps headset source times to PC monotonic time and retains
  mapping revision/uncertainty. The layer converts each requested
  `XrViewLocateInfo.displayTime` to `CLOCK_MONOTONIC` with the enabled
  `XR_KHR_convert_timespec_time` conversion; it does not cache a guessed
  numeric offset. Khronos defines this extension for precisely this
  clock-domain conversion ([extension reference](https://registry.khronos.org/OpenXR/specs/1.1/html/xrspec.html#XR_KHR_convert_timespec_time),
  [conversion command](https://registry.khronos.org/OpenXR/specs/1.1/man/html/xrConvertTimeToTimespecTimeKHR.html)).
- P2 does no pose extrapolation. Compare the converted requested display time
  with the mapped pose time and reject samples outside a measured freshness /
  target-skew window or above an accepted mapping uncertainty. Select these
  windows from captured distributions, not intuition. A fresh Quest pose is
  not automatically the pose predicted for this runtime's next display time.
- A Quest reference-space generation change invalidates the server-side
  current pose until a matching, new spatial calibration/sample is available.
  A server epoch or mapping-revision change similarly prevents use of prior
  slot data.
- The layer observes, but never consumes or hides, successful app
  `xrPollEvent` results. On `XR_EVENT_DATA_REFERENCE_SPACE_CHANGE_PENDING`,
  retain the event's `changeTime` and space type. For calls at or beyond that
  time, fall back to runtime-native views until a matching transform revision
  is available. P2 fails closed rather than applying `poseInPreviousSpace`
  heuristically.
- Recenter correctness can only be claimed for apps that poll events and for
  reference-space types the layer explicitly tracks. The controlled test app
  must poll events. If the layer has not observed a required change, it cannot
  claim it has detected that change.
- No-data, timeout, invalid flags, non-finite values, unsupported app space,
  absent clock conversion, generation mismatch, uncertainty breach, and local
  slot contention all have the same visible fallback: return the original
  runtime views and increment a bounded diagnostic counter.

The [OpenXR specification](https://registry.khronos.org/OpenXR/specs/1.1-khr/html/xrspec.html)
defines view location relative to the caller's requested `space` at its
requested `displayTime`, and defines reference-space-change events with a
`changeTime` and optional pose in the previous space. These semantics are why
P2 must model both clock and space explicitly.

## Diagnostics and performance evidence

Use fixed counters/histograms; no per-frame strings or unbounded event log.
At minimum record IPC requests/replies/timeouts/reconnects, replaced/newest
sequences, parse rejects, slot busy/stale, invalidation reason, generation and
revision changes, time-conversion failures and cost, injection attempts,
successful replacements, native fallbacks, and `xrLocateViews` duration
before/after injection. The layer continues to forward app/runtime errors
unchanged.

Required tests before claiming M9-3:

1. Pure math tests: identity, translation, rotation, app-space offset, stereo
   IPD/canted-eye preservation, quaternion edge cases, invalid/non-finite
   values, and no partial stereo mutation.
2. Local IPC process tests: version/size/status validation, disconnect,
   restart epoch, one request outstanding, fast producer/slow consumer,
   newest-value replacement, and bounded timeout. Demonstrate that stale pose
   history cannot accumulate.
3. Callback fallback tests: missing IPC, no sample, stale sample, busy local
   slot, invalid clock/space/generation, unsupported view count/configuration,
   `xrLocateViews` failure, and reference-space change all preserve the
   downstream output.
4. Controlled OpenXR app test: two stereo views; extension explicitly
   enabled; event polling active; synthetic pose in a declared test app base
   space. Verify both eye centers move as expected while FOV/IPD and extension
   chains remain intact.
5. Host timing comparison: baseline vs. layer injection, plus worker poll
   interval sweep. Report callback p50/p95/p99/max, pose age at requested
   `displayTime`, IPC/worker CPU, and fallback counts. The initial M9 probe's
   single exact round trip is not a latency qualification.

Diagnostic counters do not make synthetic poses into Quest tracking evidence.
Do not advertise head-tracking quality, sensor latency, motion-to-photon
latency, or PCVR streaming from this gate.

## Staged implementation and status

| Slice | Work | Exit evidence |
|---|---|---|
| P2-A — Review/freeze | Transform convention, extension dispatch, synthetic scope and fallback policy. | Accepted for the user-authorized host implementation; no real-source calibration/provider decision. |
| P2-B — Local channel | Linux fixed request/reply, newest-only slot, worker-compatible deadlines and process lab. | Implemented/host-tested: slow-reader replacement, atomic invalidation, full backlog, trickled response, framing and bounded shutdown; no pose FIFO. |
| P2-C — Host layer prototype | Server publisher, layer IPC worker, enabled-extension conversion, bounded session/LOCAL registry, time/source/revision gates, stereo substitution and teardown diagnostics. | Implemented/host-tested with actual negotiated callbacks and separate publisher process; preserved native outputs on fallback, recenter cutoff and restart. No real runtime/GPU/device test or performance qualification. |
| P2-D — Fixture-labeled proof | Run the controlled OpenXR/Vulkan app through the external fixture with synthetic app-space poses. Keep the active runtime unchanged. | Visible deterministic head motion and measured callback/pose-age results. Report as layer pose-interception experiment only. Not started. |
| P2-E — Real source prerequisite | Resolve a maintainable provider/coexistence path and obtain a validated Quest-`LOCAL` to runtime-`LOCAL` transform. | Separate provider and calibration evidence. This is required before claiming real Quest pose injection and remains a gate for M10. Open. |

P3 projection metadata observation is implemented separately; pixel capture
and GPU leases are still proposed in RFC-0002. Do not let the pose IPC crate
carry Vulkan handles, swapchain images, encoder buffers, or media queues.

## Alternatives not selected for P2

- **Per-pose UDP/TCP retries or reliable FIFO:** can preserve old poses and
  turn congestion into latency; unnecessary when only the latest state
  matters.
- **Blocking socket calls in `xrLocateViews`:** makes network/server stalls
  directly increase frame time; prohibited.
- **Shared-memory/memfd pose mailbox:** possible later, but introduces process
  synchronization, cross-process ABI and crash-recovery complexity to avoid a
  small copy. Reconsider only if profiling demonstrates local socket/copy cost
  is material.
- **Direct `snail-runtime::TrackingSink` reuse:** it is in-process and mutable;
  using it as IPC would conflate a portable value/admission contract with an
  OS process channel.
- **Assume same `LOCAL` names mean same origin:** invalid across independently
  created XR systems; requires explicit transform/calibration.
- **Inject controller actions with head pose:** action-set synchronization,
  interaction profiles, and buttons are a separate OpenXR design and are out
  of M9-3 head-only scope.
- **Create a SnailXR OpenXR runtime or modify Monado/WiVRn:** outside this
  layer experiment and contrary to the external-fixture-only decision.

## Decisions still required before P2-D

P2-B/P2-C do not choose a qualified production poll interval or freshness
threshold. Extension dispatch and all-or-native callback substitution are now
host-tested; live callback tails and pose-age behavior remain unmeasured. P2-D may only
prove synthetic pose interception in a declared app base space; real
Quest-to-PC injection still waits for an independent device/provider and
coordinate-calibration path.
