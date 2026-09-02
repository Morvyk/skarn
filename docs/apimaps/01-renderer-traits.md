# smithay 0.7.0 — Renderer trait surface for a custom (Vulkan) renderer

Source root (exact tag 0.7.0, `Cargo.toml:3 version = "0.7.0"`):
`/tmp/claude-1000/-mnt-STORAGE-Projects-Skarn/cf233cbb-41e3-4205-96da-7b9acafa45c2/scratchpad/smithay-0.7`
All paths below are relative to that root; `file:line` references point at the 0.7.0 source.
`BufferCoord` in signatures is `crate::utils::Buffer` (renamed on import in `src/backend/renderer/mod.rs:10`).

Feature flags that matter (`Cargo.toml [features]`):
- `wayland_frontend` gates `ImportMemWl`, `ImportDmaWl`, `ImportAll`, `element::surface`, `buffer_type()` etc.
- `backend_egl` + `use_system_lib` (both) gate `ImportEgl` **and** change the `ImportAll` blanket impl (see §7.6).
- `default` includes `backend_egl` (via `renderer_gl`) but **not** `use_system_lib`.

---

## 0. Which traits skarn's Vulkan renderer must implement (summary)

| Consumer | Bound on `R` | Source |
|---|---|---|
| `OutputDamageTracker::render_output` | `R: Renderer`, `R::TextureId: Texture`, `E: RenderElement<R>` | `src/backend/renderer/damage/mod.rs:316-327` |
| `DrmCompositor::render_frame` | `R: Renderer + Bind<Dmabuf>`, `R::TextureId: Texture + 'static`, `E: RenderElement<R>` | `src/backend/drm/compositor/mod.rs:1684-1695` |
| `RenderFrameResult::blit_frame_result` (screencopy of composed frame) | `R: Renderer + Bind<Dmabuf> + Blit`, `R::TextureId: 'static`, `E: Element + RenderElement<R>` | `src/backend/drm/compositor/frame_result.rs:266-280` |
| `WaylandSurfaceRenderElement::from_surface` / `render_elements_from_surface_tree` | `R: Renderer + ImportAll`, `R::TextureId: Clone + 'static` | `src/backend/renderer/element/surface.rs:90-102, 191-204` |
| `import_surface` / `import_surface_tree` | `R: Renderer + ImportAll`, `R::TextureId: 'static` | `src/backend/renderer/utils/wayland.rs:493-497, 544-548` |
| `MemoryRenderBufferRenderElement::from_buffer` (cursor) | `R: Renderer + ImportMem`, `R::TextureId: Send + Clone + 'static` | `src/backend/renderer/element/memory.rs:481-493` |
| `TextureRenderElement<T>` as `RenderElement<R>` | `R: Renderer<TextureId = T>` | `src/backend/renderer/element/texture.rs:682-686` |
| `desktop::space::render_output` / `space_render_elements` | `R: Renderer + ImportAll`, `R::TextureId: Clone + Texture + 'static` | `src/desktop/space/mod.rs:578-591, 667-687` |
| `render_elements!` generated impls | adds `R: Renderer, <R as RendererSuper>::TextureId: 'static` (+ your where clause) | `src/backend/renderer/element/mod.rs:852-869` |

`ImportAll` is only obtainable through a blanket impl: `Renderer + ImportMemWl + ImportDmaWl` (+ `ImportEgl` iff `backend_egl && use_system_lib`). So the minimum set for skarn is:
`RendererSuper`, `Renderer`, `Frame` (on the frame type), `Texture` (on texture and framebuffer types), `Bind<Dmabuf>`, `ImportMem`, `ImportMemWl`, `ImportDma`, `ImportDmaWl` (empty impl). Optional: `Blit`/`BlitFrame`, `ExportMem`, `Offscreen<T>`.
`TextureId` must be `Clone + Send + 'static` (cheap `Arc` handle) and `Texture: fmt::Debug`.
There is **no `Unbind` trait in 0.7** (verified by grep across `src/backend/renderer/`); a bound target is released by dropping the `Framebuffer<'a>` value.
There is **no `Renderer::id()`** in 0.7 — it is `Renderer::context_id() -> ContextId<Self::TextureId>`.

---

## 1. Geometry primitives (`src/utils/geometry.rs`, re-exported from `crate::utils`)

Coordinate-space markers (zero-sized): `Logical` (:9), `Physical` (:18), `Buffer` (:22), `Raw` (:26); `Client` is `pub(crate)` (:12-14).

```rust
// src/utils/geometry.rs:29-69
pub trait Coordinate:
    Sized + Add<Self, Output = Self> + Sub<Self, Output = Self> + PartialOrd + Default + Copy + fmt::Debug
{
    const ZERO: Self;
    fn downscale(self, scale: Self) -> Self;
    fn upscale(self, scale: Self) -> Self;
    fn to_f64(self) -> f64;
    fn from_f64(v: f64) -> Self;
    fn min(self, other: Self) -> Self { .. }   // default
    fn max(self, other: Self) -> Self { .. }   // default
    fn non_negative(self) -> bool;
    fn abs(self) -> Self;
    fn saturating_add(self, other: Self) -> Self;
    fn saturating_sub(self, other: Self) -> Self;
    fn saturating_mul(self, other: Self) -> Self;
}
```
Implemented for i32/u32/f32/f64 (macro impls). All Point/Size/Rectangle arithmetic is saturating.

### `Scale<N: Coordinate> { pub x: N, pub y: N }` (:276-280)
- `to_f64(self) -> Scale<f64>` (:286); `From<N>` uniform (:294), `From<(N, N)>` (:301); `Mul<T: Into<Scale<N>>>` (:311-326).
- `Size<N,K1> / Size<N,K2> -> Scale<N>` (:997-1007) — used everywhere to derive scale factors.

### `Point<N, Kind> { pub x: N, pub y: N, _kind }` (:336)
- `const fn new(x, y)` (:346), `to_size` (:360), `to_size_abs` (:377), `upscale/downscale(impl Into<Scale<N>>)` (:387/:398), `constrain(rect)` (:414), `to_f64` (:428).
- `Point<f64,K>`: `to_i32_round/floor/ceil::<N>()` (:440/:450/:460).
- `Point<N, Logical>`: `to_physical(scale) -> Point<N, Physical>` (:502), `to_physical_precise_round/ceil/floor::<S,R>(scale) -> Point<R, Physical>` (:514/:524/:534), `to_buffer(scale, transformation: Transform, area: &Size<N, Logical>) -> Point<N, Buffer>` (:543-556, applies `transformation.transform_point_in(self, area)` then upscales).
- `Point<N, Physical>::to_logical(scale)` (:575); `Point<N, Buffer>::to_logical(scale, transform, area: &Size<N, Buffer>)` (:588-601, applies `transform.invert().transform_point_in`, then downscale).
- `From<(N,N)>`, `Into<(N,N)>`, `Add/Sub/AddAssign/SubAssign`, `Add<Size>/Sub<Size>` (:618-657, :1068-1090), `Clone/Copy/PartialEq/Eq/Default`.

### `Size<N, Kind> { pub w: N, pub h: N, _kind }` (:703)
- `new(w,h)` (:713, asserts non-negative), `to_point` (:730), `clamp(min, max)` (:741), `to_f64` (:756), `upscale/downscale` (:768/:779), `is_empty` (:792).
- `Size<f64,K>::to_i32_round/floor/ceil` (:800/:810/:820).
- `Size<N, Logical>`: `to_physical(scale)` (:853), `to_physical_precise_round/ceil/floor` (:865/:875/:885), `to_buffer(scale, transformation) -> Size<N, Buffer>` (:894-903, upscale then `transform_size`).
- `Size<N, Physical>::to_logical(scale)` (:920); `Size<N, Buffer>::to_logical(scale, transformation)` (:933-941, downscale then `transformation.invert().transform_size`).
- `Add/Sub`, `Div<Size> -> Scale`, `Div<N>`, `Mul<N>` (:957-1033).

### `Rectangle<N, Kind> { pub loc: Point<N,Kind>, pub size: Size<N,Kind> }` (:1096-1100)
- `to_f64` (:1105), `upscale/downscale` (:1115/:1124), `is_empty` (:1136).
- `Rectangle<f64,K>`: `to_i32_round` (:1144), `to_i32_down` (largest contained, :1153), `to_i32_up` (smallest enclosing, :1159).
- Constructors: `new(loc, size)` (:1177), `from_size(size)` (:1183, loc 0), `zero()` (:1192), `from_extremities(topleft, bottomright)` (:1212), `from_loc_and_size` (deprecated :1168), `bounding_box(points)` (:1296).
- Set ops: `contains(point)` (:1226), `contains_rect(rect)` (:1241), `overlaps(other)` (:1254), `overlaps_or_touches(other)` (:1268), `intersection(other) -> Option<Self>` (:1281), `merge(other)` (:1313), `subtract_rect(other) -> Vec<Self>` (:1323), `subtract_rects(others) -> Vec<Self>` (:1328), `subtract_rects_many(rects, others) -> Vec<Self>` (:1335), `subtract_rects_many_in_place(rects: Vec<Self>, others) -> Vec<Self>` (:1344).
- `Rectangle<N, Logical>`: `to_physical(scale)` (:1451), `to_physical_precise_round` (:1462), `to_physical_precise_down` (:1474), `to_physical_precise_up` (:1486), `to_buffer(scale, transformation, area: &Size<N, Logical>) -> Rectangle<N, Buffer>` (:1495-1517: `transformation.transform_rect_in(self, area)` then upscale loc+size).
- `Rectangle<N, Physical>::to_logical(scale)` (:1533); `Rectangle<N, Buffer>::to_logical(scale, transformation, area: &Size<N, Buffer>)` (:1545-1566: `transformation.invert().transform_rect_in` then downscale).

### `Transform` (:1611-1632) — `#[derive(Debug, PartialEq, Eq, Hash, Clone, Copy, Default)]`
`Normal` (default), `_90`, `_180`, `_270`, `Flipped`, `Flipped90`, `Flipped180`, `Flipped270`.
- `invert(&self) -> Transform` (:1639; swaps 90<->270, keeps flip).
- `transform_point_in(&self, point, area: &Size) -> Point` (:1653-1668).
- `transform_size(&self, size) -> Size` (:1671-1681; swaps w/h for 90/270 variants).
- `transform_rect_in(&self, rect, area: &Size) -> Rectangle` (:1684-1711).
- `flipped(&self) -> bool` (:1714), `degrees(&self) -> u32` (:1723), `Add` composes transforms (:1733-1752).
- `From<wl_output::Transform>` (`src/backend/renderer/mod.rs:196-212`), `From<Transform> for WlTransform` (:1755).
- `Transform::matrix(&self) -> cgmath::Matrix3<f32>` (`src/backend/renderer/mod.rs:178-193`):
```rust
Transform::Normal     => Matrix3::new(1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0),
Transform::_90        => Matrix3::new(0.0, -1.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0),
Transform::_180       => Matrix3::new(-1.0, 0.0, 0.0, 0.0, -1.0, 0.0, 0.0, 0.0, 1.0),
Transform::_270       => Matrix3::new(0.0, 1.0, 0.0, -1.0, 0.0, 0.0, 0.0, 0.0, 1.0),
Transform::Flipped    => Matrix3::new(-1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0),
Transform::Flipped90  => Matrix3::new(0.0, 1.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0),
Transform::Flipped180 => Matrix3::new(1.0, 0.0, 0.0, 0.0, -1.0, 0.0, 0.0, 0.0, 1.0),
Transform::Flipped270 => Matrix3::new(0.0, -1.0, 0.0, -1.0, 0.0, 0.0, 0.0, 0.0, 1.0),
```
(cgmath `Matrix3::new` is column-major: args are c0r0,c0r1,c0r2, c1r0,...)

