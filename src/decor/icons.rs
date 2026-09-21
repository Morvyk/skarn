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
//! * The desktop-file index is built lazily on the first [`IconLoader::load_for_app_id`] (or
//!   [`IconLoader::app_name`]) by one pass over the `applications/` directories of the XDG data
//!   dirs (plus flatpak exports), reading only the `Icon`, `Name` and `StartupWMClass` keys of
//!   each `[Desktop Entry]`.

use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::Instant,
};

use resvg::{tiny_skia, usvg};

use super::image::Image;

/// Themes tried after the configured one, in order.
const FALLBACK_THEMES: [&str; 3] = ["hicolor", "Adwaita", "breeze"];

/// Loads and caches icons.
/// Upper bound on the entries of each lookup cache (results and misses).
const MAX_CACHE_ENTRIES: usize = 512;

pub struct IconLoader {
    theme: String,
    index: Option<DesktopIndex>,
    named: HashMap<(String, u32), Option<Arc<Image>>>,
    apps: HashMap<(String, u32), Option<Arc<Image>>>,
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
            named: HashMap::new(),
            apps: HashMap::new(),
        }
    }

    /// The icon theme in use.
    #[allow(dead_code)]
    pub fn theme(&self) -> &str {
        &self.theme
    }

    /// Loads a theme icon (or an absolute `.png`/`.svg` path) suitable for about `size_px`
    /// pixels. PNGs keep their native size, SVGs are rendered at exactly `size_px`. Results,
    /// including misses, are cached.
    pub fn load_named(&mut self, name: &str, size_px: u32) -> Option<Arc<Image>> {
        let key = (name.to_owned(), size_px);
        if let Some(cached) = self.named.get(&key) {
            return cached.clone();
        }
        let image = self.lookup(name, size_px).and_then(|path| load_file(&path, size_px)).map(Arc::new);
        if image.is_none() {
            tracing::debug!(name, size_px, theme = %self.theme, "icon not found");
        }
        if self.named.len() >= MAX_CACHE_ENTRIES {
            // Keys come from clients (icon names, app ids): never let them grow the caches
            // without bound. Dropping everything is fine, the next lookups refill it.
            self.named.clear();
        }
        self.named.insert(key, image.clone());
        image
    }

    /// Loads the icon of the application with the given xdg `app_id` through its `.desktop`
    /// file. Cached; the desktop-file index is built on the first call.
    pub fn load_for_app_id(&mut self, app_id: &str, size_px: u32) -> Option<Arc<Image>> {
        let key = (app_id.to_owned(), size_px);
        if let Some(cached) = self.apps.get(&key) {
            return cached.clone();
        }
        let icon_name = self.index().icon_for(app_id).map(str::to_owned);
        let image = match icon_name {
            Some(icon) => self.load_named(&icon, size_px),
            None => {
                tracing::debug!(app_id, "no desktop file with an icon");
                None
            }
        };
        if self.apps.len() >= MAX_CACHE_ENTRIES {
            self.apps.clear();
        }
        self.apps.insert(key, image.clone());
        image
    }

    /// The name of the application with the given xdg `app_id`, from its `.desktop` file (see
    /// [`DesktopIndex::name_for`]). The desktop-file index is built on the first call.
    pub fn app_name(&mut self, app_id: &str) -> Option<String> {
        self.index().name_for(app_id).map(str::to_owned)
    }

    /// The desktop-file index, built on first use.
    fn index(&mut self) -> &DesktopIndex {
        self.index.get_or_insert_with(|| DesktopIndex::scan(&DesktopIndex::default_dirs()))
    }

    /// Drops every cached image and the desktop-file index.
    pub fn clear(&mut self) {
        self.named.clear();
        self.apps.clear();
        self.index = None;
    }

    /// Finds the file for an icon name: an absolute path as is, otherwise a theme lookup.
    fn lookup(&self, name: &str, size_px: u32) -> Option<PathBuf> {
        if name.is_empty() {
            return None;
        }
        let path = Path::new(name);
        if path.is_absolute() {
            return path.is_file().then(|| path.to_path_buf());
        }
        let size = size_px.clamp(1, u16::MAX as u32) as u16;
        std::iter::once(self.theme.as_str())
            .chain(FALLBACK_THEMES.into_iter().filter(|theme| *theme != self.theme))
            .find_map(|theme| {
                freedesktop_icons::lookup(name)
                    .with_size(size)
                    .with_scale(1)
                    .with_theme(theme)
                    .with_cache()
                    .find()
            })
    }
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

/// Reads and decodes an icon file by extension.
fn load_file(path: &Path, size_px: u32) -> Option<Image> {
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
    if size == 0 {
        return Err("zero icon size".into());
    }
    let tree = usvg::Tree::from_data(bytes, &usvg::Options::default()).map_err(|e| e.to_string())?;
    let svg_size = tree.size();
    let (w, h) = (svg_size.width(), svg_size.height());
    if !(w > 0.0 && h > 0.0) {
        return Err("SVG has no size".into());
    }
    let scale = (size as f32 / w).min(size as f32 / h);
    let tx = (size as f32 - w * scale) / 2.0;
    let ty = (size as f32 - h * scale) / 2.0;
    let transform = tiny_skia::Transform::from_scale(scale, scale).post_translate(tx, ty);
    let mut pixmap = tiny_skia::Pixmap::new(size, size).ok_or("cannot allocate pixmap")?;
    resvg::render(&tree, transform, &mut pixmap.as_mut());
    // tiny-skia is premultiplied R, G, B, A; we want B, G, R, A.
    let mut pixels = pixmap.take();
    for p in pixels.chunks_exact_mut(4) {
        p.swap(0, 2);
    }
    Ok(Image {
        width: size,
        height: size,
        pixels,
    })
}

/// What we keep of one `.desktop` file.
#[derive(Debug, Clone)]
struct DesktopEntry {
    /// Desktop file id without `.desktop`, subdirectories joined with `-` (`kde-org.kde.foo`).
    id: String,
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
/// order.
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
    pub fn icon_for(&self, app_id: &str) -> Option<&str> {
        self.lookup(app_id, |entry| entry.icon.as_deref())
    }

    /// The `Name=` of the best matching desktop file for `app_id` (`Firefox` for `firefox`),
    /// matched like [`DesktopIndex::icon_for`] among the files that have a name. The
    /// untranslated name: the compositor's dialogs are in English.
    pub fn name_for(&self, app_id: &str) -> Option<&str> {
        self.lookup(app_id, |entry| entry.name.as_deref())
    }

    /// The `field` of the best matching entry that has one (see [`DesktopIndex::icon_for`]).
    fn lookup<'a>(&'a self, app_id: &str, field: impl Fn(&'a DesktopEntry) -> Option<&'a str>) -> Option<&'a str> {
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
        candidates.into_iter().find_map(|candidate| self.find(candidate, &field))
    }

    fn find<'a>(&'a self, id: &str, field: &impl Fn(&'a DesktopEntry) -> Option<&'a str>) -> Option<&'a str> {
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
        stem: stem.to_owned(),
        icon,
        name,
        wm_class,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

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
            let image = loader.load_for_app_id(app_id, 32);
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
                loader.lookup(name, 24)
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
