# smithay 0.7.0 — GlesRenderer / PixmanRenderer as structural reference for a Vulkan renderer

All paths are relative to `scratchpad/smithay-0.7/` (tag 0.7.0, `Cargo.toml:3 version = "0.7.0"`).
Every signature below is copied from that tree; `file:line` points at the definition.

Files read: `src/backend/renderer/mod.rs`, `sync/mod.rs`, `sync/egl.rs`, `gles/{mod,texture,uniform,error,format,element,version}.rs`,
`gles/shaders/{mod.rs,implicit/*}`, `pixman/{mod,error}.rs`, `src/backend/egl/fence.rs`, `src/backend/allocator/{dmabuf,format}.rs`,
`src/wayland/shm/mod.rs`, `src/backend/drm/compositor/mod.rs`, `src/backend/renderer/{damage/mod.rs,element/mod.rs,element/surface.rs,utils/wayland.rs,color.rs}`,
`src/utils/geometry.rs`.

---

## 0. TL;DR for the Vulkan implementer

A renderer type `R` is usable by `DrmCompositor`, `OutputDamageTracker`, `WaylandSurfaceRenderElement` and `import_surface` iff:

| Consumer | Bound on `R` (exact) | Source |
|---|---|---|
| `DrmCompositor::render_frame` | `R: Renderer + Bind<Dmabuf>`, `R::TextureId: Texture + 'static`, `E: RenderElement<R>` | `drm/compositor/mod.rs:1691-1695` |
| `OutputDamageTracker::render_output` | `R: Renderer`, `R::TextureId: Texture`, `E: RenderElement<R>` | `renderer/damage/mod.rs:324-327` |
| `WaylandSurfaceRenderElement<R>` (Element + RenderElement) | `R: Renderer + ImportAll`, `R::TextureId: Texture + 'static` (and `Clone + 'static` for constructors) | `renderer/element/surface.rs:98-100, 371-374` |
| `import_surface` / `import_surface_tree` | `R: Renderer + ImportAll`, `R::TextureId: 'static` | `renderer/utils/wayland.rs:493-496, 544-546` |
| `ImportAll` blanket impl (no `use_system_lib`) | `R: Renderer + ImportMemWl + ImportDmaWl` | `renderer/mod.rs:704` |
| `ImportAll` blanket impl (with `backend_egl` + `use_system_lib`) | `R: Renderer + ImportMemWl + ImportEgl + ImportDmaWl` | `renderer/mod.rs:683` |
| `ImportMemWl: ImportMem`, `ImportDmaWl: ImportDma` | supertrait bounds | `renderer/mod.rs:452, 591` |

So the minimum trait set for skarn's Vulkan renderer is:
`RendererSuper`, `Renderer`, `Frame` (on the frame type), `Texture` (on texture and framebuffer types), `Bind<Dmabuf>`, `ImportMem`, `ImportMemWl`, `ImportDma`, `ImportDmaWl` (empty impl).
`ExportMem`, `Blit`, `BlitFrame`, `Offscreen<T>` are optional (nothing in the DRM/damage-tracking path requires them; `multigpu` does, but skarn is single-GPU).
If you do NOT enable `use_system_lib` you do not need `ImportEgl`. Pixman implements `ImportEgl` as a stub that always errors (`pixman/mod.rs:1095-1117`), which is the pattern to copy if the feature is on.

`DrmCompositor` consumes the `SyncPoint` returned from `Frame::finish` as follows: `config.sync = Some((render_output_result.sync.clone(), None))` (`compositor/mod.rs:2308, 2329`) and later, if the surface supports fencing, `*fence = sync.export().map(Arc::new)` (`compositor/mod.rs:772-774`) — i.e. a **native sync_file fd** obtained through `Fence::export`. If `export()` returns `None`, the compositor falls back to a blocking `wait`. `supports_fencing` is gated on atomic + `DriverCapability::SyncObj` + plane has `IN_FENCE_FD` + `!(is_nvidia && nvidia_drm_version() < (560,35,3))` (`compositor/mod.rs:1192-1204`). With NVIDIA 610.57 you will get the fence path, so the Vulkan `Fence` impl should export a sync_file fd (`VK_KHR_external_fence_fd` / `VK_KHR_external_semaphore_fd` with `VK_EXTERNAL_*_HANDLE_TYPE_SYNC_FD_BIT`).

---

## 1. The trait surface (`src/backend/renderer/mod.rs`)

### 1.1 `ContextId<T: Texture>` — `mod.rs:72-150`
```rust
pub struct ContextId<T: Texture>(Arc<InnerContextId>, PhantomData<fn() -> T>);   // :72
pub struct ErasedContextId(Arc<InnerContextId>, TypeId);                            // :78
impl<T: Texture> ContextId<T> {
    pub fn new() -> Self                                   // :82  (allocates a process-unique usize via id_gen!)
    pub fn map<Tex: Texture>(self) -> ContextId<Tex>       // :90
    pub fn erased(self) -> ErasedContextId where T: 'static // :97
}
```
`Clone/PartialEq/Eq/Ord/Hash` compare the inner `Arc<InnerContextId>` (`:120-150`). Semantics (`:68-71`): renderers with the same `ContextId` are texture-compatible. `import_surface` keys its per-surface texture cache by `renderer.context_id().erased()` (`utils/wayland.rs:499-505`), so a Vulkan renderer must return a **stable** id for the lifetime of its `VkDevice` (Gles stores it in `EGLContext::user_data()`; Pixman uses a process-wide `static LazyLock`).

### 1.2 `TextureFilter`, `DebugFlags`, `Color32F`
```rust
pub enum TextureFilter { Linear, Nearest }                          // mod.rs:171-176
bitflags! pub struct DebugFlags: u32 { const TINT = 0b00000001; }  // mod.rs:364-367
pub struct Color32F([f32; 4]);   // color.rs:5 — "pre-multiplied RGBA"
impl Color32F { pub const fn new(r,g,b,a) ; pub const TRANSPARENT; pub const BLACK; fn r/g/b/a(); fn components(self)->[f32;4]; fn is_opaque(&self)->bool { self.a() == 1f32 } } // color.rs:10-60
impl Mul<f32> for Color32F  // color.rs:70 (scales all 4 components)
```

### 1.3 `Transform::matrix` — `mod.rs:181-192`
```rust
impl Transform {
    pub fn matrix(&self) -> Matrix3<f32> {
        match self {
            Transform::Normal     => Matrix3::new(1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0),
            Transform::_90        => Matrix3::new(0.0, -1.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0),
            Transform::_180       => Matrix3::new(-1.0, 0.0, 0.0, 0.0, -1.0, 0.0, 0.0, 0.0, 1.0),
            Transform::_270       => Matrix3::new(0.0, 1.0, 0.0, -1.0, 0.0, 0.0, 0.0, 0.0, 1.0),
            Transform::Flipped    => Matrix3::new(-1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0),
            Transform::Flipped90  => Matrix3::new(0.0, 1.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0),
            Transform::Flipped180 => Matrix3::new(1.0, 0.0, 0.0, 0.0, -1.0, 0.0, 0.0, 0.0, 1.0),
            Transform::Flipped270 => Matrix3::new(0.0, -1.0, 0.0, -1.0, 0.0, 0.0, 0.0, 0.0, 1.0),
        }
    }
}
```
(cgmath `Matrix3::new` is column-major: args are c0x,c0y,c0z, c1x,c1y,c1z, c2x,c2y,c2z.)

Other `Transform` helpers used by the renderers (`src/utils/geometry.rs`): `invert(&self) -> Transform` (:1639), `transform_point_in(point, &area)` (:1653), `transform_size(size)` (:1671, swaps w/h for 90/270/Flipped90/Flipped270), `transform_rect_in(rect, &area)` (:1684), `flipped(&self) -> bool` (:1714).

### 1.4 `Texture` / `TextureMapping` — `mod.rs:232-263`
```rust
pub trait Texture: fmt::Debug {
    fn size(&self) -> Size<i32, BufferCoord> { Size::from((self.width() as i32, self.height() as i32)) } // default
    fn width(&self) -> u32;                 // required
    fn height(&self) -> u32;                // required
    fn format(&self) -> Option<Fourcc>;     // required; None => "cannot be read back"
}
pub trait TextureMapping: Texture {
    fn flipped(&self) -> bool;              // required: y-flipped relative to lower-left origin
    fn format(&self) -> Fourcc { Texture::format(self).expect("Texture Mappings need to have a format") } // default
}
```

### 1.5 `RendererSuper` + `Renderer` — `mod.rs:371-435`
```rust
pub trait RendererSuper: fmt::Debug {
    type Error: Error;
    type TextureId: Texture;
    type Framebuffer<'buffer>: Texture;
    type Frame<'frame, 'buffer>: Frame<Error = Self::Error, TextureId = Self::TextureId>
    where 'buffer: 'frame, Self: 'frame;
}
pub trait Renderer: RendererSuper {
    fn context_id(&self) -> ContextId<Self::TextureId>;                           // required
    fn downscale_filter(&mut self, filter: TextureFilter) -> Result<(), Self::Error>; // required
    fn upscale_filter(&mut self, filter: TextureFilter) -> Result<(), Self::Error>;   // required
    fn set_debug_flags(&mut self, flags: DebugFlags);                              // required
    fn debug_flags(&self) -> DebugFlags;                                           // required
    fn render<'frame, 'buffer>(
        &'frame mut self,
        framebuffer: &'frame mut Self::Framebuffer<'buffer>,
        output_size: Size<i32, Physical>,      // size BEFORE dst_transform
        dst_transform: Transform,
    ) -> Result<Self::Frame<'frame, 'buffer>, Self::Error> where 'buffer: 'frame;   // required
    fn wait(&mut self, sync: &sync::SyncPoint) -> Result<(), Self::Error>;          // required
    fn cleanup_texture_cache(&mut self) -> Result<(), Self::Error> { Ok(()) }       // default
}
```
Note the lifetime design: `Framebuffer<'buffer>` borrows the bind target (`&'a mut Dmabuf`), the `Frame<'frame,'buffer>` borrows **both** `&'frame mut Self` and `&'frame mut Framebuffer<'buffer>`. The renderer is therefore inaccessible while a frame is alive; all per-frame state lives inside the frame.

### 1.6 `Frame` — `mod.rs:269-359`
```rust
pub trait Frame {
    type Error: Error;
    type TextureId: Texture;
    fn context_id(&self) -> ContextId<Self::TextureId>;                                       // required
    fn clear(&mut self, color: Color32F, at: &[Rectangle<i32, Physical>]) -> Result<(), Self::Error>; // required
    fn draw_solid(&mut self, dst: Rectangle<i32, Physical>, damage: &[Rectangle<i32, Physical>], color: Color32F) -> Result<(), Self::Error>; // required
    fn render_texture_at(&mut self, texture: &Self::TextureId, pos: Point<i32, Physical>, texture_scale: i32,
        output_scale: impl Into<Scale<f64>>, src_transform: Transform, damage: &[Rectangle<i32, Physical>],
        opaque_regions: &[Rectangle<i32, Physical>], alpha: f32) -> Result<(), Self::Error>;  // default, :299-325 -> render_texture_from_to
    fn render_texture_from_to(&mut self, texture: &Self::TextureId, src: Rectangle<f64, BufferCoord>, dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>], opaque_regions: &[Rectangle<i32, Physical>], src_transform: Transform, alpha: f32)
        -> Result<(), Self::Error>;                                                            // required
    fn transformation(&self) -> Transform;                                                    // required
    fn wait(&mut self, sync: &sync::SyncPoint) -> Result<(), Self::Error>;                    // required
    fn finish(self) -> Result<sync::SyncPoint, Self::Error>;                                  // required
}
```
Contract notes copied from docs: `damage` rects passed to `draw_solid`/`render_texture_from_to` are **relative to `dst.loc`** (both Gles and Pixman add `dst.loc` before use — see §5, §8). `src_transform` "should match the orientation of surface being rendered" (the buffer transform), and the frame applies its inverse. `render_texture_at` default impl computes `dst` = `Rectangle::new(pos, texture.size().to_logical(texture_scale, src_transform).to_physical_precise_round(output_scale))`.

### 1.7 `Bind<Target>` / `Offscreen<Target>` — `mod.rs:215-229, 440-448`
```rust
pub trait Bind<Target>: Renderer {
    fn bind<'a>(&mut self, target: &'a mut Target) -> Result<Self::Framebuffer<'a>, Self::Error>; // required
    fn supported_formats(&self) -> Option<FormatSet> { None }                                      // default
}
pub trait Offscreen<Target>: Renderer + Bind<Target> {
    fn create_buffer(&mut self, format: Fourcc, size: Size<i32, BufferCoord>) -> Result<Target, Self::Error>; // required
}
```
`supported_formats()` is only consumed inside smithay by `GlowRenderer` (`glow.rs:506`); `DrmCompositor::new` takes explicit `renderer_formats` instead. Still, return the set of `(Fourcc, Modifier)` your Vulkan device can render *into* via `VK_EXT_image_drm_format_modifier` — that is what you will pass as `renderer_formats`.

