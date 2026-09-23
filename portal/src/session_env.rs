//! The portal's part in the session: exporting Skarn's environment, and restarting a frontend
//! left behind by another session.
//!
//! Skarn decides what the session's services must see (`WAYLAND_DISPLAY`,
//! `XDG_CURRENT_DESKTOP`, `DISPLAY` once XWayland runs, the cursor theme) and sends it in
//! `export_environment` batches. The portal has the D-Bus connection, so it applies each batch,
//! to the D-Bus activation environment and to the systemd user manager, and services started
//! from then on find Skarn: the xdg-desktop-portal frontend first of all, which picks its
//! backends by `XDG_CURRENT_DESKTOP`, and xdg-desktop-portal-gtk, whose dialogs must open on
//! Skarn's display. The first batch is applied before the portal claims its name, since a
//! frontend activated for an application may look for the name at once; only while another
//! process owns the name does it wait for the claim, so that a portal that gives up on the name
//! (exit 3) leaves the other session's environment alone.
//!
//! A frontend that already runs keeps what it started with. It reads its routing
//! (`skarn.portal`, and `skarn-portals.conf`, found through `XDG_CURRENT_DESKTOP`; see
//! [`crate::routing`]) once, and copies the backend's ScreenCast `version` once, when it creates
//! its proxy (`MIN (impl, 6)`, `screen-cast.c` of xdg-desktop-portal 1.22). So once the portal
//! owns its name, it looks at the owners of the frontend's name and of xdg-desktop-portal-gtk's,
//! and has systemd restart one that is stale:
//!
//! * its `XDG_CURRENT_DESKTOP` has no `skarn` entry, or its `WAYLAND_DISPLAY` is not the one Skarn
//!   exported, as `/proc/<pid>/environ` shows: it belongs to another session;
//! * or, the frontend only, its public ScreenCast `version` is 0 while the portal serves
//!   ScreenCast: it started while nobody owned the portal's name, and stays at 0 for good;
//! * or, the frontend only, a routing file it reads changed after it started (the file's ctime
//!   against the start in `/proc/<pid>/stat`): it started without the portal's routing, or with
//!   an older one. Such a frontend offers no ScreenCast at all, not version 0, so the criterion
//!   before misses it; since the portal installs its routing at startup ([`crate::routing`]),
//!   this is what has a frontend that started earlier read it.
//!
//! When it started does not count otherwise. A frontend started after an earlier instance of the
//! portal claimed the name is healthy, since its proxies follow the name to each new owner;
//! restarting it whenever the portal restarts would break the portals other applications are
//! using. The routing files change only when they are installed or updated, not when the portal
//! restarts, so their criterion restarts a frontend once. Only systemd restarts anything, and
//! only the unit that runs the stale process: the portal never kills a process, and never
//! activates one of the two services.
//!
//! A frontend that still offers no ScreenCast afterwards, while the portal serves it, gets a
//! warning that names the routing files and where the portal looked for them.

use std::ffi::{OsStr, OsString};
use std::fmt;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::PathBuf;
use std::time::Duration;

use futures_util::StreamExt;
use zbus::Connection;
use zbus::fdo::{self, DBusProxy, PropertiesProxy};
use zbus::names::{BusName, InterfaceName, UniqueName};
use zbus::proxy::CacheProperties;
use zbus::zvariant::{ObjectPath, OwnedObjectPath};

use crate::dbus::{BUS_NAME, PORTAL_PATH, sender};
use crate::routing::{BootTime, Change, Routing};

/// Turns the restart of stale services off: `SKARN_PORTAL_NO_XDP_RESTART=1`.
pub const NO_RESTART_ENV: &str = "SKARN_PORTAL_NO_XDP_RESTART";

/// How long one call may take. The first batch and the restart hold up the portal's start, and
/// Skarn starts its applications after two seconds whether the portal is ready or not.
const CALL_TIMEOUT: Duration = Duration::from_secs(1);

/// How long the portal waits for systemd to finish the restarts before it tells Skarn it is
/// ready, so that the applications Skarn then starts find the new services.
const RESTART_WAIT: Duration = Duration::from_secs(1);

/// How long after unsetting variables in systemd the portal looks whether the bus's forward of
/// the same batch set them empty again ([`unset_again`]): dbus-broker's launcher forwards within
/// a few milliseconds.
const UNSET_RECHECK: Duration = Duration::from_millis(200);

/// The frontend's public ScreenCast interface, and the portal's own.
const PUBLIC_SCREENCAST: &str = "org.freedesktop.portal.ScreenCast";
const IMPL_SCREENCAST: &str = "org.freedesktop.impl.portal.ScreenCast";

/// The systemd user manager, as far as the portal needs it.
#[zbus::proxy(
    interface = "org.freedesktop.systemd1.Manager",
    default_service = "org.freedesktop.systemd1",
    default_path = "/org/freedesktop/systemd1"
)]
trait Systemd {
    /// Sets variables (`NAME=value`) for the units it starts from now on.
    #[zbus(no_autostart)]
    fn set_environment(&self, assignments: &[&str]) -> zbus::Result<()>;

    /// Unsets variables, by name.
    #[zbus(no_autostart)]
    fn unset_environment(&self, names: &[&str]) -> zbus::Result<()>;

    /// The unit that runs a process.
    #[zbus(name = "GetUnitByPID", no_autostart)]
    fn get_unit_by_pid(&self, pid: u32) -> zbus::Result<OwnedObjectPath>;

