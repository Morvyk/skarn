//! The services (01 §7.3): their registry, the context each runs in, their supervision, and the
//! buses they share with the names the helper claims before anything else (contract A16).
//!
//! A service is a task on the helper's runtime, started from a [`ServiceSpec`] by [`start`]. It
//! publishes its domain through its [`ServiceCx::publish`], reports its state with
//! [`ServiceCx::status`], answers the requests Skarn routes to it ([`ServiceCx::next_request`])
//! and reads what Skarn shows (`Watch`), its configuration and the lock state from watch channels.
//!
//! **Isolation** (01 §7.2): a service task that panics is started again after [`RESTART_DELAY`],
//! at most [`MAX_RESTARTS`] times within [`RESTART_WINDOW`]; the next panic makes its state
//! `Unavailable { Failed }` and its domain an empty snapshot, and from then on its requests are
//! answered `Unavailable`. A request a service dropped without answering (a panic mid-request)
//! is answered `Failed`, so every request gets exactly one reply (01 §5.3).
//!
//! **Registration.** Each service package appends one line to [`registry`] and its `mod` line
//! below.

pub mod apps;
pub mod calc;
pub mod desktop;
pub mod audio;
pub mod mpris;
pub mod power;
pub mod backlight;
pub mod stats;
pub mod clipboard;
pub mod bluetooth;
pub mod network;
pub mod batteries;

/// What the network and Bluetooth services share: the daemon's object cache and presence, and
/// rfkill (05 §2.1).
pub mod dbus_objects;
pub mod rfkill;

use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::os::fd::OwnedFd;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use skarn_panel_proto::common::Unavailable;
use skarn_panel_proto::panel::{
    Answer, ClipSource, Domain, Failure, HiddenSecurity, ImageSizes, NetRowId, PanelHelperConfig, PromptRef, Req,
    ReqId, Secret, Service, ServiceState, SkarnHello, WatchSet,
};
use tokio::sync::{Mutex, mpsc, watch};
use tokio::time::Instant;

use crate::images::Images;
use crate::persist::Persist;
use crate::publisher::Publisher;
use crate::{BusAddresses, Dirs, Environment, Seams};

pub mod http;
pub mod weather;
pub mod markup;
pub mod notifications;
pub mod prefs;

pub mod dbusmenu;
pub mod tray;
pub mod wallpapers;

/// How long a service that panicked waits before it starts again.
pub const RESTART_DELAY: Duration = Duration::from_secs(1);

/// How many restarts a service gets within [`RESTART_WINDOW`] before it is given up.
pub const MAX_RESTARTS: usize = 3;

/// The window [`MAX_RESTARTS`] counts in.
pub const RESTART_WINDOW: Duration = Duration::from_secs(60);

/// How long connecting to a bus, or claiming one name, may take before it counts as failed: a hung
/// daemon must not hold back the `Hello`, which Skarn expects within 5 s of the spawn (01 §5.1).
/// The four steps before it (two connections, two names) take at most four of these.
pub const BUS_PATIENCE: Duration = Duration::from_secs(1);

/// The services compiled in, in start order. Each service package appends its line.
pub fn registry() -> Vec<ServiceSpec> {
    vec![
        apps::spec(),
        ServiceSpec::new(Service::Weather, Some(Domain::Weather), weather::run),
        audio::spec(),
        power::spec(),
        power::sleep_lock_spec(),
        stats::spec(),
        notifications::spec(),
        tray::spec(),
        mpris::spec(),
        calc::spec(),
        clipboard::spec(),
        wallpapers::spec(),
        network::spec(),
        bluetooth::spec(),
        batteries::spec(),
    ]
}

// ---------------------------------------------------------------------------------------------
// Specs and contexts
// ---------------------------------------------------------------------------------------------

/// The future a service runs as.
pub type ServiceFuture = Pin<Box<dyn Future<Output = ()> + Send + 'static>>;

/// A service as the registry knows it: which [`Service`] it is, the domain it publishes (emptied
/// when it fails for good), and how to start it (again).
#[derive(Clone)]
pub struct ServiceSpec {
    pub service: Service,
    pub domain: Option<Domain>,
    run: Arc<dyn Fn(ServiceCx) -> ServiceFuture + Send + Sync>,
}

