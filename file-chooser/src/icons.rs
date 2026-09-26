//! Icons, looked up off the UI thread (04 §8.4, §11.7).
//!
//! Rows, places and toolbar buttons show icons of the user's icon theme, found by name with
//! freedesktop-icons. A lookup reads the theme's `index.theme` and probes its directories for
//! the file, and one that finds nothing costs about 3.5 ms (04 D8): the dozens of file types of
//! one folder would stall the list for a visible moment. So the dialog hands every icon it
//! needs to the [`IconWorker`], a thread of its own, which answers each [`IconKey`] once with an
//! [`IconHandle`] and remembers it. Until the answer comes, and for good when no theme has the
//! icon, the dialog draws one of its own ([`Builtin`]), so a row never has a gap for an icon.
//!
//! No theme has every icon, so an icon is asked for by a [`Chain`] of names, best first: a PNG
//! image tries `image-png`, then `image-x-generic`, then the generic document. The themes are
//! those of Skarn's titlebars: the configured one, else the user's, then `hicolor`, `Adwaita`
//! and `breeze` ([`theme_chain`]). Each theme is tried for the whole chain before the next, as
//! GTK tries them: the user's theme's generic image icon looks more at home in the list than
//! another theme's icon for PNG files.
//!
//! The worker also checks whether the sidebar's bookmarked folders still exist, as a `stat` can
//! block on a sleeping disk or a dead network mount. The icons asked for go first, so the
//! places, the toolbar and the first rows, which the dialog asks for as it starts, never wait
//! for a disk to spin up; icons asked for later wait for the check in progress.

use std::collections::{HashMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{mpsc as std_mpsc, Arc, LazyLock};
use std::thread;
use std::time::Instant;

use iced::futures::channel::mpsc;
use iced::widget::{image, svg};
use tracing::{debug, warn};

use crate::mime::{MimeDb, MimeId};
use crate::model::entry::{Entry, EntryFlags};
use crate::places::Place;

/// The size of a list row's icon, in logical pixels (04 §8.1).
pub const LIST_SIZE: u16 = 20;

/// The size of a sidebar place's icon.
pub const SIDEBAR_SIZE: u16 = 18;

/// The size of a toolbar button's icon.
pub const TOOLBAR_SIZE: u16 = 16;

/// The themes tried after the user's, in order: the theme every theme falls back to, then
/// GNOME's and Plasma's, one of which nearly every system has. The same as Skarn's titlebars
/// (`FALLBACK_THEMES` in `src/decor/icons.rs`).
const FALLBACK_THEMES: [&str; 3] = ["hicolor", "Adwaita", "breeze"];

/// The names every file's chain ends in, before the dialog's own file icon: the plain
/// document, which every theme has, and the themes' icon for what they cannot tell.
const FILE_LAST_RESORTS: [&str; 2] = ["text-x-generic", "unknown"];

/// The most keys the worker remembers. A dialog asks for a few dozen: one per file type of the
/// folders it shows, the places and the toolbar. When the cache is full it is emptied and
/// fills again, as Skarn's titlebar icons do.
const CACHE_LIMIT: usize = 1024;

/// The largest scale icons are looked up for. Themes have directories up to `@3x`.
const MAX_SCALE: u16 = 8;

/// One of the dialog's own icons (`assets/`), drawn until a key's icon arrives and in its place
/// when no theme has any name of its chain. They are symbolic: grey silhouettes the view paints
/// in its text colour, which read on a light theme as on a dark one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Builtin {
    File,
    Folder,
    BrokenLink,
    Back,
    Forward,
    Up,
    NewFolder,
    Edit,
}

impl Builtin {
    /// Every built-in icon, in declaration order.
    const ALL: [Builtin; 8] = [
        Builtin::File,
        Builtin::Folder,
        Builtin::BrokenLink,
        Builtin::Back,
        Builtin::Forward,
        Builtin::Up,
        Builtin::NewFolder,
        Builtin::Edit,
    ];

    fn svg(self) -> &'static [u8] {
        match self {
            Builtin::File => include_bytes!("../assets/file.svg"),
            Builtin::Folder => include_bytes!("../assets/folder.svg"),
            Builtin::BrokenLink => include_bytes!("../assets/broken-link.svg"),
            Builtin::Back => include_bytes!("../assets/go-previous.svg"),
            Builtin::Forward => include_bytes!("../assets/go-next.svg"),
            Builtin::Up => include_bytes!("../assets/go-up.svg"),
            Builtin::NewFolder => include_bytes!("../assets/folder-new.svg"),
            Builtin::Edit => include_bytes!("../assets/document-edit.svg"),
        }
    }

    /// The icon, ready to draw. The handles are made once: a handle of an SVG in memory hashes
    /// the whole file for its id, and the view asks for them on every frame.
    pub fn handle(self) -> IconHandle {
        static HANDLES: LazyLock<[svg::Handle; 8]> =
            LazyLock::new(|| Builtin::ALL.map(|builtin| svg::Handle::from_memory(builtin.svg())));
        IconHandle::Svg {
            handle: HANDLES[self as usize].clone(),
            symbolic: true,
        }
    }
}

/// The toolbar's buttons that show an icon (04 §8.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Tool {
    Back,
    Forward,
    Up,
    /// The location entry's toggle.
    Location,
    NewFolder,
}

impl Tool {
    /// Every toolbar button with an icon, in declaration order.
    pub const ALL: [Tool; 5] = [
        Tool::Back,
        Tool::Forward,
        Tool::Up,
        Tool::Location,
        Tool::NewFolder,
    ];
}

/// The names an icon is looked up by, best first, and the built-in icon that stands in for it.
///
/// Cheap to clone and quick to hash: the view makes a key for every row it draws.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Chain {
    names: Arc<[Box<str>]>,
    builtin: Builtin,
}

impl Chain {
    /// A chain of `names`, best first, with `builtin` in its place. A name that is no icon name
    /// is left out ([`is_icon_name`]), and so is a repeat.
    pub fn new<S: AsRef<str>>(names: impl IntoIterator<Item = S>, builtin: Builtin) -> Chain {
        let mut kept: Vec<Box<str>> = Vec::new();
        for name in names {
            let name = name.as_ref();
            if !is_icon_name(name) {
                debug!(name, "not an icon name: left out of the chain");
            } else if !kept.iter().any(|known| **known == *name) {
                kept.push(name.into());
            }
        }
        Chain {
            names: kept.into(),
            builtin,
        }
    }

