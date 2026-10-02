//! The network service (05 §2.3): NetworkManager's client and secret agent on the system bus.
//!
//! **Package NB.0 registers the service and nothing more.** [`run`] publishes what a service that
//! is not there yet publishes: `Disabled` with an empty domain while `[panel.network] enable` is
//! off, and `Unavailable { Failed, "not implemented" }` with an empty domain while it is on, and
//! answers every request `Unavailable`. It makes no D-Bus call, claims no name and registers no
//! agent either way, so `enable = false` and the stub are indistinguishable on the bus. NET.1
//! replaces the body of [`run`] (presence, the object cache of [`super::dbus_objects`], the model,
//! the requests) and NET.3 adds the agent in [`agent`]; the registry line, the routing of
//! `Req::Net*` and `Notice::NetConnect*` and the seams are done.

pub mod agent;

use skarn_panel_proto::common::Unavailable;
use skarn_panel_proto::panel::{Domain, Failure, Service, ServiceState};

use super::{ServiceCx, ServiceSpec};

/// The network service, registered after the audio and power services (`registry()`).
pub fn spec() -> ServiceSpec {
    ServiceSpec::new(Service::Network, Some(Domain::Network), run)
}

/// What the stub reports while `[panel.network] enable` is on.
pub const NOT_IMPLEMENTED: &str = "the network service is not implemented yet";

/// The state the stub reports for the configuration's `enable`.
pub fn stub_state(enabled: bool) -> ServiceState {
    if enabled {
        ServiceState::Unavailable {
            reason: Unavailable::Failed,
            detail: NOT_IMPLEMENTED.into(),
        }
    } else {
        ServiceState::Disabled
    }
}

async fn run(cx: ServiceCx) {
    let mut config = cx.config.clone();
    cx.publish.snapshot(Domain::Network, []);
    loop {
        let enabled = config.borrow_and_update().network.is_some();
        cx.status(stub_state(enabled));
        loop {
            tokio::select! {
                changed = config.changed() => {
                    if changed.is_err() {
                        return;
                    }
                    break;
                }
                request = cx.next_request() => match request {
                    Some(request) => request.reply.send(Err(Failure::Unavailable(Service::Network))),
                    None => return,
                },
                // A password or a prompt answer: nobody is waiting for it. The secret's page is
                // zeroed when the notice is dropped.
                notice = cx.next_notice() => if notice.is_none() {
                    return;
                },
            }
        }
    }
}
