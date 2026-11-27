# snail-server

`snail-server` is SnailXR's PC composition root. Its M6 mode accepts
one Quest client at a time, negotiates tracking-only protocol v0.4 sessions,
answers T1-T4 clock probes, validates UDP source/session/sequence metadata, and
retains exactly one newest tracking packet. This legacy M6 mode has no runtime
sink.

The explicit `PcvrAvcSbs` source composes the same bounded control/receiver path
with a portable tracking sink and one latest encoded-frame mailbox. It uses
absolute PC CLOCK_MONOTONIC, not the legacy M7 replay's relative clock, and
accepts only controlled all-IDR AVC SBS 640×360/30 Hz maximum. Preserve rendered
FrameId/head/target metadata, local spatial revision and source session/generation;
expired/revoked work is dropped, with no video retry FIFO. This crate has no
OpenXR/Vulkan dependency. The compatible producer is the opt-in `pcvr-lab
live-pcvr` composition, not a general game or the current Quest mono APK.
See [PC-only evidence and remaining gates](../../docs/plans/CAL5_PC_LIVE_RESULTS.md).

The M6 PC-side timestamps use absolute Linux `CLOCK_MONOTONIC`, not a
process-relative `Instant` origin. This is the host clock domain required for
the later standard OpenXR `XR_KHR_convert_timespec_time` bridge; it does not by
itself perform an `XrTime` conversion or pose injection.

The receive path has no application datagram queue. It drains at most 64
datagrams per scheduling pass, rejects a changed UDP endpoint after the first
valid session datagram, treats `WouldBlock` as a dropped clock response, and
expires retained tracking after 100 ms. A reference-space generation change
keeps the newly accepted pose but clears clock/continuity state until fresh
synchronization samples converge.

Diagnostic distributions retain only the newest 512 observations. Estimated
uplink transit and target lead are reported only with the clock mapping
revision and conservative uncertainty; neither is physical tracking latency
or motion-to-photon latency. The session ID generator supplies process-local
uniqueness for this LAN milestone and is not a security or pairing mechanism.

Run a finite M6 receiver with explicit endpoints:

```sh
cargo run -p snail-server -- m6-tracking 0.0.0.0:39451 0.0.0.0:39452 60
```

The optional final argument defaults to 60 seconds. Configure the Quest's
private `snailxr_m6_endpoints.conf` with the PC's reachable numeric Wi-Fi
address and the printed control/realtime ports; `0.0.0.0` is only a local bind
address and must not be copied as the Quest destination.

## M9 mock runtime tracking handoff

`m9-mock-tracking` uses the same M6 wire session and PC clock mapper, then
submits its newest mapped tracking snapshot to the portable `snail-runtime`
contract. It preserves headset pose provenance and mapped PC observation,
pose, and target times. On missing mapping, stale tracking, reference-space
change, or disconnect, the bridge clears the prior runtime pose. A busy sink
retries only the receiver's newest sample; it creates no second packet queue.

```sh
cargo run -p snail-server -- m9-mock-tracking 0.0.0.0:39451 0.0.0.0:39452 60
```

The final server and mock reports expose submissions, busy attempts, skipped
unmapped samples, clears, and final retention. The mock consumes pose values
in memory; it does not create a PC VR device, capture game frames, or start
SteamVR. A concrete backend and frame ownership contract are later M9 work.

## M9 host-local PCVR pose prototype

Before activating real calibration, `m9-calibration-observe` uses the same
wire receiver/clock mapper to collect fresh, fully tracked Quest-space anchor
candidates. It never selects a PC pose, installs a transform, injects tracking
or sends video. A single newest candidate is cleared on expiry/disconnect;
the final report's last candidate is historical diagnostics only.
The report retains separate raw/mapped observation/pose/display times, splits
timing/uncertainty rejection reasons and exposes current slot occupancy (not
a freshness promise). Maximum admitted mapping uncertainty is reported
separately from the all-input maximum; counters saturate and guards do not change.

