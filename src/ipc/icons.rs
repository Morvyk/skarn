//! Window icons on the IPC (02 §14, contract A15): the descriptor in every window object, the
//! `window-icon` method, and the icon thread `skarn-icons` behind both.
//!
//! * **The descriptor** ([`WindowIcon`]) says where a window's icon comes from and names it for
//!   the consumer's own theme lookup: the source of [`chain`](crate::decor::icons::chain) (the
//!   titlebar's order), the toplevel icon's name or the desktop entry's `Icon=` (a name, or an
//!   absolute `file`), and the entry itself. It is worked out on the main thread without any I/O,
//!   from the window's icon inputs and the in-memory desktop index, whenever those change
//!   ([`Skarn::ipc_icon_inputs_changed`], called by `refresh_window_icon`).
//! * **Pixel sources** (the toplevel icon's buffers, an X11 window's `_NET_WM_ICON`) also carry a
//!   pushed `path` (A15): a 64 px PNG rendered on the icon thread. The descriptor that names it is
//!   only published once the file is in place, so an event never names a missing file; until then
//!   the window keeps its previous descriptor ([`IconTracker`]).
//! * **`window-icon`** renders the icon at any size on the icon thread and answers when the file
//!   exists.
//! * **The cache** is `$XDG_RUNTIME_DIR/skarn/icons/`, next to the socket: files are named by the
//!   SHA-256 of their PNG bytes, so equal pixels give the same path across windows and across
//!   Skarn instances; they are written under a temporary name and renamed. It is collected at
//!   start and every 10 minutes ([`Cache::collect`]), never a file a live window names, nor one
//!   whose last window closed less than 60 s ago, nor one returned less than an hour ago.
//! * **The desktop index** is built on the icon thread at start, and again when a lookup misses
//!   and the last scan is 30 s old ([`RescanPolicy`]) or the config is reloaded. The titlebars get
//!   the same index ([`crate::decor::Decorations::set_icon_index`]) and stop scanning on the main
//!   thread.
//!
//! The main thread only sends commands (a non-blocking `mpsc`) and receives results through a
//! calloop channel; it never waits for the icon thread, which is told to stop and never joined.

use std::{
    cell::RefCell,
    collections::{hash_map::DefaultHasher, HashMap},
    fmt,
    fs::{self, OpenOptions},
    hash::{Hash, Hasher},
    io::{self, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{mpsc, Arc},
    time::{Duration, Instant, SystemTime},
};

use resvg::tiny_skia;
use sha2::{Digest, Sha256};
use skarn_ipc::{
    model::{IconSourceKind, WindowIcon},
    request::{WindowIconParams, WindowIconReply},
    ErrorBody, ErrorCode,
};
use smithay::{
    desktop::Window,
    reexports::calloop::{
        channel::{self, Event},
        RegistrationToken,
    },
    utils::IsAlive,
};
use tracing::{debug, warn};

use super::{server::Handled, window_data::IpcWindowData, ConnId, JobId};
use crate::{
    decor::{
        best_image,
        icons::{self, Chain, DesktopIndex, EntryIcon},
        with_decoration, IconSource, Image,
    },
    state::Skarn,
    x11_helper::X11Icon,
};

/// The size of the pushed PNG of a pixel source (A15), in pixels.
pub const PUSHED_SIZE: u32 = 64;
/// A lookup that misses rescans the desktop entries at most this often.
pub const RESCAN_INTERVAL: Duration = Duration::from_secs(30);
/// How often the cache is collected.
const GC_INTERVAL: Duration = Duration::from_secs(10 * 60);
/// How long a file stays after the last window naming it let go of it.
pub const RELEASE_GRACE: Duration = Duration::from_secs(60);
/// Rendered inputs remembered by the icon thread.
const LRU_ENTRIES: usize = 1024;
/// The sizes `window-icon` renders, in pixels.
const MIN_PX: u32 = 8;
const MAX_PX: u32 = 1024;

/*
 * The descriptor
 */

/// The descriptor of a window whose icon chain is `chain`, without `path` and `serial` (the
/// [`IconTracker`] adds them). `name` and `file` describe the source: the toplevel icon's name,
/// or the entry's `Icon=` (a name, or an absolute path); pixel sources have neither, but `path`.
/// The entry fields describe the application whatever the source.
pub fn descriptor(chain: &Chain<'_>) -> WindowIcon {
    let source = chain.source();
    let (name, file) = match source {
        IconSourceKind::ToplevelName => (chain.toplevel_name.map(str::to_owned), None),
        IconSourceKind::DesktopEntry => match chain.entry_icon {
            Some(EntryIcon::Name(name)) => (Some(name.to_owned()), None),
            Some(EntryIcon::File(file)) => (None, Some(file.to_owned())),
            None => (None, None),
        },
        _ => (None, None),
    };
    let entry = chain.entry.as_ref();
    WindowIcon {
        source,
        name,
        file,
        desktop_id: entry.map(|entry| entry.id.clone()),
        desktop_file: entry.map(|entry| entry.path.to_string_lossy().into_owned()),
        app_name: entry.and_then(|entry| entry.name).map(str::to_owned),
        path: None,
        serial: 0,
    }
}

/// Whether `source` is a window's own pixels, which get a pushed `path`.
fn is_pixel_source(source: IconSourceKind) -> bool {
    matches!(source, IconSourceKind::ToplevelBuffer | IconSourceKind::X11)
}

/// Whether two descriptors say the same apart from `path` and `serial`.
fn same_icon(a: &WindowIcon, b: &WindowIcon) -> bool {
    a.source == b.source
        && a.name == b.name
        && a.file == b.file
        && a.desktop_id == b.desktop_id
        && a.desktop_file == b.desktop_file
        && a.app_name == b.app_name
}

/// The pixels behind a window's icon, compared by identity: the toplevel icon's images are
/// immutable once set, and the X11 helper replaces its images only when the property changed.
/// Holding them keeps an identity from being reused.
#[derive(Clone, Debug, Default)]
pub struct PixelInputs {
    pub buffers: Vec<Arc<Image>>,
    pub x11: Vec<Arc<X11Icon>>,
}

impl PixelInputs {
    fn same(&self, other: &PixelInputs) -> bool {
        fn same_list<T>(a: &[Arc<T>], b: &[Arc<T>]) -> bool {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| Arc::ptr_eq(a, b))
        }
        same_list(&self.buffers, &other.buffers) && same_list(&self.x11, &other.x11)
    }
}

/// What the main thread does after a change of a window's icon inputs.
#[derive(Debug, PartialEq)]
pub enum Step {
    /// Nothing changed.
    Unchanged,
    /// `icon` is the window's descriptor from now on; the cache file `released` (the previous
    /// `path`) is not named by it any more.
    Publish { icon: WindowIcon, released: Option<String> },
    /// The pushed PNG is rendered first; [`IconTracker::rendered`] publishes it.
    Render { generation: u64 },
}

/// A window's icon descriptor as published, and the one waiting for its PNG (A15).
#[derive(Debug, Default)]
pub struct IconTracker {
    published: WindowIcon,
    pixels: PixelInputs,
    /// The render the next descriptor waits for, and that descriptor.
    waiting: Option<(u64, WindowIcon)>,
    renders: u64,
}

impl IconTracker {
    /// The window's inputs are now `descriptor` (from [`descriptor`]) and `pixels`. A pixel
    /// source is rendered first when `can_render` (the icon thread runs and knows its
    /// directory); otherwise, or for any other source, the descriptor is published at once. The
    /// serial increases with every publish, so with every change of the inputs.
    pub fn inputs_changed(&mut self, descriptor: WindowIcon, pixels: PixelInputs, can_render: bool) -> Step {
        let pixels_changed = !self.pixels.same(&pixels);
        self.pixels = pixels;
        if can_render && is_pixel_source(descriptor.source) {
            let current = match &self.waiting {
                Some((_, wanted)) => same_icon(wanted, &descriptor),
                None => same_icon(&self.published, &descriptor) && self.published.path.is_some(),
            };
            if current && !pixels_changed {
                return Step::Unchanged;
            }
            self.renders += 1;
            self.waiting = Some((self.renders, descriptor));
            return Step::Render {
                generation: self.renders,
            };
        }
        self.waiting = None;
        if !pixels_changed && same_icon(&self.published, &descriptor) && self.published.path.is_none() {
            return Step::Unchanged;
        }
        self.publish(descriptor, None)
    }

