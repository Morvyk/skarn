//! A session's private directories and the environment every process of it gets (04 TD9).
//!
//! The environment is built from nothing: `Command::env_clear()`, then the few variables of
//! [`INHERITED`] from the harness's own environment (locale, `PATH`, the Vulkan and EGL driver
//! lists), then the session's own: private XDG directories and `HOME`, the private bus, and a
//! system bus address that leads nowhere, so polkit agents, UPower and logind are unreachable (a
//! panel session's leads to its own private system bus, where the fakes of logind and polkit
//! live; [`PanelDirs`] and [`panel_env`] add the rest of 04 §2.6). Whatever else the harness runs in (a terminal of Hyprland, of Plasma, of Skarn itself) stays
//! behind: `DISPLAY`, `WAYLAND_DISPLAY`, the compositors' sockets and the user's session bus are
//! never passed on ([`NEVER`] lists the ones that matter most, and a test checks them).

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

/// An environment: name → value, sorted (so logs and failures read the same every run).
pub type Env = BTreeMap<OsString, OsString>;

/// The variables taken from the harness's environment. `HOME` is not among them: each session
/// has its own, so nothing a client writes under `~` reaches the user's files.
pub const INHERITED: &[&str] = &[
    "USER",
    "LOGNAME",
    "PATH",
    "LANG",
    "LANGUAGE",
    "LC_ALL",
    "LC_CTYPE",
    "LC_MESSAGES",
    "TZ",
    "XDG_DATA_DIRS",
    "XDG_CONFIG_DIRS",
    "VK_ICD_FILENAMES",
    "VK_DRIVER_FILES",
    "__EGL_VENDOR_LIBRARY_FILENAMES",
];

/// Variables that must never reach a session's processes: the ways back into the session the
/// harness runs from. The allowlist already keeps them out; HL-8 checks it.
pub const NEVER: &[&str] = &[
    "DISPLAY",
    "WAYLAND_SOCKET",
    "HYPRLAND_INSTANCE_SIGNATURE",
    "SWAYSOCK",
    "I3SOCK",
    "NIRI_SOCKET",
    "PIPEWIRE_REMOTE",
    "PULSE_SERVER",
    "XDG_ACTIVATION_TOKEN",
    "DESKTOP_STARTUP_ID",
    "LIBEI_SOCKET",
    "XDG_SESSION_ID",
];

/// The longest temporary root the harness uses as it is: sockets live below it
/// (`run/skarn/wayland-1.sock`), and a Unix socket path has at most 107 bytes.
const MAX_TMP_ROOT: usize = 48;

/// The private directories of one session: `run` (0700, `XDG_RUNTIME_DIR`), `config`, `state`,
/// `cache`, `data` (the XDG homes), `home`, `pictures` (the XDG pictures directory, where stills
/// go) and `logs` (every process's output). Removed on drop unless kept.
pub struct PrivateDirs {
    root: Option<tempfile::TempDir>,
    path: PathBuf,
    pub run: PathBuf,
    pub config: PathBuf,
    pub state: PathBuf,
    pub cache: PathBuf,
    pub data: PathBuf,
    pub home: PathBuf,
    pub pictures: PathBuf,
    pub logs: PathBuf,
}

impl PrivateDirs {
    /// Makes them under the temporary directory (or `/tmp` when that path is too long for the
    /// sockets below it).
    pub fn new() -> io::Result<PrivateDirs> {
        let tmp = std::env::temp_dir();
        let base = if tmp.as_os_str().len() <= MAX_TMP_ROOT {
            tmp
        } else {
            PathBuf::from("/tmp")
        };
        let root = tempfile::Builder::new().prefix("skarn-e2e-").tempdir_in(base)?;
        let path = root.path().to_path_buf();
        let dir = |name: &str| -> io::Result<PathBuf> {
            let dir = path.join(name);
            fs::create_dir_all(&dir)?;
            Ok(dir)
        };
        let dirs = PrivateDirs {
            run: dir("run")?,
            config: dir("config")?,
            state: dir("state")?,
            cache: dir("cache")?,
            data: dir("data")?,
            home: dir("home")?,
            pictures: dir("pictures")?,
            logs: dir("logs")?,
            root: Some(root),
            path,
        };
        fs::set_permissions(&dirs.run, fs::Permissions::from_mode(0o700))?;
        // Skarn's screenshot path and every client that looks for the pictures directory read
        // it from here (user-dirs.dirs), not from the user's.
        fs::write(
            dirs.config.join("user-dirs.dirs"),
            format!("XDG_PICTURES_DIR=\"{}\"\n", dirs.pictures.display()),
        )?;
        Ok(dirs)
    }

