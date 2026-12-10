//! Application icons for the titlebars: icon-theme lookup, PNG decoding, SVG rasterisation and
//! the `.desktop` file index that maps an xdg `app_id` to an icon name (and to the
//! application's name, which the compositor's own dialogs show).
//!
//! All of this runs on the CPU and touches the file system, so it is only ever done once per
//! (icon, size): [`IconLoader`] caches every result, including failures, and the compositor
//! keeps the returned [`Image`] as a GPU texture. The caches are dropped with
//! [`IconLoader::clear`] when the theme or icon size changes.
//!
//! * Theme lookup uses the `freedesktop-icons` crate (with its own lookup cache) in the
//!   configured theme, then in `hicolor`, `Adwaita` and `breeze` as fallbacks.
//! * PNGs are decoded at their native size (the GPU scales them; lookups ask for a size at
//!   least as large as needed). SVGs are rasterised with resvg to exactly the requested size.
//! * The desktop-file index is one pass over the `applications/` directories of the XDG data
//!   dirs (plus flatpak exports), reading only the `Icon`, `Name` and `StartupWMClass` keys of
//!   each `[Desktop Entry]`. Skarn builds it on the icon thread (`skarn-icons`,
//!   [`crate::ipc::icons`]) and shares it with the loader ([`IconLoader::set_index`]), so the
//!   titlebars and the IPC's icon descriptors match windows to the same entries and the main
//!   thread never scans. Without that thread (the previews and the tests) the loader scans on
//!   first use.
//! * [`chain`] is the order a window's icon sources are tried in (02 §14.1), for the titlebar
//!   and the IPC alike.

use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::Instant,
};

use resvg::{tiny_skia, usvg};
use skarn_ipc::model::IconSourceKind;

use super::image::Image;

/// Themes tried after the configured one, in order.
const FALLBACK_THEMES: [&str; 3] = ["hicolor", "Adwaita", "breeze"];

/// Loads and caches icons.
/// Upper bound on the entries of each lookup cache (results and misses).
const MAX_CACHE_ENTRIES: usize = 512;

pub struct IconLoader {
    theme: String,
    index: Option<Arc<DesktopIndex>>,
    /// The icon thread builds the index and hands it over: no scan here meanwhile.
    awaiting_index: bool,
    named: HashMap<(String, u32), Option<Arc<Image>>>,
}

impl IconLoader {
    /// `theme` is the icon theme's directory name (`breeze-dark`, `Papirus`) from the config;
    /// `None` detects it once from `gsettings` (GNOME/GTK), then `~/.config/kdeglobals`
    /// (Plasma), else `hicolor`. Does not scan anything yet.
    pub fn new(theme: Option<String>) -> IconLoader {
        let theme = theme
            .map(|name| name.trim().to_owned())
            .filter(|name| !name.is_empty())
            .or_else(detect_theme)
            .unwrap_or_else(|| "hicolor".to_owned());
        IconLoader {
            theme,
            index: None,
            awaiting_index: false,
            named: HashMap::new(),
        }
    }

    /// The icon theme in use.
    pub fn theme(&self) -> &str {
        &self.theme
    }

    /// Loads a theme icon (or an absolute `.png`/`.svg` path) suitable for about `size_px`
    /// pixels. PNGs keep their native size, SVGs are rendered at exactly `size_px`. Results,
    /// including misses, are cached.
    pub fn load_named(&mut self, name: &str, size_px: u32) -> Option<Arc<Image>> {
        if let Some(cached) = self.cached(name, size_px) {
            return cached;
        }
        let image = load_icon_file(name, size_px, &self.theme).map(Arc::new);
        if image.is_none() {
            tracing::debug!(name, size_px, theme = %self.theme, "icon not found");
        }
        self.insert_named(name, size_px, image.clone());
        image
    }

    /// What an earlier lookup of `name` at `size_px` found (`Some(None)`: a miss), without
    /// looking anything up: the panel's and the titlebars' way in, which leave the looking up to
    /// the `skarn-ui-raster` thread (02 §5.3).
    pub fn cached(&self, name: &str, size_px: u32) -> Option<Option<Arc<Image>>> {
        self.named.get(&(name.to_owned(), size_px)).cloned()
    }

    /// Caches what a lookup of `name` at `size_px` found, here or on the `skarn-ui-raster`
    /// thread.
    pub fn insert_named(&mut self, name: &str, size_px: u32, image: Option<Arc<Image>>) {
        if self.named.len() >= MAX_CACHE_ENTRIES {
            // Keys come from clients (icon names, app ids): never let them grow the caches
            // without bound. Dropping everything is fine, the next lookups refill it.
            self.named.clear();
        }
        self.named.insert((name.to_owned(), size_px), image);
    }

    /// The name of the application with the given xdg `app_id`, from its `.desktop` file (see
    /// [`DesktopIndex::name_for`]). `None` while the icon thread is still building the index.
    pub fn app_name(&mut self, app_id: &str) -> Option<String> {
        self.index()?.name_for(app_id).map(str::to_owned)
    }

    /// The desktop-file index: the one the icon thread built, else (when no icon thread will
    /// hand one over) a scan on first use. `None` while the icon thread is building it.
    pub fn index(&mut self) -> Option<Arc<DesktopIndex>> {
        if self.index.is_none() && !self.awaiting_index {
            self.index = Some(Arc::new(DesktopIndex::scan(&DesktopIndex::default_dirs())));
        }
        self.index.clone()
    }

    /// The icon thread will hand the index over ([`IconLoader::set_index`]): until then
    /// desktop entries match nothing, and nothing is scanned on the calling thread.
    pub fn await_index(&mut self) {
        self.awaiting_index = true;
    }

    /// Uses `index` from now on (a fresh scan of the icon thread). Cached images are kept: the
    /// names they were looked up by did not change, only which entry an app id finds.
    pub fn set_index(&mut self, index: Arc<DesktopIndex>) {
        self.index = Some(index);
    }

    /// Uses the index of `other` (and waits for the icon thread's when `other` does).
    pub fn share_index_of(&mut self, other: &IconLoader) {
        self.index = other.index.clone();
        self.awaiting_index = other.awaiting_index;
    }

