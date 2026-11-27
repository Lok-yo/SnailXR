# snail-timing

Pure SnailXR M3 clock synchronization, explicit clock mapping, frame timing,
and deadline calculations. Native clock conversion belongs in future platform
integrations. This crate owns no sockets, protocol messages, XR sessions, UI,
telemetry exporter, or codec execution. Its only dependency is `snail-core`.

## Clock convention

All realtime time is monotonic nanoseconds. The single signed offset direction
is:

```text
headset_time = pc_time + offset_pc_to_headset
```

For headset T1/T4 and PC T2/T3:

```text
RTT = (T4 - T1) - (T3 - T2)
offset_pc_to_headset = ((T1 - T2) + (T4 - T3)) / 2
```

Calculations use signed `i128` intermediates. `TimestampNs` and `DurationNs`
remain canonical types from `snail-core`; this crate does not redefine them.

## Components

- `MonotonicClock` wraps `Instant` with an endpoint domain and never uses wall
  time.
- `ClockSyncSample` validates and estimates one four-timestamp exchange.
- `ClockSyncEstimator` retains at most 32 samples, applies configurable basic
  RTT rejection, and publishes a median-offset snapshot only after the
  configured minimum sample count.
- `ClockMapper` is immutable, session-scoped, revisioned, freshness-checked,
  and reports signed mapping overflow.
- `FrameTiming` preserves frame identity and pose/display provenance.
- `check_deadline` evaluates
  `now + remaining work + uncertainty + safety margin` exactly once.
- `AutoDrsController` evaluates fixed-size `p95` budget windows with asymmetric
  hysteresis and cooldown, emitting scale decisions and paired
  `SamplingRecommendation` / CAS sharpening hints without blocking or
  allocating.

The estimator exposes an explicit reset for a changed network baseline. A
reset advances the revision and removes the current estimate. A local clock
discontinuity or recreation of the monotonic clock requires a new session and
estimator generation.

## Deliberately deferred

There is no drift regression, advanced predictor, Kalman filter, native XR time
conversion, adaptive resync interval, or SpaceWarp timing. Fixed-path
asymmetry cannot be identified by a four-timestamp exchange; the basic
uncertainty reports half the best RTT plus observed offset spread.

From the workspace root, check this package with:

```sh
cargo check -p snail-timing
cargo test -p snail-timing
```
