# Streamers: clips y espejo para OBS

Guía de uso (RFC-0010). Todo está **desactivado** hasta que lo activas.

## Clips (replay buffer)

1. En el visor, abre el menú (mantén B), toca la burbuja **Streamers** a la derecha de la lente y
   activa **Guardar clips**.
2. Elige la **duración**, de 10 s a 5 min. Se recomiendan **30 s**. Justo debajo de «Guardar clips»
   verás cuánta memoria del PC usa (unos 80 MB para 30 s en calidad Alta).
3. Para guardar, tienes tres opciones:
   - El botón **Guardar clip** de la burbuja.
   - La gota **Clip** del reloj, que aparece mientras los clips están activos.
   - En el PC: `snail-server ctl clip save`, que puedes asignar a una tecla de Hyprland, por
     ejemplo `bind = SUPER, F9, exec, snail-server ctl clip save`.
4. Los clips se guardan en `~/Vídeos/SnailXR/SnailXR_AAAA-MM-DD_HH-MM-SS.mp4`: vídeo más audio
   del juego en AAC, si `ffmpeg` está instalado. Sin ffmpeg quedan en `.mov` con audio PCM.

**Opciones:**
- **Calidad:** Normal 12, Alta 20 o Máx 35 Mbps a 1080p60.
- **Codec:** H.264 (máxima compatibilidad), HEVC o AV1 (mejor calidad al mismo bitrate, lo que
  permite usar calidad Normal para archivos más pequeños). En el visor solo se activan los que tu
  GPU puede codificar.
- **Incluir mi voz:** añade el micrófono del visor como segunda pista de audio.

**Qué graba:** el ojo izquierdo del juego con la **cámara estable**. Quita el temblor de la cabeza
y nivela el horizonte, pero sigue los giros rápidos. En modo escritorio se pausa a propósito, para
que nunca salga tu monitor. Los menús de SnailXR nunca aparecen.

Desde stdin de `snail-server serve` también tienes:
- `clips on|off`
- `mirror on|off`
- `clip 30` (la duración en segundos)
- `clip save`
- `set clip_codec av1`
- `save` (deja los ajustes en `server.conf`)

## Espejo para OBS

1. Instala el plugin: `tools/install_obs_plugin.sh`. Funciona con OBS nativo y con Flatpak, sin
   root.
2. Reinicia OBS y añade la fuente: Fuentes → + → **SnailXR (vista VR)** (o **SnailXR (VR view)** si
   OBS está en inglés).
3. En la burbuja Streamers, activa **Espejo para OBS**. Cuando OBS se conecte verás «OBS conectado
   · 60 fps» y un punto morado en la burbuja.

Solo OBS ve la imagen: no se abre ninguna ventana ni se crea ningún dispositivo de cámara o nodo
de PipeWire. Para el audio, añade en OBS el monitor del sink `snailXR (Audio)`.

**Diagnóstico sin OBS** (compilado al ejecutar `tools/install_obs_plugin.sh` o `integrations/obs-snailxr/build.sh`):
`integrations/obs-snailxr/build/snailxr-mirror-probe --frames 60` muestra la configuración y los
fps.
