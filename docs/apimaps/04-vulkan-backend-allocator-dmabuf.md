# 04 — smithay 0.7.0: Vulkan backend, Vulkan allocator, dmabuf types, format tables

Source tree: `/tmp/claude-1000/-mnt-STORAGE-Projects-Skarn/cf233cbb-41e3-4205-96da-7b9acafa45c2/scratchpad/smithay-0.7` (abbreviated `S/` below).
Dependency versions pinned by `S/Cargo.toml`: `smithay 0.7.0` (line 3), `ash = "0.38.0"` (line 30), `drm-fourcc = "^2.2.0"` (line 36), `drm = "0.14.0"` (line 37), `gbm = "0.18.0"` (line 40).
ash source used for struct/field verification: `~/.cargo/registry/src/index.crates.io-*/ash-0.38.0+1.3.281` (abbreviated `ASH/`). Note ash 0.38 ships Vulkan headers **1.3.281**: there is no `vk::API_VERSION_1_4` constant (`ASH/src/vk/definitions.rs:53-61` define only 1_0..1_3, `HEADER_VERSION = 281`).

Every signature below is copied from the checked-out source; `file:line` references point at the definition.

---

## 1. `smithay::backend::vulkan` (`S/src/backend/vulkan/mod.rs`, `inner.rs`, `phd.rs`, `version.rs`)

Feature gate: `backend_vulkan`. Module doc (`mod.rs:1-62`): thin abstractions over ash for *instance* and *physical device* only — "This module does not provide abstractions for logical devices, rendering or memory allocation." Smithay requires **Vulkan >= 1.1**.

### 1.1 `Version` (`version.rs:12-67`)

```rust
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct Version { pub variant: u32, pub major: u32, pub minor: u32, pub patch: u32 }
impl Version {
    pub const VERSION_1_0: Version = Version::from_raw(vk::API_VERSION_1_0);   // :33
    pub const VERSION_1_1: Version = ...;                                        // :36
    pub const VERSION_1_2: Version = ...;                                        // :39
    pub const VERSION_1_3: Version = ...;                                        // :42  (no 1_4 const)
    pub const SMITHAY: Version = Version { variant: 0, major: 0, minor: 3, patch: 0 }; // :45 (engine version, stale "0.3")
    pub const fn from_raw(raw: u32) -> Version;   // :54  uses vk::api_version_{variant,major,minor,patch}
    pub const fn to_raw(self) -> u32;             // :64  vk::make_api_version(variant, major, minor, patch)
}
impl fmt::Display for Version  // "{major}.{minor}.{patch} variant {variant}"   :69
impl PartialOrd / Ord for Version  // variant, major, minor, patch lexicographic  :79-104
```
To request 1.4 you can build `Version::from_raw(vk::make_api_version(0, 1, 4, 0))` — nothing in smithay forbids it, but `VulkanAllocator::new` panics above 1.3 (see §5.3).

### 1.2 Errors / misc types (`mod.rs:100-135`)

```rust
#[derive(Debug, thiserror::Error)] #[error("Failed to load the Vulkan library")]
pub struct LoadError;                                                    // :102

#[derive(Debug, thiserror::Error)]
pub enum InstanceError {
    #[error("Smithay requires at least Vulkan 1.1")] UnsupportedVersion,  // :109
    #[error(transparent)] Load(#[from] LoadError),                        // :113
    #[error(transparent)] Vk(#[from] vk::Result),                         // :117
}

#[derive(Debug, thiserror::Error)]
pub enum UnsupportedProperty {
    #[error("The following extensions are not available {0:?}")]
    Extensions(&'static [&'static CStr]),                                 // :125
}

#[derive(Debug)]
pub struct AppInfo { pub name: String, pub version: Version }            // :130-135
```
The Vulkan library is loaded once through `static LIBRARY: LazyLock<Result<Entry, LoadError>>` (`mod.rs:96-97`, `unsafe { Entry::load() }`).

### 1.3 `Instance` (`mod.rs:137-383`)

```rust
#[derive(Debug, Clone)]
pub struct Instance(Arc<InstanceInner>);   // :160   Send + Sync (inner.rs:22-23)

impl Instance {
    pub fn new(max_version: Version, app_info: Option<AppInfo>) -> Result<Instance, InstanceError>;  // :164
    pub unsafe fn with_extensions(
        max_version: Version,
        app_info: Option<AppInfo>,
        extensions: &[&'static CStr],
    ) -> Result<Instance, InstanceError>;                                                          // :176
    pub fn enumerate_extensions() -> Result<impl Iterator<Item = CString>, LoadError>;              // :343 (static, instance-extensions on the system)
    pub fn enabled_extensions(&self) -> impl Iterator<Item = &CStr>;                                // :360
    pub fn is_extension_enabled(&self, extension: &CStr) -> bool;                                   // :367
    pub fn api_version(&self) -> Version;                                                           // :374
    pub fn handle(&self) -> &ash::Instance;                                                         // :382
}
```
What `with_extensions` does (all in `mod.rs:176-340`):
- `assert!(max_version >= Version::VERSION_1_1)` (`:181-184`).
- Applies env override `SMITHAY_VK_VERSION` (`1.1`/`1.2`/`1.3` only; can only *lower* the max; `get_env_or_max_version`, `:658-699`).
- Queries `try_enumerate_instance_version`; picks `min(max_possible, requested)` as `api_version` (`:191-212`). Errors with `UnsupportedVersion` if loader is 1.0.
- **Layers**: if `cfg!(debug_assertions)` and `VK_LAYER_KHRONOS_validation` is present it is enabled, otherwise a warning is logged (`:220-231`). No layers in release builds. Not configurable.
- **Extensions**: your `extensions` slice + `VK_EXT_debug_utils` if available (`:233-243`). If debug utils is on, a `DebugUtilsMessengerEXT` is created with severities WARNING|VERBOSE|INFO|ERROR and types GENERAL|PERFORMANCE|VALIDATION, routed through `vulkan_debug_utils_callback` into `tracing` (`:284-321`, callback `:701-733`).
- **ApplicationInfo**: `api_version`, `engine_name = c"Smithay"`, `engine_version = Version::SMITHAY`, plus optional application name/version from `AppInfo` (`:252-268`).
- Wraps the created `ash::Instance` in `InstanceInner { instance, version, debug_state, span, enabled_extensions }` (`inner.rs:10-18`); `Drop` destroys messenger then instance (`inner.rs:39-61`).

**Reuse or roll your own?** `Instance` gives you an `&ash::Instance` (`handle()`), validation-in-debug, debug-utils logging into `tracing`, and — most importantly — it is the *only* way to get a `smithay::backend::vulkan::PhysicalDevice`, which is required by `VulkanAllocator::new` and is what provides `primary_node()/render_node()`. Nothing in the KMS/DRM output stack (`DrmCompositor`, allocators, `Dmabuf`) needs the smithay `Instance`; the custom renderer only needs an `ash::Instance` + `vk::PhysicalDevice`. Recommendation for skarn: create the instance through `unsafe { Instance::with_extensions(Version::VERSION_1_3, Some(AppInfo{..}), &[]) }` (no WSI extensions needed — KMS only), keep it cloned inside your renderer (`Instance` is `Arc`, cheap to clone; docs say child objects should hold a clone so the instance outlives them), and build your own `ash::Device` from `phd.handle()` / `phd.instance().handle()`. You cannot add layers, or change the debug-messenger severities, without bypassing `Instance` — if that matters, create your own `ash::Instance` and skip `PhysicalDevice`/`VulkanAllocator` entirely (then match the DRM node yourself by pushing `vk::PhysicalDeviceDrmPropertiesEXT` onto `PhysicalDeviceProperties2`, exactly as `phd.rs:98-108` does).

### 1.4 `PhysicalDevice` (`mod.rs:387-623`)

```rust
#[derive(Debug, Clone)]
pub struct PhysicalDevice { phd: vk::PhysicalDevice, info: PhdInfo, extensions: Vec<CString>, instance: Instance, span: tracing::Span } // :392-398
unsafe impl Send/Sync (:622-623); PartialEq compares phd handle AND instance handle (:612-618)

impl PhysicalDevice {
    pub fn enumerate(instance: &Instance) -> VkResult<impl Iterator<Item = PhysicalDevice>>;      // :402  (silently skips devices < Vulkan 1.1, phd.rs:71-74)
    pub fn name(&self) -> &str;                                                                   // :418
    pub fn api_version(&self) -> Version;      // min(device api_version, instance api_version)   // :428
    pub fn ty(&self) -> vk::PhysicalDeviceType;                                                   // :435
    pub fn features(&self) -> vk::PhysicalDeviceFeatures;                                         // :440
    pub fn properties(&self) -> vk::PhysicalDeviceProperties;                                     // :448
    pub fn properties_maintenance_3(&self) -> vk::PhysicalDeviceMaintenance3Properties<'_>;       // :455
    pub fn id_properties(&self) -> vk::PhysicalDeviceIDProperties<'_>;                            // :460
    pub fn limits(&self) -> vk::PhysicalDeviceLimits;                                             // :465
    pub fn driver(&self) -> Option<&DriverInfo>;   // None if < 1.2 and no VK_KHR_driver_properties // :475
    #[cfg(feature = "backend_drm")]
    pub fn primary_node(&self) -> Result<Option<DrmNode>, UnsupportedProperty>;                   // :483
    #[cfg(feature = "backend_drm")]
    pub fn render_node(&self) -> Result<Option<DrmNode>, UnsupportedProperty>;                    // :501
    pub unsafe fn get_properties(&self, props: &mut vk::PhysicalDeviceProperties2<'_>);           // :522
    pub unsafe fn get_format_properties(&self, format: vk::Format, props: &mut vk::FormatProperties2<'_>); // :539
    pub fn get_format_modifier_properties(&self, format: vk::Format)
        -> Result<Vec<vk::DrmFormatModifierPropertiesEXT>, UnsupportedProperty>;                   // :550
    pub fn device_extensions(&self) -> impl Iterator<Item = &CStr>;                               // :589
    pub fn has_device_extension(&self, extension: &CStr) -> bool;                                 // :594
    pub fn handle(&self) -> vk::PhysicalDevice;                                                   // :602
    pub fn instance(&self) -> &Instance;                                                          // :607
}

#[derive(Debug, Clone)]
pub struct DriverInfo { pub id: vk::DriverId, pub name: String, pub info: String, pub conformance: vk::ConformanceVersion } // :627-641
```
Internals worth knowing (`phd.rs`): `PhdInfo::from_phd` (`phd.rs:57-130`) pushes `PhysicalDeviceMaintenance3Properties`, `PhysicalDeviceIDProperties`, and — **only if the device lists `VK_EXT_physical_device_drm`** — `PhysicalDeviceDrmPropertiesEXT` (`phd.rs:98-108`) onto one `get_physical_device_properties2` call. `primary_node()`/`render_node()` read `has_primary/has_render` and `libc::makedev(major, minor)` then `DrmNode::from_dev_id(..)` (`mod.rs:483-514`); they return `Err(UnsupportedProperty::Extensions([VK_EXT_physical_device_drm]))` if the extension is missing (`phd.rs:133-139`).

`get_format_modifier_properties` (`mod.rs:550-586`) does the two-call `DrmFormatModifierPropertiesListEXT` dance (count, then fill) on `FormatProperties2` and returns the **v1** property struct:
```rust
pub struct DrmFormatModifierPropertiesEXT { pub drm_format_modifier: u64, pub drm_format_modifier_plane_count: u32, pub drm_format_modifier_tiling_features: FormatFeatureFlags }  // ASH/src/vk/definitions.rs:26618
```

### 1.5 Selecting the physical device for a `DrmNode`

