//! The panel core (01 §2, contract A2): what Skarn knows of the panel that is not drawing state,
//! and its side of skarn-panel-helper.
//!
//! * **Supervision.** The helper is started with `[general] panel` ([`Skarn::start_panel`] at
//!   startup, [`Skarn::set_panel_enabled`] on reload), watched through its pidfd and restarted by
//!   the policy of [`crate::helpers`], like the portal. Its exit code 2 (it cannot run here: a
//!   build from another tree) is final.
//! * **The link** ([`link`]) is a level-triggered source with a read budget. Its callback only
//!   decodes, checks the bounds and stages; [`Skarn::panel_refresh`], once per main-loop turn,
//!   applies what was staged: the handshake, the services' states, the replicas at each `Done`
//!   ([`model`]), the replies ([`requests`]). Every broken rule of 01 §4.5 ends the link and
//!   restarts the helper through the policy; Skarn never panics on what the helper sends.
//! * **The UI** hears of a turn's changes once ([`Skarn::panel_ui_refresh`]) and reads them with
//!   [`Skarn::panel_take_changes`] and [`PanelCore::model`]; it asks for things with
//!   [`Skarn::panel_request`], [`Skarn::panel_set_control`] and [`Skarn::panel_set_watch`]. None
//!   of them waits for the helper, and all of them degrade while it is away: its domains turn
//!   stale and stay drawn, its pending requests fail with `HelperGone`.
//!
//! With `[general] panel = false` nothing of this runs: no process, no source, no timer, and
//! [`Skarn::panel_refresh`] returns at once. skarn-auth and its link are the auth glue's
//! ([`auth`], CORE.5), which the same step applies, times and flushes; images, the clipboard feed
//! and launching are CORE.3, CORE.4 and CORE.6's, in files of their own next to this one.

pub mod images;
pub mod auth;
pub mod clipboard;
pub mod launch;
pub mod link;
pub mod model;
pub mod requests;
pub mod secrets;

#[cfg(test)]
mod tests;

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fmt,
    os::fd::OwnedFd,
    time::{Duration, Instant},
};

use rustix::{io::Errno, net::AddressFamily, net::SocketFlags, net::SocketType};
use skarn_panel_proto::{
    common::DomainSet,
    panel::{
        BoundError, BtFailure, BtOp, Domain, Event, Failure as ReqFailure, HelperHello, ItemId, MenuTree, NetFailure,
        NotifId, PanelHelperConfig, Req, ReqId, Service, ServiceState, SkarnHello, ToHelper, ToSkarn, Validate,
        WatchSet, MAX_VOLUME,
    },
    wire::{self, WireError, WireMessage},
    BuildId, BUILD_ID,
};
use smithay::reexports::calloop::{
    generic::Generic,
    timer::{TimeoutAction, Timer},
    Interest, Mode, PostAction, RegistrationToken,
};
use tracing::{debug, error, info, warn};

pub use self::auth::{AuthState, AuthStatus, PolkitEvent, UnlockEvent};
pub use self::requests::{ControlKey, ControlValue, ReplyTarget};
pub use self::secrets::SecretOutbox;
use self::{
    link::{Link, LinkEnd, QueueError},
    model::{ModelError, PanelModel, Staged},
    requests::{Answered, Controls, Requests},
};
use super::{config::PanelConfigDiff, stats::HelperState};
use crate::{
    config::Config,
    helpers::{
        self,
        process::{spawn_helper, KILL_TIMEOUT},
        AfterExit, Failure, HelperExit, HelperProcess, HelperSpec, HelperSupervisor, ProcState,
    },
    portal::supervisor::GateWaiter,
    screenshot::config::PathEnv,
    state::Skarn,
};

/// skarn-panel-helper (01 §3.2): exit code 2 says it cannot run here, which no restart mends.
pub const PANEL_HELPER: HelperSpec = HelperSpec {
    binary: "skarn-panel-helper",
    env_override: "SKARN_PANEL_HELPER",
    fatal_codes: &[2],
    what: "the panel helper",
};

/// How long a started helper has to answer Skarn's `Hello` (01 §5.1).
pub const HELLO_TIMEOUT: Duration = Duration::from_secs(5);

/// The most transient events kept for a UI that has not taken them: the oldest go first.
pub const MAX_EVENTS: usize = 4096;

/// Something the UI hears once (01 §2.6): not state, which it reads from the model.
#[derive(Clone, Debug, PartialEq)]
pub enum PanelEvent {
    /// A request's answer, or why there is none, for whoever sent it.
    Reply {
        target: ReplyTarget,
        result: Result<skarn_panel_proto::panel::Answer, ReqFailure>,
    },
    /// A notification arrived (not a snapshot's replay): whether it toasts is Skarn's call.
    NotificationArrived { id: NotifId, replaced: bool },
    /// An open tray menu's layout changed.
    MenuChanged {
        item: ItemId,
        generation: u32,
        tree: MenuTree,
    },
    /// A tray menu can no longer be shown: its item or the helper is gone.
    MenuGone { item: ItemId },
    /// logind asked the session to lock (`loginctl lock-session`).
    LockRequested,
    /// The session is about to sleep: lock, then call [`Skarn::panel_sleep_lock_ready`] (the
    /// auth glue answers `SleepLockReady { cookie }` by itself after 4 s, A11).
    SleepImminent { cookie: u64 },
    /// The lock screen's unlock attempts (CORE.5).
    Unlock(UnlockEvent),
    /// The polkit dialog's requests (CORE.5).
    Polkit(PolkitEvent),
    /// An attempt to connect to a network failed (05 §2.3): once per attempt, for the failure
    /// notification the Network component raises while its popup is closed.
    NetAttemptFailed { name: String, failure: NetFailure },
    /// An attempt on a Bluetooth device failed (05 §2.4).
    BtAttemptFailed {
        name: String,
        op: BtOp,
        failure: BtFailure,
    },
}

/// A request made while no helper is connected: it was not sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NotConnected;

impl fmt::Display for NotConnected {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the panel helper is not connected")
    }
}

/// A rule of 01 §4.5 the helper broke: the link ends and the helper is restarted, unless it is
/// from another build.
#[derive(Debug)]
pub enum ProtocolError {
    /// The wire: a frame, a message, its fds, its encoding.
    Wire(WireError),
    /// A bound of 01 §5.7.
    Bound {
        kind: &'static str,
        error: BoundError,
    },
    /// The helper's `Hello` names another build: no restart can help (01 §3.4).
    BuildMismatch {
        theirs: BuildId,
    },
    /// A message before the `Hello`.
    BeforeHello(&'static str),
    SecondHello,
    Model(ModelError),
    /// A reply to a request never sent.
    UnknownReply(ReqId),
    /// A `Done` whose `seq` does not follow the previous one.
    DoneOutOfOrder {
        last: u64,
        seq: u64,
    },
    /// The outbound queue overflowed or cannot take a message.
    Queue(QueueError),
    /// The helper took nothing from a non-empty queue for 10 s.
    Stuck,
    /// Three requests in a row timed out with nothing heard in between.
    Hung,
    /// No `Hello` within [`HELLO_TIMEOUT`].
    NoHello,
    /// An image's memfd the store refused (01 §5.6).
    Image(crate::ui::kit::image::ImageError),
    /// A clipboard restore's memfd that is not sealed (01 §4.2).
    Clipboard(images::CopyError),
}

impl ProtocolError {
    /// A short name for the log.
    pub fn kind(&self) -> &'static str {
        match self {
            ProtocolError::Wire(err) => err.kind(),
            ProtocolError::Bound { .. } => "bound",
            ProtocolError::BuildMismatch { .. } => "build-mismatch",
            ProtocolError::BeforeHello(_) => "before-hello",
            ProtocolError::SecondHello => "second-hello",
            ProtocolError::Model(_) => "batch",
            ProtocolError::UnknownReply(_) => "unknown-reply",
            ProtocolError::DoneOutOfOrder { .. } => "done-out-of-order",
            ProtocolError::Queue(_) => "queue",
            ProtocolError::Stuck => "stuck",
            ProtocolError::Hung => "hung",
            ProtocolError::NoHello => "no-hello",
            ProtocolError::Image(_) => "image",
            ProtocolError::Clipboard(_) => "clipboard",
        }
    }
}

