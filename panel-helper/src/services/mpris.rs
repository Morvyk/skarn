//! MPRIS (01 §6.3.4, §7.3.5): the media players on the session bus, their tracks and art, and
//! their controls.
//!
//! **Discovery.** `ListNames` once, then `NameOwnerChanged` for every `org.mpris.MediaPlayer2.*`
//! name, with own proxies (the `mpris` crate is libdbus-based). Each player gets a task of its own
//! ([`follow`]) that reads its properties, follows its `PropertiesChanged` and `Seeked`, and makes
//! its calls, so a player that hangs holds up only itself. A player is a new [`PlayerId`] each time
//! its name appears; its `generation` goes up when the name passes straight to another connection,
//! and a request that names an older generation is answered `Gone`. At most
//! [`bounds::PLAYERS`] players are followed.
//!
//! **Pids.** The owner's pid (`GetConnectionUnixProcessID`), then its ancestors up to 8 levels or
//! pid 1: Chromium and Electron play from a child of the process that owns the window, and the
//! panel matches players to windows by these.
//!
//! **Positions.** Skarn extrapolates `position_us + (now − sampled_mono_us) × rate` while a player
//! plays ([`extrapolate`]). The helper samples the position again on `Seeked` and on changes of
//! `PlaybackStatus`, `Rate` and `Metadata`, and, only while Skarn watches positions
//! (`WatchSet::PLAYER_POSITIONS`) and the player plays, asks for `Position` once a second
//! ([`POLL`]), sending the sample only when it is more than [`DRIFT_US`] away from the
//! extrapolation ([`drifted`]). A well-behaved player costs no traffic at all.
//!
//! **Seeking.** `MprisSetPosition { track, position_us }` is `SetPosition(track, position)`; when
//! the track id is empty or `NoTrack` (`SetPosition` needs a real one) it is a relative
//! `Seek(position − current)`, the current position read from the player.
//!
//! **Art.** `mpris:artUrl` is read as `file://` (at most [`ART_CAP`] bytes, a missing file is no
//! art), `https://` through [`super::http`] (the same cap, cached under `$XDG_CACHE_HOME/skarn/
//! panel/art/` by the SHA-256 of the URL, the directory kept under [`ART_CACHE_CAP`] by dropping
//! the least recently used files), or a `data:` URL. The picture is decoded to Skarn's `art` size
//! and a blurred 64 px copy made from it ([`crate::images::blurred_cover`]); both go out before
//! the `Upsert` that names them. A track whose art changed is sent at once without art, and again
//! once the new art is decoded. Offline (`SKARN_PANEL_OFFLINE=1`) only files are read.

use std::collections::{BTreeMap, HashMap};
use std::ffi::OsString;
use std::io::{self, Read};
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use futures_util::StreamExt;
use sha2::{Digest, Sha256};
use skarn_panel_proto::common::{Unavailable, bounds};
use skarn_panel_proto::panel::{
    Answer, AppId, Domain, Failure, ImageId, ImageUse, LoopStatus, MprisCmd, Object, ObjectRef, Playback, Player,
    PlayerCaps, PlayerId, PositionSample, Req, Service, ServiceState, Track, WatchSet,
};
use tokio::sync::{Notify, mpsc};
use tokio::task::JoinHandle;
use zbus::fdo::{DBusProxy, PropertiesProxy};
use zbus::names::{BusName, InterfaceName};
use zbus::proxy::CacheProperties;
use zbus::zvariant::{ObjectPath, OwnedValue, Value};

use super::audio::with_ancestors;
use super::http::{Http, HttpError};
use super::{Responder, ServiceCx, ServiceSpec};
use crate::images::{self, DecodeError, Fit, Images, Input, Limits, Origin, Pixels};

/// The bus names players own: this prefix and the player's own part.
pub const NAME_PREFIX: &str = "org.mpris.MediaPlayer2.";

/// The object every player serves.
pub const PATH: &str = "/org/mpris/MediaPlayer2";

/// The track id a player without a track list gives its track (the specification's `NoTrack`).
pub const NO_TRACK: &str = "/org/mpris/MediaPlayer2/TrackList/NoTrack";

/// How far a sampled position may be from the extrapolation before Skarn is sent it.
pub const DRIFT_US: i64 = 250_000;

/// How often a playing player's position is read while Skarn watches positions.
pub const POLL: Duration = Duration::from_secs(1);

/// How long one call to a player may take: a player that hangs must not hold its requests until
/// Skarn's deadline.
pub const CALL_PATIENCE: Duration = Duration::from_secs(3);

/// The most bytes of one cover read or fetched.
pub const ART_CAP: usize = 10 * 1024 * 1024;

/// The most bytes of fetched covers kept on disk.
pub const ART_CACHE_CAP: u64 = 64 * 1024 * 1024;

const ROOT_INTERFACE: &str = "org.mpris.MediaPlayer2";
const PLAYER_INTERFACE: &str = "org.mpris.MediaPlayer2.Player";

/// The MPRIS service.
pub fn spec() -> ServiceSpec {
    ServiceSpec::new(Service::Mpris, Some(Domain::Players), run)
}

#[zbus::proxy(
    interface = "org.mpris.MediaPlayer2.Player",
    default_path = "/org/mpris/MediaPlayer2"
)]
trait MprisPlayer {
    fn play_pause(&self) -> zbus::Result<()>;
    fn play(&self) -> zbus::Result<()>;
    fn pause(&self) -> zbus::Result<()>;
    fn next(&self) -> zbus::Result<()>;
    fn previous(&self) -> zbus::Result<()>;
    /// Relative, in microseconds.
    fn seek(&self, offset: i64) -> zbus::Result<()>;
    /// Absolute; the player ignores it unless `track_id` is its current track.
    fn set_position(&self, track_id: &ObjectPath<'_>, position: i64) -> zbus::Result<()>;
    #[zbus(signal)]
    fn seeked(&self, position: i64) -> zbus::Result<()>;
}

#[zbus::proxy(interface = "org.mpris.MediaPlayer2", default_path = "/org/mpris/MediaPlayer2")]
trait MprisRoot {
    fn raise(&self) -> zbus::Result<()>;
}

// ---------------------------------------------------------------------------------------------
// Time and positions
// ---------------------------------------------------------------------------------------------

/// `CLOCK_MONOTONIC` in microseconds: system-wide, so Skarn extrapolates on the same clock.
pub fn mono_us() -> u64 {
    let now = rustix::time::clock_gettime(rustix::time::ClockId::Monotonic);
    (now.tv_sec as u64).saturating_mul(1_000_000) + now.tv_nsec as u64 / 1_000
}

/// Where `sample` puts the track at `now_us`: moving at its rate while `playing`, frozen
/// otherwise, never before the start nor past `length_us`.
pub fn extrapolate(sample: &PositionSample, playing: bool, length_us: Option<i64>, now_us: u64) -> i64 {
    let position = if playing {
        let elapsed = now_us.saturating_sub(sample.sampled_mono_us) as f64;
        (sample.position_us as f64 + elapsed * sample.rate) as i64
    } else {
        sample.position_us
    };
    match length_us.filter(|length| *length > 0) {
        Some(length) => position.clamp(0, length),
        None => position.max(0),
    }
}

/// Whether a position read at `at_us` is more than [`DRIFT_US`] from what `sample` extrapolates
/// to then: only then is it worth a message.
pub fn drifted(sample: &PositionSample, playing: bool, length_us: Option<i64>, position_us: i64, at_us: u64) -> bool {
    let expected = extrapolate(sample, playing, length_us, at_us);
    position_us.saturating_sub(expected).saturating_abs() > DRIFT_US
}

// ---------------------------------------------------------------------------------------------
// Reading a player's properties
// ---------------------------------------------------------------------------------------------

/// What a player's two interfaces say, read together, and the position with the time it was read.
#[derive(Clone, Debug, PartialEq)]
pub struct Props {
    pub identity: String,
    pub desktop_entry: Option<AppId>,
    pub status: Playback,
    pub loop_status: Option<LoopStatus>,
    pub shuffle: Option<bool>,
    pub can: PlayerCaps,
    /// The track without its art, which is filled in when decoded.
    pub track: Track,
    pub art_url: Option<String>,
    pub sample: PositionSample,
}

impl Props {
    /// The properties of `root` (`org.mpris.MediaPlayer2`, empty when the player does not serve
    /// it) and `player` (`…Player`), with the position read at `at_us`. Values of the wrong type
    /// count as missing; strings are cut to what the protocol carries.
    pub fn read(root: &HashMap<String, OwnedValue>, player: &HashMap<String, OwnedValue>, at_us: u64) -> Props {
        let root_get = |key: &str| root.get(key).map(|value| &**value);
        let get = |key: &str| player.get(key).map(|value| &**value);
        let flag = |key: &str| get(key).and_then(as_bool).unwrap_or(false);
        let mut can = PlayerCaps::empty();
        for (key, cap) in [
            ("CanPlay", PlayerCaps::PLAY),
            ("CanPause", PlayerCaps::PAUSE),
            ("CanGoNext", PlayerCaps::NEXT),
            ("CanGoPrevious", PlayerCaps::PREVIOUS),
            ("CanSeek", PlayerCaps::SEEK),
        ] {
            if flag(key) {
                can |= cap;
            }
        }
        // The specification: without CanControl nothing else may be called either.
        if flag("CanControl") {
            can |= PlayerCaps::CONTROL;
        } else {
            can = PlayerCaps::empty();
        }
        if root_get("CanRaise").and_then(as_bool).unwrap_or(false) {
            can |= PlayerCaps::RAISE;
        }
        let status = match get("PlaybackStatus").and_then(as_str) {
            Some("Playing") => Playback::Playing,
            Some("Paused") => Playback::Paused,
            _ => Playback::Stopped,
        };
        let loop_status = get("LoopStatus").and_then(as_str).and_then(|status| match status {
            "None" => Some(LoopStatus::None),
            "Track" => Some(LoopStatus::Track),
            "Playlist" => Some(LoopStatus::Playlist),
            _ => None,
        });
        let rate = get("Rate")
            .and_then(as_f64)
            .filter(|rate| rate.is_finite() && *rate >= 0.0)
            .unwrap_or(1.0);
        let (track, art_url) = get("Metadata").map(metadata).unwrap_or_default();
        let desktop_entry = root_get("DesktopEntry").and_then(as_str).and_then(|entry| {
            let entry = entry.strip_suffix(".desktop").unwrap_or(entry);
            (!entry.is_empty() && entry.len() <= bounds::STRING).then(|| AppId(entry.to_owned()))
        });
        Props {
            identity: clip(root_get("Identity").and_then(as_str).unwrap_or("")),
            desktop_entry,
            status,
            loop_status,
            shuffle: get("Shuffle").and_then(as_bool),
            can,
            track,
            art_url,
            sample: PositionSample {
                position_us: get("Position").and_then(as_i64).unwrap_or(0).max(0),
                rate,
                sampled_mono_us: at_us,
            },
        }
    }
}

/// The track and art URL a `Metadata` dictionary describes.
fn metadata(value: &Value<'_>) -> (Track, Option<String>) {
    let mut track = Track::default();
    let mut art = None;
    let Some(dict) = unwrap_variant(value).and_then(|value| match value {
        Value::Dict(dict) => Some(dict),
        _ => None,
    }) else {
        return (track, art);
    };
    for (key, value) in dict.iter() {
        let Some(key) = as_str(key) else { continue };
        match key {
            "mpris:trackid" => {
                let id = as_str(value).unwrap_or("");
                // A cut id would name another track: none at all makes seeks relative instead.
                if id != NO_TRACK && id.len() <= bounds::STRING {
                    track.id = id.to_owned();
                }
            }
            "xesam:title" => track.title = clip(as_str(value).unwrap_or("")),
            "xesam:album" => track.album = clip(as_str(value).unwrap_or("")),
            "xesam:artist" => track.artists = strings(value),
            "mpris:length" => track.length_us = as_i64(value).filter(|length| *length > 0),
            "mpris:artUrl" => art = as_str(value).filter(|url| !url.is_empty()).map(str::to_owned),
            _ => {}
        }
    }
    (track, art)
}

/// `value` with its `Value` wrappers taken off.
fn unwrap_variant<'a>(value: &'a Value<'a>) -> Option<&'a Value<'a>> {
    match value {
        Value::Value(inner) => unwrap_variant(inner),
        value => Some(value),
    }
}

