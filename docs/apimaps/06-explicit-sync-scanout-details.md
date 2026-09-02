# smithay 0.7.0 — Explicit synchronization + direct scanout: exact plumbing

Scope: how a `SyncPoint` produced by `Frame::finish()` reaches the KMS `IN_FENCE_FD`, how
client dma-bufs are put on planes, how acquire/release syncobj points are handled, and what a
custom Vulkan renderer (ash 0.38, NVIDIA 610.57 open kernel module, no implicit dma-buf sync)
must do to be correct. All paths are relative to the 0.7.0 checkout at
`scratchpad/smithay-0.7/`. Every signature below is copied from that source.

Table of contents
1. Fence primitives (`SyncPoint`, `Fence`, `EGLFence`, `DrmSyncPoint`)
2. Renderer-side trait surface that carries fences (`Frame`, `Renderer`, `Bind`, `ImportDma`)
3. KMS side: `PlaneState` / `PlaneConfig.fence` -> `IN_FENCE_FD` (no `OUT_FENCE_PTR`)
4. `DrmCompositor` internals: fence flow, `supports_fencing`, NVIDIA gate, `signaled_fence`
5. Direct-scanout decision logic (`element_config`, `try_assign_*`, cursor plane)
6. Swapchain / `Slot` / age / buffer lifetime
7. Wayland side: `linux-drm-syncobj-v1`, blockers, `RendererSurfaceState`, release points
8. Frame lifecycle step by step (render_frame -> queue_frame -> vblank -> frame_submitted)
9. What the Vulkan renderer must return from `Frame::finish()`
10. What the Vulkan renderer must do before sampling client dma-bufs
11. Things that break direct scanout on NVIDIA (from code + comments)
12. Trait bounds checklist for the custom renderer

---

## 1. Fence primitives

### 1.1 `Fence` trait and `SyncPoint` — `src/backend/renderer/sync/mod.rs`

```rust
// sync/mod.rs:24-37
pub trait Fence: std::fmt::Debug + Send + Sync + Downcast {
    /// Queries the state of the fence
    fn is_signaled(&self) -> bool;
    /// Blocks the current thread until the fence is signaled
    fn wait(&self) -> Result<(), Interrupted>;
    /// Returns whether this fence can be exported as a native fence fd
    fn is_exportable(&self) -> bool;
    /// Export this fence as a native fence fd
    fn export(&self) -> Option<OwnedFd>;
}
impl_downcast!(Fence);            // sync/mod.rs:38
```

All four methods are required (no defaults). `Downcast` (downcast-rs) is a supertrait so
`SyncPoint::get::<F>()` can recover the concrete type. `Interrupted` (sync/mod.rs:14) is a unit
error meaning "retry the wait".

```rust
// sync/mod.rs:41-45
#[derive(Debug, Clone)]
#[must_use = "..."]
pub struct SyncPoint { fence: Option<Arc<dyn Fence>> }

impl SyncPoint {
    pub fn signaled() -> Self                                   // :55   (fence = None)
    pub fn contains_fence(&self) -> bool                        // :62
    pub fn get<F: Fence + 'static>(&self) -> Option<&F>         // :70   downcast_ref
    pub fn is_reached(&self) -> bool                            // :77   None => true
    pub fn wait(&self) -> Result<(), Interrupted>               // :85   None => Ok
    pub fn is_exportable(&self) -> bool                         // :96   None => false
    pub fn export(&self) -> Option<OwnedFd>                     // :104  None => None
}
impl Default for SyncPoint { fn default() -> Self { Self::signaled() } }   // :47-51
impl<T: Fence + 'static> From<T> for SyncPoint { ... Arc::new(value) }     // :109-116
```

Note `export()` returns a **fresh** `OwnedFd` each call — the compositor calls it once per
commit; your `Fence::export` must be callable repeatedly (dup a cached fd, see §9).

### 1.2 GLES reference implementation: `EGLFence` — `src/backend/egl/fence.rs`, `src/backend/renderer/sync/egl.rs`

```rust
// sync/egl.rs:8-27
impl Fence for EGLFence {
    fn wait(&self) -> Result<(), Interrupted> {
        self.client_wait(None, false).map(|_| ()).map_err(|err| { ...; Interrupted })
    }
    fn is_exportable(&self) -> bool { self.is_native() }
    fn export(&self) -> Option<OwnedFd> { self.export().ok() }
    fn is_signaled(&self) -> bool { self.client_wait(Some(Duration::ZERO), false).unwrap_or(false) }
}
```

```rust
// egl/fence.rs
pub fn supports_importing(display: &EGLDisplay) -> bool            // :35  EGL_ANDROID_native_fence_sync
pub fn import(display: &EGLDisplay, native: OwnedFd) -> Result<Self, Error>   // :41  eglCreateSync(SYNC_NATIVE_FENCE_ANDROID, {SYNC_NATIVE_FENCE_FD_ANDROID, fd})
pub fn create(display: &EGLDisplay) -> Result<Self, Error>          // :93  SYNC_NATIVE_FENCE_ANDROID if supported else SYNC_FENCE (non-exportable)
pub fn is_native(&self) -> bool                                     // :117
pub fn export(&self) -> Result<OwnedFd, Error>                      // :123 eglDupNativeFenceFDANDROID -> OwnedFd::from_raw_fd (:131-137)
pub fn wait(&self, display: &EGLDisplay) -> Result<(), Error>       // :145 eglWaitSync (GPU-side wait)
pub fn client_wait(&self, timeout: Option<Duration>, flush: bool) -> Result<bool, Error>  // :160 eglClientWaitSync
```

The exported fd from `eglDupNativeFenceFDANDROID` is a Linux **sync_file** fd — exactly what
`IN_FENCE_FD` expects. That is the contract your Vulkan fence must satisfy.

### 1.3 `DrmSyncPoint` (syncobj timeline point) also implements `Fence` — `src/wayland/drm_syncobj/sync_point.rs`

```rust
// sync_point.rs:190-209
impl Fence for DrmSyncPoint {
    fn is_signaled(&self) -> bool { self.timeline.query_signalled_point().ok().is_some_and(|p| p >= self.point) }
    fn wait(&self) -> Result<(), Interrupted> { self.wait(i64::MAX).map_err(|_| Interrupted) }
    fn is_exportable(&self) -> bool { true }
    fn export(&self) -> Option<OwnedFd> { self.export_sync_file().ok() }
}
```

`export_sync_file` (sync_point.rs:154-170) = `create_syncobj(false)` +
`syncobj_timeline_transfer(timeline, tmp, point, 0)` + `syncobj_to_fd(tmp, true /*export_sync_file*/)`.
This is the kernel-side way to turn a timeline point into a sync_file — you can reuse this
pattern from Vulkan by importing that sync_file into a `VkSemaphore` (SYNC_FD handle type).

---

## 2. Renderer-side trait surface — `src/backend/renderer/mod.rs`

### 2.1 `Frame` (mod.rs:269-359)

```rust
pub trait Frame {
    type Error: Error;
    type TextureId: Texture;
    fn context_id(&self) -> ContextId<Self::TextureId>;                                        // :276
    fn clear(&mut self, color: Color32F, at: &[Rectangle<i32, Physical>]) -> Result<(), Self::Error>;  // :285
    fn draw_solid(&mut self, dst: Rectangle<i32, Physical>, damage: &[Rectangle<i32, Physical>], color: Color32F) -> Result<(), Self::Error>;  // :288
    fn render_texture_at(&mut self, texture: &Self::TextureId, pos: Point<i32, Physical>, texture_scale: i32,
        output_scale: impl Into<Scale<f64>>, src_transform: Transform, damage: &[Rectangle<i32, Physical>],
        opaque_regions: &[Rectangle<i32, Physical>], alpha: f32) -> Result<(), Self::Error> { /* default -> render_texture_from_to */ } // :299-328
    fn render_texture_from_to(&mut self, texture: &Self::TextureId, src: Rectangle<f64, BufferCoord>,
        dst: Rectangle<i32, Physical>, damage: &[Rectangle<i32, Physical>], opaque_regions: &[Rectangle<i32, Physical>],
        src_transform: Transform, alpha: f32) -> Result<(), Self::Error>;                            // :331-340
    fn transformation(&self) -> Transform;                                                      // :343
    fn wait(&mut self, sync: &sync::SyncPoint) -> Result<(), Self::Error>;                       // :346
    fn finish(self) -> Result<sync::SyncPoint, Self::Error>;                                     // :358
}
```

### 2.2 `RendererSuper` / `Renderer` (mod.rs:371-435)

```rust
pub trait RendererSuper: fmt::Debug {
    type Error: Error;
    type TextureId: Texture;
    type Framebuffer<'buffer>: Texture;
    type Frame<'frame, 'buffer>: Frame<Error = Self::Error, TextureId = Self::TextureId>
    where 'buffer: 'frame, Self: 'frame;
}
pub trait Renderer: RendererSuper {
    fn context_id(&self) -> ContextId<Self::TextureId>;                                  // :392
    fn downscale_filter(&mut self, filter: TextureFilter) -> Result<(), Self::Error>;      // :395
    fn upscale_filter(&mut self, filter: TextureFilter) -> Result<(), Self::Error>;        // :397
    fn set_debug_flags(&mut self, flags: DebugFlags);                                      // :400
    fn debug_flags(&self) -> DebugFlags;                                                   // :402
    fn render<'frame, 'buffer>(&'frame mut self, framebuffer: &'frame mut Self::Framebuffer<'buffer>,
        output_size: Size<i32, Physical>, dst_transform: Transform)
        -> Result<Self::Frame<'frame, 'buffer>, Self::Error> where 'buffer: 'frame;          // :413-420
    fn wait(&mut self, sync: &sync::SyncPoint) -> Result<(), Self::Error>;                  // :423
    fn cleanup_texture_cache(&mut self) -> Result<(), Self::Error> { Ok(()) }              // :432 (default)
}
```

### 2.3 `Bind<Target>` (mod.rs:215-229) — the compositor binds the swapchain **Dmabuf**

```rust
pub trait Bind<Target>: Renderer {
    fn bind<'a>(&mut self, target: &'a mut Target) -> Result<Self::Framebuffer<'a>, Self::Error>;   // :223
    fn supported_formats(&self) -> Option<FormatSet> { None }                                    // :226 (default)
}
```

`DrmCompositor::render_frame` requires `R: Renderer + Bind<Dmabuf>` (compositor/mod.rs:1692)
and calls `renderer.bind(&mut dmabuf)` (compositor/mod.rs:2221) on the exported dma-buf of the
swapchain slot. GLES does this by `EGLImage -> glEGLImageTargetRenderbufferStorageOES -> FBO`,
cached per `WeakDmabuf` (gles/mod.rs:1431-1510). Vulkan analog: import the dma-buf fd(s) with
`VkImportMemoryFdInfoKHR{DMA_BUF_EXT}` + `VkImageDrmFormatModifierExplicitCreateInfoEXT`
(plane offsets/strides from `Dmabuf::offsets()/strides()`, dmabuf.rs:240/245), cache by
`dmabuf.weak()`.