    /// The render `generation` finished with `path` (`None`: it failed). Publishes the waiting
    /// descriptor with it; `None` when a later change superseded that render (the caller lets
    /// go of its file).
    pub fn rendered(&mut self, generation: u64, path: Option<String>) -> Option<Step> {
        match self.waiting.take() {
            Some((waited, descriptor)) if waited == generation => Some(self.publish(descriptor, path)),
            other => {
                self.waiting = other;
                None
            }
        }
    }

    /// The descriptor as published.
    #[cfg(test)]
    fn published(&self) -> &WindowIcon {
        &self.published
    }

    /// The window closed: the file it named, to let go of.
    pub fn closed(&mut self) -> Option<String> {
        self.waiting = None;
        self.published.path.take()
    }

    fn publish(&mut self, mut icon: WindowIcon, path: Option<String>) -> Step {
        icon.path = path;
        icon.serial = self.published.serial + 1;
        let old = std::mem::replace(&mut self.published, icon.clone());
        Step::Publish {
            icon,
            released: old.path,
        }
    }
}

/// When the desktop entries are scanned again (02 §14.3): at most once per
/// [`RESCAN_INTERVAL`] for lookups that miss, and on every config reload; never while a scan
/// runs.
#[derive(Debug, Default)]
pub struct RescanPolicy {
    last: Option<Instant>,
    scanning: bool,
}

impl RescanPolicy {
    /// A scan starts now.
    pub fn started(&mut self, now: Instant) {
        self.last = Some(now);
        self.scanning = true;
    }

    /// Its index arrived.
    pub fn finished(&mut self) {
        self.scanning = false;
    }

    /// A lookup missed: `true` when that starts a scan.
    pub fn miss(&mut self, now: Instant) -> bool {
        let recent = self
            .last
            .is_some_and(|last| now.saturating_duration_since(last) < RESCAN_INTERVAL);
        if self.scanning || recent {
            return false;
        }
        self.started(now);
        true
    }

    /// The config was reloaded: `true` when that starts a scan (not while one runs).
    pub fn reload(&mut self, now: Instant) -> bool {
        if self.scanning {
            return false;
        }
        self.started(now);
        true
    }
}

/*
 * The icon thread
 */

/// A desktop entry's `Icon=`, owned for the icon thread.
#[derive(Clone, Debug, Hash)]
pub enum EntryIconOwned {
    Name(String),
    File(PathBuf),
}

/// Everything the icon thread needs to render a window's icon (02 §14.4).
#[derive(Clone, Debug, Default)]
pub struct IconInputs {
    /// The sources to try, best first.
    pub order: Vec<IconSourceKind>,
    pub toplevel_name: Option<String>,
    pub entry_icon: Option<EntryIconOwned>,
    /// The toplevel icon's images (edge size, premultiplied image).
    pub buffers: Vec<(u32, Arc<Image>)>,
    /// `_NET_WM_ICON`'s images (straight alpha).
    pub x11: Vec<Arc<X11Icon>>,
    /// The titlebar's icon theme (`[decorations] icon_theme` or the detected one).
    pub theme: String,
}

impl IconInputs {
    /// The key of the icon thread's memory of what it rendered: everything that decides the
    /// pixels, the pixels themselves included, and the size.
    fn key(&self, px: u32) -> u64 {
        let mut hasher = DefaultHasher::new();
        for kind in &self.order {
            source_rank(*kind).hash(&mut hasher);
        }
        self.toplevel_name.hash(&mut hasher);
        self.entry_icon.hash(&mut hasher);
        self.theme.hash(&mut hasher);
        for (size, image) in &self.buffers {
            (size, image.width, image.height, &image.pixels).hash(&mut hasher);
        }
        for icon in &self.x11 {
            (icon.width, icon.height, &icon.rgba).hash(&mut hasher);
        }
        px.hash(&mut hasher);
        hasher.finish()
    }
}

/// A stable number for each source (the wire enum does not derive `Hash`).
fn source_rank(kind: IconSourceKind) -> u8 {
    match kind {
        IconSourceKind::ToplevelName => 1,
        IconSourceKind::ToplevelBuffer => 2,
        IconSourceKind::DesktopEntry => 3,
        IconSourceKind::X11 => 4,
        _ => 0,
    }
}

/// A PNG in the cache.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenderedIcon {
    pub path: PathBuf,
    /// Its file name (what [`Cache::retain`] and [`Cache::release`] take).
    pub name: String,
    pub width: u32,
    pub height: u32,
    /// The source that gave the pixels.
    pub source: IconSourceKind,
}

/// How big the cache may grow before it is collected, and how old a file must be to go.
#[derive(Clone, Copy, Debug)]
pub struct GcLimits {
    pub max_bytes: u64,
    pub max_files: usize,
    pub min_age: Duration,
}

impl Default for GcLimits {
    fn default() -> GcLimits {
        GcLimits {
            max_bytes: 64 << 20,
            max_files: 4096,
            min_age: Duration::from_secs(60 * 60),
        }
    }
}

/// Finds a theme icon's file: `(name, size in pixels, theme)`.
pub type ThemeLookup = Box<dyn Fn(&str, u32, &str) -> Option<PathBuf> + Send>;

/// The icon thread's cache directory and what it remembers about it.
pub struct Cache {
    dir: PathBuf,
    lookup: ThemeLookup,
    /// Input key → (file name, source, last use).
    lru: HashMap<u64, (String, IconSourceKind, u64)>,
    tick: u64,
    /// Files named by live windows' descriptors (pushed paths), with their counts.
    refs: HashMap<String, usize>,
    /// Files the last window let go of, and when.
    released: HashMap<String, SystemTime>,
}

impl Cache {
    /// The cache in `dir` (created on the first write), with theme icons found by `lookup`.
    pub fn new(dir: PathBuf, lookup: ThemeLookup) -> Cache {
        Cache {
            dir,
            lookup,
            lru: HashMap::new(),
            tick: 0,
            refs: HashMap::new(),
            released: HashMap::new(),
        }
    }

    /// Renders `inputs` at `px` × `px` into the cache: the first source of `inputs.order` that
    /// gives pixels, fitted and centred on a transparent square. `Ok(None)` when no source gives
    /// any; `Err` when the directory cannot be written. The file's modification time is `now`
    /// afterwards, also when it existed.
    pub fn render(&mut self, inputs: &IconInputs, px: u32, now: SystemTime) -> Result<Option<RenderedIcon>, String> {
        let key = inputs.key(px);
        self.tick += 1;
        if let Some((name, source, used)) = self.lru.get_mut(&key) {
            let path = self.dir.join(&*name);
            if touch(&path, now).is_ok() {
                *used = self.tick;
                return Ok(Some(RenderedIcon {
                    path,
                    name: name.clone(),
                    width: px,
                    height: px,
                    source: *source,
                }));
            }
            // Collected meanwhile: rendered again below.
            self.lru.remove(&key);
        }
        let Some((pixmap, source)) = pixels(inputs, px, &self.lookup) else {
            return Ok(None);
        };
        let png = encode_png(pixmap)?;
        let name = content_name(&png);
        self.store(&name, &png, now)
            .map_err(|err| format!("cannot write {}: {err}", self.dir.join(&name).display()))?;
        if self.lru.len() >= LRU_ENTRIES {
            if let Some(oldest) = self.lru.iter().min_by_key(|(_, entry)| entry.2).map(|(key, _)| *key) {
                self.lru.remove(&oldest);
            }
        }
        self.lru.insert(key, (name.clone(), source, self.tick));
        Ok(Some(RenderedIcon {
            path: self.dir.join(&name),
            name,
            width: px,
            height: px,
            source,
        }))
    }

    /// A live window's descriptor names the file `name`: it is not collected.
    pub fn retain(&mut self, name: &str) {
        *self.refs.entry(name.to_owned()).or_default() += 1;
        self.released.remove(name);
    }

    /// A descriptor naming `name` is gone; after the last, the file stays for
    /// [`RELEASE_GRACE`].
    pub fn release(&mut self, name: &str, now: SystemTime) {
        let Some(count) = self.refs.get_mut(name) else {
            return;
        };
        *count -= 1;
        if *count == 0 {
            self.refs.remove(name);
            self.released.insert(name.to_owned(), now);
        }
    }