`DrmNode` is re-exported from the `drm` crate: `S/src/backend/drm/mod.rs:94`: `pub use drm::node::{CreateDrmNodeError, DrmNode, NodeType};` (drm-0.14.1 `src/node/mod.rs`): `#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)] pub struct DrmNode { dev: dev_t, ty: NodeType }`, with `from_file`, `from_path`, `from_stat`, `from_dev_id(dev_t)`, `ty()`, `dev_id()`, `dev_path()`, `dev_path_with_type(NodeType)`, `node_with_type(NodeType)`, `major()`, `minor()`, `has_render()`; `enum NodeType { Primary, Control, Render }`. **Equality includes the node type**, so compare primary-with-primary / render-with-render.

Pattern from `S/examples/buffer_test.rs:186-201` (copied):
```rust
let node = DrmNode::from_path(&path).expect("Failed to find drm node");
let instance = Instance::new(Version::VERSION_1_2, None).expect("Unable to create vulkan instance");
let physical_device = PhysicalDevice::enumerate(&instance)
    .expect("Failed to enumerate physical devices")
    .filter(|phd| phd.has_device_extension(c"VK_EXT_physical_device_drm"))
    .find(|phd| {
        phd.primary_node().unwrap() == Some(node) || phd.render_node().unwrap() == Some(node)
    })
    .expect("Unable to find physical device");
```
For skarn (KMS device opened via `DrmNode::from_file(&drm_fd)`, type Primary): match `phd.primary_node()? == Some(node)`; fall back to comparing `node.node_with_type(NodeType::Render)` against `phd.render_node()?`. NVIDIA's proprietary driver exposes `VK_EXT_physical_device_drm` with both primary and render numbers.

---

## 2. `smithay::backend::allocator` (`S/src/backend/allocator/mod.rs`)

Re-exports (`mod.rs:37-40`):
```rust
pub use drm_fourcc::{ DrmFormat as Format, DrmFourcc as Fourcc, DrmModifier as Modifier, DrmVendor as Vendor, UnrecognizedFourcc, UnrecognizedVendor };
pub use swapchain::{Slot, Swapchain};   // :35
```
drm-fourcc 2.2.0: `pub struct DrmFormat { pub code: DrmFourcc, pub modifier: DrmModifier }` (Copy, Eq, Hash); `DrmFourcc` is `#[repr(u32)]`-style enum (`as u32` gives the fourcc; `TryFrom<u32>`); `DrmModifier` is an enum with `Linear`, `Invalid`, vendor variants (`Nvidia_16bx2_block_*`, `Nvidia_tegra_tiled`, …) and `Unrecognized(u64)` (`as_enum.rs:289`), plus `impl From<u64> for DrmModifier` (`lib.rs:274`) and `impl From<DrmModifier> for u64` (`lib.rs:326`); `PartialEq` compares the u64 value (`lib.rs:338`) so `Unrecognized(0x030000000000FE15) == DrmModifier::from(0x030000000000FE15)`. Modern NVIDIA block-linear modifiers (`0x03xxxxxxxxxxxxxx`) show up as `Unrecognized(u64)` — always convert with `Into::<u64>::into(m)` when talking to Vulkan.

```rust
pub trait Buffer {                                                       // :43
    fn width(&self) -> u32 { self.size().w as u32 }                      // default
    fn height(&self) -> u32 { self.size().h as u32 }                     // default
    fn size(&self) -> Size<i32, BufferCoords>;                           // required
    fn format(&self) -> Format;                                          // required
}

pub trait Allocator {                                                    // :59
    type Buffer: Buffer;
    type Error: std::error::Error;
    fn create_buffer(&mut self, width: u32, height: u32, fourcc: Fourcc, modifiers: &[Modifier]) -> Result<Self::Buffer, Self::Error>;
}
impl<A: Allocator> Allocator for Arc<Mutex<A>>            // :77
impl<A: Allocator> Allocator for Rc<RefCell<A>>           // :93
impl<B: Buffer, E: std::error::Error> Allocator for Box<dyn Allocator<Buffer = B, Error = E> + 'static>  // :108
```

---

## 3. `smithay::backend::allocator::dmabuf` (`S/src/backend/allocator/dmabuf.rs`)

```rust
pub const MAX_PLANES: usize = 4;                                          // :32

pub(crate) struct DmabufInternal { planes: Vec<Plane>, size: Size<i32, BufferCoords>, format: Fourcc, modifier: Modifier, flags: DmabufFlags, #[cfg(backend_drm)] node: Mutex<Option<DrmNode>> } // :35-53
pub(crate) struct Plane { pub fd: OwnedFd, pub plane_idx: u32, pub offset: u32, pub stride: u32 }   // :56-64  (one OwnedFd PER PLANE)

bitflags! { pub struct DmabufFlags: u32 { const Y_INVERT = 1; const INTERLACED = 2; const BOTTOM_FIRST = 4; } }  // :73-84

#[derive(Debug, Clone)] pub struct Dmabuf(pub(crate) Arc<DmabufInternal>);       // :88   PartialEq/Eq/Hash by Arc pointer (:108-129)
#[derive(Debug, Clone)] pub struct WeakDmabuf(pub(crate) Weak<DmabufInternal>);  // :92

impl Buffer for Dmabuf { fn size(&self) -> Size<i32, BufferCoords>; fn format(&self) -> Format }  // :137-150

pub struct DmabufBuilder { internal: DmabufInternal }                                            // :154
impl DmabufBuilder {
    pub fn add_plane(&mut self, fd: OwnedFd, idx: u32, offset: u32, stride: u32) -> bool;      // :163  false once MAX_PLANES reached
    #[cfg(feature = "backend_drm")] pub fn set_node(&mut self, node: DrmNode);                  // :182
    pub fn build(mut self) -> Option<Dmabuf>;  // None if no planes; sorts planes by plane_idx  // :189
}

impl Dmabuf {
    pub fn builder_from_buffer(src: &impl Buffer, flags: DmabufFlags) -> DmabufBuilder;         // :205
    pub fn builder(size: impl Into<Size<i32, BufferCoords>>, format: Fourcc, modifier: Modifier, flags: DmabufFlags) -> DmabufBuilder; // :210
    pub fn num_planes(&self) -> usize;                                                          // :230
    pub fn handles(&self) -> impl Iterator<Item = BorrowedFd<'_>> + '_;                         // :235
    pub fn offsets(&self) -> impl Iterator<Item = u32> + '_;                                    // :240
    pub fn strides(&self) -> impl Iterator<Item = u32> + '_;                                    // :245
    pub fn has_modifier(&self) -> bool;   // modifier != Invalid && modifier != Linear         // :250
    pub fn y_inverted(&self) -> bool;     // flags.contains(Y_INVERT)                           // :255
    pub fn weak(&self) -> WeakDmabuf;                                                           // :260
    #[cfg(feature = "backend_drm")] pub fn node(&self) -> Option<DrmNode>;                      // :269  hint only
    #[cfg(feature = "backend_drm")] pub fn set_node(&self, node: impl Into<Option<DrmNode>>);   // :277
    #[cfg(feature = "wayland_frontend")]
    pub fn generate_blocker(&self, interest: Interest) -> Result<(DmabufBlocker, DmabufSource), AlreadyReady>; // :286
    pub fn map_plane(&self, idx: usize, mode: DmabufMappingMode) -> Result<DmabufMapping, DmabufMappingFailed>; // :299  mmap(SHARED) from plane offset to EOF
    pub fn sync_plane(&self, idx: usize, flags: DmabufSyncFlags) -> Result<(), DmabufSyncFailed>; // :332  DMA_BUF_IOCTL_SYNC
}
// width()/height() come from the Buffer trait defaults; format() returns Format{code, modifier}.

bitflags! { pub struct DmabufMappingMode: u32 { const READ = 1; const WRITE = 2; } }             // :347
bitflags! { pub struct DmabufSyncFlags: c_ulonglong { const READ = 1<<0; const WRITE = 2<<0; const START = 0<<2; const END = 1<<2; } } // :397
pub enum DmabufMappingFailed { PlaneIndexOutOfBound, Io(#[from] std::io::Error) }                // :375
pub enum DmabufSyncFailed    { PlaneIndexOutOfBound, Io(#[from] std::io::Error) }                // :386
pub struct DmabufMapping { ptr: *mut c_void, len: usize }  // ptr(), length(); munmap on Drop; Send+Sync  // :420-447

impl WeakDmabuf { pub fn upgrade(&self) -> Option<Dmabuf>; pub fn is_gone(&self) -> bool; }     // :454, :460

pub trait AsDmabuf { type Error: std::error::Error; fn export(&self) -> Result<Dmabuf, Self::Error>; } // :466-472
impl AsDmabuf for Dmabuf { type Error = Infallible; /* clone */ }                                 // :474

pub struct AnyError(Box<dyn error::Error + Send + Sync>);                                         // :485
pub struct DmabufAllocator<A>(pub A) where A: Allocator, A::Buffer: AsDmabuf + 'static, A::Error: 'static;  // :504
impl<A> Allocator for DmabufAllocator<A> where ... { type Buffer = Dmabuf; type Error = AnyError; }        // :510  (create_buffer then export)

// implicit-fence helpers (poll() on the dmabuf fds)
pub struct DmabufBlocker(Arc<AtomicBool>);   impl Blocker (wayland_frontend)                      // :538
pub struct DmabufSource { dmabuf, signal, sources: [Subsource; 4] }                               // :573
pub struct AlreadyReady;                                                                          // :582
impl DmabufSource { pub fn new(dmabuf: Dmabuf, interest: Interest) -> Result<Self, AlreadyReady>; } // :596  one-shot calloop source
impl EventSource for DmabufSource { type Event = (); type Metadata = Dmabuf; type Ret = Result<(), io::Error>; type Error = io::Error; } // :648
```
**No sync-file export/import helpers exist on `Dmabuf`** in 0.7 (`grep -rn sync_file S/src` only hits `S/src/wayland/drm_syncobj/sync_point.rs:154`, see §8). Implicit sync is handled by `DmabufSource` (poll on fd), `sync_plane` (cache coherency for CPU maps), and by the kernel when you submit through DRM.

Client-provided dmabufs: `S/src/wayland/dmabuf/mod.rs:1029`: `pub fn get_dmabuf(buffer: &wl_buffer::WlBuffer) -> Result<&Dmabuf, UnmanagedResource>`. The protocol layer builds them with `Dmabuf::builder((width, height), format, modifier /*Modifier::Invalid if none*/, DmabufFlags::from_bits_truncate(flags))`, adds each plane with its own fd, and `set_node`s the main device (`S/src/wayland/dmabuf/mod.rs:1202-1216`). `DmabufHandler::dmabuf_imported(&mut self, global: &DmabufGlobal, dmabuf: Dmabuf, notifier: ImportNotifier)` (`:1002`) is where skarn should test-import into Vulkan.

---

## 4. `smithay::backend::allocator::format` (`S/src/backend/allocator/format.rs`)

Generated by `format_tables!` (`:48-138`); all `pub const fn`, taking `Fourcc`:
- `get_opaque(fourcc) -> Option<Fourcc>` (`:62`) — Argb8888→Xrgb8888 etc.
- `get_transparent(fourcc) -> Option<Fourcc>` (`:79`) — inverse.
- `has_alpha(fourcc) -> bool` (`:97`) — false for unknown.
- `get_bpp(fourcc) -> Option<usize>` (`:109`) — bits per pixel.
- `get_depth(fourcc) -> Option<usize>` (`:121`) — used bits (Xrgb8888 → 24).