fn as_str<'a>(value: &'a Value<'_>) -> Option<&'a str> {
    match value {
        Value::Str(text) => Some(text.as_str()),
        Value::ObjectPath(path) => Some(path.as_str()),
        Value::Value(inner) => as_str(inner),
        _ => None,
    }
}

fn as_bool(value: &Value<'_>) -> Option<bool> {
    match value {
        Value::Bool(flag) => Some(*flag),
        Value::Value(inner) => as_bool(inner),
        _ => None,
    }
}

/// Any integer (players disagree on `mpris:length`'s type), or a finite float.
fn as_i64(value: &Value<'_>) -> Option<i64> {
    match value {
        Value::I64(v) => Some(*v),
        Value::U64(v) => i64::try_from(*v).ok(),
        Value::I32(v) => Some(i64::from(*v)),
        Value::U32(v) => Some(i64::from(*v)),
        Value::I16(v) => Some(i64::from(*v)),
        Value::U16(v) => Some(i64::from(*v)),
        Value::U8(v) => Some(i64::from(*v)),
        Value::F64(v) if v.is_finite() => Some(*v as i64),
        Value::Value(inner) => as_i64(inner),
        _ => None,
    }
}

fn as_f64(value: &Value<'_>) -> Option<f64> {
    match value {
        Value::F64(v) => Some(*v),
        Value::Value(inner) => as_f64(inner),
        other => as_i64(other).map(|v| v as f64),
    }
}

/// A list of strings, or one string as a list of one (some players send `xesam:artist` so), at
/// most [`bounds::ARTISTS`] of them.
fn strings(value: &Value<'_>) -> Vec<String> {
    match value {
        Value::Array(items) => items
            .iter()
            .filter_map(as_str)
            .filter(|item| !item.is_empty())
            .take(bounds::ARTISTS)
            .map(clip)
            .collect(),
        Value::Value(inner) => strings(inner),
        other => as_str(other)
            .filter(|item| !item.is_empty())
            .map(|item| vec![clip(item)])
            .unwrap_or_default(),
    }
}

/// `text` cut at a character boundary to what the protocol carries.
fn clip(text: &str) -> String {
    if text.len() <= bounds::STRING {
        return text.to_owned();
    }
    let mut end = bounds::STRING;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

// ---------------------------------------------------------------------------------------------
// The players' tasks
// ---------------------------------------------------------------------------------------------

/// What a player's task tells the service.
#[derive(Debug)]
enum Update {
    /// The player's properties, read afresh. `resample`: they were read because the playback,
    /// rate or track changed, so the position is sent whatever it is.
    State {
        id: PlayerId,
        generation: u32,
        props: Box<Props>,
        resample: bool,
        pids: Option<Vec<u32>>,
    },
    /// The player jumped (`Seeked`).
    Seeked {
        id: PlayerId,
        generation: u32,
        position_us: i64,
        at_us: u64,
    },
    /// The position read by a poll.
    Position {
        id: PlayerId,
        generation: u32,
        position_us: i64,
        at_us: u64,
    },
}

/// What the service asks of a player's task.
#[derive(Debug)]
enum Command {
    Call {
        cmd: MprisCmd,
        reply: Responder,
    },
    SetPosition {
        track: String,
        position_us: i64,
        /// Where the service thinks the player is, should the player not say.
        current_us: i64,
        reply: Responder,
    },
}

/// A player's task and the ways to reach it; the task ends when this is dropped.
struct Task {
    handle: JoinHandle<()>,
    commands: mpsc::UnboundedSender<Command>,
    poll: Arc<Notify>,
}

impl Drop for Task {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

/// The proxies a player's task calls through.
struct Proxies {
    player: MprisPlayerProxy<'static>,
    root: MprisRootProxy<'static>,
    props: PropertiesProxy<'static>,
}

impl Proxies {
    async fn new(bus: &zbus::Connection, owner: &str) -> zbus::Result<Proxies> {
        Ok(Proxies {
            player: MprisPlayerProxy::builder(bus)
                .destination(owner.to_owned())?
                .cache_properties(CacheProperties::No)
                .build()
                .await?,
            root: MprisRootProxy::builder(bus)
                .destination(owner.to_owned())?
                .cache_properties(CacheProperties::No)
                .build()
                .await?,
            props: PropertiesProxy::builder(bus)
                .destination(owner.to_owned())?
                .path(PATH)?
                .cache_properties(CacheProperties::No)
                .build()
                .await?,
        })
    }

    /// Both interfaces' properties. The root interface is optional; the player's is not.
    async fn read(&self) -> Result<Props, String> {
        let (root, player) = tokio::join!(
            patiently(
                self.props
                    .get_all(InterfaceName::from_static_str_unchecked(ROOT_INTERFACE))
            ),
            patiently(
                self.props
                    .get_all(InterfaceName::from_static_str_unchecked(PLAYER_INTERFACE))
            ),
        );
        let at = mono_us();
        let player = player?;
        Ok(Props::read(&root.unwrap_or_default(), &player, at))
    }

    /// The player's position now, and when it was read.
    async fn position(&self) -> Result<(i64, u64), String> {
        let value = patiently(
            self.props
                .get(InterfaceName::from_static_str_unchecked(PLAYER_INTERFACE), "Position"),
        )
        .await?;
        let at = mono_us();
        as_i64(&value)
            .map(|position| (position, at))
            .ok_or_else(|| "Position is not a number".to_owned())
    }

    async fn call(&self, cmd: MprisCmd) -> Result<Answer, Failure> {
        let player_iface = InterfaceName::from_static_str_unchecked(PLAYER_INTERFACE);
        let result = match cmd {
            MprisCmd::PlayPause => patiently(self.player.play_pause()).await,
            MprisCmd::Play => patiently(self.player.play()).await,
            MprisCmd::Pause => patiently(self.player.pause()).await,
            MprisCmd::Next => patiently(self.player.next()).await,
            MprisCmd::Previous => patiently(self.player.previous()).await,
            MprisCmd::Raise => patiently(self.root.raise()).await,
            MprisCmd::SetShuffle(on) => patiently(self.props.set(player_iface, "Shuffle", Value::from(on))).await,
            MprisCmd::SetLoop(status) => {
                let status = match status {
                    LoopStatus::None => "None",
                    LoopStatus::Track => "Track",
                    LoopStatus::Playlist => "Playlist",
                };
                patiently(self.props.set(player_iface, "LoopStatus", Value::from(status))).await
            }
        };
        result.map(|()| Answer::Ok).map_err(Failure::Failed)
    }

    /// `SetPosition(track, position)`, or a relative `Seek` when the track has no usable id.
    async fn set_position(&self, track: &str, position_us: i64, current_us: i64) -> Result<Answer, Failure> {
        let result = if track.is_empty() || track == NO_TRACK {
            let current = match self.position().await {
                Ok((current, _)) => current,
                Err(err) => {
                    tracing::debug!("mpris: no position to seek from ({err}); using the extrapolation");
                    current_us
                }
            };
            patiently(self.player.seek(position_us.saturating_sub(current))).await
        } else {
            let track = ObjectPath::try_from(track).map_err(|_| Failure::Invalid("not a track id".into()))?;
            patiently(self.player.set_position(&track, position_us)).await
        };
        result.map(|()| Answer::Ok).map_err(Failure::Failed)
    }
}

/// `call` within [`CALL_PATIENCE`], its error as text.
async fn patiently<T, E: std::fmt::Display>(call: impl Future<Output = Result<T, E>>) -> Result<T, String> {
    match tokio::time::timeout(CALL_PATIENCE, call).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(err)) => Err(err.to_string()),
        Err(_) => Err(format!("the player did not answer within {CALL_PATIENCE:?}")),
    }
}

/// The process owning `owner`, then its ancestors.
async fn pids(bus: &zbus::Connection, owner: &str) -> Vec<u32> {
    let pid = async {
        let proxy = DBusProxy::new(bus).await.ok()?;
        let name = BusName::try_from(owner).ok()?;
        patiently(proxy.get_connection_unix_process_id(name)).await.ok()
    };
    match pid.await {
        Some(pid) => with_ancestors(pid, parent_pid),
        None => Vec::new(),
    }
}

