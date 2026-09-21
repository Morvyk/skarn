//! A ScreenCast session: what SelectSources chose, and the streams Start started.
//!
//! ```text
//! (none) ──CreateSession──▶ Created ──SelectSources──▶ Selected ──Start──▶ Starting
//!                                                                             │
//!           Started{casts} ◀──── the streams run (response 0) ────────────────┤
//!             │ its last cast ends                                            │ cancelled or failed
//!             ▼                                                               ▼ (response 1 or 2)
//!           closed by the portal (Closed)                                   Failed
//! ```
//!
//! Each method is answered only in its state; in any other it fails with response 2, which
//! the frontend never sees since it keeps the same order itself. A failed or cancelled Start
//! leaves the session `Failed` until the frontend closes it, which it does after any response
//! but 0. However the session ends, the frontend's `Close` or the end of its last stream, its
//! streams are stopped ([`SessionState::close`]).

use std::fmt;

use zbus::zvariant::OwnedValue;

use crate::dbus::options::{self, Options};
use crate::dbus::session::SessionState;
use crate::media::api::{
    Capabilities, CastId, CursorMode, CursorModes, MediaCommand, MediaHandle, PersistMode, SessionKey, SourceTypes,
};

/// The restore data an application handed SelectSources (`restore_data`, `(suv)`): kept as it
/// came, for the Start that will restore from it.
#[derive(PartialEq)]
pub struct RestoreData {
    /// Who wrote it ("skarn" for this portal's).
    pub vendor: String,
    /// The version of the vendor's format.
    pub version: u32,
    pub data: OwnedValue,
}

/// Without the data, which names the user's windows and monitors: logs show only whose it is.
impl fmt::Debug for RestoreData {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RestoreData")
            .field("vendor", &self.vendor)
            .field("version", &self.version)
            .finish_non_exhaustive()
    }
}

/// What SelectSources chose.
#[derive(Debug, PartialEq)]
pub struct SelectOpts {
    /// What may be shared: never empty, and only types the compositor offers.
    pub types: SourceTypes,
    /// Whether several sources may be shared.
    pub multiple: bool,
    /// An advertised mode; Hidden when the application asked for none, or for one that is not.
    pub cursor_mode: CursorMode,
    /// Whether and how long the application wants the choice remembered.
    pub persist_mode: PersistMode,
    pub restore_data: Option<RestoreData>,
}

impl SelectOpts {
    /// Reads SelectSources' `options` leniently, as the compositor's `capabilities` allow them.
    pub fn parse(options: &Options, capabilities: &Capabilities) -> SelectOpts {
        let restore_data =
            options::get::<(String, u32, OwnedValue)>(options, "restore_data").map(|(vendor, version, data)| {
                // Never the data itself: it names the user's windows and monitors.
                tracing::debug!("restore data of {vendor:?}, version {version}");
                RestoreData { vendor, version, data }
            });
        SelectOpts {
            types: source_types(options::get(options, "types"), capabilities.source_types),
            multiple: options::get(options, "multiple").unwrap_or(false),
            cursor_mode: cursor_mode(options::get(options, "cursor_mode"), capabilities.cursor_modes),
            persist_mode: options::get(options, "persist_mode").map_or(PersistMode::None, PersistMode::from_dbus),
            restore_data,
        }
    }
}

/// The source types to offer for the `types` an application asked for (MONITOR when it asked
/// for none), of those `available`. When none of them is, it gets monitors, or windows if only
/// they can be shared: the frontend rejects types it does not advertise, so only VIRTUAL, which
/// the portal never offers, ends up here.
fn source_types(asked: Option<u32>, available: SourceTypes) -> SourceTypes {
    let asked = asked.map_or(SourceTypes::MONITOR, SourceTypes::from_bits_truncate);
    let types = asked & available;
    if !types.is_empty() {
        return types;
    }
    tracing::warn!("no source type the portal offers was asked for ({asked:?}); offering what there is");
    if available == SourceTypes::WINDOW {
        SourceTypes::WINDOW
    } else {
        SourceTypes::MONITOR
    }
}

/// The cursor mode for the `cursor_mode` an application asked for: one of the `available`
/// modes, Hidden otherwise.
fn cursor_mode(asked: Option<u32>, available: CursorModes) -> CursorMode {
    let Some(asked) = asked else {
        return CursorMode::Hidden;
    };
    let mode = match CursorModes::from_bits(asked).filter(|mode| available.contains(*mode)) {
        Some(CursorModes::HIDDEN) => Some(CursorMode::Hidden),
        Some(CursorModes::EMBEDDED) => Some(CursorMode::Embedded),
        Some(CursorModes::METADATA) => Some(CursorMode::Metadata),
        _ => None,
    };
    mode.unwrap_or_else(|| {
        tracing::warn!("cursor mode {asked} is not one the portal offers ({available:?}); hiding the cursor");
        CursorMode::Hidden
    })
}