    /// The session's root directory.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Keeps the directory after the session (for a failed test's artefacts).
    pub fn keep(&mut self) {
        if let Some(root) = self.root.take() {
            let _ = root.keep();
        }
    }

    /// The socket path the private system bus address names, which never exists.
    pub fn no_system_bus(&self) -> PathBuf {
        self.run.join("no-system-bus")
    }
}

/// The base environment of every process of a session: the allowlisted variables of `parent`
/// (the harness's own environment, or a stand-in in HL-8), the private directories and buses.
/// `system_bus` is a panel session's private system bus; without one the address leads nowhere.
/// `WAYLAND_DISPLAY` is added for clients only ([`client_env`]).
pub fn base_env(parent: &Env, dirs: &PrivateDirs, session_bus: &str, system_bus: Option<&str>) -> Env {
    let mut env: Env = INHERITED
        .iter()
        .filter_map(|name| Some((OsString::from(name), parent.get(OsStr::new(name))?.clone())))
        .collect();
    let mut set = |name: &str, value: &OsStr| {
        env.insert(name.into(), value.to_owned());
    };
    set("HOME", dirs.home.as_os_str());
    set("XDG_RUNTIME_DIR", dirs.run.as_os_str());
    set("XDG_CONFIG_HOME", dirs.config.as_os_str());
    set("XDG_STATE_HOME", dirs.state.as_os_str());
    set("XDG_CACHE_HOME", dirs.cache.as_os_str());
    set("XDG_DATA_HOME", dirs.data.as_os_str());
    set("DBUS_SESSION_BUS_ADDRESS", OsStr::new(session_bus));
    let nowhere = format!("unix:path={}", dirs.no_system_bus().display());
    set("DBUS_SYSTEM_BUS_ADDRESS", OsStr::new(system_bus.unwrap_or(&nowhere)));
    // GLib would otherwise look for dconf on the bus and warn in every client's log.
    set("GSETTINGS_BACKEND", OsStr::new("memory"));
    env
}

/// The environment of a client of the session: the base, Skarn's Wayland display, and Qt on
/// Wayland (in software when `SKARN_E2E_QT_SOFTWARE=1`).
pub fn client_env(base: &Env, wayland_display: &str) -> Env {
    let mut env = base.clone();
    env.insert("WAYLAND_DISPLAY".into(), wayland_display.into());
    env.insert("QT_QPA_PLATFORM".into(), "wayland".into());
    env.insert("XDG_SESSION_TYPE".into(), "wayland".into());
    if std::env::var_os("SKARN_E2E_QT_SOFTWARE").is_some_and(|value| value == "1") {
        env.insert("QT_QUICK_BACKEND".into(), "software".into());
    }
    env
}

/// The harness's own environment.
pub fn process_env() -> Env {
    std::env::vars_os().collect()
}

/// The password a panel session's lock screen accepts: the fake polkit agent helper's, so a test
/// types one password everywhere. Never a real one (04 §2.6.4).
pub const PANEL_PASSWORD: &str = skarn_testkit::TEST_PASSWORD;

/// The test programs a panel session finds in `PATH` (fixture desktop entries and activation
/// files run them by name).
const PANEL_PROGRAMS: &[&str] = &["e2e-solid-window", "e2e-probe", "e2e-x11-window", "e2e-x11-clip", "e2e-pq-window"];