impl fmt::Display for ProtocolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ProtocolError::Wire(err) => err.fmt(f),
            ProtocolError::Bound { kind, error } => write!(f, "{kind}: {error}"),
            ProtocolError::BuildMismatch { theirs } => write!(
                f,
                "the panel helper was built from another tree (build {theirs}, skarn has {BUILD_ID}); rebuild with \
                 cargo build --workspace"
            ),
            ProtocolError::BeforeHello(kind) => write!(f, "{kind} before the helper's hello"),
            ProtocolError::SecondHello => f.write_str("a second hello"),
            ProtocolError::Model(err) => err.fmt(f),
            ProtocolError::UnknownReply(req) => write!(f, "a reply to request {} that was never sent", req.0),
            ProtocolError::DoneOutOfOrder { last, seq } => write!(f, "done {seq} after done {last}"),
            ProtocolError::Queue(err) => err.fmt(f),
            ProtocolError::Stuck => write!(f, "the helper read nothing for {} s", link::STUCK_AFTER.as_secs()),
            ProtocolError::Hung => write!(
                f,
                "{} requests in a row timed out with nothing heard from the helper",
                requests::HANG_TIMEOUTS
            ),
            ProtocolError::NoHello => write!(f, "no hello within {} s", HELLO_TIMEOUT.as_secs()),
            ProtocolError::Image(err) => write!(f, "image: {err}"),
            ProtocolError::Clipboard(err) => write!(f, "clipboard content: {err}"),
        }
    }
}

/// The panel core's clock: the monotonic clock, which the tests move forward.
#[derive(Clone, Copy, Debug, Default)]
pub struct Clock {
    skew: Duration,
}

impl Clock {
    pub fn now(&self) -> Instant {
        Instant::now() + self.skew
    }

    /// Moves this clock `by` forward.
    #[cfg(test)]
    pub fn advance(&mut self, by: Duration) {
        self.skew += by;
    }
}

/// The link to the running helper, and where its handshake stands.
#[derive(Debug)]
struct PanelLink {
    link: Link,
    /// The helper's `Hello`, once it came.
    hello: Option<HelperHello>,
    hello_deadline: Instant,
    /// The last `Done`'s `seq`.
    last_seq: Option<u64>,
}

/// What a test attached in place of a process (`attach_for_test`).
#[cfg(test)]
#[derive(Debug, Default)]
pub(crate) struct TestPeer {
    /// A test peer stands in for the helper: restarts are counted, not spawned.
    pub(crate) attached: bool,
    /// How often the core would have started a helper since.
    pub(crate) spawns: u32,
    /// A binary to start instead of the one [`helpers::find_binary`] finds.
    pub(crate) binary: Option<std::path::PathBuf>,
}

/// Where the panel's helpers and their replicas stand: 01's `PanelState` (contract A2), the
/// `core` of [`crate::panel::Panel`].
#[derive(Debug)]
pub struct PanelCore {
    /// skarn-panel-helper's process.
    pub(crate) helper: HelperSupervisor<()>,
    /// Whether [`Skarn::start_panel`] ran: before it, switching the panel on only records it.
    started: bool,
    link: Option<PanelLink>,
    /// The replicas of the helper's domains: what the UI reads.
    pub model: PanelModel,
    requests: Requests,
    controls: Controls,
    /// Domains changed since the UI last took them.
    changed: DomainSet,
    /// Counts the changes of the clipboard domain, for the IPC's `clipboard` topic.
    pub(crate) clipboard_gen: u64,
    events: Vec<PanelEvent>,
    /// Something new for the UI this turn.
    news: bool,
    /// What is visible, and what the helper was last told.
    watch: WatchSet,
    watch_sent: WatchSet,
    /// Each service's state, as the helper last reported it.
    pub services: BTreeMap<Service, ServiceState>,
    /// Messages decoded by the link's callback, applied by `panel_refresh`.
    inbox: VecDeque<(ToSkarn, Vec<OwnedFd>)>,
    /// Whether `panel_refresh` has anything to do.
    dirty: bool,
    /// When the first packet of this turn was read, for `max_apply_us`.
    turn_started: Option<Instant>,
    pub clock: Clock,
    /// The timer waking the loop for the next deadline, and that deadline.
    wake: Option<(RegistrationToken, Instant)>,
    /// What the running helper was last told of the config (its `Hello` or a `Config`).
    helper_config: Option<PanelHelperConfig>,
    /// A helper told to stop so that a new one starts once it exited.
    restart_pending: bool,
    /// The running helper is from another build: its end is final.
    cannot_run: bool,
    /// The startup gate waits for the helper's names.
    gate_pending: bool,
    /// Restarts since the panel was switched on.
    restarts: u32,
    /// The tray menus the UI opened, which the helper's end closes.
    open_menus: BTreeSet<ItemId>,
    /// The D-Bus activations waiting for the helper (CORE.6).
    launches: launch::Launches,
    /// `panel_ui_refresh` calls, for the tests.
    pub(crate) ui_refreshes: u64,
    /// The helper's images: what Skarn holds, the sizes, the wallpapers (CORE.3).
    pub images: images::PanelImages,
    /// skarn-auth, its link and what goes on on it (CORE.5).
    pub auth: AuthState,
    /// The clipboard feed: the offer standing, the restores (CORE.4).
    pub clipboard: clipboard::ClipboardFeed,
    #[cfg(test)]
    pub(crate) test: TestPeer,
}

impl Default for PanelCore {
    fn default() -> Self {
        PanelCore {
            helper: HelperSupervisor::new(PANEL_HELPER, false),
            started: false,
            link: None,
            model: PanelModel::default(),
            requests: Requests::default(),
            controls: Controls::default(),
            changed: DomainSet::empty(),
            clipboard_gen: 0,
            events: Vec::new(),
            news: false,
            watch: WatchSet::empty(),
            watch_sent: WatchSet::empty(),
            services: BTreeMap::new(),
            inbox: VecDeque::new(),
            dirty: false,
            turn_started: None,
            clock: Clock::default(),
            wake: None,
            helper_config: None,
            restart_pending: false,
            cannot_run: false,
            gate_pending: false,
            restarts: 0,
            open_menus: BTreeSet::new(),
            launches: launch::Launches::default(),
            ui_refreshes: 0,
            images: images::PanelImages::default(),
            auth: AuthState::default(),
            clipboard: clipboard::ClipboardFeed::default(),
            #[cfg(test)]
            test: TestPeer::default(),
        }
    }
}