    /// Collects the cache when it holds more than `limits` allow: files not touched for
    /// `limits.min_age`, named by no live window and not let go of in the last
    /// [`RELEASE_GRACE`], oldest first, until it is below 75 % of both limits. Temporary files
    /// older than `min_age` (a write that died) go too. Returns how many files were removed.
    pub fn collect(&mut self, now: SystemTime, limits: &GcLimits) -> usize {
        let age = |time: SystemTime| now.duration_since(time).unwrap_or_default();
        self.released.retain(|_, at| age(*at) < RELEASE_GRACE);
        let Ok(entries) = fs::read_dir(&self.dir) else {
            return 0;
        };
        let mut removed = 0;
        let mut files = Vec::new();
        let mut bytes = 0u64;
        for entry in entries.flatten() {
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            // `DirEntry::metadata` does not follow symbolic links.
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            let modified = meta.modified().unwrap_or(now);
            if name.starts_with('.') && name.ends_with(".tmp") {
                if age(modified) >= limits.min_age && fs::remove_file(entry.path()).is_ok() {
                    removed += 1;
                }
                continue;
            }
            if !name.ends_with(".png") {
                continue;
            }
            bytes += meta.len();
            files.push((modified, name, meta.len()));
        }
        let mut count = files.len();
        if count <= limits.max_files && bytes <= limits.max_bytes {
            return removed;
        }
        let below = |count: usize, bytes: u64| {
            (count as u128) * 4 < (limits.max_files as u128) * 3
                && u128::from(bytes) * 4 < u128::from(limits.max_bytes) * 3
        };
        files.sort();
        for (modified, name, len) in files {
            if below(count, bytes) || age(modified) < limits.min_age {
                // Oldest first: every later file is younger still.
                break;
            }
            if self.refs.contains_key(&name) || self.released.contains_key(&name) {
                continue;
            }
            if fs::remove_file(self.dir.join(&name)).is_ok() {
                count -= 1;
                bytes -= len;
                removed += 1;
            }
        }
        debug!(removed, files = count, bytes, "icon cache collected");
        removed
    }

    /// Writes `png` as `name` unless it is there already: under a temporary name (mode 0600,
    /// never through a link), then renamed into place, so a reader never sees half a file.
    fn store(&self, name: &str, png: &[u8], now: SystemTime) -> io::Result<()> {
        let path = self.dir.join(name);
        if touch(&path, now).is_ok() {
            return Ok(());
        }
        ensure_dir(&self.dir)?;
        let mut random = [0u8; 8];
        rustix::rand::getrandom(&mut random[..], rustix::rand::GetRandomFlags::empty())?;
        let temporary = self
            .dir
            .join(format!(".{name}.{:016x}.tmp", u64::from_ne_bytes(random)));
        let result = (|| {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&temporary)?;
            file.write_all(png)?;
            file.set_times(fs::FileTimes::new().set_accessed(now).set_modified(now))?;
            drop(file);
            fs::rename(&temporary, &path)
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        result
    }
}

/// Sets the modification time of the cache file `path` to `now` (it was returned again); fails
/// when there is no such file.
fn touch(path: &Path, now: SystemTime) -> io::Result<()> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("not a regular file"));
    }
    file.set_times(fs::FileTimes::new().set_accessed(now).set_modified(now))
}

/// Creates the cache directory (mode 0700) inside the socket's, which Skarn checked; an
/// existing one must be a directory, not a link to one.
fn ensure_dir(dir: &Path) -> io::Result<()> {
    match fs::symlink_metadata(dir) {
        Ok(meta) if meta.is_dir() => {
            if meta.permissions().mode() & 0o777 != 0o700 {
                fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
            }
            Ok(())
        }
        Ok(_) => Err(io::Error::other("the icon cache is not a directory")),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            fs::DirBuilder::new().mode(0o700).create(dir).or_else(|err| {
                // Created by another write meanwhile.
                if err.kind() == io::ErrorKind::AlreadyExists {
                    Ok(())
                } else {
                    Err(err)
                }
            })
        }
        Err(err) => Err(err),
    }
}

/// The cache file name of `png`: the first 32 hex digits of its SHA-256.
fn content_name(png: &[u8]) -> String {
    let digest = Sha256::digest(png);
    let mut name: String = digest[..16].iter().map(|byte| format!("{byte:02x}")).collect();
    name.push_str(".png");
    name
}

/// The first source of `inputs.order` that gives an image, fitted into `px` × `px`.
fn pixels(inputs: &IconInputs, px: u32, lookup: &ThemeLookup) -> Option<(tiny_skia::Pixmap, IconSourceKind)> {
    let theme_icon = |name: &str| lookup(name, px, &inputs.theme).and_then(|path| icons::load_file(&path, px));
    for kind in &inputs.order {
        let image = match kind {
            IconSourceKind::ToplevelName => inputs.toplevel_name.as_deref().and_then(theme_icon).map(Arc::new),
            IconSourceKind::DesktopEntry => match &inputs.entry_icon {
                Some(EntryIconOwned::Name(name)) => theme_icon(name).map(Arc::new),
                Some(EntryIconOwned::File(path)) => icons::load_file(path, px).map(Arc::new),
                None => None,
            },
            IconSourceKind::ToplevelBuffer => best_image(&inputs.buffers, px).cloned(),
            IconSourceKind::X11 => {
                let sized: Vec<(u32, &X11Icon)> = inputs
                    .x11
                    .iter()
                    .map(|icon| (icon.width.max(icon.height), &**icon))
                    .collect();
                sized
                    .iter()
                    .filter(|(size, _)| *size >= px)
                    .min_by_key(|(size, _)| *size)
                    .or_else(|| sized.iter().max_by_key(|(size, _)| *size))
                    .map(|(_, icon)| Arc::new(icons::image_from_straight_rgba(icon.width, icon.height, &icon.rgba)))
            }
            _ => None,
        };
        if let Some(pixmap) = image.and_then(|image| fit(&image, px)) {
            return Some((pixmap, *kind));
        }
    }
    None
}

/// `image` scaled (bicubic) to fit `px` × `px`, centred on transparency.
fn fit(image: &Image, px: u32) -> Option<tiny_skia::Pixmap> {
    // Premultiplied B, G, R, A to tiny-skia's premultiplied R, G, B, A.
    let mut rgba = image.pixels.clone();
    for pixel in rgba.chunks_exact_mut(4) {
        pixel.swap(0, 2);
    }
    let source = tiny_skia::Pixmap::from_vec(rgba, tiny_skia::IntSize::from_wh(image.width, image.height)?)?;
    let mut target = tiny_skia::Pixmap::new(px, px)?;
    let (width, height) = (image.width as f32, image.height as f32);
    let scale = (px as f32 / width).min(px as f32 / height);
    let x = (px as f32 - width * scale) / 2.0;
    let y = (px as f32 - height * scale) / 2.0;
    let exact = scale == 1.0 && x.fract() == 0.0 && y.fract() == 0.0;
    let paint = tiny_skia::PixmapPaint {
        quality: if exact {
            tiny_skia::FilterQuality::Nearest
        } else {
            tiny_skia::FilterQuality::Bicubic
        },
        ..tiny_skia::PixmapPaint::default()
    };
    let transform = tiny_skia::Transform::from_scale(scale, scale).post_translate(x, y);
    target.draw_pixmap(0, 0, source.as_ref(), &paint, transform, None);
    Some(target)
}

