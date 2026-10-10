//! Pictures the kit draws that are not text, glyphs or icons (02 §5; contract A8): the helper's
//! decoded images (tray icons, notification images, album art, thumbnails, wallpapers), the
//! bundled SVGs (weather), and pixels made in-process (previews, stand-ins).
//!
//! # Helper images
//!
//! The panel helper decodes every foreign image and sends it as a sealed memfd of premultiplied
//! `ARGB8888` (memory order B, G, R, A — the kit's own format, so nothing is converted),
//! content-addressed by its `ImageId` ([`ImageKey`]). [`ImageStore::define`] validates it
//! against the limits of its use ([`ImageLimit`], 01 §5.6) — the four seals, the size, the stride,
//! the file's length — and maps it read-only: the pixels are never copied on the main thread. A
//! sealed memfd cannot shrink, so the mapping can never fault under the renderer. Every violation
//! is an [`ImageError`], which the caller (CORE.3) treats as a protocol error.
//!
//! # Uploads
//!
//! A picture becomes a GPU texture the first time it is drawn ([`ImageStore::texture`]), or
//! earlier when its owner asks ([`ImageStore::prefetch`]: a wallpaper about to cross-fade in). The
//! texture is created empty and filled in bands of rows, at most [`BAND_BUDGET`] bytes of staging
//! copies per frame counting everything else the frame uploads
//! ([`VulkanRenderer::pending_upload_bytes`]), so a 33 MB 4K wallpaper takes eight frames instead
//! of one long one. It is drawn only once complete; until then its slot shows the placeholder.
//! A frame that renders nothing submits nothing, so the host starts each frame it paints with
//! [`ImageStore::begin_frame`], which submits what the last one recorded.
//!
//! # Budget
//!
//! Helper images take at most [`HELPER_BUDGET`] of CPU and GPU memory together, least recently
//! drawn evicted first; each eviction is queued for [`ImageStore::take_releases`], which CORE.3
//! sends to the helper as `ImageRelease`, and a slot naming an evicted key shows its placeholder
//! until the helper sends the image again. Wallpapers ([`ImageLimit::Wallpaper`]) are held apart:
//! never evicted, dropped when their owner [`forget`](ImageStore::forget)s them. Rasterised SVGs
//! are kept within [`RASTER_BUDGET`].

use std::{
    collections::{HashMap, HashSet},
    os::fd::OwnedFd,
    ptr::NonNull,
    sync::Arc,
};

use rustix::{
    fs::{fcntl_get_seals, fstat, SealFlags},
    io::Errno,
    mm::{mmap, munmap, MapFlags, ProtFlags},
};
use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{
            element::{texture::TextureRenderElement, Id, Kind},
            ContextId, Renderer,
        },
    },
    utils::{Logical, Physical, Point, Rectangle, Size, Transform},
};
use tracing::warn;

use super::Rect;
use crate::{
    decor::Image,
    panel::stats::ImageStats,
    render::{VulkanRenderer, VulkanTexture},
};

/// Helper images take at most this much CPU and GPU memory together, wallpapers apart (02 §5.2).
pub const HELPER_BUDGET: usize = 96 << 20;

/// Rasterised SVGs take at most this much (02 §5.2; theme icons are the icon loader's).
pub const RASTER_BUDGET: usize = 32 << 20;

/// At most this many bytes of staging copies per frame (02 §5.2, §16).
pub const BAND_BUDGET: usize = 4 << 20;

/// A picture's identity: content-addressed (the helper's `ImageId`, 16 bytes of SHA-256 over
/// width, height and pixels, as `u128::from_le_bytes(ImageId.0)`, contract A8) or derived from
/// what Skarn rasterises ([`ImageKey::bundled`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ImageKey(pub u128);

impl ImageKey {
    /// The key of the bundled picture `name` (`"weather/rain"`): a 128-bit FNV-1a hash, the same
    /// in every run.
    pub const fn bundled(name: &str) -> ImageKey {
        let bytes = name.as_bytes();
        let mut hash: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
        let mut i = 0;
        while i < bytes.len() {
            hash ^= bytes[i] as u128;
            hash = hash.wrapping_mul(0x0000_0000_0100_0000_0000_0000_0000_013b);
            i += 1;
        }
        ImageKey(hash)
    }
}

/// Where the pixels of an [`ImageKey`] come from.
#[derive(Clone, Debug)]
pub enum ImageSource {
    /// Decoded by the helper; defined through [`ImageStore::define`].
    // Named by CORE.3 and the components that draw helper pictures.
    #[allow(dead_code)]
    Helper,
    /// A bundled SVG (`include_bytes!`), rasterised at the slot's pixel size with the fit of the
    /// primitive that draws it; its key is [`ImageKey::bundled`] of `name`.
    BundledSvg { name: &'static str, bytes: &'static [u8] },
    /// Pixels made in-process (tests, previews, stand-ins): never evicted, never released.
    Memory(Arc<Image>),
}

