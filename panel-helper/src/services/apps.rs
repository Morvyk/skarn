//! The applications catalogue and the launcher's favourites (01 §6.3.1, §7.3.2).
//!
//! **The catalogue.** The desktop entries of `$XDG_DATA_HOME/applications`, then of each
//! `$XDG_DATA_DIRS/*/applications` (the first file of an id wins, so a user's copy with
//! `Hidden=true` hides the system's), read on the blocking pool with the helper's own parser
//! ([`super::desktop`]), localised for `LC_MESSAGES`. Entries with `NoDisplay` or `Hidden`, shown
//! only in other desktops (`OnlyShowIn`/`NotShowIn` against `XDG_CURRENT_DESKTOP`), or whose
//! `TryExec` is not an executable in `PATH`, are left out; so is an entry whose `Exec` cannot be
//! unquoted, logged once. What Skarn gets is ready to launch: the argv with the field codes
//! expanded for no files (contract A7: Skarn spawns it, with its token), or the D-Bus name to
//! activate. The directories are watched with inotify; a change rescans after
//! [`RESCAN_DELAY`] of quiet, and only the entries that changed are sent again.
//!
//! **Favourites** are an ordered list of desktop ids in `favourites.json` (or `[panel.launcher]
//! favourites_file`, contract A17), ids of uninstalled apps kept; a change is written through a
//! debounced writer and published whole. The one-time import of the Quickshell port's favourites
//! is DEL.3's, not this service's (A17).
//!
//! **D-Bus activation** (`Req::DbusActivate`): `org.freedesktop.Application.Activate` or
//! `ActivateAction` on the entry's bus name, with the token Skarn minted as `activation-token`
//! and `desktop-startup-id` in the platform data. A failure answers `Failed` and Skarn falls back
//! to the entry's `Exec`.
//!
//! **Absolute `Icon=` paths** are app-supplied files: only the images pipeline (HLP.13) may decode
//! them, so until it exists such an entry has no icon rather than a path Skarn would load itself
//! (contract A8).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsString;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;
use inotify::{EventMask, Inotify, WatchDescriptor, WatchMask};
use skarn_panel_proto::Validate;
use skarn_panel_proto::common::bounds;
use skarn_panel_proto::panel::{
    Answer, App, AppAction, AppId, Domain, Failure, Favourites, IconRef, Launch, MainCategories, Object, ObjectRef,
    Req, Service, ServiceState,
};
use tokio::time::Instant;
use zbus::zvariant::Value;

use super::desktop::{self, DesktopFile, Expansion, Locale};
use super::{Request, ServiceCx, ServiceSpec};
use crate::persist::{self, Debounced};

/// How long the directories must be quiet after a change before they are scanned again: a package
/// update writes many files.
pub const RESCAN_DELAY: Duration = Duration::from_secs(2);

/// How long an activation may take. Under Skarn's 10 s deadline for `DbusActivate` (01 §5.3), so
/// that a hung application is answered `Failed` rather than timed out, and Skarn's fallback runs
/// either way.
pub const ACTIVATE_PATIENCE: Duration = Duration::from_secs(9);

/// Desktop files larger than this are not read: a desktop entry is a few kilobytes.
pub const MAX_FILE_BYTES: u64 = 1 << 20;

/// How deep beneath an `applications` directory entries are looked for (`kde4/…` is one level).
pub const MAX_DEPTH: usize = 8;

/// How many directories are watched at most.
pub const MAX_WATCHES: usize = 512;

/// The D-Bus interface activatable applications implement.
const APPLICATION_INTERFACE: &str = "org.freedesktop.Application";

// ---------------------------------------------------------------------------------------------
// The environment the catalogue depends on
// ---------------------------------------------------------------------------------------------

/// What the catalogue reads from the environment, read once at start (the helper's environment is
/// Skarn's): tests make their own.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppsEnv {
    /// The `applications` directories, most important first.
    pub dirs: Vec<PathBuf>,
    /// `XDG_CURRENT_DESKTOP`, split at `:`.
    pub desktops: Vec<String>,
    /// The `LC_MESSAGES` locale; `None` for `C`.
    pub locale: Option<Locale>,
    /// `PATH`, for `TryExec`.
    pub path: Vec<PathBuf>,
    /// How long the directories must be quiet before a rescan.
    pub rescan_delay: Duration,
}

impl AppsEnv {
    /// The environment of this process.
    pub fn from_env() -> AppsEnv {
        AppsEnv::from_vars(|name| std::env::var_os(name))
    }