### 1.8 Import traits — `mod.rs:452-643`
```rust
pub trait ImportMem: Renderer {                                                                 // :484
    fn import_memory(&mut self, data: &[u8], format: Fourcc, size: Size<i32, BufferCoord>, flipped: bool) -> Result<Self::TextureId, Self::Error>; // required
    fn update_memory(&mut self, texture: &Self::TextureId, data: &[u8], region: Rectangle<i32, BufferCoord>) -> Result<(), Self::Error>;  // required
    fn mem_formats(&self) -> Box<dyn Iterator<Item = Fourcc>>;                                  // required
}
#[cfg(feature = "wayland_frontend")]
pub trait ImportMemWl: ImportMem {                                                              // :452
    fn import_shm_buffer(&mut self, buffer: &wl_buffer::WlBuffer, surface: Option<&SurfaceData>, damage: &[Rectangle<i32, BufferCoord>]) -> Result<Self::TextureId, Self::Error>; // required
    fn shm_formats(&self) -> Box<dyn Iterator<Item = wl_shm::Format>> { Box::new(self.mem_formats().flat_map(fourcc_to_shm_format)) } // default; must contain Argb8888+Xrgb8888
}
pub trait ImportDma: Renderer {                                                                 // :616
    fn dmabuf_formats(&self) -> FormatSet { FormatSet::default() }                              // default (empty!)
    fn has_dmabuf_format(&self, format: Format) -> bool { self.dmabuf_formats().contains(&format) } // default
    fn import_dmabuf(&mut self, dmabuf: &Dmabuf, damage: Option<&[Rectangle<i32, BufferCoord>]>) -> Result<Self::TextureId, Self::Error>; // required
}
#[cfg(feature = "wayland_frontend")]
pub trait ImportDmaWl: ImportDma {                                                              // :591
    fn import_dma_buffer(&mut self, buffer: &wl_buffer::WlBuffer, _surface: Option<&SurfaceData>, damage: &[Rectangle<i32, BufferCoord>]) -> Result<Self::TextureId, Self::Error> {
        let dmabuf = crate::wayland::dmabuf::get_dmabuf(buffer).expect("import_dma_buffer without checking buffer type?");
        self.import_dmabuf(dmabuf, Some(damage))
    } // default — Gles and Pixman both use `impl ImportDmaWl for X {}`
}
#[cfg(feature = "wayland_frontend")]
pub trait ImportAll: Renderer {                                                                 // :650
    fn import_buffer(&mut self, buffer: &wl_buffer::WlBuffer, surface: Option<&SurfaceData>, damage: &[Rectangle<i32, BufferCoord>]) -> Option<Result<Self::TextureId, Self::Error>>;
}
// blanket: :704-717 (no EGL):  Shm -> import_shm_buffer, Dma -> import_dma_buffer, else None
```
`buffer_type(&WlBuffer) -> Option<BufferType>` (`:877-909`) checks dmabuf first, then shm (`with_buffer_contents` not `NotManaged`), then single-pixel, then EGL. Helpers `buffer_has_alpha` (:919), `buffer_dimensions` (:957), `buffer_y_inverted` (:999).

### 1.9 `ExportMem`, `Blit`, `BlitFrame` — `mod.rs:720-854`
```rust
pub trait ExportMem: Renderer {
    type TextureMapping: TextureMapping;
    fn copy_framebuffer(&mut self, target: &Self::Framebuffer<'_>, region: Rectangle<i32, BufferCoord>, format: Fourcc) -> Result<Self::TextureMapping, Self::Error>;
    fn copy_texture(&mut self, texture: &Self::TextureId, region: Rectangle<i32, BufferCoord>, format: Fourcc) -> Result<Self::TextureMapping, Self::Error>;
    fn can_read_texture(&mut self, texture: &Self::TextureId) -> Result<bool, Self::Error>;
    fn map_texture<'a>(&mut self, texture_mapping: &'a Self::TextureMapping) -> Result<&'a [u8], Self::Error>;
}
pub trait Blit where Self: Renderer {
    fn blit(&mut self, from: &Self::Framebuffer<'_>, to: &mut Self::Framebuffer<'_>, src: Rectangle<i32, Physical>, dst: Rectangle<i32, Physical>, filter: TextureFilter) -> Result<(), Self::Error>;
}
pub trait BlitFrame<Framebuffer> where Self: Frame {
    fn blit_to(&mut self, to: &mut Framebuffer, src: Rectangle<i32, Physical>, dst: Rectangle<i32, Physical>, filter: TextureFilter) -> Result<(), Self::Error>;
    fn blit_from(&mut self, from: &Framebuffer, src: Rectangle<i32, Physical>, dst: Rectangle<i32, Physical>, filter: TextureFilter) -> Result<(), Self::Error>;
}
```

### 1.10 `RenderElement::draw` — `element/mod.rs:384-401`
```rust
pub trait RenderElement<R: Renderer>: Element {
    fn draw(&self, frame: &mut R::Frame<'_, '_>, src: Rectangle<f64, BufferCoords>, dst: Rectangle<i32, Physical>,
            damage: &[Rectangle<i32, Physical>], opaque_regions: &[Rectangle<i32, Physical>]) -> Result<(), R::Error>;
    fn underlying_storage(&self, renderer: &mut R) -> Option<UnderlyingStorage<'_>> { None }
}
```
`WaylandSurfaceRenderElement::draw` (`element/surface.rs:383-403`) is literally `frame.render_texture_from_to(texture, src, dst, damage, opaque_regions, self.buffer_transform, self.alpha)` or `frame.draw_solid(dst, damage, color * self.alpha)` for single-pixel buffers. So the whole compositor pipeline funnels into `clear`, `draw_solid`, `render_texture_from_to`, `finish`.

---

## 2. Synchronisation primitives (`src/backend/renderer/sync/mod.rs`, `sync/egl.rs`, `src/backend/egl/fence.rs`)

```rust
pub struct Interrupted;                                             // sync/mod.rs:14
pub trait Fence: std::fmt::Debug + Send + Sync + Downcast {         // :24
    fn is_signaled(&self) -> bool;
    fn wait(&self) -> Result<(), Interrupted>;
    fn is_exportable(&self) -> bool;
    fn export(&self) -> Option<OwnedFd>;
}
impl_downcast!(Fence);
#[must_use] pub struct SyncPoint { fence: Option<Arc<dyn Fence>> } // :43
impl SyncPoint {
    pub fn signaled() -> Self                                       // :55
    pub fn contains_fence(&self) -> bool                            // :62
    pub fn get<F: Fence + 'static>(&self) -> Option<&F>             // :70  (downcast)
    pub fn is_reached(&self) -> bool                                // :77
    pub fn wait(&self) -> Result<(), Interrupted>                   // :85
    pub fn is_exportable(&self) -> bool                             // :96
    pub fn export(&self) -> Option<OwnedFd>                         // :104
}
impl<T: Fence + 'static> From<T> for SyncPoint                       // :109  (wraps in Arc)
```
The EGL fence used by Gles (`egl/fence.rs`):
```rust
pub struct EGLFence(Arc<InnerEGLFence>);                                                // :31
impl EGLFence {
    pub fn supports_importing(display: &EGLDisplay) -> bool                             // :35  (EGL_ANDROID_native_fence_sync)
    pub fn import(display: &EGLDisplay, native: OwnedFd) -> Result<Self, Error>         // :41  eglCreateSync(SYNC_NATIVE_FENCE_ANDROID, {SYNC_NATIVE_FENCE_FD_ANDROID, fd})
    pub fn create(display: &EGLDisplay) -> Result<Self, Error>                          // :93  SYNC_NATIVE_FENCE_ANDROID if supported else SYNC_FENCE
    pub fn is_native(&self) -> bool                                                     // :117
    pub fn export(&self) -> Result<OwnedFd, Error>                                      // :123 eglDupNativeFenceFDANDROID
    pub fn wait(&self, display: &EGLDisplay) -> Result<(), Error>                       // :145 eglWaitSync (GPU-side wait in current context)
    pub fn client_wait(&self, timeout: Option<Duration>, flush: bool) -> Result<bool, Error> // :160 eglClientWaitSync
}
// sync/egl.rs:8-27
impl Fence for EGLFence {
    fn wait(&self) -> Result<(), Interrupted> { self.client_wait(None, false).map(|_| ()).map_err(|err| { tracing::warn!(?err, ...); Interrupted }) }
    fn is_exportable(&self) -> bool { self.is_native() }
    fn export(&self) -> Option<OwnedFd> { self.export().ok() }
    fn is_signaled(&self) -> bool { self.client_wait(Some(Duration::ZERO), false).unwrap_or(false) }
}
```
**Vulkan mapping**: implement `Fence` for a type wrapping a `VkFence` (or timeline-semaphore value) created with `VkExportFenceCreateInfo{ handleTypes: SYNC_FD }`; `export()` = `vkGetFenceFdKHR` (each call dups a new fd — the same as `eglDupNativeFenceFDANDROID`); `wait()` = `vkWaitForFences(timeout=u64::MAX)`; `is_signaled()` = `vkGetFenceStatus`. Keep the `VkDevice` alive via `Arc` inside the fence since `Fence: Send + Sync + 'static` and the compositor stores the `SyncPoint` past the frame.

---

## 3. GlesRenderer — type inventory (`src/backend/renderer/gles/mod.rs`, `texture.rs`)

```rust
enum CleanupResource {                     // mod.rs:74-82 — deferred GL deletion messages
    Texture(GLuint), FramebufferObject(GLuint), RenderbufferObject(GLuint), EGLImage(EGLImage),
    Mapping(GLuint, *const c_void), Program(GLuint), Sync(GLsync),
}
unsafe impl Send for CleanupResource {}

struct GlesBuffer { dmabuf: WeakDmabuf, image: EGLImage, rbo: GLuint, fbo: GLuint }   // :86-91 — cached render-target import of a dmabuf

pub struct GlesRenderbuffer(Rc<GlesRenderbufferInternal>);                            // :98
struct GlesRenderbufferInternal { rbo: GLuint, format: GLenum, has_alpha: bool, size: Size<i32, BufferCoord>, destruction_callback_sender: Sender<CleanupResource> } // :101-107

pub struct GlesTarget<'a>(GlesTargetInternal<'a>);                                    // :136  == RendererSuper::Framebuffer<'a>
enum GlesTargetInternal<'a> {                                                         // :139-159
    Image { buf: GlesBuffer, dmabuf: &'a mut Dmabuf },
    Surface { surface: &'a mut EGLSurface },
    Texture { texture: GlesTexture, sync_lock: RwLockWriteGuard<'a, TextureSync>, fbo: GLuint, destruction_callback_sender: Sender<CleanupResource> },
    Renderbuffer { buf: &'a mut GlesRenderbuffer, fbo: GLuint },
}

pub enum Capability { Instancing, Blit, _10Bit, Renderbuffer, Fencing, ExportFence, Debug } // :262-277

pub struct GlesRenderer {                                                              // :280-319
    min_filter: TextureFilter, max_filter: TextureFilter, debug_flags: DebugFlags,
    egl: EGLContext, #[cfg(...)] egl_reader: Option<EGLBufferReader>, gl: ffi::Gles2,
    gl_version: GlVersion, pub(crate) extensions: Vec<String>, capabilities: Vec<Capability>,
    tex_program: GlesTexProgram, solid_program: GlesSolidProgram,
    buffers: Vec<GlesBuffer>,                          // Bind<Dmabuf> cache
    dmabuf_cache: HashMap<WeakDmabuf, GlesTexture>,    // ImportDma cache
    vbos: [GLuint; 2], vertices: Vec<f32>,
    non_opaque_damage: Vec<Rectangle<i32, Physical>>, opaque_damage: Vec<Rectangle<i32, Physical>>, // scratch, reused per draw
    destruction_callback: Receiver<CleanupResource>, destruction_callback_sender: Sender<CleanupResource>,
    _not_send: PhantomData<*mut ()>,                   // renderer is !Send
    span: tracing::Span, gl_debug_span: Option<*mut tracing::Span>,
}

pub struct GlesFrame<'frame, 'buffer> {                                                // :328-338
    renderer: &'frame mut GlesRenderer,
    target: &'frame mut GlesTarget<'buffer>,
    current_projection: Matrix3<f32>,
    transform: Transform,
    size: Size<i32, Physical>,                          // output size AFTER 90/270 swap
    tex_program_override: Option<(GlesTexProgram, Vec<Uniform<'static>>)>,
    finished: AtomicBool,
    span: EnteredSpan,
}
```
Texture (`gles/texture.rs`):
```rust
pub struct GlesTexture(pub(super) Arc<GlesTextureInternal>);                           // :11   Clone = refcount bump
pub(super) struct GlesTextureInternal {                                                // :124-134
    texture: GLuint, sync: RwLock<TextureSync>, format: Option<GLenum>, has_alpha: bool,
    is_external: bool, y_inverted: bool, size: Size<i32, BufferCoord>,
    egl_images: Option<Vec<EGLImage>>, destruction_callback_sender: Sender<CleanupResource>,
}
unsafe impl Send for GlesTextureInternal {}  unsafe impl Sync for GlesTextureInternal {} // :135-136
impl Drop for GlesTextureInternal  // :138-162 — sends Texture(id), Sync(read/write), EGLImage(s) to the cleanup channel
impl GlesTexture {
    pub unsafe fn from_raw(renderer: &GlesRenderer, internal_format: Option<GLenum>, opaque: bool, tex: GLuint, size: Size<i32, BufferCoord>) -> GlesTexture // :23
    pub fn tex_id(&self) -> GLuint            // :46
    pub fn is_y_inverted(&self) -> bool       // :51
    pub fn is_unique_reference(&mut self) -> bool // :60
}
impl Texture for GlesTexture {            // :164-182
    fn width/height/size(...)             // from .0.size
    fn format(&self) -> Option<Fourcc> { let fmt = gl_internal_format_to_fourcc(self.0.format?); if self.0.has_alpha { fmt } else { fmt.and_then(get_opaque) } }
}
pub struct GlesMapping { pbo: GLuint, format: GLenum, layout: GLenum, has_alpha: bool, size: Size<i32, BufferCoord>, mapping: AtomicPtr<c_void>, destruction_callback_sender: Sender<CleanupResource> } // :186-194
impl TextureMapping for GlesMapping { fn flipped(&self) -> bool { true } ... }          // :215-222  (glReadPixels is bottom-up)
```
Per-texture GPU sync (`texture.rs:66-121`) — the pattern to replicate with Vulkan timeline semaphores / image barriers:
```rust
pub(super) struct TextureSync { read_sync: Mutex<Option<GLsync>>, write_sync: Mutex<Option<GLsync>> } // :66
fn wait_for_upload(&self, gl)   // :86  wait on write_sync before sampling
fn update_read(&self, gl)       // :92  after sampling: replace read_sync with a new glFenceSync
fn wait_for_all(&mut self, gl)  // :103 wait read+write before writing to the texture
fn update_write(&mut self, gl)  // :110 after upload/render-to-texture: new glFenceSync into write_sync
```
`wait_for_syncpoint` (`:71-83`) does `ClientWaitSync(sync, 0, 0)`: if `ALREADY_SIGNALED|CONDITION_SATISFIED` it deletes the sync, otherwise `WaitSync(sync, 0, TIMEOUT_IGNORED)` (GPU-side wait).

