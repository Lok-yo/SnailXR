# snail-openxr-client

Quest-facing OpenXR integration for SnailXR. It owns OpenXR loader, instance,
session, frame-loop, swapchain, and Vulkan presentation sequencing. Android
lifecycle and native handles terminate at this boundary and do not enter
`snail-core`, `snail-protocol`, `snail-timing`, `snail-transport`, or
`snail-runtime`.

M5 established the stereo projection layer. M6 locates VIEW and active
Touch Plus/Touch/simple left/right grip spaces relative to LOCAL at one
predicted display time, converts OpenXR validity/time/velocity data into a
fixed-size `snail-core::TrackingSnapshot`, and maintains an explicit
reference-space generation. Runtime-undefined invalid components are
canonicalized before leaving the adapter. M7 presents a fixed-size
checkerboard/moving-marker plan whose frame and timestamp bits are generated
without per-frame heap allocation; Vulkan translation remains private to the
Android adapter. M7-3 accepts only a portable frame identity/source timestamp
and a new/reuse/local selection from the app composition root. There is still
no networking, protocol parser, codec, SteamVR, or PC runtime integration in
this crate. Small pure models verify frame/session call order,
checked `timespec` arithmetic, tracking validity, pending reference-change
timing, and synthetic layout on any host. The Android implementation is
compiled only for `target_os = "android"`.

UX-8 adds application quad layers over the projection (`OverlayClient` in
`src/overlay.rs`): the app declares fixed-size swapchains once, returns the
quads to compose each frame, and publishes RGBA images by revision. The
Android loop uploads an image (staging buffer + `vkCmdCopyBufferToImage`)
only when its revision moves, and never waits on a busy staging buffer. It
also locates the `aim/pose` action for the menu laser. The overlay decides
which controller input reaches `publish_tracking`. `NoOverlay` keeps the
previous behaviour.

BUB-5 adds «Gota» layers for the Rocío menu (plan
`docs/plans/BUBBLE_MENU_ROCIO_PLAN.md`). The app declares them with
`OverlayClient::goo_layer_specs` (layer and atlas size, at most
`MAX_GOO_LAYERS`), publishes a content atlas by revision
(`latest_goo_atlas`) and each frame returns `GooQuad`s carrying the scene as
`snail_ui::GooUniforms`. `src/goo_pipeline.rs` runs the compute shader of
`snail-ui` (`GOO_SHADER_SPV`) into an `R8G8B8A8_UNORM` storage image and
copies it into the layer's swapchain image, uploading the atlas in the same
command buffer when it changed. A layer is redrawn only when its uniforms or
atlas change, and a render never waits: while the previous one runs the
compositor keeps the last image. Timestamps around the dispatch feed the
`BUB-5 goo layer` log line (every 10 s and at shutdown). The «Gota» layers are
composed after the desktop layer and before the image quads. If the
pipeline cannot be created or a render fails, `OverlayFrameInput::goo_available`
turns false and the app falls back to image quads (plan B).
`cargo test -p snail-openxr-client --lib goo_gpu` runs the same pipeline on
the PC's GPU and compares it with `Canvas::goo_scene` (skipped without Vulkan).

UX-9 enables `XR_FB_display_refresh_rate` when the runtime has it. The loop
hands the overlay the supported and current rates (`DisplayRefresh` in
`OverlayFrameInput`) and applies `OverlayFrameOutput::request_refresh_hz`
when it names a supported rate; `DisplayRefreshRateChangedFB` updates the
current rate.

UX-11 adds the desktop screen. A frame converted with
`begin_hardware_buffer_sample_for_desktop` is not projected: the loop copies
it (once per new frame) into a desktop swapchain sized like the stream and
submits a cylinder layer (`XR_KHR_composition_layer_cylinder`) or a quad,
placed by the portable `src/desktop.rs` (`desktop_anchor`, `desktop_shape`,
tested on the host) from `OverlayFrameOutput::desktop_layout`. The copy keeps
its decoded frame out of the recycler until its fence signals. A switch
between desktop and immersive content fades in from black with
`XR_KHR_composition_layer_color_scale_bias` when the runtime has it.

External dependencies are target-specific and justified in
[`ADR-0002`](../../docs/decisions/ADR-0002-M5-QUEST-OPENXR-BOOTSTRAP.md):
`openxr` supplies generated bindings, `ash` supplies Vulkan bindings, and
`android-activity` owns the native Android lifecycle bridge. M6 adds an
explicit Android-only `libc` edge for `CLOCK_MONOTONIC`/`timespec`; native time
types remain private to this adapter.

From the workspace root, run:

```sh
cargo test -p snail-openxr-client
cargo clippy -p snail-openxr-client --all-targets --all-features
```

The host checks exercise pure lifecycle, sequencing, time, tracking, and M7
synthetic-pattern normalization models. Build the hardware integration through
`apps/snail-quest/android` as documented by the app.