    /// Drops every cached image. The desktop-file index is kept: it depends on neither the
    /// theme nor the icon size.
    pub fn clear(&mut self) {
        self.named.clear();
    }
}

/// Finds the file for an icon name: an absolute path as is, otherwise a lookup in `theme` and
/// the fallback themes. Blocks on the file system.
pub fn find_icon(name: &str, size_px: u32, theme: &str) -> Option<PathBuf> {
    if name.is_empty() {
        return None;
    }
    let path = Path::new(name);
    if path.is_absolute() {
        return path.is_file().then(|| path.to_path_buf());
    }
    theme_lookup(name, size_px, theme)
}

/// The mark of the protocol a window speaks: what stands for a window that has no icon of its
/// own where it is told by its icon alone (a cell of the opened apps, which would be empty).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ProtocolIcon {
    Wayland,
    X11,
}

impl ProtocolIcon {
    /// The mark of a window that is an X11 one (`xwayland`) or a Wayland one.
    pub fn of_window(xwayland: bool) -> ProtocolIcon {
        if xwayland {
            ProtocolIcon::X11
        } else {
            ProtocolIcon::Wayland
        }
    }

    /// The name the loaders know it by ([`load_icon_file`]), so that it is looked up, cached and
    /// taken off the main thread as any named icon is. No theme has an icon of this name.
    pub fn reserved_name(self) -> &'static str {
        match self {
            ProtocolIcon::Wayland => "skarn-protocol-wayland",
            ProtocolIcon::X11 => "skarn-protocol-x11",
        }
    }

    /// The mark `name` is the reserved name of.
    fn of_reserved_name(name: &str) -> Option<ProtocolIcon> {
        [ProtocolIcon::Wayland, ProtocolIcon::X11]
            .into_iter()
            .find(|mark| mark.reserved_name() == name)
    }

    /// The names icon themes have it under, best first.
    pub fn theme_names(self) -> &'static [&'static str] {
        match self {
            ProtocolIcon::Wayland => &["wayland"],
            ProtocolIcon::X11 => &["xorg", "x11"],
        }
    }

    /// Skarn's own picture of it (`data/icons`), for a theme that has none.
    pub fn builtin(self) -> &'static [u8] {
        match self {
            ProtocolIcon::Wayland => include_bytes!("../../data/icons/wayland.svg"),
            ProtocolIcon::X11 => include_bytes!("../../data/icons/x11.svg"),
        }
    }

    /// Its image for a slot of `size_px` pixels: the icon theme's (in `theme`, then the fallback
    /// themes), else Skarn's own, which is always there. Blocks on the file system.
    pub fn load(self, size_px: u32, theme: &str) -> Option<Image> {
        self.theme_names()
            .iter()
            .find_map(|name| theme_lookup(name, size_px, theme).and_then(|path| load_file(&path, size_px)))
            .or_else(|| match render_svg(self.builtin(), size_px.max(1)) {
                Ok(image) => Some(image),
                Err(err) => {
                    tracing::warn!(mark = ?self, err, "cannot rasterise a built-in icon");
                    None
                }
            })
    }
}

/// The image of the icon `name` for about `size_px` pixels: the file [`find_icon`] finds,
/// decoded ([`load_file`]); for a protocol mark's reserved name, [`ProtocolIcon::load`]. Blocks
/// on the file system.
pub fn load_icon_file(name: &str, size_px: u32, theme: &str) -> Option<Image> {
    match ProtocolIcon::of_reserved_name(name) {
        Some(mark) => mark.load(size_px, theme),
        None => find_icon(name, size_px, theme).and_then(|path| load_file(&path, size_px)),
    }
}

/// Finds the file of the theme icon `name` for about `size_px` pixels in `theme`, then in the
/// fallback themes. Blocks on the file system (the lookup cache of `freedesktop-icons` makes
/// repeated lookups cheap).
pub fn theme_lookup(name: &str, size_px: u32, theme: &str) -> Option<PathBuf> {
    if name.is_empty() || name.contains('/') {
        return None;
    }
    let size = size_px.clamp(1, u16::MAX as u32) as u16;
    std::iter::once(theme)
        .chain(FALLBACK_THEMES.into_iter().filter(|fallback| *fallback != theme))
        .find_map(|theme| {
            freedesktop_icons::lookup(name)
                .with_size(size)
                .with_scale(1)
                .with_theme(theme)
                .with_cache()
                .find()
        })
}

/// The user's icon theme directory name from `gsettings` (what GTK apps use) or from the
/// `[Icons] Theme=` entry of `~/.config/kdeglobals` (Plasma). Note that
/// `freedesktop_icons::default_theme_gtk` returns the theme's display name (`Breeze Dark`)
/// whereas lookups need the directory name (`breeze-dark`), so it is not used.
fn detect_theme() -> Option<String> {
    let from_gsettings = std::process::Command::new("gsettings")
        .args(["get", "org.gnome.desktop.interface", "icon-theme"])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .map(|name| name.trim().trim_matches('\'').to_owned())
        .filter(|name| !name.is_empty());
    if let Some(name) = from_gsettings {
        tracing::debug!(theme = %name, "icon theme from gsettings");
        return Some(name);
    }
    let config_home = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))?;
    let contents = fs::read_to_string(config_home.join("kdeglobals")).ok()?;
    let mut in_icons = false;
    for line in contents.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_icons = line == "[Icons]";
        } else if in_icons {
            if let Some(name) = line.strip_prefix("Theme=").map(str::trim).filter(|n| !n.is_empty()) {
                tracing::debug!(theme = name, "icon theme from kdeglobals");
                return Some(name.to_owned());
            }
        }
    }
    None
}

