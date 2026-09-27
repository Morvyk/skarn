//! `FakeMpris`: an MPRIS media player on a private session bus (04 §2.6.1), the end-to-end
//! harness's `FakeService::mpris` extended with what the panel's media card reads: full
//! `Metadata` (track id, length, title, artist, art URL), `Position`, `Rate`, `CanSeek`,
//! `Shuffle`, `LoopStatus`, `DesktopEntry`, `SetPosition`, `Seek` and the `Seeked` signal.
//!
//! The player's controls are recorded (`PlayPause`, `SetPosition /org/skarn/track/1 5000000`,
//! `Seek -1000000`, …) and change its state as a real player's would, emitting
//! `PropertiesChanged` for the playback status and `Seeked` for a position jump.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use zbus::interface;
use zbus::object_server::SignalEmitter;
use zbus::zvariant::{ObjectPath, OwnedValue, Value};

use crate::service::Service;
use crate::{Calls, PATIENCE};

/// The object every player serves.
pub const PATH: &str = "/org/mpris/MediaPlayer2";
/// The track id of the one track.
pub const TRACK_ID: &str = "/org/skarn/track/1";

/// What the player plays.
#[derive(Clone, Debug)]
pub struct MprisOptions {
    /// The name after `org.mpris.MediaPlayer2.`.
    pub name: String,
    pub identity: String,
    pub desktop_entry: String,
    pub title: String,
    pub artist: String,
    /// `mpris:artUrl`, left out when `None`.
    pub art_url: Option<String>,
    pub length_us: i64,
    pub position_us: i64,
    pub playing: bool,
}

impl Default for MprisOptions {
    fn default() -> Self {
        MprisOptions {
            name: "fixture".into(),
            identity: "Fixture Player".into(),
            desktop_entry: "fixture-app".into(),
            title: "Fixture Track".into(),
            artist: "Skarn Tests".into(),
            art_url: None,
            length_us: 180_000_000,
            position_us: 0,
            playing: false,
        }
    }
}

struct State {
    calls: Calls,
    options: Mutex<MprisOptions>,
}

/// A fake MPRIS player. Stopped, with its name, when dropped.
pub struct FakeMpris {
    service: Service,
    state: Arc<State>,
    bus_name: String,
}

impl FakeMpris {
    /// Serves `org.mpris.MediaPlayer2.<name>` on the session bus at `address`.
    pub fn start(address: &str, options: MprisOptions) -> FakeMpris {
        let bus_name = format!("org.mpris.MediaPlayer2.{}", options.name);
        let state = Arc::new(State {
            calls: Calls::default(),
            options: Mutex::new(options),
        });
        let root = Root { state: state.clone() };
        let player = Player { state: state.clone() };
        let name = bus_name.clone();
        let mut service = Service::start(address, "the fake MPRIS player", move |builder| {
            builder.name(name)?.serve_at(PATH, root)?.serve_at(PATH, player)
        });
        service.owns(&bus_name);
        FakeMpris {
            service,
            state,
            bus_name,
        }
    }

    /// Its bus name.
    pub fn bus_name(&self) -> &str {
        &self.bus_name
    }

    /// The calls so far.
    pub fn calls(&self) -> Vec<String> {
        self.state.calls.all()
    }

    pub fn wait_call(&self, prefix: &str) -> String {
        self.state.calls.wait(prefix, PATIENCE)
    }

    /// Whether it plays now.
    pub fn playing(&self) -> bool {
        self.state.options.lock().unwrap().playing
    }

    /// The position it reports, in microseconds.
    pub fn position(&self) -> i64 {
        self.state.options.lock().unwrap().position_us
    }

    /// Starts or pauses playing, emitting `PropertiesChanged` for `PlaybackStatus`.
    pub fn set_playing(&self, playing: bool) {
        self.state.options.lock().unwrap().playing = playing;
        let connection = self.service.connection().clone();
        self.service
            .run(async move {
                let player = connection.object_server().interface::<_, Player>(PATH).await?;
                player
                    .get()
                    .await
                    .playback_status_changed(player.signal_emitter())
                    .await
            })
            .expect("cannot emit PlaybackStatus");
    }

    /// Changes the title and art, emitting `PropertiesChanged` for `Metadata`.
    pub fn set_track(&self, title: &str, art_url: Option<&str>) {
        {
            let mut options = self.state.options.lock().unwrap();
            options.title = title.to_owned();
            options.art_url = art_url.map(str::to_owned);
        }
        let connection = self.service.connection().clone();
        self.service
            .run(async move {
                let player = connection.object_server().interface::<_, Player>(PATH).await?;
                player.get().await.metadata_changed(player.signal_emitter()).await
            })
            .expect("cannot emit Metadata");
    }

    /// Jumps to `position_us` and emits `Seeked`, as a player does when its own controls seek.
    pub fn emit_seeked(&self, position_us: i64) {
        self.state.options.lock().unwrap().position_us = position_us;
        let connection = self.service.connection().clone();
        self.service
            .run(async move {
                let emitter = SignalEmitter::new(&connection, PATH)?;
                Player::seeked(&emitter, position_us).await
            })
            .expect("cannot emit Seeked");
    }
}

