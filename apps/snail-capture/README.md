# snail-capture

Desktop capture helper for SnailXR (UX-10, [ADR-0010](../../docs/decisions/ADR-0010-OWN-DESKTOP-CAPTURE-KMS.md)).
It reads what the GPU scans out on a monitor (DRM/KMS) and hands it to
`snail-server` as DMA-BUFs, with no Wayland protocol, PipeWire or portal.

```text
snail-capture probe [--card /dev/dri/cardN]
snail-capture serve [--card /dev/dri/cardN] [--socket PATH]
```

- `probe` lists outputs (`DP-1`…), their primary, cursor and overlay planes
  with format and modifier, and whether this binary may read framebuffers.
- `serve` waits for `snail-server` on `capture.sock` in the SnailXR IPC
  directory (`$XDG_RUNTIME_DIR/snailxr`, else `~/.local/share/snailxr/run`)
  and captures the output it asks for (Canal C, `snail_local_ipc::capture_ipc`).

## Privilege

`DRM_IOCTL_MODE_GETFB2` only returns buffer handles to the DRM master (the
compositor) or to a process with `CAP_SYS_ADMIN`. Without it, `probe` still
lists everything and `serve` answers `NotPrivileged`.
`tools/install_capture_helper.sh` installs the binary root-owned in
`/usr/local/libexec/snailxr/` and runs `setcap cap_sys_admin+ep` on it;
`tools/uninstall_capture_helper.sh` removes it. `snail-server` never gets
the capability.

What the helper does with it, and nothing else:

- Opens one `/dev/dri/cardN` and uses read-only KMS ioctls: resources,
  CRTCs, connectors, encoders, planes, plane properties, `GETFB2`, vblank
  waits. It never sets modes, never becomes DRM master and never maps
  buffers.
- Exports only the primary and cursor plane framebuffers of the CRTC the
  server picked (`PRIME_HANDLE_TO_FD`, read-only, close-on-exec) and closes
  every handle `GETFB2` gave right away.
- Listens on a Unix socket in an owner-only (`0700`) directory and accepts
  only peers with its own UID (`SO_PEERCRED`). No network sockets.
- Sets `PR_SET_NO_NEW_PRIVS` and `PR_SET_DUMPABLE=0` at startup, so the same
  user cannot ptrace it or read its memory, and it never execs anything.

A user who can connect could already see this screen; the helper gives no
access to other users' sessions or to other devices.

## Capture loop

1. `DRM_IOCTL_WAIT_VBLANK` on the CRTC: frames follow the monitor's refresh.
2. With `max_fps`, vblanks closer than the frame interval are skipped.
3. The primary plane's `fb_id` and the cursor plane (framebuffer and
   `CRTC_X`/`CRTC_Y`) are compared with the last frame. **If nothing changed,
   no frame is sent**: a still desktop costs a few ioctls per vblank and no
   encoder work.
4. A changed framebuffer is exported once per buffer object. Its identity is
   the DMA-BUF (device and inode of the exported file) plus layout, not
   `fb_id`, which the kernel reuses. The server gets `Register` with the fd
   the first time; later frames only name the buffer. Six buffers per kind
   are kept; the least recently used one is unregistered.
5. Each frame reports the vblank time, the vblanks skipped since the last
   one, the source rectangle (`SRC_*`), the cursor buffer and position, and
   how many active overlay planes it does not include (direct scanout of a
   video or a fullscreen window, which needs compositing; measured here, see
   the plan's risks).

The compositor reuses a scanout buffer after its next flip. The receiver
copies it on the GPU right away (in `snail-server`, UX-11) and falls back to
VA-API VPP for modifiers Vulkan cannot import (Intel CCS on DG2). This keeps
GPU code out of the privileged binary.

Framebuffers whose planes live in different buffer objects are refused
(`UnsupportedFramebuffer`): one fd describes one buffer. Scanout buffers on
Intel and AMD use one object for all planes, CCS included.

## Checking it

```bash
cargo run -p snail-capture -- probe
tools/install_capture_helper.sh            # asks for sudo once
/usr/local/libexec/snailxr/snail-capture serve &
cargo run -p snail-local-ipc --example capture_check -- 120
```

`capture_check` connects like the server, lists the outputs, captures the
first active one and prints frames per second, skipped vblanks, buffer
registrations, formats and modifiers.