```sh
cargo run -p snail-server -- m9-calibration-observe 0.0.0.0:39451 0.0.0.0:39452 30
```

Duration defaults to 60 seconds. Production candidate checks use 50 ms age,
2 ms mapping uncertainty and distinct pose/display clocks. Loopback handshake,
sync, tracked-packet provenance and candidate clearing pass. Two finite real
Quest captures/reconnection also passed; all 483 policy rejects in the repeat
were mapping uncertainty >2 ms. This is raw source evidence, not real Quest
calibration/provider activation. See [the reports and limitations](CALIBRATION_RESULTS.md) and
[the calibration stages](../../docs/plans/QUEST_PC_CALIBRATION_PLAN.md).

### Explicit calibrated-provider IPC

`CalibrationIpcService` serves the separate `SXCA` versioned profile from one
bounded Linux worker. `CalibrationTrackingSink` publishes the receiver's newest
validated raw tracking without blocking or changing Quest timestamps/coordinates.
The service mints its publisher epoch; the sink declares the logical source
space and takes network session/generation from the received sample. A private
same-user directory/socket, both peer credential checks and own-inode cleanup
are required. This is local access control, not authenticated LAN pairing.

The finite CLI publishes **raw input only**:

```sh
cargo run -p snail-server -- m9-calibration-ipc 0.0.0.0:39451 0.0.0.0:39452 <private-dir/calibration.sock> 1 30
```

Replace the path placeholder with a new socket path in an existing mode-0700
directory. Arguments are control/realtime bind, socket, nonzero source-space ID
and optional duration (default 60 seconds). Quest destinations use the reachable
PC address, not the bind wildcard. No APK or network v0.4 change is needed.

`service.mailbox()` exposes negotiated target/fresh source and explicit
`request_calibration(AppAnchor, spatial_revision, now_pc)` control. A composition
root must request that correspondence; the CLI does not pick a PC reference,
auto-align the first packet or provide an operator UI. The provider independently
checks/solves the declared pair and adopts it for its exact native target.
One newest sample plus one offer are retained; a consumed control revision is
a high-water mark, not an installation confirmation. Disconnect, lost mapping
or source/target replacement revokes prior offers. Controller poses are included,
not controller actions. This profile does not feed the synthetic-only layer.

Fixed reports split publication/busy/rejected/clear counts and service connections,
errors and `completed_connection_requests` (requests only from cleanly completed
connections, not all received traffic). The separate-process own-provider proof
passes without a Quest; live calibrated Quest activation is still pending.
See [RFC-0004](../../docs/rfcs/RFC-0004-CALIBRATED-LOCAL-HANDOFF.md) and
[CAL-4 results/limits](../../docs/plans/CAL4_LOCAL_HANDOFF_RESULTS.md).

### Existing synthetic/raw pose IPC

`PoseIpcService` serves one newest pose from a separate local worker without
blocking the receiver. Its socket must reside in an existing same-user private
directory (mode 0700); it refuses to overwrite an existing path and removes
only its own socket inode at shutdown. One client and one request/reply are
the initial scope. Worker connect/I/O/shutdown are bounded; no FIFO is added.

The finite device-free fixture publishes a constant synthetic head pose already
expressed in a declared app space, with fresh absolute host timestamps:

```sh
cargo run -p snail-server -- pcvr-pose-fixture <private-dir/pose.sock> 10 5 1
```

Arguments after the path are duration seconds (1–600), interval milliseconds
(1–1000), and nonzero logical source-space ID; defaults are 10, 5 and 1. This
does not invoke OpenXR or start any headset/runtime. The actual API-layer
worker and callbacks are exercised automatically by `pcvr-lab host-check`.

`m9-ipc-tracking` connects the existing M6 receiver/`RuntimeTrackingBridge` to
`IpcTrackingSink` while preserving Quest pose and clock provenance:

```sh
cargo run -p snail-server -- m9-ipc-tracking 127.0.0.1:39451 127.0.0.1:39452 <private-dir/pose.sock> 1 1 1 60
```