Error enum (`gles/error.rs:9-89`): `GlesError { ShaderCompileError, ProgramLinkError, FramebufferBindingError, GLFunctionLoaderError, GLExtensionNotSupported(&'static [&'static str]), EGLExtensionNotSupported(..), GLVersionNotSupported(GlVersion), ContextActivationError(#[from] MakeCurrentError), BindBufferEGLError(#[source] egl::Error), UnknownPixelFormat, UnsupportedPixelFormat(Fourcc), UnsupportedPixelLayout, UnsupportedWlPixelFormat(wl_shm::Format), BufferAccessError(shm::BufferAccessError), EGLBufferAccessError(egl::BufferAccessError), MappingError, UnexpectedSize, UnknownSize, BlitError, CreateShaderObject, UnknownUniform(String), UniformTypeMismatch{provided, declared}, SyncInterrupted }` plus `impl From<GlesError> for SwapBuffersError` (`:91`) mapping init/extension errors to `ContextLost` and everything else to `TemporaryFailure`. **You must provide the same `From<YourError> for SwapBuffersError`** because `DrmCompositor` error types convert through it.

---

## 4. GlesRenderer — trait impls with exact signatures

### 4.1 `RendererSuper` — `mod.rs:2007-2015`
```rust
impl RendererSuper for GlesRenderer {
    type Error = GlesError;
    type TextureId = GlesTexture;
    type Framebuffer<'buffer> = GlesTarget<'buffer>;
    type Frame<'frame, 'buffer> = GlesFrame<'frame, 'buffer> where 'buffer: 'frame;
}
```

### 4.2 `Renderer` — `mod.rs:2017-2150`
```rust
fn context_id(&self) -> ContextId<GlesTexture> { self.egl.user_data().get::<ContextId<GlesTexture>>().unwrap().clone() } // :2018-2024
// inserted at construction: context.user_data().insert_if_missing_threadsafe(ContextId::<GlesTexture>::new); // :611-613 (shared EGLContexts share the id)
fn downscale_filter(&mut self, filter) { self.min_filter = filter; Ok(()) }   // :2026
fn upscale_filter(&mut self, filter)   { self.max_filter = filter; Ok(()) }   // :2030
fn set_debug_flags / debug_flags                                               // :2035-2041
fn render<'frame, 'buffer>(&'frame mut self, target: &'frame mut GlesTarget<'buffer>, mut output_size: Size<i32, Physical>, transform: Transform)
    -> Result<GlesFrame<'frame, 'buffer>, GlesError> where 'buffer: 'frame     // :2044-2105 (math in §5.1)
fn wait(&mut self, sync: &SyncPoint) -> Result<(), Self::Error>               // :2108-2140 (see §6)
fn cleanup_texture_cache(&mut self) -> Result<(), Self::Error> { make_current; self.cleanup(); Ok(()) } // :2143-2149
```
`render()` GL state setup (`:2053-2063`):
```rust
target.0.make_current(&self.gl, &self.egl)?;   // binds the FBO (or EGLSurface) — GlesTargetInternal::make_current :216-236
unsafe {
    self.gl.Viewport(0, 0, output_size.w, output_size.h);
    self.gl.Scissor(0, 0, output_size.w, output_size.h);
    self.gl.Enable(ffi::SCISSOR_TEST);
    self.gl.Enable(ffi::BLEND);
    self.gl.BlendFunc(ffi::ONE, ffi::ONE_MINUS_SRC_ALPHA);
}
```
The scissor is set once to the full output and never narrowed — damage clipping is done by **geometry** (one quad per damage rect), not by scissor (see §5.3).

### 4.3 `Frame for GlesFrame` — `mod.rs:2207-2305`
```rust
impl Frame for GlesFrame<'_, '_> {
    type Error = GlesError; type TextureId = GlesTexture;
    fn context_id(&self) -> ContextId<GlesTexture> { self.renderer.context_id() }                       // :2211
    fn clear(&mut self, color: Color32F, at: &[Rectangle<i32, Physical>]) -> Result<(), GlesError>   // :2217-2233
    fn draw_solid(&mut self, dst: Rectangle<i32, Physical>, damage: &[Rectangle<i32, Physical>], color: Color32F) -> Result<(), Self::Error> // :2237-2265
    fn render_texture_from_to(&mut self, texture: &GlesTexture, src: Rectangle<f64, BufferCoord>, dest: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>], opaque_regions: &[Rectangle<i32, Physical>], transform: Transform, alpha: f32) -> Result<(), GlesError>
        { self.render_texture_from_to(texture, src, dest, damage, opaque_regions, transform, alpha, None, &[]) }  // :2269-2290 -> inherent :2488
    fn transformation(&self) -> Transform { self.transform }                                            // :2292
    fn wait(&mut self, sync: &SyncPoint) -> Result<(), Self::Error> { self.renderer.wait(sync) }        // :2297
    fn finish(mut self) -> Result<SyncPoint, Self::Error> { self.finish_internal() }                    // :2302
}
impl Drop for GlesFrame<'_, '_> { fn drop(&mut self) { match self.finish_internal() { Ok(sync) => { let _ = sync.wait(); } Err(err) => warn!(...) } } } // :2966-2977
```
`clear` (`:2217-2233`):
```rust
if at.is_empty() { return Ok(()); }
unsafe { self.renderer.gl.Disable(ffi::BLEND); }
let res = self.draw_solid(Rectangle::from_size(self.size), at, color);   // inherent draw_solid, dst = whole output
unsafe { self.renderer.gl.Enable(ffi::BLEND); self.renderer.gl.BlendFunc(ffi::ONE, ffi::ONE_MINUS_SRC_ALPHA); }
res
```
`Frame::draw_solid` (`:2237-2265`): identical wrapper, but blending is disabled only `if color.is_opaque()`.

### 4.4 `finish_internal` — `mod.rs:2309-2343`
```rust
fn finish_internal(&mut self) -> Result<SyncPoint, GlesError> {
    let _guard = self.span.enter();
    if self.finished.swap(true, Ordering::SeqCst) { return Ok(SyncPoint::signaled()); }   // idempotent: Drop after finish() is a no-op
    unsafe { self.renderer.gl.Disable(ffi::SCISSOR_TEST); self.renderer.gl.Disable(ffi::BLEND); }
    if let GlesTargetInternal::Texture { sync_lock, .. } = &mut self.target.0 { sync_lock.update_write(&self.renderer.gl); }
    self.renderer.cleanup();                       // delayed destruction until the next frame rendering.
    if self.renderer.capabilities.contains(&Capability::ExportFence) {
        if let Ok(fence) = EGLFence::create(self.renderer.egl.display()) {
            unsafe { self.renderer.gl.Flush(); }   // fence is enqueued; Flush guarantees submission
            return Ok(SyncPoint::from(fence));
        }
    }
    unsafe { self.renderer.gl.Finish(); }          // fallback: block
    Ok(SyncPoint::signaled())
}
```
Vulkan equivalent: end the render pass, `vkQueueSubmit2` with an exportable `VkFence` (or a timeline semaphore signal + `vkGetSemaphoreFdKHR` for SYNC_FD), return `SyncPoint::from(VulkanFence{..})`. Never block in `finish` when a fence is available.

### 4.5 `Bind<Dmabuf>` — `mod.rs:1431-1509`
```rust
impl Bind<Dmabuf> for GlesRenderer {
    fn bind<'a>(&mut self, dmabuf: &'a mut Dmabuf) -> Result<GlesTarget<'a>, GlesError> {
        let mut bind = |dmabuf: &'a mut Dmabuf| {
            let buf = self.buffers.iter_mut()
                .find(|buffer| if let Some(dma) = buffer.dmabuf.upgrade() { dma == *dmabuf } else { false })   // identity = Arc::ptr_eq (dmabuf.rs:108-113)
                .map(|buf| Ok(buf.clone()))
                .unwrap_or_else(|| {
                    unsafe { self.egl.make_current()?; }
                    let image = self.egl.display().create_image_from_dmabuf(dmabuf).map_err(GlesError::BindBufferEGLError)?;   // egl/display.rs:725
                    unsafe {
                        let mut rbo = 0; self.gl.GenRenderbuffers(1, &mut rbo); self.gl.BindRenderbuffer(ffi::RENDERBUFFER, rbo);
                        self.gl.EGLImageTargetRenderbufferStorageOES(ffi::RENDERBUFFER, image); self.gl.BindRenderbuffer(ffi::RENDERBUFFER, 0);
                        let mut fbo = 0; self.gl.GenFramebuffers(1, &mut fbo); self.gl.BindFramebuffer(ffi::FRAMEBUFFER, fbo);
                        self.gl.FramebufferRenderbuffer(ffi::FRAMEBUFFER, ffi::COLOR_ATTACHMENT0, ffi::RENDERBUFFER, rbo);
                        let status = self.gl.CheckFramebufferStatus(ffi::FRAMEBUFFER); self.gl.BindFramebuffer(ffi::FRAMEBUFFER, 0);
                        if status != ffi::FRAMEBUFFER_COMPLETE { /* delete fbo, rbo, image */ return Err(GlesError::FramebufferBindingError); }
                        let buf = GlesBuffer { dmabuf: dmabuf.weak(), image, rbo, fbo };
                        self.buffers.push(buf.clone());
                        Ok(buf)
                    }
                })?;
            Ok(GlesTarget(GlesTargetInternal::Image { buf, dmabuf }))
        };
        bind(dmabuf).inspect_err(|_| { if let Err(err) = self.unbind() { warn!(?err, "Failed to unbind on err"); } })
    }
    fn supported_formats(&self) -> Option<FormatSet> { Some(self.egl.display().dmabuf_render_formats().clone()) }   // :1506-1508
}
```
Key structural points: (a) `bind` is **cheap after the first call** — the imported EGLImage/RBO/FBO are cached in `self.buffers` keyed by `WeakDmabuf`; (b) the framebuffer value only holds a *clone of the cache entry* plus the `&'a mut Dmabuf` borrow; (c) eviction happens in `cleanup()` (`:711-722`) when `dmabuf.is_gone()` (`WeakDmabuf::is_gone` = `strong_count()==0`, `dmabuf.rs:460`). For Vulkan: cache `(VkImage, VkDeviceMemory, VkImageView)` per `WeakDmabuf` for the swapchain slots the `DrmCompositor` exports (`slot.export()` is called every frame, `compositor/mod.rs:2183`, and returns the same `Dmabuf` Arc, so ptr-identity caching works).

