# headset-sim

Headless simulated SnailXR headset client (`discover`, `run`) and Linux IPC synthetic VR application (`mock-vr`) for testing SnailXR end to end without wearing a Quest 3S headset.

## Capabilities

- **`discover`**: Sends `SNXD` LAN/localhost discovery probes and lists advertised servers, IDs, ports, busy state, and negotiated protocol minor.
- **`run` (default subcommand)**:
  - Connects over TCP control + UDP realtime sockets with v0.8 → v0.5 handshake version fallback.
  - Runs 4-probe fast clock sync + ongoing probes, heartbeats, and 90 Hz synthetic 6DoF head + Touch Plus controller poses/buttons/triggers/thumbsticks (`--motion`, `--input`, `--recenter-at-ms`).
  - Reassembles v0.5 `VideoPacket` and v0.6+ `VideoShardPacket` streams including **interleaved XOR FEC** recovery.
  - Simulates slow or lossy Wi-Fi links (`--read-mbps`, `--loss-pct`, `--burst-loss`, `--delay-ms`, `--jitter-ms`, `--decode-ms`) and reports queueing delay p50/p95/max.
  - Validates AVC/HEVC Annex B access units, records `.h264`/`.h265` (`--record`), exports per-frame CSV traces (`--csv`), pipes live video to `mpv` (`--preview`), and verifies elementary streams with `ffprobe` (`--verify-ffprobe`).
  - Exercises v0.7 `SettingsQuery` / `SettingsUpdate` (`--query-settings`, `--set`), desktop `SourceList` / `SourceSelect` (`--source`), haptics, and v0.8 SpaceWarp (`MotionFieldChunk` decode + `SswTelemetry`).
  - Supports `--interactive` live stdin REPL commands (`motion`, `input`, `button`, `recenter`, `set`, `source`, `loss`, `mbps`, `status`, `quit`).
- **`mock-vr` (Linux only)**: Connects to `pose.sock` and `frame.sock` in `--ipc-dir` (or the default `~/.local/share/snailxr/run`), uploads checkerboard stereo textures, animates UV parallax from live head poses, tracks Auto-DRS scale feedback, and optionally emits overlay layers (`--overlay`) and controller haptics (`--haptics`) without SteamVR/Proton.

## Quick Examples

```bash
# Headless integration suite (no GPU or headset required)
cargo test -p headset-sim

# Automated multi-process E2E verification
bash tools/test_without_headset.sh

# Full live GPU PCVR smoke test (requires VA-API / NVENC render node)
bash tools/test_without_headset.sh --live-gpu

# Discover running servers
cargo run -p headset-sim -- discover

# Run interactively with live mpv video window against a running `snail-server serve`
cargo run -p headset-sim -- --discover --motion figure8 --input scroll --preview --interactive
```