impl PanelCore {
    /// Moves the core's clock `by` forward and has the next `panel_refresh` look at the
    /// deadlines, as the core's timer would (the in-process harness's fake clock, A12).
    #[cfg(test)]
    pub(crate) fn advance_clock(&mut self, by: Duration) {
        self.clock.advance(by);
        self.dirty = true;
    }

    /// Whether the helper's handshake is done: requests can go out.
    pub fn connected(&self) -> bool {
        self.link.as_ref().is_some_and(|link| link.hello.is_some())
    }

    /// What `key` shows instead of the model's value (01 §5.4): the UI's own value while the
    /// control is held and for 250 ms after its release, so the helper's echo cannot make a
    /// slider jump.
    pub fn control_shown(&self, key: ControlKey) -> Option<ControlValue> {
        self.controls.shown(key, self.clock.now())
    }

    /// The helper's process state, as `panel-stats` names it.
    pub fn helper_state(&self) -> HelperState {
        if !self.helper.enabled {
            return HelperState::Disabled;
        }
        if let Some(link) = &self.link {
            return match link.hello {
                Some(_) => HelperState::Running,
                None => HelperState::Starting,
            };
        }
        match &self.helper.state {
            ProcState::Idle | ProcState::Running(_) => HelperState::Starting,
            ProcState::Disabled => HelperState::Disabled,
            ProcState::Backoff { .. } => HelperState::Restarting,
            ProcState::Failed(Failure::NotInstalled) => HelperState::Missing,
            ProcState::Failed(Failure::FatalExit(2)) => HelperState::Outdated,
            ProcState::Failed(_) => HelperState::Failed,
        }
    }

    /// Queues a transient event for the UI; the oldest goes when a UI that never takes them let
    /// [`MAX_EVENTS`] pile up.
    fn push_event(&mut self, event: PanelEvent) {
        if self.events.len() >= MAX_EVENTS {
            self.events.remove(0);
            debug!("the panel's UI took no events; dropping the oldest");
        }
        self.events.push(event);
        self.news = true;
    }

    /// `target` gets `failure` instead of an answer; a control's slot is freed.
    fn fail(&mut self, target: ReplyTarget, failure: ReqFailure) {
        match target {
            ReplyTarget::Control(key) => self.controls.replied(key),
            // A wallpaper decode is the images' own (CORE.3).
            ReplyTarget::Wallpaper { generation, .. } => {
                self.images.answers.push((generation, Err(failure)));
                self.dirty = true;
            }
            target => self.push_event(PanelEvent::Reply {
                target,
                result: Err(failure),
            }),
        }
    }

    /// The link's serial, when there is a link.
    fn link_serial(&self) -> Option<u64> {
        self.link.as_ref().map(|link| link.link.serial)
    }
}

/// What `panel_status()` reports (01 §2.6): the IPC area and the test socket's `panel-stats`
/// read it.
#[derive(Clone, Debug, PartialEq)]
pub struct PanelStatus {
    /// `[general] panel`.
    pub enabled: bool,
    pub state: HelperState,
    /// The running helper's pid.
    pub pid: Option<u32>,
    /// Restarts since the panel was switched on.
    pub restarts: u32,
    /// The running helper's version, from its `Hello`.
    pub version: Option<String>,
    pub services: BTreeMap<Service, ServiceState>,
    /// Each domain's replica.
    pub domains: Vec<DomainStatus>,
    /// Requests waiting for their reply.
    pub pending_requests: usize,
    /// skarn-auth (CORE.5).
    pub auth: AuthStatus,
}

/// One replica in [`PanelStatus`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DomainStatus {
    pub domain: Domain,
    pub synced: bool,
    pub stale: bool,
    pub objects: usize,
}

/// Whether a service's state is final for the startup gate (the helper reports `Starting` first).
fn is_final(state: &ServiceState) -> bool {
    !matches!(state, ServiceState::Starting)
}

/// The domain whose objects a control's value shadows.
fn control_domain(key: ControlKey) -> DomainSet {
    match key {
        ControlKey::Volume(_) => DomainSet::AUDIO,
        ControlKey::Seek(_) => DomainSet::PLAYERS,
        ControlKey::Brightness => DomainSet::empty(),
    }
}

/// The helper's process supervisor in the event loop's data, for its timers.
fn panel_helper_process(state: &mut Skarn) -> &mut HelperSupervisor<()> {
    &mut state.panel.core.helper
}

impl Skarn {
    // -----------------------------------------------------------------------------------------
    // Lifecycle (01 §2.3)
    // -----------------------------------------------------------------------------------------

    /// Records the loaded configuration's panel keys, then starts the panel helper when
    /// `[general] panel = true`, making the startup gate wait for its bus names (contract A16).
    /// Called once, by the backend's startup, after the portal and before the startup gate is
    /// armed; from here on [`Skarn::set_panel_enabled`] follows reloads.
    pub fn start_panel(&mut self) {
        if self.panel.core.started {
            return;
        }
        // `apply_panel_config` runs on reloads only (L8): the start is a change from the
        // defaults with the panel off, which every body of `on_panel_config_changed` hears as such. The helper's
        // switch is only recorded then (the core is not started yet).
        let config = self.config.clone();
        self.apply_panel_config(&Config::without_panel(), &config);
        self.panel.core.helper.enabled = self.panel.enabled;
        self.panel.core.started = true;
        if !self.panel.enabled {
            self.panel.core.helper.state = ProcState::Disabled;
            self.panel.core.auth.helper.state = ProcState::Disabled;
            return;
        }
        self.portal.gate.wait_for(GateWaiter::PanelNames);
        self.panel.core.gate_pending = true;
        self.spawn_panel_helper();
        self.panel_auth_start();
    }

    /// Applies `[general] panel`. Before [`Skarn::start_panel`] it is only recorded. Switching
    /// the panel on starts the helper with a clean restart history; switching it off stops it
    /// (SIGTERM, SIGKILL 2 s later) and drops the replicas at once, failing what was pending
    /// with `HelperGone`.
    pub fn set_panel_enabled(&mut self, enabled: bool) {
        let core = &mut self.panel.core;
        if core.helper.enabled == enabled {
            return;
        }
        core.helper.enabled = enabled;
        if !core.started {
            return;
        }
        if enabled {
            info!("[general] panel = true: starting the panel helper");
            core.helper.policy.reset();
            core.restarts = 0;
            self.spawn_panel_helper();
            self.panel_auth_set_enabled(true);
            return;
        }
        info!("[general] panel = false: stopping the panel helper");
        self.panel_link_down();
        let core = &mut self.panel.core;
        core.restart_pending = false;
        core.cannot_run = false;
        core.helper.stop(&self.handle, panel_helper_process);
        core.changed |= core.model.clear();
        core.clipboard_gen += 1;
        core.controls.clear();
        core.services.clear();
        core.watch = WatchSet::empty();
        core.news = true;
        core.dirty = true;
        #[cfg(test)]
        {
            core.test.attached = false;
        }
        self.panel_names_reported();
        self.panel_auth_set_enabled(false);
    }

    /// Compositor exit: SIGTERM to the helper, without waiting (it also exits at the end of its
    /// link, which closes with Skarn).
    pub fn stop_panel(&self) {
        self.panel.core.helper.terminate_all();
        self.panel_auth_terminate();
    }

