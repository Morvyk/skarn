//! The routing files xdg-desktop-portal needs before it sends anything to the portal, and the
//! portal's own copies of them.
//!
//! The frontend reaches a backend only through two files, which it reads once, when it starts:
//! `portals/skarn.portal`, which names the portal's bus name and the interfaces it implements,
//! and `skarn-portals.conf`, which routes ScreenCast, Screenshot, GlobalShortcuts, FileChooser and
//! RemoteDesktop to it while `XDG_CURRENT_DESKTOP` names Skarn. Without them the frontend offers
//! no ScreenCast at all, and applications show no way to share the screen. Packages install both
//! system-wide (`make install`); a development build started with `cargo run` has nothing
//! installed.
//!
//! So at startup the portal makes sure the frontend finds them ([`ensure`]). It looks where the
//! frontend looks (`xdp-portal-config.c` of xdg-desktop-portal 1.22): for `skarn.portal` in
//! `$XDG_DATA_HOME`, `$XDG_DATA_DIRS` and the frontend's own datadir, where the first copy wins;
//! for `skarn-portals.conf` in `$XDG_CONFIG_HOME`, `$XDG_CONFIG_DIRS`, its sysconfdir,
//! `$XDG_DATA_HOME`, `$XDG_DATA_DIRS` and its datadir, where every copy is consulted in that
//! order. When copies outside `$XDG_DATA_HOME` provide both files (a system-wide installation),
//! the portal writes nothing. Otherwise it keeps its own copies, built into it from `data/`, in
//! `$XDG_DATA_HOME/xdg-desktop-portal`, which the frontend reads before the system directories.
//! A copy there that is the portal's (one it wrote, which starts with [`MARKER`], or one that
//! `make install-user` copied from an earlier `data/`) is replaced when its routing differs;
//! any other is the user's own and is left alone, with a warning that says how it differs.
//! `SKARN_PORTAL_NO_ROUTING_INSTALL=1` and `--dev` keep the portal from writing at all.
//!
//! Nothing here is fatal: the portal serves whatever the files say, and a failure is a warning.
//! A frontend that already runs read the files before the portal wrote them; the stale-frontend
//! check restarts it when they changed after it started ([`Routing::last_change`],
//! `session_env`).

use std::ffi::OsString;
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::paths;

/// Keeps the portal from writing its routing files: `SKARN_PORTAL_NO_ROUTING_INSTALL=1`.
pub const NO_INSTALL_ENV: &str = "SKARN_PORTAL_NO_ROUTING_INSTALL";

/// How the copies the portal writes begin. A copy that begins so is the portal's to replace;
/// deleting the line makes it the user's.
pub const MARKER: &str = "# Installed by xdg-desktop-portal-skarn";

/// What the portal puts before the text of `data/` in the copies it writes. `data/` has no
/// marker: `make install` copies it as it is, and a system-wide copy is never the portal's.
const HEADER: &str = "# Installed by xdg-desktop-portal-skarn, which keeps this file up to date.\n\
                      # Delete these two lines to keep changes of your own.\n";

/// The directory under the XDG data and config directories that the frontend reads.
const SUBDIR: &str = "xdg-desktop-portal";

/// One of the two routing files.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum File {
    /// `portals/skarn.portal`: the portal's bus name and the interfaces it implements.
    Portal,
    /// `skarn-portals.conf`: which interfaces go to the portal while `XDG_CURRENT_DESKTOP` names
    /// Skarn.
    Config,
}

impl File {
    pub const ALL: [File; 2] = [File::Portal, File::Config];

    /// The file's name.
    pub fn name(self) -> &'static str {
        match self {
            File::Portal => "skarn.portal",
            File::Config => "skarn-portals.conf",
        }
    }

    /// Where it lies under an XDG data or config directory.
    fn relative(self) -> PathBuf {
        match self {
            File::Portal => Path::new(SUBDIR).join("portals").join(self.name()),
            File::Config => Path::new(SUBDIR).join(self.name()),
        }
    }

    /// The text of `data/`, built into the portal.
    pub fn data(self) -> &'static str {
        match self {
            File::Portal => include_str!("../../data/skarn.portal"),
            File::Config => include_str!("../../data/skarn-portals.conf"),
        }
    }

    /// What the portal writes: the data after two comment lines, the first of them [`MARKER`].
    pub fn contents(self) -> String {
        format!("{HEADER}{}", self.data())
    }

    /// Every text `data/` has had for the file, the current one last.
    fn versions(self) -> &'static [&'static str] {
        match self {
            File::Portal => &PORTAL_VERSIONS,
            File::Config => &CONFIG_VERSIONS,
        }
    }
}

/// Where the frontend looks for the routing files: the XDG base directories as it reads them
/// (through GLib), then the directories it was built with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Locations {
    /// `$XDG_DATA_HOME` (`~/.local/share`), where the portal keeps its copies; none without an
    /// absolute one and without an absolute `HOME`.
    pub data_home: Option<PathBuf>,
    /// `$XDG_DATA_DIRS` (`/usr/local/share:/usr/share`).
    pub data_dirs: Vec<PathBuf>,
    /// `$XDG_CONFIG_HOME` (`~/.config`).
    pub config_home: Option<PathBuf>,
    /// `$XDG_CONFIG_DIRS` (`/etc/xdg`).
    pub config_dirs: Vec<PathBuf>,
    /// The frontend's datadir, searched after `$XDG_DATA_DIRS` (`/usr/share`, as distributions
    /// build it).
    pub datadir: PathBuf,
    /// The frontend's sysconfdir, searched after `$XDG_CONFIG_DIRS` (`/etc`).
    pub sysconfdir: PathBuf,
}

impl Locations {
    /// The locations for the portal's environment. The frontend reads its own, which in a
    /// session is the same as far as these variables go; were it not, the warning about a
    /// frontend without ScreenCast names where the portal looked.
    pub fn from_env() -> Self {
        Self::from_vars(|name| std::env::var_os(name))
    }

    /// The locations for the variables `var` gives, with the defaults of the base directory
    /// spec. Relative entries are ignored, as the spec has it.
    pub fn from_vars(var: impl Fn(&str) -> Option<OsString>) -> Self {
        let list = |name: &str, default: &[&str]| match var(name).filter(|value| !value.is_empty()) {
            Some(value) => std::env::split_paths(&value)
                .filter(|path| path.is_absolute())
                .collect(),
            None => default.iter().map(PathBuf::from).collect(),
        };
        Locations {
            data_home: paths::xdg_home(var("XDG_DATA_HOME"), var("HOME"), ".local/share"),
            data_dirs: list("XDG_DATA_DIRS", &["/usr/local/share", "/usr/share"]),
            config_home: paths::xdg_home(var("XDG_CONFIG_HOME"), var("HOME"), ".config"),
            config_dirs: list("XDG_CONFIG_DIRS", &["/etc/xdg"]),
            datadir: PathBuf::from("/usr/share"),
            sysconfdir: PathBuf::from("/etc"),
        }
    }

