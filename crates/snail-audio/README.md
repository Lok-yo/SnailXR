# snail-audio

Bidirectional real-time audio engine and virtual device drivers for SnailXR
([RFC-0008](../../docs/rfcs/RFC-0008-BIDIRECTIONAL-AUDIO-AND-VIRTUAL-DRIVERS.md),
[ADR-0012](../../docs/decisions/ADR-0012-LINUX-VIRTUAL-AUDIO-DRIVERS-AND-QUEST-AAUDIO.md)).

## Responsibilities

- **`dsp`** (`#![forbid(unsafe_code)]`): Allocation-free `PCM16` (`S16LE`) digital volume/gain scaling with soft-knee saturation, mono/stereo channel conversion, peak/RMS dBFS measurement, and a deterministic 48 kHz sine generator.
- **`jitter`** (`#![forbid(unsafe_code)]`): Bounded 16-slot (`80 ms`) `AudioJitterBuffer` with `15 ms` (3-frame) target pre-roll, 2-frame decayed linear crossfade Packet Loss Concealment (PLC), and `±1`-sample clock drift compensation at sustained low/high watermarks.
- **`linux`**: Manages the Linux PipeWire / PulseAudio virtual speaker sink **`snailXR (Audio)`** (`snailxr_audio`) and virtual microphone source **`snailXR (Microphone)`** (`snailxr_microphone`, backed by `module-remap-source` with `device.class="sound"` and `media.class="Audio/Source"` so Proton/Wine and VRChat detect it as a real hardware microphone), automatic default sink/source switching on headset connect/disconnect, and runtime `dlopen("libpulse-simple.so.0")` 5 ms PCM streaming.
- **`android`**: Low-latency Android NDK `AAudio` (`dlopen("libaaudio.so")`) output stream (`AAUDIO_USAGE_GAME`) and voice-communication microphone input stream (`AAUDIO_INPUT_PRESET_VOICE_COMMUNICATION` for hardware AEC and noise suppression on Quest 3S).
