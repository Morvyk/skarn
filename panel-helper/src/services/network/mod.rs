//! The network service (05 §2.3): NetworkManager's client and, in `agent`, its secret agent, on
//! the system bus.
//!
//! * **Presence.** The service asks the bus whether NetworkManager is on it (`NameHasOwner`,
//!   then `ListActivatableNames`, read only) and follows `NameOwnerChanged`: there is no polling
//!   for presence, and the helper never starts the daemon. A daemon that is not there is
//!   `Unavailable { NotInstalled | NotRunning }` with an empty domain; one that comes back is
//!   loaded again from scratch. A load that fails (the daemon is still starting) is tried again
//!   after 1, 2, 4 ... 30 s.
//! * **Running.** One `GetManagedObjects` fills the cache, signals keep it current
//!   ([`super::dbus_objects`]), and every change makes the pure model ([`model`]) publish what
//!   differs (`NetStatus`, `NetDevice`, `NetRow`). Strengths are damped, so a scan that moves
//!   twenty access points by a point publishes nothing.
//! * **Requests** ([`requests`]) are answered as soon as NetworkManager accepted the call.
//!   **Scans** ([`scan`]) run only while the popup is open.

pub mod agent;
pub mod connect;
pub mod model;
pub mod nm;
pub mod requests;
pub mod scan;
pub mod settings;

use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;
use futures_util::stream::BoxStream;
use skarn_panel_proto::common::Unavailable;
use skarn_panel_proto::panel::{
    Domain, Failure, NetworkSettings, PanelHelperConfig, PromptRef, Service, ServiceState,
};
use tokio::sync::watch;
use tokio::time::Instant;

use super::dbus_objects::{Change, ObjectWatcher, Presence, owner_changes, presence};
use super::{Notice, ServiceCx, ServiceSpec};

/// The network service, registered after the audio and power services (`registry()`).
pub fn spec() -> ServiceSpec {
    ServiceSpec::new(Service::Network, Some(Domain::Network), run)
}

/// The first and the longest wait between two tries to load a daemon that just appeared.
const BACKOFF_FIRST: Duration = Duration::from_secs(1);
const BACKOFF_LAST: Duration = Duration::from_secs(30);

type Config = watch::Receiver<Arc<PanelHelperConfig>>;

/// Why a connection to the daemon ended.
enum Outcome {
    /// The daemon left the bus.
    Gone,
    /// `[panel.network]` changed or the helper is ending.
    Reload,
    /// Loading failed; try again after a pause.
    Failed(String),
}

/// What woke [`idle`].
enum Idle {
    /// The configuration changed.
    Config,
    /// The daemon gained or lost its owner.
    Owner,
    /// The helper is ending.
    Ended,
}

async fn run(cx: ServiceCx) {
    let mut config = cx.config.clone();
    // The ids are kept across reloads and restarts of the daemon: none is ever reused.
    let mut ids = model::Ids::default();
    loop {
        let settings = config.borrow_and_update().network;
        let Some(settings) = settings else {
            cx.publish.snapshot(Domain::Network, []);
            cx.status(ServiceState::Disabled);
            if matches!(idle(&cx, &mut config, None).await, Idle::Ended) {
                return;
            }
            continue;
        };
        if serve(&cx, &mut config, settings, &mut ids).await.is_none() {
            return;
        }
    }
}

/// Waits, answering requests `Unavailable`, until the configuration changes or the daemon's
/// ownership does (`owners`).
async fn idle(cx: &ServiceCx, config: &mut Config, mut owners: Option<&mut BoxStream<'static, bool>>) -> Idle {
    loop {
        tokio::select! {
            changed = config.changed() => return if changed.is_ok() { Idle::Config } else { Idle::Ended },
            owner = async {
                match owners.as_mut() {
                    Some(owners) => owners.next().await,
                    None => std::future::pending().await,
                }
            } => return if owner.is_some() { Idle::Owner } else { Idle::Ended },
            request = cx.next_request() => match request {
                Some(request) => request.reply.send(Err(Failure::Unavailable(Service::Network))),
                None => return Idle::Ended,
            },
            notice = cx.next_notice() => if notice.is_none() {
                return Idle::Ended;
            },
        }
    }
}

