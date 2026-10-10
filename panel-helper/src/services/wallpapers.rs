//! Wallpapers (01 §6.3.10, §7.3.10; contract A17, A23): the folder the picker shows, its
//! thumbnails, the choice, and every full-size decode Skarn draws.
//!
//! **The folder.** `[panel.wallpaper] folder` is scanned recursively on the blocking pool for
//! `jpg`, `jpeg`, `png`, `webp` and `bmp` files, following symbolic links: a directory already
//! visited (by device and inode) is not entered again, so a link back up the tree ends the walk
//! instead of looping. Hidden entries are skipped. An item's id is SipHash-1-3 of its canonical
//! path with fixed keys ([`wallpaper_id`]), so two links to one file are one item and the id is
//! the same in every run. The scan runs when the helper starts, if the picker is watched or a
//! wallpaper is chosen; when the picker is first watched; on `WallpaperScan`; after a new folder
//! in the configuration; and [`RESCAN_DELAY`] after inotify saw the folder change. The first scan
//! of a folder is a snapshot (`Scanning`, then the items); later ones send only what changed.
//!
//! **Thumbnails** follow the freedesktop thumbnail specification, so Dolphin's and the panel's
//! are shared both ways: `$XDG_CACHE_HOME/thumbnails/x-large/<md5 of the URI>.png`, at most
//! [`THUMB_SIDE`] px a side, with `Thumb::URI` and `Thumb::MTime`; one whose `Thumb::MTime` is the
//! file's is reused instead of decoding the picture again. `WallpaperThumbs` asks for the cells in
//! view; each finished thumbnail goes out at once (the `Image`, then the item's `Upsert` with its
//! `thumb`), scaled to `ImageSizes.wall_thumb`, and the reply `Ok` follows the last.
//!
//! **The choice** is `Prefs.wallpaper` in `prefs.json` (contract A17: the helper keeps it, Skarn
//! writes no file). `WallpaperSet` writes it at once and publishes `Prefs`; the file's other
//! fields (DND, the import marker, anything a later build adds) are kept as they were.
//!
//! **Decoding** (`WallpaperDecode`, contract A23): the file decoded under the wallpaper limits
//! (16384 px, 512 MiB), its EXIF orientation applied, and brought to exactly the requested size by
//! `fill`: `cover` scales it to cover and cuts the overflow evenly, `stretch` scales it to the
//! output's shape, `contain` scales it to fit and centres it on transparent pixels, so that every
//! mode gives Skarn an image of the output's size to draw over `panel_desktop`. The blurred
//! variant (the lock screen's, asked for at an eighth of the size) is blurred by
//! [`BLUR_PASSES`] box passes of [`BLUR_RADIUS`] after that. The pixels are not cached (they are
//! larger than the cache's entries); Skarn's `ImageWanted` decodes the file again.
//!
//! The one-time import of the port's `wallpaper` file is DEL.3's (contract A17), not this
//! service's.

use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File};
use std::hash::Hasher;
use std::io::{self, Cursor, Read};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use futures_util::StreamExt;
use inotify::{EventMask, Inotify, WatchDescriptor, WatchMask};
use serde::{Deserialize, Serialize};
use siphasher::sip::SipHasher13;
use skarn_panel_proto::common::bounds;
use skarn_panel_proto::panel::{
    Answer, Domain, Failure, FolderState, ImageUse, Object, ObjectRef, Prefs, Req, Service, ServiceState,
    WallpaperFill, WallpaperFolder, WallpaperId, WallpaperItem, WatchSet,
};
use tokio::time::Instant;

use super::{Request, ServiceCx, ServiceSpec};
use crate::images::{self, DecodeError, Fit, Input, Limits, Pixels};
use crate::persist;

/// How long the folder must be quiet after a change before it is scanned again (01 §6.3.10):
/// copying a set of pictures in is many events.
pub const RESCAN_DELAY: Duration = Duration::from_secs(1);

/// The file extensions scanned, compared without case ([UX §12]).
pub const EXTENSIONS: [&str; 5] = ["jpg", "jpeg", "png", "webp", "bmp"];

/// How deep beneath the folder pictures are looked for.
pub const MAX_DEPTH: usize = 32;

/// How many directories are watched at most.
pub const MAX_WATCHES: usize = 2048;

/// The largest side of an `x-large` thumbnail (the thumbnail specification's 1024 px).
pub const THUMB_SIDE: u32 = 1024;

/// The thumbnail size used while Skarn has not said one (`ImageSizes.wall_thumb` of zero): the
/// picker's 16:9 cell at scale 1.
pub const DEFAULT_THUMB: (u32, u32) = (320, 180);

/// The radius of each of the blurred variant's box passes, in its (eighth-size) pixels: with
/// [`BLUR_PASSES`] close to a Gaussian of σ ≈ 4.5 px, some 36 px of the output.
pub const BLUR_RADIUS: u32 = 4;

/// The blurred variant's box passes.
pub const BLUR_PASSES: u32 = 3;

/// The keys of [`wallpaper_id`]'s SipHash-1-3 ("skarn-wp", "wallpapr"): fixed, so an id is the
/// same in every run and every build.
const ID_KEYS: (u64, u64) = (0x736b_6172_6e2d_7770, 0x7761_6c6c_7061_7072);

/// The name of the state file holding the choice (01 §7.4).
pub const PREFS_FILE: &str = "prefs.json";

/// The most bytes of an existing thumbnail read.
const THUMB_FILE_MAX: u64 = 32 * 1024 * 1024;

/// The service's registry entry.
pub fn spec() -> ServiceSpec {
    ServiceSpec::new(Service::Wallpapers, Some(Domain::Wallpapers), run)
}

// ---------------------------------------------------------------------------------------------
// The folder
// ---------------------------------------------------------------------------------------------

/// A wallpaper's id: SipHash-1-3 of its canonical path's bytes, with [`ID_KEYS`].
pub fn wallpaper_id(canonical: &Path) -> WallpaperId {
    let mut hasher = SipHasher13::new_with_keys(ID_KEYS.0, ID_KEYS.1);
    hasher.write(canonical.as_os_str().as_bytes());
    WallpaperId(hasher.finish())
}

/// What a scan of the folder found.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Scan {
    pub state: Option<FolderState>,
    pub items: BTreeMap<WallpaperId, WallpaperItem>,
    /// The directories walked, to watch.
    pub dirs: Vec<PathBuf>,
    /// The folder's parent, to watch while the folder does not exist.
    pub parent: Option<PathBuf>,
    /// Files left out: not UTF-8, a path over the bound, or past [`bounds::WALLPAPERS`].
    pub dropped: usize,
}

impl Scan {
    /// The folder's state (`Missing` when the scan did not run).
    pub fn folder(&self, folder: &Path) -> WallpaperFolder {
        WallpaperFolder {
            path: clip(folder.to_string_lossy().into_owned(), bounds::PATH),
            state: self.state.unwrap_or(FolderState::Missing),
            count: self.items.len() as u32,
        }
    }
}

/// Scans `folder` (blocking).
pub fn scan(folder: &Path) -> Scan {
    let mut scan = Scan::default();
    match fs::metadata(folder) {
        Ok(meta) if meta.is_dir() => {}
        _ => {
            scan.state = Some(FolderState::Missing);
            scan.parent = folder.parent().filter(|parent| parent.is_dir()).map(Path::to_owned);
            return scan;
        }
    }
    let mut visited = HashSet::new();
    walk(folder, Path::new(""), 0, &mut visited, &mut scan);
    scan.state = Some(if scan.items.is_empty() {
        FolderState::Empty
    } else {
        FolderState::Ready
    });
    scan
}