/// How a picture fills the rectangle it is drawn in.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Fit {
    /// Scaled to cover the rectangle keeping its aspect ratio, centred, the overflow cut.
    #[default]
    Cover,
    /// Scaled to fit inside the rectangle keeping its aspect ratio, centred.
    Contain,
    /// Scaled to the rectangle in each direction on its own.
    Stretch,
}

/// A rounded rectangle a picture is cut to, for a picture larger than the card that shows it (a
/// cover blurred behind an album card): the picture is drawn only inside `rect`, rounded with
/// `radii` (card-local logical pixels).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RoundClip {
    pub rect: Rect,
    pub radii: [f32; 4],
}

/// The limits of one use of a helper image (01 §5.6's table), which [`ImageStore::define`]
/// checks. CORE.3 maps each `ImageUse` to one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ImageLimit {
    /// Tray, menu and notification icons: 256 px a side, 256 KiB.
    // CORE.3 maps `TrayIcon`, `MenuIcon` and `NotifIcon` to it.
    #[cfg_attr(not(test), allow(dead_code))]
    Icon,
    /// Notification images, album art (sharp and blurred), clipboard, file and wallpaper
    /// thumbnails: 1024 px a side, 4 MiB.
    Picture,
    /// Wallpapers, sharp and blurred: 8192 px a side, 256 MiB. Held apart from the budget.
    Wallpaper,
}

impl ImageLimit {
    /// The longest side allowed, in pixels.
    pub const fn max_side(self) -> u32 {
        match self {
            ImageLimit::Icon => 256,
            ImageLimit::Picture => 1024,
            ImageLimit::Wallpaper => 8192,
        }
    }

    /// The most bytes allowed (`stride × height`).
    pub const fn max_bytes(self) -> usize {
        match self {
            ImageLimit::Icon => 256 << 10,
            ImageLimit::Picture => 4 << 20,
            ImageLimit::Wallpaper => 256 << 20,
        }
    }

    /// Whether images of this use are kept outside the LRU (the owner forgets them).
    pub const fn held_apart(self) -> bool {
        matches!(self, ImageLimit::Wallpaper)
    }
}

/// Why a helper image was refused: each is a protocol error (the helper is restarted).
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ImageError {
    /// The memfd lacks one of the shrink, grow, write and seal seals (or is no memfd).
    #[error("the image is not sealed")]
    NotSealed,
    /// A side is 0, the stride is shorter than a row or not a multiple of 4, or the file's
    /// length is not `stride × height`.
    #[error("the image's size, stride or length is wrong")]
    WrongSize,
    /// A side or the byte count is over the use's limit.
    #[error("the image is larger than its use allows")]
    TooLarge,
    /// The kernel refused to map it.
    #[error("cannot map the image: {0}")]
    Map(Errno),
}

/// A read-only shared mapping of a sealed memfd, unmapped when dropped. The memfd itself is
/// closed once mapped: the mapping keeps its pages.
pub struct Mapping {
    ptr: NonNull<u8>,
    len: usize,
}

// SAFETY: the mapping is read-only and its file sealed against writes, shrinking and growing, so
// the bytes never change and never go away while it exists: sharing them between threads is sound.
unsafe impl Send for Mapping {}
// SAFETY: as above; nothing is ever written through it.
unsafe impl Sync for Mapping {}

impl Mapping {
    /// Maps all `len` bytes of `fd` read-only.
    fn new(fd: &OwnedFd, len: usize) -> Result<Mapping, Errno> {
        // SAFETY: a new mapping chosen by the kernel (null hint) of a file at least `len` long
        // (checked by the caller with fstat, and sealed so it cannot shrink).
        let ptr = unsafe { mmap(std::ptr::null_mut(), len, ProtFlags::READ, MapFlags::SHARED, fd, 0)? };
        let ptr = NonNull::new(ptr.cast::<u8>()).ok_or(Errno::INVAL)?;
        Ok(Mapping { ptr, len })
    }

    /// The mapped bytes.
    pub fn bytes(&self) -> &[u8] {
        // SAFETY: `len` readable bytes at `ptr` for as long as `self` lives (see the Send impl).
        unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), self.len) }
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: exactly the range `new` mapped, unmapped once.
        if let Err(err) = unsafe { munmap(self.ptr.as_ptr().cast(), self.len) } {
            warn!("cannot unmap an image: {err}");
        }
    }
}

impl std::fmt::Debug for Mapping {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Mapping").field("len", &self.len).finish()
    }
}

/// The pixels of a stored picture: mapped from a helper's memfd, or made in-process.
#[derive(Clone, Debug)]
pub enum Pixels {
    Mapped(Arc<Mapping>),
    Memory(Arc<Image>),
}

impl Pixels {
    /// All the bytes, rows `stride` apart.
    pub fn bytes(&self) -> &[u8] {
        match self {
            Pixels::Mapped(mapping) => mapping.bytes(),
            Pixels::Memory(image) => &image.pixels,
        }
    }
}

/// A stored picture's facts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ImageInfo {
    pub width: u32,
    pub height: u32,
    /// `None` for pixels made in-process.
    pub limit: Option<ImageLimit>,
    /// Whether its texture is complete: drawing it now shows it.
    pub uploaded: bool,
}