    /// The body of `on_panel_config_changed` for the core: the helper on or off, and its
    /// `Config` when a key it is built from changed (04 §1.6). A favourites file moved to another
    /// directory restarts a sandboxed helper, whose Landlock domain was fixed at its start
    /// (contract A28); `sandbox` itself applies at the next start.
    pub(crate) fn panel_core_config_changed(&mut self, diff: &PanelConfigDiff) {
        if let Some(enabled) = diff.enabled {
            // Switched on, the helper's `Hello` carries the config as it now is.
            self.set_panel_enabled(enabled);
            return;
        }
        if !self.panel.enabled {
            return;
        }
        if let Some(config) = &diff.helper {
            self.panel_helper_config_changed(config);
        }
        if let Some(config) = &diff.auth {
            self.panel_auth_config_changed(config);
        }
    }

    fn panel_helper_config_changed(&mut self, config: &PanelHelperConfig) {
        if let Err(err) = config.validate() {
            warn!("the panel helper keeps its configuration: [panel] {err}");
            return;
        }
        let core = &mut self.panel.core;
        // No helper connected: the next one's `Hello` carries it.
        let Some(current) = core.helper_config.as_ref() else {
            return;
        };
        if current.sandbox && current.favourites_file.parent() != config.favourites_file.parent() {
            info!(
                favourites = %config.favourites_file.display(),
                "the favourites file moved to another directory, outside the panel helper's sandbox; restarting it"
            );
            self.panel_restart_helper();
            return;
        }
        core.helper_config = Some(config.clone());
        self.panel_queue(ToHelper::Config(config.clone()));
    }

    /// Stops the running helper and starts a new one as soon as it exited (not a failure: the
    /// policy does not count it).
    fn panel_restart_helper(&mut self) {
        self.panel_link_down();
        let core = &mut self.panel.core;
        core.restarts += 1;
        #[cfg(test)]
        if core.test.attached {
            core.test.spawns += 1;
            core.helper.state = ProcState::Idle;
            return;
        }
        match std::mem::replace(&mut core.helper.state, ProcState::Idle) {
            ProcState::Running(mut process) => {
                process.terminate(&self.handle, panel_helper_process);
                core.helper.stopping.push(process);
                core.restart_pending = true;
            }
            // Nothing runs: the next start has the new config anyway.
            state => core.helper.state = state,
        }
    }

    /// The config the helper gets in its `Hello`, and Skarn's side of the handshake (01 §5.1).
    fn panel_hello(&self) -> Result<SkarnHello, BoundError> {
        let config = self
            .config
            .panel
            .helper_config(&self.config.lock, &self.config.decorations, &PathEnv::current());
        let hello = SkarnHello {
            build: BUILD_ID,
            skarn_pid: std::process::id(),
            config,
            sizes: self.panel_image_sizes(),
            held_images: self.panel.core.images.held_images(),
            locked: self.is_locked(),
            watch: self.panel.core.watch,
        };
        hello.validate()?;
        Ok(hello)
    }

    /// Starts the helper over a fresh socket pair and writes its `Hello`; a failure goes through
    /// the policy like an exit.
    fn spawn_panel_helper(&mut self) {
        #[cfg(test)]
        if self.panel.core.test.attached {
            self.panel.core.test.spawns += 1;
            self.panel.core.helper.state = ProcState::Idle;
            return;
        }
        #[cfg(test)]
        let binary = self
            .panel
            .core
            .test
            .binary
            .clone()
            .or_else(|| self.panel.core.helper.binary());
        #[cfg(not(test))]
        let binary = self.panel.core.helper.binary();
        let Some(binary) = binary else {
            warn!(
                "{} was found neither through {}, next to skarn nor in {}: the panel draws, but without apps, \
                 notifications, the tray, audio or the rest of its helper (from a source tree, start Skarn with \
                 `cargo run`, or build it with `cargo build --workspace`)",
                PANEL_HELPER.binary,
                PANEL_HELPER.env_override,
                helpers::LIBEXECDIR
            );
            self.panel_helper_failed(Failure::NotInstalled);
            return;
        };
        let hello = match self.panel_hello() {
            Ok(hello) => hello,
            Err(err) => {
                error!("cannot start the panel helper: its configuration breaks a bound: {err}");
                self.panel_helper_failed(Failure::FatalExit(2));
                return;
            }
        };
        let pair = rustix::net::socketpair(AddressFamily::UNIX, SocketType::SEQPACKET, SocketFlags::CLOEXEC, None);
        let (ours, theirs) = match pair {
            Ok(pair) => pair,
            Err(err) => {
                warn!("cannot make the panel helper's link: {err}");
                self.panel_helper_ended(HelperExit::NotStarted);
                return;
            }
        };
        let serial = self.panel.core.helper.next_serial();
        let env = self.child_env();
        let mut child = match spawn_helper(&binary, theirs, &env) {
            Ok(child) => child,
            Err(err) => {
                warn!(binary = %binary.display(), "cannot start the panel helper: {err}");
                self.panel_helper_ended(HelperExit::NotStarted);
                return;
            }
        };
        let pidfd = match helpers::watch_exit(&self.handle, &child, move |state: &mut Skarn| {
            state.panel_helper_exited(serial)
        }) {
            Ok(pidfd) => pidfd,
            Err(err) => {
                warn!("cannot watch the panel helper: {err}");
                let _ = child.kill();
                let _ = child.wait();
                self.panel_helper_ended(HelperExit::NotStarted);
                return;
            }
        };
        info!(pid = child.id(), binary = %binary.display(), "panel helper started");
        self.panel.core.helper.state = ProcState::Running(HelperProcess::new(&PANEL_HELPER, serial, child, pidfd, ()));
        self.panel_open_link(ours, serial, hello);
    }

    /// Registers `socket` as the helper's link and writes the `Hello` at once; the helper has
    /// [`HELLO_TIMEOUT`] to answer.
    fn panel_open_link(&mut self, socket: OwnedFd, serial: u64, hello: SkarnHello) {
        let mut link = match Link::new(socket, serial) {
            Ok(link) => link,
            Err(err) => {
                warn!("cannot use the panel helper's link: {err}");
                self.panel_end_link(serial, false);
                return;
            }
        };
        let source = Generic::new(link.fd(), Interest::READ, Mode::Level);
        match self
            .handle
            .insert_source(source, move |_, _, state| Ok(state.panel_link_readable(serial)))
        {
            Ok(token) => link.read_token = Some(token),
            Err(err) => {
                warn!("cannot watch the panel helper's link: {}", err.error);
                self.panel_end_link(serial, false);
                return;
            }
        }
        let core = &mut self.panel.core;
        core.link = Some(PanelLink {
            link,
            hello: None,
            hello_deadline: core.clock.now() + HELLO_TIMEOUT,
            last_seq: None,
        });
        core.watch_sent = hello.watch;
        core.helper_config = Some(hello.config.clone());
        core.images.sizes_sent = Some(hello.sizes);
        self.panel_queue(ToHelper::Hello(hello));
        self.panel_flush(false);
    }

