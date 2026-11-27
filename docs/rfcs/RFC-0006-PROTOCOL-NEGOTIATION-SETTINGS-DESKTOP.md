# RFC-0006: negociación de versión (v0.6) y mensajes de ajustes, escritorio y puntero (v0.7)

Estado: propuesto, 2026-11-18. Implementación: v0.6 en UX-1; mensajes v0.7 en UX-4; su uso en UX-5 en adelante.
Plan: [UX_MENU_DESKTOP_PLAN.md](../plans/UX_MENU_DESKTOP_PLAN.md).

## Motivación

El menú en el visor, el modo escritorio y el puntero con láser añaden mensajes nuevos
al canal de control. El dueño pidió que **siempre se mantenga la compatibilidad
entre versiones**. Hoy no se cumple:

1. **No hay negociación.** `ClientHello` propone una versión, pero el servidor
   (`server.rs` y `synthetic.rs`) rechaza cualquiera que no sea exactamente
   `PROTOCOL_MINOR` y siempre responde con la suya. El Quest exige
   `accepted_version == su versión`. Cualquier diferencia de minor cierra la conexión.
2. **El FEC cambió de significado sin subir el minor.** `df79507` pasó la paridad
   XOR de `VideoShard` de grupos **contiguos** (`group_size` shards seguidos,
   `parity_shards = ceil(K / group_size)`) a grupos **intercalados**
   (`i % P`, `group_size = ceil(K / P)`), todo en v0.5. Un receptor de antes de
   `df79507` con un emisor posterior rechaza shards cuando las cuentas no cuadran
   o, peor, reconstruye un shard con XOR de un grupo equivocado y le pasa al
   decodificador un frame corrupto sin avisar.

## v0.6: negociación y FEC intercalado declarado

### Elección de versión

- El cliente envía `ClientHello` con la versión **más alta** que habla, en el
  envelope y en el cuerpo, igual que ahora.
- El servidor tiene una ventana `[oldest_minor, PROTOCOL_MINOR]` y elige
  `negotiated = min(propuesta, PROTOCOL_MINOR)`. Si `negotiated < oldest_minor` o el
  major es distinto, rechaza como hoy.
- `ServerHello` va **codificado en `negotiated`**, con `accepted_version = negotiated`.
- El cliente acepta cualquier `accepted_version` con su mismo major y minor en
  `[oldest_minor, propuesta]`. Toda la sesión, en ambos sentidos y por TCP y UDP,
  se codifica y valida con `negotiated`.
- La ventana de interoperabilidad empieza en **0.5**, el minor de todos los APKs y
  servidores en uso con `VideoShard`. Por debajo, el códec sigue decodificando
  (`MIN_PROTOCOL_MINOR = 1`) para herramientas y tests, pero las apps no negocian.

### Servidores viejos (respuesta exacta) y reintento con versión menor

Un servidor de antes de UX-1 cierra el TCP al recibir un hello 0.6. El Quest
distingue dos casos:

- **Rechazo de versión**: el TCP conectó, se envió el hello y el par cerró antes de
  `ServerHello`. El siguiente intento propone `minor - 1`, sin bajar de `oldest_minor`.
- **Servidor caído**: conexión rechazada o timeout de conexión. No se baja la versión.

Cuando una sesión con versión rebajada termina, el siguiente intento vuelve a la
máxima. Así, si el PC se actualiza, se usa la versión nueva sin reiniciar la app.
Contra un servidor viejo solo cuesta una conexión TCP extra.

### FEC

- Bit de capacidad nuevo `INTERLEAVED_VIDEO_FEC = 1 << 4`, que se negocia por
  intersección como los demás.
- El emisor **solo** genera paridad si `negotiated ≥ 0.6` **y** se negoció
  `INTERLEAVED_VIDEO_FEC`. Si no, `parity_shards = 0` y `group_size = 0`. Esto es
  válido para cualquier receptor 0.5, de antes o de después de `df79507`.
- El receptor **descarta los shards de paridad** (y lo cuenta) si no se dan esas dos
  condiciones. Un servidor 0.5 viejo puede seguir mandando paridad contigua o
  intercalada, y no hay forma de saber cuál.
- Validación de `VideoShard`: en 0.6 o más, solo la regla intercalada. En 0.5 se aceptan
  **ambas** reglas de forma, para no descartar los shards de datos de emisores 0.5 de
  cualquier época.

### Regla general (va a `crates/snail-protocol/COMPATIBILITY.md`)

> Cambiar cómo se interpretan bytes existentes exige subir el minor **y** un bit de
> capacidad. Un mensaje nuevo solo se envía si `negotiated ≥ introduced_minor` y su
> capacidad se negoció. Cada PR que toque el protocolo añade vectores de bytes fijos
> y casos a la matriz cliente×servidor de las versiones soportadas.

## v0.7: ajustes, fuentes, puntero y emparejamiento

Todos los mensajes van detrás de un bit de capacidad. Los tags 18–28 se reservan aquí y se
asignan definitivamente en UX-4. Todos los textos son UTF-8 acotado y todas las
listas tienen un máximo fijo.

