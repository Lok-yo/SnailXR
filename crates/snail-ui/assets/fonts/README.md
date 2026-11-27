# Fuentes embebidas

## Noto Sans (por defecto)

`NotoSans-Medium-Latin1.ttf` y `NotoSans-Bold-Latin1.ttf` son subconjuntos de Noto Sans
2.015 (The Noto Project Authors), bajo la SIL Open Font License 1.1 (`OFL.txt`).
Son **datos**, no dependencias de código: `snail-ui` las lee con su propio parser TrueType.

Generadas con fontTools (solo herramienta de desarrollo):

```sh
U="U+0020-007E,U+00A0-00FF,U+2013,U+2014,U+2018,U+2019,U+201C,U+201D,U+2022,U+2026"
pyftsubset NotoSans-Medium.ttf --unicodes="$U" --layout-features='' --no-hinting \
  --drop-tables+=GPOS,GSUB,GDEF,DSIG,STAT --name-IDs='*' --notdef-outline \
  --output-file=NotoSans-Medium-Latin1.ttf
```

Cobertura: ASCII, Latin-1 (á é í ó ú ñ ü ¿ ¡ …), comillas tipográficas, guiones, `•` y `…`.
Noto Sans no trae flechas ni símbolos: los iconos (✕, borrar, flecha, check) se dibujan con
primitivas en `icons::draw_icon`. Un test de `i18n` falla si algún texto usa un carácter que no está aquí.

## Fuentes de las apariencias (BUB-2)

Cada apariencia del menú Rocío usa una categoría de fuentes: una familia para títulos y otra
para el resto (`FontCategory` en `src/fonts.rs`).

| Categoría | Apariencia | Títulos | Texto |
|---|---|---|---|
| Técnica geométrica | Nácar | Sora | Noto Sans |
| Humanista brillante | Frutiger aéreo | Nunito | Open Sans |
| Redonda suave | Cream & bubbles | Fredoka | Lexend |
| Chicle | Pink bubblegum | Baloo 2 | Nunito |

| Archivos | Origen (google/fonts) | Licencia |
|---|---|---|
| `Sora-{Medium,Bold}-Latin1.ttf` | `ofl/sora/Sora[wght].ttf` 2.000 | OFL-1.1, `OFL-Sora.txt` |
| `Nunito-{Medium,Bold}-Latin1.ttf` | `ofl/nunito/Nunito[wght].ttf` 3.602 | OFL-1.1, `OFL-Nunito.txt` |
| `OpenSans-{Medium,Bold}-Latin1.ttf` | `ofl/opensans/OpenSans[wdth,wght].ttf` 3.003 (wdth 100) | OFL-1.1, `OFL-OpenSans.txt` |
| `Fredoka-{Medium,Bold}-Latin1.ttf` | `ofl/fredoka/Fredoka[wdth,wght].ttf` 2.001 (wdth 100) | OFL-1.1, `OFL-Fredoka.txt` |
| `Lexend-{Medium,Bold}-Latin1.ttf` | `ofl/lexend/Lexend[wght].ttf` 1.007 | OFL-1.1, `OFL-Lexend.txt` |
| `Baloo2-{Medium,Bold}-Latin1.ttf` | `ofl/baloo2/Baloo2[wght].ttf` 1.700 | OFL-1.1, `OFL-Baloo2.txt` |

Todas tienen contornos TrueType (`glyf`). Como el parser no aplica `gvar`, de cada fuente
variable se sacan **instancias estáticas** Medium (500) y Bold (700) con
`fontTools.varLib.instancer`. Después se recortan con la misma receta de arriba. Lo hace
`tools/subset_appearance_fonts.py`:

```sh
python3 tools/subset_appearance_fonts.py <copia-de-google-fonts> <salida>
```

Las 12 ocupan unos 260 KB en total. Fredoka no trae el guion blando (U+00AD), que no se
dibuja. El único nombre reservado de estas licencias es «RevReading Lexend», que no se usa.

Las familias tienen alturas de mayúscula distintas (Baloo 2: 0,60 em; Noto: 0,714 em).
`Fonts` escala cada una para que su altura de mayúscula coincida con la de Noto Sans, así
que cambiar de apariencia no mueve la maquetación. Los tests comprueban que cada familia
carga, que cubre todos los `TextId` en los dos idiomas y que la altura de mayúscula coincide.
