//! The session environment and the restart of stale frontends (D36, D38) on a private bus.
//!
//! A fake systemd user manager records what the portal asks of it and ends restart jobs when
//! the test says so. Fake frontends and xdg-desktop-portal-gtk run in processes of their own
//! (this test binary, see [`fake_service_process`]), so that the portal reads the environment
//! they were given from /proc. A bus that activates a service writing down the environment it
//! was started with shows the D-Bus activation environment. Neither the user's session bus nor
//! their systemd is ever reached.

mod common;

use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::*;
use tokio::sync::mpsc;
use xdg_desktop_portal_skarn::Exit;
use xdg_desktop_portal_skarn::dbus::{BUS_NAME, Config, PORTAL_PATH};
use xdg_desktop_portal_skarn::media::api::MediaEvent;
use xdg_desktop_portal_skarn::routing::{self, Locations};
use xdg_desktop_portal_skarn::session_env::Service;
use zbus::fdo;
use zbus::names::BusName;
use zbus::zvariant::{ObjectPath, OwnedObjectPath};
use zbus::{Connection, interface};

/// The display Skarn exports in these tests.
const DISPLAY: &str = "wayland-7";

/// The environment of a frontend started for this session.
const OURS: [(&str, &str); 2] = [("XDG_CURRENT_DESKTOP", "skarn"), ("WAYLAND_DISPLAY", DISPLAY)];

/// What a [`fake_service_process`] learns from its environment: the name to own, the bus, and
/// the public ScreenCast version to report (none: no ScreenCast interface).
const OWN_ENV: &str = "SKARN_TEST_OWN";
const BUS_ENV: &str = "SKARN_TEST_BUS";
const SCREENCAST_ENV: &str = "SKARN_TEST_SCREENCAST_VERSION";

const SYSTEMD: &str = "org.freedesktop.systemd1";
const SYSTEMD_PATH: &str = "/org/freedesktop/systemd1";
const MANAGER: &str = "org.freedesktop.systemd1.Manager";

fn batch(vars: &[(&str, &str)]) -> Vec<(String, String)> {
    vars.iter()
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect()
}

/// A test portal's configuration: any sender, the restart on, and `environment` as Skarn's
/// first batch.
fn session_config(environment: &[(&str, &str)]) -> Config {
    Config {
        allow_any_sender: true,
        environment: batch(environment),
        restart_stale_frontend: true,
        ..Config::default()
    }
}

/// The first batch Skarn sends.
const FIRST_BATCH: [(&str, &str); 4] = [
    ("WAYLAND_DISPLAY", DISPLAY),
    ("XDG_CURRENT_DESKTOP", "skarn"),
    ("XDG_SESSION_DESKTOP", "skarn"),
    ("XDG_SESSION_TYPE", "wayland"),
];

/// The first batch as the fake systemd sees it: set, sorted by name, before the name is owned.
fn first_batch_set() -> Call {
    Call::Set(
        vec![
            format!("WAYLAND_DISPLAY={DISPLAY}"),
            "XDG_CURRENT_DESKTOP=skarn".into(),
            "XDG_SESSION_DESKTOP=skarn".into(),
            "XDG_SESSION_TYPE=wayland".into(),
        ],
        false,
    )
}

/// The assignments of the first batch, sorted by name.
fn first_batch_set_names() -> Vec<String> {
    match first_batch_set() {
        Call::Set(assignments, _) => assignments,
        call => unreachable!("{call:?}"),
    }
}

/// A call the fake systemd received.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Call {
    /// `SetEnvironment`, and whether the portal owned its name at the time.
    Set(Vec<String>, bool),
    Unset(Vec<String>),
    Subscribe,
    Unsubscribe,
    UnitByPid(u32),
    /// `TryRestartUnit`, answered with `job`.
    TryRestart {
        unit: String,
        mode: String,
        job: String,
    },
}

/// The object path systemd gives a unit (`xdg-desktop-portal.service` →
/// `…/unit/xdg_2ddesktop_2dportal_2eservice`).
fn unit_path(unit: &str) -> OwnedObjectPath {
    let escaped: String = unit
        .bytes()
        .map(|byte| match byte {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' => char::from(byte).to_string(),
            byte => format!("_{byte:02x}"),
        })
        .collect();
    OwnedObjectPath::try_from(format!("{SYSTEMD_PATH}/unit/{escaped}")).unwrap()
}

