//! The tasks behind Skarn's requests (05 §2.4): each runs on its own, reports to the service
//! through [`Done`], and never blocks the loop. The service has already answered the request `Ok`
//! (the call was *accepted*) and marked the device's operation; what happens here is the work and
//! its outcome.

use std::path::PathBuf;

use skarn_panel_proto::panel::{AgentState, BtFailure, BtOp};
use tokio::sync::mpsc::UnboundedSender;
use zbus::Connection;
use zbus::zvariant::ObjectPath;

use super::bluez::{self, CONNECT_PATIENCE, PAIR_PATIENCE, PATIENCE};
use super::discovery::Action;
use super::model;
use crate::services::rfkill::{self, Block, Kind};

/// What a task tells the service.
#[derive(Debug)]
pub enum Done {
    /// The device moved on to its next operation (pairing succeeded, now connecting).
    Stage { path: String, op: BtOp },
    /// The device's operation ended: `failed` names the operation that failed and why.
    Finished {
        path: String,
        failed: Option<(BtOp, BtFailure)>,
    },
    /// BlueZ refused to start discovery.
    DiscoveryRefused,
    /// Powering the adapters did not work: the text of the error.
    PowerFailed(String),
    /// The pairing agent's registration: how it went.
    Agent(AgentState),
}

/// Pairs (when `pair`), trusts the new device, and connects (when `connect`): the wizard's order
/// (05 §2.4 `BtPair`). A device already paired is not an error, and neither is one already
/// connected.
pub async fn pair_connect(bus: Connection, tx: UnboundedSender<Done>, path: String, pair: bool, connect: bool) {
    let failed = run_pair_connect(&bus, &tx, &path, pair, connect).await.err();
    let _ = tx.send(Done::Finished { path, failed });
}

async fn run_pair_connect(
    bus: &Connection,
    tx: &UnboundedSender<Done>,
    path: &str,
    pair: bool,
    connect: bool,
) -> Result<(), (BtOp, BtFailure)> {
    let proxy = bluez::device(bus, path)
        .await
        .map_err(|err| (BtOp::Pairing, failure(&err)))?;
    if pair {
        let paired = match tokio::time::timeout(PAIR_PATIENCE, proxy.pair()).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(err)) if is_named(&err, "AlreadyExists") => Ok(()),
            Ok(Err(err)) => Err(failure(&err)),
            Err(_) => Err(BtFailure::AuthTimeout),
        };
        paired.map_err(|failure| (BtOp::Pairing, failure))?;
        // KDE's order: trust the device, then connect it. A failed trust is not a failed pairing.
        if let Err(err) = tokio::time::timeout(PATIENCE, proxy.set_trusted(true))
            .await
            .unwrap_or_else(|_| Err(zbus::Error::Failure("timed out".into())))
        {
            tracing::debug!("cannot trust a paired device: {err}");
        }
    }
    if connect {
        if pair {
            let _ = tx.send(Done::Stage {
                path: path.to_owned(),
                op: BtOp::Connecting,
            });
        }
        bluez::within(CONNECT_PATIENCE, BtFailure::ConnectionFailed, proxy.connect())
            .await
            .map_err(|failure| (BtOp::Connecting, failure))?;
    }
    Ok(())
}

fn is_named(error: &zbus::Error, short: &str) -> bool {
    matches!(error, zbus::Error::MethodError(name, ..) if name.as_str() == format!("org.bluez.Error.{short}"))
}

fn failure(error: &zbus::Error) -> BtFailure {
    model::failure_of(error).unwrap_or(BtFailure::ConnectionFailed)
}

/// `Device1.Disconnect()`; a device that is not connected is as disconnected as asked.
pub async fn disconnect(bus: Connection, tx: UnboundedSender<Done>, path: String) {
    let result = async {
        let proxy = bluez::device(&bus, &path).await.map_err(|err| failure(&err))?;
        match tokio::time::timeout(PATIENCE, proxy.disconnect()).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(err)) if is_named(&err, "NotConnected") => Ok(()),
            Ok(Err(err)) => Err(failure(&err)),
            Err(_) => Err(BtFailure::ConnectionFailed),
        }
    }
    .await;
    let _ = tx.send(Done::Finished {
        path,
        failed: result.err().map(|failure| (BtOp::Disconnecting, failure)),
    });
}

