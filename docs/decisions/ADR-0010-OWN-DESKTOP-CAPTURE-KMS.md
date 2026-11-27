# ADR-0010 — Captura de escritorio y puntero propios (DRM/KMS + uinput), sin Wayland ni PipeWire

- Estado: aceptado por el dueño, 2026-11-18.
- Alcance: modo escritorio de `snail-server serve`, captura de monitor y de ventana, y
  control del ratón con el láser del mando.
- Plan: [UX_MENU_DESKTOP_PLAN.md](../plans/UX_MENU_DESKTOP_PLAN.md), PRs UX-10 a UX-13.

## Contexto

El dueño tuvo malas experiencias con la captura de GPU y CPU por
`xdg-desktop-portal` + PipeWire en Wayland y pidió una integración propia. El PC de
referencia es Hyprland sobre una Intel Arc A750 (`/dev/dri/card1`, `renderD128`).
El servidor ya importa DMA-BUF con su `drm_modifier` por **Canal B**
(`snail-local-ipc/frame_ipc.rs`, `SCM_RIGHTS`) y los procesa con Vulkan
compute → VA-API.

## Decisión

### Helper `snail-capture`

Binario aparte y pequeño, con `cap_sys_admin` puesto por
`tools/install_capture_helper.sh` (`setcap`). El servidor **no** recibe privilegios.

- Solo acepta conexiones de su mismo UID (`SO_PEERCRED`) por un socket Unix privado
  (`0700`). No abre puertos de red.
- Solo expone dos cosas: entregar framebuffers de un CRTC elegido e inyectar eventos de
  un puntero virtual.

### Captura de monitor (KMS)

- `DRM_IOCTL_MODE_GETRESOURCES` / `GETCRTC` / `GETPLANERESOURCES` / `GETPLANE` para
  hallar el plano primario, los overlays activos y el plano de cursor de cada CRTC.
- `DRM_IOCTL_MODE_GETFB2` da `fb_id`, formato, modifier y un handle GEM por plano;
  `DRM_IOCTL_PRIME_HANDLE_TO_FD` da los DMA-BUF. Todo con ioctls declarados en el
  workspace y `libc`; nada de libdrm.
- Los DMA-BUF se mandan al servidor con el **mismo registro de Canal B** que usa
  `vrclient` (formato, modifier, offsets y pitches). La captura es una fuente más.
- **Ritmo**: se espera al vblank del CRTC. Si `fb_id` no cambió desde el último frame,
  no se emite frame y el encoder no trabaja con el escritorio quieto.
- **Coherencia**: el compositor reutiliza el buffer después del siguiente flip. El
  servidor hace una **copia GPU explícita** a una imagen propia justo al recibirlo y
  publica su duración en la telemetría (objetivo ≤ 0,5 ms a 1440p).
- **Cursor**: se lee el plano de cursor (buffer y posición del CRTC) y se compone en el
  shader de muestreo. Si el compositor dibuja el cursor por software, ya viene en el primario.
- **Formatos**: XRGB/ARGB8888, XRGB2101010 y modifiers tiled de Intel. Si Vulkan no
  importa un modifier con CCS (DG2), el frame va directo a **VA-API VPP**, que convierte
  y escala antes del encoder.

### Captura de ventana (IPC de Hyprland)

- Socket de comandos de Hyprland, `j/clients`, que da dirección, workspace, posición y
  tamaño de cada ventana. Se parsea con el JSON propio que ya hay en `snail-vrclient`,
  movido a un crate compartido.
- Al elegir una ventana: `dispatch focuswindow address:0x…` y el servidor **recorta** su
  rectángulo de la captura del monitor. Los eventos de `.socket2.sock` siguen
  movimientos, cambios de tamaño y cierres.
- **Limitación aceptada**: sin cooperación del compositor no se captura una ventana
  tapada o en otro workspace. El menú avisa y ofrece volver a enfocarla.

### Puntero (uinput)

- El helper crea un dispositivo `uinput` absoluto (`ABS_X`/`ABS_Y` con el rango del
  monitor, `BTN_LEFT`/`BTN_RIGHT`/`BTN_MIDDLE`, `REL_WHEEL`/`REL_HWHEEL`).
- Se ata al monitor capturado con `keyword device[snailxr-pointer]:output <monitor>`
  por IPC. Si no se puede, se usa `dispatch movecursor x y` para la posición y
  `uinput` solo para los botones y la rueda.
- Solo se activa en sesiones **emparejadas** (RFC-0006, `PAIRING_V1`).

## Consecuencias

- **A favor**: independiente del compositor para el monitor (vale para Hyprland, otro
  compositor Wayland o X11); camino 100 % GPU de extremo a extremo; cero dependencias
  nuevas (sin D-Bus, sin libpipewire, sin libei); sin diálogos de permisos cada vez.
- **En contra**:
  - `cap_sys_admin` en un binario. Se mitiga con un helper mínimo, mismo UID, sin red,
    con auditoría en su PR y `tools/uninstall_capture_helper.sh`.
  - El acceso a `/dev/uinput` (hoy `root:input` con ACL) necesita regla udev o la
    capacidad en el helper; el instalador lo documenta.
  - La captura de ventana depende de Hyprland y de que la ventana esté visible.
  - Los planos overlay con direct scanout obligan a componer varios planos; se mide en UX-10.

## Alternativas descartadas

- **Portal ScreenCast + PipeWire**: descartado por el dueño (fiabilidad y rendimiento).
- **`hyprland-toplevel-export-v1` / `wlr-screencopy`**: son protocolos Wayland y atan la
  captura al compositor, cosa que el dueño quiere evitar.
- **Captura por CPU (`/dev/fb0`, X11 `XGetImage`)**: copias a CPU incompatibles con
  la latencia objetivo.
- **libei / portal RemoteDesktop para el puntero**: dependencia y diálogo de portal.