/// A process's parent, from `/proc/<pid>/stat` (the field after the command, which may itself
/// hold spaces and parentheses).
fn parent_pid(pid: u32) -> Option<u32> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (_, rest) = stat.rsplit_once(')')?;
    rest.split_whitespace().nth(1)?.parse().ok()
}

/// Follows one player (`owner`, the unique name behind its bus name) until the service drops its
/// [`Task`]: reads it, passes on its changes, polls it when asked and carries out commands.
async fn follow(
    bus: zbus::Connection,
    id: PlayerId,
    generation: u32,
    owner: String,
    updates: mpsc::UnboundedSender<Update>,
    mut commands: mpsc::UnboundedReceiver<Command>,
    poll: Arc<Notify>,
) {
    let setup = async {
        let proxies = Proxies::new(&bus, &owner).await?;
        // Subscribed before the first read, so no change falls between the two.
        let changes = proxies.props.receive_properties_changed().await?;
        let seeks = proxies.player.receive_seeked().await?;
        zbus::Result::Ok((proxies, changes, seeks))
    };
    let (proxies, mut changes, mut seeks) = match setup.await {
        Ok(setup) => setup,
        Err(err) => {
            tracing::debug!("mpris: cannot follow {owner}: {err}");
            // Commands still get their answer.
            while let Some(command) = commands.recv().await {
                answer(command, Err(Failure::Failed(format!("cannot reach the player: {err}"))));
            }
            return;
        }
    };
    let send_state = |props: Result<Props, String>, resample: bool, pids: Option<Vec<u32>>| match props {
        Ok(props) => {
            let _ = updates.send(Update::State {
                id,
                generation,
                props: Box::new(props),
                resample,
                pids,
            });
        }
        Err(err) => tracing::debug!("mpris: cannot read {owner}: {err}"),
    };
    let pids = pids(&bus, &owner).await;
    send_state(proxies.read().await, true, Some(pids));
    loop {
        tokio::select! {
            change = changes.next() => {
                let Some(change) = change else { return };
                let Ok(args) = change.args() else { continue };
                let resample = args.interface_name().as_str() == PLAYER_INTERFACE
                    && (!args.invalidated_properties().is_empty()
                        || ["PlaybackStatus", "Rate", "Metadata"]
                            .iter()
                            .any(|key| args.changed_properties().contains_key(key)));
                send_state(proxies.read().await, resample, None);
            }
            seek = seeks.next() => {
                let Some(seek) = seek else { return };
                let at_us = mono_us();
                if let Ok(args) = seek.args() {
                    let _ = updates.send(Update::Seeked { id, generation, position_us: args.position, at_us });
                }
            }
            () = poll.notified() => {
                match proxies.position().await {
                    Ok((position_us, at_us)) => {
                        let _ = updates.send(Update::Position { id, generation, position_us, at_us });
                    }
                    Err(err) => tracing::debug!("mpris: cannot read the position of {owner}: {err}"),
                }
            }
            command = commands.recv() => {
                let Some(command) = command else { return };
                match command {
                    Command::Call { cmd, reply } => reply.send(proxies.call(cmd).await),
                    Command::SetPosition { track, position_us, current_us, reply } => {
                        reply.send(proxies.set_position(&track, position_us, current_us).await);
                    }
                }
            }
        }
    }
}

fn answer(command: Command, result: Result<Answer, Failure>) {
    match command {
        Command::Call { reply, .. } | Command::SetPosition { reply, .. } => reply.send(result),
    }
}

// ---------------------------------------------------------------------------------------------
// Art
// ---------------------------------------------------------------------------------------------

/// Where a cover comes from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ArtSource {
    File(PathBuf),
    /// `https` (or, with a fixture URL set, `http`): fetched through curl.
    Web,
    Data,
}

/// What `url` names, or `None` for a scheme the helper does not read.
pub fn art_source(url: &str) -> Option<ArtSource> {
    let (scheme, rest) = url.split_once(':')?;
    match scheme.to_ascii_lowercase().as_str() {
        "file" => file_path(rest).map(ArtSource::File),
        "https" | "http" => Some(ArtSource::Web),
        "data" => Some(ArtSource::Data),
        _ => None,
    }
}

/// The absolute path of a `file:` URL's remainder (`//host/path`), percent-decoded. Only this
/// machine's files (`localhost` or no host).
fn file_path(rest: &str) -> Option<PathBuf> {
    let rest = rest.strip_prefix("//")?;
    let rest = rest.split(['?', '#']).next().unwrap_or("");
    let slash = rest.find('/')?;
    let (host, path) = rest.split_at(slash);
    if !(host.is_empty() || host.eq_ignore_ascii_case("localhost")) {
        return None;
    }
    let bytes = percent_decode(path.as_bytes())?;
    if bytes.contains(&0) {
        return None;
    }
    let path = PathBuf::from(OsString::from_vec(bytes));
    path.is_absolute().then_some(path)
}

/// `%XX` escapes decoded; `None` for a broken one.
fn percent_decode(text: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len());
    let mut i = 0;
    while i < text.len() {
        if text[i] == b'%' {
            let hex = text.get(i + 1..i + 3)?;
            let hex = std::str::from_utf8(hex).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(text[i]);
            i += 1;
        }
    }
    Some(out)
}

/// The bytes of a `data:` URL, base64 or percent-encoded, at most `cap`.
pub fn data_url(url: &str, cap: usize) -> Result<Vec<u8>, String> {
    let rest = url.get(5..).filter(|_| url[..5].eq_ignore_ascii_case("data:"));
    let (meta, body) = rest.and_then(|rest| rest.split_once(',')).ok_or("not a data: URL")?;
    // Nothing encodes a byte in more than three characters (`%XX`): anything longer is over the
    // cap without decoding it.
    if body.len() > cap.saturating_mul(3) {
        return Err("too large".into());
    }
    let bytes = if meta.to_ascii_lowercase().ends_with(";base64") {
        base64(body.as_bytes())?
    } else {
        percent_decode(body.as_bytes()).ok_or("a broken % escape")?
    };
    if bytes.len() > cap {
        return Err("too large".into());
    }
    Ok(bytes)
}

/// Standard base64 (RFC 4648 §4), white space and `%` escapes of it tolerated, padding optional.
fn base64(text: &[u8]) -> Result<Vec<u8>, String> {
    let text = percent_decode(text).ok_or("a broken % escape")?;
    let mut out = Vec::with_capacity(text.len() / 4 * 3);
    let mut acc: u32 = 0;
    let mut bits = 0;
    for &c in &text {
        let value = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' => break,
            b' ' | b'\t' | b'\r' | b'\n' => continue,
            _ => return Err("not base64".into()),
        };
        acc = (acc << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Ok(out)
}

/// A file's bytes, at most `cap`; `Ok(None)` when it does not exist. Only regular files: a FIFO
/// or a device named by a player is refused without being read (the open does not block).
pub fn read_capped(path: &Path, cap: usize) -> io::Result<Option<Vec<u8>>> {
    let file = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(path)
    {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a regular file"));
    }
    if meta.len() > cap as u64 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "too large"));
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.take(cap as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > cap {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "too large"));
    }
    Ok(Some(bytes))
}

/// The cache file of `url`: the hex SHA-256 of the URL.
pub fn cache_file(dir: &Path, url: &str) -> PathBuf {
    let digest = Sha256::digest(url.as_bytes());
    let name: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    dir.join(name)
}

/// A cached cover, marked used; `None` when there is none.
fn cached(path: &Path) -> Option<Vec<u8>> {
    let bytes = read_capped(path, ART_CAP).ok()??;
    if let Ok(file) = std::fs::OpenOptions::new().write(true).open(path) {
        let _ = file.set_modified(SystemTime::now());
    }
    Some(bytes)
}

/// Stores a fetched cover and drops the least recently used others over [`ART_CACHE_CAP`].
fn store(dir: &Path, path: &Path, bytes: &[u8], cap: u64) -> io::Result<()> {
    crate::persist::create_dir(dir)?;
    crate::persist::write_atomic(path, bytes)?;
    trim_cache(dir, cap, path);
    Ok(())
}

/// Removes the least recently used cache files (by modification time) until the directory holds at
/// most `cap` bytes; `keep` stays.
pub fn trim_cache(dir: &Path, cap: u64, keep: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let mut files: Vec<(SystemTime, u64, PathBuf)> = entries
        .flatten()
        .filter(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            name.len() == 64 && name.bytes().all(|b| b.is_ascii_hexdigit())
        })
        .filter_map(|entry| {
            let meta = entry.metadata().ok()?;
            meta.is_file().then(|| {
                (
                    meta.modified().unwrap_or(SystemTime::UNIX_EPOCH),
                    meta.len(),
                    entry.path(),
                )
            })
        })
        .collect();
    let mut total: u64 = files.iter().map(|(_, len, _)| len).sum();
    files.sort();
    for (_, len, path) in files {
        if total <= cap {
            break;
        }
        if path != keep && std::fs::remove_file(&path).is_ok() {
            total -= len;
        }
    }
}

/// What the art jobs share.
#[derive(Clone)]
struct ArtFetcher {
    images: Images,
    http: Http,
    /// `$XDG_CACHE_HOME/skarn/panel/art`.
    cache: PathBuf,
}

