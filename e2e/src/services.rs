//! Fake D-Bus services on a session's private bus: a notification daemon (for scenarios that
//! send notifications while `qs`, which is one, is not running) and an MPRIS player (for the
//! port's media controls). Each records the calls it receives, in order, for the test to check.
//!
//! A service runs its own zbus connection on a tokio runtime in a thread of its own, and goes
//! away (with its bus name) when dropped.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use zbus::interface;
use zbus::zvariant::{ObjectPath, OwnedValue, Value};

use crate::PATIENCE;

/// The calls a fake received: the method's name and its arguments, as text.
pub type Calls = Arc<Mutex<Vec<String>>>;

/// A fake service. Stopped when dropped.
pub struct FakeService {
    calls: Calls,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl FakeService {
    /// `org.freedesktop.Notifications` on the bus at `address`. `Notify` records
    /// `Notify <summary>|<body>` and answers ids from 1.
    pub fn notifications(address: &str) -> FakeService {
        let calls = Calls::default();
        let daemon = Notifications {
            calls: calls.clone(),
            next_id: 1,
        };
        FakeService::serve(address, "org.freedesktop.Notifications", calls, move |builder| {
            builder.serve_at("/org/freedesktop/Notifications", daemon)
        })
    }

    /// An MPRIS player `org.mpris.MediaPlayer2.<name>` titled `title`, playing or paused. Its
    /// control methods record their names (`PlayPause`, `Next`, …).
    pub fn mpris(address: &str, name: &str, title: &str, playing: bool) -> FakeService {
        let calls = Calls::default();
        let player = Player {
            calls: calls.clone(),
            playing: Arc::new(Mutex::new(playing)),
            title: title.to_owned(),
        };
        let root = MediaPlayer2 {
            identity: name.to_owned(),
        };
        FakeService::serve(
            address,
            &format!("org.mpris.MediaPlayer2.{name}"),
            calls,
            move |builder| {
                builder
                    .serve_at("/org/mpris/MediaPlayer2", root)?
                    .serve_at("/org/mpris/MediaPlayer2", player)
            },
        )
    }

    fn serve(
        address: &str,
        name: &str,
        calls: Calls,
        objects: impl FnOnce(zbus::connection::Builder<'static>) -> zbus::Result<zbus::connection::Builder<'static>>
        + Send
        + 'static,
    ) -> FakeService {
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let address = address.to_owned();
        let name = name.to_owned();
        let thread = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("cannot make a tokio runtime");
            runtime.block_on(async move {
                let connection = async {
                    let builder = zbus::connection::Builder::address(address.as_str())?.name(name.clone())?;
                    objects(builder)?.build().await
                }
                .await;
                match connection {
                    Ok(connection) => {
                        let _ = ready_tx.send(Ok(()));
                        let _ = stop_rx.await;
                        drop(connection);
                    }
                    Err(err) => {
                        let _ = ready_tx.send(Err(format!("cannot serve {name}: {err}")));
                    }
                }
            });
        });
        match ready_rx.recv_timeout(PATIENCE) {
            Ok(Ok(())) => {}
            Ok(Err(err)) => panic!("{err}"),
            Err(_) => panic!("a fake service did not come up"),
        }
        FakeService {
            calls,
            stop: Some(stop_tx),
            thread: Some(thread),
        }
    }

    /// The calls so far.
    pub fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }

    /// Waits for a call whose text starts with `prefix`.
    pub fn wait_call(&self, prefix: &str, timeout: Duration) -> String {
        crate::wait_until(&format!("a call {prefix}"), timeout, || {
            self.calls().into_iter().find(|call| call.starts_with(prefix))
        })
    }
}

