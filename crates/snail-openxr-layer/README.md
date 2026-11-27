# snail-openxr-layer

Linux explicit OpenXR API layer for the first SnailXR PCVR host prototype.
Default behavior keeps runtime-native views. The opt-in `synthetic-v1` profile
connects one background IPC worker to a synthetic pose publisher and replaces
both stereo eye poses only after clock, source, space, lifecycle and freshness
checks pass. FOV, eye separation/cant, extension pointers, view flags and
downstream results are preserved. Missing, unsupported, stale or contended
state leaves both original views untouched.

The app must explicitly enable `XR_KHR_convert_timespec_time`; the layer never
adds extensions to its request or guesses an `XrTime` epoch. Source poses must
already be in the declared app base space. Raw Quest M6 poses are rejected:
their `LOCAL` coordinates are not a PC spatial calibration.

Frame callbacks perform no socket operations, logging, allocation or waiting
for our locks. Fixed bounds are eight session entries, 32 app `LOCAL` spaces,
one cached pose and one outstanding IPC request. Recenter events pass through
unchanged and disable substitution at `changeTime` until a future explicit
rebinding design is implemented. Event hooks use try-locks too; losing critical
event metadata under contention disables injection for that instance rather
than retaining apparently valid old metadata. Locate rechecks its space/session
snapshot after conversion and before commit. Diagnostics are teardown-only.

`xrEndFrame` also observes one ordinary two-eye projection in at most 16 input
layers using a single replaceable metadata slot. It copies pose/FOV/crop,
array index and diagnostic handle IDs only, without retaining input pointers.
Multiple projections, extension chains and unsupported layouts are skipped.
This is **not image capture**: no swapchain images, GPU resources, encoder or
virtual HMD are implemented. A real application still needs a compatible
user-selected runtime/device provider.

The separate [experimental own provider](../snail-openxr-provider/README.md)
now implements capture of its **own** Vulkan images and a finite hardware lab;
this API layer has not gained permission to read images released to a foreign
runtime. See [the exact provider/GPU scope](../../docs/plans/PCVR_PROVIDER_GPU_PLAN.md).

Build and enable for one application launched from the workspace root:

```sh
cargo build -p snail-openxr-layer
export XR_API_LAYER_PATH="$PWD/crates/snail-openxr-layer"
export XR_ENABLE_API_LAYERS=XR_APILAYER_SNAILXR_stream
<openxr-application>
```

The manifest's library path assumes Cargo's default workspace `target/`
directory. If `CARGO_TARGET_DIR` is set, update the local manifest path to the
built `libsnail_openxr_layer.so`. This is an optional launch example, not part
of the host-only validation. It does not change the selected OpenXR runtime.

For synthetic injection, additionally set `SNAILXR_POSE_SOCKET` to the private
publisher socket and `SNAILXR_POSE_PROFILE=synthetic-v1`. The logical app-space
ID defaults to 1 (first successfully registered `LOCAL` space). Guard thresholds
and their experimental status are documented in the
[host prototype runbook](../../docs/plans/PCVR_HOST_PROTOTYPE.md).

The device-free callback harness is:

```sh
cargo run -p pcvr-lab -- host-check
```

`openxr-sys` defines the loader ABI. `snail-core` supplies portable values;
`snail-local-ipc` owns Linux-local framing and bounded worker I/O. `libc`,
already in the dependency graph, supplies the native `timespec` ABI. The layer
does not depend on WiVRn/Monado, network transport, Android or codecs.