    /// A test's peer (`skarn_panel_proto::testing::Peer`) takes the helper's place on `link`
    /// (01 §13.2, contract A12): the panel is switched on and started, Skarn's `Hello` is written
    /// at once, and from then on the core treats the peer as its helper, except that a restart
    /// only counts ([`TestPeer::spawns`]) until the test attaches the next peer. `auth` is the
    /// auth link's fd: a peer attached in skarn-auth's place (`attach_auth_for_test`).
    #[cfg(test)]
    pub(crate) fn attach_for_test(&mut self, link: OwnedFd, auth: Option<OwnedFd>) {
        self.panel_link_down();
        self.panel.enabled = true;
        let core = &mut self.panel.core;
        core.started = true;
        core.helper.enabled = true;
        core.test.attached = true;
        // A pending restart is this attach.
        if let ProcState::Backoff { timer } = std::mem::replace(&mut core.helper.state, ProcState::Idle) {
            self.handle.remove(timer);
        }
        let hello = self.panel_hello().expect("the test's config makes a valid hello");
        let serial = self.panel.core.helper.next_serial();
        self.panel_open_link(link, serial, hello);
        if let Some(auth) = auth {
            self.attach_auth_for_test(auth);
        }
    }

    // -----------------------------------------------------------------------------------------
    // The process's end
    // -----------------------------------------------------------------------------------------

    /// The pidfd reports that the process with `serial` exited.
    fn panel_helper_exited(&mut self, serial: u64) {
        let core = &mut self.panel.core;
        if let Some(process) = core.helper.take_stopping(serial) {
            let (exit, ()) = process.reap(&self.handle);
            info!(%exit, "panel helper stopped");
            if std::mem::take(&mut core.restart_pending) && core.helper.enabled {
                self.spawn_panel_helper();
            }
            return;
        }
        let Some(process) = core.helper.take_running(serial) else {
            return;
        };
        let uptime = process.started.elapsed();
        let pid = process.child.id();
        let (exit, ()) = process.reap(&self.handle);
        if self.panel.core.link_serial() == Some(serial) {
            self.panel_link_down();
        }
        // A helper from another build that did not exit 2 itself still cannot run here.
        let exit = match std::mem::take(&mut self.panel.core.cannot_run) {
            true => HelperExit::Code(2),
            false => exit,
        };
        warn!(pid, %exit, ?uptime, "the panel helper exited");
        self.panel_helper_ended(exit);
    }

    /// The helper ended (or never started): restart it after the policy's delay, or give up.
    fn panel_helper_ended(&mut self, exit: HelperExit) {
        let after = self
            .panel
            .core
            .helper
            .after_exit(&self.handle, exit, |state: &mut Skarn| state.panel_backoff_over());
        match after {
            AfterExit::Backoff(delay) => info!("restarting the panel helper in {delay:?}"),
            AfterExit::RestartNow => {
                self.panel.core.restarts += 1;
                self.spawn_panel_helper();
            }
            AfterExit::Failed(failure) => self.panel_helper_failed(failure),
        }
    }

    /// The restart delay is over.
    fn panel_backoff_over(&mut self) {
        // The timer firing is the one in the state; it goes away on its own.
        if self.panel.core.helper.is_backing_off() {
            self.panel.core.restarts += 1;
            self.spawn_panel_helper();
        }
    }

    /// Gives up on the helper until the panel is switched off and on.
    fn panel_helper_failed(&mut self, failure: Failure) {
        match failure {
            // Said where it was looked for.
            Failure::NotInstalled => {}
            Failure::FatalExit(code) => {
                error!("the panel helper cannot run in this session (exit code {code}); not restarting it")
            }
            Failure::TooManyRestarts => error!(
                "the panel helper ended again after {} restarts within {} s; giving up on it until [general] panel \
                 is switched off and on",
                helpers::RestartPolicy::MAX_RESTARTS,
                helpers::RestartPolicy::WINDOW.as_secs()
            ),
        }
        self.panel.core.helper.state = ProcState::Failed(failure);
        self.panel.core.dirty = true;
        self.panel_names_reported();
    }

    /// The link of `serial` is over (a broken rule, its end, a stuck or hung helper): it goes
    /// now, and the process follows, told to stop (SIGTERM, SIGKILL after 2 s) if it has not
    /// exited already; its exit then goes through the policy. `cannot_run`: from another build,
    /// never restarted.
    fn panel_end_link(&mut self, serial: u64, cannot_run: bool) {
        if self.panel.core.link_serial() == Some(serial) {
            self.panel_link_down();
        }
        let core = &mut self.panel.core;
        #[cfg(test)]
        if core.test.attached {
            core.helper.state = ProcState::Idle;
            let exit = HelperExit::Code(if cannot_run { 2 } else { 1 });
            self.panel_helper_ended(exit);
            return;
        }
        if let Some(process) = core.helper.running_mut().filter(|process| process.serial == serial) {
            core.cannot_run |= cannot_run;
            debug!(
                pid = process.child.id(),
                "stopping the panel helper; SIGKILL in {KILL_TIMEOUT:?}"
            );
            process.terminate(&self.handle, panel_helper_process);
        }
    }

    /// The link is gone: its sources go, every replica turns stale (still drawn, dimmed), what
    /// was pending fails with `HelperGone`, the controls' slots free up and open tray menus
    /// close.
    fn panel_link_down(&mut self) {
        let core = &mut self.panel.core;
        let Some(mut link) = core.link.take() else {
            return;
        };
        link.link.remove_sources(&self.handle, true);
        core.inbox.clear();
        core.turn_started = None;
        core.changed |= core.model.mark_stale();
        core.clipboard_gen += 1;
        for target in core.requests.take_all() {
            core.fail(target, ReqFailure::HelperGone);
        }
        core.controls.helper_gone();
        for item in std::mem::take(&mut core.open_menus) {
            core.push_event(PanelEvent::MenuGone { item });
        }
        core.helper_config = None;
        core.watch_sent = WatchSet::empty();
        // The helper's sleep inhibitor went with it: nobody waits for an answer.
        core.auth.sleeps.clear();
        core.clipboard.link_down();
        core.news = true;
        core.dirty = true;
        self.panel_images_link_down();
    }

    /// The startup gate's `PanelNames` waiter reports, once.
    fn panel_names_reported(&mut self) {
        if std::mem::take(&mut self.panel.core.gate_pending) {
            self.startup_gate_ready(GateWaiter::PanelNames);
        }
    }

    /// A broken rule of 01 §4.5: logged with its kind, never the content.
    fn panel_protocol_error(&mut self, serial: u64, err: ProtocolError) {
        warn!(
            kind = err.kind(),
            "the panel helper broke the protocol: {err}; restarting it"
        );
        let cannot_run = matches!(err, ProtocolError::BuildMismatch { .. });
        self.panel_end_link(serial, cannot_run);
    }

    // -----------------------------------------------------------------------------------------
    // The link's sources
    // -----------------------------------------------------------------------------------------