---

## 2. Small renderer value types (`src/backend/renderer/mod.rs`, `color.rs`)

### `TextureFilter` (`mod.rs:169-176`)
`#[derive(Debug, PartialEq, Eq, Hash, Clone, Copy)] pub enum TextureFilter { Linear, Nearest }` (doc comments on the variants are swapped in source; names are what matter).

### `DebugFlags` (`mod.rs:361-368`)
`bitflags! pub struct DebugFlags: u32 { const TINT = 0b00000001; }` — `#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]`. `DrmCompositor` temporarily overrides the renderer's flags with its own during `render_frame` (`compositor/mod.rs:2190-2191, 2247`).

### `Color32F` (`src/backend/renderer/color.rs`)
```rust
#[derive(Debug, Copy, Clone, Default, PartialEq)]
pub struct Color32F([f32; 4]);                       // :5  premultiplied RGBA
pub const fn new(r: f32, g: f32, b: f32, a: f32) -> Self  // :10
pub const TRANSPARENT: Color32F; pub const BLACK: Color32F // :17, :20
pub fn r(&self)/g/b/a -> f32                          // :26-46
pub fn components(self) -> [f32; 4]                   // :50
pub fn is_opaque(&self) -> bool { self.a() == 1f32 }  // :58
impl From<[f32; 4]> for Color32F                      // :63
impl Mul<f32> for Color32F  (multiplies all 4 comps)  // :70-77
```

### `ContextId<T: Texture>` / `ErasedContextId` (`mod.rs:68-167`)
```rust
pub struct ContextId<T: Texture>(Arc<InnerContextId>, PhantomData<fn() -> T>);   // :72
pub struct ErasedContextId(Arc<InnerContextId>, TypeId);                          // :78 (Debug, Clone, Eq, Ord, Hash)
impl<T: Texture> ContextId<T> {
    pub fn new() -> Self                                          // :82  (allocates a fresh global id)
    pub fn map<Tex: Texture>(self) -> ContextId<Tex>              // :90
    pub fn erased(self) -> ErasedContextId where T: 'static       // :97
}
// Default, Debug, Clone, PartialEq/Eq, PartialOrd/Ord, Hash — compare by the Arc'd inner id only (:105-150)
```
Semantics: renderers with equal `ContextId` are texture-compatible. Per-surface texture caches (`RendererSurfaceState.textures`, `MemoryRenderBuffer`) are keyed by `ErasedContextId`. Your renderer should create one `ContextId` at construction and return clones (gles stores it in the EGLContext user data, `gles/mod.rs:2018-2024`; `DummyRenderer` uses a static `LazyLock<ContextId>`, `test.rs:33`).

---

## 3. `Texture` and `TextureMapping` (`src/backend/renderer/mod.rs:231-263`)

```rust
pub trait Texture: fmt::Debug {
    fn size(&self) -> Size<i32, BufferCoord> {           // default, from width/height
        Size::from((self.width() as i32, self.height() as i32))
    }
    fn width(&self) -> u32;                               // required
    fn height(&self) -> u32;                              // required
    fn format(&self) -> Option<Fourcc>;                   // required; None => not readable via ExportMem
}

pub trait TextureMapping: Texture {
    fn flipped(&self) -> bool;                            // required: y-flipped relative to lower-left origin
    fn format(&self) -> Fourcc {                          // default: Texture::format(self).expect(..)
        Texture::format(self).expect("Texture Mappings need to have a format")
    }
}
```
`Texture` is implemented by: your `TextureId`, your `Framebuffer<'a>` (RendererSuper requires `Framebuffer<'buffer>: Texture`), and your `TextureMapping`. gles example: `GlesTexture` (`gles/texture.rs:164-182`) returns the opaque variant of the fourcc when `!has_alpha`; `GlesTarget<'_>` (`gles/mod.rs:161-187`) forwards to the dmabuf/texture size.

---

## 4. `RendererSuper` and `Renderer` (`src/backend/renderer/mod.rs:370-435`)

```rust
/// Workaround for rust-lang/rust#87479 — associated types live here.
pub trait RendererSuper: fmt::Debug {                                          // :371
    type Error: Error;                                                          // :373
    type TextureId: Texture;                                                    // :375
    type Framebuffer<'buffer>: Texture;                                         // :377  (GAT)
    type Frame<'frame, 'buffer>: Frame<Error = Self::Error, TextureId = Self::TextureId>
    where
        'buffer: 'frame,
        Self: 'frame;                                                           // :379-382
}

pub trait Renderer: RendererSuper {                                            // :388
    fn context_id(&self) -> ContextId<Self::TextureId>;                         // :392
    fn downscale_filter(&mut self, filter: TextureFilter) -> Result<(), Self::Error>;   // :395
    fn upscale_filter(&mut self, filter: TextureFilter) -> Result<(), Self::Error>;     // :397
    fn set_debug_flags(&mut self, flags: DebugFlags);                           // :400
    fn debug_flags(&self) -> DebugFlags;                                        // :402
    fn render<'frame, 'buffer>(
        &'frame mut self,
        framebuffer: &'frame mut Self::Framebuffer<'buffer>,
        output_size: Size<i32, Physical>,
        dst_transform: Transform,
    ) -> Result<Self::Frame<'frame, 'buffer>, Self::Error>
    where
        'buffer: 'frame;                                                        // :413-420
    fn wait(&mut self, sync: &sync::SyncPoint) -> Result<(), Self::Error>;      // :423
    fn cleanup_texture_cache(&mut self) -> Result<(), Self::Error> { Ok(()) }   // :432-434 default
}
```
Notes:
- `output_size` is the display size **before** `dst_transform` is applied (:406-407). gles swaps w/h for 90/270 variants before building the projection (`gles/mod.rs:2065-2067`) and builds `projection = flip180 * transform.matrix() * ortho` (:2088-2094).
- `Frame` borrows both the renderer (`&'frame mut self`) and the framebuffer for `'frame`; the framebuffer itself borrows the bind target for `'buffer`.
- Both `Renderer::wait` and `Frame::wait` must make the GPU queue wait for a `SyncPoint` (see §8). gles: tries `sync.get::<EGLFence>()` first, then imports `sync.export()` native fd, else CPU `sync.wait()` (`gles/mod.rs:2108-2140`).
- `DrmCompositor` calls `cleanup_texture_cache()` after frames with no damage and when doing pure direct scanout (`compositor/mod.rs:2255, 2343`).
- The gles `RendererSuper` impl for reference (`gles/mod.rs:2007-2015`):
```rust
impl RendererSuper for GlesRenderer {
    type Error = GlesError;
    type TextureId = GlesTexture;
    type Framebuffer<'buffer> = GlesTarget<'buffer>;
    type Frame<'frame, 'buffer>
        = GlesFrame<'frame, 'buffer>
    where
        'buffer: 'frame;
}
```
`GlesFrame<'frame,'buffer> { renderer: &'frame mut GlesRenderer, target: &'frame mut GlesTarget<'buffer>, .. }` (`gles/mod.rs:328-338`).

---

## 5. `Frame` (`src/backend/renderer/mod.rs:265-359`)

```rust
pub trait Frame {                                                                        // :269
    type Error: Error;                                                                   // :271
    type TextureId: Texture;                                                             // :273
    fn context_id(&self) -> ContextId<Self::TextureId>;                                  // :276
    fn clear(&mut self, color: Color32F, at: &[Rectangle<i32, Physical>]) -> Result<(), Self::Error>;   // :285
    fn draw_solid(
        &mut self,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        color: Color32F,
    ) -> Result<(), Self::Error>;                                                        // :288-293
    fn render_texture_at(                                          // DEFAULT, :299-325
        &mut self,
        texture: &Self::TextureId,
        pos: Point<i32, Physical>,
        texture_scale: i32,
        output_scale: impl Into<Scale<f64>>,
        src_transform: Transform,
        damage: &[Rectangle<i32, Physical>],
        opaque_regions: &[Rectangle<i32, Physical>],
        alpha: f32,
    ) -> Result<(), Self::Error> {
        self.render_texture_from_to(
            texture,
            Rectangle::from_size(texture.size()).to_f64(),
            Rectangle::new(pos, texture.size().to_logical(texture_scale, src_transform)
                                .to_physical_precise_round(output_scale)),
            damage, opaque_regions, src_transform, alpha)
    }
    fn render_texture_from_to(                                     // REQUIRED, :331-340
        &mut self,
        texture: &Self::TextureId,
        src: Rectangle<f64, BufferCoord>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        opaque_regions: &[Rectangle<i32, Physical>],
        src_transform: Transform,
        alpha: f32,
    ) -> Result<(), Self::Error>;
    fn transformation(&self) -> Transform;                                               // :343
    fn wait(&mut self, sync: &sync::SyncPoint) -> Result<(), Self::Error>;               // :346
    fn finish(self) -> Result<sync::SyncPoint, Self::Error>;                             // :358
}
```