The three required numbers are source-space ID, reference generation and
spatial revision. These are binding identities, **not calibration**. Samples
remain `QuestM6` in Quest `LOCAL`; the layer's `synthetic-v1` profile rejects
them. Generation mismatch, missing mapping, expiry and disconnect invalidate
prior tracking. Actual Quest→app calibration/device coexistence remains open;
no device test was performed for this prototype.

See [the host-only prototype and limits](../../docs/plans/PCVR_HOST_PROTOTYPE.md).

The subsequent [own-provider/GPU experiment](../../docs/plans/PCVR_PROVIDER_GPU_PLAN.md)
captures and hardware-encodes finite frames in `pcvr-lab`, not this server.
The provider/layer→server frame-resource channel and persistent live encoder
remain pending. Quest→PC calibration is the owner-prioritized task; its new
local profile is separate and does not change the synthetic-only pose profile.

M7 adds an explicit synthetic transport profile without adding a codec or PC
runtime. It waits for a matching `StreamReady`, then emits one deterministic
4 KiB opaque frame for each newly accepted Quest tracking sample. Each frame
keeps its PC-assigned `FrameId` and the Quest-authored target/pose timestamps.
UDP `WouldBlock` drops the affected fragment and never creates a retry queue.

```sh
cargo run -p snail-server -- m7-synthetic 0.0.0.0:39451 0.0.0.0:39452 300 60
```

For the deterministic M7-4 loss/recovery qualification only, append
`qualification`. This omits one known fragment and later reorders/duplicates
known fragments; the default remains `none`:

```sh
cargo run -p snail-server -- m7-synthetic 0.0.0.0:39451 0.0.0.0:39452 300 60 qualification
```

`recovery-retry` additionally delays only the first requested recovery frame
by 30 ms so the Quest-side 250 ms request retry can be qualified
deterministically. It is a finite laboratory fault, not production pacing.

The final two arguments are frame count and total process lifetime. They
default to 300 frames and 60 seconds. `SYNTHETIC_LAB` is an opaque validation
format, not a production video codec.

## M8 finite AVC source

`m8-avc-fixture` replays the existing eight-unit all-IDR AVC Baseline 320x180 asset:

```sh
cargo run -p snail-server -- m8-avc-fixture 0.0.0.0:39451 0.0.0.0:39452 8 60
```

This explicit profile advertises only AVC, requires matching readiness and
accepted tracking, and sends at most 30 frames/s without a pacing backlog.
The AVC lab sender waits for a valid session clock mapping and drops tracking
samples whose conservative target lead (after receive age and mapping
uncertainty) is at most 8 ms. The final report counts both unmapped and
short-lead skips; these are not queued for later transmission. This avoids
sending frames already too close to the Quest presentation deadline, at the
cost of delaying first video after a new session. M7 synthetic behavior is
unchanged.
Frame count is 1–18,000; counts above the selected source's unit count repeat
that finite AVC table with fresh protocol frame IDs. The 18,000-frame cap
allows at most ten minutes at the existing 30 Hz maximum cadence for a bounded stability preflight;
the separate run-duration bound still stops the sender. This does not create
a live encoder, new video content, or a 72/90 Hz video stream. M7 impairment
modes are rejected. For the bounded AVC
fault test,
`avc-qualification` omits frame 5 fragment 1 and reorders/duplicates frame 8
fragments without truncating larger access units:

```sh
cargo run -p snail-server -- m8-avc-fixture 0.0.0.0:39451 0.0.0.0:39452 32 60 avc-qualification
```

`avc-late-frame` is a separate deterministic deadline test: it waits 30 ms
before sending frame 5, so a timely Quest receiver should reject that frame
and still accept later independent IDR units. The delay blocks only this
finite laboratory sender, never the Quest decoder or XR thread.

