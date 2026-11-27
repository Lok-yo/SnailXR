# ADR-0009 — UI propia en el Quest, sin dependencias externas

- Estado: aceptado por el dueño, 2026-11-18.
- Alcance: menú de SnailXR en el visor (pantallas Connect, Stream, Display, Desktop,
  Stats, Connection y General), teclado numérico, anillo de progreso y HUD de estadísticas.
- Plan: [UX_MENU_DESKTOP_PLAN.md](../plans/UX_MENU_DESKTOP_PLAN.md), PRs UX-7, UX-8 y UX-9.

## Decisión

1. El menú se dibuja **en el Quest**, no en el PC. Tiene que funcionar sin servidor
   (pantalla Connect) y no puede depender de la red ni de la latencia del encoder.
2. Toolkit en un crate nuevo **`snail-ui`**, **sin dependencias fuera del workspace**
   (descartados egui, tiny-skia, fontdue, ab_glyph y similares) y con
   `#![forbid(unsafe_code)]`. Es portable y se prueba en el PC.
3. Se rasteriza **en CPU** a un buffer RGBA premultiplicado y se sube a la swapchain de
   una `XrCompositionLayerQuad` **solo cuando algo cambia**. No hay pipeline gráfico
   nuevo en Vulkan; se reutiliza la copia buffer→imagen que ya existe.
4. **Texto**: parser TrueType propio (`head`, `hhea`, `maxp`, `hmtx`, `cmap` formato 4,
   `loca`, `glyf`; contornos cuadráticos y glifos compuestos; sin hinting, sin CFF ni
   kerning GPOS) y rasterizador de cobertura con acumulación de área. Atlas de glifos
   generado al arrancar a 2× del tamaño visible. Fuente OFL embebida como asset con su
   licencia junto al archivo; es un dato, no una dependencia de código.
5. **Idioma**: `enum TextId` con tablas `EN` (por defecto) y `ES` en código. El
   conjunto de glifos cubre Latin-1. Un test falla si falta una traducción o si un texto
   usa un glifo que la fuente no tiene.
6. **Entrada**: el rayo de `/input/aim/pose` se intersecta con el plano del quad y da
   un punto en píxeles del panel. Hay hover, press, drag y scroll. El gatillo es el clic.
7. **Apertura**: mantener **B (mando derecho) más de 3 s**. B se sigue reenviando al
   juego durante la espera (el radial de VRChat se abre en < 1 s). A los 3 s se envía
   «B soltado» y una entrada neutra, y se bloquea la entrada hacia el PC mientras el
   menú está abierto.

## Consecuencias

- **A favor**: cero dependencias nuevas en el APK; render determinista y probado con
  imágenes de referencia (PPM con encoder propio + hash FNV en CI); trabajo por frame
  nulo con el panel quieto; control total de memoria y tamaños, en línea con las reglas
  del repo (estructuras acotadas, nada de colas que crecen).
- **En contra**: más código propio (rasterizador, TrueType y widgets, unas 2–3 mil
  líneas estimadas); texto sin hinting, que se compensa con tamaños ≥ 18 px y el atlas
  a 2×; sin layout de texto complejo (bidi, ligaduras), que no hace falta para EN/ES.
- La subida de textura es una **copia explícita y medida** cuando cambia el panel,
  no una copia escondida en el bucle de frames.

## Alternativas descartadas

- **egui**: dependencia grande, necesita renderer de mallas y su propio manejo de
  texturas; contradice la decisión del dueño.
- **Actividad Android 2D (Views/Compose) como panel**: obliga a salir de la app
  inmersiva, no se puede superponer al stream y añade un segundo modelo de UI en Java.
- **Dibujar el menú en el PC y mandarlo en el stream**: no funciona sin servidor,
  suma la latencia de la red y gasta bitrate.