/// What `SKARN_PANEL_GPU_STATS` runs: the GPU 42 % busy, 1024 of 32768 MiB used (the port's
/// fixed line, `quickshell::GPU_LINE`).
pub const PANEL_GPU_STATS: &str = "echo 42,1024,32768";

/// The extra directories and files of a panel session (04 §2.6), under the session's root:
///
/// * `bin/`, first in `PATH`: a fake `xdg-open` that appends its argument to `opened_urls`, and
///   links to the harness's test programs;
/// * `pam.d/skarn-lock` (`[lock] pam_config_dir`): a `pam_exec` stack accepting
///   [`PANEL_PASSWORD`] only, whose checking script lives in `pam/`;
/// * `share/` (the whole `XDG_DATA_DIRS`): copies of the fixture desktop entries and icons, so
///   the launcher lists the fixtures and never the machine's applications;
/// * `pictures/Wallpapers/` (`[panel.wallpaper] folder`): three solid 64×36 PNGs, red, green and
///   blue, plus the committed fixture wallpapers;
/// * `proc/` (`SKARN_PANEL_PROC`): a copy of the fixture `/proc` whose `stat` alternates between
///   the fixture's two snapshots, one each read ([`alternate_stat`]).
pub struct PanelDirs {
    pub bin: PathBuf,
    pub pam: PathBuf,
    pub share: PathBuf,
    pub wallpapers: PathBuf,
    /// Where the fake `xdg-open` writes each URL it was given, one per line.
    pub opened_urls: PathBuf,
    /// The fake `/proc`, when the fixture exists.
    pub proc: Option<PathBuf>,
}

impl PanelDirs {
    /// Makes them for the session in `dirs`, the test programs linked from `programs` (the build's
    /// binary directory) when they are there.
    pub fn create(dirs: &PrivateDirs, programs: &Path) -> io::Result<PanelDirs> {
        let root = dirs.path();
        let panel = PanelDirs {
            bin: root.join("bin"),
            pam: root.join("pam.d"),
            share: root.join("share"),
            wallpapers: dirs.pictures.join("Wallpapers"),
            opened_urls: dirs.logs.join("opened-urls"),
            proc: fixtures().join("proc").is_dir().then(|| root.join("proc")),
        };
        fs::create_dir_all(&panel.bin)?;
        write_executable(&panel.bin.join("xdg-open"), &xdg_open_script(&panel.opened_urls))?;
        for name in PANEL_PROGRAMS {
            let program = programs.join(name);
            if program.is_file() {
                std::os::unix::fs::symlink(&program, panel.bin.join(name))?;
            }
        }

        let script = root.join("pam").join("check-password");
        fs::create_dir_all(script.parent().unwrap())?;
        write_executable(&script, &pam_check_script())?;
        fs::create_dir_all(&panel.pam)?;
        fs::write(panel.pam.join("skarn-lock"), pam_stack(&script))?;

        fs::create_dir_all(&panel.share)?;
        for fixture in ["applications", "icons"] {
            let from = fixtures().join(fixture);
            if from.is_dir() {
                copy_tree(&from, &panel.share.join(fixture))?;
            }
        }

        fs::create_dir_all(&panel.wallpapers)?;
        for (name, rgb) in [("red", [255, 0, 0]), ("green", [0, 255, 0]), ("blue", [0, 0, 255])] {
            let pixels: Vec<u8> = rgb.iter().copied().cycle().take(64 * 36 * 3).collect();
            crate::Image::from_rgb8(64, 36, &pixels)
                .save(&panel.wallpapers.join(format!("{name}.png")))
                .map_err(io::Error::other)?;
        }
        let committed = fixtures().join("wallpapers");
        if committed.is_dir() {
            copy_tree(&committed, &panel.wallpapers)?;
        }
        if let Some(proc) = &panel.proc {
            copy_tree(&fixtures().join("proc"), proc)?;
            alternate_stat(proc)?;
        }
        Ok(panel)
    }
}