impl std::fmt::Debug for ServiceSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServiceSpec")
            .field("service", &self.service)
            .field("domain", &self.domain)
            .finish_non_exhaustive()
    }
}

impl ServiceSpec {
    /// A service started by `run`, called once per start with a fresh clone of its context.
    pub fn new<F, Fut>(service: Service, domain: Option<Domain>, run: F) -> ServiceSpec
    where
        F: Fn(ServiceCx) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        ServiceSpec {
            service,
            domain,
            run: Arc::new(move |cx| Box::pin(run(cx))),
        }
    }
}

/// What a service gets. Cloning it is cheap; a restarted service gets a clone of the same one, so
/// the requests queued for it survive the panic.
#[derive(Clone)]
pub struct ServiceCx {
    pub service: Service,
    pub publish: Publisher,
    /// The configuration: the `Hello`'s, then every `Config` after a reload.
    pub config: watch::Receiver<Arc<PanelHelperConfig>>,
    /// What Skarn shows at the moment (01 §6.1): sample and poll only while the service's bit is
    /// set.
    pub watch: watch::Receiver<WatchSet>,
    /// Whether the session is locked.
    pub locked: watch::Receiver<bool>,
    /// The sizes images are decoded at.
    pub sizes: watch::Receiver<ImageSizes>,
    /// Where decoded images go (the decoding permits, the ids Skarn holds).
    pub images: Images,
    pub buses: Arc<Buses>,
    pub seams: Arc<Seams>,
    pub dirs: Arc<Dirs>,
    /// Debounced state files flushed at the end ([`crate::persist::Debounced`]).
    pub persist: Persist,
    requests: Arc<Mutex<mpsc::UnboundedReceiver<Request>>>,
    notices: Arc<Mutex<mpsc::UnboundedReceiver<Notice>>>,
}

impl std::fmt::Debug for ServiceCx {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServiceCx")
            .field("service", &self.service)
            .finish_non_exhaustive()
    }
}

impl ServiceCx {
    /// Reports this service's state.
    pub fn status(&self, state: ServiceState) {
        self.publish.status(self.service, state);
    }

    /// The next request Skarn routed to this service; `None` once the helper is ending.
    pub async fn next_request(&self) -> Option<Request> {
        self.requests.lock().await.recv().await
    }

    /// The next notice Skarn sent this service (clipboard offers and pipes, the sleep lock's
    /// readiness); `None` once the helper is ending.
    pub async fn next_notice(&self) -> Option<Notice> {
        self.notices.lock().await.recv().await
    }
}

/// A request and the obligation to answer it once.
#[derive(Debug)]
pub struct Request {
    pub body: Req,
    pub reply: Responder,
}

/// Answers one request. Dropped unanswered, it answers `Failed`: a service that panics or forgets
/// never leaves Skarn waiting until the deadline.
#[derive(Debug)]
pub struct Responder {
    req: ReqId,
    publish: Option<Publisher>,
}

impl Responder {
    pub fn new(req: ReqId, publish: Publisher) -> Responder {
        Responder {
            req,
            publish: Some(publish),
        }
    }

    pub fn id(&self) -> ReqId {
        self.req
    }

    /// Answers without fds.
    pub fn send(self, result: Result<Answer, Failure>) {
        self.send_with_fds(result, Vec::new());
    }

    /// Answers with the fds the answer declares (`ClipboardContent`'s memfds).
    pub fn send_with_fds(mut self, result: Result<Answer, Failure>, fds: Vec<OwnedFd>) {
        if let Some(publish) = self.publish.take() {
            publish.reply(self.req, result, fds);
        }
    }
}

impl Drop for Responder {
    fn drop(&mut self) {
        if let Some(publish) = self.publish.take() {
            publish.reply(
                self.req,
                Err(Failure::Failed("the service stopped before answering".into())),
                Vec::new(),
            );
        }
    }
}

