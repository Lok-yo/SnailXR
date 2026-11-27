# ADR-0003 — M6 Quest tracking and delivery boundary

- Status: Accepted; all M6-0 through M6-5 gates validated
- Date: 2026-09-06
- Scope: Quest tracking acquisition and Quest-to-PC delivery, without runtime injection

## Context

M6 must carry headset and primary-controller tracking from Quest to the PC
without coupling portable values to OpenXR, Android, SteamVR, sockets, or a
particular asynchronous runtime. Tracking is replaceable realtime state: a
stale sample is less useful than the newest sample and must never create a
retry backlog. OpenXR pose evaluation time is in the runtime time domain; it
cannot be compared directly with Rust `Instant` values or PC timestamps.

The M5 Quest boundary already owns Android lifecycle, OpenXR, Vulkan, frame
sequencing, and teardown. Reusing that boundary for native action/time objects
avoids leaking `XrSpace`, `XrTime`, `timespec`, or controller profile paths into
shared crates. M9, not M6, owns eventual PC runtime injection.

## Decision

Dependency and ownership direction is one-way:

```text
snail-quest composition
  -> snail-openxr-client -> snail-core (from M6-2)
  -> snail-protocol      -> snail-core
  -> snail-transport     -> snail-core

snail-server composition
  -> snail-core / snail-protocol / snail-timing / snail-transport
```

`snail-openxr-client` owns OpenXR action sets, pose actions, reference/action
spaces, native time conversion, location/velocity validity interpretation, and
reference-space lifecycle. Its public output will contain only normalized,
runtime-neutral tracking values. It never encodes protocol messages or owns a
socket.

`snail-quest` owns endpoint configuration, handshake and clock-sync
coordination, encoding, UDP admission, and worker lifetime. The OpenXR thread
publishes to one app-local latest-state slot with nonblocking admission. A full
slot replaces the older snapshot; lock contention drops the new publication.
The network worker removes the snapshot before encoding or I/O and never
retries an old tracking datagram. This holder is not promoted into a generic
crate until another real consumer establishes a shared contract.

`snail-server` validates and retains one newest tracking snapshot for the
active session. It reports timing and sequence behavior but does not inject
poses into SteamVR, OpenXR, Monado, or any other runtime during M6.

The Quest adapter uses `LOCAL` as its base space, a `VIEW` reference space for
the head, and `/input/grip/pose` action spaces for left/right controllers. One
pose action has left/right subaction paths. The adapter conditionally enables
`XR_META_touch_controller_plus` and suggests
`/interaction_profiles/meta/touch_controller_plus` for Quest 3/3S controllers.
It retains `/interaction_profiles/oculus/touch_controller` and
`/interaction_profiles/khr/simple_controller` as compatibility fallbacks. The
profile name remains private to the adapter; aim pose and other vendor-only
tracking extensions remain deferred.

M6 enables `XR_KHR_convert_timespec_time` when available and converts pose
evaluation/display times with `xrConvertTimeToTimespecTimeKHR`. Checked
`timespec` arithmetic remains private to the Android adapter. An unavailable
extension or failed conversion disables network tracking explicitly; raw
`XrTime` is never reinterpreted as a portable nanosecond timestamp. M6-0 adds
an Android-only direct dependency on `libc 0.2`, already present transitively,
solely for `clock_gettime(CLOCK_MONOTONIC)` and `timespec`.

The `android.permission.INTERNET` permission and Quest dependencies on
protocol and transport are added only in M6-3, when the bounded
network worker begins. They are intentionally absent from the M6-0 capability
probe. No source-level LAN address or implicit developer-machine endpoint is
permitted.

## Backpressure and timing consequences

- The OpenXR thread never connects TCP, waits for the worker, sleeps for
  network recovery, or performs socket I/O.
- Quest and PC each retain at most one application tracking snapshot.
- UDP `WouldBlock`, expired samples, replacement, and lock contention are
  distinct observable drop outcomes; none creates a retry queue.
- Clock mappings are scoped to the active network session and invalidated on
  suspend/resume, reconnect, process restart, or runtime loss.
- One-way transit values are estimates and must include mapping uncertainty.
  M6 does not claim sensor latency or motion-to-photon latency.
- Controller buttons/analogs are not advertised in M6. A latest-state pose
  stream cannot guarantee discrete press/release edges.

## M6-0 probe boundary

Before changing the shared protocol, the Quest build performs only:

1. one `CLOCK_MONOTONIC -> XrTime -> timespec` round trip;
2. one action set and one grip-pose action with two subaction paths;
3. Meta Touch Plus, Oculus Touch, and KHR simple-controller binding suggestions;
4. one left and one right action space;
5. action synchronization while focused, with transition-only diagnostics;
6. current interaction-profile and ever-active counters in one final report.

There is no pose location, tracking publication, socket, `INTERNET` permission,
or diagnostic history in M6-0. The existing M5 renderer and teardown remain in
place so the probe exercises the real focused Quest lifecycle.

## Acceptance and stop conditions

M6-0 passes on hardware only if the Quest exposes a working
`XR_KHR_convert_timespec_time` round trip and both powered controllers make the
grip action active under the runtime-selected Touch Plus/Touch interaction
profile. Suggesting a binding alone is not treated as hardware proof. If
either condition fails, M6 stops before protocol v0.4 and records the exact
blocker.

Quest 3S hardware confirmed the clock round trip with zero observed error and
selected `/interaction_profiles/meta/touch_controller_plus` for both grip
actions. The legacy-only first probe selected no profile, so Touch Plus support
is required for this hardware generation. A depleted left-controller battery
also proved that an inactive action exposes no stale profile; after replacing
it, both current profiles and both Touch Plus ever-active flags were valid in a
cleanly terminated run.