/// A downscale of a stored picture ([`ImageStore::downscaled`]).
#[derive(Clone, Debug)]
enum Downscale {
    Pending,
    Ready(Arc<Image>),
    /// It could not be made: the full-size texture is drawn.
    Failed,
}

/// A picture's texture on one renderer, filled `rows` rows so far.
#[derive(Debug)]
struct Gpu {
    context: ContextId<VulkanTexture>,
    texture: VulkanTexture,
    /// The id of every element made from it: its pixels never change once complete.
    id: Id,
    rows: i32,
}

#[derive(Debug)]
struct Entry {
    pixels: Pixels,
    width: u32,
    height: u32,
    stride: u32,
    limit: Option<ImageLimit>,
    /// The store's tick when it was last drawn (or defined).
    last_used: u64,
    gpu: Option<Gpu>,
    downscaled: HashMap<(u32, u32), Downscale>,
}

impl Entry {
    /// What it costs: the pixels, the texture and the downscales.
    fn bytes(&self) -> usize {
        let pixels = self.stride as usize * self.height as usize;
        let texture = self
            .gpu
            .as_ref()
            .map_or(0, |_| self.width as usize * self.height as usize * 4);
        let downscaled: usize = self
            .downscaled
            .values()
            .map(|down| match down {
                Downscale::Ready(image) => image.pixels.len(),
                _ => 0,
            })
            .sum();
        pixels + texture + downscaled
    }

    /// Whether the LRU may evict it.
    fn evictable(&self) -> bool {
        self.limit.is_some_and(|limit| !limit.held_apart())
    }

    fn uploaded(&self) -> bool {
        self.gpu.as_ref().is_some_and(|gpu| gpu.rows >= self.height as i32)
    }
}

/// A complete texture of a stored picture, ready to draw.
#[derive(Clone, Debug)]
pub struct GpuImage {
    texture: VulkanTexture,
    id: Id,
    context: ContextId<VulkanTexture>,
    /// Its size in pixels.
    pub size: Size<i32, Physical>,
}

impl GpuImage {
    /// The texture as an element whose top-left corner is at `location` (physical), showing
    /// `src` of it (texture pixels) at `size` (logical), with `alpha` (`None`: opaque). Its
    /// pixels never change, so an unchanged element damages nothing.
    pub fn element(
        &self,
        location: Point<f64, Physical>,
        alpha: Option<f32>,
        src: Rectangle<f64, Logical>,
        size: Size<i32, Logical>,
    ) -> TextureRenderElement<VulkanTexture> {
        TextureRenderElement::from_static_texture(
            self.id.clone(),
            self.context.clone(),
            location,
            self.texture.clone(),
            1,
            Transform::Normal,
            alpha,
            Some(src),
            Some(size),
            None,
            Kind::Unspecified,
        )
    }
}

/// What [`ImageStore::texture`] found.
#[derive(Clone, Debug)]
pub enum TextureLookup {
    Ready(GpuImage),
    /// Stored, and its texture is being filled: paint again next frame.
    Uploading,
    /// Not stored (unknown, evicted, forgotten) or not uploadable: the placeholder.
    Missing,
}

/// A rasterised SVG and when it was last used.
#[derive(Debug)]
struct Raster {
    image: Option<Arc<Image>>,
    last_used: u64,
}

/// The kit's pictures (see the module documentation). Lives in
/// [`Decorations`](crate::decor::Decorations), which every painter gets.
#[derive(Debug)]
pub struct ImageStore {
    entries: HashMap<ImageKey, Entry>,
    /// Bundled SVGs by key.
    svgs: HashMap<ImageKey, (&'static str, &'static [u8])>,
    /// Their rasterisations by (key, size in pixels, fit).
    rasters: HashMap<(ImageKey, (u32, u32), Fit), Raster>,
    /// Evicted helper images the helper has not been told about.
    releases: Vec<ImageKey>,
    /// Pictures to upload without being drawn.
    wanted: HashSet<ImageKey>,
    /// Keys whose upload failed, warned about once.
    warned: HashSet<ImageKey>,
    tick: u64,
    budget: usize,
}

impl Default for ImageStore {
    fn default() -> ImageStore {
        ImageStore::with_budget(HELPER_BUDGET)
    }
}

impl ImageStore {
    /// An empty store whose helper images take at most `budget` bytes (tests use a small one).
    pub fn with_budget(budget: usize) -> ImageStore {
        ImageStore {
            entries: HashMap::new(),
            svgs: HashMap::new(),
            rasters: HashMap::new(),
            releases: Vec::new(),
            wanted: HashSet::new(),
            warned: HashSet::new(),
            tick: 0,
            budget,
        }
    }