/// What Skarn tells a service outside of requests (01 §6.2).
#[derive(Debug)]
pub enum Notice {
    /// A new selection Skarn's filters let through (to [`Service::Clipboard`]).
    ClipboardOffered {
        serial: u64,
        mime_types: Vec<String>,
        source: ClipSource,
    },
    /// The read end of a pipe the selection's source writes `mime_type` into.
    ClipboardData {
        serial: u64,
        mime_type: String,
        pipe: OwnedFd,
    },
    ClipboardCleared,
    /// The session is locked, or will not be, for the sleep announced with `cookie` (to
    /// [`Service::SleepLock`]).
    SleepLockReady {
        cookie: u64,
    },
    /// The password of a first connection to a secured network (to [`Service::Network`]). The
    /// secret's page is zeroed when the notice is dropped; `Debug` prints no content.
    NetConnectSecret {
        row: NetRowId,
        secret: Secret,
    },
    /// A hidden network to join (to [`Service::Network`]).
    NetConnectHidden {
        ssid: Vec<u8>,
        security: HiddenSecurity,
        secret: Option<Secret>,
    },
    /// The answer to a prompt that needs typed text (to the prompt's own service).
    PromptSecret {
        prompt: PromptRef,
        secret: Secret,
    },
}

impl Notice {
    /// The service the notice is for.
    pub fn service(&self) -> Service {
        match self {
            Notice::ClipboardOffered { .. } | Notice::ClipboardData { .. } | Notice::ClipboardCleared => {
                Service::Clipboard
            }
            Notice::SleepLockReady { .. } => Service::SleepLock,
            Notice::NetConnectSecret { .. } | Notice::NetConnectHidden { .. } => Service::Network,
            Notice::PromptSecret {
                prompt: PromptRef::Net(_),
                ..
            } => Service::Network,
            Notice::PromptSecret {
                prompt: PromptRef::Bt(_),
                ..
            } => Service::Bluetooth,
        }
    }
}

/// The service a request is for.
pub fn route(req: &Req) -> Service {
    match req {
        Req::DbusActivate { .. } | Req::SetFavourite { .. } | Req::Launched { .. } | Req::SetLauncherSize { .. } | Req::SetPinned { .. } => {
            Service::Apps
        }
        Req::TrayActivate { .. }
        | Req::TrayScroll { .. }
        | Req::MenuOpen { .. }
        | Req::MenuEvent { .. }
        | Req::MenuClosed { .. } => Service::Tray,
        Req::NotifInvoke { .. } | Req::NotifDismiss { .. } | Req::NotifClearAll | Req::SetDnd { .. } => {
            Service::Notifications
        }
        Req::SetVolume { .. } | Req::SetMute { .. } | Req::SetDefault { .. } | Req::SetProfile { .. } => Service::Audio,
        Req::Mpris { .. } | Req::MprisSetPosition { .. } => Service::Mpris,
        Req::Calc { .. } => Service::Calc,
        Req::WeatherRefresh => Service::Weather,
        Req::ClipboardRestore { .. } | Req::ClipboardRead { .. } | Req::ClipboardDelete { .. } | Req::ClipboardWipe => {
            Service::Clipboard
        }
        Req::WallpaperScan | Req::WallpaperThumbs { .. } | Req::WallpaperSet { .. } | Req::WallpaperDecode { .. } => {
            Service::Wallpapers
        }
        Req::Power { .. } | Req::Brightness { .. } => Service::Power,
        Req::NetSetWifi { .. }
        | Req::NetScan
        | Req::NetSetAirplane { .. }
        | Req::NetActivate { .. }
        | Req::NetDisconnect { .. }
        | Req::NetForget { .. }
        | Req::NetSetAutoconnect { .. } => Service::Network,
        Req::BtSetPowered { .. }
        | Req::BtScan { .. }
        | Req::BtConnect { .. }
        | Req::BtDisconnect { .. }
        | Req::BtPair { .. }
        | Req::BtCancelPairing { .. }
        | Req::BtForget { .. }
        | Req::BtSetTrusted { .. } => Service::Bluetooth,
        Req::PromptDecision {
            prompt: PromptRef::Net(_),
            ..
        } => Service::Network,
        Req::PromptDecision {
            prompt: PromptRef::Bt(_),
            ..
        } => Service::Bluetooth,
    }
}