    /// The link of `serial` is readable: reads within the budget, decodes, checks the bounds and
    /// stages; `panel_refresh` applies. The source goes away with its link.
    fn panel_link_readable(&mut self, serial: u64) -> PostAction {
        let core = &mut self.panel.core;
        let Some(link) = core.link.as_mut().filter(|link| link.link.serial == serial) else {
            return PostAction::Remove;
        };
        let read = link.link.read();
        self.panel.stats.helpers.panel.packets_in += read.packets;
        if !read.messages.is_empty() {
            core.turn_started.get_or_insert_with(Instant::now);
            core.requests.helper_spoke();
            core.dirty = true;
        }
        let mut broken = None;
        for message in read.messages {
            match wire::decode_message::<ToSkarn>(message) {
                Ok((message, fds)) => match message.validate() {
                    Ok(()) => core.inbox.push_back((message, fds)),
                    Err(error) => {
                        broken = Some(ProtocolError::Bound {
                            kind: message.kind(),
                            error,
                        });
                        break;
                    }
                },
                Err(err) => {
                    broken = Some(ProtocolError::Wire(err));
                    break;
                }
            }
        }
        let end = match (broken, read.end) {
            (Some(err), _) => Some(Err(err)),
            (None, Some(LinkEnd::Closed)) => Some(Ok(())),
            (None, Some(LinkEnd::Wire(err))) => Some(Err(ProtocolError::Wire(err))),
            (None, None) => None,
        };
        let Some(end) = end else {
            return PostAction::Continue;
        };
        // This source removes itself.
        if let Some(link) = self.panel.core.link.as_mut() {
            link.link.read_token = None;
        }
        match end {
            Ok(()) => {
                info!("the panel helper closed its link");
                self.panel_end_link(serial, false);
            }
            Err(err) => self.panel_protocol_error(serial, err),
        }
        PostAction::Remove
    }

    /// Sends what is queued as far as the socket takes it, watching for writability while
    /// something is left. `from_source`: called by the write source, which then goes away by
    /// itself when the queue is empty.
    fn panel_flush(&mut self, from_source: bool) -> PostAction {
        let now = self.panel.core.clock.now();
        let Some(link) = self.panel.core.link.as_mut() else {
            return PostAction::Remove;
        };
        let serial = link.link.serial;
        let result = link.link.flush(now);
        match result {
            Ok(sent) => {
                self.panel.stats.helpers.panel.packets_out += sent;
                let queued = link.link.has_queued();
                if from_source {
                    if queued {
                        return PostAction::Continue;
                    }
                    link.link.write_token = None;
                    return PostAction::Remove;
                }
                match (queued, link.link.write_token) {
                    (true, None) => {
                        let source = Generic::new(link.link.write_fd(), Interest::WRITE, Mode::Level);
                        match self
                            .handle
                            .insert_source(source, move |_, _, state| Ok(state.panel_link_writable(serial)))
                        {
                            Ok(token) => {
                                if let Some(link) = self.panel.core.link.as_mut() {
                                    link.link.write_token = Some(token);
                                }
                            }
                            Err(err) => warn!("cannot wait for the panel helper's link: {}", err.error),
                        }
                    }
                    (false, Some(token)) => {
                        link.link.write_token = None;
                        self.handle.remove(token);
                    }
                    _ => {}
                }
                PostAction::Continue
            }
            Err(errno) => {
                if from_source {
                    link.link.write_token = None;
                }
                match errno {
                    Errno::PIPE | Errno::CONNRESET => {
                        info!("the panel helper closed its link");
                        self.panel_end_link(serial, false);
                    }
                    errno => self.panel_protocol_error(serial, ProtocolError::Wire(WireError::Io(errno))),
                }
                PostAction::Remove
            }
        }
    }

    /// The link of `serial` can take more.
    fn panel_link_writable(&mut self, serial: u64) -> PostAction {
        if self.panel.core.link_serial() != Some(serial) {
            return PostAction::Remove;
        }
        self.panel_flush(true)
    }

    /// Queues `msg` for the helper; `panel_refresh` sends it. A full queue means a stuck helper.
    fn panel_queue(&mut self, msg: ToHelper) {
        self.panel_queue_with(msg, Vec::new());
    }

    /// [`Skarn::panel_queue`] of a message that carries `fds`, which the link closes once sent
    /// (or at once, without a link).
    fn panel_queue_with(&mut self, msg: ToHelper, fds: Vec<OwnedFd>) {
        let now = self.panel.core.clock.now();
        let Some(link) = self.panel.core.link.as_mut() else {
            return;
        };
        let serial = link.link.serial;
        match link.link.queue(&msg, fds, now) {
            Ok(()) => self.panel.core.dirty = true,
            Err(err) => self.panel_protocol_error(serial, ProtocolError::Queue(err)),
        }
    }

    // -----------------------------------------------------------------------------------------
    // The per-turn step (01 §2.4)
    // -----------------------------------------------------------------------------------------

    /// What drawing evicted and what the outputs became need a look every turn (CORE.3), and the
    /// wallpaper bands follow the pictures and their uploads (CMP.13). What that changed is
    /// repainted now: the host's repaints are otherwise only taken after a frame, and an idle
    /// desktop draws none.
    fn panel_bands_poll(&mut self) {
        if !self.panel.enabled {
            return;
        }
        self.panel_images_poll();
        self.panel_wallpaper_poll();
        if self.panel.host.repaints_pending() {
            self.panel_host_flush();
        }
    }

    /// Once per main-loop turn, after everything that changes windows, focus, the lock and idle
    /// (after `idle_refresh`, before `ipc_refresh`): the helper's batches that completed this
    /// turn are applied, requests past their deadline fail, the UI is told once, and the watch
    /// set, the controls' values and everything queued go out. Returns at once when the panel
    /// is off or nothing happened: it never blocks, and does work in proportion to what changed.
    pub fn panel_refresh(&mut self) {
        self.panel_bands_poll();
        if !self.panel.core.dirty {
            return;
        }
        self.panel.core.dirty = false;
        let now = self.panel.core.clock.now();

        // 1. What the helper sent, in order; batches apply at their `Done`.
        let mut applied = false;
        while let Some((message, fds)) = self.panel.core.inbox.pop_front() {
            match self.panel_apply_message(message, fds) {
                Ok(done) => applied |= done,
                Err(err) => {
                    if let Some(serial) = self.panel.core.link_serial() {
                        self.panel_protocol_error(serial, err);
                    }
                    break;
                }
            }
        }
        if let Some(started) = self.panel.core.turn_started.take() {
            if applied {
                let us = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
                self.panel.stats.note_apply_us(us);
            }
        }
        // What skarn-auth sent.
        self.panel_auth_apply();

        // 2. Deadlines: requests, the handshake, a queue the helper does not take.
        let core = &mut self.panel.core;
        let (expired, hung) = core.requests.expire(now);
        for target in expired {
            core.fail(target, ReqFailure::Timeout);
        }
        let overdue = core.link.as_ref().and_then(|link| {
            if hung {
                Some(ProtocolError::Hung)
            } else if link.hello.is_none() && now >= link.hello_deadline {
                Some(ProtocolError::NoHello)
            } else if link.link.stuck_at().is_some_and(|at| now >= at) {
                Some(ProtocolError::Stuck)
            } else {
                None
            }
        });
        if let (Some(err), Some(serial)) = (overdue, core.link_serial()) {
            self.panel_protocol_error(serial, err);
        }
        // The wallpapers' decodes, answers and fades (CORE.3).
        self.panel_wallpaper_refresh();
        // A picture the helper sent this turn is looked at this turn: on an idle desktop there
        // may be no other (the wallpaper at startup waited for the pointer to move).
        self.panel_bands_poll();
        self.panel_auth_deadlines(now);
        let core = &mut self.panel.core;
        for key in core.controls.settle(now) {
            core.changed |= control_domain(key);
            core.news = true;
        }

        // The D-Bus activations answered or failed are Skarn's, not the UI's: a failed one
        // starts its entry's argv.
        self.panel_launch_replies();
        // The IPC's clipboard requests are answered the same way.
        self.ipc_clipboard_replies();

        // 3. The UI hears of the turn once, whatever the number of messages.
        if std::mem::take(&mut self.panel.core.news) {
            self.panel.core.ui_refreshes += 1;
            self.panel_ui_refresh();
        }

        // 4. and 5. What is visible, and the controls' values whose slot is free.
        if self.panel.core.connected() {
            let core = &mut self.panel.core;
            if core.watch != core.watch_sent {
                core.watch_sent = core.watch;
                let watch = core.watch;
                self.panel_queue(ToHelper::Watch(watch));
            }
            let due = self.panel.core.controls.due(now);
            for (key, value) in due {
                self.panel_send_control(key, value, now);
            }
        }

        // 6. Everything queued, as far as the sockets take it.
        self.panel_flush(false);
        self.auth_flush(false);
        // Whatever marked the core dirty during the step (a request the UI made, the link's end)
        // has it looked at again next turn.
        self.panel_arm_wake(now);
    }

