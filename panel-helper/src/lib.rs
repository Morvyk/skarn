//! skarn-panel-helper: the unprivileged process that does, for Skarn's panel, everything the
//! compositor must never block on or parse itself (docs/design/panel/01-architecture-helpers.md
//! §7): D-Bus (notifications, the tray, MPRIS, logind), PipeWire, the network, statistics, the
//! applications catalogue, the clipboard and wallpaper stores, and every untrusted image.
//!
//! Skarn starts it with one end of a `SOCK_SEQPACKET` socketpair (`SKARN_HELPER_FD`) and writes its
//! `Hello` at once. The order of `main` is fixed (contract A28): the entry checks of 01 §3.2
//! ([`link::entry_checks`]); a blocking read of that `Hello` and its build check
//! ([`link::read_hello`]); `no_new_privs` and Landlock ([`sandbox`]), before any thread exists so
//! that every thread and child inherits them; only then logging (whose file writer is a thread),
//! the runtime ([`runtime`]) and [`serve`]: the buses with the names claimed first (contract A16),
//! the answering `Hello`, the services and the publisher.
//!
//! * [`link`]: the entry checks, the `Hello`, and the dispatch of Skarn's messages.
//! * [`publisher`]: batching and coalescing of what the services publish (01 §7.2).
//! * [`images`]: decoding, scaling and sealing every foreign picture, the ids Skarn holds, and
//!   the helper's cache of recent pixels (01 §5.6, contract A8).
//! * [`services`]: the service registry, each service's context, panic restarts, the buses and
//!   their names.
//! * [`persist`]: atomic state files and debounced writers (01 §7.4).
//! * [`sandbox`]: `no_new_privs` and Landlock (01 §9.3).
//! * [`logging`]: journald, a daily file and stderr.

pub mod images;
pub mod link;
pub mod logging;
pub mod persist;
pub mod publisher;
pub mod sandbox;
pub mod services;

use std::ffi::OsString;
use std::future::Future;
use std::io;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::thread::JoinHandle;

use skarn_panel_proto::BUILD_ID;
use skarn_panel_proto::panel::{ImageId, Service, SkarnHello, ToSkarn};
use tokio::sync::mpsc;

pub use publisher::Publisher;
pub use services::{ServiceCx, ServiceSpec};

/// The program's name, in `--build-info` and the log.
pub const NAME: &str = "skarn-panel-helper";

/// The version Skarn's log shows for this helper (`HelperHello::version`).
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Threads of the blocking pool (01 §7.2): desktop scans, decoding, thumbnails, NVML, `/proc`
/// walks and persistence writes share them.
pub const BLOCKING_THREADS: usize = 4;

/// How the helper ends (01 §3.2). Skarn's policy restarts every exit but [`Exit::CannotRun`]. A
/// panic on the main thread exits with Rust's 101.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exit {
    /// 0: the link reached its end, Skarn said `Shutdown`, a signal arrived, or Skarn died before
    /// the helper could set its death signal.
    Normal = 0,
    /// 1: a fatal error: a protocol error on the link, a runtime that would not start, no `Hello`
    /// in time.
    Fatal = 1,
    /// 2: cannot run here: no valid link, or a Skarn built from another tree.
    CannotRun = 2,
}

impl From<Exit> for ExitCode {
    fn from(exit: Exit) -> Self {
        ExitCode::from(exit as u8)
    }
}

/// The one line `--build-info` prints (contract A6): the build id tells which tree the binary came
/// from. The panel helper has no `test-seams` feature: its seams only replace data sources and are
/// in every build (04 D8), so it always says `no`.
pub fn build_info() -> String {
    format!("{NAME} {VERSION} build={} test-seams=no", BUILD_ID.hex())
}

/// Whether the switch `value` is on: anything but unset, empty, `0`, `false` or `no`, as Skarn
/// reads its own.
fn flag_on(value: Option<&str>) -> bool {
    value.is_some_and(|value| !matches!(value.trim(), "" | "0" | "false" | "no"))
}

// ---------------------------------------------------------------------------------------------
// The environment: seams, directories, buses
// ---------------------------------------------------------------------------------------------

