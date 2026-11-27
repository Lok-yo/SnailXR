# ADR-0013 — Espejo para OBS por socket Unix propio y plugin de OBS

- Estado: aceptado por el dueño, 2026-11-26.
- Alcance: `apps/snail-server`, `crates/snail-local-ipc`, `integrations/obs-snailxr`.
- Especificación: [RFC-0010](../rfcs/RFC-0010-STREAMERS-CLIPS-AND-OBS-MIRROR.md).

## Contexto

Quien transmite quiere ver en OBS lo que ve en el visor. En Windows esto se resuelve con Spout:
una textura compartida que solo ven las apps que la piden. El dueño pidió lo mismo: que **solo
OBS** lo detecte, sin abrir ventanas en el escritorio, y desactivado por defecto.

## Opciones

| Opción | Por qué no |
|---|---|
| Ventana espejo | Abre una ventana en el escritorio, y OBS la captura por PipeWire. |
| Nodo de vídeo PipeWire | Lo ve cualquier app. Además, las malas experiencias con PipeWire ya llevaron a usar captura KMS propia (ADR-0010). |
| `v4l2loopback` | Módulo del kernel, root, y aparece como cámara en todas las apps (navegador, Discord…). |
| **Socket Unix propio + plugin OBS** | Elegida. |

## Decisión

1. El servidor escucha en `spectator.sock`, dentro de su directorio IPC privado (`0700`), solo
   mientras `MIRROR_ENABLED` está activo. Acepta **un** cliente.
2. Al conectarse, el cliente recibe la configuración y **4 buffers DMA-BUF** (`SCM_RIGHTS`).
   Después recibe un aviso por fotograma terminado y devuelve el slot al soltarlo. El servidor
   nunca escribe en un slot que el cliente tiene.
3. Si el cliente no puede importar DMA-BUF, pide `memfd` (copia por readback).
4. El cliente es un plugin de fuente de OBS en C que solo enlaza `libobs`. Funciona en el OBS
   nativo y en el Flatpak: el instalador añade un `flatpak override` para el directorio del socket
   (de lectura y escritura: conectarse a un socket Unix necesita escribir en él).

## Consecuencias

- Ninguna otra app ve la imagen: no hay ventana, ni nodo PipeWire, ni dispositivo v4l2.
- Hay que mantener un plugin de OBS. La API de `libobs` que usa (`obs_source_info`,
  `gs_texture_create_from_dmabuf`) es estable desde OBS 28.
- El audio no pasa por el espejo: OBS captura el monitor del sink `snailXR (Audio)`.
