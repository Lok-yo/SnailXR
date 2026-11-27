# ADR-0012 — Drivers de audio virtuales en Linux (`snailXR (Audio)` / `snailXR (Microphone)`) y `AAudio` NDK en Quest

- Estado: aceptado por el dueño, 2026-11-22.
- Alcance: `crates/snail-audio`, `apps/snail-server`, `apps/snail-quest`, `crates/snail-vrclient`.
- Especificación: [RFC-0008](../rfcs/RFC-0008-BIDIRECTIONAL-AUDIO-AND-VIRTUAL-DRIVERS.md).

## Contexto

SnailXR transmite vídeo PCVR y escritorio de extremo a extremo, pero carece de audio y micrófono. En Linux (PipeWire con `pipewire-pulse` / PulseAudio) y con juegos de Windows ejecutándose bajo Steam Proton (`pressure-vessel` + `winepulse.drv`), existen tres problemas habituales al crear dispositivos virtuales de audio para VR:

1. **Visibilidad del micrófono en Proton/VRChat:** si solo se crea un `module-null-sink` y se pretende usar su `.monitor` como micrófono, PulseAudio/PipeWire lo etiqueta con `device.class = "monitor"`. Tanto `winepulse.drv` (Proton) como VRChat y Discord filtran y ocultan las fuentes de clase `monitor`, dejando al usuario sin micrófono seleccionable.
2. **Acoplamiento de compilación:** enlazar contra `libpulse`, `libpipewire` o `oboe` en tiempo de compilación complica la compilación cruzada y el CI sin hardware.
3. **Eco acústico en el visor Quest:** los altavoces abiertos del Meta Quest 3S se acoplan físicamente con los micrófonos integrados del visor si el stream de entrada no activa el preprocesado de voz del DSP.

## Decisión

### 1. Dos dispositivos virtuales con identidad explícita en Linux

1. **`snailXR (Audio)` (Sink virtual de salida):**
   - Módulo: `module-null-sink` con `sink_name=snailxr_audio`, `rate=48000`, `channels=2`, `format=s16le`.
   - Propiedades: `device.description='snailXR (Audio)'`, `node.description='snailXR (Audio)'`, `device.icon_name='audio-headset'`.
   - Captura: `snail-server` lee bloques PCM de `5 ms` (`960 B`) desde `snailxr_audio.monitor`.

2. **`snailXR (Microphone)` (Source virtual de entrada real, no-monitor):**
   - Módulo puente interno: `module-null-sink` con `sink_name=snailxr_mic_bridge`, `rate=48000`, `channels=1`, `format=s16le`.
   - Módulo de fuente: `module-remap-source` (con alternativa `module-virtual-source`) sobre `master=snailxr_mic_bridge.monitor` con `source_name=snailxr_microphone`, `rate=48000`, `channels=1`, `format=s16le`, `remix=no`.
   - Propiedades: `device.description='snailXR (Microphone)'`, `node.description='snailXR (Microphone)'`, `device.class='sound'`, `media.class='Audio/Source'`, `device.icon_name='audio-input-microphone'`.
   - Inyección: `snail-server` escribe el PCM de micrófono recibido del Quest en `snailxr_mic_bridge`.

3. **Conmutación automática y restauración limpia:**
   - Antes de crear o activar los dispositivos, el gestor lee el sink y source por defecto actuales (`pactl get-default-sink` / `get-default-source`).
   - Cuando una sesión negocia `AUDIO_V1` / `MIC_V1`, conmuta automáticamente el sink por defecto a `snailxr_audio` y el source por defecto a `snailxr_microphone`.
   - Al terminar la sesión o cerrarse `snail-server`, restaura los dispositivos previos del usuario y descarga los módulos creados.
   - En `snail-vrclient`, `IVRSystem::GetStringTrackedDeviceProperty` expone `Prop_Audio_DefaultPlaybackDeviceId_String` (`"snailXR (Audio)"`) y `Prop_Audio_DefaultRecordingDeviceId_String` (`"snailXR (Microphone)"`).

### 2. Carga dinámica (`dlopen`) sin dependencias externas de Cargo

- **Linux:** `crates/snail-audio` carga `libpulse-simple.so.0` mediante `libc::dlopen` en tiempo de ejecución (siguiendo el mismo patrón probado por `crates/snail-gpu` para `libva.so` y `libcuda.so`).
- **Android (Quest):** `crates/snail-audio` carga `libaaudio.so` del NDK de Android mediante `libc::dlopen`, configurando:
  - Salida con `AAUDIO_PERFORMANCE_MODE_LOW_LATENCY` y `AAUDIO_USAGE_GAME`.
  - Entrada de micrófono con `AAUDIO_PERFORMANCE_MODE_LOW_LATENCY` y `AAUDIO_INPUT_PRESET_VOICE_COMMUNICATION` (activa la cancelación de eco acústico AEC y supresión de ruido en el DSP de Qualcomm del Quest).

## Consecuencias

- **A favor:**
  - `snailXR (Audio)` y `snailXR (Microphone)` aparecen como altavoces y micrófono reales tanto en el escritorio Linux (Hyprland / `pavucontrol`) como dentro del contenedor `SteamLinuxRuntime_sniper` / Proton / VRChat.
  - Cero nuevas dependencias en `Cargo.lock`; `cargo test --workspace` compila y pasa en cualquier máquina sin cabeceras C adicionales.
  - Si `libpulse-simple.so.0` o `pactl` no están disponibles en un entorno de CI headless, el servidor degrada limpiamente a vídeo sin abortar la sesión.
- **En contra:**
  - `pa_simple_read` / `pa_simple_write` son llamadas bloqueantes por stream; se aíslan en dos hilos dedicados (`snailxr-audio-tx` y `snailxr-audio-rx`) comunicados con el worker de red mediante colas acotadas no bloqueantes.