/// Walks `dir` (`rel` beneath the folder), entering each directory once by device and inode.
fn walk(dir: &Path, rel: &Path, depth: usize, visited: &mut HashSet<(u64, u64)>, scan: &mut Scan) {
    let Ok(meta) = fs::metadata(dir) else { return };
    if !visited.insert((meta.dev(), meta.ino())) {
        tracing::debug!("{} was visited already (a link loop or a second link)", dir.display());
        return;
    }
    scan.dirs.push(dir.to_owned());
    let Ok(entries) = fs::read_dir(dir) else { return };
    let mut names: Vec<_> = entries
        .flatten()
        .map(|entry| entry.file_name())
        .filter(|name| !name.as_bytes().starts_with(b"."))
        .collect();
    names.sort();
    for name in names {
        let path = dir.join(&name);
        let rel = rel.join(&name);
        // Links are followed: `metadata`, not the entry's own type.
        let Ok(meta) = fs::metadata(&path) else { continue };
        if meta.is_dir() {
            if depth < MAX_DEPTH {
                walk(&path, &rel, depth + 1, visited, scan);
            }
            continue;
        }
        if !meta.is_file() || !wanted_extension(&path) {
            continue;
        }
        let (Some(path_text), Some(rel_text)) = (path.to_str(), rel.to_str()) else {
            scan.dropped += 1;
            continue;
        };
        if path_text.len() > bounds::PATH || scan.items.len() >= bounds::WALLPAPERS {
            scan.dropped += 1;
            continue;
        }
        let Ok(canonical) = fs::canonicalize(&path) else {
            continue;
        };
        let id = wallpaper_id(&canonical);
        scan.items.entry(id).or_insert_with(|| WallpaperItem {
            id,
            path: path_text.to_owned(),
            rel_path: rel_text.to_owned(),
            mtime_unix_s: meta.mtime(),
            thumb: None,
        });
    }
}

/// Whether `path` has one of [`EXTENSIONS`].
fn wanted_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| EXTENSIONS.iter().any(|wanted| ext.eq_ignore_ascii_case(wanted)))
}

/// `text` cut to at most `max` bytes on a character boundary.
fn clip(mut text: String, max: usize) -> String {
    if text.len() > max {
        let mut end = max;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
    }
    text
}

// ---------------------------------------------------------------------------------------------
// The choice
// ---------------------------------------------------------------------------------------------

/// `prefs.json` as this service reads and writes it: the choice and DND typed, every other field
/// (the port import's marker, anything a later build adds) kept as it was.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PrefsFile {
    #[serde(default)]
    pub dnd: bool,
    /// The chosen wallpaper's absolute path.
    #[serde(default)]
    pub wallpaper: Option<String>,
    /// The launcher's size as the user last resized it, `[width, height]` (the apps service's).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launcher_size: Option<[u32; 2]>,
    /// The desktop ids of the apps pinned to the bar, in their order (the apps service's).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pinned: Vec<String>,
    #[serde(flatten)]
    pub other: serde_json::Map<String, serde_json::Value>,
}

impl PrefsFile {
    /// The replicated `Prefs`: a choice that is not an absolute path within the bound is none.
    pub fn object(&self) -> Object {
        let wallpaper = self
            .wallpaper
            .clone()
            .filter(|path| path.len() <= bounds::PATH && Path::new(path).is_absolute());
        Object::Prefs(Prefs {
            dnd: self.dnd,
            wallpaper,
            launcher_size: self.launcher_size.map(|[w, h]| (w, h)),
            pinned: self.pinned.iter().cloned().map(skarn_panel_proto::panel::AppId).collect(),
        })
    }
}

/// Reads `prefs.json` (blocking); a missing or corrupt file is the defaults
/// ([`persist::load_json`] sets a corrupt one aside).
pub fn load_prefs(path: &Path) -> PrefsFile {
    persist::load_json(path).ok().unwrap_or_default()
}

/// Changes `prefs.json` with `change` and writes it at once (blocking): read, changed and written
/// whole, so the fields another service keeps there stay as they are on disk.
pub fn update_prefs(path: &Path, change: impl FnOnce(&mut PrefsFile)) -> io::Result<PrefsFile> {
    let mut prefs = load_prefs(path);
    change(&mut prefs);
    persist::save_json(path, &prefs)?;
    Ok(prefs)
}

// ---------------------------------------------------------------------------------------------
// Thumbnails
// ---------------------------------------------------------------------------------------------

/// The `file://` URI of an absolute path, escaped as GLib's `g_filename_to_uri` escapes it (which
/// the thumbnail specification's readers hash): letters, digits and `!$&'()*+,-./:=@_~` as they
/// are, every other byte as `%XX`.
pub fn file_uri(path: &Path) -> String {
    let mut uri = String::from("file://");
    for &byte in path.as_os_str().as_bytes() {
        if byte.is_ascii_alphanumeric() || b"!$&'()*+,-./:=@_~".contains(&byte) {
            uri.push(byte as char);
        } else {
            uri.push_str(&format!("%{byte:02X}"));
        }
    }
    uri
}

/// Where the `x-large` thumbnail of `uri` is: `<thumbnails>/x-large/<md5(uri)>.png`.
pub fn thumbnail_path(thumbnails: &Path, uri: &str) -> PathBuf {
    let digest = md5(uri.as_bytes());
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    thumbnails.join("x-large").join(format!("{hex}.png"))
}

/// The `x-large` thumbnail of `source` (last modified at `mtime`, in seconds): the cached one when
/// its `Thumb::MTime` is `mtime`, else decoded from the picture and written to the cache (a cache
/// that cannot be written is logged, not an error). Blocking.
pub fn thumbnail(source: &Path, mtime: i64, thumbnails: &Path) -> Result<Pixels, DecodeError> {
    let uri = file_uri(source);
    let cached = thumbnail_path(thumbnails, &uri);
    if let Some(pixels) = read_thumbnail(&cached, &uri, mtime) {
        return Ok(pixels);
    }
    let bytes = read_file(source, Limits::WALLPAPER.input as u64)?;
    let fit = Fit::Within {
        width: THUMB_SIDE,
        height: THUMB_SIDE,
    };
    let pixels = images::decode(Input::Encoded(&bytes), fit, &Limits::WALLPAPER)?;
    if let Err(err) = write_thumbnail(&cached, &uri, mtime, bytes.len() as u64, &pixels) {
        tracing::debug!("cannot write the thumbnail {}: {err}", cached.display());
    }
    Ok(pixels)
}

/// The cached thumbnail at `path`, when it is one of `uri` as last modified at `mtime`.
fn read_thumbnail(path: &Path, uri: &str, mtime: i64) -> Option<Pixels> {
    let bytes = read_file(path, THUMB_FILE_MAX).ok()?;
    let reader = png::Decoder::new(Cursor::new(&bytes[..])).read_info().ok()?;
    let info = reader.info();
    let text = |key: &str| {
        info.uncompressed_latin1_text
            .iter()
            .find(|chunk| chunk.keyword == key)
            .map(|chunk| chunk.text.clone())
            .or_else(|| {
                info.utf8_text
                    .iter()
                    .find(|chunk| chunk.keyword == key)
                    .and_then(|chunk| chunk.get_text().ok())
            })
    };
    if text("Thumb::MTime")?.trim().parse::<i64>().ok()? != mtime {
        return None;
    }
    // Written by a reader that follows the specification, the URI is there; its absence is
    // tolerated, a different one (an MD5 collision) is not.
    if text("Thumb::URI").is_some_and(|found| found != uri) {
        return None;
    }
    let fit = Fit::Within {
        width: THUMB_SIDE,
        height: THUMB_SIDE,
    };
    images::decode(Input::Encoded(&bytes), fit, &Limits::PICTURE).ok()
}

