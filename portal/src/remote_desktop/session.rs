//! A RemoteDesktop session: what SelectDevices and SelectSources chose, and what Start started.
//!
//! ```text
//! (none) ──CreateSession──▶ Selecting ──Start──▶ Starting
//!                             ▲     │               │
//!       SelectDevices and     └─────┘               ├── allowed, streams run ──▶ Started
//!       ScreenCast.SelectSources,                   │                              │ Skarn ends it, or
//!       once each, in any order                     ▼ refused, cancelled, failed   ▼ its last stream ends
//!                                                 Failed                         closed by the portal
//! ```
//!
//! Each method is answered only in its state; in any other it fails with response 2, which the
//! frontend never sees since it keeps the same order itself. A failed or cancelled Start leaves
//! the session `Failed` until the frontend closes it, which it does after any response but 0.
//! However the session ends, its remote control and its streams are stopped
//! ([`SessionState::close`]).
//!
//! A started session knows the devices the user allowed, so that input of another device goes
//! no further, and its streams by their PipeWire node, which is how the application names the
//! one a position is in.

use crate::dbus::options::{self, Options};
use crate::dbus::session::SessionState;
use crate::media::api::{
    CastId, DeviceTypes, MediaCommand, MediaHandle, PersistedSource, SessionKey, SourceRef, StreamInfo,
};
use crate::screencast::session::SelectOpts;

/// What SelectDevices chose.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeviceOpts {
    /// What the application asks to control, of what the compositor offers; empty when it
    /// offers nothing.
    pub types: DeviceTypes,
    /// Whether the application asked for the choice to be remembered, which it never is: the
    /// Start results say so.
    pub persist: bool,
}

impl DeviceOpts {
    /// Reads SelectDevices' `options` leniently: every device the compositor offers
    /// (`available`) when the application names none, as the interface has it.
    pub fn parse(options: &Options, available: DeviceTypes) -> DeviceOpts {
        let types = match options::get::<u32>(options, "types") {
            Some(asked) => {
                let asked = DeviceTypes::from_bits_truncate(asked);
                if !available.contains(asked) {
                    tracing::warn!("leaving out the devices the portal does not offer ({:?})", asked - available);
                }
                asked & available
            }
            None => available,
        };
        if options.contains_key("restore_data") {
            tracing::debug!("ignoring restore data: remote control is asked for every time");
        }
        DeviceOpts {
            types,
            persist: options::get::<u32>(options, "persist_mode").is_some_and(|mode| mode != 0),
        }
    }
}

/// What a session's Start is to start.
#[derive(Debug, Default, PartialEq)]
pub struct Selection {
    /// What SelectDevices chose; none when it was not called.
    pub devices: Option<DeviceOpts>,
    /// What ScreenCast's SelectSources chose for the session; none shares nothing.
    pub sources: Option<SelectOpts>,
}

impl Selection {
    /// The devices to ask the user for.
    pub fn device_types(&self) -> DeviceTypes {
        self.devices.map_or(DeviceTypes::empty(), |devices| devices.types)
    }
}

/// One stream of a started session.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Stream {
    cast: CastId,
    /// The PipeWire node, which names the stream in the application's calls.
    node_id: u32,
    /// What it shows, which positions in it are inside of.
    target: SourceRef,
}

impl Stream {
    fn of(stream: &StreamInfo) -> Stream {
        let target = match &stream.persisted {
            PersistedSource::Output { connector, .. } => SourceRef::Output {
                name: connector.clone(),
            },
            PersistedSource::Window { identifier, .. } => SourceRef::Toplevel {
                identifier: identifier.clone(),
            },
            PersistedSource::AllOutputs => SourceRef::AllOutputs,
        };
        Stream {
            cast: stream.cast,
            node_id: stream.node_id,
            target,
        }
    }
}

/// Where a session stands.
#[derive(Debug)]
enum State {
    Selecting(Selection),
    /// Start runs.
    Starting,
    /// The user allowed `devices`, and `streams` run.
    Started {
        devices: DeviceTypes,
        streams: Vec<Stream>,
        /// Whether the session started with streams: it ends with its last one then.
        shared: bool,
    },
    /// Start failed or was cancelled: only Close is left.
    Failed,
}

