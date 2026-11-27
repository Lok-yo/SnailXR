# snail-ssw

Núcleo **sin dependencias** del Spacewarp síncrono de SnailXR (SSW, PR-1 del
[plan SSW](../../docs/plans/SSW_SYNCHRONOUS_SPACEWARP_PLAN.md)). Formato y reglas en
[RFC-0007](../../docs/rfcs/RFC-0007-SYNCHRONOUS-SPACEWARP.md); arquitectura en
[ADR-0011](../../docs/decisions/ADR-0011-SSW-PC-ESTIMATION-HEADSET-SYNTHESIS.md).

No usa Vulkan, XR ni Android: todo corre en CPU y se prueba en cualquier PC. Los shaders
de PR-5 (estimación en el PC) y PR-8 (síntesis en el visor) se validan contra las
referencias de este crate.

| Módulo | Contenido |
|---|---|
| `field` | `FieldShape` (rejilla por ojo, `block_px`, `quant`, límites del RFC) y `MotionField` (vector `i8` + confianza de 2 bits por bloque, `coarsen` para el presupuesto) |
| `codec` | Payload del RFC-0007 §2.1: disposición decodificada y `encoding = 1` (delta horizontal de vectores, delta de bytes de confianza y zero-run). Decodificador acotado: nunca produce más de `2B + ceil(B/4)` bytes |
| `geometry` | `Quat`, `EyeIntrinsics` (tangentes de FOV) y `prewarp_rotation`: re-renderiza el frame anterior con la orientación actual para quitar el giro de cabeza |
| `estimate` | Estimador de referencia: 3DRS jerárquico con búsqueda exhaustiva en el nivel grueso, actualizaciones sub-píxel, confianza, mediana vectorial 3×3, anillo de borde a 0 y detección de cortes (umbral absoluto y relativo a la textura del bloque) y fundidos. Dos órdenes de pasada: `Scan::Sequential` (de Haan, por defecto) y `Scan::Parallel`, el que corre en GPU (`snail-gpu`, PR-5): cada bloque lee la pasada anterior, prueba también una actualización de su propio vector y el nivel 0 termina con un refinamiento determinista a ½ y ¼ px. `finish` cuantiza y decide el corte para ambos |
| `warp` | Síntesis de referencia del visor: malla con un vértice por esquina de bloque desplazado `r·mv`, rasterizada sobre el frame original con test de profundidad (−\|mv\| hasta PR-10) |
| `decision` | Reglas por refresco del RFC-0007 §4.1 (`PresentReal` / `Synthesize { ratio }` / `Repeat(motivo)`) y contadores de `SswTelemetry` |
| `pacing` | `SswMode` (ajuste 15) y la escalera `adaptive` con Auto-DRS: DRS hasta 800 ‰ → `locked_half` → DRS hasta el mínimo, con histéresis de 5 s |
| `plane`, `testscene` | Planos de luma, muestreo bilineal, PSNR y escenas sintéticas deterministas con movimiento conocido (también para `ssw-lab`, PR-3) |

## Unidades

- Los vectores del cable están en `1/quant` píxeles de la **resolución codificada por
  ojo**. El contenido que estaba en `p` en el frame anterior (ya compensado) está en
  `p + mv` en el actual. La magnitud es por intervalo de fuente.
- El estimador recibe la luma a `1/plane_scale` de resolución (½ en el servidor) y
  trabaja en cuartos de píxel de esa entrada.
- `mesh_warp` recibe `pixels_per_encoded` (1.0 en el visor, 0.5 sobre la luma a ½) y
  `ratio = r ∈ (0, 1]`.

## Prueba de punta a punta

`tests/end_to_end.rs` estima sobre una escena con un objeto en movimiento, pasa el campo
por el codec y sintetiza medio intervalo después. Exige al menos **2,5 dB más de PSNR** (hoy: 27,2 frente a 24,1 dB) que
repetir el último frame, comparando con el frame real que un juego a media frecuencia se
habría saltado.