Table (`:140-369`), all entries: `R8{8/8}`, `R16{16/16}`, `Rg88`, `Gr88`, `Rg1616`, `Gr1616`, `Rgb332`, `Bgr233`, `Argb4444⇄Xrgb4444`, `Abgr4444⇄Xbgr4444`, `Rgba4444⇄Rgbx4444`, `Bgra4444⇄Bgrx4444`, `Argb1555⇄Xrgb1555`, `Abgr1555⇄Xbgr1555`, `Rgba5551⇄Rgbx5551`, `Bgra5551⇄Bgrx5551`, `Rgb565`, `Bgr565`, `Rgb888`, `Bgr888`, `Argb8888⇄Xrgb8888` (32bpp, depth 32/24), `Abgr8888⇄Xbgr8888`, `Rgba8888⇄Rgbx8888`, `Bgra8888⇄Bgrx8888`, `Argb2101010⇄Xrgb2101010` (32, 32/30), `Abgr2101010⇄Xbgr2101010`, `Rgba1010102⇄Rgbx1010102`, `Bgra1010102⇄Bgrx1010102`, `Argb16161616f⇄Xrgb16161616f` (64, 64/48), `Abgr16161616f⇄Xbgr16161616f` (64, 64/48), `Axbxgxrx106106106106` (64/40, alpha, no opaque). No YUV, no non-float 16161616.

```rust
#[derive(Debug, Default, Clone)] pub struct FormatSet { formats: Arc<IndexSet<Format>> }   // :373
impl FormatSet {
    pub(crate) fn from_formats(formats: IndexSet<Format>) -> Self;  // crate-private (egl/drm only) :379
    pub fn iter(&self) -> FormatSetIter<'_>;                          // :388
    pub fn contains(&self, format: &Format) -> bool;                  // :395
    pub fn intersection<'a>(&'a self, other: &'a FormatSet) -> FormatSetIntersection<'a>;  // :400
    pub fn indexset(&self) -> &IndexSet<Format>;                      // :407
}
impl IntoIterator for FormatSet { type Item = Format; }               // :432
impl FromIterator<Format> for FormatSet                               // :445  <- the public way to build one
```
So your renderer's `ImportDma::dmabuf_formats()` should return `your_vec.iter().copied().collect::<FormatSet>()`.

---

## 5. `smithay::backend::allocator::vulkan` (`S/src/backend/allocator/vulkan/mod.rs`)

Module doc (`:1-17`): requires device extensions `VK_EXT_image_drm_format_modifier`, `VK_EXT_external_memory_dmabuf`, `VK_KHR_external_memory_fd`; optionally `VK_EXT_4444_formats`; "supports up to Vulkan 1.3".

### 5.1 `ImageUsageFlags` (`:49-90`)
```rust
bitflags! { pub struct ImageUsageFlags: vk::Flags {
    const TRANSFER_SRC     = vk::ImageUsageFlags::TRANSFER_SRC.as_raw();
    const TRANSFER_DST     = vk::ImageUsageFlags::TRANSFER_DST.as_raw();
    const SAMPLED          = vk::ImageUsageFlags::SAMPLED.as_raw();
    const COLOR_ATTACHMENT = vk::ImageUsageFlags::COLOR_ATTACHMENT.as_raw();
} }
```
Doc: "if a Buffer is used for scan-out, it is only necessary to specify the color attachment usage" and the usage influences which format+modifier combos are importable elsewhere.

### 5.2 `Error` (`:94-121`)
`Setup` ("could not create allocator", no queue family), `InvalidSize` (0×0 or > `max_framebuffer_{width,height}` for COLOR_ATTACHMENT), `UnsupportedFormat` (no vk format / no modifier supported / too large / empty usage), `Vk(#[from] vk::Result)`.

### 5.3 `VulkanAllocator` (`:124-380`)
```rust
pub struct VulkanAllocator { formats: Vec<FormatEntry>, images: Vec<ImageInner>, default_usage: ImageUsageFlags, remaining_allocations: u32, extension_fns: ExtensionFns, dropped_recv/dropped_sender: mpsc<ImageInner>, phd: PhysicalDevice, #[cfg(backend_drm)] node: Option<DrmNode>, device: Arc<ash::Device> } // :125-137

impl VulkanAllocator {
    pub const MAX_INSTANCE_VERSION: Version = Version::VERSION_1_3;                                   // :155
    pub fn required_extensions(phd: &PhysicalDevice) -> Vec<&'static CStr>;                             // :161
    pub fn new(phd: &PhysicalDevice, default_usage: ImageUsageFlags) -> Result<VulkanAllocator, Error>; // :196
    pub fn is_format_supported(&self, format: DrmFormat, usage: ImageUsageFlags) -> bool;               // :278
    pub fn create_buffer_with_usage(&mut self, width: u32, height: u32, fourcc: DrmFourcc, modifiers: &[DrmModifier], usage: ImageUsageFlags) -> Result<VulkanImage, Error>; // :303
    pub fn physical_device(&self) -> &PhysicalDevice;                                                   // :348
}
impl Allocator for VulkanAllocator { type Buffer = VulkanImage; type Error = Error; fn create_buffer(..) /* = create_buffer_with_usage(.., self.default_usage) */ } // :353-366
impl Drop for VulkanAllocator  // destroys all tracked images+memory, then the device            // :368
```
`required_extensions` (`:161-188`), verbatim logic:
```rust
let mut extensions = vec![ ext::image_drm_format_modifier::NAME, ext::external_memory_dma_buf::NAME, khr::external_memory_fd::NAME ];
if phd.api_version() < Version::VERSION_1_2 { extensions.push(khr::image_format_list::NAME); }
if phd.api_version() < Version::VERSION_1_3 { if phd.has_device_extension(ext::_4444_formats::NAME) { extensions.push(ext::_4444_formats::NAME); } }
```
`new` (`:196-275`): **panics** if `phd.instance().api_version() > VERSION_1_3` or if `default_usage.is_empty()`; creates its **own `ash::Device`** with one queue (first family with TRANSFER, else GRAPHICS; priority 0.0), no features enabled (TODO comment for 4444 features), loads `ext::image_drm_format_modifier::Device` + `khr::external_memory_fd::Device`; `node = phd.render_node().ok().flatten().or_else(|| phd.primary_node().ok().flatten())` (`:243-247`); `remaining_allocations = limits.max_memory_allocation_count`; then `init_formats()` (`:540-558`) which, for every fourcc in `format::known_formats()`, calls `phd.get_format_modifier_properties(vk_format)` (expects the extension) and stores one `FormatEntry { format: DrmFormat{code, modifier}, modifier_properties }` per modifier.

**Consequences for skarn**: the VulkanAllocator's images live on a *separate* `VkDevice`; you cannot bind them in your renderer's device — you'd have to `export()` and re-import the dmabuf (fine on the same GPU, but pointless overhead vs. allocating in your own device or via GBM). Given skarn's plan (GBM scanout buffers + custom renderer) treat this module as a **reference implementation of the export path**, not something to link into the render loop.

### 5.4 `VulkanImage` (`:384-496`)
```rust
pub struct VulkanImage { inner: ImageInner /*{image: vk::Image, memory: vk::DeviceMemory}*/, width: u32, height: u32, format: DrmFormat, #[cfg(backend_drm)] node: Option<DrmNode>, format_plane_count: u32, khr_external_memory_fd: khr::external_memory_fd::Device, dropped_sender: mpsc::Sender<ImageInner>, device: Weak<ash::Device> } // :384-396
impl Buffer for VulkanImage { width, height, size, format }              // :409-425
impl AsDmabuf for VulkanImage { type Error = ExportError; fn export(&self) -> Result<Dmabuf, ExportError>; } // :427-481
impl Drop for VulkanImage  // sends ImageInner to allocator; real destruction happens in allocator.cleanup() on the next create_buffer (:786-811) or allocator Drop
pub enum ExportError { AllocatorDestroyed, Failed, Vk(#[from] vk::Result) }  // :498-512
```
No accessor for the raw `vk::Image`/`vk::DeviceMemory` — they are private.

### 5.5 What the allocator does internally (the **export recipe**, `:561-784`)

Support query `get_format_info` (`:561-609`), verbatim core:
```rust
let mut image_drm_format_info = vk::PhysicalDeviceImageDrmFormatModifierInfoEXT::default()
    .drm_format_modifier(format.modifier.into())
    .sharing_mode(vk::SharingMode::EXCLUSIVE);
let format_info = vk::PhysicalDeviceImageFormatInfo2::default()
    .format(vk_format).ty(vk::ImageType::TYPE_2D)
    .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
    .usage(usage).flags(vk::ImageCreateFlags::empty())
    .push_next(&mut image_drm_format_info);          // VUID-VkPhysicalDeviceImageFormatInfo2-tiling-02249
let mut image_format_properties = vk::ImageFormatProperties2::default();
let result = unsafe { instance.get_physical_device_image_format_properties2(phd, &format_info, &mut image_format_properties) };
// ERROR_FORMAT_NOT_SUPPORTED => Ok(None); other errors propagate
```
`filter_modifiers` (`:611-660`) keeps modifiers whose `ImageFormatProperties.max_extent.{width,height} >= requested`, `max_extent.depth >= 1`, and `sample_counts.contains(TYPE_1)`, returning `Vec<u64>`.

Image + memory creation `create_image` (`:662-784`), verbatim essentials:
```rust
let mut modifier_list = vk::ImageDrmFormatModifierListCreateInfoEXT::default().drm_format_modifiers(modifiers); // &[u64]
let mut external_memory_image_create_info = vk::ExternalMemoryImageCreateInfo::default()
    .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
let image_create_info = vk::ImageCreateInfo::default()
    .image_type(vk::ImageType::TYPE_2D).format(vk_format)
    .extent(vk::Extent3D { width, height, depth: 1 })
    .samples(vk::SampleCountFlags::TYPE_1).mip_levels(1).array_layers(1)
    .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
    .usage(vk_usage)
    .initial_layout(vk::ImageLayout::UNDEFINED)
    .push_next(&mut modifier_list)
    .push_next(&mut external_memory_image_create_info);
let image = unsafe { self.device.create_image(&image_create_info, None) }?;

// which modifier did the driver pick?
let mut image_modifier_properties = vk::ImageDrmFormatModifierPropertiesEXT::default();
unsafe { self.extension_fns.ext_image_format_modifier.get_image_drm_format_modifier_properties(image, &mut image_modifier_properties) }?;
let format = DrmFormat { code: fourcc, modifier: DrmModifier::from(image_modifier_properties.drm_format_modifier) };
let format_plane_count = /* FormatEntry for that (fourcc, modifier) */ .modifier_properties.drm_format_modifier_plane_count;

let memory_reqs = unsafe { self.device.get_image_memory_requirements(image) };
// TODO: Memory type index          <-- smithay leaves memory_type_index = 0 (!)
let mut export_memory_allocate_info = vk::ExportMemoryAllocateInfo::default()
    .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
let alloc_create_info = vk::MemoryAllocateInfo::default()
    .allocation_size(memory_reqs.size)
    .push_next(&mut export_memory_allocate_info);
memory = self.device.allocate_memory(&alloc_create_info, None)?;
self.device.bind_image_memory(image, memory, 0)?;
```
Known limitations you must not copy: memory type index is hard-coded 0 (no `memory_type_bits` scan), no `MemoryDedicatedAllocateInfo`, `if self.remaining_allocations == 0 { todo!() }` panics (`:675-677`), no queue-family-foreign layout handling (the allocator never touches the image contents so it does not need it).

