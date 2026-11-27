# RFC-0008 — Audio bidireccional v0.9 y dispositivos virtuales (`snailXR (Audio)` y `snailXR (Microphone)`)

- Estado: aceptado por el dueño, 2026-11-22.
- Protocolo: **v0.9** (`PROTOCOL_MINOR = 9`, `AUDIO_MINOR = 9`), capacidades `AUDIO_V1` y `MIC_V1`.
- Decisiones asociadas: [ADR-0012](../decisions/ADR-0012-LINUX-VIRTUAL-AUDIO-DRIVERS-AND-QUEST-AAUDIO.md).

## 1. Objetivo

Añadir transmisión de audio en tiempo real en ambos sentidos entre el PC Linux (`snail-server`) y el visor Meta Quest (`snail-quest`), tanto en modo escritorio como en juegos PCVR (SteamVR/OpenVR vía Proton, p. ej. VRChat):

1. **Downlink (PC → Quest):** todo el sonido del PC dirigido al dispositivo virtual **`snailXR (Audio)`** se captura en tramas de `5 ms` (`48 kHz`, estéreo, `PCM16`) y se reproduce con baja latencia en los altavoces/auriculares del Quest.
2. **Uplink (Quest → PC):** la voz capturada del micrófono del Quest (`48 kHz`, mono, `PCM16`, con cancelación de eco acústico `VOICE_COMMUNICATION` del DSP del visor) se envía en tramas de `5 ms` y se inyecta en el micrófono virtual **`snailXR (Microphone)`** del PC.
3. **Conmutación automática:** al iniciar sesión con un visor que negocia audio, el servidor selecciona automáticamente `snailXR (Audio)` y `snailXR (Microphone)` como salida y entrada por defecto del sistema Linux, y restaura los dispositivos previos del usuario al desconectar o cerrar el servidor.

## 2. Contrato de protocolo v0.9 (`crates/snail-protocol`)

Siguiendo las reglas de compatibilidad de [RFC-0006](RFC-0006-PROTOCOL-NEGOTIATION-SETTINGS-DESKTOP.md):

### 2.1 Capacidades (`CapabilityFlags`)

| Bit | Nombre | Minor | Significado |
| ---: | --- | ---: | --- |
| `1 << 10` | `AUDIO_V1` | 9 | Envío/recepción de `AudioPacket` con `direction = Downlink` (PC → Quest) |
| `1 << 11` | `MIC_V1` | 9 | Envío/recepción de `AudioPacket` con `direction = UplinkMic` (Quest → PC) |

Separar `AUDIO_V1` y `MIC_V1` garantiza que un visor sin permiso `RECORD_AUDIO` (o un servidor con micrófono deshabilitado) pueda seguir negociando y reproduciendo el audio del PC.

### 2.2 Mensaje `AudioPacket` (`MessageType::AudioPacket = 31`)

Datagrama UDP no fiable en tiempo real (`Channel::Audio` / `Channel::Telemetry`). Cada paquete contiene una trama PCM completa e independiente de `5 ms` (`240` muestras por canal a `48 kHz`), por lo que cabe en un único datagrama LAN (`<= 1,420 B`) sin fragmentación ni reensamblado multi-paquete.

Cabecera fija de **16 bytes** (`AUDIO_PACKET_HEADER_LEN = 16`), seguida inmediatamente de `payload`:

| Offset | Tamaño | Campo | Regla |
| ---: | ---: | --- | --- |
| 0 | 4 | `sequence u32` | Secuencia monotónica por dirección (`Downlink` y `UplinkMic` llevan contadores independientes) |
| 4 | 4 | `stream_id u32` | `StreamId` no nulo de la generación activa |
| 8 | 1 | `direction u8` | `0 = Downlink` (PC → Quest), `1 = UplinkMic` (Quest → PC) |
| 9 | 1 | `codec u8` | `1 = PcmS16Le` (16-bit signed little-endian PCM intercalado) |
| 10 | 1 | `channels u8` | `1` (mono) o `2` (estéreo) |
| 11 | 1 | `reserved u8` | Debe ser `0` |
| 12 | 2 | `sample_rate_hz u16` | Frecuencia en Hz (`48,000` en v0.9) |
| 14 | 2 | `frame_samples u16` | Muestras por canal en este paquete (`48..=340`; por defecto `240` = `5 ms`) |
| 16 | `N` | `payload [u8]` | Exactamente `frame_samples * channels * 2` bytes para `PcmS16Le` (`960 B` estéreo 5 ms, `480 B` mono 5 ms) |