Each complete access unit is independently decodable, checked against a 64 KiB bound, and fragmented into
datagrams no larger than 1,200 bytes. UDP `WouldBlock` is still a drop, not a
retry queue. Protocol session, stream, revision, frame identity and Quest
target/pose metadata use the existing wire contracts. Source time means replay
emission, not capture or encoding time; fixture pixels were not rendered from
the reported pose. Recovery frame IDs can differ from embedded fixture labels.

The server adds only the existing local `snail-codec` dependency to parse the
embedded Annex B asset once at binding. It references the existing Quest asset
instead of maintaining a second copy; packaging the server therefore currently
requires that workspace asset. No Android dependency, live encoder or PC XR
runtime is introduced. Older M7-only Quest builds advertise only
`SYNTHETIC_LAB` and are rejected by this AVC profile; current
`avc-native-sink` Quest builds can negotiate it. This all-IDR source does not
establish end-to-end PCVR streaming or reference-dependent recovery.

`m8-avc-dependent` is a separate 16-unit Baseline Annex B lab asset with two
closed GOPs (IDR, seven P frames, IDR, seven P frames). It loops with fresh
protocol frame IDs. The `avc-qualification` impairment omits a fragment from
protocol frame 5, which is a reference P frame in this profile. On a
`KeyframeRequest`, the sender restarts at access unit 0 (real IDR), rather
than merely setting a keyframe metadata flag on a P frame. Subsequent P
units follow that IDR. This remains a finite test source, not a live encoder.

```sh
cargo run -p snail-server -- m8-avc-dependent 0.0.0.0:39451 0.0.0.0:39452 32 60 avc-qualification
```

For controlled deadline-margin comparisons, both AVC commands accept an
optional final `min-lead-ms` argument (8–16; default 8) after the impairment.
It changes only the server's conservative tracking admission threshold, not
Quest's deadline or the video source. The final report includes
`avc_tracking_pacing_skips` alongside mapping/short-lead skips so a higher
threshold cannot be mistaken for a latency improvement if it merely suppresses
frames. The fixed `avc_conservative_lead_buckets` histogram counts mapped
post-pacing tracking by conservative lead (<8, 8–10, 10–12, 12–16, >=16 ms),
including short-lead rejections. Quest's assembly report likewise counts
accepted fragment and completed-frame slack, plus late-fragment overrun, in
<2, 2–5, 5–10 and >=10 ms buckets relative to its deadline. These counters
allocate no per-packet history and are diagnostic, not a latency policy.
For example, a 10 ms dependent-AVC run:

```sh
cargo run -p snail-server -- m8-avc-dependent 0.0.0.0:39451 0.0.0.0:39452 3600 180 none 10
```

For a separate gate test, `avc-deferred-recovery` uses the same frame-5
fragment loss but emits two further P units after receiving the keyframe
request, before restarting at an actual IDR. This is limited to the dependent
fixture and tests receiver suppression of unusable P frames; it is not a
production recovery policy.

```sh
cargo run -p snail-server -- m8-avc-dependent 0.0.0.0:39451 0.0.0.0:39452 32 60 avc-deferred-recovery
```

`avc-whole-frame-loss` omits every UDP fragment of reference P frame 5.
No receiver assembly slot can expire for that frame, so this specifically
qualifies conservative recovery from a gap between completed AVC frame IDs:
this fault requires at least eight attempted frames.

```sh
cargo run -p snail-server -- m8-avc-dependent 0.0.0.0:39451 0.0.0.0:39452 32 60 avc-whole-frame-loss
```

`avc-recovery-retry` omits complete reference frames 5, 7, 9, 11, 13 and 15.
After the first keyframe request, it keeps sending P access units for ten frame
opportunities before an actual IDR, while not restarting that delay on retry
requests. This deterministic fixture is intended to expose Quest-side request
coalescing and retry accounting; it is not a competing-flow or congestion
qualification. It requires at least 24 attempted frames so the source has
room after the delayed recovery.

```sh
cargo run -p snail-server -- m8-avc-dependent 0.0.0.0:39451 0.0.0.0:39452 32 20 avc-recovery-retry
```