/// Writes `pixels` as the thumbnail of `uri` (8-bit RGBA PNG, straight alpha, 0600, in a 0700
/// directory), atomically: a reader never sees half a file.
fn write_thumbnail(path: &Path, uri: &str, mtime: i64, size: u64, pixels: &Pixels) -> io::Result<()> {
    let mut png = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut png, pixels.width(), pixels.height());
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        for (key, value) in [
            ("Thumb::URI", uri.to_owned()),
            ("Thumb::MTime", mtime.to_string()),
            ("Thumb::Size", size.to_string()),
            ("Software", "Skarn".to_owned()),
        ] {
            encoder
                .add_text_chunk(key.to_owned(), value)
                .map_err(io::Error::other)?;
        }
        let mut writer = encoder.write_header().map_err(io::Error::other)?;
        writer
            .write_image_data(&straight_rgba(pixels))
            .map_err(io::Error::other)?;
        writer.finish().map_err(io::Error::other)?;
    }
    persist::write_atomic(path, &png)
}

/// Premultiplied B, G, R, A as straight R, G, B, A.
fn straight_rgba(pixels: &Pixels) -> Vec<u8> {
    let mut out = Vec::with_capacity(pixels.bytes().len());
    for px in pixels.bytes().chunks_exact(4) {
        let alpha = px[3];
        let straight = |value: u8| match alpha {
            0 => 0,
            255 => value,
            _ => ((u32::from(value) * 255 + u32::from(alpha) / 2) / u32::from(alpha)).min(255) as u8,
        };
        out.extend_from_slice(&[straight(px[2]), straight(px[1]), straight(px[0]), alpha]);
    }
    out
}

/// Reads at most `max` bytes of `path`; a longer file is refused.
fn read_file(path: &Path, max: u64) -> Result<Vec<u8>, DecodeError> {
    let file = File::open(path).map_err(|err| DecodeError::Failed(format!("cannot open the file: {err}")))?;
    let mut bytes = Vec::new();
    file.take(max + 1)
        .read_to_end(&mut bytes)
        .map_err(|err| DecodeError::Failed(format!("cannot read the file: {err}")))?;
    if bytes.len() as u64 > max {
        return Err(DecodeError::TooLarge("input bytes"));
    }
    Ok(bytes)
}

/// MD5 (RFC 1321), which the thumbnail specification names its files by. Not a security use.
pub fn md5(input: &[u8]) -> [u8; 16] {
    const SHIFTS: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5, 9, 14, 20, 5, 9, 14,
        20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6,
        10, 15, 21,
    ];
    let constants: [u32; 64] = std::array::from_fn(|i| ((i as f64 + 1.0).sin().abs() * 4_294_967_296.0) as u32);
    let mut state: [u32; 4] = [0x6745_2301, 0xefcd_ab89, 0x98ba_dcfe, 0x1032_5476];
    let mut message = input.to_vec();
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend_from_slice(&((input.len() as u64).wrapping_mul(8)).to_le_bytes());
    for block in message.chunks_exact(64) {
        let words: [u32; 16] =
            std::array::from_fn(|i| u32::from_le_bytes(block[i * 4..i * 4 + 4].try_into().expect("four bytes")));
        let [mut a, mut b, mut c, mut d] = state;
        for i in 0..64 {
            let (f, g) = match i / 16 {
                0 => ((b & c) | (!b & d), i),
                1 => ((d & b) | (!d & c), (5 * i + 1) % 16),
                2 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | !d), (7 * i) % 16),
            };
            let rotated = a
                .wrapping_add(f)
                .wrapping_add(constants[i])
                .wrapping_add(words[g])
                .rotate_left(SHIFTS[i]);
            (a, d, c) = (d, c, b);
            b = b.wrapping_add(rotated);
        }
        for (word, add) in state.iter_mut().zip([a, b, c, d]) {
            *word = word.wrapping_add(add);
        }
    }
    let mut digest = [0; 16];
    for (i, word) in state.iter().enumerate() {
        digest[i * 4..i * 4 + 4].copy_from_slice(&word.to_le_bytes());
    }
    digest
}

// ---------------------------------------------------------------------------------------------
// Decoding
// ---------------------------------------------------------------------------------------------

/// The picture at `path` at exactly `width × height`, filled as `fill` says, blurred for the lock
/// screen when `blurred`. Blocking.
pub fn decode_wallpaper(
    path: &Path,
    width: u32,
    height: u32,
    fill: WallpaperFill,
    blurred: bool,
) -> Result<Pixels, DecodeError> {
    let bytes = read_file(path, Limits::WALLPAPER.input as u64)?;
    let (width, height) = (
        width.clamp(1, bounds::WALLPAPER_SIDE),
        height.clamp(1, bounds::WALLPAPER_SIDE),
    );
    let mut pixels = fill_to(Input::Encoded(&bytes), width, height, fill)?;
    if blurred {
        images::box_blur(&mut pixels, BLUR_RADIUS, BLUR_PASSES);
    }
    Ok(pixels)
}

/// `input` decoded at exactly `width × height` by `fill`.
fn fill_to(input: Input<'_>, width: u32, height: u32, fill: WallpaperFill) -> Result<Pixels, DecodeError> {
    let fit = match fill {
        WallpaperFill::Cover => Fit::Cover { width, height },
        WallpaperFill::Contain => Fit::Contain { width, height },
        WallpaperFill::Stretch => Fit::Stretch { width, height },
    };
    let pixels = images::decode(input, fit, &Limits::WALLPAPER)?;
    Ok(centred(&pixels, width, height))
}

/// `pixels` centred on a transparent `width × height` (no copy when they are that size already).
fn centred(pixels: &Pixels, width: u32, height: u32) -> Pixels {
    if (pixels.width(), pixels.height()) == (width, height) {
        return pixels.clone();
    }
    let (w, h) = (pixels.width().min(width), pixels.height().min(height));
    let (x0, y0) = ((width - w) / 2, (height - h) / 2);
    let mut data = vec![0; width as usize * height as usize * 4];
    let row = w as usize * 4;
    for y in 0..h as usize {
        let from = y * pixels.stride() as usize;
        let to = ((y0 as usize + y) * width as usize + x0 as usize) * 4;
        data[to..to + row].copy_from_slice(&pixels.bytes()[from..from + row]);
    }
    Pixels::from_premultiplied_bgra(width, height, data).expect("width × height pixels")
}

/// A failed decode as the request's answer; `Gone` when the file is not there any more.
fn failure(path: &Path, err: DecodeError) -> Failure {
    if matches!(err, DecodeError::Failed(_)) && !path.exists() {
        tracing::debug!("{}: {err}", path.display());
        return Failure::Gone;
    }
    Failure::Failed(clip(format!("{}: {err}", path.display()), bounds::STRING))
}

// ---------------------------------------------------------------------------------------------
// Watching
// ---------------------------------------------------------------------------------------------

/// inotify on the directories of the last scan, or on the folder's parent while it is missing.
struct Watcher {
    stream: inotify::EventStream<Vec<u8>>,
    /// The parent's watch and the folder's name in it.
    parent: Option<(WatchDescriptor, std::ffi::OsString)>,
}

