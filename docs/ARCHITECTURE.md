# Skarn architecture

Skarn is a KMS/DRM-only Wayland compositor written in Rust on top of Smithay (git main
after 0.7, vendored in `vendor/smithay` with Skarn's fixes listed in its `SKARN.md`),
with a custom Vulkan renderer (ash 0.38). There is no winit/X11 backend and no
EGL/GL anywhere. Direct scanout and zero-copy are first-class: every buffer the
compositor touches is a dma-buf, client buffers go straight onto KMS planes when
the hardware allows it, and the CPU only touches pixels when a client hands us a
`wl_shm` buffer (which must be uploaded to the GPU once).

This document is the contract between the modules. Smithay's signatures are those of
`vendor/smithay`; the API maps produced during design (`docs/apimaps/`) describe 0.7,
and `src/dispatch.rs` says how its protocols are dispatched since its `Dispatch2` rework. What the user sees is described elsewhere:
`docs/WORKSPACES.md` (workspaces, bindings, the shell protocols, lock, idle,
DPMS, selections), `docs/IPC.md`, `docs/SCREENSHOT.md`, `docs/PORTAL.md`,
`docs/HDR.md`, `docs/PANEL.md` (the native panel) and `docs/UI-KIT.md` (the widget kit and the
panel host); the designs the code was built from are in `docs/design/`
(`shell/00-contract.md` is authoritative for milestone S1).

## Glossary

* *Workspace*: a numbered or special virtual desktop (`src/workspace/`), and
  nothing else.
* *All outputs*: the composite of every output that capture shares
  (`CaptureSource::AllOutputs`, `create_all_outputs_source` in
  `skarn_portal_v1`, `"all-outputs"` on the IPC, "All monitors" in the picker).
  The restore-token kind `"workspace"`, the PipeWire mapping id
  `skarn-workspace` and portal-probe's alias `--workspace` keep the old name,
  because tokens and applications have stored them.
* *Regular client*: an unsandboxed program of the user's session connected to
  Skarn's Wayland socket (`ClientRole::Regular`); privileged globals are shown
  to regular clients at most.
* *Parked*: a window that is out of the `Space` because its workspace is hidden
  or it is minimized; it keeps its place relative to its output.
* *Focused output*: where workspace actions act and new windows open
  (`WorkspaceState`'s focused output), not necessarily the output of the
  keyboard focus.
* *Active window*: the window with the keyboard focus, or the last one that had
  it while a layer surface, a menu or one of Skarn's dialogs holds the keyboard
  (the IPC's `focused` window).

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

The repository is a Cargo workspace: the compositor (`skarn`, the root package) and nine members,
the five below and the four of the native panel (`panel-proto/`, `panel-helper/`, `auth/`,
`testkit/`, described in "The native panel"),
`protocols/` (`skarn-protocols`: the private `skarn_portal_v1` protocol and the vendored
hyprland-toplevel-export, generated with wayland-scanner, server bindings for Skarn and client
bindings for the portal and the tests), `ipc/` (`skarn-ipc`: every type of the IPC's wire, the
blocking client and `skarn msg`, depending on nothing of Skarn), `portal/`
(`xdg-desktop-portal-skarn`), `file-chooser/` (`skarn-file-chooser`) and `e2e/` (`skarn-e2e`, the
headless end-to-end suite and its test clients). A plain `cargo build` builds the compositor alone
(`skarn msg` included); `--workspace`, `make` or `cargo run` (through `tools/cargo-runner.sh`) build
the helpers next to it.

```
src/
  main.rs            CLI entry: `skarn` (run the compositor), `--headless`, `--test-renderer`,
                     `--check-config`, `--ui-preview`, `skarn msg` (skarn_ipc::cli)
  state.rs           Skarn (global state), all wayland handler impls not owned by a subsystem,
                     single-pixel-buffer
  client.rs          ClientState, ClientRole (regular, portal, dialog, sandboxed, typist),
                     wp_security_context_v1 listeners
  hooks.rs           Cross-subsystem notifications (window opened/changed/closed, focus, outputs,
                     workspaces, lock, idle, activity, ...)
  dead_roles.rs      Commits on a surface whose layer or lock role object is gone
  shell.rs           xdg-shell / decoration handling, window placement, focus
  window.rs          xdg-shell vs X11 windows, transient (dialog) windows, urgency, focus stamps
  workspace/         Workspaces: the pure model, references, [workspaces], the compositor side,
                     the workspace actions, ext-workspace
  input.rs           The seat pipeline: libinput and synthetic events -> seat, the key filter,
                     key bindings, global shortcut grabs
  pointer_binds.rs   Pointer bindings (Super+drag), focus follows mouse
  switcher.rs        The Alt+Tab window switcher: [switcher], its chords, the order and scope of
                     the windows, the compositor's side of its dialog (ui/switcher.rs)
  synthetic/         Synthetic input: the gate and rates, the IPC's input actions, virtual
                     keyboards and pointers, the typist
  layer.rs           zwlr_layer_shell_v1
  lock.rs            ext-session-lock
  idle.rs            ext-idle-notify, idle-inhibit, activity
  power.rs           wlr-output-power-management, DPMS, [idle]
  activation.rs      xdg-activation-v1, urgency
  selection.rs       Primary selection, ext/wlr data-control, Skarn's own selections
  toplevel_management.rs  wlr-foreign-toplevel-management
  shortcuts_inhibit.rs    keyboard-shortcuts-inhibit
  cursor.rs          Xcursor loading with an embedded fallback; MemoryRenderBuffer
  foreign.rs         xdg-foreign v1 + v2 (handles the portal resolves to parent windows)
  xwayland.rs        XWayland: the X11 window manager, DPI/scale, selection bridging
  x11_helper.rs      A second X connection: _NET_WM_ICON, X client pids, XKillClient
  config/            The config file, the default bindings, bind compilation, spawning, live reload
  decor/             Titlebars and borders
  effects/           Opacity and blur by rule: the config types, the rule engine, the client blur
                     protocols, the backdrops and their cache (see "Window, layer and panel effects")
  color/             Colour management: wp_color_management_v1, conversions, tone mapping
  capture/           Screen capture: toplevel list, capture sources, copy-capture sessions,
                     cursor sessions, hyprland-toplevel-export, capture rendering, mirrors and
                     thumbnails, the policy of who sees which global
  ipc/               The IPC server: socket, admission, connections, the action executor, queries,
                     the event stream, icons, runtime binds, screenshots over the IPC
  screenshot/        The screenshot tool: requests, stills, composition, annotations, the worker
                     (PNG, saving, OCR), notifications, [screenshot]
  portal/            The portal's supervisor and session environment, skarn_portal_v1,
                     shortcut grabs, dialog clients, parent windows, skarn_notifier_v1
  helpers/           The supervisor shared by the portal and the panel's helpers: restart policy,
                     process spawning, the binary lookup
  panel/             The native panel (see "The native panel"): config, the link and model replica,
                     the shell host, the bar and every component, the lock screen, the preview
  ui/                Skarn's own dialogs (picker, shortcuts dialog, colour and window pickers,
                     the window switcher, the screenshot editor), the sharing indicator, the modal
                     manager, the widget kit (ui/kit/), --ui-preview
  backend/
    mod.rs           Backend: session, udev, devices, the main loop shared by both backends
    device.rs        Per-GPU state: DrmDevice, GbmDevice, VulkanRenderer, surfaces
    surface.rs       Per-output state: Output, the frame loop, frame scheduling
    sink.rs          OutputSink: where frames go (a DRM compositor, or an offscreen target)
    headless.rs      `--headless`: offscreen outputs on a render node, no seat
    testctl.rs       The headless test control socket
    apply.rs         Applying the config to outputs
    hdr.rs           HDR output modes
    vrr.rs           Variable refresh rate
    render_elements.rs  An output's element list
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
    upload.rs        Staging chunks for shm uploads (ImportMem)
    gputime.rs       GPU timestamps around the frames: the `skarn::gpu` log
    bench.rs         `--bench-renderer`: 4K scenes through the real renderer, percentiles, budgets
    offscreen.rs     Offscreen textures (capture staging images, mirrors, thumbnails)
    blur/            The blur: plan, look and CPU reference, the FP16 images, the chain's passes
    export.rs        Readback (ExportMem), synchronous and asynchronous
    selftest.rs      `--test-renderer`: render + readback on the render node, no KMS
shaders/             GLSL sources, compiled by build.rs with glslc (prebuilt fallback)
protocols/           skarn-protocols: skarn-portal-v1.xml, hyprland-toplevel-export-v1.xml
                     (vendored, see protocols/README), roundtrip tests, portal-probe
ipc/                 skarn-ipc (see "The IPC" below)
portal/              xdg-desktop-portal-skarn (see below)
file-chooser/        skarn-file-chooser (see below)
panel-proto/         skarn-panel-proto: the wire of the panel's helpers (see "The native panel")
panel-helper/        skarn-panel-helper: D-Bus, PipeWire, the network and every image decode
auth/                skarn-auth: PAM and the polkit agent
testkit/             skarn-testkit: private buses, PipeWire and fakes for the helpers' tests and e2e
e2e/                 skarn-e2e (see "Headless backend and the end-to-end suite" below)
data/                skarn.portal, skarn-portals.conf, skarn.desktop, skarn-file-chooser.desktop,
                     pam/skarn-lock (the lock screen's PAM service), weather/ (the control
                     centre's ten drawings)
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
240 bytes (`mvp`, `uv_mat`, `uv_off`, `color`, `color_params`, `color_params2`,
a 3x4 colour matrix whose `w` column holds the screenshot roll-off's parameters,
and the rounded-corner clip; `shaders/push_constants.glsl` is shared by all
shaders through `#include`; the block fits the 256 bytes the device offers and
has no spare field). Identity conversions skip all arithmetic so SDR content on
an SDR output and PQ content on a PQ output are bit-exact; otherwise the fragment
shader decodes, converts primaries and re-encodes exactly as the CPU reference in
`math.rs` does. `VulkanRenderer::set_output_color` sets the target encoding and
`VulkanFrame::set_source_color` tags the next draw. The roll-off (`HdrToSdr::Rolloff`)
is applied only in screenshot stills; everything else clips HDR at SDR white.

### Uploads (upload.rs, ImportMem)

`import_memory(data, format, size, flipped)` creates an optimal-tiling image
(`TRANSFER_DST | SAMPLED`), records a staging copy in the pending upload batch
and transitions to `SHADER_READ_ONLY_OPTIMAL`. `update_memory(texture, data, region)`
copies only the region (stride = full row of `data`, so use `buffer_row_length`).
`import_shm_buffer(buffer, surface, damage)` uses `with_buffer_contents` and, if
a texture for this renderer's `ContextId` is cached on the surface's `data_map`
(a `RefCell<HashMap<ContextId<VulkanTexture>, VulkanTexture>>`, the same trick the
GL renderer uses), updates only the damage rects.

The staging bytes of a batch come from persistently mapped chunks (8 MiB of host-visible memory each, up to
eight, `StagingChunk`): an upload takes the next bytes of the chunk its batch is writing to, and a chunk goes back
to use once the timeline has passed the submit that read it. An upload bigger than a chunk (a 4K wallpaper) still
gets a buffer of its own, retired after its submit. The upload command buffers are recorded again once the
GPU is done with them. A steady stream of small shm commits therefore creates no Vulkan object and calls no
`vkAllocateMemory` (`PERFORMANCE.md`: 52 to 2 microseconds per commit of a terminal's cursor blink).

### Pipeline cache

The pipelines are created with a `VkPipelineCache` that is read from and written to
`$XDG_CACHE_HOME/skarn/pipelines-<vendor>-<device>-<driver>-<uuid>.bin` (`SKARN_PIPELINE_CACHE=off` turns it off,
`SKARN_PIPELINE_CACHE_DIR` moves it), written again whenever a format's pipelines or the blur's were created. With
the driver's own shader cache cold the first FP16 frame took 84 ms, with the saved cache 0.6 ms.

### GPU timing (gputime.rs)

`RUST_LOG=skarn::gpu=debug` (or `SKARN_GPU_TIMING=1`) brackets every frame with two timestamp queries (a pool
of 48 per frame slot, read once the timeline passed the frame's submit, never waited for) and writes a
once-a-second summary, `frames N p50 .. p95 .. p99 .. max .. ms`, with the blur chains next to it;
`skarn::gpu=trace` (or `SKARN_GPU_TIMING=passes`) adds a timestamp at every change of the kind of draw for a
split per pass. Off, nothing of it touches Vulkan. `skarn --bench-renderer` is the benchmark built on it
(`PERFORMANCE.md`).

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
* Overlay planes are offered to the DRM compositor except on NVIDIA (`nvidia-drm`), where a
  flip with a client buffer on an overlay plane can time out and take the GPU down; KWin, anvil
  and cosmic-comp keep them off there too. `SKARN_NVIDIA_OVERLAY_PLANES=1` offers them anyway,
  `SKARN_NO_OVERLAY_PLANES=1` hides them on every GPU and
  `SKARN_DISABLE_DIRECT_SCANOUT=1` forces full composition, `SKARN_DISABLE_PADDING=1` turns off the
  element list's padding ([Damage and frame accounting](#damage-and-frame-accounting-srcbackenddamagers-paddingrs)).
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
* The frame loop (`surface.rs`) renders, queues and retires frames the same way
  whatever shows them; what differs is behind `OutputSink` (`sink.rs`): the DRM
  compositor of a CRTC, or the `HeadlessSink` of the headless backend (an
  offscreen target, a timer of one frame standing in for the vblank). Everything
  specific to KMS (modes, planes, connector properties, VRR, CRTC power) is
  reached through `OutputSink::drm` and does nothing for other sinks.
  `main_loop` (`backend/mod.rs`) is shared by both backends; see
  [Headless backend and the end-to-end suite](#headless-backend-and-the-end-to-end-suite).

## Wayland state

`Skarn` implements: CompositorHandler, BufferHandler, XdgShellHandler,
XdgDecorationHandler (ServerSide when the client asks; see below),
ShmHandler, DmabufHandler, DrmSyncobjHandler, SeatHandler, DataDeviceHandler
(+ client/server dnd grab handlers), OutputHandler, PresentationHandler (via
PresentationState), FractionalScaleHandler, ViewporterState and
single-pixel-buffer. xdg-activation is `ActivationState`'s (below). The
`desktop::Space<Window>` holds the toplevels that are shown; `PopupManager`
holds popups.

Subsystems that came later own their protocols (the rule of `docs/design/portal`
D7): a subsystem module creates its globals in its constructor and puts its
`delegate_*!`, dispatch and handler impls in its own files, and `state.rs` only
holds the field. `CaptureState` (`src/capture/`) has ext-foreign-toplevel-list-v1,
ext-image-capture-source-v1, ext-image-copy-capture-v1 and hyprland-toplevel-export
v2 (`export.rs`, whose frames are export sessions of the capture engine);
`PortalState` (`src/portal/`) has `skarn_portal_manager_v1`,
`skarn_screenshot_manager_v1` and `skarn_notifier_v1`; `ForeignState`
(`src/foreign.rs`) has xdg-foreign v1 and v2; `src/client.rs` has
`wp_security_context_v1`. The shell subsystems of milestone S1 follow the same
rule: `WorkspaceState` (`src/workspace/`) has ext-workspace-v1 (`protocol.rs`);
`src/toplevel_management.rs` wlr-foreign-toplevel-management v3; `LockState`
(`src/lock.rs`) ext-session-lock; `IdleState` (`src/idle.rs`) ext-idle-notify and
idle-inhibit; `OutputPowerState` (`src/power.rs`) wlr-output-power-management;
`ActivationState` (`src/activation.rs`) xdg-activation; `SelectionState`
(`src/selection.rs`) the primary selection and ext/wlr data-control;
`src/shortcuts_inhibit.rs` keyboard-shortcuts-inhibit; `SyntheticInput`
(`src/synthetic/`) the virtual keyboard and virtual pointer managers.

Who sees a privileged global is decided from the client's role by the predicates
of `src/capture/policy.rs` (`may_capture`, `may_list_toplevels`,
`may_manage_windows`, `may_control_selection`, `may_control_output_power`,
`may_lock`, `may_use_typist_keyboard`), plus `may_use_virtual_devices`
(`src/synthetic/mod.rs`) and `may_create_security_contexts` (`src/client.rs`):
regular clients at most, never sandboxed ones, XWayland or the portal's dialogs. `docs/WORKSPACES.md` has the table of every
global, its version and who sees it.

An event several subsystems care about (a window opened, changed or closed for
good, the keyboard focus, an output added, removed or bound, the workspaces or
the focused output changed, an output's power, the lock, idle inhibition, user
activity, the set of capture sessions or thumbnails) is reported by its event
site calling one hook of `src/hooks.rs`, to which each subsystem adds a line; no
event site reaches into another subsystem's state.

**A main-loop turn** (`backend::main_loop`): `dispatch → space.refresh → layer
cleanup → popups.cleanup → workspace_refresh → lock_refresh → refresh_focus →
capture_refresh (with the hidden-window suspension) → ftm_refresh →
workspace_protocol_refresh → idle_refresh → ipc_refresh (the event batch, `sync`
and `subscribe` replies) → color_management.flush_information → reap_children →
flush_clients`. Each step returns at once when nothing changed, and each runs
after the steps whose changes it reports, so a protocol's clients hear of a
turn's changes in that turn.

**Reads of the keyboard focus** go through `Skarn::keyboard_focus()`: Smithay
holds the keyboard's lock while it calls `SeatHandler::focus_changed`, so code
reached from there reads the focus being set, and a focus change asked for from
inside it waits for the loop (`defer_while_keyboard_busy`). **Dead roles**
(`src/dead_roles.rs`): Qt destroys a layer or lock surface's role object and then
commits the bare `wl_surface`; Smithay's role checks would still run on that
commit and disconnect the client, so a pre-commit hook added before any role
disarms them for surfaces whose role object is gone.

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
unmapped from the `Space` (parked), listed in `Skarn::minimized` with their global position and
told they are `Suspended`, and stay members of their workspace, whose model holds the offset they
return to; `cycle-window` walks the windows of the focused output's workspaces in
least-recently-used order (the focus stamps of `src/window.rs`), a minimized one first, while the
Alt+Tab switcher (next to the dialogs) goes most recently used first.

## Windows and XWayland (src/window.rs, src/xwayland.rs)

The `Space` holds `smithay::desktop::Window`s that may be xdg-shell toplevels or X11 windows;
`src/window.rs` is the only module that matches on which. Everything else (placement, grabs,
maximize/fullscreen/minimize, decorations, input) calls those helpers, so an X11 window follows
exactly the same paths as a Wayland one.

`src/xwayland.rs` starts XWayland after the outputs exist, runs the `X11Wm` and implements
`XwmHandler`. Managed windows are mapped into the space like Wayland toplevels (centred, then
`X11Surface::configure` tells the X server where they ended up, which X clients need for their
own menus); override-redirect windows are mapped where they ask and never decorated, focused or
moved. Selections (the clipboard and the primary selection) are bridged in both directions
through `SelectionHandler` and the XWM's selection callbacks (see [Selections](#selections-srcselectionrs)).

Smithay's window manager ignores the properties it does not know and keeps its connection
private, so `src/x11_helper.rs` opens a second, ordinary X connection on the thread `skarn-x11`
for what the IPC needs beyond it: `_NET_WM_ICON` (watched with `PropertyChange`), the pid of a
window's client from the X-Resource extension (which a client cannot fake, unlike `_NET_WM_PID`)
and `XKillClient`. Its answers come back to the main thread as `X11Event`s.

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
`shell::fullscreen_window(output).is_some()`, which names the output's *covering* window: the
fullscreen window of what the output shows, while no other window of its workspace took the focus after it
(`src/covering.rs`, `docs/design/fullscreen-focus.md`). A fullscreen window that lost the focus is an
ordinary window of the stack, so `auto` is off and the element list is the composited scene. A driver that refuses the change is logged once
and not retried until the desired value changes again.

Switching `auto` off is delayed by `VRR_OFF_DELAY` (2 s): `apply` returns the wait the first
time, and `render_surface` arms a one-shot timer that repaints the output then, since an idle
output renders nothing. A covering window again before that cancels it. A config change or a
session activation (`VrrState::reset`) switches at once. The delay keeps the switch away from a
game's teardown; it did not stop the GPU losses on NVIDIA (RTX 5090, 4K@240 DisplayPort, HDR),
where the flip after the switch now and then stayed in flight for 5 s and the device was lost.
What Skarn did unlike KWin, which switches on the same machine without trouble: Smithay tested
every switch with an atomic commit of a full-size XRGB8888 dumb buffer, and overlay planes were
in use. The vendored Smithay now puts a switch that needs no modeset into the next frame's
commit untested, as KWin does (`SKARN PATCH` in `AtomicDrmSurface::use_vrr`), and overlay planes
are off on NVIDIA. This removes the separate dumb-buffer test in `use_vrr`; it does not
remove the compositor's normal plane-assignment tests. KWin also tests presentations.

That change did **not** resolve the failure. In the 2026-10-11 session with commit `7850991`,
the log recorded VRR off at 10:58:55.099925 UTC, followed by an empty frame. No KMS commit
carried the change until the panel clock repainted at 10:59:00. At that commit the kernel
reported NVIDIA GSP Xid 120 (load access page fault, task 3), followed by Xid 154 and a
5.145 s page-flip flight. Vulkan reported device loss on the next repaint. The driver in that
boot was 615.71.09; the machine has since moved to 615.78.08.

The surface's non-modesetting VRR path updates both its `current` and `pending` values, so
`commit_pending()` cannot tell the compositor a VRR change still needs submitting. The DRM
compositor now separately tracks the last successfully submitted value (`compositor/vrr.rs`).
A differing value forces a full plane update even without damage, without requesting a
modeset. Both commit paths acknowledge it only after the ioctl succeeds; an interrupted wait
or rejected commit leaves it pending. Skarn logs the **request**, and Smithay logs the successful
**submission**, so neither is mistaken for a completed page flip.

There is also a synchronization difference from the installed KWin 6.7.5: its
[`DrmCommitThread`](https://github.com/KDE/kwin/blob/ab7df7ccb7c6af20f4b279cd6220f7cd3d2267d7/src/backends/drm/drm_commit_thread.cpp)
waits for `isReadyFor()` / `areBuffersReadable()` before submitting an atomic commit, and
[`addBuffer`](https://github.com/KDE/kwin/blob/ab7df7ccb7c6af20f4b279cd6220f7cd3d2267d7/src/backends/drm/drm_commit.cpp)
explicitly excludes `IN_FENCE_FD` on NVIDIA. Development main (`b6943fe8`) retains the readiness
check but has removed that exclusion. Skarn normally hands unsignalled Vulkan sync files to
KMS. On NVIDIA, a VRR transition now waits for all configured plane sync points, then clears
the frame's sync points and cached in-fences before submitting. Steady-state frames remain
asynchronous. This follows the installed KWin version and is a **candidate workaround**,
not a verified fix for the GSP fault.
Unlike KWin's commit thread, this is a CPU wait in the compositor, limited to transitions.
The installed Hyprland 0.56.2's
[`ensureVRR`](https://github.com/hyprwm/Hyprland/blob/v0.56.2/src/config/shared/monitor/MonitorRuleManager.cpp)
clears explicit fences for an immediate policy change; its fullscreen-auto path stages VRR
for a frame commit. Aquamarine passes that frame's in-fence to KMS. Neither uses Smithay's
separate XRGB8888 dumb-buffer VRR test. Hyprland does not establish that every VRR transition
waits for rendering, so the readiness workaround specifically follows KWin.

The 2026-10-13 reproduction with `e53ddf0` and driver 615.78.08 still lost the device. The
session log records VRR-off requested at 13:59:18.883714 UTC and submitted at
13:59:18.896212. The transition reused the primary buffer (no new Vulkan drawing); queueing
took 12.43 ms. At 13:59:19.100812, importing a newly selected cursor image first reported
device loss. That is the first API call reporting the loss, not proof that the cursor upload
caused it. The persisted kernel journal ends before the failure, so this reproduction cannot
be assigned the earlier Xid 120 without another kernel capture. The idle-commit bug is fixed;
waiting for the transition's buffers did not resolve device loss.

All reported failures so far used FP16 HDR. Read-only inspection of the running Plasma
session on 2026-10-13 found the same 3840x2160@240.02 mode and primary framebuffer format
`AB4H` and modifier `0x0300000000606014` as Skarn's HDR buffers. KWin's output
configuration had HDR enabled and preferred color accuracy. FP16 itself is therefore not
a demonstrated difference from the working compositor. These were queried with `modetest`
and `drmModeGetFB2`; no display state was changed.

There are still differences beyond the VRR boolean. Smithay's `test_state_internal` includes
`MODE_ID` and connector routing even for a non-modesetting test, with `TEST_ONLY`; KWin's
normal presentation test uses `TEST_ONLY | NONBLOCK` and adds modeset properties only when
needed. Forcing a full frame for VRR also forces Smithay's complete plane test, even when the
plane configuration is compatible. KWin's `renderTestBuffer` reuses the current framebuffer
when its surface still fits; Smithay acquires a swapchain buffer for plane tests before deciding
whether to reuse the displayed buffer. Smithay includes the primary plane in cursor-only
commits, whereas KWin can submit a cursor layer separately. Skarn also uses Vulkan for
rendering and external-buffer synchronization; these KWin and Hyprland paths use EGL/OpenGL.
These are investigation leads, not established causes of the fault.

Two controlled runs on 2026-10-13 narrowed the issue. With `SKARN_DISABLE_HDR=1`, the log
confirmed SDR and an `AB30` swapchain; three VRR-off submissions completed without device
loss (14:11:48.729312, 14:12:24.678648, 14:12:52.851304 UTC). With only
`SKARN_HDR_10BIT=1` (`disable_hdr=false`), the log confirmed PQ/BT.2020 HDR, the same HDR
metadata as the failing run, and `AB30` scanout at 3840x2160@240.02. Two VRR-off submissions
completed without device loss (14:16:44.817213 and 14:17:05.603063), followed by a user-requested
exit. This points toward Skarn's FP16 rendering/scanout path or the transition into it; it
does not identify the fault inside that path or prove FP16 is broken in the driver generally.

HDR now prefers `AB30` on NVIDIA outputs whose connector supports VRR. The selection uses
support, even with `vrr = "off"`, because VRR can be enabled later without recreating the HDR
swapchain. Other outputs retain the FP16 preference. An unset `SKARN_HDR_10BIT` follows that
policy; `1` prefers 10-bit everywhere and `0` prefers FP16 everywhere. Format fallbacks remain
available and are logged. The workaround retains HDR signalling, colour conversion and
metadata, with lower output-buffer precision. It needs longer physical testing; two successful
switches are not proof against an intermittent failure. The FP16 root cause remains open.
Capture the kernel log through any further failure as well as Skarn's log.

Unit tests cover the format preference and its overrides, idle frame elision, all transition
fences, interrupted waits, retry state, and keeping normal frames asynchronous; they cannot
validate NVIDIA firmware or the physical VRR transition.

A lost device (`VK_ERROR_DEVICE_LOST` from a render, `RenderFailure::DeviceLost`) ends Skarn
with exit status 1 on KMS as on headless: nothing comes back on that device, and retrying left
a frozen screen. The log file is `fsync`ed after an ERROR line (at most once a second) and on
exit, so the error survives the hard reset that tends to follow.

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

## Damage and frame accounting (src/backend/damage.rs, padding.rs)

**What is counted.** Every output keeps a `DamageStats` (in its `SurfaceData`), fed by the frame
loop in `surface.rs`: renders that built an element list (`renders`), frames the sink produced
(`frames_rendered`), frames queued (`frames_submitted`), renders that found nothing to draw
(`empty_frames`: no frame is queued for them), and what each frame did to the planes: the primary
plane painted (`primary_frames`, with its damage), a client buffer scanned out on it
(`scanout_frames`), only a cursor or overlay plane changed (`plane_only_frames`). The area painted
on the primary plane is kept as `damage_px_total`, `damage_px_max`, `damage_px_last`,
`last_rects` and `bounds` (the box around everything painted, the padding's pixels aside), in
physical pixels; `output_px` is the output's size, so a fraction is one division. The renderer counts
what its scissors covered per pass (`clear`, `solid`, `texture`, `shadow`; `VulkanRenderer::take_stats`)
around each output's render: `scissored_total` and `scissored_last` are the fragment work a frame asked
for (every draw is one quad through one scissor, so a pixel drawn under three layers counts three
times). `wakeups` counts renders by why they ran (`repaint`: a request with nothing in flight;
`after_flip`: the render a fraction of a frame after a page flip; `animation`: a timer for an animated
cursor, a commit deadline or a panel animation; `retry`), those that arrived while a flip was in flight
(`deferred`), and the flips themselves. All of it is a few integer additions per frame in every build.

**Where it is read.** The test socket's `damage-stats` verb (`{"reset": true}` zeroes the counters
after they were read) answers `{"outputs": {NAME: counters}}`; the e2e client is
`TestCtl::damage_stats()` / `damage_stats_reset()` (`e2e/src/testctl.rs`) and `e2e/tests/damage.rs`
holds the scenarios (`matrix_*` print the table below, `dmg1`..`dmg8` assert). The IPC has no
diagnostics topic, so `skarn msg` does not show them.

**The log.** `RUST_LOG=skarn::damage=debug` writes one line per frame, at most one every 100 ms
(`skipped_lines` says how many were left out); `skarn::damage=trace` writes every frame and adds
`changed`, the elements that appeared, moved or changed content since the last frame, which is how the
cause of a large damage is found. A line reads

```text
frame output="DP-1" wake="repaint" frame="primary" rects=2 damage_px=2416 damage_percent=0.029
  scissored_px=6520 draws=6 overlays=0 pointer=true cursor_plane=false skipped_lines=0
  damage=0,0 32x35 | 3688,2119 36x36 changed=texture new 3688,2119 36x36 | gone -4,-1 36x36
```

`frame` is `primary` (the primary plane was painted), `scanout` (a client buffer is on it), `planes`
(only a cursor or overlay plane changed) or `empty`. `pointer` says the pointer's element was in the
list and `cursor_plane` whether the DRM compositor put it on the cursor plane
(`RenderFrameResult::cursor_element`); `overlays` counts elements on overlay planes.

**Measured** (headless, real Vulkan renderer, 3840x2160 at scale 1.5, `e2e/tests/damage.rs`). Areas are
fractions of the output, per frame.

| scenario | before | after |
|----------|--------|-------|
| idle 5 s, panel and a window | 0 renders; the event loop woke 14 times (the IPC stall timer, the harness's calls) | 0 renders, 0 wakeups |
| pointer over desktop, window, titlebar | 31 frames plus 31 empty renders after the flips; 0.031 % a frame (the pointer's two 36x36 rectangles) | 32 frames, no empty render; 0.031 % |
| client changes 16x16 px, 40 commits | 40 frames plus 40 empty renders; 0.0069 % a frame | 40 frames, no empty render; 0.0069 % |
| 1x1 px commit, SDR and HDR | not measured | 1 px damaged, at most 2 px scissored |
| window drag | 11.4 % mean (old and new outline) | the same |
| the clock's tooltip, two windows behind | 52.7 % of the screen in a frame | 0.056 % |
| control centre opens over a window | 63 % in a frame; about 13 000 empty renders a second while open | 12.8 % (its card, sliding in); its ring's 126x126 px frames |
| control centre closes | 63 % | 12.8 % |
| focus one of two windows side by side | 13.5 % (both windows, completely) | 2 % (two titlebars and borders) |

The 12.8 % frames are the popup's card sliding in and out: every element of it moves, so the tracker
paints old and new place. The window behind is not touched.

**Three things the measurement found.**

1. *A render after every flip.* `frame_finish` scheduled a render 0.6 frames after each page flip
   whether or not anything asked for one, and each found nothing to draw (one empty render per frame drawn:
   the element list, the panel scene and the tracker's damage, twice the loop's wakeups). A flip now
   schedules the next render only if something asked for one while it was in flight
   (`needs_repaint`) or something time-based wants one soon (`followup`, set by the render that
   queued the frame: an animated cursor, a commit deadline, a panel animation). Everything that changes
   state already requests a repaint, so nothing waits longer than before, and a commit still gets its
   frame callback from the render it asks for.
2. *The z-index rule of smithay's damage tracker.* `OutputDamageTracker` (inside `DrmCompositor` and
   in `HeadlessSink`) remembers for every element its geometry, source, transform, alpha **and its
   position among the visible elements** of the front-to-back list; an element whose remembered position
   differs is damaged completely (smithay 0.7.0, `backend/renderer/damage/mod.rs`: `instance_matches`
   and the loop "if the element has been moved or it's alpha or z index changed, damage it"). Any visible
   element appearing or leaving in front of others (a tooltip, a popup, a toast, a titlebar button's
   highlight, a window's own decoration changing) therefore redrew every element behind it in full, however
   far away: the numbers above. It cannot be switched off from outside and `DrmCompositor`'s own tracker
   is private, so `padding.rs` keeps the positions still. The display's list is made of *groups*: the
   overlays and the drag icon, the panel's popup band with the two layers and the toast band around
   it, the bar band, and each window with its decoration (`Mark`s recorded by `output_elements_except`).
   Each group is padded, behind its own elements, with `PadElement`s (one pixel, draw nothing, no
   storage) up to a size that only grows (at least 16 visible elements, and when it grows rounded up to 8
   with a quarter of room), so the group always contributes the same number of visible elements. Visibility
   is worked out the way the tracker does it (front to back, minus the opaque regions of what came before;
   `DrmCompositor` does the same first, in `backend/drm/compositor/mod.rs` at the "completely obscured"
   test), and a pad sits on a pixel nothing opaque covers, so it counts; a group that is hidden altogether
   still pads. A group that grows (the first popup of a session) shifts what is behind it once. Not
   padded: the pointer (the DRM compositor takes it out of the tracker's list when it goes on the cursor
   plane) and a fullscreen or locked list, where the window alone in the list is what lets the compositor
   scan it out. `SKARN_DISABLE_PADDING=1` turns it off; with it off the `dmg8` scenario paints 47.8 % of
   the screen for a tooltip.
   Raising a window moved it to the front of the list too, which changes the position of every element of
   the windows it passed, so clicking between two windows side by side painted both completely (13.5 % of
   a 4K screen for two 600x400 windows). The display now lists the windows in the order they were first
   drawn in, except that windows whose drawings overlap (shadows and popups included) keep their stacking
   (`stable_order` in `render_elements.rs`): focusing a window that overlaps nothing paints two titlebars and
   two borders (2 %, `dmg9`). Captures keep the stacking order.
3. *The control centre spun.* `panel_ui_tick` ran with every apply and compared the whole `WallTime`,
   whose monotonic field changes at every read; the control centre's `wall_changed` always answers
   "lay me out again" (its ring), so each apply invalidated the popup, which marked a repaint and pinged the
   host, which applied: about 13 000 renders a second for as long as it was open. Only the wall clock's
   timer (and a jump of it) ticks the components now; an apply catches up with the time only when the
   second or the zone changed. The ring itself still moves in half-pixel steps (`clock_card::ring_steps`),
   which keeps an output rendering about 20 frames a second, 126x126 px each, while the control centre
   is open: that is the design.

**Idle.** With the panel on, a window open and nothing moving, the main thread does not return from its
wait once in 5 s (`dmg1`). What kept it awake was the IPC's stall check, a 5 s timer for the life of the
server; it now runs only while a connection has output waiting (`arm_stall_timer`). The NVIDIA driver's
own helper threads wake about a hundred times a second inside Skarn's process whatever it does (an unnamed
thread created right after Vulkan initialisation, beside `[vkps] Update`); they are not Skarn's, which
is why the scenarios count only the main thread's voluntary context switches
(`/proc/<pid>/task/<pid>/status`). The timers in the tree are all event-driven: the wall clock's (next
minute, or second while a visible surface shows seconds), the panel host's (only for a wish further than
a frame), the tooltip's, key repeats, the idle notifier's flush, the power pacer (only for an output that
is off), the screenshot and lock deadlines, the HDR auto-mode debounce.

**What the DRM compositor does with the pointer**, read from smithay 0.7.0 (`backend/drm/compositor/mod.rs`)
and `cursor.rs`/`render_elements.rs`. The pointer is a `Kind::Cursor` `MemoryRenderBufferRenderElement` of a
`MemoryRenderBuffer` made once per cursor frame and colour state (`SurfaceData::cursor_buffer` keeps the
CPU-converted PQ copies), so its `Id` and commit counter are stable: the element is rebuilt every frame
but is the same element. `try_assign_cursor_plane` puts it on the cursor plane if
`ALLOW_CURSOR_PLANE_SCANOUT` is set (it is in `FrameFlags::DEFAULT`, which `frame_flags` passes except with
`SKARN_DISABLE_DIRECT_SCANOUT`), the element is `Kind::Cursor` and not larger than the device's cursor size,
and `copy_element_to_cursor_bo` can copy it: no crop, **the element's physical size equal to its buffer's
pixel size** (`element_src.size / element_size == 1`), no transform, `Argb8888`, `UnderlyingStorage::Memory`.
`ColorManaged` keeps `underlying_storage` for a passthrough element without a corner clip and the pointer
image is tagged as already in the output's encoding, so HDR does not take it off the plane. Skarn builds no
`renderer_pixman` fallback, so an element that fails the copy is composited into the primary plane (damage:
its old and new rectangle, the software cursor measured above). The BO is copied again only when the
element's id, commit or size, the output scale or transform, or the plane's size change (a new cursor shape);
a move is "repositioning cursor plane", a plane property change with no primary-plane render, and
`render_frame` reports a non-empty frame (a commit is queued and waits for its flip, so the flip rate follows
the pointer up to the refresh rate). The named cursor is drawn 1:1 (`named_cursor_placement` takes its
logical size from `round(pixels / scale)`), which is exactly its pixel size when
`round(round(P / scale) * scale) == P`: true for 24, 32 and 48 px images at scale 1.5, false for 64 or 40 px.
The e2e suite cannot show any of this: the headless backend has no planes and its pointer is the software
cursor, the case measured above.

When the image would not be drawn at its pixel size (a 40 or 64 px image at scale 1.5) Skarn warns once per
output: "the pointer image is not drawn at its pixel size at this scale, so it cannot go on the cursor plane"
(`fits_cursor_plane`).

*What to look for in a real session.* `RUST_LOG=skarn::damage=debug skarn` and move the pointer over the desktop,
a window and the bar: with the cursor on its plane the lines read `frame="planes" pointer=true cursor_plane=true
damage_px=0`; `frame="primary" cursor_plane=false` with two damage rectangles of the pointer's size means it was
composited (add `smithay::backend::drm::compositor=trace` for the reason: "too big for cursor plane", "failed
to copy element to cursor bo", "failed to create cursor buffer"); a `damage_percent` near 100 on a pointer move
is a full redraw, and `skarn::damage=trace` names the elements (`changed=`). `wake="after-flip" frame="empty"`
in a stream of pointer moves should not appear any more.

*Not done, and why.* `FrameFlags::SKIP_CURSOR_ONLY_UPDATES` would skip cursor-only commits while VRR is on;
it also freezes the pointer over an idle fullscreen window under `vrr = "auto"`, so it stays off. The capture
pipelines (`ScenePipeline`, `SceneView`) build their lists with the same function but are not padded: a popup
appearing over a captured window redraws it in the capture's own trackers.

## Frame pacing, the pointer and presentation feedback (src/backend/pacing.rs, surface.rs)

**The loop.** A request for a repaint (`request_repaint`: a commit, pointer motion, anything that
changes state) renders at once when nothing is in flight; otherwise it only marks the output
(`needs_repaint`) and the page flip (`frame_finish`) starts the next render. A frame with something to
show is queued as soon as it is rendered and the display shows it at its next vblank, so the render after
a flip has to be *committed* before the next vblank, not merely started.

**When the render after a flip starts** (`pacing::repaint_delay`). It used to start at a fixed 0.6 of a
frame after the flip, which leaves 1.7 ms at 240 Hz: a render that costs more (the element list, the
damage, the frame callbacks and the atomic commit of a 4K output) is committed after the vblank and shown
at the one after, and the next render only starts once that flip is in, so the output settles at every
second or fourth vblank: 120 or 60 frames a second, a pointer that moves at 60 Hz on a 240 Hz display.
Each output now keeps what its renders recently took, from the render's timer to the committed frame
(`Cost`: a rise is taken at once, a fall slowly), and the render starts `1.5 * cost + 0.5 ms` before the
next vblank, never later than the old 0.6 (clients still get their time after the frame callbacks) and
counted from the vblank's own timestamp, not from when the flip event was handled. A 60 Hz output with a
cheap render starts where it always did. The model is in the tests of `pacing.rs` (a 2.4 ms render at 240
Hz: 120 frames a second with the fixed start, 240 with the estimate).
The page-flip *throttle* (`frame_finish`: a vblank that comes less than half a frame after the last one is
held back, the `display running faster than expected` warning) is not applied with VRR on, where a frame
is shown when it is committed and the spacing of two flips says nothing about the display.

**The pointer.** Moving the pointer asks for a repaint; the render takes the position at that moment (so
the 500 to 1000 motion events a second are one position per frame) and a frame in which only the cursor
plane moved is an atomic commit of the cursor plane (`frame="planes"` in the damage log), with no primary
redraw. The pointer is on the plane when the DRM compositor can copy its element to a cursor buffer:
`Kind::Cursor`, at most the plane's size, drawn 1:1 (its size in pixels is the buffer's), a shm or memory
buffer in the plane's format. The compositor's own image fits (`fits_cursor_plane`), and since the
HDR conversion is on the CPU so does a client's `wl_shm` cursor, **resampled on the CPU to the physical
size it has at the output's scale** (`cursor::client_cursor_sizes`, `resample_argb8888`,
`SurfaceData::client_cursor_buffer`): an X11 program's 24 px at buffer scale 1 or a Wayland client's 48 px at
scale 2 on a 1.5 output are 36 physical pixels, and a scaled element is never copied to the plane. Before
that the pointer was composited into the primary plane (`cursor_plane=false`) from the moment it entered
such a window, so each motion redrew a part of the screen. The log lines with `pointer=false` are frames
in which the pointer was not drawn at all (hidden by a client, or on another output); they are not
refusals.

**Presentation feedback of an empty frame.** A render that finds nothing to show queues no frame, so no
flip reports the feedback (`wp_presentation`) the surfaces asked for with their commits. It used to wait
for the next queued frame, and a client that sends its next frame once the last one was reported stopped
until the pointer moved. The feedback of an empty frame is now answered at once (`discarded`: nothing was
shown). Frame callbacks were always sent by an empty frame.

**Commits held by a commit-timing barrier.** A commit that carries a `wp_commit_timer_v1` timestamp (Mesa's
EGL sets one on every swap, so Slint, winit and GTK4 windows do) is held behind a Smithay barrier that
`pre_repaint` releases once the frame target passes the timestamp. A held commit never reaches
`CompositorHandler::commit`, which is what asks for a repaint, so nothing woke the render loop: the
window stayed as it was until something else repainted, typically the next pointer motion (Spectra:
"a click shows only after the mouse moves"). A pre-commit hook in `new_surface` now asks for a repaint
of the surface's outputs when the pending commit has a timestamp; the render releases the barrier (or,
for a future timestamp, `pre_repaint` returns the deadline and the empty render arms a timer for it),
and the released commit asks for its own repaint as any commit does. RD-8 holds it (`e2e-solid-window
--commit-timing`).

**The summary** (`RUST_LOG=skarn::frames=debug`). One line per output per second while it draws, nothing
while idle:

```text
DP-1: 240 flips/s of 240.0 Hz, 242 renders/s (1 empty, 240 after-flip, 0 deferred), 238 cursor-plane
  frames/s (238 cursor-plane-only), 3 primary frames/s, 241 pointer frames, 930 motion events/s, flip
  interval avg 4.17 max 4.40 ms, 0 late, 0 throttled vblanks, render cost avg 0.80 max 1.60 ms, longest
  wait for a repaint 4.30 ms, longest flight 4.20 ms, pointer off the plane: none, fullscreen window
  composited: none
```

`flips/s` is what the display showed; `cursor-plane-only` the frames in which only the cursor plane
changed; `late` the flips that came more than 1.5 frames after the one before; `throttled vblanks` the
ones held back; `render cost` is timer to committed frame; `longest wait for a repaint` is from the first
request since the last render to the start of that render; `longest flight` from queueing a frame to its
flip; `pointer off the plane` names why the pointer was drawn into the primary plane
(`planes-off`, `size-not-exact`, `bigger-than-plane`, `client-surface-not-converted`,
`partly-off-output`, or `plane-refused`: the DRM compositor or the driver said no; Smithay logs those at
`info` as `failed to test cursor plane`, and the first frame after an output powers on does so once).
`fullscreen window composited` is the same for a fullscreen window that was drawn into the primary plane
instead of being scanned out: `planes-off`, `covered` (an element in front of it), `colour-conversion` (its
pixels are not in the output's encoding), `corner-or-opacity`, or `plane-refused` (the buffer or the plane);
[PERFORMANCE.md](PERFORMANCE.md) lists what decides it.
`e2e/tests/redraw.rs` (RD-1 to RD-8) holds the headless scenarios: a click the client answers, a repaint
behind a frame callback, commits at every phase of the loop, a commit after pointer motion, the frame
rate of a moving pointer on a 240 Hz HDR output, the client cursor's size and hotspot, the feedback
of an empty frame, and a click answered by a commit-timing commit. What a real KMS device does is in [FRAMES-TTY-CHECKLIST.md](FRAMES-TTY-CHECKLIST.md).

## Window, layer and panel effects (src/effects, src/render/blur)

Opacity and blur by rule. The user-facing guide is `docs/EFFECTS.md`; the design is
`docs/design/effects/00-contract.md` (§14 is its log, and wins where it differs). Three decisions
shape everything: **one rule engine** generic over three subjects (a window, a layer surface, a panel
surface), so a later effect is a new field and not a new mechanism; **the blurred background is a cache
of its own** (a private FP16 copy of what is beneath a surface, never a read of the framebuffer), which
is what makes damage, buffer age and per-rect scissors correct without special cases; and **blur is
computed in linear light** for SDR and PQ outputs alike (`docs/HDR.md`).

**Module map.**

| Module | What it is |
|--------|------------|
| `effects/config.rs`, `pattern.rs` | The serde types of `[blur]`, `[[window_rule]]`, `[[layer_rule]]`, `[[panel_rule]]` and `[panel.effects]` (every range an error, not a clamp; `Serialize` mirrors `Deserialize`), and the whole-value regular expressions (anchored, size-limited) |
| `effects/rules.rs` | The pure engine: subject structs, `Rules` (the compiled tables), `resolve_window/layer/panel` (file order, per-field last writer wins, `unset`, `exclude`), `Resolved` (what the renderer reads), the `uses_*` bits and the subject hash that let an evaluation be skipped |
| `effects/state.rs`, `subject.rs`, `window.rs`, `layer.rs` | `Skarn::effects` (`Effects`: the rules, `[blur]`, a `generation` bumped on every config apply, evaluation counters), the subjects built from live windows and layer surfaces, and where the result is stored (`WindowEffects` and `LayerEffects` in `user_data()`) with the IPC override |
| `effects/view.rs` | What the list builders read: the alpha of a window or a layer surface (`window_alpha`, `layer_alpha`), `EffectsMode { Display, Raw }`, a window's surface elements with its popups at alpha 1 |
| `effects/client.rs`, `protocol/{mod,ext,kde}.rs` | `ClientBlur` (a client's request as disjoint rectangles) and the two hand-written globals, `ext-background-effect-v1` and `org_kde_kwin_blur`, whose requests are Smithay cached surface state applied at the commit |
| `effects/blurred.rs` | The decision: `blur_spec` (rule, client request and `[blur]` in, the surface's blur out), the shape, the visibility rule, and `BlurScene`, what a list builder holds |
| `effects/backdrop.rs`, `track.rs`, `context.rs` | `BackdropElement` (the element in the list), the damage arithmetic, and `BlurContext` (per output: the backdrops, their pending work, the image pool and the budgets) |
| `effects/stats.rs` | The counters' presentation: the test socket's `effects-state` reply, the `skarn::effects` log and its rate limit, `SKARN_EFFECTS_TIMING` |
| `render/blur/` | `plan.rs` (`BlurPlan`: levels, offset, reach from size, passes and scale), `look.rs` (`BlurLook` and its CPU twin), `reference.rs` (the CPU chain every GPU test is compared with), `image.rs` (`BlurImages`), `pass.rs` (`blur_chain`, `draw_backdrop`, the optional GPU timestamps), `mod.rs` (`working_state`) |
| `shaders/blur_down.frag`, `blur_up.frag`, `backdrop.frag` | The two passes of the dual-Kawase chain (taps fetched and weighted by hand, clamped to the level's valid rectangle) and the composite with the look |
| `panel/host.rs`, `host/scene.rs`, `panel/config.rs` | `PanelKind` on every `SurfaceSpec`, the per-surface `SurfaceEffects` (resolved from a `PanelRules` snapshot the compositor pushes at each config apply), opacity in `PaintCx`, backdrop requests before the shadow, `PanelConfig::effects` |

**Data flow.**

1. *Configuration.* `config::parse` reads the tables (one `--check-config` line each, notes from
   `config/lint.rs`); `apply_config` calls `effects_apply_config`, which rebuilds `Rules`, bumps the
   generation, re-evaluates every window and layer surface, pushes a `PanelRules` snapshot to the panel
   host and sets the protocols' capability (`blur` iff `[blur] enabled && client_requests`).
2. *Evaluation, never at render time.* A window is evaluated when it maps and when a fact a rule reads
   changes (`on_window_changed`, `on_focus_changed`, `tag-window`, a reload); a layer surface at creation
   and at every commit; a panel surface when it opens or updates. An evaluation is skipped when the hash
   of exactly the facts the rule set uses is unchanged. The result is stored with the object and a
   change of it repaints (`window-changed` with `"effects"`).
3. *The list.* `output_elements_except` is the one assembly point. A window's elements get the alpha
   `Resolved::opacity_for(focused, fullscreen)` (popups at 1.0; decorations untouched), a layer surface's
   its rule's; `ColorManaged::underlying_storage` is `None` for an element below alpha 1, so it is never
   scanned out. After a surface's elements (and, for a window, its decoration) `BlurScene` asks
   `blur_spec` and, when the surface needs a blur and is not opaque over its whole shape, inserts a
   `BackdropElement` as the **last** element of the surface's group, so everything after it in the list is
   what it blurs (`xray_start` marks where the layers below the windows begin). The fullscreen and lock
   branches ask for nothing. The panel host does the same for its surfaces in `ShellScene::paint`, behind
   the card's shadow.
4. *Two phases per frame* (`backend/surface.rs`, around `sink.render_frame`): `BlurContext::track` (CPU)
   asks a Smithay damage tracker, per backdrop, what changed in the elements behind it, grows that by the
   plan's reach and clips it to the shape (the backdrop's own damage), and leaves a pending job;
   `BlurContext::execute` (GPU) runs at most six pending jobs, back to front: it draws the scene beneath
   into the backdrop's `S` (relocated to the region's corner, in the working colour state) and runs the
   chain over it in one command buffer without a CPU wait; a job over the budget waits a frame. Then
   the display frame draws each backdrop as one textured quad of its blurred level, through Smithay's
   damage tracker like any element.
5. *Idle.* Nothing in this owns a timer, an animation or a wake-up. A backdrop whose beneath did not
   change costs neither GPU nor CPU; the cursor, hover and the surface's own contents are in front of the
   backdrop and are in no beneath list.

**The backdrop pipeline.** For a region `R` grown by the plan's reach and clipped to the output, `S` is
an FP16 texture of `R` (rounded up to the pool's 128 px buckets and a multiple of `2^levels`), levels
`1..P` are halved copies, and the chain is `P` down passes (5-tap) and `P-1` up passes (8-tap) back to
level 1, which is kept (half the resolution of `S`) and sampled bilinearly by the composite. `levels` is
the largest count the plan's `passes` ceiling allows for the target radius (a light blur is cheap by
itself) and `reach` is the measured support, which is what the damage expansion uses. The working state is
extended linear in the output's primaries with 1.0 = `sdr_white`; the composite applies brightness,
contrast, vibrancy and the position-hashed noise (`render/blur/look.rs` is the CPU model of
`backdrop.frag`). Xray backdrops of one plan on an output share one job over their bounding box. Limits:
16 backdrops and 4x the output's area per list, `MAX_BLUR_BYTES` (768 MiB) of images per output
(pooled, freed after 5 s), `MAX_JOBS_PER_TURN = 6`; a request beyond one is refused with one warning.

**Damage and the cache.** A backdrop's key is (owner, region, scale, plan, colour state, renderer
generation); a job runs when it is new, the key changed (a move, a resize, `[blur] size` or `passes`, an
HDR toggle, a session resume) or the probe found beneath damage. The `look` (noise, brightness, ...) is
in the composite only: changing it re-blurs nothing and damages the shapes. A change of a rule that leaves
`Resolved` equal does nothing. `skarn::damage`'s frame line carries `backdrop_px` and `blur_px`.

**Protocols.** Both globals are created at startup and shown only to regular and sandboxed clients
(`can_view`); a client's region becomes `ClientBlur` at the commit that applies it, and only the roots of
toplevels and layer surfaces use it. `blur_spec` is the policy table (rule `blur` unset, `true`,
`"client"`, `false` against no request, a request and `[blur] enabled`/`client_requests`).

**Captures.** An output capture builds its element list like the display's (`capture::scene::output_scene`)
with one `BlurContext` per captured output (not per session), pruned when nothing needs it, so it
contains opacity and blur; a window capture uses `EffectsMode::Raw` and shows the client's own pixels.
Captures render in SDR. The screenshot tool's stills use a cold one-shot context per output.

**Tests.** The pure engine and config have unit tests (and keep `docs/EFFECTS.md` and
`config.example.toml` in step with the types); `BlurContext` runs over a fake GPU in unit tests and over
the real renderer in `effects/blur_tests.rs`, `render_tests.rs` and `capture_tests.rs`; `--test-renderer`
checks the chain against the reference; `--ui-preview` draws the `effects-*` scenes against the CPU model
with goldens in `tests/golden/effects` (`docs/UI-KIT.md`); `e2e/tests/effects.rs` runs EF-1 to EF-17
(`e2e/README.md`).

## Layer shell (src/layer.rs)

`WlrLayerShellState` plus the `WlrLayerShellHandler` implementation. A new surface is mapped
into the `LayerMap` of its output (Smithay keeps one per output in its user data; a surface that
names no output goes on the focused output).

**Arranging.** `Skarn::arrange_layers` runs for every new, committed and destroyed layer surface
and after an output's mode or scale changes. `LayerMap::arrange` reports a change only when a
surface's own geometry changed (and unmapping arranges already, so the `arrange` after it reports
nothing), so the zone left to windows is also compared with the last one, kept in the output's
user data (`LastZone`); when either says so, the maximized windows of the workspaces the output
shows are re-fitted (`remaximize`). A bar that only changes its exclusive zone, or goes away,
therefore gives the space back.

`Skarn::work_area` is the output geometry minus the exclusive zones, and is what
`maximized_geometry` and `centre_window` use instead of the raw output rectangle. Rendering
order comes from `layer::ABOVE` and `layer::BELOW`, which `output_elements` places around the
window list; the fullscreen path (only while the window covers, see `src/covering.rs`) adds only the overlay layer, and adds nothing when that layer
is empty so the window keeps its plane. `Skarn::layer_target` puts the same order into
`pointer_target`.

**Keyboard focus.** `KeyboardFocusTarget::Layer` carries the keyboard focus of an `exclusive`
or clicked `on_demand` surface. A commit makes Skarn look at the focus again only when it changes
the surface's `FocusMemo` (its interactivity, layer and whether it has a buffer), so a clock
ticking in a bar does not take the keyboard from a text field in a panel. `exclusive_layer` picks
the topmost exclusive surface with a buffer across outputs: overlay before top, the focused output
first, a top one under a fullscreen window excluded, none while the session is locked.
`focus_before_layer` records what a layer surface took the keyboard from, and is what the focus
returns to when the surface goes or can no longer take it (`Skarn::refocus_layers`, else
`refocus_topmost`).

**Popups.** Popup grabs whose root is a layer surface are honoured (a bar's menu with
`grabFocus`), whatever the surface's `keyboard_interactivity`: the grab root is
`KeyboardFocusTarget::Layer`, and when the grab ends `refresh_focus` takes the keyboard off a root
that may not keep it. A grab that arrives before the popup has a parent (Qt sends
`xdg_popup.grab` before `zwlr_layer_surface_v1.get_popup`) is kept and carried out when the layer
shell gives it its parent. Layer popups are constrained to their output; window popups to the
union of the work areas of the window's outputs (the whole output under a fullscreen window), so
a context menu near a bottom bar flips above it.

Frame callbacks, dmabuf feedback, presentation feedback and the primary scanout output are sent
for layer surfaces alongside the windows in `pre_repaint`/`post_repaint`: a bar whose frame
callbacks are forgotten stops drawing after its first frame.

## Input

`LibinputInputBackend` events are dispatched in `input.rs`. Device configuration is applied where
the devices appear (`backend::init_udev`): a pointing device is given `[input]` through
`config::apply_device_config` as it is added and kept in `Backend::pointers`, so a reload can
re-apply it (`Skarn::apply_pointer_config`). A device whose acceleration is not configurable, or
which does not offer the requested profile, is left with its own defaults rather than errored at.

**One seat pipeline.** Every key, motion, button and scroll reaches the seat through the
functions of `input.rs` (`Skarn::keyboard_key` and the pointer functions beside it), marked with
its `InputSource`: `Physical` (libinput, and headless the test socket, which *is* the keyboard and
mouse there) or `Synthetic` with the id of the source that made it (the IPC's input actions,
virtual keyboards and pointers, the typist; see [Synthetic input](#synthetic-input-srcsynthetic)). So bindings,
the dialogs' filter, popup grabs and focus changes treat every source alike, and what differs is
decided in one place: only physical input and virtual devices are user activity (idle, waking the
outputs), only physical keys switch VTs, and synthetic input never reaches Skarn's dialogs or the
lock screen.

* Keyboard: `keyboard.input(self, keycode, state, serial, time, |state, mods, handle| ...)`.
  The filter (`KeyFilter`) gives a press to the first of (contract A28, the module docs of
  `input.rs`): VT switching (`XF86Switch_VT_1..12`, always, physical keys only); the session
  lock while locked (bindings with `when-locked = true`, else the lock surface with the keyboard
  or nothing); Skarn's dialogs while one is up (every key but the `exit`, `vt`, `stop-sharing`
  and `screenshot` bindings, so a dialog can never trap the user); shortcuts inhibit while the
  focused surface's inhibitor is active (bindings with `when-inhibited = true` and
  `toggle-shortcuts-inhibit`, else the client); the compiled bindings (the defaults first, then
  `[binds]` in the order their chords sort; `repeat = true` bindings repeat on a timer,
  `KeyAction::RepeatBind`); the IPC's runtime binds (`src/ipc/binds.rs`); applications' global
  shortcut grabs (`src/portal/shortcuts.rs`, `activated` on press and `deactivated` on release);
  the focused client. Bindings and grabs match both `handle.raw_latin_sym_or_raw_current_sym()`
  and the lowered `handle.modified_sym()`, so neither the layout nor Shift/Caps Lock can break
  them. A press that was intercepted has its release intercepted too, so clients never see half a
  chord.
* Bindings (`src/config/`): the default set is the `DEFAULT_BINDS` TOML constant, which
  `config.example.toml`'s `[binds]` repeats (a test compares them), and `compile_binds` merges
  `[binds]` over it chord by chord (a chord's entry replaces its default, `"none"` removes it,
  `[general] default_binds = false` drops the defaults), putting `Super+Shift+E` back when nothing
  is bound to `exit`. Each compiled bind records its `BindOrigin` (`(default)` or `(config)` in
  `--check-config`). A bind's value is `skarn_ipc::BindValue`: the IPC's `Action` with its flags,
  refusing the IPC-only input actions at parse time with the line and column. Actions run through
  `Skarn::run_action` ([The IPC](#the-ipc-srcipc-ipc)).
* Pointer: relative motion (clamped to the union of output geometries), absolute
  motion (mapped to the output), buttons (click focuses and raises the window
  under the cursor), axis events (v120 / discrete / continuous mapped to
  `AxisFrame` exactly as anvil does). The cursor image status from clients is
  honoured; otherwise the Xcursor "default" image is rendered as a
  `MemoryRenderBufferRenderElement` with `Kind::Cursor` so DrmCompositor can put
  it on the cursor plane.
* Pointer bindings (`src/pointer_binds.rs`, contract A34): a chord whose key is a mouse button
  binds `move-window-interactive` or `resize-window-interactive` only, checked when the config is
  parsed. A *physical* press that matches one over a window (`Skarn::pointer_bind_press`, in
  `pointer_button` before focus-on-click) focuses and raises the window and starts the titlebar's
  move grab or a border's resize grab (from the edges of the quarter the pointer is in); the
  client sees neither the press nor the release, and the grab ends on that button's release.
  Nothing matches over a layer surface, on a fullscreen window, while locked, under a dialog or a
  grab, or on a window whose surface inhibits shortcuts.
* Focus follows mouse (`[input] focus_follows_mouse`) runs after physical pointer motion onto a
  window, through `activate_window_no_raise`; it never moves the focus while a button, a grab, an
  exclusive layer surface, a dialog or the lock holds the seat.

## Synthetic input (src/synthetic)

`SyntheticInput` is the one policy point for input no person made on a device of the seat. Each
producer registers a *source*: an IPC connection from its first input action until it closes
(`pointer-move`, `pointer-button`, `key`, …, `Skarn::synthetic_ipc_action`), a
`zwp_virtual_keyboard_v1` or `zwlr_virtual_pointer_v1` of a regular client (`[input]
virtual_devices`), or the typist. The core keeps the **gate**, closed while the session is locked
or one of Skarn's dialogs holds the seat (presses, motion and scrolling are refused; releases of
what a source holds always pass); remembers what each source pressed, so a gate that closes, a
connection that goes or `release-input` release exactly those, and a source can never lift a key a
person holds; and meters IPC connections with a token bucket (a request that does not fit is
refused whole, so a tap never loses its release) and virtual devices with a flood guard that
disconnects. A synthetic `key` reaches the bindings only with `binds: true`, and a binding it fires
runs with that connection's classes (`ActionOrigin::SyntheticBind`).

**The typist** (`typist.rs`) serves `type` and `send-keys`, which must type any character
whatever the layout: it is a Wayland client of Skarn's own (`ClientRole::Typist`, over a socket
pair, with a virtual keyboard manager only it sees) that uploads a keymap generated for each job,
as wtype does, so Smithay switches the focused client between that keymap and the seat's. Its
queue lives on the main thread; it is exempt from the flood guard.

## Workspaces (src/workspace)

`model.rs` is the pure model (`WorkspaceSet<W>`, generic over the window type, so every operation
and a 10 000-step random run are tested without a compositor): which workspaces exist, which
output each is on, what every output shows, the focused output, and each hidden member's offset
from its output's origin. Operations return `Change`s (`Hide`, `Show`, `Translate`, `Moved`,
`Focus`, `FocusOutput`, `Updated`), and `Skarn::apply_workspace_changes` (`shell.rs` of the
module) is the only place that maps and unmaps the windows of a workspace shown or hidden: `Hide`
records offsets and unmaps, `Show` maps bottom to top, re-based on the output and clamped into its
work area, then the keyboard focus settles. `reference.rs` resolves `skarn-ipc`'s `WorkspaceRef`
(`3`, `"name:web"`, `"+1"`, `"previous"`, …); `actions.rs` runs the workspace and output actions for
`run_action`; `config.rs` is `[workspaces]`; `protocol.rs` is ext-workspace, whose state is sent
once per turn (`workspace_protocol_refresh`) with one `done`. `WorkspaceState` is the compositor's
copy of the model, and its read accessors are what the rest of Skarn (the IPC, the screenshots,
the shell protocols) asks about workspaces.

Windows out of the `Space` (on hidden workspaces, minimized) are *parked*: `Skarn::map_window`
keeps a parked window parked, `Skarn::place_window` changes where it returns to, and
`Skarn::activate_window` shows its workspace before focusing it (a taskbar click, xdg-activation,
the IPC). The capture pass draws parked windows where they are, so window captures and previews go
on, and `hidden_suspension_refresh` tells idle ones they are suspended (`[workspaces]
suspend_hidden`), resuming only those Skarn suspended. Hotplug feeds the model the outputs: an
unplugged output's workspaces go to the focused output keeping their *home*, and come back when it
returns.

## Taskbars and activation

`src/toplevel_management.rs` serves wlr-foreign-toplevel-management v3 for exactly the windows of
ext-foreign-toplevel-list, in the order they were listed (the IPC's `created_seq`), so a client can
pair a handle with the IPC's window of the same rank, app id and title; state comes from the
toplevel's pending state, and changes go out once per turn (`ftm_refresh`, after the capture pass
synced the list). Its requests go through the same paths as the bindings (`activate_window`,
maximize, minimize, fullscreen on the window's workspace's output).

`src/activation.rs` decides when a token is made whether it may activate (`TokenGrant`): a token
Skarn made for a program it spawned (`Skarn::spawn_env` puts one in `XDG_ACTIVATION_TOKEN` and
`DESKTOP_STARTUP_ID`) is granted, as is a client's own token when that client had the keyboard
focus, the serial is no older than the focus it had, and neither the lock nor a dialog is up. A
granted token used within its lifetime activates; any other only marks the window urgent. Urgency
(`src/window.rs`) also comes from X11's `WM_HINTS` flag, a window opening on a hidden workspace and
the IPC, and the focus clears it.

## Lock, idle and power (src/lock.rs, src/idle.rs, src/power.rs)

**The lock** is a state machine in `LockState`: while locked every output carries a `LockView` in
its user data (the render path draws it instead of the scene, the pointer path hit-tests it, and
`OutputContent.lock` tells the renderer), and `locked` is sent once each output presented a locked
frame, is off, or is on another VT (a 500 ms timer and `lock_refresh`, run each turn before
`refresh_focus`, check progress). An unlock is only a flag that `lock_refresh` checks against the
lock that holds the session, so a locker that dies leaves the session locked on `[lock] color`
(`[lock] recovery` runs once) until another locker takes over. While locked, keys with no lock
surface focused are swallowed, Skarn's dialogs are suspended (`Ui.suspended`), popup grabs,
screenshots, pointer bindings and synthetic input are refused, and `exclusive_layer` answers none.

**Idle** (`IdleState`): `on_user_activity` (physical input and virtual devices, never the IPC's
input actions or the typist) feeds ext-idle-notify, throttled to one call every 16 ms with a
trailing call so none is lost, and wakes outputs that are off. `idle_refresh` applies the
inhibition rule once per turn, after everything that shows or hides a surface: an inhibitor counts
when its surface is visible on a lit output (counted per surface), or an IPC connection or the
bindings hold `inhibit-idle`, and never while locked.

**Power** (`OutputPowerState`): `OutputSink::set_power` switches a CRTC (`DrmCompositor::clear()`,
waiting for a flip in flight; the headless sink's `powered`), `reclear_powered_off` switches it off
again after a VT return or the output manager's fall-back commits, and a 1 Hz pacer keeps the frame
callbacks of an output that is off going. Only a key going down wakes, so the release of the key
that switched the screens off does not light them again.

## Selections (src/selection.rs)

`SelectionState` owns the primary selection and ext/wlr data-control. The clipboard and the
primary selection each have one owner: a Wayland client, an X11 client (a compositor selection
marked `SkarnSelection::X11`, relayed to the XWM) or Skarn itself (`SkarnSelection::Owned`, set by
`Skarn::set_compositor_clipboard` for a screenshot's PNG or OCR text). Skarn serves its own
selections through `SelectionWriters`: non-blocking fds in the event loop, each written as the
reader drains it, at most 32 at once, given up after 30 s, never a blocking write.
`XwmHandler::send_selection` serves an owned selection before asking Wayland clients, because
Smithay drops an fd a handler refuses.

**Persistence (`src/selection/persist.rs`).** Smithay does not tell the handler when a
selection's source dies, so every selection device and source goes through `SelectionHooks`, which
notes the source a `set_selection` names and hears of its destruction. When a client or X client
takes a selection, `Persist` reads every offered type through non-blocking pipes in the loop
(`persist_max_mib` in all, 5 s, never offering secrets or `ignore_apps`); the owner's source being
destroyed while it is the selection makes Skarn the owner (`SkarnSelection::Owned`, not recorded
again by the history) with what was read, or clears the selection when nothing was kept. A
`set_selection(null)` or any newer selection forgets the copy, so a deliberate clear is respected.
For X11 the XWM's `cleared_selection` and Xwayland exiting do the same. Smithay's XWM bridges INCR in
both directions and maps `UTF8_STRING`/`TEXT` to the text mime types; `STRING` is not bridged. Two
flaws of its INCR are worked around by `Skarn::relay_read`: every read between an X client and a
Wayland one goes through a pipe of Skarn's, read whole (up to 256 MiB, 30 s) and then written as an
owned selection is, which takes the 4-byte size the XWM leaves at the head of an inbound INCR
transfer off (`strip_incr_header`) and keeps a slow Wayland owner from ending an outbound one early.

## Client roles (src/client.rs)

Every client Skarn inserts carries a `ClientState` whose `ClientRole` is chosen by the code that
accepted the connection and never changes: `Regular` (the listening socket), `Portal`
(xdg-desktop-portal-skarn, inserted by the supervisor over a socket pair and handed down as
`WAYLAND_SOCKET`), `PortalDialog { dialog }` (a socket the portal passes in for its file
chooser), `Sandboxed(SecurityContext)` (a connection through a `wp_security_context_v1`
listener, which is how Flatpak connects its applications) and `Typist` (Skarn's own client for
the IPC's `type` and `send-keys`, which sees its own virtual keyboard manager and nothing
privileged). XWayland keeps Smithay's
`XWaylandClientData` and has no role; every check treats a missing role as the least
privileged. The privileged globals and the capture policy decide from the role alone: there is
no second listening socket and no pid check, the socket pair is the privilege. The security
context manager is shown to regular clients and the portal only, and a listener whose fd fails
is closed on its own rather than taking the event loop down; the display socket rests after a
failed `accept` and listens again.

## Screen capture (src/capture)

`CaptureState` owns the capture protocols and creates their globals itself:
ext-foreign-toplevel-list-v1 (the window list), ext-image-capture-source-v1 (what to capture:
an output, a window of the list, or, through `skarn_portal_manager_v1.create_all_outputs_source`,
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
rotated), a window's geometry at its output's scale, the all-outputs bounding box at the
largest output scale lowered to at most 8192 pixels a side. A window's sessions do not follow
every step of an interactive resize: `ResizeDebounce` holds the size back until the window
settled, and the window is letterboxed into the buffers they have meanwhile.

**What a capture shows (`scene.rs`).** Captures never copy what the display scanned out (the
swapchain misses whatever is on a plane and holds PQ pixels on an HDR output). Each builds its
own element list in `OutputColorState::SDR`: SDR content comes out bit-exact, HDR content
clipped at reference white. An output's scene is its own element list, upright; a window's is
its client area (window geometry, popups, no decorations, no rounded corners, no client-side
shadows, plus the overlapping override-redirect menus of an X11 client); the all-outputs source is the
outputs' mirrors in the global layout over opaque black. The pointer comes first unless the
session does not paint cursors. Overlays are never in these lists.

**When frames are drawn (`render.rs`, `pipeline.rs`).** An output capture is drawn in the
output's own repaint, right after its frame was queued (`capture_after_output_render`), so it
never delays the flip and sees exactly what that frame shows. Windows, the all-outputs source and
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
draws the view sees only what changed. The all-outputs source is composed of one *mirror* per output
(what that screen shows, cut at its edges), not of the outputs' element lists, so a
translucent window spanning two outputs is not blended twice and nothing shows in the gaps.
Mirrors are updated in every repaint of their output while an all-outputs session or a
thumbnail needs them, and dropped otherwise (each holds a whole output's worth of video
memory). Thumbnails are not sessions: they are drawn in two
steps (a view at twice the size, then halved, a box filter), only when their source changed, and
never show overlays. Each thumbnail set has its own frame cap, at most `MAX_THUMBNAIL_FPS` (30):
Skarn's pickers (`thumbs::PICKER_FPS`) draw at most 15 times a second, the panel's hover previews
of the open applications (`PanelUi::task_preview`) up to 30. `SKARN_DEBUG_THUMBNAILS=1` shows them all
in a strip.

**Cursor sessions (`cursor.rs`).** For the portal's Metadata cursor mode: `enter`/`leave` as
the pointer's image comes over the source and leaves it, `position` of the hotspot in the
source's buffer coordinates at most once per pass, `hotspot` before the first frame of a new
image, and the image itself as the frames of a capture session of its own (ARGB8888, at the
source's scale), drawn only when it changed. Cursor sessions do not count as sharing.

**hyprland-toplevel-export (`export.rs`).** Quickshell's live window previews ask for frames of a
window by its wlr-foreign-toplevel handle (version 2 of the protocol, vendored in `protocols/`).
Each stream is an *export session* of the same engine (`SessionResource::Export`), so its frames
are drawn like any window capture: a window on a hidden workspace or minimized still gives frames
(parked windows are drawn where they are), a resize letterboxes, and a dma-buf the renderer cannot
render into fails the frame. A stream counts as captured, lifting the hidden-window suspension,
until it idles out (5 s). Previews are not sharing: they do not light the indicator and
`stop_all` leaves them, unless `[capture] indicator_previews`.

**Hooks.** The capture pass reports a changed set of image sessions to
`Skarn::on_capture_sessions_changed` (the sharing indicator, the IPC's capture sessions) and drawn
thumbnails to `on_capture_thumbnails_updated` (the picker repaints). `CaptureState::stop_all` (the
`stop-sharing` binding) stops every session that counts as sharing. `src/capture/tests.rs` drives the protocol layer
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
indicator`), never in a capture, taking no input. `pick_window.rs`: the IPC's window picker, built
like the colour picker, outlining the window under the pointer on every output it is on.
`screenshot/`: the screenshot editor ([Screenshots](#screenshots-srcscreenshot-srcuiscreenshot)).
Dialogs asked for over the IPC (`ModalOwner::Ipc`, the screenshot editor for a program) say who
asked. `switcher.rs`: the Alt+Tab window switcher (next section). `skarn --ui-preview`
(`preview.rs`) renders the dialogs, the editor, the switcher and the indicator offscreen at scales
1, 1.5 and 2 into SDR and PQ targets, checks their pixels against a CPU model and their damage, and
writes PNGs.

While the session is locked the modal manager is suspended (`Ui.suspended`): dialogs are neither
drawn nor given the seat, and come back at unlock; an open screenshot editor is cancelled.

## The window switcher (src/switcher.rs, src/ui/switcher.rs)

Alt+Tab, user's guide in [SWITCHER.md](SWITCHER.md), design in `docs/design/switcher.md`. The
switcher is an ordinary modal dialog (`ModalOwner::Switcher`) of the manager above, opened by the
`switch-window` action, which the two chords of `[switcher]` (default `Alt+Tab` and
`Alt+Shift+Tab`) and the IPC run. The chords are not among `Skarn::binds`: `compile_all_binds`
keeps them in `Skarn::switcher_binds`, which the key filter tries after `[binds]`, the IPC's runtime
binds and applications' global shortcuts (so a shell that registered Alt+Tab keeps it, and
registering one is not refused) and which pass a dialog, so that they keep stepping the switcher
while it is up. A chord only Skarn's defaults bind (`Super+Tab`) is taken over when `[switcher]`
names it.

**Windows and order.** The offered windows are the capture subsystem's toplevels (what the
screencast picker lists), managed, not the portal's dialogs, a dialog only when its parent is not
offered, in the workspaces `scope` says (`Skarn::switcher_candidates`). The order is the focus
stamps of `src/window.rs` (most recently active first; a window never active follows in stacking
order, topmost first): no history list that closes, minimizing or workspace moves could make wrong.
The window with the keyboard focus leads, so the first step goes to the one used before. The set is
fixed when the card opens; a window that closes leaves it.

**Keys and time.** The dialog takes the seat when it opens, but while its delay (`delay_ms`) runs it
*pends*: an empty layout and no scrim, so no overlay element exists and a fullscreen window keeps
its direct scanout; a timer (`Skarn::ui_wake_after`) ends the delay, and letting go of the
modifiers it was opened with confirms either way (`Dialog::modifiers_released`). Opened with no
modifier held (the IPC) it appears at once and waits for Enter, a click or Esc. The scanout
decision is Smithay's, per frame, from the element list: the card and the scrim end it while they
are drawn and the first frame after they are gone gets it back, whatever window is on top. A pointer
lock or confinement a game had is re-armed when the dialogs give the pointer back
(`ui_end_session`).

**Drawing.** `fit` sizes the grid (the widest tiles that show every window, 140 to 360 logical
pixels, as square a grid as there is; scrolling at the smallest tiles); a tile is a live thumbnail
(`ThumbSet`, 20 fps, at most 40 tiles around the selection) over its icon and title; the selection
ring is always laid out, transparent when off, so Tab damages two tiles and an idle card nothing.
Pictures go with the dialog (`Dialog::closed`).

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

**`skarn_portal_v1` (`protocol.rs`, `protocols/protocols/skarn-portal-v1.xml`).** Three
portal-only globals: `skarn_portal_manager_v1`, `skarn_screenshot_manager_v1` and
`skarn_notifier_v1` (`notify.rs`: Skarn has no D-Bus connection, so its desktop notifications,
the screenshot tool's, go to the portal as `notify` events, each answered `sent` or `failed`,
and the portal carries out the actions the user invokes), shown to the
`Portal` role only (and to regular clients with the development switch
`SKARN_ALLOW_UNPRIVILEGED_PORTAL=1`, logging an error per bind). A bind gets `capabilities`
(picker, all-outputs sources, shortcuts, dialog clients, cursor sessions), one `output_identity`
per output (the raw EDID vendor id, model and serial, as matching keys for restore data) and the
whole environment; the first `ready` releases the startup gate. The manager creates screencast
pickers, shortcut grabs, shortcuts dialogs, dialog clients and all-outputs sources, and answers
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
identifier, or all outputs, kind `"workspace"`). Decoding is strict and bounded; nothing of it is logged.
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

**Notifications (`notify.rs`).** Skarn's `skarn_notifier_v1` notifications are shown through the
session bus's `org.freedesktop.Notifications`, each on a task of its own on the D-Bus side's
runtime, so a slow or activating server holds up neither the media thread nor the other D-Bus
work; each is answered to Skarn exactly once. The server's capabilities are asked once and kept
until a `Notify` fails (markup escaping, actions only when shown); the portal carries out the
actions (open the file, show it in its folder).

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

## The IPC (src/ipc, ipc/)

**Two crates, one vocabulary.** `skarn-ipc` (`ipc/`, edition 2024) holds every type of the wire
(requests and replies, the `Action` vocabulary with its argument types, `BindValue`, the objects,
events, error codes, capability classes, socket discovery, a client-side `Replica`) and, behind
features, the blocking `Client` and `skarn msg` (`cli`, which `main.rs` runs for `skarn msg`
before any logging is set up). It depends on nothing of Skarn, and Skarn uses the same types for
the server and for `[binds]`, so the config, the socket and the CLI cannot drift. Compatibility
within protocol major 1 is additive: clients ignore unknown fields, events and enum values; Skarn
rejects unknown request fields, as its config rejects unknown keys.

**The server (`src/ipc/`).** The socket is `$XDG_RUNTIME_DIR/skarn/<WAYLAND_DISPLAY>.sock`
(`socket.rs`: the runtime directory and `skarn/` must be the user's and closed to others, or the
IPC stays off; a stale socket is replaced, a live one never taken over), opened after XWayland
and before the portal and the startup commands so that all of them get `SKARN_SOCKET`, and closed
on exit (every connection hears `shutdown`) before the portal stops. JSON Lines, one request
answered by one reply, in the order read:

* `admission.rs` decides who is at the other end before anything is read: the uid must be Skarn's
  (`SO_PEERCRED`), a pidfd pins the peer, and a peer in Skarn's mount namespace is a host process.
  One in another namespace needs a look inside its root for `.flatpak-info` (or a Snap cgroup),
  which can block on a FUSE root, so it runs on a `skarn-ipc-admit` worker with a 1 s deadline
  kept by the main thread; admission fails closed. Sandboxed peers are refused unless `[ipc]
  sandboxed_read` lets them read.
* `server.rs` owns the connections in the event loop (edge-triggered, non-blocking; it stops
  reading a connection with too many unanswered requests, so the peer blocks on its own socket,
  and reads at most `READS_PER_WAKE` per turn), the limits and token buckets, the classes of each
  request (`[ipc] allow`, worked out at every request, never stored), and the methods it answers
  itself; everything else goes to the `Dispatcher`, which is Skarn and, in the tests, a fake over
  real sockets in a real calloop loop. Asynchronous requests (a screenshot, `send-keys`,
  `window-icon`, an X11 `kill-window`) are jobs answered when done.
* `actions.rs` is **the one action executor**, `Skarn::run_action`, for `[binds]`, the IPC's
  `action` and `batch`, and bindings a synthetic key fires. Its `match` over `Action` is
  exhaustive, so a new action does not compile until it has an arm. Every origin passes the same
  checks (the class the action needs; binds allow every class), and the reply names what the
  action acted on, which binds ignore.
* `host.rs` and `model.rs` answer the queries, built at the moment they are asked from the
  compositor's state (never cached): the window set is the toplevel list's, a window's id its
  identifier; the active window is settled once per turn. `window_data.rs` is what the IPC keeps
  in each window's user data (tags, the icon descriptor, the X-Resource pid).
* `publisher.rs` is the event stream: event sites only mark what may have changed
  (`IpcState::touch`), and once per turn `Skarn::ipc_event_update` builds the marked objects, the
  publisher diffs them against what subscribers were last told and fans out one batch of
  whole-object deltas closed by `done`. A topic is built only while someone follows it; a new
  subscriber gets a snapshot at the end of its turn, one consistent cut the next batch continues.
  A reader that falls behind has its deltas merged per object and its notifications queued, and
  catches up with the final state, never a removal of an object it has not seen.
* `icons.rs` gives every window an icon descriptor (where its icon comes from, for the consumer's
  own theme lookup) and renders pixel icons and `window-icon` answers to PNGs on the `skarn-icons`
  thread, in a content-addressed cache under `$XDG_RUNTIME_DIR/skarn/icons/`; the titlebars share
  its desktop index. `binds.rs` holds runtime binds, chords a connection registers for itself that
  cannot observe typing (step 6 of the key filter). `shot.rs` turns the `screenshot` method into a
  `ScreenshotRequest` and serves `pick-color` and `pick-window`.

The audit log (`skarn::ipc::audit`) records connections and privileged requests. Synthetic input
over the IPC is [its own subsystem](#synthetic-input-srcsynthetic). `docs/IPC.md` documents the
wire, every method, action and event, the classes and the limits.

## Screenshots (src/screenshot, src/ui/screenshot)

**The subsystem.** `ScreenshotState` is `Skarn::screenshot`, and every screenshot is a
`ScreenshotRequest` handled by `Skarn::screenshot`: bindings through the `screenshot` arm of
`run_action` (`screenshot_action`), the IPC's method through `src/ipc/shot.rs`. Only the
`Requester` (`Bind` or `Ipc(IpcPeer)`) decides the policy (`may_screenshot`, `[capture] clients`).
A request is checked and admitted synchronously (`admit`: one editor, one per connection, a token
bucket, the worker queue); in the same loop turn its stills are rendered (`freeze.rs`), cropped or
composed onto the export grid (`compose.rs`) and read back in 8 MiB strips, each strip's
`sync_file` watched by the event loop, so the main thread never waits on the GPU. The image then
goes to the `skarn-screenshot` worker thread (`worker.rs`, nice +5, a bounded queue): annotations
at export resolution (`annotate.rs`), a fast PNG for the clipboard first, the configured PNG
(`png.rs`), the file (`save.rs`, never replacing) or the fd, OCR (`ocr.rs`, tesseract in its own
process group) and the notification thumbnail. Its results come back on a calloop channel;
delivery calls `on_screenshot_taken` (the IPC's `screenshot-taken`) and then the requester's reply
(`ScreenshotDone::info()`, the one wire object). Each job carries a cancel flag the worker checks
between steps, and every job ends within `TIMEOUT` (60 s). `config.rs` is `[screenshot]`;
`notify.rs` builds the notifications sent through `skarn_notifier_v1`.

**Stills.** A still is an output's capture scene (`capture::scene`, the list a capture draws, so
Skarn's overlays are never in it) drawn whole into a new `Abgr8888` texture in the *still state*:
`OutputColorState::SDR` with `hdr_to_sdr` set from `[screenshot] tone_mapping` and the output's
`display_peak()`. `HdrToSdr::Rolloff` is honoured only in stills; the display, protocol captures,
thumbnails and mirrors keep `Clip` (portal D30). The roll-off's parameters travel in push
constants that were already there (`docs/HDR.md`). For the editor, `screenshot_ui_prepare` also
draws each output's *display copy* in the output's own colour state and a lossless offscreen
format (FP16 for HDR), unless the still can double as it, and sets `OutputColor::hold` so
`hdr = "auto"` waits until `screenshot_ui_closed`. Window stills come from `window_scene`, with the
frame from `decoration_frame` when asked for.

**The editor (`src/ui/screenshot/`).** `ScreenshotUi` is a `Dialog` of the modal manager
(`ModalOwner::Screenshot`), with raw pointer input and a preferred host output. It draws, per
output and front to back, its canvas (`canvas.rs`: caret, size label, handles, snap highlight, and
the border and dim as physical-pixel solids), the annotation layer (`layer.rs`: the shared
rasteriser into a texture, uploaded by dirty rectangles) and the frozen picture, both
`SkarnRenderElement::Physical` (`PhysicalTexture`, placed in physical pixels so they land 1:1 at
fractional scales); the toolbar (`toolbar.rs`) is its card. The selection (`select.rs`) is kept on
the export grid with `compose::snap_region`. Its answer (`ScreenshotOutcome::Finish { action,
selection, annotations }`) comes back through `screenshot_ui_answered`, and `finish_deliveries`
turns Done, Copy, Save or OCR into what is delivered.

**The clipboard.** A screenshot is set with `Skarn::set_compositor_clipboard`
(`CompositorSelection::Png` or `Text`), Skarn's own selection ([Selections](#selections-srcselectionrs)),
which data-control clients and the XWM read like any other.

## Headless backend and the end-to-end suite

**`skarn --headless` (`backend/headless.rs`).** The shipped binary with offscreen outputs instead
of KMS: it renders on one DRM render node and never opens libseat, udev or libinput. Every output
is a `HeadlessSink` on a `Device` of the render node without KMS, keyed by synthetic CRTC handles
(`0xE000_0001 + n`), so the frame loop, the captures and the colour bookkeeping, keyed by
`(node, crtc)`, run unchanged; a timer of one frame stands in for the vblank, and an idle output
renders nothing, as on KMS. Headless Skarn never exports the session environment
(`export_environment` is forced off), tells the portal not to restart the user's portal frontends,
and treats a config that does not parse as fatal (exit 3). Once the outputs are mapped, the
globals created, XWayland started (if configured) and the startup gate armed, one line of JSON goes
to `--ready-fd`. A headless `,hdr` output has HDR capabilities and renders PQ into an FP16 target;
`configure-output` reconfigures headless targets too. `ipc/output_settings.rs` owns bounded
output-preview leases, preserving override snapshots across timeout, disconnect and hotplug.

**The test control socket (`backend/testctl.rs`, `--test-socket PATH`).** Only headless, never on
KMS (its verbs could drive a real desktop, and the IPC's stable schema has no place for them): a
0600 Unix socket for the peer's own uid, JSON Lines, replies possibly out of order. Its verbs read
an output back (a copy with `copy_texture_async` whose `sync_file` the loop watches, then a worker
thread turns it upright and writes the PNG), count frames, wait for the outputs to go quiet, plug
and unplug outputs, and are the keyboard and the mouse: input goes through the seat functions as
`InputSource::Physical`, so test input fires bindings, reaches dialogs and the lock screen, and
counts as user activity, exactly as libinput's does.

**The suite (`e2e/`, `skarn-e2e`).** Each scenario starts a real `skarn --headless` as its own
process in private directories (`HOME`, the XDG directories, a 0700 runtime directory) with a
private `dbus-daemon`, a cleared environment and a generated config, drives it through the test
socket and the IPC, runs real clients on it (the crate's own `e2e-solid-window`, `e2e-x11-window`,
`e2e-pq-window` and `e2e-probe`, `wayland-info`, `wl-copy`, Xwayland, the Quickshell port) and
checks what they and the screen show. Nothing a session starts can reach the session the tests run
from. Scenarios are `skarn_e2e::scenario!` blocks in `e2e/tests/<area>.rs`, gated behind
`SKARN_E2E=1` so `cargo test --workspace` never starts a session; `make e2e` builds, exports the
port's committed `main` to `$(CARGO_TARGET_DIR)/e2e-qs` and runs them (`SKARN_E2E_VALIDATION=1`
under the Vulkan validation layer). A stale-binary guard refuses a `skarn` older than its sources.
`e2e/README.md` has the harness; `docs/S1-TTY-CHECKLIST.md` what only the real machine can check.

## The native panel (src/panel, src/helpers, panel-proto/, panel-helper/, auth/)

`[general] panel = true` makes Skarn draw a desktop panel itself (user guide: `docs/PANEL.md`; the kit
and the host: `docs/UI-KIT.md`; the design and its decisions: `docs/design/panel/00-contract.md`).
With it false there is no helper process, no D-Bus name, no reserved zone, no image held and no extra
bind: every hook body starts with a test of `self.panel.enabled`, and S1's behaviour is untouched.

**Processes.** Skarn owns all panel state and draws every pixel; two unprivileged helpers, started
and supervised by Skarn (`src/helpers/`, the generalisation of the portal's supervisor), do what must
not block or be trusted:

| Process | Crate | Does | Sandbox |
|---------|-------|------|---------|
| `skarn-panel-helper` | `panel-helper/` | D-Bus (notification server, tray watcher and host, dbusmenu, MPRIS, logind, desktop activation), PipeWire (own thread), the application catalogue, calculator, stats, weather over `curl`, the clipboard store, the wallpaper scan, and **every untrusted image decode** | Landlock and `no_new_privs`, applied on the first thread before any other exists |
| `skarn-auth` | `auth/` | PAM for the lock screen, the polkit agent on the system bus | non-dumpable, no core dumps, locked and zeroed secret pages, reduced environment; no `no_new_privs` (`unix_chkpwd` is setuid) |

Each has one `SOCK_SEQPACKET` socket pair to Skarn, its end inherited as an open descriptor: there is
no path to connect to, and the helpers' environment has no `WAYLAND_DISPLAY`, `DISPLAY` or
`SKARN_SOCKET`. They are found like the portal (override variable, beside Skarn, `LIBEXECDIR`), and
`--build-info` gives their 16-byte build id, which must equal Skarn's (a helper built from another
tree is refused, not restarted). `RestartPolicy` restarts a helper after 1 s, doubling to 30 s, and
gives up after five restarts in 60 s. A lock that is held never depends on either helper (starting one
does need skarn-auth to be able to unlock, else it is refused).

**The protocol** (`panel-proto/`, `skarn-panel-proto`) is postcard over the link, with descriptors:
`Snapshot`, `Upsert`, `Remove` and `Done` batches per domain (apps, tray, audio, notifications,
players, stats, weather, clipboard, power, wallpapers, prefs and each service's `Status`), typed
`Req`/`Answer`/`Failure` round trips, latest-wins controls for sliders, transient `Event`s and
`Watch` sets that switch the expensive domains (stats, weather refresh) on only while a popup shows
them. Images are premultiplied ARGB8888 in a memfd sealed against shrinking, growing and writing;
Skarn maps them read-only into the kit's `ImageStore` (a 96 MiB LRU, wallpapers apart, uploads banded
to 4 MiB a frame). Every message is bounded and validated on receipt (`Validate`, fuzzed): a
violation is a protocol error and restarts the helper. Secrets travel only from Skarn to skarn-auth,
in a `Secret` held in one `mlock`ed, `MADV_DONTDUMP` page and zeroed on drop.

**Skarn's side** is `Skarn::panel: Panel`. The link is one non-blocking calloop source with a budget
per turn; `PanelCore` (`src/panel/core/`) applies batches to the model replica, sends requests and
controls, and holds the image and clipboard glue, the skarn-auth conversations and the launcher's
spawns. S1's hooks gain three (`on_panel_config_changed`, `on_panel_service_changed`,
`on_clipboard_changed`), and `StartupGate` waits for `Portal`, `PanelNames` and `AuthAgent`, for at
most two seconds, so `[general] startup` runs once the helper owns the notification and tray names.

**Layout of `src/panel/`:**

```
mod.rs, config.rs   Panel, [panel] and its tables, PanelConfigDiff (what a reload changes)
stats.rs            the counters of the test socket's panel-stats
theme.rs            PanelTheme: [decorations] accent and panel_* keys, fonts
core/               the link, the model replica, requests and controls, images, the clipboard
                    feed, the skarn-auth glue (auth/), launching
host.rs, host/      the shell host: surfaces in bands, placement, input and focus, anchors,
                    timers, the scene (docs/UI-KIT.md section 9)
zone.rs             the bar's exclusive zone, subtracted in Skarn::work_area
component.rs        PanelUi (the one ShellSource), Component, PanelPopup, Intent, World
apply.rs, desk.rs   applying the model to the UI each turn; DeskView (windows, workspaces)
bar.rs              the bar's items and their order
workspaces.rs, tasks/, tray/, notifications/, mixer.rs, clock.rs, calendar.rs, control_centre/,
power_grid.rs, launcher/, clipboard.rs, wallpaper/, lock_screen.rs, idle.rs, polkit.rs, tooltip.rs,
strings.rs          one module per component (tasks/: grouping, hover previews, the menu, matching
                    streams and players to windows)
fixtures.rs, preview.rs, preview/, testkit.rs
                    the fixture model, the --ui-preview scenes and goldens, the in-process
                    harness (FakeHelper, FakeAuth, PanelHarness)
```

**What draws where.** The kit draws (`src/ui/kit/`); the host places kit-drawn surfaces in *bands* of
the scene: the wallpaper band (below the background layer), the bar, toasts and popups, and the
**secure band**, which holds the whole lock screen and which captures never contain (the lock branch
of the scene draws only the lock colour). The clipboard manager, the power grid and the wallpaper
picker are popups (captured); the polkit dialog is one of S1's modal dialogs (overlay: never
captured). The bar reserves its strip (its height and, floating, the gap under it) through `Skarn::work_area`; a layer-shell bar anchored to the
bottom overlaps it and both zones come out of the windows' area. The wall clock (`WallClock`,
`src/ui/kit/time.rs`) is a `timerfd` on `CLOCK_REALTIME` with `TFD_TIMER_CANCEL_ON_SET`, armed at the
next minute, or second while something visible shows seconds: an idle desktop has no timer wake-ups
and draws no frame. The hover previews and the pickers' thumbnails come from the capture engine's
views ("Mirrors and thumbnails"): 30 fps for the panel's, 15 for the pickers'.

**The native lock** is `LockPhase::Internal` in `src/lock.rs`: physical keys become
`KeyAction::LockUi`, the keyboard focus stays none, a client locker is refused unless skarn-auth has
failed, and only a PAM success in skarn-auth (`unlock_internal(generation)`) ends it. `lock_ready`
counts a presented frame that held the secure surface of this generation, which is what lets the
sleep inhibitor go. The idle timers are the panel's (`src/panel/idle.rs`, `[idle] lock_after` and
`screen_off_after`).

**Tests.** Unit tests beside the code; the helpers' crate tests on private buses (`testkit/`,
`skarn-testkit`: `PrivateBus`, `PrivatePipeWire`, a fake logind, polkit authority and agent helper,
MPRIS players, StatusNotifier items, a notification client); the in-process `PanelHarness` on the
seat harness; `--ui-preview` scenes with model, damage and golden checks (`tests/golden/panel/`);
the headless scenarios PN-0…PN-55 and K-1…K-7 (`e2e/tests/panel.rs`, `kit.rs`). The test socket's
`set-wall-clock`, `panel-layout` and `panel-stats` serve them (`docs/PANEL.md`).

## The Quickshell port

The native panel (above) replaces this shell, which remains available with `[general] panel = false`
(or beside the panel, see `docs/PANEL.md`). The desktop shell Skarn was built for in S1 is not in this
repository: it is a Quickshell configuration in a repository of its own, the user's `~/.config/quickshell/skarn`, run as `qs -c skarn` from
`[general] startup`. It is an ordinary regular client and uses only what Skarn offers every shell,
so it doubles as the proof that those interfaces suffice:

* the bar's workspace pills on ext-workspace, the taskbar on wlr-foreign-toplevel-management with
  live hover previews on hyprland-toplevel-export (handles paired with IPC windows by
  `created_seq`, then app id and title), windows, focus and icons from the IPC through
  `"$SKARN_EXE" msg --json event-stream` and one `skarn msg` process per action (Quickshell's
  `Socket` cannot pass descriptors nor reconnect);
* a lock screen on ext-session-lock (tested against a PAM file of its own in the suite), idle
  handling on ext-idle-notify, screens off through `set-output-power`, a clipboard history on
  data-control, notifications and toasts on layer surfaces, a polkit agent, and screenshots through
  Skarn's own tool;
* a control centre and an application launcher, which need nothing of Skarn beyond the IPC.

Skarn's defaults never depend on it: the port's README carries its user's own bindings as a
`config.toml` snippet merged over the defaults. The end-to-end suite tests the port as committed
(`make e2e`), never the live directory.

## Exit

The `exit` action (or SIGTERM/SIGINT/SIGHUP) sets `running = false`; the event loop exits. On the
way out Skarn tells every IPC connection `shutdown` and removes the socket (`stop_ipc`), sends the
portal SIGTERM without waiting (`stop_portal`) and puts back the session environment it found
(`restore_session_env`, half a second at most). Surfaces and devices then drop (restoring the VT),
and `main` returns 0. A crash restores nothing.

## Roadmap

S2, the native panel, is done, and so is milestone EFX (window, layer and panel rules for opacity and
blur, client-requested blur: `docs/EFFECTS.md`). Follow-ups they left: a vendored layer-shell arrange so a
client bar can stack above the native panel, panel positions other than the bottom, smooth scrolling,
compose and dead keys in the panel's text fields, a volume OSD, `first_weekday`, seccomp for the panel
helper; for the effects, blur of popups of windows and layer surfaces, rules for titlebars and borders,
and other rule effects than opacity and blur (workspace, size, position: the engine takes new fields).
Remaining from before: pinned or sticky and always-on-top windows; wheel bindings and touchpad
workspace swipes; EIS/libei and a RemoteDesktop portal; an HDR file beside the SDR screenshot;
animations; a window switcher; keyboard-driven window placement; linear-light compositing (blending
currently happens in the encoded space; only the blur is linear); multi-GPU.

### Software display brightness

`[outputs.NAME] brightness` is a final presentation multiplier in the range 0.05–1.0,
with default 1.0. It is validated by the config parser and runtime output patch parser,
reported in IPC outputs, and advertised by the `software-brightness` feature.
At 1.0 the existing scene/scanout path is unchanged. Otherwise every scene element,
including the cursor and overlays, is composed into a damage-tracked FP16 texture;
one final resolve decodes the output transfer curve, multiplies linear light and
re-encodes it. All scanout flags are cleared. The original element states still own
presentation feedback. Brightness does not change preferred image descriptions,
HDR metadata, SDR reference white or the scenes used by screenshots and recording.

The private `skarn-settings-hardware` process provides DDC/CI and laptop backlight
controls separately. It uses existing permissions, fixed VCP 10 operations with
explicit I2C buses, real current/maximum values, device tokens, stale-identity checks,
bounded subprocesses, and no idle polling. Sysfs and ddcutil fixtures exercise it
without querying the host's hardware. The protocol is in `settings/src/hardware_protocol.rs`.

The headless `--output` syntax accepts an optional fixture mode list, for example
`TEST=1024x768@60,hdr,modes=800x600@59.940;1024x768@120` (quote the argument in a shell).
The first mode stays preferred. `configure-output` and config reload allocate a replacement
`HeadlessSink` target before changing the active mode; tests exercise real offscreen resizing and
HDR format changes. A connector registry retains disabled monitors independently of their
`wl_output` lifetime. KMS and headless backends share preview preflight and rollback ownership.

`ui/identify.rs` paints temporary connector labels through the native UI kit's overlay painter.
It owns no modal session or input region. Hardware brightness lives in the settings application's
private helper; its subprocess cancellation, device permissions and debounce logic never run on
the compositor thread.

## Settings application

`settings/` builds `skarn-settings`, a normal iced 0.14 Wayland toplevel using tiny-skia, plus the
private `skarn-settings-hardware` helper. The library needs only serde/toml_edit: `schema.rs` loads
274 descriptors from `fields.toml`, `model.rs` owns draft/undo/rebase state, `document.rs` performs
surgical comment-preserving edits and guarded atomic saves, `monitors.rs` implements pure layout
geometry and `rules.rs` edits ordered effect arrays. The UI and hardware features are optional.

The compositor's `config/settings_tests.rs` independently probes actual serde fields/defaults,
checks every descriptor and panel kind, and validates the action-form seeds against the common IPC
catalogue. `settings/tests/cli_fields.rs` additionally passes Model-produced samples, enum choices,
numeric boundaries and resets to an explicitly selected real `skarn --check-config` binary.

`app.rs` adapts the model to iced tasks/subscriptions; `view.rs` composes navigation, generated
controls and the dedicated monitor/hotkey/rule editors. Slow work stays off the UI thread:
validation and bounded subprocesses, installed choices/geocoding, cancellable portal requests,
icon lookup and hardware writes. inotify and IPC subscriptions block on events instead of polling.
Icon results carry the selected theme so a stale worker cannot overwrite newer icons. Optional
startup tracing removes its frame subscription after the first frame. The only periodic task is
the active preview countdown.

A save prepares and validates a same-directory candidate, verifies the original bytes and file
identity, retains one backup, then atomically renames and fsyncs. The inotify snapshot is reconciled
after completion. External non-conflicting edits rebase; ordered-rule conflicts retain the whole
list as the resolution unit. Imports are explicit whole-document drafts; ordinary fields only
change their own TOML spans.

For live output changes, `output_editor.rs` resolves wildcard inheritance and prepares a patch;
`live.rs` owns a persistent query connection and a separate event stream. The compositor-owned
preview lease restores prior overrides on cancellation, timeout or owner failure. Keep permits a
bounded file handoff, and the exact candidate hash must reload and reach the requested state.
`chord_capture.rs` uses its own cancellable connection so intercepted physical chords never leak
into normal shortcuts. Hardware brightness uses a separate bounded JSON-lines worker with opaque
discovered handles; the compositor never waits for DDC or sysfs access.

`iced_test` simulators cover pages, forms, capture reducer/conflicts and canvas interactions.
`e2e/tests/settings.rs` covers the real compositor additions; `settings_gui.rs` drives actual iced
widgets as a client of a private headless session, verifies disk and live state, and optionally
captures guide images. `settings/bench-startup.sh` uses the same isolation for startup/RSS/idle CPU
measurements. The [user guide](SETTINGS.md), [design record](design/settings/01-design.md) and
[real-display checklist](SETTINGS-TTY-CHECKLIST.md) describe usage and physical-hardware limits.