### Parameter semantics of `render_texture_from_to` (derived from the gles implementation, `gles/mod.rs:2488-2603` and `build_texture_mat` :2979-3021, and from the element implementations)
- `texture`: handle created by one of the `Import*` traits.
- `src: Rectangle<f64, Buffer>`: crop rectangle in **buffer pixel space of the texture** (origin top-left of the buffer as stored, i.e. *after* the client's buffer transform/scale). Elements compute it as `view.src.to_buffer(buffer_scale, buffer_transform, &buffer_logical_size)` (`element/surface.rs:298-303`). May be fractional (viewporter).
- `dst: Rectangle<i32, Physical>`: destination rectangle in output **physical** pixels, *pre*-`dst_transform` (the output transform is applied by your projection; `Frame::transformation()` returns it).
- `damage: &[Rectangle<i32, Physical>]`: regions to actually draw, **relative to `dst.loc`** (element-local). gles clamps each rect into `[0, dst.size]` and draws one instanced quad per rect (`:2519-2541`). Empty slice ⇒ draw nothing.
- `opaque_regions: &[Rectangle<i32, Physical>]`: opaque parts of the element, **relative to `dst.loc`**; used as an optimisation only (gles splits damage into opaque/non-opaque and disables blending for the opaque part, `:2548-2590`). Correctness does not depend on it.
- `src_transform: Transform`: the buffer's `wl_surface.set_buffer_transform`. The renderer must apply the **inverse** so that the buffer appears upright. gles: texture matrix = `(1/tex_size) * translate(src.loc) * translate_for(transform) * transform.matrix() * scale(transform.transform_size(src.size) / dst.size)` applied to dst-local pixel coords (`build_texture_mat`), then `y-flip` if the texture is `y_inverted` (`:2514-2516`). Equivalent statement: for a dst-local point `p ∈ [0,dst.size]`, sample at `src.loc + transform_point_in(p * (transform.transform_size(src.size)/dst.size), transform.transform_size(src.size))`-style mapping, in UV = pixel / texture.size().
- `alpha: f32`: extra multiplier on the (premultiplied) sample; `< 1.0` forces blending.
- Blending model everywhere in smithay is **premultiplied alpha**: gles uses `glBlendFunc(ONE, ONE_MINUS_SRC_ALPHA)` (`gles/mod.rs:2059`); `Color32F` is premultiplied; `SolidColor` elements do `color * alpha`.

### `clear(color, at)`
`at` are rectangles in output physical coordinates (pre-transform, same space as `dst`). gles implements it as `draw_solid(Rectangle::from_size(self.size), at, color)` with blending disabled (`gles/mod.rs:2217-2233`). Called by `OutputDamageTracker` with `damage − opaque_regions` (`damage/mod.rs:377-382`).

### `draw_solid(dst, damage, color)`
`damage` relative to `dst.loc`, clamped into `dst.size` (`gles/mod.rs:2367-2420`). Blending disabled if `color.is_opaque()`.

### `finish(self) -> Result<SyncPoint, Error>` / drop semantics (doc :348-357)
- Returns a `SyncPoint` that is signalled when all GPU work of the frame completed. Consumers pass it to KMS as an in-fence via `SyncPoint::export()` (see §8/§14).
- Dropping without `finish` is implementation-defined (may execute, may discard). gles `Drop` runs `finish_internal()` and blocks (`gles/mod.rs:2966-2977`). Leaking must not be UB.
- gles: `finish` = disable scissor/blend, `cleanup()`, then if `Capability::ExportFence`: `EGLFence::create` + `glFlush` → `SyncPoint::from(fence)`; else `glFinish` → `SyncPoint::signaled()` (`gles/mod.rs:2309-2342`).
- `frame.wait(sync)` inserts a GPU-side wait for imported buffers before sampling (gles forwards to `Renderer::wait`, `:2297-2299`).

---

## 6. `Bind`, `Offscreen`, `Blit`, `BlitFrame`, `ExportMem`

### `Bind<Target>` (`mod.rs:214-229`)
```rust
pub trait Bind<Target>: Renderer {
    fn bind<'a>(&mut self, target: &'a mut Target) -> Result<Self::Framebuffer<'a>, Self::Error>;   // :223
    fn supported_formats(&self) -> Option<FormatSet> { None }                                        // :226-228 default
}
```
- The returned `Framebuffer<'a>` borrows `target` mutably for `'a`; then `Renderer::render(&mut fb, ..)` borrows both. DrmCompositor does exactly `let mut framebuffer = renderer.bind(&mut dmabuf)?; damage_tracker.render_output(renderer, &mut framebuffer, age, &elements, clear_color)` where `dmabuf` is the swapchain slot exported via `AsDmabuf::export()` (`compositor/mod.rs:2183, 2240-2244`). **skarn must implement `Bind<Dmabuf>`**: import the GBM-allocated scanout dmabuf as a `VkImage` (DRM format modifier + external memory dma-buf) and cache by `dmabuf.weak()` like gles does for textures (`gles/mod.rs:1222-1237`, cache keyed by `WeakDmabuf`).
- gles `Bind<Dmabuf>` also reports `supported_formats = Some(egl display dmabuf_render_formats)` (`gles/mod.rs:1506-1508`). Return the set of `(Fourcc, Modifier)` pairs your Vulkan device can render to; `FormatSet` (`src/backend/allocator/format.rs:373-412`: `iter()`, `contains(&Format)`, `intersection(&FormatSet)`, `indexset()`, `FromIterator<Format>`, `Default`). `Format = drm_fourcc::DrmFormat { code: Fourcc, modifier: Modifier }` (re-exported at `src/backend/allocator/mod.rs:37-39`).
- gles binds: `EGLSurface`, `Dmabuf`, `GlesTexture`, `GlesRenderbuffer` (`gles/mod.rs:1425-1557`).

### `Offscreen<Target>` (`mod.rs:437-448`)
```rust
pub trait Offscreen<Target>: Renderer + Bind<Target> {
    fn create_buffer(&mut self, format: Fourcc, size: Size<i32, BufferCoord>) -> Result<Target, Self::Error>;  // :447
}
```
Optional (used for offscreen rendering e.g. screencopy with `ExportMem`).

### `ExportMem` (`mod.rs:719-776`)
```rust
pub trait ExportMem: Renderer {
    type TextureMapping: TextureMapping;                                                       // :722
    fn copy_framebuffer(&mut self, target: &Self::Framebuffer<'_>, region: Rectangle<i32, BufferCoord>, format: Fourcc)
        -> Result<Self::TextureMapping, Self::Error>;                                          // :733-738
    fn copy_texture(&mut self, texture: &Self::TextureId, region: Rectangle<i32, BufferCoord>, format: Fourcc)
        -> Result<Self::TextureMapping, Self::Error>;                                          // :750-755
    fn can_read_texture(&mut self, texture: &Self::TextureId) -> Result<bool, Self::Error>;   // :766
    fn map_texture<'a>(&mut self, texture_mapping: &'a Self::TextureMapping) -> Result<&'a [u8], Self::Error>;  // :774-775
}
```

### `Blit` (`mod.rs:778-806`) and `BlitFrame<Framebuffer>` (`:808-854`)
```rust
pub trait Blit where Self: Renderer {
    fn blit(&mut self, from: &Self::Framebuffer<'_>, to: &mut Self::Framebuffer<'_>,
            src: Rectangle<i32, Physical>, dst: Rectangle<i32, Physical>, filter: TextureFilter)
        -> Result<(), Self::Error>;                                                            // :798-805
}
pub trait BlitFrame<Framebuffer> where Self: Frame {
    fn blit_to(&mut self, to: &mut Framebuffer, src: Rectangle<i32, Physical>, dst: Rectangle<i32, Physical>, filter: TextureFilter) -> Result<(), Self::Error>;    // :826-832
    fn blit_from(&mut self, from: &Framebuffer, src: Rectangle<i32, Physical>, dst: Rectangle<i32, Physical>, filter: TextureFilter) -> Result<(), Self::Error>;    // :847-853
}
```
`Blit` is required only by `RenderFrameResult::blit_frame_result` (`frame_result.rs:277`). gles implements `BlitFrame<GlesTarget<'buffer>> for GlesFrame<'_, 'buffer>` (`gles/mod.rs:1639`).

---

## 7. Import traits

### 7.1 `ImportMem` (`mod.rs:483-532`)
```rust
pub trait ImportMem: Renderer {
    fn import_memory(&mut self, data: &[u8], format: Fourcc, size: Size<i32, BufferCoord>, flipped: bool)
        -> Result<Self::TextureId, Self::Error>;                                                            // :501-507
    fn update_memory(&mut self, texture: &Self::TextureId, data: &[u8], region: Rectangle<i32, BufferCoord>)
        -> Result<(), Self::Error>;                                                                          // :523-528
    fn mem_formats(&self) -> Box<dyn Iterator<Item = Fourcc>>;                                              // :531
}
```
- `data` is tightly packed: `len >= size.w * size.h * bpp` (doc :498-500; gles checks with `get_bpp(format)` `gles/mod.rs:943-949`).
- `flipped = true` ⇒ texture is y-inverted (sticky property; gles stores `y_inverted: flipped`, `:1011`).
- `update_memory`: **`data` is the full-texture-sized buffer, `region` selects the sub-rectangle** (doc :513-515). gles: `UNPACK_ROW_LENGTH = texture.size().w`, `UNPACK_SKIP_PIXELS = region.loc.x`, `UNPACK_SKIP_ROWS = region.loc.y` (`gles/mod.rs:1053-1068`). `MemoryRenderBuffer` calls it with the whole `MemoryBuffer` and a merged damage rect (`element/memory.rs:326`). A Vulkan impl: `vkCmdCopyBufferToImage` with `bufferRowLength = tex.w`, `bufferOffset = (region.y*tex.w + region.x)*bpp`.
- `mem_formats()` must include at least `Argb8888` and `Xrgb8888` (required by `ImportMemWl::shm_formats` docs :477).

### 7.2 `ImportMemWl` (`mod.rs:450-481`, cfg `wayland_frontend`)
```rust
pub trait ImportMemWl: ImportMem {
    fn import_shm_buffer(&mut self, buffer: &wl_buffer::WlBuffer,
        surface: Option<&crate::wayland::compositor::SurfaceData>,
        damage: &[Rectangle<i32, BufferCoord>]) -> Result<Self::TextureId, Self::Error>;                   // :468-473
    fn shm_formats(&self) -> Box<dyn Iterator<Item = wl_shm::Format>> {                                    // :478-480 default
        Box::new(self.mem_formats().flat_map(fourcc_to_shm_format))
    }
}
```
- Read pixels with `crate::wayland::shm::with_buffer_contents(buffer, |ptr: *const u8, len: usize, data: BufferData| ..) -> Result<T, BufferAccessError>` (`src/wayland/shm/mod.rs:241-256`); `BufferData { offset: i32, width: i32, height: i32, stride: i32, format: wl_shm::Format }` (`:454-465`); `shm_format_to_fourcc(wl_shm::Format) -> Option<Fourcc>`.
- `damage` = buffer-space rects changed since this renderer context last imported the surface; empty slice permits skipping the upload (doc :466-467). gles caches a per-surface texture in `surface.data_map` keyed by `ContextId` (`gles/mod.rs:775-781`) and only re-uploads the damaged rows; reusing the texture is what makes damage useful, because `import_surface` only calls `import_buffer` when the surface's texture slot for your context is vacant (see §10).

### 7.3 `ImportDma` (`mod.rs:615-643`)
```rust
pub trait ImportDma: Renderer {
    fn dmabuf_formats(&self) -> FormatSet { FormatSet::default() }                        // :618-620 default
    fn has_dmabuf_format(&self, format: Format) -> bool { self.dmabuf_formats().contains(&format) }   // :623-625 default
    fn import_dmabuf(&mut self, dmabuf: &Dmabuf, damage: Option<&[Rectangle<i32, BufferCoord>]>)
        -> Result<Self::TextureId, Self::Error>;                                          // :638-642
}
```
- `dmabuf_formats()` is what you advertise to clients via `zwp_linux_dmabuf` (texture-import formats/modifiers). gles returns `egl.dmabuf_texture_formats()` (`gles/mod.rs:1208-1210`).
- Cache imported images by `dmabuf.weak()` (`WeakDmabuf`, `Hash/Eq`, `upgrade()`, `is_gone()`; `src/backend/allocator/dmabuf.rs:92, 454-462`) — gles: `dmabuf_cache: HashMap<WeakDmabuf, GlesTexture>` (`gles/mod.rs:1204, 1222-1237`).
- `Dmabuf` accessors (`allocator/dmabuf.rs`): `Buffer::size()/format()/width()/height()` (:137-150; `Format {code, modifier}`), `num_planes()` (:230), `handles() -> impl Iterator<Item = BorrowedFd>` (:235), `offsets()` (:240), `strides()` (:245), `has_modifier()` (:250), `y_inverted()` (:255), `weak()` (:260), `node()` (:269), `sync_plane(idx, DmabufSyncFlags)` (:332), `map_plane(..)` (:299). `AsDmabuf::export(&self) -> Result<Dmabuf, Self::Error>` (:466-471).
- `y_inverted()` dmabufs must be sampled flipped (gles stores `y_inverted: buffer.y_inverted()` on the texture and flips the tex matrix, `:1198, :2514-2516`).

### 7.4 `ImportDmaWl` (`mod.rs:589-613`, cfg `wayland_frontend`)
```rust
pub trait ImportDmaWl: ImportDma {
    fn import_dma_buffer(&mut self, buffer: &wl_buffer::WlBuffer, _surface: Option<&SurfaceData>,
        damage: &[Rectangle<i32, BufferCoord>]) -> Result<Self::TextureId, Self::Error> {   // default :603-612
        let dmabuf = crate::wayland::dmabuf::get_dmabuf(buffer).expect("import_dma_buffer without checking buffer type?");
        self.import_dmabuf(dmabuf, Some(damage))
    }
}
```
`impl ImportDmaWl for MyRenderer {}` is sufficient (gles: `gles/mod.rs:1218`). `get_dmabuf(&WlBuffer) -> Result<&Dmabuf, UnmanagedResource>` (`src/wayland/dmabuf/mod.rs:1029`).

### 7.5 `ImportEgl` (`mod.rs:534-587`, cfg `wayland_frontend && backend_egl && use_system_lib`)
```rust
pub trait ImportEgl: Renderer {
    fn bind_wl_display(&mut self, display: &wayland_server::DisplayHandle) -> Result<(), EglError>;   // :554
    fn unbind_wl_display(&mut self);                                                                  // :560
    fn egl_reader(&self) -> Option<&EGLBufferReader>;                                                 // :568
    fn import_egl_buffer(&mut self, buffer: &wl_buffer::WlBuffer, surface: Option<&SurfaceData>,
        damage: &[Rectangle<i32, BufferCoord>]) -> Result<Self::TextureId, Self::Error>;               // :581-586
}
```
Only relevant for legacy `wl_drm` buffers. **Do not enable `use_system_lib` in skarn** and this trait disappears entirely.

### 7.6 `ImportAll` (`mod.rs:645-717`, cfg `wayland_frontend`)
```rust
pub trait ImportAll: Renderer {
    fn import_buffer(&mut self, buffer: &wl_buffer::WlBuffer, surface: Option<&SurfaceData>,
        damage: &[Rectangle<i32, BufferCoord>]) -> Option<Result<Self::TextureId, Self::Error>>;      // :669-674
}
// blanket impls — you cannot/need not implement ImportAll yourself:
#[cfg(all(feature = "wayland_frontend", feature = "backend_egl", feature = "use_system_lib"))]
impl<R: Renderer + ImportMemWl + ImportEgl + ImportDmaWl> ImportAll for R { .. }          // :678-698  (Shm | Egl | Dma)
#[cfg(all(feature = "wayland_frontend", not(all(feature = "backend_egl", feature = "use_system_lib"))))]
impl<R: Renderer + ImportMemWl + ImportDmaWl> ImportAll for R { .. }                      // :700-717  (Shm | Dma)
```
Answer to "does ImportAll require ImportEgl in 0.7?": **only when both `backend_egl` and `use_system_lib` are enabled**. With default features (`use_system_lib` off) or with a trimmed feature set, `ImportAll` = `Renderer + ImportMemWl + ImportDmaWl`. `import_buffer` returns `None` for `SinglePixel`/unknown buffers.

### 7.7 Buffer inspection helpers (`mod.rs:856-1016`, cfg `wayland_frontend`)
- `#[non_exhaustive] pub enum BufferType { Shm, Egl (cfg egl+system_lib), Dma, SinglePixel }` (:860-870)
- `pub fn buffer_type(buffer: &WlBuffer) -> Option<BufferType>` (:877) — order: dmabuf, shm, single-pixel, egl.
- `pub fn buffer_has_alpha(buffer: &WlBuffer) -> Option<bool>` (:919)
- `pub fn buffer_dimensions(buffer: &WlBuffer) -> Option<Size<i32, BufferCoord>>` (:957)
- `pub fn buffer_y_inverted(buffer: &WlBuffer) -> Option<bool>` (:999)
- Format helpers (`src/backend/allocator/format.rs`, macro-generated `pub const fn`): `get_opaque(Fourcc) -> Option<Fourcc>` (:62), `get_transparent(Fourcc) -> Option<Fourcc>` (:79), `has_alpha(Fourcc) -> bool` (:97), `get_bpp(Fourcc) -> Option<usize>` (:109), `get_depth(Fourcc) -> Option<usize>` (:121).

---

## 8. Synchronisation (`src/backend/renderer/sync/mod.rs`)

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)] pub struct Interrupted;      // :14  (impl Error)

