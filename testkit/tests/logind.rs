//! `FakeLogind` against an in-process client on a private system bus.

use std::os::fd::AsFd;
use std::time::Duration;

use futures_util::StreamExt;
use skarn_testkit::logind::{MANAGER_PATH, NAME, SESSION_PATH};
use skarn_testkit::{FakeLogind, PATIENCE, PrivateBus};
use zbus::Proxy;
use zbus::zvariant::{OwnedFd, OwnedObjectPath};

async fn manager<'a>(connection: &zbus::Connection) -> Proxy<'a> {
    Proxy::new(connection, NAME, MANAGER_PATH, "org.freedesktop.login1.Manager")
        .await
        .unwrap()
}

async fn session<'a>(connection: &zbus::Connection) -> Proxy<'a> {
    Proxy::new(connection, NAME, SESSION_PATH, "org.freedesktop.login1.Session")
        .await
        .unwrap()
}

#[test]
fn the_fake_refuses_the_real_system_bus() {
    for address in [
        "unix:path=/run/dbus/system_bus_socket",
        "unix:path=/var/run/dbus/system_bus_socket",
    ] {
        assert!(FakeLogind::try_start(address).is_err(), "{address}");
    }
    // An empty address means the variable, and without it the default: the real bus. The check
    // runs before anything connects.
    if std::env::var_os("DBUS_SYSTEM_BUS_ADDRESS").is_none() {
        assert!(FakeLogind::try_start("").is_err());
    }
}

#[tokio::test]
async fn power_questions_are_answered_and_verbs_recorded() {
    let Ok(bus) = PrivateBus::system() else {
        return;
    };
    let logind = FakeLogind::start(bus.address());
    let connection = bus.connect().await;
    let manager = manager(&connection).await;
    let answer: String = manager.call("CanSuspend", &()).await.unwrap();
    assert_eq!(answer, "yes");
    let answer: String = manager.call("CanHibernate", &()).await.unwrap();
    assert_eq!(answer, "na");
    logind.set_answer("CanReboot", "challenge");
    let answer: String = manager.call("CanReboot", &()).await.unwrap();
    assert_eq!(answer, "challenge");
    let () = manager.call("Suspend", &(false,)).await.unwrap();
    let () = manager.call("PowerOff", &(false,)).await.unwrap();
    let () = manager.call("Reboot", &(true,)).await.unwrap();
    let path: OwnedObjectPath = manager.call("GetSessionByPID", &(std::process::id(),)).await.unwrap();
    assert_eq!(path.as_str(), SESSION_PATH);
    assert_eq!(
        logind.calls(),
        [
            "CanSuspend".to_owned(),
            "CanHibernate".to_owned(),
            "CanReboot".to_owned(),
            "Suspend false".to_owned(),
            "PowerOff false".to_owned(),
            "Reboot true".to_owned(),
            format!("GetSessionByPID {}", std::process::id()),
        ]
    );
    let id: String = session(&connection).await.get_property("Id").await.unwrap();
    assert_eq!(id, "c1");
}

#[tokio::test]
async fn an_inhibitor_is_seen_closing() {
    let Ok(bus) = PrivateBus::system() else {
        return;
    };
    let logind = FakeLogind::start(bus.address());
    let connection = bus.connect().await;
    let manager = manager(&connection).await;
    let fd: OwnedFd = manager
        .call(
            "Inhibit",
            &("sleep", "Skarn", "Lock the screen before sleeping", "delay"),
        )
        .await
        .unwrap();
    assert!(fd.as_fd().try_clone_to_owned().is_ok());
    let inhibitors = logind.inhibitors();
    assert_eq!(inhibitors.len(), 1);
    assert_eq!(inhibitors[0].what, "sleep");
    assert_eq!(inhibitors[0].mode, "delay");
    // Still open while the client holds it.
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(logind.inhibitors()[0].closed.is_none());
    drop(fd);
    let closed = tokio::task::spawn_blocking(move || logind.wait_inhibitor_closed(0, PATIENCE))
        .await
        .unwrap();
    assert!(closed.closed.unwrap() >= closed.opened);
}

#[tokio::test]
async fn signals_reach_a_client_and_the_locked_hint_is_kept() {
    let Ok(bus) = PrivateBus::system() else {
        return;
    };
    let logind = FakeLogind::start(bus.address());
    let connection = bus.connect().await;
    let manager = manager(&connection).await;
    let session = session(&connection).await;
    let mut sleeps = manager.receive_signal("PrepareForSleep").await.unwrap();
    let mut locks = session.receive_signal("Lock").await.unwrap();
    let mut unlocks = session.receive_signal("Unlock").await.unwrap();

    logind.emit_prepare_for_sleep(true);
    let message = tokio::time::timeout(PATIENCE, sleeps.next()).await.unwrap().unwrap();
    let start: bool = message.body().deserialize().unwrap();
    assert!(start);
    logind.emit_prepare_for_sleep(false);
    let message = tokio::time::timeout(PATIENCE, sleeps.next()).await.unwrap().unwrap();
    let start: bool = message.body().deserialize().unwrap();
    assert!(!start);

    logind.emit_lock();
    tokio::time::timeout(PATIENCE, locks.next()).await.unwrap().unwrap();
    logind.emit_unlock();
    tokio::time::timeout(PATIENCE, unlocks.next()).await.unwrap().unwrap();

    assert!(!logind.locked_hint());
    let () = session.call("SetLockedHint", &(true,)).await.unwrap();
    assert!(logind.locked_hint());
    let hint: bool = session.get_property("LockedHint").await.unwrap();
    assert!(hint);
    assert_eq!(logind.wait_call("SetLockedHint"), "SetLockedHint true");
}

#[tokio::test]
async fn dropping_the_fake_releases_its_name() {
    let Ok(bus) = PrivateBus::system() else {
        return;
    };
    let connection = bus.connect().await;
    let dbus = zbus::fdo::DBusProxy::new(&connection).await.unwrap();
    let name = zbus::names::BusName::try_from(NAME).unwrap();
    let logind = FakeLogind::start(bus.address());
    assert!(dbus.name_has_owner(name.clone()).await.unwrap());
    drop(logind);
    assert!(!dbus.name_has_owner(name).await.unwrap());
}
