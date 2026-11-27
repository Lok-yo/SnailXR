# RFC-0007: Spacewarp síncrono (SSW), campo de movimiento v0.8, modos y ajustes

Estado: propuesto, 2026-11-19. Implementación: tipos y codec en PR-1 (`snail-ssw`),
mensajes v0.8 en PR-2, uso en PR-6 en adelante.
Plan: [SSW_SYNCHRONOUS_SPACEWARP_PLAN.md](../plans/SSW_SYNCHRONOUS_SPACEWARP_PLAN.md).
Decisión de arquitectura: [ADR-0011](../decisions/ADR-0011-SSW-PC-ESTIMATION-HEADSET-SYNTHESIS.md).

## Motivación

Hoy, cuando falta un frame real (porque el juego no llega o porque el frame llegó tarde o
se perdió en la Wi-Fi), el visor repite el último con su `render_pose`. El runtime OpenXR
corrige el giro de cabeza, pero todo lo que se mueve en la escena da saltos. Queremos
sintetizar ese frame en el visor a partir del último frame y de un **campo de movimiento**
que calcula el PC. Este RFC fija:

1. qué significa el campo (semántica y unidades);
2. sus bytes en el protocolo (v0.8, compatible con 0.5–0.7);
3. los modos, las claves de ajuste y las reglas de cuándo se sintetiza.

## 1. Semántica del campo de movimiento

- El campo de un frame N describe el movimiento **de escena** entre el frame anterior
  enviado (`prev_frame_id`) y N, **con la cabeza ya compensada**. Antes de estimar, el
  PC deforma el frame anterior a la orientación de `render_pose(N)` con una homografía de
  rotación por ojo (flag `HEAD_COMPENSATED`, obligatorio en v1).
- Una rejilla por ojo de `grid_w × grid_h` bloques de `block_px × block_px` píxeles de
  la **resolución codificada por ojo** (la mitad izquierda o derecha del SBS). Los
  bloques del borde derecho e inferior pueden cubrir menos píxeles:
  `grid_w = ceil(eye_width / block_px)`.
- Vector `mv = (dx, dy)` en píxeles, +x a la derecha y +y hacia abajo. El contenido que
  en el frame anterior compensado estaba en `p`, en N está en `p + mv`. La magnitud es
  **por intervalo de fuente**: `source_interval_ns = render_pose_time(N) −
  render_pose_time(prev)`, en el reloj del visor.
- Confianza por bloque, 2 bits: `0` = no fiable (el visor usa mv = 0), `1` baja,
  `2` media, `3` alta. En v1 el visor solo distingue `0` del resto. Los demás niveles
  quedan para PR-11.
- La síntesis extrapola: `sintético(p + r·mv) = N(p)`, con
  `r = (t_display − render_pose_time(N)) / source_interval_ns` y `0 < r ≤ 1`.

## 2. Protocolo v0.8

`PROTOCOL_MINOR = 8`; nueva constante `SSW_MINOR = 8`. Nuevo bit de capacidad
**`SSW_V1 = 1 << 9`**, negociado por intersección como los demás. Siguiendo la regla
general de RFC-0006, un mensaje nuevo solo se envía si `negotiated ≥ 8` **y** se negoció
`SSW_V1`. Un receptor que no lo cumpla **descarta** el mensaje, lo cuenta y no se
desconecta.

| Tag | Mensaje | Sentido | Canal | Capacidad |
|---:|---|---|---|---|
| 29 | `MotionFieldChunk` | P→Q | UDP | `SSW_V1` |
| 30 | `SswTelemetry` | Q→P | UDP | `SSW_V1` |

v0.8 no cambia la interpretación de ningún byte existente.

### 2.1 `MotionFieldChunk` (tag 29)

Un campo se reparte en `chunk_count` datagramas. Cada uno se describe a sí mismo para que
se pueda ensamblar en cualquier orden. Cabecera fija de **36 bytes**, little-endian como
el resto del protocolo:

