#!/usr/bin/env python3
"""Genera las fuentes de las apariencias de snail-ui (BUB-2).

Uso (solo herramienta de desarrollo, necesita fontTools):

    python3 tools/subset_appearance_fonts.py <carpeta-de-google-fonts> <salida>

<carpeta-de-google-fonts> contiene las fuentes variables de github.com/google/fonts
(ofl/<familia>/<archivo>). Para cada familia se crean instancias estáticas Medium (500) y
Bold (700), porque el parser de snail-ui lee `glyf` y no aplica `gvar`, y se recortan a
Latin-1 con la misma receta que Noto Sans (crates/snail-ui/assets/fonts/README.md).
"""

import os
import sys

from fontTools import subset
from fontTools.ttLib import TTFont
from fontTools.varLib import instancer

UNICODES = "U+0020-007E,U+00A0-00FF,U+2013,U+2014,U+2018,U+2019,U+201C,U+201D,U+2022,U+2026"
FAMILIES = [
    ("sora/Sora[wght].ttf", "Sora", {}),
    ("nunito/Nunito[wght].ttf", "Nunito", {}),
    ("opensans/OpenSans[wdth,wght].ttf", "OpenSans", {"wdth": 100}),
    ("fredoka/Fredoka[wdth,wght].ttf", "Fredoka", {"wdth": 100}),
    ("lexend/Lexend[wght].ttf", "Lexend", {}),
    ("baloo2/Baloo2[wght].ttf", "Baloo2", {}),
]
WEIGHTS = [("Medium", 500), ("Bold", 700)]


def instance(path, axes):
    try:
        return instancer.instantiateVariableFont(TTFont(path), axes, updateFontNames=True)
    except Exception:  # Sin valores STAT para ese peso: se dejan los nombres.
        return instancer.instantiateVariableFont(TTFont(path), axes)


def main():
    source, output = sys.argv[1], sys.argv[2]
    os.makedirs(output, exist_ok=True)
    for path, name, extra in FAMILIES:
        for style, weight in WEIGHTS:
            font = instance(os.path.join(source, path), {"wght": weight, **extra})
            options = subset.Options()
            options.layout_features = []
            options.hinting = False
            options.drop_tables += ["GPOS", "GSUB", "GDEF", "DSIG", "STAT"]
            options.name_IDs = ["*"]
            options.notdef_outline = True
            subsetter = subset.Subsetter(options)
            subsetter.populate(unicodes=subset.parse_unicodes(UNICODES))
            subsetter.subset(font)
            destination = os.path.join(output, f"{name}-{style}-Latin1.ttf")
            font.save(destination)
            print(destination, os.path.getsize(destination))


if __name__ == "__main__":
    main()