    /// Validates and adopts the helper image `key`: `fd` is a sealed memfd of `height` rows of
    /// `width` premultiplied `ARGB8888` pixels, `stride` bytes apart, within `limit`. The checks
    /// are 02 §5.4's, in its order: the seals, the sides, the stride, the file's length, the byte
    /// limit; then the file is mapped read-only and closed. A key already stored keeps its
    /// pixels (the same key is the same pixels) after the new one passes the checks.
    pub fn define(
        &mut self,
        key: ImageKey,
        fd: OwnedFd,
        width: u32,
        height: u32,
        stride: u32,
        limit: ImageLimit,
    ) -> Result<(), ImageError> {
        let seals = SealFlags::SHRINK | SealFlags::GROW | SealFlags::WRITE | SealFlags::SEAL;
        let sealed = fcntl_get_seals(&fd).map_err(|_| ImageError::NotSealed)?;
        if !sealed.contains(seals) {
            return Err(ImageError::NotSealed);
        }
        if width == 0 || height == 0 {
            return Err(ImageError::WrongSize);
        }
        if width > limit.max_side() || height > limit.max_side() {
            return Err(ImageError::TooLarge);
        }
        if u64::from(stride) < u64::from(width) * 4 || stride % 4 != 0 {
            return Err(ImageError::WrongSize);
        }
        let len = u64::from(stride) * u64::from(height);
        let file = fstat(&fd).map_err(ImageError::Map)?;
        if u64::try_from(file.st_size).ok() != Some(len) {
            return Err(ImageError::WrongSize);
        }
        if len > limit.max_bytes() as u64 {
            return Err(ImageError::TooLarge);
        }
        let mapping = Mapping::new(&fd, len as usize).map_err(ImageError::Map)?;
        drop(fd);
        self.tick += 1;
        if let Some(entry) = self.entries.get_mut(&key) {
            entry.last_used = self.tick;
            return Ok(());
        }
        self.entries.insert(
            key,
            Entry {
                pixels: Pixels::Mapped(Arc::new(mapping)),
                width,
                height,
                stride,
                limit: Some(limit),
                last_used: self.tick,
                gpu: None,
                downscaled: HashMap::new(),
            },
        );
        self.evict(Some(key));
        Ok(())
    }

    /// Stores a picture Skarn has itself: a bundled SVG under [`ImageKey::bundled`] of its name
    /// (drawn at any size), or pixels made in-process under `key`. Returns the key it is stored
    /// under; `None` for [`ImageSource::Helper`], whose images come through
    /// [`ImageStore::define`].
    pub fn register(&mut self, key: ImageKey, source: ImageSource) -> Option<ImageKey> {
        match source {
            ImageSource::Helper => None,
            ImageSource::BundledSvg { name, bytes } => {
                let key = ImageKey::bundled(name);
                self.svgs.insert(key, (name, bytes));
                Some(key)
            }
            ImageSource::Memory(image) => {
                if image.is_empty() {
                    return None;
                }
                self.tick += 1;
                self.entries.insert(
                    key,
                    Entry {
                        width: image.width,
                        height: image.height,
                        stride: image.width * 4,
                        pixels: Pixels::Memory(image),
                        limit: None,
                        last_used: self.tick,
                        gpu: None,
                        downscaled: HashMap::new(),
                    },
                );
                Some(key)
            }
        }
    }

    /// Drops `key` (a wallpaper after its cross-fade, a helper that forgot it): nothing is
    /// queued for release, since the owner is the one who knows.
    pub fn forget(&mut self, key: ImageKey) {
        self.entries.remove(&key);
        self.wanted.remove(&key);
        if self.svgs.remove(&key).is_some() {
            self.rasters.retain(|(k, ..), _| *k != key);
        }
    }

    /// The helper images evicted since the last call, for `ImageRelease`.
    pub fn take_releases(&mut self) -> Vec<ImageKey> {
        std::mem::take(&mut self.releases)
    }

    /// The facts of `key`, if stored.
    pub fn get(&self, key: ImageKey) -> Option<ImageInfo> {
        self.entries.get(&key).map(|entry| ImageInfo {
            width: entry.width,
            height: entry.height,
            limit: entry.limit,
            uploaded: entry.uploaded(),
        })
    }