Other binds: `Bind<EGLSurface>` (`:1425-1429`, trivially wraps), `Bind<GlesTexture>` (`:1511-1515` → `bind_texture` `:651-692`: takes the texture's `sync.write()` lock, `wait_for_all`, creates an FBO with `FramebufferTexture2D`), `Bind<GlesRenderbuffer>` (`:1517-1557`).

### 4.6 `Offscreen` — `mod.rs:1559-1637`
`Offscreen<GlesTexture>::create_buffer(&mut self, format: Fourcc, size: Size<i32, BufferCoord>) -> Result<GlesTexture, GlesError>` (`:1562`): `fourcc_to_gl_formats`, rejects non-8-bit without `Capability::_10Bit`, `TexImage2D(..., null)`, wraps via `GlesTexture::from_raw(self, Some(internal), !has_alpha, tex, size)`.
`Offscreen<GlesRenderbuffer>::create_buffer` (`:1602`): `RenderbufferStorage(RENDERBUFFER, internal, w, h)`.

### 4.7 `ImportMem` — `mod.rs:933-1090`
```rust
const SUPPORTED_MEM_FORMATS_2: &[Fourcc] = &[Fourcc::Abgr8888, Fourcc::Xbgr8888, Fourcc::Argb8888, Fourcc::Xrgb8888];           // :916-921
const SUPPORTED_MEM_FORMATS_3: &[Fourcc] = &[Abgr8888, Xbgr8888, Argb8888, Xrgb8888, Abgr2101010, Xbgr2101010, Abgr16161616f, Xbgr16161616f]; // :922-931

fn import_memory(&mut self, data: &[u8], format: Fourcc, size: Size<i32, BufferCoord>, flipped: bool) -> Result<GlesTexture, GlesError> // :936
    // size check: data.len() >= (w*h) * (get_bpp(format)?/8)  else UnexpectedSize            :943-947
    // format must be in SUPPORTED_MEM_FORMATS_{2,3}                                            :950-956
    // (internal, format, layout) = fourcc_to_gl_formats(format); ES2 downgrades RGBA8->RGBA, RGB8->RGB :959-969
    // GenTextures; TexParameteri WRAP_S/T = CLAMP_TO_EDGE; TexImage2D(TEXTURE_2D,0,internal,w,h,0,format,layout,data) :975-992
    // sync: if Fencing { update_write } else if egl.is_shared() { glFinish }                   :995-1002
    // GlesTextureInternal { format: Some(internal), has_alpha: has_alpha(format), is_external: false, y_inverted: flipped, .. } :1005-1015
fn update_memory(&mut self, texture: &Self::TextureId, data: &[u8], region: Rectangle<i32, BufferCoord>) -> Result<(), Self::Error> // :1023
    // errors: format None -> UnknownPixelFormat; is_external -> UnsupportedPixelLayout; data too small -> UnexpectedSize
    // sync.write(); wait_for_all; PixelStorei(UNPACK_ROW_LENGTH, texture.size.w); UNPACK_SKIP_PIXELS = region.loc.x; UNPACK_SKIP_ROWS = region.loc.y;
    // TexSubImage2D(TEXTURE_2D,0,region.loc.x,region.loc.y,region.size.w,region.size.h,read_format,type_,data.as_ptr())  :1054-1067
    // NOTE: `data` is expected to be the FULL texture-sized image (row length = texture width), region selects the sub-rect.
fn mem_formats(&self) -> Box<dyn Iterator<Item = Fourcc>>   // :1083 — SUPPORTED_MEM_FORMATS_3 if gl_version.major >= 3 else _2
```

### 4.8 `ImportMemWl::import_shm_buffer` — `mod.rs:762-914` (the whole thing matters)
```rust
fn import_shm_buffer(&mut self, buffer: &wl_buffer::WlBuffer, surface: Option<&SurfaceData>, damage: &[Rectangle<i32, BufferCoord>]) -> Result<GlesTexture, GlesError> {
    use crate::wayland::shm::with_buffer_contents;
    type CacheMap = HashMap<ContextId<GlesTexture>, Arc<GlesTextureInternal>>;                 // :775 — per-surface, per-context texture cache
    let mut surface_lock = surface.as_ref().map(|surface_data| {
        surface_data.data_map.get_or_insert_threadsafe(|| Arc::new(Mutex::new(CacheMap::new()))).lock().unwrap()
    });                                                                                        // :777-783
    with_buffer_contents(buffer, |ptr, len, data| {                                            // :785  shm/mod.rs:241 — F: FnOnce(*const u8, usize, BufferData) -> T
        let offset = data.offset; let width = data.width; let height = data.height; let stride = data.stride;   // BufferData: shm/mod.rs:454-465 (all i32, bytes)
        let fourcc = shm_format_to_fourcc(data.format).ok_or(GlesError::UnsupportedWlPixelFormat(data.format))?;
        /* format allowed check vs SUPPORTED_MEM_FORMATS_{2,3} */                              // :793-799
        let has_alpha = has_alpha(fourcc);
        let (mut internal_format, read_format, type_) = fourcc_to_gl_formats(fourcc).ok_or(...)?; // ES2 downgrade as above
        let pixelsize = gl_bpp(read_format, type_).expect(..) / 8;
        assert!((offset + (height - 1) * stride + width * pixelsize as i32) as usize <= len);  // :817
        let mut upload_full = false;
        unsafe { self.egl.make_current()?; }
        let id = self.context_id();
        let texture = GlesTexture(surface_lock.as_ref().and_then(|cache| cache.get(&id).cloned())
            .filter(|texture| texture.size == (width, height).into())                          // reuse only if same size
            .unwrap_or_else(|| { /* GenTextures; upload_full = true; new GlesTextureInternal{ y_inverted: false, is_external: false, egl_images: None, .. }; cache.insert(id, new.clone()) */ }));  // :826-852
        let mut sync_lock = texture.0.sync.write().unwrap();
        unsafe {
            sync_lock.wait_for_all(&self.gl);
            self.gl.BindTexture(ffi::TEXTURE_2D, texture.0.texture);
            self.gl.TexParameteri(ffi::TEXTURE_2D, ffi::TEXTURE_WRAP_S, ffi::CLAMP_TO_EDGE as i32);
            self.gl.TexParameteri(ffi::TEXTURE_2D, ffi::TEXTURE_WRAP_T, ffi::CLAMP_TO_EDGE as i32);
            self.gl.PixelStorei(ffi::UNPACK_ROW_LENGTH, stride / pixelsize as i32);            // :862-863  stride in pixels
            if upload_full || damage.is_empty() {
                self.gl.TexImage2D(ffi::TEXTURE_2D, 0, internal_format as i32, width, height, 0, read_format, type_, ptr.offset(offset as isize) as *const _);  // :867-877
            } else {
                for region in damage.iter() {
                    self.gl.PixelStorei(ffi::UNPACK_SKIP_PIXELS, region.loc.x);
                    self.gl.PixelStorei(ffi::UNPACK_SKIP_ROWS, region.loc.y);
                    self.gl.TexSubImage2D(ffi::TEXTURE_2D, 0, region.loc.x, region.loc.y, region.size.w, region.size.h, read_format, type_, ptr.offset(offset as isize) as *const _); // :883-893
                    self.gl.PixelStorei(ffi::UNPACK_SKIP_PIXELS, 0); self.gl.PixelStorei(ffi::UNPACK_SKIP_ROWS, 0);
                }
            }
            self.gl.PixelStorei(ffi::UNPACK_ROW_LENGTH, 0);
            self.gl.BindTexture(ffi::TEXTURE_2D, 0);
            if self.capabilities.contains(&Capability::Fencing) { sync_lock.update_write(&self.gl); } else if self.egl.is_shared() { self.gl.Finish(); }
        }
        std::mem::drop(sync_lock);
        Ok(texture)
    }).map_err(GlesError::BufferAccessError)?
}
```
Semantics to preserve in Vulkan: (1) the texture is looked up in `SurfaceData::data_map` keyed by `ContextId` — this is the mechanism that makes *subsequent commits* incremental: `import_surface` only calls `import_buffer` when its own `data.textures` entry is vacant (`utils/wayland.rs:505`), but on buffer-size-preserving commits the shm path is re-entered with the accumulated `damage` (`data.damage_since(last_commit)`, `:504`); (2) `damage` empty ⇒ full upload, else `TexSubImage2D` per rect; (3) the client memory is only valid inside the `with_buffer_contents` closure (SIGBUS-guarded), so all copies (`vkCmdCopyBufferToImage` from a staging buffer, or a host-visible linear image memcpy) must complete their **CPU read** inside the closure; (4) row pitch = `stride` bytes, first pixel at `ptr + offset`.

### 4.9 `ImportDma` + dmabuf texture cache — `mod.rs:1166-1266`
```rust
impl ImportDma for GlesRenderer {
    fn import_dmabuf(&mut self, buffer: &Dmabuf, _damage: Option<&[Rectangle<i32, BufferCoord>]>) -> Result<GlesTexture, GlesError> {   // :1169
        if !self.extensions.iter().any(|ext| ext == "GL_OES_EGL_image") { return Err(GlesError::GLExtensionNotSupported(&["GL_OES_EGL_image"])); }
        self.existing_dmabuf_texture(buffer)?.map(Ok).unwrap_or_else(|| {
            let is_external = !self.egl.dmabuf_render_formats().contains(&buffer.format());      // :1180 — external (YUV/odd modifier) if not renderable
            let image = self.egl.display().create_image_from_dmabuf(buffer).map_err(GlesError::BindBufferEGLError)?;
            let tex = self.import_egl_image(image, is_external, None)?;
            let format = fourcc_to_gl_formats(buffer.format().code).map(|(internal, _, _)| internal).unwrap_or(ffi::RGBA8);
            let has_alpha = has_alpha(buffer.format().code);
            let texture = GlesTexture(Arc::new(GlesTextureInternal { texture: tex, sync: RwLock::default(), format: Some(format), has_alpha, is_external,
                y_inverted: buffer.y_inverted(), size: buffer.size(), egl_images: Some(vec![image]), destruction_callback_sender: self.destruction_callback_sender.clone() }));
            self.dmabuf_cache.insert(buffer.weak(), texture.clone());                              // :1203
            Ok(texture)
        })
    }
    fn dmabuf_formats(&self) -> FormatSet { self.egl.dmabuf_texture_formats().clone() }           // :1208 (import set, egl/display.rs:598)
    fn has_dmabuf_format(&self, format: Format) -> bool { self.egl.dmabuf_texture_formats().contains(&format) }  // :1212
}
#[cfg(feature = "wayland_frontend")] impl ImportDmaWl for GlesRenderer {}                          // :1218

fn existing_dmabuf_texture(&self, buffer: &Dmabuf) -> Result<Option<GlesTexture>, GlesError> {     // :1222-1236
    let Some(texture) = self.dmabuf_cache.get(&buffer.weak()) else { return Ok(None) };
    if let Some(egl_images) = texture.0.egl_images.as_ref() {
        if egl_images[0] == ffi_egl::NO_IMAGE_KHR { return Ok(None); }
        let tex = Some(texture.0.texture);
        self.import_egl_image(egl_images[0], texture.0.is_external, tex)?;   // re-binds EGLImage to the texture (glEGLImageTargetTexture2DOES) on every hit
    }
    Ok(Some(texture.clone()))
}
fn import_egl_image(&self, image: EGLImage, is_external: bool, tex: Option<u32>) -> Result<u32, GlesError> // :1239-1265: target = TEXTURE_EXTERNAL_OES if is_external else TEXTURE_2D; BindTexture; EGLImageTargetTexture2DOES(target, image)
```
Cache semantics: `HashMap<WeakDmabuf, GlesTexture>` — `WeakDmabuf: Hash/Eq` by `Weak::as_ptr` (`dmabuf.rs:116-135`), so identity is the `Arc<DmabufInternal>` allocation; a weak key can be looked up with `buffer.weak()` of a live `Dmabuf`. Eviction: `cleanup()` (`:707`) runs `self.dmabuf_cache.retain(|entry, _tex| !entry.is_gone())` at the end of every frame and in `cleanup_texture_cache`. The `damage` parameter is ignored for dmabufs (GPU memory is shared; no upload). The texture keeps `GlesTexture` (Arc) alive in the cache until the client's `Dmabuf` is dropped — for Vulkan: cache `Arc<VkImage+memory+view+format>` keyed by `WeakDmabuf`; import once with `VkImageDrmFormatModifierExplicitCreateInfoEXT` + `VkImportMemoryFdInfoKHR` (dup the plane fds via `dmabuf.handles()`, `dmabuf.rs:235`, plus `offsets()`/`strides()` :240/:245 into `VkSubresourceLayout` per plane) and let `retain(!is_gone)` free it.

Dmabuf API you need (`src/backend/allocator/dmabuf.rs`): `Dmabuf(Arc<DmabufInternal>)` :88; `impl Buffer for Dmabuf { size(), format() -> Format{code, modifier} }` :137-150; `num_planes()` :230; `handles() -> impl Iterator<Item=BorrowedFd>` :235; `offsets()`, `strides()` :240/:245; `has_modifier()` :250; `y_inverted()` :255; `weak()` :260; `map_plane(idx, DmabufMappingMode) -> DmabufMapping{ptr(),length()}` :299; `sync_plane(idx, DmabufSyncFlags{READ,WRITE,START,END})` :332; `WeakDmabuf::upgrade()/is_gone()` :454/:460.

### 4.10 `ImportEgl` — `mod.rs:1097-1164` (only with `backend_egl`+`use_system_lib`)
`bind_wl_display(&mut self, display: &DisplayHandle) -> Result<(), egl::Error>`, `unbind_wl_display`, `egl_reader(&self) -> Option<&EGLBufferReader>`, `import_egl_buffer(...)` — creates a non-cached texture from `egl_buffer_contents`. Pixman's stub (`pixman/mod.rs:1095-1117`) returns `Err(egl::Error::NoEGLDisplayBound)` / `None` / `Err(PixmanError::Unsupported)`. Copy Pixman's stub if that feature is on.

### 4.11 `ExportMem` — `mod.rs:1268-1423`
```rust
impl ExportMem for GlesRenderer {
    type TextureMapping = GlesMapping;
    fn copy_framebuffer(&mut self, target: &GlesTarget<'_>, region: Rectangle<i32, BufferCoord>, fourcc: Fourcc) -> Result<GlesMapping, GlesError> // :1273
        // make_current(target); (_, has_alpha) = target.0.format(); (_, format, layout) = fourcc_to_gl_formats(fourcc)
        // GenBuffers(pbo); BindBuffer(PIXEL_PACK_BUFFER); BufferData(size = w*h*bpp, null, STREAM_READ); ReadBuffer(BACK|COLOR_ATTACHMENT0); ReadPixels(region..., format, layout, null); GetError()
        // INVALID_ENUM|INVALID_OPERATION -> UnsupportedPixelFormat(fourcc)
    fn can_read_texture(&mut self, texture: &Self::TextureId) -> Result<bool, GlesError> { Ok(self.bind_texture(texture).is_ok()) } // :1328
    fn copy_texture(&mut self, texture: &Self::TextureId, region: Rectangle<i32, BufferCoord>, fourcc: Fourcc) -> Result<GlesMapping, GlesError> // :1335 — bind_texture then same PBO readback
    fn map_texture<'a>(&mut self, texture_mapping: &'a GlesMapping) -> Result<&'a [u8], GlesError> // :1390 — lazily MapBufferRange(PIXEL_PACK_BUFFER, 0, w*h*4, MAP_READ_BIT), cached in AtomicPtr; unmapped+deleted via CleanupResource::Mapping on Drop
}
```
(`len = size.w * size.h * 4` at `:1399` — hard-coded 4 bpp even for 16F; a known simplification.)

### 4.12 `Blit` / `BlitFrame` — `mod.rs:1639-1760`
`Blit::blit(&mut self, src_target: &GlesTarget<'_>, dst_target: &mut GlesTarget<'_>, src: Rectangle<i32, Physical>, dst: Rectangle<i32, Physical>, filter: TextureFilter) -> Result<(), GlesError>` (`:1672`): requires GLES 3.0; binds READ_FRAMEBUFFER/DRAW_FRAMEBUFFER from the two targets and calls `glBlitFramebuffer(src.x0,y0,x1,y1, dst.x0,y0,x1,y1, COLOR_BUFFER_BIT, LINEAR|NEAREST)`; `INVALID_OPERATION` → `BlitError`.
`impl<'buffer> BlitFrame<GlesTarget<'buffer>> for GlesFrame<'_, 'buffer>` (`:1639-1667`): `blit_to`/`blit_from` delegate to `self.renderer.blit(...)` then re-`make_current` the frame's own target. Vulkan: `vkCmdBlitImage2` with `VK_FILTER_LINEAR/NEAREST`.

### 4.13 Resource cleanup — `mod.rs:706-753`
All GPU handles are freed through an mpsc channel drained by `cleanup()` (called from `finish_internal`, `unbind`, `cleanup_texture_cache`). This lets `GlesTexture: Send + Sync` be dropped on any thread while GL deletion happens on the renderer thread. Vulkan analogue: a deferred-destruction queue keyed by the fence/timeline value of the last submission that used the resource.

---

## 5. The rendering math

### 5.1 Output projection — `render()` `mod.rs:2065-2090`
```rust
// Handle the width/height swap when the output is rotated by 90°/270°.
if let Transform::_90 | Transform::_270 | Transform::Flipped90 | Transform::Flipped270 = transform {
    mem::swap(&mut output_size.w, &mut output_size.h);
}
// replicate glOrtho(0, width, 0, height, 1, 1);
let mut renderer = Matrix3::<f32>::identity();
let t = Matrix3::<f32>::identity();
let x = 2.0 / (output_size.w as f32);
let y = 2.0 / (output_size.h as f32);
// Rotation & Reflection
renderer[0][0] = x * t[0][0];
renderer[1][0] = x * t[0][1];
renderer[0][1] = y * -t[1][0];
renderer[1][1] = y * -t[1][1];
//Translation
renderer[2][0] = -(1.0f32.copysign(renderer[0][0] + renderer[1][0]));
renderer[2][1] = -(1.0f32.copysign(renderer[0][1] + renderer[1][1]));
// We account for OpenGLs coordinate system here
let flip180 = Matrix3::new(1.0, 0.0, 0.0, 0.0, -1.0, 0.0, 0.0, 0.0, 1.0);
let current_projection = flip180 * transform.matrix() * renderer;
```
Net effect: `renderer` maps pixel coords (0..w, 0..h, y-down) to NDC with y-up (`[1][1] = -2/h`, translation `(-1, +1)`), then `transform.matrix()` rotates/flips in NDC, then `flip180` (y negate) converts to GL's y-up framebuffer convention. **Vulkan has y-down NDC**, so the last `flip180` factor is dropped (or equivalently: keep the math and set a negative-height viewport). The `size` stored in the frame is the *post-swap* size, used as the `dst` for `clear`.

### 5.2 Texture-coordinate matrix — `build_texture_mat` `mod.rs:2979-3022`
```rust
fn build_texture_mat(src: Rectangle<f64, BufferCoord>, dest: Rectangle<i32, Physical>, texture: Size<i32, BufferCoord>, transform: Transform) -> Matrix3<f32> {
    let dst_src_size = transform.transform_size(src.size);
    let scale = dst_src_size.to_f64() / dest.size.to_f64();
    let mut tex_mat = Matrix3::<f32>::identity();
    // first bring the damage into src scale
    tex_mat = Matrix3::from_nonuniform_scale(scale.x as f32, scale.y as f32) * tex_mat;
    // then compensate for the texture transform
    let transform_mat = transform.matrix();
    let translation = match transform {
        Transform::Normal     => Matrix3::identity(),
        Transform::_90        => Matrix3::from_translation(Vector2::new(0f32, dst_src_size.w as f32)),
        Transform::_180       => Matrix3::from_translation(Vector2::new(dst_src_size.w as f32, dst_src_size.h as f32)),
        Transform::_270       => Matrix3::from_translation(Vector2::new(dst_src_size.h as f32, 0f32)),
        Transform::Flipped    => Matrix3::from_translation(Vector2::new(dst_src_size.w as f32, 0f32)),
        Transform::Flipped90  => Matrix3::identity(),
        Transform::Flipped180 => Matrix3::from_translation(Vector2::new(0f32, dst_src_size.h as f32)),
        Transform::Flipped270 => Matrix3::from_translation(Vector2::new(dst_src_size.h as f32, dst_src_size.w as f32)),
    };
    tex_mat = transform_mat * tex_mat;
    tex_mat = translation * tex_mat;
    // now we can add the src crop loc, the size already done implicit by the src size
    tex_mat = Matrix3::from_translation(Vector2::new(src.loc.x as f32, src.loc.y as f32)) * tex_mat;
    // at last we have to normalize the values for UV space
    tex_mat = Matrix3::from_nonuniform_scale((1.0f64 / texture.w as f64) as f32, (1.0f64 / texture.h as f64) as f32) * tex_mat;
    tex_mat
}
```
Input space of `tex_mat` is **dest-local pixel coordinates** `(0..dest.w, 0..dest.h)`; output is UV in `[0,1]`. The unit tests at `:3030-3240` pin down the corner mapping for every `Transform` (e.g. `_90`: top-left → (0,1), top-right → (0,0), bottom-right → (1,0), bottom-left → (1,1)); reuse them as your Vulkan test vectors. Y-inversion is applied on top (`:2514-2516`):
```rust
let mut tex_mat = build_texture_mat(src, dest, tex_size, transform);
if texture.0.y_inverted { tex_mat = Matrix3::new(1.0, 0.0, 0.0, 0.0, -1.0, 0.0, 0.0, 0.0, 1.0) * tex_mat; }
```
(For Vulkan you must ALSO account for the fact that GL samples a TexImage2D/EGLImage with row 0 at v=0 while dmabufs are top-down; a dmabuf import in GL gets `y_inverted: buffer.y_inverted()` from the `Y_INVERT` flag. In Vulkan a top-down image sampled with v=0 at row 0 is the natural case, so the y-flip for GL-texture convention disappears and only the explicit `Y_INVERT` flag flip remains.)

### 5.3 Damage → instances (clipping to `dest`) — `render_texture_from_to` `mod.rs:2500-2545`
```rust
let mut mat = Matrix3::<f32>::identity();
// dest position and scale
mat = mat * Matrix3::from_translation(Vector2::new(dest.loc.x as f32, dest.loc.y as f32));
let tex_size = texture.size(); let src_size = src.size;
if src_size.is_empty() || tex_size.is_empty() { return Ok(()); }
...
let render_texture = |renderer: &mut Self, damage: &[Rectangle<i32, Physical>]| {
    let instances = damage.iter().flat_map(|rect| {
        let dest_size = dest.size;
        let rect_constrained_loc = rect.loc.constrain(Rectangle::from_size(dest_size));
        let rect_clamped_size = rect.size.clamp((0, 0), (dest_size.to_point() - rect_constrained_loc).to_size());
        let rect = Rectangle::new(rect_constrained_loc, rect_clamped_size);
        [ rect.loc.x as f32, rect.loc.y as f32, rect.size.w as f32, rect.size.h as f32 ]   // vert_position = (offset.xy, scale.zw) in dest-local pixels
    });
    renderer.render_texture(texture, tex_mat, mat, Some(instances), alpha, program, additional_uniforms)
};
```
Each damage rect (dest-relative) is clamped into `[0,dest.size]` and becomes one instance of the unit quad `INSTANCED_VERTS = [1,0, 0,0, 1,1, 0,1]` (`:2153`, TRIANGLE_STRIP) — the vertex shader does `position = vert * scale(vert_position.zw) + vert_position.xy`, `v_coords = (tex_matrix * position).xy`, `gl_Position = matrix * position` (`texture.vert:19-23`) where `matrix = current_projection * translate(dest.loc)` (`:2678`). Without instancing (ES2) the same 4 floats are replicated for 6 vertices and drawn as `TRIANGLES` (`:2645-2661`, `TRIANGLE_VERTS` `:2162-2197`). No scissor per rect. Vulkan: one instanced draw (push-constant or SSBO of `vec4` per rect) with `VK_PRIMITIVE_TOPOLOGY_TRIANGLE_STRIP`, or use `vkCmdSetScissor`+full quad; the clamped rect list is the thing to preserve.

`draw_solid` (`:2367-2478`) is identical except the instance offset is `dest.loc + rect.loc` (absolute, `:2393-2394`) and `mat = current_projection` (no dest translation), using `solid.vert`/`solid.frag` (`uniform vec4 color; gl_FragColor = color;`).

### 5.4 Opaque/non-opaque split — `mod.rs:2547-2607`
```rust
let is_implicit_opaque = !texture.0.has_alpha && alpha == 1f32;
if is_implicit_opaque && program.is_none() && self.tex_program_override.is_none() {
    opaque_damage.extend_from_slice(damage);
} else if alpha != 1f32 || opaque_regions.is_empty() {
    non_opaque_damage.extend_from_slice(damage);
} else {
    non_opaque_damage.extend_from_slice(damage);
    opaque_damage.extend_from_slice(damage);
    non_opaque_damage = Rectangle::subtract_rects_many_in_place(non_opaque_damage, opaque_regions.iter().copied());
    opaque_damage     = Rectangle::subtract_rects_many_in_place(opaque_damage, non_opaque_damage.iter().copied());
}
// non-opaque: rendered with blending on; opaque: gl.Disable(BLEND) ... Enable(BLEND); BlendFunc(ONE, ONE_MINUS_SRC_ALPHA)
```
`opaque_regions` are dest-relative like `damage`. Rationale in source comment (`:2547-2550`): disabling blending for opaque parts avoids read-back on tile-based GPUs. In Vulkan use two pipelines (blend on / blend off) or `VK_EXT_extended_dynamic_state3` color-blend-enable.

---

## 6. `wait()` — `Renderer::wait` `mod.rs:2108-2140`
```rust
fn wait(&mut self, sync: &SyncPoint) -> Result<(), Self::Error> {
    unsafe { self.egl.make_current()?; }
    let display = self.egl_context().display();
    // if the sync point holds a EGLFence we can try to directly insert it in our context
    if let Some(fence) = sync.get::<EGLFence>() { if fence.wait(display).is_ok() { return Ok(()); } }
    // alternative we try to create a temporary fence out of the native fence if available and try to insert it in our context
    if let Some(native) = EGLFence::supports_importing(display).then(|| sync.export()).flatten() {
        if let Ok(fence) = EGLFence::import(display, native) { if fence.wait(display).is_ok() { return Ok(()); } }
    }
    // if everything above failed we can only block until the sync point has been reached
    sync.wait().map_err(|_| GlesError::SyncInterrupted)
}
```
Three tiers: (1) same-API fence → GPU-side wait; (2) foreign fence with a native fd → import as sync_file and GPU-side wait; (3) CPU block. `Frame::wait` delegates to this (`:2297`). Vulkan: (1) `sync.get::<VulkanFence>()` → add to the next submit's wait list; (2) `sync.export()` → `vkImportSemaphoreFdKHR` (SYNC_FD, temporary import) into a binary semaphore and wait on it in the next submit; (3) `sync.wait()`.
Pixman only does tier 3: `sync.wait().map_err(|_| PixmanError::SyncInterrupted)` (`pixman/mod.rs:647-649, 878-880`).

---

## 7. Formats, filtering, blending

### 7.1 Fourcc ↔ GL mapping — `gles/format.rs`
```rust
/// Returns (internal_format, read_format, type)                                  // :10-27
pub const fn fourcc_to_gl_formats(value: Fourcc) -> Option<(GLenum, GLenum, GLenum)> {
    let Some(value) = (if has_alpha(value) { Some(value) } else { get_transparent(value) }) else { return None };   // X-formats are mapped to their A-format
    match value {
        Fourcc::Abgr8888      => Some((ffi::RGBA8,    ffi::RGBA,     ffi::UNSIGNED_BYTE)),
        Fourcc::Argb8888      => Some((ffi::BGRA_EXT, ffi::BGRA_EXT, ffi::UNSIGNED_BYTE)),
        Fourcc::Abgr2101010   => Some((ffi::RGB10_A2, ffi::RGBA,     ffi::UNSIGNED_INT_2_10_10_10_REV)),
        Fourcc::Abgr16161616f => Some((ffi::RGBA16F,  ffi::RGBA,     ffi::HALF_FLOAT)),
        _ => None,
    }
}
pub const fn gl_internal_format_to_fourcc(format: GLenum) -> Option<Fourcc>   // :29-38  RGBA|RGBA8->Abgr8888, BGRA_EXT->Argb8888, RGB8->Bgr888, RGB10_A2->Abgr2101010, RGBA16F->Abgr16161616f
pub const fn gl_read_format_to_fourcc(format: GLenum, type_: GLenum) -> Option<Fourcc> // :41-50
pub const fn gl_read_for_internal(format: GLenum) -> Option<(GLenum, GLenum)>    // :53-62
pub const fn gl_bpp(format: GLenum, type_: GLenum) -> Option<usize>              // :65-74  RGB/UB=24, RGBA|BGRA/UB=32, RGBA/2_10_10_10=32, RGBA/HALF=64
```
Vulkan equivalents: `Argb8888`→`VK_FORMAT_B8G8R8A8_UNORM`, `Abgr8888`→`VK_FORMAT_R8G8B8A8_UNORM`, `Abgr2101010`→`VK_FORMAT_A2B10G10R10_UNORM_PACK32`, `Abgr16161616f`→`VK_FORMAT_R16G16B16A16_SFLOAT`; `X*` variants use the same VkFormat with alpha ignored (`has_alpha=false` → `NO_ALPHA` shader variant, §7.4).

### 7.2 shm formats accepted by Gles
`mem_formats()` = `SUPPORTED_MEM_FORMATS_3` on GLES ≥3 (`Abgr8888, Xbgr8888, Argb8888, Xrgb8888, Abgr2101010, Xbgr2101010, Abgr16161616f, Xbgr16161616f`) else `SUPPORTED_MEM_FORMATS_2` (the four 8-bit ones). `shm_formats()` is the trait default `mem_formats().flat_map(fourcc_to_shm_format)` (`renderer/mod.rs:478-480`), so wl_shm advertises `Argb8888, Xrgb8888, Abgr8888, Xbgr8888` (+ `Abgr2101010, Xbgr2101010, Abgr16161616f, Xbgr16161616f` on ES3). Required at init: `GL_EXT_texture_format_BGRA8888` (`:558-562`) and `GL_EXT_unpack_subimage` on ES2 (`:565-567`) for strided uploads.

### 7.3 dmabuf format sets
- `ImportDma::dmabuf_formats()` → `EGLDisplay::dmabuf_texture_formats()` (import set; `egl/display.rs:598`).
- `Bind<Dmabuf>::supported_formats()` → `EGLDisplay::dmabuf_render_formats()` (render-target set; `:593`).
- `is_external` decision for imported textures: `!dmabuf_render_formats().contains(&format)` (`gles/mod.rs:1180`).
Pixman uses the single constant list `SUPPORTED_FORMATS` (`pixman/mod.rs:44-63`: `Rgb565`(LE), `Xrgb8888, Argb8888, Xbgr8888, Abgr8888, Rgbx8888, Rgba8888, Bgrx8888, Bgra8888`, and the four 2101010 (LE)), each paired with `DrmModifier::Linear`, for `dmabuf_formats`, both `supported_formats` and `mem_formats` (`:1183-1196, 1231-1243, 1267-1279, 974-976`). `FormatSet` is `Arc<IndexSet<Format>>` with `FromIterator<Format>` (`allocator/format.rs:373, 445`), `contains(&Format)` (:395), `iter()` (:388), `intersection()` (:400). For Vulkan build these from `vkGetPhysicalDeviceFormatProperties2` + `VkDrmFormatModifierPropertiesListEXT`: texture set = modifiers with `SAMPLED_IMAGE` feature, render set = modifiers with `COLOR_ATTACHMENT` feature.

### 7.4 Filtering, alpha, blending, tint
- `TextureFilter` → GL: `min_filter` → `TEXTURE_MIN_FILTER`, `max_filter` → `TEXTURE_MAG_FILTER`, `Nearest→NEAREST`, `Linear→LINEAR`, set on every draw (`:2706-2721`). Defaults `Linear/Linear` (`:630-631`). Wrap = `CLAMP_TO_EDGE` set at upload (`:859-861`). Vulkan: 4 `VkSampler`s (min×mag) with `CLAMP_TO_EDGE`; pick per draw.
- Blend: `glBlendFunc(ONE, ONE_MINUS_SRC_ALPHA)` — **premultiplied alpha**. Fragment shader multiplies the sampled (premultiplied) colour by `alpha` uniformly (`texture.frag:27-29`): `color = color * alpha;` and for `NO_ALPHA` (X-formats): `color = vec4(color.rgb, 1.0) * alpha;`. `Color32F` for `draw_solid`/`clear` is documented premultiplied (`color.rs:3`); `WaylandSurfaceRenderElement` passes `color * self.alpha` (`surface.rs:401`). Vulkan blend state: `srcColor=ONE, dstColor=ONE_MINUS_SRC_ALPHA, srcAlpha=ONE, dstAlpha=ONE_MINUS_SRC_ALPHA`.
- Shader variant selection (`shaders/implicit/mod.rs:45-62`): `variant_for_format(format, has_alpha)`: any known 2D format → `variants[0]` if `has_alpha` else `variants[1]` (`NO_ALPHA`); `None` (external) → `variants[2]` (`EXTERNAL`). Each variant has a `normal` and `debug` program (`DEBUG_FLAGS` define adds `uniform float tint`; `if (tint == 1.0) color = vec4(0.0, 0.2, 0.0, 0.2) + color * 0.8;` `texture.frag:32-35`).
- `DebugFlags::TINT` → `tint = 1.0` uniform when `debug_flags` non-empty (`:2729-2736`). Pixman does a second `composite32(Over, &self.tint /* Solid [0,0.2,0,0.2] */)` (`pixman/mod.rs:626-636, 706`).

### 7.5 Shaders (verbatim, `gles/shaders/implicit/`)
```glsl
// texture.vert
#version 100
uniform mat3 matrix; uniform mat3 tex_matrix;
attribute vec2 vert; attribute vec4 vert_position;
varying vec2 v_coords;
mat2 scale(vec2 scale_vec){ return mat2(scale_vec.x, 0.0, 0.0, scale_vec.y); }
void main() {
    vec2 vert_transform_translation = vert_position.xy;
    vec2 vert_transform_scale = vert_position.zw;
    vec3 position = vec3(vert * scale(vert_transform_scale) + vert_transform_translation, 1.0);
    v_coords = (tex_matrix * position).xy;
    gl_Position = vec4(matrix * position, 1.0);
}
// texture.frag
#version 100
//_DEFINES_
#if defined(EXTERNAL)
#extension GL_OES_EGL_image_external : require
#endif
precision mediump float;
#if defined(EXTERNAL)
uniform samplerExternalOES tex;
#else
uniform sampler2D tex;
#endif
uniform float alpha; varying vec2 v_coords;
#if defined(DEBUG_FLAGS)
uniform float tint;
#endif
void main() {
    vec4 color = texture2D(tex, v_coords);
#if defined(NO_ALPHA)
    color = vec4(color.rgb, 1.0) * alpha;
#else
    color = color * alpha;
#endif
#if defined(DEBUG_FLAGS)
    if (tint == 1.0) color = vec4(0.0, 0.2, 0.0, 0.2) + color * 0.8;
#endif
    gl_FragColor = color;
}
// solid.vert: uniform mat3 matrix; attribute vec2 vert; attribute vec4 position; gl_Position = vec4(matrix * vec3(vert * scale(position.zw) + position.xy, 1.0), 1.0);
// solid.frag: uniform vec4 color; gl_FragColor = color;
```
Uniform helpers (`gles/uniform.rs`): `UniformType` (:7), `UniformDesc{location,type_}` (:54), `Uniform<'a>{name: Cow<str>, value: UniformValue}` (:63), `UniformName<'a>{name, type_}` (:72), `UniformValue` (:133), `unsafe fn set(&self, gl, desc) -> Result<(), GlesError>` (:271, type-checked, `UniformTypeMismatch`). Only needed if you replicate custom shader programs (`compile_custom_texture_shader` `:1969`, `compile_custom_pixel_shader` `:1840`, `GlesFrame::render_pixel_shader_to` `:2797`, `override_default_tex_program` `:2351`) — none of the DRM pipeline requires them.

---

## 8. PixmanRenderer — the minimal reference (`src/backend/renderer/pixman/mod.rs`)

### 8.1 Types
```rust
pub struct PixmanTarget<'a>(PixmanTargetInternal<'a>);                                     // :67
enum PixmanTargetInternal<'a> { Dmabuf { dmabuf: &'a Dmabuf, image: PixmanImage }, Image(&'a mut pixman::Image<'static, 'static>) } // :69-72
impl Texture for PixmanTarget<'_> { width/height/size from dmabuf or image; format() -> Some(dmabuf.format().code) | DrmFourcc::try_from(image.format()).ok() } // :74-102
struct PixmanDmabufMapping { dmabuf: WeakDmabuf, _mapping: DmabufMapping }                  // :105
struct PixmanImageInner { buffer: Option<WlBuffer>, dmabuf: Option<PixmanDmabufMapping>, image: Mutex<Image<'static,'static>>, _flipped: bool } // :111-117
struct PixmanImage(Arc<PixmanImageInner>);                                                  // :120
pub struct PixmanTexture(PixmanImage);                                                      // :143
impl From<pixman::Image<'static,'static>> for PixmanTexture                                 // :145
struct DmabufReadGuard { dmabuf: Dmabuf }  // :158 — new(): sync_plane(0, START|READ); Drop: sync_plane(0, END|READ)
pub struct PixmanFrame<'frame, 'buffer> { renderer: &'frame mut PixmanRenderer, target: &'frame mut PixmanTarget<'buffer>, transform: Transform, output_size: Size<i32, Physical>, size: Size<i32, Physical>, finished: AtomicBool } // :269-278
pub struct PixmanRenderer { downscale_filter: TextureFilter, upscale_filter: TextureFilter, debug_flags: DebugFlags, tint: pixman::Solid<'static>, buffers: Vec<PixmanImage>, dmabuf_cache: Vec<PixmanImage> } // :692-701
pub fn PixmanRenderer::new() -> Result<Self, PixmanError>                                   // :705
pub struct PixmanMapping(pixman::Image<'static, 'static>);  impl TextureMapping { fn flipped(&self) -> bool { false } } // :981, :997-1001
```
Error (`pixman/error.rs:14-64`): `PixmanError { UnsupportedNumberOfPlanes, UnsupportedPixelFormat(DrmFourcc), UnsupportedModifier(DrmModifier), UnsupportedWlPixelFormat(wl_shm::Format), IncompleteBuffer{expected,actual}, BufferAccessError(#[from] shm::BufferAccessError), ImportFailed, BufferDestroyed, Map(#[from] DmabufMappingFailed), Sync(#[from] DmabufSyncFailed), Failed(#[from] pixman::OperationFailed), NoTargetBound, Unsupported, SyncInterrupted }`; `From<PixmanError> for SwapBuffersError`: `SyncInterrupted → TemporaryFailure`, everything else `ContextLost` (`:66-74`).

### 8.2 `RendererSuper` / `Renderer` — `:810-886`
```rust
impl RendererSuper for PixmanRenderer { type Error = PixmanError; type TextureId = PixmanTexture; type Framebuffer<'buffer> = PixmanTarget<'buffer>; type Frame<'frame, 'buffer> = PixmanFrame<'frame, 'buffer> where 'buffer: 'frame; }
impl Renderer for PixmanRenderer {
    fn context_id(&self) -> ContextId<PixmanTexture> { static CONTEXT_ID: LazyLock<ContextId<PixmanTexture>> = LazyLock::new(ContextId::new); CONTEXT_ID.clone() } // :821-827
    fn downscale_filter / upscale_filter / set_debug_flags / debug_flags                       // :829-845
    fn render<'frame, 'buffer>(&'frame mut self, target: &'frame mut PixmanTarget<'buffer>, output_size: Size<i32, Physical>, dst_transform: Transform) -> Result<PixmanFrame<'frame, 'buffer>, Self::Error> where 'buffer: 'frame {
        self.cleanup();                                                                       // evict dead dmabufs from both caches (:790-807)
        if let PixmanTargetInternal::Dmabuf { dmabuf, .. } = &target.0 { dmabuf.sync_plane(0, DmabufSyncFlags::START | DmabufSyncFlags::READ | DmabufSyncFlags::WRITE).map_err(PixmanError::Sync)?; }
        Ok(PixmanFrame { renderer: self, target, transform: dst_transform, output_size, size: dst_transform.transform_size(output_size), finished: AtomicBool::new(false) })
    }                                                                                         // :848-877
    fn wait(&mut self, sync: &SyncPoint) -> Result<(), Self::Error> { sync.wait().map_err(|_| PixmanError::SyncInterrupted) } // :878
    fn cleanup_texture_cache(&mut self) -> Result<(), Self::Error> { self.cleanup(); Ok(()) } // :882
}
```
Note `size` (post-transform) vs `output_size` (pre-transform) — the clip region uses `output_size` (framebuffer pixels) while damage rects are in output-space and are converted with `self.transform.transform_rect_in(rect, &self.size)` (`:309, :562`).

### 8.3 `Frame for PixmanFrame` — `:354-655`
```rust
fn clear(&mut self, color: Color32F, at: &[Rectangle<i32, Physical>]) { self.draw_solid_color(Rectangle::from_size(self.size), at, color, Operation::Src, DebugFlags::empty()) } // :364
fn draw_solid(&mut self, dst, damage, color) { let op = if color.is_opaque() { Operation::Src } else { Operation::Over }; self.draw_solid_color(dst, damage, color, op, self.renderer.debug_flags) } // :375
fn render_texture_from_to(&mut self, texture, src: Rectangle<f64, BufferCoords>, dst: Rectangle<i32, Physical>, damage, _opaque_regions, src_transform: Transform, alpha: f32) // :390-641
fn transformation(&self) -> Transform { self.transform }   // :643
fn wait(&mut self, sync) { sync.wait().map_err(|_| PixmanError::SyncInterrupted) } // :647
fn finish(mut self) -> Result<SyncPoint, Self::Error> { self.finish_internal() }    // :652
```
`draw_solid_color` (`:281-351`) — the clip-region pattern:
```rust
let solid = pixman::Solid::new(color.components())...;
let mut clip_region = pixman::Region32::init_rect(0, 0, self.output_size.w as u32, self.output_size.h as u32);
let damage_boxes = damage.iter().copied().map(|mut rect| {
    rect.loc += dst.loc;                                                    // damage is dst-relative
    let rect = self.transform.transform_rect_in(rect, &self.size);         // into framebuffer orientation
    let p1 = rect.loc; let p2 = p1 + rect.size.to_point();
    pixman::Box32 { x1: p1.x, y1: p1.y, x2: p2.x, y2: p2.y }
}).collect::<Vec<_>>();
clip_region = clip_region.intersect(&pixman::Region32::init_rects(&damage_boxes));
target_image.set_clip_region32(Some(&clip_region))?;
target_image.composite32(op, &solid, None, (0, 0), (0, 0), (0, 0), (target_image.width() as i32, target_image.height() as i32));
/* optional TINT composite */
target_image.set_clip_region32(None)?;
```
`render_texture_from_to` (`:390-641`): (1) `src_transform = src_transform.invert()` (`:415`, comment: "Our renderer works with clock-wise rotation, but the scr_transform in contrast to the output transform is specified counter-clock-wise"); (2) `src.to_i32_up()`; (3) 64-arm table composing `(src_transform, self.transform) -> image_transform` (`:419-484`); (4) `dst = self.transform.transform_rect_in(dst, &self.size)`; (5) if any transform/scale: builds `pixman::Transform` = `translate(-dst.loc) · scale(dst_src_size/dst.size) · rotate(cos,sin) · [scale(-1,1) if flipped] · translate(x,y) · translate(src.loc)` with the per-transform `(cos,sin,x,y)` table (`:503-512`); (6) clip = `output_size ∩ dst ∩ transformed damage` (`:547-577`); (7) filter = `upscale_filter` only (`Linear→Bilinear`, `Nearest→Nearest`), `Repeat::None`; (8) `op = Over if has_alpha(format) else Src`; (9) `alpha != 1` → mask = `Solid([0,0,0,alpha])`; (10) `composite32(op, src_image, mask, ...)`. `_opaque_regions` are ignored — this is legal: opaque regions are an optimisation hint only.

`finish_internal` (`:659-675`): idempotent via `finished.swap(true)`; for a dmabuf target `dmabuf.sync_plane(0, END | READ | WRITE)`; returns `SyncPoint::signaled()` (CPU rendering is complete). `Drop for PixmanFrame` (`:677-688`) calls it and `wait()`s.

### 8.4 `Bind<Dmabuf>` — the "framebuffer is a cached import + a borrow" pattern — `:1201-1244`
```rust
impl Bind<Dmabuf> for PixmanRenderer {
    fn bind<'a>(&mut self, target: &'a mut Dmabuf) -> Result<PixmanTarget<'a>, Self::Error> {
        let existing_image = self.buffers.iter().find(|image| image.0.dmabuf.as_ref().and_then(|map| map.dmabuf.upgrade().map(|buf| buf == *target)).unwrap_or(false)).cloned();
        let image = if let Some(image) = existing_image { image } else {
            let image = self.import_dmabuf(target, DmabufMappingMode::READ | DmabufMappingMode::WRITE)?;   // inherent :734-788
            self.buffers.push(image.clone());
            image
        };
        Ok(PixmanTarget(PixmanTargetInternal::Dmabuf { dmabuf: target, image }))
    }
    fn supported_formats(&self) -> Option<FormatSet> { /* SUPPORTED_FORMATS × Linear */ }
}
```
Inherent `import_dmabuf(&mut self, dmabuf: &Dmabuf, mode: DmabufMappingMode) -> Result<PixmanImage, PixmanError>` (`:734-788`): rejects `num_planes() != 1` and `modifier != Linear`; `FormatCode::try_from(format.code)`; `dmabuf.map_plane(0, mode)`; validates `mapping.length() >= stride * h`; does a START/END READ sync pair; wraps the pointer in `pixman::Image::from_raw_mut(format, w, h, ptr, stride, false)`; stores `PixmanDmabufMapping { dmabuf: dmabuf.weak(), _mapping }` so the mmap lives as long as the image. `existing_dmabuf(&self, &Dmabuf) -> Option<PixmanImage>` (`:720-732`) does the same identity lookup for the `dmabuf_cache: Vec<PixmanImage>`. `ImportDma::import_dmabuf` (`:1169-1181`) = lookup or `import_dmabuf(READ)` + push. Both caches are pruned by `cleanup()` (`:790-807`) on `is_gone()`. `Offscreen<Image<'static,'static>>::create_buffer` (`:1248`) = `pixman::Image::new(format_code, w, h, true)`; `Bind<Image>` (`:1263`) just wraps the `&mut`.

### 8.5 `ImportMem`, `ImportMemWl`, `ExportMem` (Pixman)
- `import_memory` (`:890-918`): new `pixman::Image`, `copy_nonoverlapping` of `stride*height` bytes; `flipped` is stored but **unused** (`_flipped`, TODO at `:116`).
- `update_memory` (`:921-972`): refuses shm/dmabuf-backed textures (`ImportFailed`); wraps `data` as a temporary image of the full texture size and `composite32(Src, ...)` for `region`.
- `import_shm_buffer` (`:1122-1164`): **zero-copy** — wraps the shm pointer (`ptr.offset(data.offset)`, `data.stride`) in `Image::from_raw_mut` and stores the `WlBuffer`; every later access goes through `TextureAccessor::with_image` (`:190-238`) which re-enters `shm::with_buffer_contents` for SIGBUS safety and re-maps if the pool was resized. Ignores `damage` and `surface`. (A Vulkan renderer should follow Gles instead: copy into a device image.)
- `ExportMem` (`:1003-1088`): `copy_framebuffer`/`copy_texture` composite into a fresh `pixman::Image` (with START/END READ dmabuf sync for dmabuf targets); `can_read_texture` → `Ok(true)`; `map_texture` → `from_raw_parts(data, stride*height)`.

---

## 9. Mapping to the skarn Vulkan renderer (structural checklist)

| smithay concept | Gles realisation | Vulkan realisation for skarn |
|---|---|---|
| `Framebuffer<'a>` | `GlesTarget<'a>` = cached `{EGLImage,RBO,FBO}` + `&'a mut Dmabuf` | `VkTarget<'a>` = `Arc<ImportedImage{VkImage,VkDeviceMemory,VkImageView,VkFormat,modifier}>` (cached in `Vec<(WeakDmabuf, Arc<..>)>`) + `&'a mut Dmabuf`; `Texture` impl reads `dmabuf.size()`/`format().code` |
| `Frame<'frame,'buffer>` | holds `&mut renderer`, `&mut target`, projection, transform, size, `finished: AtomicBool` | same fields + `VkCommandBuffer` in recording state (dynamic rendering begun on the target view), per-frame descriptor/instance buffer, list of semaphores to wait on |
| `render()` | make_current, viewport, scissor, blend, projection | acquire cmd buffer, image barrier `UNDEFINED/GENERAL→COLOR_ATTACHMENT`, `vkCmdBeginRendering(LOAD_OP_LOAD)`, set viewport/scissor, compute projection (drop `flip180`) |
| `clear(color, at)` | `draw_solid` over full output with blend off | `vkCmdClearAttachments` with one `VkClearRect` per rect (clamp to output) or blend-off solid pipeline |
| `draw_solid` | instanced unit quad, blend off if `is_opaque()` | same; push-constant colour |
| `render_texture_from_to` | `build_texture_mat` + clamped damage instances, opaque/non-opaque split | identical math (§5.2/5.3/5.4); descriptor = sampled image + sampler(min,mag); external/YUV → `VkSamplerYcbcrConversion` |
| `finish()` | `EGLFence::create` + `glFlush` → `SyncPoint::from(fence)` | end rendering, barrier to `GENERAL` (or keep layout `GENERAL` for scanout), `vkQueueSubmit2` with exportable fence → `SyncPoint::from(VkFenceWrapper)` whose `export()` = `vkGetFenceFdKHR(SYNC_FD)` |
| `wait(sync)` | GPU wait on EGLFence / imported native fd / CPU | `sync.get::<VkFenceWrapper>()` → wait semaphore; else `sync.export()` → `vkImportSemaphoreFdKHR(SYNC_FD, TEMPORARY)`; else `sync.wait()` |
| `import_dmabuf` cache | `HashMap<WeakDmabuf, GlesTexture>` + `retain(!is_gone)` | same map of `Arc<ImportedImage>`; also record acquire via `dmabuf` implicit sync (`DrmSyncobjBlocker` handles explicit sync; compositor assumes acquire already signalled, `compositor/mod.rs:225-236`) |
| `import_shm_buffer` | per-surface `HashMap<ContextId, Arc<GlesTextureInternal>>` in `SurfaceData::data_map`, damage → `TexSubImage2D` | same cache keyed by `ContextId<VkTexture>`; copy rows into a host-visible staging buffer **inside** `with_buffer_contents`, then `vkCmdCopyBufferToImage` per damage rect (`bufferRowLength = stride/bpp`, `bufferOffset = offset + y*stride + x*bpp`) |
| `TextureSync` | per-texture read/write `GLsync` | per-image timeline value of last write/read; barriers in the frame cmd buffer |
| `CleanupResource` channel | deferred GL deletes on `cleanup()` | deferred-destroy ring indexed by submission fence |
| `ContextId` | in `EGLContext::user_data` | `ContextId<VkTexture>` stored in the `Arc<Device>` shared by all renderers on that `VkDevice` |
| `From<Error> for SwapBuffersError` | `gles/error.rs:91` | required: map `VK_ERROR_DEVICE_LOST` → `ContextLost`, others → `TemporaryFailure` |
| `!Send` marker | `_not_send: PhantomData<*mut ()>` | optional; `TextureId` must be `Send + Sync` only if you want it (Gles makes `GlesTextureInternal` `Send+Sync` unsafely); nothing in the consumers requires `Send` on the renderer |

Bounds to satisfy in one place (copy into a compile-time assertion):
```rust
fn _assert<R>() where
    R: Renderer + Bind<Dmabuf> + ImportMem + ImportMemWl + ImportDma + ImportDmaWl + ImportAll,
    R::TextureId: Texture + Clone + 'static,
    for<'a> R::Framebuffer<'a>: Texture,
    R::Error: std::error::Error + Into<SwapBuffersError>,
{}
```

---

## Critic corrections and additions

Spot-checked against `scratchpad/smithay-0.7` (Cargo.toml `version = "0.7.0"`) with grep/sed. The report is accurate to a very high degree; every trait definition and every Gles/Pixman impl signature I checked matched the source line-for-line. The items below are the only errors found, plus a handful of structural omissions that a Vulkan implementer needs.

### Errors (corrected)

**E1 — §5.1 and §9: "Vulkan drops `flip180`" is WRONG (would render upside-down).**
Both APIs map NDC `y = -1` to *memory row 0* of the render target (GL calls that row "bottom", Vulkan calls it "top"; the dmabuf memory layout is the same either way and is what scanout sees). The Gles projection `flip180 * transform.matrix() * renderer` (`gles/mod.rs:2065-2090`) sends output pixel `py = 0` → `renderer` → `+1` → `flip180` → `-1`, i.e. **top row of the output → memory row 0**. That is exactly the mapping Vulkan needs with a default (positive-height) viewport, so the Vulkan renderer must use the **same composite matrix verbatim, `flip180` included**. Sanity check: for `Transform::Normal` the product `flip180 * renderer` is `[2/w, 0, -1; 0, 2/h, -1]`, which *is* the ordinary Vulkan y-down orthographic matrix; dropping `flip180` would leave the GL y-up `renderer` and flip the image. (Equivalent alternative: use `transform.matrix() * renderer` with a negative-height `VkViewport` — but do not do both.) Fix the §9 `render()` row accordingly: "compute projection (same matrix, keep `flip180`)". Set `cullMode = NONE` since GL has no face culling enabled here.

**E2 — §5.2 parenthetical about a "GL-texture-convention y-flip that disappears in Vulkan" is wrong.**
There is no such flip in the Gles code. `build_texture_mat` (`gles/mod.rs:2979-3022`) maps dest-local `(0,0)` → UV `(0,0)` and dest-local `(0,h)` → UV `(0,1)` (unit test `texture_normal_double_size`, `:3031-3048`), and UV `v = 0` samples texture row 0 = memory row 0 in **both** GL and Vulkan (TexImage2D uploads rows in memory order; EGLImage/dmabuf row 0 is the first row in memory). The only flip is the explicit one at `:2514-2516` gated on `texture.0.y_inverted` (set from `flipped` in `import_memory` `:1011`, `false` for shm `:842`, `buffer.y_inverted()` for dmabuf `:1198`). `tex_mat` is therefore API-independent; copy it and the unit tests at `:3030-3240` unchanged.

**E3 — §3: `From<GlesError> for SwapBuffersError` (`gles/error.rs:91-142`).**
Not "everything else → TemporaryFailure": `GlesError::ContextActivationError(err) => err.into()` (`error.rs:102`) delegates to `From<MakeCurrentError> for SwapBuffersError`. The init/extension/version variants → `ContextLost` (`:96-101`), all remaining variants → `TemporaryFailure` (`:103-118`). The match is duplicated under `#[cfg(not(feature = "wayland_frontend"))]` without the wl_shm variants (`:121-142`).

**E4 — §1.6 "Contract notes copied from docs: damage is relative to `dst.loc`".**
Not stated in the trait docs (`renderer/mod.rs:281-340` only say "Draw a solid color … at the specified destination"). The behaviour is real but is *inferred from both implementations*: Gles adds `dest.loc` to each rect (`draw_solid` `gles/mod.rs:2393-2394`) or folds it into `mat = translate(dest.loc)` (`render_texture_from_to` `:2500-2503`); Pixman does `rect.loc += dst.loc` (`pixman/mod.rs:307`, `:561`). Same for `opaque_regions` (subtracted from dest-relative damage at `gles/mod.rs:2570-2573`).

**E5 — §4.3 `Frame::draw_solid` for `GlesFrame` (`gles/mod.rs:2237-2265`).**
Omitted: it starts with `if damage.is_empty() { return Ok(()); }` (`:2243-2245`) before toggling blend; the inherent `GlesFrame::draw_solid` repeats the check (`:2373-2375`). `clear` has the equivalent `if at.is_empty()` (`:2218-2220`).

**E6 — §0 table, `WaylandSurfaceRenderElement` bounds.**
`impl<R: Renderer + ImportAll> Element for WaylandSurfaceRenderElement<R>` (`element/surface.rs:285`) has **no** `TextureId` bound; only the `RenderElement` impl adds `R::TextureId: Texture + 'static` (`:371-374`). `surface.rs:98-100` is `render_elements_from_surface_tree` (`R::TextureId: Clone + 'static`). Net requirement unchanged (`TextureId: Texture + Clone + 'static`).

### Omissions (filled in from source)

**O1 — `impl Texture for GlesTarget<'_>` — REQUIRED by `RendererSuper::Framebuffer<'buffer>: Texture`** (`gles/mod.rs:160-186`, plus `GlesTargetInternal::format` `:188-213`):
```rust
impl Texture for GlesTarget<'_> {
    fn height(&self) -> u32 { self.size().h as u32 }
    fn width(&self) -> u32 { self.size().w as u32 }
    fn size(&self) -> Size<i32, BufferCoord> {
        match &self.0 {
            GlesTargetInternal::Image { dmabuf, .. } => dmabuf.size(),
            GlesTargetInternal::Surface { surface } => surface.get_size().expect("a bound EGLSurface needs to have a size").to_logical(1).to_buffer(1, Transform::Normal),
            GlesTargetInternal::Texture { texture, .. } => texture.size(),
            GlesTargetInternal::Renderbuffer { buf, .. } => buf.size(),
        }
    }
    fn format(&self) -> Option<Fourcc> {
        let (gl_format, _) = self.0.format()?;
        gl_internal_format_to_fourcc(gl_format)
    }
}
impl GlesTargetInternal<'_> {
    fn format(&self) -> Option<(ffi::types::GLenum, bool /*has_alpha*/)> {
        match self {
            GlesTargetInternal::Image { dmabuf, .. } => {
                let format = crate::backend::allocator::Buffer::format(*dmabuf).code;
                let has_alpha = has_alpha(format);
                let (format, _, _) = fourcc_to_gl_formats(format)?;
                Some((format, has_alpha))
            }
            GlesTargetInternal::Surface { surface, .. } => { /* pixel_format() color/alpha bits -> RGB8 | RGB10_A2 | RGB16F */ Some((format, true)) }
            GlesTargetInternal::Texture { texture, .. } => Some((texture.0.format?, texture.0.has_alpha)),
            GlesTargetInternal::Renderbuffer { buf, .. } => Some((buf.0.format, buf.0.has_alpha)),
        }
    }
}
```
For Vulkan the dmabuf-backed `VkTarget<'a>` should do exactly what the `Image` arm does: `size()`/`format()` come from the borrowed `&'a mut Dmabuf` (`Buffer::size`/`Buffer::format`, `allocator/dmabuf.rs:137-150`), not from any GPU object. Note that `Texture::format` on a *target* reports the **A-variant** (`fourcc_to_gl_formats` maps X→A via `get_transparent`, then `gl_internal_format_to_fourcc` gives `Abgr8888`/`Argb8888`), unlike `GlesTexture::format` which restores the opaque variant when `!has_alpha`.

**O2 — `GlesTargetInternal::make_current` (`:216-236`) and `Drop for GlesTargetInternal` (`:239-255`).**
```rust
fn make_current(&self, gl: &ffi::Gles2, egl: &EGLContext) -> Result<(), MakeCurrentError> {
    unsafe {
        if let GlesTargetInternal::Surface { surface, .. } = self {
            egl.make_current_with_surface(surface)?; gl.BindFramebuffer(ffi::FRAMEBUFFER, 0);
        } else {
            egl.make_current()?;
            match self {
                GlesTargetInternal::Image { ref buf, .. } => gl.BindFramebuffer(ffi::FRAMEBUFFER, buf.fbo),
                GlesTargetInternal::Texture { ref fbo, .. } | GlesTargetInternal::Renderbuffer { ref fbo, .. } => gl.BindFramebuffer(ffi::FRAMEBUFFER, *fbo),
                _ => unreachable!(),
            }
        }
        Ok(())
    }
}
```
`Drop` sends `CleanupResource::FramebufferObject(fbo)` only for the `Texture` and `Renderbuffer` variants; the `Image` (dmabuf) variant owns nothing — its `fbo/rbo/image` belong to the `buffers` cache entry and are freed by `cleanup()` (`:711-722`) when the `WeakDmabuf` is gone. Vulkan analogue: the per-bind `VkTarget` is a cheap `Arc` clone of the cached import plus the `&mut Dmabuf`; dropping it frees nothing.

**O3 — Capability detection (decides the `finish()` fence path) — `GlesRenderer::supported_capabilities(context: &EGLContext) -> Result<Vec<Capability>, GlesError>` (`gles/mod.rs:403-465`), `new(context: EGLContext)` (`:468`), `with_capabilities(context, capabilities)` (`:491`).**
- `Instancing`: GLES ≥ 3.0 **or** (`GL_EXT_instanced_arrays` && `GL_EXT_draw_instanced`) (`:426-432`)
- `Renderbuffer`: GLES ≥ 3.0 or `GL_OES_rgb8_rgba8` (`:434-437`)
- `Blit`, `_10Bit`, `Fencing`: GLES ≥ 3.0 (`:439-446`) — `Fencing` gates all `TextureSync` `glFenceSync` use
- `ExportFence`: `GL_OES_EGL_sync` (`:449-452`) — gates `EGLFence::create` in `finish_internal`
- `Debug`: `GL_KHR_debug` (`:454-457`)
Additionally `EGLFence::create` (`egl/fence.rs:93-115`) requires `display.has_fences` (`EGL_KHR_fence_sync`) and only produces a **native** (exportable) fence when `display.supports_native_fences` (`EGL_ANDROID_native_fence_sync`); otherwise `is_exportable()` is `false`, `SyncPoint::export()` returns `None`, and `DrmCompositor` falls back to a blocking `wait` (`compositor/mod.rs:772-774` leaves `fence = None`). The Vulkan equivalent gate is `VkExternalFenceProperties.externalFenceFeatures & EXPORTABLE` for `SYNC_FD`.

**O4 — `Drop for GlesRenderer` (`gles/mod.rs:1762-1786`).** `make_current` → `BindFramebuffer(0)`, `DeleteProgram(solid_program)`, `DeleteBuffers(vbos)`, disable debug output, drop `egl_reader`, `egl.unbind()`; then frees the boxed debug span. Note it does **not** drain the `CleanupResource` channel or free `buffers`/`dmabuf_cache` GL objects explicitly (they die with the context). A Vulkan `Drop` must `vkDeviceWaitIdle` and destroy everything explicitly.

**O5 — `impl Texture for PixmanTexture` (`pixman/mod.rs:243-262`)**: `width/height/size/format` each lock `self.0 .0.image` (`Mutex<Image>`) and read `width()/height()/format()`; `format()` = `DrmFourcc::try_from(image.format()).ok()`. `PixmanTexture::accessor(&self)` (`:236-241`) → `PixmanImage::accessor` (`:123-140`) which takes the `DmabufReadGuard` (START|READ sync) for dmabuf-backed textures.

**O6 — Why `import_shm_buffer` is re-entered every commit (confirms §4.8 claim).** `RendererSurfaceState::update_buffer` (`utils/wayland.rs:145-180`) calls `self.textures.clear()` (`:180`) on every `BufferAssignment::NewBuffer`, so `import_surface` (`:493-533`) finds the `ErasedContextId` entry vacant each commit and calls `import_buffer(buffer, Some(states), &data.damage_since(renderer_seen[ctx]))` (`:515`), then records `renderer_seen.insert(ctx, current_commit())` (`:518`). The `Box<dyn Any>` stored in `textures` is a fresh `GlesTexture` clone each commit; the *GPU texture* is reused via the `HashMap<ContextId<GlesTexture>, Arc<GlesTextureInternal>>` in `SurfaceData::data_map` (`gles/mod.rs:775-783`). A Vulkan renderer must keep the same two-level scheme (or it re-uploads the full buffer every commit).

**O7 — `render_texture` sync epilogue (`gles/mod.rs:2703`, `:2784-2788`).** Before binding: `sync_lock = tex.0.sync.read()`; `sync_lock.wait_for_upload(gl)`. After the draw: `if Fencing { sync_lock.update_read(gl) } else if egl.is_shared() { gl.Finish() }`. This is the per-texture read-after-write / write-after-read protection that `update_memory`/`import_shm_buffer` rely on via `wait_for_all` (`texture.rs:103`). Vulkan: record an image-memory barrier per sampled image (or track a per-image timeline value) instead.

**O8 — Non-instanced path detail (`:2162`)**: `const TRIANGLE_VERTS: [GLfloat; 12 * MAX_RECTS_PER_DRAW] = triangle_verts();` — the ES2 fallback batches at most `MAX_RECTS_PER_DRAW` rects per `DrawArrays(TRIANGLES)`. Irrelevant for Vulkan (always instanced), noted for completeness.

### Verified OK (checked line-by-line against source)

1. `ContextId<T: Texture>(Arc<InnerContextId>, PhantomData<fn() -> T>)` + `new/map/erased` — `renderer/mod.rs:72-100` ✓
2. `Transform::matrix` all 8 arms — `renderer/mod.rs:178-192` ✓
3. `trait Bind<Target>: Renderer { fn bind<'a>(&mut self, target: &'a mut Target) -> Result<Self::Framebuffer<'a>, Self::Error>; fn supported_formats(&self) -> Option<FormatSet> { None } }` — `:215-229` ✓
4. `trait Texture` / `trait TextureMapping` — `:232-263` ✓
5. `trait Frame` incl. `render_texture_at` default body and `finish(self) -> Result<SyncPoint, Self::Error>` — `:269-359` ✓
6. `trait RendererSuper` (GATs `Framebuffer<'buffer>: Texture`, `Frame<'frame,'buffer>: Frame<Error=.., TextureId=..> where 'buffer: 'frame, Self: 'frame`) and `trait Renderer` incl. `render<'frame,'buffer>(&'frame mut self, framebuffer: &'frame mut Self::Framebuffer<'buffer>, output_size, dst_transform)` — `:371-435` ✓
7. `Offscreen`, `ImportMemWl` (+ default `shm_formats`), `ImportMem`, `ImportEgl`, `ImportDmaWl` (+ default `import_dma_buffer` via `get_dmabuf(..).expect(..)`), `ImportDma` (+ defaults), `ImportAll` + both blanket impls — `:440-717` ✓
8. `ExportMem`, `Blit`, `BlitFrame<Framebuffer>` — `:720-854` ✓
9. `GlesRenderer`, `GlesFrame<'frame,'buffer>`, `GlesTarget<'a>`/`GlesTargetInternal<'a>`, `GlesBuffer`, `CleanupResource`, `Capability` — `gles/mod.rs:74-159, 262-338` ✓
10. `impl RendererSuper for GlesRenderer` — `:2007-2015` ✓; `impl Renderer for GlesRenderer` (`context_id` from `egl.user_data()`, `render` GL state + projection math, three-tier `wait`, `cleanup_texture_cache`) — `:2017-2150` ✓
11. `impl Frame for GlesFrame<'_, '_>` (`clear`, `draw_solid`, `render_texture_from_to` → inherent with `None, &[]`, `transformation`, `wait`, `finish`) — `:2207-2305` ✓; `finish_internal` — `:2309-2343` ✓; `Drop for GlesFrame` — `:2966-2977` ✓
12. `impl Bind<Dmabuf> for GlesRenderer` (cache lookup via `WeakDmabuf::upgrade` + `==`, EGLImage→RBO→FBO, `supported_formats = display().dmabuf_render_formats()`) — `:1431-1509` ✓; `Bind<EGLSurface>` `:1425`, `Bind<GlesTexture>` `:1511`, `bind_texture` `:651-692`, `Bind<GlesRenderbuffer>` `:1517` ✓
13. `impl ImportDma for GlesRenderer` (`is_external = !egl.dmabuf_render_formats().contains(..)`, `dmabuf_cache.insert(buffer.weak(), ..)`, `dmabuf_formats = egl.dmabuf_texture_formats()`), `existing_dmabuf_texture`, `import_egl_image`, `impl ImportDmaWl for GlesRenderer {}` — `:1166-1265` ✓; eviction `dmabuf_cache.retain(|e,_| !e.is_gone())` in `cleanup` `:707` ✓
14. `impl ImportMemWl for GlesRenderer::import_shm_buffer` (CacheMap in `SurfaceData::data_map`, `with_buffer_contents`, `UNPACK_ROW_LENGTH = stride / pixelsize`, full `TexImage2D` if `upload_full || damage.is_empty()` else per-rect `TexSubImage2D` with `UNPACK_SKIP_PIXELS/ROWS`) — `:762-914` ✓; `SUPPORTED_MEM_FORMATS_2/3` — `:916-931` ✓
15. `impl ImportMem for GlesRenderer` (`import_memory`, `update_memory`, `mem_formats`) — `:933-1090` ✓
16. `impl ExportMem for GlesRenderer` (`copy_framebuffer` PBO + `ReadPixels`, `can_read_texture = bind_texture(..).is_ok()`, `copy_texture`, `map_texture` with `len = w*h*4`) — `:1268-1423` ✓
17. `Offscreen<GlesTexture>` `:1559-1597`, `Offscreen<GlesRenderbuffer>` `:1599-1637`, `BlitFrame<GlesTarget<'buffer>> for GlesFrame<'_, 'buffer>` `:1639-1667`, `Blit for GlesRenderer` `:1669` ✓
18. `build_texture_mat` verbatim — `:2979-3022` ✓; damage clamp + instance layout in `render_texture_from_to` — `:2500-2545` ✓; opaque/non-opaque split — `:2547-2607` ✓; `draw_solid` absolute `dest.loc + rect.loc` — `:2393-2394` ✓
19. `TextureFilter` → `TEXTURE_MIN_FILTER`/`TEXTURE_MAG_FILTER` per draw — `:2706-2721` ✓; `tint` uniform — `:2729-2736` ✓; `BlendFunc(ONE, ONE_MINUS_SRC_ALPHA)` at `:2062`, `:2230`, `:2260`, `:2593` ✓
20. `gles/format.rs` all five fns verbatim — `:10-74` ✓; `gles/texture.rs` (`GlesTexture`, `TextureSync`, `GlesTextureInternal`, `Texture for GlesTexture`, `GlesMapping`, `TextureMapping::flipped = true`) — `:11-222` ✓; `GlesError` variants — `gles/error.rs:9-89` ✓
21. Shaders `texture.vert/frag`, `solid.vert/frag` verbatim; `variant_for_format` — `shaders/implicit/mod.rs:45-62` ✓
22. `sync/mod.rs` (`Fence`, `SyncPoint`, `From<T: Fence>`) `:14-116` ✓; `sync/egl.rs` `impl Fence for EGLFence` ✓; `egl/fence.rs` fn lines `:35,41,93,117,123,145,160` ✓
23. `Color32F` — `color.rs` ✓ (`is_opaque = a() == 1f32`, `Mul<f32>` scales all four)
24. Pixman: `SUPPORTED_FORMATS` `:44-63`, `PixmanTarget`/`PixmanTargetInternal { Dmabuf { dmabuf: &'a Dmabuf, image }, Image(&'a mut Image) }` + `Texture` impl `:67-102`, `PixmanFrame` `:269-278`, `draw_solid_color` clip-region pattern `:281-351`, `Frame for PixmanFrame` `:354-655` (incl. `src_transform.invert()` `:415`, 64-arm table `:419-484`, `(cos,sin,x,y)` table `:503-512`, clip `:547-577`, `upscale_filter` only, `Over`/`Src` by `has_alpha`, alpha mask), `finish_internal` `:659-675`, `PixmanRenderer` `:692-701`, `existing_dmabuf` `:720-732`, inherent `import_dmabuf` `:734-788`, `cleanup` `:790-807`, `RendererSuper`/`Renderer` `:810-886`, `ImportMem` `:888-976`, `PixmanMapping` `:981-1001`, `ImportEgl` stub `:1095-1117`, `ImportMemWl` zero-copy `:1120-1164`, `ImportDma` `:1166-1196`, `ImportDmaWl {}` `:1199`, `Bind<Dmabuf>` `:1201-1244`, `Offscreen<Image>` `:1246-1260`, `Bind<Image>` `:1262-1281` ✓; `PixmanError` + `From<PixmanError> for SwapBuffersError` (`SyncInterrupted → TemporaryFailure`, else `ContextLost`) — `pixman/error.rs:14-74` ✓
25. Consumer bounds: `DrmCompositor::render_frame` `compositor/mod.rs:1691-1695` ✓, fence export `:772-774` ✓, `supports_fencing` `:1192-1204` ✓, `slot.export()` `:2183` ✓, `config.sync = Some((.., None))` `:2308/:2329` ✓, `acquire_point` `:225-236` ✓; `OutputDamageTracker::render_output` `damage/mod.rs:324-327` ✓; `import_surface`/`import_surface_tree` bounds `utils/wayland.rs:493-496, 544-546` ✓; `GlowRenderer::supported_formats` `glow.rs:506` ✓
26. Helper APIs: `EGLDisplay::dmabuf_render_formats/dmabuf_texture_formats/create_image_from_dmabuf` `egl/display.rs:593/598/725` (and `EGLContext` mirrors at `egl/context.rs:464/469`) ✓; `Dmabuf` API lines `allocator/dmabuf.rs:88-135, 137, 230-260, 299, 332, 454, 460` ✓; `Transform` helpers `utils/geometry.rs:1639/1653/1671/1684/1714` ✓; `with_buffer_contents` `shm/mod.rs:241-257` (`F: FnOnce(*const u8, usize, BufferData) -> T`, SIGBUS → `BufferAccessError::BadMap` + `wl_shm::Error::InvalidFd`) and `BufferData` `:454-465` ✓; `FormatSet` `allocator/format.rs:373-445` ✓; `gles/uniform.rs` lines ✓
