# obs-snailxr: the «SnailXR (VR view)» OBS source

Shows the stable spectator view of a SnailXR headset in OBS (RFC-0010, ADR-0013). Only this
source can see the image: SnailXR opens no window and creates no PipeWire node or camera.

## Install

```sh
tools/install_obs_plugin.sh            # native OBS and/or the OBS Flatpak
tools/install_obs_plugin.sh --uninstall
```

The script builds the plugin (`integrations/obs-snailxr/build.sh`) and installs it for the
current user, without root.
- Native OBS: `~/.config/obs-studio/plugins/snailxr-source/bin/64bit/snailxr-source.so`.
- OBS Flatpak: the same path under `~/.var/app/com.obsproject.Studio/config/`. The script also
  adds `flatpak override --filesystem=~/.local/share/snailxr/run`, so the sandbox can reach the
  socket.

Then restart OBS. Go to Sources → + → **SnailXR (VR view)**, and turn on **OBS mirror** in the
headset's Streamers bubble. The image appears while a game runs. In desktop mode it pauses on
purpose, so the monitor never shows. For audio, add the monitor of the `snailXR (Audio)` sink as
an audio source.

## How it works

- `src/snailxr_mirror.{h,c}`: the client side of `spectator.sock` (libc only).
  - `SOCK_SEQPACKET` in the server's private IPC directory. Fixed 64-byte messages: `Hello`,
    `Config`, `Buffer` (with a DMA-BUF or memfd), `Frame`, `Release` and `Bye`.
  - Same layout as `snail_local_ipc::mirror` on the server.
- `src/snailxr_source.c`: the OBS source.
  - A worker thread connects (it retries every second), receives the buffers and the frame
    notices, and sends `Release`.
  - The graphics thread imports the buffers once per configuration with
    `gs_texture_create_from_dmabuf` (zero copy) or maps the memfds (shared-memory fallback).
  - It always draws the newest frame and gives the previous one back right away.
- `src/snailxr_mirror_probe.c`: `snailxr-mirror-probe [--shm|--dmabuf] [--frames N] [socket]`
  checks the mirror without OBS. It prints the configuration, the frame rate and, in
  shared-memory mode, the centre pixel.
- `compat/simde/x86/sse2.h`: libobs' headers include SIMD Everywhere. When it is not installed,
  this shim maps it to the compiler's SSE2 intrinsics (x86 only).

The plugin is built with `-std=gnu11` and uses no glibc symbol newer than 2.34, so the same `.so`
loads in the OBS Flatpak runtime.

## Tests

`snail-server`'s `c_probe_reads_frames_on_hardware` runs the C client against a real mirror
host, in both modes:

```sh
integrations/obs-snailxr/build.sh
SNAILXR_MIRROR_PROBE=$PWD/integrations/obs-snailxr/build/snailxr-mirror-probe \
  cargo test -p snail-server --lib c_probe_reads -- --nocapture
```