/// Where a session stands.
#[derive(Debug)]
enum State {
    Created,
    Selected(SelectOpts),
    /// Start runs.
    Starting,
    /// Streaming, as long as one of these casts lives.
    Started(Vec<CastId>),
    /// Start failed or was cancelled: only Close is left.
    Failed,
}

/// What the D-Bus side keeps of a ScreenCast session.
#[derive(Debug)]
pub struct ScreenCastSession {
    media: MediaHandle,
    state: State,
    /// Casts that ended while Start was still to record them: the media thread answers Start
    /// before it reports the end of a cast, but the answer and the event travel apart.
    ended: Vec<CastId>,
}

impl ScreenCastSession {
    /// A new session, whose streams `media` runs.
    pub fn new(media: MediaHandle) -> Self {
        ScreenCastSession {
            media,
            state: State::Created,
            ended: Vec::new(),
        }
    }

    /// Records what SelectSources chose. Fails, saying why, once that is past.
    pub fn select(&mut self, opts: SelectOpts) -> Result<(), &'static str> {
        match self.state {
            State::Created => {
                self.state = State::Selected(opts);
                Ok(())
            }
            State::Selected(_) => Err("a second time"),
            _ => Err("after Start"),
        }
    }

    /// What SelectSources chose, until Start takes it.
    pub fn selection(&self) -> Option<&SelectOpts> {
        match &self.state {
            State::Selected(opts) => Some(opts),
            _ => None,
        }
    }

    /// Start begins: takes what SelectSources chose. Fails, saying why, in any state but
    /// Selected.
    pub fn begin_start(&mut self) -> Result<SelectOpts, &'static str> {
        match std::mem::replace(&mut self.state, State::Starting) {
            State::Selected(opts) => Ok(opts),
            state => {
                let why = match state {
                    State::Created => "before SelectSources",
                    State::Starting => "while another Start runs",
                    State::Started(_) => "after the session started",
                    _ => "after a failed Start",
                };
                self.state = state;
                Err(why)
            }
        }
    }

    /// Start started `casts`. Returns those that still live; with none the Start failed after
    /// all.
    pub fn started(&mut self, casts: &[CastId]) -> Vec<CastId> {
        let live: Vec<CastId> = casts
            .iter()
            .copied()
            .filter(|cast| !self.ended.contains(cast))
            .collect();
        self.ended.clear();
        self.state = if live.is_empty() {
            State::Failed
        } else {
            State::Started(live.clone())
        };
        live
    }

    /// Start failed or was cancelled.
    pub fn start_failed(&mut self) {
        self.state = State::Failed;
        self.ended.clear();
    }

    /// Whether the session streams.
    pub fn is_started(&self) -> bool {
        matches!(self.state, State::Started(_))
    }

    /// Cast `cast` ended. Returns whether it was the session's last, so that the session ends.
    pub fn cast_ended(&mut self, cast: CastId) -> bool {
        match &mut self.state {
            State::Started(casts) => {
                casts.retain(|known| *known != cast);
                casts.is_empty()
            }
            State::Starting => {
                self.ended.push(cast);
                false
            }
            _ => false,
        }
    }
}