| Offset | Tamaño | Campo | Regla |
|---:|---:|---|---|
| 0 | 8 | `frame_id u64` | el `FrameId` del vídeo al que acompaña |
| 8 | 8 | `prev_frame_id u64` | `< frame_id` |
| 16 | 4 | `config_revision u32` | igual que en `FrameMetadata` de N |
| 20 | 4 | `source_interval_ns u32` | `1 000 000 ..= 100 000 000` (1–100 ms) |
| 24 | 1 | `eyes u8` | `2` (SBS); `1` reservado |
| 25 | 1 | `grid_w u8` | `1..=160` |
| 26 | 1 | `grid_h u8` | `1..=160` |
| 27 | 1 | `block_px u8` | `8`, `16` o `32` |
| 28 | 1 | `quant u8` | subdivisiones por píxel: `1`, `2` o `4` |
| 29 | 1 | `flags u8` | bit0 `HEAD_COMPENSATED` (obligatorio), bit1 `SCENE_CUT`, bit2 `HAS_DISPARITY` (reservado, debe ser 0) |
| 30 | 1 | `encoding u8` | `0` crudo, `1` delta + zero-run v1 |
| 31 | 1 | `chunk_index u8` | `< chunk_count` |
| 32 | 1 | `chunk_count u8` | `1..=48` |
| 33 | 1 | reservado | 0 |
| 34 | 2 | `payload_total u16` | bytes comprimidos totales de todos los chunks |

Detrás va el trozo de payload. Todos los chunks salvo el último llevan exactamente
`MOTION_CHUNK_BYTES = 1 420 − 32 − 36 = 1 352` bytes, y el último lleva el resto. Así,
`chunk_count = ceil(payload_total / 1 352)`, y el receptor valida tamaños como en
`VideoShard`. Los 36 bytes de cabecera tienen que coincidir en todos los chunks de un
mismo `frame_id`. Si no coinciden, se descarta el campo entero.

**Payload descomprimido** (orden fijo), con `B = eyes · grid_w · grid_h`:

1. `B` pares `(dx i8, dy i8)`, en unidades de `1/quant` px, ojo izquierdo primero y
   después filas de arriba abajo y bloques de izquierda a derecha. El rango es
   `−128..=127`; con `quant = 2` da ±63,5 px.
2. `ceil(B / 4)` bytes de confianza, 2 bits por bloque, en el mismo orden y empezando por
   los bits bajos.

Su tamaño tiene que ser **exactamente** `2B + ceil(B/4)`, y como máximo
`MAX_MOTION_FIELD_DECODED = 65 536`. Con 1 280×1 440 por ojo y bloques de 16 son
32 400 bytes. Con 1 832×1 920, 62 100.

**`encoding = 1` (delta + zero-run v1)**, sin dependencias:

- *Delta:* sobre la sección de vectores, cada componente se sustituye por su diferencia
  (resta con wrap en `i8`) con la misma componente del bloque de la izquierda. El primer
  bloque de cada fila es literal. En la sección de confianza, cada byte empaquetado se
  sustituye por su diferencia (wrap en `u8`) con el byte anterior, y el primero es literal.
  Sin esto, una escena uniforme con confianza alta (bytes `0xFF`) no se comprimiría: con
  1 280×1 440 serían ~3,6 KB en vez de menos de 1 KB. Referencia: `snail-ssw::codec` (PR-1).
- *Zero-run:* tokens sobre la secuencia de bytes resultante. Un token `t` de `0x00` a
  `0x7F` significa que siguen `t+1` bytes literales. Un token de `0x80` a `0xFF` significa
  `(t & 0x7F) + 1` ceros.
- El decodificador rechaza el payload si se sale de `MAX_MOTION_FIELD_DECODED`, si un
  literal se pasa del final o si el tamaño final no es exacto.

**Presupuesto:** el emisor nunca supera `chunk_count = 48` (64 896 bytes de payload).
Un campo crudo (`encoding = 0`) solo puede pasar de esa cifra muy cerca del límite
decodificado de 65 536 bytes. En ese caso el emisor usa `encoding = 1` o `block_px = 32`,
y el receptor rechaza cualquier `chunk_count` mayor que 48. Si el campo comprimido no cabe en el presupuesto de
bitrate (ajuste 16), pasa a `block_px = 32` y, si sigue sin caber, no envía campo para ese
frame. Así perder o no enviar un campo nunca afecta al vídeo.

**Sin paridad en v1:** si se pierde un chunk, el visor repite con ATW (lo de hoy) y lo
cuenta. Si la telemetría muestra pérdidas relevantes, se podrá añadir el FEC intercalado
de `VideoShard` con un bit de capacidad nuevo.

**Tiempo:** el campo de N puede llegar después que el vídeo de N. El visor solo lo
necesita para el siguiente refresco tras presentar N. Los que llegan tarde se cuentan
(`late_field`) y se descartan.