struct Manager {
    calls: mpsc::UnboundedSender<Call>,
    /// The unit that runs each process.
    units: Arc<Mutex<HashMap<u32, String>>>,
    jobs: AtomicU32,
    /// What units started now would get, as `NAME=value` entries.
    environment: Arc<Mutex<Vec<String>>>,
}

/// Sets `assignment` (`NAME=value`) in `environment`, replacing an entry of that name.
fn assign(environment: &Mutex<Vec<String>>, assignment: &str) {
    let name = assignment.split_once('=').unwrap().0;
    let mut environment = environment.lock().unwrap();
    environment.retain(|entry| entry.split_once('=').unwrap().0 != name);
    environment.push(assignment.to_owned());
}

#[interface(name = "org.freedesktop.systemd1.Manager")]
impl Manager {
    async fn set_environment(&self, #[zbus(connection)] conn: &Connection, assignments: Vec<String>) {
        let claimed = fdo::DBusProxy::new(conn)
            .await
            .unwrap()
            .name_has_owner(BusName::from_static_str(BUS_NAME).unwrap())
            .await
            .unwrap();
        for assignment in &assignments {
            assign(&self.environment, assignment);
        }
        let _ = self.calls.send(Call::Set(assignments, claimed));
    }

    async fn unset_environment(&self, names: Vec<String>) {
        self.environment
            .lock()
            .unwrap()
            .retain(|entry| !names.iter().any(|name| entry.split_once('=').unwrap().0 == name));
        let _ = self.calls.send(Call::Unset(names));
    }

    #[zbus(property)]
    fn environment(&self) -> Vec<String> {
        self.environment.lock().unwrap().clone()
    }

    async fn subscribe(&self) {
        let _ = self.calls.send(Call::Subscribe);
    }

    async fn unsubscribe(&self) {
        let _ = self.calls.send(Call::Unsubscribe);
    }

    #[zbus(name = "GetUnitByPID")]
    async fn get_unit_by_pid(&self, pid: u32) -> fdo::Result<OwnedObjectPath> {
        let _ = self.calls.send(Call::UnitByPid(pid));
        let units = self.units.lock().unwrap();
        let unit = units
            .get(&pid)
            .ok_or_else(|| fdo::Error::Failed(format!("PID {pid} does not belong to any loaded unit.")))?;
        Ok(unit_path(unit))
    }

    async fn try_restart_unit(&self, name: String, mode: String) -> OwnedObjectPath {
        let id = self.jobs.fetch_add(1, Ordering::Relaxed) + 1;
        let job = format!("{SYSTEMD_PATH}/job/{id}");
        let _ = self.calls.send(Call::TryRestart {
            unit: name,
            mode,
            job: job.clone(),
        });
        OwnedObjectPath::try_from(job).unwrap()
    }
}

struct Unit {
    id: String,
}

#[interface(name = "org.freedesktop.systemd1.Unit")]
impl Unit {
    #[zbus(property)]
    fn id(&self) -> String {
        self.id.clone()
    }
}

/// A systemd user manager that records every call and restarts nothing by itself.
struct FakeSystemd {
    conn: Connection,
    calls: mpsc::UnboundedReceiver<Call>,
    units: Arc<Mutex<HashMap<u32, String>>>,
    environment: Arc<Mutex<Vec<String>>>,
}

impl FakeSystemd {
    async fn start(bus: &PrivateBus) -> Self {
        let conn = bus.connect().await;
        let (tx, calls) = mpsc::unbounded_channel();
        let units = Arc::new(Mutex::new(HashMap::new()));
        let environment = Arc::new(Mutex::new(Vec::new()));
        let manager = Manager {
            calls: tx,
            units: units.clone(),
            jobs: AtomicU32::new(0),
            environment: environment.clone(),
        };
        conn.object_server().at(SYSTEMD_PATH, manager).await.unwrap();
        conn.request_name(SYSTEMD).await.unwrap();
        FakeSystemd {
            conn,
            calls,
            units,
            environment,
        }
    }