    /// Where the frontend looks for `file`, in its order, each path once.
    pub fn search(&self, file: File) -> Vec<PathBuf> {
        let data = self.data_home.iter().chain(&self.data_dirs).chain([&self.datadir]);
        let bases: Vec<&PathBuf> = match file {
            File::Portal => data.collect(),
            File::Config => self
                .config_home
                .iter()
                .chain(&self.config_dirs)
                .chain([&self.sysconfdir])
                .chain(data)
                .collect(),
        };
        let mut paths: Vec<PathBuf> = Vec::with_capacity(bases.len());
        for path in bases.into_iter().map(|base| base.join(file.relative())) {
            if !paths.contains(&path) {
                paths.push(path);
            }
        }
        paths
    }

    /// Where the portal keeps its copy of `file`: under `$XDG_DATA_HOME`.
    pub fn managed(&self, file: File) -> Option<PathBuf> {
        self.data_home.as_ref().map(|home| home.join(file.relative()))
    }
}

/// What [`ensure`] works with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Setup {
    pub locations: Locations,
    /// Why the portal must not write, if it must not (`--dev`, [`NO_INSTALL_ENV`]): it then only
    /// looks, and says what it would have done.
    pub read_only: Option<&'static str>,
}

/// A moment on the boot clock (`CLOCK_BOOTTIME`): the time since the machine booted, suspended
/// time included. /proc gives process start times on this clock, so file times are converted to
/// it to tell whether a file changed after a process started.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct BootTime(pub Duration);

impl BootTime {
    pub fn now() -> Self {
        let now = rustix::time::clock_gettime(rustix::time::ClockId::Boottime);
        BootTime(Duration::new(
            u64::try_from(now.tv_sec).unwrap_or(0),
            u32::try_from(now.tv_nsec).unwrap_or(0),
        ))
    }

    /// The wall-clock time `time` on the boot clock: zero for a time before the boot, none for a
    /// time still to come (the clock was set back since), which would otherwise count as newer
    /// than everything until the clock caught up.
    pub fn of_wall_clock(time: SystemTime) -> Option<Self> {
        Clocks::now().boot_time(time)
    }
}

/// The boot clock and the wall clock read together, so that file times converted with the same
/// reading compare as the files' times do.
#[derive(Clone, Copy)]
struct Clocks {
    boot: BootTime,
    wall: SystemTime,
}

impl Clocks {
    fn now() -> Self {
        Clocks {
            boot: BootTime::now(),
            wall: SystemTime::now(),
        }
    }

    /// See [`BootTime::of_wall_clock`].
    fn boot_time(self, time: SystemTime) -> Option<BootTime> {
        let ago = self.wall.duration_since(time).ok()?;
        Some(BootTime(self.boot.0.saturating_sub(ago)))
    }

    /// When the file `meta` describes last changed: its ctime. The mtime would not do, since
    /// package managers keep the mtimes of the package; the ctime is when the file was written
    /// here, and nobody can set it.
    fn changed(self, meta: &fs::Metadata) -> Option<BootTime> {
        let secs = u64::try_from(meta.ctime()).ok()?;
        let nanos = u32::try_from(meta.ctime_nsec()).ok()?;
        self.boot_time(UNIX_EPOCH.checked_add(Duration::new(secs, nanos))?)
    }
}

/// A copy of a routing file where the frontend finds it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Found {
    pub path: PathBuf,
    /// When it last changed: its ctime, when it was written here (package managers keep the
    /// mtimes of the package). None for a time still to come.
    pub changed: Option<BootTime>,
}

/// The latest change to a copy the frontend reads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Change {
    pub path: PathBuf,
    pub at: BootTime,
}

/// What became of the portal's copy of a file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// A system-wide installation provides both files, and the portal has no copy.
    Provided,
    /// The portal's copy routes as its own does (comments aside).
    Current,
    /// Installed where there was none.
    Installed,
    /// An earlier copy of the portal's replaced; how it differed, in words.
    Replaced(String),
    /// A copy of the user's own (no marker, no earlier `data/`) that differs, in words: left
    /// alone.
    Kept(String),
    /// A copy that differs (in words) beside a system-wide installation of both files: left
    /// alone, since the installation is what the frontend is meant to use.
    Stray(String),
    /// Missing (`existed` false) or out of date, but the portal must not write (why).
    NotWritten { why: &'static str, existed: bool },
    /// Reading or writing failed.
    Failed(String),
    /// Neither `XDG_DATA_HOME` nor `HOME` is set: nowhere to write.
    Nowhere,
}

/// Where the frontend looks for one file and what it finds, after the portal's work.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileRouting {
    pub file: File,
    /// Where the frontend looks, in its order.
    pub searched: Vec<PathBuf>,
    /// The copies it finds there, in its order.
    pub found: Vec<Found>,
    /// What became of the portal's copy.
    pub outcome: Outcome,
}

/// What [`ensure`] found and did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Routing {
    /// One entry for each of [`File::ALL`].
    pub files: Vec<FileRouting>,
}

impl Routing {
    /// The entry of `file`.
    pub fn get(&self, file: File) -> &FileRouting {
        self.files
            .iter()
            .find(|routing| routing.file == file)
            .expect("an entry for each file")
    }

    /// The latest change to a copy the frontend reads: the first `skarn.portal` (it skips the
    /// others) and every `skarn-portals.conf`. A frontend that started before it has not seen
    /// it. None when there is no copy.
    pub fn last_change(&self) -> Option<Change> {
        self.files
            .iter()
            .flat_map(|routing| match routing.file {
                File::Portal => &routing.found[..routing.found.len().min(1)],
                File::Config => &routing.found[..],
            })
            .filter_map(|found| {
                found.changed.map(|at| Change {
                    path: found.path.clone(),
                    at,
                })
            })
            .max_by_key(|change| change.at)
    }