    /// Restarts a unit if it is running; answers with the job.
    #[zbus(no_autostart)]
    fn try_restart_unit(&self, name: &str, mode: &str) -> zbus::Result<OwnedObjectPath>;

    /// Has systemd send its job signals: it sends them only while someone subscribed.
    #[zbus(no_autostart)]
    fn subscribe(&self) -> zbus::Result<()>;

    #[zbus(no_autostart)]
    fn unsubscribe(&self) -> zbus::Result<()>;

    /// A job ended; `result` is `done` when it did what it was for.
    #[zbus(signal)]
    fn job_removed(&self, id: u32, job: ObjectPath<'_>, unit: &str, result: &str) -> zbus::Result<()>;
}

/// A systemd unit.
#[zbus::proxy(
    interface = "org.freedesktop.systemd1.Unit",
    default_service = "org.freedesktop.systemd1"
)]
trait Unit {
    /// Its name (`xdg-desktop-portal.service`).
    #[zbus(property)]
    fn id(&self) -> zbus::Result<String>;
}

/// Awaits `call` for at most [`CALL_TIMEOUT`], a timeout being one more error. The errors are
/// only logged.
async fn timed<T, E: fmt::Display>(call: impl Future<Output = Result<T, E>>) -> Result<T, String> {
    match tokio::time::timeout(CALL_TIMEOUT, call).await {
        Ok(result) => result.map_err(|err| err.to_string()),
        Err(_) => Err("no answer within a second".into()),
    }
}

/// Whether `name` may be exported: systemd refuses a whole batch for one name that is not a
/// shell variable name (letters, digits and `_`, not starting with a digit).
fn valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|first| first == '_' || first.is_ascii_alphabetic())
        && chars.all(|char| char == '_' || char.is_ascii_alphanumeric())
}

/// The variables of `batch` that may be exported, each once (the last value counts), sorted by
/// name. Invalid names are dropped with a warning.
fn exportable(batch: &[(String, String)]) -> Vec<(&str, &str)> {
    let mut vars = std::collections::BTreeMap::new();
    for (name, value) in batch {
        if valid_name(name) {
            vars.insert(name.as_str(), value.as_str());
        } else {
            tracing::warn!("not exporting {name:?}: not a variable name");
        }
    }
    vars.into_iter().collect()
}

/// The variables to set (`NAME=value`) and to unset (by name): an empty value unsets.
fn assignments<'a>(vars: &[(&'a str, &'a str)]) -> (Vec<String>, Vec<&'a str>) {
    let set = vars
        .iter()
        .filter(|(_, value)| !value.is_empty())
        .map(|(name, value)| format!("{name}={value}"))
        .collect();
    let unset = vars
        .iter()
        .filter(|(_, value)| value.is_empty())
        .map(|(name, _)| *name)
        .collect();
    (set, unset)
}

/// Applies one `export_environment` batch to the session: to the D-Bus activation environment
/// (`UpdateActivationEnvironment`) and to the systemd user manager (`SetEnvironment`). An empty
/// value unsets the variable: `UnsetEnvironment` for systemd, while the D-Bus activation
/// environment, which cannot unset, gets the empty value. A moment later a task makes sure that
/// the bus's own forward to systemd did not set the variable empty again ([`unset_again`]).
///
/// Failures are logged and change nothing else. Without a systemd user manager, which a
/// session need not have, only the D-Bus activation environment is updated.
pub async fn apply(conn: &Connection, batch: &[(String, String)]) {
    let vars = exportable(batch);
    if vars.is_empty() {
        return;
    }
    let (set, unset) = assignments(&vars);
    let described: Vec<String> = vars
        .iter()
        .map(|(name, value)| {
            if value.is_empty() {
                format!("{name} (unset)")
            } else {
                format!("{name}={value}")
            }
        })
        .collect();
    tracing::info!("exporting {}", described.join(" "));

    // D-Bus first. A bus with systemd activation forwards the update to systemd itself, as a
    // SetEnvironment with the empty values set rather than unset, so the portal's own calls to
    // systemd must follow it. dbus-daemon forwards before it answers; dbus-broker answers first
    // and forwards afterwards, which `unset_again` makes up for.
    let activation = async {
        DBusProxy::new(conn)
            .await?
            .update_activation_environment(vars.iter().copied().collect())
            .await
            .map_err(zbus::Error::from)
    };
    if let Err(err) = timed(activation).await {
        tracing::warn!("cannot update the D-Bus activation environment: {err}");
    }

    let systemd = match SystemdProxy::new(conn).await {
        Ok(systemd) => systemd,
        Err(err) => {
            tracing::warn!("cannot reach the systemd user manager: {err}");
            return;
        }
    };
    if !set.is_empty() {
        let set: Vec<&str> = set.iter().map(String::as_str).collect();
        if let Err(err) = timed(systemd.set_environment(&set)).await {
            tracing::warn!("cannot export to the systemd user manager: {err}");
            // Without systemd the unset fails the same way.
            return;
        }
    }
    if !unset.is_empty() {
        match timed(systemd.unset_environment(&unset)).await {
            Ok(()) => {
                let names = unset.iter().map(|name| name.to_string()).collect();
                tokio::spawn(unset_again(conn.clone(), names));
            }
            Err(err) => tracing::warn!("cannot unset variables in the systemd user manager: {err}"),
        }
    }
}