    /// Sets `assignment` (`NAME=value`) as someone other than the portal would: without a call
    /// the test hears of.
    fn assign(&self, assignment: &str) {
        assign(&self.environment, assignment);
    }

    /// What units started now would get.
    fn environment(&self) -> Vec<String> {
        self.environment.lock().unwrap().clone()
    }

    /// Has `unit` run process `pid`.
    async fn runs(&self, pid: u32, unit: &str) {
        self.units.lock().unwrap().insert(pid, unit.into());
        let unit = Unit { id: unit.into() };
        let path = unit_path(&unit.id);
        self.conn.object_server().at(path, unit).await.unwrap();
    }

    /// The next call.
    async fn call(&mut self) -> Call {
        within("a call to systemd", self.calls.recv()).await.unwrap()
    }

    /// The calls received so far.
    fn received(&mut self) -> Vec<Call> {
        std::iter::from_fn(|| self.calls.try_recv().ok()).collect()
    }

    /// Ends restart `job` of `unit` with `result`.
    async fn finish(&self, job: &str, unit: &str, result: &str) {
        let id: u32 = job.rsplit('/').next().unwrap().parse().unwrap();
        self.conn
            .emit_signal(
                None::<BusName<'_>>,
                SYSTEMD_PATH,
                MANAGER,
                "JobRemoved",
                &(id, ObjectPath::try_from(job).unwrap(), unit, result),
            )
            .await
            .unwrap();
    }
}

/// Stops `portal` as SIGTERM does and waits until the bus has let its name go, as it has once
/// the process of a portal that exited is gone. The bus notices a connection that closed in its
/// own time: a portal started right after the last one dropped its connection may still find
/// the name taken, and then exports the first batch only once it claimed the name.
async fn stop_and_let_go(mut portal: TestPortal, systemd: &FakeSystemd) {
    portal.stop();
    assert_eq!(portal.exit().await, Exit::Normal);
    drop(portal);
    let bus = fdo::DBusProxy::new(&systemd.conn).await.unwrap();
    let name = BusName::from_static_str(BUS_NAME).unwrap();
    let deadline = Instant::now() + PATIENCE;
    while bus.name_has_owner(name.clone()).await.unwrap() {
        assert!(Instant::now() < deadline, "the stopped portal kept its name");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// Expects the portal to ask for a restart of `unit` next, and returns the job.
async fn restart_of(systemd: &mut FakeSystemd, unit: &str) -> String {
    match systemd.call().await {
        Call::TryRestart {
            unit: restarted,
            mode,
            job,
        } => {
            assert_eq!((restarted.as_str(), mode.as_str()), (unit, "replace"));
            job
        }
        call => panic!("expected the restart of {unit}, got {call:?}"),
    }
}

/// The public ScreenCast interface of a fake frontend.
struct PublicScreenCast {
    version: u32,
}

#[interface(name = "org.freedesktop.portal.ScreenCast")]
impl PublicScreenCast {
    #[zbus(property, name = "version")]
    fn version(&self) -> u32 {
        self.version
    }
}

/// Not a test of its own: the body of a [`FakeService`], which runs this binary with only this
/// function selected and `SKARN_TEST_OWN` set. Returns at once in a normal test run.
#[test]
fn fake_service_process() {
    let Ok(name) = std::env::var(OWN_ENV) else {
        return;
    };
    let address = std::env::var(BUS_ENV).unwrap();
    let screencast: Option<u32> = std::env::var(SCREENCAST_ENV)
        .ok()
        .map(|version| version.parse().unwrap());
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let conn = zbus::connection::Builder::address(address.as_str())
            .unwrap()
            .build()
            .await
            .unwrap();
        if let Some(version) = screencast {
            conn.object_server()
                .at(PORTAL_PATH, PublicScreenCast { version })
                .await
                .unwrap();
        }
        conn.request_name(name).await.unwrap();
        // Until the test closes stdin or kills the process.
        tokio::task::spawn_blocking(|| std::io::stdin().read_to_end(&mut Vec::new()))
            .await
            .unwrap()
            .unwrap();
    });
}

/// A fake frontend or xdg-desktop-portal-gtk in a process of its own, stopped when dropped.
struct FakeService {
    child: Child,
}

