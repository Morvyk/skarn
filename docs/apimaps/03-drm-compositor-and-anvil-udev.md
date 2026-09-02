# smithay 0.7.0 — DRM/KMS output stack + anvil udev backend (API map 03)

Source tree: `scratchpad/smithay-0.7` (Cargo.toml `version = "0.7.0"`). All paths below are relative to that root; `file:line` refers to the 0.7.0 checkout.
Dependency versions pinned by smithay 0.7 (Cargo.toml:31-72): `drm = 0.14.0`, `drm-ffi = 0.9.0`, `drm-fourcc = ^2.2`, `gbm = 0.18.0` (feature `drm-support`), `calloop = 0.14.0`, `input = 0.9.0`, `libseat = 0.2.3`, `udev = 0.9.0`, `ash = 0.38.0`, `rustix = 1.0.7`, `wayland-server = 0.31.9`.
Cargo features that matter for a KMS-only compositor (Cargo.toml:87-112): `backend_drm` (= drm + drm-ffi), `backend_gbm` (needs `backend_drm`), `backend_udev`, `backend_libinput`, `backend_session_libseat`, `wayland_frontend`, `desktop`. The `compositor` and `output` DRM submodules are gated on `all(feature = "wayland_frontend", feature = "backend_gbm")` (src/backend/drm/mod.rs:78-88). `renderer_pixman` only adds the cursor-plane software fallback (see §6.9). NOTE: `src/backend/vulkan` in 0.7 is only an `Instance`/`PhysicalDevice` helper and `src/backend/allocator/vulkan` is only a `VulkanAllocator` — there is **no Vulkan renderer** in 0.7; a custom one must implement the renderer traits listed in §9.

---

## 1. `smithay::backend::drm` module surface (src/backend/drm/mod.rs)

Re-exports (mod.rs:90-101):
```rust
pub use device::{DrmDevice, DrmDeviceFd, DrmDeviceNotifier, DrmEvent, EventMetadata as DrmEventMetadata, PlaneClaim, Time as DrmEventTime, WeakDrmDeviceFd};
pub use drm::node::{CreateDrmNodeError, DrmNode, NodeType};
pub use error::AccessError as DrmAccessError;
pub use error::Error as DrmError;
pub use surface::gbm::{Error as GbmBufferedSurfaceError, GbmBufferedSurface};   // legacy single-plane helper, not needed
pub use surface::{DrmSurface, PlaneConfig, PlaneDamageClips, PlaneState, VrrSupport};
```
Submodules: `compositor`, `dumb`, `exporter`, `gbm`, `output` (mod.rs:78-88).

### 1.1 `Framebuffer` trait (mod.rs:121-124)
```rust
pub trait Framebuffer: AsRef<framebuffer::Handle> {
    fn format(&self) -> drm_fourcc::DrmFormat;
}
```
Anything used as `ExportFramebuffer::Framebuffer` must implement this (plus `Debug + 'static` for `DrmCompositor`). Dropping should destroy the KMS FB (see `GbmFramebuffer` §4.3).

### 1.2 `Planes` / `PlaneInfo` (mod.rs:126-152)
```rust
pub struct Planes { pub primary: Vec<PlaneInfo>, pub cursor: Vec<PlaneInfo>, pub overlay: Vec<PlaneInfo> }
pub struct PlaneInfo {
    pub handle: plane::Handle,
    pub type_: PlaneType,                       // drm::control::PlaneType
    pub zpos: Option<i32>,
    pub formats: FormatSet,                     // backend::allocator::format::FormatSet (IndexSet<DrmFormat>)
    pub size_hints: Option<Vec<Size<u16, Physical>>>,   // from SIZE_HINTS blob (cursor planes)
}
```
`planes()` (mod.rs:154-215) only returns cursor/overlay planes when `UniversalPlanes` client cap was accepted. `plane_formats()` (mod.rs:285-397) reads `IN_FORMATS` blob when `DriverCapability::AddFB2Modifiers == 1`; otherwise every fourcc is inserted with `DrmModifier::Invalid`, and cursor planes additionally get `Linear`. Empty set falls back to `Argb8888/Invalid`.

---

## 2. Device layer (src/backend/drm/device/)

### 2.1 `DeviceFd` (src/utils/fd.rs:11) and `DrmDeviceFd` (device/fd.rs:43-104)
```rust
pub struct DeviceFd(Arc<OwnedFd>);        // impl From<OwnedFd>, AsFd, AsRawFd, FromRawFd, PartialEq
pub struct DrmDeviceFd(Arc<InternalDrmDeviceFd>);   // Clone + PartialEq + AsFd + AsRawFd + drm::Device + drm::control::Device
impl DrmDeviceFd {
    pub fn new(fd: DeviceFd) -> DrmDeviceFd;                       // fd.rs:68  tries acquire_master_lock(); warns + continues unprivileged on failure
    pub fn device_fd(&self) -> DeviceFd;                            // fd.rs:91
    pub fn dev_id(&self) -> rustix::io::Result<libc::dev_t>;        // fd.rs:96  fstat().st_rdev
    pub fn downgrade(&self) -> WeakDrmDeviceFd;                     // fd.rs:101
}
pub struct WeakDrmDeviceFd(Weak<..>);  // fd.rs:111  new(), upgrade() -> Option<DrmDeviceFd>
```
Drop of the last `DrmDeviceFd` releases DRM master if it was acquired (fd.rs:22-31). Never create two `DrmDeviceFd` from the same `DeviceFd` — clone instead.

### 2.2 `DrmDevice` (device/mod.rs:112-491)
```rust
pub struct DrmDevice { /* dev_id, internal: Arc<DrmDeviceInternal>, has_universal_planes, cursor_size, resources, plane_claim_storage, surfaces */ }
impl AsFd + drm::Device + drm::control::Device for DrmDevice;

pub fn new(fd: DrmDeviceFd, disable_connectors: bool) -> Result<(Self, DrmDeviceNotifier), Error>;   // :185
```
`new` (device/mod.rs:185-238): sets `ClientCapability::UniversalPlanes`, reads `MonotonicTimestamp`, `CursorWidth/CursorHeight` (default 64), `resource_handles()`, then `create_internal` (:240-263) sets `ClientCapability::Atomic` → `AtomicDrmDevice`, else `LegacyDrmDevice` (env `SMITHAY_USE_LEGACY=1` forces legacy). `disable_connectors = true` disables every connector at init (anvil passes `true`).

Methods (device/mod.rs):
- `pub fn is_atomic(&self) -> bool` (:266)
- `pub fn crtcs(&self) -> &[crtc::Handle]` (:274)
- `pub fn planes(&self, crtc: &crtc::Handle) -> Result<Planes, Error>` (:279)
- `pub fn claim_plane(&self, plane: plane::Handle, crtc: crtc::Handle) -> Option<PlaneClaim>` (:286) — device-wide claim storage; a plane claimed for another crtc returns `None`.
- `pub fn cursor_size(&self) -> Size<u32, Buffer>` (:295)
- `pub fn create_surface(&mut self, crtc: crtc::Handle, mode: Mode, connectors: &[connector::Handle]) -> Result<DrmSurface, Error>` (:314-401) — errors `SurfaceWithoutConnectors`, `DeviceInactive`, `NoPlane` (no claimable primary plane). Picks the first primary plane compatible with the crtc and claims it; the surface holds the claim.
- `pub fn device_id(&self) -> dev_t` (:404)
- `pub fn device_fd(&self) -> &DrmDeviceFd` (:409)
- `pub fn pause(&mut self)` (:418) — sets inactive, drops master if privileged.
- `pub fn activate(&mut self, disable_connectors: bool) -> Result<(), Error>` (:434) — re-acquires master; if it was inactive and `disable_connectors` → `reset_state()`.
- `pub fn is_active(&self) -> bool` (:449)
- `pub fn reset_state(&mut self) -> Result<(), Error>` (:460) — disables all connectors, resets planes, resets all live surfaces.

### 2.3 `PlaneClaim` (device/mod.rs:51-71)
```rust
#[derive(Debug, Clone)] pub struct PlaneClaim { claim: Arc<PlaneClaimInner> }
impl PlaneClaim { pub fn plane(&self) -> plane::Handle; pub fn crtc(&self) -> crtc::Handle; }
```
Dropping the last clone releases the plane (Drop at :34-38). `PlaneClaimStorage` is `pub` in the module but not re-exported.

### 2.4 Events (device/mod.rs:495-607)
```rust
pub enum DrmEvent { VBlank(crtc::Handle), Error(Error) }
#[derive(Debug, Clone, Copy)] pub struct EventMetadata { pub time: Time, pub sequence: u32 }   // re-exported as DrmEventMetadata
#[derive(Debug, Clone, Copy)] pub enum Time { Monotonic(Duration), Realtime(SystemTime) }      // re-exported as DrmEventTime
pub struct DrmDeviceNotifier { .. }
impl calloop::EventSource for DrmDeviceNotifier {
    type Event = DrmEvent; type Metadata = Option<EventMetadata>; type Ret = (); type Error = io::Error;
}
```
`process_events` (:534-578) calls `receive_events()` and emits one `VBlank(crtc)` per `Event::PageFlip` with `Monotonic` time when the driver reports `MonotonicTimestamp`, else `Realtime(UNIX_EPOCH + duration)`. Registered level-triggered on the DRM fd (:580-591).

### 2.5 Errors (device/../error.rs)
```rust
pub struct AccessError { pub(crate) errmsg: &'static str, pub(crate) dev: Option<PathBuf>, pub source: io::Error }   // :11
pub enum Error {   // :24-89
    DrmMasterFailed, Access(AccessError), UnableToGetDeviceId(rustix::io::Errno), DeviceInactive,
    ModeNotSuitable(Mode), CrtcAlreadyInUse(crtc::Handle), SurfaceWithoutConnectors(crtc::Handle),
    PlaneNotCompatible(crtc::Handle, plane::Handle), NoPlane, NonPrimaryPlane(plane::Handle),
    NoFramebuffer(plane::Handle), UnsupportedPlaneConfiguration(plane::Handle),
    NoSuitableEncoder { connector: connector::Handle, crtc: crtc::Handle },
    UnknownConnector(connector::Handle), UnknownCrtc(crtc::Handle), UnknownPlane(plane::Handle),
    UnknownProperty { handle: RawResourceHandle, name: &'static str }, TestFailed(crtc::Handle),
}
impl From<Error> for SwapBuffersError   // :91-113  DeviceInactive / EACCES / EAGAIN / EINTR / EBUSY -> TemporaryFailure, everything else -> ContextLost
```
`SwapBuffersError` (src/backend/mod.rs:108): `AlreadySwapped`, `ContextLost(Box<dyn Error+Send+Sync>)`, `TemporaryFailure(Box<..>)`.

### 2.6 `DrmNode` (drm crate 0.14.1, `drm/src/node/mod.rs`, re-exported at drm/mod.rs:94)
```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)] pub struct DrmNode { dev: dev_t, ty: NodeType }
pub enum NodeType { Primary, Control, Render }
impl DrmNode {
    pub fn from_file<A: AsFd>(file: A) -> Result<DrmNode, CreateDrmNodeError>;      // :24
    pub fn from_path<A: AsRef<Path>>(path: A) -> Result<DrmNode, CreateDrmNodeError>; // :30
    pub fn from_stat(stat: Stat) -> Result<..>; pub fn from_dev_id(dev: dev_t) -> Result<..>;   // :36, :42 (minor>>6: 0 Primary, 1 Control, 2 Render)
    pub fn ty(&self) -> NodeType; pub fn dev_id(&self) -> dev_t; pub fn dev_path(&self) -> Option<PathBuf>;
    pub fn dev_path_with_type(&self, ty: NodeType) -> Option<PathBuf>;
    pub fn node_with_type(&self, ty: NodeType) -> Option<Result<DrmNode, CreateDrmNodeError>>;   // :82
    pub fn major(&self) -> u32; pub fn minor(&self) -> u32; pub fn has_render(&self) -> bool;
}
pub enum CreateDrmNodeError { Io(io::Error), NotDrmNode }
```
Linux lookup uses `/sys/dev/char/{major}:{minor}/device/drm/` (node/mod.rs:236-313).

---

## 3. `DrmSurface` (src/backend/drm/surface/mod.rs)

```rust
pub struct DrmSurface { dev_id, crtc, planes: Planes, internal: Arc<DrmSurfaceInternal>, plane_claim_storage, primary_plane: (PlaneInfo, PlaneClaim) }  // :26-35
impl AsFd + drm::Device + drm::control::Device for DrmSurface;   // :178-187  (so surface.create_syncobj()/syncobj_to_fd()/get_driver() work)
```
Methods (surface/mod.rs):
- `pub fn device_fd(&self) -> &DrmDeviceFd` (:191)
- `pub fn is_legacy(&self) -> bool` (:199)
- `pub fn crtc(&self) -> crtc::Handle` (:204) / `pub fn plane(&self) -> plane::Handle` (:209, primary plane) / `pub fn plane_info(&self) -> &PlaneInfo` (:214)
- `pub fn current_connectors(&self) -> impl IntoIterator<Item = connector::Handle>` (:219); `pending_connectors` (:228)
- `pub fn add_connector(&self, connector: connector::Handle) -> Result<(), Error>` (:247); `remove_connector` (:256); `set_connectors(&self, &[connector::Handle])` (:269)
- `pub fn current_mode(&self) -> Mode` (:278); `pending_mode` (:287); `pub fn use_mode(&self, mode: Mode) -> Result<(), Error>` (:300)
- `pub fn vrr_supported(&self, conn: connector::Handle) -> Result<VrrSupport, Error>` (:311); `vrr_enabled(&self) -> bool` (:322); `use_vrr(&self, vrr: bool) -> Result<(), Error>` (:334)
- `pub fn clear_plane(&self, plane: plane::Handle) -> Result<(), Error>` (:348)
- `pub fn commit_pending(&self) -> bool` (:361) — true after add/remove_connector, use_mode, use_vrr.
- `pub fn test_state<'a>(&self, planes: impl IntoIterator<Item = PlaneState<'a>>, allow_modeset: bool) -> Result<(), Error>` (:373)
- `pub fn commit<'a>(&self, planes: impl IntoIterator<Item = PlaneState<'a>>, event: bool) -> Result<(), Error>` (:406) — full modeset (`ALLOW_MODESET`, `PAGE_FLIP_EVENT` if `event`).
- `pub fn page_flip<'a>(&self, planes: impl IntoIterator<Item = PlaneState<'a>>, event: bool) -> Result<(), Error>` (:428) — `NONBLOCK | PAGE_FLIP_EVENT` (atomic.rs:886-891), no modeset allowed.
- `pub fn planes(&self) -> &Planes` (:443); `pub fn claim_plane(&self, plane: plane::Handle) -> Option<PlaneClaim>` (:450, only for planes belonging to this crtc)
- `pub fn reset_state(&self) -> Result<(), Error>` (:470); `pub fn is_active(&self) -> bool` (:478); `pub fn clear(&self) -> Result<(), Error>` (:497, DPMS off + disable planes)