/// Unsets `names` in systemd once more if they came back empty (`NAME=`) after the portal unset
/// them. dbus-broker answers UpdateActivationEnvironment at once, and its launcher forwards the
/// update to systemd afterwards, on a connection of its own: that forward, with the empty values
/// set, can reach systemd after the portal's UnsetEnvironment, and units started later would get
/// an empty `DISPLAY` rather than none. So the portal looks again [`UNSET_RECHECK`] later, on a
/// task of its own, since nothing needs to wait for it. Only exact `NAME=` entries are unset
/// again: a value set meanwhile stays.
async fn unset_again(conn: Connection, names: Vec<String>) {
    tokio::time::sleep(UNSET_RECHECK).await;
    let environment = async {
        PropertiesProxy::builder(&conn)
            .destination("org.freedesktop.systemd1")?
            .path("/org/freedesktop/systemd1")?
            .cache_properties(CacheProperties::No)
            .build()
            .await?
            .get(
                InterfaceName::from_static_str_unchecked("org.freedesktop.systemd1.Manager"),
                "Environment",
            )
            .await
            .map_err(zbus::Error::from)
    };
    let environment = timed(environment)
        .await
        .and_then(|value| Vec::<String>::try_from(value).map_err(|err| err.to_string()));
    let environment = match environment {
        Ok(environment) => environment,
        Err(err) => {
            tracing::debug!("cannot read the systemd user manager's environment: {err}");
            return;
        }
    };
    let empty: Vec<&str> = names
        .iter()
        .map(String::as_str)
        .filter(|name| environment.iter().any(|entry| entry.strip_prefix(name) == Some("=")))
        .collect();
    if empty.is_empty() {
        return;
    }
    tracing::info!(
        "the bus set {} empty in systemd after they were unset; unsetting them again",
        empty.join(" ")
    );
    let unset = async { SystemdProxy::new(&conn).await?.unset_environment(&empty).await };
    if let Err(err) = timed(unset).await {
        tracing::warn!("cannot unset variables in the systemd user manager: {err}");
    }
}

/// The `WAYLAND_DISPLAY` a batch exports, if it exports one.
pub fn exported_display(batch: &[(String, String)]) -> Option<&str> {
    batch
        .iter()
        .rev()
        .find(|(name, _)| name == "WAYLAND_DISPLAY")
        .map(|(_, value)| value.as_str())
        .filter(|display| !display.is_empty())
}

/// A process's environment as `/proc/<pid>/environ` shows it: the one it was started with.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Environ(Vec<(OsString, OsString)>);

impl Environ {
    /// Parses the contents of an `environ` file: `NAME=value` entries, each ended by a NUL. An
    /// entry without `=` or without a name is skipped. The values need not be UTF-8.
    pub fn parse(bytes: &[u8]) -> Self {
        let vars = bytes
            .split(|&byte| byte == 0)
            .filter_map(|entry| {
                let equals = entry.iter().position(|&byte| byte == b'=')?;
                let (name, value) = (&entry[..equals], &entry[equals + 1..]);
                (!name.is_empty()).then(|| (OsString::from_vec(name.to_vec()), OsString::from_vec(value.to_vec())))
            })
            .collect();
        Environ(vars)
    }

    /// The environment process `pid` was started with. Readable for the processes of the same
    /// user.
    pub fn of(pid: u32) -> std::io::Result<Self> {
        std::fs::read(format!("/proc/{pid}/environ")).map(|bytes| Environ::parse(&bytes))
    }

    /// The value of `name`. Of two entries with one name the first counts, as for `getenv`.
    pub fn get(&self, name: &str) -> Option<&OsStr> {
        self.0
            .iter()
            .find(|(var, _)| var == name)
            .map(|(_, value)| value.as_os_str())
    }
}

/// When process `pid` started, at the latest, on the boot clock. `/proc/<pid>/stat` gives the
/// start in clock ticks since the boot, rounded down, so one tick is added: a file that changed
/// after this moment surely changed after the process started, and a file written in the tick
/// the process started in does not make it stale.
pub fn started(pid: u32) -> std::io::Result<BootTime> {
    let stat = std::fs::read(format!("/proc/{pid}/stat"))?;
    start_in_stat(&stat, rustix::param::clock_ticks_per_second())
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidData, "no start time in /proc/<pid>/stat"))
}

/// The start time in the contents of a `/proc/<pid>/stat` file, one tick later (see
/// [`started`]). The start is the 22nd field; the second, the command in parentheses, may hold
/// spaces and parentheses of its own, so the fields are counted from the last `)`.
fn start_in_stat(stat: &[u8], ticks_per_second: u64) -> Option<BootTime> {
    let after_command = stat.iter().rposition(|&byte| byte == b')')? + 1;
    let fields = std::str::from_utf8(&stat[after_command..]).ok()?;
    // The third field (the state) is the first after the command.
    let ticks: u64 = fields.split_ascii_whitespace().nth(22 - 3)?.parse().ok()?;
    if ticks_per_second == 0 {
        return None;
    }
    let ticks = ticks.checked_add(1)?;
    let nanos = (ticks % ticks_per_second) * 1_000_000_000 / ticks_per_second;
    Some(BootTime(
        Duration::from_secs(ticks / ticks_per_second) + Duration::from_nanos(nanos),
    ))
}

/// Whether an `XDG_CURRENT_DESKTOP` value names Skarn: one of its `:`-separated entries is
/// `skarn`, in any case, as Skarn itself decides it.
pub fn names_skarn(desktop: &OsStr) -> bool {
    desktop
        .as_bytes()
        .split(|&byte| byte == b':')
        .any(|entry| entry.eq_ignore_ascii_case(b"skarn"))
}