impl SessionState for ScreenCastSession {
    /// Stops the session's streams, and a Start of it still waiting for them.
    fn close(self: Box<Self>, key: &SessionKey) {
        // The media thread is gone when it ended the session.
        let _ = self.media.send(MediaCommand::StopCasts { session: key.clone() });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zbus::zvariant::Value;

    fn vardict(entries: Vec<(&str, Value<'static>)>) -> Options {
        entries
            .into_iter()
            .map(|(key, value)| (key.to_owned(), OwnedValue::try_from(value).unwrap()))
            .collect()
    }

    /// Skarn at M2: monitors and windows, the cursor hidden or embedded.
    fn skarn() -> Capabilities {
        Capabilities {
            source_types: SourceTypes::MONITOR | SourceTypes::WINDOW,
            cursor_modes: CursorModes::HIDDEN | CursorModes::EMBEDDED,
            ..Capabilities::default()
        }
    }

    #[test]
    fn select_options_default_to_one_monitor_without_the_cursor() {
        let opts = SelectOpts::parse(&Options::new(), &skarn());
        assert_eq!(
            opts,
            SelectOpts {
                types: SourceTypes::MONITOR,
                multiple: false,
                cursor_mode: CursorMode::Hidden,
                persist_mode: PersistMode::None,
                restore_data: None,
            }
        );
    }

    #[test]
    fn select_options_are_read() {
        let restore = Value::from((
            "skarn",
            1u32,
            Value::from(std::collections::HashMap::from([(
                "app_id",
                Value::from("org.example.App"),
            )])),
        ));
        let options = vardict(vec![
            ("types", Value::from(3u32)),
            ("multiple", Value::from(true)),
            ("cursor_mode", Value::from(2u32)),
            ("persist_mode", Value::from(2u32)),
            ("restore_data", restore),
        ]);
        let opts = SelectOpts::parse(&options, &skarn());
        assert_eq!(opts.types, SourceTypes::MONITOR | SourceTypes::WINDOW);
        assert!(opts.multiple);
        assert_eq!(opts.cursor_mode, CursorMode::Embedded);
        assert_eq!(opts.persist_mode, PersistMode::Persistent);
        let logged = format!("{opts:?}");
        assert!(!logged.contains("org.example.App"), "the data is not logged: {logged}");
        let restore = opts.restore_data.unwrap();
        assert_eq!((restore.vendor.as_str(), restore.version), ("skarn", 1));
    }

    #[test]
    fn types_are_those_the_compositor_offers() {
        let both = SourceTypes::MONITOR | SourceTypes::WINDOW;
        assert_eq!(source_types(Some(2), both), SourceTypes::WINDOW);
        // VIRTUAL is never offered.
        assert_eq!(source_types(Some(4 | 1), both), SourceTypes::MONITOR);
        assert_eq!(source_types(Some(4), both), SourceTypes::MONITOR);
        assert_eq!(source_types(Some(4), SourceTypes::WINDOW), SourceTypes::WINDOW);
        assert_eq!(source_types(None, SourceTypes::WINDOW), SourceTypes::WINDOW);
        // Without capture there is nothing to offer; monitors fail at Start.
        assert_eq!(source_types(Some(3), SourceTypes::empty()), SourceTypes::MONITOR);
    }

    #[test]
    fn a_cursor_mode_must_be_one_advertised_mode() {
        let modes = CursorModes::HIDDEN | CursorModes::EMBEDDED;
        assert_eq!(cursor_mode(Some(1), modes), CursorMode::Hidden);
        assert_eq!(cursor_mode(Some(2), modes), CursorMode::Embedded);
        // Metadata is not advertised, and two modes at once are none.
        assert_eq!(cursor_mode(Some(4), modes), CursorMode::Hidden);
        assert_eq!(cursor_mode(Some(3), modes), CursorMode::Hidden);
        assert_eq!(cursor_mode(Some(0), modes), CursorMode::Hidden);
        assert_eq!(cursor_mode(Some(8), modes), CursorMode::Hidden);
        assert_eq!(
            cursor_mode(Some(4), modes | CursorModes::METADATA),
            CursorMode::Metadata
        );
    }

    fn session() -> ScreenCastSession {
        let (media, _events, _end) = crate::media::api::channels();
        ScreenCastSession::new(media)
    }

    fn opts() -> SelectOpts {
        SelectOpts::parse(&Options::new(), &skarn())
    }

    #[test]
    fn methods_go_in_order() {
        let mut session = session();
        assert_eq!(session.begin_start().unwrap_err(), "before SelectSources");
        session.select(opts()).unwrap();
        assert_eq!(session.select(opts()), Err("a second time"));
        assert!(session.selection().is_some());
        assert_eq!(session.begin_start().unwrap(), opts());
        assert_eq!(session.begin_start().unwrap_err(), "while another Start runs");
        assert_eq!(session.select(opts()), Err("after Start"));
        assert_eq!(session.started(&[1, 2]), [1, 2]);
        assert!(session.is_started());
        assert_eq!(session.begin_start().unwrap_err(), "after the session started");

        let mut failed = self::session();
        failed.select(opts()).unwrap();
        failed.begin_start().unwrap();
        failed.start_failed();
        assert_eq!(failed.begin_start().unwrap_err(), "after a failed Start");
    }

    #[test]
    fn the_session_ends_with_its_last_cast() {
        let mut session = session();
        session.select(opts()).unwrap();
        session.begin_start().unwrap();
        session.started(&[1, 2]);
        assert!(!session.cast_ended(1));
        assert!(!session.cast_ended(7), "not the session's");
        assert!(session.cast_ended(2));
    }

    #[test]
    fn a_cast_that_ends_before_start_recorded_it_is_not_started() {
        let mut session = session();
        session.select(opts()).unwrap();
        session.begin_start().unwrap();
        assert!(!session.cast_ended(1));
        assert_eq!(session.started(&[1, 2]), [2]);
        assert!(session.cast_ended(2));

        let mut session = self::session();
        session.select(opts()).unwrap();
        session.begin_start().unwrap();
        session.cast_ended(1);
        assert_eq!(session.started(&[1]), Vec::<CastId>::new());
        assert!(!session.is_started());
    }
}