/// Makes `dir/stat` alternate between the fixture's two snapshots (`stat` and `stat.next`) each
/// time a reader closes it, so that every CPU reading of the panel helper, which compares one read
/// with the one before, sees the same load (25 %: the helper takes the difference either way
/// round). A thread swaps the file in at once, long before the next sample; it ends when `dir` is
/// removed with the session.
pub fn alternate_stat(dir: &Path) -> io::Result<()> {
    use rustix::fs::inotify;
    let snapshots = [fs::read(dir.join("stat"))?, fs::read(dir.join("stat.next"))?];
    let watcher = inotify::init(inotify::CreateFlags::CLOEXEC)?;
    inotify::add_watch(
        &watcher,
        dir,
        inotify::WatchFlags::CLOSE_NOWRITE | inotify::WatchFlags::DELETE_SELF | inotify::WatchFlags::ONLYDIR,
    )?;
    let dir = dir.to_owned();
    std::thread::Builder::new()
        .name("skarn-e2e-proc".into())
        .spawn(move || {
            let mut buf = [std::mem::MaybeUninit::uninit(); 4096];
            let mut reader = inotify::Reader::new(&watcher, &mut buf);
            let mut next = 1;
            loop {
                let event = match reader.next() {
                    Ok(event) => event,
                    Err(rustix::io::Errno::INTR) => continue,
                    Err(_) => return,
                };
                let flags = event.events();
                if flags.intersects(inotify::ReadFlags::DELETE_SELF | inotify::ReadFlags::IGNORED) {
                    return;
                }
                if !flags.contains(inotify::ReadFlags::CLOSE_NOWRITE)
                    || event.file_name().is_none_or(|name| name.to_bytes() != b"stat")
                {
                    continue;
                }
                let temporary = dir.join(".stat.tmp");
                let swapped =
                    fs::write(&temporary, &snapshots[next]).and_then(|()| fs::rename(&temporary, dir.join("stat")));
                if swapped.is_err() {
                    return;
                }
                next = 1 - next;
            }
        })?;
    Ok(())
}

/// The e2e crate's fixtures (`e2e/fixtures/`).
pub fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures")
}

/// Makes `env` (a session's base environment) a panel session's (04 §2.6): `TZ=UTC` and
/// `LC_ALL=C.UTF-8` for every process, the private `bin/` first in `PATH`, and the fixtures as the
/// whole `XDG_DATA_DIRS`, so the launcher lists the fixtures only. What else was found through
/// `XDG_DATA_DIRS` is named directly: the machine's cursor themes (`XCURSOR_PATH`) and its Vulkan
/// drivers (`VK_DRIVER_FILES`, unless the harness's environment names them already), without
/// which Skarn finds no Vulkan device.
pub fn panel_env(env: &mut Env, panel: &PanelDirs) {
    let driver_variables = ["VK_DRIVER_FILES", "VK_ICD_FILENAMES"];
    if !driver_variables.iter().any(|name| env.contains_key(OsStr::new(name))) {
        let data_dirs = env
            .get(OsStr::new("XDG_DATA_DIRS"))
            .cloned()
            .unwrap_or_else(|| "/usr/local/share:/usr/share".into());
        let drivers = vulkan_drivers(&data_dirs);
        if !drivers.is_empty() {
            env.insert("VK_DRIVER_FILES".into(), std::env::join_paths(drivers).unwrap());
        }
    }
    let mut path = OsString::from(panel.bin.as_os_str());
    path.push(":");
    path.push(
        env.get(OsStr::new("PATH"))
            .cloned()
            .unwrap_or_else(|| "/usr/local/bin:/usr/bin:/bin".into()),
    );
    let home_icons = env
        .get(OsStr::new("HOME"))
        .map(|home| Path::new(home).join(".icons"))
        .unwrap_or_default();
    let mut cursors = OsString::from(home_icons.as_os_str());
    cursors.push(":");
    cursors.push(panel.share.join("icons").as_os_str());
    cursors.push(":/usr/local/share/icons:/usr/share/icons:/usr/share/pixmaps");
    for (name, value) in [
        ("TZ", OsString::from("UTC")),
        ("LC_ALL", "C.UTF-8".into()),
        ("PATH", path),
        ("XDG_DATA_DIRS", panel.share.clone().into()),
        ("XCURSOR_PATH", cursors),
    ] {
        env.insert(name.into(), value);
    }
}