impl ArtFetcher {
    /// The cover at `url` decoded for a `side` px box, and its blurred copy, both sent to Skarn;
    /// `None` when there is no art to show (logged).
    async fn fetch(&self, url: Arc<str>, side: u32) -> Option<(ImageId, ImageId)> {
        let (bytes, origin_path) = match self.load(&url).await {
            Ok(Some(loaded)) => loaded,
            Ok(None) => return None,
            Err(err) => {
                tracing::debug!("mpris: no art from {}: {err}", shorten(&url));
                return None;
            }
        };
        let bytes = Arc::new(bytes);
        let decoded = self
            .images
            .run(move || {
                let sharp = decode_art(&bytes, side)?;
                let blurred = images::blurred_cover(&sharp);
                Ok((sharp, blurred))
            })
            .await;
        let (sharp, blurred) = match decoded {
            Ok(decoded) => decoded,
            Err(err) => {
                tracing::debug!("mpris: cannot decode the art from {}: {err}", shorten(&url));
                return None;
            }
        };
        // Pixels that left the helper's cache are decoded again from the file (a data: URL's are
        // not kept: Skarn asks again and gets `ImageGone`, and the next track change sends them).
        let origins = origin_path.map(|path| {
            let path = Arc::new(path);
            let again = path.clone();
            let sharp: Origin = Arc::new(move || reread(&path, side));
            let blurred: Origin = Arc::new(move || reread(&again, side).map(|sharp| images::blurred_cover(&sharp)));
            (sharp, blurred)
        });
        let (sharp_origin, blurred_origin) = match origins {
            Some((sharp, blurred)) => (Some(sharp), Some(blurred)),
            None => (None, None),
        };
        let sharp = self.images.send(ImageUse::Art, sharp, sharp_origin).await.ok()?;
        let blurred = self
            .images
            .send(ImageUse::ArtBlurred, blurred, blurred_origin)
            .await
            .ok()?;
        Some((sharp, blurred))
    }

    /// The encoded cover and the file it can be read from again. `Ok(None)`: nothing to show
    /// (a missing file, offline, a scheme not fetched), which is not worth a warning.
    async fn load(&self, url: &Arc<str>) -> Result<Option<(Vec<u8>, Option<PathBuf>)>, String> {
        match art_source(url) {
            None => Ok(None),
            Some(ArtSource::File(path)) => {
                let again = path.clone();
                let read = tokio::task::spawn_blocking(move || read_capped(&path, ART_CAP))
                    .await
                    .map_err(|err| err.to_string())?;
                match read {
                    Ok(Some(bytes)) => Ok(Some((bytes, Some(again)))),
                    Ok(None) => Ok(None),
                    Err(err) => Err(err.to_string()),
                }
            }
            Some(ArtSource::Data) => {
                let url = url.clone();
                let bytes = tokio::task::spawn_blocking(move || data_url(&url, ART_CAP))
                    .await
                    .map_err(|err| err.to_string())??;
                Ok(Some((bytes, None)))
            }
            Some(ArtSource::Web) => {
                let dir = self.cache.clone();
                let path = cache_file(&dir, url);
                let lookup = path.clone();
                if let Ok(Some(bytes)) = tokio::task::spawn_blocking(move || cached(&lookup)).await {
                    return Ok(Some((bytes, Some(path))));
                }
                let bytes = match self.http.get(url, ART_CAP).await {
                    Ok(bytes) => bytes,
                    Err(HttpError::Offline | HttpError::NotInstalled | HttpError::Refused(_)) => return Ok(None),
                    Err(err) => return Err(err.to_string()),
                };
                let stored = path.clone();
                let (bytes, result) = tokio::task::spawn_blocking(move || {
                    let result = store(&dir, &stored, &bytes, ART_CACHE_CAP);
                    (bytes, result)
                })
                .await
                .map_err(|err| err.to_string())?;
                match result {
                    Ok(()) => Ok(Some((bytes, Some(path)))),
                    Err(err) => {
                        tracing::debug!("mpris: cannot cache the art: {err}");
                        Ok(Some((bytes, None)))
                    }
                }
            }
        }
    }
}

fn decode_art(bytes: &[u8], side: u32) -> Result<Pixels, DecodeError> {
    images::decode_for(
        Input::Encoded(bytes),
        ImageUse::Art,
        Fit::square(side),
        &Limits::PICTURE,
    )
}

fn reread(path: &Path, side: u32) -> Result<Pixels, DecodeError> {
    match read_capped(path, ART_CAP) {
        Ok(Some(bytes)) => decode_art(&bytes, side),
        Ok(None) => Err(DecodeError::Failed("the file is gone".into())),
        Err(err) => Err(DecodeError::Failed(err.to_string())),
    }
}

/// A URL for the log: a `data:` URL's body is left out.
fn shorten(url: &str) -> &str {
    match url.find(',') {
        Some(comma) if url.len() > 5 && url[..5].eq_ignore_ascii_case("data:") => &url[..comma],
        _ => url,
    }
}

/// A finished art job.
#[derive(Debug)]
struct ArtDone {
    id: PlayerId,
    seq: u64,
    images: Option<(ImageId, ImageId)>,
}

// ---------------------------------------------------------------------------------------------
// The service
// ---------------------------------------------------------------------------------------------

/// The art a player shows, or is being decoded for it.
#[derive(Default)]
struct Art {
    url: Option<Arc<str>>,
    side: u32,
    /// The job whose result is wanted; results of older ones are dropped.
    seq: u64,
    images: Option<(ImageId, ImageId)>,
}

/// One player as the service follows it.
struct Entry {
    id: PlayerId,
    generation: u32,
    bus_name: String,
    owner: String,
    pids: Vec<u32>,
    /// `None` until the task first read the player.
    props: Option<Props>,
    sample: PositionSample,
    art: Art,
    /// What Skarn was last sent.
    published: Option<Player>,
    task: Task,
}

impl Entry {
    fn playing(&self) -> bool {
        self.props
            .as_ref()
            .is_some_and(|props| props.status == Playback::Playing)
    }

    fn length_us(&self) -> Option<i64> {
        self.props.as_ref().and_then(|props| props.track.length_us)
    }

    fn player(&self) -> Option<Player> {
        let props = self.props.as_ref()?;
        let mut track = props.track.clone();
        track.art = self.art.images.map(|(sharp, _)| sharp);
        track.art_blurred = self.art.images.map(|(_, blurred)| blurred);
        Some(Player {
            id: self.id,
            generation: self.generation,
            bus_name: clip(&self.bus_name),
            identity: props.identity.clone(),
            desktop_entry: props.desktop_entry.clone(),
            pids: self.pids.clone(),
            status: props.status,
            loop_status: props.loop_status,
            shuffle: props.shuffle,
            can: props.can,
            track,
            position: self.sample,
        })
    }
}

/// The service's state: the players, and what their tasks and art jobs report into.
struct Players {
    cx: ServiceCx,
    bus: zbus::Connection,
    entries: BTreeMap<PlayerId, Entry>,
    names: HashMap<String, PlayerId>,
    next_id: u64,
    updates: mpsc::UnboundedSender<Update>,
    art_done: mpsc::UnboundedSender<ArtDone>,
    fetcher: ArtFetcher,
    /// Whether the cap on players was logged.
    full_logged: bool,
}

impl Players {
    /// A name changed hands: `owner` is its new owner, `None` when it went away.
    fn name_changed(&mut self, name: &str, owner: Option<&str>) {
        if !name.starts_with(NAME_PREFIX) || name.len() == NAME_PREFIX.len() {
            return;
        }
        match (self.names.get(name).copied(), owner) {
            (None, None) => {}
            (Some(id), None) => {
                self.names.remove(name);
                if let Some(entry) = self.entries.remove(&id) {
                    tracing::debug!("mpris: {name} went away");
                    if entry.published.is_some() {
                        self.cx.publish.remove(ObjectRef::Player(id));
                    }
                }
            }
            (Some(id), Some(owner)) => {
                let entry = self.entries.get_mut(&id).expect("names and entries agree");
                if entry.owner != owner {
                    // The name passed straight to another program: the same player to the user,
                    // but requests meant for the old one must not reach the new one.
                    tracing::debug!("mpris: {name} moved to {owner}");
                    entry.generation = entry.generation.wrapping_add(1);
                    entry.owner = owner.to_owned();
                    entry.task = spawn_task(&self.bus, id, entry.generation, owner, &self.updates);
                }
            }
            (None, Some(owner)) => {
                if self.entries.len() >= bounds::PLAYERS {
                    if !self.full_logged {
                        tracing::warn!("mpris: more than {} players; ignoring {name}", bounds::PLAYERS);
                        self.full_logged = true;
                    }
                    return;
                }
                self.next_id += 1;
                let id = PlayerId(self.next_id);
                tracing::debug!("mpris: {name} ({owner}) appeared as {id:?}");
                self.names.insert(name.to_owned(), id);
                self.entries.insert(
                    id,
                    Entry {
                        id,
                        generation: 0,
                        bus_name: name.to_owned(),
                        owner: owner.to_owned(),
                        pids: Vec::new(),
                        props: None,
                        sample: PositionSample::default(),
                        art: Art::default(),
                        published: None,
                        task: spawn_task(&self.bus, id, 0, owner, &self.updates),
                    },
                );
            }
        }
    }

    fn update(&mut self, update: Update) {
        let (id, generation) = match &update {
            Update::State { id, generation, .. }
            | Update::Seeked { id, generation, .. }
            | Update::Position { id, generation, .. } => (*id, *generation),
        };
        let side = self.cx.sizes.borrow().art;
        let Some(entry) = self.entries.get_mut(&id).filter(|entry| entry.generation == generation) else {
            return;
        };
        match update {
            Update::State {
                props, resample, pids, ..
            } => {
                if let Some(pids) = pids {
                    entry.pids = pids;
                }
                let fresh = props.sample;
                let take = resample
                    || entry.props.is_none()
                    || drifted(
                        &entry.sample,
                        props.status == Playback::Playing,
                        props.track.length_us,
                        fresh.position_us,
                        fresh.sampled_mono_us,
                    );
                // A rate change is itself a resample (above): keeping the old sample whole keeps
                // Skarn's extrapolation where it was.
                if take {
                    entry.sample = fresh;
                }
                entry.props = Some(*props);
                Self::want_art(entry, side, &self.fetcher, &self.art_done);
            }
            Update::Seeked { position_us, at_us, .. } => {
                entry.sample = PositionSample {
                    position_us: position_us.max(0),
                    rate: entry.sample.rate,
                    sampled_mono_us: at_us,
                };
            }
            Update::Position { position_us, at_us, .. } => {
                if drifted(&entry.sample, entry.playing(), entry.length_us(), position_us, at_us) {
                    entry.sample = PositionSample {
                        position_us: position_us.max(0),
                        rate: entry.sample.rate,
                        sampled_mono_us: at_us,
                    };
                }
            }
        }
        Self::publish(&self.cx, entry);
    }

