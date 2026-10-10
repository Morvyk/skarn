//! logind (01 §6.3.11, §7.3.12): the power actions and what the machine can do, the sleep lock's
//! delay inhibitor, and the session's lock signals.
//!
//! Two services, because Skarn talks to them through different queues:
//!
//! * [`Service::Power`] publishes [`PowerCaps`] (`CanSuspend`, `CanHibernate`, `CanReboot`,
//!   `CanPowerOff`) at start and again before every `Power` request, and answers those requests
//!   with logind's `Suspend`, `Hibernate`, `Reboot` or `PowerOff` called with `interactive =
//!   false` (contract A19): a power action never raises an authentication dialog, and an action
//!   logind answers `challenge` (or `no`, `na`) is refused here without asking, as the power grid
//!   disables its tile. Log out is Skarn's own `exit`, never the helper's.
//! * [`Service::SleepLock`] holds a `delay` inhibitor for sleep while `[lock] lock_on_sleep` is on.
//!   On `PrepareForSleep(true)` it sends `SleepImminent { cookie }` and keeps the inhibitor until
//!   Skarn answers `SleepLockReady` with that cookie (Skarn answers within 4 s whatever happens,
//!   contract A11, and logind stops waiting after its own `InhibitDelayMaxUSec` in any case); on
//!   `PrepareForSleep(false)` it takes a new one for the next sleep. The same service passes the
//!   session's `Lock` on as `LockRequested` while `[lock] lock_on_logind_request` is on, ignores
//!   `Unlock` (the bus never unlocks the session, 03 C24), and mirrors Skarn's `LockState` into the
//!   session's `SetLockedHint`, which other programs read.
//!
//! Both only ever talk to the system bus the helper was given ([`crate::BusAddresses`]): the tests
//! give a private one with `skarn_testkit::FakeLogind` on it, so no test can reach the real logind.

use std::time::Duration;

use futures_util::StreamExt;
use skarn_panel_proto::common::Unavailable;
use skarn_panel_proto::panel::{
    Answer, BrightnessChange, Can, Domain, Event, Failure, Object, PowerAction, PowerCaps, Req, Service, ServiceState,
};
use zbus::proxy::CacheProperties;
use zbus::zvariant::{OwnedFd, OwnedObjectPath};

use super::{Notice, ServiceCx, ServiceSpec};

/// How long one call to logind may take. A logind that does not answer must not hold a request
/// until Skarn's deadline, nor the sleep lock's loop, which also carries Skarn's answers.
pub const LOGIND_PATIENCE: Duration = Duration::from_secs(5);

/// The sleep inhibitor's `who`, as `systemd-inhibit --list` shows it.
pub const INHIBIT_WHO: &str = "Skarn";

/// The sleep inhibitor's `why`.
pub const INHIBIT_WHY: &str = "Lock the screen before sleeping";

/// The power service: capabilities and actions.
pub fn spec() -> ServiceSpec {
    ServiceSpec::new(Service::Power, Some(Domain::Power), power)
}

/// The sleep lock and the session's lock signals.
pub fn sleep_lock_spec() -> ServiceSpec {
    ServiceSpec::new(Service::SleepLock, None, sleep_lock)
}

#[zbus::proxy(
    interface = "org.freedesktop.login1.Manager",
    default_service = "org.freedesktop.login1",
    default_path = "/org/freedesktop/login1"
)]
trait Manager {
    fn can_suspend(&self) -> zbus::Result<String>;
    fn can_hibernate(&self) -> zbus::Result<String>;
    fn can_reboot(&self) -> zbus::Result<String>;
    fn can_power_off(&self) -> zbus::Result<String>;
    fn suspend(&self, interactive: bool) -> zbus::Result<()>;
    fn hibernate(&self, interactive: bool) -> zbus::Result<()>;
    fn reboot(&self, interactive: bool) -> zbus::Result<()>;
    fn power_off(&self, interactive: bool) -> zbus::Result<()>;
    /// The inhibitor lives as long as some copy of the returned fd is open.
    fn inhibit(&self, what: &str, who: &str, why: &str, mode: &str) -> zbus::Result<OwnedFd>;
    #[zbus(name = "GetSessionByPID")]
    fn get_session_by_pid(&self, pid: u32) -> zbus::Result<OwnedObjectPath>;
    #[zbus(signal)]
    fn prepare_for_sleep(&self, start: bool) -> zbus::Result<()>;
}

#[zbus::proxy(
    interface = "org.freedesktop.login1.Session",
    default_service = "org.freedesktop.login1"
)]
trait Session {
    fn set_locked_hint(&self, locked: bool) -> zbus::Result<()>;
    fn set_brightness(&self, subsystem: &str, name: &str, brightness: u32) -> zbus::Result<()>;
    #[zbus(signal)]
    fn lock(&self) -> zbus::Result<()>;
}

/// logind's manager on `bus`. Nothing reads its properties, so none are fetched or followed.
async fn manager(bus: &zbus::Connection) -> zbus::Result<ManagerProxy<'static>> {
    ManagerProxy::builder(bus)
        .cache_properties(CacheProperties::No)
        .build()
        .await
}

