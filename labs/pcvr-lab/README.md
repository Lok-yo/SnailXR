# pcvr-lab

Host checks for the first SnailXR OpenXR pose/provider/GPU prototypes. `host-check` runs the real layer
negotiation and intercept callbacks against a small Rust synthetic runtime.
The pose publisher is a separate child process using the server's local IPC
service. That command uses no Quest, active runtime, graphics device or system manifest.

```sh
cargo run -p pcvr-lab -- host-check
cargo test -p pcvr-lab
```

Checks stereo substitution, eye separation/cant, runtime FOV/output chains,
app-enabled clock conversion with deliberately different epochs, error and
unsupported-layout fallback, source freshness, local disconnect/reconnect,
recenter cutoff (including a change during conversion), bounded projection
metadata observation/forwarding and finite worker teardown. Numeric guard limits are synthetic
test settings; these results do not qualify real headset tracking or video.

`provider-check` exercises the independently written SnailXR provider's actual
negotiation/session/headless/stereo/time/order callbacks, fixed space cap and
stale-handle rejection, in a fresh process. It uses no graphics device/runtime.

```sh
cargo build -p snail-openxr-provider -p pcvr-lab
cargo run -p pcvr-lab -- provider-check
cargo run -p pcvr-lab -- calibration-check
cargo run -p pcvr-lab -- calibration-ipc-check
cargo run -p pcvr-lab -- loader-check
```

`loader-check` selects the own debug manifest in its child process and loads
the installed Khronos loader; no global runtime switch occurs. It proves a
headless own-provider session/frame, not conformance or a real headset bridge.

`calibration-check` explicitly declares a host-only Quest-space/PC-space anchor
pair and calls the own provider's real location ABI. It checks a rotated head,
rotated stereo separation, VIEW offsets/base conversion, inferred validity,
independent clock revisions, stale rejection, recenter revocation/rebind,
target destruction, new session epoch and absence of synthetic fallback.
It opens no Quest, graphics device or system runtime. Passing is not physical
Quest alignment, real tracking transport, headset optics or M10 qualification.
See [the calibration runbook](../../docs/plans/QUEST_PC_CALIBRATION_PLAN.md).

`calibration-ipc-check` starts a separate declared publisher process using
`snail-server`'s real private Unix-socket calibration service. The own-provider
worker consumes explicit controls and newest raw poses; the harness calls the
actual headless `xrLocateViews` ABI. It checks no automatic alignment/synthetic
fallback, rotated stereo, independent clock revisions, inferred validity,
uncertainty rejection, source-generation rebind, abrupt publisher death/restart,
target destruction/replacement (including an unreachable publisher) and
isolation from an old worker's stop.
The integration test repeats this command ten times in fresh processes.

The internal `calibration-ipc-fixture <private-dir/socket>` command is test-only:
its synthetic source, finite stdin controls and declared anchor pair are not
operator calibration or a real headset. No Quest, loader/runtime or graphics
device is opened for this check. See [CAL-4 results and remaining gates](../../docs/plans/CAL4_LOCAL_HANDOFF_RESULTS.md).

```sh
cargo run -p pcvr-lab -- gpu-check /dev/dri/renderD128
```

`gpu-check` explicitly opens hardware Vulkan and VAAPI. It paints two eyes into
provider-owned images, verifies GPU copies/readback, overload drops/fence balance,
hardware IDR output/frame identity and decoded pixels. No Quest or external
fixture is contacted. This copied, CPU-NV12, finite batch is not zero-copy or
live streaming. Default `cargo test` excludes native GPU/loader commands.
See [scope/evidence and next gates](../../docs/plans/PCVR_PROVIDER_GPU_PLAN.md).

## Controlled live PC slice

```sh
cargo build --release -p pcvr-lab
target/release/pcvr-lab live-encoder-check /dev/dri/renderD128
target/release/pcvr-lab live-encoder-stereo-check /dev/dri/renderD128
target/release/pcvr-lab scene-check
target/release/pcvr-lab live-loopback-check /dev/dri/renderD128
```

Opt-in hardware commands, excluded from Cargo tests. The encoder check uses one
persistent hardware process/credit. It additionally verifies BT709 limited VUI
in its first actual returned IDR through bounded FFprobe, not just the command
arguments. The scene check renders actual translated/rotated stereo cameras on
Vulkan. Loopback starts an owned finite child and an
explicit **simulated headset** with a separate clock offset, sends raw tracking,
issues declared `c`/`r`/`c` controls, receives real AVC SBS packets, checks source
generation cutoff and decodes three units. It opens no Quest or external runtime.

`live-pcvr <TCP-bind> <UDP-bind> <private-dir/cal.sock> <seconds>
[VAAPI-render-node]` runs the underlying controlled composition for 1–600 s.
No reference is selected automatically. Stdin `c` + Enter declares the current
fresh head at origin/forward -Z (not floor/height); `r` revokes, `s` reports,
`q` stops. It uses serialized app-owned input and a separate bounded capture/
codec worker, not simultaneous background mutation of native XR callback state.
No process/pipe/network work runs inside XR callbacks.

The codec worker uses bounded readiness polling rather than a mandatory 1 ms
sleep after each partial pipe write. One outstanding credit and all original
byte/pass/deadline caps remain. The separate 640×360 check completed 24/24
synthetic units with ~1.05 ms steady median credit after a ~33 ms cold credit;
it excludes scene/capture/staging, network and Quest decode.

Quest Build 37+ requires explicit `video=pcvr-avc-sbs` for this 640×360 profile;
the mono modes are incompatible. Startup, negotiation and exact lease-metadata/
matching-eye projection integration are implemented. `s` now includes signed
sample ages/target lead, head validity and unchanged uncertainty admission from
one bounded input snapshot. It is an instantaneous hint, not calibration;
`c` re-reads/revalidates the current mailbox sample.

The CAL-5-only receive wait is experimentally 250 µs rather than the legacy
1 ms replay/measurement wait. This increases CPU wakeups; thermal/idle/load
qualification remains open. The estimator (16 slots, four required samples,
2 ms RTT slack), calibration uncertainty limit (2 ms) and timestamps remain
unchanged. A tighter 500 µs RTT filter was tested and withdrawn after mapping
starvation; it is not the active profile.

PC loopback checks do not establish physical alignment, sustained 30 Hz,
motion-to-photon latency or general-game support. See
[historical PC results](../../docs/plans/CAL5_PC_LIVE_RESULTS.md) and
[real Quest follow-up and failed experiments](../../docs/plans/CAL5_QUEST_STEREO_RESULTS.md).