/// The Vulkan driver manifests the loader would find through `data_dirs` (an `XDG_DATA_DIRS`
/// value) and `/etc`, in its order: `<dir>/vulkan/icd.d/*.json`.
fn vulkan_drivers(data_dirs: &OsStr) -> Vec<PathBuf> {
    let mut drivers = Vec::new();
    let dirs = std::env::split_paths(data_dirs)
        .filter(|dir| dir.is_absolute())
        .chain([PathBuf::from("/etc")]);
    for dir in dirs {
        let Ok(entries) = fs::read_dir(dir.join("vulkan/icd.d")) else {
            continue;
        };
        let mut manifests: Vec<PathBuf> = entries
            .filter_map(|entry| Some(entry.ok()?.path()))
            .filter(|path| path.extension() == Some(OsStr::new("json")))
            .collect();
        manifests.sort();
        for manifest in manifests {
            if !drivers.contains(&manifest) {
                drivers.push(manifest);
            }
        }
    }
    drivers
}

/// The fake `xdg-open`: each argument it is given becomes a line of `log`, and nothing opens.
fn xdg_open_script(log: &Path) -> String {
    format!(
        "#!/bin/sh\n# skarn-e2e: a web search or a link lands here, never in a browser.\nprintf '%s\\n' \"$@\" >> '{}'\n",
        log.display()
    )
}

/// The lock screen's PAM stack in a panel session: the test password, never the user's. A wrong
/// one must reach `pam_deny` (`PAM_AUTH_ERR`, "Wrong password"): `pam_exec` alone answers a
/// failing script with `PAM_SYSTEM_ERR`, which the lock shows as "System error".
fn pam_stack(script: &Path) -> String {
    format!(
        "# skarn-e2e: the test password, never the user's (04 §2.6.4).\n\
         auth [success=1 default=ignore] pam_exec.so type=auth expose_authtok quiet {}\n\
         auth requisite pam_deny.so\n\
         auth required pam_permit.so\n\
         account required pam_permit.so\n",
        script.display()
    )
}

/// The script `pam_exec` runs: the password arrives on stdin, NUL-terminated.
fn pam_check_script() -> String {
    format!("#!/bin/sh\n[ \"$(tr -d '\\000')\" = \"{PANEL_PASSWORD}\" ]\n")
}

fn write_executable(path: &Path, text: &str) -> io::Result<()> {
    fs::write(path, text)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o755))
}