    /// The icon of a file of type `mime` (04 §8.4): the type's own icon, `media-subtype`, its
    /// generic icon and `media-x-generic` from the MIME database ([`MimeDb::icon_names`]),
    /// then [`FILE_LAST_RESORTS`], then the built-in file.
    pub fn file(db: &MimeDb, mime: MimeId) -> Chain {
        let names = db.icon_names(mime);
        let last_resorts = FILE_LAST_RESORTS.iter().map(|name| name.to_string());
        Chain::new(names.into_iter().chain(last_resorts), Builtin::File)
    }

    /// The icon of the folder at `path`: that of the special folder it is, if it is one of
    /// `special` (the Places section: Home and the user directories, each with its icon), then
    /// `folder`, then the built-in folder.
    pub fn folder(path: &Path, special: &[Place]) -> Chain {
        let own = special
            .iter()
            .find(|place| place.path == path)
            .map(|place| place.icon);
        Chain::new(own.into_iter().chain(["folder"]), Builtin::Folder)
    }

    /// The icon of a symbolic link whose target cannot be reached.
    pub fn broken_link() -> Chain {
        Chain::new(["emblem-unreadable"], Builtin::BrokenLink)
    }

    /// The icon of `entry`, an entry of the folder `dir`: a broken link's, a folder's
    /// ([`Chain::folder`], with `special`) or a file's by its type ([`Chain::file`]). Fifos,
    /// sockets and devices have the type of a file nothing is known about.
    pub fn entry(entry: &Entry, dir: &Path, db: &MimeDb, special: &[Place]) -> Chain {
        if entry.flags.contains(EntryFlags::BROKEN) {
            Chain::broken_link()
        } else if entry.is_dir() {
            Chain::folder(&dir.join(&*entry.name), special)
        } else {
            Chain::file(db, entry.mime)
        }
    }

    /// The sidebar's icon for `place`: its symbolic variant, which the view paints in the text
    /// colour as GTK's sidebar does, then its full-colour icon, then the built-in folder.
    pub fn place(place: &Place) -> Chain {
        Chain::place_named(place.icon)
    }

    /// The icon of a place by its freedesktop name, as [`Chain::place`] makes it: the first
    /// breadcrumb shows the icon of the place it starts at.
    pub fn place_named(icon: &str) -> Chain {
        Chain::symbolic_first(icon, Builtin::Folder)
    }

    /// The icon of a toolbar button: symbolic first, as a place's.
    pub fn tool(tool: Tool) -> Chain {
        let (name, builtin) = match tool {
            Tool::Back => ("go-previous", Builtin::Back),
            Tool::Forward => ("go-next", Builtin::Forward),
            Tool::Up => ("go-up", Builtin::Up),
            Tool::Location => ("document-edit", Builtin::Edit),
            Tool::NewFolder => ("folder-new", Builtin::NewFolder),
        };
        Chain::symbolic_first(name, builtin)
    }

    /// `name-symbolic`, then `name`.
    fn symbolic_first(name: &str, builtin: Builtin) -> Chain {
        Chain::new([format!("{name}-symbolic"), name.to_owned()], builtin)
    }

    /// The names, best first.
    pub fn names(&self) -> &[Box<str>] {
        &self.names
    }

    /// The icon drawn when no theme has any of the names.
    pub fn builtin(&self) -> Builtin {
        self.builtin
    }
}

/// Whether `name` can be looked up as an icon's name: not empty, without a NUL, and without a
/// `/`, which would make a lookup take the name for a path to a file.
fn is_icon_name(name: &str) -> bool {
    !name.is_empty() && !name.contains(['/', '\0'])
}

/// What the dialog asks the worker for: the icon of a chain at a size and scale.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct IconKey {
    pub chain: Chain,
    /// The size it is drawn at, in logical pixels: [`LIST_SIZE`], [`SIDEBAR_SIZE`] or
    /// [`TOOLBAR_SIZE`].
    pub size: u16,
    /// The scale of the theme directories to look in (`@2x` for 2), from [`lookup_scale`]. An
    /// SVG is rasterised at the size it is drawn in physical pixels whatever this is; a PNG
    /// needs it to be sharp on a HiDPI output.
    pub scale: u16,
}

impl IconKey {
    pub fn new(chain: Chain, size: u16, scale: u16) -> IconKey {
        IconKey { chain, size, scale }
    }

    /// What the view draws until the worker answers: the chain's built-in icon.
    pub fn placeholder(&self) -> IconHandle {
        self.chain.builtin().handle()
    }
}

/// The lookup scale of a window with the scale factor `factor` (`window::Event::Rescaled`):
/// rounded up, so a 1.5 output gets the `@2x` icons and shrinks them, from 1 to [`MAX_SCALE`].
pub fn lookup_scale(factor: f32) -> u16 {
    if factor.is_finite() {
        factor.ceil().clamp(1.0, f32::from(MAX_SCALE)) as u16
    } else {
        1
    }
}

/// An icon, ready to draw.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IconHandle {
    /// An SVG, which tiny-skia rasterises at the size it is drawn, so it stays sharp at
    /// fractional scales. A symbolic one (a `-symbolic` name, or a [`Builtin`]) is a silhouette
    /// the view paints in its text colour (`svg::Style { color }`); the others keep their
    /// colours.
    Svg { handle: svg::Handle, symbolic: bool },
    /// A PNG, scaled to the size it is drawn at.
    Raster(image::Handle),
}

impl IconHandle {
    /// The icon in the file at `path`, found for the name `name`; `None` for a format the
    /// dialog does not draw (freedesktop-icons also finds XPM files, as `.xmp`).
    fn from_file(path: PathBuf, name: &str) -> Option<IconHandle> {
        let extension = path
            .extension()
            .and_then(|extension| extension.to_str())
            .map(str::to_ascii_lowercase);
        match extension.as_deref() {
            Some("svg") => Some(IconHandle::Svg {
                handle: svg::Handle::from_path(path),
                symbolic: name.ends_with("-symbolic"),
            }),
            Some("png") => Some(IconHandle::Raster(image::Handle::from_path(path))),
            _ => None,
        }
    }
}

