//! The clipboard store (01 §6.3.9, §7.3.9; contract A21, U7): the history the clipboard manager
//! shows, kept on disk by default.
//!
//! **The feed.** Skarn offers every new selection its filters let through (`ClipboardOffered`,
//! never a password manager's, never the primary selection). The store picks at most one mime
//! type ([`choose`]): `image/png` > another image type it can decode (stored as PNG) >
//! `text/uri-list` > `text/plain;charset=utf-8` > `UTF8_STRING` > `text/plain` > `STRING`, and
//! answers `ClipboardWant`, or nothing. Skarn then hands over the read end of a pipe the source
//! writes into (`ClipboardData`); it is read here, asynchronously, at most [`MAX_TEXT`] of text or
//! `max_item_mib` of image and within [`READ_PATIENCE`]; anything larger or slower is dropped
//! (logged at debug) and the pipe closed, which the source sees as an ended transfer. At most
//! [`READS_IN_FLIGHT`] pipes are read at once. An offer from a sandboxed application is taken only
//! with `record_sandboxed` (Skarn filters too; the store does not rely on it).
//!
//! **Kinds** ([`ClipKind`]): text that is exactly a colour (`#rgb`, `#rrggbb[aa]`, `rgb()`,
//! `rgba()`) is a `Color`, a single `http(s)` URL a `Link`, other text `Text`; `text/uri-list` is
//! `Files` (at most five rows, each with a freedesktop icon from the shared-mime-info glob
//! database, `folder` for a directory, a thumbnail for a picture, and whether it still exists);
//! pictures are `Image`s with a thumbnail. Every image is decoded by the helper's pipeline
//! ([`crate::images`]), never by Skarn.
//!
//! **The store** (01 §7.4): `$XDG_STATE_HOME/skarn/panel/clipboard/` (0700) holds `index.json` and
//! one file per entry, `<sha256>.bin`, plus the thumbnails (`<sha256>.thumb`,
//! `<sha256>-<row>.thumb`: two little-endian `u32` sides and the premultiplied pixels), all 0600
//! and written atomically. Entries are deduplicated by the hash of what they hold: copying the
//! same thing again, or restoring an entry, moves it to the top under a new, larger id. The store
//! keeps at most `history_size` entries and [`MAX_STORE_BYTES`], pruning the oldest. The index is
//! written 2 s after the last change and when the helper ends ([`Debounced`]); the content files
//! at once, before the entry is published, so an index never names a file that was not written.
//! Files no entry names are removed at start.
//!
//! **`persist = false`** keeps everything in memory, and the store's directory is removed when the
//! service starts that way (so switching persistence off empties the history on disk by the next
//! start at the latest). Switched off by a reload, the history moves into memory and the directory
//! is removed at once; the pending index write, if any, is replaced by `null`. Switched on, the
//! history in memory is written out.
//!
//! **Thumbnails go to Skarn only while it shows the manager** (`Watch.CLIPBOARD`, 01 §5.6): the
//! entries carry their ids from the start, and the pixels follow when the watch begins (read back
//! from their files, or made again when the thumbnail size changed since). An evicted thumbnail
//! is read again from its file when Skarn wants it.
//!
//! **Restore** (`ClipboardRestore`) answers one sealed memfd per offered form: text as every one of
//! Skarn's text mime types, an image as `image/png`, files as `text/uri-list` and their paths as
//! `text/plain;charset=utf-8`. Skarn does not feed the selection it makes from them back (A21).

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::ffi::OsString;
use std::fs;
use std::io;
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use image::ImageFormat;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use skarn_panel_proto::common::{IconRef, Validate, bounds};
use skarn_panel_proto::panel::{
    Answer, ClipEntry, ClipId, ClipKind, ClipboardSettings, Domain, Failure, FileItem, ImageUse, Object, ObjectRef,
    Req, Service, ServiceState, WatchSet,
};
use tokio::io::AsyncReadExt;
use tokio::sync::{Semaphore, mpsc};

use super::{Notice, Request, ServiceCx, ServiceSpec};
use crate::images::{self, DecodeError, Fit, Input, Limits, Origin, Pixels};
use crate::persist::{self, Debounced, Loaded};

/// The most text (and `text/uri-list`) read from one offer, whatever `max_item_mib` says (01
/// §7.3.9's `clipboard_max_text`).
pub const MAX_TEXT: u64 = 5 * 1024 * 1024;

/// The most image bytes read from one offer: `max_item_mib`'s largest value.
pub const MAX_IMAGE: u64 = 256 * 1024 * 1024;

/// How long reading one offer may take.
pub const READ_PATIENCE: Duration = Duration::from_secs(5);

/// How many offers are read at once; the pipe of one more is closed unread.
pub const READS_IN_FLIGHT: usize = 4;

/// The most bytes the store keeps, content and thumbnails, before it prunes the oldest entries.
pub const MAX_STORE_BYTES: u64 = 256 * 1024 * 1024;

/// The thumbnail side while Skarn has not said (`ImageSizes.clip_thumb` = 0).
pub const DEFAULT_THUMB: u32 = 512;

/// The side of a file row's thumbnail: its 32 px icon at up to three times the scale.
pub const FILE_THUMB: u32 = 96;

/// The offers remembered while their pipe is on its way.
const PENDING_OFFERS: usize = 8;

/// The index's format.
const INDEX_VERSION: u32 = 1;

/// The mime types restored text is offered as: Skarn's `TEXT_MIME_TYPES` (`src/selection.rs`),
/// kept in step by hand (the helper does not link Skarn).
pub const TEXT_MIME_TYPES: [&str; 5] = [
    "text/plain;charset=utf-8",
    "text/plain",
    "UTF8_STRING",
    "STRING",
    "TEXT",
];

/// The service's registry entry.
pub fn spec() -> ServiceSpec {
    ServiceSpec::new(Service::Clipboard, Some(Domain::Clipboard), run)
}

// ---------------------------------------------------------------------------------------------
// Choosing a mime type
// ---------------------------------------------------------------------------------------------

/// What an offer is read as.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Class {
    /// A picture the helper decodes: PNG, JPEG, WebP or BMP.
    Image,
    UriList,
    /// Text in UTF-8.
    Utf8,
    /// X11's `STRING`: ISO 8859-1.
    Latin1,
}

impl Class {
    /// The most bytes read for this class.
    fn cap(self, settings: &ClipboardSettings) -> u64 {
        let item = settings.max_item_bytes.max(1);
        match self {
            Class::Image => item.min(MAX_IMAGE),
            Class::UriList | Class::Utf8 | Class::Latin1 => item.min(MAX_TEXT),
        }
    }
}

/// The picture types the helper decodes: others (GIF, TIFF, SVG, …) are passed over for the
/// offer's text, so an unreadable picture never takes the place of a readable form.
fn decodable_image(mime: &str) -> bool {
    matches!(
        mime,
        "image/png"
            | "image/jpeg"
            | "image/jpg"
            | "image/pjpeg"
            | "image/webp"
            | "image/bmp"
            | "image/x-bmp"
            | "image/x-ms-bmp"
    )
}

/// The one mime type recorded of `offered` (01 §7.3.9), as offered (Skarn matches it exactly), and
/// how it is read; `None` when nothing is worth recording.
pub fn choose(offered: &[String]) -> Option<(String, Class)> {
    let rank = |mime: &str| -> Option<(u8, Class)> {
        // Parameters and case vary between toolkits (`text/plain; charset=UTF-8`); X11 atoms do not.
        let normal: String = mime
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect::<String>()
            .to_ascii_lowercase();
        match (mime, normal.as_str()) {
            (_, "image/png") => Some((0, Class::Image)),
            (_, other) if decodable_image(other) => Some((1, Class::Image)),
            (_, "text/uri-list") => Some((2, Class::UriList)),
            (_, "text/plain;charset=utf-8") => Some((3, Class::Utf8)),
            ("UTF8_STRING", _) => Some((4, Class::Utf8)),
            (_, "text/plain") => Some((5, Class::Utf8)),
            ("STRING", _) => Some((6, Class::Latin1)),
            _ => None,
        }
    };
    offered
        .iter()
        .filter_map(|mime| rank(mime).map(|(rank, class)| (rank, mime, class)))
        .min_by_key(|(rank, ..)| *rank)
        .map(|(_, mime, class)| (mime.clone(), class))
}

// ---------------------------------------------------------------------------------------------
// Kinds
// ---------------------------------------------------------------------------------------------

/// Cuts `text` to at most `max` bytes, on a character boundary.
fn truncate(mut text: String, max: usize) -> String {
    if text.len() > max {
        let mut end = max;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
    }
    text
}

/// `text` with control characters other than line feeds and tabs made spaces: a preview is drawn,
/// never interpreted.
fn printable(text: &str) -> String {
    text.chars()
        .map(|c| {
            if c.is_control() && c != '\n' && c != '\t' {
                ' '
            } else {
                c
            }
        })
        .collect()
}

/// About four lines of `text`, from its first line that is not blank, at most 4 KiB.
pub fn preview(text: &str) -> String {
    let lines: Vec<&str> = text.lines().skip_while(|line| line.trim().is_empty()).take(4).collect();
    // Only a prefix is looked at: the text may be 5 MiB.
    let joined = truncate(lines.join("\n"), bounds::CLIP_PREVIEW * 2);
    truncate(printable(&joined), bounds::CLIP_PREVIEW)
}

/// What the manager's search matches: lower case, at most 4 KiB.
fn search_text(text: &str) -> String {
    let prefix = truncate(text.to_owned(), bounds::CLIP_PREVIEW);
    truncate(printable(&prefix).to_lowercase(), bounds::CLIP_PREVIEW)
}

/// The colour `text` is exactly, if it is one: `#rgb`, `#rrggbb`, `#rrggbbaa`, `rgb(r, g, b)` or
/// `rgba(r, g, b, a)` (channels 0–255 or percentages, alpha 0–1 or a percentage).
pub fn colour(text: &str) -> Option<[u8; 4]> {
    let text = text.trim();
    if let Some(hex) = text.strip_prefix('#') {
        if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let digit = |i: usize| u8::from_str_radix(&hex[i..i + 1], 16).ok();
        let pair = |i: usize| u8::from_str_radix(&hex[i..i + 2], 16).ok();
        return match hex.len() {
            3 => Some([digit(0)? * 17, digit(1)? * 17, digit(2)? * 17, 255]),
            6 => Some([pair(0)?, pair(2)?, pair(4)?, 255]),
            8 => Some([pair(0)?, pair(2)?, pair(4)?, pair(6)?]),
            _ => None,
        };
    }
    let lower = text.to_ascii_lowercase();
    let args = lower
        .strip_prefix("rgba(")
        .or_else(|| lower.strip_prefix("rgb("))?
        .strip_suffix(')')?;
    let parts: Vec<&str> = args.split([',', ' ', '/']).filter(|part| !part.is_empty()).collect();
    if !(3..=4).contains(&parts.len()) {
        return None;
    }
    let channel = |part: &str| -> Option<u8> {
        match part.strip_suffix('%') {
            Some(percent) => {
                let value: f64 = percent.parse().ok()?;
                (0.0..=100.0)
                    .contains(&value)
                    .then(|| (value / 100.0 * 255.0).round() as u8)
            }
            None => part.parse::<u8>().ok(),
        }
    };
    let alpha = |part: &str| -> Option<u8> {
        let value: f64 = match part.strip_suffix('%') {
            Some(percent) => percent.parse::<f64>().ok()? / 100.0,
            None => part.parse().ok()?,
        };
        (0.0..=1.0).contains(&value).then(|| (value * 255.0).round() as u8)
    };
    Some([
        channel(parts[0])?,
        channel(parts[1])?,
        channel(parts[2])?,
        match parts.get(3) {
            Some(part) => alpha(part)?,
            None => 255,
        },
    ])
}

/// The URL `text` is exactly, if it is a single `http` or `https` one of at most 4 KiB.
pub fn link(text: &str) -> Option<String> {
    let text = text.trim();
    if text.len() > bounds::PATH || text.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return None;
    }
    let (scheme, rest) = text.split_once("://")?;
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    (matches!(scheme.to_ascii_lowercase().as_str(), "http" | "https") && !host.is_empty()).then(|| text.to_owned())
}

/// One line of a `text/uri-list`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Uri {
    pub uri: String,
    /// The local file a `file://` URI names (percent-decoded); `None` for anything else.
    pub path: Option<PathBuf>,
}

/// The URIs of a `text/uri-list` (RFC 2483): one a line, `#` lines are comments.
pub fn uri_list(text: &str) -> Vec<Uri> {
    text.lines()
        .map(|line| line.trim())
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(|uri| Uri {
            uri: uri.to_owned(),
            path: file_path(uri),
        })
        .collect()
}

