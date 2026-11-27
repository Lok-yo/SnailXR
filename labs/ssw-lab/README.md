# ssw-lab

Laboratorio offline del Spacewarp síncrono (PR-3 del
[plan SSW](../../docs/plans/SSW_SYNCHRONOUS_SPACEWARP_PLAN.md)). Toma una secuencia a
frecuencia **completa**, tira los frames que el juego no habría producido, los
reconstruye como lo haría el visor y los compara con los reales. Todo corre en CPU con
las referencias de [`snail-ssw`](../../crates/snail-ssw/README.md); no necesita GPU ni
visor.

## Qué compara

Para cada frame que falta, `k`, con frames reales `anterior < actual < k`:

| Método | Qué es |
|---|---|
| **repeat** | Mostrar `actual` tal cual, sin reproyección. |
| **ATW** | `actual` reproyectado de su orientación de render a la de `k`, solo rotación. Es lo que hace hoy el runtime con un frame repetido. |
| **SSW** | Se estima el campo `anterior → actual`, que pasa por el codec del cable y el presupuesto de bitrate (ajuste 16). Luego se deforma `actual` con la malla `r` intervalos y se le aplica el mismo ATW. Si el visor no sintetizaría (corte de escena, sin campo, `r` fuera de rango), SSW = ATW. |

Las tres se puntúan sobre la **misma máscara**: los píxeles que ATW puede rellenar, menos
un margen de borde. Métricas: PSNR (tope 60 dB) y SSIM (ventanas 8×8, paso 4).

Cadencias:

- `--cadence half`: `locked_half`. Los frames pares son reales y los impares sintéticos
  (`r ≈ 0,5`).
- `--cadence drop:N`: `auto` tapando frames tardíos. Falta el último de cada grupo de `N` y
  se extrapola un intervalo entero (`r ≈ 1`).

## Uso

```sh
cargo run --release -p ssw-lab                          # todas las escenas sintéticas
cargo run --release -p ssw-lab -- list                  # escenas disponibles
cargo run --release -p ssw-lab -- --scene crossing --eyes 2 --cadence drop:4
cargo run --release -p ssw-lab -- recording DIR --csv frames.csv --dump imgs/
cargo run --release -p ssw-lab -- export crossing DIR   # escena → grabación v1
```

Opciones del estimador para barridos: `--block`, `--quant`, `--levels`, `--passes`,
`--radius`, `--budget-kbps` y `--no-temporal`. `--dump DIR` escribe PGM con
`verdad | ATW | SSW | error×4` del ojo izquierdo. `--check` sale con código 1 si en alguna
secuencia el SSW queda de media por debajo de ATW.

Columnas: `miss` (frames que faltan y se puntúan), PSNR medio de cada método, `Δmean` /
`Δp5` (SSW − ATW, media y percentil 5 por frame) y SSIM de ATW y SSW. Después vienen
`synth`/`cut`/`skip` (qué decidió el visor) y `worse` (frames en que SSW pierde más de
0,5 dB contra ATW). Por último, los bytes del campo (p50/p95), la fracción de bloques con
confianza y los milisegundos de CPU del estimador y del warp de referencia.

## Escenas sintéticas

Sprites con textura sobre un panorama, todo en **ángulos del mundo**: el giro de cabeza
solo es lo que ATW ya compensa, y lo que queda para SSW es el movimiento de los objetos.
Las velocidades están en píxeles por frame de un ojo a ½ resolución de 192 px de ancho, y
escalan con `--size`.

| Escena | Qué prueba |
|---|---|
| `static` | Nada se mueve: SSW debe ser idéntico a repetir |
| `yaw` | Giro de cabeza de 36°/s con el mundo quieto: SSW debe ser igual a ATW |
| `object` | Cabeza quieta, un objeto a 2 px/frame |
| `yaw-object` | Giro de cabeza y un objeto que se mueve en sentido contrario en pantalla |
| `crossing` | Dos objetos que se cruzan: oclusión y desoclusión |
| `orbit` | Movimiento circular: error de extrapolar en línea recta |
| `fast` | Objeto que rebota a 6 px/frame (12 por intervalo a media frecuencia) |
| `cut` | Corte de escena a mitad: SSW debe caer a ATW |

### Resultados (192×208, 48 frames, ajustes por defecto)

`--cadence half`:

