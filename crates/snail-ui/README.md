# snail-ui

Toolkit de UI **sin dependencias** para el menú de SnailXR en el visor
([ADR-0009](../../docs/decisions/ADR-0009-QUEST-OWN-UI-TOOLKIT.md), PR UX-7).
Rasteriza en CPU a un buffer RGBA premultiplicado que luego se sube a la swapchain de una
capa quad de OpenXR (UX-8). No usa XR, Vulkan ni Android: se prueba en el PC.

| Módulo | Contenido |
|---|---|
| `canvas` | Rectángulos (redondeados), círculos, arcos con extremos redondos, líneas, polígonos rellenos (cobertura exacta, como los glifos) y máscaras con antialiasing analítico (distancia con signo en el centro del píxel) y recorte |
| `paint` | Degradados lineal, radial y angular (hasta 6 paradas) y `Paint` (color o degradado) para rellenar rectángulos redondeados, bordes y círculos |
| `canvas::goo` | Líquido del menú Rocío: primitivas SDF (círculo, elipse con squash, rectángulo redondeado) unidas con *smooth-min*, y `Canvas::goo` con cuerpo en degradado, borde iridiscente según la normal y brillo especular. Es la referencia en CPU del shader de la capa Gota (BUB-5) |
| `canvas::goo_scene` | Capa Gota entera: `GooScene` (líquido + hasta 16 `GooSprite` del atlas que siguen el squash de su gota, como iconos y la pantalla de la lente), `GooUniforms` (el layout std140 que lee el shader) y `Canvas::goo_scene`, la referencia en CPU. El shader está en `shaders/goo.comp` y su SPIR-V (`GOO_SHADER_SPV`) se regenera con `tools/compile_goo_shader.sh` |
| `appearance` | Las 4 apariencias (Nácar, Frutiger aéreo, Cream & bubbles, Pink bubblegum): `Theme` de los widgets, `LiquidStyle`, color sobre el líquido, placa de la lente y categoría de fuentes. Nácar es exactamente el `Theme::default()`. `Panel::with_appearance` y `Panel::set_appearance` aplican tema y fuentes |
| `ttf` | Parser TrueType propio: `head`, `hhea`, `maxp`, `hmtx`, `cmap` formato 4, `loca`, `glyf` simples y compuestos, `OS/2` (altura de mayúsculas). Toda lectura comprobada: una fuente corrupta da error, no pánico |
| `raster` | Rasterizador de cobertura por acumulación de área con signo; las cuadráticas se aplanan de forma adaptativa |
| `fonts` | Noto Sans Medium/Bold y las 6 familias de las apariencias (Sora, Nunito, Open Sans, Fredoka, Lexend, Baloo 2), todas subconjunto Latin-1 y OFL. `FontCategory` elige la familia de títulos y la de texto; cada familia se escala a la altura de mayúscula de Noto. Caché de glifos acotada, medida, dibujo, recorte con `…` y centrado por altura de mayúsculas |
| `i18n` | `Language` (inglés por defecto, español) y `TextId` con las dos traducciones declaradas juntas: si falta una, no compila |
| `ui` | Widgets en modo inmediato: botón, botón principal, ✕, toggle, slider, segmented, pestañas laterales, lista con scroll, teclado numérico, anillo de progreso y toast |
| `icons` | Iconos vectoriales propios con un mismo grosor de trazo y extremos redondos: los del teclado (✕, borrar, flecha, check), las 6 gotas del menú (PC, imagen, escritorio, audio, pulso, ajustes), los del reloj (monitor, rayo) y recentrar, apagar, mando y gota. `draw_battery` y `draw_battery_ring` dibujan la batería con nivel y rayo, y `battery_color` da menta, ámbar o coral según el nivel |
| `motion` | Animación del menú Rocío como función pura del tiempo: muelles resueltos en forma cerrada (retarget y golpe sin saltos, cota de reposo monótona), squash & stretch según la velocidad con el área constante, `Glide` (una gota a su hueco en arco), `Swap` (el intercambio del plan §3.3 con anticipación, cuello, gotita, aterrizaje con gelatina, rebote de la lente, fundido del contenido y señales hápticas), flotar en reposo determinista por id y «reducir movimiento» |
| `ppm` | Encoder PPM (P6) y hash FNV-1a de las imágenes de referencia |
| `demo` | Galería con la disposición prevista del menú, para los tests y para revisar a ojo |

## Modelo de frame: solo se dibuja cuando algo cambia

`Panel::frame(input, build)` llama a `build` en una **pasada de interacción** (hit-test,
pulsar/soltar, cambios de valores, scroll). Solo si cambió algo visible (hover, pulsación,
un valor, el scroll, el idioma o `Panel::invalidate()`) la llama otra vez en una
**pasada de pintado**. Con el menú quieto no se toca ni un píxel y `repainted` es `false`,
así que la capa no se vuelve a subir. Los `clicked`/`changed` solo se reportan en la
pasada de interacción: `build` debe describir la pantalla y actuar sobre las respuestas.

## Determinismo e imágenes de referencia

Solo se usan operaciones IEEE básicas y `sqrt`; seno, coseno, `atan2` y `exp` son
polinomios propios (`math`), porque los de libm cambian entre plataformas. El mismo código
da los mismos bytes en cualquier host, y `tests/golden.rs` compara el hash FNV de cada
pantalla de la galería, de la escena líquida (`demo::rocio`) en las 4 apariencias y de la
pantalla Stream con los temas claros, con Noto y con las fuentes de cada apariencia, y de la
hoja de iconos (`demo::icon_sheet`) en las 4 apariencias. Un test de `motion` fija del mismo
modo los bits de un intercambio y del flotar en reposo. Si un cambio visual es intencionado:

```sh
SNAIL_UI_GOLDEN_DIR=/tmp/snail-ui cargo test -p snail-ui --test golden   # escribe los .ppm
cargo run -p snail-ui --example render_demo -- /tmp/snail-ui              # o directamente
```

Se revisan las imágenes y se actualizan los hashes del test.