// ---------------------------------------------------------------------------------------------
// Shared state, starting and routing
// ---------------------------------------------------------------------------------------------

/// The channels the link feeds and every service reads.
pub struct Shared {
    pub config: watch::Sender<Arc<PanelHelperConfig>>,
    pub watch: watch::Sender<WatchSet>,
    pub locked: watch::Sender<bool>,
    pub sizes: watch::Sender<ImageSizes>,
    pub publish: Publisher,
    pub images: Images,
    buses: Arc<Buses>,
    env: Environment,
    persist: Persist,
}

impl Shared {
    /// The channels, holding what Skarn's `Hello` said.
    pub fn new(
        hello: &SkarnHello,
        env: Environment,
        buses: Buses,
        publish: Publisher,
        persist: Persist,
        images: Images,
    ) -> Shared {
        Shared {
            config: watch::Sender::new(Arc::new(hello.config.clone())),
            watch: watch::Sender::new(hello.watch),
            locked: watch::Sender::new(hello.locked),
            sizes: watch::Sender::new(hello.sizes),
            publish,
            images,
            buses: Arc::new(buses),
            env,
            persist,
        }
    }
}

/// Where the link sends requests and notices: one queue per started service.
pub struct Router {
    publish: Publisher,
    requests: HashMap<Service, mpsc::UnboundedSender<Request>>,
    notices: HashMap<Service, mpsc::UnboundedSender<Notice>>,
}

impl Router {
    /// Queues `body` for its service, or answers `Unavailable` at once when the helper has no such
    /// service.
    pub fn request(&self, req: ReqId, body: Req) {
        let service = route(&body);
        let request = Request {
            body,
            reply: Responder::new(req, self.publish.clone()),
        };
        match self.requests.get(&service) {
            Some(queue) => {
                if let Err(unsent) = queue.send(request) {
                    unsent.0.reply.send(Err(Failure::Unavailable(service)));
                }
            }
            None => request.reply.send(Err(Failure::Unavailable(service))),
        }
    }

    /// Passes `notice` to its service; without one it is dropped (a pipe closes, which its writer
    /// sees).
    pub fn notice(&self, notice: Notice) {
        if let Some(queue) = self.notices.get(&notice.service()) {
            let _ = queue.send(notice);
        }
    }
}

/// Starts the services of `specs`, each under a supervisor of its own, and returns the router the
/// link sends their requests and notices through.
pub fn start(specs: Vec<ServiceSpec>, shared: &Shared) -> Router {
    let mut router = Router {
        publish: shared.publish.clone(),
        requests: HashMap::new(),
        notices: HashMap::new(),
    };
    for spec in specs {
        let (request_tx, request_rx) = mpsc::unbounded_channel();
        let (notice_tx, notice_rx) = mpsc::unbounded_channel();
        router.requests.insert(spec.service, request_tx);
        router.notices.insert(spec.service, notice_tx);
        let cx = ServiceCx {
            service: spec.service,
            publish: shared.publish.clone(),
            config: shared.config.subscribe(),
            watch: shared.watch.subscribe(),
            locked: shared.locked.subscribe(),
            sizes: shared.sizes.subscribe(),
            images: shared.images.clone(),
            buses: shared.buses.clone(),
            seams: shared.env.seams.clone(),
            dirs: shared.env.dirs.clone(),
            persist: shared.persist.clone(),
            requests: Arc::new(Mutex::new(request_rx)),
            notices: Arc::new(Mutex::new(notice_rx)),
        };
        tokio::spawn(supervise(spec, cx));
    }
    router
}

