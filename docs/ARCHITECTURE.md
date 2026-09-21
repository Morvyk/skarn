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

```
src/
  main.rs            CLI entry: `skarn` (run the compositor), `skarn --test-renderer`
  state.rs           Skarn (global state), ClientState, all wayland handler impls
  shell.rs           xdg-shell / decoration handling, window placement, focus
  input.rs           libinput event -> seat dispatch, keybindings (Super+Shift+E)
  cursor.rs          Xcursor loading with an embedded fallback; MemoryRenderBuffer
  backend/
    mod.rs           Backend: session, udev, devices, the render loop glue
    device.rs        Per-GPU state: DrmDevice, GbmDevice, VulkanRenderer, surfaces
    surface.rs       Per-CRTC state: Output, DrmCompositor, frame scheduling
    scanner.rs       Minimal connector/CRTC scanner (replacement for smithay-drm-extras)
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
    selftest.rs      `--test-renderer`: render + readback on the render node, no KMS
shaders/             GLSL sources, compiled by build.rs with glslc (prebuilt fallback)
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
by the self test.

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
  The filter intercepts `Super+Shift+E` regardless of the case of the keysym:
  it compares `handle.modified_sym()` against both `Keysym::e` and `Keysym::E`
  and additionally `handle.raw_latin_sym_or_raw_current_sym()` against
  `Keysym::e`, so Shift producing an uppercase keysym cannot break the binding.
  On press it returns `FilterResult::Intercept(Action::Quit)`; the release is
  intercepted too so clients never see the half of a chord. Everything else is
  forwarded.
* Pointer: relative motion (clamped to the union of output geometries), absolute
  motion (mapped to the output), buttons (click focuses and raises the window
  under the cursor), axis events (v120 / discrete / continuous mapped to
  `AxisFrame` exactly as anvil does). The cursor image status from clients is
  honoured; otherwise the Xcursor "default" image is rendered as a
  `MemoryRenderBufferRenderElement` with `Kind::Cursor` so DrmCompositor can put
  it on the cursor plane.

## Exit

`Action::Quit` sets `running = false`; the event loop exits, surfaces and
devices drop (restoring the VT), and `main` returns 0.

## Roadmap after this milestone

HDR (colorspace / HDR_OUTPUT_METADATA, 10/16-bit render targets, color management
protocol), VRR (`DrmCompositor::use_vrr`), rounded corners / blur /
transparency / borders (compositor-side effects render pipelines), multi-GPU.