/// `call` within [`LOGIND_PATIENCE`].
async fn patiently<T>(call: impl Future<Output = zbus::Result<T>>) -> Result<T, String> {
    match tokio::time::timeout(LOGIND_PATIENCE, call).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(err)) => Err(err.to_string()),
        Err(_) => Err(format!("logind did not answer within {LOGIND_PATIENCE:?}")),
    }
}

// ---------------------------------------------------------------------------------------------
// Power
// ---------------------------------------------------------------------------------------------

/// logind's answer to a `Can*` question. Anything it might add later reads as "no": the tile is
/// disabled rather than offered for an action logind has not said it allows.
pub fn parse_can(answer: &str) -> Can {
    match answer {
        "yes" => Can::Yes,
        "challenge" => Can::Challenge,
        "na" => Can::Na,
        _ => Can::No,
    }
}

/// What `caps` says of `action`.
pub fn can(caps: &PowerCaps, action: PowerAction) -> Can {
    match action {
        PowerAction::Suspend => caps.suspend,
        PowerAction::Hibernate => caps.hibernate,
        PowerAction::Reboot => caps.reboot,
        PowerAction::PowerOff => caps.power_off,
    }
}

/// What Skarn is told when logind refused or failed an action: a refusal is `Denied`, an action
/// already under way `Busy`, anything else `Failed` with logind's words.
pub fn failure(err: &zbus::Error) -> Failure {
    if let zbus::Error::MethodError(name, _, _) = err {
        match name.as_str() {
            "org.freedesktop.DBus.Error.AccessDenied"
            | "org.freedesktop.DBus.Error.InteractiveAuthorizationRequired"
            | "org.freedesktop.login1.BlockedByInhibitorLock" => return Failure::Denied,
            "org.freedesktop.login1.OperationInProgress" => return Failure::Busy,
            _ => {}
        }
    }
    Failure::Failed(err.to_string())
}

/// Asks logind what the machine can do, publishes the answer when it changed, and reports the
/// service's state: `Ready` once logind answered any question, `Unavailable { Failed }` (and no
/// caps, so the grid shows nothing it cannot do) when it answered none. A question that failed on
/// its own reads as `Na`.
async fn refresh(cx: &ServiceCx, manager: &ManagerProxy<'static>, last: &mut Option<PowerCaps>) {
    let (suspend, hibernate, reboot, power_off) = tokio::join!(
        patiently(manager.can_suspend()),
        patiently(manager.can_hibernate()),
        patiently(manager.can_reboot()),
        patiently(manager.can_power_off()),
    );
    let answers = [suspend, hibernate, reboot, power_off];
    if answers.iter().all(Result::is_err) {
        let detail = answers.into_iter().find_map(Result::err).unwrap_or_default();
        tracing::warn!("logind does not say what the machine can do: {detail}");
        if last.take().is_some() {
            cx.publish.snapshot(Domain::Power, []);
        }
        cx.status(ServiceState::Unavailable {
            reason: Unavailable::Failed,
            detail,
        });
        return;
    }
    let [suspend, hibernate, reboot, power_off] = answers.map(|answer| match answer {
        Ok(answer) => parse_can(&answer),
        Err(err) => {
            tracing::debug!("a Can* question failed: {err}");
            Can::Na
        }
    });
    let caps = PowerCaps {
        suspend,
        hibernate,
        reboot,
        power_off,
    };
    if *last != Some(caps) {
        tracing::debug!("power capabilities: {caps:?}");
        cx.publish.snapshot(Domain::Power, [Object::PowerCaps(caps)]);
        *last = Some(caps);
    }
    cx.status(ServiceState::Ready);
}

/// Carries out `action` when `caps` allow it without authentication.
async fn act(manager: &ManagerProxy<'static>, caps: Option<PowerCaps>, action: PowerAction) -> Result<Answer, Failure> {
    if let Some(caps) = caps {
        let can = can(&caps, action);
        if can != Can::Yes {
            tracing::info!("power: {action:?} refused: logind says {can:?}");
            return Err(Failure::Denied);
        }
    }
    tracing::info!("power: {action:?}");
    // `interactive = false` (contract A19): logind refuses rather than asks for a password.
    let call = match action {
        PowerAction::Suspend => tokio::time::timeout(LOGIND_PATIENCE, manager.suspend(false)).await,
        PowerAction::Hibernate => tokio::time::timeout(LOGIND_PATIENCE, manager.hibernate(false)).await,
        PowerAction::Reboot => tokio::time::timeout(LOGIND_PATIENCE, manager.reboot(false)).await,
        PowerAction::PowerOff => tokio::time::timeout(LOGIND_PATIENCE, manager.power_off(false)).await,
    };
    match call {
        Ok(Ok(())) => Ok(Answer::Ok),
        Ok(Err(err)) => {
            tracing::warn!("power: logind refused {action:?}: {err}");
            Err(failure(&err))
        }
        Err(_) => {
            tracing::warn!("power: logind did not answer {action:?} within {LOGIND_PATIENCE:?}");
            Err(Failure::Failed(format!(
                "logind did not answer within {LOGIND_PATIENCE:?}"
            )))
        }
    }
}