/// Finds the file of the icon `name` in the theme `theme` (or the themes it falls back on) for
/// a size and scale, as [`find_in_theme`] does; tests use tables.
type Find = Box<dyn FnMut(&str, &str, u16, u16) -> Option<PathBuf> + Send>;

/// The file of the icon `name` in the installed theme `theme`, else in the themes it inherits,
/// `hicolor` and the unthemed icon directories, as freedesktop-icons looks for it. An SVG comes
/// before a PNG of the same directory, as it stays sharp at every scale.
fn find_in_theme(name: &str, theme: &str, size: u16, scale: u16) -> Option<PathBuf> {
    freedesktop_icons::lookup(name)
        .with_size(size)
        .with_scale(scale)
        .with_theme(theme)
        .with_cache()
        .force_svg()
        .find()
}

/// Looks keys up in a theme chain, and remembers what it found and what it did not.
struct Resolver {
    themes: Vec<String>,
    find: Find,
    cache: HashMap<IconKey, IconHandle>,
}

impl Resolver {
    fn new(themes: Vec<String>, find: Find) -> Resolver {
        Resolver {
            themes,
            find,
            cache: HashMap::new(),
        }
    }

    /// The icon of `key`: the first name of its chain the first theme has, else the first the
    /// second theme has, and so on; the chain's built-in icon when no theme has any.
    fn resolve(&mut self, key: &IconKey) -> IconHandle {
        if let Some(handle) = self.cache.get(key) {
            return handle.clone();
        }
        let handle = self.look_up(key).unwrap_or_else(|| {
            debug!(
                names = ?key.chain.names(),
                size = key.size,
                "no icon theme has any of these icons: the built-in one stands in"
            );
            key.placeholder()
        });
        if self.cache.len() >= CACHE_LIMIT {
            self.cache.clear();
        }
        self.cache.insert(key.clone(), handle.clone());
        handle
    }

    fn look_up(&mut self, key: &IconKey) -> Option<IconHandle> {
        for theme in &self.themes {
            for name in key.chain.names() {
                let Some(path) = (self.find)(name, theme, key.size, key.scale) else {
                    continue;
                };
                // freedesktop-icons tries a name it finds nowhere as a path, relative to the
                // current folder, which is $HOME: an `unknown.svg` there is no icon.
                if !path.is_absolute() {
                    debug!(name, path = %path.display(), "icon found outside the themes: ignored");
                    continue;
                }
                if let Some(handle) = IconHandle::from_file(path, name) {
                    return Some(handle);
                }
            }
        }
        None
    }
}

/// What the dialog asks the worker to do.
enum Job {
    Resolve(Vec<IconKey>),
    CheckFolders(Vec<PathBuf>),
}

/// What the worker answers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IconEvent {
    /// The icon of a key: from a theme, or the chain's built-in icon when no theme has any of
    /// its names.
    Resolved(IconKey, IconHandle),
    /// Whether the folder at a path exists: false when it is missing, is no folder, or cannot
    /// be reached. The sidebar dims a bookmark whose folder is missing.
    FolderChecked(PathBuf, bool),
}

/// The dialog's end of the icon worker, the thread that looks icons up and checks folders.
///
/// Dropping it ends the thread once it has answered everything it was asked, and so does
/// dropping the receiver of its answers.
pub struct IconWorker {
    jobs: std_mpsc::Sender<Job>,
}

impl IconWorker {
    /// Starts the worker, whose answers come on the receiver returned. `theme` is the
    /// configured icon theme ([`Theme::icon_theme`](crate::theme::Theme::icon_theme)); `None`
    /// detects the user's ([`detect_theme`]) on the worker, as the `gsettings` it runs takes
    /// 10–30 ms, which the first frame should not wait for.
    pub fn spawn(theme: Option<String>) -> (IconWorker, mpsc::UnboundedReceiver<IconEvent>) {
        let themes = move || theme_chain(theme.as_deref(), detect_theme);
        IconWorker::spawn_with(themes, Box::new(find_in_theme))
    }

    /// Starts a worker that looks icons up with `find` in the themes `themes` gives, which it
    /// calls first thing on the thread.
    fn spawn_with(
        themes: impl FnOnce() -> Vec<String> + Send + 'static,
        find: Find,
    ) -> (IconWorker, mpsc::UnboundedReceiver<IconEvent>) {
        let (jobs, job_receiver) = std_mpsc::channel();
        let (events, receiver) = mpsc::unbounded();
        let worker = Worker {
            jobs: job_receiver,
            events,
            icons: VecDeque::new(),
            folders: VecDeque::new(),
        };
        if let Err(err) = thread::Builder::new()
            .name("icons".into())
            .spawn(move || worker.run(themes, find))
        {
            // The events' sender went with the closure: the receiver ends at once, and the
            // dialog keeps its built-in icons.
            warn!("cannot start the icon worker: {err}");
        }
        (IconWorker { jobs }, receiver)
    }

    /// Asks for the icons of `keys`, each answered with an [`IconEvent::Resolved`] in turn,
    /// before any folder check still waiting. A key asked for again is answered from the cache.
    pub fn resolve(&self, keys: Vec<IconKey>) {
        if !keys.is_empty() {
            // A worker that is gone leaves the built-in icons in place.
            let _ = self.jobs.send(Job::Resolve(keys));
        }
    }

    /// Asks whether the folders at `paths` exist, each answered with an
    /// [`IconEvent::FolderChecked`] in turn.
    pub fn check_folders(&self, paths: Vec<PathBuf>) {
        if !paths.is_empty() {
            let _ = self.jobs.send(Job::CheckFolders(paths));
        }
    }
}

/// The worker thread's state: what it was asked and has not answered yet.
struct Worker {
    jobs: std_mpsc::Receiver<Job>,
    events: mpsc::UnboundedSender<IconEvent>,
    icons: VecDeque<IconKey>,
    folders: VecDeque<PathBuf>,
}

impl Worker {
    fn run(mut self, themes: impl FnOnce() -> Vec<String>, find: Find) {
        let start = Instant::now();
        let themes = themes();
        debug!(?themes, elapsed = ?start.elapsed(), "icon themes");
        let mut resolver = Resolver::new(themes, find);
        while let Some(event) = self.next(&mut resolver) {
            if self.events.unbounded_send(event).is_err() {
                return;
            }
        }
    }

