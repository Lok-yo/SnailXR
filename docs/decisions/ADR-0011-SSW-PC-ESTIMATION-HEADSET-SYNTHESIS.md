# ADR-0011 — Spacewarp síncrono propio: estimar en el PC, sintetizar en el visor

- Estado: aceptado por el dueño, 2026-11-19.
- Alcance: síntesis de frames cuando falta un frame real (juego lento, frame tardío o
  perdido), en cualquier visor OpenXR + Vulkan.
- Plan: [SSW_SYNCHRONOUS_SPACEWARP_PLAN.md](../plans/SSW_SYNCHRONOUS_SPACEWARP_PLAN.md).
  Formato: [RFC-0007](../rfcs/RFC-0007-SYNCHRONOUS-SPACEWARP.md).

## Contexto

El dueño quiere una experiencia como la del SSW de Virtual Desktop, pero con tecnología
propia y con estas restricciones:

- Nada de Meta: ni ASW ni App SpaceWarp (`XR_FB_space_warp`).
- Nada de Qualcomm: ni su Motion Estimation ni el Adreno Motion Engine.
- Ningún dato interno del juego (depth ni vectores de VRChat), porque va contra sus reglas.
- Compatible con visores que no sean de Meta.
- Barato en el visor.

Opciones consideradas:

| Opción | Problema |
|---|---|
| Sintetizar en el PC y enviar el frame (estilo ASW o Motion Smoothing) | Duplica el trabajo del encoder y el bitrate, el frame sintético llega con toda la latencia de red y no tapa las pérdidas de la Wi-Fi |
| Estimar y sintetizar en el visor (estilo VD) | Sin una API de vendor, el optical flow en GPU móvil es caro. Con API de vendor dejamos de ser portables. Además se estima sobre vídeo ya comprimido |
| AppSW o depth del juego | Prohibido y exclusivo de Meta |
| **Estimar en el PC y sintetizar en el visor** | Se elige esta |

## Decisión

1. **El PC estima** el movimiento de escena sobre la luma a ½ resolución del frame antes
   de codificarlo, con la cabeza compensada por la homografía de rotación entre los
   `render_pose` de los dos frames. El algoritmo es 3DRS jerárquico, implementado por
   nosotros en compute de Vulkan. Corre en paralelo al encode y nunca lo retrasa.
2. **Se transmite un campo compacto** por bloques (`MotionFieldChunk`, v0.8, capacidad
   `SSW_V1`). Si se pierde, se hace lo de hoy.
3. **El visor sintetiza dentro de su bucle de frame** (por eso "síncrono"): un mesh warp
   que sustituye al blit en los refrescos sin frame real. La capa se envía con el
   `render_pose` del frame original y el giro de cabeza lo corrige el ATW estándar del
   runtime OpenXR. No se usa ninguna extensión de vendor.
4. **Solo se usa la imagen de color** que el juego entrega a `IVRCompositor::Submit`. La
   profundidad, cuando llegue (PR-10), se estimará nosotros por disparidad estéreo.
   Enviarla al runtime solo se hará con la extensión multi-vendor
   `XR_KHR_composition_layer_depth`, y únicamente si el runtime la anuncia.
5. **Modo por defecto `auto`:** solo sintetiza cuando falta el frame real. `adaptive` y
   `locked_half` siguen la escalera con Auto-DRS de RFC-0007 §5.
6. **Estimación en el visor:** se acepta como backend **opcional y separado** (PR-12,
   ajuste 17), con el mismo algoritmo en Vulkan compute portable y sin APIs de vendor.
   Queda pendiente y no bloquea nada.
7. La **validación en otros visores** además del Quest 3S (Pico, Quest 2, etc.) forma
   parte de la salida de PR-8.

## Consecuencias

- El coste en el visor es del orden de un blit más la descompresión de unos KB por frame.
- El PC paga menos de 1 ms de compute estimado en la A750 y alrededor de 2 Mbit/s extra.
- La calidad depende de que el juego renderice con la pose que le damos. La compensación
  de cabeza asume que sí (pendiente de la verificación de la fase P1 de VRChat).
- Sin depth (hasta PR-10), los pliegues se ordenan con una heurística (−|mv|) y la
  traslación de cabeza se extrapola linealmente, igual que en ASW 1.0.
- Como este Chromebook no tiene Vulkan, todo lo de GPU tiene una referencia en CPU en
  `snail-ssw` que se prueba aquí. Los shaders se comparan con ella en el PC del dueño.