/// Encodes `pixmap` as a straight-alpha RGBA8 PNG with an `sRGB` chunk.
fn encode_png(pixmap: tiny_skia::Pixmap) -> Result<Vec<u8>, String> {
    let (width, height) = (pixmap.width(), pixmap.height());
    let rgba = pixmap.take_demultiplied();
    let mut png = Vec::new();
    let mut encoder = png::Encoder::new(&mut png, width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_source_srgb(png::SrgbRenderingIntent::Perceptual);
    let mut writer = encoder.write_header().map_err(|err| err.to_string())?;
    writer.write_image_data(&rgba).map_err(|err| err.to_string())?;
    writer.finish().map_err(|err| err.to_string())?;
    Ok(png)
}

/// A request to the icon thread.
enum Command {
    /// Scan the desktop entries again.
    Scan,
    /// The cache directory (known once the socket is open); collected at once.
    Directory(PathBuf),
    /// Render; `retain` for a pushed path (the main thread releases it when it lets go).
    Render {
        token: u64,
        inputs: Box<IconInputs>,
        px: u32,
        retain: bool,
    },
    /// A descriptor naming this file is gone.
    Release(String),
    Shutdown,
}

/// A result of the icon thread.
enum Output {
    Index(Arc<DesktopIndex>),
    Rendered {
        token: u64,
        result: Result<Option<RenderedIcon>, String>,
    },
}

/// The icon thread's loop: commands until told to stop (or the main thread is gone), the cache
/// collected every [`GC_INTERVAL`].
fn run(commands: mpsc::Receiver<Command>, output: channel::Sender<Output>) {
    let mut cache: Option<Cache> = None;
    let mut next_gc = Instant::now() + GC_INTERVAL;
    loop {
        let wait = next_gc.saturating_duration_since(Instant::now());
        let command = match commands.recv_timeout(wait) {
            Ok(command) => Some(command),
            Err(mpsc::RecvTimeoutError::Timeout) => None,
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
        };
        let sent = match command {
            None => {
                if let Some(cache) = &mut cache {
                    cache.collect(SystemTime::now(), &GcLimits::default());
                }
                next_gc = Instant::now() + GC_INTERVAL;
                Ok(())
            }
            Some(Command::Scan) => {
                let index = DesktopIndex::scan(&DesktopIndex::default_dirs());
                output.send(Output::Index(Arc::new(index)))
            }
            Some(Command::Directory(dir)) => {
                if cache.as_ref().map_or(true, |cache| cache.dir != dir) {
                    cache = Some(Cache::new(dir, Box::new(icons::theme_lookup)));
                }
                if let Some(cache) = &mut cache {
                    cache.collect(SystemTime::now(), &GcLimits::default());
                }
                next_gc = Instant::now() + GC_INTERVAL;
                Ok(())
            }
            Some(Command::Render {
                token,
                inputs,
                px,
                retain,
            }) => {
                let result = match &mut cache {
                    Some(cache) => cache.render(&inputs, px, SystemTime::now()).inspect(|rendered| {
                        if let (true, Some(rendered)) = (retain, rendered) {
                            cache.retain(&rendered.name);
                        }
                    }),
                    None => Err("the icon cache directory is not known yet".to_owned()),
                };
                output.send(Output::Rendered { token, result })
            }
            Some(Command::Release(name)) => {
                if let Some(cache) = &mut cache {
                    cache.release(&name, SystemTime::now());
                }
                Ok(())
            }
            Some(Command::Shutdown) => return,
        };
        if sent.is_err() {
            return;
        }
    }
}

/*
 * The main thread's side
 */

/// A render the main thread waits for.
enum Waiting {
    /// A window's pushed path.
    Push { window: Window, generation: u64 },
    /// A `window-icon` request, answered with the serial it was asked at.
    Request { job: JobId, serial: u64 },
}

/// The running icon thread.
struct Worker {
    commands: mpsc::Sender<Command>,
    source: RegistrationToken,
}

/// The IPC's icon state (02 §19.2): the icon thread, the desktop index it built, and the renders
/// waited for.
#[derive(Default)]
pub struct IconService {
    worker: Option<Worker>,
    index: Option<Arc<DesktopIndex>>,
    rescan: RescanPolicy,
    /// The cache directory, once the socket is open.
    directory: Option<PathBuf>,
    next_token: u64,
    waiting: HashMap<u64, Waiting>,
}

impl fmt::Debug for IconService {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IconService")
            .field("running", &self.worker.is_some())
            .field("index", &self.index.as_ref().map(|index| index.len()))
            .field("directory", &self.directory)
            .field("waiting", &self.waiting.len())
            .finish_non_exhaustive()
    }
}

impl IconService {
    /// Whether the icon thread runs (the `icons` feature).
    pub fn running(&self) -> bool {
        self.worker.is_some()
    }

    /// Whether PNGs can be rendered: the thread runs and the cache directory is known.
    fn can_render(&self) -> bool {
        self.worker.is_some() && self.directory.is_some()
    }

    /// Sends `command` to the icon thread; `false` when it does not run.
    fn send(&mut self, command: Command) -> bool {
        match &self.worker {
            Some(worker) => worker.commands.send(command).is_ok(),
            None => false,
        }
    }

    /// Sends a render and remembers what waits for it; `false` when the thread does not run.
    fn render(&mut self, inputs: IconInputs, px: u32, waiting: Waiting) -> bool {
        self.next_token += 1;
        let token = self.next_token;
        let retain = matches!(waiting, Waiting::Push { .. });
        let sent = self.send(Command::Render {
            token,
            inputs: Box::new(inputs),
            px,
            retain,
        });
        if sent {
            self.waiting.insert(token, waiting);
        }
        sent
    }

    /// A descriptor naming the cache file at `path` is gone.
    fn release(&mut self, path: &str) {
        if let Some(name) = Path::new(path).file_name().and_then(|name| name.to_str()) {
            let name = name.to_owned();
            self.send(Command::Release(name));
        }
    }
}

/// A window's [`IconTracker`], in its user data.
fn tracker(window: &Window) -> &RefCell<IconTracker> {
    window
        .user_data()
        .insert_if_missing(|| RefCell::new(IconTracker::default()));
    window
        .user_data()
        .get::<RefCell<IconTracker>>()
        .expect("the icon tracker was inserted above")
}

/// The pixel size `window-icon` renders at: `round(size · scale)` within 8…1024, the scale
/// within 1…4.
fn requested_px(params: &WindowIconParams) -> Result<u32, ErrorBody> {
    let invalid = |message: String| ErrorBody::new(ErrorCode::InvalidParams, message);
    if !(1.0..=4.0).contains(&params.scale) {
        return Err(invalid(format!("scale {} is not within 1 and 4", params.scale)));
    }
    let px = (f64::from(params.size) * params.scale).round();
    if !(f64::from(MIN_PX)..=f64::from(MAX_PX)).contains(&px) {
        return Err(invalid(format!(
            "{} pixels ({} at scale {}) is not within {MIN_PX} and {MAX_PX}",
            px, params.size, params.scale
        )));
    }
    Ok(px as u32)
}

impl Skarn {
    /// Starts the icon thread (from [`Skarn::start_ipc`], whether or not the socket opens: the
    /// titlebars take their desktop index from it) and has it scan the desktop entries.
    pub(crate) fn start_icons(&mut self) {
        if self.ipc.icons.worker.is_some() {
            return;
        }
        let (sender, receiver) = channel::channel();
        let source = match self.handle.insert_source(receiver, |event, _, state: &mut Skarn| {
            if let Event::Msg(output) = event {
                state.on_icon_output(output);
            }
        }) {
            Ok(source) => source,
            Err(err) => {
                warn!("cannot watch the icon thread: {err}");
                return;
            }
        };
        let (commands, received) = mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("skarn-icons".into())
            .spawn(move || run(received, sender));
        if let Err(err) = spawned {
            warn!("cannot start the icon thread: {err}; titlebars scan the desktop entries themselves");
            self.handle.remove(source);
            return;
        }
        self.ipc.icons.worker = Some(Worker { commands, source });
        self.decorations.await_icon_index();
        self.ipc.icons.rescan.started(Instant::now());
        self.ipc.icons.send(Command::Scan);
    }

    /// Stops the icon thread (told, not joined) as Skarn exits.
    pub(crate) fn stop_icons(&mut self) {
        if let Some(worker) = self.ipc.icons.worker.take() {
            let _ = worker.commands.send(Command::Shutdown);
            self.handle.remove(worker.source);
        }
    }

    /// The socket is open in `socket_dir`: the cache is its `icons/` directory. Windows with
    /// pixel sources get their pushed paths now.
    pub(crate) fn ipc_icons_directory(&mut self, socket_dir: &Path) {
        let dir = socket_dir.join("icons");
        if self.ipc.icons.directory.as_ref() == Some(&dir) {
            return;
        }
        self.ipc.icons.directory = Some(dir.clone());
        self.ipc.icons.send(Command::Directory(dir));
        self.refresh_all_window_icons();
    }