    /// The answer to the next thing asked, icons before folders; `None` once the dialog's end
    /// is dropped and everything is answered, or nobody listens any more.
    fn next(&mut self, resolver: &mut Resolver) -> Option<IconEvent> {
        while self.icons.is_empty() && self.folders.is_empty() {
            let job = self.jobs.recv().ok()?;
            self.queue(job);
        }
        // Whatever came in meanwhile: an icon asked for now goes before a folder asked for
        // earlier.
        while let Ok(job) = self.jobs.try_recv() {
            self.queue(job);
        }
        if self.events.is_closed() {
            return None;
        }
        if let Some(key) = self.icons.pop_front() {
            let handle = resolver.resolve(&key);
            return Some(IconEvent::Resolved(key, handle));
        }
        let path = self.folders.pop_front()?;
        let exists = is_folder(&path);
        Some(IconEvent::FolderChecked(path, exists))
    }

    fn queue(&mut self, job: Job) {
        match job {
            Job::Resolve(keys) => self.icons.extend(keys),
            Job::CheckFolders(paths) => self.folders.extend(paths),
        }
    }
}

/// Whether `path` is a folder the dialog can open. It takes as long as the disk or the network
/// mount behind it takes to answer, which is why the worker asks.
fn is_folder(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|metadata| metadata.is_dir())
}

/// The themes icons are looked up in, in order (04 §11.7): the configured theme, else the
/// user's from `detect`, which runs only then, then [`FALLBACK_THEMES`]; each once.
fn theme_chain(configured: Option<&str>, detect: impl FnOnce() -> Option<String>) -> Vec<String> {
    let first = configured
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .or_else(detect);
    let mut themes: Vec<String> = first.into_iter().collect();
    for theme in FALLBACK_THEMES {
        if !themes.iter().any(|known| known == theme) {
            themes.push(theme.to_owned());
        }
    }
    themes
}

/// The user's icon theme: GNOME's and GTK's from `gsettings`, else Plasma's from the `[Icons]
/// Theme=` of `kdeglobals`. It is the theme's directory name (`breeze-dark`), which lookups
/// need; `freedesktop_icons::default_theme_gtk` gives the display name (`Breeze Dark`).
///
/// A copy of Skarn's `detect_theme` (`src/decor/icons.rs`), so the dialog's icons are those of
/// Skarn's titlebars: Skarn is a binary crate, which nothing can depend on. Keep them alike.
/// The one difference is `kdeglobals`' folder, which is the dialog's config folder everywhere:
/// a relative `XDG_CONFIG_HOME` is ignored, as the base directory specification asks.
fn detect_theme() -> Option<String> {
    let from_gsettings = Command::new("gsettings")
        .args(["get", "org.gnome.desktop.interface", "icon-theme"])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .map(|name| name.trim().trim_matches('\'').to_owned())
        .filter(|name| !name.is_empty());
    if let Some(name) = from_gsettings {
        debug!(theme = %name, "icon theme from gsettings");
        return Some(name);
    }
    let kdeglobals = fs::read_to_string(dirs::config_dir()?.join("kdeglobals")).ok()?;
    let name = kdeglobals_theme(&kdeglobals)?;
    debug!(theme = %name, "icon theme from kdeglobals");
    Some(name)
}