/// The power service's task.
async fn power(cx: ServiceCx) {
    let manager = match &cx.buses.system {
        None => {
            cx.status(ServiceState::Unavailable {
                reason: Unavailable::NoSystemBus,
                detail: String::new(),
            });
            None
        }
        Some(bus) => match manager(bus).await {
            Ok(manager) => Some(manager),
            Err(err) => {
                tracing::warn!("power: no logind proxy: {err}");
                cx.status(ServiceState::Unavailable {
                    reason: Unavailable::Failed,
                    detail: err.to_string(),
                });
                None
            }
        },
    };
    let Some(manager) = manager else {
        while let Some(request) = cx.next_request().await {
            request.reply.send(Err(Failure::Unavailable(Service::Power)));
        }
        return;
    };
    let mut caps = None;
    refresh(&cx, &manager, &mut caps).await;
    // The session, for the backlight: looked up on the first `Brightness`.
    let mut session_proxy: Option<Option<SessionProxy<'static>>> = None;
    while let Some(request) = cx.next_request().await {
        let action = match request.body {
            Req::Power { action } => action,
            Req::Brightness { change } => {
                let bus = cx.buses.system.as_ref().expect("the manager is on the system bus");
                if session_proxy.is_none() {
                    session_proxy = Some(session(bus, &manager).await);
                }
                let result = brightness(&cx, session_proxy.as_ref().and_then(Option::as_ref), change).await;
                request.reply.send(result);
                continue;
            }
            _ => {
                request.reply.send(Err(Failure::Invalid("not a power request".into())));
                continue;
            }
        };
        // The grid was drawn from the caps Skarn has; they may have changed since (01 §7.3.12).
        refresh(&cx, &manager, &mut caps).await;
        let result = act(&manager, caps, action).await;
        request.reply.send(result);
    }
}

/// Changes the backlight ([`super::backlight`]) through `session`: `Unavailable` without a
/// backlight or a session.
async fn brightness(
    cx: &ServiceCx,
    session: Option<&SessionProxy<'static>>,
    change: BrightnessChange,
) -> Result<Answer, Failure> {
    let dir = cx
        .seams
        .backlight
        .clone()
        .unwrap_or_else(|| super::backlight::SYS_BACKLIGHT.into());
    let Some(light) = super::backlight::find(&dir) else {
        tracing::debug!("brightness: no backlight in {}", dir.display());
        return Err(Failure::Unavailable(Service::Power));
    };
    let Some(session) = session else {
        return Err(Failure::Unavailable(Service::Power));
    };
    let level = super::backlight::target(&light, change);
    tracing::debug!("brightness: {} {} -> {level} of {}", light.name, light.brightness, light.max);
    match patiently(session.set_brightness("backlight", &light.name, level)).await {
        Ok(()) => Ok(Answer::Ok),
        Err(err) => {
            tracing::warn!("brightness: logind refused {}: {err}", light.name);
            Err(Failure::Failed(err))
        }
    }
}

// ---------------------------------------------------------------------------------------------
// The sleep lock and the session's signals
// ---------------------------------------------------------------------------------------------

/// The sleep lock's state between logind's signals and Skarn's answers.
struct SleepLock {
    manager: ManagerProxy<'static>,
    /// Whether `[lock] lock_on_sleep` is on.
    enabled: bool,
    /// The delay inhibitor; closing it lets the sleep go ahead.
    inhibitor: Option<OwnedFd>,
    /// The cookie of the sleep Skarn has not answered yet.
    pending: Option<u64>,
    /// The last cookie handed out.
    cookie: u64,
}

impl SleepLock {
    /// Takes a new inhibitor unless one is held, and says how that went.
    async fn take(&mut self, cx: &ServiceCx) {
        if self.inhibitor.is_some() {
            cx.status(ServiceState::Ready);
            return;
        }
        match patiently(self.manager.inhibit("sleep", INHIBIT_WHO, INHIBIT_WHY, "delay")).await {
            Ok(fd) => {
                tracing::debug!("sleep lock: took a delay inhibitor");
                self.inhibitor = Some(fd);
                cx.status(ServiceState::Ready);
            }
            Err(err) => {
                // `SleepImminent` still goes out: Skarn locks, only perhaps after the machine woke.
                tracing::warn!("sleep lock: cannot take a delay inhibitor: {err}");
                cx.status(ServiceState::Unavailable {
                    reason: Unavailable::Failed,
                    detail: err,
                });
            }
        }
    }

    /// Closes the inhibitor, if one is held.
    fn release(&mut self) {
        if self.inhibitor.take().is_some() {
            tracing::debug!("sleep lock: released the delay inhibitor");
        }
    }

    /// `[lock] lock_on_sleep` is now `enabled`.
    async fn set_enabled(&mut self, cx: &ServiceCx, enabled: bool) {
        self.enabled = enabled;
        if enabled {
            self.take(cx).await;
        } else {
            self.release();
            self.pending = None;
            cx.status(ServiceState::Disabled);
        }
    }