### 2.4 `ImportDma` / `ImportDmaWl` / `ImportAll` (mod.rs:591-717)

```rust
pub trait ImportDma: Renderer {
    fn dmabuf_formats(&self) -> FormatSet { FormatSet::default() }               // :618
    fn has_dmabuf_format(&self, format: Format) -> bool { ... }                  // :623
    fn import_dmabuf(&mut self, dmabuf: &Dmabuf, damage: Option<&[Rectangle<i32, BufferCoord>]>)
        -> Result<Self::TextureId, Self::Error>;                                 // :638-642
}
pub trait ImportDmaWl: ImportDma {
    fn import_dma_buffer(&mut self, buffer: &wl_buffer::WlBuffer, _surface: Option<&SurfaceData>,
        damage: &[Rectangle<i32, BufferCoord>]) -> Result<Self::TextureId, Self::Error>
    { let dmabuf = get_dmabuf(buffer).expect(..); self.import_dmabuf(dmabuf, Some(damage)) }   // :603-612 (default)
}
pub trait ImportAll: Renderer {
    fn import_buffer(&mut self, buffer: &wl_buffer::WlBuffer, surface: Option<&SurfaceData>,
        damage: &[Rectangle<i32, BufferCoord>]) -> Option<Result<Self::TextureId, Self::Error>>;  // :669-674
}
// blanket impls:
#[cfg(all(feature="wayland_frontend", feature="backend_egl", feature="use_system_lib"))]
impl<R: Renderer + ImportMemWl + ImportEgl + ImportDmaWl> ImportAll for R { ... }      // :680-698
#[cfg(all(feature="wayland_frontend", not(all(feature="backend_egl", feature="use_system_lib"))))]
impl<R: Renderer + ImportMemWl + ImportDmaWl> ImportAll for R { ... }                  // :700-717
```

**Caveat**: if the `use_system_lib` feature is enabled together with `backend_egl`, the blanket
`ImportAll` requires `ImportEgl` (wl_drm/EGLBufferReader) which a Vulkan renderer cannot supply.
Do not enable `use_system_lib` (it is not in `default`, Cargo.toml:88).

---

## 3. KMS side: `PlaneState`, `PlaneConfig.fence`, `IN_FENCE_FD`

### 3.1 Public plane types — `src/backend/drm/surface/mod.rs:131-158`

```rust
#[derive(Debug, Clone)]
pub struct PlaneState<'a> {
    pub handle: plane::Handle,
    pub config: Option<PlaneConfig<'a>>,      // None => plane is reset/disabled
}
#[derive(Debug, Clone)]
pub struct PlaneConfig<'a> {
    pub src: Rectangle<f64, Buffer>,
    pub dst: Rectangle<i32, Physical>,
    pub transform: Transform,
    pub alpha: f32,
    pub damage_clips: Option<drm::control::property::Value<'a>>,
    pub fb: framebuffer::Handle,
    /// Optional fence
    pub fence: Option<BorrowedFd<'a>>,        // :156-157   <-- becomes IN_FENCE_FD
}
```

`DrmSurface` API used by the compositor (surface/mod.rs):
- `pub fn test_state<'a>(&self, planes: impl IntoIterator<Item = PlaneState<'a>>, allow_modeset: bool) -> Result<(), Error>` (:373)
- `pub fn commit<'a>(&self, planes: impl IntoIterator<Item = PlaneState<'a>>, event: bool) -> Result<(), Error>` (:406)
- `pub fn page_flip<'a>(&self, planes: impl IntoIterator<Item = PlaneState<'a>>, event: bool) -> Result<(), Error>` (:428)
- `pub fn claim_plane(&self, plane: plane::Handle) -> Option<PlaneClaim>` (:450)
- `pub fn device_fd(&self) -> &DrmDeviceFd` (:191), `plane()` (:209), `plane_info() -> &PlaneInfo` (:214), `planes() -> &Planes` (:443)
- `PlaneDamageClips::from_damage(device: &DrmDeviceFd, src: Rectangle<f64, Buffer>, dst: Rectangle<i32, Physical>, damage: impl IntoIterator<Item = Rectangle<i32, Physical>>) -> io::Result<Option<Self>>` (:68) creates the `FB_DAMAGE_CLIPS` blob.

### 3.2 How `IN_FENCE_FD` is set — `src/backend/drm/surface/atomic.rs`

```rust
// atomic.rs:1259-1270 (AtomicRequest::set_plane, property-map builder)
if self.mapping.plane_prop_handle(handle, "IN_FENCE_FD").is_ok() {
    if let Some(fence) = config.fence.as_ref().map(|f| f.as_raw_fd()) {
        plane_props.insert("IN_FENCE_FD", property::Value::SignedRange(fence as i64));
    } else {
        plane_props.insert("IN_FENCE_FD", property::Value::SignedRange(-1));
    }
} else if config.fence.is_some() {
    return Err(Error::UnknownProperty { handle: handle.into(), name: "IN_FENCE_FD" });
}
```

Same logic in the second (direct `AtomicModeReq`) builder at atomic.rs:1508-1521; reset_plane
writes `IN_FENCE_FD = -1` at :1306-1308 and :1602-1604.

- **If a plane has no `IN_FENCE_FD` property but a fence was supplied, the whole atomic
  request fails with `UnknownProperty`** — for direct-scanout tests this makes the element
  fall back to rendering.
- `page_flip` uses `AtomicCommitFlags::PAGE_FLIP_EVENT | NONBLOCK` (atomic.rs:878-883); the
  kernel waits on the sync_file before flipping — there is **no CPU wait** in smithay.
- `OUT_FENCE_PTR` is **never used** anywhere in smithay 0.7 (repo grep). Buffer-release
  ordering is derived solely from the page-flip/vblank event.

### 3.3 `supports_fencing` gate — `src/backend/drm/compositor/mod.rs:1181-1204` (and :1364-1387 in `with_format`)

```rust
// `IN_FENCE_FD` makes commit fail on Nvidia driver
// https://github.com/NVIDIA/open-gpu-kernel-modules/issues/622
let is_nvidia = driver.name().to_string_lossy().to_lowercase().contains("nvidia")
    || driver.description().to_string_lossy().to_lowercase().contains("nvidia");
...
let supports_fencing = !surface.is_legacy()
    && surface.get_driver_capability(DriverCapability::SyncObj).map(|val| val != 0)...?
    && plane_has_property(&*surface, surface.plane(), "IN_FENCE_FD")?
    && !(is_nvidia && nvidia_drm_version().unwrap_or((0, 0, 0)) < (560, 35, 3));
```

`nvidia_drm_version()` (compositor/mod.rs:4405-4412) reads `/sys/module/nvidia_drm/version`.
With 610.57 the NVIDIA exclusion does not apply, so `supports_fencing == true` iff
`DRM_CAP_SYNCOBJ != 0` and the **primary** plane exposes `IN_FENCE_FD`. Note the check is only
on the primary plane; overlay/cursor planes lacking the property will fail per §3.2.

### 3.4 `signaled_fence` — compositor/mod.rs:1128-1144 (also :1313-1329)

```rust
let signaled_fence = match surface.create_syncobj(true) {          // DRM_SYNCOBJ_CREATE_SIGNALED
    Ok(signaled_syncobj) => match surface.syncobj_to_fd(signaled_syncobj, true) {  // export as sync_file
        Ok(signaled_fence) => { let _ = surface.destroy_syncobj(signaled_syncobj); Some(Arc::new(signaled_fence)) }
        ...
```

A pre-signaled sync_file kept for the compositor lifetime. Used as the `IN_FENCE_FD` for
direct-scanout client buffers that carried an explicit acquire point (§4.2). Purpose: with an
explicit `IN_FENCE_FD` present, the kernel atomic helpers skip attaching the buffer's implicit
`dma_resv` fences (`drm_gem_plane_helper_prepare_fb` returns early when `state->fence` is set)
— i.e. explicit-sync clients opt out of implicit sync, and the acquire itself was already
awaited by the blocker (§7).

---

## 4. `DrmCompositor` internals: fence flow

### 4.1 Internal plane config carries the sync — compositor/mod.rs:482-488

```rust
#[derive(Debug)]
struct PlaneConfig<B: Buffer, F: Framebuffer> {
    pub properties: PlaneProperties,        // src, dst, transform, alpha, format: DrmFormat  (:454-460)
    pub buffer: DrmScanoutBuffer<B, F>,     // { buffer: ScanoutBuffer<B>, fb: CachedDrmFramebuffer<F> } (:293-296)
    pub damage_clips: Option<PlaneDamageClips>,
    pub plane_claim: PlaneClaim,
    pub sync: Option<(SyncPoint, Option<Arc<OwnedFd>>)>,   // (renderer sync point, cached exported sync_file)
}
enum ScanoutBuffer<B: Buffer> {             // :208-212
    Wayland(crate::backend::renderer::utils::Buffer),
    Swapchain(Arc<Slot<B>>),
    Cursor(Arc<GbmBuffer>),
}
```

### 4.2 Where `sync` comes from

Primary plane (composited path), compositor/mod.rs:2224-2225 and :2308 / :2329:

```rust
let render_res = self.damage_tracker.render_output(renderer, &mut framebuffer, age, &elements, clear_color);
...
config.sync = Some((render_output_result.sync.clone(), None));
```

`RenderOutputResult.sync: SyncPoint` (damage/mod.rs:213-215) is the value returned by your
`Frame::finish()` inside `OutputDamageTracker::render_output` (damage/mod.rs:316-327).

Direct-scanout client buffer, compositor/mod.rs:3975-3978 and :225-238:

```rust
sync: element_config.buffer.buffer.acquire_point(self.signaled_fence.as_ref()),
// ...
fn acquire_point(&self, signaled_fence: Option<&Arc<OwnedFd>>) -> Option<(SyncPoint, Option<Arc<OwnedFd>>)> {
    if let Self::Wayland(buffer) = self {
        // Assume `DrmSyncobjBlocker` is used, so acquire point has already
        // been signaled. Instead of converting with `SyncPoint::from`.
        if buffer.acquire_point().is_some() {
            return Some((SyncPoint::signaled(), signaled_fence.cloned()));
        }
    }
    None
}
```

So: explicit-sync client buffer -> `IN_FENCE_FD = signaled_fence`; implicit-sync client buffer
-> `sync = None` -> `IN_FENCE_FD = -1` -> kernel relies on implicit dma_resv fences (which
**NVIDIA does not provide**; see §11).

Cursor plane: `sync: None` (compositor/mod.rs:3373) — content is CPU-written (§5.4).

### 4.3 Export at commit time — `FrameState::build_planes`, compositor/mod.rs:760-843

