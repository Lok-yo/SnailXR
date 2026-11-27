# SnailXR

Low-latency wireless PCVR streaming stack for Meta Quest headsets on Linux, built as a Rust Cargo workspace.

SnailXR provides an end-to-end Linux-to-Quest PCVR pipeline:

- **Zero-copy capture & GPU resampling:** Vulkan DMA-BUF import, Lanczos-2 / CAS / Snapdragon Game Super Resolution 1 (SGSR) compute shaders, and NV12 conversion (`snail-gpu`, `snail-vrclient`).
- **Hardware video encoding:** Zero-copy Linux VA-API (Intel/AMD) and CUDA/NVENC H.264 / HEVC / AV1 encoding with adaptive bitrate (ABR), closed-loop Auto-DRS, dynamic resolution/scale reconfiguration, and optional video FEC.
- **Standalone OpenVR runtime:** Drop-in `vrclient.so` (`snail-vrclient`) implementing `IVRSystem`, `IVRCompositor`, `IVRInput`, `IVROverlay`, and Touch Plus render models, compatible with Steam and Proton (`SteamLinuxRuntime_sniper`).
- **Native Quest OpenXR client:** Android OpenXR/Vulkan headset app (`snail-quest`, `snail-openxr-client`) with hardware `MediaCodec` + `AImageReader` → `AHardwareBuffer` decoding, native desktop layer streaming, virtual keyboard, «Rocío» liquid UI toolkit (`snail-ui`), wrist watch, and gaze recentering.
- **Synchronous SpaceWarp (SSW):** Motion field estimation on PC and mesh-warp frame synthesis on the headset (`snail-ssw`, `ssw-lab`).
- **Bidirectional audio & desktop streaming:** PipeWire / PulseAudio virtual speaker sink & microphone source on Linux, low-latency `AAudio` on Quest (`snail-audio`), and direct DRM/KMS desktop capture (`snail-capture`).
- **Streamers tools:** In-RAM replay buffer with `.mov`/`.mp4` clip recording (`snail-clip`) and a zero-copy OBS Studio mirror plugin (`integrations/obs-snailxr`).

## Workspace packages

### Applications

| Package | Purpose |
| --- | --- |
| [snail-server](apps/snail-server/README.md) | Linux PCVR host server (`serve`, ABR, Auto-DRS, SSW pacing, desktop/audio/clip host) |
| [snail-quest](apps/snail-quest/README.md) | Android Meta Quest OpenXR/Vulkan client (`com.snailxr.quest.bootstrap`) |
| [snail-capture](apps/snail-capture/README.md) | Read-only DRM/KMS desktop DMA-BUF capture helper |

### Core crates

| Package | Purpose |
| --- | --- |
| [snail-core](crates/snail-core/README.md) | Runtime-independent shared types and constants |
| [snail-protocol](crates/snail-protocol/README.md) | Wire protocol, capability negotiation, v0.1–v0.11 messages and codec tests |
| [snail-timing](crates/snail-timing/README.md) | Clock synchronization, mapping, frame timing, and deadline admission |
| [snail-telemetry](crates/snail-telemetry/README.md) | Latency windows and end-to-end telemetry snapshots |
| [snail-transport](crates/snail-transport/README.md) | Bounded TCP control and UDP realtime delivery |
| [snail-runtime](crates/snail-runtime/README.md) | Tracking boundaries and rigid Quest↔PC calibration |
| [snail-local-ipc](crates/snail-local-ipc/README.md) | Linux Unix-socket & shared-memory / DMA-BUF local IPC |
| [snail-codec](crates/snail-codec/README.md) | Runtime-neutral nonblocking decoder contract & Annex-B framing |
| [snail-gpu](crates/snail-gpu/README.md) | Vulkan compute resampling, SGSR, NV12 staging, VA-API & NVENC encoders |
| [snail-vrclient](crates/snail-vrclient/README.md) | Standalone OpenVR `vrclient.so` runtime for Steam / Proton |
| [snail-openxr-client](crates/snail-openxr-client/README.md) | Quest-facing OpenXR / Vulkan swapchain & layer integration |
| [snail-openxr-layer](crates/snail-openxr-layer/README.md) | Explicit PC OpenXR API layer |
| [snail-openxr-provider](crates/snail-openxr-provider/README.md) | Experimental PC OpenXR runtime provider |
| [snail-ssw](crates/snail-ssw/README.md) | Synchronous SpaceWarp motion field, wire codec, pacing, and mesh warp |
| [snail-audio](crates/snail-audio/README.md) | Bidirectional audio engine, jitter buffer, Pulse/PipeWire & Android AAudio |
| [snail-clip](crates/snail-clip/README.md) | Replay buffer ring and ISO-BMFF (`.mov`/`.mp4`) clip writer |
| [snail-ui](crates/snail-ui/README.md) | Dependency-free deterministic CPU/GPU UI toolkit for the «Rocío» menu |