Later M6 slices must retain the one-way graph, checked clock boundary,
single-slot retention, finite worker shutdown, and explicit invalidation rules.
Any need for an unbounded channel, reliable pose stream, native type in core,
or runtime injection requires a new decision rather than silently changing
this boundary.

## M6-1 protocol realization

The runtime-neutral boundary is represented by `PoseComponentState`
(`Invalid`, `Valid`, or `Tracked` independently for position/orientation),
`PoseValidity`, `PoseSample`, and a nonzero `ReferenceSpaceGeneration` in
`snail-core`. Protocol-only bit positions remain in `snail-protocol`, which
performs the explicit conversion. This keeps OpenXR flag values and wire masks
out of core while making tracked-but-invalid component states unrepresentable
at the adapter boundary.

Protocol v0.4 appends a mandatory nonzero generation after the complete legacy
tracking body. Its Rust compatibility field is optional solely to distinguish
decoded v0.1-v0.3 packets that never contained the value. Independent
position/orientation tracked bits are required to agree with the legacy coarse
summary in v0.4. Head pose, primary-controller pose, and controller input
snapshots are separate optional capability bits; M6 does not negotiate the
input snapshot bit. These additions preserve the fixed 256-byte tracking bound
and produce a largest complete datagram of 274 bytes.

## M6-2 and M6-3 realization

The OpenXR adapter now emits fixed-size snapshots and exposes only a
nonblocking publication callback. `snail-quest` implements the one-slot holder
locally with `Mutex::try_lock`; OpenXR never imports transport and the worker
releases the lock before encoding or socket work. Handoff, transport, clock,
and lifecycle outcomes remain separate bounded counters.

The M6 worker reads two explicit numeric endpoints from a 512-byte maximum
private debug file. It owns one finite-timeout TCP connection and one
nonblocking UDP socket, performs v0.4 hello/heartbeat/T1-T4 coordination,
consumes a snapshot once, drops it after 25 ms or `WouldBlock`, and never
queues a retry. Stop wakes both the empty-slot and reconnect waits; the caller
uses a bounded completion channel before joining.

The original hello validation required a nonempty codec set even when only
tracking was negotiated. M6-3 corrects this for v0.4: an empty codec set is
valid only with at least one optional functional capability. Older protocol
minors and endpoints advertising neither codecs nor optional functions remain
invalid. Quest therefore does not falsely advertise AVC, HEVC, or the lab
codec before M8.

## M6-4 PC receiver realization

`snail-server` now implements the PC side as an application-local session
coordinator plus a socket adapter. Its direct `snail-core` edge names shared
clock/session values at the composition boundary; it introduces no reverse
edge and no platform dependency. The server accepts one active Quest at a time
and can accept a later session within the same finite process run.

The first expected-session UDP message may establish an endpoint only after
its IP matches the TCP peer. Subsequent messages require the exact socket
address. Protocol version, session, message class, clock sample echo, and
tracking sequence are checked before state changes. The receiver holds one
tracking value and fixed 512-item diagnostic windows; the socket loop has a
64-datagram service budget per pass and no user-space receive queue.

Clock estimates remain owned by `snail-timing`. The composition layer ties
them to the active session, records age and uncertainty, and clears the
estimator plus pending clock exchange on a reference-generation change.
Derived one-way transit remains explicitly estimated, uncertainty-bearing,
and absent whenever conversion is not safe.

## M6-5 initial hardware realization

The first real Quest-to-PC Wi-Fi smoke preserved the decision on both sides:
the Quest and PC each retained one replaceable snapshot, all 5,810 admitted
packets agreed end to end, and no retry queue appeared. The PC observed no
invalid, duplicate, reordered, or missing sequence and converged a bounded
clock mapping with 323 completed exchanges.

The run uncovered one lifecycle coupling inside the app-local holder rather
than a protocol or transport defect. Reconnect delay had waited on the same
condition variable used to wake the worker for new tracking. Once the server
exited, an occupied/replaced slot could collapse the 250 ms backoff. A separate
stop condition variable now makes tracking publication and network recovery
independent: only shutdown interrupts the reconnect delay. This preserves
finite teardown without allowing frame cadence to drive connection attempts.

A subsequent 620-second steady run preserved the same bounds for 43,870
accepted packets. The PC's memory peak remained 4.1 MiB and Quest memory was
flat between midpoint and final samples. Four gaps longer than the 100 ms
retention deadline cleared the PC latest-state slot observably; none became a
queue or stale current pose. One Quest send racing the server's exact duration
limit remained best effort and did not create an in-session sequence gap.

Live lifecycle evidence preserves the same decision. One power suspend/resume
retained the Android process, advanced reference generation exactly once,
expired the old PC state, reset clock mapping, and reconverged before the run
ended. One physical recenter likewise advanced generation only at its declared
effective time and caused exactly one PC mapping reset. A later server process
accepted the existing Quest worker within two seconds under a distinct
session, without accepting prior-session state. None of these recovery paths
introduced a queue, native type, runtime injection edge, or reliable tracking
retry.

The final 700-second qualification preserved the boundary while an independent
M4 downlink offered 96 Mbit/s to the Quest for 620 seconds. The receiver
accepted 50,325 tracking packets with zero sequence anomaly or invalid input.
The independent flow delivered 4.774 GB and reported its 2,042-packet
shortfall separately, demonstrating that contention does not silently become
tracking replacement, retry, or queue growth. Bounded PC memory and flat
midpoint-to-final Quest memory complete the M6 retention evidence.

## Deferred

SteamVR/PC OpenXR injection, codecs,
video, audio,
hand/eye/body tracking,
haptics, discrete input delivery, discovery, security, Internet operation,
late latching, and reprojection are not part of M6-0.