The fixture assigns consecutive IDs to attempted access units. A future live
source may skip IDs before transmission; the Quest's AVC gap detector will
still request IDR conservatively, and the gap alone does not establish which
codec dependency was lost.

The checked-in asset `assets/m8_avc_dependent.h264` is 54,248 bytes and has
SHA-256 `64eb2e822c17bac312c99b6874f6d534def0f4ff02aae5e6f6366527f3c47b8c`.
It was generated from the workspace root with:

```sh
ffmpeg -hide_banner -loglevel error -f lavfi -i 'testsrc2=size=320x180:rate=30' \
  -frames:v 16 -pix_fmt yuv420p -c:v libx264 -preset ultrafast \
  -profile:v baseline \
  -x264-params 'keyint=8:min-keyint=8:scenecut=0:bframes=0:open-gop=0:aud=1:repeat-headers=1' \
  -f h264 apps/snail-server/assets/m8_avc_dependent.h264
```

No FFmpeg binary or library is needed at runtime.

## Long-running server (`serve`)

```bash
cargo run --release -p snail-server -- serve
```

`serve` is the product server (UX-6; desktop mode since UX-11). It is
`pcvr-zero-copy` with fixed defaults instead of positional arguments:

- listens on `0.0.0.0` TCP 39451 / UDP 39452 (`--bind`, `--control-port`,
  `--realtime-port`);
- keeps `pose.sock` and `frame.sock` in `~/.local/share/snailxr/run` (or
  `$XDG_RUNTIME_DIR/snailxr` without `HOME`), the first place `vrclient`
  looks, so the Steam launch options need no socket variables (`--ipc-dir` to
  change it). Proton games run inside `pressure-vessel`, which shares the home
  directory but not `$XDG_RUNTIME_DIR`. A socket left by a killed server is
  removed; a live one is an error;
- starts from the `run_pcvr_server.sh` values (1600×1792 per eye at 90 Hz,
  70 Mbps, Auto-DRS off), then loads `~/.config/snailxr/server.conf`, then
  the flags. `save` writes that file. All `pcvr-zero-copy` stream flags work;
- accepts one headset after another and runs until `quit` on stdin;
- announces itself on the LAN: a beacon on UDP 39450 every second and a reply
  to each headset probe (`--name`, default the host name;
  `--discovery-port`; `--no-discovery`). The beacon says when a headset is
  connected. The server ID is created once in `~/.config/snailxr/server_id`.
- shows the desktop while no VR application is connected (UX-11): it talks to
  `snail-capture` on `$XDG_RUNTIME_DIR/snailxr/capture.sock` (`--capture-socket`;
  `--no-desktop` turns desktop mode off) and, with a v0.7 headset that
  negotiated `DESKTOP_V1`, streams the monitor as mono frames at the
  headset's rate (at most the monitor's). The monitor list goes to the headset
  as `SourceList` and `SourceSelect` switches it. When `vrclient` connects to
  `frame.sock` the stream switches to the game; when it leaves, back to the
  desktop. Without the helper, or with older headsets, `serve` behaves as
  before.

Desktop frames are encoded at the monitor's size when it fits 4096×2160 (one
stream pixel per desktop pixel). The compute pass that converts them to NV12
is the explicit, measured copy out of the compositor's buffer (ADR-0010):
`gpu_vk_compose` in `TELEM` is its time. The hardware cursor plane is drawn
over the desktop in that same pass. Overlay planes (direct scanout of a
fullscreen window or video) are not captured; the server says so once.
Scanout buffers are imported with their DRM modifier after asking Vulkan
whether it can sample it; on the Arc A750 the
`I915_FORMAT_MOD_4_TILED_DG2_RC_CCS_CC` buffers of Hyprland can, so the
VA-API VPP fallback planned for CCS is not needed there.

## Live Zero-Copy PCVR + Auto-DRS (`pcvr-zero-copy`)

`pcvr-zero-copy` connects Canal A (`PoseInputIpcService`) and Canal B
(`FrameIpcHostService`, Vulkan DMA-BUF compute + VA-API H.264) directly to
`snail-vrclient` and Quest 3S (`video=pcvr-avc-sbs`, `optics=headset`):