    /// Sends the player when it differs from what Skarn has.
    fn publish(cx: &ServiceCx, entry: &mut Entry) {
        let Some(player) = entry.player() else { return };
        if entry.published.as_ref() != Some(&player) {
            cx.publish.upsert(Object::Player(player.clone()));
            entry.published = Some(player);
        }
    }

    /// Starts decoding the entry's art when its URL or Skarn's size for it changed. A new URL
    /// takes the old art away at once.
    fn want_art(entry: &mut Entry, side: u32, fetcher: &ArtFetcher, done: &mpsc::UnboundedSender<ArtDone>) {
        let url = entry.props.as_ref().and_then(|props| props.art_url.as_deref());
        let same_url = entry.art.url.as_deref() == url;
        if same_url && entry.art.side == side {
            return;
        }
        entry.art.seq += 1;
        if !same_url {
            entry.art.images = None;
            entry.art.url = url.map(Arc::from);
        }
        entry.art.side = side;
        let Some(url) = entry.art.url.clone().filter(|_| side > 0) else {
            entry.art.images = None;
            return;
        };
        let (fetcher, done, id, seq) = (fetcher.clone(), done.clone(), entry.id, entry.art.seq);
        tokio::spawn(async move {
            let images = fetcher.fetch(url, side).await;
            let _ = done.send(ArtDone { id, seq, images });
        });
    }

    fn art_done(&mut self, done: ArtDone) {
        let Some(entry) = self.entries.get_mut(&done.id).filter(|entry| entry.art.seq == done.seq) else {
            return;
        };
        entry.art.images = done.images;
        Self::publish(&self.cx, entry);
    }

    /// Skarn's size for covers changed: every cover is decoded again.
    fn sizes_changed(&mut self) {
        let side = self.cx.sizes.borrow().art;
        for entry in self.entries.values_mut() {
            Self::want_art(entry, side, &self.fetcher, &self.art_done);
            Self::publish(&self.cx, entry);
        }
    }

    /// Passes a request to its player's task, or answers `Gone` when that player or generation
    /// no longer exists.
    fn request(&mut self, body: Req, reply: Responder) {
        let (player, generation) = match &body {
            Req::Mpris { player, generation, .. } | Req::MprisSetPosition { player, generation, .. } => {
                (*player, *generation)
            }
            _ => {
                reply.send(Err(Failure::Invalid("not an MPRIS request".into())));
                return;
            }
        };
        let Some(entry) = self.entries.get(&player).filter(|entry| entry.generation == generation) else {
            reply.send(Err(Failure::Gone));
            return;
        };
        let command = match body {
            Req::Mpris { cmd, .. } => Command::Call { cmd, reply },
            Req::MprisSetPosition { track, position_us, .. } => {
                let length = entry.length_us();
                let position_us = match length.filter(|length| *length > 0) {
                    Some(length) => position_us.clamp(0, length),
                    None => position_us.max(0),
                };
                Command::SetPosition {
                    track,
                    position_us,
                    current_us: extrapolate(&entry.sample, entry.playing(), length, mono_us()),
                    reply,
                }
            }
            _ => unreachable!("checked above"),
        };
        if let Err(unsent) = entry.task.commands.send(command) {
            answer(unsent.0, Err(Failure::Gone));
        }
    }

    /// Whether some player's position should be read once a second.
    fn wants_poll(&self, watch: WatchSet) -> bool {
        watch.contains(WatchSet::PLAYER_POSITIONS) && self.entries.values().any(Entry::playing)
    }

    fn poll(&self) {
        for entry in self.entries.values().filter(|entry| entry.playing()) {
            entry.task.poll.notify_one();
        }
    }
}

fn spawn_task(
    bus: &zbus::Connection,
    id: PlayerId,
    generation: u32,
    owner: &str,
    updates: &mpsc::UnboundedSender<Update>,
) -> Task {
    let (commands, receiver) = mpsc::unbounded_channel();
    let poll = Arc::new(Notify::new());
    let handle = tokio::spawn(follow(
        bus.clone(),
        id,
        generation,
        owner.to_owned(),
        updates.clone(),
        receiver,
        poll.clone(),
    ));
    Task { handle, commands, poll }
}

/// Answers every request `Unavailable` until the helper ends.
async fn unavailable(cx: &ServiceCx, reason: Unavailable, detail: String) {
    cx.status(ServiceState::Unavailable { reason, detail });
    cx.publish.snapshot(Domain::Players, []);
    while let Some(request) = cx.next_request().await {
        request.reply.send(Err(Failure::Unavailable(Service::Mpris)));
    }
}

