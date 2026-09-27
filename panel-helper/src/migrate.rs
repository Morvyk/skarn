//! The one-time import of the Quickshell port's state (04 D15, §3.7 step 4; contract A17).
//!
//! The port keeps what it writes itself in Quickshell's per-shell state directory,
//! `$XDG_STATE_HOME/quickshell/by-shell/<hash of the config path>/`: `favourites.json` (a JSON list
//! of desktop ids), `dnd` (`on` or `off`), `wallpaper` (the chosen image's path) and
//! `weather-place.json` (the geocoded or IP place, so the panel needs no IP lookup). At the helper's
//! first start, before any service reads its files, those four are copied into the panel's own
//! (01 §7.4), so a user moving from the port keeps their favourites, DND, wallpaper and weather
//! place. `weather.json` is not taken: it is a cache and is refetched.
//!
//! **When:** only while Skarn has none of the files the import would write (the favourites file,
//! `prefs.json`, `weather-place.json`): once any exists the panel has state of its own, which an
//! import must never overwrite, and `prefs.json` also carries the marker of an import already made.
//! And only when exactly one Quickshell state directory holds any of the four files: the user's
//! Hyprland configuration is a second shell with a state directory of its own, and taking some
//! files from one and some from the other would be guessing (04 R13); two such directories import
//! nothing and say so in one log line. The directory's hash is not checked against the port's
//! config path (contract §4 row 40): which config made it does not matter when it is the only one.
//!
//! **Safety:** the Quickshell directory is only read, never written (04 §5), and by then Landlock
//! allows writes only beneath Skarn's directories anyway (it runs after the sandbox). Each file is
//! read up to [`MAX_FILE`], parsed strictly, and skipped on its own when it does not parse or holds
//! nothing usable: the others are still imported. The wallpaper must be an absolute path to a
//! regular file. Nothing of a file's content is logged, only which files were taken or skipped.
//!
//! **Marker:** `prefs.json`'s `imported` records the directory, the time and what was taken or
//! skipped; `prefs.json` is written last, so everything before it is in place when it says so.

use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use skarn_panel_helper::{Dirs, persist};
use skarn_panel_proto::common::bounds;

/// The largest port state file read; the real ones are a few hundred bytes.
pub const MAX_FILE: u64 = 64 * 1024;

/// The longest desktop id kept (a file name, less `.desktop`).
const MAX_APP_ID: usize = 255;

/// The port's files, as `Quickshell.statePath` names them (`services/{Apps,Notifs,Wallpaper,
/// Weather}.qml` in the port).
pub const PORT_FAVOURITES: &str = "favourites.json";
pub const PORT_DND: &str = "dnd";
pub const PORT_WALLPAPER: &str = "wallpaper";
pub const PORT_WEATHER_PLACE: &str = "weather-place.json";

/// What the import looks at: one of these files makes a Quickshell state directory a candidate.
const PORT_FILES: [&str; 4] = [PORT_FAVOURITES, PORT_DND, PORT_WALLPAPER, PORT_WEATHER_PLACE];

/// The panel's `prefs.json` (01 §7.4): the DND switch, the wallpaper choice and the marker of the
/// port import. The import writes it first; the notification and wallpaper services own it after.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PrefsFile {
    #[serde(default)]
    pub dnd: bool,
    /// The chosen wallpaper's absolute path.
    #[serde(default)]
    pub wallpaper: Option<String>,
    /// Set by the one-time import of the port's state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub imported: Option<ImportMarker>,
}

/// What the port import took, from where and when.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportMarker {
    /// The Quickshell state directory read.
    pub from: PathBuf,
    /// When, in seconds since the Unix epoch.
    pub at: u64,
    /// The port's files taken (`favourites.json`, `dnd`, `wallpaper`, `weather-place.json`).
    pub taken: Vec<String>,
    /// The port's files present but not usable.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped: Vec<String>,
}

/// The panel's `weather-place.json`: the place the forecast is for, and what found it. The port's
/// shape, so the cache answers for the same question: `query` is the place name it was resolved
/// from (`""` for the IP lookup), `source` how (`geocode` or `ip`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WeatherPlaceFile {
    pub name: String,
    pub latitude: f64,
    pub longitude: f64,
    #[serde(default)]
    pub query: String,
    #[serde(default)]
    pub source: String,
}

