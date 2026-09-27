//! Runtime binds (02 §16): key chords an IPC connection registers for itself with
//! `register-bind`, which notify it (`bind-triggered`) instead of running an action. Shells use
//! them for their launchers, switchers and OSDs without editing `config.toml`.
//!
//! * **Which chords.** Only chords that cannot observe typing: Super, Ctrl or Alt held, or a key
//!   that types nothing ([`Chord::is_safe`]: F1–F24, the `XF86` keys, Print, Pause, Scroll Lock),
//!   or a bare modifier key ([`modifier_key`]: the Super_L of a launcher that opens on Super).
//!   Plain letters and Shift+letter are refused (`unsafe-chord`), as are the virtual terminal
//!   switches.
//! * **Conflicts.** A chord is had once: by a `[binds]` entry (Skarn's defaults included), by an
//!   application's global shortcut (the portal's grabs), or by one runtime bind. A chord already
//!   had is refused (`bind-conflict`, `data.with` naming the bind); the other way round, a grab is
//!   refused a runtime bind's chord (`rejected(taken)`, [`ShortcutGrabs::set_client_chords`]), and
//!   a config reload whose `[binds]` takes a runtime bind's chord revokes the runtime bind
//!   (`bind-revoked {reason: "config"}` to its owner), as it rejects a grab.
//! * **Matching** is step 6 of the key filter (contract A28, [`crate::input::KeyFilter`]): after
//!   `[binds]` and before global shortcuts, never while the session is locked, one of Skarn's
//!   dialogs is up or shortcuts are inhibited, and for an IPC key only with `binds: true`. A
//!   matched press is swallowed with its release, like a config bind's, except on a modifier key:
//!   a modifier that never reached the client would leave it thinking the modifier is up (or,
//!   swallowed on its way up, down), so those binds only notify.
//! * **Notifications** go to the owning connection alone, subscribed or not; other `binds`
//!   subscribers see the bind in the list (`source: "client"`), never its presses.
//! * **Lifetime.** A bind lives as long as its connection, or until `unregister-bind` or a
//!   reload revokes it.

use std::time::Instant;

use serde_json::json;
use skarn_ipc::{
    action::KeyState,
    event::{Event, Topic},
    model::{Bind, BindOn, BindSource, Peer},
    request::{BindReply, RegisterBindParams},
    wire::to_line,
    BindId, ErrorBody, ErrorCode,
};
use smithay::input::keyboard::{keysyms, Keycode, Keysym, ModifiersState};
use tracing::{debug, info};

use super::{server::Dispatcher, ConnId, IpcState, EVENT_SOFT_LIMIT};
use crate::{
    config::{parse_chord, Chord, Keybind},
    portal::shortcuts::{ClientChord, GrabObject, ShortcutGrabs},
    state::Skarn,
};

/// Runtime binds one connection may hold (`busy` beyond).
pub const MAX_PER_CONNECTION: usize = 64;
/// Runtime binds of every connection together.
pub const MAX_TOTAL: usize = 512;
/// The longest description kept, in bytes; a longer one is cut at a character boundary.
pub const MAX_DESCRIPTION: usize = 256;

/// The chord modifier a modifier key sets itself, when pressed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OwnModifier {
    Logo,
    Ctrl,
    Alt,
    Shift,
    /// A key that sets none of the four (a lock, the third level).
    None,
}

/// Whether `keysym` is a modifier key a runtime bind may be on (02 §16), and which chord modifier
/// it sets. Pressing Super_L makes Super held, so a bind on it has to leave that one out of the
/// comparison: see [`ClientBind::matches`].
pub fn modifier_key(keysym: Keysym) -> Option<OwnModifier> {
    Some(match keysym.raw() {
        keysyms::KEY_Super_L | keysyms::KEY_Super_R => OwnModifier::Logo,
        keysyms::KEY_Control_L | keysyms::KEY_Control_R => OwnModifier::Ctrl,
        keysyms::KEY_Alt_L | keysyms::KEY_Alt_R => OwnModifier::Alt,
        keysyms::KEY_Shift_L | keysyms::KEY_Shift_R => OwnModifier::Shift,
        keysyms::KEY_ISO_Level3_Shift | keysyms::KEY_Caps_Lock | keysyms::KEY_Num_Lock => OwnModifier::None,
        _ => return None,
    })
}