/// The test seams of contract §1.7, read once at start. None grants anything a process of the same
/// user could not do anyway (01 §9.1); a real session sets none of them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Seams {
    /// `SKARN_PANEL_OFFLINE=1`: no network request of any kind.
    pub offline: bool,
    /// `SKARN_PANEL_WEATHER_URL`: the forecast.
    pub weather_url: Option<String>,
    /// `SKARN_PANEL_GEO_URL`: the IP location.
    pub geo_url: Option<String>,
    /// `SKARN_PANEL_GEOCODE_URL`: a place name's coordinates.
    pub geocode_url: Option<String>,
    /// `SKARN_PANEL_RATES_URL`: the currency rates.
    pub rates_url: Option<String>,
    /// `SKARN_PANEL_GPU_STATS`: a command run through `sh -c` per sample, printing
    /// `util,used_mib,total_mib`.
    pub gpu_stats: Option<String>,
    /// `SKARN_PANEL_PROC`: `stat` and `meminfo` come from this directory instead of `/proc`.
    pub proc_dir: Option<PathBuf>,
    /// `SKARN_PANEL_QALC`: the `qalc` binary, or none.
    pub qalc: Option<Qalc>,
    /// `SKARN_PANEL_RFKILL`: a file that stands in for `/dev/rfkill` (05 §2.1,
    /// [`services::rfkill`]).
    pub rfkill: Option<PathBuf>,
    /// `SKARN_PANEL_BT_SYSFS`: a directory that stands in for `/sys/class/bluetooth`.
    pub bt_sysfs: Option<PathBuf>,
    /// `SKARN_PANEL_BACKLIGHT`: a directory that stands in for `/sys/class/backlight`
    /// ([`services::backlight`]).
    pub backlight: Option<PathBuf>,
    /// `SKARN_PANEL_DUMPABLE=1`: keep the process dumpable (and core-dumpable), so that a test
    /// harness or a debugger can read its `/proc/<pid>/environ` ([`sandbox::harden`]).
    pub dumpable: bool,
    /// What was set but refused, for the log once it exists.
    pub refused: Vec<String>,
}

/// `SKARN_PANEL_QALC`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Qalc {
    /// `none`: behave as if `qalc` were not installed.
    None,
    Path(PathBuf),
}

impl Seams {
    /// The seams of this process's environment.
    pub fn from_env() -> Seams {
        Seams::from_vars(|name| std::env::var_os(name))
    }

    /// The seams `var` names. A fixture URL may only be `file://`, `http://127.0.0.1` or
    /// `http://localhost` (a local fixture server), or `https://`; anything else is refused and
    /// named in [`Seams::refused`]. Setting one is what 01's `SKARN_PANEL_TEST_URLS` meant.
    pub fn from_vars(var: impl Fn(&str) -> Option<OsString>) -> Seams {
        let text = |name: &str| {
            var(name)
                .and_then(|value| value.into_string().ok())
                .filter(|value| !value.trim().is_empty())
        };
        let mut seams = Seams {
            offline: flag_on(text("SKARN_PANEL_OFFLINE").as_deref()),
            gpu_stats: text("SKARN_PANEL_GPU_STATS"),
            proc_dir: var("SKARN_PANEL_PROC").filter(|dir| !dir.is_empty()).map(PathBuf::from),
            rfkill: var("SKARN_PANEL_RFKILL")
                .filter(|path| !path.is_empty())
                .map(PathBuf::from),
            bt_sysfs: var("SKARN_PANEL_BT_SYSFS")
                .filter(|dir| !dir.is_empty())
                .map(PathBuf::from),
            backlight: var("SKARN_PANEL_BACKLIGHT")
                .filter(|dir| !dir.is_empty())
                .map(PathBuf::from),
            dumpable: flag_on(text("SKARN_PANEL_DUMPABLE").as_deref()),
            qalc: var("SKARN_PANEL_QALC").filter(|qalc| !qalc.is_empty()).map(|qalc| {
                if qalc == "none" {
                    Qalc::None
                } else {
                    Qalc::Path(PathBuf::from(qalc))
                }
            }),
            ..Seams::default()
        };
        let mut url = |name: &str| {
            let value = text(name)?;
            if fixture_url(&value) {
                Some(value)
            } else {
                seams.refused.push(format!(
                    "{name}={value:?} is not a file://, local http:// or https:// URL; ignored"
                ));
                None
            }
        };
        let weather_url = url("SKARN_PANEL_WEATHER_URL");
        let geo_url = url("SKARN_PANEL_GEO_URL");
        let geocode_url = url("SKARN_PANEL_GEOCODE_URL");
        let rates_url = url("SKARN_PANEL_RATES_URL");
        Seams {
            weather_url,
            geo_url,
            geocode_url,
            rates_url,
            ..seams
        }
    }

