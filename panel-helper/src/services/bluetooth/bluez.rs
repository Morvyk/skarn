//! The calls the service makes to BlueZ (05 §2.4's table), each within a time limit of its own:
//! an unresponsive device or daemon must not hold a task for ever. The proxies read no properties
//! and follow none (the object cache does), so building one costs nothing on the bus.

use std::time::Duration;

use skarn_panel_proto::panel::BtFailure;
use zbus::Connection;
use zbus::proxy::CacheProperties;
use zbus::zvariant::ObjectPath;

use super::model;

pub const SERVICE: &str = "org.bluez";

/// `Connect()` (BlueZ itself gives up after about this long).
pub const CONNECT_PATIENCE: Duration = Duration::from_secs(30);
/// `Pair()`, which includes the user's answer to the agent.
pub const PAIR_PATIENCE: Duration = Duration::from_secs(60);
/// Everything else.
pub const PATIENCE: Duration = Duration::from_secs(5);

#[zbus::proxy(interface = "org.bluez.Adapter1", default_service = "org.bluez")]
pub trait Adapter1 {
    fn start_discovery(&self) -> zbus::Result<()>;
    fn stop_discovery(&self) -> zbus::Result<()>;
    fn remove_device(&self, device: &ObjectPath<'_>) -> zbus::Result<()>;
    #[zbus(property)]
    fn set_powered(&self, powered: bool) -> zbus::Result<()>;
}

#[zbus::proxy(interface = "org.bluez.Device1", default_service = "org.bluez")]
pub trait Device1 {
    fn connect(&self) -> zbus::Result<()>;
    fn disconnect(&self) -> zbus::Result<()>;
    fn pair(&self) -> zbus::Result<()>;
    fn cancel_pairing(&self) -> zbus::Result<()>;
    #[zbus(property)]
    fn set_trusted(&self, trusted: bool) -> zbus::Result<()>;
}

pub async fn adapter(bus: &Connection, path: &str) -> zbus::Result<Adapter1Proxy<'static>> {
    Adapter1Proxy::builder(bus)
        .path(path.to_owned())?
        .cache_properties(CacheProperties::No)
        .build()
        .await
}

pub async fn device(bus: &Connection, path: &str) -> zbus::Result<Device1Proxy<'static>> {
    Device1Proxy::builder(bus)
        .path(path.to_owned())?
        .cache_properties(CacheProperties::No)
        .build()
        .await
}

/// A call's outcome as the failure it means: `Ok` for success and for `AlreadyConnected`, the
/// failure for a BlueZ error, and `timeout` when `patience` ran out.
pub async fn within<T>(
    patience: Duration,
    timeout: BtFailure,
    call: impl std::future::Future<Output = zbus::Result<T>>,
) -> Result<(), BtFailure> {
    match tokio::time::timeout(patience, call).await {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(err)) => match model::failure_of(&err) {
            None => Ok(()),
            Some(failure) => Err(failure),
        },
        Err(_) => Err(timeout),
    }
}