/// Where the import reads and writes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Paths {
    /// `$XDG_STATE_HOME/quickshell/by-shell`.
    pub quickshell: PathBuf,
    /// The favourites file Skarn's `Hello` names (`[panel.launcher] favourites_file`).
    pub favourites: PathBuf,
    /// `$XDG_STATE_HOME/skarn/panel/prefs.json`.
    pub prefs: PathBuf,
    /// `$XDG_STATE_HOME/skarn/panel/weather-place.json`.
    pub weather_place: PathBuf,
}

impl Paths {
    /// The helper's paths: Quickshell's state directory is beside Skarn's in `$XDG_STATE_HOME`.
    pub fn new(dirs: &Dirs, favourites_file: &Path) -> Paths {
        let state_home = dirs.state_root.parent().unwrap_or(&dirs.state_root);
        Paths {
            quickshell: state_home.join("quickshell/by-shell"),
            favourites: favourites_file.to_owned(),
            prefs: dirs.state.join("prefs.json"),
            weather_place: dirs.state.join("weather-place.json"),
        }
    }
}

/// How the import came out.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Skarn has state of its own (this file), perhaps from an earlier import: nothing read.
    SkarnHasState(PathBuf),
    /// No Quickshell state directory holds any of the port's files.
    NothingToImport,
    /// More than one does (these): nothing imported.
    Ambiguous(Vec<PathBuf>),
    /// Imported from the one directory; the marker is written.
    Imported(ImportMarker),
    /// Imported, but a file could not be written (the marker is not, when that is `prefs.json`).
    WriteFailed(String),
}

/// Runs the import on the blocking pool and logs how it came out. Called once by `main`, before
/// the services (and so the catalogue scan) start.
pub async fn import_once(paths: Paths) {
    let outcome = tokio::task::spawn_blocking(move || import(&paths, SystemTime::now())).await;
    match outcome {
        Ok(outcome) => log(&outcome),
        Err(err) => tracing::warn!("the Quickshell state import failed: {err}"),
    }
}