/// The `Theme=` of the `[Icons]` group of Plasma's `kdeglobals`.
fn kdeglobals_theme(text: &str) -> Option<String> {
    let mut in_icons = false;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_icons = line == "[Icons]";
        } else if in_icons {
            let name = line.strip_prefix("Theme=").map(str::trim);
            if let Some(name) = name.filter(|name| !name.is_empty()) {
                return Some(name.to_owned());
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::ffi::OsString;
    use std::sync::Mutex;

    use iced::futures::executor::block_on_stream;

    use crate::model::entry::{EntryId, Kind};

    fn names(chain: &Chain) -> Vec<&str> {
        chain.names().iter().map(|name| &**name).collect()
    }

    fn place(label: &str, path: &str, icon: &'static str) -> Place {
        Place {
            label: label.into(),
            path: path.into(),
            icon,
        }
    }

    /// The Places section of a user whose home is `/home/u`.
    fn special() -> Vec<Place> {
        vec![
            place("Home", "/home/u", "user-home"),
            place("Documents", "/home/u/Documents", "folder-documents"),
            place("Downloads", "/mnt/HDD/Downloads", "folder-download"),
        ]
    }

    #[test]
    fn file_chains_end_in_the_last_resorts() {
        let db = MimeDb::fixture();
        let chain = |mime: &str| Chain::file(&db, db.unalias(mime).unwrap());
        let png = chain("image/png");
        assert_eq!(
            names(&png),
            ["image-png", "image-x-generic", "text-x-generic", "unknown"]
        );
        assert_eq!(png.builtin(), Builtin::File);
        assert_eq!(
            names(&chain("application/pdf")),
            [
                "application-pdf",
                "x-office-document",
                "application-x-generic",
                "text-x-generic",
                "unknown"
            ]
        );
        // The database's own names come first and are not repeated.
        assert_eq!(
            names(&chain("text/plain")),
            ["text-plain", "text-x-generic", "unknown"]
        );
        assert_eq!(
            names(&Chain::file(&db, MimeId::OCTET_STREAM)),
            [
                "application-octet-stream",
                "application-x-generic",
                "text-x-generic",
                "unknown"
            ]
        );
    }

    #[test]
    fn special_folders_have_their_own_icons() {
        let special = special();
        let folder = |path: &str| Chain::folder(Path::new(path), &special);
        assert_eq!(names(&folder("/home/u")), ["user-home", "folder"]);
        assert_eq!(
            names(&folder("/home/u/Documents")),
            ["folder-documents", "folder"]
        );
        assert_eq!(
            names(&folder("/mnt/HDD/Downloads")),
            ["folder-download", "folder"]
        );
        assert_eq!(names(&folder("/home/u/Projects")), ["folder"]);
        assert_eq!(names(&folder("/home")), ["folder"]);
        assert_eq!(folder("/home/u").builtin(), Builtin::Folder);
        assert_eq!(names(&Chain::folder(Path::new("/home/u"), &[])), ["folder"]);
    }

    #[test]
    fn entries_get_the_chain_of_what_they_are() {
        let db = MimeDb::fixture();
        let special = special();
        let entry = |name: &str, kind, flags| {
            let mut entry = Entry::new(EntryId(0), OsString::from(name), kind, db.lookup(name));
            if kind == Kind::Dir {
                entry.mime = MimeId::DIRECTORY;
            }
            entry.flags = flags;
            entry
        };
        let chain = |entry: &Entry| Chain::entry(entry, Path::new("/home/u"), &db, &special);

        let documents = chain(&entry("Documents", Kind::Dir, EntryFlags::empty()));
        assert_eq!(names(&documents), ["folder-documents", "folder"]);
        let linked = chain(&entry("Documents", Kind::Dir, EntryFlags::SYMLINK));
        assert_eq!(linked, documents);
        let other = chain(&entry("Music", Kind::Dir, EntryFlags::empty()));
        assert_eq!(names(&other), ["folder"]);

        let photo = chain(&entry("photo.png", Kind::File, EntryFlags::empty()));
        assert_eq!(photo, Chain::file(&db, db.lookup("photo.png")));

        let broken = chain(&entry(
            "gone.pdf",
            Kind::File,
            EntryFlags::SYMLINK | EntryFlags::BROKEN,
        ));
        assert_eq!(names(&broken), ["emblem-unreadable"]);
        assert_eq!(broken.builtin(), Builtin::BrokenLink);

        let fifo = chain(&entry("pipe", Kind::Other, EntryFlags::empty()));
        assert_eq!(fifo, Chain::file(&db, MimeId::OCTET_STREAM));
    }

    #[test]
    fn places_and_tools_try_symbolic_icons_first() {
        let home = Chain::place(&place("Home", "/home/u", "user-home"));
        assert_eq!(names(&home), ["user-home-symbolic", "user-home"]);
        assert_eq!(home.builtin(), Builtin::Folder);
        assert_eq!(Chain::place_named("user-home"), home);
        let disk = Chain::place(&place("HDD", "/mnt/HDD", "drive-harddisk"));
        assert_eq!(names(&disk), ["drive-harddisk-symbolic", "drive-harddisk"]);

        let tools = [
            (Tool::Back, "go-previous", Builtin::Back),
            (Tool::Forward, "go-next", Builtin::Forward),
            (Tool::Up, "go-up", Builtin::Up),
            (Tool::Location, "document-edit", Builtin::Edit),
            (Tool::NewFolder, "folder-new", Builtin::NewFolder),
        ];
        for (tool, name, builtin) in tools {
            let chain = Chain::tool(tool);
            assert_eq!(names(&chain), [format!("{name}-symbolic"), name.to_owned()]);
            assert_eq!(chain.builtin(), builtin);
        }
    }

    #[test]
    fn chains_keep_icon_names_only_and_each_once() {
        let chain = Chain::new(
            [
                "image-png",
                "",
                "../../secret",
                "/usr/share/icons/x.svg",
                "nul\0",
                "image-png",
                "unknown",
            ],
            Builtin::File,
        );
        assert_eq!(names(&chain), ["image-png", "unknown"]);
        // Equal chains are equal keys, whatever repeats they were made of.
        assert_eq!(
            chain,
            Chain::new(["image-png", "unknown", "unknown"], Builtin::File)
        );
        assert_ne!(chain, Chain::new(["image-png", "unknown"], Builtin::Folder));
    }

    #[test]
    fn built_in_icons_are_symbolic_svgs() {
        for (index, builtin) in Builtin::ALL.into_iter().enumerate() {
            assert_eq!(builtin as usize, index);
            let svg = std::str::from_utf8(builtin.svg()).unwrap();
            assert!(svg.starts_with("<svg ") && svg.trim_end().ends_with("</svg>"));
            let IconHandle::Svg { handle, symbolic } = builtin.handle() else {
                panic!("{builtin:?} is no SVG");
            };
            assert!(symbolic);
            assert_eq!(
                handle.data(),
                &iced::advanced::svg::Data::Bytes(builtin.svg().into())
            );
            // The same handle every time, so the renderer rasterises it once.
            assert_eq!(builtin.handle(), builtin.handle());
        }
        let key = IconKey::new(Chain::broken_link(), LIST_SIZE, 1);
        assert_eq!(key.placeholder(), Builtin::BrokenLink.handle());
    }

    #[test]
    fn lookup_scales_round_up() {
        assert_eq!(lookup_scale(1.0), 1);
        assert_eq!(lookup_scale(1.25), 2);
        assert_eq!(lookup_scale(1.5), 2);
        assert_eq!(lookup_scale(2.0), 2);
        assert_eq!(lookup_scale(3.0), 3);
        assert_eq!(lookup_scale(0.5), 1);
        assert_eq!(lookup_scale(0.0), 1);
        assert_eq!(lookup_scale(100.0), MAX_SCALE);
        assert_eq!(lookup_scale(f32::NAN), 1);
        assert_eq!(lookup_scale(f32::INFINITY), 1);
    }

    #[test]
    fn the_configured_theme_comes_first() {
        let no_detection = || -> Option<String> { panic!("detected with a configured theme") };
        assert_eq!(
            theme_chain(Some("Papirus"), no_detection),
            ["Papirus", "hicolor", "Adwaita", "breeze"]
        );
        assert_eq!(
            theme_chain(Some(" breeze-dark "), no_detection),
            ["breeze-dark", "hicolor", "Adwaita", "breeze"]
        );
        // A fallback theme is not tried twice.
        assert_eq!(
            theme_chain(Some("breeze"), no_detection),
            ["breeze", "hicolor", "Adwaita"]
        );
    }

    #[test]
    fn without_a_configured_theme_the_users_is_detected() {
        let detected = || Some("breeze-dark".to_owned());
        assert_eq!(
            theme_chain(None, detected),
            ["breeze-dark", "hicolor", "Adwaita", "breeze"]
        );
        assert_eq!(
            theme_chain(Some("  "), detected),
            ["breeze-dark", "hicolor", "Adwaita", "breeze"]
        );
        assert_eq!(
            theme_chain(None, || Some("Adwaita".to_owned())),
            ["Adwaita", "hicolor", "breeze"]
        );
        assert_eq!(theme_chain(None, || None), ["hicolor", "Adwaita", "breeze"]);
    }

    #[test]
    fn plasmas_theme_is_read_from_kdeglobals() {
        let kdeglobals =
            "[General]\nTheme=not-this\n\n[Icons]\nTheme=breeze-dark\n\n[KDE]\nTheme=nor-this\n";
        assert_eq!(kdeglobals_theme(kdeglobals).as_deref(), Some("breeze-dark"));
        assert_eq!(
            kdeglobals_theme("[Icons]\nTheme=  Papirus  \n").as_deref(),
            Some("Papirus")
        );
        assert_eq!(kdeglobals_theme("[Icons]\nTheme=\n"), None);
        assert_eq!(kdeglobals_theme("[General]\nTheme=breeze\n"), None);
        assert_eq!(kdeglobals_theme(""), None);
    }

    /// Every lookup a [`table`] finder was asked, as `theme/name@size*scale`.
    type Lookups = Arc<Mutex<Vec<String>>>;

    /// A finder with the icons of `icons`, `(theme, name, file)`, which records every lookup.
    fn table(icons: &[(&str, &str, &str)]) -> (Find, Lookups) {
        let icons: HashMap<(String, String), PathBuf> = icons
            .iter()
            .map(|&(theme, name, file)| ((theme.into(), name.into()), file.into()))
            .collect();
        let lookups = Lookups::default();
        let log = Arc::clone(&lookups);
        let find = move |name: &str, theme: &str, size: u16, scale: u16| {
            log.lock()
                .unwrap()
                .push(format!("{theme}/{name}@{size}*{scale}"));
            icons.get(&(theme.to_owned(), name.to_owned())).cloned()
        };
        (Box::new(find), lookups)
    }

    fn svg_icon(path: &str, symbolic: bool) -> IconHandle {
        IconHandle::Svg {
            handle: svg::Handle::from_path(path),
            symbolic,
        }
    }

    fn key(names: &[&str], builtin: Builtin) -> IconKey {
        IconKey::new(Chain::new(names, builtin), LIST_SIZE, 1)
    }

    fn themes() -> Vec<String> {
        theme_chain(Some("user"), || None)
    }

    #[test]
    fn each_theme_is_tried_for_the_whole_chain_before_the_next() {
        let (find, lookups) = table(&[
            ("user", "text-x-generic", "/icons/user/text-x-generic.svg"),
            (
                "breeze",
                "application-pdf",
                "/icons/breeze/application-pdf.svg",
            ),
            (
                "Adwaita",
                "only-in-adwaita",
                "/icons/Adwaita/only-in-adwaita.png",
            ),
        ]);
        let mut resolver = Resolver::new(themes(), find);

        // The user's generic icon beats another theme's exact one.
        let pdf = key(&["application-pdf", "text-x-generic"], Builtin::File);
        assert_eq!(
            resolver.resolve(&pdf),
            svg_icon("/icons/user/text-x-generic.svg", false)
        );
        assert_eq!(
            *lookups.lock().unwrap(),
            ["user/application-pdf@20*1", "user/text-x-generic@20*1"]
        );

        // Found in a fallback theme, after the user's and hicolor had nothing.
        lookups.lock().unwrap().clear();
        let adwaita = key(&["only-in-adwaita"], Builtin::File);
        assert_eq!(
            resolver.resolve(&adwaita),
            IconHandle::Raster(image::Handle::from_path(
                "/icons/Adwaita/only-in-adwaita.png"
            ))
        );
        assert_eq!(
            *lookups.lock().unwrap(),
            [
                "user/only-in-adwaita@20*1",
                "hicolor/only-in-adwaita@20*1",
                "Adwaita/only-in-adwaita@20*1"
            ]
        );

        // Nowhere: the built-in icon, after every theme was asked for every name.
        lookups.lock().unwrap().clear();
        let nowhere = key(&["nowhere", "nothing"], Builtin::Folder);
        assert_eq!(resolver.resolve(&nowhere), Builtin::Folder.handle());
        assert_eq!(lookups.lock().unwrap().len(), 2 * 4);
    }

    #[test]
    fn symbolic_icons_are_marked_for_recolouring() {
        let (find, _) = table(&[
            (
                "user",
                "user-home-symbolic",
                "/icons/user/user-home-symbolic.svg",
            ),
            ("user", "folder", "/icons/user/folder.SVG"),
        ]);
        let mut resolver = Resolver::new(themes(), find);
        let home = IconKey::new(
            Chain::place(&place("Home", "/home/u", "user-home")),
            SIDEBAR_SIZE,
            1,
        );
        assert_eq!(
            resolver.resolve(&home),
            svg_icon("/icons/user/user-home-symbolic.svg", true)
        );
        let folder = key(&["folder"], Builtin::Folder);
        assert_eq!(
            resolver.resolve(&folder),
            svg_icon("/icons/user/folder.SVG", false)
        );
    }

    #[test]
    fn files_that_are_no_usable_icons_are_passed_over() {
        let (find, _) = table(&[
            // freedesktop-icons' last resort: the name as a path in the current folder.
            ("user", "unknown", "unknown.svg"),
            ("user", "old", "/icons/user/old.xmp"),
            ("user", "no-extension", "/icons/user/no-extension"),
            ("hicolor", "unknown", "/icons/hicolor/unknown.png"),
        ]);
        let mut resolver = Resolver::new(themes(), find);
        assert_eq!(
            resolver.resolve(&key(&["unknown"], Builtin::File)),
            IconHandle::Raster(image::Handle::from_path("/icons/hicolor/unknown.png"))
        );
        assert_eq!(
            resolver.resolve(&key(&["old", "no-extension"], Builtin::File)),
            Builtin::File.handle()
        );
    }

    #[test]
    fn sizes_and_scales_are_looked_up_as_asked() {
        let (find, lookups) = table(&[]);
        let mut resolver = Resolver::new(vec!["user".into()], find);
        let chain = Chain::tool(Tool::Up);
        resolver.resolve(&IconKey::new(chain.clone(), TOOLBAR_SIZE, 2));
        resolver.resolve(&IconKey::new(chain, TOOLBAR_SIZE, 1));
        assert_eq!(
            *lookups.lock().unwrap(),
            [
                "user/go-up-symbolic@16*2",
                "user/go-up@16*2",
                "user/go-up-symbolic@16*1",
                "user/go-up@16*1"
            ]
        );
    }

    #[test]
    fn keys_are_looked_up_once_found_or_not() {
        let (find, lookups) = table(&[("user", "folder", "/icons/user/folder.svg")]);
        let mut resolver = Resolver::new(themes(), find);
        let found = key(&["folder"], Builtin::Folder);
        let missing = key(&["missing"], Builtin::File);
        let first = (resolver.resolve(&found), resolver.resolve(&missing));
        let asked = lookups.lock().unwrap().len();
        assert_eq!(asked, 1 + 4);
        for _ in 0..3 {
            assert_eq!(
                (resolver.resolve(&found), resolver.resolve(&missing)),
                first
            );
        }
        assert_eq!(lookups.lock().unwrap().len(), asked);

        // The same names at another size or scale are another key.
        resolver.resolve(&IconKey::new(found.chain.clone(), SIDEBAR_SIZE, 1));
        resolver.resolve(&IconKey::new(found.chain.clone(), LIST_SIZE, 2));
        assert_eq!(lookups.lock().unwrap().len(), asked + 2);
    }

    #[test]
    fn the_cache_is_bounded() {
        let (find, lookups) = table(&[]);
        let mut resolver = Resolver::new(vec!["user".into()], find);
        let keys: Vec<IconKey> = (0..=CACHE_LIMIT)
            .map(|n| key(&[format!("icon-{n}").as_str()], Builtin::File))
            .collect();
        for key in &keys[..CACHE_LIMIT] {
            resolver.resolve(key);
        }
        assert_eq!(resolver.cache.len(), CACHE_LIMIT);
        resolver.resolve(&keys[0]);
        assert_eq!(lookups.lock().unwrap().len(), CACHE_LIMIT);

        // One more empties it and starts again.
        resolver.resolve(&keys[CACHE_LIMIT]);
        assert_eq!(resolver.cache.len(), 1);
        resolver.resolve(&keys[0]);
        assert_eq!(resolver.cache.len(), 2);
        assert_eq!(lookups.lock().unwrap().len(), CACHE_LIMIT + 2);
    }

    /// Every event of `events`, once the worker has ended.
    fn all(events: mpsc::UnboundedReceiver<IconEvent>) -> Vec<IconEvent> {
        block_on_stream(events).collect()
    }

    #[test]
    fn the_worker_answers_every_key_in_turn() {
        let (find, lookups) = table(&[("user", "folder", "/icons/user/folder.svg")]);
        let (worker, events) = IconWorker::spawn_with(themes, find);
        let folder = key(&["folder"], Builtin::Folder);
        let missing = key(&["missing"], Builtin::File);
        worker.resolve(vec![folder.clone(), missing.clone()]);
        worker.resolve(Vec::new());
        worker.resolve(vec![folder.clone()]);
        drop(worker);
        assert_eq!(
            all(events),
            [
                IconEvent::Resolved(folder.clone(), svg_icon("/icons/user/folder.svg", false)),
                IconEvent::Resolved(missing, Builtin::File.handle()),
                IconEvent::Resolved(folder, svg_icon("/icons/user/folder.svg", false)),
            ]
        );
        // The second folder came from the cache.
        assert_eq!(lookups.lock().unwrap().len(), 1 + 4);
    }

    #[test]
    fn the_worker_checks_folders() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("folder");
        fs::create_dir(&folder).unwrap();
        let file = dir.path().join("file");
        fs::write(&file, "").unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&folder, &link).unwrap();
        let missing = dir.path().join("missing");

        let (find, _) = table(&[]);
        let (worker, events) = IconWorker::spawn_with(themes, find);
        let paths = vec![folder.clone(), file.clone(), link.clone(), missing.clone()];
        worker.check_folders(paths);
        worker.check_folders(Vec::new());
        drop(worker);
        assert_eq!(
            all(events),
            [
                IconEvent::FolderChecked(folder, true),
                IconEvent::FolderChecked(file, false),
                IconEvent::FolderChecked(link, true),
                IconEvent::FolderChecked(missing, false),
            ]
        );
    }

    #[test]
    fn icons_go_before_the_folder_checks_asked_for_earlier() {
        let (find, _) = table(&[]);
        // The worker waits for the go-ahead before it takes its first job, so both jobs are
        // queued by then.
        let (go, wait) = std_mpsc::channel::<()>();
        let delayed = move || {
            wait.recv().unwrap();
            themes()
        };
        let (worker, events) = IconWorker::spawn_with(delayed, find);
        let dir = tempfile::tempdir().unwrap();
        worker.check_folders(vec![dir.path().to_owned()]);
        let up = IconKey::new(Chain::tool(Tool::Up), TOOLBAR_SIZE, 1);
        worker.resolve(vec![up.clone()]);
        go.send(()).unwrap();
        drop(worker);
        assert_eq!(
            all(events),
            [
                IconEvent::Resolved(up, Builtin::Up.handle()),
                IconEvent::FolderChecked(dir.path().to_owned(), true),
            ]
        );
    }

    #[test]
    fn the_worker_ends_when_nobody_listens() {
        let (find, lookups) = table(&[]);
        let (go, wait) = std_mpsc::channel::<()>();
        let delayed = move || {
            wait.recv().unwrap();
            themes()
        };
        let (worker, events) = IconWorker::spawn_with(delayed, find);
        worker.resolve(vec![key(&["a"], Builtin::File), key(&["b"], Builtin::File)]);
        drop(events);
        go.send(()).unwrap();
        // The thread ends without answering, so its end of the jobs goes: a send fails.
        let deadline = Instant::now() + std::time::Duration::from_secs(10);
        while worker.jobs.send(Job::Resolve(Vec::new())).is_ok() {
            assert!(Instant::now() < deadline, "the worker is still running");
            thread::yield_now();
        }
        assert_eq!(*lookups.lock().unwrap(), Vec::<String>::new());
    }

    /// Makes [`fixture_theme_child`] run: the directory of its fixture themes.
    const FIXTURE_CHILD: &str = "SKARN_FILE_CHOOSER_TEST_ICON_THEMES";

    /// The icons of the fixture's themes, in the `share/icons` of a temporary data directory:
    /// the user's theme `test`, which inherits `hicolor`, and a `breeze` to fall back on.
    const FIXTURE_FILES: [&str; 9] = [
        "test/scalable/places/folder.svg",
        "test/symbolic/places/user-home-symbolic.svg",
        "test/scalable/mimetypes/text-x-generic.svg",
        "test/16x16/apps/skarn-test-raster.png",
        "test/16x16@2/apps/skarn-test-raster.png",
        // An XPM, by the name freedesktop-icons looks for.
        "test/16x16/apps/skarn-test-old.xmp",
        "hicolor/scalable/apps/skarn-test-hicolor.svg",
        "breeze/scalable/mimetypes/application-pdf.svg",
        "breeze/scalable/mimetypes/skarn-test-breeze.svg",
    ];

    const TEST_INDEX: &str = "[Icon Theme]