Dmabuf export `VulkanImage::export` (`:431-481`), verbatim essentials:
```rust
let create_info = vk::MemoryGetFdInfoKHR::default()
    .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT)
    .memory(self.inner.memory);                    // VUID-VkMemoryGetFdInfoKHR-handleType-00671: allocated with DMA_BUF_EXT
let fd = unsafe { self.khr_external_memory_fd.get_memory_fd(&create_info) }?;   // -> i32, a NEW fd owned by caller
let fd = unsafe { OwnedFd::from_raw_fd(fd) };
let mut builder = Dmabuf::builder(self.size(), self.format().code, self.format().modifier, DmabufFlags::empty());
for idx in 0..self.format_plane_count {
    let aspect_mask = match idx { 0 => vk::ImageAspectFlags::MEMORY_PLANE_0_EXT, 1 => MEMORY_PLANE_1_EXT, 2 => MEMORY_PLANE_2_EXT, 3 => MEMORY_PLANE_3_EXT, _ => unreachable!() };
    let subresource = vk::ImageSubresource::default().aspect_mask(aspect_mask);   // VUID-vkGetImageSubresourceLayout-image-02270: DRM tiling
    let layout = unsafe { device.get_image_subresource_layout(self.inner.image, subresource) };
    builder.add_plane(fd.try_clone().or(Err(ExportError::Failed))?, idx, layout.offset as u32, layout.row_pitch as u32);
}
if let Some(node) = self.node { builder.set_node(node); }
Ok(builder.build().unwrap())
```
i.e. one `vkGetMemoryFdKHR` per image, `dup()` per plane (`OwnedFd::try_clone`), plane offset/pitch from `vkGetImageSubresourceLayout` with `MEMORY_PLANE_i_EXT` aspects (memory planes ≠ format planes; for RGB formats with LINEAR or NVIDIA block-linear modifiers the plane count is 1).

### 5.6 `allocator::vulkan::format` — the fourcc ⇄ `vk::Format` table (`S/src/backend/allocator/vulkan/format.rs`), copied verbatim (`:60-83`)

```rust
// FIXME: SRGB format is not always correct.
//
// Vulkan classifies formats by both channel sizes and colorspace. FourCC format codes do not classify formats
// based on colorspace.
//
// To implement this correctly, it is likely that parsing vulkan.xml and classifying families of colorspaces
// would be needed since there are a lot of formats.
//
// Many of these conversions come from wsi_common_wayland.c in Mesa
vk_format_table! {
    Argb8888 => B8G8R8A8_SRGB,
    Xrgb8888 => B8G8R8A8_SRGB,

    Abgr8888 => R8G8B8A8_SRGB,
    Xbgr8888 => R8G8B8A8_SRGB,

    // PACK32 formats are equivalent to u32 instead of [u8; 4] and thus depend their layout depends the host
    // endian.
    #[cfg(target_endian = "little")]
    Rgba8888 => A8B8G8R8_SRGB_PACK32,
    #[cfg(target_endian = "little")]
    Rgbx8888 => A8B8G8R8_SRGB_PACK32,

    #[cfg(target_endian = "little")]
    Argb2101010 => A2R10G10B10_UNORM_PACK32,
    #[cfg(target_endian = "little")]
    Xrgb2101010 => A2R10G10B10_UNORM_PACK32,

    #[cfg(target_endian = "little")]
    Abgr2101010 => A2B10G10R10_UNORM_PACK32,
    #[cfg(target_endian = "little")]
    Xbgr2101010 => A2B10G10R10_UNORM_PACK32,
}
```
Generated API (`:26`, `:41`):
```rust
pub const fn get_vk_format(fourcc: Fourcc) -> Option<ash::vk::Format>;   // None for anything not in the table
pub const fn known_formats() -> &'static [Fourcc];                       // the 10 fourccs above
```
Observations (verified against ash enums `ASH/src/vk/enums.rs:701-761` and drm_fourcc.h bit layouts):
- The table is **tiny**: no 16-bit-float, no 4444/1555/565, no 24-bit, no YUV. `get_vk_format(Fourcc::Abgr16161616f) == None`, so `VulkanAllocator` cannot allocate FP16 buffers. Skarn needs its own table (see §7c).
- 8-bit formats are mapped to `_SRGB` variants (with the FIXME). See §7c for why skarn should use `_UNORM`.
- **Suspected bug**: `Rgba8888 => A8B8G8R8_SRGB_PACK32` under `cfg(target_endian = "little")`. `VK_FORMAT_A8B8G8R8_*_PACK32` is a packed u32 with R in bits 0..7 → on little-endian the byte order in memory is R,G,B,A, which is `DRM_FORMAT_ABGR8888` (`[31:0] A:B:G:R little endian`), *not* `DRM_FORMAT_RGBA8888` (`[31:0] R:G:B:A`, memory A,B,G,R). The cfg is inverted; do not advertise RGBA8888/RGBX8888 through this mapping.

---

## 6. ash 0.38 reference for the pieces used below (all verified in `ASH/`)

Extension name constants: `ash::ext::image_drm_format_modifier::NAME`, `ash::ext::external_memory_dma_buf::NAME`, `ash::ext::physical_device_drm::NAME`, `ash::ext::queue_family_foreign::NAME`, `ash::khr::external_memory_fd::NAME`, `ash::khr::external_semaphore_fd::NAME`, `ash::khr::external_fence_fd::NAME`, `ash::khr::image_format_list::NAME`, `ash::ext::_4444_formats::NAME` (`ASH/src/extensions_generated.rs`, each `pub mod x { pub use crate::vk::..._NAME as NAME; }`).

Extension function wrappers (construct with `Device::new(&ash_instance, &ash_device)`):
```rust
// ASH/src/extensions/ext/image_drm_format_modifier.rs:9
impl ext::image_drm_format_modifier::Device { pub unsafe fn get_image_drm_format_modifier_properties(&self, image: vk::Image, properties: &mut vk::ImageDrmFormatModifierPropertiesEXT<'_>) -> VkResult<()>; }
// ASH/src/extensions/khr/external_memory_fd.rs:10,18
impl khr::external_memory_fd::Device {
    pub unsafe fn get_memory_fd(&self, get_fd_info: &vk::MemoryGetFdInfoKHR<'_>) -> VkResult<i32>;
    pub unsafe fn get_memory_fd_properties(&self, handle_type: vk::ExternalMemoryHandleTypeFlags, fd: i32, memory_fd_properties: &mut vk::MemoryFdPropertiesKHR<'_>) -> VkResult<()>;
}
// ASH/src/extensions/khr/external_semaphore_fd.rs:10,19
impl khr::external_semaphore_fd::Device {
    pub unsafe fn import_semaphore_fd(&self, import_info: &vk::ImportSemaphoreFdInfoKHR<'_>) -> VkResult<()>;
    pub unsafe fn get_semaphore_fd(&self, get_info: &vk::SemaphoreGetFdInfoKHR<'_>) -> VkResult<i32>;
}
// ASH/src/extensions/khr/external_fence_fd.rs:10,19
impl khr::external_fence_fd::Device {
    pub unsafe fn import_fence_fd(&self, import_info: &vk::ImportFenceFdInfoKHR<'_>) -> VkResult<()>;
    pub unsafe fn get_fence_fd(&self, get_info: &vk::FenceGetFdInfoKHR<'_>) -> VkResult<i32>;
}
```
Core functions: `Instance::get_physical_device_image_format_properties2(phd, &PhysicalDeviceImageFormatInfo2, &mut ImageFormatProperties2) -> VkResult<()>` (`ASH/src/instance.rs:182`), `get_physical_device_format_properties2` (`:171`), `get_physical_device_properties2` (`:161`), `get_physical_device_memory_properties(phd) -> PhysicalDeviceMemoryProperties` (`:442`); `Device::create_image(&ImageCreateInfo, None) -> VkResult<vk::Image>` (`ASH/src/device.rs:2590`), `get_image_subresource_layout(image, ImageSubresource) -> SubresourceLayout` (`:2607`), `get_image_memory_requirements(image) -> MemoryRequirements` (`:2624`), `get_image_memory_requirements2(&ImageMemoryRequirementsInfo2, &mut MemoryRequirements2)` (`:821`), `allocate_memory(&MemoryAllocateInfo, None) -> VkResult<DeviceMemory>` (`:2651`), `bind_image_memory(image, memory, offset) -> VkResult<()>` (`:2714`), `bind_image_memory2(&[BindImageMemoryInfo]) -> VkResult<()>` (`:759`), `cmd_pipeline_barrier2(cb, &DependencyInfo)` (`:142`).

Struct fields (`ASH/src/vk/definitions.rs`, all have `::default()` and chained builder setters named after the field; `push_next` is available on the *parent* structs):
- `ImageDrmFormatModifierExplicitCreateInfoEXT<'a> { drm_format_modifier: u64, drm_format_modifier_plane_count: u32, p_plane_layouts: *const SubresourceLayout }` (`:26743`); builder `.drm_format_modifier(u64).plane_layouts(&[SubresourceLayout])`.
- `ImageDrmFormatModifierListCreateInfoEXT<'a> { drm_format_modifier_count, p_drm_format_modifiers: *const u64 }` (`:26704`); `.drm_format_modifiers(&[u64])`.
- `SubresourceLayout { offset: DeviceSize, size: DeviceSize, row_pitch: DeviceSize, array_pitch: DeviceSize, depth_pitch: DeviceSize }` (`:2753`, plain struct, no pNext).
- `ExternalMemoryImageCreateInfo<'a> { handle_types: ExternalMemoryHandleTypeFlags }` (`:12072`).
- `ExportMemoryAllocateInfo<'a> { handle_types }` (`:12142`).
- `ImportMemoryFdInfoKHR<'a> { handle_type: ExternalMemoryHandleTypeFlags, fd: c_int }` (`:12467`).
- `MemoryFdPropertiesKHR<'a> { memory_type_bits: u32 }` (`:12509`).
- `MemoryGetFdInfoKHR<'a> { memory: DeviceMemory, handle_type }` (`:12543`).
- `MemoryDedicatedAllocateInfo<'a> { image: Image, buffer: Buffer }` (`:16662`); `MemoryDedicatedRequirements<'a> { prefers_dedicated_allocation: Bool32, requires_dedicated_allocation: Bool32 }` (`:16620`).
- `PhysicalDeviceExternalImageFormatInfo<'a> { handle_type }` (`:11833`); `ExternalImageFormatProperties<'a> { external_memory_properties: ExternalMemoryProperties }` (`:11868`); `ExternalMemoryProperties { external_memory_features: ExternalMemoryFeatureFlags, export_from_imported_handle_types, compatible_handle_types }` (`:11797`).
- `PhysicalDeviceImageDrmFormatModifierInfoEXT<'a> { drm_format_modifier: u64, sharing_mode: SharingMode, queue_family_index_count, p_queue_family_indices }` (`:26648`).
- `PhysicalDeviceImageFormatInfo2<'a> { format, ty: ImageType, tiling, usage, flags }` (`:11227`); `ImageFormatProperties2<'a> { image_format_properties: ImageFormatProperties }` (`:11175`).
- `ImageDrmFormatModifierPropertiesEXT<'a> { drm_format_modifier: u64 }` (`:26789`).
- `DrmFormatModifierPropertiesListEXT<'a> { drm_format_modifier_count, p_drm_format_modifier_properties: *mut DrmFormatModifierPropertiesEXT }` (`:26577`); 2-variant with `FormatFeatureFlags2` at `:47209/:47250`.
- `PhysicalDeviceDrmPropertiesEXT<'a> { has_primary: Bool32, has_render: Bool32, primary_major: i64, primary_minor: i64, render_major: i64, render_minor: i64 }` (`:45813`).
- `ImagePlaneMemoryRequirementsInfo<'a> { plane_aspect }` (`:16992`), `BindImagePlaneMemoryInfo<'a> { plane_aspect }` (`:16957`), `BindImageMemoryInfo<'a> { image, memory, memory_offset }` (`:14167`) — only for `DISJOINT` multi-fd imports.
- `ImageMemoryBarrier2<'a> { src_stage_mask: PipelineStageFlags2, src_access_mask: AccessFlags2, dst_stage_mask, dst_access_mask, old_layout, new_layout, src_queue_family_index: u32, dst_queue_family_index: u32, image, subresource_range }` (`:38016`).
- `ImportSemaphoreFdInfoKHR<'a> { semaphore, flags: SemaphoreImportFlags, handle_type: ExternalSemaphoreHandleTypeFlags, fd: c_int }` (`:13001`); `SemaphoreGetFdInfoKHR<'a> { semaphore, handle_type }` (`:13056`); `ExportSemaphoreCreateInfo<'a> { handle_types }` (`:12766`); fence equivalents at `:13472/:13527/:13285`.