    /// Whether any fixture URL is set: the services then accept `http://` for it (01 §13.1).
    pub fn test_urls(&self) -> bool {
        [&self.weather_url, &self.geo_url, &self.geocode_url, &self.rates_url]
            .iter()
            .any(|url| url.is_some())
    }
}

/// Whether `url` is one a seam may name: a file, a fixture server on this machine, or `https`.
fn fixture_url(url: &str) -> bool {
    let Some((scheme, rest)) = url.split_once("://") else {
        return false;
    };
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = host.rsplit_once('@').map_or(host, |(_, host)| host);
    let host = match host.strip_prefix('[') {
        Some(v6) => v6.split(']').next().unwrap_or(""),
        None => host.split(':').next().unwrap_or(""),
    };
    match scheme.to_ascii_lowercase().as_str() {
        "file" => true,
        "https" => !host.is_empty(),
        "http" => matches!(host, "127.0.0.1" | "localhost" | "::1"),
        _ => false,
    }
}

/// Where the helper keeps its files (01 §7.4, contract A17), from `XDG_STATE_HOME`,
/// `XDG_CACHE_HOME` and `XDG_DATA_HOME` or their defaults under `HOME`. The helper writes nowhere
/// else ([`sandbox`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Dirs {
    /// `$XDG_STATE_HOME/skarn`: Skarn's state directory, where the log files are, writable.
    pub state_root: PathBuf,
    /// `$XDG_STATE_HOME/skarn/panel`: `notifications.json`, `favourites.json`, `prefs.json`, the
    /// weather files, `rates.xml`, `clipboard/`.
    pub state: PathBuf,
    /// `$XDG_CACHE_HOME/skarn`, writable.
    pub cache_root: PathBuf,
    /// `$XDG_CACHE_HOME/skarn/panel`: `notif-images/`, `art/`.
    pub cache: PathBuf,
    /// `$XDG_CACHE_HOME/thumbnails`: the freedesktop thumbnail cache (wallpapers).
    pub thumbnails: PathBuf,
    /// `$XDG_DATA_HOME/qalculate`: where `qalc` keeps its exchange rates.
    pub qalculate: PathBuf,
}

impl Dirs {
    /// The directories of this process's environment; `None` when neither the XDG variables nor
    /// `HOME` say where they are.
    pub fn from_env() -> Option<Dirs> {
        Dirs::from_vars(|name| std::env::var_os(name))
    }

    /// The directories `var` names: `$XDG_*_HOME` when absolute, else under `$HOME` (the XDG base
    /// directory specification's rule: a relative value is ignored).
    pub fn from_vars(var: impl Fn(&str) -> Option<OsString>) -> Option<Dirs> {
        let home = var("HOME").map(PathBuf::from).filter(|home| home.is_absolute());
        let base = |name: &str, default: &str| {
            var(name)
                .map(PathBuf::from)
                .filter(|dir| dir.is_absolute())
                .or_else(|| home.as_ref().map(|home| home.join(default)))
        };
        let state_root = base("XDG_STATE_HOME", ".local/state")?.join("skarn");
        let cache_home = base("XDG_CACHE_HOME", ".cache")?;
        let data_home = base("XDG_DATA_HOME", ".local/share")?;
        Some(Dirs {
            state: state_root.join("panel"),
            state_root,
            cache_root: cache_home.join("skarn"),
            cache: cache_home.join("skarn/panel"),
            thumbnails: cache_home.join("thumbnails"),
            qalculate: data_home.join("qalculate"),
        })
    }
}

/// The buses' addresses, decided once by `main` from its environment (as zbus and libdbus decide
/// them) and passed down explicitly, so that nothing in the library ever reaches a bus its caller
/// did not name: the tests give private ones or none.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BusAddresses {
    pub session: Option<String>,
    pub system: Option<String>,
}

impl BusAddresses {
    /// `DBUS_SESSION_BUS_ADDRESS`, else `$XDG_RUNTIME_DIR/bus`; `DBUS_SYSTEM_BUS_ADDRESS`, else the
    /// well-known system socket.
    pub fn from_env() -> BusAddresses {
        let var = |name| {
            std::env::var(name)
                .ok()
                .filter(|value: &String| !value.trim().is_empty())
        };
        BusAddresses {
            session: var("DBUS_SESSION_BUS_ADDRESS").or_else(|| {
                let runtime = std::env::var_os("XDG_RUNTIME_DIR")?;
                Some(format!("unix:path={}", Path::new(&runtime).join("bus").display()))
            }),
            system: var("DBUS_SYSTEM_BUS_ADDRESS").or_else(|| Some("unix:path=/run/dbus/system_bus_socket".to_owned())),
        }
    }
}