/// `modifiers` without the one `own` names.
fn without(mut modifiers: Chord, own: OwnModifier) -> Chord {
    match own {
        OwnModifier::Logo => modifiers.logo = false,
        OwnModifier::Ctrl => modifiers.ctrl = false,
        OwnModifier::Alt => modifiers.alt = false,
        OwnModifier::Shift => modifiers.shift = false,
        OwnModifier::None => {}
    }
    modifiers
}

/// The chord as runtime binds compare it: a modifier key's own modifier left out, so that
/// `Super+Super_L` and `Super_L` are one chord (the key cannot go down without it).
pub fn normalise(chord: Chord) -> Chord {
    match modifier_key(chord.keysym) {
        Some(own) => without(chord, own),
        None => chord,
    }
}

/// `register-bind`'s chord: parsed, checked to be one a runtime bind may have, and normalised.
/// Also whether its key is a modifier key.
pub fn check_chord(spelled: &str) -> Result<(Chord, bool), ErrorBody> {
    let chord = parse_chord(spelled)
        .map_err(|err| ErrorBody::new(ErrorCode::InvalidChord, err).with_data(json!({ "field": "params.chord" })))?;
    let modifier = modifier_key(chord.keysym).is_some();
    if chord.is_vt_switch() {
        return Err(ErrorBody::new(
            ErrorCode::UnsafeChord,
            format!("{} switches virtual terminals", chord.describe()),
        ));
    }
    if !modifier && !chord.is_safe() {
        return Err(ErrorBody::new(
            ErrorCode::UnsafeChord,
            format!(
                "{} could observe typing: a runtime bind needs Super, Ctrl or Alt, a key that types \
                 nothing, or a bare modifier key",
                chord.describe()
            ),
        ));
    }
    Ok((normalise(chord), modifier))
}

/// The id of the `[binds]` entry on `chord` (the `binds` query's).
pub fn config_bind_id(chord: &Chord) -> BindId {
    format!("config:{}", chord.canonical())
}

/// The id of an application's global shortcut.
pub fn portal_bind_id(app_id: &str, shortcut_id: &str) -> BindId {
    format!("portal:{app_id}:{shortcut_id}")
}

/// The bind that has `chord` already, if a `[binds]` entry or an active global shortcut does: a
/// runtime bind cannot have it then (`bind-conflict`). `chord` is normalised ([`normalise`]).
pub fn taken_by<G: GrabObject>(chord: &Chord, config: &[Keybind], grabs: &ShortcutGrabs<G>) -> Option<BindId> {
    if let Some(bind) = config.iter().find(|bind| normalise(bind.chord()) == *chord) {
        return Some(config_bind_id(&bind.chord()));
    }
    grabs
        .iter()
        .find(|grab| grab.active && grab.chord == *chord)
        .map(|grab| portal_bind_id(&grab.app_id, &grab.shortcut_id))
}

/// One runtime bind.
#[derive(Clone, Debug, PartialEq)]
pub struct ClientBind {
    /// `client:<n>`, unique for the session.
    pub id: BindId,
    /// The connection that registered it, and the only one it notifies.
    pub conn: ConnId,
    /// Who that is, for the `binds` list and the shortcuts dialog.
    pub owner: Peer,
    /// Normalised ([`normalise`]).
    pub chord: Chord,
    /// On a modifier key: it notifies and never swallows the key.
    pub modifier_key: bool,
    pub on: BindOn,
    pub description: String,
}