### 2.2 `SswTelemetry` (tag 30)

Contadores acumulados del visor, enviados a 1 Hz, todos `u32` saturados salvo los marcados.
Tamaño fijo de **48 bytes**:

`synth_frames`, `real_frames`, `skip_no_field`, `skip_scene_cut`, `skip_revision`,
`skip_ratio`, `skip_prev_mismatch`, `late_field`, `chunks_rejected`,
`warp_gpu_us_p50`, `warp_gpu_us_p95`, `field_lead_us_p50` (`i32`, puede ser negativo).

## 3. Ajustes (registro de RFC-0006, IDs nuevos estables)

| ID | Ajuste | Tipo | Opciones / unidad | Aplicación | Defecto |
|---:|---|---|---|---|---|
| 15 | SSW mode | Enum | 0 off, 1 auto, 2 locked half, 3 adaptive | Live | 1 auto (0 off hasta PR-8) |
| 16 | SSW motion budget | U32 | kbps, 250–8 000, paso 250 | Live | 2 000 |
| 17 | SSW estimator | Enum | 0 PC, 1 visor (reservado, PR-12) | Live | 0 PC |

Un servidor que no haya negociado `SSW_V1` no los incluye en el snapshot. El visor los
oculta en el menú si no aparecen.

## 4. Modos

| Modo | PC (`snail-vrclient`) | Visor |
|---|---|---|
| `off` | Como hoy. No calcula ni envía campo. | Repite con ATW. |
| `auto` | El juego va a frecuencia completa. Calcula y envía campo. | Sintetiza **solo** si en ese refresco no hay frame real nuevo. |
| `locked_half` | `WaitGetPoses` se limita a display/2 y predice la pose para el refresco en que se mostrará el frame real. | Alterna real y sintético (r = 0,5). |
| `adaptive` | Pasa a `locked_half` según el arbitraje con Auto-DRS (§5) y vuelve con histéresis. | Igual que el modo activo. |

### 4.1 Reglas de síntesis en el visor (las implementa `snail-ssw`, PR-1)

Sintetiza para el refresco con `predicted_display_time = t` solo si se cumple **todo**:

1. No hay un frame real nuevo listo para este refresco.
2. Existe un campo completo para el último frame presentado N y su `prev_frame_id` es el
   frame real presentado antes de N.
3. Ni `SCENE_CUT`, ni keyframe/IDR en N, ni `FrameFlags::CONFIG_CHANGED`.
4. `config_revision` y `reference_space_generation` de N siguen vigentes.
5. `0 < r ≤ 1`.

Si no se cumple alguna, repite N con ATW y suma el contador `skip_*` correspondiente.
Varios refrescos seguidos se pueden sintetizar mientras `r ≤ 1`, por ejemplo con 1/3 de la
frecuencia.

## 5. Arbitraje con Auto-DRS (decidido)

Escalera de carga para `adaptive`, una medida por ventana de DRS (`render_work_ns`, que ya
mide `state.rs`):

1. Sobrecarga → DRS baja a pasos hasta **800 ‰**.
2. Sigue sobrecargado a 800 ‰ → **`locked_half`** (DRS se queda en 800 ‰ y sube si hay
   margen al doble de presupuesto).
3. Sigue sobrecargado en `locked_half` → DRS baja de 800 ‰ hasta el suelo configurado.

Vuelta (histéresis): primero DRS sube hasta 1 000 ‰ dentro de `locked_half`. Se sale de
`locked_half` cuando el trabajo de render medido en `locked_half` es < 70 % del
presupuesto de frecuencia **completa** durante 5 s. Las ventanas de carga de mundo
(grandes huecos en `WaitGetPoses`) no cuentan, igual que la protección de carga de la
fase 2 de VRChat.

## 6. Compatibilidad

- Cliente 0.8 con servidor ≤ 0.7: no hay `SSW_V1`; el visor nunca sintetiza con campo y
  sigue repitiendo con ATW. El menú no muestra los ajustes 15–17.
- Cliente ≤ 0.7 con servidor 0.8: el servidor no calcula ni envía campos para esa sesión.
- PR-2 añade vectores de bytes fijos para los tags 29 y 30, casos de rechazo (cabecera
  incoherente entre chunks, tamaños, flags reservados, desbordes del zero-run) y la
  matriz cliente×servidor 0.5–0.8.