/// The two services that may have been started for another session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Service {
    /// xdg-desktop-portal, which applications call and which routes their calls to the backends.
    Frontend,
    /// xdg-desktop-portal-gtk, which serves what `skarn-portals.conf` does not route to Skarn
    /// (`default=gtk`).
    Gtk,
}

impl Service {
    pub const ALL: [Service; 2] = [Service::Frontend, Service::Gtk];

    /// The bus name it serves under.
    pub fn bus_name(self) -> &'static str {
        match self {
            Service::Frontend => sender::FRONTEND,
            Service::Gtk => "org.freedesktop.impl.portal.desktop.gtk",
        }
    }

    /// The systemd unit that runs it.
    pub fn unit(self) -> &'static str {
        match self {
            Service::Frontend => "xdg-desktop-portal.service",
            Service::Gtk => "xdg-desktop-portal-gtk.service",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Service::Frontend => "xdg-desktop-portal",
            Service::Gtk => "xdg-desktop-portal-gtk",
        }
    }
}

/// Why a service must be restarted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Stale {
    /// Its `XDG_CURRENT_DESKTOP` (none when unset) has no `skarn` entry: it routes to another
    /// desktop's backends.
    Desktop(Option<String>),
    /// Its `WAYLAND_DISPLAY` (none when unset) is not the one Skarn exported: its dialogs open
    /// elsewhere.
    Display { theirs: Option<String>, ours: String },
    /// Its public ScreenCast `version` is 0: it started while nobody owned the portal's name.
    NoScreenCast,
    /// It started before this routing file was installed or last changed.
    Routing(PathBuf),
}

impl fmt::Display for Stale {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Stale::Desktop(Some(desktop)) => write!(f, "it was started for XDG_CURRENT_DESKTOP={desktop}"),
            Stale::Desktop(None) => f.write_str("it was started without XDG_CURRENT_DESKTOP"),
            Stale::Display {
                theirs: Some(theirs),
                ours,
            } => write!(f, "it was started for WAYLAND_DISPLAY={theirs}, not {ours}"),
            Stale::Display { theirs: None, .. } => f.write_str("it was started without WAYLAND_DISPLAY"),
            Stale::NoScreenCast => write!(
                f,
                "its ScreenCast version is 0, so it started while nobody owned {BUS_NAME}"
            ),
            Stale::Routing(path) => write!(
                f,
                "it started before {} was installed or changed, and reads its routing only when it starts",
                path.display()
            ),
        }
    }
}

/// What the portal found out about the process that owns a service's name.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Owner {
    pub pid: u32,
    /// Its environment; none when `/proc` does not show it, which leaves the environment out of
    /// the judgement.
    pub environ: Option<Environ>,
    /// The frontend's public ScreenCast `version`; none without the interface, when it cannot
    /// be read, and for xdg-desktop-portal-gtk.
    pub screencast: Option<u32>,
    /// When it started, at the latest ([`started`]); none when `/proc` does not show it, which
    /// leaves the routing files out of the judgement, and for xdg-desktop-portal-gtk.
    pub started: Option<BootTime>,
}

impl Owner {
    /// Why the owner must be restarted, if it must: its environment is another session's than
    /// the one whose `WAYLAND_DISPLAY` Skarn exported as `display`, it reports ScreenCast
    /// version 0 while the portal serves ScreenCast (`serving_screencast`), or it started before
    /// `routing`, the last change to a routing file it reads (given for the frontend only).
    /// When it started counts against nothing else.
    pub fn staleness(&self, display: &str, serving_screencast: bool, routing: Option<&Change>) -> Option<Stale> {
        let lossy = |value: &OsStr| value.to_string_lossy().into_owned();
        if let Some(environ) = &self.environ {
            let desktop = environ.get("XDG_CURRENT_DESKTOP");
            if !desktop.is_some_and(names_skarn) {
                return Some(Stale::Desktop(desktop.map(lossy)));
            }
            let theirs = environ.get("WAYLAND_DISPLAY");
            if theirs != Some(OsStr::new(display)) {
                return Some(Stale::Display {
                    theirs: theirs.map(lossy),
                    ours: display.to_owned(),
                });
            }
        }
        if serving_screencast && self.screencast == Some(0) {
            return Some(Stale::NoScreenCast);
        }
        match (routing, self.started) {
            (Some(change), Some(started)) if change.at > started => Some(Stale::Routing(change.path.clone())),
            _ => None,
        }
    }
}

/// The `version` property of `interface` at [`PORTAL_PATH`] of `peer`, a unique name so that
/// nothing is activated. `None` when there is no such interface or it cannot be read.
async fn version_of(conn: &Connection, peer: UniqueName<'_>, interface: &'static str) -> Option<u32> {
    let properties = async {
        PropertiesProxy::builder(conn)
            .destination(peer)?
            .path(PORTAL_PATH)?
            .cache_properties(CacheProperties::No)
            .build()
            .await?
            .get(InterfaceName::from_static_str_unchecked(interface), "version")
            .await
            .map_err(zbus::Error::from)
    };
    match timed(properties).await {
        Ok(value) => u32::try_from(value).ok(),
        Err(err) => {
            tracing::debug!("no {interface} version: {err}");
            None
        }
    }
}

