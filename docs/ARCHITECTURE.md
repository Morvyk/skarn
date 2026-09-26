# Skarn architecture

Skarn is a KMS/DRM-only Wayland compositor written in Rust on top of Smithay 0.7,
with a custom Vulkan renderer (ash 0.38). There is no winit/X11 backend and no
EGL/GL anywhere. Direct scanout and zero-copy are first-class: every buffer the
compositor touches is a dma-buf, client buffers go straight onto KMS planes when
the hardware allows it, and the CPU only touches pixels when a client hands us a
`wl_shm` buffer (which must be uploaded to the GPU once).

This document is the contract between the modules. Exact Smithay 0.7 signatures
live in the API maps produced during design (`docs/apimaps/`), which are the
ground truth for trait shapes.

## Target platform facts (probed on the development machine)

* GPU: NVIDIA RTX 5090, open kernel module 610.57, Vulkan 1.4.
* `VK_EXT_image_drm_format_modifier`, `VK_EXT_external_memory_dma_buf`,
  `VK_KHR_external_memory_fd`, `VK_KHR_external_semaphore_fd`,
  `VK_KHR_external_fence_fd`, `VK_EXT_queue_family_foreign`,
  `VK_EXT_physical_device_drm`, `VK_KHR_dynamic_rendering`,
  `VK_KHR_synchronization2`, `VK_KHR_timeline_semaphore` are all present.
* Fences and semaphores support `SYNC_FD` export and import.
* Max push constant size is 256 bytes.
* Every 8/10/16-bit RGBA format supports dma-buf import for both `SAMPLED` and
  `COLOR_ATTACHMENT` usage with the six NVIDIA block-linear modifiers
  (`0x0300000000606010..15`, dedicated allocation required) and with
  `DRM_FORMAT_MOD_LINEAR` (no dedicated allocation required).
* Smithay 0.7 enables `IN_FENCE_FD` on NVIDIA when the driver is >= 560.35.3, so
  the render fence exported by the renderer is passed to the atomic commit and
  the CPU never blocks on GPU work.
* Verified end to end with a standalone probe on the render node: GBM (backend
  "nvidia") allocates `RENDERING|SCANOUT` buffers with a block-linear modifier
  when given the full list, the dma-buf imports into a `VkImage` with explicit
  plane layouts, dynamic rendering writes land in the buffer (checked by CPU
  mapping a linear one), and a `SYNC_FD` exported from the submit fence signals.
* Two traps found by that probe: asking GBM for `[LINEAR]` only with
  `RENDERING|SCANOUT` returns a buffer whose modifier reads as `Invalid`
  (treat as linear on import, never advertise `Invalid`), and exporting a
  `SYNC_FD` from a `VkFence` resets the fence (copy transference), so waiting on
  that `VkFence` afterwards blocks forever. Skarn waits on the exported fd or on a
  timeline semaphore instead.

## Crate layout

The repository is a Cargo workspace: the compositor (`skarn`, the root package) and three members,
`protocols/` (`skarn-protocols`, the private `skarn_portal_v1` protocol generated with
wayland-scanner, server bindings for Skarn and client bindings for the portal), `portal/`
(`xdg-desktop-portal-skarn`) and `file-chooser/` (`skarn-file-chooser`). A plain `cargo build`
builds the compositor alone; `--workspace`, `make` or `cargo run` (through
`tools/cargo-runner.sh`) build the helpers next to it.

```
src/
  main.rs            CLI entry: `skarn` (run the compositor), `--test-renderer`, `--check-config`,
                     `--ui-preview`
  state.rs           Skarn (global state), all wayland handler impls not owned by a subsystem
  client.rs          ClientState, ClientRole (regular, portal, dialog, sandboxed),
                     wp_security_context_v1 listeners
  hooks.rs           Cross-subsystem notifications (window closed, output added/removed, ...)
  shell.rs           xdg-shell / decoration handling, window placement, focus
  window.rs          xdg-shell vs X11 windows, transient (dialog) windows
  input.rs           libinput event -> seat dispatch, keybindings, global shortcut grabs
  cursor.rs          Xcursor loading with an embedded fallback; MemoryRenderBuffer
  foreign.rs         xdg-foreign v1 + v2 (handles the portal resolves to parent windows)
  capture/           Screen capture: toplevel list, capture sources, copy-capture sessions,
                     cursor sessions, capture rendering, mirrors and thumbnails, policy
  portal/            The portal's supervisor and session environment, skarn_portal_v1,
                     shortcut grabs, dialog clients, parent windows
  ui/                Skarn's own dialogs (picker, shortcuts dialog, colour picker), the sharing
                     indicator, the modal manager, the widget kit (ui/kit/), --ui-preview
  backend/
    mod.rs           Backend: session, udev, devices, the render loop glue
    device.rs        Per-GPU state: DrmDevice, GbmDevice, VulkanRenderer, surfaces
    surface.rs       Per-CRTC state: Output, DrmCompositor, frame scheduling
    scanner.rs       Minimal connector/CRTC scanner (replacement for smithay-drm-extras)
    overlay.rs       Overlays: the dialogs, the scrim, the indicator, debug thumbnails
  render/
    mod.rs           VulkanRenderer + the Smithay trait impls (RendererSuper, Renderer,
                     Bind<Dmabuf>, ImportDma, ImportDmaWl, ImportMem, ImportMemWl,
                     ExportMem)
    device.rs        Instance/physical device selection by DrmNode, logical device,
                     queue, extension loading
    format.rs        Fourcc <-> vk::Format table, swizzles, format/modifier queries
    dmabuf.rs        dma-buf import (explicit plane layouts, dedicated memory)
    texture.rs       VulkanTexture (Arc<ImageInner>), VulkanTarget
    frame.rs         VulkanFrame: command recording, dynamic rendering, draw calls
    pipeline.rs      Pipelines (texture, solid), pipeline layout, descriptor pool
    sync.rs          VulkanFence (Smithay `Fence` impl), sync_fd export/import
    upload.rs        Staging buffers for shm uploads (ImportMem)
    offscreen.rs     Offscreen textures (capture staging images, mirrors, thumbnails)
    export.rs        Readback (ExportMem), synchronous and asynchronous
    selftest.rs      `--test-renderer`: render + readback on the render node, no KMS
shaders/             GLSL sources, compiled by build.rs with glslc (prebuilt fallback)
protocols/           skarn-protocols: protocols/skarn-portal-v1.xml, roundtrip test, portal-probe
portal/              xdg-desktop-portal-skarn (see below)
file-chooser/        skarn-file-chooser (see below)
data/                skarn.portal, skarn-portals.conf, skarn.desktop, skarn-file-chooser.desktop
```

## Renderer design

### Types

```rust
pub struct VulkanRenderer { ... }               // one per GPU, !Send is fine
pub struct VulkanTexture(Arc<TextureInner>);    // Clone; Texture impl
pub struct VulkanTarget<'buf> { dmabuf: &'buf Dmabuf, image: Arc<TargetImage> }  // Framebuffer<'buf>
pub struct VulkanFrame<'frame, 'buf> { renderer: &'frame mut VulkanRenderer, target: &'frame mut VulkanTarget<'buf>, ... }
pub struct VulkanError (thiserror enum)
pub struct VulkanFence { ... }                  // implements smithay::backend::renderer::sync::Fence
```