Constants: `vk::QUEUE_FAMILY_IGNORED = !0`, `vk::QUEUE_FAMILY_EXTERNAL = !1`, `vk::QUEUE_FAMILY_FOREIGN_EXT = !2` (`ASH/src/vk/constants.rs:18-20`); `vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT = 0x200` (`ASH/src/vk/extensions.rs:923`); `vk::ImageAspectFlags::MEMORY_PLANE_{0,1,2,3}_EXT = 0x80,0x100,0x200,0x400` (`:1353-1356`); `vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT = 1000158000` (`:1360`); `vk::ImageCreateFlags::DISJOINT = 0x200` (`ASH/src/vk/bitflags.rs:1495`); `vk::ExternalMemoryFeatureFlags::{DEDICATED_ONLY=1, EXPORTABLE=2, IMPORTABLE=4}` (`:712-714`).

---

## 7. Recipes for skarn (ash 0.38)

Device extensions to enable in skarn's own `VkDevice` (all present on NVIDIA 610.57): `VK_EXT_image_drm_format_modifier`, `VK_EXT_external_memory_dma_buf`, `VK_KHR_external_memory_fd`, `VK_EXT_queue_family_foreign`, `VK_KHR_external_semaphore_fd`, `VK_KHR_external_fence_fd` (+ `VK_EXT_physical_device_drm` is a *device* extension you only need to *check*, not enable — smithay reads its properties without enabling it). `VK_KHR_image_format_list`, `VK_KHR_external_memory/semaphore/fence`, synchronization2, dynamic rendering, timeline semaphores are core in 1.2/1.3.

### 7a. IMPORT a client/GBM `Dmabuf` into a `VkImage`

