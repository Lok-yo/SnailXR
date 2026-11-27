# snail-gpu

The persistent live encoder has an owning-worker `wait_for_progress` bounded
to 1 ms on its three process pipes. Readiness, not a mandatory inter-write
sleep, advances a partial input/output credit; writable stdin is disabled once
the frame is fully written. It adds no queue and never belongs in XR callbacks.
Reports expose input WouldBlock, readiness waits and credit min/total/max.
`pcvr-lab live-encoder-stereo-check` separately tests actual 640×360 pipe volume;
this is not Quest or motion-to-photon qualification.

Linux-native Vulkan image/capture adapter and finite hardware AVC encoder
experiment. Vulkan/FFmpeg/device types stay here, never in portable core or
timing crates. Reuses the existing `ash`/`libc` dependencies.

The initial path uses two owned capture slots, explicit fences and immutable
frame identity. A missing free slot means a drop, not a growing FIFO. Capture
copies RGBA GPU images into independently owned images; laboratory readback
and NV12 staging are explicit copies, not zero-copy.

Hardware encoding is explicit (`h264_vaapi` or `h264_vulkan`), with no automatic
software encoder fallback. FFmpeg is an external executable adapter for this
finite experiment, not a new runtime/network dependency or production streaming
encoder. Process bytes, frame count and pipe deadline are capped; it never runs
in an OpenXR frame callback. The validated local backend is VAAPI/iHD on Intel
Arc A750; this host rejects Vulkan encode queue support despite the encoder
being listed. Unsupported hardware fails explicitly.

The consumer currently maps/copies RGBA and performs CPU BT709 limited-range
NV12 conversion before hardware upload. `verify_finite_avc_decode` uses a bounded
software decoder for bitstream/pixel verification only, not an encode fallback.
Hardware AVC commands also set SPS VUI matrix/primaries/transfer to BT709 and
limited range using the header-only `h264_metadata` filter. Color command-line
options alone are not proof of the encoded headers. `verify_avc_bt709_vui`
checks one actual independent access unit with bounded FFprobe pipes (64 KiB
input, 1 KiB output, 64 KiB diagnostics, explicit whole-process timeout).
The hardware encoder lab invokes it on its first returned IDR. This does not
force Android's queried YCbCr conversion or prove headset presentation.
Initialization/teardown wait for native GPU quiescence outside frame callbacks;
hung-driver recovery and hard latency bounds are not qualified. No Quest
calibration or device tests belong here.

```sh
cargo run -p pcvr-lab -- gpu-check /dev/dri/renderD128
```

This is opt-in native hardware access, excluded from default Cargo tests. See
[the provider/GPU plan](../../docs/plans/PCVR_PROVIDER_GPU_PLAN.md) for fixed
resource/byte caps, actual evidence and the pending live server/resource channel.

`StreamingAvcEncoder` adds one persistent explicit hardware process with one
input credit, bounded nonblocking pipes/diagnostics and a whole-credit deadline.
Private AVI chunk-length framing emits an AU without waiting for another frame;
no container is sent on the network. Output must be independent AUD/IDR/SPS/PPS
and retains input FrameId/PC time. Busy submission drops, rather than queues.

`CalibrationScene` owns one reusable compute pipeline/storage image/command/
fence and renders a 3D stereo marker scene from supplied poses/FOV. It runs in
the controlled application, not runtime callbacks. Checked-in SPIR-V avoids a
new build dependency; its GLSL source and compiler/validation commands are in
[CAL-5 PC results](../../docs/plans/CAL5_PC_LIVE_RESULTS.md). CPU NV12/readback
and hardware upload remain copies. Persistent encoding is tested only with
VAAPI here; Vulkan Video and hard GPU-hang latency remain unqualified.

## SSW motion estimation (`GpuMotionEstimator`)

The Vulkan compute form of `snail_ssw::estimate` with `Scan::Parallel`
(SSW plan PR-5). `assets/ssw_motion.comp` holds every stage, one dispatch
each with both eyes at once: rotation pre-warp of the previous frame, luma
row sums, the 2×2 pyramid, the exhaustive search at the coarsest level, the
parallel 3DRS passes, the ½/¼-pixel refinement, confidence and the 3×3
vector median. The block results (≈ 20 B per block) are read back and
quantized by `snail_ssw::finish`, the same code that ends the CPU reference.

- Input: `push_planes` (CPU planes, for the lab and tests) or
  `push_sbs_luma`, which halves the composited NV12 Y plane per eye on the
  GPU (`assets/ssw_halve.comp`, same 2×2 box as `--ssw-record`). The two
  newest frames stay on the GPU; `reset` forgets them.
- `estimate(temporal)` returns the `Estimate` and `GpuMotionTiming`
  (`gpu_ns` from timestamp queries: `me_gpu_ms`; `wall_ns`). Each call is one
  synchronous submission; running it beside the encoder is PR-6.
- Shaders: GLSL in `assets/`, checked-in SPIR-V, recompiled with
  `tools/compile_ssw_shaders.sh` (glslc).
- Tests compare the GPU with the CPU reference on translation, a moving
  object (two eyes), head rotation and a cut, with and without the temporal
  candidate, and the SBS input against CPU-halved planes. Without a hardware
  device they are skipped; `SNAILXR_GPU_TEST_SOFTWARE=1` explicitly allows
  Mesa lavapipe (`GpuDevice::create_compute_test`). Timing at the Quest 3S
  size: `cargo test -p snail-gpu --release --lib -- --ignored me_gpu_time --nocapture`.

## Streamers spectator view (`SpectatorRenderer`)

Spectator view for clips and the OBS mirror (RFC-0010, STR-2).

- One compute pass (`assets/spectator_rgba.comp`) reprojects one undistorted game eye, by
  rotation only, to a smoothed camera orientation (`camera_to_eye`). The output field of view
  is `spectator_fov`: centred and `SPECTATOR_FOV_ZOOM` (0.85) of the eye.
- Outside the eye the edge is clamped. When the output is much smaller than the eye, the pass
  supersamples 2×2.
- Output: a ring of `SPECTATOR_CANVAS_SLOTS` (4) linear RGBA8 canvases
  (`ExportedDmaBufRgba::create_storage_canvas`). They live in video memory, host-visible through
  ReBAR when available, and are exportable as DMA-BUF. The clip encoder samples one through
  `DesktopCompose`, and OBS imports the same buffers.
- The renderer keeps its own import of the eye images and runs after the main composition has
  completed, so it needs no acquire semaphore.
- Cost on the Arc A750: about 80 µs at 1080p from a 2064×2208 eye in video memory. The
  `spectator_1080p_pass_is_cheap_on_hardware` test enforces the 0.3 ms budget.