impl ClientBind {
    /// Whether a key press with these modifiers and keysyms presses the bind (the inputs of
    /// [`Chord::matches`]). A modifier key's own modifier is left out: xkb counts Super as held
    /// while Super_L goes down.
    pub fn matches(&self, mods: &ModifiersState, raw_latin: Option<Keysym>, modified: Keysym) -> bool {
        let Some(own) = modifier_key(self.chord.keysym).filter(|_| self.modifier_key) else {
            return self.chord.matches(mods, raw_latin, modified);
        };
        let mut mods = *mods;
        match own {
            OwnModifier::Logo => mods.logo = false,
            OwnModifier::Ctrl => mods.ctrl = false,
            OwnModifier::Alt => mods.alt = false,
            OwnModifier::Shift => mods.shift = false,
            OwnModifier::None => {}
        }
        self.chord.matches(&mods, raw_latin, modified)
    }

    /// Whether the owner hears of the key going `state`.
    pub fn fires_on(&self, state: KeyState) -> bool {
        matches!(
            (self.on, state),
            (BindOn::Both, _) | (BindOn::Press, KeyState::Press) | (BindOn::Release, KeyState::Release)
        )
    }

    /// The bind as the `binds` query and topic show it.
    pub fn to_model(&self) -> Bind {
        Bind {
            id: self.id.clone(),
            chord: self.chord.canonical(),
            description: self.description.clone(),
            source: BindSource::Client,
            owner: Some(self.owner.clone()),
            on: Some(self.on),
            ..Bind::default()
        }
    }
}

/// Every runtime bind, and the keys holding one down.
#[derive(Debug)]
pub struct ClientBinds {
    /// In the order they were registered, which is the order they match in (chords are unique,
    /// so only a layout that makes two chords one key can tell).
    binds: Vec<ClientBind>,
    next: u64,
    /// Keys that pressed a bind and have not come up: their release notifies it.
    held: Vec<(Keycode, BindId)>,
}

impl Default for ClientBinds {
    fn default() -> ClientBinds {
        ClientBinds::new()
    }
}

impl ClientBinds {
    /// No binds (`const`, for a `static` one in the key filter's tests).
    pub const fn new() -> ClientBinds {
        ClientBinds {
            binds: Vec::new(),
            next: 0,
            held: Vec::new(),
        }
    }

    /// Registers a bind of `conn` on `chord` (checked by [`check_chord`]): `taken` is the
    /// `[binds]` entry or global shortcut that has the chord already ([`taken_by`]). Nothing is
    /// registered on an error.
    #[allow(clippy::too_many_arguments)]
    pub fn register(
        &mut self,
        conn: ConnId,
        owner: Peer,
        chord: Chord,
        modifier_key: bool,
        on: BindOn,
        description: String,
        taken: Option<BindId>,
    ) -> Result<&ClientBind, ErrorBody> {
        let with = taken.or_else(|| {
            self.binds
                .iter()
                .find(|bind| bind.chord == chord)
                .map(|bind| bind.id.clone())
        });
        if let Some(with) = with {
            return Err(ErrorBody::new(
                ErrorCode::BindConflict,
                format!("{} is bound already ({with})", chord.describe()),
            )
            .with_data(json!({ "with": with })));
        }
        let own = self.binds.iter().filter(|bind| bind.conn == conn).count();
        if own >= MAX_PER_CONNECTION || self.binds.len() >= MAX_TOTAL {
            return Err(ErrorBody::new(
                ErrorCode::Busy,
                format!("at most {MAX_PER_CONNECTION} runtime binds per connection and {MAX_TOTAL} in all"),
            ));
        }
        self.next += 1;
        self.binds.push(ClientBind {
            id: format!("client:{}", self.next),
            conn,
            owner,
            chord,
            modifier_key,
            on,
            description: clip(description),
        });
        Ok(self.binds.last().expect("just pushed"))
    }