```rust
for (_, state) in self.planes.iter_mut().filter(|(_, state)| !state.skip) {
    if let Some(config) = state.config.as_mut() {
        // Try to extract a native fence out of the supplied sync point if any
        // If the sync point has no native fence or the surface does not support
        // fencing force a wait
        if let Some((sync, fence)) = config.sync.as_mut() {
            if supports_fencing && fence.is_none() {
                *fence = sync.export().map(Arc::new);          // :772-773
            }
        }
    }
}
... .map(move |(handle, state)| super::surface::PlaneState {
        handle: *handle,
        config: state.config.as_mut().map(|config| super::PlaneConfig {
            src, dst, alpha, transform,
            damage_clips: config.damage_clips.as_ref().map(|d| d.blob()),
            fb: *config.buffer.as_ref(),
            fence: config.sync.as_ref().and_then(|(_, fence)| fence.as_ref().map(|fence| fence.as_fd())),  // :816-819
        }),
    })
```

Despite the comment, **there is no forced `wait()` here in 0.7**: if `supports_fencing` is
false or `export()` returns `None`, `fence` stays `None` and the commit goes out with
`IN_FENCE_FD = -1` and no CPU wait. The only signal to the caller is
`RenderFrameResult::needs_sync()`:

```rust
// frame_result.rs:60-66
pub fn needs_sync(&self) -> bool {
    if let PrimaryPlaneElement::Swapchain(ref element) = self.primary_element {
        !self.supports_fencing || !element.sync.is_exportable()
    } else { false }
}
```

and the doc on `queue_frame` (compositor/mod.rs:2423-2424): "*It is your responsibility to
synchronize rendering if ... `needs_sync` returns true*". (anvil does
`element.sync.wait()` behind its `renderer_sync` feature, anvil/src/udev.rs:1641-1644.)
(`GbmBufferedSurface`, the older non-compositor path, does force `sync.wait()` in that case —
surface/gbm.rs:358-368 — but `DrmCompositor` does not.)

`build_planes` is invoked from `FrameState::test_state` (:661-689), `test_state_complete`
(:691-728), `commit` (:730-743) and `page_flip` (:745-758). The exported fd is cached in
`config.sync.1` (an `Arc<OwnedFd>`), so export happens once per plane config even though the
state is tested and then committed; the fd is kept alive inside `pending_frame` until
`frame_submitted()`.

---

## 5. Direct-scanout decision logic

### 5.1 Entry: `render_frame` element walk (compositor/mod.rs:1684-2077)

Signature (compositor/mod.rs:1684-1695):

```rust
pub fn render_frame<'a, R, E>(&mut self, renderer: &mut R, elements: &'a [E],
    clear_color: impl Into<Color32F>, frame_flags: FrameFlags)
    -> Result<RenderFrameResult<'a, A::Buffer, F::Framebuffer, E>, RenderFrameErrorType<A, F, R>>
where E: RenderElement<R>, R: Renderer + Bind<Dmabuf>, R::TextureId: Texture + 'static,
```

`FrameFlags` (compositor/mod.rs:1021-1041): `ALLOW_PRIMARY_PLANE_SCANOUT=1`,
`ALLOW_PRIMARY_PLANE_SCANOUT_ANY=2`, `ALLOW_OVERLAY_PLANE_SCANOUT=4`,
`ALLOW_CURSOR_PLANE_SCANOUT=8`, `SKIP_CURSOR_ONLY_UPDATES=16`, `ALLOW_SCANOUT=1|4|8`,
`DEFAULT=ALLOW_SCANOUT`.

Elements are iterated front-to-back; visibility is computed against accumulated opaque regions
(:1850-1977). A fully-opaque full-output element short-circuits the rest; a full-output
single-pixel buffer becomes the clear color (:1918-1963). Then for each visible element
`try_assign_element` (:2803-2895) tries, in order: primary plane (only if it is the last
remaining element and nothing else is on the primary plane, :1993-2011), cursor plane, overlay
planes. Failure pushes the element to `primary_plane_elements` for rendering.

### 5.2 `element_config` — can the buffer become a DRM FB? (compositor/mod.rs:3439-3690)

```rust
let underlying_storage = element.underlying_storage(renderer).ok_or(ExportBufferError::NoUnderlyingStorage)?;  // :3462-3464
let export_buffer = ExportBuffer::from_underlying_storage(&underlying_storage).ok_or(ExportBufferError::Unsupported)?; // :3466-3467 (Memory => None)
if !self.framebuffer_exporter.can_add_framebuffer(&export_buffer) { return Err(ExportBufferError::Unsupported); }    // :3472
...
let fb = self.framebuffer_exporter.add_framebuffer(self.surface.device_fd(), export_buffer, allow_opaque_fallback)  // :3492-3494
```

`UnderlyingStorage` (element/mod.rs:103-109): `Wayland(&Buffer)` or `Memory(&MemoryBuffer)`.
Only `Wayland` can be scanned out. `WaylandSurfaceRenderElement::underlying_storage` returns
`Some(UnderlyingStorage::Wayland(&self.buffer))` (element/surface.rs:377-379) for every buffer
type; the exporter decides.

`GbmFramebufferExporter::can_add_framebuffer` (exporter/gbm.rs:93-117, non-`use_system_lib`
branch :96-98):

```rust
ExportBuffer::Wayland(buffer) => crate::wayland::dmabuf::get_dmabuf(buffer).ok()
    .is_some_and(|buf| buf.node().is_some_and(|node| Some(node) == self.import_node)),
```

=> the wl_buffer must be a dma-buf **and** `dmabuf.node()` must equal the exporter's
`import_node` (`GbmFramebufferExporter::new(gbm, import_node: Option<DrmNode>)`,
exporter/gbm.rs:47; `None` disables client scanout entirely). `dmabuf.node()` is set by **you**
in `DmabufHandler::dmabuf_imported` via `dmabuf.set_node(node)` (dmabuf.rs:277; anvil does it at
anvil/src/udev.rs:177).

`framebuffer_from_wayland_buffer` (drm/gbm.rs:71-133) refuses `DrmModifier::Invalid`:

```rust
// From weston: ... importing a buffer to KMS requires explicit modifiers.
if dmabuf.format().modifier != DrmModifier::Invalid {
    return Ok(Some(framebuffer_from_dmabuf(drm, gbm, dmabuf, use_opaque, false)?));
}
```

`framebuffer_from_dmabuf` (drm/gbm.rs:140-186) = `dmabuf.import_to(gbm, SCANOUT)` then
`drmModeAddFB2WithModifiers` with the dmabuf's own offsets/pitches (`FbCmd2Flags::MODIFIERS`
when `bo.modifier().is_some()`, drm/gbm.rs:303-308).

Plane properties then computed (:3547-3562): `src = element.src()`, `dst = output_transform
.transform_rect_in(element_geometry, ..)`, `transform = apply_output_transform(
apply_underlying_storage_transform(element.transform(), &storage), output_transform.invert())`
(y-inverted dmabufs flip the transform, :4082-4105), `alpha = element.alpha()`,
`format = fb.format()` (fourcc+modifier of the created FB).

### 5.3 `try_assign_plane` — format check, damage clips, atomic test (compositor/mod.rs:3898-4058)

```rust
if !plane.formats.contains(&element_config.properties.format) {        // :3927
    return Err(Some(RenderingReason::FormatUnsupported));
}
```

`plane.formats: FormatSet` is built by `plane_formats` (drm/mod.rs:279-410): every fourcc from
`drmModeGetPlane` with `DrmModifier::Invalid` (:290-297) plus every (fourcc, modifier) from the
`IN_FORMATS` blob when `DRM_CAP_ADDFB2_MODIFIERS` (:299-384). So a client buffer's **exact
fourcc+modifier must appear in the plane's IN_FORMATS**.

Then (:3939-3968) damage since the element's previous commit on that plane -> `FB_DAMAGE_CLIPS`;
`sync` from `acquire_point` (:3975-3978); `skip` when no damage and same fb/properties
(:3999-4010); if properties equal the previous frame's plane config the atomic test is skipped
(:4021-4030), else `frame_state.test_state(&self.surface, self.supports_fencing, plane, state,
false)` (:4032-4038) — a `TEST_ONLY` atomic commit of the full plane set. A failing test yields
`RenderingReason::ScanoutFailed` and is remembered per (element, properties, planes snapshot)
(`failed_planes` bitmask, :3583-3672) to avoid re-testing.

Primary-plane extra rules (`try_assign_primary_plane`, :2905-2996): without
`ALLOW_PRIMARY_PLANE_SCANOUT_ANY` the element's `DrmFormat` (fourcc **and modifier**) must equal
the swapchain slot's format (:2946-2960); no underlay may be assigned (:2962-2976); the caller
additionally requires the element to be the last visible element, not overlapping an underlay,
and either the CRTC background matches the clear color (black or alpha 0) or the element spans
the whole output and is opaque (:1993-2011).

Overlay rules (`try_assign_overlay_plane`, :3695-3890): a plane with zpos below the primary is
an underlay and requires `element_is_opaque && primary_plane_has_alpha` (:3807); a non-underlay
must not overlap any element already destined for the primary plane (:3820) nor any assigned
plane at or below its zpos (:3832-3855). Planes are sorted front-to-back by zpos at construction
(:1167-1170).

`RenderElementStates` results (element/mod.rs:114-135): `ZeroCopy`, `Rendering{reason:
Some(FormatUnsupported|ScanoutFailed)|None}`, `Skipped`. `ScanoutFailed`/`FormatUnsupported`
are meant to drive a dmabuf-feedback scanout tranche (`DmabufFeedbackBuilder::add_preference_tranche`,
wayland/dmabuf/mod.rs:341, with `TrancheFlags::Scanout`).

### 5.4 Cursor plane (`try_assign_cursor_plane`, compositor/mod.rs:3005-3435)

- Requires `cursor_state` (a `GbmDevice` was passed to `DrmCompositor::new`), `element.kind() ==
  Kind::Cursor` (:3031), element size <= `cursor_size` (from `DrmDevice::cursor_size()`,
  :3041-3046), a claimable cursor plane; `SIZE_HINTS` are honoured if present (:3102-3114).
- The cursor buffer is **always compositor-allocated**: `GbmAllocator::new(gbm, GbmBufferFlags::
  CURSOR | GbmBufferFlags::WRITE)` (:1228-1230) and

```rust
cursor_state.allocator.create_buffer(cursor_plane_size.w as u32, cursor_plane_size.h as u32,
    DrmFourcc::Argb8888, &[DrmModifier::Linear])          // :3204-3210
```

  then `add_framebuffer(device_fd, ExportBuffer::Allocator(&cursor_buffer), false)` (:3218-3236).