/// Reads and decodes an icon file by extension: a PNG at its own size, an SVG rendered at
/// `size_px`.
pub fn load_file(path: &Path, size_px: u32) -> Option<Image> {
    #[cfg(test)]
    loads::record(path);
    let ext = path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    let read = || match fs::read(path) {
        Ok(bytes) => Some(bytes),
        Err(err) => {
            tracing::warn!(path = %path.display(), %err, "cannot read icon");
            None
        }
    };
    let decoded = match ext.as_str() {
        "png" => decode_png(&read()?),
        "svg" => render_svg(&read()?, size_px),
        other => {
            tracing::debug!(path = %path.display(), "unsupported icon format {other:?}");
            return None;
        }
    };
    match decoded {
        Ok(image) => Some(image),
        Err(err) => {
            tracing::warn!(path = %path.display(), err, "cannot decode icon");
            None
        }
    }
}

/// Decodes a PNG into a premultiplied `ARGB8888` image (memory order B, G, R, A). Every colour
/// type and bit depth is accepted: the decoder expands palettes, low bit depths and `tRNS`
/// transparency and strips 16-bit samples to 8.
pub fn decode_png(bytes: &[u8]) -> Result<Image, String> {
    use png::{BitDepth, ColorType, Transformations};

    let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    decoder.set_transformations(Transformations::normalize_to_color8());
    decoder.set_ignore_text_chunk(true);
    let mut reader = decoder.read_info().map_err(|e| e.to_string())?;
    let size = reader.output_buffer_size().ok_or("PNG too large")?;
    let mut data = vec![0u8; size];
    let info = reader.next_frame(&mut data).map_err(|e| e.to_string())?;
    let (color, depth) = reader.output_color_type();
    if depth != BitDepth::Eight {
        return Err(format!("unexpected PNG output depth {depth:?}"));
    }
    let (width, height) = (info.width, info.height);
    let stride = info.line_size;
    let data = &data[..stride * height as usize];
    let mut image = Image::new(width, height);
    let premul = |c: u8, a: u8| ((c as u32 * a as u32 + 127) / 255) as u8;
    for (src_row, dst_row) in data
        .chunks_exact(stride)
        .zip(image.pixels.chunks_exact_mut(width as usize * 4))
    {
        match color {
            ColorType::Rgba => {
                for (s, d) in src_row.chunks_exact(4).zip(dst_row.chunks_exact_mut(4)) {
                    let a = s[3];
                    d[0] = premul(s[2], a);
                    d[1] = premul(s[1], a);
                    d[2] = premul(s[0], a);
                    d[3] = a;
                }
            }
            ColorType::Rgb => {
                for (s, d) in src_row.chunks_exact(3).zip(dst_row.chunks_exact_mut(4)) {
                    d.copy_from_slice(&[s[2], s[1], s[0], 255]);
                }
            }
            ColorType::GrayscaleAlpha => {
                for (s, d) in src_row.chunks_exact(2).zip(dst_row.chunks_exact_mut(4)) {
                    let g = premul(s[0], s[1]);
                    d.copy_from_slice(&[g, g, g, s[1]]);
                }
            }
            ColorType::Grayscale => {
                for (s, d) in src_row.iter().zip(dst_row.chunks_exact_mut(4)) {
                    d.copy_from_slice(&[*s, *s, *s, 255]);
                }
            }
            ColorType::Indexed => return Err("palette PNG was not expanded".into()),
        }
    }
    Ok(image)
}

/// Rasterises SVG data into a `size` x `size` premultiplied image; the drawing is scaled to fit
/// and centred on a transparent background.
pub fn render_svg(bytes: &[u8], size: u32) -> Result<Image, String> {
    render_svg_fit(bytes, size, size, SvgFit::Contain)
}

/// How [`render_svg_fit`] fits a drawing into its image.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SvgFit {
    /// Scaled to cover the image, centred, the overflow cut.
    Cover,
    /// Scaled to fit inside the image, centred on transparency.
    Contain,
    /// Scaled to the image in each direction on its own.
    Stretch,
}

/// Rasterises SVG data into a `width` x `height` premultiplied image, the drawing fitted as
/// `fit` says.
pub fn render_svg_fit(bytes: &[u8], width: u32, height: u32, fit: SvgFit) -> Result<Image, String> {
    if width == 0 || height == 0 {
        return Err("zero icon size".into());
    }
    let tree = usvg::Tree::from_data(bytes, &usvg::Options::default()).map_err(|e| e.to_string())?;
    let svg_size = tree.size();
    let (w, h) = (svg_size.width(), svg_size.height());
    if !(w > 0.0 && h > 0.0) {
        return Err("SVG has no size".into());
    }
    let (sx, sy) = (width as f32 / w, height as f32 / h);
    let (sx, sy) = match fit {
        SvgFit::Cover => (sx.max(sy), sx.max(sy)),
        SvgFit::Contain => (sx.min(sy), sx.min(sy)),
        SvgFit::Stretch => (sx, sy),
    };
    let tx = (width as f32 - w * sx) / 2.0;
    let ty = (height as f32 - h * sy) / 2.0;
    let transform = tiny_skia::Transform::from_scale(sx, sy).post_translate(tx, ty);
    let mut pixmap = tiny_skia::Pixmap::new(width, height).ok_or("cannot allocate pixmap")?;
    resvg::render(&tree, transform, &mut pixmap.as_mut());
    // tiny-skia is premultiplied R, G, B, A; we want B, G, R, A.
    let mut pixels = pixmap.take();
    for p in pixels.chunks_exact_mut(4) {
        p.swap(0, 2);
    }
    Ok(Image { width, height, pixels })
}

/// Which thread read which icon file, for the tests that check the panel and the titlebars never
/// read one on the thread that asked (02 §5.3).
#[cfg(test)]
pub(crate) mod loads {
    use std::{
        path::{Path, PathBuf},
        sync::Mutex,
    };

    static LOADS: Mutex<Vec<(PathBuf, Option<String>)>> = Mutex::new(Vec::new());

    pub(super) fn record(path: &Path) {
        let thread = std::thread::current().name().map(str::to_owned);
        LOADS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((path.to_path_buf(), thread));
    }

    /// The names of the threads that read `path`, in order (`None`: an unnamed thread).
    pub(crate) fn threads_of(path: &Path) -> Vec<Option<String>> {
        let loads = LOADS.lock().unwrap_or_else(|e| e.into_inner());
        loads
            .iter()
            .filter(|(read, _)| read == path)
            .map(|(_, thread)| thread.clone())
            .collect()
    }
}