    /// `unregister-bind`: a connection removes one of its own binds; another's is no bind of
    /// its (`no-such-bind`).
    pub fn unregister(&mut self, conn: ConnId, id: &str) -> Result<(), ErrorBody> {
        let Some(index) = self.binds.iter().position(|bind| bind.id == id && bind.conn == conn) else {
            return Err(ErrorBody::new(
                ErrorCode::NoSuchBind,
                format!("this connection has no runtime bind {id:?}"),
            ));
        };
        self.binds.remove(index);
        self.held.retain(|(_, held)| held != id);
        Ok(())
    }

    /// `conn` closed: its binds go. Their ids.
    pub fn remove_conn(&mut self, conn: ConnId) -> Vec<BindId> {
        let (gone, kept) = std::mem::take(&mut self.binds)
            .into_iter()
            .partition::<Vec<_>, _>(|bind| bind.conn == conn);
        self.binds = kept;
        let gone: Vec<BindId> = gone.into_iter().map(|bind| bind.id).collect();
        self.held.retain(|(_, held)| !gone.contains(held));
        gone
    }

    /// The config was reloaded: binds whose chord `[binds]` (`config`, Skarn's defaults included)
    /// uses now are revoked. The revoked binds and their owners.
    pub fn revalidate(&mut self, config: &[Keybind]) -> Vec<(BindId, ConnId)> {
        let taken = |bind: &ClientBind| config.iter().any(|entry| normalise(entry.chord()) == bind.chord);
        let (revoked, kept) = std::mem::take(&mut self.binds)
            .into_iter()
            .partition::<Vec<_>, _>(|bind| taken(bind));
        self.binds = kept;
        let revoked: Vec<(BindId, ConnId)> = revoked.into_iter().map(|bind| (bind.id, bind.conn)).collect();
        self.held.retain(|(_, held)| !revoked.iter().any(|(id, _)| id == held));
        revoked
    }

    /// For the key filter: the bind a key press with these modifiers and keysyms presses.
    pub fn match_press(
        &self,
        mods: &ModifiersState,
        raw_latin: Option<Keysym>,
        modified: Keysym,
    ) -> Option<&ClientBind> {
        self.binds.iter().find(|bind| bind.matches(mods, raw_latin, modified))
    }

    /// `keycode` pressed the bind `id`: its release will notify it too. A key that goes down
    /// again without having come up lost its release, which is forgotten.
    pub fn pressed(&mut self, keycode: Keycode, id: &str) -> Option<&ClientBind> {
        self.held.retain(|(code, _)| *code != keycode);
        let bind = self.binds.iter().find(|bind| bind.id == id)?;
        self.held.push((keycode, id.to_owned()));
        Some(bind)
    }

    /// `keycode` came up: the bind it pressed, if it did and the bind is still there.
    pub fn released(&mut self, keycode: Keycode) -> Option<&ClientBind> {
        let index = self.held.iter().position(|(code, _)| *code == keycode)?;
        let (_, id) = self.held.remove(index);
        self.binds.iter().find(|bind| bind.id == id)
    }

    /// Every bind, in match order.
    pub fn iter(&self) -> impl Iterator<Item = &ClientBind> {
        self.binds.iter()
    }

    /// The binds as the portal's grabs must keep off them ([`ShortcutGrabs::set_client_chords`]).
    pub fn client_chords(&self) -> Vec<ClientChord> {
        self.binds
            .iter()
            .map(|bind| ClientChord {
                chord: bind.chord,
                owner: bind.owner.program.clone().unwrap_or_else(|| "an IPC client".to_owned()),
                description: bind.description.clone(),
            })
            .collect()
    }
}

/// `description` cut to [`MAX_DESCRIPTION`] bytes at a character boundary.
fn clip(mut description: String) -> String {
    if description.len() > MAX_DESCRIPTION {
        let mut end = MAX_DESCRIPTION;
        while !description.is_char_boundary(end) {
            end -= 1;
        }
        description.truncate(end);
    }
    description
}