/// Who owns the name of `service`, and what the staleness check needs of that process. `None`
/// when nobody does (it will start with the exported environment) or it cannot be looked at.
async fn owner_of(conn: &Connection, bus: &DBusProxy<'_>, service: Service) -> Option<Owner> {
    let name = BusName::from_static_str(service.bus_name()).ok()?;
    let unique = match tokio::time::timeout(CALL_TIMEOUT, bus.get_name_owner(name)).await {
        Ok(Ok(unique)) => unique,
        Ok(Err(fdo::Error::NameHasNoOwner(_))) => {
            tracing::debug!("{} is not running", service.label());
            return None;
        }
        Ok(Err(err)) => {
            tracing::warn!("cannot find {}: {err}", service.label());
            return None;
        }
        Err(_) => {
            tracing::warn!("cannot find {}: no answer within a second", service.label());
            return None;
        }
    };
    let pid = match timed(bus.get_connection_unix_process_id(unique.as_ref().into())).await {
        Ok(pid) => pid,
        Err(err) => {
            tracing::warn!("cannot find the process of {} ({unique}): {err}", service.label());
            return None;
        }
    };
    let environ = match Environ::of(pid) {
        Ok(environ) => Some(environ),
        Err(err) => {
            tracing::warn!("cannot read the environment of {} (pid {pid}): {err}", service.label());
            None
        }
    };
    let (screencast, started) = match service {
        Service::Frontend => {
            let started = started(pid)
                .inspect_err(|err| tracing::debug!("cannot tell when xdg-desktop-portal (pid {pid}) started: {err}"))
                .ok();
            (version_of(conn, unique.as_ref(), PUBLIC_SCREENCAST).await, started)
        }
        Service::Gtk => (None, None),
    };
    Some(Owner {
        pid,
        environ,
        screencast,
        started,
    })
}

/// Restarts the frontend and xdg-desktop-portal-gtk if they are stale (see the module
/// documentation), waits up to a second for systemd to finish, and warns when the frontend then
/// offers no ScreenCast while the portal serves it. `display` is the `WAYLAND_DISPLAY` Skarn
/// exported; `routing` what the portal found of the routing files at startup (none leaves them
/// out). Called once the portal owns its name.
pub async fn restart_stale(conn: &Connection, display: &str, routing: Option<&Routing>) {
    let bus = match DBusProxy::new(conn).await {
        Ok(bus) => bus,
        Err(err) => {
            tracing::warn!("cannot check the frontend: {err}");
            return;
        }
    };
    // A frontend can only report our ScreenCast version once there is one: before the portal
    // serves ScreenCast, every frontend reports 0.
    let serving_screencast = match conn.unique_name() {
        Some(unique) => version_of(conn, unique.as_ref(), IMPL_SCREENCAST)
            .await
            .is_some_and(|version| version > 0),
        None => false,
    };

    // Only the frontend reads the routing files.
    let change = routing.and_then(Routing::last_change);
    let mut stale = Vec::new();
    // The frontend, when it is not stale.
    let mut frontend = None;
    for service in Service::ALL {
        let Some(owner) = owner_of(conn, &bus, service).await else {
            continue;
        };
        let change = change.as_ref().filter(|_| service == Service::Frontend);
        match owner.staleness(display, serving_screencast, change) {
            Some(reason) => {
                tracing::info!("{} (pid {}) is stale: {reason}", service.label(), owner.pid);
                stale.push((service, owner.pid));
            }
            None => {
                tracing::debug!("{} (pid {}) serves this session", service.label(), owner.pid);
                if service == Service::Frontend {
                    frontend = Some(owner);
                }
            }
        }
    }
    let restarted = if stale.is_empty() {
        Vec::new()
    } else {
        restart(conn, &stale).await
    };
    if !serving_screencast {
        return;
    }
    // The frontend as applications now find it: the one systemd started in place of a stale one
    // (a restart that did not end was warned about), else the one that was there.
    if restarted.contains(&Service::Frontend) {
        frontend = owner_of(conn, &bus, Service::Frontend).await;
    }
    if let Some(frontend) = frontend.filter(|frontend| frontend.screencast.is_none()) {
        no_screencast(&frontend, routing);
    }
}

/// Warns that the frontend offers no ScreenCast while the portal serves it: applications show
/// no way to share the screen. What routes ScreenCast to the portal is the routing files, so the
/// warning says where the portal looked for them and what it found.
fn no_screencast(frontend: &Owner, routing: Option<&Routing>) {
    let desktop = frontend
        .environ
        .as_ref()
        .and_then(|environ| environ.get("XDG_CURRENT_DESKTOP"))
        .map_or_else(|| "unknown".into(), OsStr::to_string_lossy);
    match routing {
        Some(routing) => tracing::warn!(
            "xdg-desktop-portal (pid {}) offers no ScreenCast, so applications cannot share the screen: it \
             routes ScreenCast to the portal only with {} (its XDG_CURRENT_DESKTOP is {desktop}, which must \
             name skarn)",
            frontend.pid,
            routing.describe()
        ),
        None => tracing::warn!(
            "xdg-desktop-portal (pid {}) offers no ScreenCast, so applications cannot share the screen: are \
             skarn.portal and skarn-portals.conf installed? (its XDG_CURRENT_DESKTOP is {desktop})",
            frontend.pid
        ),
    }
}