/// Runs a service, restarting it after a panic (01 §7.2) until it has panicked more than
/// [`MAX_RESTARTS`] times within [`RESTART_WINDOW`]; after that, or once it ended by itself, its
/// requests are answered `Unavailable` for the rest of the helper's life.
async fn supervise(spec: ServiceSpec, cx: ServiceCx) {
    let mut panics: Vec<Instant> = Vec::new();
    loop {
        match tokio::spawn((spec.run)(cx.clone())).await {
            Ok(()) => {
                tracing::debug!(service = ?spec.service, "the service ended");
                break;
            }
            Err(err) if err.is_panic() => {
                let now = Instant::now();
                panics.retain(|at| now.duration_since(*at) < RESTART_WINDOW);
                panics.push(now);
                if panics.len() > MAX_RESTARTS {
                    tracing::error!(
                        service = ?spec.service,
                        "the service panicked {} times within {}s; giving it up",
                        panics.len(),
                        RESTART_WINDOW.as_secs()
                    );
                    cx.status(ServiceState::Unavailable {
                        reason: Unavailable::Failed,
                        detail: format!("panicked {} times within {} s", panics.len(), RESTART_WINDOW.as_secs()),
                    });
                    if let Some(domain) = spec.domain {
                        cx.publish.snapshot(domain, []);
                    }
                    break;
                }
                tracing::warn!(service = ?spec.service, "the service panicked; restarting it in {RESTART_DELAY:?}");
                tokio::time::sleep(RESTART_DELAY).await;
            }
            // Cancelled: the runtime is shutting down.
            Err(_) => return,
        }
    }
    while let Some(request) = cx.next_request().await {
        request.reply.send(Err(Failure::Unavailable(spec.service)));
    }
}

// ---------------------------------------------------------------------------------------------
// The buses and the names claimed first
// ---------------------------------------------------------------------------------------------

/// The bus name each named service owns (01 §7.5).
pub const NAMES: [(Service, &str); 2] = [
    (Service::TrayWatcher, "org.kde.StatusNotifierWatcher"),
    (Service::Notifications, "org.freedesktop.Notifications"),
];

/// What became of a name the helper tried to claim.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NameClaim {
    /// Switched off in `[panel]`: not claimed.
    Off,
    /// The helper owns it.
    Owned,
    /// Another program had it (`owner_pid` and its `comm`, when the bus said).
    Taken {
        owner_pid: Option<u32>,
        owner: Option<String>,
    },
    /// No session bus, or the claim failed.
    Unavailable { reason: Unavailable, detail: String },
}

impl NameClaim {
    /// The state the claim means for its service: final, so that Skarn's startup gate opens
    /// (contract A16).
    pub fn state(&self) -> ServiceState {
        match self {
            NameClaim::Off => ServiceState::Disabled,
            NameClaim::Owned => ServiceState::Ready,
            NameClaim::Taken { owner_pid, owner } => ServiceState::Taken {
                owner_pid: *owner_pid,
                owner: owner.clone(),
            },
            NameClaim::Unavailable { reason, detail } => ServiceState::Unavailable {
                reason: *reason,
                detail: detail.clone(),
            },
        }
    }
}

/// The two buses (01 §7.3.1), connected once at start; a bus that goes away is not reconnected
/// (it ends the session anyway). `names` holds the claim of each of [`NAMES`] on the session bus,
/// made before anything else talks to the bus, and kept on `session` for the service that serves
/// it.
#[derive(Clone, Debug, Default)]
pub struct Buses {
    pub session: Option<zbus::Connection>,
    pub system: Option<zbus::Connection>,
    session_error: Option<String>,
    system_error: Option<String>,
    pub names: BTreeMap<Service, NameClaim>,
}