    /// Where each file was looked for and what was found, for the warning about a frontend
    /// without the portal's interfaces.
    pub fn describe(&self) -> String {
        let files: Vec<String> = self
            .files
            .iter()
            .map(|routing| {
                let dirs: Vec<String> = routing
                    .searched
                    .iter()
                    .filter_map(|path| path.parent())
                    .map(|dir| dir.display().to_string())
                    .collect();
                let found = match routing.found.first() {
                    Some(found) => format!("found {}", found.path.display()),
                    None => "found in none".to_owned(),
                };
                format!("{} (looked for in {}; {found})", routing.file.name(), dirs.join(", "))
            })
            .collect();
        files.join(" and ")
    }

    /// Logs what became of each file.
    fn log(&self, setup: &Setup) {
        let provided_by = |routing: &FileRouting| {
            let managed = setup.locations.managed(routing.file);
            routing
                .found
                .iter()
                .find(|found| Some(&found.path) != managed.as_ref())
                .map_or_else(String::new, |found| found.path.display().to_string())
        };
        for routing in &self.files {
            let name = routing.file.name();
            let path = setup
                .locations
                .managed(routing.file)
                .map_or_else(|| name.to_owned(), |path| path.display().to_string());
            match &routing.outcome {
                Outcome::Provided => tracing::debug!("xdg-desktop-portal finds {name} at {}", provided_by(routing)),
                Outcome::Current => tracing::debug!("{path} is current"),
                Outcome::Installed => tracing::info!(
                    "installed {path}: without it xdg-desktop-portal does not route to the portal, and no \
                     system-wide installation provides both routing files ({NO_INSTALL_ENV}=1 turns this off)"
                ),
                Outcome::Replaced(difference) => {
                    tracing::info!("updated {path}, an earlier copy of the portal's: {difference}")
                }
                Outcome::Kept(difference) => tracing::warn!(
                    "{path} differs from the portal's routing: {difference}; it has no \"{MARKER}\" line, so it \
                     is taken for your own and stays as it is (delete it to have the portal install its own)"
                ),
                Outcome::Stray(difference) => tracing::warn!(
                    "{path} differs from the portal's routing: {difference}; the portal leaves it alone, since a \
                     system-wide installation provides the routing ({}); delete it if an earlier \
                     make install-user or run of the portal left it behind",
                    provided_by(routing)
                ),
                Outcome::NotWritten { why, existed: false } => {
                    tracing::info!(
                        "{why}: not installing {path}, without which xdg-desktop-portal does not route to the portal"
                    )
                }
                Outcome::NotWritten { why, existed: true } => {
                    tracing::info!("{why}: not updating {path}, an earlier copy of the portal's")
                }
                Outcome::Failed(err) => {
                    tracing::warn!("cannot install {path}, so xdg-desktop-portal may not route to the portal: {err}")
                }
                Outcome::Nowhere => tracing::warn!(
                    "neither XDG_DATA_HOME nor HOME is set: nowhere to install {name}, and no system-wide \
                     installation provides both routing files"
                ),
            }
        }
    }
}

/// Makes sure the frontend finds the portal's routing (see the module documentation), logs what
/// it found and did, and reports it. Never fails: an error is a warning.
pub fn ensure(setup: &Setup) -> Routing {
    let locations = &setup.locations;
    // A system-wide installation provides both files when each has a copy the portal does not
    // keep.
    let provided = File::ALL.iter().all(|&file| {
        let managed = locations.managed(file);
        locations
            .search(file)
            .into_iter()
            .any(|path| Some(&path) != managed.as_ref() && is_file(&path))
    });
    let outcomes = File::ALL.map(|file| match locations.managed(file) {
        Some(path) => settle(file, &path, provided, setup.read_only),
        None if provided => Outcome::Provided,
        None => Outcome::Nowhere,
    });
    // What the frontend finds now, the file times converted with one reading of the clocks.
    let clocks = Clocks::now();
    let files = File::ALL
        .into_iter()
        .zip(outcomes)
        .map(|(file, outcome)| {
            let searched = locations.search(file);
            let found = searched.iter().filter_map(|path| copy_at(path, clocks)).collect();
            FileRouting {
                file,
                searched,
                found,
                outcome,
            }
        })
        .collect();
    let routing = Routing { files };
    routing.log(setup);
    routing
}

/// Whether `path` is a file the frontend can load: a regular file, through symlinks.
fn is_file(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|meta| meta.is_file())
}

/// The copy at `path`, if there is one, its time converted with `clocks`.
fn copy_at(path: &Path, clocks: Clocks) -> Option<Found> {
    let meta = fs::metadata(path).ok().filter(fs::Metadata::is_file)?;
    Some(Found {
        path: path.to_owned(),
        changed: clocks.changed(&meta),
    })
}

/// What the portal's copy of a file is.
#[derive(Debug, PartialEq, Eq)]
enum Existing {
    Absent,
    /// It routes as the portal's own does.
    Current,
    /// The portal's, but it differs (in words).
    Ours(String),
    /// The user's own, and it differs (in words).
    Theirs(String),
}

/// Tells a copy's `text` apart: [`Existing::Current`] when its routing is the portal's, whatever
/// the comments say; else the portal's when it starts with [`MARKER`] or is a text `data/` once
/// had, byte for byte (a copy `make install-user` made); else the user's.
fn classify(file: File, text: &[u8]) -> Existing {
    let Ok(text) = std::str::from_utf8(text) else {
        return Existing::Theirs("it is not UTF-8 text".to_owned());
    };
    if routing_lines(text).eq(routing_lines(file.data())) {
        return Existing::Current;
    }
    let difference = difference(file.data(), text);
    if text.starts_with(MARKER) || file.versions().contains(&text) {
        Existing::Ours(difference)
    } else {
        Existing::Theirs(difference)
    }
}

/// The lines of a key file that route: without blank lines and comments.
fn routing_lines(text: &str) -> impl Iterator<Item = &str> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
}

/// How the routing of `theirs` differs from `ours`, in words.
fn difference(ours: &str, theirs: &str) -> String {
    let ours: Vec<&str> = routing_lines(ours).collect();
    let theirs: Vec<&str> = routing_lines(theirs).collect();
    let quoted = |lines: &[&str], other: &[&str]| {
        lines
            .iter()
            .filter(|line| !other.contains(line))
            .map(|line| format!("{line:?}"))
            .collect::<Vec<_>>()
    };
    let (lacks, adds) = (quoted(&ours, &theirs), quoted(&theirs, &ours));
    match (lacks.is_empty(), adds.is_empty()) {
        (true, true) => "its lines are ordered or repeated differently".to_owned(),
        (false, true) => format!("it lacks {}", lacks.join(", ")),
        (true, false) => format!("it has {} as well", adds.join(", ")),
        (false, false) => format!("it has {} where the portal's has {}", adds.join(", "), lacks.join(", ")),
    }
}