/// What we keep of one `.desktop` file.
#[derive(Debug, Clone)]
struct DesktopEntry {
    /// Desktop file id without `.desktop`, subdirectories joined with `-` (`kde-org.kde.foo`).
    id: String,
    /// The file itself (the IPC's `desktop_file`).
    path: PathBuf,
    /// File stem (no directory, no `.desktop`).
    stem: String,
    /// `Icon=` value.
    icon: Option<String>,
    /// `Name=` value (the untranslated one), escapes resolved.
    name: Option<String>,
    /// `StartupWMClass=` value, lower-cased.
    wm_class: Option<String>,
}

/// An index of the `.desktop` files that carry an `Icon=` or a `Name=`, in data-dir priority
/// order. Plain data (`Send + Sync`): the icon thread builds it and the main thread reads it
/// through an `Arc`.
#[derive(Debug, Default)]
pub struct DesktopIndex {
    entries: Vec<DesktopEntry>,
}

impl DesktopIndex {
    /// The `applications/` directories of the XDG data dirs and flatpak exports, highest
    /// priority first.
    pub fn default_dirs() -> Vec<PathBuf> {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let mut dirs = Vec::new();
        match std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
            Some(dir) => dirs.push(PathBuf::from(dir)),
            None => {
                if let Some(home) = &home {
                    dirs.push(home.join(".local/share"));
                }
            }
        }
        match std::env::var("XDG_DATA_DIRS") {
            Ok(list) if !list.trim().is_empty() => {
                dirs.extend(list.split(':').filter(|d| !d.is_empty()).map(PathBuf::from));
            }
            _ => dirs.extend(["/usr/local/share", "/usr/share"].map(PathBuf::from)),
        }
        if let Some(home) = &home {
            dirs.push(home.join(".local/share/flatpak/exports/share"));
        }
        dirs.push(PathBuf::from("/var/lib/flatpak/exports/share"));
        let mut result: Vec<PathBuf> = Vec::new();
        for dir in dirs {
            let apps = dir.join("applications");
            if !result.contains(&apps) {
                result.push(apps);
            }
        }
        result
    }

    /// Scans the given `applications/` directories (each plus one level of subdirectories).
    pub fn scan(dirs: &[PathBuf]) -> DesktopIndex {
        let start = Instant::now();
        let mut entries = Vec::new();
        for dir in dirs {
            let Ok(read) = fs::read_dir(dir) else {
                continue;
            };
            let mut paths: Vec<PathBuf> = read.flatten().map(|e| e.path()).collect();
            paths.sort();
            for path in paths {
                if path.is_dir() {
                    if let Ok(sub) = fs::read_dir(&path) {
                        let mut sub_paths: Vec<PathBuf> = sub.flatten().map(|e| e.path()).collect();
                        sub_paths.sort();
                        let prefix = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
                        for sub_path in sub_paths {
                            if let Some(entry) = parse_desktop_file(&sub_path, prefix) {
                                entries.push(entry);
                            }
                        }
                    }
                } else if let Some(entry) = parse_desktop_file(&path, "") {
                    entries.push(entry);
                }
            }
        }
        tracing::debug!(
            entries = entries.len(),
            dirs = dirs.len(),
            elapsed_ms = start.elapsed().as_millis() as u64,
            "desktop file index built"
        );
        DesktopIndex { entries }
    }

    /// Number of indexed entries (those with an icon or a name).
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The `Icon=` of the best matching desktop file for `app_id`.
    ///
    /// Tries, in order: the exact desktop id, the id case-insensitively, `StartupWMClass`, the
    /// last segment of a reverse-DNS id (`org.kde.dolphin` -> `dolphin.desktop`), the last
    /// segment of the desktop file's name (`dolphin` -> `org.kde.dolphin.desktop`); then the
    /// same again with a `.desktop` suffix or a trailing `-suffix` removed from the id.
    #[cfg_attr(not(test), allow(dead_code))] // Windows resolve their entry (`resolve`).
    pub fn icon_for(&self, app_id: &str) -> Option<&str> {
        self.lookup(app_id, |entry| entry.icon.as_deref())
    }

    /// The entry of a window's application (02 §14.3): the first candidate that matches wins.
    /// A [`Candidate::Exact`] matches only the desktop id itself (a sandbox's app id: Flatpak
    /// exports the application's desktop file under that id, and a client cannot forge it); a
    /// [`Candidate::Heuristic`] matches like [`DesktopIndex::icon_for`]. Entries with an icon
    /// are preferred: only when no candidate finds one is an entry with just a name taken.
    pub fn resolve(&self, candidates: &[Candidate<'_>]) -> Option<DesktopMatch<'_>> {
        let find = |usable: &dyn Fn(&DesktopEntry) -> bool| {
            candidates.iter().find_map(|candidate| match *candidate {
                Candidate::Exact(id) => {
                    let id = id.trim();
                    let id = id.strip_suffix(".desktop").unwrap_or(id);
                    self.entries
                        .iter()
                        .find(|entry| !id.is_empty() && entry.id == id && usable(entry))
                }
                Candidate::Heuristic(app_id) => self.lookup_entry(app_id, usable),
            })
        };
        find(&|entry| entry.icon.is_some())
            .or_else(|| find(&|_| true))
            .map(|entry| DesktopMatch {
                id: format!("{}.desktop", entry.id),
                path: &entry.path,
                icon: entry.icon.as_deref(),
                name: entry.name.as_deref(),
            })
    }

    /// The `Name=` of the best matching desktop file for `app_id` (`Firefox` for `firefox`),
    /// matched like [`DesktopIndex::icon_for`] among the files that have a name. The
    /// untranslated name: the compositor's dialogs are in English.
    pub fn name_for(&self, app_id: &str) -> Option<&str> {
        self.lookup(app_id, |entry| entry.name.as_deref())
    }

    /// The `field` of the best matching entry that has one (see [`DesktopIndex::icon_for`]).
    fn lookup<'a>(&'a self, app_id: &str, field: impl Fn(&'a DesktopEntry) -> Option<&'a str>) -> Option<&'a str> {
        self.lookup_with(app_id, &field)
    }

    /// The best matching entry for which `usable` holds.
    fn lookup_entry(&self, app_id: &str, usable: &dyn Fn(&DesktopEntry) -> bool) -> Option<&DesktopEntry> {
        self.lookup_with(app_id, &|entry| usable(entry).then_some(entry))
    }

    /// The first `field` of an entry matching `app_id`, by the steps of
    /// [`DesktopIndex::icon_for`].
    fn lookup_with<'a, T>(&'a self, app_id: &str, field: &dyn Fn(&'a DesktopEntry) -> Option<T>) -> Option<T> {
        let app_id = app_id.trim();
        if app_id.is_empty() {
            return None;
        }
        let mut candidates: Vec<&str> = vec![app_id];
        if let Some(stripped) = app_id.strip_suffix(".desktop") {
            candidates.push(stripped);
        }
        if let Some((head, _)) = app_id.rsplit_once('-') {
            if !head.is_empty() {
                candidates.push(head);
            }
        }
        candidates.into_iter().find_map(|candidate| self.find(candidate, field))
    }

    fn find<'a, T>(&'a self, id: &str, field: &dyn Fn(&'a DesktopEntry) -> Option<T>) -> Option<T> {
        let lower = id.to_ascii_lowercase();
        let last_segment = |s: &str| s.rsplit('.').next().unwrap_or(s).to_owned();
        let last = last_segment(&lower);
        if last.is_empty() {
            return None;
        }
        let steps: [&dyn Fn(&DesktopEntry) -> bool; 5] = [
            &|e| e.id == id || e.stem == id,
            &|e| e.stem.eq_ignore_ascii_case(&lower) || e.id.eq_ignore_ascii_case(&lower),
            &|e| e.wm_class.as_deref() == Some(lower.as_str()),
            // `org.kde.dolphin` matches `dolphin.desktop` ...
            &|e| e.stem.eq_ignore_ascii_case(&last),
            // ... and `dolphin` or `com.other.Dolphin` match `org.kde.dolphin.desktop`.
            &|e| last_segment(&e.stem).eq_ignore_ascii_case(&last),
        ];
        steps
            .iter()
            .find_map(|matches| self.entries.iter().filter(|e| matches(e)).find_map(field))
    }
}