### Integrations & labs

| Package | Purpose |
| --- | --- |
| [obs-snailxr](integrations/obs-snailxr/README.md) | «SnailXR (VR view)» OBS Studio source plugin (`spectator.sock` DMA-BUF/SHM mirror) |
| [headset-sim](labs/headset-sim/README.md) | Headless simulated headset client (`discover`, Wi-Fi/loss/FEC/SSW) and Linux `mock-vr` |
| [network-lab](labs/network-lab/README.md) | Isolated network transport, fragmentation, and impairment benchmarks |
| [pcvr-lab](labs/pcvr-lab/README.md) | Layer/provider ABI checks and opt-in GPU encoder checks |
| [pose-ipc-lab](labs/pose-ipc-lab/README.md) | Cross-process latest-pose IPC harness |
| [ssw-lab](labs/ssw-lab/README.md) | Offline SSW frame-synthesis evaluation lab |
| [timing-lab](labs/timing-lab/README.md) | Deterministic clock-sync and timing experiments |
| `openvr-abi-lab` | C++ `libopenvr_api` and headless Vulkan DMA-BUF VA-API end-to-end test suite |

## Quick start & development

Requires a current stable Rust toolchain (`rustfmt`, `clippy`). For Android APK builds, Android SDK/NDK and Gradle are required; for Linux GPU/OpenVR checks, Vulkan and VA-API (or CUDA/NVENC) drivers are used.

```sh
# Check and test all workspace crates on host
cargo check --workspace
cargo test --workspace

# Run headless E2E scenarios without a headset (or --live-gpu for Vulkan/VA-API + mock-vr)
tools/test_without_headset.sh

# Build and activate the standalone OpenVR vrclient.so runtime
tools/build_vrclient_runtime.sh --activate

# Start the PCVR host server
tools/run_pcvr_server.sh

# Build (and optionally install via adb) the Quest APK
tools/build_quest_apk.sh --release
```

Optional Linux integrations:
- **Desktop mode capture:** `tools/install_capture_helper.sh` (installs `snail-capture` with `cap_sys_admin` for DRM/KMS `GETFB2`, removable via `tools/uninstall_capture_helper.sh`).
- **OBS Studio mirror plugin:** `tools/install_obs_plugin.sh`.

## Architecture & specifications

- Protocol wire format & compatibility: [WIRE_FORMAT.md](crates/snail-protocol/WIRE_FORMAT.md), [COMPATIBILITY.md](crates/snail-protocol/COMPATIBILITY.md)
- RFCs: [docs/rfcs/](docs/rfcs/) (`RFC-0001` through `RFC-0010`)
- Architecture Decision Records: [docs/decisions/](docs/decisions/) (`ADR-0001` through `ADR-0013`)
- Streamers & OBS mirror guide: [docs/STREAMERS.md](docs/STREAMERS.md)
- Foundation specs: [SnailXR_PROTOCOL_v0.1.md](docs/SnailXR_PROTOCOL_v0.1.md), [SnailXR_NETWORKING_v0.1.md](docs/SnailXR_NETWORKING_v0.1.md), [SnailXR_TIMING_v0.1.md](docs/SnailXR_TIMING_v0.1.md), [SnailXR_LATENCY_v0.1.md](docs/SnailXR_LATENCY_v0.1.md), [ARCHITECTURE_PROJECT_STRAWBERRY_v0.1.md](docs/ARCHITECTURE_PROJECT_STRAWBERRY_v0.1.md)

## License

SnailXR is dual-licensed under the [MIT License](LICENSE-MIT) or the [Apache License, Version 2.0](LICENSE-APACHE), at your option.

Third-party components and assets retain their respective licenses:
- Snapdragon Game Super Resolution 1 shader: [crates/snail-gpu/THIRD_PARTY_LICENSES.md](crates/snail-gpu/THIRD_PARTY_LICENSES.md) (BSD-3-Clause)
- Meta Quest Touch Plus controller render models: [assets/rendermodels/touch_plus/LICENSE.md](assets/rendermodels/touch_plus/LICENSE.md) (MIT)
- Embedded UI fonts: [crates/snail-ui/assets/fonts/README.md](crates/snail-ui/assets/fonts/README.md) (SIL OFL 1.1)