/// Everything `serve` needs besides the link and Skarn's `Hello`.
#[derive(Clone, Debug)]
pub struct Environment {
    pub seams: Arc<Seams>,
    pub dirs: Arc<Dirs>,
    pub buses: BusAddresses,
}

// ---------------------------------------------------------------------------------------------
// Threads
// ---------------------------------------------------------------------------------------------

/// The helper's runtime (01 §7.2): tokio on the current thread for the link, the publisher and the
/// services, and a blocking pool of [`BLOCKING_THREADS`]. Built only after the sandbox, so its
/// threads are inside it (contract A28).
pub fn runtime() -> io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(BLOCKING_THREADS)
        .thread_name("skarn-panel-blocking")
        .build()
}

/// Starts a thread of its own for a service whose library is not `Send` (PipeWire's main loop,
/// `panel-pw`, 01 §7.2). Like every thread of the helper it inherits the sandbox, which `main`
/// applied before the first one.
pub fn spawn_thread<T: Send + 'static>(
    name: &str,
    body: impl FnOnce() -> T + Send + 'static,
) -> io::Result<JoinHandle<T>> {
    std::thread::Builder::new().name(name.to_owned()).spawn(body)
}

// ---------------------------------------------------------------------------------------------
// Images
// ---------------------------------------------------------------------------------------------

/// What Skarn says about the images it holds (01 §5.6), answered by [`images::Images::serve`].
#[derive(Debug)]
pub enum ImageNotice {
    /// Skarn evicted these; it would have to ask again.
    Released(Vec<ImageId>),
    /// Skarn needs these again: each is answered with `Image` or `ImageGone`.
    Wanted(Vec<ImageId>),
}

// ---------------------------------------------------------------------------------------------
// Serving
// ---------------------------------------------------------------------------------------------