/// What the D-Bus side keeps of a RemoteDesktop session.
#[derive(Debug)]
pub struct RemoteDesktopSession {
    media: MediaHandle,
    state: State,
    /// Casts that ended while Start was still to record them: the media thread answers Start
    /// before it reports the end of a cast, but the answer and the event travel apart.
    ended: Vec<CastId>,
}

impl RemoteDesktopSession {
    /// A new session, whose remote control and streams `media` runs.
    pub fn new(media: MediaHandle) -> Self {
        RemoteDesktopSession {
            media,
            state: State::Selecting(Selection::default()),
            ended: Vec::new(),
        }
    }

    /// Records what SelectDevices chose. Fails, saying why, a second time and once Start began.
    pub fn select_devices(&mut self, opts: DeviceOpts) -> Result<(), &'static str> {
        match &mut self.state {
            State::Selecting(Selection { devices: Some(_), .. }) => Err("a second time"),
            State::Selecting(selection) => {
                selection.devices = Some(opts);
                Ok(())
            }
            _ => Err("after Start"),
        }
    }

    /// Records what ScreenCast's SelectSources chose for the session. Fails, saying why, a
    /// second time and once Start began.
    pub fn select_sources(&mut self, opts: SelectOpts) -> Result<(), &'static str> {
        match &mut self.state {
            State::Selecting(Selection { sources: Some(_), .. }) => Err("a second time"),
            State::Selecting(selection) => {
                selection.sources = Some(opts);
                Ok(())
            }
            _ => Err("after Start"),
        }
    }

    /// Start begins: takes what was chosen. Fails, saying why, in any state but Selecting.
    pub fn begin_start(&mut self) -> Result<Selection, &'static str> {
        match std::mem::replace(&mut self.state, State::Starting) {
            State::Selecting(selection) => Ok(selection),
            state => {
                let why = match state {
                    State::Starting => "while another Start runs",
                    State::Started { .. } => "after the session started",
                    _ => "after a failed Start",
                };
                self.state = state;
                Err(why)
            }
        }
    }

    /// Start got `devices` allowed and started `streams`. Returns the casts that still live;
    /// `None` when there were streams and every one ended meanwhile, so that the Start failed
    /// after all.
    pub fn started(&mut self, devices: DeviceTypes, streams: &[StreamInfo]) -> Option<Vec<CastId>> {
        let live: Vec<Stream> = streams
            .iter()
            .filter(|stream| !self.ended.contains(&stream.cast))
            .map(Stream::of)
            .collect();
        self.ended.clear();
        if live.is_empty() && !streams.is_empty() {
            self.state = State::Failed;
            return None;
        }
        let casts = live.iter().map(|stream| stream.cast).collect();
        self.state = State::Started {
            devices,
            shared: !live.is_empty(),
            streams: live,
        };
        Some(casts)
    }

    /// Start failed or was cancelled.
    pub fn start_failed(&mut self) {
        self.state = State::Failed;
        self.ended.clear();
    }

    /// Whether the session started.
    pub fn is_started(&self) -> bool {
        matches!(self.state, State::Started { .. })
    }

    /// The devices the session controls: those the user allowed, once it started.
    pub fn devices(&self) -> DeviceTypes {
        match &self.state {
            State::Started { devices, .. } => *devices,
            _ => DeviceTypes::empty(),
        }
    }

    /// Whether the session may send input of `device`: it started, and the user allowed it.
    pub fn allows(&self, device: DeviceTypes) -> bool {
        !device.is_empty() && self.devices().contains(device)
    }

    /// What the stream of PipeWire node `node_id` shows, while it runs.
    pub fn target(&self, node_id: u32) -> Option<SourceRef> {
        let State::Started { streams, .. } = &self.state else {
            return None;
        };
        streams
            .iter()
            .find(|stream| stream.node_id == node_id)
            .map(|stream| stream.target.clone())
    }

    /// Cast `cast` ended. Returns whether it was the last of a session that shared its screen,
    /// so that the session ends: an application that sees nothing any more controls nothing.
    pub fn cast_ended(&mut self, cast: CastId) -> bool {
        match &mut self.state {
            State::Started { streams, shared, .. } => {
                streams.retain(|stream| stream.cast != cast);
                *shared && streams.is_empty()
            }
            State::Starting => {
                self.ended.push(cast);
                false
            }
            _ => false,
        }
    }
}