    /// The bundled SVG stored under `key`, if any.
    pub fn svg(&self, key: ImageKey) -> Option<&'static [u8]> {
        self.svgs.get(&key).map(|(_, bytes)| *bytes)
    }

    /// What `panel-stats` reports as `images` (contract A30): every stored picture and what it
    /// costs, rasterised SVGs included.
    pub fn stats(&self) -> ImageStats {
        let rasters: usize = self
            .rasters
            .values()
            .filter_map(|raster| raster.image.as_ref())
            .map(|image| image.pixels.len())
            .sum();
        ImageStats {
            count: (self.entries.len() + self.rasters.len()) as u64,
            bytes: (self.entries.values().map(Entry::bytes).sum::<usize>() + rasters) as u64,
        }
    }

    /// A new frame begins (the host calls this once per frame it paints, before painting): the
    /// bands the last frame recorded are submitted if that frame rendered nothing (a frame with
    /// no damage submits nothing), so the frame's budget starts empty and an upload goes on
    /// whether or not anything else changes on screen.
    pub fn begin_frame(&mut self, renderer: &mut VulkanRenderer) {
        if renderer.pending_upload_bytes() > 0 {
            if let Err(err) = renderer.submit_uploads() {
                warn!("cannot submit the image uploads: {err}");
            }
        }
    }

    /// Uploads `key` before it is drawn ([`ImageStore::upload_wanted`] does it band by band): a
    /// wallpaper that must be complete before it cross-fades in.
    pub fn prefetch(&mut self, key: ImageKey) {
        if self.entries.get(&key).is_some_and(|entry| !entry.uploaded()) {
            self.wanted.insert(key);
        }
    }

    /// Whether an upload [`ImageStore::prefetch`] asked for is unfinished.
    pub fn uploads_wanted(&self) -> bool {
        !self.wanted.is_empty()
    }

    /// Goes on with the uploads [`ImageStore::prefetch`] asked for, within the frame's budget;
    /// returns whether any is still unfinished (paint again next frame).
    pub fn upload_wanted(&mut self, renderer: &mut VulkanRenderer) -> bool {
        let keys: Vec<ImageKey> = self.wanted.iter().copied().collect();
        for key in keys {
            let done = match self.entries.get_mut(&key) {
                Some(entry) => match advance(entry, renderer) {
                    Ok(()) => entry.uploaded(),
                    Err(err) => {
                        self.warn_upload(key, &err);
                        true
                    }
                },
                None => true,
            };
            if done {
                self.wanted.remove(&key);
            }
        }
        self.evict(None);
        !self.wanted.is_empty()
    }

    /// The texture of `key` on `renderer` for drawing it now: the upload goes on by one band
    /// within the frame's budget, and only a complete texture is handed out. Marks it drawn for
    /// the LRU.
    pub fn texture(&mut self, key: ImageKey, renderer: &mut VulkanRenderer) -> TextureLookup {
        self.tick += 1;
        let tick = self.tick;
        let Some(entry) = self.entries.get_mut(&key) else {
            return TextureLookup::Missing;
        };
        entry.last_used = tick;
        if let Err(err) = advance(entry, renderer) {
            self.warn_upload(key, &err);
            return TextureLookup::Missing;
        }
        let lookup = match &entry.gpu {
            Some(gpu) if gpu.rows >= entry.height as i32 => TextureLookup::Ready(GpuImage {
                texture: gpu.texture.clone(),
                id: gpu.id.clone(),
                context: gpu.context.clone(),
                size: Size::from((entry.width as i32, entry.height as i32)),
            }),
            _ => TextureLookup::Uploading,
        };
        // The texture now costs memory too.
        self.evict(Some(key));
        lookup
    }

    /// A downscale of `key` to `to` pixels: `Ok(Some)` when made, `Ok(None)` when it cannot be
    /// (draw the full size), `Err(job)` when it is to be made — the caller hands the job to the
    /// raster thread (or runs it) and gives the answer to [`ImageStore::set_downscaled`]. A
    /// request in flight is `Ok(None)` too.
    pub(crate) fn downscaled(
        &mut self,
        key: ImageKey,
        to: (u32, u32),
    ) -> Result<Option<Arc<Image>>, super::raster::RasterJob> {
        let Some(entry) = self.entries.get_mut(&key) else {
            return Ok(None);
        };
        match entry.downscaled.get(&to) {
            Some(Downscale::Ready(image)) => return Ok(Some(image.clone())),
            Some(Downscale::Pending | Downscale::Failed) => return Ok(None),
            None => {}
        }
        // One size at a time per picture: a slot that changes size replaces it.
        entry.downscaled.clear();
        entry.downscaled.insert(to, Downscale::Pending);
        Err(super::raster::RasterJob::Downscale {
            key,
            pixels: entry.pixels.clone(),
            width: entry.width,
            height: entry.height,
            stride: entry.stride,
            to,
        })
    }

    /// The raster thread made (or could not make) the downscale of `key` to `to`.
    pub(crate) fn set_downscaled(&mut self, key: ImageKey, to: (u32, u32), image: Option<Arc<Image>>) {
        let Some(entry) = self.entries.get_mut(&key) else {
            return;
        };
        if let Some(slot @ Downscale::Pending) = entry.downscaled.get_mut(&to) {
            *slot = image.map_or(Downscale::Failed, Downscale::Ready);
        }
        self.evict(None);
    }

    /// The rasterisation of the bundled SVG `key` at `size` pixels with `fit`: `Some(Some)` when
    /// made, `Some(None)` when it could not be, `None` when it is not made yet.
    pub(crate) fn svg_raster(&mut self, key: ImageKey, size: (u32, u32), fit: Fit) -> Option<Option<Arc<Image>>> {
        self.tick += 1;
        let raster = self.rasters.get_mut(&(key, size, fit))?;
        raster.last_used = self.tick;
        Some(raster.image.clone())
    }

    /// Keeps a rasterisation of the bundled SVG `key`, dropping the least recently used ones
    /// beyond [`RASTER_BUDGET`].
    pub(crate) fn set_svg_raster(&mut self, key: ImageKey, size: (u32, u32), fit: Fit, image: Option<Arc<Image>>) {
        if !self.svgs.contains_key(&key) {
            return;
        }
        self.tick += 1;
        self.rasters.insert(
            (key, size, fit),
            Raster {
                image,
                last_used: self.tick,
            },
        );
        let bytes = |rasters: &HashMap<(ImageKey, (u32, u32), Fit), Raster>| -> usize {
            rasters
                .values()
                .filter_map(|raster| raster.image.as_ref())
                .map(|image| image.pixels.len())
                .sum()
        };
        while bytes(&self.rasters) > RASTER_BUDGET && self.rasters.len() > 1 {
            let oldest = self
                .rasters
                .iter()
                .min_by_key(|(_, raster)| raster.last_used)
                .map(|(k, _)| *k)
                .expect("more than one raster");
            self.rasters.remove(&oldest);
        }
    }

    /// Evicts least recently drawn helper images (never `keep`, never a wallpaper, never
    /// in-process pixels) until the evictable ones fit [`HELPER_BUDGET`]; each is queued for
    /// release.
    fn evict(&mut self, keep: Option<ImageKey>) {
        let mut used: usize = self.entries.values().filter(|e| e.evictable()).map(Entry::bytes).sum();
        while used > self.budget {
            let Some(oldest) = self
                .entries
                .iter()
                .filter(|(key, entry)| entry.evictable() && Some(**key) != keep)
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(key, _)| *key)
            else {
                break;
            };
            if let Some(entry) = self.entries.remove(&oldest) {
                used -= entry.bytes();
            }
            self.wanted.remove(&oldest);
            self.releases.push(oldest);
        }
    }

    /// An upload of `key` failed: its slot shows the placeholder; one warning per key.
    fn warn_upload(&mut self, key: ImageKey, err: &crate::render::VulkanError) {
        if let Some(entry) = self.entries.get_mut(&key) {
            entry.gpu = None;
        }
        if self.warned.insert(key) {
            warn!(?key, "cannot upload an image: {err}");
        }
    }
}