/// The service's task.
async fn run(cx: ServiceCx) {
    let Some(bus) = cx.buses.session.clone() else {
        return unavailable(&cx, Unavailable::NoSessionBus, String::new()).await;
    };
    let setup = async {
        let dbus = DBusProxy::new(&bus).await?;
        // Subscribed before the list, so no player falls between the two.
        let changes = dbus.receive_name_owner_changed().await?;
        let names = dbus.list_names().await?;
        zbus::Result::Ok((dbus, changes, names))
    };
    let (dbus, mut changes, names) = match patiently(setup).await {
        Ok(setup) => setup,
        Err(err) => {
            tracing::warn!("mpris: cannot watch the session bus: {err}");
            return unavailable(&cx, Unavailable::Failed, err).await;
        }
    };
    let (updates, mut update_rx) = mpsc::unbounded_channel();
    let (art_done, mut art_rx) = mpsc::unbounded_channel();
    let mut players = Players {
        fetcher: ArtFetcher {
            images: cx.images.clone(),
            http: Http::new(&cx.seams),
            cache: cx.dirs.cache.join("art"),
        },
        cx: cx.clone(),
        bus,
        entries: BTreeMap::new(),
        names: HashMap::new(),
        next_id: 0,
        updates,
        art_done,
        full_logged: false,
    };
    cx.publish.snapshot(Domain::Players, []);
    for name in names {
        if !name.starts_with(NAME_PREFIX) {
            continue;
        }
        match patiently(dbus.get_name_owner(name.as_ref())).await {
            Ok(owner) => players.name_changed(&name, Some(owner.as_str())),
            Err(err) => tracing::debug!("mpris: {name} has no owner: {err}"),
        }
    }
    cx.status(ServiceState::Ready);

    let mut watch = cx.watch.clone();
    let mut sizes = cx.sizes.clone();
    let mut next_poll: Option<tokio::time::Instant> = None;
    loop {
        let polling = players.wants_poll(*watch.borrow());
        next_poll = match (polling, next_poll) {
            (false, _) => None,
            (true, Some(at)) => Some(at),
            (true, None) => Some(tokio::time::Instant::now() + POLL),
        };
        let poll_at = next_poll.unwrap_or_else(|| tokio::time::Instant::now() + Duration::from_secs(3600));
        tokio::select! {
            change = changes.next() => {
                let Some(change) = change else {
                    tracing::warn!("mpris: the session bus went away");
                    players.entries.clear();
                    return unavailable(&cx, Unavailable::NoSessionBus, "the bus went away".into()).await;
                };
                if let Ok(args) = change.args() {
                    let owner = args.new_owner().as_ref().map(|owner| owner.as_str());
                    players.name_changed(args.name().as_str(), owner);
                }
            }
            Some(update) = update_rx.recv() => players.update(update),
            Some(done) = art_rx.recv() => players.art_done(done),
            request = cx.next_request() => {
                let Some(request) = request else { return };
                players.request(request.body, request.reply);
            }
            changed = sizes.changed() => {
                if changed.is_err() {
                    return;
                }
                players.sizes_changed();
            }
            changed = watch.changed() => {
                if changed.is_err() {
                    return;
                }
            }
            () = tokio::time::sleep_until(poll_at), if next_poll.is_some() => {
                players.poll();
                next_poll = Some(tokio::time::Instant::now() + POLL);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::thread::JoinHandle as ThreadHandle;

    use image::ImageEncoder;
    use skarn_panel_proto::BUILD_ID;
    use skarn_panel_proto::Validate;
    use skarn_panel_proto::common::ImageDef;
    use skarn_panel_proto::panel::{ImageSizes, PanelHelperConfig, ReqId, SkarnHello, ToHelper, ToSkarn};
    use skarn_panel_proto::testing::{Peer, PeerError};
    use skarn_testkit::mpris::TRACK_ID;
    use skarn_testkit::{FakeMpris, MprisOptions, PrivateBus};

    use super::*;
    use crate::services::http::tests::{FixtureServer, curl, test_seams};
    use crate::{BusAddresses, Dirs, Environment, Exit, Seams, serve};

    /// How long the tests wait for the helper.
    const WAIT: Duration = Duration::from_secs(10);

    /// The size Skarn asks covers at in these tests.
    const ART_SIDE: u32 = 128;

    fn owned(value: impl Into<Value<'static>>) -> OwnedValue {
        OwnedValue::try_from(value.into()).unwrap()
    }

    fn map(pairs: Vec<(&str, OwnedValue)>) -> HashMap<String, OwnedValue> {
        pairs.into_iter().map(|(key, value)| (key.to_owned(), value)).collect()
    }

    fn sample(position_us: i64, rate: f64, sampled_mono_us: u64) -> PositionSample {
        PositionSample {
            position_us,
            rate,
            sampled_mono_us,
        }
    }

    fn png(width: u32, height: u32) -> Vec<u8> {
        let image = image::RgbaImage::from_pixel(width, height, image::Rgba([200, 40, 40, 255]));
        let mut out = Vec::new();
        image::codecs::png::PngEncoder::new(&mut out)
            .write_image(&image, width, height, image::ExtendedColorType::Rgba8)
            .unwrap();
        out
    }

    #[test]
    fn positions_extrapolate_while_playing_and_drift_is_measured_against_that() {
        let at = sample(10_000_000, 1.0, 1_000_000);
        // Two seconds later, playing: two seconds further; paused: where it was.
        assert_eq!(extrapolate(&at, true, None, 3_000_000), 12_000_000);
        assert_eq!(extrapolate(&at, false, None, 3_000_000), 10_000_000);
        // Half speed, clamped to the track, never before its start.
        assert_eq!(extrapolate(&sample(0, 0.5, 0), true, None, 4_000_000), 2_000_000);
        assert_eq!(extrapolate(&at, true, Some(11_000_000), 9_000_000), 11_000_000);
        assert_eq!(extrapolate(&sample(-5, 1.0, 0), false, None, 0), 0);
        // A clock read before the sample (never, but harmless) extrapolates nothing.
        assert_eq!(extrapolate(&at, true, None, 0), 10_000_000);

        // A player that keeps time: no drift, whatever the time.
        assert!(!drifted(&at, true, None, 12_000_000, 3_000_000));
        assert!(!drifted(&at, true, None, 12_000_000 + DRIFT_US, 3_000_000));
        assert!(drifted(&at, true, None, 12_000_000 + DRIFT_US + 1, 3_000_000));
        // A player whose position stands still while it says it plays drifts by a second a second.
        assert!(drifted(&at, true, None, 10_000_000, 2_000_000));
        // Paused: only a jump counts.
        assert!(!drifted(&at, false, None, 10_100_000, 60_000_000));
        assert!(drifted(&at, false, None, 9_000_000, 60_000_000));
    }

    #[test]
    fn properties_read_as_a_player() {
        let mut metadata = HashMap::new();
        metadata.insert(
            "mpris:trackid",
            Value::from(ObjectPath::from_static_str_unchecked("/t/1")),
        );
        metadata.insert("xesam:title", Value::from("Title"));
        metadata.insert("xesam:album", Value::from("Album"));
        metadata.insert("xesam:artist", Value::from("One Artist"));
        metadata.insert("mpris:length", Value::from(90_000_000u64));
        metadata.insert("mpris:artUrl", Value::from("file:///c.png"));
        let root = map(vec![
            ("Identity", owned("Player")),
            ("DesktopEntry", owned("org.example.Player.desktop")),
            ("CanRaise", owned(true)),
        ]);
        let player = map(vec![
            ("PlaybackStatus", owned("Playing")),
            ("LoopStatus", owned("Playlist")),
            ("Shuffle", owned(true)),
            ("Rate", owned(f64::NAN)),
            ("Position", owned(5_000_000i64)),
            ("CanControl", owned(true)),
            ("CanPlay", owned(true)),
            ("CanSeek", owned(true)),
            ("CanGoNext", owned(false)),
            ("Metadata", owned(Value::from(metadata))),
        ]);
        let props = Props::read(&root, &player, 42);
        assert_eq!(props.identity, "Player");
        assert_eq!(props.desktop_entry, Some(AppId("org.example.Player".into())));
        assert_eq!(props.status, Playback::Playing);
        assert_eq!(props.loop_status, Some(LoopStatus::Playlist));
        assert_eq!(props.shuffle, Some(true));
        assert_eq!(
            props.can,
            PlayerCaps::CONTROL | PlayerCaps::PLAY | PlayerCaps::SEEK | PlayerCaps::RAISE
        );
        assert_eq!(props.track.id, "/t/1");
        assert_eq!(props.track.title, "Title");
        assert_eq!(props.track.album, "Album");
        assert_eq!(props.track.artists, ["One Artist"], "a lone string is a list of one");
        assert_eq!(props.track.length_us, Some(90_000_000));
        assert_eq!(props.art_url.as_deref(), Some("file:///c.png"));
        assert_eq!(
            props.sample,
            sample(5_000_000, 1.0, 42),
            "a rate that is no number is 1"
        );

        // Without CanControl nothing may be called; NoTrack is no track id; missing values are
        // defaults, and an overlong string is cut on a character boundary.
        let mut metadata = HashMap::new();
        metadata.insert(
            "mpris:trackid",
            Value::from(ObjectPath::from_static_str_unchecked(NO_TRACK)),
        );
        let long = "é".repeat(bounds::STRING);
        metadata.insert("xesam:title", Value::from(long));
        let artists: Vec<String> = (0..40).map(|n| format!("a{n}")).collect();
        metadata.insert("xesam:artist", Value::from(artists));
        let player = map(vec![
            ("CanPlay", owned(true)),
            ("PlaybackStatus", owned("Buffering")),
            ("Metadata", owned(Value::from(metadata))),
        ]);
        let props = Props::read(&HashMap::new(), &player, 0);
        assert_eq!(props.can, PlayerCaps::empty());
        assert_eq!(props.status, Playback::Stopped);
        assert_eq!(props.track.id, "");
        assert_eq!(props.track.title.len(), bounds::STRING);
        assert_eq!(props.track.artists.len(), bounds::ARTISTS);
        assert_eq!(props.desktop_entry, None);
        assert_eq!(props.loop_status, None);
        assert_eq!(props.shuffle, None);
    }

    #[test]
    fn art_urls_are_read_by_their_scheme() {
        assert_eq!(
            art_source("file:///home/u/a%20b.png"),
            Some(ArtSource::File("/home/u/a b.png".into()))
        );
        assert_eq!(
            art_source("FILE://localhost/c.png#frag"),
            Some(ArtSource::File("/c.png".into()))
        );
        assert_eq!(art_source("file://elsewhere/c.png"), None, "only this machine's files");
        assert_eq!(art_source("file:///a%00b"), None);
        assert_eq!(art_source("file:///a%zz"), None);
        assert_eq!(art_source("file:relative"), None);
        assert_eq!(art_source("https://i.example.org/c.jpg"), Some(ArtSource::Web));
        assert_eq!(art_source("data:image/png;base64,AAAA"), Some(ArtSource::Data));
        assert_eq!(art_source("ftp://x/c.png"), None);
        assert_eq!(art_source("no scheme"), None);

        assert_eq!(data_url("data:image/png;base64,SGVs bG8=", 10), Ok(b"Hello".to_vec()));
        assert_eq!(
            data_url("data:;base64,SGVsbG8", 10),
            Ok(b"Hello".to_vec()),
            "padding optional"
        );
        assert_eq!(data_url("data:text/plain,a%20b", 10), Ok(b"a b".to_vec()));
        assert!(data_url("data:;base64,SGVsbG8=", 4).is_err(), "over the cap");
        assert!(data_url("data:;base64,SGV*", 10).is_err());
        assert!(data_url("data:no-comma", 10).is_err());
        assert!(data_url(&format!("data:,{}", "a".repeat(40)), 10).is_err());
        assert_eq!(shorten("data:image/png;base64,AAAA"), "data:image/png;base64");
        assert_eq!(shorten("https://x/a,b"), "https://x/a,b");
    }

    #[test]
    fn files_are_read_up_to_the_cap_and_only_when_regular() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("c.png");
        std::fs::write(&file, b"12345").unwrap();
        assert_eq!(read_capped(&file, 5).unwrap(), Some(b"12345".to_vec()));
        assert!(read_capped(&file, 4).is_err());
        assert_eq!(read_capped(&dir.path().join("none"), 5).unwrap(), None);
        assert!(read_capped(dir.path(), 5).is_err(), "a directory");
        // A FIFO would block a reader forever: refused without waiting for a writer.
        let fifo = dir.path().join("fifo");
        rustix::fs::mknodat(
            rustix::fs::CWD,
            &fifo,
            rustix::fs::FileType::Fifo,
            rustix::fs::Mode::from_raw_mode(0o600),
            0,
        )
        .unwrap();
        assert!(read_capped(&fifo, 5).is_err());
    }

    #[test]
    fn the_cache_drops_the_least_recently_used_covers() {
        let dir = tempfile::tempdir().unwrap();
        let now = SystemTime::now();
        let mut paths = Vec::new();
        for (n, age) in [(0u8, 30u64), (1, 20), (2, 10)] {
            let path = cache_file(dir.path(), &format!("https://x/{n}"));
            std::fs::write(&path, vec![n; 100]).unwrap();
            let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
            file.set_modified(now - Duration::from_secs(age)).unwrap();
            paths.push(path);
        }
        let other = dir.path().join("not-a-cover");
        std::fs::write(&other, vec![0; 1000]).unwrap();
        assert_eq!(paths[0].file_name().unwrap().len(), 64);

        // Reading a cover marks it used: the oldest is now the second.
        assert_eq!(cached(&paths[0]), Some(vec![0; 100]));
        trim_cache(dir.path(), 200, &paths[2]);
        assert!(paths[0].exists() && paths[2].exists());
        assert!(!paths[1].exists());
        assert!(other.exists(), "only covers are counted and removed");
        // The one just stored stays, even alone over the cap.
        trim_cache(dir.path(), 50, &paths[2]);
        assert!(!paths[0].exists() && paths[2].exists());
    }

    // -----------------------------------------------------------------------------------------
    // The service against fake players on a private session bus
    // -----------------------------------------------------------------------------------------

    fn config(dir: &Path) -> PanelHelperConfig {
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
            lock_on_sleep: false,
            lock_on_logind_request: false,
            network: None,
            bluetooth: None,
        }
    }

    fn dirs(root: &Path) -> Dirs {
        Dirs {
            state_root: root.join("state/skarn"),
            state: root.join("state/skarn/panel"),
            cache_root: root.join("cache/skarn"),
            cache: root.join("cache/skarn/panel"),
            thumbnails: root.join("cache/thumbnails"),
            qalculate: root.join("data/qalculate"),
        }
    }

    /// Runs the helper's core with the MPRIS service alone on a thread of its own.
    fn spawn(
        dir: &Path,
        session: Option<String>,
        seams: Seams,
        sizes: ImageSizes,
        watch: WatchSet,
    ) -> (Peer, ThreadHandle<Exit>) {
        let (mut peer, theirs) = Peer::pair().unwrap();
        peer.set_timeout(WAIT);
        let env = Environment {
            seams: seams.into(),
            dirs: dirs(dir).into(),
            // No system bus: nothing here may reach the machine's.
            buses: BusAddresses { session, system: None },
        };
        let hello = SkarnHello {
            build: BUILD_ID,
            skarn_pid: std::process::id(),
            config: config(dir),
            sizes,
            held_images: Vec::new(),
            locked: false,
            watch,
        };
        let thread = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(serve(theirs, hello, env, vec![spec()], std::future::pending()))
        });
        (peer, thread)
    }

    /// The helper on the private session bus at `address`. Keeps Skarn's replica of the players
    /// and the images it got.
    struct Helper {
        peer: Peer,
        thread: Option<ThreadHandle<Exit>>,
        dir: tempfile::TempDir,
        players: BTreeMap<PlayerId, Player>,
        images: HashMap<ImageId, ImageDef>,
        statuses: HashMap<Service, ServiceState>,
    }

    impl Helper {
        fn start(address: &str, seams: Seams, watch: WatchSet) -> Helper {
            let dir = tempfile::tempdir().unwrap();
            let sizes = ImageSizes {
                art: ART_SIDE,
                ..ImageSizes::default()
            };
            let (peer, thread) = spawn(dir.path(), Some(address.to_owned()), seams, sizes, watch);
            let mut helper = Helper {
                peer,
                thread: Some(thread),
                dir,
                players: BTreeMap::new(),
                images: HashMap::new(),
                statuses: HashMap::new(),
            };
            let ToSkarn::Hello(answer) = helper.peer.recv::<ToSkarn>().expect("the Hello").0 else {
                panic!("the Hello comes first");
            };
            assert!(answer.services.contains(&Service::Mpris));
            helper.until("Mpris: Ready", |helper, _| {
                (helper.statuses.get(&Service::Mpris) == Some(&ServiceState::Ready)).then_some(())
            });
            helper
        }

        /// Applies a message to the replica.
        fn note(&mut self, msg: &ToSkarn) {
            match msg {
                ToSkarn::Status { service, state } => {
                    self.statuses.insert(*service, state.clone());
                }
                ToSkarn::Snapshot {
                    domain: Domain::Players,
                } => self.players.clear(),
                ToSkarn::Upsert(Object::Player(player)) => {
                    player.validate().expect("a valid player");
                    self.players.insert(player.id, player.clone());
                }
                ToSkarn::Remove(ObjectRef::Player(id)) => {
                    self.players.remove(id);
                }
                ToSkarn::Image(def) => {
                    self.images.insert(def.id, def.clone());
                }
                _ => {}
            }
        }

        /// Reads until `want` picks something, and returns it.
        fn until<T>(&mut self, what: &str, mut want: impl FnMut(&Helper, &ToSkarn) -> Option<T>) -> T {
            loop {
                match self.peer.recv::<ToSkarn>() {
                    Ok((msg, _)) => {
                        self.note(&msg);
                        if let Some(found) = want(self, &msg) {
                            return found;
                        }
                    }
                    Err(err) => panic!("waiting for {what}: {err} (players: {:?})", self.players),
                }
            }
        }

        /// Reads until a player on `bus_name` passes `check`, and returns it.
        fn player(&mut self, bus_name: &str, what: &str, check: impl Fn(&Player) -> bool) -> Player {
            let find = |helper: &Helper| {
                helper
                    .players
                    .values()
                    .find(|player| player.bus_name == bus_name && check(player))
                    .cloned()
            };
            if let Some(found) = find(self) {
                return found;
            }
            self.until(what, |helper, _| find(helper))
        }

        /// Everything the helper sends within `span`.
        fn quiet(&mut self, span: Duration) -> Vec<ToSkarn> {
            let end = std::time::Instant::now() + span;
            let mut out = Vec::new();
            while std::time::Instant::now() < end {
                while let Some((msg, _)) = self.peer.try_recv::<ToSkarn>().unwrap() {
                    self.note(&msg);
                    out.push(msg);
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            out
        }

        fn send(&self, msg: ToHelper) {
            self.peer.send(&msg, Vec::new()).unwrap();
        }

        fn request(&mut self, req: u32, body: Req) -> Result<Answer, Failure> {
            self.send(ToHelper::Request { req: ReqId(req), body });
            self.until("the reply", |_, msg| match msg {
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

    fn fake(bus: &PrivateBus, name: &str, options: MprisOptions) -> FakeMpris {
        FakeMpris::start(
            bus.address(),
            MprisOptions {
                name: name.into(),
                ..options
            },
        )
    }

    fn upserts_of(messages: &[ToSkarn], bus_name: &str) -> Vec<Player> {
        messages
            .iter()
            .filter_map(|msg| match msg {
                ToSkarn::Upsert(Object::Player(player)) if player.bus_name == bus_name => Some(player.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn players_are_discovered_with_their_pids_and_removed_when_they_go() {
        let Ok(bus) = PrivateBus::session() else { return };
        let early = fake(&bus, "early", MprisOptions::default());
        let mut helper = Helper::start(bus.address(), Seams::default(), WatchSet::empty());
        let first = helper.player(early.bus_name(), "the player there before", |_| true);
        assert_eq!(first.identity, "Fixture Player");
        assert_eq!(first.desktop_entry, Some(AppId("fixture-app".into())));
        assert_eq!(first.status, Playback::Paused);
        assert_eq!(first.track.id, TRACK_ID);
        assert_eq!(first.track.title, "Fixture Track");
        assert_eq!(first.track.artists, ["Skarn Tests"]);
        assert_eq!(first.track.length_us, Some(180_000_000));
        assert_eq!(first.track.art, None);
        assert!(
            first
                .can
                .contains(PlayerCaps::CONTROL | PlayerCaps::SEEK | PlayerCaps::RAISE)
        );
        // The fake is served from this process: its pid, then this process's parents.
        assert_eq!(first.pids[0], std::process::id());
        let parent = rustix::process::getppid().map(|pid| pid.as_raw_nonzero().get() as u32);
        match parent {
            Some(parent) if parent > 1 => assert_eq!(first.pids.get(1), Some(&parent)),
            _ => assert_eq!(first.pids.len(), 1),
        }
        assert!(first.pids.len() <= bounds::PIDS);

        let late = fake(&bus, "late", MprisOptions::default());
        let second = helper.player(late.bus_name(), "the player that came later", |_| true);
        assert_ne!(second.id, first.id);

        let gone = second.id;
        drop(late);
        helper.until("the player's removal", |_, msg| {
            matches!(msg, ToSkarn::Remove(ObjectRef::Player(id)) if *id == gone).then_some(())
        });
        assert!(helper.players.contains_key(&first.id));
        drop(early);
        helper.until("the other player's removal", |helper, _| {
            helper.players.is_empty().then_some(())
        });
        helper.finish();
    }

    #[test]
    fn controls_reach_the_player_and_old_generations_are_gone() {
        let Ok(bus) = PrivateBus::session() else { return };
        let player = fake(&bus, "controls", MprisOptions::default());
        let mut helper = Helper::start(bus.address(), Seams::default(), WatchSet::empty());
        let known = helper.player(player.bus_name(), "the player", |_| true);
        let call = |cmd| Req::Mpris {
            player: known.id,
            generation: known.generation,
            cmd,
        };
        assert_eq!(helper.request(1, call(MprisCmd::PlayPause)), Ok(Answer::Ok));
        player.wait_call("PlayPause");
        helper.player(player.bus_name(), "Playing", |p| p.status == Playback::Playing);
        assert_eq!(helper.request(2, call(MprisCmd::Next)), Ok(Answer::Ok));
        assert_eq!(helper.request(3, call(MprisCmd::Raise)), Ok(Answer::Ok));
        assert_eq!(helper.request(4, call(MprisCmd::Pause)), Ok(Answer::Ok));
        assert_eq!(player.calls(), ["PlayPause", "Next", "Raise", "Pause"]);
        // The fake's Shuffle cannot be set: the player's refusal is the answer.
        assert!(matches!(
            helper.request(5, call(MprisCmd::SetShuffle(true))),
            Err(Failure::Failed(_))
        ));

        let stale = Req::Mpris {
            player: known.id,
            generation: known.generation + 1,
            cmd: MprisCmd::Play,
        };
        assert_eq!(helper.request(6, stale), Err(Failure::Gone));
        let unknown = Req::MprisSetPosition {
            player: PlayerId(999),
            generation: 0,
            track: String::new(),
            position_us: 0,
        };
        assert_eq!(helper.request(7, unknown), Err(Failure::Gone));
        assert!(!player.calls().iter().any(|call| call == "Play"));
        helper.finish();
    }

    #[test]
    fn seeks_use_set_position_with_a_track_id_and_a_relative_seek_without() {
        let Ok(bus) = PrivateBus::session() else { return };
        let player = fake(
            &bus,
            "seek",
            MprisOptions {
                position_us: 1_000_000,
                ..MprisOptions::default()
            },
        );
        let mut helper = Helper::start(bus.address(), Seams::default(), WatchSet::empty());
        let known = helper.player(player.bus_name(), "the player", |_| true);
        assert_eq!(known.position.position_us, 1_000_000);
        let seek = |track: &str, position_us| Req::MprisSetPosition {
            player: known.id,
            generation: known.generation,
            track: track.to_owned(),
            position_us,
        };

        assert_eq!(helper.request(1, seek(TRACK_ID, 5_000_000)), Ok(Answer::Ok));
        assert_eq!(
            player.wait_call("SetPosition"),
            format!("SetPosition {TRACK_ID} 5000000")
        );
        // The player's `Seeked` is the new sample.
        helper.player(player.bus_name(), "the sample after Seeked", |p| {
            p.position.position_us == 5_000_000
        });

        // No track id: relative to where the player says it is.
        assert_eq!(helper.request(2, seek("", 8_000_000)), Ok(Answer::Ok));
        assert_eq!(player.wait_call("Seek "), "Seek 3000000");
        helper.player(player.bus_name(), "the sample after Seek", |p| {
            p.position.position_us == 8_000_000
        });
        assert_eq!(helper.request(3, seek(NO_TRACK, 2_000_000)), Ok(Answer::Ok));
        helper.player(player.bus_name(), "the sample after the NoTrack seek", |p| {
            p.position.position_us == 2_000_000
        });
        // Past the end: clamped to the track's length.
        assert_eq!(helper.request(4, seek(TRACK_ID, 999_000_000)), Ok(Answer::Ok));
        helper.player(player.bus_name(), "the sample at the end", |p| {
            p.position.position_us == 180_000_000
        });
        assert_eq!(
            player.calls(),
            [
                format!("SetPosition {TRACK_ID} 5000000"),
                "Seek 3000000".to_owned(),
                "Seek -6000000".to_owned(),
                format!("SetPosition {TRACK_ID} 180000000"),
            ]
        );
        assert!(matches!(
            helper.request(5, seek("not a path", 0)),
            Err(Failure::Invalid(_))
        ));
        helper.finish();
    }

    /// A player that keeps time: its `Position` moves with the clock while it plays, as a real
    /// player's does (the testkit's fake stands still).
    struct Clock {
        start: std::time::Instant,
    }

    #[zbus::interface(name = "org.mpris.MediaPlayer2.Player")]
    impl Clock {
        #[zbus(property)]
        fn playback_status(&self) -> String {
            "Playing".into()
        }

        #[zbus(property(emits_changed_signal = "false"))]
        fn position(&self) -> i64 {
            self.start.elapsed().as_micros() as i64
        }

        #[zbus(property)]
        fn rate(&self) -> f64 {
            1.0
        }

        #[zbus(property)]
        fn can_control(&self) -> bool {
            true
        }

        #[zbus(property)]
        fn metadata(&self) -> HashMap<String, OwnedValue> {
            let mut map = HashMap::new();
            map.insert("mpris:length".to_owned(), owned(600_000_000i64));
            map.insert("xesam:title".to_owned(), owned("Clock"));
            map
        }
    }

    /// [`Clock`] on its own connection and runtime.
    struct ClockPlayer {
        _connection: zbus::Connection,
        _runtime: tokio::runtime::Runtime,
    }

    const CLOCK_NAME: &str = "org.mpris.MediaPlayer2.clock";

    impl ClockPlayer {
        fn start(address: &str) -> ClockPlayer {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .enable_all()
                .build()
                .unwrap();
            let connection = runtime.block_on(async {
                let clock = Clock {
                    start: std::time::Instant::now(),
                };
                zbus::connection::Builder::address(address)
                    .unwrap()
                    .name(CLOCK_NAME)
                    .unwrap()
                    .serve_at(PATH, clock)
                    .unwrap()
                    .build()
                    .await
                    .unwrap()
            });
            ClockPlayer {
                _connection: connection,
                _runtime: runtime,
            }
        }
    }

    #[test]
    fn positions_are_polled_only_while_watched_and_sent_only_when_they_drift() {
        let Ok(bus) = PrivateBus::session() else { return };
        // Says it plays, but its position stands still: every poll finds it a second off.
        let stuck = fake(
            &bus,
            "stuck",
            MprisOptions {
                playing: true,
                ..MprisOptions::default()
            },
        );
        let clock = ClockPlayer::start(bus.address());
        let mut helper = Helper::start(bus.address(), Seams::default(), WatchSet::empty());
        let first = helper.player(stuck.bus_name(), "the stuck player", |p| p.status == Playback::Playing);
        helper.player(CLOCK_NAME, "the clock", |p| p.status == Playback::Playing);

        // Nobody watches positions: no polls, no samples.
        let quiet = helper.quiet(Duration::from_millis(1600));
        assert!(upserts_of(&quiet, stuck.bus_name()).is_empty(), "{quiet:?}");
        assert!(upserts_of(&quiet, CLOCK_NAME).is_empty(), "{quiet:?}");

        // Watched: the stuck player drifts and is sampled again; the clock never is.
        helper.send(ToHelper::Watch(WatchSet::PLAYER_POSITIONS));
        let watched = helper.quiet(Duration::from_millis(2600));
        let resampled = upserts_of(&watched, stuck.bus_name());
        assert!(!resampled.is_empty(), "no new sample of a drifting player: {watched:?}");
        for player in &resampled {
            assert_eq!(player.position.position_us, 0);
            assert!(player.position.sampled_mono_us > first.position.sampled_mono_us);
            assert_eq!(player.track, first.track, "only the sample changed");
        }
        assert!(resampled.len() <= 3, "more samples than polls: {resampled:?}");
        assert!(
            upserts_of(&watched, CLOCK_NAME).is_empty(),
            "a player that keeps time costs no traffic: {watched:?}"
        );

        // A player that stops playing is no longer polled.
        stuck.set_playing(false);
        helper.player(stuck.bus_name(), "Paused", |p| p.status == Playback::Paused);
        let paused = helper.quiet(Duration::from_millis(1600));
        assert!(upserts_of(&paused, stuck.bus_name()).is_empty(), "{paused:?}");
        drop(clock);
        helper.finish();
    }

    #[test]
    fn art_from_files_is_decoded_with_its_blurred_copy() {
        let Ok(bus) = PrivateBus::session() else { return };
        let files = tempfile::tempdir().unwrap();
        let cover = files.path().join("cover art.png");
        std::fs::write(&cover, png(256, 128)).unwrap();
        let url = format!("file://{}", cover.display()).replace(' ', "%20");
        let player = fake(
            &bus,
            "art",
            MprisOptions {
                art_url: Some(url.clone()),
                ..MprisOptions::default()
            },
        );
        let mut helper = Helper::start(bus.address(), Seams::default(), WatchSet::empty());
        let shown = helper.player(player.bus_name(), "the art", |p| p.track.art.is_some());
        let sharp = helper.images[&shown.track.art.unwrap()].clone();
        assert_eq!(sharp.usage, ImageUse::Art);
        assert_eq!(
            (sharp.width, sharp.height),
            (ART_SIDE, ART_SIDE / 2),
            "within Skarn's box"
        );
        let blurred = helper.images[&shown.track.art_blurred.expect("the blurred copy")].clone();
        assert_eq!(blurred.usage, ImageUse::ArtBlurred);
        assert_eq!((blurred.width, blurred.height), (64, 32));

        // A new track whose cover is missing: the old art goes at once and none comes.
        let missing = files.path().join("missing.png");
        player.set_track("Next", Some(&format!("file://{}", missing.display())));
        helper.player(player.bus_name(), "the next track", |p| {
            p.track.title == "Next" && p.track.art.is_none()
        });
        let quiet = helper.quiet(Duration::from_millis(500));
        assert!(
            upserts_of(&quiet, player.bus_name())
                .iter()
                .all(|p| p.track.art.is_none()),
            "{quiet:?}"
        );

        // Skarn asks for larger covers: the cover shown is decoded again.
        player.set_track("Back", Some(&url));
        helper.player(player.bus_name(), "the art back", |p| {
            p.track.title == "Back" && p.track.art == shown.track.art
        });
        helper.send(ToHelper::Sizes(ImageSizes {
            art: 200,
            ..ImageSizes::default()
        }));
        let larger = helper.player(player.bus_name(), "the larger art", |p| {
            p.track.art.is_some() && p.track.art != shown.track.art
        });
        assert_eq!(helper.images[&larger.track.art.unwrap()].width, 200);
        helper.finish();
    }

    #[test]
    fn art_over_the_web_is_fetched_once_and_cached() {
        if curl().is_none() {
            return;
        }
        let Ok(bus) = PrivateBus::session() else { return };
        let server = FixtureServer::start(200, png(64, 64));
        let url = server.url("/cover.png");
        let one = fake(
            &bus,
            "web1",
            MprisOptions {
                art_url: Some(url.clone()),
                ..MprisOptions::default()
            },
        );
        // A fixture URL is set (01's SKARN_PANEL_TEST_URLS): `http://127.0.0.1` stands for https.
        let mut helper = Helper::start(bus.address(), test_seams(), WatchSet::empty());
        let first = helper.player(one.bus_name(), "the fetched art", |p| p.track.art.is_some());
        assert_eq!(server.hits(), 1);
        let cached = cache_file(&helper.dir.path().join("cache/skarn/panel/art"), &url);
        assert_eq!(std::fs::read(&cached).unwrap(), png(64, 64));

        // Another player with the same cover: from the cache, the same pixels.
        let two = fake(
            &bus,
            "web2",
            MprisOptions {
                art_url: Some(url.clone()),
                ..MprisOptions::default()
            },
        );
        let second = helper.player(two.bus_name(), "the cached art", |p| p.track.art.is_some());
        assert_eq!(second.track.art, first.track.art);
        assert_eq!(server.hits(), 1, "fetched again despite the cache");
        helper.finish();

        // Without a fixture URL, `http` is refused; offline, nothing is fetched at all.
        for seams in [
            Seams::default(),
            Seams {
                offline: true,
                ..test_seams()
            },
        ] {
            let mut helper = Helper::start(bus.address(), seams, WatchSet::empty());
            helper.player(one.bus_name(), "the player without its art", |p| p.track.art.is_none());
            helper.quiet(Duration::from_millis(500));
            let art = helper
                .players
                .values()
                .find(|p| p.bus_name == one.bus_name())
                .unwrap()
                .track
                .art;
            assert_eq!(art, None);
            helper.finish();
        }
        assert_eq!(server.hits(), 1);
    }

    #[test]
    fn without_a_session_bus_the_service_is_unavailable() {
        let dir = tempfile::tempdir().unwrap();
        let (mut peer, thread) = spawn(
            dir.path(),
            None,
            Seams::default(),
            ImageSizes::default(),
            WatchSet::empty(),
        );
        let mut seen = HashSet::new();
        while seen.len() < 2 {
            let (msg, _) = peer.recv::<ToSkarn>().unwrap();
            if let ToSkarn::Status {
                service: Service::Mpris,
                state,
            } = &msg
            {
                assert!(
                    matches!(
                        state,
                        ServiceState::Unavailable {
                            reason: Unavailable::NoSessionBus,
                            ..
                        }
                    ),
                    "{state:?}"
                );
                seen.insert("status");
            }
            if matches!(
                msg,
                ToSkarn::Snapshot {
                    domain: Domain::Players
                }
            ) {
                seen.insert("snapshot");
            }
        }
        let request = ToHelper::Request {
            req: ReqId(1),
            body: Req::Mpris {
                player: PlayerId(1),
                generation: 0,
                cmd: MprisCmd::Play,
            },
        };
        peer.send(&request, Vec::new()).unwrap();
        loop {
            if let (ToSkarn::Reply { result, .. }, _) = peer.recv::<ToSkarn>().unwrap() {
                assert_eq!(result, Err(Failure::Unavailable(Service::Mpris)));
                break;
            }
        }
        peer.send(&ToHelper::Shutdown, Vec::new()).unwrap();
        assert_eq!(thread.join().unwrap(), Exit::Normal);
    }
}
