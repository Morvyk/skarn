//! `FakeMpris` against an in-process client on a private session bus.

use std::collections::HashMap;

use futures_util::StreamExt;
use skarn_testkit::mpris::{PATH, TRACK_ID};
use skarn_testkit::{FakeMpris, MprisOptions, PATIENCE, PrivateBus};
use zbus::Proxy;
use zbus::zvariant::{ObjectPath, OwnedValue};

async fn player<'a>(connection: &zbus::Connection, name: &str) -> Proxy<'a> {
    zbus::proxy::Builder::new(connection)
        .destination(name.to_owned())
        .unwrap()
        .path(PATH)
        .unwrap()
        .interface("org.mpris.MediaPlayer2.Player")
        .unwrap()
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_player_reports_its_track_and_records_its_controls() {
    let Ok(bus) = PrivateBus::session() else {
        return;
    };
    let fake = FakeMpris::start(
        bus.address(),
        MprisOptions {
            art_url: Some("file:///tmp/cover.png".into()),
            position_us: 1_000_000,
            ..MprisOptions::default()
        },
    );
    assert_eq!(fake.bus_name(), "org.mpris.MediaPlayer2.fixture");
    let connection = bus.connect().await;
    let root = Proxy::new(&connection, fake.bus_name().to_owned(), PATH, "org.mpris.MediaPlayer2")
        .await
        .unwrap();
    let entry: String = root.get_property("DesktopEntry").await.unwrap();
    assert_eq!(entry, "fixture-app");
    let player = player(&connection, fake.bus_name()).await;
    let metadata: HashMap<String, OwnedValue> = player.get_property("Metadata").await.unwrap();
    let text = |key: &str| String::try_from(metadata[key].try_clone().unwrap()).unwrap();
    assert_eq!(text("xesam:title"), "Fixture Track");
    assert_eq!(text("mpris:artUrl"), "file:///tmp/cover.png");
    assert_eq!(
        i64::try_from(metadata["mpris:length"].try_clone().unwrap()).unwrap(),
        180_000_000
    );
    let track = ObjectPath::try_from(metadata["mpris:trackid"].try_clone().unwrap()).unwrap();
    assert_eq!(track.as_str(), TRACK_ID);
    let position: i64 = player.get_property("Position").await.unwrap();
    assert_eq!(position, 1_000_000);
    let status: String = player.get_property("PlaybackStatus").await.unwrap();
    assert_eq!(status, "Paused");
    let can_seek: bool = player.get_property("CanSeek").await.unwrap();
    assert!(can_seek);

    let mut seeks = player.receive_signal("Seeked").await.unwrap();
    let () = player.call("PlayPause", &()).await.unwrap();
    assert!(fake.playing());
    let () = player.call("Seek", &(2_000_000i64,)).await.unwrap();
    let message = tokio::time::timeout(PATIENCE, seeks.next()).await.unwrap().unwrap();
    assert_eq!(message.body().deserialize::<i64>().unwrap(), 3_000_000);
    let track = ObjectPath::try_from(TRACK_ID).unwrap();
    let () = player.call("SetPosition", &(track, 10_000_000i64)).await.unwrap();
    let message = tokio::time::timeout(PATIENCE, seeks.next()).await.unwrap().unwrap();
    assert_eq!(message.body().deserialize::<i64>().unwrap(), 10_000_000);
    // Another track's id is ignored.
    let other = ObjectPath::try_from("/org/skarn/track/2").unwrap();
    let () = player.call("SetPosition", &(other, 1i64)).await.unwrap();
    assert_eq!(fake.position(), 10_000_000);
    let () = player.call("Next", &()).await.unwrap();
    assert_eq!(
        fake.calls(),
        [
            "PlayPause",
            "Seek 2000000",
            "SetPosition /org/skarn/track/1 10000000",
            "SetPosition /org/skarn/track/2 1",
            "Next"
        ]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn state_changes_are_signalled() {
    let Ok(bus) = PrivateBus::session() else {
        return;
    };
    let fake = FakeMpris::start(bus.address(), MprisOptions::default());
    let connection = bus.connect().await;
    let player = player(&connection, fake.bus_name()).await;
    let properties = zbus::fdo::PropertiesProxy::builder(&connection)
        .destination(fake.bus_name().to_owned())
        .unwrap()
        .path(PATH)
        .unwrap()
        .build()
        .await
        .unwrap();
    let mut changes = properties.receive_properties_changed().await.unwrap();
    let mut seeks = player.receive_signal("Seeked").await.unwrap();
    let fake = tokio::task::spawn_blocking(move || {
        fake.set_playing(true);
        fake.emit_seeked(42);
        fake.set_track("Second Track", None);
        fake
    })
    .await
    .unwrap();
    let change = tokio::time::timeout(PATIENCE, changes.next()).await.unwrap().unwrap();
    let args = change.args().unwrap();
    assert_eq!(args.interface_name().as_str(), "org.mpris.MediaPlayer2.Player");
    assert!(args.changed_properties().contains_key("PlaybackStatus"));
    let message = tokio::time::timeout(PATIENCE, seeks.next()).await.unwrap().unwrap();
    assert_eq!(message.body().deserialize::<i64>().unwrap(), 42);
    let change = tokio::time::timeout(PATIENCE, changes.next()).await.unwrap().unwrap();
    assert!(change.args().unwrap().changed_properties().contains_key("Metadata"));
    let metadata: HashMap<String, OwnedValue> = player.get_property("Metadata").await.unwrap();
    assert!(!metadata.contains_key("mpris:artUrl"));
    let status: String = player.get_property("PlaybackStatus").await.unwrap();
    assert_eq!(status, "Playing");
    drop(fake);
}