    /// logind's `PrepareForSleep(start)`.
    async fn prepare_for_sleep(&mut self, cx: &ServiceCx, start: bool) {
        if !self.enabled {
            return;
        }
        if start {
            self.cookie += 1;
            self.pending = Some(self.cookie);
            tracing::info!("sleep lock: the session is about to sleep (cookie {})", self.cookie);
            cx.publish.event(Event::SleepImminent { cookie: self.cookie });
        } else {
            // Awake: whatever Skarn answers for the last sleep is stale now.
            self.pending = None;
            self.take(cx).await;
        }
    }

    /// Skarn's `SleepLockReady { cookie }`: the session is locked, or will not be.
    fn ready(&mut self, cookie: u64) {
        if self.pending == Some(cookie) {
            self.pending = None;
            self.release();
        } else {
            tracing::debug!(
                "sleep lock: a stale SleepLockReady (cookie {cookie}, waiting for {:?})",
                self.pending
            );
        }
    }
}

/// The session object this process belongs to, `None` (logged) outside a logind session.
async fn session(bus: &zbus::Connection, manager: &ManagerProxy<'static>) -> Option<SessionProxy<'static>> {
    let path = match patiently(manager.get_session_by_pid(std::process::id())).await {
        Ok(path) => path,
        Err(err) => {
            tracing::warn!("not in a logind session ({err}): no Lock signal, no locked hint");
            return None;
        }
    };
    let proxy = async {
        SessionProxy::builder(bus)
            .path(path.clone())?
            .cache_properties(CacheProperties::No)
            .build()
            .await
    };
    match proxy.await {
        Ok(proxy) => Some(proxy),
        Err(err) => {
            tracing::warn!("no proxy for the session {}: {err}", path.as_str());
            None
        }
    }
}

/// The next item of an optional stream; never, when there is none.
async fn next_of<S: futures_util::Stream + Unpin>(stream: &mut Option<S>) -> Option<S::Item> {
    match stream {
        Some(stream) => stream.next().await,
        None => std::future::pending().await,
    }
}

/// Sets the session's locked hint.
async fn set_locked_hint(session: Option<&SessionProxy<'static>>, locked: bool) {
    let Some(session) = session else {
        return;
    };
    if let Err(err) = patiently(session.set_locked_hint(locked)).await {
        tracing::warn!("cannot set the session's locked hint to {locked}: {err}");
    }
}

/// The sleep lock's task.
async fn sleep_lock(cx: ServiceCx) {
    let Some(bus) = cx.buses.system.clone() else {
        cx.status(ServiceState::Unavailable {
            reason: Unavailable::NoSystemBus,
            detail: String::new(),
        });
        // Nothing to hold back: Skarn's answers are dropped as they come.
        while cx.next_notice().await.is_some() {}
        return;
    };
    let manager = match manager(&bus).await {
        Ok(manager) => manager,
        Err(err) => {
            tracing::warn!("sleep lock: no logind proxy: {err}");
            cx.status(ServiceState::Unavailable {
                reason: Unavailable::Failed,
                detail: err.to_string(),
            });
            while cx.next_notice().await.is_some() {}
            return;
        }
    };
    // Subscribed before the inhibitor is taken, so no sleep can begin unseen in between.
    let mut prepare = match manager.receive_prepare_for_sleep().await {
        Ok(stream) => Some(stream),
        Err(err) => {
            tracing::warn!("sleep lock: cannot follow PrepareForSleep: {err}");
            None
        }
    };
    let session = session(&bus, &manager).await;
    let mut lock_signals = match &session {
        Some(session) => match session.receive_lock().await {
            Ok(stream) => Some(stream),
            Err(err) => {
                tracing::warn!("cannot follow the session's Lock: {err}");
                None
            }
        },
        None => None,
    };

    let mut config = cx.config.clone();
    let mut locked = cx.locked.clone();
    // A restarted helper may have missed a change: the hint is set to what Skarn said last.
    let now_locked = *locked.borrow_and_update();
    set_locked_hint(session.as_ref(), now_locked).await;
    let mut state = SleepLock {
        manager,
        enabled: false,
        inhibitor: None,
        pending: None,
        cookie: 0,
    };
    let enabled = config.borrow_and_update().lock_on_sleep;
    state.set_enabled(&cx, enabled).await;

    loop {
        tokio::select! {
            changed = config.changed() => {
                if changed.is_err() {
                    return;
                }
                let enabled = config.borrow_and_update().lock_on_sleep;
                if enabled != state.enabled {
                    state.set_enabled(&cx, enabled).await;
                }
            }
            signal = next_of(&mut prepare) => match signal.map(|signal| signal.args().map(|args| args.start)) {
                Some(Ok(start)) => state.prepare_for_sleep(&cx, start).await,
                Some(Err(err)) => tracing::warn!("sleep lock: an unreadable PrepareForSleep: {err}"),
                None => {
                    tracing::warn!("sleep lock: logind's PrepareForSleep stream ended");
                    prepare = None;
                }
            },
            notice = cx.next_notice() => match notice {
                Some(Notice::SleepLockReady { cookie }) => state.ready(cookie),
                Some(other) => tracing::debug!("sleep lock: ignored {other:?}"),
                None => return,
            },
            changed = locked.changed() => {
                if changed.is_err() {
                    return;
                }
                let now_locked = *locked.borrow_and_update();
                set_locked_hint(session.as_ref(), now_locked).await;
            }
            signal = next_of(&mut lock_signals) => match signal {
                Some(_) if cx.config.borrow().lock_on_logind_request => {
                    tracing::info!("logind asked the session to lock");
                    cx.publish.event(Event::LockRequested);
                }
                Some(_) => tracing::info!("logind asked the session to lock; ignored ([lock] lock_on_logind_request)"),
                None => {
                    tracing::warn!("the session's Lock stream ended");
                    lock_signals = None;
                }
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::thread::JoinHandle;

    use skarn_panel_proto::BUILD_ID;
    use skarn_panel_proto::panel::{ImageSizes, PanelHelperConfig, ReqId, SkarnHello, ToHelper, ToSkarn, WatchSet};
    use skarn_panel_proto::testing::{Peer, PeerError};
    use skarn_testkit::{FakeLogind, PrivateBus};

    use super::*;
    use crate::{BusAddresses, Dirs, Environment, Exit, Seams, serve};

    /// How long the tests wait for the helper.
    const WAIT: Duration = Duration::from_secs(10);

    /// How long a test watches for something that must not happen.
    const QUIET: Duration = Duration::from_millis(300);

    fn config(dir: &Path, lock_on_sleep: bool, lock_on_logind_request: bool) -> PanelHelperConfig {
        PanelHelperConfig {
            favourites_file: dir.join("favourites.json"),
            calculator: Default::default(),
            currency_rates: false,
            weather: None,
            notifications: None,
            clipboard: None,
            wallpaper_folder: dir.join("wallpapers"),
            tray: false,
            gpu: Default::default(),
            sandbox: false,
            icon_theme: "breeze".into(),
            lock_on_sleep,
            lock_on_logind_request,
            network: None,
            bluetooth: None,
        }
    }

    /// The helper's core with the two logind services, on a thread of its own, talking to a
    /// fake logind on a private system bus (or to no system bus at all).
    struct Helper {
        peer: Peer,
        thread: Option<JoinHandle<Exit>>,
        dir: tempfile::TempDir,
        /// The latest state each service reported.
        statuses: std::collections::HashMap<Service, ServiceState>,
        // Dropped in this order: the fake before its bus.
        logind: Option<FakeLogind>,
        _bus: Option<PrivateBus>,
    }

    impl Helper {
        /// `None` when `dbus-daemon` is missing (the testkit printed `SKIP:`).
        fn start(
            lock_on_sleep: bool,
            lock_on_logind_request: bool,
            prepare: impl FnOnce(&FakeLogind),
        ) -> Option<Helper> {
            Helper::start_with(Seams::default(), lock_on_sleep, lock_on_logind_request, prepare)
        }

        /// [`Helper::start`] with `seams`.
        fn start_with(
            seams: Seams,
            lock_on_sleep: bool,
            lock_on_logind_request: bool,
            prepare: impl FnOnce(&FakeLogind),
        ) -> Option<Helper> {
            let bus = PrivateBus::system().ok()?;
            let logind = FakeLogind::start(bus.address());
            prepare(&logind);
            let system = Some(bus.address().to_owned());
            Some(Helper::spawn(
                seams,
                system,
                Some(logind),
                Some(bus),
                lock_on_sleep,
                lock_on_logind_request,
            ))
        }

        fn spawn(
            seams: Seams,
            system: Option<String>,
            logind: Option<FakeLogind>,
            bus: Option<PrivateBus>,
            lock_on_sleep: bool,
            lock_on_logind_request: bool,
        ) -> Helper {
            let dir = tempfile::tempdir().unwrap();
            let (mut peer, theirs) = Peer::pair().unwrap();
            peer.set_timeout(WAIT);
            let root = dir.path().to_owned();
            let env = Environment {
                seams: seams.into(),
                dirs: Dirs {
                    state_root: root.join("state/skarn"),
                    state: root.join("state/skarn/panel"),
                    cache_root: root.join("cache/skarn"),
                    cache: root.join("cache/skarn/panel"),
                    thumbnails: root.join("cache/thumbnails"),
                    qalculate: root.join("data/qalculate"),
                }
                .into(),
                // No session bus: nothing here may reach the user's.
                buses: BusAddresses { session: None, system },
            };
            let hello = SkarnHello {
                build: BUILD_ID,
                skarn_pid: std::process::id(),
                config: config(dir.path(), lock_on_sleep, lock_on_logind_request),
                sizes: ImageSizes::default(),
                held_images: Vec::new(),
                locked: false,
                watch: WatchSet::empty(),
            };
            let thread = std::thread::spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                runtime.block_on(serve(
                    theirs,
                    hello,
                    env,
                    vec![spec(), sleep_lock_spec()],
                    std::future::pending(),
                ))
            });
            let mut helper = Helper {
                peer,
                thread: Some(thread),
                dir,
                statuses: Default::default(),
                logind,
                _bus: bus,
            };
            let ToSkarn::Hello(answer) = helper.peer.recv::<ToSkarn>().expect("the Hello").0 else {
                panic!("the Hello comes first");
            };
            assert!(answer.services.contains(&Service::Power) && answer.services.contains(&Service::SleepLock));
            helper
        }

        fn logind(&self) -> &FakeLogind {
            self.logind.as_ref().unwrap()
        }

        /// Notes the state a status message reports.
        fn note(&mut self, msg: &ToSkarn) {
            if let ToSkarn::Status { service, state } = msg {
                self.statuses.insert(*service, state.clone());
            }
        }

        /// Reads until `want` picks a message, and returns what it picked.
        fn until<T>(&mut self, what: &str, mut want: impl FnMut(&ToSkarn) -> Option<T>) -> T {
            loop {
                match self.peer.recv::<ToSkarn>() {
                    Ok((msg, _)) => {
                        self.note(&msg);
                        if let Some(found) = want(&msg) {
                            return found;
                        }
                    }
                    Err(err) => panic!("waiting for {what}: {err}"),
                }
            }
        }

        /// Reads until `service`'s latest state is `state` (statuses lead their batch, so it may
        /// have been read already).
        fn status(&mut self, service: Service, state: ServiceState) {
            while self.statuses.get(&service) != Some(&state) {
                let msg = match self.peer.recv::<ToSkarn>() {
                    Ok((msg, _)) => msg,
                    Err(err) => panic!("waiting for {service:?}: {state:?} (have {:?}): {err}", self.statuses),
                };
                self.note(&msg);
            }
        }

        /// Everything the helper sends within [`QUIET`].
        fn quiet(&mut self) -> Vec<ToSkarn> {
            std::thread::sleep(QUIET);
            let mut out = Vec::new();
            while let Some((msg, _)) = self.peer.try_recv::<ToSkarn>().unwrap() {
                self.note(&msg);
                out.push(msg);
            }
            out
        }

        fn send(&self, msg: ToHelper) {
            self.peer.send(&msg, Vec::new()).unwrap();
        }

        fn request(&mut self, req: u32, action: PowerAction) -> Result<Answer, Failure> {
            self.send(ToHelper::Request {
                req: ReqId(req),
                body: Req::Power { action },
            });
            self.until("the reply", |msg| match msg {
                ToSkarn::Reply { req: r, result } if *r == ReqId(req) => Some(result.clone()),
                _ => None,
            })
        }

        fn finish(mut self) {
            self.send(ToHelper::Shutdown);
            assert_eq!(self.thread.take().unwrap().join().unwrap(), Exit::Normal);
            match self.peer.wait_closed() {
                Ok(()) | Err(PeerError::Closed) => {}
                Err(err) => panic!("{err}"),
            }
        }
    }

    fn events(messages: &[ToSkarn]) -> Vec<Event> {
        messages
            .iter()
            .filter_map(|msg| match msg {
                ToSkarn::Event(event) => Some(event.clone()),
                _ => None,
            })
            .collect()
    }

    fn sleep_imminent(msg: &ToSkarn) -> Option<u64> {
        match msg {
            ToSkarn::Event(Event::SleepImminent { cookie }) => Some(*cookie),
            _ => None,
        }
    }

    #[test]
    fn brightness_sets_the_backlight_through_the_session() {
        let backlight = tempfile::tempdir().unwrap();
        let device = backlight.path().join("intel_backlight");
        std::fs::create_dir(&device).unwrap();
        std::fs::write(device.join("brightness"), "500\n").unwrap();
        std::fs::write(device.join("max_brightness"), "1000\n").unwrap();
        std::fs::write(device.join("type"), "raw\n").unwrap();
        let seams = Seams {
            backlight: Some(backlight.path().to_owned()),
            ..Seams::default()
        };
        let Some(mut helper) = Helper::start_with(seams, false, false, |_| {}) else {
            return;
        };
        let brightness = |helper: &mut Helper, req: u32, change: BrightnessChange| {
            helper.send(ToHelper::Request {
                req: ReqId(req),
                body: Req::Brightness { change },
            });
            helper.until("the reply", |msg| match msg {
                ToSkarn::Reply { req: r, result } if *r == ReqId(req) => Some(result.clone()),
                _ => None,
            })
        };
        assert_eq!(brightness(&mut helper, 1, BrightnessChange::By(5)), Ok(Answer::Ok));
        helper.logind().wait_call("SetBrightness backlight intel_backlight 550");
        assert_eq!(brightness(&mut helper, 2, BrightnessChange::To(20)), Ok(Answer::Ok));
        helper.logind().wait_call("SetBrightness backlight intel_backlight 200");
        // No backlight (a desktop): unavailable, and logind is not asked.
        std::fs::remove_dir_all(&device).unwrap();
        assert_eq!(
            brightness(&mut helper, 3, BrightnessChange::By(-5)),
            Err(Failure::Unavailable(Service::Power))
        );
        let sets = helper.logind().calls().into_iter().filter(|call| call.starts_with("SetBrightness")).count();
        assert_eq!(sets, 2);
        helper.finish();
    }

    #[test]
    fn logind_answers_read_as_caps() {
        assert_eq!(parse_can("yes"), Can::Yes);
        assert_eq!(parse_can("challenge"), Can::Challenge);
        assert_eq!(parse_can("no"), Can::No);
        assert_eq!(parse_can("na"), Can::Na);
        assert_eq!(parse_can("maybe-later"), Can::No, "an unknown answer offers nothing");
        let caps = PowerCaps {
            suspend: Can::Yes,
            hibernate: Can::Na,
            reboot: Can::Challenge,
            power_off: Can::No,
        };
        assert_eq!(can(&caps, PowerAction::Suspend), Can::Yes);
        assert_eq!(can(&caps, PowerAction::Hibernate), Can::Na);
        assert_eq!(can(&caps, PowerAction::Reboot), Can::Challenge);
        assert_eq!(can(&caps, PowerAction::PowerOff), Can::No);
    }

    #[test]
    fn logind_refusals_are_denied() {
        let error = |name: &str| {
            zbus::Error::MethodError(
                zbus::names::OwnedErrorName::try_from(name).unwrap(),
                Some("no".into()),
                zbus::message::Message::method_call("/", "M")
                    .unwrap()
                    .build(&())
                    .unwrap(),
            )
        };
        assert_eq!(
            failure(&error("org.freedesktop.DBus.Error.InteractiveAuthorizationRequired")),
            Failure::Denied
        );
        assert_eq!(
            failure(&error("org.freedesktop.DBus.Error.AccessDenied")),
            Failure::Denied
        );
        assert_eq!(
            failure(&error("org.freedesktop.login1.OperationInProgress")),
            Failure::Busy
        );
        assert!(matches!(
            failure(&error("org.freedesktop.DBus.Error.Failed")),
            Failure::Failed(_)
        ));
        assert!(matches!(failure(&zbus::Error::InvalidReply), Failure::Failed(_)));
    }

    /// 01 §14.2 HLP.12, contract A19: the caps come from the `Can*` questions and are asked again
    /// before each action; an action logind allows is called with `interactive = false`, one it
    /// answers `challenge`, `no` or `na` is refused without calling it.
    #[test]
    fn power_actions_are_never_interactive() {
        let Some(mut helper) = Helper::start(false, false, |logind| logind.set_answer("CanReboot", "challenge")) else {
            return;
        };
        let caps = helper.until("the caps", |msg| match msg {
            ToSkarn::Upsert(Object::PowerCaps(caps)) => Some(*caps),
            _ => None,
        });
        assert_eq!(
            caps,
            PowerCaps {
                suspend: Can::Yes,
                hibernate: Can::Na,
                reboot: Can::Challenge,
                power_off: Can::Yes,
            }
        );
        helper.status(Service::Power, ServiceState::Ready);

        assert_eq!(helper.request(1, PowerAction::Suspend), Ok(Answer::Ok));
        assert_eq!(helper.logind().wait_call("Suspend"), "Suspend false");
        assert_eq!(helper.request(2, PowerAction::Reboot), Err(Failure::Denied));
        assert_eq!(helper.request(3, PowerAction::Hibernate), Err(Failure::Denied));

        // Asked again before the action: logind now allows a reboot without a password.
        helper.logind().set_answer("CanReboot", "yes");
        helper.logind().set_answer("CanPowerOff", "challenge");
        assert_eq!(helper.request(4, PowerAction::Reboot), Ok(Answer::Ok));
        assert_eq!(helper.request(5, PowerAction::PowerOff), Err(Failure::Denied));
        let calls = helper.logind().calls();
        let actions: Vec<_> = calls
            .iter()
            .filter(|call| {
                ["Suspend", "Hibernate", "Reboot", "PowerOff"]
                    .iter()
                    .any(|verb| call.starts_with(&format!("{verb} ")))
            })
            .collect();
        assert_eq!(actions, ["Suspend false", "Reboot false"], "{calls:?}");
        helper.finish();
    }

    /// 01 §14.2 HLP.12: the delay inhibitor is taken at start, kept through `PrepareForSleep(true)`
    /// until Skarn answers the cookie (a stale cookie changes nothing), and taken again after
    /// `PrepareForSleep(false)`.
    #[test]
    fn the_sleep_inhibitor_waits_for_skarn() {
        let Some(mut helper) = Helper::start(true, false, |_| {}) else {
            return;
        };
        helper.status(Service::SleepLock, ServiceState::Ready);
        let first = helper.logind().inhibitors();
        assert_eq!(first.len(), 1, "{first:?}");
        assert_eq!(
            (
                first[0].what.as_str(),
                first[0].who.as_str(),
                first[0].why.as_str(),
                first[0].mode.as_str()
            ),
            ("sleep", INHIBIT_WHO, INHIBIT_WHY, "delay")
        );

        helper.logind().emit_prepare_for_sleep(true);
        let cookie = helper.until("SleepImminent", sleep_imminent);
        helper.send(ToHelper::SleepLockReady { cookie: cookie + 1 });
        helper.quiet();
        assert!(
            helper.logind().inhibitors()[0].closed.is_none(),
            "a stale cookie keeps the inhibitor"
        );

        helper.send(ToHelper::SleepLockReady { cookie });
        helper.logind().wait_inhibitor_closed(0, WAIT);
        assert_eq!(helper.logind().inhibitors().len(), 1, "no new inhibitor while asleep");

        helper.logind().emit_prepare_for_sleep(false);
        let second =
            skarn_testkit::wait_until("a new inhibitor", WAIT, || helper.logind().inhibitors().get(1).cloned());
        assert!(second.closed.is_none());
        assert_eq!(second.mode, "delay");

        // The next sleep has a cookie of its own.
        helper.logind().emit_prepare_for_sleep(true);
        let next = helper.until("SleepImminent", sleep_imminent);
        assert_ne!(next, cookie);
        helper.send(ToHelper::SleepLockReady { cookie: next });
        helper.logind().wait_inhibitor_closed(1, WAIT);
        helper.finish();
    }

    /// `[lock] lock_on_sleep` switched off by a reload releases the inhibitor and sends no
    /// `SleepImminent`; switched on again, it takes a new one.
    #[test]
    fn the_sleep_lock_follows_the_config() {
        let Some(mut helper) = Helper::start(true, false, |_| {}) else {
            return;
        };
        helper.status(Service::SleepLock, ServiceState::Ready);
        let dir = helper.dir.path().to_owned();
        helper.send(ToHelper::Config(config(&dir, false, false)));
        helper.status(Service::SleepLock, ServiceState::Disabled);
        helper.logind().wait_inhibitor_closed(0, WAIT);
        helper.logind().emit_prepare_for_sleep(true);
        assert_eq!(events(&helper.quiet()), [], "no SleepImminent while switched off");
        helper.logind().emit_prepare_for_sleep(false);

        helper.send(ToHelper::Config(config(&dir, true, false)));
        helper.status(Service::SleepLock, ServiceState::Ready);
        let inhibitors = helper.logind().inhibitors();
        assert_eq!(inhibitors.len(), 2, "{inhibitors:?}");
        assert!(inhibitors[1].closed.is_none());
        helper.finish();
    }

    /// 01 §14.2 HLP.12: the session comes from `GetSessionByPID(getpid())`; its `Lock` becomes
    /// `LockRequested` while `lock_on_logind_request` is on, `Unlock` is ignored, and `LockState`
    /// becomes `SetLockedHint`.
    #[test]
    fn session_signals_and_the_locked_hint() {
        let Some(mut helper) = Helper::start(false, true, |_| {}) else {
            return;
        };
        helper.status(Service::SleepLock, ServiceState::Disabled);
        assert_eq!(
            helper.logind().wait_call("GetSessionByPID"),
            format!("GetSessionByPID {}", std::process::id())
        );
        // The hint is set to the Hello's state once the signals are followed.
        helper.logind().wait_call("SetLockedHint false");
        assert!(
            helper.logind().inhibitors().is_empty(),
            "no inhibitor with lock_on_sleep off"
        );

        helper.logind().emit_lock();
        helper.until("LockRequested", |msg| {
            matches!(msg, ToSkarn::Event(Event::LockRequested)).then_some(())
        });
        helper.logind().emit_unlock();
        assert_eq!(events(&helper.quiet()), [], "Unlock is ignored");

        helper.send(ToHelper::LockState { locked: true });
        helper.logind().wait_call("SetLockedHint true");
        skarn_testkit::wait_until("the locked hint", WAIT, || helper.logind().locked_hint().then_some(()));
        helper.send(ToHelper::LockState { locked: false });
        skarn_testkit::wait_until("the unlocked hint", WAIT, || {
            (!helper.logind().locked_hint()).then_some(())
        });

        let dir = helper.dir.path().to_owned();
        helper.send(ToHelper::Config(config(&dir, false, false)));
        helper.quiet();
        helper.logind().emit_lock();
        assert_eq!(
            events(&helper.quiet()),
            [],
            "Lock is ignored with lock_on_logind_request off"
        );
        helper.finish();
    }

    /// Without a system bus both services say so, and a power request is answered at once.
    #[test]
    fn no_system_bus_means_unavailable() {
        let mut helper = Helper::spawn(Seams::default(), None, None, None, true, true);
        let unavailable = |reason| ServiceState::Unavailable {
            reason,
            detail: String::new(),
        };
        helper.status(Service::Power, unavailable(Unavailable::NoSystemBus));
        helper.status(Service::SleepLock, unavailable(Unavailable::NoSystemBus));
        assert_eq!(
            helper.request(1, PowerAction::PowerOff),
            Err(Failure::Unavailable(Service::Power))
        );
        helper.send(ToHelper::SleepLockReady { cookie: 1 });
        helper.finish();
    }
}