impl SessionState for RemoteDesktopSession {
    /// Ends the session's remote control and stops its streams, and a Start of it still
    /// waiting for either.
    fn close(self: Box<Self>, key: &SessionKey) {
        // The media thread is gone when it ended the session.
        let _ = self.media.send(MediaCommand::RemoteStop { session: key.clone() });
        let _ = self.media.send(MediaCommand::StopCasts { session: key.clone() });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::api::{Capabilities, CursorModes, SourceTypes};
    use zbus::zvariant::{OwnedValue, Value};

    fn vardict(entries: Vec<(&str, Value<'static>)>) -> Options {
        entries
            .into_iter()
            .map(|(key, value)| (key.to_owned(), OwnedValue::try_from(value).unwrap()))
            .collect()
    }

    fn session() -> RemoteDesktopSession {
        let (media, _events, _end) = crate::media::api::channels();
        RemoteDesktopSession::new(media)
    }

    fn devices(types: DeviceTypes) -> DeviceOpts {
        DeviceOpts { types, persist: false }
    }

    fn sources() -> SelectOpts {
        let capabilities = Capabilities {
            source_types: SourceTypes::MONITOR | SourceTypes::WINDOW,
            cursor_modes: CursorModes::HIDDEN | CursorModes::EMBEDDED,
            ..Capabilities::default()
        };
        SelectOpts::parse(&Options::new(), &capabilities)
    }

    fn stream(cast: CastId, node_id: u32, persisted: PersistedSource) -> StreamInfo {
        StreamInfo {
            cast,
            node_id,
            serial: None,
            source_type: SourceTypes::MONITOR,
            position: Some((0, 0)),
            size: (1920, 1080),
            mapping_id: String::new(),
            stream_id: cast.to_string(),
            persisted,
        }
    }

    fn monitor(cast: CastId, node_id: u32, connector: &str) -> StreamInfo {
        let persisted = PersistedSource::Output {
            connector: connector.into(),
            make: String::new(),
            model: String::new(),
            serial: String::new(),
            unique: false,
        };
        stream(cast, node_id, persisted)
    }

    #[test]
    fn devices_default_to_every_one_offered() {
        let all = DeviceTypes::all();
        assert_eq!(DeviceOpts::parse(&Options::new(), all), devices(all));
        // Without the manager there is nothing to ask for.
        assert_eq!(
            DeviceOpts::parse(&Options::new(), DeviceTypes::empty()),
            devices(DeviceTypes::empty())
        );
        let asked = vardict(vec![("types", Value::from(3u32)), ("persist_mode", Value::from(2u32))]);
        assert_eq!(
            DeviceOpts::parse(&asked, all),
            DeviceOpts {
                types: DeviceTypes::KEYBOARD | DeviceTypes::POINTER,
                persist: true,
            }
        );
        // Bits that are no device, and devices that are not offered, are left out.
        let odd = vardict(vec![("types", Value::from(8u32 | 4 | 1))]);
        assert_eq!(
            DeviceOpts::parse(&odd, DeviceTypes::KEYBOARD | DeviceTypes::POINTER),
            devices(DeviceTypes::KEYBOARD)
        );
        let none = vardict(vec![("types", Value::from(0u32)), ("persist_mode", Value::from(0u32))]);
        assert_eq!(DeviceOpts::parse(&none, all), devices(DeviceTypes::empty()));
    }

    #[test]
    fn each_selection_is_made_once_and_before_start() {
        let mut session = session();
        // Either may come first.
        session.select_sources(sources()).unwrap();
        session.select_devices(devices(DeviceTypes::POINTER)).unwrap();
        assert_eq!(session.select_devices(devices(DeviceTypes::POINTER)), Err("a second time"));
        assert_eq!(session.select_sources(sources()), Err("a second time"));
        let selection = session.begin_start().unwrap();
        assert_eq!(selection.device_types(), DeviceTypes::POINTER);
        assert_eq!(selection.sources, Some(sources()));
        assert_eq!(session.begin_start().unwrap_err(), "while another Start runs");
        assert_eq!(session.select_devices(devices(DeviceTypes::POINTER)), Err("after Start"));
        assert_eq!(session.select_sources(sources()), Err("after Start"));
        assert_eq!(session.started(DeviceTypes::POINTER, &[]), Some(vec![]));
        assert_eq!(session.begin_start().unwrap_err(), "after the session started");

        // A session nothing was selected for starts with nothing to ask for.
        let mut bare = self::session();
        assert_eq!(bare.begin_start().unwrap(), Selection::default());
        assert_eq!(Selection::default().device_types(), DeviceTypes::empty());
        bare.start_failed();
        assert_eq!(bare.begin_start().unwrap_err(), "after a failed Start");
    }

    #[test]
    fn input_is_for_the_devices_allowed_once_started() {
        let mut session = session();
        session.select_devices(devices(DeviceTypes::all())).unwrap();
        assert!(!session.allows(DeviceTypes::POINTER), "not before Start");
        session.begin_start().unwrap();
        assert!(!session.allows(DeviceTypes::POINTER), "not while it starts");
        session.started(DeviceTypes::KEYBOARD | DeviceTypes::POINTER, &[]);
        assert!(session.is_started());
        assert!(session.allows(DeviceTypes::KEYBOARD));
        assert!(session.allows(DeviceTypes::POINTER));
        assert!(!session.allows(DeviceTypes::TOUCHSCREEN), "not what the user was not asked for");

        let mut failed = self::session();
        failed.begin_start().unwrap();
        failed.start_failed();
        assert!(!failed.allows(DeviceTypes::POINTER));
    }

    #[test]
    fn a_stream_is_named_by_its_node_while_it_runs() {
        let mut session = session();
        session.begin_start().unwrap();
        let window = PersistedSource::Window {
            app_id: "org.example.App".into(),
            title: "A window".into(),
            identifier: "f3a9".into(),
        };
        let streams = [
            monitor(1, 40, "DP-1"),
            stream(2, 41, window),
            stream(3, 42, PersistedSource::AllOutputs),
        ];
        assert_eq!(session.target(40), None, "not before the session started");
        assert_eq!(session.started(DeviceTypes::POINTER, &streams), Some(vec![1, 2, 3]));
        assert_eq!(session.target(40), Some(SourceRef::Output { name: "DP-1".into() }));
        assert_eq!(
            session.target(41),
            Some(SourceRef::Toplevel {
                identifier: "f3a9".into()
            })
        );
        assert_eq!(session.target(42), Some(SourceRef::AllOutputs));
        assert_eq!(session.target(43), None);
        assert!(!session.cast_ended(2));
        assert_eq!(session.target(41), None, "its stream ended");
        assert!(!session.cast_ended(7), "not the session's");
        assert!(!session.cast_ended(1));
        assert!(session.cast_ended(3), "the last one ends the session");
    }

    #[test]
    fn a_session_without_streams_does_not_end_with_one() {
        let mut session = session();
        session.begin_start().unwrap();
        session.started(DeviceTypes::KEYBOARD, &[]);
        assert!(!session.cast_ended(1));
        assert!(session.allows(DeviceTypes::KEYBOARD));
    }

    #[test]
    fn a_cast_that_ends_before_start_recorded_it_is_not_started() {
        let mut session = session();
        session.begin_start().unwrap();
        assert!(!session.cast_ended(1));
        let streams = [monitor(1, 40, "DP-1"), monitor(2, 41, "HDMI-A-1")];
        assert_eq!(session.started(DeviceTypes::POINTER, &streams), Some(vec![2]));
        assert_eq!(session.target(40), None);
        assert!(session.cast_ended(2));

        // With every stream gone the Start failed, whatever was allowed.
        let mut session = self::session();
        session.begin_start().unwrap();
        session.cast_ended(1);
        assert_eq!(session.started(DeviceTypes::POINTER, &[monitor(1, 40, "DP-1")]), None);
        assert!(!session.is_started());
        assert!(!session.allows(DeviceTypes::POINTER));
    }
}