Assumptions: single memory plane RGB formats (Argb8888/Xrgb8888/Abgr8888/Xbgr8888/Argb2101010/Abgr2101010/Abgr16161616f) — all have `drm_format_modifier_plane_count == 1` for LINEAR and NVIDIA block-linear modifiers. `Modifier::Invalid` (implicit modifier) cannot be expressed with `VK_EXT_image_drm_format_modifier` — reject those buffers (don't list `Invalid` in your dmabuf feedback / `dmabuf_formats()`; then clients never send it).

```rust
use std::os::fd::{AsRawFd, BorrowedFd, IntoRawFd};
use ash::{khr, vk};
use smithay::backend::allocator::{dmabuf::Dmabuf, format::has_alpha, Buffer, Fourcc, Modifier};

pub struct ImportedImage { pub image: vk::Image, pub memory: vk::DeviceMemory, pub view: vk::ImageView, pub format: vk::Format, pub has_alpha: bool }

/// Step 0: once per (format, modifier, usage): support + plane count (cache the result)
pub unsafe fn query_import_support(
    instance: &ash::Instance, phd: vk::PhysicalDevice,
    vk_format: vk::Format, modifier: u64, usage: vk::ImageUsageFlags,
) -> Option<vk::ImageFormatProperties> {
    let mut mod_info = vk::PhysicalDeviceImageDrmFormatModifierInfoEXT::default()
        .drm_format_modifier(modifier)
        .sharing_mode(vk::SharingMode::EXCLUSIVE);
    let mut ext_info = vk::PhysicalDeviceExternalImageFormatInfo::default()
        .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
    let info = vk::PhysicalDeviceImageFormatInfo2::default()
        .format(vk_format).ty(vk::ImageType::TYPE_2D)
        .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
        .usage(usage).flags(vk::ImageCreateFlags::empty())
        .push_next(&mut mod_info)
        .push_next(&mut ext_info);
    let mut ext_props = vk::ExternalImageFormatProperties::default();
    let mut props = vk::ImageFormatProperties2::default().push_next(&mut ext_props);
    match instance.get_physical_device_image_format_properties2(phd, &info, &mut props) {
        Ok(()) => {}
        Err(vk::Result::ERROR_FORMAT_NOT_SUPPORTED) => return None,
        Err(e) => { tracing::warn!(?e); return None; }
    }
    let feats = ext_props.external_memory_properties.external_memory_features;
    if !feats.contains(vk::ExternalMemoryFeatureFlags::IMPORTABLE) { return None; }
    Some(props.image_format_properties)   // check max_extent >= buffer size, sample_counts has TYPE_1
}

/// modifier plane count for the fourcc/modifier (smithay: PhysicalDevice::get_format_modifier_properties)
pub fn modifier_plane_count(phd: &smithay::backend::vulkan::PhysicalDevice, vk_format: vk::Format, modifier: u64) -> Option<u32> {
    phd.get_format_modifier_properties(vk_format).ok()?.into_iter()
        .find(|p| p.drm_format_modifier == modifier)
        .map(|p| p.drm_format_modifier_plane_count)
}

/// Step 1..4: import
pub unsafe fn import_dmabuf(
    device: &ash::Device,
    ext_mem_fd: &khr::external_memory_fd::Device,
    mem_props: &vk::PhysicalDeviceMemoryProperties,
    queue_family: u32,
    dmabuf: &Dmabuf,
    vk_format: vk::Format,
    usage: vk::ImageUsageFlags,          // SAMPLED for textures; COLOR_ATTACHMENT for GBM scanout buffers
) -> Result<ImportedImage, vk::Result> {
    let modifier: u64 = dmabuf.format().modifier.into();
    assert!(dmabuf.format().modifier != Modifier::Invalid, "implicit modifiers cannot be imported into Vulkan");
    let n = dmabuf.num_planes();
    assert!(n >= 1 && n <= 4);

    // VUID-VkImageDrmFormatModifierExplicitCreateInfoEXT-size-02267: size must be 0;
    // arrayPitch/depthPitch ignored for 2D non-array images (set 0).
    let layouts: Vec<vk::SubresourceLayout> = dmabuf.offsets().zip(dmabuf.strides())
        .map(|(off, stride)| vk::SubresourceLayout { offset: off as u64, size: 0, row_pitch: stride as u64, array_pitch: 0, depth_pitch: 0 })
        .collect();
    // drm_format_modifier_plane_count MUST equal the driver's plane count for (format, modifier)
    // (VUID-...-drmFormatModifierPlaneCount-02265). For the RGB formats above it is 1.
    let mut explicit = vk::ImageDrmFormatModifierExplicitCreateInfoEXT::default()
        .drm_format_modifier(modifier)
        .plane_layouts(&layouts);
    let mut ext_img = vk::ExternalMemoryImageCreateInfo::default()
        .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);

    // Multiple planes backed by *different* fds => DISJOINT image + per-plane bind (not needed for RGB).
    let fds: Vec<BorrowedFd<'_>> = dmabuf.handles().collect();
    let disjoint = n > 1 && !fds.iter().all(|f| same_file(f, &fds[0])); // compare via fstat st_ino, or just `fd == fds[0]` if exporter dup()s
    let flags = if disjoint { vk::ImageCreateFlags::DISJOINT } else { vk::ImageCreateFlags::empty() };

    let create = vk::ImageCreateInfo::default()
        .flags(flags)
        .image_type(vk::ImageType::TYPE_2D)
        .format(vk_format)
        .extent(vk::Extent3D { width: dmabuf.width(), height: dmabuf.height(), depth: 1 })
        .mip_levels(1).array_layers(1)
        .samples(vk::SampleCountFlags::TYPE_1)
        .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
        .usage(usage)
        .sharing_mode(vk::SharingMode::EXCLUSIVE)
        .initial_layout(vk::ImageLayout::UNDEFINED)
        .push_next(&mut explicit)
        .push_next(&mut ext_img);
    let image = device.create_image(&create, None)?;

    // Memory requirements (+ dedicated requirements). Plane 0 is enough for non-disjoint images.
    let mut dedicated_req = vk::MemoryDedicatedRequirements::default();
    let mut reqs2 = vk::MemoryRequirements2::default().push_next(&mut dedicated_req);
    device.get_image_memory_requirements2(&vk::ImageMemoryRequirementsInfo2::default().image(image), &mut reqs2);
    let reqs = reqs2.memory_requirements;

    // The fd the importer gets is CONSUMED by Vulkan on success: dup() it first.
    // dmabuf.handles() gives BorrowedFd; Dmabuf keeps its own copy alive for as long as the Dmabuf lives.
    let owned = fds[0].try_clone_to_owned().map_err(|_| vk::Result::ERROR_OUT_OF_HOST_MEMORY)?;

    let mut fd_props = vk::MemoryFdPropertiesKHR::default();
    ext_mem_fd.get_memory_fd_properties(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT, owned.as_raw_fd(), &mut fd_props)?;

    let type_bits = reqs.memory_type_bits & fd_props.memory_type_bits;
    let memory_type_index = (0..mem_props.memory_type_count)
        .find(|i| type_bits & (1 << i) != 0 && mem_props.memory_types[*i as usize].property_flags.contains(vk::MemoryPropertyFlags::DEVICE_LOCAL))
        .or_else(|| (0..mem_props.memory_type_count).find(|i| type_bits & (1 << i) != 0))
        .ok_or(vk::Result::ERROR_FORMAT_NOT_SUPPORTED)?;

    let raw_fd = owned.into_raw_fd();       // ownership goes to Vulkan on success
    let mut import = vk::ImportMemoryFdInfoKHR::default()
        .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT)
        .fd(raw_fd);
    let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image);   // always use dedicated for dma-buf imports
    let alloc = vk::MemoryAllocateInfo::default()
        .allocation_size(reqs.size)          // must equal VkMemoryRequirements::size for dedicated; must be <= lseek(fd, SEEK_END)
        .memory_type_index(memory_type_index)
        .push_next(&mut import)
        .push_next(&mut dedicated);
    let memory = match device.allocate_memory(&alloc, None) {
        Ok(m) => m,
        Err(e) => { drop(std::os::fd::OwnedFd::from_raw_fd(raw_fd)); device.destroy_image(image, None); return Err(e); } // failure: we still own the fd
    };
    if disjoint {
        // one allocation per plane fd, then bind_image_memory2 with BindImagePlaneMemoryInfo{ MEMORY_PLANE_i_EXT } pushed onto each BindImageMemoryInfo
        unimplemented!()
    } else {
        device.bind_image_memory(image, memory, 0)?;
    }

    // View. X-formats: force alpha = 1 via swizzle (smithay: has_alpha()).
    let alpha = has_alpha(dmabuf.format().code);
    let view = device.create_image_view(&vk::ImageViewCreateInfo::default()
        .image(image).view_type(vk::ImageViewType::TYPE_2D).format(vk_format)
        .components(vk::ComponentMapping { r: vk::ComponentSwizzle::IDENTITY, g: vk::ComponentSwizzle::IDENTITY, b: vk::ComponentSwizzle::IDENTITY,
                                           a: if alpha { vk::ComponentSwizzle::IDENTITY } else { vk::ComponentSwizzle::ONE } })
        .subresource_range(vk::ImageSubresourceRange { aspect_mask: vk::ImageAspectFlags::COLOR, base_mip_level: 0, level_count: 1, base_array_layer: 0, layer_count: 1 }), None)?;
    let _ = queue_family;
    Ok(ImportedImage { image, memory, view, format: vk_format, has_alpha: alpha })
}
```
Queue-family ownership / layout (per `VK_EXT_queue_family_foreign` + `VK_EXT_external_memory_dma_buf`): the external producer is the *foreign* queue family. Before sampling each frame, **acquire**: `old_layout = UNDEFINED` (contents are preserved for DRM-modifier images; UNDEFINED merely means "don't care about previous layout") or `GENERAL`, `new_layout = SHADER_READ_ONLY_OPTIMAL`, `src_queue_family_index = vk::QUEUE_FAMILY_FOREIGN_EXT`, `dst_queue_family_index = queue_family`, `src_stage = NONE / src_access = NONE`, `dst_stage = FRAGMENT_SHADER, dst_access = SHADER_SAMPLED_READ`. After the last use, **release**: `SHADER_READ_ONLY_OPTIMAL -> GENERAL`, `src = queue_family`, `dst = QUEUE_FAMILY_FOREIGN_EXT`. Same for rendered scanout images: acquire `UNDEFINED -> COLOR_ATTACHMENT_OPTIMAL` from FOREIGN, release `-> GENERAL` to FOREIGN before the DRM commit (`ImageMemoryBarrier2` fields at `ASH/src/vk/definitions.rs:38016`, submitted via `cmd_pipeline_barrier2`). Keep the `Dmabuf` (or its `WeakDmabuf` + upgrade check) alive with the `VkImage`; cache by `dmabuf.weak()` like gles does (`S/src/backend/renderer/gles/mod.rs:1204`). `y_inverted()` must be honoured when computing texcoords (gles stores `y_inverted: buffer.y_inverted()` on the texture, `:1198`).

Implicit sync: wait for the client's writes via `Dmabuf::generate_blocker(Interest::READ)` (compositor-side blocker, `dmabuf.rs:286`) or rely on the kernel when the buffer is only scanned out; explicit sync via `wp_linux_drm_syncobj` gives a `DrmSyncPoint::export_sync_file() -> OwnedFd` (`S/src/wayland/drm_syncobj/sync_point.rs:154`) which you import into a binary `VkSemaphore` with `ImportSemaphoreFdInfoKHR { handle_type: SYNC_FD, flags: TEMPORARY, fd }` and wait on at submit.

### 7b. EXPORT (what `VulkanAllocator` does — see §5.5) in your own device
Same as `create_image` + `export` above but fix the gaps: pick `memory_type_index` from `get_image_memory_requirements2().memory_type_bits` (DEVICE_LOCAL), add `MemoryDedicatedAllocateInfo { image }` (NVIDIA reports `DEDICATED_ONLY` for dma-buf export on many formats — check `external_memory_features` via §7a's query with `PhysicalDeviceExternalImageFormatInfo`), keep `ExportMemoryAllocateInfo { DMA_BUF_EXT }`, then `get_memory_fd(MemoryGetFdInfoKHR{memory, DMA_BUF_EXT})`, `OwnedFd::from_raw_fd`, and per plane `get_image_subresource_layout(image, ImageSubresource{ aspect_mask: MEMORY_PLANE_i_EXT })` → `DmabufBuilder::add_plane(fd.try_clone()?, i, layout.offset as u32, layout.row_pitch as u32)`; `builder.set_node(render_node)`; `builder.build().unwrap()`. Read back the chosen modifier with `get_image_drm_format_modifier_properties` when you passed a *list*. For skarn's plan (GBM scanout buffers) the export side is `GbmBuffer: AsDmabuf` (`S/src/backend/allocator/gbm.rs:275-301`, `gbm_bo_get_fd_for_plane` + `offset(idx)` + `stride_for_plane(idx)` + `set_node(device_node)`), and the reverse `Dmabuf::import_to(&self, gbm: &GbmDevice<A>, usage: GbmBufferFlags) -> io::Result<GbmBuffer>` (`gbm.rs:349`) is what `framebuffer_from_dmabuf(drm, gbm, dmabuf, use_opaque, allow_legacy)` (`S/src/backend/drm/gbm.rs:141`) uses to put client dmabufs on planes.

### 7c. fourcc → `vk::Format` for skarn (LE host), with swizzle notes

DRM fourccs are defined as little-endian packed words; Vulkan non-`PACK` formats are byte-ordered, `PACK32` formats are host-endian u32. On x86-64:

| Fourcc | memory byte order | `vk::Format` | notes |
|---|---|---|---|
| `Argb8888` | B,G,R,A | `B8G8R8A8_UNORM` | identity swizzle |
| `Xrgb8888` | B,G,R,x | `B8G8R8A8_UNORM` | view swizzle `a = ONE`; `has_alpha()==false` |
| `Abgr8888` | R,G,B,A | `R8G8B8A8_UNORM` (≡ `A8B8G8R8_UNORM_PACK32` on LE) | identity |
| `Xbgr8888` | R,G,B,x | `R8G8B8A8_UNORM` | `a = ONE` |
| `Argb2101010` | u32 A:R:G:B 2:10:10:10 | `A2R10G10B10_UNORM_PACK32` | identity (matches smithay) |
| `Xrgb2101010` | u32 x:R:G:B | `A2R10G10B10_UNORM_PACK32` | `a = ONE` |
| `Abgr2101010` | u32 A:B:G:R | `A2B10G10R10_UNORM_PACK32` | identity (matches smithay) |
| `Xbgr2101010` | u32 x:B:G:R | `A2B10G10R10_UNORM_PACK32` | `a = ONE` |
| `Abgr16161616f` | R,G,B,A halfs | `R16G16B16A16_SFLOAT` | identity (gles maps it to `RGBA16F/HALF_FLOAT`, `S/src/backend/renderer/gles/format.rs:23`); **absent from smithay's vulkan table** |
| `Xbgr16161616f` | R,G,B,x halfs | `R16G16B16A16_SFLOAT` | `a = ONE` |
| `Argb16161616f` | B,G,R,A halfs | none (no `B16G16R16A16` in Vulkan) | sample-only via view swizzle r↔b on `R16G16B16A16_SFLOAT`; cannot be a render target without shader-side swizzle |
| `Rgba8888`/`Rgbx8888` | A,B,G,R | none on LE | smithay's `A8B8G8R8_SRGB_PACK32` mapping is wrong on LE (§5.6); don't advertise |
| `Bgra8888` | A,R,G,B | none on LE | don't advertise |

Format-support caveat: `A2R10G10B10_UNORM_PACK32` is optional for sampling/attachment on many drivers; `A2B10G10R10_UNORM_PACK32` is mandatory. Always filter through `get_format_modifier_properties` (`drm_format_modifier_tiling_features` must contain `SAMPLED_IMAGE` for textures / `COLOR_ATTACHMENT` for render targets) and §7a's `get_physical_device_image_format_properties2`.

UNORM vs SRGB: smithay's allocator table uses `_SRGB` (with a FIXME) but that only matters for how *shaders* interpret texels. Smithay's gles renderer uses non-sRGB `RGBA8`/`BGRA_EXT` internal formats (`S/src/backend/renderer/gles/format.rs:20-21`) and blends in the encoded space — i.e. the classic Wayland compositor model where compositing is a bit-exact pass-through of client pixels. Skarn should use `_UNORM` views for both sampling and color attachments so that a full-screen opaque client's pixels survive unchanged (and so the choice is identical to what KMS scans out). If you later want linear-light blending you can create `_SRGB` views of the same `VkImage` by adding `MUTABLE_FORMAT` + `VkImageFormatListCreateInfo`.

Premultiplied alpha: Vulkan formats carry **no** premultiplication semantics; they're just numbers. Wayland buffers (wl_shm and linux-dmabuf alike) are **premultiplied** by convention, and smithay's whole renderer stack assumes it: `Color32F` is documented as "A four-component color representing pre-multiplied RGBA color values" (`S/src/backend/renderer/color.rs:3-5`), gles sets `BlendFunc(ONE, ONE_MINUS_SRC_ALPHA)` (`S/src/backend/renderer/gles/mod.rs:2062`), and its texture shader multiplies the *whole* premultiplied vec4 by the element alpha (`S/src/backend/renderer/gles/shaders/implicit/texture.frag:26-30`):
```glsl
#if defined(NO_ALPHA)
    color = vec4(color.rgb, 1.0) * alpha;
#else
    color = color * alpha;
#endif
```
So skarn's pipeline blend state must be `src_color = ONE, dst_color = ONE_MINUS_SRC_ALPHA, src_alpha = ONE, dst_alpha = ONE_MINUS_SRC_ALPHA`, `op = ADD`, and `Frame::clear`/solid colors are already premultiplied `Color32F`s. When `has_alpha()` is false, use the `a = ONE` view swizzle (equivalent to the `NO_ALPHA` define); do not multiply rgb by an undefined X channel.

---

## 8. Sync types you will touch (`S/src/backend/renderer/sync/mod.rs`, `S/src/wayland/drm_syncobj/sync_point.rs`)

```rust
pub struct Interrupted;                                                              // sync/mod.rs:14
pub trait Fence: std::fmt::Debug + Send + Sync + Downcast {                          // :24
    fn is_signaled(&self) -> bool;
    fn wait(&self) -> Result<(), Interrupted>;
    fn is_exportable(&self) -> bool;          // can export as native fence fd (sync file)
    fn export(&self) -> Option<OwnedFd>;      // sync_file fd
}
#[must_use] #[derive(Debug, Clone)] pub struct SyncPoint { fence: Option<Arc<dyn Fence>> }  // :43
impl SyncPoint { pub fn signaled() -> Self; pub fn contains_fence(&self) -> bool; pub fn get<F: Fence + 'static>(&self) -> Option<&F>; pub fn is_reached(&self) -> bool; pub fn wait(&self) -> Result<(), Interrupted>; pub fn is_exportable(&self) -> bool; pub fn export(&self) -> Option<OwnedFd>; } // :55-106
impl<T: Fence + 'static> From<T> for SyncPoint                                       // :109
```
Skarn's renderer returns a `SyncPoint` from `Frame::finish(self) -> Result<sync::SyncPoint, Self::Error>` (`S/src/backend/renderer/mod.rs:358`); implement `Fence` on a wrapper around a `vk::Fence`/timeline value whose `export()` does `khr::external_fence_fd::Device::get_fence_fd(FenceGetFdInfoKHR { fence, handle_type: SYNC_FD })` (fence must be created with `ExportFenceCreateInfo { handle_types: SYNC_FD }`), or `get_semaphore_fd` on a binary semaphore with `SYNC_FD`. `DrmCompositor` calls `sync.export().map(Arc::new)` to obtain the IN_FENCE_FD for the atomic commit (`S/src/backend/drm/compositor/mod.rs:769-775`) but only when `supports_fencing` is true, which requires: non-legacy surface, `DriverCapability::SyncObj != 0`, the plane has an `IN_FENCE_FD` property, and **not** (`is_nvidia && nvidia_drm_version() < (560, 35, 3)`) — comment: "`IN_FENCE_FD` makes commit fail on Nvidia driver, https://github.com/NVIDIA/open-gpu-kernel-modules/issues/622" (`compositor/mod.rs:1181-1204`). On 610.57 fencing is enabled, so make `is_exportable()` return true and export real sync files; otherwise the compositor falls back to `SyncPoint::wait()`.

`DrmSyncPoint` (`sync_point.rs:110`) implements `Fence` (`:190-210`): `export_sync_file()` creates a temporary binary syncobj, `syncobj_timeline_transfer`, `syncobj_to_fd(.., true)`. `DrmSyncPoint::signal()` (`:135`) is what you call for release points after your GPU work completes — from a Vulkan side you would `get_fence_fd`/`get_semaphore_fd` (SYNC_FD) and import it into the release timeline via `drmSyncobjImportSyncFile`-style ioctls (smithay 0.7 has no helper for that direction; `DrmSyncPoint::signal` signals immediately on the CPU).

---

## 9. Renderer-side trait your Vulkan renderer must implement for dmabufs (`S/src/backend/renderer/mod.rs`)

```rust
pub trait ImportDma: Renderer {                                                          // :616
    fn dmabuf_formats(&self) -> FormatSet { FormatSet::default() }                       // default: empty!
    fn has_dmabuf_format(&self, format: Format) -> bool { self.dmabuf_formats().contains(&format) }
    fn import_dmabuf(&mut self, dmabuf: &Dmabuf, damage: Option<&[Rectangle<i32, BufferCoord>]>) -> Result<Self::TextureId, Self::Error>;  // required
}
#[cfg(feature = "wayland_frontend")]
pub trait ImportDmaWl: ImportDma {                                                       // :591
    fn import_dma_buffer(&mut self, buffer: &wl_buffer::WlBuffer, _surface: Option<&SurfaceData>, damage: &[Rectangle<i32, BufferCoord>]) -> Result<Self::TextureId, Self::Error> { /* get_dmabuf(buffer) then import_dmabuf(dmabuf, Some(damage)) */ }
}
```
gles reference (`S/src/backend/renderer/gles/mod.rs:1166-1218`): checks cache by `WeakDmabuf`, imports, records `has_alpha(buffer.format().code)`, `y_inverted: buffer.y_inverted()`, `size: buffer.size()`, inserts `self.dmabuf_cache.insert(buffer.weak(), texture.clone())`; `dmabuf_formats()` returns the EGL texture format set. Skarn: build the `FormatSet` from `get_format_modifier_properties()` results for each supported fourcc, filtered by §7a.

---

## 10. Gotchas checklist
- `Instance::new` caps at the loader's max ∧ requested; with ash 0.38 there is no 1.4 constant; use `Version::VERSION_1_3` (all extensions you need are ≤1.3 core or EXT/KHR).
- `Instance` enables validation only in debug builds and you cannot disable the INFO/VERBOSE debug-utils spam except by filtering the `backend_vulkan_debug` tracing span.
- `PhysicalDevice::enumerate` drops devices whose min(api, instance) < 1.1.
- `primary_node()/render_node()` return `Ok(None)` when `has_primary/has_render == FALSE` and `Err(UnsupportedProperty)` without `VK_EXT_physical_device_drm`.
- `DrmNode` equality includes `NodeType`; convert with `node.node_with_type(NodeType::Render)` before comparing to `render_node()`.
- `Dmabuf` holds one `OwnedFd` per plane; `handles()` yields `BorrowedFd`s — always `try_clone_to_owned()` before handing an fd to `vkAllocateMemory` (Vulkan consumes it on success; on failure you must close it yourself).
- `ImageDrmFormatModifierExplicitCreateInfoEXT.drm_format_modifier_plane_count` must equal the driver's memory-plane count for that modifier, and `SubresourceLayout.size` must be 0.
- `VulkanAllocator` creates a private `VkDevice`, hard-codes `memory_type_index = 0`, never uses dedicated allocations, panics (`todo!()`) when `max_memory_allocation_count` is exhausted, and only knows 10 fourccs (no FP16). Use it for prototyping/export tests (`S/examples/vulkan.rs`, `S/examples/buffer_test.rs`), not in the render loop.
- `Modifier::Invalid` buffers cannot be imported into Vulkan; advertise only explicit modifiers in dmabuf feedback and in `ImportDma::dmabuf_formats()`.
- Vulkan formats are not premultiplied; Wayland content is. Blend `ONE / ONE_MINUS_SRC_ALPHA`, force `a = ONE` for X-formats.

---

## Critic corrections and additions

Method: every `file:line` reference in §1–§9 was re-opened in `S/` (smithay-0.7.0 checkout), `ASH/` (`ash-0.38.0+1.3.281`), `drm-fourcc-2.2.0` and `drm-0.14.1` in `~/.cargo/registry`, and compared token-by-token. Nothing in the report was hallucinated from another smithay version; the corrections below are Vulkan-semantics errors in the *recipe* (§7a), a few imprecise Rust signatures, and omissions from the assignment's file list.

### Errors found (with fixes)

1. **§7a queue-family/layout paragraph — WRONG claim that `old_layout = UNDEFINED` preserves contents.** The Vulkan spec ("Image Layout Transitions") says: *"If the old layout is VK_IMAGE_LAYOUT_UNDEFINED, the contents of that range may be discarded."* There is no exception in the core text for acquires from `QUEUE_FAMILY_FOREIGN_EXT`/`EXTERNAL` or for `DRM_FORMAT_MODIFIER_EXT` tiling; Mesa/NVIDIA happen to treat `src_queue_family_index = FOREIGN/EXTERNAL` as "written externally, do not discard", but that is driver behaviour, not a guarantee. Correct pattern (what wlroots' vulkan renderer does):
   - image created with `initial_layout = UNDEFINED` (the only layout `VulkanAllocator` / this recipe use; `PREINITIALIZED` is not useful for DRM-modifier images);
   - **first** acquire after import: `old_layout = UNDEFINED`, `src_queue_family_index = QUEUE_FAMILY_FOREIGN_EXT`, `dst = your family`, `new_layout = SHADER_READ_ONLY_OPTIMAL` (textures) / `COLOR_ATTACHMENT_OPTIMAL` (render targets);
   - release after use: `old_layout = <that layout>`, `new_layout = GENERAL`, `src = your family`, `dst = QUEUE_FAMILY_FOREIGN_EXT`, `dst_stage = NONE`, `dst_access = NONE`; do this **before** signalling the exported fence / DRM commit;
   - every later acquire: `old_layout = GENERAL` (track a `transitioned: bool` per imported image). This matters for skarn's damage-tracked scanout buffers: re-acquiring with `UNDEFINED` each frame legally lets the driver trash the undamaged pixels you rely on from the previous frame of that swapchain slot.
   (`vk::ImageMemoryBarrier2` fields confirmed at `ASH/src/vk/definitions.rs:38016-38029`; `QUEUE_FAMILY_FOREIGN_EXT = !2` at `ASH/src/vk/constants.rs:20`.)

2. **§7a view swizzle `a = ONE` is only legal for *sampled* views.** Image views used as colour attachments (framebuffer or dynamic rendering) must have identity component mapping (VUID-VkFramebufferCreateInfo-pAttachments-00884 / VUID-VkRenderingAttachmentInfo-imageView-06129). For `Xrgb8888`/`Xbgr8888`/`Xrgb2101010`/`Xbgr2101010`/`Xbgr16161616f` scanout buffers imported with `COLOR_ATTACHMENT` use `ComponentMapping` all-`IDENTITY` and simply write whatever alpha you like (KMS ignores the X channel). Keep the `a = ONE` swizzle for the `SAMPLED` view of client buffers (or, if the same image needs both, create two views).

3. **§7a recipe code defects** (compiles only after these edits): `same_file` is undefined and `BorrowedFd` has no `PartialEq`; since the assignment scopes single-plane RGB formats (`drm_format_modifier_plane_count == 1` for LINEAR and NVIDIA block-linear), delete the `disjoint` branch and `assert_eq!(n, 1)` (or, if you keep multi-fd support, compare `rustix::fs::fstat(fd).st_ino` — every dma-buf has a unique inode). `bind_image_memory(..)?` and `create_image_view(..)?` return early without `free_memory`/`destroy_image` — wrap in a scopeguard like `S/src/backend/allocator/vulkan/mod.rs:704-711` does. `mem_props` comes from `instance.get_physical_device_memory_properties(phd)` (`ASH/src/instance.rs:442`).

4. **§1.5 `DrmNode::node_with_type` return type.** `drm-0.14.1/src/node/mod.rs:82`: `pub fn node_with_type(&self, ty: NodeType) -> Option<Result<DrmNode, CreateDrmNodeError>>` (not a bare `DrmNode`), so the suggested fallback is `node.node_with_type(NodeType::Render).and_then(Result::ok) == phd.render_node()?`. Other signatures there: `from_file<A: AsFd>(A)` :24, `from_path<A: AsRef<Path>>(A)` :30, `from_stat(Stat)` :36, `from_dev_id(dev_t)` :42, `ty()` :62, `dev_id() -> dev_t` :67, `dev_path() -> Option<PathBuf>` :72, `dev_path_with_type(NodeType) -> Option<PathBuf>` :77, `major()/minor() -> u32` :87/:92, `has_render() -> bool` :97; `enum NodeType` derives `Debug, Clone, Copy, Hash, PartialEq, Eq` (:124-125).

5. **§1.4 / module doc: `PhysicalDevice` implements only `PartialEq`, not `Eq`.** `S/src/backend/vulkan/mod.rs:612-618` has `impl PartialEq for PhysicalDevice`; there is no `impl Eq` (the module doc at `mod.rs:49` is inaccurate). You cannot use it as a `HashSet`/`HashMap` key; key on `phd.handle()` (`vk::PhysicalDevice`, `Hash + Eq`) instead.

6. **§3 `DmabufAllocator` trait bounds are incomplete.** `S/src/backend/allocator/dmabuf.rs:510-516`:
   ```rust
   impl<A> Allocator for DmabufAllocator<A>
   where
       A: Allocator,
       <A as Allocator>::Buffer: AsDmabuf + 'static,
       <A as Allocator>::Error: Send + Sync + 'static,
       <<A as Allocator>::Buffer as AsDmabuf>::Error: Send + Sync + 'static,
   ```
   (`VulkanAllocator::Error` and `ExportError` satisfy this — they only wrap `vk::Result`.) The struct itself (`:504-508`) only requires `AsDmabuf + 'static` / `'static`.

7. **§5.6 "suspected bug" is confirmed, not suspected.** Mesa's `wsi_common_wayland.c` maps `VK_FORMAT_A8B8G8R8_{UNORM,SRGB}_PACK32` to `DRM_FORMAT_ABGR8888`/`XBGR8888` on little-endian and to `DRM_FORMAT_RGBA8888`/`RGBX8888` only under `UTIL_ARCH_BIG_ENDIAN`; smithay's `#[cfg(target_endian = "little")] Rgba8888 => A8B8G8R8_SRGB_PACK32` (`S/src/backend/allocator/vulkan/format.rs:68-71`) has the condition inverted. Consequence: `VulkanAllocator::create_buffer(.., Fourcc::Rgba8888, ..)` on x86-64 returns a `Dmabuf` labelled `Rgba8888` whose bytes are actually `Abgr8888`. Never request `Rgba8888`/`Rgbx8888` from `VulkanAllocator`; they are also in `known_formats()` so `init_formats()` queries them, which is harmless.

8. **§1.3 `enumerate_layers` location.** It exists but is `pub(super)`, defined in `S/src/backend/vulkan/inner.rs:63-77` (`impl super::Instance { pub(super) fn enumerate_layers() -> Result<impl Iterator<Item = CString>, LoadError> }`); not callable from skarn — layer selection is entirely internal (validation-in-debug only), as the report says.

### Omissions filled in

9. **`examples/vulkan.rs` (assignment file, not summarised).** 60-line smoke test, verbatim flow: `Instance::enumerate_extensions()` printed; `Instance::new(Version::VERSION_1_3, None)`; loop `PhysicalDevice::enumerate(&instance)` printing `phy.name()`, `phy.api_version()` (Display: `"{major}.{minor}.{patch} variant {variant}"`, `version.rs:69-77`), `phy.driver()`; takes the **first** device; `VulkanAllocator::new(&physical_device, ImageUsageFlags::COLOR_ATTACHMENT)`; `allocator.create_buffer(100, 200, DrmFourcc::Argb8888, &[DrmModifier::Linear])`; asserts `image.width()==100`, `image.height()==200`; `image.export()`; drops image, allocates a second 200×200 (this is what triggers `cleanup()` of the first), then drops allocator before the exported `Dmabuf` (proving the dmabuf outlives the allocator — the fds are dup'd). `required-features = ["backend_vulkan"]` (`Cargo.toml:128`).

10. **`examples/buffer_test.rs` (assignment file, only partially cited).** 501 lines; `required-features = ["backend_drm","backend_gbm","backend_egl","backend_vulkan","renderer_gl"]` (`Cargo.toml:132`). Two subcommands: `formats --render <node>.. --sample <node>..` intersects `EGLDisplay::dmabuf_render_formats()` / `dmabuf_texture_formats()` `FormatSet`s via `set.intersection(&formats).copied().collect()` (`:120-160`, a working example of `FormatSet::intersection` + `FromIterator`), and `test --allocator {dumb|gbm|vulkan} --usage-flags <a+b> --export <node> --import <node> [--export-renderer gles] [--import-renderer gles] [--dump png] [--width/--height/--fourcc/--modifier]`. `usage_flags_from_string` (`:480-501`) accepts `all|none|empty|color_attachment|sampled|transfer_src|transfer_dst` joined by `+`. `modifier_from_string` (`:472-478`) accepts `Invalid|Linear|<u64>`. The Vulkan branch (`:186-201`, already copied in §1.5) wraps `VulkanAllocator` in `DmabufAllocator` behind `Box<dyn Allocator<Buffer = Dmabuf, Error = AnyError>>`. Flow: `create_buffer(width, height, fourcc, &[modifier])`, optional `render_into` (gles `Bind<Dmabuf>` + four `Frame::clear` quadrants + `finish().wait()`, `:300-355`), then import on the target device with `EGLDisplay::create_image_from_dmabuf(&buffer)` or `GlesRenderer::import_dmabuf(&buffer, None)` and `render_texture_at` into an `Offscreen` buffer, optionally `copy_framebuffer`+`map_texture` to a PNG (`:357-400`). Useful as the reference harness to validate skarn's own import path (`--allocator gbm --export /dev/dri/renderD128 --import same`).

11. **`PhysicalDevice::enumerate` also swallows Vulkan errors per device.** `mod.rs:409-411` uses `.flat_map(|phd| unsafe { PhysicalDevice::from_phd(&instance, phd) }).flatten()`, so a device whose `enumerate_device_extension_properties` fails (`phd.rs:20`) is dropped silently, in addition to <1.1 devices (`phd.rs:71-74`).

12. **Tracing attributes on the allocator API** (affects log noise, not signatures): `VulkanAllocator::new` is `#[instrument(err, skip(phd), fields(physical_device = phd.name()))]` (`mod.rs:195`), `create_buffer_with_usage` is `#[instrument(level = "trace", err)] #[profiling::function]` (`:301-302`), `VulkanImage::export` is `#[profiling::function]` (`:430`), `primary_node`/`render_node`/`get_format_modifier_properties` are `#[instrument(level = "debug", parent = &self.span, skip(self))]`.

13. **`ImageUsageFlags` derives** `Clone, Copy, Debug, PartialEq, Eq, Hash` (`allocator/vulkan/mod.rs:69`); `DmabufFlags` and `DmabufMappingMode` derive the same set; `DmabufSyncFlags` derives only `Copy, Clone` (`dmabuf.rs:395`).

14. **Extension-availability note for §7:** `VK_EXT_physical_device_drm` is queried by smithay through `vkGetPhysicalDeviceProperties2` without enabling it (`phd.rs:98-108`); this is legal because physical-device-level functionality of a supported device extension may be used without enabling it (Vulkan ≥1.1 rule), so skarn's own `VkDevice` need not list it either.

### Verified OK (checked line-by-line against source)

- `Version` consts/`from_raw`/`to_raw` (`version.rs:33-66`), `Display` (`:69-77`), `Ord` (`:79-104`).
- `LoadError` (`mod.rs:102`), `InstanceError` (`:106-118`), `UnsupportedProperty` (`:122-126`), `AppInfo` (`:130-135`), `static LIBRARY` (`:96-97`).
- `Instance::new` (`:164`), `with_extensions` (`:176-180`, incl. assert `:181-184`, env override `:658-699`, layers `:220-231`, debug-utils `:233-243`/`:284-321`, ApplicationInfo `:252-268`), `enumerate_extensions` (`:343`), `enabled_extensions` (`:360`), `is_extension_enabled` (`:367`), `api_version` (`:374`), `handle` (`:382`); `InstanceInner` fields (`inner.rs:10-18`); debug callback (`:701-733`).
- `PhysicalDevice` struct (`:392-398`) and every method `:402/418/428/435/440/448/455/460/465/475/483/501/522/539/550/589/594/602/607`; `DriverInfo` (`:627-641`); `PhdInfo::from_phd` chain (`phd.rs:57-130`), `get_drm_properties` error (`:133-139`); `get_format_modifier_properties` two-call dance (`:550-586`).
- `VulkanAllocator` struct (`allocator/vulkan/mod.rs:125-137`), `MAX_INSTANCE_VERSION` (`:155`), `required_extensions` logic (`:161-188`), `new` (`:196-275`: panics, queue selection, `Device::new` ext loaders, `node` fallback `:243-247`, `remaining_allocations`), `is_format_supported` (`:278`), `create_buffer_with_usage` (`:303-345`), `physical_device` (`:348`), `Allocator` impl (`:353-366`), `Drop` (`:368-379`); `VulkanImage` (`:384-396`), `Buffer` impl (`:409-425`), `AsDmabuf::export` (`:431-481`, `MemoryGetFdInfoKHR`, `OwnedFd::from_raw_fd`, `MEMORY_PLANE_i_EXT` loop, `fd.try_clone()`, `set_node`), `Drop` (`:490-494`), `ExportError` (`:498-512`); `init_formats` (`:540-558`), `get_format_info` (`:561-609`), `filter_modifiers` (`:611-660`), `create_image` (`:662-784`: `todo!()` at `:675-677`, list create-info, `get_image_drm_format_modifier_properties`, `memory_type_index` left 0, no dedicated info), `cleanup` (`:786-811`).
- `allocator/vulkan/format.rs`: table copied verbatim (`:60-83`), `get_vk_format` (`:26`), `known_formats` (`:41`).
- `dmabuf.rs`: `MAX_PLANES` (`:32`), `DmabufInternal`/`Plane` (`:35-64`), `DmabufFlags` (`:73-84`), `Dmabuf`/`WeakDmabuf` (`:88/:92`), ptr-based `PartialEq/Eq/Hash` (`:108-135`), `Buffer` impl (`:137-150`), `DmabufBuilder::{add_plane,set_node,build}` (`:163/:182/:189`), `Dmabuf::{builder_from_buffer,builder,num_planes,handles,offsets,strides,has_modifier,y_inverted,weak,node,set_node,generate_blocker,map_plane,sync_plane}` (`:205/:210/:230/:235/:240/:245/:250/:255/:260/:269/:277/:286/:299/:332`), `DmabufMappingMode` (`:347`), `DmabufMappingFailed`/`DmabufSyncFailed` (`:375/:386`), `DmabufSyncFlags` (`:397`), `DmabufMapping` (`:420-447`), `WeakDmabuf::{upgrade,is_gone}` (`:454/:460`), `AsDmabuf` (`:466-472`), `AnyError` (`:485`), `DmabufBlocker` (`:538`), `DmabufSource` (`:573`), `AlreadyReady` (`:582`), `DmabufSource::new` (`:596`), `EventSource` assoc types (`:648-655`). No sync-file helpers on `Dmabuf` — confirmed.
- `allocator/format.rs`: `get_opaque/get_transparent/has_alpha/get_bpp/get_depth` (`:62/:79/:97/:109/:121`), full table (`:140-369`) matches the report's list including depth values; `FormatSet` + `from_formats` cfg (`:373-383`), `iter/contains/intersection/indexset` (`:388-409`), `IntoIterator` (`:432`), `FromIterator` (`:445`).
- `allocator/mod.rs`: re-exports (`:35-40`), `Buffer` (`:43-57`), `Allocator` (`:59-73`), blanket impls (`:77/:93/:108`).
- `examples/buffer_test.rs:186-201` quoted exactly; `drm/mod.rs:94` re-export; `Cargo.toml` versions (`:3/:30/:36/:37/:40`); `backend_vulkan = ["ash","scopeguard"]` (`:99`).
- Cross-refs: `renderer/mod.rs` `Frame::finish` (`:358`), `ImportDmaWl` (`:591`), `ImportDma` (`:616`, `import_dmabuf(&mut self, dmabuf: &Dmabuf, damage: Option<&[Rectangle<i32, BufferCoord>]>) -> Result<Self::TextureId, Self::Error>`); `sync/mod.rs` `Interrupted` (`:14`), `Fence` (`:24-38`), `SyncPoint` (`:43`), methods (`:55-106`), `From<T: Fence>` (`:109`); `drm_syncobj/sync_point.rs` `DrmSyncPoint` (`:110`), `signal` (`:135`), `export_sync_file` (`:154`), `impl Fence` (`:190-210`); `wayland/dmabuf/mod.rs` `dmabuf_imported` (`:1002`), `get_dmabuf` (`:1029`), builder use (`:1202-1216`); `drm/compositor/mod.rs` fence export (`:769-775`), `supports_fencing` + NVIDIA `< (560,35,3)` check (`:1181-1204`); `drm/gbm.rs::framebuffer_from_dmabuf` (`:141`); `allocator/gbm.rs` `AsDmabuf for GbmBuffer` (`:275-301`), `Dmabuf::import_to` (`:349`); gles `import_dmabuf` (`gles/mod.rs:1166-1218`, `has_alpha`/`y_inverted`/`dmabuf_cache.insert(buffer.weak(), ..)`), `BlendFunc(ONE, ONE_MINUS_SRC_ALPHA)` (`:2062`), `gles/format.rs:20-23`, `texture.frag:26-30`, `color.rs:3-5`.
- ash 0.38: `get_memory_fd`/`get_memory_fd_properties` (`ASH/src/extensions/khr/external_memory_fd.rs:10/:18-24`), `get_image_drm_format_modifier_properties` (`ext/image_drm_format_modifier.rs:9-14`), all struct definition lines listed in §6 (`definitions.rs:2753 … 47250`), `plane_layouts` (`:26778`) and `drm_format_modifiers` (`:26732`) builders set count+pointer, pNext `Extends*` impls for every push_next used in §5.5/§7a (`:11855, :11890, :12094, :12164, :12491, :16644, :16686, :16979, :17014, :26601, :26678, :26729, :26770`), constants (`constants.rs:18-20`, `extensions.rs:923/:1353-1356/:1360`, `bitflags.rs:712-714/:1495`), core fn lines (`instance.rs:161/171/182/442`, `device.rs:142/759/821/2590/2607/2624/2651/2714`), format enum values (`enums.rs:701-761`), `API_VERSION_1_3` is the highest (`definitions.rs:53-61`), extension modules `external_memory_dma_buf`/`queue_family_foreign`/`image_drm_format_modifier`/`_4444_formats`/`physical_device_drm` (`extensions_generated.rs:2092/2100/2584/5169/5412`).
- drm-fourcc 2.2.0: `DrmFormat { code, modifier }` (`lib.rs:68-71`), `TryFrom<u32> for DrmFourcc` (`:101`), `From<u64> for DrmModifier` (`:274`), `From<DrmModifier> for u64` (`:326`), `PartialEq` (`:338`), `#[repr(u32)]` (`as_enum.rs:5`), `Unrecognized(u64)` (`:289`), NVIDIA variants (`:270-272`).
- §7c byte-order table re-derived from drm_fourcc.h bit layouts vs. Vulkan PACK32 definitions: all rows correct on little-endian.