/// Uploads the next band of `entry` on `renderer` within the frame's budget, creating its texture
/// first; a texture of another renderer is dropped and made again.
fn advance(entry: &mut Entry, renderer: &mut VulkanRenderer) -> Result<(), crate::render::VulkanError> {
    let context = renderer.context_id();
    if entry.gpu.as_ref().is_some_and(|gpu| gpu.context != context) {
        entry.gpu = None;
    }
    if entry.gpu.is_none() {
        let size = (entry.width as i32, entry.height as i32).into();
        let texture = renderer.create_memory_texture(Fourcc::Argb8888, size)?;
        entry.gpu = Some(Gpu {
            context,
            texture,
            id: Id::new(),
            rows: 0,
        });
    }
    let gpu = entry.gpu.as_mut().expect("made above");
    let height = entry.height as i32;
    if gpu.rows >= height {
        return Ok(());
    }
    let rows = band_rows(entry.width, height - gpu.rows, renderer.pending_upload_bytes());
    if rows == 0 {
        return Ok(());
    }
    let (start, end) = (gpu.rows, gpu.rows + rows);
    renderer.update_memory_rows(&gpu.texture, entry.pixels.bytes(), entry.stride as usize, start..end)?;
    gpu.rows = end;
    Ok(())
}

/// How many of `left` rows of `width` pixels fit this frame when `staged` bytes were copied for
/// upload already (at most [`BAND_BUDGET`] in all).
fn band_rows(width: u32, left: i32, staged: usize) -> i32 {
    let row = width as usize * 4;
    let fit = BAND_BUDGET.saturating_sub(staged) / row.max(1);
    (fit.min(left.max(0) as usize)) as i32
}

#[cfg(test)]
pub(crate) mod tests {
    use rustix::fs::{fcntl_add_seals, memfd_create, MemfdFlags};

    use super::*;

    /// A memfd holding `bytes`, with the seals `seals` added.
    pub(crate) fn memfd(bytes: &[u8], seals: SealFlags) -> OwnedFd {
        let fd = memfd_create("skarn-image-test", MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING).unwrap();
        rustix::io::write(&fd, bytes).unwrap();
        if !seals.is_empty() {
            fcntl_add_seals(&fd, seals).unwrap();
        }
        fd
    }

    /// The four seals a helper image carries.
    pub(crate) fn sealed() -> SealFlags {
        SealFlags::SHRINK | SealFlags::GROW | SealFlags::WRITE | SealFlags::SEAL
    }

    /// `w` x `h` premultiplied pixels, rows `stride` bytes apart, each pixel naming its place
    /// (half-transparent, so premultiplied values differ from straight ones).
    pub(crate) fn fixture(w: u32, h: u32, stride: u32) -> Vec<u8> {
        let mut bytes = vec![0u8; (stride * h) as usize];
        for y in 0..h {
            for x in 0..w {
                let at = (y * stride + x * 4) as usize;
                // Premultiplied by an alpha of 0x80: no channel is above it.
                bytes[at..at + 4].copy_from_slice(&[(x % 0x80) as u8, (y % 0x80) as u8, 0x40, 0x80]);
            }
        }
        bytes
    }