Name=Test
Comment=The icon resolver's fixture
Inherits=hicolor
Directories=16x16/apps,16x16@2/apps,scalable/places,scalable/mimetypes,symbolic/places

[16x16/apps]
Size=16
Type=Fixed

[16x16@2/apps]
Size=16
Scale=2
Type=Fixed

[scalable/places]
Size=16
MinSize=8
MaxSize=512
Type=Scalable

[scalable/mimetypes]
Size=16
MinSize=8
MaxSize=512
Type=Scalable

[symbolic/places]
Size=16
MinSize=8
MaxSize=512
Type=Scalable
";

    /// The index of `hicolor` and `breeze`: one scalable directory per context of the files.
    const OTHER_INDEX: &str = "[Icon Theme]
Name=Other
Directories=scalable/apps,scalable/mimetypes

[scalable/apps]
Size=16
MinSize=8
MaxSize=512
Type=Scalable

[scalable/mimetypes]
Size=16
MinSize=8
MaxSize=512
Type=Scalable
";

    /// The worker and freedesktop-icons on themes installed under `XDG_DATA_DIRS`, in a child
    /// process: freedesktop-icons finds the installed themes once per process, from the
    /// environment, which a test must not change while others run.
    #[test]
    fn the_worker_finds_icons_in_installed_themes() {
        let root = tempfile::tempdir().unwrap();
        let icons = root.path().join("share/icons");
        for (theme, index) in [
            ("test", TEST_INDEX),
            ("hicolor", OTHER_INDEX),
            ("breeze", OTHER_INDEX),
        ] {
            fs::create_dir_all(icons.join(theme)).unwrap();
            fs::write(icons.join(theme).join("index.theme"), index).unwrap();
        }
        for file in FIXTURE_FILES {
            let path = icons.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "").unwrap();
        }
        // What freedesktop-icons finds when all else fails: a file named after the icon in the
        // current folder.
        let home = root.path().join("home");
        fs::create_dir(&home).unwrap();
        fs::write(home.join("skarn-test-cwd.svg"), "").unwrap();

        let output = Command::new(std::env::current_exe().unwrap())
            .args(["icons::tests::fixture_theme_child", "--exact", "--ignored"])
            .env(FIXTURE_CHILD, &icons)
            .env("XDG_DATA_DIRS", root.path().join("share"))
            .env("XDG_DATA_HOME", home.join(".local/share"))
            .env("HOME", &home)
            .current_dir(&home)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stdout}\n{stderr}");
        assert!(stdout.contains("1 passed"), "{stdout}\n{stderr}");
    }

    #[test]
    #[ignore = "the child process of the_worker_finds_icons_in_installed_themes"]
    fn fixture_theme_child() {
        let Some(icons) = std::env::var_os(FIXTURE_CHILD).map(PathBuf::from) else {
            return;
        };
        let file = |path: &str| icons.join(path);
        let svg_file = |path: &str, symbolic| IconHandle::Svg {
            handle: svg::Handle::from_path(file(path)),
            symbolic,
        };
        let raster_file = |path: &str| IconHandle::Raster(image::Handle::from_path(file(path)));
        let special = [place("Home", "/home/u", "user-home")];
        let cases = [
            (
                IconKey::new(Chain::folder(Path::new("/srv"), &special), LIST_SIZE, 1),
                svg_file("test/scalable/places/folder.svg", false),
            ),
            (
                IconKey::new(Chain::place(&special[0]), SIDEBAR_SIZE, 2),
                svg_file("test/symbolic/places/user-home-symbolic.svg", true),
            ),
            // The user's theme's generic icon before breeze's exact one.
            (
                key(&["application-pdf", "text-x-generic"], Builtin::File),
                svg_file("test/scalable/mimetypes/text-x-generic.svg", false),
            ),
            (
                key(&["skarn-test-breeze", "skarn-test-missing"], Builtin::File),
                svg_file("breeze/scalable/mimetypes/skarn-test-breeze.svg", false),
            ),
            // Through the user's theme, which inherits it.
            (
                key(&["skarn-test-hicolor"], Builtin::File),
                svg_file("hicolor/scalable/apps/skarn-test-hicolor.svg", false),
            ),
            (
                IconKey::new(Chain::new(["skarn-test-raster"], Builtin::File), 16, 1),
                raster_file("test/16x16/apps/skarn-test-raster.png"),
            ),
            (
                IconKey::new(Chain::new(["skarn-test-raster"], Builtin::File), 16, 2),
                raster_file("test/16x16@2/apps/skarn-test-raster.png"),
            ),
            (
                key(&["skarn-test-old"], Builtin::File),
                Builtin::File.handle(),
            ),
            (
                key(&["skarn-test-cwd"], Builtin::File),
                Builtin::File.handle(),
            ),
            (
                IconKey::new(Chain::tool(Tool::NewFolder), TOOLBAR_SIZE, 1),
                Builtin::NewFolder.handle(),
            ),
        ];

        let (worker, events) = IconWorker::spawn(Some("test".into()));
        worker.resolve(cases.iter().map(|(key, _)| key.clone()).collect());
        drop(worker);
        let answers = all(events);
        assert_eq!(answers.len(), cases.len());
        for ((key, expected), answer) in cases.into_iter().zip(answers) {
            assert_eq!(answer, IconEvent::Resolved(key, expected));
        }
    }
}