impl IpcState {
    /// Sends `event` (a runtime bind's `bind-triggered` or `bind-revoked`) to `conn` alone,
    /// whatever it subscribed to (02 §10.1): written with the connection's other output at the
    /// end of the loop turn. A connection with [`EVENT_SOFT_LIMIT`] of output unread is not
    /// reading: the notification is dropped, as a subscriber that fell behind loses its oldest.
    pub(crate) fn notify_owner(&mut self, conn: ConnId, event: &Event) {
        let Some(connection) = self.connections.get_mut(&conn) else {
            return;
        };
        if connection.out_bytes() >= EVENT_SOFT_LIMIT {
            debug!(conn = %conn, "runtime bind notification dropped: the owner does not read");
            return;
        }
        connection.queue(to_line(event), false, Instant::now());
        self.needs_service.insert(conn);
    }
}

/// `register-bind` for connection `conn`, which is `owner`.
pub(crate) fn register<D: Dispatcher>(
    d: &mut D,
    conn: ConnId,
    owner: Peer,
    params: &RegisterBindParams,
) -> Result<BindReply, ErrorBody> {
    let (chord, modifier_key) = check_chord(&params.chord)?;
    let taken = d.bind_taken(&chord);
    let description = match params.description.as_deref() {
        Some(text) if !text.is_empty() => text.to_owned(),
        _ => chord.describe(),
    };
    let ipc = d.ipc();
    let bind = ipc
        .client_binds
        .register(conn, owner, chord, modifier_key, params.on, description, taken)?
        .to_model();
    debug!(conn = %conn, id = %bind.id, chord = %bind.chord, "runtime bind registered");
    ipc.touch(Topic::Binds);
    d.client_binds_changed();
    Ok(BindReply { bind })
}

/// `unregister-bind` for connection `conn`.
pub(crate) fn unregister<D: Dispatcher>(d: &mut D, conn: ConnId, id: &str) -> Result<(), ErrorBody> {
    let ipc = d.ipc();
    ipc.client_binds.unregister(conn, id)?;
    ipc.touch(Topic::Binds);
    d.client_binds_changed();
    Ok(())
}

impl Skarn {
    /// The `[binds]` entry or global shortcut that has `chord` ([`taken_by`]).
    pub(crate) fn ipc_bind_taken(&self, chord: &Chord) -> Option<BindId> {
        taken_by(chord, &self.binds, &self.portal.grabs)
    }

    /// The runtime binds changed: the portal's grabs keep off their chords.
    pub(crate) fn ipc_client_binds_changed(&mut self) {
        let chords = self.ipc.client_binds.client_chords();
        self.portal.grabs.set_client_chords(chords);
    }

    /// The key filter gave `keycode`'s press to the runtime bind `id`.
    pub(crate) fn ipc_client_bind_pressed(&mut self, keycode: Keycode, id: &str) {
        let Some(bind) = self.ipc.client_binds.pressed(keycode, id) else {
            return;
        };
        if bind.fires_on(KeyState::Press) {
            let (conn, id) = (bind.conn, bind.id.clone());
            self.ipc.notify_owner(
                conn,
                &Event::BindTriggered {
                    id,
                    state: KeyState::Press,
                },
            );
        }
    }

    /// `keycode` came up: the runtime bind it pressed, if any, hears of it.
    pub(crate) fn ipc_client_bind_released(&mut self, keycode: Keycode) {
        let Some(bind) = self.ipc.client_binds.released(keycode) else {
            return;
        };
        if bind.fires_on(KeyState::Release) {
            let (conn, id) = (bind.conn, bind.id.clone());
            self.ipc.notify_owner(
                conn,
                &Event::BindTriggered {
                    id,
                    state: KeyState::Release,
                },
            );
        }
    }