/// Serves one configuration of `[panel.network]` until it changes. `None` once the helper is
/// ending.
async fn serve(cx: &ServiceCx, config: &mut Config, settings: NetworkSettings, ids: &mut model::Ids) -> Option<()> {
    let Some(bus) = cx.buses.system.clone() else {
        cx.publish.snapshot(Domain::Network, []);
        cx.status(ServiceState::Unavailable {
            reason: Unavailable::NoSystemBus,
            detail: String::new(),
        });
        return idle_result(idle(cx, config, None).await);
    };
    let mut owners = match owner_changes(&bus, nm::NAME).await {
        Ok(owners) => owners,
        Err(err) => {
            tracing::warn!("network: cannot follow the bus: {err}");
            cx.publish.snapshot(Domain::Network, []);
            cx.status(ServiceState::Unavailable {
                reason: Unavailable::Failed,
                detail: err.to_string(),
            });
            return idle_result(idle(cx, config, None).await);
        }
    };
    let mut backoff = BACKOFF_FIRST;
    loop {
        let unavailable = match presence(&bus, nm::NAME).await {
            Ok(Presence::Running) => None,
            Ok(other) => other.unavailable().map(|reason| (reason, String::new())),
            Err(err) => Some((Unavailable::Failed, err.to_string())),
        };
        if let Some((reason, detail)) = unavailable {
            tracing::info!("network: NetworkManager is not available: {reason:?}");
            cx.publish.snapshot(Domain::Network, []);
            cx.status(ServiceState::Unavailable { reason, detail });
            // Without polling: wait for the name to change hands, or for a new configuration.
            match idle(cx, config, Some(&mut owners)).await {
                Idle::Ended => return None,
                Idle::Config => return Some(()),
                Idle::Owner => continue,
            }
        }
        match connected(cx, &bus, config, &settings, ids, &mut owners).await {
            Outcome::Reload => return Some(()),
            Outcome::Gone => backoff = BACKOFF_FIRST,
            Outcome::Failed(detail) => {
                tracing::warn!("network: cannot load NetworkManager: {detail}; trying again in {backoff:?}");
                cx.publish.snapshot(Domain::Network, []);
                cx.status(ServiceState::Unavailable {
                    reason: Unavailable::Failed,
                    detail,
                });
                let wake = Instant::now() + backoff;
                backoff = (backoff * 2).min(BACKOFF_LAST);
                loop {
                    tokio::select! {
                        () = tokio::time::sleep_until(wake) => break,
                        changed = config.changed() => {
                            return changed.ok();
                        }
                        request = cx.next_request() => match request {
                            Some(request) => request.reply.send(Err(Failure::Unavailable(Service::Network))),
                            None => return None,
                        },
                        notice = cx.next_notice() => {
                            notice.as_ref()?;
                        }
                        _ = owners.next() => break,
                    }
                }
            }
        }
    }
}

fn idle_result(idle: Idle) -> Option<()> {
    match idle {
        Idle::Ended => None,
        Idle::Config | Idle::Owner => Some(()),
    }
}