    /// The config was reloaded: the desktop entries are scanned again.
    pub(crate) fn ipc_icons_rescan(&mut self) {
        if self.ipc.icons.running() && self.ipc.icons.rescan.reload(Instant::now()) {
            self.ipc.icons.send(Command::Scan);
        }
    }

    /// The icon chain of `source` against the current desktop index, with the inputs the icon
    /// thread renders it from.
    fn icon_inputs(&self, window: &Window, source: &IconSource, chain: &Chain<'_>) -> IconInputs {
        IconInputs {
            order: chain.order.clone(),
            toplevel_name: chain.toplevel_name.map(str::to_owned),
            entry_icon: chain.entry_icon.map(|icon| match icon {
                EntryIcon::Name(name) => EntryIconOwned::Name(name.to_owned()),
                EntryIcon::File(file) => EntryIconOwned::File(PathBuf::from(file)),
            }),
            buffers: source.buffers.clone(),
            x11: self.icon_x11_pixels(window),
            theme: self.decorations.icon_theme().to_owned(),
        }
    }

    /// The `_NET_WM_ICON` images of an X11 window (none for a Wayland window).
    fn icon_x11_pixels(&self, window: &Window) -> Vec<Arc<X11Icon>> {
        crate::window::x11_window_id(window)
            .map(|xid| self.x11_icons(xid).to_vec())
            .unwrap_or_default()
    }

    /// The icon inputs of `window` changed (its toplevel icon, app id, class or `_NET_WM_ICON`,
    /// or a new desktop index), as `refresh_window_icon` read them: its descriptor is worked
    /// out again and published, after its PNG for a pixel source (A15).
    pub(crate) fn ipc_icon_inputs_changed(&mut self, window: &Window) {
        let source = with_decoration(window, |deco| deco.icon_source.clone());
        let index = self.ipc.icons.index.clone();
        let chain = icons::chain(&source.facts(), index.as_deref());
        if chain.missed && self.ipc.icons.rescan.miss(Instant::now()) {
            debug!(app_id = %source.app_id, "no desktop entry: scanning the desktop entries again");
            self.ipc.icons.send(Command::Scan);
        }
        let pixels = PixelInputs {
            buffers: source.buffers.iter().map(|(_, image)| image.clone()).collect(),
            x11: self.icon_x11_pixels(window),
        };
        let can_render = self.ipc.icons.can_render();
        let step = tracker(window)
            .borrow_mut()
            .inputs_changed(descriptor(&chain), pixels, can_render);
        match step {
            Step::Unchanged => {}
            Step::Publish { icon, released } => self.ipc_publish_icon(window, icon, released),
            Step::Render { generation } => {
                let mut inputs = self.icon_inputs(window, &source, &chain);
                // The window's own pixels: the source the descriptor reports.
                inputs.order.truncate(1);
                let waiting = Waiting::Push {
                    window: window.clone(),
                    generation,
                };
                if !self.ipc.icons.render(inputs, PUSHED_SIZE, waiting) {
                    let step = tracker(window).borrow_mut().rendered(generation, None);
                    if let Some(Step::Publish { icon, released }) = step {
                        self.ipc_publish_icon(window, icon, released);
                    }
                }
            }
        }
    }

    /// `icon` is the descriptor of `window` from now on.
    fn ipc_publish_icon(&mut self, window: &Window, icon: WindowIcon, released: Option<String>) {
        if let Some(path) = released {
            self.ipc.icons.release(&path);
        }
        // The event stream (S1.IPC.5) publishes `window-changed` with "icon", then
        // `window-icon-changed`, when the window's data changed here: by now any file the
        // descriptor names is in place.
        IpcWindowData::of(window).set_icon(icon);
        self.ipc.touch_window(window);
    }

    /// A window is gone: its pushed file is let go of (it stays for [`RELEASE_GRACE`]).
    pub(crate) fn ipc_icon_window_closed(&mut self, window: &Window) {
        if let Some(path) = tracker(window).borrow_mut().closed() {
            self.ipc.icons.release(&path);
        }
    }

    /// `window-icon` (02 §14.4): answered when the PNG is in the cache.
    pub(crate) fn ipc_window_icon(&mut self, conn: ConnId, params: &WindowIconParams) -> Handled {
        let px = match requested_px(params) {
            Ok(px) => px,
            Err(error) => return Handled::Done(Err(error)),
        };
        let Some(window) = self.capture.toplevel(&params.id).map(|info| info.window.clone()) else {
            return Handled::Done(Err(ErrorBody::new(
                ErrorCode::NoSuchWindow,
                format!("no window `{}`", params.id),
            )
            .with_data(serde_json::json!({ "id": params.id }))));
        };
        let serial = IpcWindowData::of(&window).icon().serial;
        let source = with_decoration(&window, |deco| deco.icon_source.clone());
        let index = self.ipc.icons.index.clone();
        let chain = icons::chain(&source.facts(), index.as_deref());
        if chain.order.is_empty() {
            return Handled::Done(to_value(&WindowIconReply {
                path: None,
                serial,
                ..WindowIconReply::default()
            }));
        }
        if !self.ipc.icons.can_render() {
            return Handled::Done(Err(ErrorBody::new(
                ErrorCode::IoError,
                "the icon cache is not available",
            )));
        }
        let inputs = self.icon_inputs(&window, &source, &chain);
        let job = self.ipc.new_job(conn);
        if !self.ipc.icons.render(inputs, px, Waiting::Request { job, serial }) {
            let error = ErrorBody::new(ErrorCode::IoError, "the icon thread stopped");
            self.ipc.complete::<WindowIconReply>(job, Err(error));
        }
        Handled::Pending(job)
    }

    /// A result of the icon thread.
    fn on_icon_output(&mut self, output: Output) {
        match output {
            Output::Index(index) => {
                debug!(entries = index.len(), "desktop index from the icon thread");
                self.ipc.icons.rescan.finished();
                self.ipc.icons.index = Some(index.clone());
                self.decorations.set_icon_index(index);
                // Windows re-resolve, those whose lookup missed included.
                self.refresh_all_window_icons();
            }
            Output::Rendered { token, result } => match self.ipc.icons.waiting.remove(&token) {
                Some(Waiting::Push { window, generation }) => {
                    let rendered = result
                        .map_err(|err| warn!("cannot render a window icon: {err}"))
                        .ok()
                        .flatten();
                    let path = rendered.as_ref().map(|icon| icon.path.to_string_lossy().into_owned());
                    let step = if window.alive() {
                        tracker(&window).borrow_mut().rendered(generation, path.clone())
                    } else {
                        None
                    };
                    match step {
                        Some(Step::Publish { icon, released }) => self.ipc_publish_icon(&window, icon, released),
                        // Superseded, or the window closed: nothing names the file.
                        _ => {
                            if let Some(path) = path {
                                self.ipc.icons.release(&path);
                            }
                        }
                    }
                }
                Some(Waiting::Request { job, serial }) => {
                    let reply = match result {
                        Ok(Some(icon)) => Ok(WindowIconReply {
                            path: Some(icon.path.to_string_lossy().into_owned()),
                            width: icon.width,
                            height: icon.height,
                            serial,
                            source: icon.source,
                        }),
                        Ok(None) => Ok(WindowIconReply {
                            path: None,
                            serial,
                            ..WindowIconReply::default()
                        }),
                        Err(err) => Err(ErrorBody::new(ErrorCode::IoError, err)),
                    };
                    self.ipc.complete(job, reply);
                }
                None => {}
            },
        }
    }
}