/// Settles the portal's copy of `file` at `path`: installs or replaces it unless a system-wide
/// installation `provided` both files or the portal must not write (`read_only`).
fn settle(file: File, path: &Path, provided: bool, read_only: Option<&'static str>) -> Outcome {
    let copy = match fs::read(path) {
        Ok(text) => classify(file, &text),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Existing::Absent,
        Err(err) => return Outcome::Failed(format!("cannot read it: {err}")),
    };
    let (existed, outcome) = match copy {
        Existing::Current => return Outcome::Current,
        Existing::Absent if provided => return Outcome::Provided,
        Existing::Ours(difference) | Existing::Theirs(difference) if provided => return Outcome::Stray(difference),
        Existing::Theirs(difference) => return Outcome::Kept(difference),
        Existing::Absent => (false, Outcome::Installed),
        Existing::Ours(difference) => (true, Outcome::Replaced(difference)),
    };
    if let Some(why) = read_only {
        return Outcome::NotWritten { why, existed };
    }
    match write(path, &file.contents()) {
        Ok(()) => outcome,
        Err(err) => Outcome::Failed(err.to_string()),
    }
}

/// Writes `contents` to `path` with mode 0644, creating its directories: into a hidden file
/// beside it (which the frontend, looking for `*.portal`, skips), then renamed over it, so that
/// a frontend starting meanwhile reads the old file or the new one, never half of one.
fn write(path: &Path, contents: &str) -> io::Result<()> {
    let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a file path"));
    };
    fs::create_dir_all(dir)?;
    let mut temp_name = OsString::from(".");
    temp_name.push(name);
    temp_name.push(format!(".{}.tmp", std::process::id()));
    let temp = dir.join(temp_name);
    let written = write_and_rename(&temp, path, contents);
    if written.is_err() {
        let _ = fs::remove_file(&temp);
    }
    written
}

/// [`write`]'s work: `contents` into `temp`, which then replaces `path`.
fn write_and_rename(temp: &Path, path: &Path, contents: &str) -> io::Result<()> {
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o644)
        .open(temp)?;
    // The mode given to open is masked by the umask.
    file.set_permissions(fs::Permissions::from_mode(0o644))?;
    file.write_all(contents.as_bytes())?;
    file.sync_all()?;
    fs::rename(temp, path)
}

/// The texts `data/skarn.portal` has had, the current one last, so that a copy `make
/// install-user` made of an earlier one is known for the portal's. When the file changes, its
/// new text goes at the end, and its blob id at the end of the tests' `PORTAL_BLOBS`: one test
/// checks that the last text is current, another that the texts are every one git has known for
/// the file, so that none in between goes missing.
const PORTAL_VERSIONS: [&str; 5] = [
    // 5ca38a7 (the M2.5 merge, which M2 and M3 used): ScreenCast alone.
    "[portal]\n\
     DBusName=org.freedesktop.impl.portal.desktop.skarn\n\
     Interfaces=org.freedesktop.impl.portal.ScreenCast;\n",
    // 8aed92e (M4): ScreenCast and GlobalShortcuts.
    "[portal]\n\
     DBusName=org.freedesktop.impl.portal.desktop.skarn\n\
     Interfaces=org.freedesktop.impl.portal.ScreenCast;org.freedesktop.impl.portal.GlobalShortcuts;\n",
    // b19e7bc (M5): FileChooser too.
    "[portal]\n\
     DBusName=org.freedesktop.impl.portal.desktop.skarn\n\
     Interfaces=org.freedesktop.impl.portal.ScreenCast;org.freedesktop.impl.portal.GlobalShortcuts;\
     org.freedesktop.impl.portal.FileChooser;\n",
    // 598cba6 (M2.5 before its merge), where Screenshot was routed before anything served it,
    // and again since ae638c8 (M6.3), which serves it.
    "[portal]\n\
     DBusName=org.freedesktop.impl.portal.desktop.skarn\n\
     Interfaces=org.freedesktop.impl.portal.ScreenCast;org.freedesktop.impl.portal.GlobalShortcuts;\
     org.freedesktop.impl.portal.FileChooser;org.freedesktop.impl.portal.Screenshot;\n",
    // RemoteDesktop too.
    "[portal]\n\
     DBusName=org.freedesktop.impl.portal.desktop.skarn\n\
     Interfaces=org.freedesktop.impl.portal.ScreenCast;org.freedesktop.impl.portal.GlobalShortcuts;\
     org.freedesktop.impl.portal.FileChooser;org.freedesktop.impl.portal.Screenshot;\
     org.freedesktop.impl.portal.RemoteDesktop;\n",
];