/// The local path of a `file://` URI: no host or `localhost`, percent-decoded bytes.
fn file_path(uri: &str) -> Option<PathBuf> {
    let (scheme, rest) = uri.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("file") {
        return None;
    }
    let slash = rest.find('/')?;
    let host = &rest[..slash];
    if !(host.is_empty() || host.eq_ignore_ascii_case("localhost")) {
        return None;
    }
    let bytes = percent_decode(&rest[slash..])?;
    Some(PathBuf::from(OsString::from_vec(bytes)))
}

fn percent_decode(text: &str) -> Option<Vec<u8>> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = std::str::from_utf8(bytes.get(i + 1..i + 3)?).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    Some(out)
}

/// The plain-text form of a restored `text/uri-list`: the local paths (else the URIs), one a line.
fn uri_list_text(list: &[u8]) -> Vec<u8> {
    let text = String::from_utf8_lossy(list);
    let lines: Vec<String> = uri_list(&text)
        .into_iter()
        .map(|uri| match uri.path {
            Some(path) => path.to_string_lossy().into_owned(),
            None => uri.uri,
        })
        .collect();
    lines.join("\n").into_bytes()
}

// ---------------------------------------------------------------------------------------------
// Icons for file rows
// ---------------------------------------------------------------------------------------------

/// The shared-mime-info database's glob patterns (`mime/globs2`), for a file's type by its name,
/// and the icon names of `mime/icons` and `mime/generic-icons`. Only literal names and `*.suffix`
/// patterns are read: they are nearly all of them, and a row's icon needs no more.
#[derive(Debug, Default)]
pub struct MimeDb {
    /// Literal file names: (weight, mime).
    literal: HashMap<String, (u32, String)>,
    /// `*.suffix` patterns: (weight, suffix, case-sensitive, mime).
    suffixes: Vec<(u32, String, bool, String)>,
    icons: HashMap<String, String>,
    generic: HashMap<String, String>,
}

impl MimeDb {
    /// The database of `data_dirs`, the most important first (a pattern there wins a tie).
    pub fn load_from(data_dirs: &[PathBuf]) -> MimeDb {
        let mut db = MimeDb::default();
        for dir in data_dirs {
            let mime = dir.join("mime");
            if let Ok(globs) = fs::read_to_string(mime.join("globs2")) {
                for line in globs.lines().filter(|line| !line.starts_with('#')) {
                    let mut fields = line.split(':');
                    let (Some(weight), Some(mime_type), Some(pattern)) = (fields.next(), fields.next(), fields.next())
                    else {
                        continue;
                    };
                    let weight = weight.parse().unwrap_or(50);
                    let cs = fields
                        .next()
                        .is_some_and(|flags| flags.split(',').any(|flag| flag == "cs"));
                    if let Some(suffix) = pattern.strip_prefix('*') {
                        if !suffix.is_empty() && !suffix.contains(['*', '?', '[']) {
                            let suffix = if cs { suffix.to_owned() } else { suffix.to_lowercase() };
                            db.suffixes.push((weight, suffix, cs, mime_type.to_owned()));
                        }
                    } else if !pattern.contains(['*', '?', '[']) {
                        db.literal
                            .entry(pattern.to_owned())
                            .or_insert((weight, mime_type.to_owned()));
                    }
                }
            }
            for (file, map) in [("icons", &mut db.icons), ("generic-icons", &mut db.generic)] {
                if let Ok(text) = fs::read_to_string(mime.join(file)) {
                    for (mime_type, icon) in text.lines().filter_map(|line| line.split_once(':')) {
                        map.entry(mime_type.to_owned()).or_insert_with(|| icon.to_owned());
                    }
                }
            }
        }
        db
    }

    /// The type of a file called `name`: a literal name first, then the heaviest and longest
    /// suffix; `None` when nothing matches.
    pub fn lookup(&self, name: &str) -> Option<&str> {
        if let Some((_, mime)) = self.literal.get(name) {
            return Some(mime);
        }
        let lower = name.to_lowercase();
        self.suffixes
            .iter()
            .filter(|(_, suffix, cs, _)| {
                if *cs {
                    name.ends_with(suffix.as_str())
                } else {
                    lower.ends_with(suffix.as_str())
                }
            })
            // `max_by_key` keeps the last of equals: reversing keeps the first, the more important.
            .rev()
            .max_by_key(|(weight, suffix, ..)| (*weight, suffix.len()))
            .map(|(.., mime)| mime.as_str())
    }

    /// The icon names of `mime`, the most specific first: the database's own, the type's name
    /// with `-` for `/`, then the generic ones.
    pub fn icon_names(&self, mime: &str) -> Vec<String> {
        let media = mime.split('/').next().unwrap_or("application");
        let mut names = Vec::new();
        names.extend(self.icons.get(mime).cloned());
        names.push(mime.replace('/', "-"));
        names.extend(self.generic.get(mime).cloned());
        names.push(format!("{media}-x-generic"));
        names.dedup();
        names
    }
}

/// Which mimetype icons the configured icon theme has, so a row gets the most specific icon the
/// theme can draw (a single name crosses the link; Skarn resolves it).
#[derive(Debug, Default)]
struct ThemeIcons {
    dirs: Vec<PathBuf>,
    known: Mutex<HashMap<String, bool>>,
}

impl ThemeIcons {
    /// The `mimetypes` directories of `theme` in `data_dirs` (both layouts: `<size>/mimetypes`
    /// and `mimetypes/<size>`).
    fn new(theme: &str, data_dirs: &[PathBuf]) -> ThemeIcons {
        let mut dirs = Vec::new();
        if !theme.is_empty() && !theme.contains('/') {
            for root in data_dirs.iter().map(|dir| dir.join("icons").join(theme)) {
                let Ok(entries) = fs::read_dir(&root) else { continue };
                for entry in entries.flatten() {
                    let path = entry.path();
                    if entry.file_name() == "mimetypes" {
                        dirs.extend(
                            fs::read_dir(&path)
                                .into_iter()
                                .flatten()
                                .flatten()
                                .map(|sub| sub.path()),
                        );
                    } else if path.join("mimetypes").is_dir() {
                        dirs.push(path.join("mimetypes"));
                    }
                }
            }
        }
        ThemeIcons {
            dirs,
            known: Mutex::new(HashMap::new()),
        }
    }

    fn has(&self, name: &str) -> bool {
        let mut known = self.known.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        *known.entry(name.to_owned()).or_insert_with(|| {
            self.dirs.iter().any(|dir| {
                ["svg", "png"]
                    .iter()
                    .any(|ext| dir.join(format!("{name}.{ext}")).exists())
            })
        })
    }
}

/// The mime database and the theme's icons, loaded on the first file row.
#[derive(Debug)]
pub struct Icons {
    db: MimeDb,
    theme: ThemeIcons,
}

impl Icons {
    /// The database and the theme `theme` of `data_dirs`.
    pub fn load(theme: &str, data_dirs: &[PathBuf]) -> Icons {
        Icons {
            db: MimeDb::load_from(data_dirs),
            theme: ThemeIcons::new(theme, data_dirs),
        }
    }

    /// The type of a file called `name`.
    pub fn mime_of(&self, name: &str) -> Option<&str> {
        self.db.lookup(name)
    }

    /// A row's icon: `folder` for a directory, else the most specific name the theme has, else
    /// the generic one.
    pub fn icon(&self, mime: Option<&str>, directory: bool) -> IconRef {
        if directory {
            return IconRef::Name("folder".into());
        }
        let names = self.db.icon_names(mime.unwrap_or("application/octet-stream"));
        let name = names
            .iter()
            .find(|name| self.theme.has(name))
            .or(names.last())
            .cloned()
            .unwrap_or_else(|| "text-x-generic".into());
        IconRef::Name(truncate(name, bounds::STRING))
    }
}