/// Has systemd restart the units of the `stale` services, each only if it runs the stale
/// process, and waits up to [`RESTART_WAIT`] for the jobs to end. Returns the services whose
/// restart ended as it should.
async fn restart(conn: &Connection, stale: &[(Service, u32)]) -> Vec<Service> {
    let by_hand = || {
        stale
            .iter()
            .map(|(service, _)| service.label())
            .collect::<Vec<_>>()
            .join(" and ")
    };
    let systemd = match SystemdProxy::new(conn).await {
        Ok(systemd) => systemd,
        Err(err) => {
            tracing::warn!(
                "cannot reach the systemd user manager ({err}): restart {} by hand",
                by_hand()
            );
            return Vec::new();
        }
    };
    // Subscribed before any restart is asked for, so that no job's end goes unseen.
    let jobs_removed = async {
        let stream = systemd.receive_job_removed().await?;
        systemd.subscribe().await?;
        zbus::Result::Ok(stream)
    };
    let mut jobs_removed = match timed(jobs_removed).await {
        Ok(stream) => stream,
        Err(err) => {
            tracing::warn!(
                "cannot reach the systemd user manager ({err}): restart {} by hand",
                by_hand()
            );
            return Vec::new();
        }
    };

    let mut jobs = Vec::new();
    for &(service, pid) in stale {
        match unit_of(conn, &systemd, pid).await {
            Ok(unit) if unit == service.unit() => {}
            Ok(unit) => {
                tracing::warn!(
                    "{} (pid {pid}) runs in {unit}, not in {}: restart it by hand",
                    service.label(),
                    service.unit()
                );
                continue;
            }
            Err(err) => {
                tracing::warn!(
                    "cannot find the unit of {} (pid {pid}): {err}; restart it by hand",
                    service.label()
                );
                continue;
            }
        }
        match timed(systemd.try_restart_unit(service.unit(), "replace")).await {
            Ok(job) => {
                tracing::debug!("restarting {} ({job})", service.unit());
                jobs.push((job, service));
            }
            Err(err) => tracing::warn!("cannot restart {}: {err}", service.unit()),
        }
    }

    let mut restarted = Vec::new();
    let deadline = tokio::time::Instant::now() + RESTART_WAIT;
    while !jobs.is_empty() {
        let signal = match tokio::time::timeout_at(deadline, jobs_removed.next()).await {
            Ok(Some(signal)) => signal,
            Ok(None) => break,
            Err(_) => {
                let units: Vec<_> = jobs.iter().map(|(_, service)| service.unit()).collect();
                tracing::warn!("{} still restarting after a second; not waiting", units.join(" and "));
                break;
            }
        };
        let Ok(args) = signal.args() else {
            continue;
        };
        let Some(index) = jobs.iter().position(|(job, _)| job.as_ref() == *args.job()) else {
            continue;
        };
        let (_, service) = jobs.swap_remove(index);
        match *args.result() {
            "done" => {
                tracing::info!("restarted {}", service.unit());
                restarted.push(service);
            }
            result => tracing::warn!("restarting {} ended with {result}", service.unit()),
        }
    }
    if let Err(err) = timed(systemd.unsubscribe()).await {
        tracing::debug!("cannot unsubscribe from systemd: {err}");
    }
    restarted
}

/// The name of the unit systemd runs `pid` in.
async fn unit_of(conn: &Connection, systemd: &SystemdProxy<'_>, pid: u32) -> Result<String, String> {
    let path = timed(systemd.get_unit_by_pid(pid)).await?;
    let id = async {
        UnitProxy::builder(conn)
            .path(path)?
            .cache_properties(CacheProperties::No)
            .build()
            .await?
            .id()
            .await
    };
    timed(id).await
}

#[cfg(test)]
mod tests {
    use std::process::{Command, Stdio};
    use std::time::Instant;

    use super::*;

    fn batch(vars: &[(&str, &str)]) -> Vec<(String, String)> {
        vars.iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect()
    }

    fn environ(vars: &[(&str, &str)]) -> Environ {
        let mut bytes = Vec::new();
        for (name, value) in vars {
            bytes.extend_from_slice(format!("{name}={value}\0").as_bytes());
        }
        Environ::parse(&bytes)
    }

    fn owner(vars: &[(&str, &str)], screencast: Option<u32>) -> Owner {
        Owner {
            pid: 42,
            environ: Some(environ(vars)),
            screencast,
            started: None,
        }
    }

    const SKARNS: [(&str, &str); 2] = [("XDG_CURRENT_DESKTOP", "skarn"), ("WAYLAND_DISPLAY", "wayland-1")];

    #[test]
    fn environ_parses_like_proc_shows_it() {
        let parsed = Environ::parse(b"A=1\0EMPTY=\0NOEQUALS\0=nameless\0B=x=y\0A=2\0\0");
        assert_eq!(parsed.get("A"), Some(OsStr::new("1")), "the first entry counts");
        assert_eq!(parsed.get("EMPTY"), Some(OsStr::new("")));
        assert_eq!(parsed.get("B"), Some(OsStr::new("x=y")));
        assert_eq!(parsed.get("NOEQUALS"), None);
        assert_eq!(parsed.get(""), None);
        assert_eq!(parsed.get("C"), None);
        // Without the final NUL, and with bytes that are not UTF-8.
        let parsed = Environ::parse(b"A=\xff\xfe\0B=2");
        assert_eq!(parsed.get("A").map(OsStr::as_bytes), Some(&b"\xff\xfe"[..]));
        assert_eq!(parsed.get("B"), Some(OsStr::new("2")));
        assert_eq!(Environ::parse(b""), Environ::default());
    }