`RendererSuper`: `Error = VulkanError`, `TextureId = VulkanTexture`,
`Framebuffer<'b> = VulkanTarget<'b>`, `Frame<'f,'b> = VulkanFrame<'f,'b>`.

Constructor: `VulkanRenderer::new(node: &DrmNode) -> Result<VulkanRenderer, VulkanError>`
selects the physical device whose `VK_EXT_physical_device_drm` primary or render
major/minor matches the node. `VulkanRenderer::new_for_any_device()` is used by
the self test.

### Device

* One graphics queue. Device extensions: image_drm_format_modifier,
  external_memory_dma_buf, external_memory_fd, external_semaphore_fd,
  external_fence_fd, queue_family_foreign, dynamic_rendering (or core 1.3),
  synchronization2 (or core 1.3), timeline_semaphore (core 1.2).
* Vulkan 1.3 core features enabled: dynamicRendering, synchronization2,
  timelineSemaphore.
* Command pool with `RESET_COMMAND_BUFFER`; a ring of N=3 frame slots
  `{ command_buffer, fence(export SYNC_FD), semaphore, retire list }`. Before
  reusing a slot, wait its fence, then destroy everything on its retire list.

### Formats

`format.rs` holds the fourcc -> vk::Format table copied from Smithay's
`backend/allocator/vulkan/format.rs`. Supported for import (both sampled and
render targets): Argb8888, Xrgb8888, Abgr8888, Xbgr8888, Argb2101010,
Xrgb2101010, Abgr2101010, Xbgr2101010, Abgr16161616f, Xbgr16161616f (and the
8-bit RGB/BGR variants where the table has them). Alpha-less fourccs get an image
view with `components.a = ONE`.

`ImportDma::dmabuf_formats()` and `Bind::supported_formats()` are computed at
startup by querying `vkGetPhysicalDeviceFormatProperties2` +
`DrmFormatModifierPropertiesListEXT` for each format, then filtering with
`vkGetPhysicalDeviceImageFormatProperties2` (tiling DRM_FORMAT_MODIFIER_EXT,
external handle DMA_BUF_EXT) for `SAMPLED` (import set) and `COLOR_ATTACHMENT`
(render-target set). Both sets include LINEAR and the NVIDIA block-linear
modifiers on the target machine. `ImportMem::mem_formats()` returns the formats
that are `TRANSFER_DST | SAMPLED` with optimal tiling (all of the above).

`ImportMemWl::shm_formats()` returns Argb8888, Xrgb8888, Abgr8888, Xbgr8888 (the
wl_shm mandatory ones plus the ABGR pair).

### dma-buf import (dmabuf.rs)

Import is used for both client textures (`SAMPLED | TRANSFER_SRC`) and scanout
render targets (`COLOR_ATTACHMENT | TRANSFER_SRC | TRANSFER_DST`):

1. `vk::ImageCreateInfo` with `tiling = DRM_FORMAT_MODIFIER_EXT`, the vk format
   for the fourcc, `sharing_mode = EXCLUSIVE`, `initial_layout = UNDEFINED`,
   chained with `ExternalMemoryImageCreateInfo { handle_types: DMA_BUF_EXT }` and
   `ImageDrmFormatModifierExplicitCreateInfoEXT { modifier, plane_layouts }` where
   each `SubresourceLayout { offset, row_pitch: stride, size: 0, array_pitch: 0, depth_pitch: 0 }`
   comes from the Dmabuf's per-plane offsets/strides.
2. `dup()` the plane-0 fd (import consumes the fd). Query
   `get_memory_fd_properties(DMA_BUF_EXT, fd)`; pick a memory type in
   `memory_type_bits & image_requirements.memory_type_bits`.
3. Allocate with `MemoryAllocateInfo` chained with `ImportMemoryFdInfoKHR` and
   `MemoryDedicatedAllocateInfo { image }` (dedicated always; NVIDIA requires it for
   block-linear and it is harmless for linear).
4. `bind_image_memory`, create the image view (swizzle A=ONE for X formats).
5. Cache: `HashMap<WeakDmabuf, Arc<...>>` per usage kind. Before each frame and in
   `cleanup_texture_cache`, drop entries whose `WeakDmabuf::upgrade()` fails, but
   only destroy Vulkan objects through the retire list of the current frame slot.

Multi-plane fourccs (YUV) are not supported in this milestone; `import_dmabuf`
returns `VulkanError::UnsupportedFormat`.

### Layouts and queue ownership

Imported images live in `GENERAL` layout and are owned by
`QUEUE_FAMILY_FOREIGN_EXT` between frames. In every frame:

* acquire barrier per used image: `src_queue = FOREIGN_EXT, dst_queue = ours`,
  old layout `UNDEFINED` the first time the image is ever used, `GENERAL`
  afterwards (contents must be preserved because DrmCompositor relies on buffer
  age and only re-renders damage); new layout `GENERAL` for textures,
  `COLOR_ATTACHMENT_OPTIMAL` for the target.
* release barrier at the end: back to `GENERAL`, `dst_queue = FOREIGN_EXT`.

Textures created by `ImportMem` are device-owned optimal-tiling images in
`SHADER_READ_ONLY_OPTIMAL`; uploads transition TRANSFER_DST -> SHADER_READ_ONLY.

### Frame recording (frame.rs)

`Renderer::render(&mut self, fb, output_size, dst_transform)`:

1. Pick the next frame slot (wait its fence, run its retire list, reset its
   command buffer). If an upload batch is pending, submit it first (same queue,
   so submission order provides the barrier semantics).
2. Begin the command buffer, acquire barrier for the target, `cmd_begin_rendering`
   with `load_op = LOAD, store_op = STORE`, full-target render area, viewport =
   full target, scissor set per draw.
3. Return `VulkanFrame` with the projection: unit quad -> pixel space of the
   *output* (size `output_size`) -> transformed by `dst_transform` into
   framebuffer pixel space -> NDC. Vulkan NDC has Y down, which conveniently
   matches Wayland/Smithay's Y-down physical coordinates, so the vertical flip
   that the GL renderer needs is *not* applied.

`Frame` methods:

* `clear(color, at)`: `cmd_clear_attachments` with one `ClearRect` per damage
  rect (rects are already in framebuffer space after `dst_transform`).
* `draw_solid(dst, damage, color)`: solid pipeline, one draw per damage rect with
  scissor = damage ∩ dst.
* `render_texture_from_to(texture, src, dst, damage, opaque_regions, src_transform, alpha)`:
  bind the texture pipeline (blend `ONE, ONE_MINUS_SRC_ALPHA` premultiplied), push
  constants `{ mvp for dst, uv matrix for src rect + src_transform, alpha }`,
  descriptor set with the texture's image view + sampler (sampler chosen from
  upscale/downscale filters), one draw (4 vertices, triangle strip) per damage
  rect with scissor = damage ∩ dst. The uv math follows the GL renderer: the unit
  quad is transformed by `src_transform.invert()` (matching Smithay's convention
  for buffer transforms), scaled by `src.size / texture.size` and offset by
  `src.loc / texture.size`.