- Content is copied on the CPU: `copy_element_to_cursor_bo` (:4178-4262) only for shm or
  `MemoryBuffer` storage with no crop/scale/transform and matching fourcc; otherwise the
  `renderer_pixman` fallback renders the element into the mapped bo using `PixmanRenderer`
  (:3260-3363). A **dma-buf cursor element cannot be copied this way** (pixman `import_buffer`
  fails for dmabuf) so it is rendered on the primary plane instead. Client dma-bufs are never
  put on the cursor plane directly.
- Your Vulkan renderer is never involved in the cursor plane; `sync: None` (:3373).
- Cursor plane format requirement on the KMS side: `ARGB8888 + LINEAR` must be in the cursor
  plane's IN_FORMATS (drm/mod.rs:385-393 only forces `Linear` into the set when the driver
  lacks `ADDFB2_MODIFIERS`).

---

## 6. Swapchain, `Slot`, age, lifetime — `src/backend/allocator/swapchain.rs`

```rust
pub const SLOT_CAP: usize = 4;                                     // :17
pub struct Swapchain<A: Allocator> { pub allocator: A, width, height, fourcc, modifiers: Vec<Modifier>, slots: [Arc<InternalSlot<A::Buffer>>; SLOT_CAP] }  // :46-56
pub struct Slot<B: Buffer>(Arc<InternalSlot<B>>);                   // :74  (Deref<Target=B>, Drop => acquired=false :128-132)
impl<B: Buffer> Slot<B> { pub fn userdata(&self) -> &UserDataMap; pub fn age(&self) -> u8 }   // :86, :91
impl<B: Buffer + AsDmabuf> AsDmabuf for Slot<B> { fn export(&self) -> Result<Dmabuf, _> /* cached in userdata */ }  // :114-126
pub fn new(allocator: A, width: u32, height: u32, fourcc: Fourcc, modifiers: Vec<Modifier>) -> Swapchain<A>   // :139
pub fn acquire(&mut self) -> Result<Option<Slot<A::Buffer>>, A::Error>   // :162  first slot with acquired==false; allocates lazily
pub fn submitted(&mut self, slot: &Slot<A::Buffer>)                     // :198  slot.age=1, others age+=1 (0 stays 0); overflow => slot cleared
pub fn resize(&mut self, width: u32, height: u32)                       // :227  drops all slots
pub fn reset_buffers(&mut self)                                         // :238
pub fn reset_buffer_ages(&mut self)                                     // :248
```

Compositor usage: `Swapchain::new(allocator, mode.w, mode.h, code, swapchain_modifiers)`
(compositor/mod.rs:1498-1504) where `swapchain_modifiers` = plane IN_FORMATS modifiers for that
fourcc intersected with `renderer_formats` modifiers (:1478-1490, :1614-1650). The DRM FB for
each slot is created once and cached in `slot.userdata()` as `CachedDrmFramebuffer` (:1743-1766).

Lifetime of a slot: acquired in `render_frame` (:1732-1736; `NoFreeSlotsError` if all 4 held),
wrapped as `ScanoutBuffer::Swapchain(Arc<Slot>)` in `next_frame`; `swapchain.submitted(slot)`
in `queue_frame` (:2451); moved `next_frame -> queued_frame -> pending_frame` (submit, :2530)
`-> current_frame` (frame_submitted, :2604-2615). The `Arc<Slot>` is released (buffer reusable)
when `current_frame` is overwritten by the *following* `frame_submitted`, i.e. one vblank after
it stopped being scanned out. `RenderFrameResult.primary_element` also holds a clone
(frame_result.rs:26-39 warns to drop it before the next render). Age passed to
`render_output(.., age, ..)` (:2225) is `slot.age()` (:2210).

There is no KMS out-fence: reuse safety of swapchain buffers depends purely on the vblank
event ordering.

---

## 7. Wayland side: syncobj protocol, blockers, `RendererSurfaceState`, release

### 7.1 `linux-drm-syncobj-v1` — `src/wayland/drm_syncobj/mod.rs`

Module doc (:1-15): "*the implementation here assumes acquire fences are already signalled
when the surface transaction is ready. Use `DrmSyncPointBlocker`. The server should only
expose the protocol if `supports_syncobj_eventfd` returns true... The release fence is
signalled when all references to a `Buffer` are dropped.*"

```rust
pub fn supports_syncobj_eventfd(device: &DrmDeviceFd) -> bool     // :69-76  (probes DRM_IOCTL_SYNCOBJ_EVENTFD with bogus handle, expects ENOENT)
pub trait DrmSyncobjHandler { fn drm_syncobj_state(&mut self) -> Option<&mut DrmSyncobjState>; }   // :79-82
#[derive(Debug, Default)]
pub struct DrmSyncobjCachedState { pub acquire_point: Option<DrmSyncPoint>, pub release_point: Option<DrmSyncPoint> }  // :92-97
impl DrmSyncobjState {
    pub fn new<D>(display: &DisplayHandle, import_device: DrmDeviceFd) -> Self       // :132
    pub fn new_with_filter<D, F>(display: &DisplayHandle, import_device: DrmDeviceFd, filter: F) -> Self  // :143
    pub fn update_device(&mut self, import_device: DrmDeviceFd)                       // :167
    pub fn into_global(self) -> GlobalId                                              // :180
}
delegate_drm_syncobj!(State);                                                          // :500
```

Commit-time validation is a pre-commit hook (`commit_hook`, :208-262): acquire without buffer,
acquire without release, release without acquire, release <= acquire on same timeline, and
**non-dmabuf buffer with sync points** are protocol errors. `Cacheable::merge_into` (:107-117)
signals the *previous* pending release point when a new pair supersedes it (buffer never
used). `destruction_hook` (:264-278) signals pending+current release points.

`DrmSyncPoint` API (sync_point.rs): `eventfd() -> io::Result<Arc<OwnedFd>>` (:117),
`signal()` (:135, `syncobj_timeline_signal`), `wait(timeout_nsec: i64)` (:144),
`export_sync_file() -> io::Result<OwnedFd>` (:154), `generate_blocker() -> io::Result<(DrmSyncPointBlocker, DrmSyncPointSource)>` (:176).
`DrmTimeline::new(device: &DrmDeviceFd, fd: OwnedFd)` (:86) imports via `fd_to_syncobj`;
`query_signalled_point()` (:95).

### 7.2 Blockers — `src/wayland/compositor/transaction.rs:54-68`, `compositor/mod.rs:552`

```rust
pub trait Blocker { fn state(&self) -> BlockerState; }
pub enum BlockerState { Pending, Released, Cancelled }
pub fn add_blocker(surface: &WlSurface, blocker: impl Blocker + Send + 'static)   // compositor/mod.rs:552
CompositorClientState::blocker_cleared<D: CompositorHandler + 'static>(&self, state: &mut D, dh: &DisplayHandle)  // :633
```

A pending blocker delays applying the committed state (and therefore
`CompositorHandler::commit` -> `on_commit_buffer_handler`) until every blocker is `Released`.
Two blocker sources exist:
- `DrmSyncPoint::generate_blocker()` -> eventfd armed with `syncobj_eventfd` (sync_point.rs:176-187, source :213-254, blocker :258-270). **Explicit sync.**
- `Dmabuf::generate_blocker(interest: Interest) -> Result<(DmabufBlocker, DmabufSource), AlreadyReady>` (dmabuf.rs:286-293) -> `poll()` on the dma-buf fds (implicit `dma_resv` fences; `DmabufSource::new` :596-645). **Implicit sync — on NVIDIA the dma-buf has no resv fences, so this returns `AlreadyReady` immediately and provides no protection.**

Reference integration is in `CompositorHandler::new_surface` in anvil
(anvil/src/shell/mod.rs:117-169): a pre-commit hook reads
`cached_state.get::<DrmSyncobjCachedState>().pending().acquire_point` and the pending
`BufferAssignment::NewBuffer` dmabuf; if an acquire point exists, `generate_blocker()` ->
`insert_source(source, |..| client_compositor_state(&client).blocker_cleared(data, &dh))` ->
`add_blocker(surface, blocker)`; otherwise fall back to `dmabuf.generate_blocker(Interest::READ)`.

### 7.3 `RendererSurfaceState` / `Buffer` — `src/backend/renderer/utils/wayland.rs`

```rust
pub struct RendererSurfaceState {                       // :40-51 (all fields pub(crate))
    buffer_dimensions: Option<Size<i32, BufferCoord>>, buffer_scale: i32, buffer_transform: Transform,
    buffer_has_alpha: Option<bool>, buffer: Option<Buffer>, damage: DamageBag<i32, BufferCoord>,
    renderer_seen: HashMap<ErasedContextId, CommitCounter>, textures: HashMap<ErasedContextId, Box<dyn Any>>,
    surface_view: Option<SurfaceView>, opaque_regions: Vec<Rectangle<i32, Logical>>,
}
struct InnerBuffer { buffer: WlBuffer, acquire_point: Option<DrmSyncPoint>, release_point: Option<DrmSyncPoint> }  // :60-66
impl Drop for InnerBuffer { fn drop(&mut self) { self.buffer.release(); if let Some(rp) = &self.release_point { rp.signal() } } }  // :68-79
pub struct Buffer { inner: Arc<InnerBuffer> }           // :83-85, Clone, Deref<Target = WlBuffer> (:120-127)
impl Buffer {
    pub fn with_implicit(buffer: WlBuffer) -> Self                                                        // :89
    pub fn with_explicit(buffer: WlBuffer, acquire_point: DrmSyncPoint, release_point: DrmSyncPoint) -> Self   // :103
    pub(crate) fn acquire_point(&self) -> Option<&DrmSyncPoint>                                          // :115  NOT public
}
```

`update_buffer` (:145-261, called from `on_commit_buffer_handler::<D>(surface)` :369-411):
- takes `DrmSyncobjCachedState::current()` and **moves** `acquire_point`/`release_point` into
  the new `InnerBuffer` (:146-149, :172-175) — after this the cached state is empty; the
  acquire point is unreachable from outside the crate (`acquire_point()` is `pub(crate)`).
- `buffer_scale`/`buffer_transform` from `SurfaceAttributes` (:165-166); `self.textures.clear()`
  on every new buffer (:180); damage converted to **buffer coordinates** and clipped to the
  buffer (:199-212); opaque regions rebuilt (:215-260).
- `import_surface(renderer, states)` (:493-533) calls
  `renderer.import_buffer(buffer, Some(states), &buffer_damage)` with
  `buffer_damage = data.damage_since(renderer_seen[ctx])` (:503-504, :515) only when no texture
  is cached for this `ContextId`. The `RendererSurfaceStateUserData` mutex is **held** during
  `import_buffer` (:500) — do not lock it from inside your import.
- Nothing in the import path consults acquire points: correctness relies on the blocker having
  delayed the commit.

Release point signalling is therefore CPU-driven at `Buffer` drop. `Buffer` clones live in:
`RendererSurfaceState.buffer` (replaced on next attach), every `WaylandSurfaceRenderElement`
(element/surface.rs:243 `data.buffer()?.clone()`), and `ScanoutBuffer::Wayland` inside the
compositor's frame states (released one vblank after the plane stops using it, §6).
**The renderer's GPU reads are not part of this accounting** — see §10.