Tamaño total en el cable con envoltorio (`32 B`):
- **Downlink estéreo 5 ms:** `32 + 16 + 960 = 1,008 bytes` (`1,536 kbps` de carga útil).
- **Uplink micrófono mono 5 ms:** `32 + 16 + 480 = 528 bytes` (`768 kbps` de carga útil).
- **Máximo permitido (`340` muestras estéreo):** `32 + 16 + 1,360 = 1,408 bytes <= 1,420 bytes` (`LAN_DATAGRAM_BYTES`).

### 2.3 Ajustes en vivo (`SettingId` 18–21 sobre `SETTINGS_V1`)

| ID | Nombre (`SettingId`) | Clave `server.conf` | Tipo | Rango / Opciones | Por defecto | Aplicación |
| ---: | --- | --- | --- | --- | --- | --- |
| 18 | `AUDIO_ENABLED` | `audio` | `Bool` | `on \| off` | `true` (`on`) | `Live` |
| 19 | `AUDIO_VOLUME_PERCENT` | `audio_volume` | `U32` | `0..=150`, paso `5` (%) | `100` | `Live` |
| 20 | `MIC_ENABLED` | `mic` | `Bool` | `on \| off` | `true` (`on`) | `Live` |
| 21 | `MIC_GAIN_PERCENT` | `mic_gain` | `U32` | `0..=200`, paso `5` (%) | `100` | `Live` |

Los ajustes 18–19 se incluyen en `SettingsSnapshot` cuando la sesión negocia `AUDIO_V1`; los ajustes 20–21 cuando negocia `MIC_V1`.

## 3. Jitter Buffer acotado, PLC y compensación de deriva (`crates/snail-audio`)

- **Capacidad fija:** `16` tramas (`80 ms` techo absoluto). Si el productor supera la capacidad, se descarta la trama más antigua (`overruns += 1`) para impedir acumulación de latencia.
- **Pre-roll:** `3` tramas (`15 ms`) antes de iniciar el drenado tras arranque o tras un vaciado completo.
- **Packet Loss Concealment (PLC):** si falta 1 o 2 paquetes en secuencia o el búfer queda vacío momentáneamente, se sintetizan hasta `2` tramas (`10 ms`) atenuando progresivamente la última trama válida con fundido cruzado lineal (*crossfade*) hacia silencio (`plc_frames += 1`), evitando chasquidos.
- **Compensación de deriva de reloj (*clock drift*):**
  - Umbral alto: `> 6` tramas (`30 ms`) durante `4` lecturas seguidas → interpola/consume `1` muestra extra en la trama saliente (`drift_drops += 1`).
  - Umbral bajo: `<= 1` trama (`5 ms`) durante `8` lecturas seguidas → interpola/estira `1` muestra en la trama saliente (`drift_inserts += 1`).

## 4. Criterios de aceptación

1. **Compatibilidad:** la matriz `0.5..=0.9` pasa en `cargo test -p snail-protocol`; sesiones `<= 0.8` nunca reciben `AudioPacket` ni ven los ajustes 18–21.
2. **Dispositivos virtuales en Linux:** `snail-server serve` (y `snail-server audio-check`) registra **`snailXR (Audio)`** (sink `48 kHz` estéreo) y **`snailXR (Microphone)`** (source real `media.class=Audio/Source`, `device.class=sound`, visible en Proton/VRChat), conmuta por defecto al conectar el visor y restaura los dispositivos originales al salir.
3. **Latencia y estabilidad:** latencia de búfer objetivo de `15–20 ms`, cero asignaciones de memoria en el camino de audio por paquete y cero crecimiento de cola en pruebas de deriva prolongada.