/// Everything after the sandbox, on the runtime: takes the link, connects the buses and claims the
/// names first, answers Skarn's `Hello`, starts the publisher and the services of `specs`, and
/// serves Skarn's messages until the link ends, Skarn says `Shutdown` or `stop` resolves (a
/// signal). Then the debounced state files are written (at most 1 s) and the exit is returned.
pub async fn serve(
    socket: OwnedFd,
    hello: SkarnHello,
    env: Environment,
    specs: Vec<ServiceSpec>,
    stop: impl Future<Output = ()>,
) -> Exit {
    let link = match skarn_panel_proto::AsyncLink::<_, ToSkarn>::new(socket) {
        Ok(link) => link,
        Err(err) => {
            tracing::error!("cannot use the link to Skarn: {err}");
            return Exit::Fatal;
        }
    };
    let config = Arc::new(hello.config.clone());
    let buses = services::Buses::connect(&env.buses, &config).await;
    let mut compiled = vec![Service::SessionBus, Service::SystemBus];
    compiled.extend(buses.names.keys().copied());
    compiled.extend(specs.iter().map(|spec| spec.service));
    compiled.sort();
    compiled.dedup();
    if !link::answer_hello(&link, compiled).await {
        tracing::info!("Skarn closed the link before the handshake");
        return Exit::Normal;
    }

    let publisher = Publisher::start(link.sender());
    for (service, state) in buses.statuses() {
        publisher.status(service, state);
    }
    let (persist, persist_control) = persist::Persist::new();
    let (image_tx, image_rx) = mpsc::unbounded_channel();
    let images = images::Images::new(publisher.clone(), &hello.held_images);
    tokio::spawn(images.clone().serve(image_rx));
    let shared = services::Shared::new(&hello, env, buses, publisher.clone(), persist, images);
    let router = services::start(specs, &shared);
    let exit = link::dispatch(link, shared, router, image_tx, stop).await;
    persist_control.shutdown(persist::SHUTDOWN_PATIENCE).await;
    exit
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    fn vars(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<OsString> {
        let map: HashMap<String, OsString> = pairs.iter().map(|(k, v)| (k.to_string(), OsString::from(v))).collect();
        move |name| map.get(name).cloned()
    }

    #[test]
    fn build_info_names_the_build() {
        let info = build_info();
        assert_eq!(
            info,
            format!("skarn-panel-helper {VERSION} build={} test-seams=no", BUILD_ID.hex())
        );
    }

    #[test]
    fn seams_are_read_from_their_variables() {
        let seams = Seams::from_vars(vars(&[
            ("SKARN_PANEL_OFFLINE", "1"),
            ("SKARN_PANEL_WEATHER_URL", "file:///fixtures/open-meteo.json"),
            ("SKARN_PANEL_GEO_URL", "http://127.0.0.1:8080/geo"),
            ("SKARN_PANEL_GEOCODE_URL", "http://example.org/geocode"),
            ("SKARN_PANEL_RATES_URL", "https://example.org/rates.xml"),
            ("SKARN_PANEL_GPU_STATS", "echo 1,2,3"),
            ("SKARN_PANEL_PROC", "/tmp/proc"),
            ("SKARN_PANEL_QALC", "none"),
            ("SKARN_PANEL_RFKILL", "/tmp/rfkill"),
            ("SKARN_PANEL_BT_SYSFS", "/tmp/bt"),
            ("SKARN_PANEL_BACKLIGHT", "/tmp/backlight"),
            ("SKARN_PANEL_DUMPABLE", "1"),
        ]));
        assert!(seams.offline);
        assert_eq!(seams.weather_url.as_deref(), Some("file:///fixtures/open-meteo.json"));
        assert_eq!(seams.geo_url.as_deref(), Some("http://127.0.0.1:8080/geo"));
        assert_eq!(seams.geocode_url, None, "a remote http:// URL is refused");
        assert_eq!(seams.refused.len(), 1);
        assert!(
            seams.refused[0].contains("SKARN_PANEL_GEOCODE_URL"),
            "{:?}",
            seams.refused
        );
        assert_eq!(seams.rates_url.as_deref(), Some("https://example.org/rates.xml"));
        assert_eq!(seams.gpu_stats.as_deref(), Some("echo 1,2,3"));
        assert_eq!(seams.proc_dir.as_deref(), Some(Path::new("/tmp/proc")));
        assert_eq!(seams.qalc, Some(Qalc::None));
        assert_eq!(seams.rfkill.as_deref(), Some(Path::new("/tmp/rfkill")));
        assert_eq!(seams.backlight.as_deref(), Some(Path::new("/tmp/backlight")));
        assert_eq!(seams.bt_sysfs.as_deref(), Some(Path::new("/tmp/bt")));
        assert!(seams.dumpable);
        assert!(seams.test_urls());

        let none = Seams::from_vars(vars(&[("SKARN_PANEL_OFFLINE", "0"), ("SKARN_PANEL_QALC", "/opt/qalc")]));
        assert!(!none.offline);
        assert!(!none.dumpable);
        assert_eq!(none.qalc, Some(Qalc::Path("/opt/qalc".into())));
        assert!(!none.test_urls());
        assert_eq!(Seams::from_vars(vars(&[])), Seams::default());
    }

    #[test]
    fn fixture_urls_stay_on_this_machine_unless_https() {
        for good in [
            "file:///x",
            "http://127.0.0.1/x",
            "http://127.0.0.1:9000",
            "http://localhost:1/x?y",
            "http://[::1]:80/",
            "https://api.open-meteo.com/v1",
        ] {
            assert!(fixture_url(good), "{good}");
        }
        for bad in [
            "http://127.0.0.1.example.org/",
            "http://user@evil.org/",
            "http://10.0.0.1/",
            "ftp://127.0.0.1/",
            "127.0.0.1",
            "https://",
        ] {
            assert!(!fixture_url(bad), "{bad}");
        }
    }

    #[test]
    fn dirs_follow_the_xdg_variables_then_home() {
        let dirs = Dirs::from_vars(vars(&[
            ("HOME", "/home/u"),
            ("XDG_STATE_HOME", "/s"),
            ("XDG_CACHE_HOME", "relative/is/ignored"),
        ]))
        .unwrap();
        assert_eq!(dirs.state_root, Path::new("/s/skarn"));
        assert_eq!(dirs.state, Path::new("/s/skarn/panel"));
        assert_eq!(dirs.cache_root, Path::new("/home/u/.cache/skarn"));
        assert_eq!(dirs.cache, Path::new("/home/u/.cache/skarn/panel"));
        assert_eq!(dirs.thumbnails, Path::new("/home/u/.cache/thumbnails"));
        assert_eq!(dirs.qalculate, Path::new("/home/u/.local/share/qalculate"));
        assert_eq!(Dirs::from_vars(vars(&[("XDG_STATE_HOME", "/s")])), None);
    }
}