pub trait Fence: std::fmt::Debug + Send + Sync + Downcast {                       // :24
    fn is_signaled(&self) -> bool;                                                // :26
    fn wait(&self) -> Result<(), Interrupted>;                                    // :29  blocks the thread
    fn is_exportable(&self) -> bool;                                              // :33
    fn export(&self) -> Option<OwnedFd>;                                          // :36  native (sync_file) fd
}
impl_downcast!(Fence);                                                            // :38

#[derive(Debug, Clone)]
#[must_use = "..."]
pub struct SyncPoint { fence: Option<Arc<dyn Fence>> }                            // :41-45
impl Default for SyncPoint  -> signaled()                                         // :47-51
impl SyncPoint {
    pub fn signaled() -> Self                                                     // :55
    pub fn contains_fence(&self) -> bool                                          // :62
    pub fn get<F: Fence + 'static>(&self) -> Option<&F>                           // :70  downcast
    pub fn is_reached(&self) -> bool          // true if no fence                 // :77
    pub fn wait(&self) -> Result<(), Interrupted>   // no-op if no fence          // :85
    pub fn is_exportable(&self) -> bool       // false if no fence                // :96
    pub fn export(&self) -> Option<OwnedFd>   // None if no fence                 // :104
}
impl<T: Fence + 'static> From<T> for SyncPoint                                    // :109-116
```
`sync/egl.rs:8-27` implements `Fence for EGLFence` (`wait` = `client_wait(None, false)`, `is_exportable` = `is_native()`, `export` = native fd, `is_signaled` = `client_wait(Some(Duration::ZERO), false)`).

For Vulkan: implement `Fence` on a type wrapping a `VkFence`/timeline point + optionally an exported `VK_EXTERNAL_FENCE_HANDLE_TYPE_SYNC_FD_BIT` (or `VK_EXTERNAL_SEMAPHORE_HANDLE_TYPE_SYNC_FD_BIT`) fd, so that `SyncPoint::export()` can hand KMS an `IN_FENCE_FD`. Consumers:
- `DrmCompositor` stores `render_output_result.sync` in the primary plane config (`compositor/mod.rs:2308, 2329`) and, in `build_planes`, `if supports_fencing && fence.is_none() { *fence = sync.export().map(Arc::new) }` (`:766-775`); the fd goes to `IN_FENCE_FD` (`src/backend/drm/surface/atomic.rs:1260-1261`).
- `supports_fencing` requires atomic + `DriverCapability::SyncObj` + plane has `IN_FENCE_FD` + **not NVIDIA with driver < 560.35.03** (`compositor/mod.rs:1181-1204`). With nvidia-open 610.57 this is enabled.
- `RenderFrameResult::needs_sync(&self) -> bool` = `!supports_fencing || !primary.sync.is_exportable()` (`frame_result.rs:59-66`). If true, **you** must `sync.wait()` before `queue_frame`/`commit_frame` (doc `compositor/mod.rs:2424-2425`). DrmCompositor itself never CPU-waits except in the cursor-plane copy path (`:3344`).
- For imported client dmabufs, implicit sync is expected (or explicit via `wp_linux_drm_syncobj`: `RendererSurfaceState.buffer` carries `acquire_point`/`release_point` `DrmSyncPoint`s, `utils/wayland.rs:60-66, 101-117`; smithay signals the release point when the `Buffer` is dropped).

---

## 9. Damage/commit utilities (`src/backend/renderer/utils/mod.rs`)

- `CommitCounter(usize)` (:19): `increment()` (:23), `distance(&self, previous: Option<CommitCounter>) -> Option<usize>` (:36), `From<usize>` (:47). `Copy, Ord, Default`.
- `DamageBag<N, Kind>` (:62): `new(limit)` (:242), `Default` = limit 4 (`MAX_DAMAGE_AGE`, :144), `current_commit()` (:251), `raw()` (:256), `reset()` (:264), `snapshot() -> DamageSnapshot` (:271), `add(impl IntoIterator<Item = Rectangle<N,Kind>>)` (:278), `damage_since(Option<CommitCounter>) -> Option<DamageSet>` (:290; `None` ⇒ treat as full damage).
- `DamageSnapshot<N, Kind>` (:73, `Clone`): `empty()` (:165), `current_commit()` (:180), `raw()` (:185), `damage_since(commit)` (:204-219).
- `DamageSet<N, Kind>` (:296, SmallVec of 32 rects): `from_slice` (:311), `Deref<Target=[Rectangle]>` (:318), `IntoIterator` (:327), `FromIterator` (:340), `Default`.
- `OpaqueRegions<N, Kind>` (:413, SmallVec of 16): `from_slice` (:432), `Deref`, `IntoIterator`, `FromIterator`, `Default`.
- `SurfaceView { pub src: Rectangle<f64, Logical>, pub dst: Size<i32, Logical>, pub offset: Point<i32, Logical> }` (:538-546) — viewporter crop/scale + subsurface offset. Crate-private helpers `rect_to_global`/`rect_to_local` (`utils/wayland.rs:441-459`).

---

## 10. Wayland surface buffer plumbing (`src/backend/renderer/utils/wayland.rs`)

- `pub type RendererSurfaceStateUserData = Mutex<RendererSurfaceState>;` (:36) stored in `SurfaceData.data_map`.
- `RendererSurfaceState` (:40-51, all fields `pub(crate)`): `buffer_dimensions`, `buffer_scale`, `buffer_transform`, `buffer_has_alpha`, `buffer: Option<Buffer>`, `damage: DamageBag<i32, BufferCoord>`, `renderer_seen: HashMap<ErasedContextId, CommitCounter>`, `textures: HashMap<ErasedContextId, Box<dyn Any>>`, `surface_view`, `opaque_regions: Vec<Rectangle<i32, Logical>>`. `unsafe impl Send + Sync` (:56-57) — your `TextureId` is stored as `Box<dyn Any>` here, so it must be `'static`.
- Public accessors (:263-346): `current_commit()`, `damage_since(Option<CommitCounter>) -> DamageSet<i32, BufferCoord>` (full buffer if unknown), `damage() -> DamageSnapshot`, `buffer_size() -> Option<Size<i32, Logical>>`, `buffer_scale()`, `buffer_transform()`, `surface_size()`, `buffer() -> Option<&Buffer>`, `texture<T: Texture + 'static>(&self, id: ContextId<T>) -> Option<&T>` (:321), `opaque_regions() -> Option<&[Rectangle<i32, Logical>]>`, `view() -> Option<SurfaceView>`.
- `Buffer` (:83-141): `Clone`, `Deref<Target = WlBuffer>`, `PartialEq<WlBuffer>`, `with_implicit(WlBuffer)` (:89), `with_explicit(WlBuffer, DrmSyncPoint, DrmSyncPoint)` (:103, cfg `backend_drm`). Dropping the last clone sends `wl_buffer.release` and signals the syncobj release point (:68-79). **Keep a clone of `Buffer` alive as long as your imported texture references the client memory/dmabuf** (the element holds one; DrmCompositor's scanout cache keys on it).
- `update_buffer` (:145-261): on new buffer: dims/alpha/scale/transform, `textures.clear()` (:180) → every renderer context re-imports on next `import_surface`; accumulates buffer damage (:199-212); recomputes opaque regions (:215-260).
- `pub fn on_commit_buffer_handler<D: 'static>(surface: &WlSurface)` (:369-411): call first in `CompositorHandler::commit`; walks the (non-sync-subsurface) tree, inserting `RendererSurfaceState` and updating it; installs destruction hooks that `reset()` state.
- `pub fn with_renderer_surface_state<F, T>(surface: &WlSurface, cb: F) -> Option<T> where F: FnOnce(&mut RendererSurfaceState) -> T` (:474-482).
- `pub fn import_surface<R>(renderer: &mut R, states: &SurfaceData) -> Result<(), R::Error> where R: Renderer + ImportAll, R::TextureId: 'static` (:493-533): `context_id = renderer.context_id().erased()`; `buffer_damage = data.damage_since(renderer_seen[context])`; **only if `textures[context]` is vacant** calls `renderer.import_buffer(buffer, Some(states), &buffer_damage)`; skips `SinglePixel` buffers; stores `Box::new(texture)` and records `renderer_seen`.
- `pub fn import_surface_tree<R>(renderer: &mut R, surface: &WlSurface) -> Result<(), R::Error>` same bounds (:544-585).
- `pub fn draw_render_elements<R, S, E>(frame: &mut R::Frame<'_, '_>, scale: S, elements: &[E], damage: &[Rectangle<i32, Physical>]) -> Result<Option<Vec<Rectangle<i32, Physical>>>, R::Error> where R: Renderer, R::TextureId: 'static, S: Into<Scale<f64>>, E: RenderElement<R>` (:598-684) — simple non-tracked drawing helper (front-to-back input, draws back-to-front, calls `element.draw(frame, element.src(), geometry, &element_damage, &[])`).

---

## 11. Elements (`src/backend/renderer/element/mod.rs`)

- `Id` (:50): `Id::from_wayland_resource<R: Resource>(&R)` (:80, stable per wl object), `Id::new()` (:88, unique, recycled on drop), `From<&R: Resource>` (:94). `Debug, PartialEq, Eq, Hash, Clone`.
- `pub enum UnderlyingStorage<'a> { Wayland(&'a Buffer) /*cfg wayland_frontend*/, Memory(&'a memory::MemoryBuffer) }` (:103-109). `DrmCompositor` uses it to (a) put client dmabufs on planes, (b) detect single-pixel-buffer clear colours (`compositor/mod.rs:1915-1923`), (c) copy cursor pixels into the cursor BO (`copy_element_to_cursor_bo`, `:4178-4205`, requires `element.src().loc == 0`, scale 1, `Transform::Normal`).
- `RenderingReason { FormatUnsupported, ScanoutFailed }` (:114-119); `RenderElementPresentationState { Rendering { reason: Option<RenderingReason> }, ZeroCopy, Skipped }` (:123-136); `RenderElementState { pub visible_area: usize, pub presentation_state }` (:140-147); `RenderElementStates { pub states: HashMap<Id, RenderElementState> }` with `element_render_state(id)` / `element_was_presented(id)` (:303-324); `PrimaryScanoutOutput` + `update_from_render_element_states(..)` (:167-262); `default_primary_scanout_output_compare` (:270-299).
- `#[derive(Debug, Copy, Clone, PartialEq, Eq, Default)] pub enum Kind { Cursor, #[default] Unspecified }` (:330-340). Only `Kind::Cursor` elements are considered for the cursor plane (`compositor/mod.rs:3031`).

```rust
pub trait Element {                                                                                   // :343
    fn id(&self) -> &Id;                                                                              // required
    fn current_commit(&self) -> CommitCounter;                                                        // required
    fn location(&self, scale: Scale<f64>) -> Point<i32, Physical> { self.geometry(scale).loc }        // default
    fn src(&self) -> Rectangle<f64, BufferCoords>;                                                    // required
    fn transform(&self) -> Transform { Transform::Normal }                                            // default
    fn geometry(&self, scale: Scale<f64>) -> Rectangle<i32, Physical>;                                // required
    fn damage_since(&self, scale: Scale<f64>, commit: Option<CommitCounter>) -> DamageSet<i32, Physical> { /* full geometry unless commit == current */ }  // :361-367
    fn opaque_regions(&self, _scale: Scale<f64>) -> OpaqueRegions<i32, Physical> { OpaqueRegions::default() }  // :369
    fn alpha(&self) -> f32 { 1.0 }                                                                    // :374
    fn kind(&self) -> Kind { Kind::default() }                                                        // :378
}

pub trait RenderElement<R: Renderer>: Element {                                                       // :384
    fn draw(&self, frame: &mut R::Frame<'_, '_>, src: Rectangle<f64, BufferCoords>, dst: Rectangle<i32, Physical>,
            damage: &[Rectangle<i32, Physical>], opaque_regions: &[Rectangle<i32, Physical>]) -> Result<(), R::Error>;   // :386-393
    #[inline] fn underlying_storage(&self, renderer: &mut R) -> Option<UnderlyingStorage<'_>> { None }   // :397-400 default
}

pub trait AsRenderElements<R> where R: Renderer {                                                     // :404
    type RenderElement: RenderElement<R>;
    fn render_elements<C: From<Self::RenderElement>>(&self, renderer: &mut R, location: Point<i32, Physical>, scale: Scale<f64>, alpha: f32) -> Vec<C>;   // :411-417
}
```
`Element`/`RenderElement<R>` are also implemented for `&E` (:420-485) and for `Wrap<C>` (:1355-1424, `From<C>`).
Damage/opaque rects returned by an element are **relative to the element's geometry**; `OutputDamageTracker` translates them (`damage/mod.rs:394-397`).

### `render_elements!` macro (`element/mod.rs:1121-1349`, `pub use render_elements`)
Forms (entry arms :1157-1349):
```rust
render_elements! { MyElems; A=TypeA, B=TypeB, }                       // generic over R implicitly (`@impl $name; R;`)
render_elements! { MyElems<R> where R: ImportMem; Memory=MemoryRenderBufferRenderElement<R>, }
render_elements! { MyElems<'a, R> where R: ImportMem; Memory=&'a MemoryRenderBufferRenderElement<R>, }
render_elements! { MyElems<'a, R, A, B> where ...; Owned=A, Borrowed=&'a B, }
render_elements! { MyElems<=GlesRenderer>; Texture=TextureRenderElement<GlesTexture>, }   // fixed renderer
// variant fields may add `as <OtherRenderer>` to draw through `AsMut` conversions (:632-634, :779-786)
```
Generated impls add `R: Renderer` and `<R as RendererSuper>::TextureId: 'static` plus your `where` bounds (:852-869); `From<TypeX> for MyElems` for each variant; `underlying_storage` and `draw` dispatch per variant. Attributes/doc on the enum and `#[cfg]` on variants are supported. A hidden `_GenericCatcher(Infallible)` variant exists.

---

## 12. Provided elements

### 12.1 `WaylandSurfaceRenderElement<R>` (`src/backend/renderer/element/surface.rs`)
```rust
pub fn render_elements_from_surface_tree<R, E>(renderer: &mut R, surface: &WlSurface,
    location: impl Into<Point<i32, Physical>>, scale: impl Into<Scale<f64>>, alpha: f32, kind: Kind) -> Vec<E>
where R: Renderer + ImportAll, R::TextureId: Clone + 'static, E: From<WaylandSurfaceRenderElement<R>>   // :90-102

pub enum WaylandSurfaceTexture<R: Renderer> { Texture(R::TextureId), SolidColor(Color32F) }           // :158-163
pub struct WaylandSurfaceRenderElement<R: Renderer> { id, location: Point<f64, Physical>, alpha, kind, view: SurfaceView,
    buffer: Buffer, buffer_scale: i32, buffer_transform: Transform, buffer_dimensions: Size<i32, BufferCoords>,
    damage: DamageSnapshot<i32, BufferCoords>, opaque_regions: OpaqueRegions<i32, Logical>, texture: WaylandSurfaceTexture<R> }  // :166-180

impl<R: Renderer + ImportAll> WaylandSurfaceRenderElement<R> {
    pub fn from_surface(renderer: &mut R, surface: &WlSurface, states: &SurfaceData, location: Point<f64, Physical>,
        alpha: f32, kind: Kind) -> Result<Option<Self>, R::Error> where R::TextureId: Clone + 'static   // :194-222
    pub fn buffer_size(&self) -> Size<i32, Logical>; pub fn view(&self) -> SurfaceView; pub fn texture(&self) -> &WaylandSurfaceTexture<R>   // :269-282
}
```
- `from_surface`: `import_surface(renderer, states)?` (:206), applies `wp_alpha_modifier` multiplier (:208-209), then `from_state` (:224-260) which **clones** the texture out of `RendererSurfaceState::texture(renderer.context_id())` — hence `TextureId: Clone`; single-pixel buffers become `SolidColor`.
- `Element` impl (:285-369): `id = Id::from_wayland_resource(surface)`; `current_commit = damage.current_commit()`; `geometry = Rectangle::new(location.to_i32_round(), size(scale))`; `src = view.src.to_buffer(buffer_scale as f64, buffer_transform, &buffer_size().to_f64())`; `transform = buffer_transform`; `damage_since` maps buffer damage → logical (`to_logical(scale, transform, &buffer_dims)`) → crop by `view.src` → `rect_to_global` → physical; `opaque_regions` empty if `alpha < 1.0`.
- `RenderElement<R>` impl (:371-404) `where R: Renderer + ImportAll, R::TextureId: Texture + 'static`: `underlying_storage = Some(UnderlyingStorage::Wayland(&self.buffer))`; `draw` = `frame.render_texture_from_to(texture, src, dst, damage, opaque_regions, self.buffer_transform, self.alpha)` or `frame.draw_solid(dst, damage, color * self.alpha)`.

### 12.2 `SolidColorRenderElement` (`element/solid.rs`)
- `SolidColorBuffer` (:59): `new(size: impl Into<Size<i32, Logical>>, color: impl Into<Color32F>)` (:79), `resize` (:91), `set_color` (:102), `update` (:113), `color()` (:124); each change increments an internal `CommitCounter`. `Default` (:66).
- `SolidColorRenderElement` (:131): `from_buffer(buffer, location: impl Into<Point<i32, Physical>>, scale: impl Into<Scale<f64>>, alpha: f32, kind: Kind)` (:143-153; geometry = `buffer.size.to_physical_precise_round(scale)`, `color = buffer.color * alpha`), `new(id: impl Into<Id>, geometry: Rectangle<i32, Physical>, commit: impl Into<CommitCounter>, color: impl Into<Color32F>, kind)` (:156-182), `color()` (:185).
- `Element` (:190-218): `src` = geometry size in buffer space; `opaque_regions` = full geometry iff `color.is_opaque()`; `alpha = color.a()`.
- `impl<R: Renderer> RenderElement<R>` for **any** renderer (:220-237): `draw` = `frame.draw_solid(dst, damage, self.color)`; `underlying_storage = None`.
- `AsRenderElements<R> for SolidColorBuffer` (:239-254).

### 12.3 `MemoryRenderBufferRenderElement<R>` (`element/memory.rs`) — software cursor path
- `MemoryBuffer` (:129): `new(format, size)` (:149, zeroed, `stride = w * bpp/8`), `from_slice(mem, format, size)` (:162), `size()`, `format()`, `stride()` (:175-187), `resize(size) -> bool` (:190), `Deref/DerefMut<[u8]>` (:205-217). `Default` = `Abgr8888` (:136-145).
- `MemoryRenderBuffer` (:345, `Clone`, `Arc<Mutex<..>>`): `new(format: Fourcc, size, scale: i32, transform: Transform, opaque_regions: Option<Vec<Rectangle<i32, Buffer>>>)` (:361), `from_memory(MemoryBuffer, scale, transform, opaque_regions)` (:376), `from_slice(..)` (:390), `render(&mut self) -> RenderContext<'_>` (:406).
- `RenderContext<'_>` (:418): `resize(size)` (:430), `draw<F, E>(f: FnOnce(&mut [u8]) -> Result<Vec<Rectangle<i32, Buffer>>, E>) -> Result<(), E>` (:437), `update_opaque_regions(Option<Vec<..>>)` (:447); `Drop` pushes accumulated damage into the `DamageBag` (:452-459).
- Internal `import_texture` (:307-340): per-`ErasedContextId` cache of `Box<dyn Any + Send>`; first time `renderer.import_memory(&mem, mem.format(), mem.size(), false)`, afterwards `renderer.update_memory(tex, &mem, merged_damage_rect)` when damage since `renderer_seen` is non-empty. Requires `R::TextureId: Send + Clone + 'static`.
- `MemoryRenderBufferRenderElement<R: Renderer>` (:463-476): `from_buffer(renderer: &mut R, location: impl Into<Point<f64, Physical>>, buffer: &MemoryRenderBuffer, alpha: Option<f32>, src: Option<Rectangle<f64, Logical>>, size: Option<Size<i32, Logical>>, kind: Kind) -> Result<Self, R::Error> where R: ImportMem, R::TextureId: Send + Clone + 'static` (:481-521).
- `Element` (:535-629): `src = self.src.to_buffer(buffer_scale, buffer_transform, &size)`; damage/opaque mapped from buffer to physical.
- `RenderElement<R>` (:631-661) `where R: Renderer + ImportMem, R::TextureId: 'static`: `draw` = `render_texture_from_to(&self.texture, src, dst, damage, opaque_regions, self.buffer_transform, self.alpha)`; `underlying_storage = Some(UnderlyingStorage::Memory(&self.buffer))` — this is what lets `DrmCompositor` memcpy a `Kind::Cursor` element into the cursor plane BO without your renderer (`copy_element_to_cursor_bo`, `compositor/mod.rs:4178`).

### 12.4 `TextureRenderElement<T>` (`element/texture.rs`) — static/hardware textures
- `TextureBuffer<T: Texture>` (:216, `Clone`): `from_texture<R: Renderer<TextureId = T>>(renderer: &R, texture: T, scale: i32, transform: Transform, opaque_regions: Option<Vec<Rectangle<i32, Buffer>>>)` (:227), `from_memory<R: Renderer<TextureId = T> + ImportMem>(renderer, data, format, size, flipped, scale, transform, opaque_regions) -> Result<Self, R::Error>` (:246), `format()` (:267).
- `TextureRenderBuffer<T>` (:277): same constructors (:289, :309) + `update_from_texture` (:330), `update_from_memory(renderer, data, region, opaque_regions)` (:347), `render() -> RenderContext<'_, T>` (:362; `draw(FnOnce(&mut T) -> Result<Vec<Rectangle<i32, Buffer>>, E>)` :386), `format()` (:371). Both assert `context_id == renderer.context_id()`.
- `TextureRenderElement<T>` (:416): `from_texture_render_buffer(location: impl Into<Point<f64, Physical>>, buffer, alpha: Option<f32>, src: Option<Rectangle<f64, Logical>>, size: Option<Size<i32, Logical>>, kind)` (:441, `T: Clone`), `from_texture_buffer(..)` (:466), `from_texture_with_damage(id, context_id: ContextId<T>, location, texture, scale, transform, alpha, src, size, opaque_regions: Option<Vec<Rectangle<i32, Buffer>>>, snapshot: DamageSnapshot<i32, Buffer>, kind)` (:494-528), `from_static_texture(..)` (:533-560, empty snapshot).
- `impl<R, T> RenderElement<R> for TextureRenderElement<T> where R: Renderer<TextureId = T>, T: Texture` (:682-712): refuses to draw if `frame.context_id() != self.context_id` (warns, returns Ok).

### 12.5 Element adapters (`element/utils/elements.rs`, re-exported from `element::utils`)
- `RescaleRenderElement<E>` (:14): `from_element(element: E, origin: Point<i32, Physical>, scale: impl Into<Scale<f64>>)` (:26); scales geometry/damage/opaque about `origin`.
- `CropRenderElement<E>` (:115): `from_element(element: E, scale: impl Into<Scale<f64>>, crop_rect: Rectangle<i32, Physical>) -> Option<Self>` (:133-182); recomputes `src` into buffer space using `element.transform()`.
- `Relocate { Absolute, Relative }` (:299); `RelocateRenderElement<E>::from_element(element, location: impl Into<Point<i32, Physical>>, relocate: Relocate)` (:316).
- All three forward `draw`/`underlying_storage` (`impl<R: Renderer, E: RenderElement<R>> RenderElement<R>`, :95, :279, :381).
- `ConstrainScaleBehavior { Fit, Zoom, Stretch, CutOff }` (:401), `ConstrainAlign` bitflags (:417-446), `constrain_as_render_elements(..)` (:454-488), `constrain_render_elements(elements, origin, constrain, reference, behavior, align, scale) -> impl Iterator<Item = CropRenderElement<RelocateRenderElement<RescaleRenderElement<E>>>>` (:500-570).
- `element/utils/wayland.rs:11-33`: `select_dmabuf_feedback(element: impl Into<Id>, states: &RenderElementStates, default_feedback: &DmabufFeedback, scanout_feedback: &DmabufFeedback) -> &DmabufFeedback` — returns scanout tranche for `ZeroCopy` or `Rendering{reason: Some(..)}`.

---

## 13. `OutputDamageTracker` contract (`src/backend/renderer/damage/mod.rs`)

```rust
pub fn render_output<E, R>(&mut self, renderer: &mut R, framebuffer: &mut R::Framebuffer<'_>, age: usize,
    elements: &[E], clear_color: impl Into<Color32F>) -> Result<RenderOutputResult<'_>, Error<R::Error>>
where E: RenderElement<R>, R: Renderer, R::TextureId: Texture                                    // :316-327
pub struct RenderOutputResult<'a> { pub sync: SyncPoint, pub damage: Option<&'a Vec<Rectangle<i32, Physical>>>, pub states: RenderElementStates }  // :214-221
pub enum Error<E: std::error::Error> { Rendering(E), OutputNoMode(OutputNoMode) }                  // :202-210
pub fn new(size, scale, transform) / from_output(&Output) / from_mode_source(..)                  // :243, :271, :291
pub fn damage_output<'a,'e,E: Element>(&'a mut self, age: usize, elements: &'e [E]) -> Result<(Option<&'a Vec<Rectangle<i32, Physical>>>, RenderElementStates), OutputNoMode>   // :464
```
Call sequence into your renderer (:365-445): `renderer.render(framebuffer, output_size, output_transform.invert())` → `frame.clear(clear_color, &(damage − opaque))` → for each visible element back-to-front: `element.draw(&mut frame, element.src(), element.geometry(scale), &damage_rel_to_element, &opaque_rel_to_element)` → `frame.finish()`. On error, tracker state is reset (full redraw next time). `elements` are given **front-to-back**. If nothing is damaged, no `render()` happens and `sync = SyncPoint::signaled()`, `damage = None` (:222-229, :348-351).

---

## 14. `DrmCompositor` contract with the renderer (`src/backend/drm/compositor/mod.rs`)

```rust
pub fn render_frame<'a, R, E>(&mut self, renderer: &mut R, elements: &'a [E], clear_color: impl Into<Color32F>, frame_flags: FrameFlags)
    -> Result<RenderFrameResult<'a, A::Buffer, F::Framebuffer, E>, RenderFrameErrorType<A, F, R>>
where E: RenderElement<R>, R: Renderer + Bind<Dmabuf>, R::TextureId: Texture + 'static     // :1684-1695
pub fn queue_frame(&mut self, user_data: U) -> FrameResult<(), A, F>                        // :2433
pub fn commit_frame(&mut self) -> FrameResult<(), A, F>                                     // :2479
pub fn frame_submitted(&mut self) -> FrameResult<Option<U>, A, F>                           // :2604
pub fn set_debug_flags(&mut self, flags: DebugFlags) / debug_flags()                        // :2738, :2746
pub fn reset_buffers(&mut self) / reset_buffer_ages(&mut self)                              // :2617, :2625
```
`FrameFlags` bitflags (:1019-1041): `ALLOW_PRIMARY_PLANE_SCANOUT=1`, `ALLOW_PRIMARY_PLANE_SCANOUT_ANY=2`, `ALLOW_OVERLAY_PLANE_SCANOUT=4`, `ALLOW_CURSOR_PLANE_SCANOUT=8`, `SKIP_CURSOR_ONLY_UPDATES=16`, `ALLOW_SCANOUT = 1|4|8`, `DEFAULT = ALLOW_SCANOUT`.
Renderer interactions inside `render_frame`: `element.underlying_storage(renderer)` for plane assignment / clear-colour shortcut (:1915); swapchain slot `export()` → `Dmabuf` (:2183); `renderer.debug_flags()/set_debug_flags` (:2190-2191, :2247); `renderer.bind(&mut dmabuf)` (:2240); `damage_tracker.render_output(..)` (:2243); `renderer.cleanup_texture_cache()` (:2255, :2343); result `sync` stored for `IN_FENCE_FD` export (:2308, :2329, :766-775). `RenderFrameResult` fields (`frame_result.rs:40-56`): `is_empty`, `states`, `primary_element: PrimaryPlaneElement`, `overlay_elements: Vec<&E>`, `cursor_element: Option<&E>`; `needs_sync()` (:59-66).

---

## 15. Minimal skeleton (mirrors `src/backend/renderer/test.rs:58-105, 212-300` `DummyRenderer`)

```rust
impl RendererSuper for VkRenderer {
    type Error = VkError;                     // : std::error::Error
    type TextureId = VkTexture;               // Clone + Send + Sync(recommended) + 'static, impl Texture (Debug)
    type Framebuffer<'buffer> = VkTarget<'buffer>;   // impl Texture; holds &'buffer mut Dmabuf + VkImage/VkImageView
    type Frame<'frame, 'buffer> = VkFrame<'frame, 'buffer> where 'buffer: 'frame, Self: 'frame;  // impl Frame<Error=VkError, TextureId=VkTexture>
}
impl Renderer for VkRenderer { context_id, downscale_filter, upscale_filter, set_debug_flags, debug_flags, render, wait, [cleanup_texture_cache] }
impl Frame for VkFrame<'_, '_> { type Error = VkError; type TextureId = VkTexture; context_id, clear, draw_solid, render_texture_from_to, transformation, wait, finish }
impl Bind<Dmabuf> for VkRenderer { fn bind<'a>(&mut self, dmabuf: &'a mut Dmabuf) -> Result<VkTarget<'a>, VkError>; fn supported_formats(&self) -> Option<FormatSet> }
impl ImportMem for VkRenderer { import_memory, update_memory, mem_formats }
impl ImportMemWl for VkRenderer { import_shm_buffer }        // cfg wayland_frontend
impl ImportDma for VkRenderer { import_dmabuf, dmabuf_formats, [has_dmabuf_format] }
impl ImportDmaWl for VkRenderer {}                          // gives ImportAll via blanket impl (no ImportEgl needed without use_system_lib)
impl Fence for VkFenceHandle { is_signaled, wait, is_exportable, export }   // SyncPoint::from(handle) in Frame::finish
// optional: impl Blit for VkRenderer + impl BlitFrame<VkTarget<'b>> for VkFrame<'_, 'b>; impl ExportMem; impl Offscreen<VkTexture>
```
Behavioural checklist derived from the gles reference:
1. `render()`: set viewport/scissor to `output_size`, premultiplied blend `(ONE, ONE_MINUS_SRC_ALPHA)`, projection = `flip * dst_transform.matrix() * ortho(output_size after w/h swap for 90/270)`.
2. `clear(color, at)`: fill `at` rects (output space) without blending.
3. `draw_solid(dst, damage, color)`: rects = `dst.loc + clamp(damage_i, dst.size)`; blend off when `color.is_opaque()`.
4. `render_texture_from_to`: per damage rect quad at `dst.loc + rect`, UV from `build_texture_mat(src, dst, tex.size(), src_transform)` (+ y-flip when texture y-inverted); blend off for damage ∩ opaque_regions when `alpha == 1.0`; `alpha` multiplies the premultiplied sample. Filters: `downscale_filter` = minification, `upscale_filter` = magnification.
5. `finish()`: submit, return `SyncPoint::from(fence)` exportable as sync_file so `DrmCompositor` can pass `IN_FENCE_FD`; otherwise callers must `needs_sync()`+`wait()`.
6. `wait(sync)`: if `sync.get::<VkFenceHandle>()` → GPU wait on your own semaphore; else if `sync.export()` → import sync_fd into a `VkSemaphore` and wait; else `sync.wait()` on CPU.
7. Import caches: dmabuf textures keyed by `WeakDmabuf`; shm textures cached in `SurfaceData.data_map` keyed by `ContextId` and updated by `damage`; keep `Buffer`/`Dmabuf` alive while images reference them.

---

## Critic corrections and additions

Spot-checked line-by-line against the 0.7.0 tree (`Cargo.toml:3 version = "0.7.0"`). Every trait definition in `src/backend/renderer/mod.rs` was diffed against the report; the element/utils/sync/geometry claims were verified by grep. Verdict: no hallucinated-from-another-version API. Findings below are ordered errors → omissions/additions → verified-OK list.

### Errors (all minor; no signature was wrong)

1. **`render_elements!` macro line refs are wrong.** Report says `element/mod.rs:1121-1349`, entry arms `:1157-1349`. Actual: doc comment starts ~`:1120`; `#[macro_export] macro_rules! render_elements` at `element/mod.rs:1276-1277`; entry arms `:1278-1340`; `pub use render_elements;` at `:1342`. The worker macro `macro_rules! render_elements_internal` is at `:492`; the generated impl bounds `<$renderer as RendererSuper>::TextureId: 'static` appear at `:593, :611, :856, :864, :874, :882, :892, :903, :916, :927, :944` (report's ":852-869" is approximately right).
2. **gles blend-func citation off by 3 lines.** `glBlendFunc(ONE, ONE_MINUS_SRC_ALPHA)` is at `gles/mod.rs:2062` (also `:2230, :2260, :2593`); `:2059` is `Enable(SCISSOR_TEST)`.
3. **`RenderFrameResult::needs_sync` is conditional on the primary plane being the swapchain.** Exact body (`frame_result.rs:60-66`):
   ```rust
   pub fn needs_sync(&self) -> bool {
       if let PrimaryPlaneElement::Swapchain(ref element) = self.primary_element {
           !self.supports_fencing || !element.sync.is_exportable()
       } else { false }
   }
   ```
   i.e. when the primary plane is direct-scanout of a client element (`PrimaryPlaneElement::Element`) it returns `false` regardless of fencing support.
4. **`copy_element_to_cursor_bo` has a fourth precondition the report omitted**: `output_transform == Transform::Normal` in addition to `element.src().loc == 0`, `element_scale == 1`, `element.transform() == Normal` (`compositor/mod.rs:4195-4202`).
5. Trivial line refs: `Id::from_wayland_resource` is `element/mod.rs:76` and `Id::new` `:80` (report :80/:88); the `LazyLock<ContextId<DummyTexture>>` in `test.rs` is `:34` (report :33); `impl Blit for GlesRenderer` is `gles/mod.rs:1669` (report only cited the `BlitFrame` impl at `:1639`, which is correct).
6. **`get_bpp` returns *bits* per pixel**, not bytes (`allocator/format.rs:109`; gles does `get_bpp(format)? / 8` at `gles/mod.rs:945`; `MemoryBuffer::new` stride = `w * bpp / 8`). The report's "`len >= size.w * size.h * bpp`" should read `size.w * size.h * get_bpp(format) / 8` bytes. (The trait doc itself at `mod.rs:499` says "`size.w * size.h * bits_per_pixel`", which is the same upstream sloppiness.)
7. The comment at `compositor/mod.rs:769-771` ("…or the surface does not support fencing force a wait") is stale — there is **no** CPU wait in `build_planes`; the only `.wait()` in the compositor is the pixman cursor path `:3344`. The report's statement ("DrmCompositor itself never CPU-waits except in the cursor-plane copy path") is correct; noting it so nobody "fixes" the renderer to match the comment.

### Omissions / additions (filled from source)

A. **Cursor plane path has a pixman fallback the report did not mention** (`compositor/mod.rs:3240-3350`). For a `Kind::Cursor` element (`:3031`) the compositor first tries `copy_element_to_cursor_bo` (memcpy from `UnderlyingStorage`, preconditions in Error 4). If that fails and `feature = "renderer_pixman"` (in `default`), it renders the element's `UnderlyingStorage` (`Wayland(shm buffer)` or `Memory`) into the cursor BO with an internal `PixmanRenderer` (`cursor_state.pixman_renderer: Option<PixmanRenderer>`, field `:849-850`, created `:1219-1237`), doing `pixman_renderer.bind(&mut cursor_dst)` / `.render(..)` / `frame.finish()?.wait()` (`:3329-3344`). Only if both fail (e.g. element has no `underlying_storage`, or it is a dmabuf) is the cursor composited on the primary plane through **your** renderer. Consequence for skarn: the custom renderer is never asked to draw into the cursor plane; `MemoryRenderBufferRenderElement` + `Kind::Cursor` is sufficient for a hardware cursor.

B. **GAT lifetimes need not be used.** `test.rs:58-67` shows the minimal legal form:
   ```rust
   impl RendererSuper for DummyRenderer {
       type Error = DummyError;
       type TextureId = DummyTexture;
       type Framebuffer<'buffer> = DummyFramebuffer;          // no lifetime inside is fine
       type Frame<'frame, 'buffer> = DummyFrame where 'buffer: 'frame, Self: 'frame;
   }
   // and Renderer::render may name the concrete types (test.rs:82-91):
   fn render<'frame, 'buffer>(&'frame mut self, _target: &'frame mut DummyFramebuffer,
       _size: Size<i32, Physical>, _dst_transform: Transform)
       -> Result<DummyFrame, Self::Error> where 'buffer: 'frame { Ok(DummyFrame) }
   ```
   gles omits `Self: 'frame` in its `where` clause (`gles/mod.rs:2011-2014`); both compile.

C. **`Fence` requires `'static` in practice.** `Fence: Debug + Send + Sync + Downcast` (`sync/mod.rs:24`) and `impl_downcast!(Fence)` (`:38`) — `Downcast` is built on `Any`, so a Vulkan fence wrapper cannot borrow anything; `From<T: Fence + 'static> for SyncPoint` (`:109`). `Interrupted` implements `Display` ("Wait for Fence was interrupted") + `Error` (`:16-22`).

D. **shm format helpers location.** `pub const fn fourcc_to_shm_format(Fourcc) -> Option<wl_shm::Format>` and `pub const fn shm_format_to_fourcc(wl_shm::Format) -> Option<Fourcc>` are macro-generated in `src/wayland/shm/mod.rs:318` / `:328` (module `crate::wayland::shm`). `with_buffer_contents` closure type is `FnOnce(*const u8, usize, BufferData) -> T` (`shm/mod.rs:241-244`); a `with_buffer_contents_mut` exists at `:279`. `BufferData { offset, width, height, stride: i32, format: wl_shm::Format }` verified `:454-460` (all `pub`).

E. **`Dmabuf::size()/format()` come from the `allocator::Buffer` trait** (`impl Buffer for Dmabuf`, `allocator/dmabuf.rs:136-149`), so call sites need `use smithay::backend::allocator::Buffer as _;`. `Format` returned is `{ code: self.0.format, modifier: self.0.modifier }`. The inherent accessors (`num_planes :230`, `handles :235`, `offsets :240`, `strides :245`, `has_modifier :250`, `y_inverted :255`, `weak :260`, `node :269`, `map_plane :299`, `sync_plane :332`) and `WeakDmabuf::{upgrade :454, is_gone :460}`, `AsDmabuf::export :466-471` verified.

F. **Consumers of the optional traits (grep over `src/`, excluding renderer impls):** `Blit` is bounded only in `frame_result.rs:277` (`blit_frame_result`); `ExportMem` and `Offscreen<_>` have **no** in-crate consumers outside the renderer implementations — they exist for compositor-side screencopy/readback. So for skarn they are strictly optional.

G. **Vulkan in smithay 0.7 (for orientation):** `default` features include `backend_vulkan` (`ash 0.38`, `Cargo.toml:30`), which provides `backend::vulkan::{Instance, PhysicalDevice, DriverInfo, AppInfo, version::Version}` (`src/backend/vulkan/mod.rs:130-627`) and `backend::allocator::vulkan::{VulkanAllocator, VulkanImage}` (`allocator/vulkan/mod.rs:125, :384`; `impl Allocator for VulkanAllocator :353`). There is **no** Vulkan `Renderer` implementation anywhere in 0.7 — a custom one is genuinely required.

H. **Stale comments mentioning `Unbind`** exist at `multigpu/mod.rs:956` and `:992` ("Bind requires Unbind"); there is no such trait — grep of `src/` for `Unbind` matches only these comments, EGL's `UnbindWaylandDisplayWL`, and `ImportEgl::unbind_wl_display`. Confirms report §0.

I. **`SmallVec` capacities**: `DamageBag` stores per-commit `SmallVec<[Rect; MAX_DAMAGE_RECTS=16]>` (`utils/mod.rs:76, :145`), `DamageSet` = `MAX_DAMAGE_SET = 32` (`:146, :297`), `OpaqueRegions` = `MAX_OPAQUE_REGIONS = 16` (`:410, :414`). `MAX_DAMAGE_AGE = 4` (`:144`).

J. **`render_elements_from_surface_tree` body** (`surface.rs:102-155`): converts `location` to `Point<f64, Physical>`, walks `compositor::with_surface_tree_downward`, adds `view.offset.to_f64().to_physical(scale)` per (sub)surface (`:116, :131`), and calls `from_surface(renderer, surface, states, location, alpha, kind)` for each surface that has a `RendererSurfaceStateUserData`; errors from `from_surface` are logged and the surface skipped (returns `Vec<E>`, not `Result`).

K. **Derives worth knowing:** `UnderlyingStorage<'a>` is `#[derive(Debug, Clone)]` (`element/mod.rs:101`); `BufferType` is `#[non_exhaustive] #[derive(Debug)]` (`mod.rs:857-859`); `SurfaceView` is `Debug, Default, PartialEq, Clone, Copy` (`utils/mod.rs:538`); `Transform` derives `Default` via `#[derive(Default)]` + `#[default] Normal` (`geometry.rs:1611-1616`).

L. **`OutputDamageTracker` passes the *inverted* output transform**: `let output_transform = output_transform.invert();` (`damage/mod.rs:335`) then `renderer.render(framebuffer, output_size, output_transform)` (`:369`) — confirms report §13. `output_geo = Rectangle::from_size(output_transform.transform_size(output_size))` (`:340`).

### Verified OK (checked line-by-line against source)

- `ContextId<T>`/`ErasedContextId` struct + all impls (`mod.rs:72-150`), `TextureFilter` (`:169-176`, variant docs indeed swapped), `Transform::matrix` all 8 matrices (`:178-193`), `From<wl_output::Transform>` (`:196-212`).
- `Bind<Target>` incl. `supported_formats` default (`:215-229`).
- `Texture` (`:232-250`) and `TextureMapping` (`:254-263`) — exact.
- `Frame` — every method incl. the `render_texture_at` default body (`:269-358`) — exact.
- `DebugFlags` (`:361-368`), `RendererSuper` (`:371-383`), `Renderer` incl. `render` lifetimes and `cleanup_texture_cache` default (`:388-435`), `Offscreen` (`:440-447`).
- `ImportMemWl` (`:452-481`), `ImportMem` (`:484-531`), `ImportEgl` + its triple cfg (`:534-587`), `ImportDmaWl` default body (`:591-613`), `ImportDma` defaults (`:616-643`), `ImportAll` trait (`:650-674`) and both blanket impls with their cfgs (`:678-698`, `:700-717`) — exact. Answer "ImportAll requires ImportEgl only under `backend_egl && use_system_lib`" is correct; `use_system_lib` is not in `default` (`Cargo.toml [features]`).
- `ExportMem` (`:720-776`), `Blit` (`:781-806`), `BlitFrame<Framebuffer>` (`:809-854`), `BufferType`/`buffer_type`/`buffer_has_alpha`/`buffer_dimensions`/`buffer_y_inverted` (`:860-999`).
- `sync/mod.rs`: `Interrupted`, `Fence`, `SyncPoint` and all 7 methods + `Default` + `From<T: Fence>` — exact; `sync/egl.rs` `Fence for EGLFence` — exact.
- `color.rs`: `Color32F` — every item and line number exact.
- `element/mod.rs`: `Id`, `UnderlyingStorage`, `Kind` (`:330-340`), `Element` (`:343-381`, default bodies exact), `RenderElement<R>` (`:384-401`), `AsRenderElements<R>` (`:404-418`), `&E` and `Wrap<C>` impls.
- `element/surface.rs`: `render_elements_from_surface_tree` signature + bounds (`:90-101`), `WaylandSurfaceTexture` (`:158`), `from_surface` signature + bounds + body (import_surface → alpha-modifier → from_state clone) (`:191-260`), `Element` impl (`:285-369`), `RenderElement` impl + bounds + `draw` body (`:371-404`) — exact.
- `element/memory.rs`: `MemoryBuffer` API (`:129-217`), `import_texture` cache/update logic + bounds `Send + Clone + 'static` (`:307-340`), `MemoryRenderBuffer::new` (`:361`), `from_buffer` signature + bounds (`:481-493`), `RenderElement` bounds (`:631-634`).
- `element/solid.rs`: `SolidColorBuffer` API, `from_buffer` (`:143-153`), `new` (`:156`), `impl<R: Renderer> RenderElement<R>` (`:220`), `AsRenderElements` (`:239`).
- `element/texture.rs`: `TextureBuffer::from_texture(renderer: &R, ..)` (`:227-241`), all listed line refs, `RenderElement` impl bounds `R: Renderer<TextureId = T>` (`:682-685`).
- `element/utils/elements.rs`: `Rescale/Crop/RelocateRenderElement` ctor lines, `constrain_*` signatures (`:454-570`); `element/utils/wayland.rs:11 select_dmabuf_feedback`.
- `renderer/utils/mod.rs`: `CommitCounter`, `DamageBag`, `DamageSnapshot`, `DamageSet`, `OpaqueRegions`, `SurfaceView` — line refs exact.
- `renderer/utils/wayland.rs`: `RendererSurfaceStateUserData` (`:36`), `RendererSurfaceState` fields (`:40-51`) + `unsafe impl Send/Sync` (`:56-57`), `InnerBuffer::drop` releases + signals release point (`:68-79`), `Buffer` ctors (`:89, :103`), `update_buffer` `textures.clear()` (`:180`), accessors (`:267-344`, `texture<T: Texture + 'static>` at `:321`), `on_commit_buffer_handler<D: 'static>` (`:369-411`), `with_renderer_surface_state` (`:474`), `import_surface` bounds + vacant-entry/SinglePixel-skip logic (`:493-533`), `import_surface_tree` (`:544`), `draw_render_elements` signature (`:598-608`).
- `utils/geometry.rs`: all listed `Point`/`Size`/`Rectangle`/`Transform` method line numbers, `Transform` enum + derives, `transform_rect_in` body, `Rectangle::to_buffer` (transform_rect_in then upscale) and `Size<Buffer>::to_logical` (downscale then `invert().transform_size`) bodies. `crate::utils` re-exports `Buffer, Coordinate, Logical, Physical, Point, Raw, Rectangle, Scale, Size, Transform` (`utils/mod.rs:26-28`).
- Cross-refs: `OutputDamageTracker::render_output` bounds (`damage/mod.rs:316-327`); `DrmCompositor::render_frame` bounds (`compositor/mod.rs:1684-1695`), `renderer.bind(&mut dmabuf)` (`:2239-2241`), `render_output` (`:2243`), debug-flag override/restore (`:2190-2191, :2247`), `cleanup_texture_cache` (`:2255, :2343`), sync stored (`:2308, :2329`), fence export `*fence = sync.export().map(Arc::new)` (`:773`), NVIDIA `< (560, 35, 3)` gate (`:1204, :1387`), `IN_FENCE_FD` (`atomic.rs:1259-1263`), `FrameFlags` (`:1022-1038`), public fns (`:2433, :2479, :2604, :2617, :2625, :2738, :2746`), single-pixel clear-colour shortcut (`:1915-1923`); `blit_frame_result` bounds (`frame_result.rs:266-280`); `desktop::space` bounds `R: Renderer + ImportAll`, `R::TextureId: Clone + Texture + 'static` (`space/mod.rs:578-591, :667-687`).
- gles reference citations: `RendererSuper` impl (`:2007-2015`), `GlesFrame` fields (`:328-330`), `supported_formats` (`:1506-1508`), `Bind`/`Offscreen`/`ImportDma(Wl)`/`ImportMem(Wl)`/`ExportMem` impl lines, shm cache keyed by `ContextId<GlesTexture>` (`:775-779`), `y_inverted` stores (`:1011, :1198`), `UNPACK_*` (`:1054-1056`), `dmabuf_cache` keyed by `WeakDmabuf` (`:303, :1223`), w/h swap (`:2066-2067`), `flip180 * transform.matrix() * renderer` (`:2088-2090`), `wait` fallback chain (`:2117-2139`), `finish` `ExportFence`/`Flush`/`Finish` (`:2313-2342`), `Drop` calls `finish_internal` + `wait` (`:2966-2970`), `GlesTexture::format` opaque-variant (`texture.rs:174-180`).
- No `Unbind` trait, no `Renderer::id()` in 0.7 — confirmed by grep.