    /// Applies one staged message: whether it was a `Done`.
    fn panel_apply_message(&mut self, message: ToSkarn, fds: Vec<OwnedFd>) -> Result<bool, ProtocolError> {
        let core = &mut self.panel.core;
        let Some(link) = core.link.as_mut() else {
            return Ok(false);
        };
        if link.hello.is_none() {
            let ToSkarn::Hello(hello) = message else {
                return Err(ProtocolError::BeforeHello(message.kind()));
            };
            if hello.build != BUILD_ID {
                return Err(ProtocolError::BuildMismatch { theirs: hello.build });
            }
            info!(pid = hello.pid, version = hello.version, "panel helper connected");
            link.hello = Some(hello);
            core.news = true;
            // The wallpapers' decodes go to this helper once its `Prefs` came.
            core.images.wallpaper_dirty = true;
            return Ok(false);
        }
        let model = |result: Result<(), ModelError>| result.map(|()| false).map_err(ProtocolError::Model);
        match message {
            ToSkarn::Hello(_) => Err(ProtocolError::SecondHello),
            ToSkarn::Status { service, state } => {
                if core.services.get(&service) != Some(&state) {
                    core.services.insert(service, state.clone());
                    core.news = true;
                    self.on_panel_service_changed(service, &state);
                }
                self.panel_check_names();
                Ok(false)
            }
            ToSkarn::Snapshot { domain } => model(core.model.stage(Staged::Snapshot(domain))),
            ToSkarn::Upsert(object) => model(core.model.stage(Staged::Upsert(object))),
            ToSkarn::Remove(reference) => model(core.model.stage(Staged::Remove(reference))),
            ToSkarn::Event(event) => model(core.model.stage(Staged::Event(event))),
            ToSkarn::Done { seq } => {
                if let Some(last) = link.last_seq.filter(|last| seq <= *last) {
                    return Err(ProtocolError::DoneOutOfOrder { last, seq });
                }
                link.last_seq = Some(seq);
                let applied = core.model.apply_done().map_err(ProtocolError::Model)?;
                if applied.changed.contains(DomainSet::PREFS) {
                    core.images.wallpaper_dirty = true;
                }
                if applied.changed.contains(DomainSet::CLIPBOARD) {
                    core.clipboard_gen += 1;
                }
                if !applied.changed.is_empty() {
                    core.changed |= applied.changed;
                    core.news = true;
                }
                let mut sleeps = Vec::new();
                for event in applied.events {
                    core.push_event(match event {
                        Event::NotificationArrived { id, replaced } => PanelEvent::NotificationArrived { id, replaced },
                        Event::MenuChanged { item, generation, tree } => {
                            PanelEvent::MenuChanged { item, generation, tree }
                        }
                        Event::LockRequested => PanelEvent::LockRequested,
                        Event::NetAttemptFailed { name, failure } => PanelEvent::NetAttemptFailed { name, failure },
                        Event::BtAttemptFailed { name, op, failure } => {
                            PanelEvent::BtAttemptFailed { name, op, failure }
                        }
                        // The auth glue records it (its 4 s patience) and passes it on.
                        Event::SleepImminent { cookie } => {
                            sleeps.push(cookie);
                            continue;
                        }
                    });
                }
                for cookie in sleeps {
                    self.panel_sleep_imminent(cookie);
                }
                Ok(true)
            }
            ToSkarn::Reply { req, result } => {
                // A restore's memfds, one per entry, are the clipboard feed's.
                let mut restore = None;
                let mut ipc_clipboard = None;
                match core.requests.answer(req) {
                    // The IPC's clipboard requests: a read or a copy gets the forms, and the
                    // others (a delete, a failure) come back as events for the IPC to take.
                    Answered::Pending(ReplyTarget::IpcClipboard { job }) => match result {
                        Ok(skarn_panel_proto::panel::Answer::ClipboardContent { entries }) => {
                            ipc_clipboard = Some((job, entries));
                        }
                        result => core.push_event(PanelEvent::Reply {
                            target: ReplyTarget::IpcClipboard { job },
                            result,
                        }),
                    },
                    Answered::Pending(ReplyTarget::Control(key)) => {
                        // A slider whose value the helper refuses would otherwise just not move.
                        if let Err(failure) = &result {
                            warn!(?key, ?failure, "the helper refused a control's value");
                        }
                        core.controls.replied(key);
                    }
                    Answered::Pending(ReplyTarget::Wallpaper { generation, .. }) => {
                        core.images.answers.push((generation, result));
                    }
                    Answered::Pending(target) => {
                        // Nobody waits for these (a mute, a default sink, a card's profile): a
                        // refusal must not be silent.
                        if let (ReplyTarget::None, Err(failure)) = (&target, &result) {
                            warn!(req = req.0, ?failure, "the helper refused a request");
                        }
                        if let (ReplyTarget::Menu { item, .. }, Ok(skarn_panel_proto::panel::Answer::Menu(_))) =
                            (&target, &result)
                        {
                            core.open_menus.insert(*item);
                        }
                        if let (
                            ReplyTarget::ClipboardRestore { .. },
                            Ok(skarn_panel_proto::panel::Answer::ClipboardContent { entries }),
                        ) = (&target, &result)
                        {
                            restore = Some(entries.clone());
                        }
                        core.push_event(PanelEvent::Reply { target, result });
                    }
                    Answered::Late => debug!(req = req.0, "a reply after its deadline; dropped"),
                    Answered::Unknown => return Err(ProtocolError::UnknownReply(req)),
                }
                match (restore, ipc_clipboard) {
                    (Some(entries), _) => self.panel_clipboard_content(entries, fds, None),
                    (None, Some((job, entries))) => self.ipc_clipboard_content(job, entries, fds),
                    // Any other reply's fds (a late restore's) are closed.
                    (None, None) => drop(fds),
                }
                Ok(false)
            }
            ToSkarn::Image(def) => self.panel_image_defined(def, fds).map(|()| false),
            ToSkarn::ImageGone { id } => {
                self.panel_image_gone(id);
                Ok(false)
            }
            ToSkarn::ClipboardWant { serial, mime_type } => {
                self.panel_clipboard_want(serial, mime_type);
                Ok(false)
            }
        }
    }

