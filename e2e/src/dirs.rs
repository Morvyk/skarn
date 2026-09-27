//! A session's private directories and the environment every process of it gets (04 TD9).
//!
//! The environment is built from nothing: `Command::env_clear()`, then the few variables of
//! [`INHERITED`] from the harness's own environment (locale, `PATH`, the Vulkan and EGL driver
//! lists), then the session's own: private XDG directories and `HOME`, the private bus, and a
//! system bus address that leads nowhere, so polkit agents, UPower and logind are unreachable.
//! Whatever else the harness runs in (a terminal of Hyprland, of Plasma, of Skarn itself) stays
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
/// `WAYLAND_DISPLAY` is added for clients only ([`client_env`]).
pub fn base_env(parent: &Env, dirs: &PrivateDirs, session_bus: &str) -> Env {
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
    let system_bus = format!("unix:path={}", dirs.no_system_bus().display());
    set("DBUS_SYSTEM_BUS_ADDRESS", OsStr::new(&system_bus));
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
        let env = base_env(&parent(), &dirs, "unix:path=/tmp/private-bus");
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
}