    #[test]
    fn define_checks_every_rule_in_order() {
        let mut store = ImageStore::default();
        let key = ImageKey(7);
        let pixels = fixture(4, 3, 16);
        let define = |store: &mut ImageStore, fd, w, h, stride, limit| store.define(key, fd, w, h, stride, limit);

        // Unsealed, and each seal missing on its own.
        let err = define(
            &mut store,
            memfd(&pixels, SealFlags::empty()),
            4,
            3,
            16,
            ImageLimit::Icon,
        );
        assert_eq!(err, Err(ImageError::NotSealed));
        for missing in [SealFlags::SHRINK, SealFlags::GROW, SealFlags::WRITE, SealFlags::SEAL] {
            let fd = memfd(&pixels, sealed() - missing);
            assert_eq!(
                define(&mut store, fd, 4, 3, 16, ImageLimit::Icon),
                Err(ImageError::NotSealed),
                "{missing:?} missing"
            );
        }
        // Not a memfd at all (a pipe has no seals).
        let (reader, _writer) = rustix::pipe::pipe().unwrap();
        assert_eq!(
            define(&mut store, reader, 4, 3, 16, ImageLimit::Icon),
            Err(ImageError::NotSealed)
        );

        // Sides: zero, and over the use's limit (01 §5.6), the limit itself allowed.
        let fd = || memfd(&pixels, sealed());
        assert_eq!(
            define(&mut store, fd(), 0, 3, 16, ImageLimit::Icon),
            Err(ImageError::WrongSize)
        );
        assert_eq!(
            define(&mut store, fd(), 4, 0, 16, ImageLimit::Icon),
            Err(ImageError::WrongSize)
        );
        assert_eq!(
            define(&mut store, fd(), 257, 3, 1028, ImageLimit::Icon),
            Err(ImageError::TooLarge)
        );
        assert_eq!(
            define(&mut store, fd(), 4, 1025, 16, ImageLimit::Picture),
            Err(ImageError::TooLarge)
        );
        assert_eq!(
            define(&mut store, fd(), 8193, 1, 32772, ImageLimit::Wallpaper),
            Err(ImageError::TooLarge)
        );
        // Stride too small, or not a multiple of four.
        assert_eq!(
            define(&mut store, fd(), 4, 3, 12, ImageLimit::Icon),
            Err(ImageError::WrongSize)
        );
        assert_eq!(
            define(&mut store, fd(), 3, 4, 13, ImageLimit::Icon),
            Err(ImageError::WrongSize)
        );
        // The file's length is not stride × height (either way).
        assert_eq!(
            define(&mut store, fd(), 4, 2, 16, ImageLimit::Icon),
            Err(ImageError::WrongSize)
        );
        assert_eq!(
            define(&mut store, fd(), 2, 3, 20, ImageLimit::Icon),
            Err(ImageError::WrongSize)
        );
        assert!(store.get(key).is_none(), "nothing refused is stored");

        // Over the byte limit with sides inside it: 256 px of stride 2048 is 512 KiB.
        let big = fixture(256, 256, 2048);
        let big_fd = memfd(&big, sealed());
        assert_eq!(
            define(&mut store, big_fd, 256, 256, 2048, ImageLimit::Icon),
            Err(ImageError::TooLarge)
        );

        // Valid, with a padded stride: the mapping holds exactly the helper's bytes.
        assert_eq!(define(&mut store, fd(), 4, 3, 16, ImageLimit::Icon), Ok(()));
        let padded = fixture(3, 3, 16);
        assert_eq!(
            store.define(ImageKey(8), memfd(&padded, sealed()), 3, 3, 16, ImageLimit::Icon),
            Ok(())
        );
        let entry = &store.entries[&ImageKey(8)];
        assert_eq!(
            entry.pixels.bytes(),
            &padded[..],
            "premultiplied bytes round-trip unchanged"
        );
        assert_eq!(
            store.get(ImageKey(8)),
            Some(ImageInfo {
                width: 3,
                height: 3,
                limit: Some(ImageLimit::Icon),
                uploaded: false
            })
        );
    }

    #[test]
    fn the_limits_are_the_uses() {
        assert_eq!(
            (ImageLimit::Icon.max_side(), ImageLimit::Icon.max_bytes()),
            (256, 256 * 1024)
        );
        assert_eq!(
            (ImageLimit::Picture.max_side(), ImageLimit::Picture.max_bytes()),
            (1024, 4 << 20)
        );
        assert_eq!(
            (ImageLimit::Wallpaper.max_side(), ImageLimit::Wallpaper.max_bytes()),
            (8192, 256 << 20)
        );
        assert!(ImageLimit::Wallpaper.held_apart() && !ImageLimit::Picture.held_apart());
        // Exactly at the limit is allowed: a 1024 × 1024 thumbnail is 4 MiB.
        let mut store = ImageStore::default();
        let bytes = vec![0u8; 4 << 20];
        let fd = memfd(&bytes, sealed());
        assert_eq!(
            store.define(ImageKey(1), fd, 1024, 1024, 4096, ImageLimit::Picture),
            Ok(())
        );
    }