---

## 8. Frame lifecycle, step by step (compositor/mod.rs)

1. `render_frame(renderer, elements, clear_color, flags)` (:1684)
   1. drop any un-queued `next_frame` (returns its slot to the swapchain) (:1706).
   2. `allow_partial_update = !reset_pending && !surface.commit_pending()` (:1711).
   3. `swapchain.acquire()` -> `Slot`, `slot.export()` -> `Dmabuf`, cached DRM FB (:1732-1766).
   4. build empty `FrameState`; planes used last frame get `skip=false` so they are cleared
      (:1790-1804); primary plane pre-set to the slot (`sync: None`) (:1809-1836).
   5. visibility/opaque pass and plane assignment (§5) (:1850-2077).
   6. `test_state_complete(previous, surface, supports_fencing, false, allow_partial_update)`
      (:2080-2088): one `TEST_ONLY` atomic for the whole plane set unless fully compatible with
      the previous frame; on failure every `needs_test` plane is dropped back to rendering
      (:2089-2140).
   7. if the primary plane holds the swapchain slot: `renderer.bind(&mut dmabuf)` (:2221),
      `damage_tracker.render_output(renderer, &mut framebuffer, age, &elements, clear_color)`
      (:2224) — inside, your `Renderer::render`, element `draw`s, `Frame::finish()`;
      `config.damage_clips` from render damage (:2300-2307); `config.sync = Some((result.sync, None))`
      (:2308/:2329); if no damage the plane is `skip`ped and the previous config reused (:2309-2318).
      Otherwise (direct scanout on primary) `renderer.cleanup_texture_cache()` (:2343).
   8. returns `RenderFrameResult { is_empty, states, primary_element: Swapchain{slot, sync, transform, damage} | Element(&E), overlay_elements, cursor_element }` (:2396-2404); `next_frame` stored only if not empty (:2409-2411).
2. `queue_frame(user_data)` (:2433): `swapchain.submitted(slot)` (:2451); store `QueuedFrame`;
   if no `pending_frame`, `submit()` (:2461).
3. `submit()` (:2530): `commit(.., event=true)` if `surface.commit_pending()` (mode/connector
   change) else `page_flip(.., event=true)` (:2537-2545) -> `build_planes` exports the
   `SyncPoint` to a sync_file and sets `IN_FENCE_FD` (§4.3) -> `atomic_commit(PAGE_FLIP_EVENT|
   NONBLOCK)`; on success `pending_frame = Some(...)` (:2557-2566); `EINVAL` marks the primary
   scanout element as failed for next time (:2567-2591).
4. vblank: `DrmDeviceNotifier` yields `DrmEvent::VBlank(crtc)` with `Option<EventMetadata{time, sequence}>`
   (device/mod.rs:495-508). Call `frame_submitted()` (:2604): swaps `pending_frame.frame` into
   `current_frame` (dropping the previous `current_frame` -> releases old `Slot`s, wayland
   `Buffer`s (=> `wl_buffer.release` + release point signal), cursor bos, exported fence fds,
   `PlaneClaim`s); returns `user_data`; if a `queued_frame` is waiting, `submit()` it now (:2608).
5. `commit_frame()` (:2479) is the synchronous no-event variant (modeset-style commit, no
   `frame_submitted` afterwards).

Errors: `FrameError::{EmptyFrame, NoFreeSlotsError, PrimaryPlaneClaimFailed, NoSupportedPlaneFormat, NoSupportedRendererFormat, DrmError, Allocator, AsDmabufError, FramebufferExport, NoFramebuffer}` (:4310-4348); `RenderFrameError::{PrepareFrame, RenderFrame(OutputDamageTrackerError<R::Error>)}` (:4352-4363).

---

## 9. What the Vulkan `Frame::finish()` must return

Goal: `DrmCompositor` must be able to `sync.export()` a **sync_file fd** so the atomic commit
carries `IN_FENCE_FD` and no CPU wait happens (`needs_sync() == false`). GLES does:

```rust
// gles/mod.rs:2329-2342
if self.renderer.capabilities.contains(&Capability::ExportFence) {        // GL_OES_EGL_sync present (:447-450)
    if let Ok(fence) = EGLFence::create(self.renderer.egl.display()) {   // EGL_SYNC_NATIVE_FENCE_ANDROID
        unsafe { self.renderer.gl.Flush(); }                              // fence must be submitted before export
        return Ok(SyncPoint::from(fence));
    }
}
unsafe { self.renderer.gl.Finish(); }                                     // fallback: CPU wait, signaled SyncPoint
Ok(SyncPoint::signaled())
```

Vulkan equivalent (requirements derived from the `Fence` trait + `build_planes`):

1. Create a `VkFence` with `VkExportFenceCreateInfo{ handleTypes = VK_EXTERNAL_FENCE_HANDLE_TYPE_SYNC_FD_BIT }`
   (or a binary `VkSemaphore` with `VkExportSemaphoreCreateInfo{SYNC_FD}` signalled by the
   submit). Timeline semaphores cannot be exported as SYNC_FD (only OPAQUE_FD), so use a binary
   object per submit. Check `VkExternalFenceProperties.externalFenceFeatures` has
   `EXPORTABLE` for SYNC_FD on the RTX 5090 (VK_KHR_external_fence_fd).
2. `vkQueueSubmit2` the frame's command buffers signalling it, then immediately
   `vkGetFenceFdKHR{handleType = SYNC_FD}` (SYNC_FD export requires a pending signal
   operation, and has *copy transference*: the VkFence is reset by the export — so do not rely
   on the VkFence afterwards; keep the fd).
3. Wrap in a type implementing `Fence`:
   - `is_signaled()`: `poll(fd, POLLIN, 0)` == ready (or `SYNC_IOC_FILE_INFO`).
   - `wait()`: `poll(fd, POLLIN, -1)`; map `EINTR` to `Interrupted`.
   - `is_exportable()`: `true`.
   - `export()`: `fd.try_clone().ok()` (dup) — called once per commit and also by
     `Renderer::wait` fallbacks and `blit_frame_result` (frame_result.rs:358).
   - Must be `Debug + Send + Sync + 'static`.
4. `Frame::finish(self) -> Result<SyncPoint, Error>` returns `SyncPoint::from(that_fence)`.
   If export is unavailable (no SYNC_FD support), fall back to `vkWaitForFences` and return
   `SyncPoint::signaled()` exactly like GLES's `glFinish` path — never return an
   un-exportable, un-waited fence, because `build_planes` will silently commit without a
   fence (§4.3).
5. `Renderer::wait(&mut self, sync)` / `Frame::wait` (gles/mod.rs:2108-2141 pattern): if
   `sync.get::<YourFence>()` -> add a GPU wait; else if `sync.export()` yields a sync_file ->
   import it into a `VkSemaphore` via `vkImportSemaphoreFdKHR{SYNC_FD, TEMPORARY}` and wait on
   it in the next submit; else `sync.wait()` on the CPU. These are used by
   `RenderFrameResult::blit_frame_result` (frame_result.rs:358) and `MultiRenderer`.

The compositor never reads `is_reached()`; it only calls `export()` (:773) and, for the
`needs_sync()` decision, `is_exportable()` (frame_result.rs:62).

---

## 10. What the Vulkan renderer must do before sampling a client dma-buf

1. **Acquire side is not the renderer's job in smithay 0.7**: the compositor must install
   blockers (§7.2) so the surface state (and thus `import_buffer`) is only reached after the
   acquire point signalled. `Buffer::acquire_point()` is `pub(crate)` and the cached state is
   drained at `update_buffer` (:172-175), so the renderer cannot even observe the acquire point.
   Implement the anvil pre-commit hook pattern (anvil/src/shell/mod.rs:117-169) with
   `DrmSyncPoint::generate_blocker()`; expose `DrmSyncobjState` only if
   `supports_syncobj_eventfd(&device_fd)` (drm_syncobj/mod.rs:9-11, :69-76). `import_device`
   should be the same `DrmDeviceFd` as the render node/KMS device you scan out on (anvil
   passes `drm_output_manager.device().device_fd().clone()`, anvil/src/udev.rs:478-484).
2. If you want to avoid the CPU round-trip (eventfd wake -> commit -> render) you could
   instead call `acquire_point.export_sync_file()` in your own pre-commit hook and import it
   into a VkSemaphore (SYNC_FD) waited by the frame's submit; but then you must still not apply
   the surface state early for *non-render* consumers (direct scanout uses `signaled_fence`,
   §4.2, i.e. assumes the acquire already happened). The blocker approach is the only one
   consistent with `ScanoutBuffer::acquire_point`'s assumption (:229-233).
3. Implicit-sync clients (no syncobj surface) on NVIDIA: `Dmabuf::generate_blocker` will report
   `AlreadyReady` because no `dma_resv` fences exist; there is nothing to wait on. This is
   inherent to NVIDIA; require/prefer explicit sync (NVIDIA userspace >= 555 uses
   linux-drm-syncobj-v1 when advertised).
4. **Release side**: the release point is signalled from the CPU when the last `Buffer` clone
   drops (§7.3), independent of your GPU reads. To be correct, keep the `Vec<E>` of render
   elements (each holds a `Buffer` clone) alive until the frame that sampled them has completed
   on the GPU. The simplest correct policy: store the elements alongside the frame `user_data`
   passed to `queue_frame` and drop them in the `frame_submitted()` handler — by then the KMS
   commit has waited on your render fence, so the GPU reads are done. Do not drop elements
   right after `render_frame` returns. (`RenderFrameResult<'a,..>` borrows `elements` for `'a`
   so they must at least outlive the result.)
5. `import_dmabuf` (§2.4) must handle NVIDIA block-linear modifiers via
   `VK_EXT_image_drm_format_modifier` (`VkImageDrmFormatModifierExplicitCreateInfoEXT` with the
   client's per-plane offset/pitch), `VkImportMemoryFdInfoKHR{DMA_BUF_EXT}` and honour
   `dmabuf.y_inverted()` (`DmabufFlags::Y_INVERT`; the compositor flips the plane transform for
   scanout at :4082-4105 — the renderer must flip when sampling). Cache textures per
   `dmabuf.weak()` like `GlesRenderer::dmabuf_cache` (gles/mod.rs:1180-1210). Advertise
   `dmabuf_formats()` from `vkGetPhysicalDeviceFormatProperties2` +
   `VkDrmFormatModifierPropertiesListEXT` (SAMPLED usage), and separately pass render-capable
   (COLOR_ATTACHMENT) `(fourcc, modifier)` pairs as `renderer_formats` to
   `DrmCompositor::new` (:1124, docs :1109-1110) — that intersection picks the swapchain
   modifiers (§6). smithay's own `VulkanAllocator` (allocator/vulkan/mod.rs:125-345,
   `required_extensions` :161, `is_format_supported(DrmFormat, ImageUsageFlags)` :278,
   `VulkanImage: AsDmabuf` :425) is a reference for the allocation/export half.