### 3.1 `PlaneState` / `PlaneConfig` / `PlaneDamageClips` / `VrrSupport` (surface/mod.rs:52-169)
```rust
pub struct PlaneDamageClips { inner: Arc<PlaneDamageInner> }   // :54  Clone; destroys blob on drop
impl PlaneDamageClips {
    pub fn blob(&self) -> drm::control::property::Value<'_>;                         // :60
    pub fn from_damage(device: &DrmDeviceFd, src: Rectangle<f64, Buffer>, dst: Rectangle<i32, Physical>,
                       damage: impl IntoIterator<Item = Rectangle<i32, Physical>>) -> io::Result<Option<Self>>;   // :68  (None if damage empty)
}
#[derive(Debug, Clone)] pub struct PlaneState<'a> { pub handle: plane::Handle, pub config: Option<PlaneConfig<'a>> }   // :132
#[derive(Debug, Clone)] pub struct PlaneConfig<'a> {   // :143
    pub src: Rectangle<f64, Buffer>, pub dst: Rectangle<i32, Physical>, pub transform: Transform, pub alpha: f32,
    pub damage_clips: Option<drm::control::property::Value<'a>>, pub fb: framebuffer::Handle, pub fence: Option<BorrowedFd<'a>>,
}
#[derive(Debug, Clone, Copy, PartialEq)] pub enum VrrSupport { NotSupported, RequiresModeset, Supported }   // :162
```
Atomic property mapping written by `AtomicRequest::set_plane` (surface/atomic.rs:1195-1275): `CRTC_ID`, `FB_ID`, `SRC_X/Y/W/H` (16.16 fixed), `CRTC_X/Y/W/H`, `rotation` (error `UnknownProperty` if missing and transform != Normal), `alpha` (u16 range; error if missing and alpha != 1.0), `FB_DAMAGE_CLIPS` (blob or 0), `IN_FENCE_FD` (fd or -1; error `UnknownProperty{name:"IN_FENCE_FD"}` if a fence is given and the plane lacks the property). CRTC props: `ACTIVE`, `MODE_ID`, `VRR_ENABLED`; connector: `CRTC_ID` (atomic.rs:1150-1190). Legacy surfaces reject non-primary planes, crop/scale, transform, dst offset (surface/mod.rs:505-545).

---

## 4. Framebuffer export (src/backend/drm/exporter/, src/backend/drm/gbm.rs)