    /// The startup gate's `PanelNames` waiter reports once the helper has a final state for both
    /// of its well-known names (contract A16).
    fn panel_check_names(&mut self) {
        let services = &self.panel.core.services;
        let settled = [Service::Notifications, Service::TrayWatcher]
            .iter()
            .all(|service| services.get(service).is_some_and(is_final));
        if settled {
            self.panel_names_reported();
        }
    }

    /// Sends `key`'s `value` as its request.
    fn panel_send_control(&mut self, key: ControlKey, value: ControlValue, now: Instant) {
        let body = match (key, value) {
            (ControlKey::Volume(node), ControlValue::Volume(volume)) => Req::SetVolume {
                node,
                volume: if volume.is_finite() {
                    volume.clamp(0.0, MAX_VOLUME)
                } else {
                    0.0
                },
            },
            (ControlKey::Seek(id), ControlValue::SeekUs(position_us)) => {
                // The seek names the track it was meant for: a player that moved on ignores it.
                let Some(player) = self.panel.core.model.player(&id) else {
                    return;
                };
                Req::MprisSetPosition {
                    player: id,
                    generation: player.generation,
                    track: player.track.id.clone(),
                    position_us: position_us.max(0),
                }
            }
            (key, value) => {
                warn!(?key, ?value, "a panel control got a value of another kind; dropped");
                return;
            }
        };
        let core = &mut self.panel.core;
        let req = core.requests.insert(&body, ReplyTarget::Control(key), now);
        core.controls.sent(key, req, now);
        self.panel_queue(ToHelper::Request { req, body });
    }

    /// Arms the one timer that wakes the loop for the core's next deadline (a request's, the
    /// handshake's, the stuck queue's, a control's), or none: an idle panel has no timer.
    fn panel_arm_wake(&mut self, now: Instant) {
        let core = &mut self.panel.core;
        let link = core.link.as_ref();
        let next = [
            core.requests.next_deadline(),
            core.controls.next_deadline(),
            link.filter(|link| link.hello.is_none()).map(|link| link.hello_deadline),
            link.and_then(|link| link.link.stuck_at()),
            core.images.next_deadline(),
            core.auth.next_deadline(),
        ]
        .into_iter()
        .flatten()
        .min();
        if core.wake.is_some_and(|(_, at)| Some(at) == next) {
            return;
        }
        if let Some((token, _)) = core.wake.take() {
            self.handle.remove(token);
        }
        let Some(at) = next else {
            return;
        };
        let timer = Timer::from_duration(at.saturating_duration_since(now));
        match self.handle.insert_source(timer, |_, _, state| {
            // This timer is the one firing: it goes away on its own.
            state.panel.core.wake = None;
            state.panel.core.dirty = true;
            TimeoutAction::Drop
        }) {
            Ok(token) => self.panel.core.wake = Some((token, at)),
            Err(err) => warn!("cannot arm the panel core's timer: {}", err.error),
        }
    }

    // -----------------------------------------------------------------------------------------
    // For the drawing areas (01 §2.6)
    // -----------------------------------------------------------------------------------------

    /// What changed since the UI last looked: the domains, and the transient events in order.
    pub fn panel_take_changes(&mut self) -> (DomainSet, Vec<PanelEvent>) {
        let core = &mut self.panel.core;
        (std::mem::take(&mut core.changed), std::mem::take(&mut core.events))
    }

    /// The transient events `wanted` picks, taken out in order; the others stay for
    /// [`Skarn::panel_take_changes`] (the components take theirs as each learns to, CMP.8 first).
    pub fn panel_take_events(&mut self, wanted: impl Fn(&PanelEvent) -> bool) -> Vec<PanelEvent> {
        let events = std::mem::take(&mut self.panel.core.events);
        let (taken, kept) = events.into_iter().partition(|event| wanted(event));
        self.panel.core.events = kept;
        taken
    }

    /// Sends `body` to the helper: its reply comes back as [`PanelEvent::Reply`] with `target`,
    /// or as `Timeout` or `HelperGone`. A request that breaks a bound is not sent; it fails with
    /// `Invalid`. Refused while no helper is connected.
    pub fn panel_request(&mut self, body: Req, target: ReplyTarget) -> Result<ReqId, NotConnected> {
        if !self.panel.enabled || !self.panel.core.connected() {
            return Err(NotConnected);
        }
        let core = &mut self.panel.core;
        let now = core.clock.now();
        let req = core.requests.insert(&body, target.clone(), now);
        if let Err(err) = body.validate() {
            warn!("a panel request breaks a bound, not sent: {err}");
            core.requests.answer(req);
            core.fail(target, ReqFailure::Invalid(err.to_string()));
            core.dirty = true;
            return Ok(req);
        }
        if let Req::MenuClosed { item } = &body {
            core.open_menus.remove(item);
        }
        self.panel_queue(ToHelper::Request { req, body });
        Ok(req)
    }

    /// The UI set `key` to `value` (a slider moved): sent when no request of the key is in
    /// flight, else replacing the value waiting for the reply (latest wins, 01 §5.4).
    pub fn panel_set_control(&mut self, key: ControlKey, value: ControlValue) {
        if !self.panel.enabled {
            return;
        }
        self.panel.core.controls.set(key, value);
        self.panel.core.dirty = true;
    }

    /// The UI let go of `key` (the drag ended).
    pub fn panel_release_control(&mut self, key: ControlKey) {
        let core = &mut self.panel.core;
        let now = core.clock.now();
        core.controls.release(key, now);
        core.dirty = true;
    }

    /// The UI shows `watch` (a stats card, the clipboard manager, …): the helper keeps those
    /// fresh and lets the rest rest.
    pub fn panel_set_watch(&mut self, watch: WatchSet) {
        let core = &mut self.panel.core;
        if core.watch != watch {
            core.watch = watch;
            core.dirty = true;
        }
    }

    /// The body of `on_lock_changed` for the core: the helper hears the session's lock state
    /// (logind's `LockedHint`); skarn-auth hears it too, and the auth glue looks at its polkit
    /// queue and sleep locks again ([`Skarn::panel_auth_lock_changed`]).
    pub(crate) fn panel_lock_changed(&mut self, locked: bool) {
        self.panel_auth_lock_changed(locked);
        if !self.panel.enabled {
            return;
        }
        if self.panel.core.connected() {
            self.panel_queue(ToHelper::LockState { locked });
        }
    }

    /// Where the panel and its helper stand.
    pub fn panel_status(&self) -> PanelStatus {
        let core = &self.panel.core;
        let pid = match &core.helper.state {
            ProcState::Running(process) => Some(process.child.id()),
            _ => None,
        };
        PanelStatus {
            enabled: self.panel.enabled,
            state: core.helper_state(),
            pid,
            restarts: core.restarts,
            version: core
                .link
                .as_ref()
                .and_then(|link| link.hello.as_ref())
                .map(|hello| hello.version.clone()),
            services: core.services.clone(),
            domains: Domain::ALL
                .iter()
                .map(|&domain| {
                    let replica = core.model.domain(domain);
                    DomainStatus {
                        domain,
                        synced: replica.synced,
                        stale: replica.stale,
                        objects: replica.len(),
                    }
                })
                .collect(),
            pending_requests: core.requests.len(),
            auth: self.panel_auth_status(),
        }
    }
}
