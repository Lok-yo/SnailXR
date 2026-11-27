# Touch Plus render model

Render model del mando Meta Quest Touch Plus (Quest 3 / 3S) que sirve `snail-vrclient` por
`IVRRenderModels` (VRChat lo dibuja al abrir el menú).

## Origen

| Fichero | Origen |
|---|---|
| `left.glb`, `right.glb`, `profile.json` | npm `@webxr-input-profiles/assets` **1.0.20**, `dist/profiles/meta-quest-touch-plus-v2/` |
| `LICENSE.md` | `LICENSE.md` del mismo paquete (MIT, Copyright 2019 Amazon) |
| `touch_plus_{left,right}.snailrm` | generados con `tools/rendermodels/touch_plus_model.py bake` |

SHA-256 de los originales:

```
2df6f94439d23e9bedda4c60b55d2c45c477e2590b9338ad4f452a2b81fe27c7  left.glb
380b1a6fb82fecaf76f8a3c202aadaa441d58da66020c692b90adc0e9490a672  right.glb
```

Aviso del paquete original: los modelos representan marcas registradas del fabricante para
reproducir fielmente el dispositivo. La licencia **no** concede permiso para usar esas marcas en
obras derivadas (por ejemplo, skins alternativas del mando) ni para promocionar productos
derivados sin permiso previo por escrito.

## Regenerar

```sh
python3 -I tools/rendermodels/touch_plus_model.py bake
```

Solo usa la stdlib y es determinista: si no cambian los GLB ni las constantes, el sha256 de los
`.snailrm` no cambia.

La transformación `GLTF_TO_RAW` (glTF → `/pose/raw`) está fijada en el script. Se recalcula solo
si cambian los GLB, con un ICP contra los render models de una instalación local de SteamVR. Esos
ficheros son de Valve: se leen en local y nunca se commitean. Necesita numpy:

```sh
python3 tools/rendermodels/touch_plus_model.py fit --outliers \
    --steamvr ~/.local/share/Steam/steamapps/common/SteamVR
```

El formato `.snailrm` está documentado en la cabecera del script y lo lee
`crates/snail-vrclient/src/render_models.rs`.
