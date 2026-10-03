//! The Bluetooth service (05 §2.4): BlueZ's client and `Agent1` on the system bus.
//!
//! **Package NB.0 registers the service and nothing more**, as the network service's stub does
//! (`super::network`): `Disabled` and an empty domain while `[panel.bluetooth] enable` is off,
//! `Unavailable { Failed, "not implemented" }` while it is on, every request answered
//! `Unavailable`, no D-Bus call, no name, no agent, no discovery. BT.1 replaces the body of [`run`]
//! (presence, the sysfs and rfkill hardware check, the model, discovery, the requests) and BT.3
//! adds the agent and the pairing flow in [`agent`].

pub mod agent;
pub mod discovery;
pub mod hardware;
pub mod model;

use skarn_panel_proto::common::Unavailable;
use skarn_panel_proto::panel::{Domain, Failure, Service, ServiceState};

use super::{ServiceCx, ServiceSpec};

/// The Bluetooth service, registered after the network service (`registry()`).
pub fn spec() -> ServiceSpec {
    ServiceSpec::new(Service::Bluetooth, Some(Domain::Bluetooth), run)
}

/// What the stub reports while `[panel.bluetooth] enable` is on.
pub const NOT_IMPLEMENTED: &str = "the Bluetooth service is not implemented yet";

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
    cx.publish.snapshot(Domain::Bluetooth, []);
    loop {
        let enabled = config.borrow_and_update().bluetooth.is_some();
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
                    Some(request) => request.reply.send(Err(Failure::Unavailable(Service::Bluetooth))),
                    None => return,
                },
                // A PIN or a passkey: nobody is waiting for it. The secret's page is zeroed when
                // the notice is dropped.
                notice = cx.next_notice() => if notice.is_none() {
                    return;
                },
            }
        }
    }
}