/// `$XDG_DATA_HOME` (else `~/.local/share`) and `$XDG_DATA_DIRS` (else `/usr/local/share` and
/// `/usr/share`), relative entries ignored.
fn data_dirs() -> Vec<PathBuf> {
    let absolute = |dir: PathBuf| dir.is_absolute().then_some(dir);
    let home = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .and_then(absolute)
        .or_else(|| {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .and_then(absolute)
                .map(|home| home.join(".local/share"))
        });
    let system = std::env::var("XDG_DATA_DIRS")
        .ok()
        .filter(|dirs| !dirs.trim().is_empty())
        .unwrap_or_else(|| "/usr/local/share:/usr/share".to_owned());
    let mut dirs: Vec<PathBuf> = Vec::new();
    for dir in home
        .into_iter()
        .chain(system.split(':').map(PathBuf::from).filter(|dir| dir.is_absolute()))
    {
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    dirs
}

/// The icon theme [`Icons`] were loaded for, and them.
type LoadedIcons = Option<(String, Arc<Icons>)>;

/// [`Icons`] for the current icon theme, loaded once per theme on the blocking pool.
#[derive(Clone, Debug, Default)]
struct IconsCell(Arc<Mutex<LoadedIcons>>);

impl IconsCell {
    /// Blocking.
    fn get(&self, theme: &str) -> Arc<Icons> {
        let mut cell = self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        match &*cell {
            Some((loaded, icons)) if loaded == theme => icons.clone(),
            _ => {
                let icons = Arc::new(Icons::load(theme, &data_dirs()));
                *cell = Some((theme.to_owned(), icons.clone()));
                icons
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Content files
// ---------------------------------------------------------------------------------------------

/// Where content and thumbnails are kept: the store's directory, or memory with `persist = false`.
#[derive(Clone, Debug)]
enum Blobs {
    Disk(PathBuf),
    Memory(Arc<Mutex<HashMap<String, Arc<[u8]>>>>),
}

impl Blobs {
    fn memory() -> Blobs {
        Blobs::Memory(Arc::default())
    }

    /// Blocking.
    fn put(&self, name: &str, bytes: &[u8]) -> io::Result<()> {
        match self {
            Blobs::Disk(dir) => {
                create_store_dir(dir)?;
                persist::write_atomic(&dir.join(name), bytes)
            }
            Blobs::Memory(map) => {
                lock(map).insert(name.to_owned(), bytes.into());
                Ok(())
            }
        }
    }

    /// Blocking.
    fn get(&self, name: &str) -> io::Result<Arc<[u8]>> {
        match self {
            Blobs::Disk(dir) => fs::read(dir.join(name)).map(Arc::from),
            Blobs::Memory(map) => lock(map)
                .get(name)
                .cloned()
                .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound)),
        }
    }

    /// Blocking.
    fn remove(&self, names: &[String]) {
        match self {
            Blobs::Disk(dir) => {
                for name in names {
                    match fs::remove_file(dir.join(name)) {
                        Err(err) if err.kind() != io::ErrorKind::NotFound => {
                            tracing::warn!("clipboard: cannot remove {name}: {err}")
                        }
                        _ => {}
                    }
                }
            }
            Blobs::Memory(map) => {
                let mut map = lock(map);
                for name in names {
                    map.remove(name);
                }
            }
        }
    }

    /// Removes everything. Blocking.
    fn wipe(&self) {
        match self {
            Blobs::Disk(dir) => remove_store_dir(dir),
            Blobs::Memory(map) => lock(map).clear(),
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Creates the store's directory 0700, and makes it 0700 if it was not.
fn create_store_dir(dir: &Path) -> io::Result<()> {
    persist::create_dir(dir)?;
    let meta = fs::symlink_metadata(dir)?;
    if !meta.is_dir() {
        return Err(io::Error::other("the clipboard store is not a directory"));
    }
    if meta.permissions().mode() & 0o777 != 0o700 {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn remove_store_dir(dir: &Path) {
    match fs::remove_dir_all(dir) {
        Err(err) if err.kind() != io::ErrorKind::NotFound => {
            tracing::warn!("clipboard: cannot remove the stored history: {err}")
        }
        _ => {}
    }
}

/// A thumbnail's file: its sides, then its pixels.
fn thumb_bytes(pixels: &Pixels) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(8 + pixels.bytes().len());
    bytes.extend_from_slice(&pixels.width().to_le_bytes());
    bytes.extend_from_slice(&pixels.height().to_le_bytes());
    bytes.extend_from_slice(pixels.bytes());
    bytes
}

fn thumb_pixels(bytes: &[u8]) -> Option<Pixels> {
    let width = u32::from_le_bytes(bytes.get(0..4)?.try_into().ok()?);
    let height = u32::from_le_bytes(bytes.get(4..8)?.try_into().ok()?);
    Pixels::from_premultiplied_bgra(width, height, bytes[8..].to_vec())
}

/// Whether `name` is one the store writes: `<64 hex>.bin`, `<64 hex>.thumb`, `<64 hex>-<n>.thumb`.
/// The index is the user's file; nothing it names outside the directory is ever touched.
fn store_name(name: &str) -> bool {
    let (stem, ext) = match name.rsplit_once('.') {
        Some(split) => split,
        None => return false,
    };
    let (hash, row) = match stem.split_once('-') {
        Some((hash, row)) => (hash, Some(row)),
        None => (stem, None),
    };
    let hash_ok = hash.len() == 64 && hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    match (ext, row) {
        ("bin", None) | ("thumb", None) => hash_ok,
        ("thumb", Some(row)) => hash_ok && row.len() == 1 && row.bytes().all(|b| b.is_ascii_digit()),
        _ => false,
    }
}

// ---------------------------------------------------------------------------------------------
// Recording
// ---------------------------------------------------------------------------------------------

/// How an entry is restored.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Content {
    /// UTF-8 text, offered as every text mime type.
    Text,
    /// A PNG.
    Image,
    /// A `text/uri-list`.
    Files,
}

/// A thumbnail made while recording.
struct Thumb {
    name: String,
    usage: ImageUse,
    pixels: Pixels,
}

/// What one offer became, before the store places it.
struct Recorded {
    hash: String,
    content: Content,
    kind: ClipKind,
    search_text: String,
    blob: Vec<u8>,
    thumbs: Vec<Thumb>,
    thumb_side: u32,
}

/// Why an offer was not recorded (logged at debug, without its content).
type Skip = String;

/// The decoding limits of a clipboard picture: [`Limits::PICTURE`], its input up to what was read.
fn picture_limits(input: usize) -> Limits {
    Limits {
        input: input.max(Limits::PICTURE.input),
        ..Limits::PICTURE
    }
}

/// Makes an entry of `bytes`. Blocking: decoding, hashing, reading the listed files.
fn record(class: Class, bytes: Vec<u8>, thumb_side: u32, icons: impl FnOnce() -> Arc<Icons>) -> Result<Recorded, Skip> {
    let recorded = match class {
        Class::Utf8 | Class::Latin1 => {
            let text = match class {
                Class::Latin1 => bytes.iter().map(|&b| char::from(b)).collect(),
                _ => match String::from_utf8(bytes) {
                    Ok(text) => text,
                    Err(err) => String::from_utf8_lossy(err.as_bytes()).into_owned(),
                },
            };
            record_text(text)?
        }
        Class::UriList => record_files(bytes, icons)?,
        Class::Image => record_image(bytes, thumb_side)?,
    };
    let entry = ClipEntry {
        id: ClipId(0),
        kind: recorded.kind.clone(),
        search_text: recorded.search_text.clone(),
        copied_unix_ms: 0,
        source_app: None,
    };
    entry.validate().map_err(|err| format!("out of bounds: {err}"))?;
    Ok(recorded)
}

fn hash(tag: &str, blob: &[u8]) -> String {
    let mut hash = Sha256::new();
    hash.update(tag.as_bytes());
    hash.update([0]);
    hash.update(blob);
    hash.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

fn record_text(text: String) -> Result<Recorded, Skip> {
    if text.trim().is_empty() {
        return Err("empty text".into());
    }
    let kind = if let Some(rgba) = colour(&text) {
        ClipKind::Color {
            rgba,
            text: truncate(text.trim().to_owned(), bounds::STRING),
        }
    } else if let Some(url) = link(&text) {
        ClipKind::Link { url }
    } else {
        ClipKind::Text {
            preview: preview(&text),
            bytes: text.len() as u64,
        }
    };
    let blob = text.into_bytes();
    let search = search_text(&String::from_utf8_lossy(&blob[..blob.len().min(bounds::CLIP_PREVIEW)]));
    Ok(Recorded {
        hash: hash("text", &blob),
        content: Content::Text,
        kind,
        search_text: search,
        blob,
        thumbs: Vec::new(),
        thumb_side: 0,
    })
}

fn record_files(blob: Vec<u8>, icons: impl FnOnce() -> Arc<Icons>) -> Result<Recorded, Skip> {
    let text = String::from_utf8_lossy(&blob).into_owned();
    let uris = uri_list(&text);
    if uris.is_empty() {
        return Err("an empty uri-list".into());
    }
    let hash = hash("files", &blob);
    let icons = icons();
    let mut items = Vec::new();
    let mut thumbs = Vec::new();
    let mut search = Vec::new();
    for (row, uri) in uris.iter().take(bounds::CLIP_FILES).enumerate() {
        let (name, path, icon, exists, thumb) = match &uri.path {
            Some(path) => {
                let name = path
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| path.to_string_lossy().into_owned());
                let meta = fs::metadata(path).ok();
                let directory = meta.as_ref().is_some_and(|meta| meta.is_dir());
                let mime = if directory { None } else { icons.mime_of(&name) };
                let thumb = match (&meta, mime) {
                    (Some(meta), Some(mime)) if meta.is_file() && decodable_image(mime) => file_thumb(path, meta.len())
                        .map(|pixels| Thumb {
                            name: format!("{hash}-{row}.thumb"),
                            usage: ImageUse::FileThumb,
                            pixels,
                        }),
                    _ => None,
                };
                let icon = icons.icon(mime, directory);
                (name, path.to_string_lossy().into_owned(), icon, meta.is_some(), thumb)
            }
            None => (
                uri.uri.clone(),
                uri.uri.clone(),
                IconRef::Name("text-html".into()),
                true,
                None,
            ),
        };
        search.push(format!("{name}\n{path}"));
        items.push(FileItem {
            name: truncate(printable(&name), bounds::STRING),
            path: truncate(printable(&path), bounds::PATH),
            icon,
            exists,
            thumb: thumb.as_ref().map(|thumb| thumb.pixels.id()),
        });
        thumbs.extend(thumb);
    }
    // The rows past the fifth are searched too, as far as 4 KiB goes.
    for uri in uris.iter().skip(bounds::CLIP_FILES) {
        match &uri.path {
            Some(path) => search.push(path.to_string_lossy().into_owned()),
            None => search.push(uri.uri.clone()),
        }
        if search.iter().map(String::len).sum::<usize>() > bounds::CLIP_PREVIEW {
            break;
        }
    }
    Ok(Recorded {
        hash,
        content: Content::Files,
        kind: ClipKind::Files {
            more: (uris.len() - items.len()) as u32,
            items,
        },
        search_text: search_text(&search.join("\n")),
        blob,
        thumbs,
        thumb_side: FILE_THUMB,
    })
}

/// A listed picture's thumbnail; none for a file too large or not a picture after all.
fn file_thumb(path: &Path, len: u64) -> Option<Pixels> {
    if len > Limits::PICTURE.input as u64 {
        return None;
    }
    let bytes = fs::read(path).ok()?;
    images::decode_for(
        Input::Encoded(&bytes),
        ImageUse::FileThumb,
        Fit::square(FILE_THUMB),
        &Limits::PICTURE,
    )
    .ok()
}

/// The raster formats a copied picture may be in (told by content, not by the offered type).
fn raster_format(bytes: &[u8]) -> Option<ImageFormat> {
    match image::guess_format(bytes).ok()? {
        format @ (ImageFormat::Png | ImageFormat::Jpeg | ImageFormat::WebP | ImageFormat::Bmp) => Some(format),
        _ => None,
    }
}

/// The thumbnail of `full` at `side`.
fn image_thumb(full: &Pixels, side: u32) -> Pixels {
    full.scaled(Fit::square(side).clamped(ImageUse::ClipThumb.limit().0))
}

fn record_image(bytes: Vec<u8>, thumb_side: u32) -> Result<Recorded, Skip> {
    let format = raster_format(&bytes).ok_or("not a PNG, JPEG, WebP or BMP picture")?;
    let limits = picture_limits(bytes.len());
    let full = images::decode(
        Input::Encoded(&bytes),
        Fit::Within {
            width: limits.side,
            height: limits.side,
        },
        &limits,
    )
    .map_err(|err| err.to_string())?;
    let blob = if format == ImageFormat::Png {
        bytes
    } else {
        encode_png(&full)?
    };
    let thumb = image_thumb(&full, thumb_side);
    let hash = hash("image", &blob);
    Ok(Recorded {
        kind: ClipKind::Image {
            thumb: Some(thumb.id()),
            width: full.width(),
            height: full.height(),
            mime: "image/png".into(),
            bytes: blob.len() as u64,
        },
        search_text: format!("image png {}x{}", full.width(), full.height()),
        content: Content::Image,
        thumbs: vec![Thumb {
            name: format!("{hash}.thumb"),
            usage: ImageUse::ClipThumb,
            pixels: thumb,
        }],
        hash,
        blob,
        thumb_side,
    })
}

/// `pixels` as a PNG: straight alpha again, RGB when opaque.
fn encode_png(pixels: &Pixels) -> Result<Vec<u8>, Skip> {
    let opaque = pixels.bytes().chunks_exact(4).all(|px| px[3] == 255);
    let mut out = Vec::new();
    let result = if opaque {
        let rgb: Vec<u8> = pixels
            .bytes()
            .chunks_exact(4)
            .flat_map(|px| [px[2], px[1], px[0]])
            .collect();
        image::RgbImage::from_raw(pixels.width(), pixels.height(), rgb)
            .map(|img| img.write_to(&mut io::Cursor::new(&mut out), ImageFormat::Png))
    } else {
        let straight = |c: u8, a: u8| {
            if a == 0 {
                0
            } else {
                ((u32::from(c) * 255 + u32::from(a) / 2) / u32::from(a)).min(255) as u8
            }
        };
        let rgba: Vec<u8> = pixels
            .bytes()
            .chunks_exact(4)
            .flat_map(|px| {
                [
                    straight(px[2], px[3]),
                    straight(px[1], px[3]),
                    straight(px[0], px[3]),
                    px[3],
                ]
            })
            .collect();
        image::RgbaImage::from_raw(pixels.width(), pixels.height(), rgba)
            .map(|img| img.write_to(&mut io::Cursor::new(&mut out), ImageFormat::Png))
    };
    match result {
        Some(Ok(())) => Ok(out),
        Some(Err(err)) => Err(format!("cannot encode the PNG: {err}")),
        None => Err("inconsistent pixels".into()),
    }
}

/// Reads at most `cap` bytes from `pipe` within [`READ_PATIENCE`]; more, or a source still
/// writing after that, is an error. The pipe is closed on return either way.
async fn read_pipe(pipe: OwnedFd, cap: u64) -> Result<Vec<u8>, Skip> {
    let receiver = tokio::net::unix::pipe::Receiver::from_owned_fd(pipe).map_err(|err| format!("not a pipe: {err}"))?;
    let mut bytes = Vec::new();
    match tokio::time::timeout(READ_PATIENCE, receiver.take(cap + 1).read_to_end(&mut bytes)).await {
        Err(_) => Err(format!("not written within {READ_PATIENCE:?}")),
        Ok(Err(err)) => Err(format!("cannot read the pipe: {err}")),
        Ok(Ok(_)) if bytes.len() as u64 > cap => Err(format!("larger than {cap} bytes")),
        Ok(Ok(_)) => Ok(bytes),
    }
}

// ---------------------------------------------------------------------------------------------
// The store
// ---------------------------------------------------------------------------------------------

/// An entry as the store keeps it (and as the index holds it).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Kept {
    entry: ClipEntry,
    hash: String,
    content: Content,
    /// The bytes of its files, content and thumbnails.
    bytes: u64,
    /// The side its thumbnails were made at.
    thumb_side: u32,
    /// Its files in the store: the content first.
    files: Vec<String>,
}

impl Kept {
    fn blob(&self) -> String {
        format!("{}.bin", self.hash)
    }

    /// The thumbnails the entry refers to: file name, use, id.
    fn thumbs(&self) -> Vec<(String, ImageUse, skarn_panel_proto::panel::ImageId)> {
        match &self.entry.kind {
            ClipKind::Image { thumb: Some(id), .. } => {
                vec![(format!("{}.thumb", self.hash), ImageUse::ClipThumb, *id)]
            }
            ClipKind::Files { items, .. } => items
                .iter()
                .enumerate()
                .filter_map(|(row, item)| {
                    item.thumb
                        .map(|id| (format!("{}-{row}.thumb", self.hash), ImageUse::FileThumb, id))
                })
                .collect(),
            _ => Vec::new(),
        }
    }
}

/// `index.json`.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Index {
    version: u32,
    next_id: u64,
    entries: Vec<Kept>,
}

/// The history and where it is kept.
struct Store {
    settings: ClipboardSettings,
    dir: PathBuf,
    blobs: Blobs,
    /// `index.json`'s writer: made the first time the history is persisted. `None` written over a
    /// pending index when persistence is switched off.
    index: Option<Debounced<Option<Index>>>,
    next_id: u64,
    entries: BTreeMap<ClipId, Kept>,
}

fn unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as i64)
}

/// Runs `job` on the blocking pool; a job that panicked or could not run gives `None`.
async fn blocking<T: Send + 'static>(job: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    tokio::task::spawn_blocking(job).await.ok()
}

/// Reads the persisted history of `dir`: the index's entries whose files are all there and safe
/// to name, newest last; files nothing names (a crash between a content write and the index's)
/// are removed. Blocking.
fn load(dir: &Path) -> (u64, Vec<Kept>) {
    if let Err(err) = create_store_dir(dir) {
        tracing::warn!("clipboard: cannot create the store: {err}");
    }
    let index = match persist::load_json::<Option<Index>>(&dir.join("index.json")) {
        Loaded::Read(Some(index)) if index.version == INDEX_VERSION => index,
        Loaded::Read(Some(index)) => {
            tracing::warn!("clipboard: an index of version {}; starting empty", index.version);
            Index::default()
        }
        _ => Index::default(),
    };
    let mut kept: Vec<Kept> = Vec::new();
    let mut hashes = std::collections::HashSet::new();
    let mut ids = std::collections::HashSet::new();
    let mut entries = index.entries;
    entries.sort_by_key(|kept| kept.entry.id);
    // The newest of duplicates wins.
    for entry in entries.into_iter().rev() {
        let sound = !entry.files.is_empty()
            && entry.files[0] == entry.blob()
            && entry.files.iter().all(|name| store_name(name))
            && entry.entry.validate().is_ok()
            && dir.join(&entry.files[0]).is_file()
            && hashes.insert(entry.hash.clone())
            && ids.insert(entry.entry.id);
        if sound {
            kept.push(entry);
        }
    }
    kept.reverse();
    let next_id = kept.last().map_or(0, |last| last.entry.id.0 + 1).max(index.next_id);
    let named: std::collections::HashSet<&str> = kept
        .iter()
        .flat_map(|kept| kept.files.iter())
        .map(String::as_str)
        .collect();
    if let Ok(files) = fs::read_dir(dir) {
        for file in files.flatten() {
            let name = file.file_name();
            let name = name.to_string_lossy();
            let keep = name == "index.json" || name.starts_with("index.json.corrupt-") || named.contains(&*name);
            if !keep && file.file_type().is_ok_and(|kind| kind.is_file()) {
                let _ = fs::remove_file(file.path());
            }
        }
    }
    (next_id, kept)
}

impl Store {
    /// The store for `settings`: the persisted history, or an empty one (the directory removed)
    /// with `persist = false`.
    async fn open(cx: &ServiceCx, settings: ClipboardSettings) -> Store {
        let dir = cx.dirs.state.join("clipboard");
        let mut store = Store {
            settings,
            dir: dir.clone(),
            blobs: Blobs::memory(),
            index: None,
            next_id: 1,
            entries: BTreeMap::new(),
        };
        if settings.persist {
            let loading = dir.clone();
            let (next_id, kept) = blocking(move || load(&loading)).await.unwrap_or_default();
            store.blobs = Blobs::Disk(dir.clone());
            store.index = Some(Debounced::new(dir.join("index.json"), &cx.persist));
            store.next_id = next_id.max(1);
            store.entries = kept.into_iter().map(|kept| (kept.entry.id, kept)).collect();
            tracing::info!("clipboard: {} entries kept from before", store.entries.len());
        } else {
            blocking(move || remove_store_dir(&dir)).await;
        }
        let pruned = store.prune();
        store.forget(pruned).await;
        cx.publish.snapshot(
            Domain::Clipboard,
            store.entries.values().map(|kept| Object::ClipEntry(kept.entry.clone())),
        );
        store.save();
        store
    }

    /// Writes the index (after the debounce), when the history is persisted.
    fn save(&self) {
        if let (true, Some(index)) = (self.settings.persist, &self.index) {
            index.set(Some(Index {
                version: INDEX_VERSION,
                next_id: self.next_id,
                entries: self.entries.values().cloned().collect(),
            }));
        }
    }

    fn take_id(&mut self) -> ClipId {
        let id = ClipId(self.next_id);
        self.next_id += 1;
        id
    }

    fn total(&self) -> u64 {
        self.entries.values().map(|kept| kept.bytes).sum()
    }

    /// Takes out the oldest entries over `history_size` and [`MAX_STORE_BYTES`] (the newest stays,
    /// whatever its size).
    fn prune(&mut self) -> Vec<Kept> {
        let mut pruned = Vec::new();
        let mut total = self.total();
        while self.entries.len() > self.settings.history_size.max(1) as usize
            || (total > MAX_STORE_BYTES && self.entries.len() > 1)
        {
            let Some((_, oldest)) = self.entries.pop_first() else {
                break;
            };
            total -= oldest.bytes;
            pruned.push(oldest);
        }
        pruned
    }

    /// Deletes the files of entries taken out.
    async fn forget(&self, gone: Vec<Kept>) {
        if gone.is_empty() {
            return;
        }
        let names: Vec<String> = gone.into_iter().flat_map(|kept| kept.files).collect();
        let blobs = self.blobs.clone();
        blocking(move || blobs.remove(&names)).await;
    }

    /// Moves the entry `id` to the top under a new id; the new entry.
    fn move_to_top(&mut self, cx: &ServiceCx, id: ClipId, source_app: Option<Option<String>>) -> Option<ClipId> {
        let mut kept = self.entries.remove(&id)?;
        cx.publish.remove(ObjectRef::ClipEntry(id));
        let new = self.take_id();
        kept.entry.id = new;
        kept.entry.copied_unix_ms = unix_ms();
        if let Some(source_app) = source_app {
            kept.entry.source_app = source_app;
        }
        cx.publish.upsert(Object::ClipEntry(kept.entry.clone()));
        self.entries.insert(new, kept);
        self.save();
        Some(new)
    }

    /// Places a new recording: at the top, or the entry already holding the same moved there.
    async fn add(&mut self, cx: &ServiceCx, recorded: Recorded, source_app: Option<String>, watched: bool) {
        let source_app = source_app.map(|app| truncate(app, bounds::STRING));
        let existing = self
            .entries
            .values()
            .find(|kept| kept.hash == recorded.hash)
            .map(|kept| kept.entry.id);
        if let Some(id) = existing {
            self.move_to_top(cx, id, Some(source_app));
            return;
        }
        let mut files = vec![format!("{}.bin", recorded.hash)];
        files.extend(recorded.thumbs.iter().map(|thumb| thumb.name.clone()));
        let bytes = recorded.blob.len() as u64
            + recorded
                .thumbs
                .iter()
                .map(|thumb| thumb.pixels.bytes().len() as u64 + 8)
                .sum::<u64>();
        let blobs = self.blobs.clone();
        let Recorded {
            hash,
            content,
            kind,
            search_text,
            blob,
            thumbs,
            thumb_side,
        } = recorded;
        let names = files.clone();
        let written = blocking(move || -> io::Result<Vec<Thumb>> {
            blobs.put(&names[0], &blob)?;
            for thumb in &thumbs {
                blobs.put(&thumb.name, &thumb_bytes(&thumb.pixels))?;
            }
            Ok(thumbs)
        })
        .await;
        let thumbs = match written {
            Some(Ok(thumbs)) => thumbs,
            Some(Err(err)) => {
                tracing::warn!("clipboard: cannot store an entry: {err}");
                let blobs = self.blobs.clone();
                blocking(move || blobs.remove(&files)).await;
                return;
            }
            None => return,
        };
        let id = self.take_id();
        let kept = Kept {
            entry: ClipEntry {
                id,
                kind,
                search_text,
                copied_unix_ms: unix_ms(),
                source_app,
            },
            hash,
            content,
            bytes,
            thumb_side,
            files,
        };
        cx.publish.upsert(Object::ClipEntry(kept.entry.clone()));
        self.entries.insert(id, kept);
        let pruned = self.prune();
        for gone in &pruned {
            cx.publish.remove(ObjectRef::ClipEntry(gone.entry.id));
        }
        self.forget(pruned).await;
        self.save();
        if watched {
            for thumb in thumbs {
                let origin = self.origin(&thumb.name);
                let _ = cx.images.send(thumb.usage, thumb.pixels, Some(origin)).await;
            }
        }
    }

    /// How a thumbnail is read again after it left the helper's cache.
    fn origin(&self, name: &str) -> Origin {
        let blobs = self.blobs.clone();
        let name = name.to_owned();
        Arc::new(move || {
            blobs
                .get(&name)
                .ok()
                .and_then(|bytes| thumb_pixels(&bytes))
                .ok_or_else(|| DecodeError::Failed("the thumbnail is gone".into()))
        })
    }

    /// Skarn shows the manager: every thumbnail it lacks is sent, made again first when the size
    /// changed since, and the file rows say again whether their files exist.
    async fn show(&mut self, cx: &ServiceCx, side: u32) {
        let ids: Vec<ClipId> = self.entries.keys().rev().copied().collect();
        let mut changed = false;
        for id in ids {
            let Some(kept) = self.entries.get(&id).cloned() else {
                continue;
            };
            let mut updated = kept.clone();
            if kept.content == Content::Image && kept.thumb_side != side {
                if let Some(thumb) = self.remake_thumb(cx, &kept, side).await {
                    if let ClipKind::Image { thumb: old, .. } = &mut updated.entry.kind {
                        *old = Some(thumb);
                    }
                    updated.thumb_side = side;
                }
            }
            if let ClipKind::Files { items, .. } = &mut updated.entry.kind {
                let paths: Vec<Option<PathBuf>> = uri_list_paths(items);
                let exists = blocking(move || {
                    paths
                        .iter()
                        .map(|path| path.as_ref().is_none_or(|path| path.exists()))
                        .collect::<Vec<bool>>()
                })
                .await
                .unwrap_or_default();
                for (item, exists) in items.iter_mut().zip(exists) {
                    item.exists = exists;
                }
            }
            if updated != kept {
                cx.publish.upsert(Object::ClipEntry(updated.entry.clone()));
                self.entries.insert(id, updated.clone());
                changed = true;
            }
            for (name, usage, thumb) in updated.thumbs() {
                if cx.images.holds(thumb) {
                    continue;
                }
                let blobs = self.blobs.clone();
                let file = name.clone();
                let pixels = blocking(move || blobs.get(&file).ok().and_then(|bytes| thumb_pixels(&bytes)))
                    .await
                    .flatten();
                match pixels {
                    Some(pixels) => {
                        let _ = cx.images.send(usage, pixels, Some(self.origin(&name))).await;
                    }
                    None => tracing::debug!("clipboard: the thumbnail {name} is missing"),
                }
            }
        }
        if changed {
            self.save();
        }
    }

    /// A picture entry's thumbnail made again at `side` from its content, stored; its id.
    async fn remake_thumb(&self, cx: &ServiceCx, kept: &Kept, side: u32) -> Option<skarn_panel_proto::panel::ImageId> {
        let blobs = self.blobs.clone();
        let (blob, name) = (kept.blob(), format!("{}.thumb", kept.hash));
        let made = cx
            .images
            .run(move || {
                let bytes = blobs.get(&blob).map_err(|err| DecodeError::Failed(err.to_string()))?;
                let limits = picture_limits(bytes.len());
                let fit = Fit::Within {
                    width: limits.side,
                    height: limits.side,
                };
                let thumb = image_thumb(&images::decode(Input::Encoded(&bytes), fit, &limits)?, side);
                blobs
                    .put(&name, &thumb_bytes(&thumb))
                    .map_err(|err| DecodeError::Failed(err.to_string()))?;
                Ok(thumb.id())
            })
            .await;
        match made {
            Ok(id) => Some(id),
            Err(err) => {
                tracing::debug!("clipboard: cannot make a thumbnail again: {err}");
                None
            }
        }
    }

    /// `ClipboardRestore`: one sealed memfd per form, then the entry moves to the top.
    async fn restore(&mut self, cx: &ServiceCx, id: ClipId) -> Result<(Answer, Vec<OwnedFd>), Failure> {
        let answer = self.read(id).await?;
        self.move_to_top(cx, id, None);
        Ok(answer)
    }

    /// `ClipboardRead`: the forms of an entry, as a restore answers them, and nothing else
    /// changes.
    async fn read(&self, id: ClipId) -> Result<(Answer, Vec<OwnedFd>), Failure> {
        let kept = self.entries.get(&id).ok_or(Failure::Gone)?.clone();
        let blobs = self.blobs.clone();
        let made = blocking(move || -> io::Result<(Vec<Vec<String>>, Vec<OwnedFd>)> {
            let blob = blobs.get(&kept.blob())?;
            let mimes = |list: &[&str]| list.iter().map(|mime| (*mime).to_owned()).collect::<Vec<String>>();
            let forms: Vec<(Vec<String>, Vec<u8>)> = match kept.content {
                Content::Text => vec![(mimes(&TEXT_MIME_TYPES), blob.to_vec())],
                Content::Image => vec![(mimes(&["image/png"]), blob.to_vec())],
                Content::Files => vec![
                    (mimes(&["text/uri-list"]), blob.to_vec()),
                    (mimes(&["text/plain;charset=utf-8"]), uri_list_text(&blob)),
                ],
            };
            let mut entries = Vec::new();
            let mut fds = Vec::new();
            for (mimes, bytes) in forms {
                fds.push(images::seal(&bytes)?);
                entries.push(mimes);
            }
            Ok((entries, fds))
        })
        .await;
        match made {
            Some(Ok((entries, fds))) => Ok((Answer::ClipboardContent { entries }, fds)),
            Some(Err(err)) => Err(Failure::Failed(format!("cannot read the entry: {err}"))),
            None => Err(Failure::Failed("cannot read the entry".into())),
        }
    }

    /// `ClipboardDelete`.
    async fn delete(&mut self, cx: &ServiceCx, id: ClipId) -> Result<Answer, Failure> {
        let kept = self.entries.remove(&id).ok_or(Failure::Gone)?;
        cx.publish.remove(ObjectRef::ClipEntry(id));
        self.forget(vec![kept]).await;
        self.save();
        Ok(Answer::Ok)
    }

    /// `ClipboardWipe`: every entry and every file.
    async fn wipe(&mut self, cx: &ServiceCx) -> Result<Answer, Failure> {
        self.entries.clear();
        cx.publish.snapshot(Domain::Clipboard, []);
        let blobs = self.blobs.clone();
        blocking(move || blobs.wipe()).await;
        self.save();
        Ok(Answer::Ok)
    }

    /// A reload's new settings: persistence switched, the history shortened.
    async fn reconfigure(&mut self, cx: &ServiceCx, settings: ClipboardSettings) {
        let was = self.settings;
        self.settings = settings;
        if was.persist && !settings.persist {
            // Into memory, then off the disk.
            let (from, to) = (self.blobs.clone(), Blobs::memory());
            let names: Vec<String> = self.entries.values().flat_map(|kept| kept.files.clone()).collect();
            let dir = self.dir.clone();
            let moved = to.clone();
            blocking(move || {
                for name in &names {
                    if let Ok(bytes) = from.get(name) {
                        let _ = moved.put(name, &bytes);
                    }
                }
                remove_store_dir(&dir);
            })
            .await;
            self.blobs = to;
            if let Some(index) = &self.index {
                index.set(None);
            }
            tracing::info!("clipboard: the history is no longer kept on disk");
        } else if !was.persist && settings.persist {
            let (from, to) = (self.blobs.clone(), Blobs::Disk(self.dir.clone()));
            let names: Vec<String> = self.entries.values().flat_map(|kept| kept.files.clone()).collect();
            let moved = to.clone();
            blocking(move || {
                for name in &names {
                    if let Err(err) = from.get(name).and_then(|bytes| moved.put(name, &bytes)) {
                        tracing::warn!("clipboard: cannot store an entry: {err}");
                    }
                }
            })
            .await;
            self.blobs = to;
            if self.index.is_none() {
                self.index = Some(Debounced::new(self.dir.join("index.json"), &cx.persist));
            }
            tracing::info!("clipboard: the history is kept on disk");
        }
        let pruned = self.prune();
        for gone in &pruned {
            cx.publish.remove(ObjectRef::ClipEntry(gone.entry.id));
        }
        self.forget(pruned).await;
        self.save();
    }
}

/// The local paths of file rows, as recorded (`None` for a URI that is not a local file).
fn uri_list_paths(items: &[FileItem]) -> Vec<Option<PathBuf>> {
    items
        .iter()
        .map(|item| Path::new(&item.path).is_absolute().then(|| PathBuf::from(&item.path)))
        .collect()
}

// ---------------------------------------------------------------------------------------------
// The service
// ---------------------------------------------------------------------------------------------

/// An offer whose pipe has not come yet.
#[derive(Debug)]
struct Offer {
    serial: u64,
    mime: String,
    class: Class,
    source_app: Option<String>,
}

/// A pipe read and recorded.
struct Finished {
    recorded: Recorded,
    source_app: Option<String>,
}

/// The thumbnail side Skarn asked for.
fn thumb_side(cx: &ServiceCx) -> u32 {
    match cx.sizes.borrow().clip_thumb {
        0 => DEFAULT_THUMB,
        side => side.min(ImageUse::ClipThumb.limit().0),
    }
}

async fn run(cx: ServiceCx) {
    let (done_tx, mut done_rx) = mpsc::unbounded_channel::<Finished>();
    let reads = Arc::new(Semaphore::new(READS_IN_FLIGHT));
    let icons = IconsCell::default();
    let mut config = cx.config.clone();
    let mut watch = cx.watch.clone();
    let mut sizes = cx.sizes.clone();
    let mut offers: VecDeque<Offer> = VecDeque::new();

    let settings = config.borrow_and_update().clipboard;
    let mut store = enable(&cx, None, settings).await;
    let mut watched = watch.borrow_and_update().contains(WatchSet::CLIPBOARD);
    let mut side = {
        sizes.borrow_and_update();
        thumb_side(&cx)
    };
    if let (Some(store), true) = (store.as_mut(), watched) {
        store.show(&cx, side).await;
    }

    loop {
        tokio::select! {
            notice = cx.next_notice() => match notice {
                Some(Notice::ClipboardOffered { serial, mime_types, source }) => {
                    let Some(store) = &store else { continue };
                    if source.sandboxed && !store.settings.record_sandboxed {
                        continue;
                    }
                    let Some((mime, class)) = choose(&mime_types) else {
                        tracing::debug!("clipboard: nothing to record of offer {serial}");
                        continue;
                    };
                    offers.push_back(Offer { serial, mime: mime.clone(), class, source_app: source.app_id });
                    while offers.len() > PENDING_OFFERS {
                        offers.pop_front();
                    }
                    cx.publish.clipboard_want(serial, mime);
                }
                Some(Notice::ClipboardData { serial, mime_type, pipe }) => {
                    let Some(store) = &store else { continue };
                    let Some(at) = offers.iter().position(|offer| offer.serial == serial && offer.mime == mime_type)
                    else {
                        tracing::debug!("clipboard: a pipe for no pending offer ({serial})");
                        continue;
                    };
                    let offer = offers.remove(at).expect("just found");
                    let Ok(permit) = reads.clone().try_acquire_owned() else {
                        tracing::debug!("clipboard: {READS_IN_FLIGHT} offers being read; offer {serial} dropped");
                        continue;
                    };
                    let cap = offer.class.cap(&store.settings);
                    let (images, icons, done) = (cx.images.clone(), icons.clone(), done_tx.clone());
                    let theme = cx.config.borrow().icon_theme.clone();
                    tokio::spawn(async move {
                        let _permit = permit;
                        let bytes = match read_pipe(pipe, cap).await {
                            Ok(bytes) => bytes,
                            Err(why) => {
                                tracing::debug!("clipboard: offer {serial} not recorded: {why}");
                                return;
                            }
                        };
                        let class = offer.class;
                        let recorded = images
                            .run(move || Ok(record(class, bytes, side, move || icons.get(&theme))))
                            .await;
                        match recorded {
                            Ok(Ok(recorded)) => {
                                let _ = done.send(Finished { recorded, source_app: offer.source_app });
                            }
                            Ok(Err(why)) => tracing::debug!("clipboard: offer {serial} not recorded: {why}"),
                            Err(err) => tracing::debug!("clipboard: offer {serial} not recorded: {err}"),
                        }
                    });
                }
                Some(Notice::ClipboardCleared) => {}
                Some(other) => tracing::debug!("clipboard: ignored {other:?}"),
                None => return,
            },
            request = cx.next_request() => match request {
                Some(request) => answer(&cx, store.as_mut(), request).await,
                None => return,
            },
            Some(finished) = done_rx.recv() => {
                if let Some(store) = store.as_mut() {
                    store.add(&cx, finished.recorded, finished.source_app, watched).await;
                }
            }
            changed = config.changed() => {
                if changed.is_err() {
                    return;
                }
                let settings = config.borrow_and_update().clipboard;
                store = enable(&cx, store, settings).await;
                if let (Some(store), true) = (store.as_mut(), watched) {
                    store.show(&cx, side).await;
                }
            }
            changed = watch.changed() => {
                if changed.is_err() {
                    return;
                }
                let now = watch.borrow_and_update().contains(WatchSet::CLIPBOARD);
                if let (Some(store), true) = (store.as_mut(), now && !watched) {
                    store.show(&cx, side).await;
                }
                watched = now;
            }
            changed = sizes.changed() => {
                if changed.is_err() {
                    return;
                }
                sizes.borrow_and_update();
                let new = thumb_side(&cx);
                if new != side {
                    side = new;
                    if let (Some(store), true) = (store.as_mut(), watched) {
                        store.show(&cx, side).await;
                    }
                }
            }
        }
    }
}

/// The store for `settings` given the one there was: opened, reconfigured, or closed (the
/// history left on disk) with `enable = false`.
async fn enable(cx: &ServiceCx, store: Option<Store>, settings: Option<ClipboardSettings>) -> Option<Store> {
    match (store, settings) {
        (None, None) => {
            cx.status(ServiceState::Disabled);
            cx.publish.snapshot(Domain::Clipboard, []);
            None
        }
        (Some(_), None) => {
            tracing::info!("clipboard: the history is off");
            cx.status(ServiceState::Disabled);
            cx.publish.snapshot(Domain::Clipboard, []);
            None
        }
        (None, Some(settings)) => {
            let store = Store::open(cx, settings).await;
            cx.status(ServiceState::Ready);
            Some(store)
        }
        (Some(mut store), Some(settings)) => {
            if store.settings != settings {
                store.reconfigure(cx, settings).await;
            }
            Some(store)
        }
    }
}

async fn answer(cx: &ServiceCx, store: Option<&mut Store>, request: Request) {
    let Request { body, reply } = request;
    let Some(store) = store else {
        reply.send(Err(Failure::Unavailable(Service::Clipboard)));
        return;
    };
    match body {
        Req::ClipboardRestore { entry } => match store.restore(cx, entry).await {
            Ok((answer, fds)) => reply.send_with_fds(Ok(answer), fds),
            Err(failure) => reply.send(Err(failure)),
        },
        Req::ClipboardRead { entry } => match store.read(entry).await {
            Ok((answer, fds)) => reply.send_with_fds(Ok(answer), fds),
            Err(failure) => reply.send(Err(failure)),
        },
        Req::ClipboardDelete { entry } => reply.send(store.delete(cx, entry).await),
        Req::ClipboardWipe => reply.send(store.wipe(cx).await),
        _ => reply.send(Err(Failure::Invalid("not a clipboard request".into()))),
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Seek, Write};
    use std::thread::JoinHandle;

    use rustix::fs::SealFlags;
    use skarn_panel_proto::BUILD_ID;
    use skarn_panel_proto::panel::{ClipSource, ImageSizes, PanelHelperConfig, ReqId, SkarnHello, ToHelper, ToSkarn};
    use skarn_panel_proto::testing::{Peer, PeerError};

    use super::*;
    use crate::{BusAddresses, Dirs, Environment, Exit, Seams, serve};

    /// How long the tests wait for the helper.
    const WAIT: Duration = Duration::from_secs(10);

    /// How long a test watches for something that must not happen.
    const QUIET: Duration = Duration::from_millis(400);

    fn settings(persist: bool) -> ClipboardSettings {
        ClipboardSettings {
            history_size: 50,
            max_item_bytes: 32 << 20,
            persist,
            record_sandboxed: false,
        }
    }

    fn config(root: &Path, clipboard: Option<ClipboardSettings>) -> PanelHelperConfig {
        PanelHelperConfig {
            favourites_file: root.join("favourites.json"),
            calculator: Default::default(),
            currency_rates: false,
            weather: None,
            notifications: None,
            clipboard,
            wallpaper_folder: root.join("wallpapers"),
            tray: false,
            gpu: Default::default(),
            sandbox: false,
            icon_theme: "breeze".into(),
            lock_on_sleep: false,
            lock_on_logind_request: false,
            network: None,
            bluetooth: None,
        }
    }

    /// The helper's core with the clipboard store alone, on a thread of its own, its state under
    /// `root` (kept by the test across restarts).
    struct Helper {
        peer: Peer,
        thread: Option<JoinHandle<Exit>>,
        root: PathBuf,
        next_req: u32,
        /// Messages skipped by [`Helper::take`], oldest first.
        backlog: VecDeque<(ToSkarn, Vec<OwnedFd>)>,
    }

    impl Helper {
        fn start(root: &Path, clipboard: Option<ClipboardSettings>) -> Helper {
            Helper::spawn(root, clipboard, false)
        }

        fn spawn(root: &Path, clipboard: Option<ClipboardSettings>, paused: bool) -> Helper {
            let (mut peer, theirs) = Peer::pair().unwrap();
            peer.set_timeout(WAIT);
            let env = Environment {
                seams: Seams::default().into(),
                dirs: Dirs {
                    state_root: root.join("state/skarn"),
                    state: root.join("state/skarn/panel"),
                    cache_root: root.join("cache/skarn"),
                    cache: root.join("cache/skarn/panel"),
                    thumbnails: root.join("cache/thumbnails"),
                    qalculate: root.join("data/qalculate"),
                }
                .into(),
                buses: BusAddresses::default(),
            };
            let hello = SkarnHello {
                build: BUILD_ID,
                skarn_pid: std::process::id(),
                config: config(root, clipboard),
                sizes: ImageSizes::default(),
                held_images: Vec::new(),
                locked: false,
                watch: WatchSet::empty(),
            };
            let thread = std::thread::spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .start_paused(paused)
                    .build()
                    .unwrap();
                runtime.block_on(serve(theirs, hello, env, vec![spec()], std::future::pending()))
            });
            let mut helper = Helper {
                peer,
                thread: Some(thread),
                root: root.to_owned(),
                next_req: 1,
                backlog: VecDeque::new(),
            };
            assert!(matches!(helper.recv(), Some((ToSkarn::Hello(_), _))));
            helper
        }

        fn store(&self) -> PathBuf {
            self.root.join("state/skarn/panel/clipboard")
        }

        fn recv(&mut self) -> Option<(ToSkarn, Vec<OwnedFd>)> {
            match self.peer.recv::<ToSkarn>() {
                Ok(msg) => Some(msg),
                Err(PeerError::Timeout) => None,
                Err(err) => panic!("the link broke: {err:?}"),
            }
        }

        /// The first message `pick` accepts, from those skipped before or new ones; the others
        /// are kept for later calls (a batch's order is images, objects, then replies, whatever
        /// order a test looks for them in).
        fn take(&mut self, what: &str, mut pick: impl FnMut(&ToSkarn) -> bool) -> (ToSkarn, Vec<OwnedFd>) {
            if let Some(at) = self.backlog.iter().position(|(msg, _)| pick(msg)) {
                return self.backlog.remove(at).expect("just found");
            }
            loop {
                let (msg, fds) = self.recv().unwrap_or_else(|| panic!("no {what} in time"));
                if pick(&msg) {
                    return (msg, fds);
                }
                self.backlog.push_back((msg, fds));
            }
        }

        /// What `pick` makes of the first message it accepts.
        fn until<T>(&mut self, what: &str, mut pick: impl FnMut(&ToSkarn) -> Option<T>) -> T {
            let (msg, _) = self.take(what, |msg| pick(msg).is_some());
            pick(&msg).expect("accepted")
        }

        /// Whether a message `pick` takes is among those skipped or arrives before the link is
        /// quiet for [`QUIET`]; forgets them all.
        fn any(&mut self, mut pick: impl FnMut(&ToSkarn) -> bool) -> bool {
            let mut found = self.backlog.drain(..).any(|(msg, _)| pick(&msg));
            self.peer.set_timeout(QUIET);
            while let Some((msg, _)) = self.recv() {
                found |= pick(&msg);
            }
            self.peer.set_timeout(WAIT);
            found
        }

        /// The entries of the clipboard's snapshot, oldest first.
        fn snapshot(&mut self) -> Vec<ClipEntry> {
            self.until("clipboard snapshot", |msg| {
                matches!(
                    msg,
                    ToSkarn::Snapshot {
                        domain: Domain::Clipboard
                    }
                )
                .then_some(())
            });
            let mut entries = Vec::new();
            loop {
                match self.recv().expect("the snapshot's Done").0 {
                    ToSkarn::Upsert(Object::ClipEntry(entry)) => entries.push(entry),
                    ToSkarn::Done { .. } => return entries,
                    _ => {}
                }
            }
        }

        fn send(&self, msg: ToHelper, fds: Vec<OwnedFd>) {
            self.peer.send(&msg, fds).unwrap();
        }

        fn offer_from(&self, serial: u64, mimes: &[&str], source: ClipSource) {
            self.send(
                ToHelper::ClipboardOffered {
                    serial,
                    mime_types: mimes.iter().map(|mime| (*mime).to_owned()).collect(),
                    source,
                },
                Vec::new(),
            );
        }

        /// Offers `mimes` and returns the one the store wants.
        fn offer(&mut self, serial: u64, mimes: &[&str]) -> String {
            self.offer_from(
                serial,
                mimes,
                ClipSource {
                    app_id: Some("org.example.Editor".into()),
                    ..ClipSource::default()
                },
            );
            self.until("ClipboardWant", |msg| match msg {
                ToSkarn::ClipboardWant {
                    serial: want,
                    mime_type,
                } => {
                    assert_eq!(*want, serial, "the want answers the latest offer");
                    Some(mime_type.clone())
                }
                _ => None,
            })
        }

        /// Hands the store a pipe `bytes` are written into, as the selection's source would.
        fn feed(&self, serial: u64, mime: &str, bytes: Vec<u8>) -> JoinHandle<()> {
            let (reader, mut writer) = std::io::pipe().unwrap();
            // What fits the pipe is written and closed before the pipe goes, so a paused clock
            // never beats the source.
            let writer = if bytes.len() <= 4096 {
                writer.write_all(&bytes).unwrap();
                drop(writer);
                None
            } else {
                Some(writer)
            };
            self.send(
                ToHelper::ClipboardData {
                    serial,
                    mime_type: mime.to_owned(),
                },
                vec![OwnedFd::from(reader)],
            );
            std::thread::spawn(move || {
                if let Some(mut writer) = writer {
                    let _ = writer.write_all(&bytes);
                }
            })
        }

        fn entry(&mut self) -> ClipEntry {
            self.until("ClipEntry upsert", |msg| match msg {
                ToSkarn::Upsert(Object::ClipEntry(entry)) => Some(entry.clone()),
                _ => None,
            })
        }

        /// Copies `bytes` as the type the store picks of `mimes` and returns the entry it became.
        fn copy(&mut self, serial: u64, mimes: &[&str], bytes: &[u8]) -> ClipEntry {
            let mime = self.offer(serial, mimes);
            self.feed(serial, &mime, bytes.to_vec()).join().unwrap();
            self.entry()
        }

        fn copy_text(&mut self, serial: u64, text: &str) -> ClipEntry {
            self.copy(serial, &["text/plain;charset=utf-8"], text.as_bytes())
        }

        fn request(&mut self, body: Req) -> (Result<Answer, Failure>, Vec<OwnedFd>) {
            let req = ReqId(self.next_req);
            self.next_req += 1;
            self.send(ToHelper::Request { req, body }, Vec::new());
            let (msg, fds) = self.take(
                "Reply",
                |msg| matches!(msg, ToSkarn::Reply { req: to, .. } if *to == req),
            );
            let ToSkarn::Reply { result, .. } = msg else {
                unreachable!("taken as a reply")
            };
            (result, fds)
        }

        fn finish(mut self) {
            self.send(ToHelper::Shutdown, Vec::new());
            assert_eq!(self.thread.take().unwrap().join().unwrap(), Exit::Normal);
        }
    }

    fn mode(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    /// The store's files that hold content or thumbnails.
    fn stored(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .map(|files| {
                files
                    .flatten()
                    .map(|file| file.file_name().to_string_lossy().into_owned())
                    .filter(|name| store_name(name))
                    .collect()
            })
            .unwrap_or_default();
        names.sort();
        names
    }

    /// Waits until the store's files are `count`.
    fn wait_stored(dir: &Path, count: usize) -> Vec<String> {
        let deadline = std::time::Instant::now() + WAIT;
        loop {
            let names = stored(dir);
            if names.len() == count || std::time::Instant::now() > deadline {
                return names;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn read_memfd(fd: OwnedFd) -> Vec<u8> {
        let seals = rustix::fs::fcntl_get_seals(&fd).unwrap();
        assert!(
            seals.contains(SealFlags::SHRINK | SealFlags::GROW | SealFlags::WRITE | SealFlags::SEAL),
            "{seals:?}"
        );
        let mut file = fs::File::from(fd);
        file.rewind().unwrap();
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).unwrap();
        bytes
    }

    fn png(width: u32, height: u32) -> Vec<u8> {
        let image = image::RgbaImage::from_fn(width, height, |x, y| image::Rgba([x as u8 * 5, y as u8 * 7, 90, 255]));
        let mut out = Vec::new();
        image
            .write_to(&mut io::Cursor::new(&mut out), ImageFormat::Png)
            .unwrap();
        out
    }

    fn jpeg(width: u32, height: u32) -> Vec<u8> {
        let image = image::RgbImage::from_fn(width, height, |x, y| image::Rgb([x as u8 * 3, y as u8 * 3, 200]));
        let mut out = Vec::new();
        image
            .write_to(&mut io::Cursor::new(&mut out), ImageFormat::Jpeg)
            .unwrap();
        out
    }

    /// Writes into `writer` until the reader's end is closed.
    fn wait_closed(mut writer: std::io::PipeWriter, what: &str) {
        let deadline = std::time::Instant::now() + WAIT;
        loop {
            match writer.write(b"more") {
                Err(err) if err.kind() == io::ErrorKind::BrokenPipe => return,
                Err(err) => panic!("{err}"),
                Ok(_) => assert!(std::time::Instant::now() < deadline, "{what}"),
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    // -----------------------------------------------------------------------------------------
    // Units
    // -----------------------------------------------------------------------------------------

    #[test]
    fn the_mime_choice_follows_the_order() {
        let pick = |mimes: &[&str]| choose(&mimes.iter().map(|mime| (*mime).to_owned()).collect::<Vec<_>>());
        assert_eq!(
            pick(&["text/html", "text/plain", "image/png", "text/uri-list"]),
            Some(("image/png".into(), Class::Image))
        );
        assert_eq!(
            pick(&["image/gif", "image/jpeg", "text/plain"]),
            Some(("image/jpeg".into(), Class::Image)),
            "a picture the helper decodes before text; a GIF is passed over"
        );
        assert_eq!(
            pick(&["image/gif", "text/plain"]),
            Some(("text/plain".into(), Class::Utf8))
        );
        assert_eq!(
            pick(&["text/plain", "text/uri-list", "UTF8_STRING"]),
            Some(("text/uri-list".into(), Class::UriList))
        );
        assert_eq!(
            pick(&["STRING", "text/plain", "UTF8_STRING", "text/plain; charset=UTF-8"]),
            Some(("text/plain; charset=UTF-8".into(), Class::Utf8)),
            "parameters are compared without case or spaces, and answered as offered"
        );
        assert_eq!(
            pick(&["STRING", "text/plain", "UTF8_STRING"]),
            Some(("UTF8_STRING".into(), Class::Utf8))
        );
        assert_eq!(
            pick(&["STRING", "text/plain"]),
            Some(("text/plain".into(), Class::Utf8))
        );
        assert_eq!(pick(&["STRING", "TEXT"]), Some(("STRING".into(), Class::Latin1)));
        assert_eq!(
            pick(&["text/html", "application/x-kde-cutselection", "utf8_string"]),
            None
        );
        assert_eq!(pick(&[]), None);
    }

    #[test]
    fn colours_and_links_are_told_from_text() {
        assert_eq!(colour("#f80"), Some([255, 136, 0, 255]));
        assert_eq!(colour("  #FF8800\n"), Some([255, 136, 0, 255]));
        assert_eq!(colour("#ff880080"), Some([255, 136, 0, 128]));
        assert_eq!(colour("rgb(10, 20, 30)"), Some([10, 20, 30, 255]));
        assert_eq!(colour("RGBA(10,20,30,0.5)"), Some([10, 20, 30, 128]));
        assert_eq!(colour("rgb(100%, 0%, 50%)"), Some([255, 0, 128, 255]));
        for not in [
            "#ff88",
            "#gg0000",
            "rgb(256, 0, 0)",
            "rgb(1, 2)",
            "the colour #fff",
            "#",
            "rgb()",
        ] {
            assert_eq!(colour(not), None, "{not}");
        }
        assert_eq!(
            link(" https://example.org/a?b#c \n").as_deref(),
            Some("https://example.org/a?b#c")
        );
        assert_eq!(link("HTTP://example.org").as_deref(), Some("HTTP://example.org"));
        for not in [
            "https://",
            "ftp://example.org",
            "see https://example.org",
            "https://a.org https://b.org",
            "example.org",
        ] {
            assert_eq!(link(not), None, "{not}");
        }
    }

    #[test]
    fn uri_lists_name_local_files() {
        let list = uri_list(
            "# a comment\r\nfile:///home/u/My%20File.txt\r\nfile://localhost/tmp/x\nfile://other/y\nhttps://e.org/z\n\n",
        );
        assert_eq!(
            list.iter().map(|uri| uri.path.clone()).collect::<Vec<_>>(),
            [
                Some(PathBuf::from("/home/u/My File.txt")),
                Some(PathBuf::from("/tmp/x")),
                None,
                None
            ]
        );
        assert_eq!(list[3].uri, "https://e.org/z");
        assert_eq!(file_path("file:///bad%zz"), None);
        assert_eq!(
            uri_list_text(b"file:///a%20b\nhttps://e.org/\n"),
            b"/a b\nhttps://e.org/".to_vec()
        );
    }

    #[test]
    fn previews_are_short_and_printable() {
        let text = "\n\n  \nfirst\x07line\nsecond\nthird\nfourth\nfifth";
        assert_eq!(preview(text), "first line\nsecond\nthird\nfourth");
        let long = "é".repeat(5000);
        let cut = preview(&long);
        assert!(cut.len() <= bounds::CLIP_PREVIEW && cut.chars().all(|c| c == 'é'));
        assert_eq!(search_text("Hello\u{0}World"), "hello world");
    }

    #[test]
    fn the_glob_database_types_files_and_names_icons() {
        let dir = tempfile::tempdir().unwrap();
        let (important, other) = (dir.path().join("home"), dir.path().join("system"));
        fs::create_dir_all(important.join("mime")).unwrap();
        fs::create_dir_all(other.join("mime")).unwrap();
        fs::write(
            other.join("mime/globs2"),
            "# comment\n50:text/plain:*.txt\n50:application/x-compressed-tar:*.tar.gz\n\
             50:application/gzip:*.gz\n90:text/x-makefile:Makefile\n50:text/x-c:*.C:cs\n\
             50:image/png:*.png\n40:text/x-weird:*.[ab]\n",
        )
        .unwrap();
        fs::write(important.join("mime/globs2"), "50:text/x-mine:*.txt\n").unwrap();
        fs::write(
            other.join("mime/generic-icons"),
            "text/plain:text-x-generic\nimage/png:image-x-generic\n",
        )
        .unwrap();
        fs::write(other.join("mime/icons"), "application/gzip:package-x-compressed\n").unwrap();
        let db = MimeDb::load_from(&[important.clone(), other.clone()]);
        assert_eq!(
            db.lookup("notes.TXT"),
            Some("text/x-mine"),
            "the more important directory wins"
        );
        assert_eq!(
            db.lookup("a.tar.gz"),
            Some("application/x-compressed-tar"),
            "the longest suffix"
        );
        assert_eq!(db.lookup("a.gz"), Some("application/gzip"));
        assert_eq!(db.lookup("Makefile"), Some("text/x-makefile"));
        assert_eq!(db.lookup("x.C"), Some("text/x-c"));
        assert_eq!(db.lookup("x.c"), None, "a case-sensitive pattern");
        assert_eq!(db.lookup("x.a"), None, "complex globs are not read");
        assert_eq!(
            db.icon_names("application/gzip"),
            ["package-x-compressed", "application-gzip", "application-x-generic"]
        );
        assert_eq!(db.icon_names("image/png"), ["image-png", "image-x-generic"]);

        // A theme with the generic picture icon only: a PNG's row gets that one.
        let theme = other.join("icons/test-theme/scalable/mimetypes");
        fs::create_dir_all(&theme).unwrap();
        fs::write(theme.join("image-x-generic.svg"), "<svg/>").unwrap();
        fs::write(theme.join("text-x-mine.svg"), "<svg/>").unwrap();
        let breeze = other.join("icons/test-theme/mimetypes/64");
        fs::create_dir_all(&breeze).unwrap();
        fs::write(breeze.join("application-gzip.svg"), "<svg/>").unwrap();
        let icons = Icons::load("test-theme", &[important, other]);
        assert_eq!(
            icons.icon(Some("image/png"), false),
            IconRef::Name("image-x-generic".into())
        );
        assert_eq!(
            icons.icon(Some("text/x-mine"), false),
            IconRef::Name("text-x-mine".into())
        );
        assert_eq!(
            icons.icon(Some("application/gzip"), false),
            IconRef::Name("application-gzip".into()),
            "the mimetypes/<size> layout"
        );
        assert_eq!(icons.icon(None, true), IconRef::Name("folder".into()));
        assert_eq!(
            icons.icon(Some("text/x-unknown"), false),
            IconRef::Name("text-x-generic".into()),
            "nothing in the theme: the generic name"
        );
    }

    #[test]
    fn only_the_store_s_own_names_are_touched() {
        let hash = "0123456789abcdef".repeat(4);
        assert!(store_name(&format!("{hash}.bin")));
        assert!(store_name(&format!("{hash}.thumb")));
        assert!(store_name(&format!("{hash}-4.thumb")));
        for bad in [
            format!("{hash}.json"),
            format!("{hash}-10.thumb"),
            format!("../{hash}.bin"),
            format!("{}.bin", hash.to_uppercase()),
            "index.json".into(),
            format!("{hash}-4.bin"),
        ] {
            assert!(!store_name(&bad), "{bad}");
        }
    }

    #[test]
    fn thumbnails_round_trip_through_their_files() {
        let pixels = Pixels::from_premultiplied_bgra(2, 1, vec![1, 2, 3, 255, 4, 5, 6, 128]).unwrap();
        assert_eq!(thumb_pixels(&thumb_bytes(&pixels)), Some(pixels));
        assert_eq!(thumb_pixels(&[1, 0, 0, 0, 1, 0, 0, 0, 9]), None);
    }

    // -----------------------------------------------------------------------------------------
    // Against a fake Skarn
    // -----------------------------------------------------------------------------------------

    /// 01 §14.2 HLP.10: the one mime type wanted, and nothing wanted of an offer with nothing to
    /// record or from a sandboxed application with `record_sandboxed = false`; a pipe for no
    /// pending offer is closed unread.
    #[test]
    fn offers_get_one_want_or_none() {
        let dir = tempfile::tempdir().unwrap();
        let mut helper = Helper::start(dir.path(), Some(settings(false)));
        helper.offer_from(1, &["text/html", "application/x-foo"], ClipSource::default());
        helper.offer_from(
            2,
            &["text/plain"],
            ClipSource {
                app_id: Some("org.example.Flatpak".into()),
                sandboxed: true,
                ..ClipSource::default()
            },
        );
        assert_eq!(
            helper.offer(3, &["text/html", "text/plain", "image/png", "UTF8_STRING"]),
            "image/png",
            "the first want answers offer 3: 1 and 2 got none"
        );
        let (reader, writer) = std::io::pipe().unwrap();
        helper.send(
            ToHelper::ClipboardData {
                serial: 3,
                mime_type: "text/plain".into(),
            },
            vec![OwnedFd::from(reader)],
        );
        wait_closed(writer, "a pipe of the wrong type stays open");
        helper.finish();

        let mut sandboxed = settings(false);
        sandboxed.record_sandboxed = true;
        let mut helper = Helper::start(dir.path(), Some(sandboxed));
        helper.offer_from(
            4,
            &["text/plain"],
            ClipSource {
                sandboxed: true,
                ..ClipSource::default()
            },
        );
        let wanted = helper.until("ClipboardWant", |msg| match msg {
            ToSkarn::ClipboardWant { serial, .. } => Some(*serial),
            _ => None,
        });
        assert_eq!(wanted, 4);
        helper.finish();
    }

    /// 01 §14.2 HLP.10: text and its kinds, read from the pipe; `source_app` from the offer.
    #[test]
    fn text_colours_and_links_are_recorded() {
        let dir = tempfile::tempdir().unwrap();
        let mut helper = Helper::start(dir.path(), Some(settings(false)));
        assert!(helper.snapshot().is_empty());
        let text = helper.copy_text(1, "Hello\nWorld");
        assert_eq!(
            text.kind,
            ClipKind::Text {
                preview: "Hello\nWorld".into(),
                bytes: 11
            }
        );
        assert_eq!(text.search_text, "hello\nworld");
        assert_eq!(text.source_app.as_deref(), Some("org.example.Editor"));
        assert!(text.copied_unix_ms > 0);
        let colour = helper.copy_text(2, "#ff8800");
        assert_eq!(
            colour.kind,
            ClipKind::Color {
                rgba: [255, 136, 0, 255],
                text: "#ff8800".into()
            }
        );
        assert!(colour.id > text.id, "newest is largest");
        let link = helper.copy(3, &["UTF8_STRING"], b"https://example.org/page");
        assert_eq!(
            link.kind,
            ClipKind::Link {
                url: "https://example.org/page".into()
            }
        );
        let latin = helper.copy(4, &["STRING"], b"caf\xe9");
        assert!(matches!(latin.kind, ClipKind::Text { preview, .. } if preview == "café"));
        helper.finish();
    }

    /// 01 §14.2 HLP.10: over the cap nothing is recorded; a source that never finishes is given
    /// up after [`READ_PATIENCE`] (on the paused clock) and its pipe closed.
    #[test]
    fn caps_and_timeouts_drop_the_offer() {
        let dir = tempfile::tempdir().unwrap();
        let mut small = settings(false);
        small.max_item_bytes = 1024;
        let mut helper = Helper::spawn(dir.path(), Some(small), true);
        let mime = helper.offer(1, &["text/plain"]);
        helper.feed(1, &mime, vec![b'a'; 2048]).join().unwrap();
        let mime = helper.offer(2, &["text/plain"]);
        helper.feed(2, &mime, vec![b'b'; 1024]).join().unwrap();
        let entry = helper.entry();
        assert!(
            matches!(entry.kind, ClipKind::Text { bytes: 1024, .. }),
            "the first upsert is the second offer's: {:?}",
            entry.kind
        );

        let mime = helper.offer(3, &["text/plain"]);
        let (reader, mut writer) = std::io::pipe().unwrap();
        writer.write_all(b"never finished").unwrap();
        helper.send(
            ToHelper::ClipboardData {
                serial: 3,
                mime_type: mime,
            },
            vec![OwnedFd::from(reader)],
        );
        wait_closed(writer, "the read never timed out");
        assert!(!helper.any(|msg| matches!(msg, ToSkarn::Upsert(Object::ClipEntry(_)))));
        helper.finish();
    }

    /// 01 §14.2 HLP.10: the same content again moves its entry to the top under a new id; the
    /// oldest go past `history_size`, with their files.
    #[test]
    fn copies_are_deduplicated_and_the_history_is_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let mut three = settings(true);
        three.history_size = 3;
        let mut helper = Helper::start(dir.path(), Some(three));
        let a = helper.copy_text(1, "a");
        let b = helper.copy_text(2, "b");
        let mime = helper.offer(3, &["text/plain"]);
        helper.feed(3, &mime, b"a".to_vec()).join().unwrap();
        let removed = helper.until("Remove", |msg| match msg {
            ToSkarn::Remove(ObjectRef::ClipEntry(id)) => Some(*id),
            _ => None,
        });
        assert_eq!(removed, a.id);
        let again = helper.entry();
        assert!(again.id > b.id);
        assert_eq!(again.kind, a.kind);
        assert_eq!(stored(&helper.store()).len(), 2, "one file per content");

        helper.copy_text(4, "c");
        helper.copy_text(5, "d");
        let removed = helper.until("Remove", |msg| match msg {
            ToSkarn::Remove(ObjectRef::ClipEntry(id)) => Some(*id),
            _ => None,
        });
        assert_eq!(removed, b.id, "b is the oldest now");
        assert!(!stored(&helper.store()).contains(&format!("{}.bin", hash("text", b"b"))));
        assert_eq!(stored(&helper.store()).len(), 3);
        helper.finish();
    }

    /// 01 §14.2 HLP.10: pictures become PNG entries with a thumbnail, sent only while Skarn shows
    /// the manager; a JPEG is stored (and restored) as PNG.
    #[test]
    fn pictures_get_thumbnails_while_watched() {
        let dir = tempfile::tempdir().unwrap();
        let mut helper = Helper::start(dir.path(), Some(settings(true)));
        let mime = helper.offer(1, &["text/plain", "image/png"]);
        assert_eq!(mime, "image/png");
        helper.feed(1, &mime, png(40, 30)).join().unwrap();
        let entry = helper.entry();
        assert!(
            !helper.any(|msg| matches!(msg, ToSkarn::Image(_))),
            "no thumbnail before the watch"
        );
        let ClipKind::Image {
            thumb: Some(thumb),
            width: 40,
            height: 30,
            mime,
            bytes,
        } = &entry.kind
        else {
            panic!("{:?}", entry.kind);
        };
        assert_eq!(mime, "image/png");
        assert_eq!(*bytes, png(40, 30).len() as u64);
        let thumb = *thumb;

        helper.send(ToHelper::Watch(WatchSet::CLIPBOARD), Vec::new());
        let def = helper.until("Image", |msg| match msg {
            ToSkarn::Image(def) => Some(def.clone()),
            _ => None,
        });
        assert_eq!(def.id, thumb);
        assert_eq!((def.usage, def.width, def.height), (ImageUse::ClipThumb, 40, 30));

        // Watched: a new picture's thumbnail comes with it.
        let mime = helper.offer(2, &["image/jpeg", "text/plain"]);
        helper.feed(2, &mime, jpeg(64, 48)).join().unwrap();
        let entry = helper.entry();
        let ClipKind::Image {
            thumb: Some(thumb),
            mime,
            ..
        } = entry.kind.clone()
        else {
            panic!("{:?}", entry.kind);
        };
        assert_eq!(mime, "image/png");
        let def = helper.until("Image", |msg| match msg {
            ToSkarn::Image(def) => Some(def.clone()),
            _ => None,
        });
        assert_eq!(def.id, thumb);
        let (result, fds) = helper.request(Req::ClipboardRestore { entry: entry.id });
        assert_eq!(
            result,
            Ok(Answer::ClipboardContent {
                entries: vec![vec!["image/png".into()]]
            })
        );
        let restored = read_memfd(fds.into_iter().next().unwrap());
        assert!(restored.starts_with(b"\x89PNG"), "stored as PNG");
        assert_eq!(image::load_from_memory(&restored).unwrap().width(), 64);
        helper.finish();
    }

    /// 01 §14.2 HLP.10: a `text/uri-list` becomes file rows with icons (`folder` for a
    /// directory), a thumbnail for a picture, whether each exists, and the count past five.
    #[test]
    fn file_lists_become_rows_with_icons() {
        let dir = tempfile::tempdir().unwrap();
        let files = dir.path().join("files");
        fs::create_dir_all(files.join("sub dir")).unwrap();
        fs::write(files.join("notes.txt"), "notes").unwrap();
        fs::write(files.join("pic.png"), png(20, 10)).unwrap();
        for extra in ["x1.txt", "x2.txt"] {
            fs::write(files.join(extra), "x").unwrap();
        }
        let uri = |name: &str| format!("file://{}", files.join(name).display()).replace(' ', "%20");
        let list = [
            uri("notes.txt"),
            uri("sub dir"),
            uri("pic.png"),
            uri("gone.txt"),
            "https://example.org/".into(),
            uri("x1.txt"),
            uri("x2.txt"),
        ]
        .join("\r\n");
        let mut helper = Helper::start(dir.path(), Some(settings(true)));
        let entry = helper.copy(1, &["text/plain", "text/uri-list"], list.as_bytes());
        let ClipKind::Files { items, more } = &entry.kind else {
            panic!("{:?}", entry.kind);
        };
        assert_eq!(*more, 2);
        assert_eq!(items.len(), 5);
        assert_eq!(items[0].name, "notes.txt");
        assert_eq!(items[0].path, files.join("notes.txt").to_string_lossy());
        assert!(matches!(&items[0].icon, IconRef::Name(name) if !name.is_empty()));
        assert_eq!(items[1].name, "sub dir");
        assert_eq!(items[1].icon, IconRef::Name("folder".into()));
        assert!(items[0].exists && items[1].exists && items[2].exists);
        assert!(!items[3].exists, "gone.txt");
        assert!(items[4].exists && items[4].path == "https://example.org/");
        assert!(entry.search_text.contains("x2.txt"), "later rows are searched too");
        let thumb = items[2].thumb;
        // The system's glob database knows `*.png` on any desktop; without one there is no thumbnail.
        if thumb.is_some() {
            helper.send(ToHelper::Watch(WatchSet::CLIPBOARD), Vec::new());
            let def = helper.until("Image", |msg| match msg {
                ToSkarn::Image(def) => Some(def.clone()),
                _ => None,
            });
            assert_eq!(Some(def.id), thumb);
            assert_eq!(def.usage, ImageUse::FileThumb);
        }

        let (result, fds) = helper.request(Req::ClipboardRestore { entry: entry.id });
        assert_eq!(
            result,
            Ok(Answer::ClipboardContent {
                entries: vec![vec!["text/uri-list".into()], vec!["text/plain;charset=utf-8".into()]]
            })
        );
        let mut fds = fds.into_iter();
        assert_eq!(read_memfd(fds.next().unwrap()), list.as_bytes());
        let plain = String::from_utf8(read_memfd(fds.next().unwrap())).unwrap();
        assert_eq!(plain.lines().nth(1), files.join("sub dir").to_str());
        helper.finish();
    }

    /// 01 §14.2 HLP.10: a restore answers one sealed memfd offered as every text type and moves
    /// the entry to the top; a deleted or unknown entry is `Gone`.
    #[test]
    fn restore_answers_sealed_memfds() {
        let dir = tempfile::tempdir().unwrap();
        let mut helper = Helper::start(dir.path(), Some(settings(false)));
        let first = helper.copy_text(1, "one");
        let second = helper.copy_text(2, "two");
        let (result, fds) = helper.request(Req::ClipboardRestore { entry: first.id });
        assert_eq!(
            result,
            Ok(Answer::ClipboardContent {
                entries: vec![TEXT_MIME_TYPES.iter().map(|mime| (*mime).to_owned()).collect()]
            })
        );
        assert_eq!(fds.len(), 1);
        assert_eq!(read_memfd(fds.into_iter().next().unwrap()), b"one");
        let top = helper.entry();
        assert!(top.id > second.id && top.kind == first.kind, "moved to the top");

        assert_eq!(
            helper.request(Req::ClipboardRestore { entry: first.id }).0,
            Err(Failure::Gone)
        );
        assert_eq!(helper.request(Req::ClipboardDelete { entry: top.id }).0, Ok(Answer::Ok));
        assert_eq!(
            helper.request(Req::ClipboardDelete { entry: top.id }).0,
            Err(Failure::Gone)
        );
        helper.finish();
    }

    /// The IPC's `clipboard-entry`: a read answers the forms a restore does, and neither moves
    /// the entry nor changes its id; a deleted or unknown entry is `Gone`.
    #[test]
    fn a_read_answers_the_forms_and_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let mut helper = Helper::start(dir.path(), Some(settings(false)));
        let first = helper.copy_text(1, "one");
        let png = helper.copy(2, &["image/png"], &png(8, 8));
        let (result, fds) = helper.request(Req::ClipboardRead { entry: first.id });
        assert_eq!(
            result,
            Ok(Answer::ClipboardContent {
                entries: vec![TEXT_MIME_TYPES.iter().map(|mime| (*mime).to_owned()).collect()]
            })
        );
        assert_eq!(read_memfd(fds.into_iter().next().unwrap()), b"one");
        let (result, fds) = helper.request(Req::ClipboardRead { entry: png.id });
        assert_eq!(
            result,
            Ok(Answer::ClipboardContent {
                entries: vec![vec!["image/png".to_owned()]]
            })
        );
        assert_eq!(read_memfd(fds.into_iter().next().unwrap())[..4], [0x89, b'P', b'N', b'G']);
        // Nothing moved: no entry was published again (a restore publishes the new id).
        assert!(
            !helper.any(|msg| matches!(msg, ToSkarn::Upsert(Object::ClipEntry(_)) | ToSkarn::Remove(_))),
            "a read changes nothing"
        );
        assert_eq!(helper.request(Req::ClipboardRead { entry: ClipId(999) }).0, Err(Failure::Gone));
        helper.finish();
    }

    /// 01 §14.2 HLP.10 and the package's row: the history is kept in a 0700 directory of 0600
    /// files, survives a restart with `persist = true`, and is emptied at a start with `false`.
    #[test]
    fn the_history_persists_privately_across_restarts() {
        let dir = tempfile::tempdir().unwrap();
        let mut helper = Helper::start(dir.path(), Some(settings(true)));
        let one = helper.copy_text(1, "one");
        let two = helper.copy(2, &["image/png"], &png(8, 8));
        let store = helper.store();
        helper.finish();
        assert_eq!(mode(&store), 0o700);
        let files = stored(&store);
        assert_eq!(files.len(), 3, "two contents and a thumbnail: {files:?}");
        for name in files.iter().map(String::as_str).chain(["index.json"]) {
            assert_eq!(mode(&store.join(name)), 0o600, "{name}");
        }
        // The leftover of a crash between a content write and the index's goes at start.
        let orphan = format!("{}.bin", "ab".repeat(32));
        fs::write(store.join(&orphan), "orphan").unwrap();

        let mut helper = Helper::start(dir.path(), Some(settings(true)));
        let kept = helper.snapshot();
        assert_eq!(kept, [one.clone(), two.clone()], "the same entries, the same ids");
        assert!(!store.join(&orphan).exists());
        let three = helper.copy_text(3, "three");
        assert!(three.id > two.id, "ids keep increasing across restarts");
        let (result, fds) = helper.request(Req::ClipboardRestore { entry: one.id });
        assert!(result.is_ok());
        assert_eq!(read_memfd(fds.into_iter().next().unwrap()), b"one");
        helper.finish();

        let mut helper = Helper::start(dir.path(), Some(settings(false)));
        assert!(helper.snapshot().is_empty(), "persist = false starts empty");
        assert!(!store.exists(), "and removes the history on disk");
        helper.copy_text(4, "memory only");
        helper.finish();
        assert!(!store.exists(), "nothing is written with persist = false");
        let mut helper = Helper::start(dir.path(), Some(settings(true)));
        assert!(helper.snapshot().is_empty());
        helper.finish();
    }

    /// 01 §14.2 HLP.10: a wipe removes every entry and every file; a delete its own files.
    #[test]
    fn wipe_and_delete_remove_the_files() {
        let dir = tempfile::tempdir().unwrap();
        let mut helper = Helper::start(dir.path(), Some(settings(true)));
        let text = helper.copy_text(1, "secret");
        let picture = helper.copy(2, &["image/png"], &png(4, 4));
        assert_eq!(stored(&helper.store()).len(), 3);
        assert_eq!(
            helper.request(Req::ClipboardDelete { entry: picture.id }).0,
            Ok(Answer::Ok)
        );
        assert_eq!(stored(&helper.store()), [format!("{}.bin", hash("text", b"secret"))]);
        helper.copy_text(3, "more");
        assert_eq!(helper.request(Req::ClipboardWipe).0, Ok(Answer::Ok));
        assert!(stored(&helper.store()).is_empty());
        let store = helper.store();
        helper.finish();
        let index = fs::read_to_string(store.join("index.json")).unwrap_or_default();
        assert!(!index.contains("secret"), "{index}");
        let mut helper = Helper::start(dir.path(), Some(settings(true)));
        assert!(helper.snapshot().is_empty());
        assert_eq!(
            helper.request(Req::ClipboardRestore { entry: text.id }).0,
            Err(Failure::Gone)
        );
        helper.finish();
    }

    /// A reload switching persistence off moves the history into memory and off the disk;
    /// switching it on writes it out again. With the store off, nothing is wanted or answered,
    /// and the history on disk is kept for when it is on again.
    #[test]
    fn reloads_switch_persistence_and_the_store() {
        let dir = tempfile::tempdir().unwrap();
        let mut helper = Helper::start(dir.path(), Some(settings(true)));
        let one = helper.copy_text(1, "one");
        let store = helper.store();
        helper.send(ToHelper::Config(config(dir.path(), Some(settings(false)))), Vec::new());
        assert!(wait_stored(&store, 0).is_empty(), "off the disk");
        let (result, fds) = helper.request(Req::ClipboardRestore { entry: one.id });
        assert!(result.is_ok(), "still in memory");
        assert_eq!(read_memfd(fds.into_iter().next().unwrap()), b"one");
        let top = helper.entry();

        helper.send(ToHelper::Config(config(dir.path(), Some(settings(true)))), Vec::new());
        assert_eq!(wait_stored(&store, 1), [format!("{}.bin", hash("text", b"one"))]);

        helper.send(ToHelper::Config(config(dir.path(), None)), Vec::new());
        helper.until("Disabled", |msg| {
            (*msg
                == ToSkarn::Status {
                    service: Service::Clipboard,
                    state: ServiceState::Disabled,
                })
            .then_some(())
        });
        assert_eq!(
            helper.request(Req::ClipboardRestore { entry: top.id }).0,
            Err(Failure::Unavailable(Service::Clipboard))
        );
        helper.offer_from(9, &["text/plain"], ClipSource::default());
        assert!(!helper.any(|msg| matches!(msg, ToSkarn::ClipboardWant { .. })));
        helper.finish();
        let mut helper = Helper::start(dir.path(), Some(settings(true)));
        assert_eq!(helper.snapshot().len(), 1, "the history on disk was kept while off");
        helper.finish();
    }
}