impl FakeService {
    /// Starts one that owns `service`'s name on `bus`, with `vars` as its whole environment, and
    /// a public ScreenCast interface of `screencast`'s version if given. Returns once it owns
    /// the name.
    async fn start(bus: &PrivateBus, service: Service, vars: &[(&str, &str)], screencast: Option<u32>) -> Self {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args(["fake_service_process", "--exact", "--quiet", "--test-threads=1"])
            .env_clear()
            .envs(vars.iter().copied())
            .env(OWN_ENV, service.bus_name())
            .env(BUS_ENV, bus.address())
            .stdin(Stdio::piped())
            .stdout(Stdio::null());
        if let Some(version) = screencast {
            command.env(SCREENCAST_ENV, version.to_string());
        }
        let fake = FakeService {
            child: command.spawn().unwrap(),
        };
        let client = bus.connect().await;
        let bus_proxy = fdo::DBusProxy::new(&client).await.unwrap();
        let name = BusName::from_static_str(service.bus_name()).unwrap();
        let deadline = Instant::now() + PATIENCE;
        while bus_proxy.get_connection_unix_process_id(name.clone()).await.ok() != Some(fake.pid()) {
            assert!(
                Instant::now() < deadline,
                "the fake {} did not start",
                service.bus_name()
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        fake
    }

    fn pid(&self) -> u32 {
        self.child.id()
    }
}

impl Drop for FakeService {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A service directory with `org.skarn.test.EnvDump`, whose process writes the environment it
/// was activated with to a file, takes its name for a moment on the bus that activated it
/// (`DBUS_STARTER_ADDRESS`, with `dbus-send`, which comes with `dbus-daemon`) so that the
/// activation succeeds, and exits.
struct EnvDump {
    dir: tempfile::TempDir,
}

impl EnvDump {
    const NAME: &str = "org.skarn.test.EnvDump";

    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let dump = dir.path().join("env");
        std::fs::create_dir(dir.path().join("services")).unwrap();
        std::fs::write(
            dir.path().join("services").join(format!("{}.service", Self::NAME)),
            format!(
                "[D-BUS Service]\nName={name}\nExec=/bin/sh -c 'env > {dump} && exec dbus-send \
                 --bus=\"$DBUS_STARTER_ADDRESS\" --print-reply --dest=org.freedesktop.DBus /org/freedesktop/DBus \
                 org.freedesktop.DBus.RequestName string:{name} uint32:4 > /dev/null'\n",
                name = Self::NAME,
                dump = dump.display()
            ),
        )
        .unwrap();
        EnvDump { dir }
    }

    fn services(&self) -> PathBuf {
        self.dir.path().join("services")
    }

    fn dump(&self) -> PathBuf {
        self.dir.path().join("env")
    }

    /// The environment a service activated on `client`'s bus now gets, as `NAME=value` lines.
    async fn activation_environment(&self, client: &Connection) -> Vec<String> {
        let _ = std::fs::remove_file(self.dump());
        let started = fdo::DBusProxy::new(client)
            .await
            .unwrap()
            .start_service_by_name(Self::NAME.try_into().unwrap(), 0)
            .await;
        started.expect("the dump service did not start");
        read_lines(&self.dump())
    }
}

fn read_lines(path: &Path) -> Vec<String> {
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect()
}

/// Every batch goes to D-Bus activation and to systemd, the first one before the name is
/// claimed; an empty value unsets the variable in systemd and is exported empty to D-Bus
/// activation, which cannot unset.
#[tokio::test]
async fn batches_reach_dbus_activation_and_systemd() {
    let dump = EnvDump::new();
    let bus = PrivateBus::with_services(&dump.services());
    let client = bus.connect().await;
    let mut systemd = FakeSystemd::start(&bus).await;
    let mut first = FIRST_BATCH.to_vec();
    first.push(("DISPLAY", ""));
    let mut portal = TestPortal::new(&bus, session_config(&first)).await;
    portal.start().await;

    assert_eq!(
        systemd.received(),
        [first_batch_set(), Call::Unset(vec!["DISPLAY".into()])]
    );
    let env = dump.activation_environment(&client).await;
    for var in [
        format!("WAYLAND_DISPLAY={DISPLAY}"),
        "XDG_CURRENT_DESKTOP=skarn".into(),
        "XDG_SESSION_DESKTOP=skarn".into(),
        "XDG_SESSION_TYPE=wayland".into(),
        "DISPLAY=".into(),
    ] {
        assert!(env.contains(&var), "{var} is not in {env:?}");
    }

    // A later batch: XWayland is ready, the cursor theme is back to the default.
    portal.media.emit(MediaEvent::Environment(batch(&[
        ("DISPLAY", ":3"),
        ("XCURSOR_THEME", ""),
    ])));
    assert_eq!(systemd.call().await, Call::Set(vec!["DISPLAY=:3".into()], true));
    assert_eq!(systemd.call().await, Call::Unset(vec!["XCURSOR_THEME".into()]));
    let env = dump.activation_environment(&client).await;
    assert!(env.contains(&"DISPLAY=:3".to_owned()), "{env:?}");
    assert!(env.contains(&"XCURSOR_THEME=".to_owned()), "{env:?}");
    assert!(env.contains(&format!("WAYLAND_DISPLAY={DISPLAY}")), "{env:?}");
}

/// A portal whose name another live instance owns (another Skarn session of the same user)
/// exports nothing before it gives up with exit 3: the activation environment belongs to that
/// session, whose services would otherwise open on this one's display. One whose name is freed
/// during the retries (a previous instance still exiting) exports the first batch once it owns
/// the name, before `ready`.
#[tokio::test]
async fn a_taken_name_holds_the_first_batch_back_until_it_is_claimed() {
    let dump = EnvDump::new();
    let bus = PrivateBus::with_services(&dump.services());
    let client = bus.connect().await;
    let holder = bus.connect().await;
    holder.request_name(BUS_NAME).await.unwrap();
    let mut systemd = FakeSystemd::start(&bus).await;
    let ours = format!("WAYLAND_DISPLAY={DISPLAY}");

    let mut portal = TestPortal::new(&bus, session_config(&FIRST_BATCH)).await;
    portal.run();
    assert_eq!(portal.exit().await, Exit::NameTaken);
    assert_eq!(systemd.received(), []);
    let env = dump.activation_environment(&client).await;
    assert!(!env.contains(&ours), "the exit-3 portal exported: {env:?}");
    drop(portal);

    let mut portal = TestPortal::new(&bus, session_config(&FIRST_BATCH)).await;
    portal.run();
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert_eq!(systemd.received(), [], "exported while the name was taken");
    holder.release_name(BUS_NAME).await.unwrap();
    portal.ready().await;
    assert_eq!(systemd.received(), [Call::Set(first_batch_set_names(), true)]);
    let env = dump.activation_environment(&client).await;
    assert!(env.contains(&ours), "{env:?}");
}

/// dbus-broker answers UpdateActivationEnvironment at once, and its launcher forwards the update
/// to systemd later, on a connection of its own, as a SetEnvironment with the unset variables set
/// empty. When that forward arrives after the portal's UnsetEnvironment, systemd keeps `DISPLAY=`
/// rather than no DISPLAY, and units started later believe there is an X server. The portal
/// looks again a moment later and unsets such a variable once more; one that has a real value by
/// then is left alone.
#[tokio::test]
async fn an_unset_overtaken_by_the_buss_own_forward_is_repeated() {
    let bus = PrivateBus::start();
    let mut systemd = FakeSystemd::start(&bus).await;
    let mut first = FIRST_BATCH.to_vec();
    first.extend([("DISPLAY", ""), ("XCURSOR_THEME", "")]);
    let mut portal = TestPortal::new(&bus, session_config(&first)).await;
    portal.run();
    assert_eq!(systemd.call().await, first_batch_set());
    assert_eq!(
        systemd.call().await,
        Call::Unset(vec!["DISPLAY".into(), "XCURSOR_THEME".into()])
    );
    // The bus's forward, late; and a cursor theme someone set meanwhile.
    systemd.assign("DISPLAY=");
    systemd.assign("XCURSOR_THEME=Adwaita");
    assert_eq!(systemd.call().await, Call::Unset(vec!["DISPLAY".into()]));
    portal.ready().await;
    let environment = systemd.environment();
    assert!(
        !environment.iter().any(|entry| entry.starts_with("DISPLAY=")),
        "{environment:?}"
    );
    assert!(
        environment.contains(&"XCURSOR_THEME=Adwaita".to_owned()),
        "{environment:?}"
    );

    // Without a forward overtaking it, one unset is enough.
    portal
        .media
        .emit(MediaEvent::Environment(batch(&[("XCURSOR_THEME", "")])));
    assert_eq!(systemd.call().await, Call::Unset(vec!["XCURSOR_THEME".into()]));
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(systemd.received(), []);
}

/// Without systemd (a session need not have one) the batch still reaches D-Bus activation and
/// the portal starts.
#[tokio::test]
async fn without_systemd_the_portal_starts_all_the_same() {
    let dump = EnvDump::new();
    let bus = PrivateBus::with_services(&dump.services());
    let client = bus.connect().await;
    // A stale frontend it cannot have restarted.
    let _frontend = FakeService::start(&bus, Service::Frontend, &[("XDG_CURRENT_DESKTOP", "KDE")], Some(6)).await;
    let mut portal = TestPortal::new(&bus, session_config(&FIRST_BATCH)).await;
    portal.start().await;
    let env = dump.activation_environment(&client).await;
    assert!(env.contains(&format!("WAYLAND_DISPLAY={DISPLAY}")), "{env:?}");
}

/// A frontend started for another desktop is restarted through systemd, and `ready` waits for
/// the restart job to end.
#[tokio::test]
async fn a_frontend_of_another_desktop_is_restarted_before_ready() {
    let bus = PrivateBus::start();
    let mut systemd = FakeSystemd::start(&bus).await;
    let frontend = FakeService::start(
        &bus,
        Service::Frontend,
        &[("XDG_CURRENT_DESKTOP", "KDE"), ("WAYLAND_DISPLAY", DISPLAY)],
        Some(6),
    )
    .await;
    systemd.runs(frontend.pid(), "xdg-desktop-portal.service").await;
    let mut portal = TestPortal::new(&bus, session_config(&FIRST_BATCH)).await;
    portal.run();

    assert_eq!(systemd.call().await, first_batch_set());
    assert_eq!(systemd.call().await, Call::Subscribe);
    assert_eq!(systemd.call().await, Call::UnitByPid(frontend.pid()));
    let job = restart_of(&mut systemd, "xdg-desktop-portal.service").await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(portal.media.try_command().is_none(), "ready before the restart ended");

    systemd.finish(&job, "xdg-desktop-portal.service", "done").await;
    portal.ready().await;
    assert_eq!(systemd.received(), [Call::Unsubscribe]);
}

/// Both services are restarted when both run on another display; xdg-desktop-portal-gtk is
/// judged by its environment alone.
#[tokio::test]
async fn services_on_another_display_are_restarted() {
    let bus = PrivateBus::start();
    let mut systemd = FakeSystemd::start(&bus).await;
    let elsewhere = [("XDG_CURRENT_DESKTOP", "skarn"), ("WAYLAND_DISPLAY", "wayland-0")];
    let frontend = FakeService::start(&bus, Service::Frontend, &elsewhere, Some(6)).await;
    let gtk = FakeService::start(&bus, Service::Gtk, &elsewhere, None).await;
    systemd.runs(frontend.pid(), "xdg-desktop-portal.service").await;
    systemd.runs(gtk.pid(), "xdg-desktop-portal-gtk.service").await;
    let mut portal = TestPortal::new(&bus, session_config(&FIRST_BATCH)).await;
    portal.run();

    assert_eq!(systemd.call().await, first_batch_set());
    assert_eq!(systemd.call().await, Call::Subscribe);
    assert_eq!(systemd.call().await, Call::UnitByPid(frontend.pid()));
    let frontend_job = restart_of(&mut systemd, "xdg-desktop-portal.service").await;
    assert_eq!(systemd.call().await, Call::UnitByPid(gtk.pid()));
    let gtk_job = restart_of(&mut systemd, "xdg-desktop-portal-gtk.service").await;
    // The jobs end in any order; ready waits for both.
    systemd.finish(&gtk_job, "xdg-desktop-portal-gtk.service", "done").await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(portal.media.try_command().is_none(), "ready before both restarts ended");
    systemd
        .finish(&frontend_job, "xdg-desktop-portal.service", "done")
        .await;
    portal.ready().await;
    assert_eq!(systemd.received(), [Call::Unsubscribe]);
}

/// A frontend that reports ScreenCast version 0 started while nobody owned the portal's name:
/// it is restarted, whatever its environment, since the portal serves ScreenCast before it
/// looks at the frontend (before that, every frontend reports 0). The frontend that replaces
/// it, and xdg-desktop-portal-gtk, which reports no version, are healthy: a restart of the
/// portal does not restart them, although they started before it.
#[tokio::test]
async fn only_a_frontend_that_saw_no_backend_is_restarted_across_portal_restarts() {
    let bus = PrivateBus::start();
    let mut systemd = FakeSystemd::start(&bus).await;
    let gtk = FakeService::start(&bus, Service::Gtk, &OURS, None).await;
    systemd.runs(gtk.pid(), "xdg-desktop-portal-gtk.service").await;
    let frontend = FakeService::start(&bus, Service::Frontend, &OURS, Some(0)).await;
    systemd.runs(frontend.pid(), "xdg-desktop-portal.service").await;

    let mut portal = TestPortal::new(&bus, session_config(&FIRST_BATCH)).await;
    portal.run();
    assert_eq!(systemd.call().await, first_batch_set());
    assert_eq!(systemd.call().await, Call::Subscribe);
    assert_eq!(systemd.call().await, Call::UnitByPid(frontend.pid()));
    let job = restart_of(&mut systemd, "xdg-desktop-portal.service").await;
    // systemd restarts it: the new frontend finds the portal and copies its version.
    drop(frontend);
    let frontend = FakeService::start(&bus, Service::Frontend, &OURS, Some(5)).await;
    systemd.runs(frontend.pid(), "xdg-desktop-portal.service").await;
    systemd.finish(&job, "xdg-desktop-portal.service", "done").await;
    portal.ready().await;
    assert_eq!(systemd.received(), [Call::Unsubscribe]);

    // The portal restarts (a crash, pkill, portal = false → true).
    stop_and_let_go(portal, &systemd).await;
    let mut portal = TestPortal::new(&bus, session_config(&FIRST_BATCH)).await;
    portal.start().await;
    assert_eq!(systemd.received(), [first_batch_set()]);
}

/// A frontend that started before the portal installed its routing files has not read them: it
/// offers no ScreenCast at all, not version 0. Once the portal has installed them it is
/// restarted, once: the frontend systemd starts in its place is left alone when the portal
/// restarts, since the files then stay as they are.
#[tokio::test]
async fn a_frontend_older_than_the_routing_files_is_restarted_once() {
    let bus = PrivateBus::start();
    let mut systemd = FakeSystemd::start(&bus).await;
    let root = tempfile::tempdir().unwrap();
    let setup = routing::Setup {
        locations: Locations {
            data_home: Some(root.path().join("data")),
            data_dirs: vec![root.path().join("system")],
            config_home: Some(root.path().join("config")),
            config_dirs: Vec::new(),
            datadir: root.path().join("system"),
            sysconfdir: root.path().join("etc"),
        },
        read_only: None,
    };
    let config = || Config {
        routing: Some(setup.clone()),
        ..session_config(&FIRST_BATCH)
    };
    let frontend = FakeService::start(&bus, Service::Frontend, &OURS, None).await;
    systemd.runs(frontend.pid(), "xdg-desktop-portal.service").await;
    // /proc gives start times in ticks of 10 ms: the files are to be written well after it.
    tokio::time::sleep(Duration::from_millis(50)).await;

    let mut portal = TestPortal::new(&bus, config()).await;
    portal.run();
    assert_eq!(systemd.call().await, first_batch_set());
    // Installed before the environment was exported.
    let routing_file = root.path().join("data/xdg-desktop-portal/skarn-portals.conf");
    assert!(routing_file.exists());
    assert!(
        root.path()
            .join("data/xdg-desktop-portal/portals/skarn.portal")
            .exists()
    );
    assert_eq!(systemd.call().await, Call::Subscribe);
    assert_eq!(systemd.call().await, Call::UnitByPid(frontend.pid()));
    let job = restart_of(&mut systemd, "xdg-desktop-portal.service").await;
    // systemd starts it anew, and it finds the portal's routing.
    drop(frontend);
    tokio::time::sleep(Duration::from_millis(50)).await;
    let frontend = FakeService::start(&bus, Service::Frontend, &OURS, Some(5)).await;
    systemd.runs(frontend.pid(), "xdg-desktop-portal.service").await;
    systemd.finish(&job, "xdg-desktop-portal.service", "done").await;
    portal.ready().await;
    assert_eq!(systemd.received(), [Call::Unsubscribe]);

    // The portal restarts: the files are current and stay untouched, and so does the frontend.
    let written = std::fs::read(&routing_file).unwrap();
    portal.stop();
    assert_eq!(portal.exit().await, Exit::Normal);
    drop(portal);
    let mut portal = TestPortal::new(&bus, config()).await;
    portal.start().await;
    assert_eq!(systemd.received(), [first_batch_set()]);
    assert_eq!(std::fs::read(&routing_file).unwrap(), written);
}

/// A stale process that systemd does not run as the service's unit (started by hand, or by a
/// bus without systemd activation) is left alone: the portal never restarts another unit.
#[tokio::test]
async fn a_frontend_outside_its_unit_is_left_alone() {
    let bus = PrivateBus::start();
    let mut systemd = FakeSystemd::start(&bus).await;
    let frontend = FakeService::start(&bus, Service::Frontend, &[("XDG_CURRENT_DESKTOP", "KDE")], Some(6)).await;
    systemd.runs(frontend.pid(), "dbus-broker.service").await;
    let mut portal = TestPortal::new(&bus, session_config(&FIRST_BATCH)).await;
    portal.start().await;
    assert_eq!(
        systemd.received(),
        [
            first_batch_set(),
            Call::Subscribe,
            Call::UnitByPid(frontend.pid()),
            Call::Unsubscribe
        ]
    );
}

/// A restart that does not end holds `ready` back for a second, not longer.
#[tokio::test]
async fn a_restart_that_does_not_end_holds_ready_back_for_a_second() {
    let bus = PrivateBus::start();
    let mut systemd = FakeSystemd::start(&bus).await;
    let frontend = FakeService::start(&bus, Service::Frontend, &[("XDG_CURRENT_DESKTOP", "KDE")], Some(6)).await;
    systemd.runs(frontend.pid(), "xdg-desktop-portal.service").await;
    let mut portal = TestPortal::new(&bus, session_config(&FIRST_BATCH)).await;
    portal.run();
    assert_eq!(systemd.call().await, first_batch_set());
    assert_eq!(systemd.call().await, Call::Subscribe);
    assert_eq!(systemd.call().await, Call::UnitByPid(frontend.pid()));
    restart_of(&mut systemd, "xdg-desktop-portal.service").await;
    let asked = Instant::now();
    portal.ready().await;
    assert!(
        asked.elapsed() >= Duration::from_millis(900),
        "ready after {:?}",
        asked.elapsed()
    );
    assert_eq!(systemd.received(), [Call::Unsubscribe]);
}

/// `SKARN_PORTAL_NO_XDP_RESTART=1` leaves even a stale frontend alone; so does a portal that
/// exported no display (`--dev` without Skarn's portal protocol).
#[tokio::test]
async fn no_restart_when_turned_off_or_without_a_display() {
    let bus = PrivateBus::start();
    let mut systemd = FakeSystemd::start(&bus).await;
    let frontend = FakeService::start(&bus, Service::Frontend, &[("XDG_CURRENT_DESKTOP", "KDE")], Some(6)).await;
    systemd.runs(frontend.pid(), "xdg-desktop-portal.service").await;

    let config = Config {
        restart_stale_frontend: false,
        ..session_config(&FIRST_BATCH)
    };
    let mut portal = TestPortal::new(&bus, config).await;
    portal.start().await;
    assert_eq!(systemd.received(), [first_batch_set()]);
    stop_and_let_go(portal, &systemd).await;

    let mut portal = TestPortal::new(&bus, session_config(&[])).await;
    portal.start().await;
    assert_eq!(systemd.received(), []);
}