| Escena | repeat | ATW | SSW | Δ media | Δ p5 | SSIM ATW → SSW | peor | B p50 |
|---|---|---|---|---|---|---|---|---|
| static | 60,00 | 60,00 | 60,00 | 0,00 | 0,00 | 1,000 → 1,000 | 0 | 133 |
| yaw | 23,75 | 40,08 | 40,08 | 0,00 | 0,00 | 0,997 → 0,997 | 0 | 138 |
| object | 27,05 | 27,05 | 33,12 | +6,07 | +4,99 | 0,958 → 0,990 | 0 | 269 |
| yaw-object | 24,08 | 27,84 | 33,09 | +5,25 | +4,51 | 0,965 → 0,990 | 0 | 228 |
| crossing | 22,86 | 22,86 | 29,04 | +6,17 | +4,46 | 0,906 → 0,976 | 0 | 329 |
| orbit | 25,46 | 25,46 | 29,99 | +4,53 | +3,17 | 0,945 → 0,981 | 0 | 215 |
| fast | 22,15 | 22,15 | 25,92 | +3,77 | −8,52 | 0,889 → 0,949 | 2 | 261 |
| cut | 26,26 | 26,32 | 32,45 | +6,13 | +4,65 | 0,947 → 0,986 | 0 | 251 |

Con `--cadence drop:4` (`r ≈ 1`) las ganancias son parecidas: de +2,95 a +6,18 dB.

Lo que dicen:

- **Giro de cabeza puro:** el campo compensado sale prácticamente a cero y SSW no estropea
  nada. ATW ya hace todo el trabajo (+16 dB sobre repetir).
- **Objetos en movimiento:** de +4,5 a +6,2 dB sobre ATW y el SSIM de ~0,95 a ~0,98–0,99.
  Ningún frame queda peor que con ATW.
- **`fast`:** pierde en 2 de 23 frames, justo en los rebotes. Un cambio brusco de
  dirección no se puede predecir extrapolando; ASW tiene el mismo problema. Es un caso
  para el PR-11, que podrá bajar la confianza cuando el campo cambia mucho entre frames.
- **Halos:** el error que queda está en los bordes de los objetos, donde la malla por
  bloque estira el fondo. PR-10 (profundidad) y PR-11 (bordes) van a por eso.
- **Coste:** los campos ocupan 130–400 B, siempre un solo chunk. El estimador de
  referencia en CPU tarda ~60 ms por ojo en este Chromebook. Solo es referencia: en el PC
  lo hará la GPU (PR-5).

**Hallazgo ya corregido:** la escena `cut` mostró que el umbral absoluto de corte
(residuo 30) no saltaba entre dos texturas sin relación (residuo ~21). El SSW deformaba
basura: 13,5 dB frente a 26,3 de ATW. `snail-ssw` ahora también detecta el corte cuando
el residuo supera 0,4 × la textura media de los bloques (con un mínimo de 8).

## Formato de grabación v1

Lo escribe `ssw-lab export` y lo escribirá `snail-server --ssw-record` (PR-4). Es un
directorio con:

- `manifest.txt` (texto; `#` empieza un comentario):

  ```text
  snailxr-ssw-recording 1
  plane_scale 2
  eye 0 640 720 -1.0 0.85 0.95 -1.1
  eye 1 640 720 -0.85 1.0 0.95 -1.1
  frame 000000.pgm 1 1000000000 1 1 0 0 0 0 0 0 1
  ...
  ```

  - `plane_scale`: píxeles codificados por píxel guardado (1, o 2 para la luma a ½).
  - `eye i ancho alto tan_left tan_right tan_up tan_down`: tamaño **guardado** y FOV en
    tangentes (`XrFovf`). Uno o dos ojos, todos del mismo tamaño.
  - `frame fichero frame_id render_ns config_revision reference_space_generation px py pz qx qy qz qw`:
    - `render_ns` es el `render_pose_time` en ns.
    - La pose es la `render_pose` (orientación de vista a tracking, `[x, y, z, w]`).
    - `frame_id` y `render_ns` deben crecer estrictamente.
    - Si cambia `config_revision` o `reference_space_generation`, se reinicia la
      estimación, como en el visor.
  - Las claves desconocidas de la cabecera se ignoran (compatibilidad hacia delante).

- Un PGM binario (`P5`, maxval 255) por frame, con la luma de los ojos **lado a lado**
  (izquierdo primero). Se abre con cualquier visor de imágenes.

Tamaño: 10 s a 72 Hz con dos ojos a 640×720 son unos 1,3 GB; el lector carga los frames
bajo demanda.

## Tests

`cargo test -p ssw-lab`, unos 20 s en debug. Comprueba:

- `static` y `yaw` sin coste;
- en `object`, `yaw-object`, `crossing` y `orbit`, ganancia mayor que 1,5 dB sobre ATW
  en ambas cadencias, sin ningún frame peor y con un solo chunk por campo;
- en `cut`, un corte detectado;
- el presupuesto de bitrate: bloque 32 y luego sin campo;
- el reinicio al recentrar;
- el formato de grabación: escritura, lectura y los mismos resultados que en memoria.