impl Watcher {
    fn new(folder: &Path, scan: &Scan) -> io::Result<Watcher> {
        let inotify = Inotify::init()?;
        let mask = WatchMask::CLOSE_WRITE
            | WatchMask::CREATE
            | WatchMask::DELETE
            | WatchMask::MOVED_FROM
            | WatchMask::MOVED_TO
            | WatchMask::ATTRIB
            | WatchMask::DELETE_SELF
            | WatchMask::MOVE_SELF;
        let mut watches = inotify.watches();
        for dir in scan.dirs.iter().take(MAX_WATCHES) {
            let _ = watches.add(dir, mask);
        }
        let mut parent = None;
        if let (Some(dir), Some(name)) = (&scan.parent, folder.file_name()) {
            let wd = watches.add(dir, WatchMask::CREATE | WatchMask::MOVED_TO | WatchMask::ONLYDIR)?;
            parent = Some((wd, name.to_owned()));
        }
        Ok(Watcher {
            stream: inotify.into_event_stream(vec![0; 16 * 1024])?,
            parent,
        })
    }

    /// Waits for a change that matters; `false` once the watch has failed for good.
    async fn changed(&mut self) -> bool {
        loop {
            match self.stream.next().await {
                Some(Ok(event)) => {
                    let elsewhere = self.parent.as_ref().is_some_and(|(wd, name)| {
                        event.wd == *wd
                            && !event.mask.contains(EventMask::Q_OVERFLOW)
                            && event.name.as_deref() != Some(name.as_os_str())
                    });
                    if elsewhere {
                        continue;
                    }
                    return true;
                }
                Some(Err(err)) => {
                    tracing::warn!("the wallpaper folder's watch failed: {err}; no more rescans");
                    return false;
                }
                None => return false,
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// The service
// ---------------------------------------------------------------------------------------------

/// The folder's items as published, shared with the thumbnail tasks (which update an item only if
/// it is still the one they were asked for).
#[derive(Debug, Default)]
struct Catalogue {
    folder: PathBuf,
    /// Whether `items` holds a scan of `folder`.
    scanned: bool,
    items: BTreeMap<WallpaperId, WallpaperItem>,
}

type Shared = Arc<Mutex<Catalogue>>;

fn lock(shared: &Shared) -> MutexGuard<'_, Catalogue> {
    // Every change is one assignment; a panic elsewhere leaves nothing half-done.
    shared.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

async fn run(cx: ServiceCx) {
    cx.status(ServiceState::Starting);
    let prefs_path = cx.dirs.state.join(PREFS_FILE);
    let read = prefs_path.clone();
    let prefs = tokio::task::spawn_blocking(move || load_prefs(&read))
        .await
        .unwrap_or_default();
    // Skarn asks for the decodes of the choice as soon as `Prefs` arrives (01 §6.3.10).
    cx.publish.upsert(prefs.object());

    let mut config = cx.config.clone();
    let mut watch = cx.watch.clone();
    let shared: Shared = Arc::new(Mutex::new(Catalogue {
        folder: config.borrow_and_update().wallpaper_folder.clone(),
        ..Catalogue::default()
    }));
    let watched = watch.borrow_and_update().contains(WatchSet::WALLPAPERS);
    let mut rescan_at = (watched || prefs.wallpaper.is_some()).then(Instant::now);
    let mut watcher: Option<Watcher> = None;
    cx.status(ServiceState::Ready);

    loop {
        tokio::select! {
            request = cx.next_request() => {
                let Some(request) = request else { return };
                handle(request, &cx, &shared, &prefs_path, &mut watcher).await;
            }
            changed = watch.changed() => {
                if changed.is_err() {
                    return;
                }
                let watched = watch.borrow_and_update().contains(WatchSet::WALLPAPERS);
                if watched && !lock(&shared).scanned && rescan_at.is_none() {
                    rescan_at = Some(Instant::now());
                }
            }
            changed = config.changed() => {
                if changed.is_err() {
                    return;
                }
                let folder = config.borrow_and_update().wallpaper_folder.clone();
                let mut catalogue = lock(&shared);
                if folder != catalogue.folder {
                    tracing::info!("the wallpaper folder is now {}", folder.display());
                    let was_scanned = catalogue.scanned;
                    *catalogue = Catalogue { folder, ..Catalogue::default() };
                    watcher = None;
                    if was_scanned || watch.borrow().contains(WatchSet::WALLPAPERS) {
                        rescan_at = Some(Instant::now());
                    }
                }
            }
            changed = async { watcher.as_mut().expect("guarded").changed().await }, if watcher.is_some() => {
                if changed {
                    rescan_at = Some(Instant::now() + RESCAN_DELAY);
                } else {
                    watcher = None;
                }
            }
            () = async { tokio::time::sleep_until(rescan_at.expect("guarded")).await }, if rescan_at.is_some() => {
                rescan_at = None;
                watcher = rescan(&cx, &shared).await;
            }
        }
    }
}

/// Scans the folder and publishes the result: the first scan of a folder as a snapshot, later
/// ones as the changes. Returns the watch on what it walked.
async fn rescan(cx: &ServiceCx, shared: &Shared) -> Option<Watcher> {
    let (folder, first) = {
        let catalogue = lock(shared);
        (catalogue.folder.clone(), !catalogue.scanned)
    };
    if first {
        let scanning = Scan {
            state: Some(FolderState::Scanning),
            ..Scan::default()
        };
        cx.publish
            .snapshot(Domain::Wallpapers, [Object::WallpaperFolder(scanning.folder(&folder))]);
    }
    let walked = folder.clone();
    let mut scan = tokio::task::spawn_blocking(move || scan(&walked))
        .await
        .unwrap_or_else(|err| {
            tracing::warn!("the wallpaper scan failed: {err}");
            Scan::default()
        });
    if scan.dropped > 0 {
        tracing::info!(
            "{} wallpapers left out (not UTF-8, too long a path, or too many)",
            scan.dropped
        );
    }
    let mut catalogue = lock(shared);
    if catalogue.folder != folder {
        // The configuration moved on while this ran; its own scan follows.
        return None;
    }
    // Thumbnails made for a file that has not changed stay with it.
    for (id, item) in &mut scan.items {
        let same = catalogue
            .items
            .get(id)
            .filter(|old| (old.mtime_unix_s, &old.path) == (item.mtime_unix_s, &item.path));
        if let Some(old) = same {
            item.thumb = old.thumb;
        }
    }
    let folder_object = Object::WallpaperFolder(scan.folder(&folder));
    if first {
        let items = scan.items.values().cloned().map(Object::Wallpaper);
        cx.publish
            .snapshot(Domain::Wallpapers, std::iter::once(folder_object).chain(items));
    } else {
        for (id, item) in &scan.items {
            if catalogue.items.get(id) != Some(item) {
                cx.publish.upsert(Object::Wallpaper(item.clone()));
            }
        }
        for id in catalogue.items.keys().filter(|id| !scan.items.contains_key(*id)) {
            cx.publish.remove(ObjectRef::Wallpaper(*id));
        }
        cx.publish.upsert(folder_object);
    }
    tracing::debug!("{}: {} wallpapers", folder.display(), scan.items.len());
    catalogue.scanned = true;
    catalogue.items = std::mem::take(&mut scan.items);
    drop(catalogue);
    Watcher::new(&folder, &scan)
        .map_err(|err| tracing::warn!("cannot watch the wallpaper folder: {err}"))
        .ok()
}

async fn handle(request: Request, cx: &ServiceCx, shared: &Shared, prefs_path: &Path, watcher: &mut Option<Watcher>) {
    let Request { body, reply } = request;
    match body {
        Req::WallpaperScan => {
            *watcher = rescan(cx, shared).await;
            reply.send(Ok(Answer::Ok));
        }
        Req::WallpaperSet { id } => {
            if !lock(shared).scanned {
                *watcher = rescan(cx, shared).await;
            }
            let Some(path) = lock(shared).items.get(&id).map(|item| item.path.clone()) else {
                reply.send(Err(Failure::Gone));
                return;
            };
            let file = prefs_path.to_owned();
            let written =
                tokio::task::spawn_blocking(move || update_prefs(&file, |prefs| prefs.wallpaper = Some(path))).await;
            match written {
                Ok(Ok(prefs)) => {
                    cx.publish.upsert(prefs.object());
                    reply.send(Ok(Answer::Ok));
                }
                Ok(Err(err)) => {
                    tracing::warn!("cannot write {}: {err}", prefs_path.display());
                    reply.send(Err(Failure::Failed(clip(
                        format!("cannot keep the choice: {err}"),
                        bounds::STRING,
                    ))));
                }
                Err(_) => reply.send(Err(Failure::Failed("the write did not finish".into()))),
            }
        }
        Req::WallpaperThumbs { ids } => {
            // Answered from a task of its own: a page of thumbnails holds back no other request.
            tokio::spawn(thumbnails(cx.clone(), shared.clone(), ids, reply));
        }
        Req::WallpaperDecode {
            path,
            width,
            height,
            blurred,
            fill,
        } => {
            let path = PathBuf::from(path);
            if !path.is_absolute() {
                reply.send(Err(Failure::Invalid("the wallpaper path is not absolute".into())));
                return;
            }
            let images = cx.images.clone();
            tokio::spawn(async move {
                let usage = if blurred {
                    ImageUse::WallpaperBlurred
                } else {
                    ImageUse::Wallpaper
                };
                let decode = {
                    let path = path.clone();
                    move || decode_wallpaper(&path, width, height, fill, blurred)
                };
                let origin: images::Origin = Arc::new(decode.clone());
                let sent = match images.run(decode).await {
                    Ok(pixels) => images.send(usage, pixels, Some(origin)).await,
                    Err(err) => Err(err),
                };
                match sent {
                    Ok(id) => reply.send(Ok(Answer::Image(id))),
                    Err(err) => {
                        tracing::info!("cannot decode the wallpaper {}: {err}", path.display());
                        reply.send(Err(failure(&path, err)));
                    }
                }
            });
        }
        other => {
            debug_assert!(false, "a request for another service: {other:?}");
            reply.send(Err(Failure::Invalid("not a wallpaper request".into())));
        }
    }
}

/// `WallpaperThumbs`: each thumbnail as it is finished (its `Image`, then its item), then `Ok`.
async fn thumbnails(cx: ServiceCx, shared: Shared, ids: Vec<WallpaperId>, reply: super::Responder) {
    let thumbnails_dir = cx.dirs.thumbnails.clone();
    for id in ids {
        let Some(item) = lock(&shared).items.get(&id).cloned() else {
            continue;
        };
        if item.thumb.is_some_and(|thumb| cx.images.holds(thumb)) {
            continue;
        }
        let (width, height) = match cx.sizes.borrow().wall_thumb {
            (0, _) | (_, 0) => DEFAULT_THUMB,
            size => size,
        };
        let make = {
            let (path, dir, mtime) = (PathBuf::from(&item.path), thumbnails_dir.clone(), item.mtime_unix_s);
            move || -> Result<Pixels, DecodeError> {
                let large = thumbnail(&path, mtime, &dir)?;
                Ok(large.scaled(Fit::Cover { width, height }.clamped(ImageUse::WallThumb.limit().0)))
            }
        };
        let origin: images::Origin = Arc::new(make.clone());
        let sent = match cx.images.run(make).await {
            Ok(pixels) => cx.images.send(ImageUse::WallThumb, pixels, Some(origin)).await,
            Err(err) => Err(err),
        };
        let image = match sent {
            Ok(image) => image,
            Err(err) => {
                tracing::debug!("no thumbnail of {}: {err}", item.path);
                continue;
            }
        };
        let mut catalogue = lock(&shared);
        let current = catalogue
            .items
            .get_mut(&id)
            .filter(|current| (current.mtime_unix_s, &current.path) == (item.mtime_unix_s, &item.path));
        if let Some(current) = current {
            current.thumb = Some(image);
            cx.publish.upsert(Object::Wallpaper(current.clone()));
        }
    }
    reply.send(Ok(Answer::Ok));
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::thread::JoinHandle;
    use std::time::SystemTime;

    use skarn_panel_proto::BUILD_ID;
    use skarn_panel_proto::panel::{ImageSizes, PanelHelperConfig, ReqId, SkarnHello, ToHelper, ToSkarn};
    use skarn_panel_proto::testing::Peer;

    use super::*;
    use crate::{BusAddresses, Dirs, Environment, Exit, Seams, serve};

    const RED: [u8; 4] = [255, 0, 0, 255];
    const GREEN: [u8; 4] = [0, 255, 0, 255];
    const BLUE: [u8; 4] = [0, 0, 255, 255];

    /// Writes an RGBA PNG whose pixel at (x, y) is `colour(x, y)`.
    fn write_png(path: &Path, width: u32, height: u32, colour: impl Fn(u32, u32) -> [u8; 4]) {
        write_png_with(path, width, height, colour, &[]);
    }

    fn write_png_with(
        path: &Path,
        width: u32,
        height: u32,
        colour: impl Fn(u32, u32) -> [u8; 4],
        text: &[(&str, String)],
    ) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut bytes = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut bytes, width, height);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            for (key, value) in text {
                encoder.add_text_chunk(key.to_string(), value.clone()).unwrap();
            }
            let mut writer = encoder.write_header().unwrap();
            let mut data = Vec::with_capacity(width as usize * height as usize * 4);
            for y in 0..height {
                for x in 0..width {
                    data.extend_from_slice(&colour(x, y));
                }
            }
            writer.write_image_data(&data).unwrap();
        }
        fs::write(path, bytes).unwrap();
    }

    /// The straight R, G, B, A of pixel (x, y).
    fn at(pixels: &Pixels, x: u32, y: u32) -> [u8; 4] {
        let i = ((y * pixels.width() + x) * 4) as usize;
        let px = &pixels.bytes()[i..i + 4];
        [px[2], px[1], px[0], px[3]]
    }

    fn text_of(path: &Path) -> BTreeMap<String, String> {
        let bytes = fs::read(path).unwrap();
        let reader = png::Decoder::new(Cursor::new(&bytes[..])).read_info().unwrap();
        reader
            .info()
            .uncompressed_latin1_text
            .iter()
            .map(|chunk| (chunk.keyword.clone(), chunk.text.clone()))
            .collect()
    }

    fn mtime(path: &Path) -> i64 {
        fs::metadata(path).unwrap().mtime()
    }

    #[test]
    fn md5_matches_rfc_1321() {
        let hex = |bytes: &[u8]| md5(bytes).iter().map(|b| format!("{b:02x}")).collect::<String>();
        assert_eq!(hex(b""), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(hex(b"abc"), "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(hex(b"message digest"), "f96b697d7cb7938d525a2f31aaf161d0");
        assert_eq!(
            hex(b"12345678901234567890123456789012345678901234567890123456789012345678901234567890"),
            "57edf4a22be3c955ac49da2e2107b67a"
        );
    }

    /// The thumbnail specification's own example: `file:///home/jens/photos/me.png` is
    /// `c6ee772d9e49320e97ec29a7eb5b1697.png`.
    #[test]
    fn thumbnail_names_follow_the_specification() {
        let uri = file_uri(Path::new("/home/jens/photos/me.png"));
        assert_eq!(uri, "file:///home/jens/photos/me.png");
        assert_eq!(
            thumbnail_path(Path::new("/c/thumbnails"), &uri),
            Path::new("/c/thumbnails/x-large/c6ee772d9e49320e97ec29a7eb5b1697.png")
        );
        assert_eq!(
            file_uri(Path::new("/w/My Walls/100%/a#b[c].png")),
            "file:///w/My%20Walls/100%25/a%23b%5Bc%5D.png"
        );
        assert_eq!(file_uri(Path::new("/w/été.png")), "file:///w/%C3%A9t%C3%A9.png");
        assert_eq!(file_uri(Path::new("/w/a+b,c=d@e.png")), "file:///w/a+b,c=d@e.png");
    }

    /// 01 §14.2 HLP.11: a temp folder with a symbolic link loop scans once per file; other
    /// extensions, hidden files and directories are left out; two links to one file are one item.
    #[test]
    fn a_scan_follows_links_without_looping() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("Wallpapers");
        write_png(&folder.join("a.png"), 2, 2, |_, _| RED);
        write_png(&folder.join("nested/b.JPG"), 2, 2, |_, _| RED);
        write_png(&folder.join("nested/deeper/c.webp"), 2, 2, |_, _| RED);
        fs::write(folder.join("notes.txt"), b"not a picture").unwrap();
        write_png(&folder.join(".hidden.png"), 2, 2, |_, _| RED);
        write_png(&folder.join(".cache/d.png"), 2, 2, |_, _| RED);
        std::os::unix::fs::symlink("..", folder.join("nested/deeper/up")).unwrap();
        std::os::unix::fs::symlink(&folder, folder.join("loop")).unwrap();
        std::os::unix::fs::symlink("a.png", folder.join("same.png")).unwrap();
        let outside = dir.path().join("elsewhere");
        write_png(&outside.join("e.bmp"), 2, 2, |_, _| RED);
        std::os::unix::fs::symlink(&outside, folder.join("linked")).unwrap();

        let scan = scan(&folder);
        assert_eq!(scan.state, Some(FolderState::Ready));
        let mut rel: Vec<&str> = scan.items.values().map(|item| item.rel_path.as_str()).collect();
        rel.sort();
        assert_eq!(rel, ["a.png", "linked/e.bmp", "nested/b.JPG", "nested/deeper/c.webp"]);
        let a = scan.items.values().find(|item| item.rel_path == "a.png").unwrap();
        assert_eq!(a.id, wallpaper_id(&fs::canonicalize(folder.join("a.png")).unwrap()));
        assert_eq!(a.path, folder.join("a.png").to_str().unwrap());
        assert_eq!(a.mtime_unix_s, mtime(&folder.join("a.png")));
        assert_eq!(a.thumb, None);
        assert_eq!(scan.folder(&folder).count, 4);
        assert!(scan.dirs.contains(&folder) && scan.dirs.contains(&folder.join("linked")));
        assert_eq!(scan.dirs.len(), 4, "each directory once: {:?}", scan.dirs);

        let empty = dir.path().join("empty");
        fs::create_dir(&empty).unwrap();
        assert_eq!(super::scan(&empty).state, Some(FolderState::Empty));
        let missing = super::scan(&dir.path().join("missing"));
        assert_eq!(missing.state, Some(FolderState::Missing));
        assert_eq!(missing.parent.as_deref(), Some(dir.path()));
    }

    #[test]
    fn ids_are_stable_and_differ_by_path() {
        let a = wallpaper_id(Path::new("/w/a.png"));
        assert_eq!(a, wallpaper_id(Path::new("/w/a.png")));
        assert_ne!(a, wallpaper_id(Path::new("/w/b.png")));
        // Pinned: the keys and the hash are part of what the picker remembers across runs.
        let mut hasher = SipHasher13::new_with_keys(ID_KEYS.0, ID_KEYS.1);
        hasher.write(b"/w/a.png");
        assert_eq!(a.0, hasher.finish());
    }

    /// 01 §14.2 HLP.11: thumbnails are written per the specification and reused while the file is
    /// unchanged; a change of the file makes a new one.
    #[test]
    fn thumbnails_are_written_and_reused() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("Wallpapers/wide.png");
        write_png(&source, 2048, 512, |_, _| RED);
        let cache = dir.path().join("cache/thumbnails");

        let first = thumbnail(&source, mtime(&source), &cache).unwrap();
        assert_eq!((first.width(), first.height()), (1024, 256));
        assert_eq!(at(&first, 10, 10), RED);
        let uri = file_uri(&source);
        let file = thumbnail_path(&cache, &uri);
        let text = text_of(&file);
        assert_eq!(text["Thumb::URI"], uri);
        assert_eq!(text["Thumb::MTime"], mtime(&source).to_string());
        assert_eq!(text["Thumb::Size"], fs::metadata(&source).unwrap().len().to_string());
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&file), 0o600);
        assert_eq!(mode(file.parent().unwrap()), 0o700);

