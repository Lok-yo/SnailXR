# RFC-0010: Streamers — clips (replay buffer) y espejo para OBS (`STREAMERS_V1`)

- **Estado**: protocolo implementado (STR-1); servidor, plugin OBS y visor en STR-2…STR-9.
- **Protocolo**: `v0.12` (`CapabilityFlags::STREAMERS_V1 = 1 << 16`,
  `MessageType::ClipCommand = 37`, `MessageType::StreamersStatus = 38`, ajustes 29–36).
- **Plan**: [STREAMERS_CLIPS_MIRROR_PLAN.md](../plans/STREAMERS_CLIPS_MIRROR_PLAN.md).
- **Decisión de transporte del espejo**: [ADR-0013](../decisions/ADR-0013-OBS-MIRROR-OWN-SOCKET.md).

## 1. Objetivo

Dar a quien graba o transmite dos herramientas, controladas desde la burbuja «Streamers» del
menú del visor:

1. **Clips:** el servidor guarda en RAM los últimos *N* segundos (10 s – 5 min, 30 s
   recomendado) de una vista estable del juego, y los escribe a un archivo al pedirlo.
2. **Espejo para OBS:** la misma vista, entregada solo a OBS por un socket Unix privado.

Las dos están **desactivadas por defecto**. El servidor no gasta GPU ni RAM en ellas hasta que el
usuario las activa.

## 2. Contrato de red

El detalle byte a byte está en
[`WIRE_FORMAT.md`](../../crates/snail-protocol/WIRE_FORMAT.md#v012-streamers-clip-replay-buffer-and-obs-mirror).

- `ClipCommand` (visor → PC, 8 B, solo por el canal de control fiable): `sequence`, `action`
  (`1` guardar, `2` pedir informe).
- `StreamersStatus` (PC → visor, 24 B):
  - Se envía una vez tras el handshake, como mucho dos veces por segundo mientras algo cambia, y
    como respuesta a cada `ClipCommand`.
  - Un guardado recibe primero `Accepted` y después `Saved` o `Failed` con la misma
    `sequence`.
  - `codecs` indica qué codecs de clip puede usar el PC; la interfaz desactiva los demás.
- Ajustes 29–36: `CLIPS_ENABLED`, `CLIP_SECONDS`, `CLIP_QUALITY`, `CLIP_MIC`,
  `MIRROR_ENABLED`, `SPECTATOR_RESOLUTION`, `SPECTATOR_VIEW` y `CLIP_CODEC`. Todos son `Live` y el
  servidor los guarda en `server.conf`. Solo se listan a pares con `STREAMERS_V1`.

### 2.1 Compatibilidad

- Un visor o servidor sin `STREAMERS_V1` no envía ni acepta estos mensajes, y el servidor no le
  lista los ajustes. La burbuja no aparece.
- El bit `1<<15`, las etiquetas 35–36 y los ajustes 24–28 quedan reservados para los trackers
  de cuerpo estimados (`BODY_V1`), así que los dos trabajos solo comparten la versión menor.

## 3. Comportamiento del servidor

- **Vista del espectador:** ojo izquierdo sin distorsión, reproyectado por rotación a una
  orientación suavizada (cámara estable) y recortado a 16:9 u ojo completo.
  - Se pinta solo si `CLIPS_ENABLED`, o si `MIRROR_ENABLED` y OBS está conectado.
  - En modo escritorio se pausa (`PAUSED`).
- **Clips:**
  - Encoder propio con GOP de 1 s. El anillo en RAM guarda GOPs completos.
  - Guardar escribe `XDG_VIDEOS_DIR/SnailXR/SnailXR_<fecha>_<hora>.mp4`: un remux con `ffmpeg` si
    existe, o `.mov` con PCM si no.
  - Como mucho hay dos guardados en curso; un tercero responde `Busy`.
- **Espejo:** `spectator.sock` en el directorio IPC privado. Un único cliente (el plugin de OBS)
  con buffers DMA-BUF, o `memfd` como respaldo.