/// What [`DesktopIndex::resolve`] looks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Candidate<'a> {
    /// A desktop id that only matches itself (with or without `.desktop`).
    Exact(&'a str),
    /// An application id matched by the index's heuristics.
    Heuristic(&'a str),
}

/// The desktop entry a window's application is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DesktopMatch<'a> {
    /// The desktop id with `.desktop` (`org.mozilla.firefox.desktop`).
    pub id: String,
    /// The `.desktop` file.
    pub path: &'a Path,
    /// `Icon=`: a theme name or an absolute path.
    pub icon: Option<&'a str>,
    /// `Name=`, untranslated.
    pub name: Option<&'a str>,
}

/// What a window offers for its icon, for [`chain`]: the `xdg_toplevel_icon_v1` state and the
/// application id of a Wayland window, or the class of an X11 window and whether its
/// `_NET_WM_ICON` has pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IconFacts<'a> {
    /// The toplevel icon's name.
    pub toplevel_name: Option<&'a str>,
    /// The toplevel icon has pixel buffers.
    pub has_buffers: bool,
    /// The xdg app id (for an X11 window, what [`crate::window::app_id`] says).
    pub app_id: &'a str,
    /// The app id of the sandbox the client connected through (Flatpak's security context).
    pub sandbox_app_id: Option<&'a str>,
    /// `WM_CLASS` class and instance of an X11 window; `None` for a Wayland window.
    pub x11_class: Option<(&'a str, &'a str)>,
    /// The X11 window's `_NET_WM_ICON` has usable images.
    pub has_x11_pixels: bool,
}

/// A desktop entry's `Icon=`, told apart.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntryIcon<'a> {
    /// A theme icon name.
    Name(&'a str),
    /// An absolute path to an image file.
    File(&'a str),
}

impl<'a> EntryIcon<'a> {
    /// `Icon=` as a name or an absolute file; a relative path is neither (it has no meaning
    /// outside the program that wrote it).
    pub fn of(icon: &'a str) -> Option<EntryIcon<'a>> {
        let icon = icon.trim();
        if icon.is_empty() {
            None
        } else if Path::new(icon).is_absolute() {
            Some(EntryIcon::File(icon))
        } else if icon.contains('/') {
            None
        } else {
            Some(EntryIcon::Name(icon))
        }
    }

    /// The name or the path, as the loader takes either.
    pub fn as_str(&self) -> &'a str {
        match *self {
            EntryIcon::Name(text) | EntryIcon::File(text) => text,
        }
    }
}

/// Where a window's icon comes from (02 §14.1): the sources that can give it pixels, best first,
/// and what the descriptor names.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Chain<'a> {
    /// The sources to try, in order; empty when the window has no icon at all.
    pub order: Vec<IconSourceKind>,
    /// The toplevel icon's name, when it is usable (a theme name, not a path).
    pub toplevel_name: Option<&'a str>,
    /// The desktop entry of the application, whether or not the icon comes from it.
    pub entry: Option<DesktopMatch<'a>>,
    /// The entry's `Icon=`, when usable.
    pub entry_icon: Option<EntryIcon<'a>>,
    /// An entry was looked for and none matched: the index may be older than the application.
    pub missed: bool,
}

impl Chain<'_> {
    /// The source the descriptor reports: the first to try.
    pub fn source(&self) -> IconSourceKind {
        self.order.first().copied().unwrap_or(IconSourceKind::None)
    }
}