        // Another program's thumbnail for the same file and time (green, to tell it apart): used
        // as it is.
        let stamp = [
            ("Thumb::URI", uri.clone()),
            ("Thumb::MTime", mtime(&source).to_string()),
        ];
        write_png_with(&file, 512, 128, |_, _| GREEN, &stamp);
        let reused = thumbnail(&source, mtime(&source), &cache).unwrap();
        assert_eq!((reused.width(), reused.height()), (512, 128));
        assert_eq!(at(&reused, 3, 3), GREEN);

        // The file changed: the thumbnail is made again and rewritten.
        write_png(&source, 100, 100, |_, _| BLUE);
        let later = SystemTime::now() + Duration::from_secs(60);
        File::options()
            .write(true)
            .open(&source)
            .unwrap()
            .set_modified(later)
            .unwrap();
        let again = thumbnail(&source, mtime(&source), &cache).unwrap();
        assert_eq!((again.width(), again.height()), (100, 100), "never scaled up");
        assert_eq!(at(&again, 50, 50), BLUE);
        assert_eq!(text_of(&file)["Thumb::MTime"], mtime(&source).to_string());
    }

    /// `cover`, `contain` and `stretch` on a 4:1 fixture, red, green and blue quarters (green the
    /// middle half), brought to a square.
    #[test]
    fn each_fill_mode_on_a_fixture() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bands.png");
        write_png(&path, 400, 100, |x, _| match x {
            0..100 => RED,
            100..300 => GREEN,
            _ => BLUE,
        });

        // Cover: the middle 100 × 100 of the picture, all green.
        let cover = decode_wallpaper(&path, 100, 100, WallpaperFill::Cover, false).unwrap();
        assert_eq!((cover.width(), cover.height()), (100, 100));
        for (x, y) in [(2, 2), (50, 50), (97, 97)] {
            assert_eq!(at(&cover, x, y), GREEN, "({x}, {y})");
        }

        // Contain: 100 × 25 in the middle, transparent above and below.
        let contain = decode_wallpaper(&path, 100, 100, WallpaperFill::Contain, false).unwrap();
        assert_eq!((contain.width(), contain.height()), (100, 100));
        assert_eq!(at(&contain, 50, 10), [0, 0, 0, 0]);
        assert_eq!(at(&contain, 50, 90), [0, 0, 0, 0]);
        assert_eq!(at(&contain, 5, 50), RED);
        assert_eq!(at(&contain, 50, 50), GREEN);
        assert_eq!(at(&contain, 95, 50), BLUE);

        // Stretch: the whole picture squeezed, every band the full height.
        let stretch = decode_wallpaper(&path, 100, 100, WallpaperFill::Stretch, false).unwrap();
        assert_eq!((stretch.width(), stretch.height()), (100, 100));
        for y in [2, 50, 97] {
            assert_eq!(at(&stretch, 5, y), RED);
            assert_eq!(at(&stretch, 50, y), GREEN);
            assert_eq!(at(&stretch, 95, y), BLUE);
        }

        // Cover-scaled to a size of another shape, and larger than the picture.
        let wide = decode_wallpaper(&path, 1920, 1080, WallpaperFill::Cover, false).unwrap();
        assert_eq!((wide.width(), wide.height()), (1920, 1080));
        assert_eq!(at(&wide, 960, 540), GREEN);

        // Blurred: the bands bleed into each other where they meet.
        let blurred = decode_wallpaper(&path, 100, 100, WallpaperFill::Stretch, true).unwrap();
        let edge = at(&blurred, 25, 50);
        assert!(edge[0] > 0 && edge[1] > 0, "{edge:?}");

        assert!(decode_wallpaper(&dir.path().join("gone.png"), 10, 10, WallpaperFill::Cover, false).is_err());
        assert_eq!(
            failure(
                &dir.path().join("gone.png"),
                decode_wallpaper(&dir.path().join("gone.png"), 10, 10, WallpaperFill::Cover, false).unwrap_err()
            ),
            Failure::Gone
        );
    }

    #[test]
    fn prefs_keep_the_fields_of_others() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state/prefs.json");
        assert_eq!(load_prefs(&path), PrefsFile::default());
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            br#"{"dnd":true,"wallpaper":"/old.png","imported":{"from":"/q","at":1,"taken":["dnd"]}}"#,
        )
        .unwrap();
        let prefs = update_prefs(&path, |prefs| prefs.wallpaper = Some("/w/new.png".into())).unwrap();
        assert_eq!(
            prefs.object(),
            Object::Prefs(Prefs {
                dnd: true,
                wallpaper: Some("/w/new.png".into()),
                launcher_size: None,
                pinned: Vec::new(),
            })
        );
        let written: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(written["dnd"], true);
        assert_eq!(written["wallpaper"], "/w/new.png");
        assert_eq!(written["imported"]["from"], "/q");
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        let relative = PrefsFile {
            wallpaper: Some("relative.png".into()),
            ..PrefsFile::default()
        };
        assert_eq!(relative.object(), Object::Prefs(Prefs::default()));
    }

    // -----------------------------------------------------------------------------------------
    // The service against a fake Skarn
    // -----------------------------------------------------------------------------------------

    struct Helper {
        peer: Peer,
        thread: Option<JoinHandle<Exit>>,
        next_req: u32,
    }

    fn helper_config(root: &Path) -> PanelHelperConfig {
        PanelHelperConfig {
            favourites_file: root.join("state/favourites.json"),
            calculator: Default::default(),
            currency_rates: false,
            weather: None,
            notifications: None,
            clipboard: None,
            wallpaper_folder: root.join("Wallpapers"),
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

    fn dirs(root: &Path) -> Dirs {
        let state = root.join("state");
        Dirs {
            state_root: state.join("skarn"),
            state: state.join("skarn/panel"),
            cache_root: root.join("cache/skarn"),
            cache: root.join("cache/skarn/panel"),
            thumbnails: root.join("cache/thumbnails"),
            qalculate: root.join("qalculate"),
        }
    }

    impl Helper {
        fn start(root: &Path, watch: WatchSet) -> Helper {
            let (mut peer, theirs) = Peer::pair().unwrap();
            peer.set_timeout(Duration::from_secs(20));
            let env = Environment {
                seams: Seams::default().into(),
                dirs: dirs(root).into(),
                buses: BusAddresses::default(),
            };
            let hello = SkarnHello {
                build: BUILD_ID,
                skarn_pid: std::process::id(),
                config: helper_config(root),
                sizes: ImageSizes {
                    wall_thumb: (160, 90),
                    ..ImageSizes::default()
                },
                held_images: Vec::new(),
                locked: false,
                watch,
            };
            let thread = std::thread::spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                runtime.block_on(serve(theirs, hello, env, vec![spec()], std::future::pending()))
            });
            let mut helper = Helper {
                peer,
                thread: Some(thread),
                next_req: 1,
            };
            assert!(matches!(helper.recv(), ToSkarn::Hello(_)));
            helper
        }

        fn recv(&mut self) -> ToSkarn {
            self.peer.recv::<ToSkarn>().expect("a message from the helper").0
        }

        fn until(&mut self, what: &str, mut until: impl FnMut(&ToSkarn) -> bool) -> Vec<ToSkarn> {
            let mut seen = Vec::new();
            for _ in 0..100_000 {
                let msg = self.recv();
                let stop = until(&msg);
                seen.push(msg);
                if stop {
                    return seen;
                }
            }
            panic!("never saw {what}: {seen:?}");
        }

        /// Sends `body` and returns everything up to and including its reply.
        fn request(&mut self, body: Req) -> (Result<Answer, Failure>, Vec<ToSkarn>) {
            let req = ReqId(self.next_req);
            self.next_req += 1;
            self.peer.send(&ToHelper::Request { req, body }, Vec::new()).unwrap();
            let seen = self.until(
                "the reply",
                |msg| matches!(msg, ToSkarn::Reply { req: r, .. } if *r == req),
            );
            let Some(ToSkarn::Reply { result, .. }) = seen.last().cloned() else {
                unreachable!()
            };
            (result, seen)
        }

        fn shutdown(mut self) {
            self.peer.send(&ToHelper::Shutdown, Vec::new()).unwrap();
            assert_eq!(self.thread.take().unwrap().join().unwrap(), Exit::Normal);
        }
    }

    fn prefs_of(messages: &[ToSkarn]) -> Option<Prefs> {
        messages.iter().rev().find_map(|msg| match msg {
            ToSkarn::Upsert(Object::Prefs(prefs)) => Some(prefs.clone()),
            _ => None,
        })
    }

    fn folder_of(messages: &[ToSkarn]) -> Option<WallpaperFolder> {
        messages.iter().rev().find_map(|msg| match msg {
            ToSkarn::Upsert(Object::WallpaperFolder(folder)) => Some(folder.clone()),
            _ => None,
        })
    }

    fn items_of(messages: &[ToSkarn]) -> Vec<WallpaperItem> {
        messages
            .iter()
            .filter_map(|msg| match msg {
                ToSkarn::Upsert(Object::Wallpaper(item)) => Some(item.clone()),
                _ => None,
            })
            .collect()
    }

    /// The service's scan, thumbnails, choice and decodes through the link: `WallpaperThumbs`
    /// streams an `Image` before each item's `Upsert` and replies after the last; `WallpaperSet`
    /// persists the path and publishes `Prefs`; `WallpaperDecode` answers with the image sent
    /// before it, at the requested size, in each fill mode.
    #[test]
    fn the_service_scans_thumbnails_chooses_and_decodes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let folder = root.join("Wallpapers");
        write_png(&folder.join("green.png"), 64, 36, |_, _| GREEN);
        write_png(&folder.join("more/red.png"), 64, 36, |_, _| RED);

        // Nothing watched and nothing chosen: no scan at the start.
        let mut helper = Helper::start(root, WatchSet::empty());
        let start = helper.until("Wallpapers: Ready", |msg| {
            matches!(
                msg,
                ToSkarn::Status {
                    service: Service::Wallpapers,
                    state: ServiceState::Ready
                }
            )
        });
        let (result, seen) = helper.request(Req::WallpaperScan);
        assert_eq!(result, Ok(Answer::Ok));
        let seen: Vec<ToSkarn> = start.into_iter().chain(seen).collect();
        assert!(seen.contains(&ToSkarn::Snapshot {
            domain: Domain::Wallpapers
        }));
        assert_eq!(prefs_of(&seen), Some(Prefs::default()));
        let folder_state = folder_of(&seen).unwrap();
        assert_eq!((folder_state.state, folder_state.count), (FolderState::Ready, 2));
        let items = items_of(&seen);
        let green = items.iter().find(|item| item.rel_path == "green.png").unwrap().clone();
        let red = items
            .iter()
            .find(|item| item.rel_path == "more/red.png")
            .unwrap()
            .clone();

        // Thumbnails stream: each Image, then its item, then the reply.
        let (result, seen) = helper.request(Req::WallpaperThumbs {
            ids: vec![green.id, red.id, WallpaperId(12345)],
        });
        assert_eq!(result, Ok(Answer::Ok));
        let mut images = Vec::new();
        let mut thumbed = Vec::new();
        for msg in &seen {
            match msg {
                ToSkarn::Image(def) => {
                    assert_eq!(def.usage, ImageUse::WallThumb);
                    assert_eq!((def.width, def.height), (160, 90));
                    images.push(def.id);
                }
                ToSkarn::Upsert(Object::Wallpaper(item)) => {
                    let thumb = item.thumb.expect("the item carries its thumbnail");
                    assert!(images.contains(&thumb), "the image comes before the item");
                    thumbed.push(item.id);
                }
                _ => {}
            }
        }
        thumbed.sort();
        let mut both = vec![green.id, red.id];
        both.sort();
        assert_eq!(thumbed, both);
        assert!(
            thumbnail_path(&root.join("cache/thumbnails"), &file_uri(Path::new(&green.path))).exists(),
            "written to the shared cache"
        );

        // The choice.
        let (result, seen) = helper.request(Req::WallpaperSet { id: red.id });
        assert_eq!(result, Ok(Answer::Ok));
        assert_eq!(
            prefs_of(&seen),
            Some(Prefs {
                dnd: false,
                wallpaper: Some(red.path.clone()),
                launcher_size: None,
                pinned: Vec::new(),
            })
        );
        let (result, _) = helper.request(Req::WallpaperSet { id: WallpaperId(1) });
        assert_eq!(result, Err(Failure::Gone));

        // The decodes, in each fill mode and blurred.
        for (fill, blurred, size, usage) in [
            (WallpaperFill::Cover, false, (1920, 1080), ImageUse::Wallpaper),
            (WallpaperFill::Contain, false, (1000, 1000), ImageUse::Wallpaper),
            (WallpaperFill::Stretch, false, (300, 300), ImageUse::Wallpaper),
            (WallpaperFill::Cover, true, (240, 135), ImageUse::WallpaperBlurred),
        ] {
            let (result, seen) = helper.request(Req::WallpaperDecode {
                path: red.path.clone(),
                width: size.0,
                height: size.1,
                blurred,
                fill,
            });
            let Ok(Answer::Image(id)) = result else {
                panic!("{fill:?}: {result:?}");
            };
            let def = seen
                .iter()
                .find_map(|msg| match msg {
                    ToSkarn::Image(def) if def.id == id => Some(def.clone()),
                    _ => None,
                })
                .expect("the image before its answer");
            assert_eq!((def.width, def.height, def.usage), (size.0, size.1, usage));
        }
        let (result, _) = helper.request(Req::WallpaperDecode {
            path: folder.join("gone.png").to_str().unwrap().into(),
            width: 10,
            height: 10,
            blurred: false,
            fill: WallpaperFill::Cover,
        });
        assert_eq!(result, Err(Failure::Gone));
        let (result, _) = helper.request(Req::WallpaperDecode {
            path: "relative.png".into(),
            width: 10,
            height: 10,
            blurred: false,
            fill: WallpaperFill::Cover,
        });
        assert!(matches!(result, Err(Failure::Invalid(_))), "{result:?}");
        helper.shutdown();

        let written: serde_json::Value =
            serde_json::from_slice(&fs::read(root.join("state/skarn/panel/prefs.json")).unwrap()).unwrap();
        assert_eq!(written["wallpaper"], red.path.as_str());

        // The next start publishes the choice and scans at once, since a wallpaper is chosen.
        let mut helper = Helper::start(root, WatchSet::empty());
        let mut prefs = None;
        let seen = helper.until("the scan", |msg| {
            if let ToSkarn::Upsert(Object::Prefs(p)) = msg {
                prefs = Some(p.clone());
            }
            matches!(msg, ToSkarn::Upsert(Object::WallpaperFolder(f)) if f.state == FolderState::Ready)
        });
        assert_eq!(prefs.and_then(|prefs| prefs.wallpaper), Some(red.path.clone()));
        assert_eq!(folder_of(&seen).unwrap().count, 2);
        helper.shutdown();
    }

    /// A watched picker scans at the start; a new picture in the folder arrives after the
    /// rescan's quiet, and a removed one goes.
    #[test]
    fn a_change_in_the_folder_is_rescanned() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let folder = root.join("Wallpapers");
        write_png(&folder.join("one.png"), 8, 8, |_, _| RED);
        let mut helper = Helper::start(root, WatchSet::WALLPAPERS);
        helper.until(
            "the first scan",
            |msg| matches!(msg, ToSkarn::Upsert(Object::WallpaperFolder(f)) if f.state == FolderState::Ready),
        );

        write_png(&folder.join("sub/two.png"), 8, 8, |_, _| GREEN);
        helper.until(
            "the new picture",
            |msg| matches!(msg, ToSkarn::Upsert(Object::Wallpaper(item)) if item.rel_path == "sub/two.png"),
        );
        fs::remove_file(folder.join("one.png")).unwrap();
        let seen = helper.until("the removal", |msg| {
            matches!(msg, ToSkarn::Remove(ObjectRef::Wallpaper(_)))
        });
        assert!(!items_of(&seen).iter().any(|item| item.rel_path == "one.png"));
        helper.shutdown();
    }

    /// A missing folder is `Missing`, and scanned when it appears (its parent is watched).
    #[test]
    fn a_missing_folder_is_watched_until_it_appears() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let mut helper = Helper::start(root, WatchSet::WALLPAPERS);
        helper.until(
            "Missing",
            |msg| matches!(msg, ToSkarn::Upsert(Object::WallpaperFolder(f)) if f.state == FolderState::Missing),
        );
        let staging = root.join("staging");
        write_png(&staging.join("x.png"), 8, 8, |_, _| BLUE);
        fs::rename(&staging, root.join("Wallpapers")).unwrap();
        helper.until(
            "Ready",
            |msg| matches!(msg, ToSkarn::Upsert(Object::WallpaperFolder(f)) if f.state == FolderState::Ready && f.count == 1),
        );
        helper.shutdown();
    }
}