/// One connection to a running NetworkManager: from the load to the daemon's end.
async fn connected(
    cx: &ServiceCx,
    bus: &zbus::Connection,
    config: &mut Config,
    settings: &NetworkSettings,
    ids: &mut model::Ids,
    owners: &mut BoxStream<'static, bool>,
) -> Outcome {
    let mut watcher = match ObjectWatcher::start(bus, nm::NAME, "/org/freedesktop", model::MANAGER_PATH).await {
        Ok(watcher) => watcher,
        Err(err) => return Outcome::Failed(err.to_string()),
    };
    let mut signals = match nm::signals(bus).await {
        Ok(signals) => signals,
        Err(err) => return Outcome::Failed(err.to_string()),
    };
    let mut watch = cx.watch.clone();
    let mut locked = cx.locked.clone();
    let mut state = nm::State::new(cx, bus, *settings, std::mem::take(ids));
    let (agent_tx, mut agent_rx) = tokio::sync::mpsc::unbounded_channel();
    state.agent_tx = Some(agent_tx);
    state.read_rfkill();
    state.load_profiles(watcher.cache()).await;
    state.republish(watcher.cache());
    cx.status(ServiceState::Ready);
    tracing::info!("network: NetworkManager loaded");
    state.register_agent().await;
    state.republish(watcher.cache());
    state.scan_round(watcher.cache()).await;
    state.housekeeping(watcher.cache()).await;

    let outcome = loop {
        let wake = state.scan_wake;
        tokio::select! {
            changed = config.changed() => {
                let _ = changed;
                break Outcome::Reload;
            }
            owner = owners.next() => {
                // The name changed hands or went away: whatever was loaded is stale.
                break if owner.is_some() { Outcome::Gone } else { Outcome::Reload };
            }
            change = watcher.next() => {
                let Some(change) = change else { break Outcome::Failed("the bus connection closed".into()) };
                on_change(&mut state, &mut watcher, change).await;
            }
            signal = signals.next() => {
                let Some(signal) = signal else { break Outcome::Failed("the bus connection closed".into()) };
                match signal {
                    nm::Signal::ProfileUpdated { path } => {
                        state.refresh_profile(&path).await;
                        state.republish(watcher.cache());
                    }
                    nm::Signal::DeviceState { path, new, reason, .. } => {
                        state.device_state(watcher.cache(), &path, new, reason).await;
                    }
                }
            }
            request = cx.next_request() => {
                let Some(request) = request else { break Outcome::Reload };
                let result = requests::handle(&mut state, watcher.cache(), request.body).await;
                request.reply.send(result);
                state.republish(watcher.cache());
            }
            message = agent_rx.recv() => {
                let Some(message) = message else { break Outcome::Reload };
                state.on_agent(watcher.cache(), message);
            }
            notice = cx.next_notice() => {
                let Some(notice) = notice else { break Outcome::Reload };
                match notice {
                    Notice::NetConnectSecret { row, secret } => {
                        state.connect_secret(watcher.cache(), row, secret).await;
                    }
                    Notice::NetConnectHidden { ssid, security, secret } => {
                        state.connect_hidden(watcher.cache(), ssid, security, secret).await;
                    }
                    Notice::PromptSecret { prompt: PromptRef::Net(id), secret } => {
                        state.answer_prompt(watcher.cache(), id, secret);
                    }
                    // Not ours (a Bluetooth prompt, a clipboard offer): dropped, its page zeroed.
                    _ => {}
                }
            }
            changed = watch.changed() => {
                if changed.is_err() {
                    break Outcome::Reload;
                }
                state.read_rfkill();
                state.republish(watcher.cache());
            }
            changed = locked.changed() => {
                if changed.is_err() {
                    break Outcome::Reload;
                }
            }
            () = async {
                match wake {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => std::future::pending().await,
                }
            } => {}
        }
        state.scan_round(watcher.cache()).await;
        state.housekeeping(watcher.cache()).await;
    };

    state.unregister_agent().await;

    *ids = state.take_ids();
    if matches!(outcome, Outcome::Gone) {
        tracing::info!("network: NetworkManager went away");
        cx.publish.snapshot(Domain::Network, []);
        cx.status(ServiceState::Unavailable {
            reason: Unavailable::NotRunning,
            detail: String::new(),
        });
    }
    outcome
}

/// One change of the daemon's objects.
async fn on_change(state: &mut nm::State<'_>, watcher: &mut ObjectWatcher, change: Change) {
    match &change {
        Change::Added { path, interfaces } if interfaces.contains_key(model::PROFILE) => {
            state.refresh_profile(path.as_str()).await;
        }
        Change::Removed { interfaces, .. } if interfaces.iter().any(|name| name == model::PROFILE) => {
            state.forget_missing_profiles(watcher.cache());
        }
        Change::Properties { interface, changed, .. }
            if interface == model::WIRELESS && changed.contains_key("LastScan") =>
        {
            state.scan_finished();
        }
        _ => {}
    }
    state.republish(watcher.cache());
}