impl Buses {
    /// Connects to the buses at `addresses` and claims the names `config` switches on, with
    /// `DoNotQueue` only (01 ARC-12): never `ReplaceExisting`, never `AllowReplacement`.
    pub async fn connect(addresses: &BusAddresses, config: &PanelHelperConfig) -> Buses {
        let mut buses = Buses::default();
        match connect(addresses.session.as_deref()).await {
            Ok(connection) => buses.session = Some(connection),
            Err(err) => {
                tracing::warn!("no session bus: {err}");
                buses.session_error = Some(err);
            }
        }
        for (service, name) in NAMES {
            let wanted = match service {
                Service::TrayWatcher => config.tray,
                _ => config.notifications.is_some(),
            };
            let claim = match (&buses.session, wanted) {
                (_, false) => NameClaim::Off,
                (None, true) => NameClaim::Unavailable {
                    reason: Unavailable::NoSessionBus,
                    detail: buses.session_error.clone().unwrap_or_default(),
                },
                (Some(bus), true) => tokio::time::timeout(BUS_PATIENCE, claim_served(bus, service, name))
                    .await
                    .unwrap_or_else(|_| NameClaim::Unavailable {
                        reason: Unavailable::Failed,
                        detail: format!("the bus did not answer the claim of {name} within {BUS_PATIENCE:?}"),
                    }),
            };
            tracing::info!("{name}: {claim:?}");
            buses.names.insert(service, claim);
        }
        match connect(addresses.system.as_deref()).await {
            Ok(connection) => buses.system = Some(connection),
            Err(err) => {
                tracing::warn!("no system bus: {err}");
                buses.system_error = Some(err);
            }
        }
        buses
    }

    /// The states to report right after the `Hello`: both buses and every name.
    pub fn statuses(&self) -> Vec<(Service, ServiceState)> {
        let bus = |connected: bool, error: &Option<String>, reason| {
            if connected {
                ServiceState::Ready
            } else {
                ServiceState::Unavailable {
                    reason,
                    detail: error.clone().unwrap_or_default(),
                }
            }
        };
        let mut statuses = vec![
            (
                Service::SessionBus,
                bus(self.session.is_some(), &self.session_error, Unavailable::NoSessionBus),
            ),
            (
                Service::SystemBus,
                bus(self.system.is_some(), &self.system_error, Unavailable::NoSystemBus),
            ),
        ];
        statuses.extend(self.names.iter().map(|(service, claim)| (*service, claim.state())));
        statuses
    }
}

/// Claims `name` for `service`, serving the watcher first when the name is the tray's: an item
/// registers the moment the name changes hands, and must find the watcher there (01 §7.5).
async fn claim_served(bus: &zbus::Connection, service: Service, name: &'static str) -> NameClaim {
    if service == Service::TrayWatcher
        && let Err(err) = tray::serve_watcher(bus).await
    {
        tracing::warn!("cannot serve the tray watcher: {err}");
    }
    claim(bus, name).await
}

/// A connection to the bus at `address`, within [`BUS_PATIENCE`].
async fn connect(address: Option<&str>) -> Result<zbus::Connection, String> {
    let address = address.ok_or("no address")?;
    let build = async {
        zbus::connection::Builder::address(address)
            .map_err(|err| format!("{address}: {err}"))?
            .build()
            .await
            .map_err(|err| format!("{address}: {err}"))
    };
    tokio::time::timeout(BUS_PATIENCE, build)
        .await
        .unwrap_or_else(|_| Err(format!("{address}: no answer within {BUS_PATIENCE:?}")))
}

/// Claims `name` with `DoNotQueue`; when another program owns it, says who.
pub(crate) async fn claim(bus: &zbus::Connection, name: &'static str) -> NameClaim {
    use zbus::fdo::{RequestNameFlags, RequestNameReply};
    // The object server exists before the name, so a call that arrives before the service has
    // registered its interfaces is answered `UnknownObject` at once instead of never.
    bus.object_server();
    match bus
        .request_name_with_flags(name, RequestNameFlags::DoNotQueue.into())
        .await
    {
        Ok(RequestNameReply::PrimaryOwner | RequestNameReply::AlreadyOwner) => NameClaim::Owned,
        Ok(RequestNameReply::Exists | RequestNameReply::InQueue) => {
            let owner_pid = owner_pid(bus, name).await;
            NameClaim::Taken {
                owner_pid,
                owner: owner_pid.and_then(comm),
            }
        }
        // zbus reports a name already owned by another connection as an error in some versions.
        Err(zbus::Error::NameTaken) => {
            let owner_pid = owner_pid(bus, name).await;
            NameClaim::Taken {
                owner_pid,
                owner: owner_pid.and_then(comm),
            }
        }
        Err(err) => NameClaim::Unavailable {
            reason: Unavailable::Failed,
            detail: format!("cannot claim {name}: {err}"),
        },
    }
}