impl Drop for FakeService {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct Notifications {
    calls: Calls,
    next_id: u32,
}

#[interface(name = "org.freedesktop.Notifications")]
impl Notifications {
    #[allow(clippy::too_many_arguments)]
    fn notify(
        &mut self,
        _app_name: String,
        replaces_id: u32,
        _app_icon: String,
        summary: String,
        body: String,
        _actions: Vec<String>,
        _hints: HashMap<String, OwnedValue>,
        _expire_timeout: i32,
    ) -> u32 {
        self.calls.lock().unwrap().push(format!("Notify {summary}|{body}"));
        if replaces_id != 0 {
            return replaces_id;
        }
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    fn close_notification(&mut self, id: u32) {
        self.calls.lock().unwrap().push(format!("CloseNotification {id}"));
    }

    fn get_capabilities(&self) -> Vec<String> {
        vec!["body".into(), "actions".into()]
    }

    fn get_server_information(&self) -> (String, String, String, String) {
        ("skarn-e2e".into(), "Skarn".into(), "0.1".into(), "1.2".into())
    }
}

struct MediaPlayer2 {
    identity: String,
}

#[interface(name = "org.mpris.MediaPlayer2")]
impl MediaPlayer2 {
    fn raise(&self) {}

    fn quit(&self) {}

    #[zbus(property)]
    fn identity(&self) -> String {
        self.identity.clone()
    }

    #[zbus(property)]
    fn can_quit(&self) -> bool {
        false
    }

    #[zbus(property)]
    fn can_raise(&self) -> bool {
        false
    }

    #[zbus(property)]
    fn has_track_list(&self) -> bool {
        false
    }

    #[zbus(property)]
    fn supported_uri_schemes(&self) -> Vec<String> {
        Vec::new()
    }

    #[zbus(property)]
    fn supported_mime_types(&self) -> Vec<String> {
        Vec::new()
    }
}

struct Player {
    calls: Calls,
    playing: Arc<Mutex<bool>>,
    title: String,
}

impl Player {
    fn record(&self, call: &str) {
        self.calls.lock().unwrap().push(call.to_owned());
    }
}

#[interface(name = "org.mpris.MediaPlayer2.Player")]
impl Player {
    fn play_pause(&self) {
        self.record("PlayPause");
        let mut playing = self.playing.lock().unwrap();
        *playing = !*playing;
    }

    fn play(&self) {
        self.record("Play");
        *self.playing.lock().unwrap() = true;
    }

    fn pause(&self) {
        self.record("Pause");
        *self.playing.lock().unwrap() = false;
    }

    fn stop(&self) {
        self.record("Stop");
        *self.playing.lock().unwrap() = false;
    }

    fn next(&self) {
        self.record("Next");
    }

    fn previous(&self) {
        self.record("Previous");
    }

    fn seek(&self, offset: i64) {
        self.record(&format!("Seek {offset}"));
    }

    fn set_position(&self, _track: ObjectPath<'_>, position: i64) {
        self.record(&format!("SetPosition {position}"));
    }

    #[zbus(property)]
    fn playback_status(&self) -> String {
        if *self.playing.lock().unwrap() {
            "Playing"
        } else {
            "Paused"
        }
        .into()
    }

    #[zbus(property)]
    fn metadata(&self) -> HashMap<String, OwnedValue> {
        let mut map = HashMap::new();
        let mut put = |key: &str, value: Value<'_>| {
            if let Ok(value) = OwnedValue::try_from(value) {
                map.insert(key.to_owned(), value);
            }
        };
        put(
            "mpris:trackid",
            Value::from(ObjectPath::from_static_str_unchecked("/org/skarn/e2e/track/1")),
        );
        put("mpris:length", Value::from(180_000_000i64));
        put("xesam:title", Value::from(self.title.as_str()));
        put("xesam:artist", Value::from(vec!["Skarn E2E"]));
        put("xesam:album", Value::from("Fixtures"));
        map
    }

    #[zbus(property)]
    fn position(&self) -> i64 {
        0
    }

    #[zbus(property)]
    fn rate(&self) -> f64 {
        1.0
    }

    #[zbus(property)]
    fn volume(&self) -> f64 {
        1.0
    }

    #[zbus(property)]
    fn loop_status(&self) -> String {
        "None".into()
    }

    #[zbus(property)]
    fn shuffle(&self) -> bool {
        false
    }

    #[zbus(property)]
    fn can_go_next(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn can_go_previous(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn can_play(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn can_pause(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn can_seek(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn can_control(&self) -> bool {
        true
    }
}