- **Auto-DRS + GPU Lanczos-2 / CAS:** Windowed `p95` budget control
  (`--auto-drs` / `--no-auto-drs`, `--resample lanczos|bilinear-cas|bilinear|sgsr`,
  `--min-scale`, `--max-scale`) dynamically scales OpenVR
  `GetRecommendedRenderTargetSize()` and pushes GPU compute Lanczos-2 + CAS
  sharpening inside the fixed-canvas VA-API shader without restarting the
  stream. `sgsr` upscales with Snapdragon Game Super Resolution 1 (edge
  direction) instead; like the others it does nothing at 100 % or above
  (licence in `crates/snail-gpu/THIRD_PARTY_LICENSES.md`).
- **Live settings (stdin and headset):** every change goes through one
  applier (`snail_server::control`). Type `help` for the list; `settings`
  prints each setting with its value, range and how it applies. A v0.7
  headset uses the same applier over the control channel (`SETTINGS_V1`):
  `SettingsQuery` gets the snapshot, `SettingsUpdate` is applied as one batch
  and answered with `SettingsResult`, and every new revision (also from
  stdin) is pushed as a fresh `SettingsSnapshot`. Headset changes are logged
  with a `QUEST` prefix. v0.5/v0.6 headsets never see these messages.

  | Command | Setting | Applies |
  |---|---|---|
  | `r <w> <h> [hz] [bps]` | eye size, refresh, bitrate | new `StreamStart` + IDR |
  | `bitrate <mbps>` | target bitrate, 1–100 (decimals allowed); ABR steps down from it | live |
  | `abr on\|off` | adaptive bitrate | live |
  | `scale <pct>` | manual render scale inside the DRS bounds (pauses Auto-DRS) | live |
  | `drs on\|off` | Auto-DRS | live |
  | `drs <min%> <max%>` | Auto-DRS bounds, 50–150 | live |
  | `resample lanczos\|bilinear-cas\|bilinear\|sgsr` | resampling filter | live |
  | `codec auto\|avc\|hevc` | preferred codec | next launch |
  | `set <name> <value>` | any setting by its `server.conf` name | — |
  | `save` / `status` / `help` | write `server.conf` / telemetry / commands | — |
  | `quit` | end the session cleanly and stop the server | — |
  | `ssw off\|auto\|locked-half\|adaptive` | SSW mode, setting 15 (below) | live |
  | `ssw-record <dir> [s] [delay]` / `ssw-record [stop]` | SSW frame recorder (below) | — |

  A bad value is rejected with the valid range and the stream keeps the
  previous one.
- **`server.conf`:** `--config <path>` loads settings from a `key=value` file
  (`version=1`); flags on the command line win over it. `save` writes the
  current settings there, or to `~/.config/snailxr/server.conf` when no
  `--config` was given. Unknown keys are ignored and kept when saving, and a
  bad value is a warning, never a startup failure.

  ```ini
  version=1
  bitrate_mbps=70
  render_scale=100
  eye_width=1600
  eye_height=1792
  refresh_hz=90
  codec=auto
  abr=on
  auto_drs=off
  drs_min_scale=70
  drs_max_scale=100
  resample=lanczos
  ```
- **Offline sampling check:** `cargo run -p snail-server -- sampling-tool 1280 720 700 lanczos 10`.
- **Real hardware helper scripts (`tools/`):**
  - `tools/build_vrclient_runtime.sh [--activate|--restore]`
  - `tools/build_quest_apk.sh [--install <pc-lan-ip>]`
  - `tools/run_pcvr_server.sh`

## SSW motion fields (`--ssw`, settings 15–17)

The live PCVR path estimates head-compensated scene motion on the GPU and
sends it to the headset as `MotionFieldChunk` datagrams (SSW plan PR-6,
RFC-0007), and the headset mesh-warps the frame on screen on refreshes
without a new real frame (PR-8).