/// `Adapter1.RemoveDevice(path)`: Forget.
pub async fn forget(bus: Connection, tx: UnboundedSender<Done>, adapter: String, path: String) {
    let result = async {
        let proxy = bluez::adapter(&bus, &adapter).await.map_err(|err| failure(&err))?;
        let device = ObjectPath::try_from(path.as_str()).map_err(|_| BtFailure::ConnectionFailed)?;
        match tokio::time::timeout(PATIENCE, proxy.remove_device(&device)).await {
            Ok(Ok(())) => Ok(()),
            // Gone already: forgotten.
            Ok(Err(err)) if is_named(&err, "DoesNotExist") => Ok(()),
            Ok(Err(err)) => Err(failure(&err)),
            Err(_) => Err(BtFailure::ConnectionFailed),
        }
    }
    .await;
    let _ = tx.send(Done::Finished {
        path,
        failed: result.err().map(|failure| (BtOp::Forgetting, failure)),
    });
}

/// `Device1.Trusted = trusted`, with no operation of its own.
pub async fn set_trusted(bus: Connection, path: String, trusted: bool) {
    let result = async {
        let proxy = bluez::device(&bus, &path).await?;
        tokio::time::timeout(PATIENCE, proxy.set_trusted(trusted))
            .await
            .unwrap_or_else(|_| Err(zbus::Error::Failure("timed out".into())))
    }
    .await;
    if let Err(err) = result {
        tracing::debug!("cannot set Trusted: {err}");
    }
}

/// `Device1.CancelPairing()`.
pub async fn cancel_pairing(bus: Connection, path: String) {
    let result = async {
        let proxy = bluez::device(&bus, &path).await?;
        tokio::time::timeout(PATIENCE, proxy.cancel_pairing())
            .await
            .unwrap_or_else(|_| Err(zbus::Error::Failure("timed out".into())))
    }
    .await;
    if let Err(err) = result {
        tracing::debug!("cannot cancel the pairing: {err}");
    }
}

/// Powers every adapter on or off. Powering on first lifts a soft rfkill block (a write to the
/// device or its seam), as BlueZ refuses to power a blocked adapter.
pub async fn power(bus: Connection, tx: UnboundedSender<Done>, rfkill_path: PathBuf, adapters: Vec<String>, on: bool) {
    if on {
        let soft =
            rfkill::read_state(&rfkill_path).is_ok_and(|switches| switches.blocked(Kind::Bluetooth) == Block::Soft);
        if soft && let Err(err) = rfkill::set_blocked(&rfkill_path, Kind::Bluetooth, false) {
            let _ = tx.send(Done::PowerFailed(format!("cannot unblock Bluetooth: {err}")));
            return;
        }
    }
    for adapter in adapters {
        let result = async {
            let proxy = bluez::adapter(&bus, &adapter).await?;
            tokio::time::timeout(PATIENCE, proxy.set_powered(on))
                .await
                .unwrap_or_else(|_| Err(zbus::Error::Failure("timed out".into())))
        }
        .await;
        if let Err(err) = result {
            let _ = tx.send(Done::PowerFailed(model::sanitize(&err.to_string(), 200)));
        }
    }
}

/// The discovery calls, in order, one at a time (a stop and a start of a quickly re-opened popup
/// must not overtake each other). Ends when the sender is dropped, after the queue is empty.
pub async fn discovery_actor(
    bus: Connection,
    mut actions: tokio::sync::mpsc::UnboundedReceiver<Action>,
    tx: UnboundedSender<Done>,
) {
    while let Some(action) = actions.recv().await {
        match action {
            Action::Start(path) => {
                let result = async {
                    let proxy = bluez::adapter(&bus, &path).await?;
                    tokio::time::timeout(PATIENCE, proxy.start_discovery())
                        .await
                        .unwrap_or_else(|_| Err(zbus::Error::Failure("timed out".into())))
                }
                .await;
                match result {
                    Ok(()) => {}
                    // We hold it already.
                    Err(err) if is_named(&err, "InProgress") => {}
                    Err(err) => {
                        tracing::debug!("StartDiscovery failed: {err}");
                        let _ = tx.send(Done::DiscoveryRefused);
                    }
                }
            }
            Action::Stop(path) => {
                let result = async {
                    let proxy = bluez::adapter(&bus, &path).await?;
                    tokio::time::timeout(PATIENCE, proxy.stop_discovery())
                        .await
                        .unwrap_or_else(|_| Err(zbus::Error::Failure("timed out".into())))
                }
                .await;
                if let Err(err) = result {
                    tracing::debug!("StopDiscovery failed: {err}");
                }
            }
        }
    }
}