* `wait(sync)`: if `sync` wraps our `VulkanFence`, add its timeline value as a
  wait; else if `sync.export()` gives a sync_fd, import it into a fresh binary
  semaphore (temporary import, `SYNC_FD`) added to the submit's wait list; else
  `sync.wait()` on the CPU.
* `finish(self)`: end rendering, release barrier, end the command buffer, submit
  with the slot's exportable fence, export a `SYNC_FD` from that fence
  (`get_fence_fd`), and return `SyncPoint::from(VulkanFence { fd, fence handle, device })`.
  `Fence::is_signaled` polls the fd (`poll` with zero timeout),
  `wait` polls the fd until readable, `is_exportable = true`, `export = dup(fd)`.

The `TINT` debug flag mixes a pink tint into texture draws (via push-constant
color alpha).

### Colour pipeline (shaders/color.glsl, src/color/math.rs)

Every draw carries a `Conversion` (see `docs/HDR.md`): the push constant block is
192 bytes (`mvp`, `uv_mat`, `uv_off`, `color`, `color_params`, `color_params2`
and a 3x4 colour matrix; `shaders/push_constants.glsl` is shared by all shaders
through `#include`). Identity conversions skip all arithmetic so SDR content on
an SDR output and PQ content on a PQ output are bit-exact; otherwise the fragment
shader decodes, converts primaries and re-encodes exactly as the CPU reference in
`math.rs` does. `VulkanRenderer::set_output_color` sets the target encoding and
`VulkanFrame::set_source_color` tags the next draw.

### Uploads (upload.rs, ImportMem)

`import_memory(data, format, size, flipped)` creates an optimal-tiling image
(`TRANSFER_DST | SAMPLED`), records a staging copy in the pending upload batch
and transitions to `SHADER_READ_ONLY_OPTIMAL`. `update_memory(texture, data, region)`
copies only the region (stride = full row of `data`, so use `buffer_row_length`).
`import_shm_buffer(buffer, surface, damage)` uses `with_buffer_contents` and, if
a texture for this renderer's `ContextId` is cached on the surface's `data_map`
(a `RefCell<HashMap<ContextId<VulkanTexture>, VulkanTexture>>`, the same trick the
GL renderer uses), updates only the damage rects.

### Readback (ExportMem)

`copy_framebuffer` / `copy_texture` record an image->host-visible buffer copy
into a one-shot command buffer, submit, and hand back a `VulkanTextureMapping`
holding the buffer. `map_texture` waits the copy fence and maps the memory. Used
by the self test and `--ui-preview`. Screen captures into shm buffers must never
block the event loop, so `copy_texture_async` (`export.rs`) submits the same copy
with a fence of its own exported as a `sync_file`; the capture code watches that
fd in the event loop and maps the copy once it is readable.

### Offscreen textures (offscreen.rs)

`Offscreen<VulkanTexture>` + `Bind<VulkanTexture>`: device-local optimal-tiling
images the renderer draws into and samples from, for content that never leaves
the GPU (a capture session's staging image, an output's mirror, a thumbnail).
Unlike a dma-buf they belong to our queue for their whole life: no queue-family
transfers and no `GENERAL` layout. They rest in `SHADER_READ_ONLY_OPTIMAL`; a
frame moves them to `COLOR_ATTACHMENT_OPTIMAL` and back, a readback to
`TRANSFER_SRC_OPTIMAL` and back, and since every use is a submit on the one
queue these barriers order a render before whatever samples or copies the image
next, without a CPU wait.

## Backend design

Modelled on Smithay's anvil `udev.rs`, restricted to KMS and a single renderer
type:

* `LibSeatSession::new()`; session events pause/activate DRM devices and reset
  compositor buffers.
* `UdevBackend::new(seat)`; `primary_gpu(seat)`. Only the primary GPU is used in
  this milestone; other GPUs are logged and skipped.
* `Device` = `DrmOutputManager` (wrapping the `DrmDevice`, allocator, exporter
  and one `DrmCompositor` per CRTC; it carries the modifier fallback ladder for
  bandwidth-limited modesets), `GbmDevice`, `VulkanRenderer`, connector scanner,
  `HashMap<crtc, Surface>`. The DRM event source maps VBlank -> `frame_finished`
  and logs errors.