    /// A real process's environment, read from /proc: the one it was started with.
    #[test]
    fn environ_of_a_process() {
        let mut child = Command::new("sleep")
            .arg("30")
            .env_clear()
            .env("XDG_CURRENT_DESKTOP", "GNOME:skarn")
            .env("WAYLAND_DISPLAY", "wayland-1")
            .stdin(Stdio::null())
            .spawn()
            .expect("sleep");
        // spawn returns once the child's execve released the parent, which it does before it
        // sets the new program's environment up: /proc may show none for a moment then.
        let deadline = Instant::now() + Duration::from_secs(10);
        let read = loop {
            let read = Environ::of(child.id());
            if read.as_ref().is_ok_and(|read| read.0.is_empty()) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(1));
                continue;
            }
            break read;
        };
        child.kill().unwrap();
        child.wait().unwrap();
        let read = read.unwrap();
        assert_eq!(read.get("XDG_CURRENT_DESKTOP"), Some(OsStr::new("GNOME:skarn")));
        assert_eq!(read.get("WAYLAND_DISPLAY"), Some(OsStr::new("wayland-1")));
        assert_eq!(read.get("HOME"), None);
        // It started before anything the portal did, and is healthy all the same.
        let owner = Owner {
            pid: child.id(),
            environ: Some(read),
            screencast: Some(6),
            started: None,
        };
        assert_eq!(owner.staleness("wayland-1", true, None), None);
    }

    #[test]
    fn skarn_is_one_entry_of_the_desktop() {
        for yes in ["skarn", "SKARN", "Skarn", "GNOME:skarn", "skarn:GNOME", "a::skarn:"] {
            assert!(names_skarn(OsStr::new(yes)), "{yes:?}");
        }
        for no in ["", "KDE", "skarnish", "GNOME;skarn", " skarn", "sk:arn"] {
            assert!(!names_skarn(OsStr::new(no)), "{no:?}");
        }
    }

    #[test]
    fn another_desktop_is_stale() {
        assert_eq!(
            owner(
                &[("XDG_CURRENT_DESKTOP", "KDE"), ("WAYLAND_DISPLAY", "wayland-1")],
                Some(6)
            )
            .staleness("wayland-1", true, None),
            Some(Stale::Desktop(Some("KDE".into())))
        );
        assert_eq!(
            owner(&[("WAYLAND_DISPLAY", "wayland-1")], Some(6)).staleness("wayland-1", true, None),
            Some(Stale::Desktop(None))
        );
        // Another desktop listing Skarn among its names is Skarn's.
        assert_eq!(
            owner(
                &[("XDG_CURRENT_DESKTOP", "sway:Skarn"), ("WAYLAND_DISPLAY", "wayland-1")],
                Some(6)
            )
            .staleness("wayland-1", true, None),
            None
        );
    }

    #[test]
    fn another_display_is_stale() {
        assert_eq!(
            owner(
                &[("XDG_CURRENT_DESKTOP", "skarn"), ("WAYLAND_DISPLAY", "wayland-0")],
                Some(6)
            )
            .staleness("wayland-1", true, None),
            Some(Stale::Display {
                theirs: Some("wayland-0".into()),
                ours: "wayland-1".into()
            })
        );
        assert_eq!(
            owner(&[("XDG_CURRENT_DESKTOP", "skarn")], Some(6)).staleness("wayland-1", true, None),
            Some(Stale::Display {
                theirs: None,
                ours: "wayland-1".into()
            })
        );
    }

    #[test]
    fn screencast_version_0_is_stale_while_the_portal_serves_screencast() {
        assert_eq!(
            owner(&SKARNS, Some(0)).staleness("wayland-1", true, None),
            Some(Stale::NoScreenCast)
        );
        // Before the portal serves ScreenCast, every frontend reports 0.
        assert_eq!(owner(&SKARNS, Some(0)).staleness("wayland-1", false, None), None);
        // Any version but 0 is ours: the frontend follows the name to each new owner.
        for version in [1, 5, 6] {
            assert_eq!(owner(&SKARNS, Some(version)).staleness("wayland-1", true, None), None);
        }
        // Without the interface (not routed to Skarn, or xdg-desktop-portal-gtk) only the
        // environment counts.
        assert_eq!(owner(&SKARNS, None).staleness("wayland-1", true, None), None);
        // The environment is judged first.
        assert!(matches!(
            owner(&[("XDG_CURRENT_DESKTOP", "KDE")], Some(0)).staleness("wayland-1", true, None),
            Some(Stale::Desktop(_))
        ));
    }

    #[test]
    fn an_unreadable_environment_is_not_judged() {
        let unknown = Owner {
            pid: 42,
            environ: None,
            screencast: Some(6),
            started: None,
        };
        assert_eq!(unknown.staleness("wayland-1", true, None), None);
        let unknown = Owner {
            screencast: Some(0),
            ..unknown
        };
        assert_eq!(unknown.staleness("wayland-1", true, None), Some(Stale::NoScreenCast));
    }

    /// A frontend that started before a routing file it reads changed has not seen it.
    #[test]
    fn a_routing_file_changed_after_the_start_makes_the_frontend_stale() {
        let path = PathBuf::from("/home/u/.local/share/xdg-desktop-portal/skarn-portals.conf");
        let change = |millis| Change {
            path: path.clone(),
            at: BootTime(Duration::from_millis(millis)),
        };
        let frontend = Owner {
            started: Some(BootTime(Duration::from_secs(100))),
            ..owner(&SKARNS, None)
        };
        assert_eq!(
            frontend.staleness("wayland-1", true, Some(&change(100_001))),
            Some(Stale::Routing(path.clone()))
        );
        // FileChooser and GlobalShortcuts are routed by the same files.
        assert_eq!(
            frontend.staleness("wayland-1", false, Some(&change(100_001))),
            Some(Stale::Routing(path.clone()))
        );
        // A file changed before it started, or in its last tick, it has read.
        for millis in [100_000, 99_000, 0] {
            assert_eq!(frontend.staleness("wayland-1", true, Some(&change(millis))), None);
        }
        // Without a change or a start there is nothing to compare.
        assert_eq!(frontend.staleness("wayland-1", true, None), None);
        let unknown = Owner {
            started: None,
            ..frontend.clone()
        };
        assert_eq!(unknown.staleness("wayland-1", true, Some(&change(100_001))), None);
        // The environment and the version come first.
        let elsewhere = Owner {
            environ: Some(environ(&[("XDG_CURRENT_DESKTOP", "KDE")])),
            ..frontend.clone()
        };
        assert!(matches!(
            elsewhere.staleness("wayland-1", true, Some(&change(100_001))),
            Some(Stale::Desktop(_))
        ));
        let version_0 = Owner {
            screencast: Some(0),
            ..frontend
        };
        assert_eq!(
            version_0.staleness("wayland-1", true, Some(&change(100_001))),
            Some(Stale::NoScreenCast)
        );
    }

    /// The start is the 22nd field, counted after the command, whatever its name holds.
    #[test]
    fn the_start_in_proc_stat() {
        let stat = b"4242 (a (b) c) S 1 4242 4242 0 -1 4194560 100 0 0 0 1 2 0 0 20 0 1 0 12345 1000 100 184467";
        // 12345 ticks, one tick later.
        assert_eq!(start_in_stat(stat, 100), Some(BootTime(Duration::from_millis(123_460))));
        assert_eq!(start_in_stat(stat, 250), Some(BootTime(Duration::from_millis(49_384))));
        assert_eq!(start_in_stat(b"4242 (sleep) S 1 4242", 100), None);
        assert_eq!(start_in_stat(b"no command", 100), None);
        assert_eq!(start_in_stat(stat, 0), None);
    }

    /// A real process started between two readings of the boot clock, and /proc says so to
    /// the tick.
    #[test]
    fn the_start_of_a_process() {
        let before = BootTime::now();
        let mut child = Command::new("sleep")
            .arg("30")
            .stdin(Stdio::null())
            .spawn()
            .expect("sleep");
        let after = BootTime::now();
        let read = started(child.id());
        child.kill().unwrap();
        child.wait().unwrap();
        let read = read.unwrap();
        let tick = Duration::from_nanos(1_000_000_000 / rustix::param::clock_ticks_per_second());
        assert!(read > before, "{read:?} {before:?}");
        assert!(read.0 <= after.0 + tick, "{read:?} {after:?}");
    }

    #[test]
    fn batches_become_assignments() {
        let batch = batch(&[
            ("WAYLAND_DISPLAY", "wayland-1"),
            ("DISPLAY", ""),
            ("bad name", "x"),
            ("1ST", "x"),
            ("A=B", "x"),
            ("", "x"),
            ("XCURSOR_SIZE", "24"),
            ("XCURSOR_SIZE", "32"),
            ("_OK_9", "a b=c"),
        ]);
        let vars = exportable(&batch);
        assert_eq!(
            vars,
            [
                ("DISPLAY", ""),
                ("WAYLAND_DISPLAY", "wayland-1"),
                ("XCURSOR_SIZE", "32"),
                ("_OK_9", "a b=c")
            ]
        );
        let (set, unset) = assignments(&vars);
        assert_eq!(set, ["WAYLAND_DISPLAY=wayland-1", "XCURSOR_SIZE=32", "_OK_9=a b=c"]);
        assert_eq!(unset, ["DISPLAY"]);
    }

    #[test]
    fn the_exported_display() {
        assert_eq!(
            exported_display(&batch(&[
                ("XDG_CURRENT_DESKTOP", "skarn"),
                ("WAYLAND_DISPLAY", "wayland-2")
            ])),
            Some("wayland-2")
        );
        assert_eq!(exported_display(&batch(&[("XDG_CURRENT_DESKTOP", "skarn")])), None);
        assert_eq!(exported_display(&batch(&[("WAYLAND_DISPLAY", "")])), None);
        assert_eq!(exported_display(&[]), None);
    }

    #[test]
    fn reasons_read_well() {
        assert_eq!(
            Stale::Desktop(Some("KDE".into())).to_string(),
            "it was started for XDG_CURRENT_DESKTOP=KDE"
        );
        assert_eq!(
            Stale::Display {
                theirs: Some("wayland-0".into()),
                ours: "wayland-1".into()
            }
            .to_string(),
            "it was started for WAYLAND_DISPLAY=wayland-0, not wayland-1"
        );
        assert_eq!(
            Stale::Routing("/usr/share/xdg-desktop-portal/skarn-portals.conf".into()).to_string(),
            "it started before /usr/share/xdg-desktop-portal/skarn-portals.conf was installed or changed, and \
             reads its routing only when it starts"
        );
    }
}