/// A reply as JSON.
fn to_value<T: serde::Serialize>(value: &T) -> Result<serde_json::Value, ErrorBody> {
    serde_json::to_value(value)
        .map_err(|err| ErrorBody::new(ErrorCode::InternalError, format!("cannot serialise the reply: {err}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decor::icons::{chain, IconFacts};

    /// A directory of its own under the system's temporary directory, removed afterwards.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> TempDir {
            let dir = std::env::temp_dir().join(format!("skarn-ipc-icons-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            TempDir(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// Fixture `.desktop` files: a Flatpak Firefox, a distribution Firefox, a Wine game's entry
    /// matched by its WM class, and an application whose icon is a file.
    fn fixture_index(dir: &Path) -> DesktopIndex {
        let apps = dir.join("applications");
        fs::create_dir_all(&apps).unwrap();
        let write = |name: &str, text: &str| fs::write(apps.join(name), text).unwrap();
        write(
            "org.mozilla.firefox.desktop",
            "[Desktop Entry]\nName=Firefox (Flatpak)\nIcon=org.mozilla.firefox\n",
        );
        write("firefox.desktop", "[Desktop Entry]\nName=Firefox\nIcon=firefox\n");
        write(
            "steam_app_42.desktop",
            "[Desktop Entry]\nName=Some Game\nIcon=steam_icon_42\nStartupWMClass=game.exe\n",
        );
        write(
            "filer.desktop",
            "[Desktop Entry]\nName=Filer\nIcon=/opt/filer/filer.png\n",
        );
        write("nameless-icon.desktop", "[Desktop Entry]\nName=Only a name\n");
        DesktopIndex::scan(&[apps])
    }

    fn wayland(app_id: &str) -> IconFacts<'_> {
        IconFacts {
            app_id,
            ..IconFacts::default()
        }
    }

    #[test]
    fn the_sandbox_id_beats_a_heuristic_match() {
        let dir = TempDir::new("sandbox");
        let index = fixture_index(&dir.0);
        // The client says "firefox"; its sandbox says it is the Flatpak.
        let facts = IconFacts {
            sandbox_app_id: Some("org.mozilla.firefox"),
            ..wayland("firefox")
        };
        let icon = descriptor(&chain(&facts, Some(&index)));
        assert_eq!(icon.source, IconSourceKind::DesktopEntry);
        assert_eq!(icon.name.as_deref(), Some("org.mozilla.firefox"));
        assert_eq!(icon.desktop_id.as_deref(), Some("org.mozilla.firefox.desktop"));
        assert_eq!(icon.app_name.as_deref(), Some("Firefox (Flatpak)"));
        // Without the sandbox, the heuristics find the distribution's.
        let icon = descriptor(&chain(&wayland("firefox"), Some(&index)));
        assert_eq!(icon.desktop_id.as_deref(), Some("firefox.desktop"));
        assert_eq!(icon.name.as_deref(), Some("firefox"));
        // A sandbox id matches only exactly: a heuristic near-miss is not taken for it.
        let facts = IconFacts {
            sandbox_app_id: Some("org.mozilla"),
            ..wayland("")
        };
        let resolved = chain(&facts, Some(&index));
        assert!(resolved.entry.is_none());
        assert!(resolved.missed);
    }

    #[test]
    fn desktop_id_and_desktop_file_name_the_entry_whatever_the_source() {
        let dir = TempDir::new("entry");
        let index = fixture_index(&dir.0);
        // The toplevel icon's name wins, the entry still describes the application.
        let facts = IconFacts {
            toplevel_name: Some("firefox-nightly"),
            has_buffers: true,
            ..wayland("firefox")
        };
        let resolved = chain(&facts, Some(&index));
        assert_eq!(
            resolved.order,
            [
                IconSourceKind::ToplevelName,
                IconSourceKind::ToplevelBuffer,
                IconSourceKind::DesktopEntry
            ]
        );
        let icon = descriptor(&resolved);
        assert_eq!(icon.source, IconSourceKind::ToplevelName);
        assert_eq!(icon.name.as_deref(), Some("firefox-nightly"));
        assert_eq!(icon.desktop_id.as_deref(), Some("firefox.desktop"));
        let file = dir.0.join("applications/firefox.desktop");
        assert_eq!(icon.desktop_file.as_deref(), Some(file.to_str().unwrap()));
        assert_eq!(icon.app_name.as_deref(), Some("Firefox"));

        // A name with a slash is a path from a client: never followed.
        let facts = IconFacts {
            toplevel_name: Some("/home/user/evil.png"),
            ..wayland("firefox")
        };
        let icon = descriptor(&chain(&facts, Some(&index)));
        assert_eq!(icon.source, IconSourceKind::DesktopEntry);
        assert_eq!(icon.name.as_deref(), Some("firefox"));

        // Buffers only: the pixel source has neither name nor file.
        let facts = IconFacts {
            has_buffers: true,
            ..wayland("unknown-app")
        };
        let icon = descriptor(&chain(&facts, Some(&index)));
        assert_eq!(icon.source, IconSourceKind::ToplevelBuffer);
        assert_eq!((icon.name, icon.file, icon.desktop_id), (None, None, None));

        // Nothing at all.
        let icon = descriptor(&chain(&wayland(""), Some(&index)));
        assert_eq!(icon, WindowIcon::default());
    }

    #[test]
    fn an_absolute_icon_is_a_file_and_never_a_name() {
        let dir = TempDir::new("file");
        let index = fixture_index(&dir.0);
        let icon = descriptor(&chain(&wayland("filer"), Some(&index)));
        assert_eq!(icon.source, IconSourceKind::DesktopEntry);
        assert_eq!(icon.name, None);
        assert_eq!(icon.file.as_deref(), Some("/opt/filer/filer.png"));
        // An entry with only a name matches, but gives no icon.
        let icon = descriptor(&chain(&wayland("nameless-icon"), Some(&index)));
        assert_eq!(icon.source, IconSourceKind::None);
        assert_eq!(icon.desktop_id.as_deref(), Some("nameless-icon.desktop"));
        assert_eq!(icon.app_name.as_deref(), Some("Only a name"));
        assert_eq!(EntryIcon::of("relative/icon.png"), None);
        assert_eq!(EntryIcon::of(" gimp "), Some(EntryIcon::Name("gimp")));
    }

    #[test]
    fn x11_prefers_an_entry_and_falls_back_to_its_pixels() {
        let dir = TempDir::new("x11");
        let index = fixture_index(&dir.0);
        let x11 = |class, instance, pixels| IconFacts {
            app_id: class,
            x11_class: Some((class, instance)),
            has_x11_pixels: pixels,
            ..IconFacts::default()
        };
        // The class matches the entry's StartupWMClass: the theme icon first.
        let resolved = chain(&x11("game.exe", "game.exe", true), Some(&index));
        assert_eq!(resolved.order, [IconSourceKind::DesktopEntry, IconSourceKind::X11]);
        let icon = descriptor(&resolved);
        assert_eq!(icon.name.as_deref(), Some("steam_icon_42"));
        assert_eq!(icon.desktop_id.as_deref(), Some("steam_app_42.desktop"));
        // The instance is tried after the class.
        let icon = descriptor(&chain(&x11("Wine", "firefox", true), Some(&index)));
        assert_eq!(icon.desktop_id.as_deref(), Some("firefox.desktop"));
        // No entry: the window's own pixels.
        let resolved = chain(&x11("other.exe", "other.exe", true), Some(&index));
        assert_eq!(resolved.order, [IconSourceKind::X11]);
        assert!(resolved.missed);
        assert_eq!(descriptor(&resolved).source, IconSourceKind::X11);
        // Before the index exists nothing misses, and pixels are all there is.
        let resolved = chain(&x11("game.exe", "game.exe", true), None);
        assert_eq!(resolved.order, [IconSourceKind::X11]);
        assert!(!resolved.missed);
    }

    fn image(edge: u32, bgra: [u8; 4]) -> Arc<Image> {
        let mut image = Image::new(edge, edge);
        for pixel in image.pixels.chunks_exact_mut(4) {
            pixel.copy_from_slice(&bgra);
        }
        Arc::new(image)
    }

    /// Theme icons from `<dir>/<theme>/<name>.{png,svg}`.
    fn fixture_lookup(dir: PathBuf) -> ThemeLookup {
        Box::new(move |name, _, theme| {
            ["png", "svg"]
                .iter()
                .map(|ext| dir.join(theme).join(format!("{name}.{ext}")))
                .find(|path| path.is_file())
        })
    }

    fn decode(path: &Path) -> (u32, u32, Vec<u8>, bool) {
        let decoder = png::Decoder::new(std::io::BufReader::new(fs::File::open(path).unwrap()));
        let mut reader = decoder.read_info().unwrap();
        let srgb = reader.info().srgb.is_some();
        let mut data = vec![0; reader.output_buffer_size().unwrap()];
        let info = reader.next_frame(&mut data).unwrap();
        assert_eq!(info.color_type, png::ColorType::Rgba);
        (info.width, info.height, data, srgb)
    }

    fn write_png(path: &Path, edge: u32, rgba: [u8; 4]) {
        let mut out = Vec::new();
        let mut encoder = png::Encoder::new(&mut out, edge, edge);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().unwrap();
        writer.write_image_data(&rgba.repeat((edge * edge) as usize)).unwrap();
        writer.finish().unwrap();
        fs::write(path, out).unwrap();
    }

    fn only(order: IconSourceKind) -> IconInputs {
        IconInputs {
            order: vec![order],
            theme: "fixture".into(),
            ..IconInputs::default()
        }
    }

    #[test]
    fn pngs_from_a_buffer_a_theme_png_a_theme_svg_and_an_x11_image() {
        let dir = TempDir::new("render");
        let theme = dir.0.join("themes/fixture");
        fs::create_dir_all(&theme).unwrap();
        write_png(&theme.join("red.png"), 16, [255, 0, 0, 255]);
        fs::write(
            theme.join("blue.svg"),
            r##"<svg xmlns="http://www.w3.org/2000/svg" width="10" height="10"><rect width="10" height="10" fill="#0000ff"/></svg>"##,
        )
        .unwrap();
        let mut cache = Cache::new(dir.0.join("icons"), fixture_lookup(dir.0.join("themes")));
        let now = SystemTime::now();
        let centre = |data: &[u8], px: u32| {
            let at = ((px / 2) * px + px / 2) as usize * 4;
            data[at..at + 4].to_vec()
        };

        // A buffer: premultiplied green at half alpha comes out straight.
        let inputs = IconInputs {
            buffers: vec![(32, image(32, [0, 128, 0, 128])), (128, image(128, [0, 0, 0, 255]))],
            ..only(IconSourceKind::ToplevelBuffer)
        };
        let icon = cache.render(&inputs, 64, now).unwrap().unwrap();
        assert_eq!(icon.source, IconSourceKind::ToplevelBuffer);
        assert!(icon.path.starts_with(dir.0.join("icons")));
        let (width, height, data, srgb) = decode(&icon.path);
        assert_eq!((width, height), (64, 64));
        assert!(srgb, "the PNG says it is sRGB");
        assert_eq!(
            centre(&data, 64),
            [0, 0, 0, 255],
            "the 128 px buffer, the smallest ≥ 64"
        );
        let icon = cache.render(&inputs, 24, now).unwrap().unwrap();
        let (_, _, data, _) = decode(&icon.path);
        assert_eq!(
            centre(&data, 24),
            [0, 255, 0, 128],
            "the 32 px buffer, un-premultiplied"
        );

        // A theme PNG, scaled up.
        let inputs = IconInputs {
            toplevel_name: Some("red".into()),
            ..only(IconSourceKind::ToplevelName)
        };
        let icon = cache.render(&inputs, 48, now).unwrap().unwrap();
        let (width, _, data, _) = decode(&icon.path);
        assert_eq!(width, 48);
        assert_eq!(centre(&data, 48), [255, 0, 0, 255]);

        // A theme SVG, rasterised at the size.
        let inputs = IconInputs {
            entry_icon: Some(EntryIconOwned::Name("blue".into())),
            ..only(IconSourceKind::DesktopEntry)
        };
        let icon = cache.render(&inputs, 32, now).unwrap().unwrap();
        assert_eq!(icon.source, IconSourceKind::DesktopEntry);
        let (_, _, data, _) = decode(&icon.path);
        assert_eq!(centre(&data, 32), [0, 0, 255, 255]);

        // An X11 image (straight alpha), 2:1, fitted and centred.
        let x11 = X11Icon {
            width: 16,
            height: 8,
            rgba: [255, 255, 0, 255].repeat(16 * 8),
        };
        let inputs = IconInputs {
            x11: vec![Arc::new(x11)],
            ..only(IconSourceKind::X11)
        };
        let icon = cache.render(&inputs, 16, now).unwrap().unwrap();
        let (_, _, data, _) = decode(&icon.path);
        assert_eq!(centre(&data, 16), [255, 255, 0, 255]);
        assert_eq!(&data[..4], [0, 0, 0, 0], "the corner is padding");

        // A missing theme icon falls through the order; nothing at all is no icon.
        let inputs = IconInputs {
            order: vec![IconSourceKind::ToplevelName, IconSourceKind::DesktopEntry],
            toplevel_name: Some("missing".into()),
            entry_icon: Some(EntryIconOwned::Name("red".into())),
            theme: "fixture".into(),
            ..IconInputs::default()
        };
        assert_eq!(
            cache.render(&inputs, 16, now).unwrap().unwrap().source,
            IconSourceKind::DesktopEntry
        );
        let inputs = IconInputs {
            toplevel_name: Some("missing".into()),
            ..only(IconSourceKind::ToplevelName)
        };
        assert_eq!(cache.render(&inputs, 16, now).unwrap(), None);

        let mode = fs::metadata(dir.0.join("icons")).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
        let file = fs::metadata(icon_path_of(&mut cache)).unwrap().permissions().mode();
        assert_eq!(file & 0o777, 0o600);
    }

    /// Some file of `cache`.
    fn icon_path_of(cache: &mut Cache) -> PathBuf {
        let inputs = IconInputs {
            buffers: vec![(8, image(8, [1, 2, 3, 255]))],
            ..only(IconSourceKind::ToplevelBuffer)
        };
        cache.render(&inputs, 8, SystemTime::now()).unwrap().unwrap().path
    }

    #[test]
    fn equal_inputs_give_equal_paths_and_leave_no_temporary_file() {
        let dir = TempDir::new("address");
        let lookup = || fixture_lookup(dir.0.join("themes"));
        let now = SystemTime::now();
        let buffer = |bgra| IconInputs {
            buffers: vec![(16, image(16, bgra))],
            ..only(IconSourceKind::ToplevelBuffer)
        };
        let mut cache = Cache::new(dir.0.join("icons"), lookup());
        let red = cache.render(&buffer([0, 0, 255, 255]), 32, now).unwrap().unwrap();
        // Equal pixels from another window (new images) and another instance: the same path.
        let again = cache.render(&buffer([0, 0, 255, 255]), 32, now).unwrap().unwrap();
        let mut other = Cache::new(dir.0.join("icons"), lookup());
        let elsewhere = other.render(&buffer([0, 0, 255, 255]), 32, now).unwrap().unwrap();
        assert_eq!(red.path, again.path);
        assert_eq!(red.path, elsewhere.path);
        // Other pixels, or another size: another path.
        let blue = cache.render(&buffer([255, 0, 0, 255]), 32, now).unwrap().unwrap();
        let bigger = cache.render(&buffer([0, 0, 255, 255]), 48, now).unwrap().unwrap();
        assert_ne!(red.path, blue.path);
        assert_ne!(red.path, bigger.path);
        let name = red.path.file_name().unwrap().to_str().unwrap();
        assert_eq!(name.len(), 32 + 4);
        assert!(name[..32].bytes().all(|byte| byte.is_ascii_hexdigit()));

        // A file removed behind the cache's back is written again.
        fs::remove_file(&red.path).unwrap();
        let rewritten = cache.render(&buffer([0, 0, 255, 255]), 32, now).unwrap().unwrap();
        assert_eq!(rewritten.path, red.path);
        assert!(red.path.is_file());

        let mut names: Vec<String> = fs::read_dir(dir.0.join("icons"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(names.len(), 3);
        assert!(names
            .iter()
            .all(|name| name.ends_with(".png") && !name.starts_with('.')));

        // A directory that cannot be written: an error, and still no temporary file.
        let blocked = dir.0.join("blocked");
        fs::write(&blocked, b"").unwrap();
        let mut broken = Cache::new(blocked.clone(), lookup());
        assert!(broken.render(&buffer([9, 9, 9, 255]), 32, now).is_err());
    }

    #[test]
    fn collection_keeps_live_recent_and_released_files() {
        let dir = TempDir::new("gc");
        let icons_dir = dir.0.join("icons");
        let mut cache = Cache::new(icons_dir.clone(), fixture_lookup(dir.0.join("themes")));
        let start = SystemTime::now();
        let hour = Duration::from_secs(3600);
        let limits = GcLimits {
            max_bytes: u64::MAX,
            max_files: 8,
            min_age: hour,
        };
        // Ten files, one a minute, three hours ago.
        let mut paths = Vec::new();
        for n in 0..10u8 {
            let inputs = IconInputs {
                buffers: vec![(8, image(8, [n, 0, 0, 255]))],
                ..only(IconSourceKind::ToplevelBuffer)
            };
            let at = start - 3 * hour + Duration::from_secs(60 * u64::from(n));
            paths.push(cache.render(&inputs, 8, at).unwrap().unwrap());
        }
        let name = |n: usize| paths[n].name.clone();
        // File 0 is a live window's; file 1's window closed 30 s ago; file 2 was returned
        // again just now.
        cache.retain(&name(0));
        cache.retain(&name(1));
        cache.release(&name(1), start - Duration::from_secs(30));
        touch(&paths[2].path, start).unwrap();
        // A write that died long ago.
        let stale = icons_dir.join(".dead.png.0123456789abcdef.tmp");
        fs::write(&stale, b"half").unwrap();
        touch(&stale, start - 2 * hour).unwrap();

        // Below the limits nothing goes but the temporary file.
        let roomy = GcLimits {
            max_files: 10,
            ..limits
        };
        assert_eq!(cache.collect(start, &roomy), 1);
        assert!(!stale.exists());

        // Over them: oldest first, until below 75 % of 8 (5 files), skipping the protected ones.
        assert_eq!(cache.collect(start, &limits), 5);
        let left = |n: usize| paths[n].path.exists();
        assert!(
            left(0) && left(1) && left(2),
            "live, released < 60 s, and recent files stay"
        );
        assert!(!left(3) && !left(4) && !left(5) && !left(6) && !left(7));
        assert!(left(8) && left(9));

        // Two minutes later file 1 is fair game; file 0 still is not.
        let later = start + Duration::from_secs(120);
        let tight = GcLimits { max_files: 4, ..limits };
        cache.collect(later, &tight);
        assert!(left(0) && !left(1) && left(2));
        // A window that lets go of file 0 protects it for a minute only.
        cache.release(&name(0), later);
        cache.collect(later + Duration::from_secs(30), &GcLimits { max_files: 1, ..limits });
        assert!(left(0));
        cache.collect(later + Duration::from_secs(61), &GcLimits { max_files: 1, ..limits });
        assert!(!left(0));
        assert!(left(2), "touched an hour after the others were, it is too young still");
    }

    fn named(name: &str) -> WindowIcon {
        WindowIcon {
            source: IconSourceKind::ToplevelName,
            name: Some(name.into()),
            ..WindowIcon::default()
        }
    }

    fn buffer_icon() -> WindowIcon {
        WindowIcon {
            source: IconSourceKind::ToplevelBuffer,
            ..WindowIcon::default()
        }
    }

    #[test]
    fn the_serial_increases_with_every_change_and_pixels_wait_for_their_file() {
        let mut tracker = IconTracker::default();
        let none = PixelInputs::default();
        // No icon at all is no change.
        assert_eq!(
            tracker.inputs_changed(WindowIcon::default(), none.clone(), true),
            Step::Unchanged
        );
        let Step::Publish { icon, released } = tracker.inputs_changed(named("a"), none.clone(), true) else {
            panic!("a name is published at once");
        };
        assert_eq!((icon.serial, released), (1, None));
        assert_eq!(tracker.inputs_changed(named("a"), none.clone(), true), Step::Unchanged);
        let Step::Publish { icon, .. } = tracker.inputs_changed(named("b"), none.clone(), true) else {
            panic!();
        };
        assert_eq!(icon.serial, 2);

        // Pixels: rendered first, published with their path.
        let pixels = PixelInputs {
            buffers: vec![image(16, [1, 1, 1, 255])],
            x11: Vec::new(),
        };
        let Step::Render { generation } = tracker.inputs_changed(buffer_icon(), pixels.clone(), true) else {
            panic!("pixels wait for their PNG");
        };
        assert_eq!(tracker.published().serial, 2, "the old descriptor stays meanwhile");
        let Some(Step::Publish { icon, .. }) = tracker.rendered(generation, Some("/c/1.png".into())) else {
            panic!();
        };
        assert_eq!((icon.serial, icon.path.as_deref()), (3, Some("/c/1.png")));
        assert_eq!(
            tracker.inputs_changed(buffer_icon(), pixels.clone(), true),
            Step::Unchanged
        );

        // New pixels, then newer ones before the first render is back: only the last counts.
        let newer = PixelInputs {
            buffers: vec![image(16, [2, 2, 2, 255])],
            x11: Vec::new(),
        };
        let Step::Render { generation: first } = tracker.inputs_changed(buffer_icon(), newer, true) else {
            panic!("new pixels are a change");
        };
        let newest = PixelInputs {
            buffers: vec![image(16, [3, 3, 3, 255])],
            x11: Vec::new(),
        };
        let Step::Render { generation: second } = tracker.inputs_changed(buffer_icon(), newest.clone(), true) else {
            panic!();
        };
        assert_eq!(tracker.rendered(first, Some("/c/2.png".into())), None, "superseded");
        let Some(Step::Publish { icon, released }) = tracker.rendered(second, Some("/c/3.png".into())) else {
            panic!();
        };
        assert_eq!((icon.serial, released.as_deref()), (4, Some("/c/1.png")));

        // Back to a name: published at once, the file let go of.
        let Step::Publish { icon, released } = tracker.inputs_changed(named("b"), newest.clone(), true) else {
            panic!();
        };
        assert_eq!(
            (icon.serial, icon.path, released.as_deref()),
            (5, None, Some("/c/3.png"))
        );
        // Pixels behind a name source changing count too (`window-icon` may fall back to them).
        let Step::Publish { icon, .. } = tracker.inputs_changed(named("b"), none.clone(), true) else {
            panic!();
        };
        assert_eq!(icon.serial, 6);

        // Without a cache a pixel source is published without a path, once.
        let Step::Publish { icon, .. } = tracker.inputs_changed(buffer_icon(), pixels.clone(), false) else {
            panic!();
        };
        assert_eq!((icon.serial, icon.path), (7, None));
        assert_eq!(
            tracker.inputs_changed(buffer_icon(), pixels.clone(), false),
            Step::Unchanged
        );
        // …and rendered once the cache is there.
        assert!(matches!(
            tracker.inputs_changed(buffer_icon(), pixels, true),
            Step::Render { .. }
        ));
        assert_eq!(tracker.closed(), None);
    }

    #[test]
    fn a_miss_rescans_at_most_every_30_seconds() {
        let mut policy = RescanPolicy::default();
        let start = Instant::now();
        policy.started(start);
        assert!(
            !policy.miss(start + Duration::from_secs(40)),
            "not while the first scan runs"
        );
        policy.finished();
        assert!(!policy.miss(start + Duration::from_secs(10)), "the index is 10 s old");
        assert!(policy.miss(start + Duration::from_secs(30)));
        policy.finished();
        assert!(!policy.miss(start + Duration::from_secs(45)));
        assert!(!policy.miss(start + Duration::from_secs(59)));
        assert!(policy.miss(start + Duration::from_secs(61)));
        // A reload scans at once, but not twice at the same time.
        assert!(!policy.reload(start + Duration::from_secs(62)));
        policy.finished();
        assert!(policy.reload(start + Duration::from_secs(62)));
        policy.finished();
        assert!(!policy.miss(start + Duration::from_secs(70)));
    }

    #[test]
    fn window_icon_sizes_are_checked() {
        let params = |size, scale| WindowIconParams {
            id: "x".into(),
            size,
            scale,
        };
        assert_eq!(requested_px(&params(48, 1.5)).unwrap(), 72);
        assert_eq!(requested_px(&params(8, 1.0)).unwrap(), 8);
        assert_eq!(requested_px(&params(256, 4.0)).unwrap(), 1024);
        assert!(requested_px(&params(7, 1.0)).is_err());
        assert!(requested_px(&params(512, 4.0)).is_err());
        assert!(requested_px(&params(48, 0.5)).is_err());
        assert!(requested_px(&params(48, f64::NAN)).is_err());
    }
}