```bash
cargo run --release -p snail-server -- serve --ssw auto              # or in server.conf: ssw_mode=auto
# on stdin while it runs:
ssw auto            # or off; `set ssw_budget_kbps 3000`
status              # ends with an SSW line
```

- **`auto` by default** (RFC-0007 §3, decision S1): the game keeps its full
  rate and the headset only synthesizes refreshes whose real frame is late
  or lost. `ssw off` stops estimating. `locked-half` and `adaptive` pace
  `snail-vrclient` at half the display rate while the headset synthesizes
  every other refresh.
- Only for headsets that negotiated `SSW_V1` on a v0.8 session; others never
  see settings 15–17 nor receive fields, and nothing is estimated for them.
- Per game frame: after composition the frame thread submits the
  `GpuMotionEstimator` (halving the NV12 luma + 3DRS, one submission) and
  encodes while it runs; after the video is published it collects the
  estimate (`me_gpu_ms` in `status`), applies the budget rule (encoding 1 →
  32-px blocks → no field; `ssw_budget_kbps`, 250–8 000, default 2 000) and
  hands the field to the network thread, which sends its chunks right after
  the video. No field for keyframes, for render intervals outside
  1–100 ms, or when the frame was not published (the chain restarts so the
  headset never gets a `prev_frame_id` it does not have).
- `SswTelemetry` from the headset is shown in the `status` SSW line.
- `ssw_estimator=headset` (setting 17) is rejected until PR-12.

## SSW frame recorder (`--ssw-record`)

Records what the headset receives, at full rate, as **recording format v1**
of `labs/ssw-lab` (SSW plan PR-4), so the spacewarp can be tuned offline on
real game content:

```bash
# 10 s, starting 60 s after the game's first frame (time to get into a world)
cargo run --release -p snail-server -- serve --no-auto-drs \
  --ssw-record ~/ssw/vrchat-1 --ssw-record-seconds 10 --ssw-record-delay 60
# or, while serve runs, on stdin:
ssw-record ~/ssw/vrchat-2 10 5     # 10 s, 5 s from now-ish (next game frame)
ssw-record                         # progress
ssw-record stop                    # end early; what was written stays valid
# then, on any machine:
cargo run --release -p ssw-lab -- recording ~/ssw/vrchat-1
```

- After each game frame is encoded and sent, the worker copies the
  composited **luma** (Y plane of the NV12 surface, both eyes side by side)
  back from the GPU (`ZeroCopyVaapiSession::read_last_luma`). A writer
  thread halves it with a 2×2 box per eye (the ½-res luma the SSW estimator
  uses), writes `NNNNNN.pgm` and appends the frame's `frame_id`,
  `render_pose_time`, `config_revision`, `reference_space_generation` and
  `render_pose` to `manifest.txt`, flushed every frame.
- Cost while recording: one synchronous GPU copy plus a CPU read of
  `2 × eye_width × eye_height` bytes on the frame thread, *after* the frame
  is sent. Nothing runs when no recording is armed.
- Disk: ≈ 1.4 MB per frame at 1600×1792 per eye, so 10 s at 90 Hz is about
  1.3 GB. Lengths are 1–60 s; the directory must be new or empty.
- The recording **stops** rather than leave holes: when the disk falls 12
  frames behind, when the stream is resized (Auto-DRS resizes too, hence
  `--no-auto-drs`), or when a readback fails. Frames reusing the previous
  render pose time are skipped and counted (the lab needs strictly
  increasing times). Idle/fade frames without a game submit are not
  recorded.
- The eye FOV written to the manifest is the `snail-vrclient` default
  (Quest 3S), the same the compositor uses. If `SNAILXR_FOV_LEFT/RIGHT` were
  set for the game, edit the two `eye` lines of the manifest.

## Checks

From the workspace root, check this package with:

```sh
cargo fmt --all -- --check
cargo clippy -p snail-server --all-targets --all-features -- -D warnings
cargo test -p snail-server
```