6. `DmabufHandler::dmabuf_imported(&mut self, global, dmabuf: Dmabuf, notifier: ImportNotifier)`
   (wayland/dmabuf/mod.rs:1002): import into the renderer, call `dmabuf.set_node(render_node)`
   so `GbmFramebufferExporter::can_add_framebuffer` accepts it for scanout (exporter/gbm.rs:96-98),
   then `notifier.successful::<State>()` / `notifier.failed()` (:881, :957).

---

## 11. Things that break direct scanout on NVIDIA (from code and comments)

| # | Failure | Where |
|---|---------|-------|
| 1 | `nvidia_drm` < 560.35.3 => `supports_fencing=false` (IN_FENCE_FD commits failed, NVIDIA issue #622). With 610.57 this does not apply, but `DRM_CAP_SYNCOBJ` and primary-plane `IN_FENCE_FD` must still be present. | compositor/mod.rs:1181-1204 |
| 2 | `supports_fencing=false` or a non-exportable `SyncPoint` => commit without `IN_FENCE_FD` and **no CPU wait**; on NVIDIA there is no implicit sync, so the primary plane shows an unfinished render. Only `needs_sync()` warns. | compositor/mod.rs:768-776, frame_result.rs:60-66 |
| 3 | Any plane (overlay/cursor) lacking `IN_FENCE_FD` while a fence is passed => `Error::UnknownProperty` => test fails => element rendered. `supports_fencing` only checks the primary plane. | atomic.rs:1265-1270, :1516-1521 |
| 4 | Client dma-buf with `DrmModifier::Invalid` (implicit modifier) is never turned into an FB ("importing a buffer to KMS requires explicit modifiers"). NVIDIA clients must allocate with explicit modifiers (block-linear or LINEAR); advertise them in dmabuf feedback. | drm/gbm.rs:79-90 |
| 5 | Element `DrmFormat` (fourcc **+ modifier**) not in the target plane's IN_FORMATS => `FormatUnsupported`. NVIDIA planes list LINEAR plus their block-linear modifiers; a client buffer with a modifier not exposed for that plane (e.g. renderer-only compression) is rejected. | compositor/mod.rs:3927-3936, drm/mod.rs:279-410 |
| 6 | Primary-plane scanout requires the client's `DrmFormat` to equal the swapchain slot's fourcc+modifier unless `ALLOW_PRIMARY_PLANE_SCANOUT_ANY`. If your swapchain uses a block-linear modifier and the client uses LINEAR (or vice versa), no primary scanout. | compositor/mod.rs:2946-2960 |
| 7 | `dmabuf.node()` must equal the exporter's `import_node` (set `dmabuf.set_node` at import; pass the correct `DrmNode` to `GbmFramebufferExporter::new`); `import_node = None` disables client scanout entirely. | exporter/gbm.rs:46-54, :96-98 |
| 8 | Swapchain modifier negotiation: plane IN_FORMATS ∩ `renderer_formats`; if empty => `NoSupportedPlaneFormat`; if only `Invalid` on one side and `Linear` on the other, smithay forces `Invalid` (implicit) which NVIDIA GBM may allocate block-linear and KMS then cannot describe. Pass explicit modifiers from Vulkan. | compositor/mod.rs:1614-1650 |
| 9 | `DrmOutputManager` falls back to `[DrmModifier::Invalid]` on bandwidth failures when enabling extra CRTCs; call `try_to_restore_modifiers` afterwards. | output.rs:243-262, :326-345, :449 |
| 10 | Cursor plane needs `ARGB8888 + LINEAR` in its IN_FORMATS, a `GbmDevice` passed to `DrmCompositor::new`, elements marked `Kind::Cursor`, size <= `cursor_size`, and shm/`MemoryBuffer` (or pixman-renderable) content; dma-buf cursors fall back to the primary plane. | compositor/mod.rs:3031-3046, :3204-3215, :4178-4262 |
| 11 | Implicit-sync clients: `Dmabuf::generate_blocker` polls `dma_resv` fences; NVIDIA attaches none => no gating => possible tearing/garbage. Advertise `wp_linux_drm_syncobj_manager_v1`. | dmabuf.rs:596-645 |
| 12 | Release points are CPU-signalled at `Buffer` drop, not tied to GPU completion; drop elements only after the frame's vblank. | utils/wayland.rs:68-79 |
| 13 | Legacy (non-atomic) surface: cursor/overlay planes cleared, no scanout at all. | compositor/mod.rs:1163-1167 |
| 14 | `use_system_lib` + `backend_egl` features change the `ImportAll` blanket impl to require `ImportEgl`. | renderer/mod.rs:676-698 |

Other NVIDIA notes in the tree: EGL `QueryDmaBufModifiersEXT` returns `EGL_BAD_PARAMETER` for
some formats on "NVIDIA proprietary since 520" and is ignored (egl/display.rs:918-935) —
irrelevant to Vulkan but explains why the GL path treats such formats as implicit-only.

---

## 12. Trait bounds checklist for the custom renderer `R`

- `DrmCompositor::render_frame`: `R: Renderer + Bind<Dmabuf>`, `R::TextureId: Texture + 'static`, `E: RenderElement<R>` (compositor/mod.rs:1690-1694).
- `OutputDamageTracker::render_output`: `R: Renderer`, `R::TextureId: Texture`, `E: RenderElement<R>` (damage/mod.rs:324-327).
- `WaylandSurfaceRenderElement<R>`: `RenderElement<R>` impl needs `R: Renderer + ImportAll`, `R::TextureId: Texture + 'static` (element/surface.rs:371-374); `from_surface` additionally `R::TextureId: Clone + 'static` (:203) and calls `import_surface` (`R: Renderer + ImportAll`, utils/wayland.rs:493-497).
- `ImportAll` via blanket impl: implement `ImportMemWl` (`ImportMem` + shm) and `ImportDmaWl` (`ImportDma`); do **not** enable `use_system_lib`.
- `RenderFrameResult::blit_frame_result`: `R: Renderer + Bind<Dmabuf> + Blit` (frame_result.rs:277) — optional (screencopy).
- `DrmCompositor` type params: `A: Allocator` with `A::Buffer: AsDmabuf`, `F: ExportFramebuffer<A::Buffer>` (typically `GbmAllocator<DrmDeviceFd>` + `GbmFramebufferExporter<DrmDeviceFd>`; `VulkanAllocator` also satisfies `A` and its images export as dma-bufs with explicit modifiers), `U` user data, `G: AsFd + Clone` for the cursor `GbmDevice` (compositor/mod.rs:1046-1096).
- The `Fence` you return: `Debug + Send + Sync + Downcast` with `is_signaled/wait/is_exportable/export` (sync/mod.rs:24-37).

---

## Critic corrections and additions

Method: every signature/line reference in §1-§12 was re-read against
`scratchpad/smithay-0.7/` (Cargo.toml `version = "0.7.0"`) with `grep -n`/`sed -n`. Nothing in the
report is from another smithay version; the errors below are small line-offset / precision issues.
Omissions are items the assignment explicitly asked for that the report left implicit.

### A. Errors (corrected)

| # | Section | Report said | Correct (file:line) |
|---|---------|-------------|---------------------|
| E1 | §3.2 | `page_flip` flags at atomic.rs:878-883 | `AtomicCommitFlags::PAGE_FLIP_EVENT \| NONBLOCK` (event) / `NONBLOCK` (no event) is at **atomic.rs:886-891**; `page_flip` itself starts at :856 and builds the request via `AtomicRequest::build_request(&prop_mapping, crtc, None, vrr, [], [], &planes)` (:870-878). Behaviour as described. |
| E2 | §5.4 / §11 #10 | cursor `create_buffer(.., Argb8888, &[Linear])` at :3204-3210 | **compositor/mod.rs:3206-3211**; `add_framebuffer(device_fd, ExportBuffer::Allocator(&cursor_buffer), false)` at :3219-3223. |
| E3 | §5.4 | "drm/mod.rs:385-393 only forces `Linear` into the set when the driver lacks `ADDFB2_MODIFIERS`" | Precisely: **drm/mod.rs:385-393** is the `else if plane_type(dev, plane)? == PlaneType::Cursor` branch of `if let Ok(1) = dev.get_driver_capability(DriverCapability::AddFB2Modifiers)` (:299). It adds `(fourcc, Linear)` for every fourcc **only for cursor-type planes and only when the driver has no modifier support**. nvidia-drm advertises `ADDFB2_MODIFIERS`, so on NVIDIA the cursor plane's `FormatSet` is exactly its `IN_FORMATS` blob (plus `(fourcc, Invalid)` for each legacy fourcc, :290-297). Consequence: `ARGB8888 + LINEAR` must literally be listed in the cursor plane's `IN_FORMATS`, otherwise `try_assign_plane` rejects the compositor-allocated cursor bo with `FormatUnsupported` (:3927). |
| E4 | §5.4 | pixman fallback always present | There are two `cfg` branches: **compositor/mod.rs:3244-3255** (`#[cfg(not(feature = "renderer_pixman"))]`): if `copy_element_to_cursor_bo` fails the cursor plane is simply not used (`return None` → element rendered on primary). **:3257-3363** (`#[cfg(feature = "renderer_pixman")]`): falls back to `PixmanRenderer`. `renderer_pixman` is in `default` (Cargo.toml:88). |
| E5 | §6 | swapchain `Slot` "released one vblank after it stopped being scanned out" | Released **at** the vblank that confirms the *next* frame: `frame_submitted()` (compositor/mod.rs:2605-2606) does `std::mem::swap(&mut frame, &mut self.current_frame)` and the old `current_frame` (holding the `Arc<Slot>` of frame N-1) is dropped at the end of that `if let`, i.e. exactly when frame N is reported on screen and N-1 stopped being scanned out — not one vblank later. `Slot::drop` only flips `acquired=false` (swapchain.rs:128-132); the last `Arc<Slot>` may instead be the one inside `RenderFrameResult.primary_element` (`PrimarySwapchainElement { pub(super) slot: DrmScanoutBuffer<B,F>, pub sync, pub transform, pub damage }`, frame_result.rs:431-441). |
| E6 | §7.3 | `WaylandSurfaceRenderElement` clones the buffer at element/surface.rs:243 | `let buffer = data.buffer()?.clone();` is at **element/surface.rs:235** (inside `from_surface`, :194-260). Struct bounds `R: Renderer + ImportAll, R::TextureId: Clone + 'static` at :99-100. |
| E7 | §10.5 | `VulkanImage: AsDmabuf` at :425 | **allocator/vulkan/mod.rs:427**; `VulkanAllocator::new(phd: &PhysicalDevice, default_usage: ImageUsageFlags) -> Result<VulkanAllocator, Error>` :196; `impl Allocator for VulkanAllocator` :353; `required_extensions(phd) -> Vec<&'static CStr>` :161 and `is_format_supported(&self, format: DrmFormat, usage: ImageUsageFlags) -> bool` :278 verified. |
| E8 | §11 #8 | "if only `Invalid` on one side and `Linear` on the other, smithay forces `Invalid`" | Exact condition (compositor/mod.rs:1637-1646): `plane_formats.len() == 1 && plane_formats[0].modifier == Invalid && renderer_formats.all(!= Invalid) && renderer_formats.any(== Linear)` **or** the mirror case (`renderer_formats.len() == 1 && == Invalid && plane_formats.all(!= Invalid) && plane_formats.any(== Linear)`). Otherwise the swapchain modifier list is the plain intersection (:1650-1655). |

### B. Omissions (filled in from source)

**O1. `allocator/dmabuf.rs` sync helpers — exact names (assignment asked for `DmabufSyncFlags`, `sync_plane`, `import_sync_file`, `export_sync_file`).**
Only the CPU-access sync ioctl exists in 0.7:

```rust
// dmabuf.rs:332-341
pub fn sync_plane(&self, idx: usize, flags: DmabufSyncFlags) -> Result<(), DmabufSyncFailed>
// dmabuf.rs:395-408
pub struct DmabufSyncFlags: std::ffi::c_ulonglong {
    const READ  = 1 << 0;
    const WRITE = 2 << 0;
    const START = 0 << 2;
    const END   = 1 << 2;
}
// dmabuf.rs:299 map_plane(&self, idx: usize, mode: DmabufMappingMode) -> Result<DmabufMapping, DmabufMappingFailed>
```

This is `DMA_BUF_IOCTL_SYNC` (opcode `b'b', 0`, :418) and is for `map_plane` CPU access, **not** a GPU fence. **There is no `Dmabuf::import_sync_file` / `export_sync_file` (no `DMA_BUF_IOCTL_IMPORT_SYNC_FILE` / `EXPORT_SYNC_FILE` wrapper) anywhere in smithay 0.7** — `grep -rn sync_file src/` only hits `wayland/drm_syncobj`. The only sync_file producers in the tree are `EGLFence::export` (egl/fence.rs:123), `DrmSyncPoint::export_sync_file` (sync_point.rs:154) and the compositor's `syncobj_to_fd(handle, true)` (compositor/mod.rs:1129, :1314). A Vulkan renderer that wants to bridge implicit-sync dma-bufs must call the dma-buf ioctls itself (rustix/nix), or rely on `Dmabuf::generate_blocker` (poll-based, :286-293).

**O2. `DrmDevice` API named in the assignment.** `DrmDevice` has **no** `supports_syncobj_eventfd`; the probe is the free function `smithay::wayland::drm_syncobj::supports_syncobj_eventfd(device: &DrmDeviceFd) -> bool` (drm_syncobj/mod.rs:69-76, calls `drm_ffi::syncobj::eventfd` with handle 0 and expects `ErrorKind::NotFound`). Verified on `DrmDevice` (device/mod.rs): `pub fn is_atomic(&self) -> bool` :266, `pub fn cursor_size(&self) -> Size<u32, Buffer>` :295, `pub fn device_fd(&self) -> &DrmDeviceFd` :409, `pub enum DrmEvent { VBlank(crtc::Handle), Error(Error) }` :495-500, `pub struct EventMetadata { time, sequence }` :504. `DrmDeviceFd` gets `create_syncobj / syncobj_to_fd / destroy_syncobj / syncobj_timeline_*` from the `drm::control::Device` impl (drm-rs), which is what `DrmSyncPoint` and `signaled_fence` use.

**O3. `DrmSyncobjState` generic bounds (§7.1 gave none).**

```rust
// drm_syncobj/mod.rs:132-141
pub fn new<D>(display: &DisplayHandle, import_device: DrmDeviceFd) -> Self
where D: GlobalDispatch<WpLinuxDrmSyncobjManagerV1, DrmSyncobjGlobalData>, D: 'static
// :143-162
pub fn new_with_filter<D, F>(display: &DisplayHandle, import_device: DrmDeviceFd, filter: F) -> Self
where D: GlobalDispatch<..>, D: 'static, F: for<'c> Fn(&'c Client) -> bool + Send + Sync + 'static
// :79-82
pub trait DrmSyncobjHandler { fn drm_syncobj_state(&mut self) -> Option<&mut DrmSyncobjState>; }
```

Returning `None` from `drm_syncobj_state` (or calling `into_global`, :180-185) makes every subsequent timeline import a protocol error. `import_device` is used both to `fd_to_syncobj` the client timelines (`DrmTimeline::new`, sync_point.rs:86) and for `syncobj_eventfd` / `syncobj_timeline_signal` — so it must be a node with `DRM_CAP_SYNCOBJ(_TIMELINE)`; the KMS primary node (as anvil does) or the render node both work.

**O4. `ExportFramebuffer` trait and `ExportBuffer` (used throughout §5 but never shown).**

```rust
// exporter/mod.rs:23-28
pub enum ExportBuffer<'a, B: Buffer> { Wayland(&'a WlBuffer), Allocator(&'a B) }
pub fn from_underlying_storage(storage: &'a UnderlyingStorage<'_>) -> Option<Self>   // :34  (Memory => None)
// exporter/mod.rs:44-64
pub trait ExportFramebuffer<B: Buffer> {
    type Framebuffer: Framebuffer;
    type Error: std::error::Error;
    fn add_framebuffer(&self, drm: &DrmDeviceFd, buffer: ExportBuffer<'_, B>, use_opaque: bool)
        -> Result<Option<Self::Framebuffer>, Self::Error>;
    fn can_add_framebuffer(&self, buffer: &ExportBuffer<'_, B>) -> bool;
}
```

`GbmFramebufferExporter<A>` implements it (exporter/gbm.rs:62-118); the swapchain path calls it with `ExportBuffer::Allocator(&slot)` and `use_opaque = primary_is_opaque` (compositor/mod.rs:1749-1756).

**O5. NVIDIA note missed by the repo grep: anvil disables overlay planes on NVIDIA.**
anvil/src/udev.rs:986-994:

```rust
// Using an overlay plane on a nvidia card breaks
if driver.name().to_string_lossy().to_lowercase().contains("nvidia")
    || driver.description().to_string_lossy().to_lowercase().contains("nvidia")
{
    planes.overlay = vec![];
}
```

This is passed as `planes: Some(planes)` to `DrmOutputManager::initialize_output` → `DrmCompositor::new` (compositor/mod.rs:1158-1161: `None => surface.planes().clone()`). Add as **§11 #15**: smithay's own reference compositor considers overlay-plane scanout broken on NVIDIA and keeps only primary + cursor. The other two `nvidia` hits (egl/display.rs:923 `QueryDmaBufModifiersEXT` EGL_BAD_PARAMETER; winit/mod.rs:283 back-buffer latch order) are GL/winit-only and irrelevant to the Vulkan/KMS path.

**O6. Same-`wl_buffer` re-commit edge case for release points (§7.3 / §10.4).**
`RendererSurfaceState::update_buffer` (utils/wayland.rs:168-178) only builds a new `InnerBuffer` — and only then `take()`s `acquire_point`/`release_point` out of `DrmSyncobjCachedState::current()` — when `!self.buffer.as_ref().is_some_and(|b| b == buffer)`. If a client re-attaches the **same** `wl_buffer` with fresh timeline points, the compositor keeps the old `Buffer` (old release point) and the new points remain in the cached current state; the new release point is then signalled only by the next `Cacheable::merge_into` that carries a new pair (drm_syncobj/mod.rs:107-117) or by `destruction_hook` (:264-278). Nothing to do in the renderer, but do not assume "one release point per commit" when reasoning about client stalls.

**O7. Minor API gaps.** `Swapchain::format(&self) -> Fourcc` (swapchain.rs:258) and `modifiers(&self) -> &[Modifier]` (:263) — `DrmCompositor::format()` / `modifiers()` forward to these (used by `DrmOutputManager::try_to_restore_modifiers`, output.rs:449-480). `FrameState::test_state` (compositor/mod.rs:661-689) restores the backed-up plane config on failure and clears `needs_test` on all planes on success. `Kind::Cursor` / `Kind::Unspecified` at element/mod.rs:330-339. `GlesFrame::wait` just forwards to `GlesRenderer::wait` (gles/mod.rs:2297-2299), so implementing `Frame::wait` as a delegate to `Renderer::wait` is the expected shape.

**O8. Implicit-sync claims are inference, not smithay code.** The statements "NVIDIA attaches no `dma_resv` fences so `DmabufSource::new` returns `AlreadyReady`" (§7.2, §10.3, §11 #11) follow from `DmabufSource::new`'s zero-timeout `poll()` pre-check (dmabuf.rs:596-645) plus the assignment's premise about NVIDIA; there is no smithay comment saying so. The only NVIDIA-specific comments in the tree are compositor/mod.rs:1181-1182/:1364-1365 (`IN_FENCE_FD` commit failure, issue #622, version gate `(560,35,3)`), anvil/src/udev.rs:986, egl/display.rs:923 and winit/mod.rs:283.

### C. Verified OK (checked line-by-line against 0.7.0 source)

- `Fence` trait sync/mod.rs:24-37 (`is_signaled`, `wait -> Result<(), Interrupted>`, `is_exportable`, `export -> Option<OwnedFd>`; supertraits `Debug + Send + Sync + Downcast`; `impl_downcast!` :38). `SyncPoint` :41-45 and methods `signaled` :55, `contains_fence` :62, `get` :70, `is_reached` :77, `wait` :85, `is_exportable` :96, `export` :104, `From<T: Fence + 'static>` :109-116, `Default` :47-51.
- `impl Fence for EGLFence` sync/egl.rs:8-27; egl/fence.rs `supports_importing` :35, `import` :41, `create` :93, `is_native` :117, `export` :123 (`OwnedFd::from_raw_fd` :137), `wait(display)` :145, `client_wait(timeout, flush)` :160.
- `impl Fence for DrmSyncPoint` sync_point.rs:190-209; `export_sync_file` :154-170 (`create_syncobj(false)` + `syncobj_timeline_transfer(ctx.syncobj, tmp, point, 0)` + `syncobj_to_fd(tmp, true)`); `eventfd` :117, `signal` :135, `wait(timeout_nsec: i64)` :144, `generate_blocker` :176-187; `DrmTimeline::new(device, fd)` :86, `query_signalled_point` :95. `DrmSyncPoint { pub(super) timeline, pub(super) point }` :110-113.
- `Frame` renderer/mod.rs:269-358 (`context_id` :276, `clear` :285, `draw_solid` :288, `render_texture_at` :299 default impl, `render_texture_from_to` :331, `transformation` :343, `wait` :346, `finish(self) -> Result<SyncPoint, Error>` :358). `RendererSuper` :371, `Renderer` :388-434 (`render` :413-420, `wait` :423, `cleanup_texture_cache` default :432). `Bind<Target>` :215-229. `ImportDmaWl` :591 (`import_dma_buffer` default :603), `ImportDma` :616 (`dmabuf_formats` :618, `has_dmabuf_format` :623, `import_dmabuf` :638), `ImportAll` :650 (`import_buffer` :669), blanket impls :683 (`+ ImportEgl`, cfg `backend_egl && use_system_lib`) and :704. `use_system_lib` absent from `default` (Cargo.toml:88, defined :107).
- `PlaneState<'a>` / `PlaneConfig<'a>` surface/mod.rs:131-157 incl. `pub fence: Option<BorrowedFd<'a>>` :157; `PlaneDamageClips::from_damage` :68; `device_fd` :191, `is_legacy` :199, `plane` :209, `plane_info` :214, `commit_pending` :361, `test_state(planes, allow_modeset)` :373, `commit(planes, event)` :406, `page_flip(planes, event)` :428, `planes` :443, `claim_plane` :450.
- atomic.rs `IN_FENCE_FD` handling :1259-1270 (property-map builder), :1306-1307 (reset), :1508-1521 and :1602-1604 (`AtomicModeReq` builder); `UnknownProperty` when fence given but property missing. `grep -rn OUT_FENCE src/` → no hits.
- compositor/mod.rs: `signaled_fence` :1128-1144 (`create_syncobj(true)` → `syncobj_to_fd(.., true)` → destroy); legacy clears cursor/overlay :1163-1167; zpos sort :1170-1172; `is_nvidia` :1183-1188; `supports_fencing` :1192-1204 (`!is_legacy && DRM_CAP_SYNCOBJ != 0 && plane_has_property(primary, "IN_FENCE_FD") && !(is_nvidia && nvidia_drm_version() < (560,35,3))`); duplicate in `with_format` :1364-1387; `nvidia_drm_version` :4405-4412 reads `/sys/module/nvidia_drm/version`. `ScanoutBuffer` :208-212; `acquire_point` :225-238 (explicit-sync buffer → `(SyncPoint::signaled(), signaled_fence.cloned())`, comment "Assume `DrmSyncobjBlocker` is used"). Internal `PlaneConfig { properties, buffer, damage_clips, plane_claim, sync: Option<(SyncPoint, Option<Arc<OwnedFd>>)> }` :482-488. `build_planes` :760-843: export at :772-773 only if `supports_fencing && fence.is_none()`, **no `wait()` despite the comment**, fence mapped at :816-819. `FrameFlags` :1021-1041 with the stated bit values. `DrmCompositor` struct :1046-1070 (`supports_fencing` :1061, `signaled_fence` :1063). `new(...)` :1117-1127 with the stated parameter list and doc :1105-1114. `render_frame` :1684-1695 bounds `E: RenderElement<R>, R: Renderer + Bind<Dmabuf>, R::TextureId: Texture + 'static`; next_frame drop :1706; `allow_partial_update` :1711; swapchain acquire/export/cached FB :1728-1766; plane reset :1790-1804; primary pre-set with `sync: None` :1809-1836; primary-plane eligibility :1993-2011; `test_state_complete` :2081-2088; `renderer.bind(&mut dmabuf)` :2221 and `render_output(.., age, ..)` :2224-2225; `config.sync = Some((render_output_result.sync.clone(), None))` :2308 and :2329; `cleanup_texture_cache` on direct scanout :2343; result struct :2396-2404; `next_frame` stored only if non-empty :2409-2411. `queue_frame` :2433 (doc :2423-2424 about `needs_sync`), `swapchain.submitted` :2451, `submit()` if no pending :2461; `commit_frame` :2479-2510 (`commit(.., false, false)`, clears queued/pending); `submit` :2530-2546 (`commit_pending()` → `commit` else `page_flip`, both `event=true`); `handle_flip` :2548-2597 (`pending_frame` set on Ok; `EINVAL` marks `failed_planes.primary`); `frame_submitted` :2604-2615. `try_assign_primary_plane` format equality :2946-2960 and underlay check :2962-2976; `try_assign_overlay_plane` underlay/opaque :3805-3812, primary overlap :3817-3822, plane-underneath overlap :3824-3848; `try_assign_cursor_plane` :3005 (`cursor_state` :3025, `Kind::Cursor` :3031, size :3041-3046, `size_hints` :3102-3114, `sync: None` :3373); `element_config` :3439 (`underlying_storage` :3462-3464, `from_underlying_storage` :3466-3467, `can_add_framebuffer` :3469-3471, properties :3547-3562 with `format: fb.format()`); `try_assign_plane` :3898 (`plane.formats.contains` :3927 → `FormatUnsupported`, `acquire_point` :3975-3978, `skip` :3996-4006, compatible → skip test :4021-4030, else `test_state(.., supports_fencing, ..)` :4031-4038); `apply_underlying_storage_transform` :4082-4105 (y-inverted flips); `find_supported_format` modifier negotiation :1610-1655 and `Swapchain::new` :1498-1504; `copy_element_to_cursor_bo` :4178; `FrameError` :4310-4348 (all listed variants present), `RenderFrameError` :4352-4363.
- frame_result.rs: `RenderFrameResult` :40-56 (fields `is_empty, states, primary_element, overlay_elements, cursor_element`, `pub(super) supports_fencing`), doc warning :26-39, `needs_sync` :60-66, `blit_frame_result` :266-277 (`R: Renderer + Bind<Dmabuf> + Blit`), `renderer.wait(&sync)` :358, `PrimarySwapchainElement` :431-441.
- damage/mod.rs `RenderOutputResult { sync, damage, states }` :213-219; `render_output(renderer, framebuffer, age, elements, clear_color)` :316-327 bounds `E: RenderElement<R>, R: Renderer, R::TextureId: Texture`; `sync` is `frame.finish()` :441-446.
- surface/gbm.rs:358-368 (`GbmBufferedSurface` **does** `sync.wait()` when not fenceable — contrast with `DrmCompositor`).
- swapchain.rs `SLOT_CAP = 4` :17, `Swapchain` :46, `Slot` :74, `userdata` :86, `age` :91, `Deref` :107, `AsDmabuf` (cached in userdata) :114-126, `Drop` :128-132, `new` :139, `acquire` :162, `submitted` :198 (age=1 / +1 / overflow clears), `resize` :227, `reset_buffers` :238, `reset_buffer_ages` :248.
- drm_syncobj/mod.rs module doc :1-15 (quoted correctly), `supports_syncobj_eventfd` :69-76, `DrmSyncobjHandler` :79-82, `DrmSyncobjCachedState` :92-97, `Cacheable::commit/merge_into` :99-117, `update_device` :167, `into_global` :180, `commit_hook` :208-262 (all five protocol errors as listed), `destruction_hook` :264-278, `delegate_drm_syncobj!` :500.
- transaction.rs `Blocker`/`BlockerState` :54-68; wayland/compositor/mod.rs `add_pre_commit_hook` :452, `add_blocker` :552, `blocker_cleared` :633.
- utils/wayland.rs `RendererSurfaceState` :40-51 (all `pub(crate)`), `InnerBuffer` :60-66 (`#[cfg(feature = "backend_drm")]` on the sync fields), `Drop` :68-79 (`wl_buffer.release()` then `release_point.signal()`), `Buffer` :83-85, `with_implicit` :89, `with_explicit` :103, `acquire_point` `pub(crate)` :115, `Deref<Target = WlBuffer>` :121-127, `update_buffer` :145 (syncobj cached state :146-149, points moved :172-175, `textures.clear()` :180), `on_commit_buffer_handler` :369, `import_surface` :493-533 (`R: Renderer + ImportAll, R::TextureId: 'static`; mutex held :500; `damage_since` :503-504; `import_buffer(buffer, Some(states), &buffer_damage)` :515; single-pixel buffers skipped :508-513).
- dmabuf.rs `offsets` :240, `strides` :245, `has_modifier` :250, `y_inverted` :255, `weak` :260, `node` :269, `set_node(&self, impl Into<Option<DrmNode>>)` :277, `generate_blocker(&self, interest) -> Result<(DmabufBlocker, DmabufSource), AlreadyReady>` :286-293, `DmabufSource::new` :596-645.
- exporter/gbm.rs `new(gbm, import_node: Option<DrmNode>)` :47 (doc :44-46: `None` disables client scanout), `can_add_framebuffer` :93-117 (non-`use_system_lib` arm :95-98 requires `dmabuf.node() == import_node`). drm/gbm.rs `framebuffer_from_wayland_buffer` :72-90 (weston comment, `modifier != Invalid` gate :87), `framebuffer_from_dmabuf` :141-150 (`import_to(gbm, SCANOUT)`), `FbCmd2Flags::MODIFIERS` iff `bo.modifier().is_some()` :303-308. drm/mod.rs `plane_formats` :279-410 (`Invalid` per legacy fourcc :290-297, `IN_FORMATS` under `AddFB2Modifiers` :299-384, fallback `Argb8888+Invalid` :397-401), `plane_has_property` :413.
- gles/mod.rs `Capability::ExportFence` from `GL_OES_EGL_sync` :447-450; `finish_internal` :2329-2342 (`EGLFence::create` + `glFlush` → `SyncPoint::from(fence)`, else `glFinish` + `SyncPoint::signaled()`); `Renderer::wait` :2108-2141 (`get::<EGLFence>()` → `EGLFence::import(display, sync.export())` → `sync.wait()`); `dmabuf_cache: HashMap<WeakDmabuf, GlesTexture>` :303, insert :1203; `Bind<Dmabuf>` :1432.
- device/mod.rs `DrmEvent`/`EventMetadata` :495-508; egl/display.rs NVIDIA comment :919-929; wayland/dmabuf/mod.rs `dmabuf_imported` :1002, `ImportNotifier::successful` :881, `failed` :957, `add_preference_tranche` :341-347; output.rs implicit-modifier fallbacks :243-262 (:256), :326-345 (:342), `try_to_restore_modifiers` :449; anvil udev.rs `renderer_sync` wait :1641-1644, `set_node(primary_gpu)` :177, syncobj global setup :478-484; anvil shell/mod.rs pre-commit blocker hook :117-169; element/mod.rs `UnderlyingStorage` :103-109, `RenderingReason` :113-119, `RenderElementPresentationState` :123-135; element/surface.rs `RenderElement` impl bounds :371-373, `underlying_storage` returns `Wayland(&self.buffer)`.
- Vulkan-spec claims in §9 (SYNC_FD export requires a pending signal op and has copy transference / resets the `VkFence`; timeline semaphores cannot be exported as SYNC_FD) are consistent with `VK_KHR_external_fence_fd` / `VK_KHR_external_semaphore_fd` — not verifiable from smithay source, flagged as external knowledge.