### 4.1 `ExportBuffer` / `ExportFramebuffer` (exporter/mod.rs:23-64)
```rust
pub enum ExportBuffer<'a, B: Buffer> { Wayland(&'a WlBuffer), Allocator(&'a B) }
impl<'a, B: Buffer> ExportBuffer<'a, B> { pub fn from_underlying_storage(storage: &'a UnderlyingStorage<'_>) -> Option<Self>; }  // Memory -> None

pub trait ExportFramebuffer<B: Buffer> where B: Buffer {
    type Framebuffer: Framebuffer;
    type Error: std::error::Error;
    fn add_framebuffer(&self, drm: &DrmDeviceFd, buffer: ExportBuffer<'_, B>, use_opaque: bool) -> Result<Option<Self::Framebuffer>, Self::Error>;
    fn can_add_framebuffer(&self, buffer: &ExportBuffer<'_, B>) -> bool;
}
impl<F: ExportFramebuffer<B>, B: Buffer> ExportFramebuffer<B> for Arc<Mutex<F>> / Rc<RefCell<F>>   // :66-114
```
`use_opaque` = replace the fourcc by its opaque variant (`get_opaque`) when adding the FB (used when the plane doesn't accept the alpha format).

### 4.2 `GbmFramebufferExporter<A: AsFd + 'static>` (exporter/gbm.rs:34-126)
```rust
pub struct GbmFramebufferExporter<A> { gbm: gbm::Device<A>, drm_node: Option<DrmNode>, import_node: Option<DrmNode> }  // Clone
pub fn new(gbm: gbm::Device<A>, import_node: Option<DrmNode>) -> Self;   // :47  import_node = render node whose client dmabufs may be scanned out; None disables client direct-scanout
impl ExportFramebuffer<GbmBuffer> for GbmFramebufferExporter<A> { type Framebuffer = GbmFramebuffer; type Error = Error /* Dmabuf(GbmConvertError) | Gbm(gbm::Error) */; }
```
- `add_framebuffer` (:62-89): `Wayland` → `framebuffer_from_wayland_buffer`; `Allocator(buf)` → if `buf.device_node() != self.drm_node` ("foreign") export dmabuf and `framebuffer_from_dmabuf(.., allow_legacy = true)`, else `framebuffer_from_bo`.
- `can_add_framebuffer` (:93-117): a `Wayland` buffer is eligible only if `get_dmabuf(buffer).node() == Some(import_node)` (with `backend_egl`+`use_system_lib`, EGL wl_drm buffers are also accepted). `Allocator(_)` → always true.

### 4.3 gbm helpers (drm/gbm.rs)
```rust
pub struct GbmFramebuffer { fb: framebuffer::Handle, format: DrmFormat, drm: DrmDeviceFd }   // :33  Drop => drm.destroy_framebuffer(fb)
pub fn framebuffer_from_wayland_buffer<A: AsFd + 'static>(drm: &DrmDeviceFd, gbm: &gbm::Device<A>, buffer: &WlBuffer, use_opaque: bool) -> Result<Option<GbmFramebuffer>, Error>;  // :72  only dmabufs with modifier != Invalid (weston rule)
pub fn framebuffer_from_dmabuf<A: AsFd + 'static>(drm: &DrmDeviceFd, gbm: &gbm::Device<A>, dmabuf: &Dmabuf, use_opaque: bool, allow_legacy: bool) -> Result<GbmFramebuffer, Error>;   // :141  dmabuf.import_to(gbm, SCANOUT) then addfb2 with dmabuf's own offsets/pitches
pub fn framebuffer_from_bo(drm: &DrmDeviceFd, bo: &GbmBuffer, use_opaque: bool) -> Result<GbmFramebuffer, AccessError>;   // :186
pub enum Error { Import(std::io::Error), Drm(AccessError) }   // :127
```
`framebuffer_from_bo_internal` (:294-381): `add_planar_framebuffer(.., FbCmd2Flags::MODIFIERS if modifier.is_some())`; on failure and `allow_legacy` falls back to `add_framebuffer(depth,bpp)` for single-plane buffers.

**For skarn**: the exporter is the seam for zero-copy. A custom `ExportFramebuffer<B>` can accept any `B: Buffer + AsDmabuf` (e.g. a Vulkan-allocated buffer) by exporting a dmabuf and calling `framebuffer_from_dmabuf`, or simply reuse `GbmFramebufferExporter` with `GbmAllocator` buffers and import those dmabufs into Vulkan.

---

## 5. Allocator layer (src/backend/allocator/)

```rust
pub trait Buffer { fn width(&self)->u32 {..}; fn height(&self)->u32 {..}; fn size(&self) -> Size<i32, BufferCoords>; fn format(&self) -> Format; }   // mod.rs:43
pub trait Allocator { type Buffer: Buffer; type Error: std::error::Error;
    fn create_buffer(&mut self, width: u32, height: u32, fourcc: Fourcc, modifiers: &[Modifier]) -> Result<Self::Buffer, Self::Error>; }   // mod.rs:59
impl Allocator for Arc<Mutex<A>>, Rc<RefCell<A>>, Box<dyn Allocator<Buffer=B, Error=E>>   // mod.rs:77-118
pub trait AsDmabuf { type Error: std::error::Error; fn export(&self) -> Result<Dmabuf, Self::Error>; }   // dmabuf.rs:466; impl for Dmabuf (Infallible)
```
`Swapchain<A: Allocator>` (swapchain.rs:46): `pub allocator: A`; `SLOT_CAP = 4`.
- `pub fn new(allocator: A, width: u32, height: u32, fourcc: Fourcc, modifiers: Vec<Modifier>) -> Swapchain<A>` (:139)
- `pub fn acquire(&mut self) -> Result<Option<Slot<A::Buffer>>, A::Error>` (:162) — lazily allocates; `None` when all 4 slots are held.
- `pub fn submitted(&mut self, slot: &Slot<A::Buffer>)` (:198) — age bookkeeping; `resize(w,h)` (:227) drops slots; `reset_buffers()` (:238); `reset_buffer_ages()` (:248); `format()`, `modifiers()`.
`Slot<B>` (swapchain.rs:74): `Deref<Target=B>`, `userdata() -> &UserDataMap`, `age() -> u8`; `impl AsDmabuf for Slot<B: AsDmabuf>` caches the `Dmabuf` in userdata (:114-124), Drop marks the slot free.

`GbmAllocator<A: AsFd + 'static>` (gbm.rs:147): `Clone`, `AsRef/AsMut<GbmDevice<A>>`, `AsFd`.
- `pub fn new(device: GbmDevice<A>, default_flags: GbmBufferFlags) -> GbmAllocator<A>` (:177)
- `pub fn create_buffer_with_flags(&mut self, width: u32, height: u32, fourcc: Fourcc, modifiers: &[Modifier], flags: GbmBufferFlags) -> Result<GbmBuffer, std::io::Error>` (:190) — uses `create_buffer_object_with_modifiers2` if feature `backend_gbm_has_create_with_modifiers2`; otherwise `_with_modifiers` when flags ⊆ SCANOUT|RENDERING, and falls back to non-modifier `create_buffer_object` (marking modifier `Invalid`) when the list contains `Invalid` or `Linear`.
- `impl Allocator for GbmAllocator { type Buffer = GbmBuffer; type Error = std::io::Error; }` (:236)
`GbmBuffer` (gbm.rs:21): `Deref/DerefMut<Target = gbm::BufferObject<()>>`, `from_bo(bo, implicit: bool)` (:93), `from_bo_with_node(bo, implicit, Option<DrmNode>)` (:105), `device_node() -> Option<DrmNode>` (:124); implements `drm::buffer::PlanarBuffer`, `Buffer`, and `AsDmabuf` (`export()` :280, per-plane fds via `fd_for_plane` when `backend_gbm_has_fd_for_plane`, sets `builder.set_node(device_node)`).
`pub use gbm::{BufferObjectFlags as GbmBufferFlags, Device as GbmDevice};` (gbm.rs:15) — `GbmDevice::new(fd: DrmDeviceFd)` (gbm crate) works because `DrmDeviceFd: AsFd`.
`Dmabuf::import_to<A: AsFd + 'static>(&self, gbm: &GbmDevice<A>, usage: GbmBufferFlags) -> io::Result<GbmBuffer>` (gbm.rs:349) — modifier/multiplane path uses `import_buffer_object_from_dma_buf_with_modifiers`.
`Dmabuf` (dmabuf.rs:88): `num_planes()`, `handles()`, `offsets()`, `strides()`, `has_modifier()`, `node() -> Option<DrmNode>`, `set_node(..)`, `import_to`, `builder(...)`, `sync_plane`, `map_plane` (:230-332).

---

## 6. `DrmCompositor` (src/backend/drm/compositor/mod.rs, frame_result.rs, elements.rs)

### 6.1 Type and bounds (mod.rs:1046-1097)
```rust
pub struct DrmCompositor<A, F, U, G>
where
    A: Allocator,
    F: ExportFramebuffer<A::Buffer>,
    <F as ExportFramebuffer<A::Buffer>>::Framebuffer: std::fmt::Debug + 'static,
    G: AsFd + 'static,
{ .. }   // Send when its params are (test at :4415-4426)

impl<A, F, U, G> DrmCompositor<A, F, U, G>
where
    A: Allocator,
    <A as Allocator>::Error: std::error::Error + Send + Sync,
    <A as Allocator>::Buffer: AsDmabuf,
    <A::Buffer as AsDmabuf>::Error: std::error::Error + Send + Sync + std::fmt::Debug,
    F: ExportFramebuffer<A::Buffer>,
    <F as ExportFramebuffer<A::Buffer>>::Framebuffer: std::fmt::Debug + 'static,
    <F as ExportFramebuffer<A::Buffer>>::Error: std::error::Error + Send + Sync,
    G: AsFd + Clone,
```
`U` = user data attached per queued frame (anvil: `Option<OutputPresentationFeedback>`); `G` = fd type of the gbm device used only for the **cursor plane**.

Aliases (mod.rs:824-840):
```rust
pub(crate) type FrameResult<T, A, F> = Result<T, FrameError<A::Error, <A::Buffer as AsDmabuf>::Error, F::Error>>;
pub(crate) type RenderFrameErrorType<A, F, R> = RenderFrameError<A::Error, <A::Buffer as AsDmabuf>::Error, F::Error, <R as RendererSuper>::Error>;
```

### 6.2 Constructors
```rust
pub fn new(
    output_mode_source: impl Into<OutputModeSource> + Debug,   // &Output -> OutputModeSource::Auto
    surface: DrmSurface,
    planes: Option<Planes>,                                    // None => surface.planes().clone()
    mut allocator: A,
    framebuffer_exporter: F,
    color_formats: impl IntoIterator<Item = DrmFourcc>,        // tried in order
    renderer_formats: impl IntoIterator<Item = DrmFormat>,     // renderer's renderable dmabuf formats; intersected with primary plane formats
    cursor_size: Size<u32, BufferCoords>,                      // device.cursor_size()
    gbm: Option<GbmDevice<G>>,                                 // None disables the cursor plane entirely
) -> FrameResult<Self, A, F>;                                  // mod.rs:1117

pub fn with_format(output_mode_source, surface, planes, allocator, framebuffer_exporter,
    code: DrmFourcc, modifiers: impl IntoIterator<Item = DrmModifier>, cursor_size, gbm) -> FrameResult<Self, A, F>;   // :1302
```
What `new` does (mod.rs:1128-1300): creates a pre-signaled syncobj fd (`signaled_fence`, used as IN_FENCE for client buffers whose acquire point is already handled by `DrmSyncobjBlocker`); on legacy surfaces clears cursor+overlay planes; sorts overlay planes by descending zpos; `supports_fencing = !legacy && DriverCapability::SyncObj && primary plane has "IN_FENCE_FD" && !(nvidia && nvidia_drm_version < 560.35.3)` (:1190-1204, version read from `/sys/module/nvidia_drm/version` :4405) — with driver 610.57 fencing is enabled on NVIDIA. For each `color_format`: `find_supported_format` (:1586) keeps plane formats with `code` or its opaque variant, keeps renderer formats with `code`, intersects **modifiers**; special case: if one side only has `Invalid` and the other has explicit `Linear`, it uses `Invalid` alone. `test_format` (:1457) builds a `Swapchain` of `pending_mode()` size, allocates one buffer, exports dmabuf, adds a FB (`use_opaque = plane lacks the alpha fourcc`), claims the primary plane and runs an atomic **test with allow_modeset=true**. The cursor state is a `GbmAllocator::new(gbm, CURSOR | WRITE)` + `GbmFramebufferExporter::new(gbm, None)` (+ `PixmanRenderer` if `renderer_pixman`).

### 6.3 `FrameFlags` (mod.rs:1019-1040)
```rust
bitflags! { pub struct FrameFlags: u32 {
    const ALLOW_PRIMARY_PLANE_SCANOUT = 1;       // same fourcc as swapchain only
    const ALLOW_PRIMARY_PLANE_SCANOUT_ANY = 2;   // any format
    const ALLOW_OVERLAY_PLANE_SCANOUT = 4;
    const ALLOW_CURSOR_PLANE_SCANOUT = 8;
    const SKIP_CURSOR_ONLY_UPDATES = 16;         // return is_empty if only cursor plane changed (VRR)
    const ALLOW_SCANOUT = 1 | 4 | 8;
    const DEFAULT = ALLOW_SCANOUT;
}}
```

### 6.4 `render_frame` (mod.rs:1684-2427)
```rust
pub fn render_frame<'a, R, E>(
    &mut self,
    renderer: &mut R,
    elements: &'a [E],                 // front-to-back
    clear_color: impl Into<Color32F>,
    frame_flags: FrameFlags,
) -> Result<RenderFrameResult<'a, A::Buffer, F::Framebuffer, E>, RenderFrameErrorType<A, F, R>>
where
    E: RenderElement<R>,
    R: Renderer + Bind<Dmabuf>,
    R::TextureId: Texture + 'static,
```
Renderer bounds are ONLY `Renderer + Bind<Dmabuf>` (+ `TextureId: 'static`). No `ImportDma`/`ImportMem`/GL is required by the compositor itself; those come from the element types you feed it (§9). Algorithm:
1. Errors `DeviceInactive` if surface inactive (:1697). Drops any previously prepared `next_frame`. `allow_partial_update = !reset_pending && !surface.commit_pending()` (:1710).
2. Reads `(size, scale, transform)` from `OutputModeSource` (error `OutputNoMode` → `RenderFrame(OutputDamageTrackerError::OutputNoMode)`); `output_transform = transform.invert()`.
3. **Always** acquires a swapchain slot (`NoFreeSlotsError` if 4 slots busy) and exports/caches a `CachedDrmFramebuffer` in `Slot::userdata()` via `framebuffer_exporter.add_framebuffer(surface.device_fd(), ExportBuffer::Allocator(&slot), primary_is_opaque)` (:1727-1758).
4. Builds an empty `FrameState` (planes previously used get `skip=false` so they are cleared), claims the primary plane and sets a primary `PlaneConfig` (src = full dmabuf, dst = full output, transform Normal) (:1782-1834).
5. Visibility pass (:1836-1946): elements not intersecting the output or fully covered by accumulated opaque regions are marked `Skipped`. An opaque element covering the whole output stops the walk; if it is a `wp_single_pixel_buffer` it becomes the `clear_color` and is removed (enables primary-plane scanout of the element above it).
6. Assignment pass (:1960-2040): for each visible element `try_assign_element` (:2803) tries, in order, **primary plane** (only if it is the last visible element, nothing else is on the primary plane, no underlay overlap, and clear color is black/transparent or element spans output & opaque), **cursor plane**, then **overlay planes**. Success → `RenderElementState::zero_copy(area)`; failure with a reason → `Rendering{reason}`; element is pushed to `primary_plane_elements`.
7. `test_state_complete` (:2052; FrameState impl at :690-727) does one full atomic test unless state is fully compatible with previous; on failure every `needs_test` plane is cleared and its element moved back to the primary render list (:2062-2117).
8. If the primary plane holds a swapchain buffer, `renderer.bind(&mut dmabuf)` and `OutputDamageTracker::render_output(renderer, &mut fb, age, &elements, clear_color)` (:2200-2205) where `elements` = `HolepunchRenderElement` (underlays) / `OverlayPlaneElement` (opaque region carriers) + remaining elements. Damage → `FB_DAMAGE_CLIPS` blob and `config.sync = Some((render_result.sync, None))`; no damage → primary plane `skip = true`. Rendering error → `swapchain.reset_buffers()` and return `RenderFrameError::RenderFrame(..)`.
9. Else (direct scanout on primary) `renderer.cleanup_texture_cache()`.
10. Returns `RenderFrameResult`; `next_frame` stored only if non-empty (:2418).

`try_assign_plane` (:3898-4060): rejects if `!plane.formats.contains(element fb format)` (`RenderingReason::FormatUnsupported`); computes `damage_since(previous commit)` → `PlaneDamageClips`; `sync = ScanoutBuffer::acquire_point(signaled_fence)` (Wayland buffers with a syncobj acquire point get the pre-signaled fence, others `None`); if properties compatible with previous state skips the atomic test (`skip` set when no damage and same fb), else `test_state` (:660) test-only commit; failure → `ScanoutFailed` and remembered per element instance (`failed_planes` bitmask, :3630-3665) so it is not retried until plane properties change.
`element_config` (:3439-3690): needs `element.underlying_storage(renderer)` → `ExportBuffer::from_underlying_storage` (only `Wayland` buffers; `Memory` → `Unsupported`), `framebuffer_exporter.can_add_framebuffer`, FB cache keyed by weak `WlBuffer` + `allow_opaque_fallback`, dst = `output_transform.transform_rect_in(geometry)`, transform = element transform ⊕ buffer y-inversion ⊕ output transform (:3540-3555).
Overlay rules (`try_assign_overlay_plane` :3695-3895): underlay (zpos < primary) only if element opaque AND primary format has alpha; overlays may not overlap elements rendered on the primary plane nor already-assigned lower planes; compatible-plane fast path first, then all planes.

### 6.5 Frame submission
```rust
pub fn queue_frame(&mut self, user_data: U) -> FrameResult<(), A, F>;      // :2433  EmptyFrame if nothing prepared/changed; swapchain.submitted(slot); submits immediately if no pending_frame else queues (max one queued)
pub fn commit_frame(&mut self) -> FrameResult<(), A, F>;                  // :2479  blocking commit, no event, no frame_submitted needed
pub fn frame_submitted(&mut self) -> FrameResult<Option<U>, A, F>;       // :2604  call on VBlank; swaps pending->current; submits the queued frame if any; returns user data
pub fn reset_state(&mut self) -> Result<(), DrmError>;                    // :2523  surface.reset_state() + reset_pending = true (forces a full commit next)
pub fn reset_buffers(&mut self);                                          // :2617  swapchain.reset_buffers()
pub fn reset_buffer_ages(&mut self);                                      // :2625
pub fn clear(&mut self) -> Result<(), DrmError>;                          // :4066  DPMS off, drops pending/queued/next frames
```
`submit()` (:2531): `surface.commit(.., event=true)` if `commit_pending()` else `surface.page_flip(.., event=true)`; `build_planes` (:760-822) exports the primary `SyncPoint` to a native fence fd when `supports_fencing` (`sync.export()`), otherwise the caller must `wait()` (see `needs_sync`). Partial updates still send every plane with `!skip || config.is_some()` (driver-bug workaround :785-800). `handle_flip` (:2551): an `EINVAL` on a frame with a primary-plane scanout element marks that element's `failed_planes.primary = true`.

### 6.6 Other accessors (mod.rs:2630-2815)
`crtc()`, `plane()`, `current_connectors()`, `pending_connectors()`, `add_connector(&self, connector::Handle) -> FrameResult<()>`, `remove_connector`, `set_connectors(&self, &[connector::Handle])`, `current_mode() -> Mode`, `pending_mode()`, **`pub fn use_mode(&mut self, mode: Mode) -> FrameResult<(), A, F>`** (:2706, also `swapchain.resize`), `vrr_supported(conn)`, `vrr_enabled()`, `use_vrr(&mut self, bool)`, `set_debug_flags(DebugFlags)` (resets swapchain), `debug_flags()`, **`pub fn surface(&self) -> &DrmSurface`** (:2751), `format() -> DrmFourcc`, `modifiers() -> &[DrmModifier]`, `set_format(&mut self, allocator: A, code: DrmFourcc, modifiers: impl IntoIterator<Item = DrmModifier>) -> Result<(), FrameErrorType<A,F>>` (:2766, re-runs `test_format`), **`pub fn set_output_mode_source(&mut self, output_mode_source: OutputModeSource)`** (:2790, rebuilds the damage tracker if changed).

### 6.7 `RenderFrameResult` and friends (compositor/frame_result.rs)
```rust
pub struct RenderFrameResult<'a, B: Buffer, F: Framebuffer, E> {   // :40
    pub is_empty: bool,                                   // nothing to submit -> do NOT call queue_frame, reschedule instead
    pub states: RenderElementStates,
    pub primary_element: PrimaryPlaneElement<'a, B, F, E>,
    pub overlay_elements: Vec<&'a E>,                     // front to back
    pub cursor_element: Option<&'a E>,
    pub(super) primary_plane_element_id: Id, pub(super) supports_fencing: bool,
}
impl RenderFrameResult { pub fn needs_sync(&self) -> bool; }   // :60  true if primary is Swapchain && (!supports_fencing || !sync.is_exportable())
pub enum PrimaryPlaneElement<'a, B: Buffer, F: Framebuffer, E> { Swapchain(PrimarySwapchainElement<B, F>), Element(&'a E) }   // :182
pub struct PrimarySwapchainElement<B: Buffer, F: Framebuffer> { pub(super) slot, pub sync: SyncPoint, pub transform: Transform, pub damage: DamageSnapshot<i32, BufferCoords> }   // :431
impl PrimarySwapchainElement { pub fn buffer(&self) -> &B; }   // :445
pub fn damage_from_age<'d>(&self, damage_tracker: &'d mut OutputDamageTracker, age: usize, filter: impl IntoIterator<Item = Id>)
    -> Result<(Option<&'d Vec<Rectangle<i32, Physical>>>, RenderElementStates), OutputNoMode> where E: Element;   // :207
pub fn blit_frame_result<R>(&self, size: impl Into<Size<i32, Physical>>, transform: Transform, scale: impl Into<Scale<f64>>,
    renderer: &mut R, framebuffer: &mut R::Framebuffer<'_>, damage: impl IntoIterator<Item = Rectangle<i32, Physical>>, filter: impl IntoIterator<Item = Id>)
    -> Result<SyncPoint, BlitFrameResultError<R::Error, <B as AsDmabuf>::Error>>
    where R: Renderer + Bind<Dmabuf> + Blit, R::TextureId: 'static, E: Element + RenderElement<R>;   // :266  (screencopy helper)
pub enum BlitFrameResultError<R, E> { Rendering(R), Export(E) }   // :192
```
Holding a `RenderFrameResult` pins the swapchain slot — drop it before the next `render_frame` (doc :26-39).

### 6.8 Errors (mod.rs:4310-4364)
```rust
pub enum FrameError<A, B, F> { PrimaryPlaneClaimFailed, NoSupportedPlaneFormat, NoSupportedRendererFormat, NoFreeSlotsError,
    DrmError(#[from] DrmError), Allocator(A), AsDmabufError(B), FramebufferExport(F), NoFramebuffer, EmptyFrame }
pub enum RenderFrameError<A, B, F, R> { PrepareFrame(#[from] FrameError<A,B,F>), RenderFrame(#[from] OutputDamageTrackerError<R>) }
impl From<FrameError<..>> for SwapBuffersError   // :4381  NoFreeSlots/EmptyFrame -> TemporaryFailure, DrmError -> via DrmError impl, rest ContextLost
```

### 6.9 Cursor plane details (`try_assign_cursor_plane` mod.rs:3005-3437)
Requires `element.kind() == Kind::Cursor`, element size (after output transform) ≤ `cursor_size`, a claimable cursor plane; picks a size from `PlaneInfo::size_hints` (first hint ≥ element size) else `cursor_size`. Re-renders only when transform/scale/element id/commit/size changed, repositions without test otherwise. Allocates a fresh `Argb8888 + Linear` gbm bo with `CURSOR|WRITE`, adds a FB through the internal `GbmFramebufferExporter`, then `copy_element_to_cursor_bo` (:4178-4260): a raw memcpy from **shm** `UnderlyingStorage::Wayland` or `UnderlyingStorage::Memory` if no crop/scale/transform and formats match; otherwise (only with `renderer_pixman`) renders through pixman. **No GPU renderer is ever used for the cursor plane** — so a Vulkan renderer is irrelevant here; a `MemoryRenderBuffer`-based cursor element works unchanged.

### 6.10 Internal element helpers (compositor/elements.rs)
`render_elements! { pub DrmRenderElements<'a, R, E>; Holepunch=HolepunchRenderElement, Overlay=OverlayPlaneElement, Other=&'a E }` (:11) — `HolepunchRenderElement::draw` clears damage to `Color32F::TRANSPARENT` (:40-59); `OverlayPlaneElement` draws nothing and only reports opaque regions (:88-184). Both are `RenderElement<R>` for any `R: Renderer`, so they impose no extra bound on the renderer.

---

## 7. `DrmOutputManager` / `DrmOutput` (src/backend/drm/output.rs) — present in 0.7

```rust
pub struct DrmOutputManager<A, F, U, G> where A: Allocator, F: ExportFramebuffer<A::Buffer>, F::Framebuffer: Debug + 'static, G: AsFd + 'static
{ device: DrmDevice, allocator: A, exporter: F, gbm: Option<GbmDevice<G>>, compositor: Arc<RwLock<HashMap<crtc::Handle, Mutex<DrmCompositor<A,F,U,G>>>>>, color_formats: Vec<DrmFourcc>, renderer_formats: Vec<DrmFormat> }   // :46
pub fn device(&self) -> &DrmDevice; pub fn device_mut(&mut self) -> &mut DrmDevice; pub fn allocator(&self) -> &A; pub fn pause(&mut self);   // :92-117
pub fn new(device: DrmDevice, allocator: A, exporter: F, gbm: Option<GbmDevice<G>>, color_formats: impl IntoIterator<Item = DrmFourcc>, renderer_formats: impl IntoIterator<Item = DrmFormat>) -> Self;   // :181  (impl bounds :165-179: A: Allocator + Clone + Debug, A::Buffer: AsDmabuf, F: Clone, G: AsFd + Clone + 'static, U: 'static, error types Send+Sync+'static)
pub fn initialize_output<R, E>(&mut self, crtc: crtc::Handle, mode: control::Mode, connectors: &[connector::Handle], output_mode_source: impl Into<OutputModeSource> + Debug,
    planes: Option<Planes>, renderer: &mut R, render_elements: &DrmOutputRenderElements<R, E>) -> DrmOutputManagerResult<DrmOutput<A, F, U, G>, A, F, R>
    where E: RenderElement<R>, R: Renderer + Bind<Dmabuf>, R::TextureId: Texture + 'static, R::Error: Send + Sync + 'static;   // :219
pub fn with_compositors<R>(&mut self, f: impl FnOnce(&HashMap<crtc::Handle, Mutex<DrmCompositor<A,F,U,G>>>) -> R) -> R;   // :402
pub fn use_mode<R, E>(&mut self, crtc: &crtc::Handle, mode: Mode, renderer: &mut R, render_elements: &DrmOutputRenderElements<R, E>) -> DrmOutputManagerResult<(), A, F, R>;   // :418
pub fn try_to_restore_modifiers<R, E>(&mut self, renderer: &mut R, render_elements: &DrmOutputRenderElements<R, E>) -> DrmOutputManagerResult<(), A, F, R>;   // :449
pub fn activate(&mut self, disable_connectors: bool) -> Result<(), DrmError>;   // :509  device.activate + compositor.reset_state() on every compositor

pub enum DrmOutputManagerError<A, B, F, R> { DuplicateCrtc(crtc::Handle), Drm(#[from] DrmError), Frame(FrameError<A,B,F>), RenderFrame(RenderFrameError<A,B,F,R>) }   // :122
pub type DrmOutputManagerResult<U, A, F, R> = Result<U, DrmOutputManagerError<A::Error, <A::Buffer as AsDmabuf>::Error, F::Error, <R as RendererSuper>::Error>>;   // :144

pub struct DrmOutput<A, F, U, G> { compositor: CompositorList, crtc, allocator: A, renderer_formats: Vec<DrmFormat> }   // :525  Drop removes the compositor from the manager (:722)
pub fn set_debug_flags(&self, DebugFlags); pub fn reset_buffers(&self); pub fn frame_submitted(&self) -> FrameResult<Option<U>, A, F>; pub fn format(&self) -> DrmFourcc;   // :575-596
pub fn render_frame<'a, R, E>(&mut self, renderer: &mut R, elements: &'a [E], clear_color: impl Into<Color32F>, frame_mode: FrameFlags) -> Result<RenderFrameResult<'a, A::Buffer, F::Framebuffer, E>, RenderFrameErrorType<A, F, R>>   // :602 (same bounds + R::Error: Send+Sync+'static)
pub fn queue_frame(&mut self, user_data: U) -> FrameResult<(), A, F>; pub fn commit_frame(&mut self) -> FrameResult<(), A, F>;   // :636, :653
pub fn use_mode<R, E>(&mut self, mode: Mode, renderer: &mut R, render_elements: &DrmOutputRenderElements<R, E>) -> DrmOutputManagerResult<(), A, F, R>;   // :665
pub fn crtc(&self) -> crtc::Handle; pub fn with_compositor<T, R>(&self, f: T) -> R where T: FnOnce(&mut DrmCompositor<A, F, U, G>) -> R;   // :697, :702

pub struct DrmOutputRenderElements<R, E> where E: RenderElement<R>, R: Renderer + Bind<Dmabuf>, R::TextureId: Texture + 'static, R::Error: Send + Sync + 'static;   // :837
pub fn new() -> Self; pub fn with_capacity(cap: usize) -> Self; pub fn add_output(&mut self, crtc: &crtc::Handle, clear_color: Color32F, elements: impl IntoIterator<Item = E>);   // :856-905
```
`initialize_output` (:219-395) creates `device.create_surface(crtc, mode, connectors)` then `DrmCompositor::new(...)`; on failure it forces composition on all other outputs (`render_frame(.., FrameFlags::empty())` + `commit_frame`), retries, then falls back to `DrmModifier::Invalid` swapchains (bandwidth mitigation). It always renders one composited frame for the new output (:377-380) before returning. `use_mode` follows the same fallback ladder on `DrmError::TestFailed` (:735-835). The manager is optional — you can drive `DrmDevice` + `DrmCompositor` directly exactly as `initialize_output` does.

---

## 8. `smithay::output` (src/output.rs)

```rust
#[derive(Debug, Copy, Clone, PartialEq, Eq)] pub struct Mode { pub size: Size<i32, Physical>, pub refresh: i32 /* mHz */ }   // :79
impl From<drm::control::Mode> for Mode   // :89-117  refresh = clock*1e6/htotal/vtotal (+interlace/dblscan/vscan fixups)
pub enum Subpixel { Unknown, None, HorizontalRgb, HorizontalBgr, VerticalRgb, VerticalBgr }  // :123;  impl From<connector::SubPixel> :143
pub struct PhysicalProperties { pub size: Size<i32, Raw> /* mm */, pub subpixel: Subpixel, pub make: String, pub model: String }   // :161
pub enum Scale { Integer(i32), Fractional(f64), Custom { advertised_integer: i32, fractional: f64 } }   // :174  integer_scale(), fractional_scale()
#[derive(Debug, Clone)] pub struct Output { inner: Arc<(Mutex<Inner>, UserDataMap)> }   // :242  PartialEq/Eq/Hash by pointer
pub fn new(name: String, physical: PhysicalProperties) -> Output;   // :258
pub fn set_preferred(&self, mode: Mode); pub fn add_mode(&self, mode: Mode); pub fn delete_mode(&self, mode: Mode);   // :291, :300, :356
pub fn current_mode(&self) -> Option<Mode>; preferred_mode(); current_transform() -> Transform; current_scale() -> Scale; current_location() -> Point<i32, Logical>; name(); description(); physical_properties(); modes() -> Vec<Mode>;
pub fn change_current_state(&self, new_mode: Option<Mode>, new_transform: Option<Transform>, new_scale: Option<Scale>, new_location: Option<Point<i32, Logical>>);   // :377  (also sends wl_output/xdg_output events)
pub fn user_data(&self) -> &UserDataMap; pub fn downgrade(&self) -> WeakOutput; pub fn cleanup(&self);
pub enum OutputModeSource { Auto(Output), Static { size: Size<i32, Physical>, scale: utils::Scale<f64>, transform: Transform } }   // :496;  impl From<&Output> (:510)
impl TryFrom<&OutputModeSource> for (Size<i32, Physical>, utils::Scale<f64>, Transform) { type Error = OutputNoMode; }   // :517
```
Wayland global (src/wayland/output/mod.rs:201): `pub fn create_global<D>(&self, display: &DisplayHandle) -> GlobalId where D: GlobalDispatch<WlOutput, WlOutputData> + 'static` (wl_output v4); `delegate_output!(State)`; `OutputHandler::output_bound` (:112).

---

## 9. Renderer trait bounds a custom (Vulkan) renderer must satisfy (src/backend/renderer/mod.rs)

```rust
pub trait RendererSuper: fmt::Debug {   // :371
    type Error: Error; type TextureId: Texture; type Framebuffer<'buffer>: Texture;
    type Frame<'frame, 'buffer>: Frame<Error = Self::Error, TextureId = Self::TextureId> where 'buffer: 'frame, Self: 'frame;
}
pub trait Renderer: RendererSuper {   // :388
    fn context_id(&self) -> ContextId<Self::TextureId>;
    fn downscale_filter(&mut self, filter: TextureFilter) -> Result<(), Self::Error>; fn upscale_filter(&mut self, filter: TextureFilter) -> Result<(), Self::Error>;
    fn set_debug_flags(&mut self, flags: DebugFlags); fn debug_flags(&self) -> DebugFlags;
    fn render<'frame, 'buffer>(&'frame mut self, framebuffer: &'frame mut Self::Framebuffer<'buffer>, output_size: Size<i32, Physical>, dst_transform: Transform) -> Result<Self::Frame<'frame, 'buffer>, Self::Error> where 'buffer: 'frame;
    fn wait(&mut self, sync: &sync::SyncPoint) -> Result<(), Self::Error>;
    fn cleanup_texture_cache(&mut self) -> Result<(), Self::Error> { Ok(()) }
}
pub trait Bind<Target>: Renderer {   // :215
    fn bind<'a>(&mut self, target: &'a mut Target) -> Result<Self::Framebuffer<'a>, Self::Error>;
    fn supported_formats(&self) -> Option<FormatSet> { None }
}
pub trait Frame { type Error; type TextureId; fn context_id(); fn clear(&mut self, color: Color32F, at: &[Rectangle<i32, Physical>]); fn draw_solid(..); fn render_texture_at(..); fn render_texture_from_to(..); fn transformation(&self) -> Transform; fn wait(&mut self, &SyncPoint); fn finish(self) -> Result<SyncPoint, Self::Error>; }   // :269-358
pub trait ImportMem: Renderer { fn import_memory(&mut self, data: &[u8], format: Fourcc, size: Size<i32, BufferCoord>, flipped: bool) -> Result<Self::TextureId, Self::Error>; fn update_memory(&mut self, texture: &Self::TextureId, data: &[u8], region: Rectangle<i32, BufferCoord>) -> Result<(), Self::Error>; fn mem_formats(&self) -> Box<dyn Iterator<Item = Fourcc>>; }   // :484
pub trait ImportDma: Renderer { fn dmabuf_formats(&self) -> FormatSet { .. } fn has_dmabuf_format(&self, format: Format) -> bool { .. } fn import_dmabuf(&mut self, dmabuf: &Dmabuf, damage: Option<&[Rectangle<i32, BufferCoord>]>) -> Result<Self::TextureId, Self::Error>; }   // :616
pub trait ImportMemWl: ImportMem { fn import_shm_buffer(..); fn shm_formats(&self) -> Box<dyn Iterator<Item = wl_shm::Format>> {..} }   // :452
pub trait ImportDmaWl: ImportDma { fn import_dma_buffer(..) {..} }   // :591  (default impl)
impl<R: Renderer + ImportMemWl + ImportDmaWl> ImportAll for R   // :704  (without backend_egl); with backend_egl the blanket needs ImportEgl too (:683)
pub trait Blit: Renderer { fn blit(&mut self, from: &Self::Framebuffer<'_>, to: &mut Self::Framebuffer<'_>, src: Rectangle<i32, Physical>, dst: Rectangle<i32, Physical>, filter: TextureFilter) -> Result<(), Self::Error>; }   // :781 (only for blit_frame_result / screencopy)
bitflags DebugFlags { TINT = 1 }   // :364
```
Who requires what:
- `DrmCompositor::render_frame` / `DrmOutput*`: `R: Renderer + Bind<Dmabuf>`, `R::TextureId: Texture + 'static` (+ `R::Error: Send + Sync + 'static` for the output manager).
- `WaylandSurfaceRenderElement<R>` (element/surface.rs:371-374): `R: Renderer + ImportAll`, `R::TextureId: Texture + 'static`; `render_elements_from_surface_tree` (:90-101) needs `ImportAll` and `TextureId: Clone + 'static`.
- `MemoryRenderBufferRenderElement<R>` (element/memory.rs:631-633): `R: Renderer + ImportMem`.
- `space_render_elements` / anvil `OutputRenderElements` (anvil/src/render.rs:54): `R: ImportAll + ImportMem`.
So a Vulkan renderer needs: `Renderer` (+`RendererSuper`, `Frame`), `Bind<Dmabuf>`, `ImportMem`, `ImportMemWl`, `ImportDma`, `ImportDmaWl` (→ `ImportAll` via the blanket at :704 when `backend_egl` is off; if `backend_egl` is compiled in, either implement `ImportEgl` trivially or avoid the blanket by not enabling `backend_egl`). `Blit`/`ExportMem` only for screencopy.

Element-side types used by the compositor (element/mod.rs): `Element` (:343: `id`, `current_commit`, `location`, `src`, `transform`, `geometry`, `damage_since`, `opaque_regions`, `alpha`, `kind`), `RenderElement<R>` (:384: `draw(&self, frame: &mut R::Frame<'_, '_>, src: Rectangle<f64, BufferCoords>, dst: Rectangle<i32, Physical>, damage: &[Rectangle<i32, Physical>], opaque_regions: &[Rectangle<i32, Physical>]) -> Result<(), R::Error>`, `underlying_storage(&self, renderer: &mut R) -> Option<UnderlyingStorage<'_>>`), `UnderlyingStorage<'a> { Wayland(&'a Buffer), Memory(&'a MemoryBuffer) }` (:103), `Kind { Cursor, Unspecified }` (:330), `RenderingReason { FormatUnsupported, ScanoutFailed }` (:114), `RenderElementPresentationState { Rendering{reason}, ZeroCopy, Skipped }` (:123), `RenderElementStates { pub states: HashMap<Id, RenderElementState> }` with `element_render_state(id) -> Option<RenderElementState>` / `element_was_presented(id)` (:303-319).

---

## 10. Session / udev / libinput

### 10.1 `Session` trait (src/backend/session/mod.rs:41-59) and events
```rust
pub trait Session { type Error: AsErrno;
    fn open(&mut self, path: &Path, flags: OFlags) -> Result<OwnedFd, Self::Error>;
    fn close(&mut self, fd: OwnedFd) -> Result<(), Self::Error>;
    fn change_vt(&mut self, vt: i32) -> Result<(), Self::Error>;
    fn is_active(&self) -> bool; fn seat(&self) -> String; }
pub enum Event { PauseSession, ActivateSession }   // :63  (imported as SessionEvent)
impl Session for Rc<RefCell<S>> / Arc<Mutex<S>>   // :94-140
```
### 10.2 `LibSeatSession` (src/backend/session/libseat.rs)
```rust
#[derive(Debug, Clone)] pub struct LibSeatSession { .. }              // :45
pub struct LibSeatSessionNotifier { .. }                                // :53
pub fn new() -> Result<(LibSeatSession, LibSeatSessionNotifier), Error>;   // :62  (dispatches once; `active` true if an Enable event was already queued)
impl Session for LibSeatSession { type Error = Error; }                 // :114  open() = seat.open_device(path) (flags ignored), close(), change_vt() = switch_session(vt)
impl LibSeatSessionNotifier { pub fn session(&self) -> LibSeatSession; }   // :192
impl EventSource for LibSeatSessionNotifier { type Event = SessionEvent; type Metadata = (); type Ret = (); type Error = Error; }   // :201  Enable -> ActivateSession, Disable -> seat.disable() + PauseSession
pub enum Error { FailedToOpenSession(Errno), FailedToOpenDevice(Errno), FailedToCloseDevice(Errno), FailedToChangeVt(Errno), SessionLost }   // :282
```
### 10.3 `UdevBackend` (src/backend/udev.rs)
```rust
pub struct UdevBackend { .. }   // :60  AsFd
pub fn new<S: AsRef<str>>(seat: S) -> io::Result<UdevBackend>;    // :89  enumerates all_gpus(seat), monitor subsystem "drm"
pub fn device_list(&self) -> impl Iterator<Item = (dev_t, &Path)>;  // :121
impl EventSource for UdevBackend { type Event = UdevEvent; type Metadata = (); type Ret = (); type Error = io::Error; }   // :126
pub enum UdevEvent { Added { device_id: dev_t, path: PathBuf }, Changed { device_id: dev_t }, Removed { device_id: dev_t } }   // :213
pub fn primary_gpu<S: AsRef<str>>(seat: S) -> io::Result<Option<PathBuf>>;   // :237  card* with ID_SEAT==seat and pci parent boot_vga==1, else first of all_gpus
pub fn all_gpus<S: AsRef<str>>(seat: S) -> io::Result<Vec<PathBuf>>;       // :271  sorted "card[0-9]*" nodes for the seat
pub fn driver(dev: dev_t) -> io::Result<Option<OsString>>;                  // :291
```
### 10.4 libinput (src/backend/libinput/mod.rs)
```rust
pub struct LibinputInputBackend { context: libinput::Libinput, .. }   // :30
pub fn new(context: libinput::Libinput) -> Self; pub fn context(&self) -> &libinput::Libinput;   // :39, :53
pub struct LibinputSessionInterface<S: Session>(S);  impl<S: Session> From<S> for LibinputSessionInterface<S>;   // :676-684
impl<S: Session> libinput::LibinputInterface for LibinputSessionInterface<S>   // :687  open_restricted -> session.open(path, OFlags::from_bits_truncate(flags))
impl EventSource for LibinputInputBackend { type Event = InputEvent<LibinputInputBackend>; type Metadata = (); type Ret = (); type Error = io::Error; }   // :707
```
Anvil usage (anvil/src/udev.rs:275-280): `Libinput::new_with_udev::<LibinputSessionInterface<LibSeatSession>>(session.clone().into())`, `udev_assign_seat(&seat_name)`, `LibinputInputBackend::new(ctx.clone())`; on pause `libinput_context.suspend()`, on resume `libinput_context.resume()`.

---

## 11. Wayland-side pieces used by the udev backend

- `DmabufFeedbackBuilder` (src/wayland/dmabuf/mod.rs:258-427): `pub fn new(main_device: libc::dev_t, formats: impl IntoIterator<Item = Format>) -> Self` (:315); `pub fn add_preference_tranche(self, target_device: libc::dev_t, flags: Option<zwp_linux_dmabuf_feedback_v1::TrancheFlags>, formats: impl IntoIterator<Item = Format>) -> Self` (:341, dedups formats per (device, flags)); `pub fn build(self) -> Result<DmabufFeedback, std::io::Error>` (:390, main tranche appended last). `DmabufFeedback` is `Clone` (Arc).
- `DmabufState` (:580): `new()`, `create_global_with_default_feedback::<D>(&mut self, display: &DisplayHandle, default_feedback: &DmabufFeedback) -> DmabufGlobal` (:645, v4 global), `create_global::<D>(display, formats)` (v3), `set_default_feedback(&self, &DmabufGlobal, &DmabufFeedback)` (:751). Handler: `DmabufHandler { fn dmabuf_state(&mut self) -> &mut DmabufState; fn dmabuf_imported(&mut self, global: &DmabufGlobal, dmabuf: Dmabuf, notifier: ImportNotifier); }`; `ImportNotifier::successful::<D>(self)` / `failed(self)` (:881, :957); `get_dmabuf(&WlBuffer) -> Result<&Dmabuf, UnmanagedResource>` (:1029).
- `select_dmabuf_feedback(element: impl Into<Id>, states: &RenderElementStates, default: &'a DmabufFeedback, scanout: &'a DmabufFeedback) -> &'a DmabufFeedback` (element/utils/wayland.rs:11): returns `scanout` on `ZeroCopy` or `Rendering{Some(FormatUnsupported|ScanoutFailed)}`.
- `DrmSyncobjState` (src/wayland/drm_syncobj/mod.rs): `pub fn supports_syncobj_eventfd(device: &DrmDeviceFd) -> bool` (:69, probes `DRM_IOCTL_SYNCOBJ_EVENTFD`; ENOENT means supported); `pub fn new<D>(display: &DisplayHandle, import_device: DrmDeviceFd) -> Self where D: GlobalDispatch<WpLinuxDrmSyncobjManagerV1, DrmSyncobjGlobalData> + 'static` (:132); `new_with_filter` (:143); `update_device(&mut self, DrmDeviceFd)` (:167); `into_global(self) -> GlobalId` (:180). Handler `DrmSyncobjHandler { fn drm_syncobj_state(&mut self) -> Option<&mut DrmSyncobjState>; }` (:79) + `smithay::delegate_drm_syncobj!(State)`. With syncobj active, client buffers carry acquire points that smithay blocks on before commit, so `DrmCompositor` passes its pre-signaled fence as `IN_FENCE_FD` (compositor/mod.rs:224-238).
- Presentation (src/desktop/wayland/utils.rs): `OutputPresentationFeedback::new(output: &Output)` (:377); `presented<T, Kind>(&mut self, time: T, refresh: Refresh, seq: u64, flags: wp_presentation_feedback::Kind) where T: Into<Time<Kind>>` (:395); `discarded()` (:417); `take_presentation_feedback_surface_tree(surface, &mut OutputPresentationFeedback, primary_scanout_output_fn, flags_fn)` (:431); `surface_presentation_feedback_flags_from_states(surface, &RenderElementStates) -> Kind` (:467, adds ZeroCopy flag); `surface_primary_scanout_output(surface, states) -> Option<Output>` (:169); `update_surface_primary_scanout_output(..)` (:185); `send_frames_surface_tree(surface, output, time: impl Into<Duration>, throttle: Option<Duration>, primary_scanout_fn)` (:217); `send_dmabuf_feedback_surface_tree(surface, output, primary_scanout_fn, select_fn)` (:274). `Refresh::fixed(Duration)` / `Refresh::variable(Duration)` / `Refresh::Unknown` (src/wayland/presentation/mod.rs:203-224).

---

## 12. anvil udev backend, end to end (anvil/src/udev.rs, 1668 lines)

Types (udev.rs:103-125, 652-684):
```rust
type UdevRenderer<'a> = MultiRenderer<'a, 'a, GbmGlesBackend<GlesRenderer, DrmDeviceFd>, GbmGlesBackend<GlesRenderer, DrmDeviceFd>>;
#[derive(Debug, PartialEq)] struct UdevOutputId { device_id: DrmNode, crtc: crtc::Handle }   // stored in Output::user_data()
pub struct UdevData { pub session: LibSeatSession, dh: DisplayHandle, dmabuf_state: Option<(DmabufState, DmabufGlobal)>, syncobj_state: Option<DrmSyncobjState>, primary_gpu: DrmNode,
    gpus: GpuManager<GbmGlesBackend<GlesRenderer, DrmDeviceFd>>, backends: HashMap<DrmNode, BackendData>, pointer_images: Vec<(xcursor::parser::Image, MemoryRenderBuffer)>, pointer_element: PointerElement, pointer_image: crate::cursor::Cursor, debug_flags: DebugFlags, keyboards: Vec<input::Device> }
pub type GbmDrmCompositor = DrmCompositor<GbmAllocator<DrmDeviceFd>, GbmDevice<DrmDeviceFd>, Option<OutputPresentationFeedback>, DrmDeviceFd>;
struct SurfaceData { dh, device_id: DrmNode, render_node: Option<DrmNode>, global: Option<GlobalId>,
    drm_output: DrmOutput<GbmAllocator<DrmDeviceFd>, GbmFramebufferExporter<DrmDeviceFd>, Option<OutputPresentationFeedback>, DrmDeviceFd>,
    disable_direct_scanout: bool, dmabuf_feedback: Option<SurfaceDmabufFeedback>, last_presentation_time: Option<Time<Monotonic>>, vblank_throttle_timer: Option<RegistrationToken> }   // Drop removes the wl_output global
struct BackendData { surfaces: HashMap<crtc::Handle, SurfaceData>, non_desktop_connectors: Vec<(connector::Handle, crtc::Handle)>, leasing_global: Option<DrmLeaseState>, active_leases: Vec<DrmLease>,
    drm_output_manager: DrmOutputManager<GbmAllocator<DrmDeviceFd>, GbmFramebufferExporter<DrmDeviceFd>, Option<OutputPresentationFeedback>, DrmDeviceFd>, drm_scanner: DrmScanner, render_node: Option<DrmNode>, registration_token: RegistrationToken }
const SUPPORTED_FORMATS: &[Fourcc] = &[Abgr2101010, Argb2101010, Abgr8888, Argb8888]; const SUPPORTED_FORMATS_8BIT_ONLY = &[Abgr8888, Argb8888];   // :103-109
```

Sequence (`run_udev`, udev.rs:217-529):
1. `EventLoop::try_new()`, `Display::new()`; **session**: `let (session, notifier) = LibSeatSession::new()?` (:225).
2. **Primary GPU** (:234-246): `ANVIL_DRM_DEVICE` env → `DrmNode::from_path`, else `primary_gpu(session.seat())?.and_then(|p| DrmNode::from_path(p).ok()?.node_with_type(NodeType::Render)?.ok())`, else first of `all_gpus`. `GpuManager::new(GbmGlesBackend::with_context_priority(ContextPriority::High))` (:249).
3. `UdevBackend::new(&state.seat_name)` (:264); libinput context via `LibinputSessionInterface<LibSeatSession>` (:275-280); `insert_source(libinput_backend, ..)` forwarding `InputEvent` and tracking keyboard devices for LED state (:297-316).
4. **Session events** (:318-368): `PauseSession` → `libinput_context.suspend()`, for every backend `drm_output_manager.pause()` (= `DrmDevice::pause`), clear leases, `lease_global.suspend()`. `ActivateSession` → `libinput_context.resume()`, for every backend `drm_output_manager.activate(false)` (re-acquire master + `DrmCompositor::reset_state()` per crtc; `false` keeps connector state to avoid flicker), `lease_global.resume()`, then `handle.insert_idle(|data| data.render(node, None, clock.now()))` to restart repaint on all crtcs.
5. **Initial devices** (:372-402): resolve the primary node's `NodeType::Primary` sibling, call `device_added(node, path)` for it first, then for all other `udev_backend.device_list()` entries (`DrmNode::from_dev_id`).
6. `shm_state.update_formats(renderer.shm_formats())` (:403); EGL `bind_wl_display` (feature `egl`).
7. **Default dmabuf feedback** (:441-448): `DmabufFeedbackBuilder::new(primary_gpu.dev_id(), renderer.dmabuf_formats()).build()`, `DmabufState::new()`, `create_global_with_default_feedback::<AnvilState<UdevData>>(&dh, &default_feedback)`. Then per-surface feedback filled via `get_surface_dmabuf_feedback` (:450-469).
8. **Syncobj** (:473-486): for the primary node's `BackendData`, `let import_device = backend.drm_output_manager.device().device_fd().clone(); if supports_syncobj_eventfd(&import_device) { DrmSyncobjState::new::<AnvilState<UdevData>>(&dh, import_device) }`.
9. `insert_source(udev_backend, ..)` (:491-512): `Added` → `device_added`, `Changed` → `device_changed`, `Removed` → `device_removed`.
10. Loop (:519-528): `event_loop.dispatch(Some(16ms), &mut state)`, `space.refresh()`, `popups.cleanup()`, `display_handle.flush_clients()`.

`device_added(node, path)` (udev.rs:750-874):
```rust
let fd = self.backend_data.session.open(path, OFlags::RDWR | OFlags::CLOEXEC | OFlags::NOCTTY | OFlags::NONBLOCK)?;   // :752-759
let fd = DrmDeviceFd::new(DeviceFd::from(fd));
let (drm, notifier) = DrmDevice::new(fd.clone(), true)?;          // :764  disable_connectors = true
let gbm = GbmDevice::new(fd)?;                                     // :765
let registration_token = self.handle.insert_source(notifier, move |event, metadata, data| match event {
    DrmEvent::VBlank(crtc) => data.frame_finish(node, crtc, metadata),
    DrmEvent::Error(error) => error!("{:?}", error) })?;             // :767-781
// GL-specific: EGLDisplay::new(gbm), EGLDevice::device_for_display, try_get_render_node, gpus.add_node(render_node, gbm)   :783-806
let allocator = GbmAllocator::new(gbm.clone(), GbmBufferFlags::RENDERING | GbmBufferFlags::SCANOUT);   // :805-820 (falls back to the primary GPU's allocator for display-only nodes)
let framebuffer_exporter = GbmFramebufferExporter::new(gbm.clone(), render_node);   // :823
let color_formats = ANVIL_DISABLE_10BIT ? SUPPORTED_FORMATS_8BIT_ONLY : SUPPORTED_FORMATS;    // :825-829
let render_formats = renderer.as_mut().egl_context().dmabuf_render_formats().iter().filter(|f| render_node.is_some() || f.modifier == Modifier::Linear).copied().collect::<FormatSet>();   // :830-841 (GL-specific)
let drm_output_manager = DrmOutputManager::new(drm, allocator, framebuffer_exporter, Some(gbm), color_formats.iter().copied(), render_formats);   // :844-851
self.backend_data.backends.insert(node, BackendData { registration_token, drm_output_manager, drm_scanner: DrmScanner::new(), non_desktop_connectors: vec![], render_node, surfaces: HashMap::new(), leasing_global: DrmLeaseState::new::<..>(&dh, &node).ok(), active_leases: vec![] });
self.device_changed(node);   // :872 -> connector scan
```
`device_changed(node)` (:1102-1140): `device.drm_scanner.scan_connectors(device.drm_output_manager.device())`; `DrmScanEvent::Connected{connector, crtc: Some(crtc)}` → `connector_connected`, `Disconnected{.., Some(crtc)}` → `connector_disconnected`; then `fixup_positions`.

`connector_connected(node, connector: connector::Info, crtc)` (:876-1052):
- output name `format!("{}-{}", connector.interface().as_str(), connector.interface_id())`; reads the `non-desktop` connector property (:891-907) → lease path; `display_info::for_connector(drm_device, connector.handle())` for make/model (EDID, :909-919).
- mode: first with `ModeTypeFlags::PREFERRED` else index 0 (:935-941); `let wl_mode = WlMode::from(drm_mode)`; `Output::new(name, PhysicalProperties { size: connector.size() mm, subpixel: connector.subpixel().into(), make, model })` (:943-951); `output.create_global::<AnvilState<UdevData>>(&dh)`; position = right of existing outputs; `output.set_preferred(wl_mode); output.change_current_state(Some(wl_mode), None, None, Some(position)); space.map_output(&output, position)`; `output.user_data().insert_if_missing(|| UdevOutputId { crtc, device_id: node })` (:961-970).
- planes: `drm_device.planes(&crtc)`; **on NVIDIA `planes.overlay = vec![]`** ("Using an overlay plane on a nvidia card breaks", :984-996).
- `device.drm_output_manager.initialize_output::<_, OutputRenderElements<UdevRenderer<'_>, WindowRenderElement<UdevRenderer<'_>>>>(crtc, drm_mode, &[connector.handle()], &output, Some(planes), &mut renderer, &DrmOutputRenderElements::default())` (:998-1013).
- `disable_direct_scanout = env ANVIL_DISABLE_DIRECT_SCANOUT`; `drm_output.with_compositor(|c| { c.set_debug_flags(..); get_surface_dmabuf_feedback(primary_gpu, device.render_node, node, &mut gpus, c.surface()) })` (:1015-1026); insert `SurfaceData`; `handle.insert_idle(|state| state.render_surface(node, crtc, state.clock.now()))` (:1047-1050) kicks off rendering.

`get_surface_dmabuf_feedback` (:686-748): render formats = primary renderer `dmabuf_formats()` ∪ render-node formats; `planes_formats = surface.plane_info().formats ∪ all overlay plane formats`, intersected with renderable formats ("always a fallback render path"); `render_feedback = DmabufFeedbackBuilder::new(primary_gpu.dev_id(), primary_formats)[.add_preference_tranche(render_node.dev_id(), None, render_formats)].build()`; `scanout_feedback = builder.add_preference_tranche(surface.device_fd().dev_id().unwrap(), Some(TrancheFlags::Scanout), planes_formats).add_preference_tranche(scanout_node.dev_id(), None, render_formats).build()`.

`connector_disconnected` (:1054-1100): remove lease connector or `device.surfaces.remove(&crtc)` (dropping `SurfaceData` drops the `DrmOutput`, which removes the compositor and the wl_output global), `space.unmap_output`, then `drm_output_manager.try_to_restore_modifiers(..)`.
`device_removed` (:1142-1177): disconnect every `drm_scanner.crtcs()`, remove `BackendData`, `leasing_global.disable_global`, `gpus.remove_node(render_node)`, `handle.remove(registration_token)`.

**Render loop**:
- `frame_finish(dev_id, crtc, metadata: &mut Option<DrmEventMetadata>)` (:1179-1366): remove throttle timer; find output by `UdevOutputId`; `frame_duration = 1000/refresh(mHz)` s; `tp` = `DrmEventTime::Monotonic(d)` if non-zero (Realtime ignored); `flags = Vsync|HwClock|HwCompletion` with a hw timestamp else `Vsync` with `clock.now()`; **vblank throttle** (:1243-1265): if the vblank arrived earlier than `frame_duration/2` since `last_presentation_time`, defer via `Timer::from_duration(remaining)` re-invoking `frame_finish` with synthesized metadata. Then `surface.drm_output.frame_submitted()` → `Ok(Some(Some(feedback)))` → `feedback.presented(clock, Refresh::fixed(frame_duration), seq as u64, flags)`; error mapping: `DeviceInactive` → don't reschedule (resume will), `EACCES` → reschedule, `ContextLost` → panic. If rescheduling: `next_frame_target = clock + frame_duration`; `repaint_delay = frame_duration * 0.6` (:1307-1337, comment explains 1-frame latency reduction); `Timer::immediate()` when the surface renders on a non-primary GPU (copy path), else `Timer::from_duration(repaint_delay)`; timer callback `data.render(dev_id, Some(crtc), next_frame_target); TimeoutAction::Drop`.
- `render(node, crtc: Option<crtc::Handle>, frame_target)` (:1368-1385): one or all crtcs → `render_surface`.
- `render_surface(node, crtc, frame_target: Time<Monotonic>)` (:1387-1540): `self.pre_repaint(&output, frame_target)` (signals commit-timer barriers, state.rs:777-846); picks the cursor image `pointer_image.get_image(1, clock.now())` and caches a `MemoryRenderBuffer::from_slice(&frame.pixels_rgba, Fourcc::Argb8888, (w,h), 1, Transform::Normal, None)` per xcursor frame (:1440-1460); renderer = `gpus.single_renderer(&render_node)` or `gpus.renderer(&primary_gpu, &render_node, surface.drm_output.format())` (:1421-1431); calls the free fn `render_surface(..)`; on `Ok((has_rendered, states))` → `self.post_repaint(&output, frame_target, surface.dmabuf_feedback.clone(), &states)` (frame callbacks + dmabuf feedback + fifo barriers + fractional scale, state.rs:848-1075) and `reschedule = !has_rendered`; on error: `TemporaryFailure(DeviceInactive)` → reschedule, `TemporaryFailure(Access EACCES)` → reschedule, `ContextLost(TestFailed)` → `device_mut().reset_state()` and reschedule, other ContextLost → panic. Reschedule = `Timer::from_duration(next_frame_target - now)` → `render(node, Some(crtc), next_frame_target)` (:1509-1535).
- free `fn render_surface(surface: &mut SurfaceData, renderer: &mut UdevRenderer, space, output, pointer_location, pointer_image: &MemoryRenderBuffer, pointer_element: &mut PointerElement, dnd_icon, cursor_status, show_window_preview) -> Result<(bool, RenderElementStates), SwapBuffersError>` (:1542-1668): builds `CustomRenderElements` (pointer element with `Kind::Cursor` via `PointerElement::render_elements`, dnd `SurfaceTree`), `output_elements(..)` (anvil/src/render.rs:139: fullscreen window → only window elements + `CLEAR_COLOR_FULLSCREEN`, else `space_render_elements`); `frame_mode = disable_direct_scanout ? FrameFlags::empty() : FrameFlags::DEFAULT`; `surface.drm_output.render_frame(renderer, &elements, clear_color, frame_mode)` → (feature `renderer_sync`: `if let PrimaryPlaneElement::Swapchain(e) = result.primary_element { e.sync.wait() }`) → `(!result.is_empty, result.states)`; error mapping `PrepareFrame(e) → SwapBuffersError::from(e)`, `RenderFrame(Rendering(e)) → from(e)`; `update_primary_scanout_output(space, output, dnd_icon, cursor_status, &states)`; if rendered: `take_presentation_feedback(output, space, &states)` and **`surface.drm_output.queue_frame(Some(feedback))`**.
- `Backend::reset_buffers(output)` (:194-202) → `surface.drm_output.reset_buffers()`; `Backend::early_import(surface)` → `gpus.early_import(primary_gpu, surface)` (GL multi-gpu only).
- `DmabufHandler::dmabuf_imported` (:169-183): `gpus.single_renderer(&primary_gpu).import_dmabuf(&dmabuf, None)` → `dmabuf.set_node(primary_gpu); notifier.successful::<AnvilState<UdevData>>()` else `notifier.failed()`.
- DRM leasing for non-desktop connectors (:531-643) uses `DrmLeaseBuilder::new(drm_device)`, `drm_device.planes(crtc)`, `drm_device.claim_plane(plane, crtc)`.

---

## 13. What changes if the renderer is a custom Vulkan renderer instead of `MultiRenderer<GbmGlesBackend>`

GL/EGL-specific in anvil's udev backend (must be replaced):
1. `GpuManager<GbmGlesBackend<GlesRenderer, DrmDeviceFd>>`, `MultiRenderer`, `UdevRenderer`, `gpus.single_renderer / renderer / early_import / add_node / remove_node` (udev.rs:47-50, 113-118, 249, 403-409, 783-806, 1421-1431, 1163-1166, 204-208). Replace with one owned `VulkanRenderer` (single GPU) selected by `VK_EXT_physical_device_drm` matching `DrmNode` major/minor of the primary node.
2. `EGLDisplay::new(gbm)` / `EGLDevice::device_for_display` / `try_get_render_node` (:784-796): replace with your own "render node for this KMS node" logic (e.g. `DrmNode::from_path(path)?.node_with_type(NodeType::Render)` and compare against the Vulkan device's DRM props).
3. `renderer.as_mut().egl_context().dmabuf_render_formats()` (:830-841): replace with the Vulkan renderer's renderable dmabuf formats (`Bind::supported_formats()` or an explicit list built from `VkDrmFormatModifierPropertiesListEXT` with `COLOR_ATTACHMENT` usage). This is the `renderer_formats` argument of `DrmCompositor::new` — only fourcc+modifier pairs matter.
4. `renderer.dmabuf_formats()` / `shm_formats()` (:403-409, 441, 687-691): supply from `ImportDma::dmabuf_formats()` / `ImportMemWl::shm_formats()` of the Vulkan renderer.
5. `bind_wl_display` / `ImportEgl` (feature `egl`, :420-427): drop entirely (no wl_drm).
6. `#[cfg(feature = "debug")]` `MultiTexture` / `import_memory` FPS overlay (:411-438): generic over `ImportMem`, just change the texture type.
7. The `GbmFramebufferExporter::new(gbm, render_node)` import-node filter (:823) stays valid: it compares the client dmabuf's `DrmNode` (set in `dmabuf_imported`) with the render node, so `dmabuf.set_node(render_node_of_vulkan_device)` in your `dmabuf_imported` is required for client direct scanout.

Everything else is already generic: `DrmDevice/DrmSurface/DrmCompositor/DrmOutputManager` only need `R: Renderer + Bind<Dmabuf>` (+ `R::TextureId: Texture + 'static`, `R::Error: Send + Sync + 'static` for the manager); the element stack (`WaylandSurfaceRenderElement`, `MemoryRenderBufferRenderElement`, `space_render_elements`, `PointerElement`) needs `ImportAll + ImportMem` (§9). Cursor plane upload is CPU memcpy/pixman and never touches `R` (§6.9). The `render_frame` call, `queue_frame`/`frame_submitted` loop, timers, presentation feedback, `select_dmabuf_feedback`, `DrmSyncobjState`, session handling, and `DrmScanner` are renderer-agnostic.

Zero-copy notes for skarn on the RTX 5090 (open module 610.57):
- `supports_fencing` will be true (>= 560.35.3), so `render_frame` expects `SyncPoint::export()` to yield a sync_file fd; your `Frame::finish()` should return a `SyncPoint` built from a native fence (`VK_KHR_external_fence_fd` / `VK_KHR_external_semaphore_fd` → sync_file) so the primary plane commit carries `IN_FENCE_FD`; otherwise `needs_sync()` returns true and you must `sync.wait()` before `queue_frame`.
- The swapchain buffer is a `GbmBuffer` (`RENDERING|SCANOUT`, modifiers = renderer ∩ plane): import each `Slot`'s dmabuf into Vulkan in `Bind<Dmabuf>::bind` (cache by `Dmabuf` weak handle), with `VK_EXT_image_drm_format_modifier` + `VK_EXT_external_memory_dma_buf`.
- Anvil disables NVIDIA overlay planes (udev.rs:984-996); the compositor also only ever uses one cursor plane. Client dmabufs land on the **primary plane** only when the client is the last visible opaque element (or clear color is black) and its FB format equals the swapchain fourcc unless `ALLOW_PRIMARY_PLANE_SCANOUT_ANY` is set (§6.4).

---

## 14. Minimal connector scanner (from smithay-drm-extras 0.1.0, `drm = 0.14`)

`smithay-drm-extras/src/drm_scanner.rs` + `drm_scanner/connector_scanner.rs` + `drm_scanner/crtc_mapper.rs`; EDID via `display_info.rs` (`libdisplay-info = 0.2.1`, feature `display-info`).

```rust
// connector_scanner.rs:25-70
pub struct ConnectorScanner { connectors: HashMap<connector::Handle, connector::Info> }
pub fn scan(&mut self, drm: &impl ControlDevice) -> std::io::Result<ConnectorScanResult> {
    let res_handles = drm.resource_handles()?;
    for conn in res_handles.connectors().iter().filter_map(|c| drm.get_connector(*c, true).ok()) {   // force_probe = true
        let curr = conn.state();
        if let Some(old) = self.connectors.insert(conn.handle(), conn.clone()) {
            match (old.state(), curr) {
                (State::Connected, State::Disconnected) => removed.push(conn),
                (State::Disconnected | State::Unknown, State::Connected) => added.push(conn),
                _ => {}
            }
        } else if curr == State::Connected { added.push(conn) }
    }
    Ok(ConnectorScanResult { connected: added, disconnected: removed })
}
pub struct ConnectorScanResult { pub connected: Vec<connector::Info>, pub disconnected: Vec<connector::Info> }   // iterates Disconnected first, then Connected

// crtc_mapper.rs:11-24, 33-122
pub trait CrtcMapper {
    fn map<'a>(&mut self, drm: &impl ControlDevice, connectors: impl Iterator<Item = &'a connector::Info> + Clone);
    fn crtc_for_connector(&self, connector: &connector::Handle) -> Option<crtc::Handle>;
}
pub struct SimpleCrtcMapper { crtcs: HashMap<connector::Handle, crtc::Handle> }
// map(): drop mappings of non-Connected connectors; for each Connected connector without a crtc:
//   1) restore: connector.current_encoder() -> drm.get_encoder(enc)?.crtc() if that crtc is not taken   (:51-61)
//   2) else pick: for enc in connector.encoders(): drm.get_encoder(enc) -> res_handles.filter_crtcs(encoder.possible_crtcs()).find(|c| !taken)   (:63-80)

// drm_scanner.rs:40-155
pub struct DrmScanner<Mapper = SimpleCrtcMapper> { connectors: ConnectorScanner, crtc_mapper: Mapper }
pub fn new() -> Self; pub fn new_with_mapper(mapper: M) -> Self;
pub fn scan_connectors(&mut self, drm: &impl ControlDevice) -> std::io::Result<DrmScanResult> {   // :107
    let scan = self.connectors.scan(drm)?;
    let removed = scan.disconnected.into_iter().map(|info| { let crtc = self.crtc_mapper.crtc_for_connector(&info.handle()); (info, crtc) }).collect();   // crtc looked up BEFORE remap
    self.crtc_mapper.map(drm, self.connectors.connectors().iter().map(|(_, info)| info));
    let added = scan.connected.into_iter().map(|info| (info, self.crtc_mapper.crtc_for_connector(&info.handle()))).collect();
    Ok(DrmScanResult { disconnected: removed, connected: added })
}
pub fn connectors(&self) -> &HashMap<connector::Handle, connector::Info>; pub fn crtc_for_connector(&self, &connector::Handle) -> Option<crtc::Handle>;
pub fn crtcs(&self) -> impl Iterator<Item = (&connector::Info, crtc::Handle)>;
pub struct DrmScanResult { pub connected: Vec<(connector::Info, Option<crtc::Handle>)>, pub disconnected: Vec<(connector::Info, Option<crtc::Handle>)> }
pub enum DrmScanEvent { Connected { connector: connector::Info, crtc: Option<crtc::Handle> }, Disconnected { connector: connector::Info, crtc: Option<crtc::Handle> } }   // IntoIterator: disconnected first

// display_info.rs:21-37  (EDID)
pub fn for_connector(device: &impl ControlDevice, connector: connector::Handle) -> Option<libdisplay_info::info::Info> {
    let props = device.get_properties(connector).ok()?;
    let (info, value) = props.into_iter().filter_map(|(h, v)| Some((device.get_property(h).ok()?, v))).find(|(i, _)| i.name().to_str() == Ok("EDID"))?;
    let blob = info.value_type().convert_value(value).as_blob()?;
    let data = device.get_property_blob(blob).ok()?;
    Info::parse_edid(&data).ok()   // .make() / .model() -> Option<String>
}
```
The same `get_properties/get_property/convert_value` pattern reads the boolean `non-desktop` connector property (anvil udev.rs:891-907: `.as_boolean()`).

---

## 15. Quick checklist for skarn's KMS path (all 0.7 APIs above)
1. `LibSeatSession::new()` → insert notifier; `UdevBackend::new(seat)`; `primary_gpu(seat)` → `DrmNode`.
2. `session.open(path, RDWR|CLOEXEC|NOCTTY|NONBLOCK)` → `DrmDeviceFd::new(DeviceFd::from(fd))` → `DrmDevice::new(fd.clone(), true)` → insert `DrmDeviceNotifier` → `GbmDevice::new(fd)`.
3. `GbmAllocator::new(gbm.clone(), RENDERING | SCANOUT)`, `GbmFramebufferExporter::new(gbm.clone(), Some(render_node))`.
4. Scan connectors (§14), pick mode, `Output::new` + `create_global` + `set_preferred` + `change_current_state`.
5. `device.create_surface(crtc, mode, &[conn])` → `DrmCompositor::<GbmAllocator<DrmDeviceFd>, GbmFramebufferExporter<DrmDeviceFd>, U, DrmDeviceFd>::new(&output, surface, Some(planes), allocator.clone(), exporter.clone(), color_formats, vulkan_renderable_formats, device.cursor_size(), Some(gbm.clone()))` (or `DrmOutputManager::initialize_output`).
6. Per frame: `render_frame(&mut vk, &elements, clear, FrameFlags::DEFAULT)` → if `!is_empty` (and `needs_sync()` → wait) `queue_frame(user_data)`; on `DrmEvent::VBlank(crtc)` → `frame_submitted()` → presentation feedback → schedule next repaint timer.
7. `PauseSession` → `device.pause()`; `ActivateSession` → `device.activate(false)` + `compositor.reset_state()` + repaint; `TestFailed` → `device.reset_state()`.
8. Dmabuf feedback per surface: builder with main = render node formats, scanout tranche = `compositor.surface().plane_info().formats` (+ overlay formats) ∩ renderable, `TrancheFlags::Scanout`; select per element via `select_dmabuf_feedback` using `RenderFrameResult::states`.
9. `supports_syncobj_eventfd(device.device_fd())` → `DrmSyncobjState::new::<State>(&dh, device.device_fd().clone())` + `delegate_drm_syncobj!`.

---

## Critic corrections and additions

Spot-checked line-by-line against `scratchpad/smithay-0.7` (Cargo.toml `version = "0.7.0"`), the vendored `smithay-drm-extras 0.1.0`, and the cargo registry copies of `gbm-0.18.0` / `drm-0.14.1`. Paths below are relative to the smithay-0.7 root.

### Errors / misleading statements (corrected)

1. **§9 `ImportAll` blanket impl gating is wrong.** The report says "with `backend_egl` the blanket needs `ImportEgl` too (:683)". The actual cfg is
   `#[cfg(all(feature = "wayland_frontend", feature = "backend_egl", feature = "use_system_lib"))] impl<R: Renderer + ImportMemWl + ImportEgl + ImportDmaWl> ImportAll for R` (src/backend/renderer/mod.rs:679-683) and
   `#[cfg(all(feature = "wayland_frontend", not(all(feature = "backend_egl", feature = "use_system_lib"))))] impl<R: Renderer + ImportMemWl + ImportDmaWl> ImportAll for R` (:700-704).
   So a custom (Vulkan) renderer gets `ImportAll` for free as long as **`use_system_lib` is off** — `backend_egl` alone does not force `ImportEgl`. The same `all(backend_egl, use_system_lib)` gate selects the wl_drm-aware branch of `GbmFramebufferExporter::can_add_framebuffer` (src/backend/drm/exporter/gbm.rs:92-117). §13 item 5 ("drop `bind_wl_display`") is still right, but the feature to avoid is `use_system_lib`, not `backend_egl`.

2. **§12 `GbmDrmCompositor` / `RenderSurface` aliases are dead code in anvil.** `pub type GbmDrmCompositor = DrmCompositor<GbmAllocator<DrmDeviceFd>, GbmDevice<DrmDeviceFd>, Option<OutputPresentationFeedback>, DrmDeviceFd>` (anvil/src/udev.rs:616-621) and `pub type RenderSurface = GbmBufferedSurface<..>` (:614) are never referenced (grep confirms). The alias is also not instantiable: its `F` parameter is `GbmDevice<DrmDeviceFd>`, which does not implement `ExportFramebuffer`. The type anvil really uses is the one in `SurfaceData`/`BackendData`: `DrmOutput<GbmAllocator<DrmDeviceFd>, GbmFramebufferExporter<DrmDeviceFd>, Option<OutputPresentationFeedback>, DrmDeviceFd>` (:628-633, :657-662). Do not copy the alias.

3. **§6.1 / §6.6 error aliases are not public.** `type FrameErrorType<A, F>` (src/backend/drm/compositor/mod.rs:828) is private, and `FrameResult<T, A, F>` (:834) / `RenderFrameErrorType<A, F, R>` (:836) are `pub(crate)`. The report uses them as if nameable. From outside the crate the return types must be spelled out:
   ```rust
   // DrmCompositor::new / queue_frame / frame_submitted / use_mode / set_format ...
   Result<T, FrameError<A::Error, <A::Buffer as AsDmabuf>::Error, F::Error>>
   // DrmCompositor::render_frame / DrmOutput::render_frame
   Result<RenderFrameResult<'a, A::Buffer, F::Framebuffer, E>,
          RenderFrameError<A::Error, <A::Buffer as AsDmabuf>::Error, F::Error, R::Error>>
   ```
   `FrameError<A, B, F>` requires `A, B, F: std::error::Error + Send + Sync + 'static` and `RenderFrameError<A, B, F, R>` additionally `R: std::error::Error` (mod.rs:4310-4318, 4352-4360). `DrmOutputManagerResult<U, A, F, R>` (src/backend/drm/output.rs:144) **is** `pub` and usable.

4. **§4.2 "foreign" buffer test is slightly broader than stated.** `GbmFramebufferExporter::add_framebuffer` treats an `Allocator` buffer as foreign when `self.drm_node.is_none() || buffer.device_node().is_none() || self.drm_node != buffer.device_node()` (exporter/gbm.rs:74-77) — i.e. a buffer with no node (e.g. `GbmBuffer::from_bo(bo, implicit)` without a node) always takes the `export()` + `framebuffer_from_dmabuf(.., allow_legacy = true)` path.

5. **§11 `Refresh` constructors take `impl Into<Duration>`**, not `Duration`: `Refresh::fixed(rate: impl Into<Duration>)` (src/wayland/presentation/mod.rs:221), `Refresh::variable(min: impl Into<Duration>)` (:216), `Refresh::Unknown` (:205). Cosmetic, but relevant to call sites.

### Omissions (filled in from source)

6. **`OutputDamageTracker` / `OutputDamageTrackerError`** (referenced in §6.4/§6.8 but never defined). File is `src/backend/renderer/damage/mod.rs` (not `damage.rs`):
   ```rust
   pub struct OutputDamageTracker { .. }                                   // :187
   pub enum Error<E: std::error::Error> { Rendering(E), OutputNoMode(#[from] OutputNoMode) }   // :202  (= OutputDamageTrackerError)
   pub struct RenderOutputResult<'a> { .. }                                // :213  (fields: damage: Option<&'a Vec<Rectangle<i32, Physical>>>, states: RenderElementStates, sync: SyncPoint)
   pub fn new(size: impl Into<Size<i32, Physical>>, scale: impl Into<Scale<f64>>, transform: Transform) -> Self;   // :243
   pub fn from_output(output: &Output) -> Self;                            // :271
   pub fn from_mode_source(output_mode_source: impl Into<OutputModeSource>) -> Self;   // :291
   pub fn mode(&self) -> &OutputModeSource;                                // :307
   pub fn render_output<E, R>(&mut self, renderer: &mut R, framebuffer: &mut R::Framebuffer<'_>, age: usize, elements: &[E], clear_color: impl Into<Color32F>)
       -> Result<RenderOutputResult<'_>, Error<R::Error>> where E: RenderElement<R>, R: Renderer, R::TextureId: Texture;   // :316
   pub fn damage_output<'a, 'e, E>(&'a mut self, age: usize, elements: &'e [E]) -> Result<(Option<&'a Vec<Rectangle<i32, Physical>>>, RenderElementStates), OutputNoMode> where E: Element;   // :464
   ```
   Anvil's `render_surface` maps `RenderFrameError::RenderFrame(OutputDamageTrackerError::Rendering(e))` → `SwapBuffersError::from(e)` and treats `OutputNoMode` as `unreachable!()` (anvil/src/udev.rs:1646-1655).

7. **`RenderFrameResult::is_empty` semantics** (§6.7 says "nothing to submit" without defining it): `PreparedFrame::is_empty()` = `kind == PreparedFrameKind::Partial && all plane states have skip == true` (compositor/mod.rs:997-1001). `kind` is `Partial` only when `allow_partial_update = !self.reset_pending && !self.surface.commit_pending()` (:1710). Hence after `reset_state()`, `use_mode()`, `add/remove/set_connectors()` or `use_vrr()` the next `render_frame` result is **never** empty and must be queued even if nothing changed visually.

8. **`queue_frame` details** (§6.5): it first returns `FrameError::DrmError(DrmError::DeviceInactive)` when `!surface.is_active()` (:2434-2436), then `EmptyFrame` if there is no `next_frame` or it is empty (:2438-2441); `self.queued_frame = Some(..)` **overwrites** any earlier queued-but-not-yet-submitted frame (its user data is dropped silently) (:2456-2459); `submit()` is called only if `pending_frame.is_none()` (:2460-2462). `frame_submitted` swaps `pending_frame` into `current_frame`, submits the queued frame if any, and returns `Ok(None)` when nothing was pending (:2604-2614).

9. **`DrmDevice::activate` nuance** (§2.2): failure to re-acquire master is only logged (`error!`), not returned (device/mod.rs:435-439); `reset_state()` runs only when `!self.set_active(true) && disable_connectors`, i.e. the device was actually inactive before (:440-444). `DrmOutputManager::activate` then calls `compositor.reset_state()` on every compositor and only `warn!`s on failure (output.rs:509-521).

10. **`DrmOutputManager::initialize_output` first frame** (§7 claim verified): after the format/fallback ladder it always calls `render_elements.submit_composited_frame(compositor, renderer)` for the new crtc "to lock in the primary plane" (output.rs:385-390) — so `initialize_output` performs a blocking `commit_frame` and the caller must still schedule its own first `render_frame`.

11. **Cursor element construction API** (§6.9/§12 mention `PointerElement` but not the smithay call that creates a cursor-plane-eligible element):
    ```rust
    impl<R: Renderer + ImportMem> MemoryRenderBufferRenderElement<R> {
        pub fn from_buffer(renderer: &mut R, location: impl Into<Point<f64, Physical>>, buffer: &MemoryRenderBuffer,
            alpha: Option<f32>, src: Option<Rectangle<f64, Logical>>, size: Option<Size<i32, Logical>>, kind: Kind) -> Result<Self, R::Error>;   // src/backend/renderer/element/memory.rs:481
    }
    pub fn MemoryRenderBuffer::from_slice(mem: &[u8], format: Fourcc, size: impl Into<Size<i32, Buffer>>, scale: i32, transform: Transform,
        opaque_regions: Option<Vec<Rectangle<i32, Buffer>>>) -> Self;   // memory.rs:390
    ```
    anvil's `PointerElement` (anvil/src/drawing.rs:29-52, `set_status(CursorImageStatus)`, `set_buffer(MemoryRenderBuffer)`) builds `PointerRenderElement::Memory(MemoryRenderBufferRenderElement::from_buffer(.., Kind::Cursor))` (drawing.rs:90-98); `render_elements! { pub PointerRenderElement<R> where R: ImportAll + ImportMem; Surface=WaylandSurfaceRenderElement<R>, Memory=MemoryRenderBufferRenderElement<R> }` (:53-57). Clear colors: `CLEAR_COLOR = Color32F::new(0.8, 0.8, 0.9, 1.0)`, `CLEAR_COLOR_FULLSCREEN = Color32F::new(0.0, 0.0, 0.0, 0.0)` (drawing.rs:26-27).

12. **anvil `pre_repaint` / `post_repaint` / helper signatures** (anvil/src/state.rs):
    ```rust
    pub fn pre_repaint(&mut self, output: &Output, frame_target: impl Into<Time<Monotonic>>);   // :777  signals commit-timer barriers (wp_commit_timing) for every surface on this output
    pub fn post_repaint(&mut self, output: &Output, time: impl Into<Duration>, dmabuf_feedback: Option<SurfaceDmabufFeedback>, render_element_states: &RenderElementStates);   // :848  frame callbacks (throttle 1s), fifo barriers, dmabuf feedback, fractional scale
    pub struct SurfaceDmabufFeedback { pub render_feedback: DmabufFeedback, pub scanout_feedback: DmabufFeedback }   // :1078
    pub fn update_primary_scanout_output(space: &Space<WindowElement>, output: &Output, dnd_icon: &Option<DndIcon>, cursor_status: &CursorImageStatus, render_element_states: &RenderElementStates);   // :1021
    pub fn take_presentation_feedback(output: &Output, space: &Space<WindowElement>, render_element_states: &RenderElementStates) -> OutputPresentationFeedback;   // :1084
    ```
    `render_surface` (free fn) signature and error mapping are as reported (udev.rs:1542-1553, 1638-1667).

13. **`DrmLeaseState` (non-desktop connectors, §12 only hints)** — src/wayland/drm_lease/mod.rs: `DrmLeaseState::new<D>(display: &DisplayHandle, drm_node: &DrmNode) -> Result<DrmLeaseState, Error>` (:385), `new_with_filter` (:401), `add_connector<D>(&mut self, connector: connector::Handle, name: String, description: String)` (:442), `withdraw_connector(&mut self, connector)` (:485), `suspend(&mut self)` (:510), `resume<D>(&mut self)` (:542), `disable_global<D>(&mut self)` (:628); `DrmLeaseBuilder::new(drm: &DrmDevice)` (:143), `add_crtc(crtc)` (:153), `add_connector(conn)` (:158), `add_plane(plane, claim: PlaneClaim)` (:163); `trait DrmLeaseHandler` (:303). Optional for a first KMS path.

14. **Additional renderer traits not listed in §9** (src/backend/renderer/mod.rs): `Offscreen<Target>: Renderer + Bind<Target> { fn create_buffer(&mut self, format: Fourcc, size: Size<i32, BufferCoord>) -> Result<Target, Self::Error>; }` (:440-447) and `BlitFrame<Framebuffer>: Frame { fn blit_to(&mut self, to: &mut Framebuffer, src, dst, filter); fn blit_from(..); }` (:809-860). Neither is required by `DrmCompositor`/`DrmOutputManager`. `Blit` is declared as `pub trait Blit where Self: Renderer` (:781-783), semantically identical to the report's `Blit: Renderer`.

15. **`DeviceFd` conversions** (§2.1): `impl From<OwnedFd> for DeviceFd` (src/utils/fd.rs:44) and `impl TryInto<OwnedFd> for DeviceFd` (:51, succeeds only when the `Arc` is unique). `gbm::Device<T: AsFd>::new(fd: T) -> io::Result<Device<T>>` (gbm-0.18.0/src/device.rs:71-77) — so `GbmDevice::new(fd: DrmDeviceFd)` is `GbmDevice<DrmDeviceFd>` as the report states.

16. **`LibinputSessionInterface` methods** (§10.4): `fn open_restricted(&mut self, path: &Path, flags: i32) -> Result<OwnedFd, i32>` and `fn close_restricted(&mut self, fd: OwnedFd)` (src/backend/libinput/mod.rs:688-698); `impl AsFd for LibinputInputBackend` (:700).

17. **Assignment file names that do not exist in 0.7** (informational): there is no `src/backend/drm/node.rs` (`DrmNode`/`NodeType`/`CreateDrmNodeError` come from `drm::node`, re-exported at src/backend/drm/mod.rs:94 — report is correct); the udev backend is `src/backend/udev.rs` (not `udev/mod.rs`); the output module is `src/output.rs` (not `output/mod.rs`). `src/backend/drm/output.rs` (`DrmOutputManager`/`DrmOutput`) **is present** in 0.7, gated on `all(feature = "wayland_frontend", feature = "backend_gbm")`.

### Verified OK (checked line-by-line against source)

- `DrmDeviceFd::new(fd: DeviceFd) -> DrmDeviceFd` (device/fd.rs:68), `device_fd()` (:91), `dev_id() -> rustix::io::Result<dev_t>` (:96), `downgrade()` (:101); master lock acquired best-effort with `warn!` fallback (:77-81).
- `DrmDevice::new(fd: DrmDeviceFd, disable_connectors: bool) -> Result<(Self, DrmDeviceNotifier), Error>` (device/mod.rs:185); `UniversalPlanes` cap, `MonotonicTimestamp`, cursor `unwrap_or(64)` (:199-210); `SMITHAY_USE_LEGACY` / `ClientCapability::Atomic` selection (:245-261). All method line numbers in §2.2 (`is_atomic` :266 … `reset_state` :460) match.
- `DrmDevice::create_surface(&mut self, crtc: crtc::Handle, mode: Mode, connectors: &[connector::Handle]) -> Result<DrmSurface, Error>` (:314-319).
- `DrmEvent { VBlank(crtc::Handle), Error(Error) }`, `EventMetadata { time: Time, sequence: u32 }`, `Time { Monotonic(Duration), Realtime(SystemTime) }`, `DrmDeviceNotifier: EventSource<Event = DrmEvent, Metadata = Option<EventMetadata>, Ret = (), Error = io::Error>` (:495-532); registered `Interest::READ`, `Mode::Level` (:580-591).
- `DrmSurface` method list and line numbers (surface/mod.rs:191-497), `PlaneState<'a> { handle, config: Option<PlaneConfig<'a>> }`, `PlaneConfig<'a> { src, dst, transform, alpha, damage_clips, fb, fence: Option<BorrowedFd<'a>> }`, `VrrSupport` (:132-169), `PlaneDamageClips::from_damage(device: &DrmDeviceFd, src: Rectangle<f64, Buffer>, dst: Rectangle<i32, Physical>, damage: impl IntoIterator<Item = Rectangle<i32, Physical>>) -> io::Result<Option<Self>>` (:68-73).
- `Framebuffer`, `Planes`, `PlaneInfo` (drm/mod.rs:121-152) and the `pub use` list (:90-101).
- `ExportBuffer`, `ExportFramebuffer` trait (exporter/mod.rs:23-64), `GbmFramebufferExporter::new(gbm: gbm::Device<A>, import_node: Option<DrmNode>)` (exporter/gbm.rs:47), `framebuffer_from_dmabuf(drm, gbm, dmabuf, use_opaque, allow_legacy)` (drm/gbm.rs:141), `framebuffer_from_bo(drm, bo, use_opaque) -> Result<GbmFramebuffer, AccessError>` (:186), `framebuffer_from_wayland_buffer` (:72).
- `GbmAllocator::new(device: GbmDevice<A>, default_flags: GbmBufferFlags)` (allocator/gbm.rs:177), `create_buffer_with_flags(..)` (:190), `impl Allocator { Buffer = GbmBuffer; Error = io::Error }` (:236-238), `GbmBuffer::from_bo/from_bo_with_node/device_node` (:93/:105/:124), `impl AsDmabuf for GbmBuffer { Error = GbmConvertError }` (:275), `Dmabuf::import_to<A: AsFd + 'static>(&self, gbm: &GbmDevice<A>, usage: GbmBufferFlags) -> io::Result<GbmBuffer>` (:349), `pub use gbm::{BufferObjectFlags as GbmBufferFlags, Device as GbmDevice}` (:15). `Swapchain` API and `SLOT_CAP = 4` (swapchain.rs:17, 139-263).
- `DrmCompositor<A, F, U, G>` struct bounds (compositor/mod.rs:1046-1052) and impl bounds (:1087-1097); `new(output_mode_source: impl Into<OutputModeSource> + Debug, surface: DrmSurface, planes: Option<Planes>, mut allocator: A, framebuffer_exporter: F, color_formats: impl IntoIterator<Item = DrmFourcc>, renderer_formats: impl IntoIterator<Item = DrmFormat>, cursor_size: Size<u32, BufferCoords>, gbm: Option<GbmDevice<G>>)` (:1117-1127); `with_format(.., code: DrmFourcc, modifiers: impl IntoIterator<Item = DrmModifier>, ..)` (:1302-1312); `supports_fencing` formula incl. NVIDIA `< (560, 35, 3)` check (:1192-1204, `nvidia_drm_version()` :4405).
- `FrameFlags` bits 1/2/4/8/16, `ALLOW_SCANOUT = 1|4|8`, `DEFAULT = ALLOW_SCANOUT` (:1019-1040).
- `render_frame<'a, R, E>(&mut self, renderer: &mut R, elements: &'a [E], clear_color: impl Into<Color32F>, frame_flags: FrameFlags) -> Result<RenderFrameResult<'a, A::Buffer, F::Framebuffer, E>, RenderFrameErrorType<A, F, R>> where E: RenderElement<R>, R: Renderer + Bind<Dmabuf>, R::TextureId: Texture + 'static` (:1684-1695); elements are front-to-back (doc :1678-1680).
- `queue_frame(&mut self, user_data: U)` (:2433), `commit_frame` (:2479), `reset_state` (:2523), `frame_submitted(&mut self) -> FrameResult<Option<U>, A, F>` (:2604), `reset_buffers` (:2617), `reset_buffer_ages` (:2625), accessor block (:2630-2790) incl. `use_mode(&mut self, mode: Mode)` (:2706), `surface(&self) -> &DrmSurface` (:2751), `set_format(&mut self, allocator: A, code: DrmFourcc, modifiers: impl IntoIterator<Item = DrmModifier>)` (:2766), `set_output_mode_source(&mut self, OutputModeSource)` (:2790), `clear()` (:4066).
- `FrameError` / `RenderFrameError` variants (:4310-4360). Internal fn locations `try_assign_element` :2803, `try_assign_cursor_plane` :3005 (bounds `R: Renderer, E: RenderElement<R>` only), `element_config` :3439, `try_assign_overlay_plane` :3695, `try_assign_plane` :3898, `copy_element_to_cursor_bo` :4178, `test_state_complete` :691, `build_planes` :760, `submit` :2530, `handle_flip` :2550, `test_format` :1457, `find_supported_format` :1586.
- `RenderFrameResult { pub is_empty, pub states, pub primary_element, pub overlay_elements, pub cursor_element, pub(super) primary_plane_element_id, pub(super) supports_fencing }` (frame_result.rs:40-56), `needs_sync()` (:60-66), `PrimaryPlaneElement` (:182), `BlitFrameResultError` (:192), `damage_from_age` (:207-216), `blit_frame_result` bounds `R: Renderer + Bind<Dmabuf> + Blit, R::TextureId: 'static, E: Element + RenderElement<R>` (:266-281), `PrimarySwapchainElement { pub(super) slot, pub sync, pub transform, pub damage }` + `buffer()` (:431-445).
- `DrmOutputManager` (output.rs:46), bounds (:154-167: `A: Allocator + Clone + Debug`, `F: .. + Clone`, `G: AsFd + Clone + 'static`, `U: 'static`), `new(device, allocator, exporter, gbm: Option<GbmDevice<G>>, color_formats, renderer_formats)` (:181-188), `initialize_output<R, E>(..)` with `R::Error: Send + Sync + 'static` (:219-233), `with_compositors` :402, `use_mode` :418, `try_to_restore_modifiers` :449, `activate` :509, `DrmOutputManagerError` :122, `DrmOutputManagerResult` :144, `DrmOutput` :525 and its methods (:575-702), `Drop` :712, `DrmOutputRenderElements` :837 (`new` :856, `with_capacity` :865, `add_output` :896).
- `Output` API (src/output.rs:79-552): `Mode` :79, `Subpixel` :123, `PhysicalProperties` :161, `Scale` :174, `Output::new(name: String, physical: PhysicalProperties)` :258, `set_preferred` :291, `add_mode` :300, `change_current_state(&self, new_mode: Option<Mode>, new_transform: Option<Transform>, new_scale: Option<Scale>, new_location: Option<Point<i32, Logical>>)` :377-383, `OutputModeSource` :496, `From<&Output>` :510, `TryFrom<&OutputModeSource>` :517; `create_global<D>(&self, display: &DisplayHandle) -> GlobalId where D: GlobalDispatch<WlOutput, WlOutputData> + 'static` (src/wayland/output/mod.rs:201-205), `OutputHandler::output_bound` (:112-114), `delegate_output!` (:332).
- `Session` trait (src/backend/session/mod.rs:41-59), `Event { PauseSession, ActivateSession }` (:63-70), `LibSeatSession::new() -> Result<(LibSeatSession, LibSeatSessionNotifier), Error>` (libseat.rs:62), `impl Session for LibSeatSession { type Error = Error }` (:114), `LibSeatSessionNotifier::session()` (:192), `EventSource<Event = SessionEvent, Metadata = (), Ret = (), Error = Error>` (:201-205), `Error` incl. `SessionLost` (:282-302).
- `UdevBackend::new<S: AsRef<str>>(seat: S) -> io::Result<UdevBackend>` (udev.rs:89), `device_list()` (:121), `EventSource<Event = UdevEvent, Metadata = (), Ret = (), Error = io::Error>` (:126-130), `UdevEvent::{Added{device_id, path}, Changed{device_id}, Removed{device_id}}` (:213-231), `primary_gpu` (:237), `all_gpus` (:271), `driver` (:291).
- `LibinputInputBackend::new(context: libinput::Libinput)` (libinput/mod.rs:39), `context()` (:54), `LibinputSessionInterface<S: Session>(S)` + `From<S>` (:676-679), `EventSource<Event = InputEvent<LibinputInputBackend>, ..>` (:707-711).
- Renderer traits: `Bind<Target>::bind<'a>(&mut self, target: &'a mut Target) -> Result<Self::Framebuffer<'a>, Self::Error>` + `supported_formats()` (renderer/mod.rs:215-226), `Frame` (:269-358), `RendererSuper` (:371-379), `Renderer` (:388-432), `ImportMemWl` :452, `ImportMem` :484, `ImportEgl` :540, `ImportDmaWl` :591, `ImportDma` with default `dmabuf_formats()`/`has_dmabuf_format()` :616-648, `ImportAll` :650, `ExportMem` :720. Element side: `UnderlyingStorage` :103, `RenderingReason` :114, `RenderElementPresentationState` :123, `RenderElementStates` + `element_render_state`/`element_was_presented` :303-319, `Kind` :330, `Element` :343, `RenderElement<R>` :384 with `underlying_storage(&self, renderer: &mut R)` :397; `WaylandSurfaceRenderElement<R>` bounds `R: Renderer + ImportAll, R::TextureId: Texture + 'static` (element/surface.rs:371-374), `render_elements_from_surface_tree` bounds (:90-101); `MemoryRenderBufferRenderElement` requires `R: Renderer + ImportMem` (element/memory.rs:633).
- Wayland helpers: `DmabufFeedbackBuilder::new(main_device: dev_t, formats)` (wayland/dmabuf/mod.rs:315), `add_preference_tranche(self, target_device: dev_t, flags: Option<TrancheFlags>, formats)` (:341-346), `build()` (:390), `DmabufState::create_global_with_default_feedback<D>(&mut self, display, default_feedback: &DmabufFeedback) -> DmabufGlobal where D: GlobalDispatch<ZwpLinuxDmabufV1, DmabufGlobalData> + BufferHandler + DmabufHandler + 'static` (:645-655), `set_default_feedback` (:751), `ImportNotifier::successful<D>` (:881) / `failed` (:957), `DmabufHandler::dmabuf_imported` (:1002), `get_dmabuf` (:1029); `select_dmabuf_feedback(element: impl Into<Id>, states: &RenderElementStates, default: &'a DmabufFeedback, scanout: &'a DmabufFeedback) -> &'a DmabufFeedback` (element/utils/wayland.rs:11-16); `supports_syncobj_eventfd(&DrmDeviceFd) -> bool` (drm_syncobj/mod.rs:69), `DrmSyncobjState::new<D>(display: &DisplayHandle, import_device: DrmDeviceFd) -> Self where D: GlobalDispatch<WpLinuxDrmSyncobjManagerV1, DrmSyncobjGlobalData> + 'static` (:132-137), `new_with_filter` :143, `update_device` :167, `into_global` :180, `DrmSyncobjHandler::drm_syncobj_state(&mut self) -> Option<&mut DrmSyncobjState>` (:79-81), `delegate_drm_syncobj!` (:500); `OutputPresentationFeedback::new(&Output)` (desktop/wayland/utils.rs:377), `presented<T, Kind>(&mut self, time: T, refresh: Refresh, seq: u64, flags: wp_presentation_feedback::Kind) where T: Into<Time<Kind>>` (:395-402), `discarded` :417, `take_presentation_feedback_surface_tree` :431, `surface_presentation_feedback_flags_from_states` :467, `surface_primary_scanout_output` :169, `update_surface_primary_scanout_output` :185, `send_frames_surface_tree` :217, `send_dmabuf_feedback_surface_tree` :274.
- anvil udev.rs: all cited line numbers (`run_udev` :217, `LibSeatSession::new` :225, primary-gpu selection :234-246, `UdevBackend::new` :264, libinput :275-280, session events :318-361, primary-first `device_added` ordering :364-393, `update_formats(shm_formats())` :395-401, default feedback + `create_global_with_default_feedback` :441-448, per-surface feedback :450-469, syncobj :472-486, `device_added` :750 with `OFlags::RDWR | CLOEXEC | NOCTTY | NONBLOCK` :752-759, `DrmDevice::new(fd.clone(), true)` :764, `GbmDevice::new(fd)` :765, EGL render-node discovery :783-796, allocator fallback to primary GPU :805-820, `GbmFramebufferExporter::new(gbm.clone(), render_node)` :823, `egl_context().dmabuf_render_formats()` filter :835-841, `DrmOutputManager::new` :844-851, `get_surface_dmabuf_feedback` :686-748, `connector_connected` :876 (non-desktop property :891-907, `display_info::for_connector` :909, PREFERRED mode :935-941, `Output::new` :943-951, NVIDIA `planes.overlay = vec![]` :984-996, `initialize_output` :997-1013, `with_compositor` :1017-1027, idle kick-off :1047-1050), `connector_disconnected` :1054, `device_changed` :1102 (`DrmScanEvent::Connected/Disconnected` with `crtc: Some(_)` only), `device_removed` :1142, `frame_finish` :1179 (frame_duration `1000/refresh_mHz` s :1215-1217, `Monotonic` non-zero only :1222-1225, flags :1229-1237, throttle when `vblank_remaining_time > frame_duration / 2` :1244-1265, `frame_submitted` + `presented(clock, Refresh::fixed(frame_duration), seq as u64, flags)` :1270-1279, error policy :1281-1302, `repaint_delay = 0.6 * frame_duration` :1337), `render` :1368, `render_surface` method :1387 (`pre_repaint` :1403, renderer selection :1425-1431, cursor `MemoryRenderBuffer::from_slice(&frame.pixels_rgba, Fourcc::Argb8888, (w, h), 1, Transform::Normal, None)` :1448-1455, `post_repaint` :1475, error policy incl. `TestFailed → device_mut().reset_state()` :1478-1503, reschedule timer :1506-1531), free `render_surface` :1542 (`FrameFlags::empty()` vs `DEFAULT` :1633-1637, `renderer_sync` wait :1642-1645, `queue_frame(Some(feedback))` :1660-1664).
- smithay-drm-extras 0.1.0 (`drm = 0.14.0`, `libdisplay-info = 0.2.1` behind feature `display-info`): `ConnectorScanner::scan` with `get_connector(*conn, true)` and the state-transition table (connector_scanner.rs:36-70), `CrtcMapper` trait (crtc_mapper.rs:11-24), `SimpleCrtcMapper::restored_for_connector` (encoder → crtc if free) and `pick_next_avalible_for_connector` (`filter_crtcs(encoder.possible_crtcs())`) (:51-80), `DrmScanner::scan_connectors` (disconnected crtc looked up before `map`, connected after) (drm_scanner.rs:107-134), `connectors()` :138, `crtc_for_connector()` :145, `crtcs()` :150, `DrmScanResult` :165, `DrmScanEvent` :183, `IntoIterator` :212; `display_info::for_connector(device: &impl ControlDevice, connector: connector::Handle) -> Option<Info>` EDID property lookup (display_info.rs:21-37).
- `drm-0.14.1` `DrmNode` API (`from_file` :24, `from_path` :30, `from_stat` :36, `from_dev_id` :42, `ty` :62, `dev_id` :67, `dev_path` :72, `dev_path_with_type` :77, `node_with_type` :82, `major` :87, `minor` :92, `has_render` :97).