/// The icon chain of a window (02 §14.1). A Wayland window: the toplevel icon's name (a name
/// containing `/` is not followed), its buffers, then the desktop entry of the sandbox's app id
/// (exactly) or of the app id (heuristically). An X11 window: the desktop entry of its class,
/// then of its instance (theme icons scale and are usually better than the small bitmaps of
/// `_NET_WM_ICON`), then its own pixels. `index` is `None` until the icon thread built it: then
/// no entry matches, and nothing counts as a miss.
pub fn chain<'a>(facts: &IconFacts<'a>, index: Option<&'a DesktopIndex>) -> Chain<'a> {
    let mut candidates = Vec::new();
    match facts.x11_class {
        Some((class, instance)) => {
            candidates.extend(
                [class, instance]
                    .into_iter()
                    .filter(|id| !id.trim().is_empty())
                    .map(Candidate::Heuristic),
            );
        }
        None => {
            if let Some(id) = facts.sandbox_app_id.filter(|id| !id.trim().is_empty()) {
                candidates.push(Candidate::Exact(id));
            }
            if !facts.app_id.trim().is_empty() {
                candidates.push(Candidate::Heuristic(facts.app_id));
            }
        }
    }
    let entry = index.and_then(|index| index.resolve(&candidates));
    let missed = index.is_some() && entry.is_none() && !candidates.is_empty();
    let entry_icon = entry.as_ref().and_then(|entry| entry.icon).and_then(EntryIcon::of);
    let toplevel_name = facts
        .toplevel_name
        .filter(|name| !name.trim().is_empty() && !name.contains('/'));

    let mut order = Vec::new();
    let mut push = |kind: IconSourceKind, usable: bool| {
        if usable {
            order.push(kind);
        }
    };
    if facts.x11_class.is_some() {
        push(IconSourceKind::DesktopEntry, entry_icon.is_some());
        push(IconSourceKind::X11, facts.has_x11_pixels);
    } else {
        push(IconSourceKind::ToplevelName, toplevel_name.is_some());
        push(IconSourceKind::ToplevelBuffer, facts.has_buffers);
        push(IconSourceKind::DesktopEntry, entry_icon.is_some());
    }
    Chain {
        order,
        toplevel_name,
        entry,
        entry_icon,
        missed,
    }
}

/// Premultiplies straight RGBA8 pixels (`_NET_WM_ICON`'s, once parsed) into an [`Image`].
pub fn image_from_straight_rgba(width: u32, height: u32, rgba: &[u8]) -> Image {
    let mut image = Image::new(width, height);
    let premul = |c: u8, a: u8| ((c as u32 * a as u32 + 127) / 255) as u8;
    for (s, d) in rgba.chunks_exact(4).zip(image.pixels.chunks_exact_mut(4)) {
        let a = s[3];
        d.copy_from_slice(&[premul(s[2], a), premul(s[1], a), premul(s[0], a), a]);
    }
    image
}

/// A `.desktop` string value with its escapes (`\s`, `\n`, `\t`, `\r`, `\\`) resolved. The
/// value is a one-line label, so the line breaks and tabs become spaces.
fn unescape_value(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('s' | 'n' | 't' | 'r') => out.push(' '),
            Some('\\') => out.push('\\'),
            // Not an escape of a string value: kept as written.
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    out
}