/// The process owning `name`, as the bus daemon knows it.
async fn owner_pid(bus: &zbus::Connection, name: &'static str) -> Option<u32> {
    let proxy = zbus::fdo::DBusProxy::new(bus).await.ok()?;
    let name = zbus::names::BusName::try_from(name).ok()?;
    proxy.get_connection_unix_process_id(name).await.ok()
}

/// A process's command name (`/proc/<pid>/comm`), for "Handled by another program (qs)".
fn comm(pid: u32) -> Option<String> {
    let comm = std::fs::read_to_string(format!("/proc/{pid}/comm")).ok()?;
    let comm = comm.trim_end_matches('\n');
    (!comm.is_empty()).then(|| comm.chars().take(64).collect())
}

#[cfg(test)]
mod tests {
    use skarn_panel_proto::panel::{ClipId, MprisCmd, PlayerId, PowerAction, PromptId, WallpaperFill};

    use super::*;

    #[test]
    fn every_request_has_a_service() {
        assert_eq!(route(&Req::NotifClearAll), Service::Notifications);
        assert_eq!(route(&Req::SetDnd { on: true }), Service::Notifications);
        assert_eq!(route(&Req::WeatherRefresh), Service::Weather);
        assert_eq!(route(&Req::ClipboardWipe), Service::Clipboard);
        assert_eq!(route(&Req::ClipboardRead { entry: ClipId(1) }), Service::Clipboard);
        assert_eq!(
            route(&Req::Power {
                action: PowerAction::Suspend
            }),
            Service::Power
        );
        assert_eq!(
            route(&Req::Mpris {
                player: PlayerId(1),
                generation: 0,
                cmd: MprisCmd::PlayPause
            }),
            Service::Mpris
        );
        assert_eq!(route(&Req::NetScan), Service::Network);
        assert_eq!(route(&Req::BtScan { on: true }), Service::Bluetooth);
        assert_eq!(
            route(&Req::PromptDecision {
                prompt: PromptRef::Bt(PromptId(1)),
                accept: true,
                trust: false
            }),
            Service::Bluetooth
        );
        assert_eq!(
            route(&Req::PromptDecision {
                prompt: PromptRef::Net(PromptId(1)),
                accept: false,
                trust: false
            }),
            Service::Network
        );
        assert_eq!(
            route(&Req::WallpaperDecode {
                path: "/w.png".into(),
                width: 1,
                height: 1,
                blurred: false,
                fill: WallpaperFill::Cover,
            }),
            Service::Wallpapers
        );
    }

    /// A secret notice goes to the service its prompt belongs to, and prints no content.
    #[test]
    fn secret_notices_name_their_service() {
        let secret = Secret::from_bytes(b"x").unwrap();
        let notice = Notice::PromptSecret {
            prompt: PromptRef::Bt(PromptId(1)),
            secret,
        };
        assert_eq!(notice.service(), Service::Bluetooth);
        assert!(format!("{notice:?}").contains("redacted"), "{notice:?}");
        let hidden = Notice::NetConnectHidden {
            ssid: b"h".to_vec(),
            security: HiddenSecurity::Open,
            secret: None,
        };
        assert_eq!(hidden.service(), Service::Network);
    }

    #[test]
    fn name_claims_are_final_states() {
        assert_eq!(NameClaim::Off.state(), ServiceState::Disabled);
        assert_eq!(NameClaim::Owned.state(), ServiceState::Ready);
        assert_eq!(
            NameClaim::Taken {
                owner_pid: Some(7),
                owner: Some("qs".into())
            }
            .state(),
            ServiceState::Taken {
                owner_pid: Some(7),
                owner: Some("qs".into())
            }
        );
    }

    #[test]
    fn comm_names_this_process() {
        let ours = comm(std::process::id()).expect("our own comm");
        assert!(!ours.is_empty() && !ours.contains('\n'));
        assert_eq!(comm(u32::MAX), None);
    }
}