> **Asignación definitiva (UX-4).** Los bytes exactos están en
> [`WIRE_FORMAT.md`](../../crates/snail-protocol/WIRE_FORMAT.md). Cambios respecto al
> borrador de abajo:
>
> - Todo valor de ajuste ocupa 4 bytes (`Bool`, `U32`, `F32` y `Enum` por igual), para
>   validar las listas sin longitudes por tipo.
> - `SettingsResult` lleva además `update_sequence` (la secuencia del `SettingsUpdate`
>   que responde) y el resultado `NextLaunch`. `apply` suma `NextLaunch`, porque el
>   códec solo cambia al reiniciar el servidor.
> - `PairingChallenge` y `PairingResponse` llevan `sequence` como los demás mensajes de
>   control, y la respuesta añade `client_id [u8;16]` para que el PC elija el secreto.
> - Los bytes de un mensaje quedan congelados cuando una build anuncia por primera vez
>   su capacidad. Hasta entonces el PR que la anuncie (UX-11 escritorio, UX-12 puntero y
>   emparejamiento) todavía puede ajustarlos.
> - El canal de control acepta tramas de hasta 4 096 bytes; el mensaje v0.7 más grande
>   es un `SourceList` completo (2 661 bytes).

| Tag | Mensaje | Sentido | Canal | Capacidad |
|---:|---|---|---|---|
| 18 | `SettingsQuery { sequence }` | Q→P | TCP | `SETTINGS_V1 = 1<<5` |
| 19 | `SettingsSnapshot { sequence, revision u32, entries[≤64] }` | P→Q | TCP | `SETTINGS_V1` |
| 20 | `SettingsUpdate { sequence, base_revision u32, entries[≤16] }` | Q→P | TCP | `SETTINGS_V1` |
| 21 | `SettingsResult { sequence, revision u32, results[≤16] }` | P→Q | TCP | `SETTINGS_V1` |
| 22 | `SourceList { sequence, sources[≤32] }` | P→Q | TCP | `DESKTOP_V1 = 1<<6` |
| 23 | `SourceSelect { sequence, source_id u32 }` | Q→P | TCP | `DESKTOP_V1` |
| 24 | `PointerMotion { sequence, source_id u32, u f32, v f32 }` | Q→P | UDP | `POINTER_V1 = 1<<7` |
| 25 | `PointerButton { sequence, button u8, pressed bool }` | Q→P | TCP | `POINTER_V1` |
| 26 | `PointerScroll { sequence, dx f32, dy f32 }` | Q→P | TCP | `POINTER_V1` |
| 27 | `PairingChallenge { nonce [u8;16], server_id [u8;16] }` | P→Q | TCP | `PAIRING_V1 = 1<<8` |
| 28 | `PairingResponse { mac [u8;32] }` | Q→P | TCP | `PAIRING_V1` |

`StreamStart` en v0.7 añade al final `content u8` (`0 = Immersive`, `1 = Desktop`) y
`source_id u32`, con el flag de sufijo obligatorio del envelope, igual que la
generación de tracking en v0.4. Un lector 0.6 nunca lo recibe porque el servidor
codifica en la versión negociada.

### Entradas de ajustes

`SettingEntry` = `key u16` + `kind u8` + valor (`Bool u8` | `U32 u32` | `F32 f32` |
`Enum u8`). En `SettingsSnapshot` cada entrada lleva además `min`, `max` y `step`
(o el número de opciones del enum) y un byte de `apply` (`Live`, `RestartsStream`,
`ClientOnly`).

- **Claves estables y nunca reutilizadas**: 1 bitrate, 2 render scale, 3 eye width,
  4 eye height, 5 refresh, 6 codec, 7 ABR, 8 DRS, 9 DRS min, 10 DRS max, 11 resample,
  12 FEC mode, 13 capture FPS, 14 desktop source.
- El receptor ignora claves que no conoce. En `SettingsResult` les responde `Unsupported`.
- `SettingsResult` por entrada: `Applied`, `Rejected(reason u8)`, `RestartsStream`,
  `Unsupported`, `Stale`.
- Si `base_revision` no es la revisión actual, el servidor no aplica nada, responde
  `Stale` en todas las entradas y el cliente vuelve a pedir el snapshot.

### Fuentes

`Source { id u32, kind u8 (Monitor=0, Window=1), width u32, height u32, refresh_mhz u32,
name ≤64 }`. Los IDs de ventana son locales a la sesión.

### Puntero

`u, v ∈ [0,1]` sobre la fuente activa. Los movimientos van por UDP y se queda el más
nuevo (se descarta el resto por secuencia); botones y scroll van por TCP para no perder
clics. El servidor ignora el puntero si no se completó `PAIRING_V1`.

### Emparejamiento

Secreto de 32 bytes acordado la primera vez con un código de 4 dígitos que se muestra
en el PC. Las conexiones siguientes hacen `HMAC-SHA256(secreto, nonce ‖ session_id)`,
implementado en el workspace sin crates de criptografía. Sin emparejamiento la sesión
sigue funcionando (stream y ajustes), pero sin puntero.

## Alternativas descartadas

- **Hacer de v0.5 «la intercalada»** sin subir el minor: los APKs anteriores a `df79507`
  seguirían corrompiendo frames sin avisar.
- **Desactivar el FEC por completo** hasta el próximo major: se pierde la mejora de #11
  aunque ambos lados la entiendan.
- **Ajustes por JSON en un canal aparte**: añade un parser al camino de control y
  rompe la regla de mensajes binarios acotados.

## Validación

- Matriz en `cargo test`: cliente {0.5, 0.6} × servidor {0.5 exacto (simulado), 0.6}
  para los handshakes de tracking y de vídeo.
- Vectores de bytes fijos para `ServerHello` 0.5/0.6 y `VideoShard` con FEC contiguo
  (0.5 heredado), intercalado (0.6) y sin FEC.
- En hardware: APK de `df2c70c` contra servidor nuevo y APK nuevo contra servidor de
  `df79507`, ambos sin frames corruptos (contador `fec_parity_ignored` visible).