/// Copies a directory tree, files by content.
fn copy_tree(from: &Path, to: &Path) -> io::Result<()> {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let path = entry.path();
        let meta = fs::metadata(&path)?;
        if meta.is_dir() {
            copy_tree(&path, &to.join(entry.file_name()))?;
        } else if meta.is_file() {
            fs::copy(&path, to.join(entry.file_name()))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parent() -> Env {
        [
            ("PATH", "/usr/bin"),
            ("LANG", "en_GB.UTF-8"),
            ("HOME", "/home/someone"),
            ("DISPLAY", ":0"),
            ("WAYLAND_DISPLAY", "wayland-1"),
            ("HYPRLAND_INSTANCE_SIGNATURE", "abc"),
            ("DBUS_SESSION_BUS_ADDRESS", "unix:path=/run/user/1000/bus"),
            ("XDG_RUNTIME_DIR", "/run/user/1000"),
            ("SKARN_SOCKET", "/run/user/1000/skarn/wayland-1.sock"),
        ]
        .into_iter()
        .map(|(name, value)| (name.into(), value.into()))
        .collect()
    }

    #[test]
    fn the_environment_is_an_allowlist() {
        let dirs = PrivateDirs::new().unwrap();
        let env = base_env(&parent(), &dirs, "unix:path=/tmp/private-bus", None);
        let get = |name: &str| {
            env.get(OsStr::new(name))
                .map(|value| value.to_str().unwrap().to_owned())
        };
        assert_eq!(get("PATH").as_deref(), Some("/usr/bin"));
        assert_eq!(get("LANG").as_deref(), Some("en_GB.UTF-8"));
        assert_eq!(get("HOME"), Some(dirs.home.display().to_string()));
        assert_eq!(get("XDG_RUNTIME_DIR"), Some(dirs.run.display().to_string()));
        assert_eq!(
            get("DBUS_SESSION_BUS_ADDRESS").as_deref(),
            Some("unix:path=/tmp/private-bus")
        );
        assert!(!dirs.no_system_bus().exists());
        for name in NEVER.iter().chain(&["WAYLAND_DISPLAY", "SKARN_SOCKET"]) {
            assert_eq!(get(name), None, "{name} leaked");
        }
        let client = client_env(&env, "wayland-7");
        assert_eq!(client.get(OsStr::new("WAYLAND_DISPLAY")).unwrap(), "wayland-7");
    }

    #[test]
    fn the_runtime_directory_is_private_and_short() {
        let dirs = PrivateDirs::new().unwrap();
        let mode = fs::metadata(&dirs.run).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
        // run/skarn/wayland-NN.sock and the test socket must fit a sockaddr_un.
        assert!(dirs.run.join("skarn/wayland-99.sock").as_os_str().len() <= 107);
        let user_dirs = fs::read_to_string(dirs.config.join("user-dirs.dirs")).unwrap();
        assert!(user_dirs.contains(&*dirs.pictures.to_string_lossy()));
        let path = dirs.path().to_path_buf();
        drop(dirs);
        assert!(!path.exists());
    }

    #[test]
    fn a_panel_session_gets_its_system_bus() {
        let dirs = PrivateDirs::new().unwrap();
        let env = base_env(
            &parent(),
            &dirs,
            "unix:path=/tmp/bus",
            Some("unix:path=/tmp/system-bus"),
        );
        assert_eq!(env[OsStr::new("DBUS_SYSTEM_BUS_ADDRESS")], "unix:path=/tmp/system-bus");
        let env = base_env(&parent(), &dirs, "unix:path=/tmp/bus", None);
        let nowhere = format!("unix:path={}", dirs.no_system_bus().display());
        assert_eq!(env[OsStr::new("DBUS_SYSTEM_BUS_ADDRESS")], OsStr::new(&nowhere));
    }

    #[test]
    fn a_panel_session_s_environment() {
        let dirs = PrivateDirs::new().unwrap();
        let programs = tempfile::tempdir().unwrap();
        fs::write(programs.path().join("e2e-probe"), "").unwrap();
        let panel = PanelDirs::create(&dirs, programs.path()).unwrap();
        let mut env = base_env(&parent(), &dirs, "unix:path=/tmp/bus", None);
        panel_env(&mut env, &panel);
        let get = |name: &str| env[OsStr::new(name)].to_str().unwrap().to_owned();
        assert_eq!(get("TZ"), "UTC");
        assert_eq!(get("LC_ALL"), "C.UTF-8");
        assert_eq!(get("PATH"), format!("{}:/usr/bin", panel.bin.display()));
        assert_eq!(get("XDG_DATA_DIRS"), panel.share.display().to_string());
        assert!(get("XCURSOR_PATH").contains(":/usr/share/icons"));
        // The fake xdg-open, and the test programs that exist.
        let xdg_open = panel.bin.join("xdg-open");
        assert_eq!(fs::metadata(&xdg_open).unwrap().permissions().mode() & 0o777, 0o755);
        assert!(panel.bin.join("e2e-probe").exists());
        assert!(!panel.bin.join("e2e-solid-window").exists());
        let wallpapers: Vec<_> = fs::read_dir(&panel.wallpapers)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        for name in ["red.png", "green.png", "blue.png"] {
            assert!(wallpapers.iter().any(|file| file == name), "{wallpapers:?}");
        }
        let red = crate::Image::load(&panel.wallpapers.join("red.png")).unwrap();
        assert_eq!((red.width, red.height), (64, 36));
        assert!(red.all_near(crate::Rgb(255, 0, 0), 0));
    }

    /// With the fixtures as `XDG_DATA_DIRS`, the Vulkan loader would find no driver there: the
    /// ones of the harness's data directories are named instead, and a variable of the harness's
    /// that names them already wins.
    #[test]
    fn the_vulkan_drivers_stay_found() {
        let data = tempfile::tempdir().unwrap();
        let icd = data.path().join("vulkan/icd.d");
        fs::create_dir_all(&icd).unwrap();
        fs::write(icd.join("b_icd.json"), "{}").unwrap();
        fs::write(icd.join("a_icd.json"), "{}").unwrap();
        fs::write(icd.join("README"), "").unwrap();
        let mut value = data.path().as_os_str().to_owned();
        value.push(":relative:");
        value.push(data.path());
        let found = vulkan_drivers(&value);
        let ours: Vec<_> = found.iter().filter(|path| path.starts_with(data.path())).collect();
        assert_eq!(ours, [&icd.join("a_icd.json"), &icd.join("b_icd.json")]);

        let dirs = PrivateDirs::new().unwrap();
        let panel = PanelDirs::create(&dirs, Path::new("/nonexistent")).unwrap();
        let mut parent = parent();
        parent.insert("XDG_DATA_DIRS".into(), data.path().into());
        let mut env = base_env(&parent, &dirs, "unix:path=/tmp/bus", None);
        panel_env(&mut env, &panel);
        let files = env[OsStr::new("VK_DRIVER_FILES")].to_str().unwrap().to_owned();
        assert!(files.starts_with(&*icd.join("a_icd.json").to_string_lossy()), "{files}");
        parent.insert("VK_DRIVER_FILES".into(), "/x.json".into());
        let mut env = base_env(&parent, &dirs, "unix:path=/tmp/bus", None);
        panel_env(&mut env, &panel);
        assert_eq!(env[OsStr::new("VK_DRIVER_FILES")], "/x.json");
    }

    /// The fixtures reach the session: the desktop entries and icons in its data directory, the
    /// committed wallpaper beside the generated ones, and a fake `/proc` of its own.
    #[test]
    fn a_panel_session_gets_the_fixtures() {
        let dirs = PrivateDirs::new().unwrap();
        let panel = PanelDirs::create(&dirs, Path::new("/nonexistent")).unwrap();
        let applications = panel.share.join("applications");
        for entry in [
            "fixture-app",
            "firefox",
            "org.kde.konsole",
            "fixture-hidden",
            "fixture-missing",
        ] {
            assert!(applications.join(format!("{entry}.desktop")).is_file(), "{entry}");
        }
        let icons = panel.share.join("icons/hicolor");
        assert!(icons.join("index.theme").is_file());
        for size in [16, 22, 48] {
            for icon in ["fixture-app", "fixture-tray"] {
                let image = crate::Image::load(&icons.join(format!("{size}x{size}/apps/{icon}.png"))).unwrap();
                assert_eq!((image.width, image.height), (size, size), "{icon}");
            }
        }
        assert!(panel.wallpapers.join("yellow.jpg").is_file());
        let proc = panel.proc.as_deref().unwrap();
        assert!(proc.starts_with(dirs.path()));
        assert!(proc.join("meminfo").is_file());
    }

    /// The first line of a `/proc/stat`: (idle + iowait, total), as the helper reads it.
    fn cpu_times(stat: &str) -> (u64, u64) {
        let fields: Vec<u64> = stat.lines().next().unwrap()[4..]
            .split_whitespace()
            .take(8)
            .map(|field| field.parse().unwrap())
            .collect();
        (fields[3] + fields[4], fields.iter().sum())
    }

    /// Each read of the fake `stat` is followed by the other snapshot, and between the two the
    /// CPU was 25 % busy; `meminfo` says 8 of 32 GiB are used.
    #[test]
    fn the_fake_proc_alternates_at_25_percent() {
        let dir = tempfile::tempdir().unwrap();
        copy_tree(&fixtures().join("proc"), dir.path()).unwrap();
        alternate_stat(dir.path()).unwrap();
        let stat = dir.path().join("stat");
        let mut readings = Vec::new();
        let inode = || std::os::unix::fs::MetadataExt::ino(&fs::metadata(&stat).unwrap());
        for _ in 0..3 {
            let read = inode();
            readings.push(cpu_times(&fs::read_to_string(&stat).unwrap()));
            // The swap follows the read's close at once; this waits for the thread without
            // opening the file (which would be a read of its own).
            let deadline = std::time::Instant::now() + crate::PATIENCE;
            while inode() == read {
                assert!(std::time::Instant::now() < deadline, "stat was never swapped");
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
        assert_eq!(readings[0], readings[2]);
        let (idle_a, total_a) = readings[0];
        let (idle_b, total_b) = readings[1];
        let (idle, total) = (idle_b.abs_diff(idle_a), total_b.abs_diff(total_a));
        assert_eq!((total - idle) * 100 / total, 25);

        let meminfo = fs::read_to_string(dir.path().join("meminfo")).unwrap();
        let kib = |key: &str| -> u64 {
            let line = meminfo.lines().find(|line| line.starts_with(key)).unwrap();
            line[key.len()..].trim().trim_end_matches(" kB").parse().unwrap()
        };
        assert_eq!(kib("MemTotal:"), 32 << 20);
        assert_eq!(kib("MemTotal:") - kib("MemAvailable:"), 8 << 20);
    }

    /// The fake `xdg-open` records what it was asked to open, one line each.
    #[test]
    fn the_fake_xdg_open_writes_its_arguments() {
        let dirs = PrivateDirs::new().unwrap();
        let panel = PanelDirs::create(&dirs, Path::new("/nonexistent")).unwrap();
        for url in ["https://example.invalid/search?q=a b", "file:///tmp/x"] {
            let status = std::process::Command::new(panel.bin.join("xdg-open"))
                .arg(url)
                .env_clear()
                .status()
                .unwrap();
            assert!(status.success());
        }
        let opened = fs::read_to_string(&panel.opened_urls).unwrap();
        assert_eq!(opened, "https://example.invalid/search?q=a b\nfile:///tmp/x\n");
    }

    /// The lock's PAM stack runs the check script, which accepts the test password only and is
    /// what `[lock] pam_config_dir` points at.
    #[test]
    fn the_lock_s_pam_stack_accepts_the_test_password_only() {
        let dirs = PrivateDirs::new().unwrap();
        let panel = PanelDirs::create(&dirs, Path::new("/nonexistent")).unwrap();
        let stack = fs::read_to_string(panel.pam.join("skarn-lock")).unwrap();
        let script = stack
            .lines()
            .find_map(|line| {
                line.strip_prefix("auth [success=1 default=ignore] pam_exec.so type=auth expose_authtok quiet ")
            })
            .expect("a pam_exec line");
        assert!(stack.contains("account required pam_permit.so"));
        let mode = fs::metadata(panel.pam.join("skarn-lock")).unwrap().permissions().mode();
        assert_eq!(mode & 0o022, 0, "skarn-auth refuses a PAM file others may write");
        let check = |password: &str| {
            use std::io::Write;
            let mut child = std::process::Command::new(script)
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .stdin(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            let mut stdin = child.stdin.take().unwrap();
            stdin.write_all(password.as_bytes()).unwrap();
            stdin.write_all(b"\0").unwrap();
            drop(stdin);
            child.wait().unwrap().success()
        };
        assert!(check(PANEL_PASSWORD));
        assert!(!check("hunter2"));
        assert!(!check(""));
    }
}