    #[test]
    fn the_least_recently_drawn_are_evicted_and_released() {
        // A budget of three 64 × 64 images (16 KiB each).
        let mut store = ImageStore::with_budget(3 * 16 * 1024);
        let pixels = fixture(64, 64, 256);
        let define = |store: &mut ImageStore, key: u128, limit| {
            store
                .define(ImageKey(key), memfd(&pixels, sealed()), 64, 64, 256, limit)
                .unwrap();
        };
        for key in 1..=3 {
            define(&mut store, key, ImageLimit::Icon);
        }
        assert!(store.take_releases().is_empty());
        // 1 is drawn again (touched), so 2 is the least recently used when 4 arrives.
        store.tick += 1;
        store.entries.get_mut(&ImageKey(1)).unwrap().last_used = store.tick;
        define(&mut store, 4, ImageLimit::Icon);
        assert_eq!(store.take_releases(), vec![ImageKey(2)]);
        assert!(store.get(ImageKey(2)).is_none(), "an evicted key draws its placeholder");
        assert!(store.take_releases().is_empty(), "each eviction is released once");

        // Wallpapers are held apart: they neither count nor go.
        define(&mut store, 10, ImageLimit::Wallpaper);
        define(&mut store, 11, ImageLimit::Wallpaper);
        assert!(store.take_releases().is_empty());
        assert!(store.get(ImageKey(10)).is_some());
        // In-process pixels neither.
        store.register(ImageKey(20), ImageSource::Memory(Arc::new(Image::new(64, 64))));
        assert!(store.take_releases().is_empty());

        // Forgetting releases nothing (the owner knows), and the key draws its placeholder.
        store.forget(ImageKey(10));
        assert!(store.get(ImageKey(10)).is_none() && store.take_releases().is_empty());

        // The same key again keeps its pixels, and counts as used.
        define(&mut store, 3, ImageLimit::Icon);
        define(&mut store, 5, ImageLimit::Icon);
        assert_eq!(store.take_releases(), vec![ImageKey(1)], "3 was used after 1");

        let stats = store.stats();
        assert_eq!(stats.count, 5, "{stats:?}");
        assert_eq!(stats.bytes, 5 * 16 * 1024);
    }

    #[test]
    fn downscales_and_svg_rasters_are_asked_for_once() {
        let mut store = ImageStore::default();
        let pixels = fixture(64, 64, 256);
        store
            .define(ImageKey(1), memfd(&pixels, sealed()), 64, 64, 256, ImageLimit::Picture)
            .unwrap();
        let job = store.downscaled(ImageKey(1), (16, 16)).expect_err("to be made");
        assert!(matches!(store.downscaled(ImageKey(1), (16, 16)), Ok(None)), "in flight");
        let super::super::raster::RasterDone::Downscale { image, .. } = super::super::raster::run(job) else {
            panic!("a downscale answers a downscale");
        };
        store.set_downscaled(ImageKey(1), (16, 16), image);
        let image = store.downscaled(ImageKey(1), (16, 16)).unwrap().unwrap();
        assert_eq!((image.width, image.height), (16, 16));
        // The mean of each 4 × 4 block of the fixture.
        assert_eq!(&image.pixels[..4], &[2, 2, 0x40, 0x80]);
        assert!(
            store.downscaled(ImageKey(99), (1, 1)).unwrap().is_none(),
            "unknown: full size"
        );

        static SVG: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" width="4" height="4"/>"##;
        let key = store
            .register(
                ImageKey(0),
                ImageSource::BundledSvg {
                    name: "test/empty",
                    bytes: SVG,
                },
            )
            .unwrap();
        assert_eq!(key, ImageKey::bundled("test/empty"));
        assert_ne!(key, ImageKey::bundled("test/other"));
        assert_eq!(store.svg(key), Some(SVG));
        assert!(store.svg_raster(key, (8, 8), Fit::Contain).is_none());
        store.set_svg_raster(key, (8, 8), Fit::Contain, Some(Arc::new(Image::new(8, 8))));
        assert!(store.svg_raster(key, (8, 8), Fit::Contain).unwrap().is_some());
        assert!(
            store.svg_raster(key, (8, 8), Fit::Cover).is_none(),
            "each fit on its own"
        );
        store.forget(key);
        assert!(store.svg(key).is_none() && store.rasters.is_empty());
    }

    #[test]
    fn bands_stay_within_the_frames_budget() {
        // A 4K wallpaper row is 15 KiB: 273 rows fit an empty frame's 4 MiB.
        assert_eq!(band_rows(3840, 2160, 0), (BAND_BUDGET / (3840 * 4)) as i32);
        assert_eq!(band_rows(3840, 10, 0), 10, "never past the last row");
        assert_eq!(band_rows(3840, 2160, BAND_BUDGET - 1), 0, "a full frame waits");
        assert_eq!(band_rows(3840, 2160, BAND_BUDGET * 2), 0);
    }
}