    /// The environment `var` names: `$XDG_DATA_HOME` (else `~/.local/share`) and
    /// `$XDG_DATA_DIRS` (else `/usr/local/share:/usr/share`), relative entries ignored as the base
    /// directory specification says.
    pub fn from_vars(var: impl Fn(&str) -> Option<OsString>) -> AppsEnv {
        let text = |name: &str| var(name).and_then(|value| value.into_string().ok());
        let absolute = |dir: PathBuf| dir.is_absolute().then_some(dir);
        let data_home = var("XDG_DATA_HOME").map(PathBuf::from).and_then(absolute).or_else(|| {
            var("HOME")
                .map(PathBuf::from)
                .and_then(absolute)
                .map(|home| home.join(".local/share"))
        });
        let data_dirs = text("XDG_DATA_DIRS")
            .filter(|dirs| !dirs.trim().is_empty())
            .unwrap_or_else(|| "/usr/local/share:/usr/share".to_owned());
        let mut dirs: Vec<PathBuf> = Vec::new();
        for dir in data_home
            .into_iter()
            .chain(data_dirs.split(':').map(PathBuf::from).filter(|dir| dir.is_absolute()))
        {
            let dir = dir.join("applications");
            if !dirs.contains(&dir) {
                dirs.push(dir);
            }
        }
        AppsEnv {
            dirs,
            desktops: text("XDG_CURRENT_DESKTOP")
                .map(|desktops| {
                    desktops
                        .split(':')
                        .filter(|desktop| !desktop.is_empty())
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default(),
            locale: Locale::from_vars(|name| text(name)),
            path: var("PATH")
                .map(|path| std::env::split_paths(&path).filter(|dir| dir.is_absolute()).collect())
                .unwrap_or_default(),
            rescan_delay: RESCAN_DELAY,
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Scanning
// ---------------------------------------------------------------------------------------------

/// What a scan found.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Scan {
    /// The entries shown, by id.
    pub apps: BTreeMap<AppId, App>,
    /// Entries left out for an error (not for a filter), with why: logged once each.
    pub dropped: Vec<(PathBuf, String)>,
    /// The directories to watch: every `applications` directory and its subdirectories.
    pub dirs: Vec<PathBuf>,
    /// The existing parents of `applications` directories that do not exist yet, to see them
    /// appear.
    pub parents: Vec<PathBuf>,
}

/// Why an entry is not in the catalogue.
#[derive(Debug, PartialEq, Eq)]
enum Skipped {
    /// Filtered out on purpose (`NoDisplay`, `Hidden`, another desktop's, `TryExec`, not an
    /// application): nothing to log.
    Filtered,
    /// Broken: logged once.
    Broken(String),
}

/// Scans `env`'s directories (blocking: run it on the blocking pool).
pub fn scan(env: &AppsEnv) -> Scan {
    let mut out = Scan::default();
    let mut files: Vec<(AppId, PathBuf)> = Vec::new();
    let mut seen: HashSet<AppId> = HashSet::new();
    for dir in &env.dirs {
        if !dir.is_dir() {
            if let Some(parent) = dir.parent().filter(|parent| parent.is_dir()) {
                out.parents.push(parent.to_owned());
            }
            continue;
        }
        let mut found = Vec::new();
        walk(dir, "", 0, &mut found, &mut out.dirs);
        for (id, path) in found {
            if seen.insert(id.clone()) {
                files.push((id, path));
            }
        }
    }
    for (id, path) in files {
        if out.apps.len() >= bounds::APPS {
            tracing::warn!("more than {} applications; the rest are left out", bounds::APPS);
            break;
        }
        match read_entry(&id, &path, env) {
            Ok(app) => {
                out.apps.insert(id, app);
            }
            Err(Skipped::Filtered) => {}
            Err(Skipped::Broken(why)) => out.dropped.push((path, why)),
        }
    }
    out
}

/// Collects the desktop files beneath `dir` with their ids (the path below the `applications`
/// directory, `/` turned into `-`, without `.desktop`), in name order, and the directories.
fn walk(dir: &Path, prefix: &str, depth: usize, files: &mut Vec<(AppId, PathBuf)>, dirs: &mut Vec<PathBuf>) {
    dirs.push(dir.to_owned());
    let Ok(read) = std::fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<_> = read.filter_map(Result::ok).collect();
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if name.starts_with('.') {
            continue;
        }
        let path = entry.path();
        // Follows symbolic links, as the specification's lookups do.
        let Ok(meta) = std::fs::metadata(&path) else {
            continue;
        };
        if meta.is_dir() {
            if depth + 1 < MAX_DEPTH {
                walk(&path, &format!("{prefix}{name}-"), depth + 1, files, dirs);
            }
        } else if let Some(stem) = name.strip_suffix(".desktop").filter(|stem| !stem.is_empty()) {
            if meta.is_file() {
                files.push((AppId(format!("{prefix}{stem}")), path));
            }
        }
    }
}

/// Reads one desktop file into what Skarn gets.
fn read_entry(id: &AppId, path: &Path, env: &AppsEnv) -> Result<App, Skipped> {
    let meta = std::fs::metadata(path).map_err(|err| Skipped::Broken(err.to_string()))?;
    if meta.len() > MAX_FILE_BYTES {
        return Err(Skipped::Broken(format!("larger than {MAX_FILE_BYTES} bytes")));
    }
    let bytes = std::fs::read(path).map_err(|err| Skipped::Broken(err.to_string()))?;
    let text = String::from_utf8(bytes).map_err(|_| Skipped::Broken("not UTF-8".into()))?;
    let file = DesktopFile::parse(&text).map_err(|err| Skipped::Broken(err.to_string()))?;
    let path_text = path
        .to_str()
        .filter(|text| text.len() <= bounds::PATH)
        .ok_or_else(|| Skipped::Broken("a path that is not UTF-8 or too long".into()))?;
    entry_to_app(id, path_text, &file, env)
}

/// Whether an entry is to be shown in this desktop (the filters of 01 §6.3.1).
fn shown(main: &desktop::Group, env: &AppsEnv) -> bool {
    if main.string("Type").as_deref() != Some("Application") || main.boolean("NoDisplay") || main.boolean("Hidden") {
        return false;
    }
    let ours = |list: Vec<String>| list.iter().any(|desktop| env.desktops.contains(desktop));
    let only = main.list("OnlyShowIn");
    if !only.is_empty() && !ours(only) {
        return false;
    }
    if ours(main.list("NotShowIn")) {
        return false;
    }
    match main.string("TryExec").filter(|try_exec| !try_exec.is_empty()) {
        Some(program) => executable_in(&program, &env.path),
        None => true,
    }
}

/// Whether `program` is an executable file: as it is when it has a `/`, else in a `PATH`
/// directory.
fn executable_in(program: &str, path: &[PathBuf]) -> bool {
    let executable = |file: &Path| {
        std::fs::metadata(file).is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
    };
    if program.contains('/') {
        return Path::new(program).is_absolute() && executable(Path::new(program));
    }
    path.iter().any(|dir| executable(&dir.join(program)))
}

/// Cuts `text` to at most `max` bytes, on a character boundary.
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

/// The icon Skarn draws: a theme name; nothing for an absolute path until HLP.13 decodes such
/// files in the helper (contract A8).
fn icon_ref(icon: Option<&str>) -> IconRef {
    match icon.map(str::trim) {
        Some(icon) if !icon.is_empty() && !icon.starts_with('/') && icon.len() <= bounds::STRING => {
            IconRef::Name(icon.to_owned())
        }
        _ => IconRef::None,
    }
}

/// The freedesktop main categories an entry lists.
fn categories(list: &[String]) -> MainCategories {
    list.iter().fold(MainCategories::empty(), |set, category| {
        set | match category.as_str() {
            "AudioVideo" | "Audio" | "Video" => MainCategories::AUDIO_VIDEO,
            "Development" => MainCategories::DEVELOPMENT,
            "Education" => MainCategories::EDUCATION,
            "Game" => MainCategories::GAME,
            "Graphics" => MainCategories::GRAPHICS,
            "Network" => MainCategories::NETWORK,
            "Office" => MainCategories::OFFICE,
            "Science" => MainCategories::SCIENCE,
            "Settings" => MainCategories::SETTINGS,
            "System" => MainCategories::SYSTEM,
            "Utility" => MainCategories::UTILITY,
            _ => MainCategories::empty(),
        }
    })
}

/// An argv within the wire's bounds, or why not: a cut argv would run something else.
fn bounded_argv(argv: Vec<String>) -> Result<Vec<String>, String> {
    if argv.len() > bounds::ARGV {
        return Err(format!("Exec has more than {} arguments", bounds::ARGV));
    }
    if argv.iter().any(|arg| arg.len() > bounds::ARG) {
        return Err(format!("an Exec argument is longer than {} bytes", bounds::ARG));
    }
    Ok(argv)
}

/// Whether `id` can be a D-Bus name (the specification requires that of `DBusActivatable`
/// entries).
fn bus_name(id: &AppId) -> Option<String> {
    zbus::names::WellKnownName::try_from(id.0.as_str())
        .ok()
        .map(|_| id.0.clone())
}

/// The object path an activatable application serves: its bus name with `.` as `/` and `-` as
/// `_`.
pub fn object_path(bus_name: &str) -> String {
    format!("/{}", bus_name.replace('.', "/").replace('-', "_"))
}

fn entry_to_app(id: &AppId, path: &str, file: &DesktopFile, env: &AppsEnv) -> Result<App, Skipped> {
    let main = file.main();
    if !shown(main, env) {
        return Err(Skipped::Filtered);
    }
    let locale = env.locale.as_ref();
    let name = main
        .locale_string("Name", locale)
        .filter(|name| !name.trim().is_empty())
        .ok_or_else(|| Skipped::Broken("no Name".into()))?;
    let icon = main.string("Icon");
    let expand = |exec: &str, icon: Option<&str>| {
        desktop::expand_exec(
            exec,
            &Expansion {
                icon,
                name: &name,
                path,
            },
        )
        .map_err(|err| Skipped::Broken(format!("Exec: {err}")))
        .and_then(|argv| bounded_argv(argv).map_err(Skipped::Broken))
    };
    let exec = main
        .string("Exec")
        .filter(|exec| !exec.trim().is_empty())
        .map(|exec| expand(&exec, icon.as_deref()))
        .transpose()?;
    let dbus = main.boolean("DBusActivatable").then(|| bus_name(id)).flatten();
    let launch = match (&dbus, exec) {
        (Some(bus_name), fallback) => Launch::Dbus {
            bus_name: bus_name.clone(),
            fallback,
        },
        (None, Some(argv)) => Launch::Exec {
            argv,
            cwd: main
                .string("Path")
                .filter(|cwd| !cwd.is_empty())
                .map(|cwd| {
                    if cwd.len() > bounds::PATH {
                        Err(Skipped::Broken("Path is too long".into()))
                    } else {
                        Ok(cwd)
                    }
                })
                .transpose()?,
            terminal: main.boolean("Terminal"),
        },
        (None, None) => return Err(Skipped::Broken("no Exec".into())),
    };

    let mut actions = Vec::new();
    for action_id in main.list("Actions") {
        if actions.len() >= bounds::APP_ACTIONS || action_id.len() > bounds::STRING {
            break;
        }
        let Some(group) = file.action(&action_id) else {
            continue;
        };
        let Some(action_name) = group
            .locale_string("Name", locale)
            .filter(|name| !name.trim().is_empty())
        else {
            continue;
        };
        let action_icon = group.string("Icon").filter(|icon| !icon.is_empty());
        let action_exec = match group.string("Exec").filter(|exec| !exec.trim().is_empty()) {
            // A broken action is left out; the entry stays.
            Some(exec) => match expand(&exec, action_icon.as_deref().or(icon.as_deref())) {
                Ok(argv) => Some(argv),
                Err(_) => continue,
            },
            None => None,
        };
        let launch = match (&dbus, action_exec) {
            (Some(bus_name), fallback) => Launch::Dbus {
                bus_name: bus_name.clone(),
                fallback,
            },
            (None, Some(argv)) => Launch::Exec {
                argv,
                cwd: match &launch {
                    Launch::Exec { cwd, .. } => cwd.clone(),
                    Launch::Dbus { .. } => None,
                },
                terminal: main.boolean("Terminal"),
            },
            (None, None) => continue,
        };
        actions.push(AppAction {
            id: action_id,
            name: clip(action_name, bounds::APP_NAME),
            icon: icon_ref(action_icon.as_deref()),
            launch,
        });
    }

    let app = App {
        id: id.clone(),
        name: clip(name, bounds::APP_NAME),
        generic_name: clip(
            main.locale_string("GenericName", locale).unwrap_or_default(),
            bounds::APP_NAME,
        ),
        comment: clip(
            main.locale_string("Comment", locale).unwrap_or_default(),
            bounds::APP_COMMENT,
        ),
        keywords: main
            .locale_list("Keywords", locale)
            .into_iter()
            .take(bounds::APP_KEYWORDS)
            .map(|keyword| clip(keyword, bounds::APP_KEYWORD))
            .collect(),
        icon: icon_ref(icon.as_deref()),
        categories: categories(&main.list("Categories")),
        startup_wm_class: main
            .string("StartupWMClass")
            .filter(|class| !class.is_empty())
            .map(|class| clip(class, bounds::STRING)),
        launch,
        actions,
        path: path.to_owned(),
    };
    // The last guard: what goes out never breaks a bound Skarn checks (01 §5.7).
    app.validate()
        .map_err(|err| Skipped::Broken(format!("out of bounds: {err}")))?;
    Ok(app)
}

// ---------------------------------------------------------------------------------------------
// Favourites
// ---------------------------------------------------------------------------------------------

/// Reads the favourites file (blocking): ids in order, duplicates and impossible ids dropped. A
/// corrupt file is set aside and the list starts empty ([`persist::load_json`]).
pub fn load_favourites(path: &Path) -> Vec<AppId> {
    let ids: Vec<AppId> = persist::load_json(path).ok().unwrap_or_default();
    let mut seen = HashSet::new();
    ids.into_iter()
        .filter(|id| !id.0.is_empty() && id.validate().is_ok())
        .filter(|id| seen.insert(id.clone()))
        .take(bounds::APPS)
        .collect()
}

/// The favourites and their file.
struct FavouritesFile {
    path: PathBuf,
    ids: Vec<AppId>,
    writer: Debounced<Vec<AppId>>,
}

impl FavouritesFile {
    async fn open(path: PathBuf, cx: &ServiceCx) -> FavouritesFile {
        let read = path.clone();
        let ids = tokio::task::spawn_blocking(move || load_favourites(&read))
            .await
            .unwrap_or_default();
        FavouritesFile {
            writer: Debounced::new(path.clone(), &cx.persist),
            path,
            ids,
        }
    }

    fn object(&self) -> Object {
        Object::Favourites(Favourites { ids: self.ids.clone() })
    }

    /// Adds `app` at the end or removes it; whether anything changed.
    fn set(&mut self, app: AppId, favourite: bool) -> Result<bool, Failure> {
        let present = self.ids.contains(&app);
        match (favourite, present) {
            (true, false) => {
                if self.ids.len() >= bounds::APPS {
                    return Err(Failure::Invalid(format!("more than {} favourites", bounds::APPS)));
                }
                self.ids.push(app);
            }
            (false, true) => self.ids.retain(|id| *id != app),
            _ => return Ok(false),
        }
        self.writer.set(self.ids.clone());
        Ok(true)
    }
}

// ---------------------------------------------------------------------------------------------
// Watching
// ---------------------------------------------------------------------------------------------

/// inotify on the directories of the last scan.
struct Watcher {
    stream: inotify::EventStream<Vec<u8>>,
    /// Watches on the parents of `applications` directories that do not exist yet: only their
    /// `applications` entry matters.
    parents: Vec<WatchDescriptor>,
}

impl Watcher {
    fn new(scan: &Scan) -> std::io::Result<Watcher> {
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
        let mut count = 0;
        for dir in scan.dirs.iter().take(MAX_WATCHES) {
            if watches.add(dir, mask).is_ok() {
                count += 1;
            }
        }
        let mut parents = Vec::new();
        for parent in &scan.parents {
            if let Ok(wd) = watches.add(parent, WatchMask::CREATE | WatchMask::MOVED_TO | WatchMask::ONLYDIR) {
                parents.push(wd);
            }
        }
        tracing::debug!("watching {count} application directories and {} parents", parents.len());
        Ok(Watcher {
            stream: inotify.into_event_stream(vec![0; 16 * 1024])?,
            parents,
        })
    }

    /// Waits for a change that matters; `false` once the watch has failed for good.
    async fn changed(&mut self) -> bool {
        loop {
            match self.stream.next().await {
                Some(Ok(event)) => {
                    if self.parents.contains(&event.wd)
                        && !event.mask.contains(EventMask::Q_OVERFLOW)
                        && event.name.as_deref() != Some("applications".as_ref())
                    {
                        continue;
                    }
                    return true;
                }
                Some(Err(err)) => {
                    tracing::warn!("the applications watch failed: {err}; no more rescans");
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

/// The service, reading its environment from the process's.
pub fn spec() -> ServiceSpec {
    spec_with(AppsEnv::from_env())
}

/// The service with the environment `env` (the tests').
pub fn spec_with(env: AppsEnv) -> ServiceSpec {
    let env = Arc::new(env);
    ServiceSpec::new(Service::Apps, Some(Domain::Apps), move |cx| run(cx, env.clone()))
}

async fn rescan(env: &Arc<AppsEnv>) -> Scan {
    let env = env.clone();
    tokio::task::spawn_blocking(move || scan(&env))
        .await
        .unwrap_or_else(|err| {
            tracing::warn!("the applications scan failed: {err}");
            Scan::default()
        })
}

async fn run(cx: ServiceCx, env: Arc<AppsEnv>) {
    cx.status(ServiceState::Starting);
    let mut config = cx.config.clone();
    let favourites_path = config.borrow_and_update().favourites_file.clone();
    let mut favourites = FavouritesFile::open(favourites_path, &cx).await;
    cx.publish.snapshot(Domain::Favourites, [favourites.object()]);

    let mut logged: HashSet<PathBuf> = HashSet::new();
    let first = rescan(&env).await;
    log_dropped(&first, &mut logged);
    tracing::info!("{} applications", first.apps.len());
    cx.publish
        .snapshot(Domain::Apps, first.apps.values().cloned().map(Object::App));
    let mut apps = first.apps.clone();
    let mut watcher = watch(&first);
    drop(first);
    cx.status(ServiceState::Ready);

    let mut rescan_at: Option<Instant> = None;
    let mut launched: u64 = 0;
    loop {
        tokio::select! {
            request = cx.next_request() => {
                let Some(request) = request else { return };
                handle(request, &cx, &apps, &mut favourites, &mut launched);
            }
            changed = async { watcher.as_mut().unwrap().changed().await }, if watcher.is_some() => {
                if changed {
                    rescan_at = Some(Instant::now() + env.rescan_delay);
                } else {
                    watcher = None;
                }
            }
            () = async { tokio::time::sleep_until(rescan_at.unwrap()).await }, if rescan_at.is_some() => {
                rescan_at = None;
                let scan = rescan(&env).await;
                log_dropped(&scan, &mut logged);
                publish_changes(&cx, &apps, &scan.apps);
                watcher = watch(&scan);
                apps = scan.apps;
            }
            changed = config.changed() => {
                if changed.is_err() {
                    return;
                }
                let path = config.borrow_and_update().favourites_file.clone();
                if path != favourites.path {
                    tracing::info!("favourites now in {}", path.display());
                    favourites = FavouritesFile::open(path, &cx).await;
                    cx.publish.upsert(favourites.object());
                }
            }
        }
    }
}

fn watch(scan: &Scan) -> Option<Watcher> {
    Watcher::new(scan)
        .map_err(|err| tracing::warn!("cannot watch the applications directories: {err}"))
        .ok()
}

fn log_dropped(scan: &Scan, logged: &mut HashSet<PathBuf>) {
    for (path, why) in &scan.dropped {
        if logged.insert(path.clone()) {
            tracing::info!("{} is left out: {why}", path.display());
        }
    }
}

/// Sends what changed between two catalogues: the entries that are new or differ, and the ones
/// that are gone.
fn publish_changes(cx: &ServiceCx, old: &BTreeMap<AppId, App>, new: &BTreeMap<AppId, App>) {
    let mut changes = 0;
    for (id, app) in new {
        if old.get(id) != Some(app) {
            cx.publish.upsert(Object::App(app.clone()));
            changes += 1;
        }
    }
    for id in old.keys().filter(|id| !new.contains_key(*id)) {
        cx.publish.remove(ObjectRef::App(id.clone()));
        changes += 1;
    }
    tracing::debug!("rescan: {} applications, {changes} changes", new.len());
}

fn handle(
    request: Request,
    cx: &ServiceCx,
    apps: &BTreeMap<AppId, App>,
    favourites: &mut FavouritesFile,
    launched: &mut u64,
) {
    let Request { body, reply } = request;
    match body {
        Req::SetFavourite { app, favourite } => {
            if app.0.is_empty() {
                reply.send(Err(Failure::Invalid("an empty app id".into())));
                return;
            }
            match favourites.set(app, favourite) {
                Ok(true) => {
                    cx.publish.upsert(favourites.object());
                    reply.send(Ok(Answer::Ok));
                }
                Ok(false) => reply.send(Ok(Answer::Ok)),
                Err(failure) => reply.send(Err(failure)),
            }
        }
        // The launcher's size and the pinned apps, written at once, read-modify-write as the
        // wallpaper's choice is, so the fields the other services keep in `prefs.json` stay as
        // they are on disk; then `Prefs` goes out whole.
        body @ (Req::SetLauncherSize { .. } | Req::SetPinned { .. }) => {
            let body_copy = body;
            let path = cx.dirs.state.join(super::prefs::FILE);
            let publish = cx.publish.clone();
            tokio::task::spawn_blocking(move || {
                let change = |prefs: &mut super::wallpapers::PrefsFile| match body_copy {
                    Req::SetLauncherSize { width, height } => prefs.launcher_size = Some([width, height]),
                    Req::SetPinned { apps } => prefs.pinned = apps.into_iter().map(|app| app.0).collect(),
                    _ => {}
                };
                match super::wallpapers::update_prefs(&path, change) {
                    Ok(prefs) => {
                        publish.snapshot(Domain::Prefs, [prefs.object()]);
                        reply.send(Ok(Answer::Ok));
                    }
                    Err(err) => {
                        tracing::warn!("cannot keep the preference in {}: {err}", path.display());
                        reply.send(Err(Failure::Failed(err.to_string())));
                    }
                }
            });
        }
        Req::Launched { app } => {
            // Reserved for ranking (01 §6.3.1): nothing is recorded in S2 but the count.
            *launched += 1;
            tracing::debug!(launched = *launched, "launched {}", app.0);
            reply.send(Ok(Answer::Ok));
        }
        Req::DbusActivate { app, action, token } => {
            let target = match activation_target(apps, &app, action.as_deref()) {
                Ok(target) => target,
                Err(failure) => {
                    reply.send(Err(failure));
                    return;
                }
            };
            let Some(bus) = cx.buses.session.clone() else {
                reply.send(Err(Failure::Unavailable(Service::SessionBus)));
                return;
            };
            // Answered from a task of its own: an application that takes its time to start holds
            // back nothing else.
            tokio::spawn(async move {
                let call = activate(&bus, &target, action.as_deref(), &token);
                let result = match tokio::time::timeout(ACTIVATE_PATIENCE, call).await {
                    Ok(Ok(())) => Ok(Answer::Ok),
                    Ok(Err(err)) => Err(Failure::Failed(clip(err, bounds::STRING))),
                    Err(_) => Err(Failure::Failed(format!(
                        "{target} did not answer within {} s",
                        ACTIVATE_PATIENCE.as_secs()
                    ))),
                };
                if let Err(failure) = &result {
                    tracing::info!("activating {target} failed: {failure:?}");
                }
                reply.send(result);
            });
        }
        other => {
            debug_assert!(false, "a request for another service: {other:?}");
            reply.send(Err(Failure::Invalid("not an apps request".into())));
        }
    }
}

/// The bus name to activate `app` (and its `action`) on.
fn activation_target(apps: &BTreeMap<AppId, App>, app: &AppId, action: Option<&str>) -> Result<String, Failure> {
    let entry = apps.get(app).ok_or(Failure::Gone)?;
    let Launch::Dbus { bus_name, .. } = &entry.launch else {
        return Err(Failure::Invalid(format!("{} is not D-Bus activatable", app.0)));
    };
    if let Some(action) = action {
        if !entry.actions.iter().any(|known| known.id == action) {
            return Err(Failure::Gone);
        }
    }
    Ok(bus_name.clone())
}

/// `Activate(platform_data)` or `ActivateAction(action, [], platform_data)` on `bus_name`, the
/// token in the platform data under both of its names.
async fn activate(bus: &zbus::Connection, bus_name: &str, action: Option<&str>, token: &str) -> Result<(), String> {
    let mut platform_data: HashMap<&str, Value<'_>> = HashMap::new();
    if !token.is_empty() {
        platform_data.insert("activation-token", Value::from(token));
        platform_data.insert("desktop-startup-id", Value::from(token));
    }
    let path = object_path(bus_name);
    let sent = match action {
        None => {
            bus.call_method(
                Some(bus_name),
                path.as_str(),
                Some(APPLICATION_INTERFACE),
                "Activate",
                &(platform_data,),
            )
            .await
        }
        Some(action) => {
            bus.call_method(
                Some(bus_name),
                path.as_str(),
                Some(APPLICATION_INTERFACE),
                "ActivateAction",
                &(action, Vec::<Value<'_>>::new(), platform_data),
            )
            .await
        }
    };
    sent.map(drop).map_err(|err| err.to_string())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::Mutex;
    use std::thread::JoinHandle;

    use skarn_panel_proto::BUILD_ID;
    use skarn_panel_proto::panel::{ImageSizes, PanelHelperConfig, ReqId, SkarnHello, ToHelper, ToSkarn, WatchSet};
    use skarn_panel_proto::testing::Peer;
    use skarn_testkit::PrivateBus;

    use super::*;
    use crate::{BusAddresses, Dirs, Environment, Exit, Seams, serve};

    fn write(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn executable(path: &Path) {
        write(path, "#!/bin/sh\n");
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// A temporary `XDG_DATA_HOME` and two `XDG_DATA_DIRS`, and a `PATH` with one program.
    struct Tree {
        dir: tempfile::TempDir,
    }

    impl Tree {
        fn new() -> Tree {
            let tree = Tree {
                dir: tempfile::tempdir().unwrap(),
            };
            executable(&tree.root().join("bin/present-tool"));
            tree
        }

        fn root(&self) -> &Path {
            self.dir.path()
        }

        fn home_apps(&self) -> PathBuf {
            self.root().join("home/applications")
        }

        fn system_apps(&self) -> PathBuf {
            self.root().join("usr/applications")
        }

        fn env(&self) -> AppsEnv {
            let root = self.root().to_owned();
            let vars = move |name: &str| -> Option<OsString> {
                let value = match name {
                    "XDG_DATA_HOME" => root.join("home").into_os_string(),
                    "XDG_DATA_DIRS" => {
                        let mut dirs = root.join("usr").into_os_string();
                        dirs.push(":relative/ignored:");
                        dirs.push(root.join("missing"));
                        dirs
                    }
                    "XDG_CURRENT_DESKTOP" => "skarn:KDE".into(),
                    "LC_MESSAGES" => "sv_SE.UTF-8".into(),
                    "PATH" => root.join("bin").into_os_string(),
                    _ => return None,
                };
                Some(value)
            };
            AppsEnv {
                rescan_delay: Duration::from_millis(100),
                ..AppsEnv::from_vars(vars)
            }
        }
    }

    const DOLPHIN: &str = "\
[Desktop Entry]
Type=Application
Name=Dolphin
Name[sv]=Dolphin filhanterare
GenericName=File Manager
Comment=Manage files
Keywords=files;folders;
Icon=system-file-manager
Exec=dolphin %u
Categories=Qt;KDE;System;FileManager;
StartupWMClass=dolphin
Actions=new-window;broken;
Path=/tmp

[Desktop Action new-window]
Name=New Window
Name[sv]=Nytt fönster
Icon=window-new
Exec=dolphin --new-window %i

[Desktop Action broken]
Name=Broken
Exec=dolphin \"unclosed
";

    /// The fixture tree: entries covering every filter, a user copy hiding a system entry, a
    /// subdirectory id, an activatable entry and broken ones.
    fn fixture(tree: &Tree) {
        let home = tree.home_apps();
        let usr = tree.system_apps();
        write(&usr.join("org.kde.dolphin.desktop"), DOLPHIN);
        write(
            &usr.join("hidden-by-user.desktop"),
            "[Desktop Entry]\nType=Application\nName=System copy\nExec=sys\n",
        );
        write(
            &home.join("hidden-by-user.desktop"),
            "[Desktop Entry]\nType=Application\nName=Gone\nExec=x\nHidden=true\n",
        );
        write(
            &usr.join("overridden.desktop"),
            "[Desktop Entry]\nType=Application\nName=System\nExec=system-one\n",
        );
        write(
            &home.join("overridden.desktop"),
            "[Desktop Entry]\nType=Application\nName=User\nExec=user-one\n",
        );
        write(
            &usr.join("kde4/konsole.desktop"),
            "[Desktop Entry]\nType=Application\nName=Konsole\nExec=konsole\nTerminal=true\nCategories=System;TerminalEmulator;\n",
        );
        write(
            &usr.join("nodisplay.desktop"),
            "[Desktop Entry]\nType=Application\nName=N\nExec=n\nNoDisplay=true\n",
        );
        write(
            &usr.join("gnome-only.desktop"),
            "[Desktop Entry]\nType=Application\nName=G\nExec=g\nOnlyShowIn=GNOME;\n",
        );
        write(
            &usr.join("kde-only.desktop"),
            "[Desktop Entry]\nType=Application\nName=K\nExec=k\nOnlyShowIn=KDE;\n",
        );
        write(
            &usr.join("not-in-skarn.desktop"),
            "[Desktop Entry]\nType=Application\nName=S\nExec=s\nNotShowIn=skarn;\n",
        );
        write(
            &usr.join("tryexec-missing.desktop"),
            "[Desktop Entry]\nType=Application\nName=T\nExec=t\nTryExec=absent-tool\n",
        );
        write(
            &usr.join("tryexec-present.desktop"),
            "[Desktop Entry]\nType=Application\nName=P\nExec=p\nTryExec=present-tool\n",
        );
        write(
            &usr.join("link.desktop"),
            "[Desktop Entry]\nType=Link\nName=L\nURL=https://example.org\n",
        );
        write(
            &usr.join("bad-quote.desktop"),
            "[Desktop Entry]\nType=Application\nName=B\nExec=app \"unclosed\n",
        );
        write(
            &usr.join("bad-code.desktop"),
            "[Desktop Entry]\nType=Application\nName=C\nExec=app %z\n",
        );
        write(
            &usr.join("no-exec.desktop"),
            "[Desktop Entry]\nType=Application\nName=E\n",
        );
        write(
            &usr.join("absolute-icon.desktop"),
            "[Desktop Entry]\nType=Application\nName=I\nExec=i %i\nIcon=/opt/i/icon.png\n",
        );
        write(
            &usr.join("org.skarn.Fixture.desktop"),
            "[Desktop Entry]\nType=Application\nName=Fixture\nExec=fixture --gapplication-service\nDBusActivatable=true\n\
             Actions=new-window;\n\n[Desktop Action new-window]\nName=New Window\nExec=fixture --new-window\n",
        );
        write(
            &usr.join("not-a-bus-name.desktop"),
            "[Desktop Entry]\nType=Application\nName=NB\nExec=nb\nDBusActivatable=true\n",
        );
        fs::write(usr.join("readme.txt"), "not an entry").unwrap();
    }

    fn id(id: &str) -> AppId {
        AppId(id.into())
    }

    #[test]
    fn the_environment_names_the_directories_in_order() {
        let env = AppsEnv::from_vars(|name| match name {
            "HOME" => Some("/home/u".into()),
            "PATH" => Some("/usr/bin:relative:/bin".into()),
            "XDG_CURRENT_DESKTOP" => Some("skarn".into()),
            "LANG" => Some("C.UTF-8".into()),
            _ => None,
        });
        assert_eq!(
            env.dirs,
            [
                PathBuf::from("/home/u/.local/share/applications"),
                "/usr/local/share/applications".into(),
                "/usr/share/applications".into()
            ]
        );
        assert_eq!(env.path, [PathBuf::from("/usr/bin"), "/bin".into()]);
        assert_eq!(env.desktops, ["skarn"]);
        assert_eq!(env.locale, None);
        assert_eq!(env.rescan_delay, RESCAN_DELAY);
    }

    /// 01 §14.2 HLP.2: a temporary `XDG_DATA_DIRS` tree, scanned into the catalogue Skarn gets.
    #[test]
    fn a_data_dirs_tree_scans_into_the_catalogue() {
        let tree = Tree::new();
        fixture(&tree);
        let env = tree.env();
        let scan = scan(&env);
        let ids: Vec<&str> = scan.apps.keys().map(|id| id.0.as_str()).collect();
        assert_eq!(
            ids,
            [
                "absolute-icon",
                "kde-only",
                "kde4-konsole",
                "org.kde.dolphin",
                "org.skarn.Fixture",
                "not-a-bus-name",
                "overridden",
                "tryexec-present",
            ]
            .iter()
            .copied()
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>()
        );

        let dolphin = &scan.apps[&id("org.kde.dolphin")];
        let path = tree.system_apps().join("org.kde.dolphin.desktop");
        assert_eq!(
            *dolphin,
            App {
                id: id("org.kde.dolphin"),
                name: "Dolphin filhanterare".into(),
                generic_name: "File Manager".into(),
                comment: "Manage files".into(),
                keywords: vec!["files".into(), "folders".into()],
                icon: IconRef::Name("system-file-manager".into()),
                categories: MainCategories::SYSTEM,
                startup_wm_class: Some("dolphin".into()),
                launch: Launch::Exec {
                    argv: vec!["dolphin".into()],
                    cwd: Some("/tmp".into()),
                    terminal: false,
                },
                actions: vec![AppAction {
                    id: "new-window".into(),
                    name: "Nytt fönster".into(),
                    icon: IconRef::Name("window-new".into()),
                    launch: Launch::Exec {
                        argv: vec![
                            "dolphin".into(),
                            "--new-window".into(),
                            "--icon".into(),
                            "window-new".into()
                        ],
                        cwd: Some("/tmp".into()),
                        terminal: false,
                    },
                }],
                path: path.to_str().unwrap().into(),
            }
        );
        assert_eq!(scan.apps[&id("overridden")].name, "User", "the user's copy wins");
        let konsole = &scan.apps[&id("kde4-konsole")];
        assert!(matches!(konsole.launch, Launch::Exec { terminal: true, .. }));
        assert_eq!(konsole.categories, MainCategories::SYSTEM);
        assert_eq!(scan.apps[&id("absolute-icon")].icon, IconRef::None);
        assert_eq!(
            scan.apps[&id("absolute-icon")].launch,
            Launch::Exec {
                argv: vec!["i".into(), "--icon".into(), "/opt/i/icon.png".into()],
                cwd: None,
                terminal: false
            }
        );
        assert_eq!(
            scan.apps[&id("org.skarn.Fixture")].launch,
            Launch::Dbus {
                bus_name: "org.skarn.Fixture".into(),
                fallback: Some(vec!["fixture".into(), "--gapplication-service".into()]),
            }
        );
        assert_eq!(
            scan.apps[&id("org.skarn.Fixture")].actions[0].launch,
            Launch::Dbus {
                bus_name: "org.skarn.Fixture".into(),
                fallback: Some(vec!["fixture".into(), "--new-window".into()]),
            }
        );
        assert!(
            matches!(scan.apps[&id("not-a-bus-name")].launch, Launch::Exec { .. }),
            "an id that is no bus name launches its Exec"
        );

        let mut dropped: Vec<String> = scan
            .dropped
            .iter()
            .map(|(path, _)| path.file_name().unwrap().to_str().unwrap().to_owned())
            .collect();
        dropped.sort();
        assert_eq!(dropped, ["bad-code.desktop", "bad-quote.desktop", "no-exec.desktop"]);
        assert!(scan.dirs.contains(&tree.system_apps().join("kde4")));
        assert_eq!(
            scan.parents,
            Vec::<PathBuf>::new(),
            "the missing data dir has no parent here"
        );
        for app in scan.apps.values() {
            app.validate().unwrap();
        }
    }

    #[test]
    fn long_values_are_clipped_and_long_argvs_dropped() {
        let tree = Tree::new();
        let usr = tree.system_apps();
        let long_name = "é".repeat(300);
        write(
            &usr.join("long.desktop"),
            &format!("[Desktop Entry]\nType=Application\nName={long_name}\nExec=app\n"),
        );
        let args = vec!["a"; 70].join(" ");
        write(
            &usr.join("many-args.desktop"),
            &format!("[Desktop Entry]\nType=Application\nName=M\nExec=app {args}\n"),
        );
        let scan = scan(&tree.env());
        let long = &scan.apps[&id("long")];
        assert!(long.name.len() <= bounds::APP_NAME && long.name.chars().all(|c| c == 'é'));
        assert!(!scan.apps.contains_key(&id("many-args")));
        assert_eq!(scan.dropped.len(), 1);
    }

    #[test]
    fn object_paths_follow_the_bus_name() {
        assert_eq!(object_path("org.kde.dolphin"), "/org/kde/dolphin");
        assert_eq!(object_path("org.gnome.Nautilus-Preview"), "/org/gnome/Nautilus_Preview");
    }

    #[test]
    fn favourites_load_in_order_without_duplicates() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("favourites.json");
        assert_eq!(load_favourites(&path), Vec::<AppId>::new());
        fs::write(
            &path,
            r#"["org.kde.dolphin","firefox","","org.kde.dolphin","gone.app"]"#,
        )
        .unwrap();
        assert_eq!(
            load_favourites(&path),
            [id("org.kde.dolphin"), id("firefox"), id("gone.app")]
        );
        fs::write(&path, "{broken").unwrap();
        assert_eq!(load_favourites(&path), Vec::<AppId>::new());
        assert!(!path.exists(), "the corrupt file was set aside");
    }

    // -----------------------------------------------------------------------------------------
    // The service against a fake Skarn
    // -----------------------------------------------------------------------------------------

    /// The helper's core serving only this service, on a thread of its own.
    struct Helper {
        peer: Peer,
        thread: Option<JoinHandle<Exit>>,
    }

    fn helper_config(favourites: &Path) -> PanelHelperConfig {
        PanelHelperConfig {
            favourites_file: favourites.to_owned(),
            calculator: Default::default(),
            currency_rates: false,
            weather: None,
            notifications: None,
            clipboard: None,
            wallpaper_folder: favourites.with_file_name("wallpapers"),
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

    impl Helper {
        fn start(tree: &Tree, session: Option<&str>) -> Helper {
            let (peer, theirs) = Peer::pair().unwrap();
            let root = tree.root().join("state");
            let env = Environment {
                seams: Seams::default().into(),
                dirs: Dirs {
                    state_root: root.join("skarn"),
                    state: root.join("skarn/panel"),
                    cache_root: root.join("cache/skarn"),
                    cache: root.join("cache/skarn/panel"),
                    thumbnails: root.join("cache/thumbnails"),
                    qalculate: root.join("qalculate"),
                }
                .into(),
                buses: BusAddresses {
                    session: session.map(str::to_owned),
                    system: None,
                },
            };
            let hello = SkarnHello {
                build: BUILD_ID,
                skarn_pid: std::process::id(),
                config: helper_config(&tree.root().join("state/favourites.json")),
                sizes: ImageSizes::default(),
                held_images: Vec::new(),
                locked: false,
                watch: WatchSet::empty(),
            };
            let specs = vec![spec_with(tree.env())];
            let thread = std::thread::spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                runtime.block_on(serve(theirs, hello, env, specs, std::future::pending()))
            });
            let mut helper = Helper {
                peer,
                thread: Some(thread),
            };
            assert!(matches!(helper.recv(), ToSkarn::Hello(_)));
            helper
        }

        fn recv(&mut self) -> ToSkarn {
            self.peer.recv::<ToSkarn>().expect("a message from the helper").0
        }

        /// Messages until `until` matches one, which is returned last.
        fn until(&mut self, what: &str, mut until: impl FnMut(&ToSkarn) -> bool) -> Vec<ToSkarn> {
            let mut seen = Vec::new();
            for _ in 0..10_000 {
                let msg = self.recv();
                let stop = until(&msg);
                seen.push(msg);
                if stop {
                    return seen;
                }
            }
            panic!("never saw {what}: {seen:?}");
        }

        fn request(&mut self, req: u32, body: Req) -> Result<Answer, Failure> {
            self.peer
                .send(&ToHelper::Request { req: ReqId(req), body }, Vec::new())
                .unwrap();
            let seen = self.until(
                "the reply",
                |msg| matches!(msg, ToSkarn::Reply { req: r, .. } if *r == ReqId(req)),
            );
            let Some(ToSkarn::Reply { result, .. }) = seen.into_iter().last() else {
                unreachable!()
            };
            result
        }

        fn shutdown(mut self) {
            self.peer.send(&ToHelper::Shutdown, Vec::new()).unwrap();
            assert_eq!(self.thread.take().unwrap().join().unwrap(), Exit::Normal);
        }
    }

    fn favourites_of(messages: &[ToSkarn]) -> Option<Vec<AppId>> {
        messages.iter().rev().find_map(|msg| match msg {
            ToSkarn::Upsert(Object::Favourites(favourites)) => Some(favourites.ids.clone()),
            _ => None,
        })
    }

    /// The startup: favourites and the catalogue as snapshots, and `Ready`, up to the `Done` of
    /// the batch that says `Ready` (a batch's states come before its objects).
    fn startup(helper: &mut Helper) -> Vec<ToSkarn> {
        let mut ready = false;
        helper.until("Apps: Ready", |msg| {
            ready |= matches!(
                msg,
                ToSkarn::Status {
                    service: Service::Apps,
                    state: ServiceState::Ready
                }
            );
            ready && matches!(msg, ToSkarn::Done { .. })
        })
    }

    /// 01 §14.2 HLP.2: favourites persist, in the order they were added, across a restart.
    #[test]
    fn favourites_persist_across_a_restart() {
        let tree = Tree::new();
        fixture(&tree);
        let mut helper = Helper::start(&tree, None);
        let first = startup(&mut helper);
        assert!(first.contains(&ToSkarn::Snapshot {
            domain: Domain::Favourites
        }));
        assert_eq!(favourites_of(&first), Some(vec![]));
        assert!(first.contains(&ToSkarn::Snapshot { domain: Domain::Apps }));
        assert!(
            first
                .iter()
                .any(|msg| matches!(msg, ToSkarn::Upsert(Object::App(app)) if app.id == id("org.kde.dolphin")))
        );

        for (n, (app, favourite)) in [
            ("org.kde.dolphin", true),
            ("uninstalled.app", true),
            ("kde4-konsole", true),
            ("uninstalled.app", false),
            ("org.kde.dolphin", true),
        ]
        .into_iter()
        .enumerate()
        {
            let result = helper.request(
                n as u32 + 1,
                Req::SetFavourite {
                    app: id(app),
                    favourite,
                },
            );
            assert_eq!(result, Ok(Answer::Ok));
        }
        assert_eq!(
            helper.request(
                9,
                Req::SetFavourite {
                    app: id(""),
                    favourite: true
                }
            ),
            Err(Failure::Invalid("an empty app id".into()))
        );
        assert_eq!(
            helper.request(
                10,
                Req::Launched {
                    app: id("org.kde.dolphin")
                }
            ),
            Ok(Answer::Ok)
        );
        helper.shutdown();

        let file = tree.root().join("state/favourites.json");
        let written: Vec<String> = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        assert_eq!(written, ["org.kde.dolphin", "kde4-konsole"]);
        assert_eq!(fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);

        let mut helper = Helper::start(&tree, None);
        let again = startup(&mut helper);
        assert_eq!(
            favourites_of(&again),
            Some(vec![id("org.kde.dolphin"), id("kde4-konsole")])
        );
        helper.shutdown();
    }

    /// inotify: a new entry, a changed one and a removed one arrive as deltas after the rescan.
    #[test]
    fn a_change_in_the_directories_is_rescanned() {
        let tree = Tree::new();
        fixture(&tree);
        // The user's directory does not exist yet: its parent is watched until it appears.
        fs::remove_dir_all(tree.home_apps()).unwrap();
        let mut helper = Helper::start(&tree, None);
        startup(&mut helper);

        write(
            &tree.home_apps().join("new-app.desktop"),
            "[Desktop Entry]\nType=Application\nName=New\nExec=new\n",
        );
        helper.until(
            "the new app",
            |msg| matches!(msg, ToSkarn::Upsert(Object::App(app)) if app.id == id("new-app")),
        );

        write(
            &tree.system_apps().join("kde4/konsole.desktop"),
            "[Desktop Entry]\nType=Application\nName=Konsole 2\nExec=konsole\n",
        );
        fs::remove_file(tree.system_apps().join("kde-only.desktop")).unwrap();
        let mut renamed = false;
        let mut removed = false;
        let seen = helper.until("the changes", |msg| {
            match msg {
                ToSkarn::Upsert(Object::App(app)) if app.id == id("kde4-konsole") && app.name == "Konsole 2" => {
                    renamed = true
                }
                ToSkarn::Remove(ObjectRef::App(gone)) if *gone == id("kde-only") => removed = true,
                _ => {}
            }
            renamed && removed
        });
        assert!(
            !seen
                .iter()
                .any(|msg| matches!(msg, ToSkarn::Upsert(Object::App(app)) if app.id == id("org.kde.dolphin"))),
            "an unchanged entry is not sent again"
        );
        helper.shutdown();
    }

    #[test]
    fn activation_needs_an_activatable_entry_and_a_bus() {
        let tree = Tree::new();
        fixture(&tree);
        let mut helper = Helper::start(&tree, None);
        startup(&mut helper);
        let activate = |app: &str, action: Option<&str>| Req::DbusActivate {
            app: id(app),
            action: action.map(str::to_owned),
            token: "t".into(),
        };
        assert_eq!(helper.request(1, activate("missing", None)), Err(Failure::Gone));
        assert!(matches!(
            helper.request(2, activate("org.kde.dolphin", None)),
            Err(Failure::Invalid(_))
        ));
        assert_eq!(
            helper.request(3, activate("org.skarn.Fixture", Some("no-such-action"))),
            Err(Failure::Gone)
        );
        assert_eq!(
            helper.request(4, activate("org.skarn.Fixture", None)),
            Err(Failure::Unavailable(Service::SessionBus))
        );
        helper.shutdown();
    }

    /// A fake `org.freedesktop.Application`, recording each call with its token.
    struct FakeApplication {
        calls: Arc<Mutex<Vec<String>>>,
    }

    fn token_of(platform_data: &HashMap<String, zbus::zvariant::OwnedValue>) -> String {
        let get = |key: &str| {
            platform_data
                .get(key)
                .and_then(|value| String::try_from(value.clone()).ok())
                .unwrap_or_default()
        };
        format!(
            "activation-token={} desktop-startup-id={}",
            get("activation-token"),
            get("desktop-startup-id")
        )
    }

    #[zbus::interface(name = "org.freedesktop.Application")]
    impl FakeApplication {
        fn activate(&self, platform_data: HashMap<String, zbus::zvariant::OwnedValue>) {
            self.calls
                .lock()
                .unwrap()
                .push(format!("Activate {}", token_of(&platform_data)));
        }

        fn activate_action(
            &self,
            action: String,
            parameter: Vec<zbus::zvariant::OwnedValue>,
            platform_data: HashMap<String, zbus::zvariant::OwnedValue>,
        ) {
            self.calls.lock().unwrap().push(format!(
                "ActivateAction {action} {} {}",
                parameter.len(),
                token_of(&platform_data)
            ));
        }

        fn open(&self, _uris: Vec<String>, _platform_data: HashMap<String, zbus::zvariant::OwnedValue>) {}
    }

    /// 01 §14.2 HLP.2: `Activate` carries the token Skarn minted, recorded by a fake application on
    /// the private bus; a name nobody owns answers `Failed`, for Skarn's fallback.
    #[test]
    fn activation_passes_the_token_to_the_application() {
        let Ok(bus) = PrivateBus::session() else {
            return;
        };
        let calls = Arc::new(Mutex::new(Vec::new()));
        let fake = FakeApplication { calls: calls.clone() };
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let _connection = runtime.block_on(async {
            zbus::connection::Builder::address(bus.address())
                .unwrap()
                .name("org.skarn.Fixture")
                .unwrap()
                .serve_at(object_path("org.skarn.Fixture"), fake)
                .unwrap()
                .build()
                .await
                .unwrap()
        });

        let tree = Tree::new();
        fixture(&tree);
        let mut helper = Helper::start(&tree, Some(bus.address()));
        startup(&mut helper);
        assert_eq!(
            helper.request(
                1,
                Req::DbusActivate {
                    app: id("org.skarn.Fixture"),
                    action: None,
                    token: "skarn-token-1".into(),
                }
            ),
            Ok(Answer::Ok)
        );
        assert_eq!(
            helper.request(
                2,
                Req::DbusActivate {
                    app: id("org.skarn.Fixture"),
                    action: Some("new-window".into()),
                    token: "skarn-token-2".into(),
                }
            ),
            Ok(Answer::Ok)
        );
        assert_eq!(
            *calls.lock().unwrap(),
            [
                "Activate activation-token=skarn-token-1 desktop-startup-id=skarn-token-1",
                "ActivateAction new-window 0 activation-token=skarn-token-2 desktop-startup-id=skarn-token-2",
            ]
        );

        // An entry whose name nobody owns (and nothing can activate on the private bus).
        write(
            &tree.home_apps().join("org.skarn.Nobody.desktop"),
            "[Desktop Entry]\nType=Application\nName=Nobody\nExec=nobody\nDBusActivatable=true\n",
        );
        helper.until(
            "the new entry",
            |msg| matches!(msg, ToSkarn::Upsert(Object::App(app)) if app.id == id("org.skarn.Nobody")),
        );
        assert!(matches!(
            helper.request(
                3,
                Req::DbusActivate {
                    app: id("org.skarn.Nobody"),
                    action: None,
                    token: "t".into(),
                }
            ),
            Err(Failure::Failed(_))
        ));
        helper.shutdown();
        drop(_connection);
        runtime.shutdown_background();
    }
}