    /// The config was reloaded with `[binds]` compiled into [`Skarn::binds`]: runtime binds on
    /// their chords are revoked, and their owners told (`bind-revoked {reason: "config"}`).
    pub(crate) fn ipc_revalidate_client_binds(&mut self) {
        let revoked = self.ipc.client_binds.revalidate(&self.binds);
        if revoked.is_empty() {
            return;
        }
        for (id, conn) in revoked {
            info!(conn = %conn, id = %id, "a runtime bind's chord is one of Skarn's key bindings now, the bind is revoked");
            let event = Event::BindRevoked {
                id,
                reason: "config".into(),
            };
            self.ipc.notify_owner(conn, &event);
        }
        self.ipc.touch(Topic::Binds);
        self.ipc_client_binds_changed();
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use skarn_protocols::portal::v1::server::skarn_shortcut_v1::RejectReason;

    use super::*;
    use crate::config::{parse_keybind, Action, Command};

    /// A global shortcut grab that records nothing: these tests only ask which chords are had.
    struct Grab(u32);

    impl GrabObject for Grab {
        type Id = u32;

        fn grab_id(&self) -> u32 {
            self.0
        }

        fn send_activated(&self, _time: Duration) {}

        fn send_deactivated(&self, _time: Duration) {}

        fn send_rejected(&self, _reason: RejectReason) {}
    }

    fn peer() -> Peer {
        Peer {
            pid: Some(4711),
            program: Some("quickshell".into()),
        }
    }

    fn chord(text: &str) -> Chord {
        check_chord(text).unwrap().0
    }

    /// Registers `text` for `conn` against `config` and `grabs`, as `register-bind` does.
    fn register(
        binds: &mut ClientBinds,
        conn: u64,
        text: &str,
        config: &[Keybind],
        grabs: &ShortcutGrabs<Grab>,
    ) -> Result<BindId, ErrorBody> {
        let (chord, modifier) = check_chord(text)?;
        let taken = taken_by(&chord, config, grabs);
        let bind = binds.register(
            ConnId(conn),
            peer(),
            chord,
            modifier,
            BindOn::Both,
            String::new(),
            taken,
        )?;
        Ok(bind.id.clone())
    }

    fn code(result: Result<impl std::fmt::Debug, ErrorBody>) -> ErrorCode {
        result.unwrap_err().code
    }

    #[test]
    fn only_chords_that_cannot_observe_typing_are_accepted() {
        for text in ["a", "Shift+a", "Shift+A", "Return", "space", "1", "Shift+Tab"] {
            assert_eq!(code(check_chord(text)), ErrorCode::UnsafeChord, "{text}");
        }
        // A VT switch is Skarn's, whatever the modifiers say.
        for text in ["Ctrl+Alt+F2", "XF86Switch_VT_3", "Super+XF86Switch_VT_1"] {
            assert_eq!(code(check_chord(text)), ErrorCode::UnsafeChord, "{text}");
        }
        for text in ["Super+Nope", "Caps+F1", "", "Super+"] {
            assert_eq!(code(check_chord(text)), ErrorCode::InvalidChord, "{text:?}");
        }
        for text in [
            "Alt+Tab",
            "Super+a",
            "Ctrl+Shift+x",
            "F13",
            "XF86AudioMute",
            "Print",
            "Shift+F5",
        ] {
            let (_, modifier) = check_chord(text).unwrap_or_else(|err| panic!("{text}: {err:?}"));
            assert!(!modifier, "{text}");
        }
        // A bare modifier key, whose own modifier the chord leaves out.
        for (text, canonical) in [
            ("Super_L", "Super_L"),
            ("Super+Super_L", "Super_L"),
            ("Ctrl+Super_R", "Ctrl+Super_R"),
            ("Shift_L", "Shift_L"),
            ("Caps_Lock", "Caps_Lock"),
            ("ISO_Level3_Shift", "ISO_Level3_Shift"),
        ] {
            let (chord, modifier) = check_chord(text).unwrap_or_else(|err| panic!("{text}: {err:?}"));
            assert!(modifier, "{text}");
            assert_eq!(chord.canonical(), canonical);
        }
    }

    #[test]
    fn a_chord_is_had_once_by_binds_grabs_or_runtime_binds() {
        let config = vec![
            parse_keybind("Super+Return", Action::spawn(Command::Shell("kitty".into()))).unwrap(),
            parse_keybind("Super+Super_L", Action::EXIT).unwrap(),
        ];
        let mut grabs = ShortcutGrabs::default();
        grabs.add(
            Grab(1),
            "org.example.App".into(),
            "record".into(),
            parse_chord("Ctrl+Alt+r").unwrap(),
        );
        let mut binds = ClientBinds::default();

        let conflict = |result: Result<BindId, ErrorBody>| {
            let err = result.unwrap_err();
            assert_eq!(err.code, ErrorCode::BindConflict, "{err:?}");
            err.data.unwrap()["with"].as_str().unwrap().to_owned()
        };
        assert_eq!(
            conflict(register(&mut binds, 1, "Super+Return", &config, &grabs)),
            "config:Super+Return"
        );
        // The same chord however it is spelled, a modifier key's own modifier included.
        assert_eq!(
            conflict(register(&mut binds, 1, "Super_L", &config, &grabs)),
            "config:Super+Super_L"
        );
        assert_eq!(
            conflict(register(&mut binds, 1, "Alt+Ctrl+R", &config, &grabs)),
            "portal:org.example.App:record"
        );
        let first = register(&mut binds, 1, "Alt+Tab", &config, &grabs).unwrap();
        assert_eq!(first, "client:1");
        assert_eq!(conflict(register(&mut binds, 2, "alt+tab", &config, &grabs)), first);
        assert_eq!(binds.iter().count(), 1, "nothing registered on an error");

        // The other way round: an application is refused a runtime bind's chord.
        grabs.set_client_chords(binds.client_chords());
        assert_eq!(grabs.validate("ALT+Tab", &config), Err(RejectReason::Taken));
        assert!(grabs.validate("ALT+Escape", &config).is_ok());
        grabs.set_client_chords(Vec::new());
        assert!(grabs.validate("ALT+Tab", &config).is_ok());
    }

    #[test]
    fn binds_are_limited_per_connection_and_in_all() {
        let config = Vec::new();
        let grabs = ShortcutGrabs::default();
        let mut binds = ClientBinds::default();
        // Every chord of Super, Ctrl, Alt and Shift (not Shift alone) on a letter or an F key.
        let modifiers = ["Super", "Ctrl", "Alt", "Shift"];
        let keys: Vec<String> = (1..16usize)
            .filter(|set| *set != 8)
            .flat_map(|set| {
                let held: Vec<&str> = (0..4)
                    .filter(|bit| set & (1 << bit) != 0)
                    .map(|bit| modifiers[bit])
                    .collect();
                let letters = (b'a'..=b'z').map(|c| char::from(c).to_string());
                letters
                    .chain((1..=24).map(|n| format!("F{n}")))
                    .map(move |key| format!("{}+{key}", held.join("+")))
            })
            .filter(|text| check_chord(text).is_ok())
            .collect();
        assert!(keys.len() > MAX_TOTAL + 1);
        let mut keys = keys.iter();
        for _ in 0..MAX_PER_CONNECTION {
            register(&mut binds, 1, keys.next().unwrap(), &config, &grabs).unwrap();
        }
        assert_eq!(
            code(register(&mut binds, 1, keys.next().unwrap(), &config, &grabs)),
            ErrorCode::Busy
        );
        let mut conn = 2;
        while binds.iter().count() < MAX_TOTAL {
            let key = keys.next().unwrap();
            if let Err(err) = register(&mut binds, conn, key, &config, &grabs) {
                assert_eq!(err.code, ErrorCode::Busy);
                conn += 1;
                register(&mut binds, conn, key, &config, &grabs).unwrap();
            }
        }
        assert_eq!(
            code(register(&mut binds, 99, keys.next().unwrap(), &config, &grabs)),
            ErrorCode::Busy
        );
    }

    #[test]
    fn binds_go_with_their_connection_unregistering_or_a_reload() {
        let config = Vec::new();
        let grabs = ShortcutGrabs::default();
        let mut binds = ClientBinds::default();
        let a = register(&mut binds, 1, "Alt+Tab", &config, &grabs).unwrap();
        let b = register(&mut binds, 1, "Super+d", &config, &grabs).unwrap();
        let c = register(&mut binds, 2, "Super+v", &config, &grabs).unwrap();

        // Another connection's bind is no bind of its.
        assert_eq!(code(binds.unregister(ConnId(2), &a)), ErrorCode::NoSuchBind);
        assert_eq!(code(binds.unregister(ConnId(1), "client:99")), ErrorCode::NoSuchBind);
        binds.unregister(ConnId(1), &a).unwrap();
        assert_eq!(code(binds.unregister(ConnId(1), &a)), ErrorCode::NoSuchBind);

        // A reload whose `[binds]` takes Super+v revokes it.
        let reloaded = vec![parse_keybind("Super+V", Action::EXIT).unwrap()];
        assert_eq!(binds.revalidate(&reloaded), [(c.clone(), ConnId(2))]);
        assert!(binds.revalidate(&reloaded).is_empty());

        assert_eq!(binds.remove_conn(ConnId(1)), [b]);
        assert_eq!(binds.iter().count(), 0);
        // Ids are never used again.
        assert_eq!(register(&mut binds, 3, "Super+v", &config, &grabs).unwrap(), "client:4");
    }

    #[test]
    fn a_held_bind_notifies_its_release_once() {
        let config = Vec::new();
        let grabs = ShortcutGrabs::default();
        let mut binds = ClientBinds::default();
        let id = register(&mut binds, 1, "Alt+Tab", &config, &grabs).unwrap();
        let key = Keycode::new(23);
        assert!(binds.released(key).is_none(), "never pressed");
        assert_eq!(binds.pressed(key, &id).map(|bind| bind.id.clone()), Some(id.clone()));
        assert_eq!(binds.released(key).map(|bind| bind.id.clone()), Some(id.clone()));
        assert!(binds.released(key).is_none());
        // The bind went while its key was down: its release notifies nothing.
        binds.pressed(key, &id);
        binds.remove_conn(ConnId(1));
        assert!(binds.released(key).is_none());
        assert!(binds.pressed(key, &id).is_none());
    }

    #[test]
    fn fires_on_says_which_edges_notify() {
        let mut bind = ClientBind {
            id: "client:1".into(),
            conn: ConnId(1),
            owner: peer(),
            chord: chord("Alt+Tab"),
            modifier_key: false,
            on: BindOn::Press,
            description: String::new(),
        };
        assert!(bind.fires_on(KeyState::Press) && !bind.fires_on(KeyState::Release));
        bind.on = BindOn::Release;
        assert!(!bind.fires_on(KeyState::Press) && bind.fires_on(KeyState::Release));
        bind.on = BindOn::Both;
        assert!(bind.fires_on(KeyState::Press) && bind.fires_on(KeyState::Release));
        let model = bind.to_model();
        assert_eq!(model.source, BindSource::Client);
        assert_eq!(model.chord, "Alt+Tab");
        assert_eq!(model.owner, Some(peer()));
        assert_eq!(model.on, Some(BindOn::Both));
    }

    #[test]
    fn descriptions_are_clipped_at_a_character_boundary() {
        assert_eq!(clip("short".into()), "short");
        let long = "é".repeat(200);
        let clipped = clip(long);
        assert!(clipped.len() <= MAX_DESCRIPTION && clipped.len() >= MAX_DESCRIPTION - 1);
        assert!(clipped.chars().all(|c| c == 'é'));
    }
}