/// The texts `data/skarn-portals.conf` has had, the current one last (see [`PORTAL_VERSIONS`];
/// their blob ids are the tests' `CONFIG_BLOBS`).
const CONFIG_VERSIONS: [&str; 6] = [
    // 598cba6 (M2.5 before its merge).
    "[preferred]\n\
     default=gtk\n\
     org.freedesktop.impl.portal.ScreenCast=skarn\n\
     org.freedesktop.impl.portal.GlobalShortcuts=skarn\n\
     org.freedesktop.impl.portal.FileChooser=skarn\n\
     org.freedesktop.impl.portal.Screenshot=skarn\n\
     # xdg-desktop-portal-gtk implements no RemoteDesktop, and Skarn does not either.\n\
     # A secret backend can be added, e.g. org.freedesktop.impl.portal.Secret=gnome-keyring.\n",
    // 5ca38a7 (the M2.5 merge, which M2 and M3 used): ScreenCast alone.
    "[preferred]\n\
     default=gtk\n\
     org.freedesktop.impl.portal.ScreenCast=skarn\n\
     # The frontend routes statically: an interface routed here before the portal serves it fails\n\
     # instead of falling back, so each one is added as it is implemented (GlobalShortcuts,\n\
     # FileChooser, which gtk serves until then, and Screenshot).\n\
     # xdg-desktop-portal-gtk implements no RemoteDesktop, and Skarn does not either.\n\
     # A secret backend can be added, e.g. org.freedesktop.impl.portal.Secret=gnome-keyring.\n",
    // 8aed92e (M4).
    "[preferred]\n\
     default=gtk\n\
     org.freedesktop.impl.portal.ScreenCast=skarn\n\
     org.freedesktop.impl.portal.GlobalShortcuts=skarn\n\
     # The frontend routes statically: an interface routed here before the portal serves it fails\n\
     # instead of falling back, so each one is added as it is implemented (FileChooser, which gtk\n\
     # serves until then, and Screenshot).\n\
     # xdg-desktop-portal-gtk implements no RemoteDesktop, and Skarn does not either.\n\
     # A secret backend can be added, e.g. org.freedesktop.impl.portal.Secret=gnome-keyring.\n",
    // b19e7bc (M5).
    "[preferred]\n\
     default=gtk\n\
     org.freedesktop.impl.portal.ScreenCast=skarn\n\
     org.freedesktop.impl.portal.GlobalShortcuts=skarn\n\
     org.freedesktop.impl.portal.FileChooser=skarn\n\
     # The frontend routes statically: an interface routed here before the portal serves it fails\n\
     # instead of falling back, so each one is added as it is implemented (Screenshot, which nobody\n\
     # serves until then).\n\
     # xdg-desktop-portal-gtk implements no RemoteDesktop, and Skarn does not either.\n\
     # A secret backend can be added, e.g. org.freedesktop.impl.portal.Secret=gnome-keyring.\n",
    // ae638c8 (M6.3): Screenshot served.
    "[preferred]\n\
     default=gtk\n\
     org.freedesktop.impl.portal.ScreenCast=skarn\n\
     org.freedesktop.impl.portal.GlobalShortcuts=skarn\n\
     org.freedesktop.impl.portal.FileChooser=skarn\n\
     org.freedesktop.impl.portal.Screenshot=skarn\n\
     # The frontend routes statically: an interface routed here before the portal serves it fails\n\
     # instead of falling back, so each one is added as it is implemented.\n\
     # xdg-desktop-portal-gtk implements no RemoteDesktop, and Skarn does not either.\n\
     # A secret backend can be added, e.g. org.freedesktop.impl.portal.Secret=gnome-keyring.\n",
    // RemoteDesktop served.
    "[preferred]\n\
     default=gtk\n\
     org.freedesktop.impl.portal.ScreenCast=skarn\n\
     org.freedesktop.impl.portal.GlobalShortcuts=skarn\n\
     org.freedesktop.impl.portal.FileChooser=skarn\n\
     org.freedesktop.impl.portal.Screenshot=skarn\n\
     org.freedesktop.impl.portal.RemoteDesktop=skarn\n\
     # The frontend routes statically: an interface routed here before the portal serves it fails\n\
     # instead of falling back, so each one is added as it is implemented.\n\
     # A secret backend can be added, e.g. org.freedesktop.impl.portal.Secret=gnome-keyring.\n",
];

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    /// A tree standing in for the machine's directories, with the user's home under `home`.
    struct Tree {
        root: tempfile::TempDir,
    }

    impl Tree {
        fn new() -> Self {
            Tree {
                root: tempfile::tempdir().unwrap(),
            }
        }

        fn path(&self, relative: &str) -> PathBuf {
            self.root.path().join(relative)
        }

        fn locations(&self) -> Locations {
            Locations {
                data_home: Some(self.path("home/.local/share")),
                data_dirs: vec![self.path("usr/local/share"), self.path("usr/share")],
                config_home: Some(self.path("home/.config")),
                config_dirs: vec![self.path("etc/xdg")],
                datadir: self.path("usr/share"),
                sysconfdir: self.path("etc"),
            }
        }

        fn setup(&self) -> Setup {
            Setup {
                locations: self.locations(),
                read_only: None,
            }
        }

        /// The portal's copy of `file`.
        fn managed(&self, file: File) -> PathBuf {
            self.locations().managed(file).unwrap()
        }

        /// Writes `text` to `relative`, creating its directories.
        fn put(&self, relative: impl AsRef<Path>, text: &str) -> PathBuf {
            let path = self.root.path().join(relative);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, text).unwrap();
            path
        }

        /// A system-wide installation of both files under `base` (`usr/share`).
        fn install_system_wide(&self, base: &str) {
            for file in File::ALL {
                self.put(Path::new(base).join(file.relative()), file.data());
            }
        }
    }

    fn read(path: &Path) -> String {
        fs::read_to_string(path).unwrap()
    }

    /// The inode and ctime of `path`: they change when it is written.
    fn identity(path: &Path) -> (u64, i64, i64) {
        let meta = fs::metadata(path).unwrap();
        (meta.ino(), meta.ctime(), meta.ctime_nsec())
    }

    fn outcomes(routing: &Routing) -> Vec<Outcome> {
        File::ALL
            .iter()
            .map(|&file| routing.get(file).outcome.clone())
            .collect()
    }

    #[test]
    fn missing_files_are_installed_and_then_left_as_they_are() {
        let tree = Tree::new();
        let routing = ensure(&tree.setup());
        assert_eq!(outcomes(&routing), [Outcome::Installed, Outcome::Installed]);
        for file in File::ALL {
            let path = tree.managed(file);
            let text = read(&path);
            assert!(text.starts_with(MARKER), "{text}");
            assert!(text.ends_with(file.data()), "{text}");
            assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o644);
            assert_eq!(routing.get(file).found.first().map(|found| &found.path), Some(&path));
            assert_eq!(classify(file, text.as_bytes()), Existing::Current);
        }
        // No temporary file is left beside them.
        let dir = tree.path("home/.local/share/xdg-desktop-portal");
        let mut names: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        names.sort();
        assert_eq!(names, ["portals", "skarn-portals.conf"]);
        assert_eq!(fs::read_dir(dir.join("portals")).unwrap().count(), 1);
        let change = routing.last_change().expect("a change");
        assert!(change.at <= BootTime::now());
        assert!(File::ALL.iter().any(|&file| change.path == tree.managed(file)));

        // The next start finds them current and does not touch them.
        let before = File::ALL.map(|file| identity(&tree.managed(file)));
        let again = ensure(&tree.setup());
        assert_eq!(outcomes(&again), [Outcome::Current, Outcome::Current]);
        assert_eq!(File::ALL.map(|file| identity(&tree.managed(file))), before);
    }

    #[test]
    fn a_system_wide_installation_is_left_to_itself() {
        let tree = Tree::new();
        tree.install_system_wide("usr/share");
        let routing = ensure(&tree.setup());
        assert_eq!(outcomes(&routing), [Outcome::Provided, Outcome::Provided]);
        for file in File::ALL {
            assert!(!tree.managed(file).exists(), "{} written", file.name());
            let found: Vec<_> = routing.get(file).found.iter().map(|found| found.path.clone()).collect();
            assert_eq!(found, [tree.path("usr/share").join(file.relative())]);
        }

        // skarn-portals.conf counts wherever the frontend reads it: here from /etc/xdg, with
        // skarn.portal from /usr/local/share.
        let tree = Tree::new();
        tree.put(
            Path::new("usr/local/share").join(File::Portal.relative()),
            File::Portal.data(),
        );
        tree.put(Path::new("etc/xdg").join(File::Config.relative()), File::Config.data());
        assert_eq!(outcomes(&ensure(&tree.setup())), [Outcome::Provided, Outcome::Provided]);
        assert!(!tree.path("home/.local/share/xdg-desktop-portal").exists());
    }

    /// A copy in the user's directory beside a system-wide installation is not the portal's to
    /// touch, even when it is: the installation is what the frontend is meant to use.
    #[test]
    fn a_copy_beside_a_system_wide_installation_is_left_alone() {
        let tree = Tree::new();
        tree.install_system_wide("usr/share");
        let stale = tree.put(tree.managed(File::Portal), PORTAL_VERSIONS[2]);
        let current = tree.put(tree.managed(File::Config), &File::Config.contents());
        let routing = ensure(&tree.setup());
        let Outcome::Stray(difference) = &routing.get(File::Portal).outcome else {
            panic!("{routing:?}");
        };
        assert!(difference.contains("FileChooser"), "{difference}");
        assert_eq!(routing.get(File::Config).outcome, Outcome::Current);
        assert_eq!(read(&stale), PORTAL_VERSIONS[2]);
        assert_eq!(read(&current), File::Config.contents());
    }

    /// Half an installation is none: the portal's copies come first in the frontend's order.
    #[test]
    fn half_an_installation_gets_the_portals_copies() {
        let tree = Tree::new();
        tree.put(
            Path::new("usr/share").join(File::Portal.relative()),
            File::Portal.data(),
        );
        let routing = ensure(&tree.setup());
        assert_eq!(outcomes(&routing), [Outcome::Installed, Outcome::Installed]);
        let found: Vec<_> = routing
            .get(File::Portal)
            .found
            .iter()
            .map(|found| found.path.clone())
            .collect();
        assert_eq!(
            found,
            [
                tree.managed(File::Portal),
                tree.path("usr/share").join(File::Portal.relative())
            ]
        );
    }

    #[test]
    fn an_earlier_copy_of_the_portals_is_replaced() {
        // One the portal wrote, routing fewer interfaces.
        let tree = Tree::new();
        let older = format!("{HEADER}{}", CONFIG_VERSIONS[2]);
        tree.put(tree.managed(File::Config), &older);
        let routing = ensure(&tree.setup());
        let Outcome::Replaced(difference) = &routing.get(File::Config).outcome else {
            panic!("{routing:?}");
        };
        assert_eq!(
            difference,
            r#"it lacks "org.freedesktop.impl.portal.FileChooser=skarn", "org.freedesktop.impl.portal.Screenshot=skarn", "org.freedesktop.impl.portal.RemoteDesktop=skarn""#
        );
        assert_eq!(read(&tree.managed(File::Config)), File::Config.contents());
        assert_eq!(routing.get(File::Portal).outcome, Outcome::Installed);

        // One make install-user copied from an earlier data/, without the marker; one that routes
        // as the current data/ does (598cba6's skarn-portals.conf) is current.
        for file in File::ALL {
            let versions = file.versions();
            for earlier in &versions[..versions.len() - 1] {
                let tree = Tree::new();
                tree.put(tree.managed(file), earlier);
                let routing = ensure(&tree.setup());
                let outcome = &routing.get(file).outcome;
                if routing_lines(earlier).eq(routing_lines(file.data())) {
                    assert_eq!(*outcome, Outcome::Current);
                    assert_eq!(read(&tree.managed(file)), *earlier);
                } else {
                    assert!(matches!(outcome, Outcome::Replaced(_)), "{earlier}: {outcome:?}");
                    assert_eq!(read(&tree.managed(file)), file.contents());
                }
            }
        }

        // Anything below the marker is the portal's to replace.
        let tree = Tree::new();
        let edited = format!("{MARKER}\n[portal]\nDBusName=org.example.Mine\n");
        tree.put(tree.managed(File::Portal), &edited);
        assert!(matches!(
            ensure(&tree.setup()).get(File::Portal).outcome,
            Outcome::Replaced(_)
        ));
        assert_eq!(read(&tree.managed(File::Portal)), File::Portal.contents());
    }

    #[test]
    fn a_copy_of_the_users_own_is_kept_and_its_difference_named() {
        let tree = Tree::new();
        let own = File::Config
            .data()
            .replace("FileChooser=skarn", "FileChooser=kde")
            .replace(
                "default=gtk\n",
                "default=gtk\norg.freedesktop.impl.portal.Secret=gnome-keyring\n",
            );
        let path = tree.put(tree.managed(File::Config), &own);
        let routing = ensure(&tree.setup());
        assert_eq!(
            routing.get(File::Config).outcome,
            Outcome::Kept(
                r#"it has "org.freedesktop.impl.portal.Secret=gnome-keyring", "org.freedesktop.impl.portal.FileChooser=kde" where the portal's has "org.freedesktop.impl.portal.FileChooser=skarn""#
                    .to_owned()
            )
        );
        assert_eq!(read(&path), own);
        // The other file is installed all the same.
        assert_eq!(routing.get(File::Portal).outcome, Outcome::Installed);

        // A copy that is not text is somebody's too.
        let tree = Tree::new();
        let path = tree.managed(File::Portal);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, b"\xff\xfe").unwrap();
        assert_eq!(
            ensure(&tree.setup()).get(File::Portal).outcome,
            Outcome::Kept("it is not UTF-8 text".to_owned())
        );
        assert_eq!(fs::read(&path).unwrap(), b"\xff\xfe");
    }

    /// What routes counts, not the comments: `make install-user`'s copy of the current data/, or
    /// the copy of a portal whose header has changed since, is current.
    #[test]
    fn a_copy_that_differs_in_comments_only_is_current() {
        for text in [
            File::Config.data().to_owned(),
            format!("# Edited by hand.\n\n{}", File::Config.data()),
            File::Config.data().replace("# A secret", "#A secret"),
        ] {
            let tree = Tree::new();
            let path = tree.put(tree.managed(File::Config), &text);
            assert_eq!(ensure(&tree.setup()).get(File::Config).outcome, Outcome::Current);
            assert_eq!(read(&path), text);
        }
    }

    #[test]
    fn nothing_is_written_when_the_portal_must_not() {
        let tree = Tree::new();
        // M4's, which routes less than the current one (598cba6's routes the same).
        let older = tree.put(tree.managed(File::Config), CONFIG_VERSIONS[2]);
        let setup = Setup {
            read_only: Some(NO_INSTALL_ENV),
            ..tree.setup()
        };
        let routing = ensure(&setup);
        assert_eq!(
            outcomes(&routing),
            [
                Outcome::NotWritten {
                    why: NO_INSTALL_ENV,
                    existed: false
                },
                Outcome::NotWritten {
                    why: NO_INSTALL_ENV,
                    existed: true
                }
            ]
        );
        assert!(!tree.managed(File::Portal).exists());
        assert_eq!(read(&older), CONFIG_VERSIONS[2]);
        // It still reports what the frontend finds.
        assert_eq!(routing.get(File::Portal).found, []);
        assert_eq!(routing.get(File::Config).found.len(), 1);
    }

    #[test]
    fn errors_are_reported_and_nothing_else() {
        // xdg-desktop-portal is a file where a directory belongs.
        let tree = Tree::new();
        tree.put("home/.local/share/xdg-desktop-portal", "not a directory");
        let routing = ensure(&tree.setup());
        for file in File::ALL {
            assert!(
                matches!(&routing.get(file).outcome, Outcome::Failed(err) if !err.is_empty()),
                "{routing:?}"
            );
        }

        // The copy is a directory.
        let tree = Tree::new();
        fs::create_dir_all(tree.managed(File::Portal)).unwrap();
        let routing = ensure(&tree.setup());
        assert!(
            matches!(&routing.get(File::Portal).outcome, Outcome::Failed(err) if err.starts_with("cannot read it")),
            "{routing:?}"
        );
        assert_eq!(routing.get(File::Config).outcome, Outcome::Installed);

        // A directory that cannot be written.
        let tree = Tree::new();
        let dir = tree.path("home/.local/share/xdg-desktop-portal");
        fs::create_dir_all(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o555)).unwrap();
        let routing = ensure(&tree.setup());
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        // Root writes anyway.
        if !rustix::process::geteuid().is_root() {
            assert!(
                matches!(routing.get(File::Config).outcome, Outcome::Failed(_)),
                "{routing:?}"
            );
            assert_eq!(fs::read_dir(&dir).unwrap().count(), 0, "a temporary file was left");
        }

        // Without a home there is nowhere to write.
        let tree = Tree::new();
        let setup = Setup {
            locations: Locations {
                data_home: None,
                ..tree.locations()
            },
            read_only: None,
        };
        assert_eq!(outcomes(&ensure(&setup)), [Outcome::Nowhere, Outcome::Nowhere]);
    }

    #[test]
    fn locations_follow_the_xdg_variables() {
        let vars = |pairs: &[(&str, &str)]| {
            let map: HashMap<String, OsString> = pairs
                .iter()
                .map(|(name, value)| (name.to_string(), OsString::from(value)))
                .collect();
            Locations::from_vars(|name| map.get(name).cloned())
        };
        assert_eq!(
            vars(&[("HOME", "/home/u")]),
            Locations {
                data_home: Some("/home/u/.local/share".into()),
                data_dirs: vec!["/usr/local/share".into(), "/usr/share".into()],
                config_home: Some("/home/u/.config".into()),
                config_dirs: vec!["/etc/xdg".into()],
                datadir: "/usr/share".into(),
                sysconfdir: "/etc".into(),
            }
        );
        let set = vars(&[
            ("HOME", "/home/u"),
            ("XDG_DATA_HOME", "/data"),
            ("XDG_DATA_DIRS", "/a:relative:/b/"),
            ("XDG_CONFIG_HOME", "config"),
            ("XDG_CONFIG_DIRS", ""),
        ]);
        assert_eq!(set.data_home, Some("/data".into()));
        assert_eq!(set.data_dirs, [PathBuf::from("/a"), PathBuf::from("/b/")]);
        assert_eq!(
            set.config_home,
            Some("/home/u/.config".into()),
            "a relative one is ignored"
        );
        assert_eq!(set.config_dirs, [PathBuf::from("/etc/xdg")], "an empty one is unset");
        assert_eq!(vars(&[]).data_home, None);
    }

    #[test]
    fn the_search_follows_the_frontends_order() {
        let locations = Locations::from_vars(|name| (name == "HOME").then(|| "/home/u".into()));
        let search = |file| {
            locations
                .search(file)
                .iter()
                .map(|path| path.display().to_string())
                .collect::<Vec<_>>()
        };
        // /usr/share once, although it is both in XDG_DATA_DIRS and the datadir.
        assert_eq!(
            search(File::Portal),
            [
                "/home/u/.local/share/xdg-desktop-portal/portals/skarn.portal",
                "/usr/local/share/xdg-desktop-portal/portals/skarn.portal",
                "/usr/share/xdg-desktop-portal/portals/skarn.portal",
            ]
        );
        assert_eq!(
            search(File::Config),
            [
                "/home/u/.config/xdg-desktop-portal/skarn-portals.conf",
                "/etc/xdg/xdg-desktop-portal/skarn-portals.conf",
                "/etc/xdg-desktop-portal/skarn-portals.conf",
                "/home/u/.local/share/xdg-desktop-portal/skarn-portals.conf",
                "/usr/local/share/xdg-desktop-portal/skarn-portals.conf",
                "/usr/share/xdg-desktop-portal/skarn-portals.conf",
            ]
        );
        assert_eq!(
            locations.managed(File::Config),
            Some("/home/u/.local/share/xdg-desktop-portal/skarn-portals.conf".into())
        );
    }

    /// The frontend skips every skarn.portal after the first, and reads every
    /// skarn-portals.conf.
    #[test]
    fn the_last_change_is_to_a_copy_the_frontend_reads() {
        let tree = Tree::new();
        ensure(&tree.setup());
        let ours = ensure(&tree.setup()).last_change().unwrap();
        // ctimes are only as fine as the kernel's clock tick.
        std::thread::sleep(Duration::from_millis(50));
        tree.put(
            Path::new("usr/share").join(File::Portal.relative()),
            File::Portal.data(),
        );
        let routing = ensure(&tree.setup());
        assert_eq!(routing.get(File::Portal).found.len(), 2);
        assert_eq!(routing.last_change().map(|change| change.path), Some(ours.path));

        std::thread::sleep(Duration::from_millis(50));
        let system = tree.put(
            Path::new("usr/share").join(File::Config.relative()),
            File::Config.data(),
        );
        let change = ensure(&tree.setup()).last_change().unwrap();
        assert_eq!(change.path, system);
        assert!(change.at > ours.at);
    }

    #[test]
    fn the_boot_clock() {
        let now = BootTime::now();
        let wall = BootTime::of_wall_clock(SystemTime::now()).unwrap();
        assert!(wall.0.abs_diff(now.0) < Duration::from_secs(1), "{now:?} {wall:?}");
        assert_eq!(BootTime::of_wall_clock(UNIX_EPOCH), Some(BootTime(Duration::ZERO)));
        let later = SystemTime::now() + Duration::from_secs(60);
        assert_eq!(BootTime::of_wall_clock(later), None);
    }

    #[test]
    fn the_description_names_where_the_files_were_looked_for() {
        let tree = Tree::new();
        tree.install_system_wide("usr/share");
        let described = ensure(&tree.setup()).describe();
        let dir = |relative: &str| tree.path(relative).display().to_string();
        assert!(
            described.starts_with(&format!(
                "skarn.portal (looked for in {}, {}, {}; found {})",
                dir("home/.local/share/xdg-desktop-portal/portals"),
                dir("usr/local/share/xdg-desktop-portal/portals"),
                dir("usr/share/xdg-desktop-portal/portals"),
                dir("usr/share/xdg-desktop-portal/portals/skarn.portal"),
            )),
            "{described}"
        );
        assert!(
            described.contains(" and skarn-portals.conf (looked for in "),
            "{described}"
        );

        let tree = Tree::new();
        let setup = Setup {
            read_only: Some("--dev"),
            ..tree.setup()
        };
        let described = ensure(&setup).describe();
        assert_eq!(described.matches("; found in none)").count(), 2, "{described}");
    }

    /// When data/ changes, its new text must be added to the versions, or copies of the text
    /// it had are taken for the user's own after the next change.
    #[test]
    fn the_last_version_is_the_current_data() {
        for file in File::ALL {
            let versions = file.versions();
            assert_eq!(
                versions.last(),
                Some(&file.data()),
                "data/{} changed: add its new text at the end of the versions in routing.rs",
                file.name()
            );
            for (index, version) in versions.iter().enumerate() {
                assert!(!versions[..index].contains(version), "{} twice", file.name());
                assert!(!version.starts_with(MARKER));
            }
            assert!(file.contents().starts_with(MARKER));
            assert!(HEADER.lines().all(|line| line.starts_with('#')));
        }
    }

    /// The blob ids of every text `data/skarn.portal` has had, in the order of
    /// [`PORTAL_VERSIONS`]: what `git log --all --full-history --diff-merges=separate --raw
    /// --no-abbrev -- data/skarn.portal` lists, each once (a new text's is what `git hash-object`
    /// prints for the file). Kept apart from the texts so that a copy of one missing from them,
    /// which the portal would take for the user's own and never update, fails a test (5ca38a7's,
    /// which routes ScreenCast alone, was missing until the M6 review).
    const PORTAL_BLOBS: [&str; 5] = [
        "0726ae2bca70b6fc52247d3aa802d714903e38f9", // 5ca38a7
        "12370768711ea9a7e317d2a06b9757f0d2943b37", // 8aed92e
        "a20fd6bd8ec47460d0ad5476bfae4b1f99df8a71", // b19e7bc
        "f112bc9c9e6e75bd4c41c632f3a1a10086697cbf", // 598cba6, ae638c8
        "668af340e24b395f7f8e4904b547f3e71af431a2", // RemoteDesktop
    ];

    /// The same for `data/skarn-portals.conf`, in the order of [`CONFIG_VERSIONS`].
    const CONFIG_BLOBS: [&str; 6] = [
        "5d468f389d011069126e6e07be2a851cf721ebfc", // 598cba6
        "a46ec1645b4f49c53646687f487b9ddfb9d78f76", // 5ca38a7
        "80e62df243c48da1285d1195d8355952c873ce17", // 8aed92e
        "cd70e027ed32dc313e8534513d72012e6c0e4f3f", // b19e7bc
        "9d207dae16fb966bd879db7f27cd3b15140d80f8", // ae638c8
        "639e631f9154df5f0cd9d5389227eafbd889ed08", // RemoteDesktop
    ];

    /// Git's id of a blob holding `text`: the SHA-1 of `blob <length>\0<text>`. Written out here
    /// rather than taken from a crate, for one test.
    fn blob_id(text: &str) -> String {
        let mut message = format!("blob {}\0{text}", text.len()).into_bytes();
        let bits = (message.len() as u64) * 8;
        message.push(0x80);
        while message.len() % 64 != 56 {
            message.push(0);
        }
        message.extend_from_slice(&bits.to_be_bytes());
        let mut state: [u32; 5] = [0x6745_2301, 0xefcd_ab89, 0x98ba_dcfe, 0x1032_5476, 0xc3d2_e1f0];
        for block in message.chunks(64) {
            let mut words = [0u32; 80];
            for (word, bytes) in words.iter_mut().zip(block.chunks(4)) {
                *word = u32::from_be_bytes(bytes.try_into().unwrap());
            }
            for index in 16..80 {
                words[index] =
                    (words[index - 3] ^ words[index - 8] ^ words[index - 14] ^ words[index - 16]).rotate_left(1);
            }
            let [mut a, mut b, mut c, mut d, mut e] = state;
            for (index, word) in words.into_iter().enumerate() {
                let (f, k) = match index {
                    0..20 => ((b & c) | (!b & d), 0x5a82_7999),
                    20..40 => (b ^ c ^ d, 0x6ed9_eba1),
                    40..60 => ((b & c) | (b & d) | (c & d), 0x8f1b_bcdc),
                    _ => (b ^ c ^ d, 0xca62_c1d6),
                };
                let next = a
                    .rotate_left(5)
                    .wrapping_add(f)
                    .wrapping_add(e)
                    .wrapping_add(k)
                    .wrapping_add(word);
                (e, d, c, b, a) = (d, c, b.rotate_left(30), a, next);
            }
            for (sum, value) in state.iter_mut().zip([a, b, c, d, e]) {
                *sum = sum.wrapping_add(value);
            }
        }
        state.iter().map(|word| format!("{word:08x}")).collect()
    }

    /// The versions are every text git has known for the files, not only the first and the
    /// last: a text missing in between is a copy the portal would leave stale.
    #[test]
    fn the_versions_are_every_text_data_has_had() {
        assert_eq!(blob_id(""), "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391");
        for (file, blobs) in [(File::Portal, &PORTAL_BLOBS[..]), (File::Config, &CONFIG_BLOBS[..])] {
            let listed: Vec<String> = file.versions().iter().map(|text| blob_id(text)).collect();
            assert_eq!(
                listed,
                blobs,
                "the versions of data/{} are not the texts git has known for it: when the file \
                 changes, add its new text at the end of the versions and its blob id at the end of \
                 the blobs",
                file.name()
            );
        }
    }
}