fn log(outcome: &Outcome) {
    match outcome {
        Outcome::SkarnHasState(path) => {
            tracing::debug!("Quickshell state import: not needed, {} exists", path.display())
        }
        Outcome::NothingToImport => tracing::debug!("Quickshell state import: no Quickshell state found"),
        Outcome::Ambiguous(dirs) => tracing::info!(
            "Quickshell state import: skipped, {} Quickshell state directories hold panel state ({}); \
             copy the one wanted by hand (docs/PANEL.md)",
            dirs.len(),
            dirs.iter()
                .map(|dir| dir.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Outcome::Imported(marker) => tracing::info!(
            "imported the Quickshell port's state from {}: took [{}], skipped [{}]",
            marker.from.display(),
            marker.taken.join(", "),
            marker.skipped.join(", ")
        ),
        Outcome::WriteFailed(err) => tracing::warn!("Quickshell state import: {err}"),
    }
}

/// The import itself, synchronous; `now` is the marker's time.
pub fn import(paths: &Paths, now: SystemTime) -> Outcome {
    for own in [&paths.favourites, &paths.prefs, &paths.weather_place] {
        // `symlink_metadata`: a dangling link is still something Skarn's user put there.
        if fs::symlink_metadata(own).is_ok() {
            return Outcome::SkarnHasState(own.clone());
        }
    }
    let mut candidates = candidates(&paths.quickshell);
    let source = match candidates.len() {
        0 => return Outcome::NothingToImport,
        1 => candidates.remove(0),
        _ => return Outcome::Ambiguous(candidates),
    };

    let mut taken = Vec::new();
    let mut skipped = Vec::new();
    let mut note = |name: &str, ok: bool| {
        (if ok { &mut taken } else { &mut skipped }).push(name.to_owned());
    };
    let mut prefs = PrefsFile::default();

    if let Some(bytes) = read_port_file(&source, PORT_FAVOURITES) {
        let favourites = parse_favourites(&bytes);
        note(PORT_FAVOURITES, favourites.is_some());
        if let Some(favourites) = favourites {
            if let Err(err) = persist::save_json(&paths.favourites, &favourites) {
                return Outcome::WriteFailed(format!("cannot write {}: {err}", paths.favourites.display()));
            }
        }
    }
    if let Some(bytes) = read_port_file(&source, PORT_DND) {
        let dnd = parse_dnd(&bytes);
        note(PORT_DND, dnd.is_some());
        prefs.dnd = dnd.unwrap_or(false);
    }
    if let Some(bytes) = read_port_file(&source, PORT_WALLPAPER) {
        prefs.wallpaper = parse_wallpaper(&bytes);
        note(PORT_WALLPAPER, prefs.wallpaper.is_some());
    }
    if let Some(bytes) = read_port_file(&source, PORT_WEATHER_PLACE) {
        let place = parse_weather_place(&bytes);
        note(PORT_WEATHER_PLACE, place.is_some());
        if let Some(place) = place {
            if let Err(err) = persist::save_json(&paths.weather_place, &place) {
                return Outcome::WriteFailed(format!("cannot write {}: {err}", paths.weather_place.display()));
            }
        }
    }

    let marker = ImportMarker {
        from: source,
        at: now.duration_since(UNIX_EPOCH).map_or(0, |since| since.as_secs()),
        taken,
        skipped,
    };
    prefs.imported = Some(marker.clone());
    match persist::save_json(&paths.prefs, &prefs) {
        Ok(()) => Outcome::Imported(marker),
        Err(err) => Outcome::WriteFailed(format!("cannot write {}: {err}", paths.prefs.display())),
    }
}

/// The directories beneath `by_shell` holding at least one of the port's files, sorted.
fn candidates(by_shell: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(by_shell) else {
        return Vec::new();
    };
    let mut dirs: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|dir| dir.is_dir())
        .filter(|dir| PORT_FILES.iter().any(|name| dir.join(name).is_file()))
        .collect();
    dirs.sort();
    dirs
}

/// The port file `name` in `dir`, when it is a regular file; at most [`MAX_FILE`] bytes (a longer
/// one is cut, and then does not parse).
fn read_port_file(dir: &Path, name: &str) -> Option<Vec<u8>> {
    let path = dir.join(name);
    let read = || -> io::Result<Option<Vec<u8>>> {
        let file = File::open(&path)?;
        if !file.metadata()?.is_file() {
            return Ok(None);
        }
        let mut bytes = Vec::new();
        file.take(MAX_FILE + 1).read_to_end(&mut bytes)?;
        Ok(Some(bytes))
    };
    match read() {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
        Err(err) => {
            tracing::warn!("cannot read {}: {err}", path.display());
            // Present but unreadable: skipped like a malformed file.
            Some(Vec::new())
        }
    }
}

/// `favourites.json`: a JSON list of desktop ids in the order they were added. As the port does,
/// entries that are not strings are dropped; so are ids that cannot be a desktop file's name, and
/// repeats. `None` when the file is not a list.
fn parse_favourites(bytes: &[u8]) -> Option<Vec<String>> {
    if bytes.len() as u64 > MAX_FILE {
        return None;
    }
    let list: Vec<serde_json::Value> = serde_json::from_slice(bytes).ok()?;
    let mut ids: Vec<String> = Vec::new();
    for id in list.iter().filter_map(serde_json::Value::as_str) {
        let id = id.strip_suffix(".desktop").unwrap_or(id);
        let plausible = !id.is_empty()
            && id.len() <= MAX_APP_ID
            && !id.contains('/')
            && !id.starts_with('.')
            && !id.chars().any(char::is_control);
        if plausible && !ids.iter().any(|known| known == id) && ids.len() < bounds::APPS {
            ids.push(id.to_owned());
        }
    }
    Some(ids)
}

/// `dnd`: `on` or `off` and a newline.
fn parse_dnd(bytes: &[u8]) -> Option<bool> {
    match std::str::from_utf8(bytes).ok()?.trim() {
        "on" => Some(true),
        "off" => Some(false),
        _ => None,
    }
}

/// `wallpaper`: an absolute path and a newline, taken only when it names a regular file (links
/// followed) and fits in a path of the protocol.
fn parse_wallpaper(bytes: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(bytes).ok()?;
    let path = text.strip_suffix('\n').unwrap_or(text);
    let usable = Path::new(path).is_absolute()
        && path.len() <= bounds::PATH
        && !path.chars().any(char::is_control)
        && fs::metadata(path).is_ok_and(|meta| meta.is_file());
    usable.then(|| path.to_owned())
}

/// `weather-place.json`: `{query, source, name, latitude, longitude}` as the port writes it; the
/// coordinates must be finite and on the globe.
fn parse_weather_place(bytes: &[u8]) -> Option<WeatherPlaceFile> {
    if bytes.len() as u64 > MAX_FILE {
        return None;
    }
    let mut place: WeatherPlaceFile = serde_json::from_slice(bytes).ok()?;
    let on_globe = (-90.0..=90.0).contains(&place.latitude) && (-180.0..=180.0).contains(&place.longitude);
    let short = |text: &str| text.len() <= bounds::STRING && !text.chars().any(char::is_control);
    if !on_globe || !short(&place.name) || !short(&place.query) || !short(&place.source) {
        return None;
    }
    place.name = place.name.trim().to_owned();
    Some(place)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::os::unix::fs::PermissionsExt;
    use std::time::Duration;

    use super::*;

    /// A fixture tree standing in for `$XDG_STATE_HOME`: never the user's own.
    struct Tree {
        _dir: tempfile::TempDir,
        paths: Paths,
        wallpaper: PathBuf,
    }

    impl Tree {
        fn new() -> Tree {
            let dir = tempfile::tempdir().unwrap();
            let state_home = dir.path().join("state");
            let dirs = Dirs::from_vars(|name| match name {
                "XDG_STATE_HOME" => Some(state_home.clone().into()),
                "XDG_CACHE_HOME" => Some(dir.path().join("cache").into()),
                "XDG_DATA_HOME" => Some(dir.path().join("data").into()),
                _ => None,
            })
            .unwrap();
            let paths = Paths::new(&dirs, &dirs.state.join("favourites.json"));
            assert_eq!(paths.quickshell, state_home.join("quickshell/by-shell"));
            let wallpaper = dir.path().join("pictures/lake.png");
            fs::create_dir_all(wallpaper.parent().unwrap()).unwrap();
            fs::write(&wallpaper, b"not really a png").unwrap();
            Tree {
                _dir: dir,
                paths,
                wallpaper,
            }
        }

        /// A Quickshell state directory with the port's four files and its weather cache.
        fn port_dir(&self, hash: &str) -> PathBuf {
            let dir = self.paths.quickshell.join(hash);
            fs::create_dir_all(&dir).unwrap();
            fs::write(
                dir.join(PORT_FAVOURITES),
                "[\"org.kde.dolphin\",\"firefox.desktop\",42,\"org.kde.dolphin\",\"../x\"]\n",
            )
            .unwrap();
            fs::write(dir.join(PORT_DND), "on\n").unwrap();
            fs::write(dir.join(PORT_WALLPAPER), format!("{}\n", self.wallpaper.display())).unwrap();
            fs::write(
                dir.join(PORT_WEATHER_PLACE),
                "{\"query\":\"\",\"source\":\"ip\",\"name\":\"Stockholm\",\"latitude\":59.3293,\"longitude\":18.0686}\n",
            )
            .unwrap();
            fs::write(dir.join("weather.json"), "{\"fetchedAt\":1}\n").unwrap();
            dir
        }

        fn import(&self) -> Outcome {
            import(&self.paths, UNIX_EPOCH + Duration::from_secs(1_790_000_000))
        }

        fn prefs(&self) -> Option<PrefsFile> {
            persist::load_json(&self.paths.prefs).ok()
        }

        fn nothing_written(&self) {
            assert!(!self.paths.favourites.exists());
            assert!(!self.paths.prefs.exists());
            assert!(!self.paths.weather_place.exists());
        }
    }

    /// Every file beneath `dir` with its content and modification time.
    fn snapshot(dir: &Path) -> BTreeMap<PathBuf, (Vec<u8>, SystemTime)> {
        let mut files = BTreeMap::new();
        for entry in fs::read_dir(dir).unwrap().flatten() {
            let path = entry.path();
            if path.is_dir() {
                files.extend(snapshot(&path));
            } else {
                let modified = fs::metadata(&path).unwrap().modified().unwrap();
                files.insert(path.clone(), (fs::read(&path).unwrap(), modified));
            }
        }
        files
    }

    #[test]
    fn one_quickshell_dir_is_imported_once_and_marked() {
        let tree = Tree::new();
        let port = tree.port_dir("5f2a");
        let before = snapshot(&tree.paths.quickshell);

        let Outcome::Imported(marker) = tree.import() else {
            panic!("one state directory is imported");
        };
        assert_eq!(marker.from, port);
        assert_eq!(marker.at, 1_790_000_000);
        assert_eq!(
            marker.taken,
            ["favourites.json", "dnd", "wallpaper", "weather-place.json"]
        );
        assert!(marker.skipped.is_empty());

        let favourites: Vec<String> = persist::load_json(&tree.paths.favourites).ok().unwrap();
        assert_eq!(
            favourites,
            ["org.kde.dolphin", "firefox"],
            "non-strings, repeats and paths dropped, `.desktop` stripped"
        );
        let prefs = tree.prefs().unwrap();
        assert!(prefs.dnd);
        assert_eq!(prefs.wallpaper.as_deref(), tree.wallpaper.to_str());
        assert_eq!(prefs.imported, Some(marker));
        let place: WeatherPlaceFile = persist::load_json(&tree.paths.weather_place).ok().unwrap();
        assert_eq!(
            place,
            WeatherPlaceFile {
                name: "Stockholm".into(),
                latitude: 59.3293,
                longitude: 18.0686,
                query: String::new(),
                source: "ip".into(),
            }
        );
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&tree.paths.prefs), 0o600);
        assert_eq!(mode(tree.paths.prefs.parent().unwrap()), 0o700);

        assert_eq!(
            snapshot(&tree.paths.quickshell),
            before,
            "the Quickshell directory is only read"
        );
        assert!(
            !tree.paths.prefs.with_file_name("weather.json").exists(),
            "the weather cache is refetched, not imported"
        );

        // The second start: Skarn has state now, and the port's changes since are not taken.
        fs::write(port.join(PORT_DND), "off\n").unwrap();
        assert_eq!(tree.import(), Outcome::SkarnHasState(tree.paths.favourites.clone()));
        assert!(tree.prefs().unwrap().dnd);
    }

    #[test]
    fn two_quickshell_dirs_import_nothing() {
        let tree = Tree::new();
        let first = tree.port_dir("aaaa");
        let second = tree.paths.quickshell.join("bbbb");
        fs::create_dir_all(&second).unwrap();
        fs::write(second.join(PORT_DND), "off\n").unwrap();
        assert_eq!(tree.import(), Outcome::Ambiguous(vec![first, second]));
        tree.nothing_written();
    }

    #[test]
    fn a_dir_without_the_ports_files_does_not_count() {
        let tree = Tree::new();
        let port = tree.port_dir("aaaa");
        // Another shell's state directory holding other files only, and a stray file.
        let other = tree.paths.quickshell.join("bbbb");
        fs::create_dir_all(other.join("dnd")).unwrap();
        fs::write(other.join("weather.json"), "{}").unwrap();
        fs::write(tree.paths.quickshell.join("favourites.json"), "[]").unwrap();
        let Outcome::Imported(marker) = tree.import() else {
            panic!("only one directory holds the port's files");
        };
        assert_eq!(marker.from, port);
    }

    #[test]
    fn skarn_state_present_imports_nothing() {
        for own in ["favourites", "prefs", "weather-place"] {
            let tree = Tree::new();
            tree.port_dir("aaaa");
            let path = match own {
                "favourites" => &tree.paths.favourites,
                "prefs" => &tree.paths.prefs,
                _ => &tree.paths.weather_place,
            };
            persist::save_json(path, &serde_json::json!({})).unwrap();
            let written = fs::read(path).unwrap();
            assert_eq!(tree.import(), Outcome::SkarnHasState(path.clone()), "{own}");
            assert_eq!(fs::read(path).unwrap(), written, "{own} left alone");
            for other in [&tree.paths.favourites, &tree.paths.prefs, &tree.paths.weather_place] {
                assert_eq!(other.exists(), other == path, "{own}: nothing else written");
            }
        }
    }

    #[test]
    fn a_favourites_file_elsewhere_is_skarn_state_and_the_import_target() {
        let tree = Tree::new();
        tree.port_dir("aaaa");
        let elsewhere = tree
            .paths
            .quickshell
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("mine/favs.json");
        let paths = Paths {
            favourites: elsewhere.clone(),
            ..tree.paths.clone()
        };
        assert!(matches!(import(&paths, SystemTime::now()), Outcome::Imported(_)));
        assert_eq!(
            persist::load_json::<Vec<String>>(&elsewhere).ok().unwrap(),
            ["org.kde.dolphin", "firefox"]
        );
        assert!(!tree.paths.favourites.exists());
        fs::remove_file(&tree.paths.prefs).unwrap();
        fs::remove_file(&tree.paths.weather_place).unwrap();
        assert_eq!(import(&paths, SystemTime::now()), Outcome::SkarnHasState(elsewhere));
    }

    #[test]
    fn a_malformed_file_is_skipped_and_the_others_imported() {
        let tree = Tree::new();
        let port = tree.port_dir("aaaa");
        fs::write(port.join(PORT_FAVOURITES), "{\"not\": \"a list\"}").unwrap();
        fs::write(port.join(PORT_DND), "maybe\n").unwrap();
        let Outcome::Imported(marker) = tree.import() else {
            panic!("the usable files are imported");
        };
        assert_eq!(marker.taken, ["wallpaper", "weather-place.json"]);
        assert_eq!(marker.skipped, ["favourites.json", "dnd"]);
        assert!(!tree.paths.favourites.exists());
        let prefs = tree.prefs().unwrap();
        assert!(!prefs.dnd);
        assert!(prefs.wallpaper.is_some());
        assert!(tree.paths.weather_place.exists());
        assert!(port.join(PORT_FAVOURITES).exists(), "the port's file is left as it was");
    }

    #[test]
    fn a_wallpaper_that_is_not_a_regular_file_is_skipped() {
        let tree = Tree::new();
        let port = tree.port_dir("aaaa");
        for path in [
            "/nonexistent/skarn-test/wall.png".to_owned(),
            tree.wallpaper.parent().unwrap().display().to_string(),
            "pictures/lake.png".to_owned(),
            String::new(),
        ] {
            fs::write(port.join(PORT_WALLPAPER), format!("{path}\n")).unwrap();
            let _ = fs::remove_file(&tree.paths.favourites);
            let _ = fs::remove_file(&tree.paths.prefs);
            let _ = fs::remove_file(&tree.paths.weather_place);
            let Outcome::Imported(marker) = tree.import() else {
                panic!("the other files are imported");
            };
            assert_eq!(marker.skipped, ["wallpaper"], "{path:?}");
            assert_eq!(tree.prefs().unwrap().wallpaper, None, "{path:?}");
        }
    }

    #[test]
    fn a_weather_place_off_the_globe_is_skipped() {
        for place in [
            "{\"name\":\"X\",\"latitude\":91,\"longitude\":0}",
            "{\"name\":\"X\",\"latitude\":\"59\",\"longitude\":0}",
            "{\"name\":\"X\"}",
            "[]",
        ] {
            assert_eq!(parse_weather_place(place.as_bytes()), None, "{place}");
        }
        let place = parse_weather_place(b"{\"name\":\" Uppsala \",\"latitude\":59.86,\"longitude\":17.64}").unwrap();
        assert_eq!((place.name.as_str(), place.query.as_str()), ("Uppsala", ""));
    }

    #[test]
    fn port_values_parse_as_the_port_writes_them() {
        assert_eq!(parse_dnd(b"on\n"), Some(true));
        assert_eq!(parse_dnd(b"off\n"), Some(false));
        assert_eq!(parse_dnd(b""), None);
        assert_eq!(parse_favourites(b"[]"), Some(vec![]));
        assert_eq!(parse_favourites(b"["), None);
        let long = format!("[\"{}\"]", "a".repeat(MAX_FILE as usize));
        assert_eq!(
            parse_favourites(long.as_bytes()),
            None,
            "a file past the cap is refused"
        );
    }

    #[test]
    fn no_quickshell_state_imports_nothing_and_marks_nothing() {
        let tree = Tree::new();
        assert_eq!(tree.import(), Outcome::NothingToImport);
        fs::create_dir_all(tree.paths.quickshell.join("aaaa")).unwrap();
        assert_eq!(tree.import(), Outcome::NothingToImport);
        tree.nothing_written();
    }

    #[test]
    fn a_skarn_directory_that_cannot_be_written_fails_without_a_marker() {
        let tree = Tree::new();
        tree.port_dir("aaaa");
        let state = tree.paths.prefs.parent().unwrap();
        fs::create_dir_all(state).unwrap();
        fs::set_permissions(state, fs::Permissions::from_mode(0o500)).unwrap();
        let outcome = tree.import();
        fs::set_permissions(state, fs::Permissions::from_mode(0o700)).unwrap();
        // Root writes anyway; the check means something only for a user.
        if rustix::process::geteuid().is_root() {
            return;
        }
        assert!(matches!(outcome, Outcome::WriteFailed(_)), "{outcome:?}");
        assert!(!tree.paths.prefs.exists());
    }
}