* `Surface` = `Output` (global + mapped into `Space`), `DrmOutput<GbmAllocator<DrmDeviceFd>, GbmFramebufferExporter<DrmDeviceFd>, FrameUserData, DrmDeviceFd>`,
  per-surface dma-buf feedback (render tranche + scanout tranche from the
  compositor's plane formats), frame scheduling timer, `pending`/`dirty` flags.
  `FrameUserData` holds the presentation feedback and the frame's render
  elements: each element keeps a Smithay `Buffer` clone alive, and dropping that
  clone is what signals the client's release point, so the elements are dropped
  in the vblank handler, after KMS has waited on the render fence.
* Overlay planes stay enabled (anvil and cosmic-comp clear them on NVIDIA);
  `SKARN_NO_OVERLAY_PLANES=1` is the kill switch and
  `SKARN_DISABLE_DIRECT_SCANOUT=1` forces full composition.
* Render: `elements = cursor element(s) ++ space_render_elements(...)`, then
  `compositor.render_frame(renderer, &elements, CLEAR_COLOR, FrameFlags::DEFAULT)`
  (DEFAULT allows primary, overlay and cursor plane scanout). If the result is
  not empty, `queue_frame(())`. Presentation feedback and frame callbacks follow
  anvil's `post_repaint`. On VBlank: `frame_submitted()`, mark presentation
  feedback, and schedule the next repaint (immediately if dirty, else idle until
  a commit dirties the output).
* Explicit sync: `DrmSyncobjState` is created when `supports_syncobj_eventfd`.
* dma-buf feedback: default feedback from the render node with the renderer's
  import formats; per-surface feedback adds a scanout tranche when the surface's
  primary output has a compositor.

## Wayland state

`Skarn` implements: CompositorHandler, BufferHandler, XdgShellHandler,
XdgDecorationHandler (always ServerSide; borders are compositor-drawn later),
ShmHandler, DmabufHandler, DrmSyncobjHandler, SeatHandler, DataDeviceHandler
(+ client/server dnd grab handlers), OutputHandler, PresentationHandler (via
PresentationState), FractionalScaleHandler, ViewporterState, XdgActivation is
omitted for now. The `desktop::Space<Window>` holds toplevels; `PopupManager`
holds popups.

Subsystems that came later own their protocols (the rule of `docs/design/portal`
D7): a subsystem module creates its globals in its constructor and puts its
`delegate_*!`, dispatch and handler impls in its own files, and `state.rs` only
holds the field. `CaptureState` (`src/capture/`) has ext-foreign-toplevel-list-v1,
ext-image-capture-source-v1 and ext-image-copy-capture-v1; `PortalState`
(`src/portal/`) has `skarn_portal_manager_v1` and `skarn_screenshot_manager_v1`;
`ForeignState` (`src/foreign.rs`) has xdg-foreign v1 and v2; `src/client.rs` has
`wp_security_context_v1`. An event several subsystems care about (a window
closed for good, an output added or removed, the set of capture sessions or
thumbnails changed) is reported by its event site calling one hook of
`src/hooks.rs`, to which each subsystem adds a line; no event site reaches into
another subsystem's state.

## Window decorations (src/decor)

Decorations are server-side and drawn as ordinary render elements after each window's
surfaces, front to back (`output_elements` in `backend/render_elements.rs` iterates the
`Space` itself instead of `space_render_elements` so a window and its frame stay adjacent in
z-order). The frame is `titlebar_height` above the client geometry and `border_width` on the
other three sides; `FrameLayout` computes every rectangle in frame-local logical coordinates
and `hit_test` maps a point to titlebar / button / resize edge. The resize handle is
`resize_handle_width` wide, border included: `FrameLayout::handle_margin` is the part the border
does not cover, an invisible band outside the frame that `hit_test` answers for but that is
neither drawn nor counted in the frame's size (placement and the client offset ignore it). Maximized windows are sized to
the output minus the titlebar; fullscreen windows have no frame (they keep the direct scanout
path).

Rounded corners are a per-draw clip in the shaders rather than a stencil or a mask texture:
`CornerClip` (a rectangle plus four radii, in the frame's physical space) travels in the push
constants, the vertex shader hands the fragment its position in that space, and
`shaders/rounded.glsl` turns the signed distance to the rounded box into a coverage factor
that scales the converted premultiplied colour. Because the rectangle is independent of the
quad being drawn, the clip survives however the damage tracker splits a window up. A clipped
draw always uses a blending pipeline (writing zeroes with blending off would punch a hole),
reports no underlying storage (so it is composited instead of scanned out) and subtracts its
corner squares from the element's opaque regions. `ColorManaged::with_corner` attaches it, so
every element type can be rounded.

The frame is a border ring: `border_width` around the titlebar and the client area, drawn as
four strips plus four corner patches, all clipped to the frame's outer rounded rectangle. The
patches fill the gap between the outer arc and the inner one; the border is deliberately not a
filled rectangle behind the window, so a translucent client shows the desktop through it
rather than the border colour (except inside the two bottom corner squares, where the patch
reaches under the client's rounded corner so the border wraps it without a notch). The titlebar is clipped to its top corners, the client surfaces
to the bottom ones (only elements contained in the client rectangle, so popups and oversized
subsurfaces are left alone).

Element types: `SolidColorRenderElement` for the bar, the borders and the button hover
highlight (a `SolidColorBuffer` per part per window, so ids are stable and commit counters only
move on change) and `MemoryRenderBufferRenderElement` for the title, the icon and the button
glyphs. The CPU rasterises those textures only when their key changes: the title through
cosmic-text (`decor/text.rs`, font system loaded on a thread at startup, glyph cache shared),
the icon through `decor/icons.rs` (`xdg_toplevel_icon_v1` name or shm buffers, else the
`.desktop` file's `Icon=`, decoded from PNG/SVG once per size) and the glyphs through the
analytic stroke rasteriser in `decor/buttons.rs`. The GPU scales icons and glyphs into their
slots, so one texture per source serves every size. All decoration elements are tagged sRGB
SDR through `ColorManaged`, so HDR outputs convert them exactly like SDR windows.

`xdg_toplevel_icon_v1` is implemented in tree (`decor/toplevel_icon.rs`) rather than taken from
Smithay. Smithay's version watches every icon buffer and raises the protocol error the standard
allows when a client destroys one before the icon object, which disconnects Chromium and
everything built on it the moment it sets a window icon. Skarn copies the pixels in `add_buffer`
and never looks at the client's buffer again, so the rule has nothing left to enforce; the
`invalid_buffer` and `immutable` errors the protocol requires are still raised.

Input: `Skarn::decoration_under` walks the stack front to back, letting a client surface (or
popup) above win over a frame below. Motion updates `decoration_hover` (button highlight,
resize cursor from the Xcursor theme via `cursor.rs`), a left press focuses the window and
starts a `MoveSurfaceGrab` / `ResizeSurfaceGrab` (shared with `xdg_toplevel.move/resize`) or
records a pressed button that fires on release over the same button. Minimized windows are
unmapped from the `Space`, parked in `Skarn::minimized` with their location and told they are
`Suspended`; `cycle-window` restores them first, then walks the stack bottom-up.

## Windows and XWayland (src/window.rs, src/xwayland.rs)

The `Space` holds `smithay::desktop::Window`s that may be xdg-shell toplevels or X11 windows;
`src/window.rs` is the only module that matches on which. Everything else (placement, grabs,
maximize/fullscreen/minimize, decorations, input) calls those helpers, so an X11 window follows
exactly the same paths as a Wayland one.

`src/xwayland.rs` starts XWayland after the outputs exist, runs the `X11Wm` and implements
`XwmHandler`. Managed windows are mapped into the space like Wayland toplevels (centred, then
`X11Surface::configure` tells the X server where they ended up, which X clients need for their
own menus); override-redirect windows are mapped where they ask and never decorated, focused or
moved. Selections are bridged in both directions through `SelectionHandler` and the XWM's
selection callbacks.

Scaling uses Smithay's client scale: `CompositorClientState::set_client_scale(s)` makes the
XWayland client's pixels count as `1/s` logical units, so `X11Surface::configure` sends pixel
sizes of `logical * s` and the surface's buffer maps 1:1 onto output pixels. The scale is set on
the client the moment it is created, before XWayland connects: an output sends its logical size
when the client binds `zxdg_output_v1`, converted with the scale the client had then, and that
size becomes the X screen and the largest mode X clients (games) can pick. A later change
re-sends it by asking every output for its state again. The matching DPI
(`96 * s`) is published through XSETTINGS, which is how GTK and Qt learn to draw larger. Both
are re-applied when the configuration changes the scale.

Decorations follow what the client negotiated: `window::Decorations` is stored in the toplevel's
surface data by the `xdg-decoration` handler (a client that never creates a decoration object
self-decorates, as the protocol says), and X11 windows follow `_MOTIF_WM_HINTS`. A window that
decorates itself gets no titlebar, only the border (and the rounding that goes with it) and the
resize handle, so that it stays resizable with the pointer; `FrameLayout::new` takes
`titlebar: bool` for that case and `decor::frame_layout_for` is the one predicate both the
renderer and the input path use. With `border_width = 0` such a window gets an empty frame (the
client at the origin, no radius, nothing drawn) whose only part is the invisible handle.

A move or resize grab started by the client itself (`xdg_toplevel.move`, `_NET_WM_MOVERESIZE`)
ends by restoring the pointer focus before the button release is forwarded, so the client that
saw the press also sees the release: XWayland otherwise keeps the button down and every later
click on the window is read as another drag (`shell::end_grab`).

## Variable refresh rate (src/backend/vrr.rs)

`VrrState` holds the configured `VrrMode` (`off`/`on`/`auto`), the connector's `VrrSupport`
queried once at initialisation, and the last value handed to the DRM compositor. `vrr::apply`
runs at the start of every `render_frame`, before the elements are composed, so the frame it
produces is committed with the new mode; it only touches `DrmCompositor::use_vrr` when the
desired value actually changes, because a change can trigger a modeset. `auto` follows
`shell::fullscreen_window(output).is_some()`. A driver that refuses the change is logged once
and not retried until the desired value changes again.

## Cursor and pointer constraints

`Skarn::client_cursor` holds what the focused client last requested (Smithay's `cursor_image`
handler, fed by `wl_pointer.set_cursor` and `wp_cursor_shape_v1`); `Skarn::decoration_cursor`
is set only while the pointer is over a decoration. `refresh_cursor_status` combines them into
`cursor_status`, the only thing the render path reads. Named shapes are loaded lazily from the
Xcursor theme (`cursor.rs`) and picked by output scale (fractional scales pick the nearest
image size).

Pointer constraints (`zwp_pointer_constraints_v1`): `activate_pointer_constraint` runs after
every motion for the surface under the pointer and on `new_constraint` when that surface
already has the focus (region permitting). `on_pointer_motion` sends relative motion first,
then keeps a locked pointer in place or slides a confined one along its region/surface edge;
Smithay deactivates constraints when the focus leaves the surface. Cursor position hints warp
the pointer while the lock is active so it is in the right place when the lock ends.

## Layer shell (src/layer.rs)

`WlrLayerShellState` plus the `WlrLayerShellHandler` implementation. A new surface is mapped
into the `LayerMap` of its output (Smithay keeps one per output in its user data), and
`Skarn::arrange_layers` re-runs the layout and re-fits maximized windows whenever that map
changes — on map, unmap, commit, and after an output's mode or scale changes.

`Skarn::work_area` is the output geometry minus the exclusive zones, and is what
`maximized_geometry` and `centre_window` use instead of the raw output rectangle. Rendering
order comes from `layer::ABOVE` and `layer::BELOW`, which `output_elements` places around the
window list; the fullscreen path adds only the overlay layer, and adds nothing when that layer
is empty so the window keeps its plane. `Skarn::layer_target` puts the same order into
`pointer_target`, and `KeyboardFocusTarget::Layer` carries the keyboard focus of an `exclusive`
or clicked `on_demand` surface (`Skarn::refocus_layers`, which `refocus_topmost` defers to).

Frame callbacks, dmabuf feedback, presentation feedback and the primary scanout output are sent
for layer surfaces alongside the windows in `pre_repaint`/`post_repaint`: a bar whose frame
callbacks are forgotten stops drawing after its first frame.

## Input

`LibinputInputBackend` events are dispatched in `input.rs`. Device configuration is applied where
the devices appear (`backend::init_udev`): a pointing device is given `[input]` through
`config::apply_device_config` as it is added and kept in `Backend::pointers`, so a reload can
re-apply it (`Skarn::apply_pointer_config`). A device whose acceleration is not configurable, or
which does not offer the requested profile, is left with its own defaults rather than errored at.

* Keyboard: `keyboard.input(self, keycode, state, serial, time, |state, mods, handle| ...)`.
  The filter (`KeyFilter`) gives a press to the first of: VT switching
  (`XF86Switch_VT_1..12`, always); Skarn's dialogs while one is up (every key but
  the `exit` and `vt` bindings, so a dialog can never trap the user); the compiled
  `[binds]` in the order their keys sort; applications' global shortcut grabs
  (`src/portal/shortcuts.rs`, `activated` on press and `deactivated` on release);
  the focused client. Bindings and grabs match both
  `handle.raw_latin_sym_or_raw_current_sym()` and the lowered
  `handle.modified_sym()`, so neither the layout nor Shift/Caps Lock can break
  them. A press that was intercepted has its release intercepted too, so clients
  never see half a chord.
* Pointer: relative motion (clamped to the union of output geometries), absolute
  motion (mapped to the output), buttons (click focuses and raises the window
  under the cursor), axis events (v120 / discrete / continuous mapped to
  `AxisFrame` exactly as anvil does). The cursor image status from clients is
  honoured; otherwise the Xcursor "default" image is rendered as a
  `MemoryRenderBufferRenderElement` with `Kind::Cursor` so DrmCompositor can put
  it on the cursor plane.

## Client roles (src/client.rs)

Every client Skarn inserts carries a `ClientState` whose `ClientRole` is chosen by the code that
accepted the connection and never changes: `Regular` (the listening socket), `Portal`
(xdg-desktop-portal-skarn, inserted by the supervisor over a socket pair and handed down as
`WAYLAND_SOCKET`), `PortalDialog { dialog }` (a socket the portal passes in for its file
chooser) and `Sandboxed(SecurityContext)` (a connection through a `wp_security_context_v1`
listener, which is how Flatpak connects its applications). XWayland keeps Smithay's
`XWaylandClientData` and has no role; every check treats a missing role as the least
privileged. The privileged globals and the capture policy decide from the role alone: there is
no second listening socket and no pid check, the socket pair is the privilege. The security
context manager is shown to regular clients and the portal only, and a listener whose fd fails
is closed on its own rather than taking the event loop down; the display socket rests after a
failed `accept` and listens again.

## Screen capture (src/capture)

`CaptureState` owns the capture protocols and creates their globals itself:
ext-foreign-toplevel-list-v1 (the window list), ext-image-capture-source-v1 (what to capture:
an output, a window of the list, or, through `skarn_portal_manager_v1.create_workspace_source`,
every output at once) and ext-image-copy-capture-v1 (sessions, frames and cursor sessions).
wlr-screencopy is not implemented.

**Policy (`policy.rs`).** A `ClientClass` derived from the role decides who sees what: the
portal always captures; regular clients capture iff `[capture] clients = "unsandboxed"`
(the default); dialog clients may list windows but never capture; sandboxed clients and
XWayland see neither. The policy lives in a `PolicyCell` read by the global filters, so a
reload changes what new binds see without recreating globals, and sessions of clients that
may no longer capture are stopped.

**The toplevel list (`toplevels.rs`).** A window is listed when it is an xdg toplevel with a
buffer or a managed X11 window (minimized ones stay listed). Event sites only mark the list
dirty; the capture pass reconciles it once per loop turn. Titles and app ids are clipped so an
event always fits a Wayland message. Identifiers are 32 random alphanumerics per handle, never
reused, good within one run only (restoring a window after a restart is the portal's job).

**Sessions and frames (`protocol.rs`, `session.rs`, `geometry.rs`).** A session sends its
buffer constraints (size, shm formats, dma-buf device and formats) and sends them again when
they change; a source that goes away, or a client that may no longer capture, gets `stopped`.
At most one frame per session exists at a time: `Building → Pending → InFlight → ready /
failed`. Captures are upright with their origin at the buffer's top-left, so buffer
coordinates are physical coordinates. Buffer sizes: an output's mode (sides swapped when
rotated), a window's geometry at its output's scale, the workspace's bounding box at the
largest output scale lowered to at most 8192 pixels a side. A window's sessions do not follow
every step of an interactive resize: `ResizeDebounce` holds the size back until the window
settled, and the window is letterboxed into the buffers they have meanwhile.

**What a capture shows (`scene.rs`).** Captures never copy what the display scanned out (the
swapchain misses whatever is on a plane and holds PQ pixels on an HDR output). Each builds its
own element list in `OutputColorState::SDR`: SDR content comes out bit-exact, HDR content
clipped at reference white. An output's scene is its own element list, upright; a window's is
its client area (window geometry, popups, no decorations, no rounded corners, no client-side
shadows, plus the overlapping override-redirect menus of an X11 client); the workspace is the
outputs' mirrors in the global layout over opaque black. The pointer comes first unless the
session does not paint cursors. Overlays are never in these lists.

**When frames are drawn (`render.rs`, `pipeline.rs`).** An output capture is drawn in the
output's own repaint, right after its frame was queued (`capture_after_output_render`), so it
never delays the flip and sees exactly what that frame shows. Windows, the workspace and
cursor images are drawn in the capture pass (`Skarn::capture_refresh`, once per main-loop
turn after the focus was refreshed), windows when their client committed and at most every
`MIN_WINDOW_FRAME_INTERVAL`. Every session draws through a `ScenePipeline` of two damage
trackers: the *probe* only computes damage against the last delivered frame (no damage, no
new content, the frame waits), the *painter* draws with age 1 plus whatever the target buffer
missed (`DamageHistory` knows which frame each buffer holds; a `DamageInjector` reports the
difference as damage). An idle source thus costs a capturing client nothing. A dma-buf is
rendered into directly; an shm buffer gets its frame through the session's offscreen staging
texture, of which only the part the buffer lacks is read back with `copy_texture_async`. A
frame is `ready` only once the GPU is done (NVIDIA has no implicit sync and the protocol
carries no fences): the render's `sync_file` goes into the event loop, and
`Skarn::capture_gpu_done` finishes the frame. A covered or off-screen window being captured
gets its frame callbacks from the capture, so the consumer's pace drives it; a minimized one
freezes on its last frame.

**Mirrors and thumbnails (`views.rs`).** A `SceneView` is an offscreen texture a damage
tracker keeps up to date with an element list, recording each update's damage so whatever
draws the view sees only what changed. The workspace is composed of one *mirror* per output
(what that screen shows, cut at its edges), not of the outputs' element lists, so a
translucent window spanning two outputs is not blended twice and nothing shows in the gaps.
Mirrors are updated in every repaint of their output while a workspace session or a
thumbnail needs them, and dropped otherwise (each holds a whole output's worth of video
memory). Thumbnails, the pictures in Skarn's picker, are not sessions: they are drawn in two
steps (a view at twice the size, then halved, a box filter), at most 15 times a second, only
when their source changed, and never show overlays. `SKARN_DEBUG_THUMBNAILS=1` shows them all
in a strip.

**Cursor sessions (`cursor.rs`).** For the portal's Metadata cursor mode: `enter`/`leave` as
the pointer's image comes over the source and leaves it, `position` of the hotspot in the
source's buffer coordinates at most once per pass, `hotspot` before the first frame of a new
image, and the image itself as the frames of a capture session of its own (ARGB8888, at the
source's scale), drawn only when it changed. Cursor sessions do not count as sharing.

**Hooks.** The capture pass reports a changed set of image sessions to
`Skarn::on_capture_sessions_changed` (the sharing indicator) and drawn thumbnails to
`on_capture_thumbnails_updated` (the picker repaints). `CaptureState::stop_all` (the
`stop-sharing` binding) stops every session. `src/capture/tests.rs` drives the protocol layer
with a fake compositor through `CaptureHandler`; `examples/capture-probe.rs` exercises it
against a running Skarn.

## Overlays and Skarn's own dialogs (src/backend/overlay.rs, src/ui)

**Overlays.** `overlay_elements` is the only place Skarn's own drawing on an output is
assembled: the dialogs and their scrim, the colour picker's crosshair, the sharing indicator
and debug aids. `render_frame` puts them in front of the whole scene, behind only the pointer
and the drag icon, so no client can cover or imitate them (not a fullscreen window, not the
overlay layer). Captures and thumbnails build their own element lists and never contain them.
Every overlay element is sRGB SDR through `ColorManaged`, like decorations.

**The modal manager (`ui/mod.rs`, `grab.rs`).** `Ui` shows one dialog at a time; the others
wait in order, `MAX_MODALS` (8) in all, and the next is refused (`unavailable`). An application
with a non-empty app id has at most one picker and one shortcuts dialog up or waiting
(`Dialog::one_per_app`), so it cannot line dialogs up for the user to dismiss one after
another; host applications without one are held only by `MAX_MODALS`, and the colour picker has
no such limit. A dialog goes on the output showing most of the window it was asked from, else
the focused window's, else the pointer's, and moves when that output goes. While any dialog is
up (a *session*), keyboard and pointer grabs take the seat: no client has the keyboard focus, a
scrim dims every output (the colour picker dims nothing), menus cannot grab and interactive
moves cannot start, and focus changes asked for meanwhile are applied when the session ends.
Smithay calls grab callbacks with the seat's lock held, so they only change the `Ui`, which
records what to do (answers, the next dialog, repaints, the pointer shape) for
`Skarn::ui_apply`, run after each input event or from a ping. A tick every 250 ms brings the
visible dialog up to date with outputs, windows and titles. Every dialog ignores activation in
its first 500 ms (`GUARD`), and again after it reappears, so a click meant for the window
underneath cannot answer it. Esc cancels, except in a shortcuts dialog whose row waits for a
key, where it only stops the waiting. All time comes in as an argument, so the tests run on a
made-up clock.

**The widget kit (`ui/kit`).** A dialog is laid out by a pure function of its model, a
`WidgetState` (hovered, pressed, focused, scrolled) and a `Theme` (from `[decorations]`) into a
`Frame`: a display list of primitives plus hit rectangles, focus stops and scroll areas. The
frame is cached until something it was built from changes, so hit testing and keyboard
navigation (`nav.rs`: Tab order, spatial arrows, grouped tiles, Page Up/Down) never lay out
again. The `Painter` turns a frame into render elements whose ids stay the same from frame to
frame and whose commit counters move only when a primitive changes; every widget draws the same
primitives in every state (rings and highlights are there, transparent, while off), so an idle
dialog damages nothing and a hover change damages two widgets. Text, icons and glyphs come from
`crate::decor`, rasterised at the output's exact scale; live pictures are the capture
subsystem's thumbnails drawn as `SkarnRenderElement::Thumbnail`. Every user-visible string is
in `strings.rs`.

**The dialogs.** `picker.rs`: the screencast picker (monitors with their EDID names, "All
monitors" with two outputs or more, windows topmost first; single or multiple selection;
"Show cursor"; a Remember switch when the application asked to persist, "Remember this
selection" or, for `persist_mode` 1, "Remember while the app runs"), which also serves the
portal's screenshot picker (one source, no Remember). `thumbs.rs` keeps live thumbnails only
for the tiles in view and a row around them. `shortcuts.rs`: the global shortcuts dialog (a row
per shortcut, a chip that waits for a chord, clashes with `[binds]`, VT switches, other
applications and other rows shown and blocking Allow). `color_picker.rs`: a crosshair over the
output under the pointer and a small card; it answers the output and the pixel of that output's
captures, and the portal reads the colour from its own capture. `indicator.rs`: the sharing
indicator, shown once image sessions have existed for 500 ms without a break (`[capture]
indicator`), never in a capture, taking no input. `skarn --ui-preview` (`preview.rs`) renders
the dialogs and the indicator offscreen at scales 1, 1.5 and 2 into SDR and PQ targets, checks
their pixels against a CPU model and their damage, and writes PNGs.

## The portal, compositor side (src/portal, src/foreign.rs)

**The supervisor (`supervisor.rs`).** `start_portal` runs once the outputs exist and XWayland
was started, after the config is applied and before the config watcher. It looks the binary up
(`$SKARN_PORTAL`, next to Skarn's executable, `$SKARN_LIBEXECDIR`, never `PATH`), inserts one
end of a `UnixStream::pair()` as a `Portal` client whose `ClientState` carries a disconnect
`Ping`, and spawns the portal with the other end as `WAYLAND_SOCKET`. States: `Idle` (before
`start_portal`; config changes are only recorded, so the portal is never spawned twice),
`Running`, `Backoff`, `Disabled` (`[general] portal = false`) and `Failed`. Exit is seen
through a pidfd; a lost connection gets SIGTERM, then SIGKILL after 2 s. `RestartPolicy`
restarts every end but exit codes 2 and 3 after `1 s · 2ⁿ` (at most 30 s) and gives up on the
sixth within 60 s. `[general] startup` waits behind a `StartupGate` released by the portal's
`ready`, after 2 s, or when the supervisor is disabled or failed.

**The session environment (`supervisor.rs`, `shared_env.rs`).** Skarn decides what services
must see (`ExportedEnv`: `WAYLAND_DISPLAY`, the desktop variables and cursor of `child_env()`,
`CHROME_EXTRA_FLAGS`, `DISPLAY`, empty until XWayland is up and while it is off or gone for good), and the portal
applies it: the whole map at every bind of its manager, then changes as batches (an empty value
unsets). XWayland's `DISPLAY` goes out through `Supervisor::set_env` at once; what a config
reload changes (the cursor, Chromium's flags) `apply_env_config` records and sends at its end
as one batch (`send_env_changes`), or with the whole map when the reload switches the export
on. While the portal is disabled or failed, `EnvFallback` runs
`dbus-update-activation-environment --systemd` instead, except after exit code 3 (the name, and
the environment, belong to another Skarn session of the user).
`[general] export_environment = false` sends empty batches. Before a variable is first exported
`SharedEnv` records what the systemd user manager held; a graceful exit puts back what still
holds Skarn's values and has systemd restart an xdg-desktop-portal or -gtk still running with
Skarn's environment. Skarn has no D-Bus library: it runs `systemctl --user` and
`dbus-update-activation-environment` behind the `SessionTools` trait, with timeouts, and the unit
tests put a stand-in there.

**`skarn_portal_v1` (`protocol.rs`, `protocols/protocols/skarn-portal-v1.xml`).** Two
portal-only globals: `skarn_portal_manager_v1` and `skarn_screenshot_manager_v1`, shown to the
`Portal` role only (and to regular clients with the development switch
`SKARN_ALLOW_UNPRIVILEGED_PORTAL=1`, logging an error per bind). A bind gets `capabilities`
(picker, workspace sources, shortcuts, dialog clients, cursor sessions), one `output_identity`
per output (the raw EDID vendor id, model and serial, as matching keys for restore data) and the
whole environment; the first `ready` releases the startup gate. The manager creates screencast
pickers, shortcut grabs, shortcuts dialogs, dialog clients and workspace sources, and answers
`query_toplevel` with a window's logical size; the screenshot manager creates screenshot
pickers and colour pickers. Pickers and dialogs collect their configuration until `show`, are
handed to the modal manager, and answer exactly once. Strings are at most 4000 bytes and every
message stays within wayland-backend's 4096-byte buffer, which disconnects a peer whose message
does not fit. `src/portal/tests.rs` runs the protocol in process, with wayland-client peers of
every role over socket pairs.

**Global shortcut grabs (`shortcuts.rs`).** `register_shortcut` is validated in order:
not a chord → `invalid`; no Super, Ctrl or Alt on a key that types, or a modifier or lock key as
the key → `unsafe` (`Chord::is_safe`; F1–F24, `XF86*`, Print, Pause and Scroll Lock may go
bare); a VT switch or a `[binds]` chord → `reserved`; another grab's chord → `taken`; else
`registered` with Skarn's canonical spelling and a description for people. A reload that gives
a grab's chord to `[binds]` sends `deactivated` (if held) then `rejected(reserved)`. A grab is
held down from press to release; when Skarn stops delivering keys (a VT switch, a dialog) held
grabs are let go of at once and the release is still swallowed.

**Dialog clients and parents (`dialog.rs`, `parent.rs`, `foreign.rs`, `window.rs`).**
`create_dialog_client` inserts the socket the portal hands in as a `PortalDialog` client and
answers `parent` at once, resolving `parent_window`: `wayland:HANDLE` through xdg-foreign,
`x11:XID` through the X11 window manager (a menu resolves to its `WM_TRANSIENT_FOR`), anything
else to none. Every toplevel of the client becomes a transient child (`Transient` in the
window's user data): centred over the parent, stacked above it (also above a fullscreen
parent), raised with it, and with the modal flag taking the keyboard whenever the parent would
get it, and refusing the parent's popup grabs. `parent_closed` goes out once when the parent
closes for good. xdg-foreign is implemented in tree because Smithay 0.7 keeps its handle table
private; it speaks v1 and v2 on one table (GTK 3 uses v1, Qt 6 only v2), makes handles of 32
random alphanumerics, and raises only the errors the protocols define.

## xdg-desktop-portal-skarn (portal/)

The backend is a library plus a thin `main.rs`, so the tests in `portal/tests/` run the D-Bus
side against a private bus and a fake media thread, and the media thread against a fake Skarn.
Two threads share the work and nothing else:

* **The D-Bus side (`dbus/`)** owns every D-Bus object on a tokio current-thread runtime
  (zbus 5). `PortalCore` holds the connection, the media handle, the session table and the
  sender check (every method checks that its caller is the owner of
  `org.freedesktop.portal.Desktop`: a host process calling the backend directly could hand
  SelectSources forged restore data). zbus answers each call on a task of its own, so a Start
  waiting for the picker holds nothing up; a method that waits for the user runs inside its
  Request (`RequestGuard::run`), so closing the request drops it wherever it waits and undoes
  what it asked for (a picker closed, streams stopped, a chooser ended). The interfaces live in
  `screencast/`, `screenshot/`, `shortcuts/` and `file_chooser/`; `dismissals.rs` holds
  applications back after a dismissed dialog.
* **The media thread (`media/`)** owns the Wayland connection (taken from `WAYLAND_SOCKET`
  before any thread exists, since `connect_to_env` removes the variable), the model of Skarn's
  outputs and windows (`model.rs`, output identities paired by name), `skarn_portal_v1`
  (`skarn_portal.rs`), the capture engine and PipeWire, on one calloop loop with the PipeWire
  loop's fd inside it. The two sides talk over the channels of `media/api.rs`
  (`MediaCommand`, `MediaEvent`).

**Startup order (`main.rs`, `dbus/mod.rs`).** Command line; Wayland connection; logging;
media thread and the roundtrips that bring Skarn's capabilities, identities and first
environment batch; then on the runtime: the routing files (`routing.rs`), the first batch
(`session_env.rs`), the interfaces, the bus name (5 × 500 ms retries, then exit 3), `Closed`
for the sessions of a crashed instance (`runtime_state.rs`, a record in
`$XDG_RUNTIME_DIR/xdg-desktop-portal-skarn/sessions` rewritten on every change), the
stale-frontend check, and `ready`. The frontend copies a backend's properties once, so the
interfaces are served before the name is claimed.

**The capture engine (`capture/`).** One `ext_image_copy_capture_session_v1` per capture, with
states `awaiting constraints → idle → in flight → idle`, paced to the consumer's rate
(`pacing.rs`), retried after `failed(unknown)` and moved to new buffers after
`failed(buffer_constraints)`. Skarn holds a capture until its source changes, so an owner that
needs a frame of an idle source restarts the capture. `cast.rs` publishes a capture as a
PipeWire stream (`pipewire/stream.rs`: a driver that allocates its own buffers, `node.reliable`
so consumers get a buffer in the cycle that produced it), offering dma-bufs first
(`dmabuf.rs`: GBM on the capture's render node, only modifiers a test allocation proved, never
`INVALID`, never `create_immed`) and memfds after; `cursor.rs` follows a cursor session for the
Metadata mode and writes `SPA_META_Cursor`, queuing pointer-only buffers when only the pointer
moved; `still.rs` takes one frame for a screenshot or a colour.

**Restore data (`screencast/restore.rs`, `media/restore_match.rs`).** `(suv)`: vendor
`skarn`, format version 1, and a dictionary naming the application, the source types, the
cursor switch and up to 16 sources (connector plus EDID identity, window app id, title and
identifier, or the workspace). Decoding is strict and bounded; nothing of it is logged.
Matching is a set of pure functions over the model: a unique monitor by its serial anywhere,
twins only on their connector, a window by identifier, else by app id and title, else by app
id alone.

**GlobalShortcuts (`shortcuts/`).** `store.rs` keeps the assignments in
`~/.config/skarn/global-shortcuts.toml` (0600, atomic, re-read on change, a broken file moved
aside to `.bad`); `registry.rs` holds one Skarn grab per shortcut of an application however many
sessions bound it, released and registered in the order that never finds a trigger still taken
by a swap, and emits `Deactivated` for grabs released while held; `trigger.rs` converts between
the XDG spelling and Skarn's and applies `is_safe` as defence in depth.

**Session environment and routing (`session_env.rs`, `routing.rs`).** The batches go to
`UpdateActivationEnvironment` and systemd's `SetEnvironment`/`UnsetEnvironment`. The routing
files are built into the portal from `data/` and installed into `$XDG_DATA_HOME` when no
system-wide installation provides both; every earlier text of the two files is listed in
`PORTAL_VERSIONS`/`CONFIG_VERSIONS`, which a test holds to the current `data/`. A frontend or
gtk backend is stale when its `/proc` environment is another session's, when the frontend
reports ScreenCast version 0, or when a routing file it reads changed (ctime) after it started
(`/proc/<pid>/stat`, on the boot clock); only systemd restarts it.

**Tools.** `cli.rs` parses by hand; `permissions.rs` lists and revokes remembered screencasts in
the frontend's permission store (vendor `skarn` only) and the shortcut store; `debug.rs` runs the
capture engine and PipeWire without D-Bus; `logging.rs` logs to journald
(`xdg-desktop-portal-skarn`), `$XDG_STATE_HOME/skarn/portal.<date>.log` and, when asked, stderr.

## skarn-file-chooser (file-chooser/)

The portal runs the chooser once per FileChooser call: no arguments, the JSON request on stdin
(closed after writing), exactly one JSON response line on stdout, stderr inherited, fd 3 the
dialog client's socket (`WAYLAND_SOCKET=3`, no `WAYLAND_DISPLAY`), `$HOME` as its working
directory, its own process group, `PR_SET_PDEATHSIG`. The first complete line is the answer;
cancelling is SIGTERM to the group, SIGKILL a second later. The library target
(`ipc.rs`, `uri.rs`, serde only) is the one source of the schema and the only part the portal
links (`default-features = false`); the dialog behind the default feature `ui` uses iced 0.14 on
the tiny-skia CPU renderer, which starts several times faster than wgpu and has no Vulkan
driver in its failure modes.

* **Model and view.** `model/` is plain data and pure logic without iced, threads or I/O beyond
  a few file probes: every input is a method call returning `Effect`s (start a scan, move the
  focus, scroll, answer), so sessions of the dialog are tested without a window. `view/` draws
  what the model's accessors return; `app.rs` is the glue to iced, including the key queue that
  keeps keys in order while one waits for a focus lookup (iced sends no focus events).
* **Workers.** `scan.rs` lists a folder on a thread of its own and streams batches, cancelled at
  the next entry on navigation; the first folder's scan starts before the window connects.
  `icons.rs` looks icons up in the icon themes on a worker thread (a miss costs milliseconds)
  and draws built-in icons until an answer comes; it also checks whether bookmarked folders
  still exist, since a `stat` can block on a sleeping disk. `watch.rs` watches the folder on show
  with inotify (through rustix) and reports changed names after a 150 ms debounce, or a rescan
  for bursts over 256 names, queue overflows, `.hidden` changes and a folder that went; the
  model merges changes in place, keeping entry ids, so the cursor, the selection and the rows in
  view stay with their files.
* **Data.** `mime.rs` indexes the shared-mime-info globs once for lookups by name (never by
  content); `places.rs` reads the user directories, GTK's bookmarks, KDE's `user-places.xbel`
  (with roxmltree) and `/proc/self/mountinfo` once; `theme.rs` reads Skarn's `[decorations]`
  leniently (a copy of Skarn's defaults, held to `config.example.toml` by a test);
  `state_store.rs` keeps per-application folders and sizes in
  `$XDG_STATE_HOME/skarn/file-chooser.json`, merged under a `flock` so dialogs ending together do
  not undo each other.
* **Trust.** The request comes from an application, perhaps a hostile sandboxed one, so
  `Request::sanitize` bounds it before anything shows it, labels are display-sanitised (no bidi
  overrides or control characters), and the portal checks every result against what it asked
  before it replies.

## Exit

`Action::Quit` (or SIGTERM/SIGINT/SIGHUP) sets `running = false`; the event loop exits. On the way
out Skarn sends the portal SIGTERM without waiting (`stop_portal`) and puts back the session
environment it found (`restore_session_env`, half a second at most). Surfaces and devices then
drop (restoring the VT), and `main` returns 0. A crash restores nothing.

## Roadmap

Blur, per-window transparency rules, a window switcher, keyboard-driven window placement,
linear-light compositing (blending currently happens in the encoded space), multi-GPU.