struct Root {
    state: Arc<State>,
}

#[interface(name = "org.mpris.MediaPlayer2")]
impl Root {
    fn raise(&self) {
        self.state.calls.push("Raise");
    }

    fn quit(&self) {
        self.state.calls.push("Quit");
    }

    #[zbus(property)]
    fn identity(&self) -> String {
        self.state.options.lock().unwrap().identity.clone()
    }

    #[zbus(property)]
    fn desktop_entry(&self) -> String {
        self.state.options.lock().unwrap().desktop_entry.clone()
    }

    #[zbus(property)]
    fn can_quit(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn can_raise(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn has_track_list(&self) -> bool {
        false
    }

    #[zbus(property)]
    fn supported_uri_schemes(&self) -> Vec<String> {
        vec!["file".into()]
    }

    #[zbus(property)]
    fn supported_mime_types(&self) -> Vec<String> {
        Vec::new()
    }
}

struct Player {
    state: Arc<State>,
}

impl Player {
    fn record(&self, call: String) {
        self.state.calls.push(call);
    }

    fn set_playing(&self, playing: bool) {
        self.state.options.lock().unwrap().playing = playing;
    }

    /// Moves to `position` (clamped to the track) and emits `Seeked`.
    async fn seek_to(&self, emitter: &SignalEmitter<'_>, position: i64) {
        let position = {
            let mut options = self.state.options.lock().unwrap();
            options.position_us = position.clamp(0, options.length_us);
            options.position_us
        };
        let _ = Player::seeked(emitter, position).await;
    }

    async fn status_changed(&self, emitter: &SignalEmitter<'_>) {
        let _ = self.playback_status_changed(emitter).await;
    }
}

#[interface(name = "org.mpris.MediaPlayer2.Player")]
impl Player {
    async fn play_pause(&self, #[zbus(signal_emitter)] emitter: SignalEmitter<'_>) {
        self.record("PlayPause".into());
        let playing = self.state.options.lock().unwrap().playing;
        self.set_playing(!playing);
        self.status_changed(&emitter).await;
    }

    async fn play(&self, #[zbus(signal_emitter)] emitter: SignalEmitter<'_>) {
        self.record("Play".into());
        self.set_playing(true);
        self.status_changed(&emitter).await;
    }

    async fn pause(&self, #[zbus(signal_emitter)] emitter: SignalEmitter<'_>) {
        self.record("Pause".into());
        self.set_playing(false);
        self.status_changed(&emitter).await;
    }

    async fn stop(&self, #[zbus(signal_emitter)] emitter: SignalEmitter<'_>) {
        self.record("Stop".into());
        self.set_playing(false);
        self.status_changed(&emitter).await;
    }

    fn next(&self) {
        self.record("Next".into());
    }

    fn previous(&self) {
        self.record("Previous".into());
    }

    /// Relative, in microseconds.
    async fn seek(&self, offset: i64, #[zbus(signal_emitter)] emitter: SignalEmitter<'_>) {
        self.record(format!("Seek {offset}"));
        let position = self.state.options.lock().unwrap().position_us.saturating_add(offset);
        self.seek_to(&emitter, position).await;
    }

    /// Absolute; ignored, as the specification says, when the track id is not the current one.
    async fn set_position(
        &self,
        track_id: ObjectPath<'_>,
        position: i64,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) {
        self.record(format!("SetPosition {track_id} {position}"));
        if track_id.as_str() == TRACK_ID {
            self.seek_to(&emitter, position).await;
        }
    }

    fn open_uri(&self, uri: String) {
        self.record(format!("OpenUri {uri}"));
    }

    #[zbus(signal)]
    async fn seeked(emitter: &SignalEmitter<'_>, position: i64) -> zbus::Result<()>;

    #[zbus(property)]
    fn playback_status(&self) -> String {
        if self.state.options.lock().unwrap().playing {
            "Playing"
        } else {
            "Paused"
        }
        .into()
    }

    #[zbus(property)]
    fn metadata(&self) -> HashMap<String, OwnedValue> {
        let options = self.state.options.lock().unwrap();
        let mut map = HashMap::new();
        let mut put = |key: &str, value: Value<'_>| {
            if let Ok(value) = OwnedValue::try_from(value) {
                map.insert(key.to_owned(), value);
            }
        };
        put(
            "mpris:trackid",
            Value::from(ObjectPath::from_static_str_unchecked(TRACK_ID)),
        );
        put("mpris:length", Value::from(options.length_us));
        put("xesam:title", Value::from(options.title.as_str()));
        put("xesam:artist", Value::from(vec![options.artist.as_str()]));
        put("xesam:album", Value::from("Fixtures"));
        if let Some(art) = &options.art_url {
            put("mpris:artUrl", Value::from(art.as_str()));
        }
        map
    }

    #[zbus(property(emits_changed_signal = "false"))]
    fn position(&self) -> i64 {
        self.state.options.lock().unwrap().position_us
    }

    #[zbus(property)]
    fn rate(&self) -> f64 {
        1.0
    }

    #[zbus(property)]
    fn minimum_rate(&self) -> f64 {
        1.0
    }

    #[zbus(property)]
    fn maximum_rate(&self) -> f64 {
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