/// Parses the `[Desktop Entry]` group of one `.desktop` file. `prefix` is the subdirectory
/// name (joined to the id with `-`) or empty. Files with neither an `Icon=` nor a `Name=`
/// yield `None`.
fn parse_desktop_file(path: &Path, prefix: &str) -> Option<DesktopEntry> {
    let stem = path
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(|n| n.strip_suffix(".desktop"))?;
    if !path.is_file() {
        return None;
    }
    let contents = match fs::read_to_string(path) {
        Ok(contents) => contents,
        Err(err) => {
            tracing::debug!(path = %path.display(), %err, "cannot read desktop file");
            return None;
        }
    };
    let mut in_entry = false;
    let mut seen_entry = false;
    let mut icon = None;
    let mut name = None;
    let mut wm_class = None;
    for line in contents.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            if seen_entry {
                break; // Left the [Desktop Entry] group; nothing else is relevant.
            }
            in_entry = line == "[Desktop Entry]";
            seen_entry = in_entry;
            continue;
        }
        if !in_entry || line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        match key.trim_end() {
            "Icon" => icon = Some(value.trim().to_owned()).filter(|v| !v.is_empty()),
            // `Name[de]=` and the other translations are keys of their own.
            "Name" => name = Some(unescape_value(value.trim()).trim().to_owned()).filter(|v| !v.is_empty()),
            "StartupWMClass" => {
                wm_class = Some(value.trim().to_ascii_lowercase()).filter(|v| !v.is_empty());
            }
            _ => {}
        }
    }
    if icon.is_none() && name.is_none() {
        return None;
    }
    let id = if prefix.is_empty() {
        stem.to_owned()
    } else {
        format!("{prefix}-{stem}")
    };
    Some(DesktopEntry {
        id,
        path: path.to_path_buf(),
        stem: stem.to_owned(),
        icon,
        name,
        wm_class,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A window nothing gives an icon is shown by the mark of its protocol: the icon theme's,
    /// and Skarn's own where no theme has one, so that there always is one.
    #[test]
    fn the_protocol_marks_are_always_there() {
        for mark in [ProtocolIcon::Wayland, ProtocolIcon::X11] {
            // Skarn's own picture: a square of the size asked for, most of it filled.
            for size in [16, 24, 36, 96] {
                let image = render_svg(mark.builtin(), size).expect("the built-in picture renders");
                assert_eq!((image.width, image.height), (size, size));
                let opaque = image.pixels.chunks_exact(4).filter(|pixel| pixel[3] == 255).count();
                assert!(opaque * 2 > (size * size) as usize, "{mark:?} at {size}: {opaque} opaque pixels");
            }
            assert_eq!(ProtocolIcon::of_reserved_name(mark.reserved_name()), Some(mark));
            // By its reserved name, as the loaders take it, in a theme that does not exist: a
            // fallback theme's where this machine has one, else Skarn's own.
            let image = load_icon_file(mark.reserved_name(), 24, "skarn-no-such-theme").expect("always an image");
            assert!(!image.is_empty());
            // The name is no file's and no theme's.
            assert!(find_icon(mark.reserved_name(), 24, "hicolor").is_none());
        }
        assert_eq!(ProtocolIcon::of_window(false), ProtocolIcon::Wayland);
        assert_eq!(ProtocolIcon::of_window(true), ProtocolIcon::X11);
        assert_eq!(ProtocolIcon::of_reserved_name("wayland"), None);
        let own = |mark: ProtocolIcon| render_svg(mark.builtin(), 24).unwrap().pixels;
        assert_ne!(own(ProtocolIcon::Wayland), own(ProtocolIcon::X11), "one is told from the other");
        // Any other name is looked up as it was.
        assert!(load_icon_file("skarn-no-such-icon", 24, "hicolor").is_none());
    }

    fn encode_png(width: u32, height: u32, color: png::ColorType, depth: png::BitDepth, data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut out, width, height);
            encoder.set_color(color);
            encoder.set_depth(depth);
            let mut writer = encoder.write_header().unwrap();
            writer.write_image_data(data).unwrap();
        }
        out
    }

    #[test]
    fn decodes_rgba_png_premultiplied_in_bgra_order() {
        let bytes = encode_png(
            2,
            2,
            png::ColorType::Rgba,
            png::BitDepth::Eight,
            &[
                255, 0, 0, 255, // opaque red
                0, 255, 0, 128, // half transparent green
                0, 0, 255, 0, // fully transparent blue
                200, 100, 50, 128, // half transparent mix
            ],
        );
        let image = decode_png(&bytes).unwrap();
        assert_eq!((image.width, image.height), (2, 2));
        assert_eq!(&image.pixels[0..4], &[0, 0, 255, 255]);
        assert_eq!(&image.pixels[4..8], &[0, 128, 0, 128]);
        assert_eq!(&image.pixels[8..12], &[0, 0, 0, 0]);
        assert_eq!(&image.pixels[12..16], &[25, 50, 100, 128]);
    }

    #[test]
    fn decodes_other_png_colour_types() {
        let gray = encode_png(2, 1, png::ColorType::Grayscale, png::BitDepth::Eight, &[0, 200]);
        let image = decode_png(&gray).unwrap();
        assert_eq!(image.pixels, vec![0, 0, 0, 255, 200, 200, 200, 255]);

        let rgb16 = encode_png(
            1,
            1,
            png::ColorType::Rgb,
            png::BitDepth::Sixteen,
            &[0xff, 0xff, 0x80, 0x00, 0x00, 0x00],
        );
        let image = decode_png(&rgb16).unwrap();
        assert_eq!(image.pixels, vec![0, 0x80, 0xff, 255]);

        let ga = encode_png(1, 1, png::ColorType::GrayscaleAlpha, png::BitDepth::Eight, &[255, 128]);
        let image = decode_png(&ga).unwrap();
        assert_eq!(image.pixels, vec![128, 128, 128, 128]);

        assert!(decode_png(b"not a png").is_err());
        assert!(decode_png(&[]).is_err());
    }

    #[test]
    fn renders_svg_fitted_and_centred() {
        let svg = br##"<svg xmlns="http://www.w3.org/2000/svg" width="20" height="10" viewBox="0 0 20 10">
            <rect x="0" y="0" width="20" height="10" fill="#ff0000"/></svg>"##;
        let image = render_svg(svg, 16).unwrap();
        assert_eq!((image.width, image.height), (16, 16));
        let px = |x: u32, y: u32| &image.pixels[image.offset(x, y)..image.offset(x, y) + 4];
        assert_eq!(px(8, 8), &[0, 0, 255, 255], "centre is red");
        assert_eq!(px(0, 0), &[0, 0, 0, 0], "corner is transparent (2:1 drawing fitted in a square)");
        assert_eq!(px(15, 15), &[0, 0, 0, 0]);
        assert_eq!(px(0, 8), &[0, 0, 255, 255], "full width used");
        assert!(render_svg(b"<svg", 16).is_err());
        assert!(render_svg(svg, 0).is_err());
    }

    #[test]
    fn missing_icon_is_none_and_cached() {
        let mut loader = IconLoader::new(Some("hicolor".into()));
        assert_eq!(loader.theme(), "hicolor");
        assert!(loader.load_named("this-icon-does-not-exist-xyz", 32).is_none());
        assert!(loader.named.contains_key(&("this-icon-does-not-exist-xyz".to_owned(), 32)));
        assert!(loader.load_named("this-icon-does-not-exist-xyz", 32).is_none());
        assert!(loader.load_named("", 32).is_none());
        assert!(loader.load_named("/definitely/not/here.png", 32).is_none());
        loader.clear();
        assert!(loader.named.is_empty());
    }

    #[test]
    fn loads_absolute_png_path() {
        let dir = std::env::temp_dir().join(format!("skarn-icons-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("icon.png");
        fs::write(
            &file,
            encode_png(1, 1, png::ColorType::Rgba, png::BitDepth::Eight, &[0, 0, 255, 255]),
        )
        .unwrap();
        let mut loader = IconLoader::new(Some("hicolor".into()));
        let image = loader.load_named(file.to_str().unwrap(), 64).unwrap();
        assert_eq!((image.width, image.height), (1, 1));
        assert_eq!(&image.pixels[..], &[255, 0, 0, 255]);
        fs::remove_dir_all(&dir).unwrap();
    }

    /// `cargo test decor::icons::tests::system_probe -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn system_probe() {
        let start = Instant::now();
        let mut loader = IconLoader::new(None);
        println!("IconLoader::new: {:?}, theme {:?}", start.elapsed(), loader.theme());
        let start = Instant::now();
        let index = DesktopIndex::scan(&DesktopIndex::default_dirs());
        println!("index: {} entries in {:?} from {:?}", index.len(), start.elapsed(), DesktopIndex::default_dirs());
        for app_id in ["firefox", "org.kde.dolphin", "org.gnome.Nautilus", "Alacritty", "kitty", "code", "nothing-here"] {
            let start = Instant::now();
            let image = index.icon_for(app_id).and_then(|icon| loader.load_named(icon, 32));
            println!(
                "{app_id}: icon {:?} -> {:?} in {:?}",
                index.icon_for(app_id),
                image.as_ref().map(|i| (i.width, i.height)),
                start.elapsed()
            );
        }
        for name in ["folder", "window-close", "application-x-executable"] {
            let start = Instant::now();
            let image = loader.load_named(name, 24);
            println!(
                "{name}: {:?} in {:?} from {:?}",
                image.as_ref().map(|i| (i.width, i.height)),
                start.elapsed(),
                find_icon(name, 24, loader.theme())
            );
        }
    }

    #[test]
    fn desktop_index_matches_app_ids() {
        let dir = std::env::temp_dir().join(format!("skarn-desktop-{}", std::process::id()));
        let sub = dir.join("kde");
        fs::create_dir_all(&sub).unwrap();
        fs::write(
            dir.join("org.example.Foo.desktop"),
            "[Desktop Entry]\nName=Foo\nIcon=foo-icon\nStartupWMClass=FooClass\nNoDisplay=true\n\n[Desktop Action New]\nIcon=wrong\n",
        )
        .unwrap();
        fs::write(dir.join("noicon.desktop"), "[Desktop Entry]\nName=No icon\n").unwrap();
        fs::write(sub.join("bar.desktop"), "# comment\n[Desktop Entry]\nIcon = bar-icon \n").unwrap();
        fs::write(dir.join("garbage.desktop"), [0xff, 0xfe, 0x00]).unwrap();

        let index = DesktopIndex::scan(&[dir.clone(), PathBuf::from("/nonexistent/applications")]);
        // `noicon.desktop` is kept for its name.
        assert_eq!(index.len(), 3);
        assert_eq!(index.icon_for("org.example.Foo"), Some("foo-icon"));
        assert_eq!(index.icon_for("org.example.foo"), Some("foo-icon"));
        assert_eq!(index.icon_for("fooclass"), Some("foo-icon"));
        assert_eq!(index.icon_for("FooClass"), Some("foo-icon"));
        assert_eq!(index.icon_for("Foo"), Some("foo-icon"));
        assert_eq!(index.icon_for("foo"), Some("foo-icon"));
        assert_eq!(index.icon_for("com.other.FOO"), Some("foo-icon"));
        assert_eq!(index.icon_for("org.example.Foo.desktop"), Some("foo-icon"));
        assert_eq!(index.icon_for("org.example.Foo-1.2"), Some("foo-icon"));
        assert_eq!(index.icon_for("bar"), Some("bar-icon"));
        assert_eq!(index.icon_for("kde-bar"), Some("bar-icon"));
        assert_eq!(index.icon_for("noicon"), None);
        assert_eq!(index.icon_for("nothing"), None);
        assert_eq!(index.icon_for(""), None);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn desktop_index_names_app_ids() {
        let dir = std::env::temp_dir().join(format!("skarn-desktop-names-{}", std::process::id()));
        let sub = dir.join("kde");
        fs::create_dir_all(&sub).unwrap();
        fs::write(
            dir.join("org.example.Foo.desktop"),
            "[Desktop Entry]\nName[de]=Fuh\nName=Foo Editor\nGenericName=Text Editor\nIcon=foo-icon\n\
             StartupWMClass=FooClass\n\n[Desktop Action New]\nName=New Window\n",
        )
        .unwrap();
        // A name without an icon, and escapes in the value.
        fs::write(dir.join("noicon.desktop"), "[Desktop Entry]\nName = No\\sicon\\\\here \n").unwrap();
        // An icon without a name: an icon lookup finds it, a name lookup skips it.
        fs::write(dir.join("org.example.Quiet.desktop"), "[Desktop Entry]\nIcon=quiet-icon\nName=\n").unwrap();
        fs::write(dir.join("zz.Quiet.desktop"), "[Desktop Entry]\nName=Quiet Too\n").unwrap();
        fs::write(sub.join("bar.desktop"), "[Desktop Entry]\nName=Bar\\tBaz\nIcon=bar-icon\n").unwrap();
        // Keys outside `[Desktop Entry]` and files with neither key count for nothing.
        fs::write(dir.join("nothing.desktop"), "[Desktop Entry]\nExec=nothing\n[Other]\nName=Nope\n").unwrap();
        fs::write(dir.join("readme.txt"), "Name=Not a desktop file\n").unwrap();

        let index = DesktopIndex::scan(std::slice::from_ref(&dir));
        assert_eq!(index.len(), 5);
        // Matched like icons: the id, case-insensitively, the WM class, the reverse-DNS tail,
        // with a `.desktop` suffix or a `-suffix`.
        assert_eq!(index.name_for("org.example.Foo"), Some("Foo Editor"));
        assert_eq!(index.name_for("ORG.EXAMPLE.FOO"), Some("Foo Editor"));
        assert_eq!(index.name_for("FooClass"), Some("Foo Editor"));
        assert_eq!(index.name_for("foo"), Some("Foo Editor"));
        assert_eq!(index.name_for("com.other.Foo"), Some("Foo Editor"));
        assert_eq!(index.name_for("org.example.Foo.desktop"), Some("Foo Editor"));
        assert_eq!(index.name_for("org.example.Foo-2"), Some("Foo Editor"));
        assert_eq!(index.name_for(" org.example.Foo "), Some("Foo Editor"));
        assert_eq!(index.name_for("noicon"), Some("No icon\\here"));
        assert_eq!(index.name_for("kde-bar"), Some("Bar Baz"));
        assert_eq!(index.icon_for("noicon"), None);
        // `org.example.Quiet` has no name; the tail `quiet` finds the next file that has one,
        // while the icon still comes from the file itself.
        assert_eq!(index.icon_for("org.example.Quiet"), Some("quiet-icon"));
        assert_eq!(index.name_for("org.example.Quiet"), Some("Quiet Too"));
        assert_eq!(index.name_for("nothing"), None);
        assert_eq!(index.name_for("readme"), None);
        assert_eq!(index.name_for(""), None);
        assert_eq!(index.name_for("   "), None);
        fs::remove_dir_all(&dir).unwrap();

        assert_eq!(unescape_value(r"a\sb\nc\td\re\\f"), "a b c d e\\f");
        assert_eq!(unescape_value(r"50\% off\"), r"50\% off\");
        assert_eq!(unescape_value("Grüße"), "Grüße");
    }
}
