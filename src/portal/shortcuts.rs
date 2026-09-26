//! Global shortcut grabs: the chords applications get through the portal.
//!
//! An application asks xdg-desktop-portal for global shortcuts, the portal asks the user which
//! chords they get (in Skarn's shortcuts dialog) and registers every assigned one with
//! `skarn_portal_manager_v1.register_shortcut`. Each registration is a grab, a
//! `skarn_shortcut_v1` object, and [`ShortcutGrabs`] keeps them: whether a trigger may be grabbed
//! at all, which grab a key press belongs to, and when a grab's chord goes down and comes up
//! again. The portal hands that on to the application's sessions.
//!
//! # Which triggers an application gets
//!
//! [`ShortcutGrabs::validate`] answers `register_shortcut`, checking in this order:
//!
//! | Trigger                                                          | Answer                                  |
//! |------------------------------------------------------------------|-----------------------------------------|
//! | not a chord ([`parse_chord`] fails, e.g. it names `NUM`)         | `rejected(invalid)`                     |
//! | no Super, Ctrl or Alt, and a key that types ([`Chord::is_safe`]) | `rejected(unsafe)`                      |
//! | a modifier or lock key as the key, whatever the modifiers        | `rejected(unsafe)`                      |
//! | a virtual terminal switch or the chord of a `[binds]` entry      | `rejected(reserved)`                    |
//! | the chord of another active grab, of any application            | `rejected(taken)`                       |
//! | the chord of an IPC connection's runtime bind                    | `rejected(taken)`                       |
//! | anything else                                                    | `registered(canonical, description)`    |
//!
//! Skarn always wins: its own bindings and the virtual terminal switches come first, and a
//! config reload that gives a grab's chord to `[binds]` takes it from the grab for good
//! ([`ShortcutGrabs::revalidate`], `rejected(reserved)`). Conflicts are never resolved silently,
//! and two grabs never share a chord, so a key press belongs to one grab at most.
//!
//! A conflict is chord equality. Two different chords can still meet on one key where the
//! layout makes them the same key (`Super+Shift+1` and `Super+Shift+exclam` on a US layout);
//! the keyboard filter then gives the press to `[binds]` first, and between grabs to the one
//! registered first.
//!
//! # Held keys
//!
//! A key that presses a grab's chord holds the grab down until the key comes up: the grab gets
//! `activated` when it goes down and `deactivated` when it comes up, both with the key event's
//! CLOCK_MONOTONIC time. Neither the press nor the release reaches the focused client, even when
//! the grab went away in between. Two keys that make the same chord (two keys with the same
//! keysym) activate the grab once, and it comes up with the last of them.
//!
//! When Skarn stops delivering keys while a grab is down, the grab is let go of at once, and the
//! key's release, whenever it comes, is still swallowed without a second `deactivated`:
//!
//! * [`ShortcutGrabs::release_all`]: the session went to another virtual terminal, or one of
//!   Skarn's dialogs took the keyboard.
//! * [`ShortcutGrabs::revalidate`]: `[binds]` took the chord; `deactivated` comes before
//!   `rejected`, so an application's push-to-talk does not stay on.
//! * [`ShortcutGrabs::remove`]: the portal destroyed the grab, which gets nothing (the protocol
//!   says so: the portal knows).
//!
//! A key pressed again that never came up lost its release (keys that come up while the session
//! is on another virtual terminal are never reported), so it counts as released first.
//!
//! # Objects
//!
//! The registry only keeps books; the events go out through [`GrabObject`], which is the
//! `skarn_shortcut_v1` itself in Skarn and a recorder in the tests.

use std::time::Duration;

use skarn_protocols::portal::v1::server::skarn_shortcut_v1::{RejectReason, SkarnShortcutV1};
use smithay::{
    input::keyboard::{Keycode, Keysym, ModifiersState},
    reexports::wayland_server::{backend::ObjectId, Resource},
};
use tracing::info;

use crate::config::{parse_chord, Action, Chord, Keybind};

/// Where a grab's events go: its `skarn_shortcut_v1`, or a recorder in the tests.
pub trait GrabObject {
    /// How the registry tells grabs apart.
    type Id: Clone + PartialEq + std::fmt::Debug;

    /// The grab's id.
    fn grab_id(&self) -> Self::Id;

    /// The grab's chord went down at `time` (CLOCK_MONOTONIC).
    fn send_activated(&self, time: Duration);

    /// The grab's chord came up, or Skarn stopped delivering it, at `time` (CLOCK_MONOTONIC).
    fn send_deactivated(&self, time: Duration);

    /// The grab is not, or no longer, active.
    fn send_rejected(&self, reason: RejectReason);
}

impl GrabObject for SkarnShortcutV1 {
    type Id = ObjectId;

    fn grab_id(&self) -> ObjectId {
        self.id()
    }

    fn send_activated(&self, time: Duration) {
        let (sec_hi, sec_lo, nsec) = split_time(time);
        // Skarn has no xdg_activation_v1 yet. Once it has, a token for the grab's application
        // is made here, so that the application may raise its window.
        self.activated(sec_hi, sec_lo, nsec, None);
    }

    fn send_deactivated(&self, time: Duration) {
        let (sec_hi, sec_lo, nsec) = split_time(time);
        self.deactivated(sec_hi, sec_lo, nsec);
    }

    fn send_rejected(&self, reason: RejectReason) {
        self.rejected(reason);
    }
}

/// A time as the protocol sends it: `tv_sec_hi`, `tv_sec_lo`, `tv_nsec`.
fn split_time(time: Duration) -> (u32, u32, u32) {
    let secs = time.as_secs();
    ((secs >> 32) as u32, secs as u32, time.subsec_nanos())
}

/// One application shortcut the portal registered.
#[derive(Debug)]
pub struct Grab<G = SkarnShortcutV1> {
    /// Where its events go.
    pub resource: G,
    /// The application, as xdg-desktop-portal names it: `""` for an application that is not
    /// sandboxed, which is an application like any other here.
    pub app_id: String,
    /// The application's name for the shortcut.
    pub shortcut_id: String,
    /// What presses it.
    pub chord: Chord,
    /// False once rejected: the grab matches nothing and keeps its chord from nobody until the
    /// portal destroys it.
    pub active: bool,
}

/// A key that pressed a grab's chord and has not come up yet.
#[derive(Debug)]
struct Held<Id> {
    keycode: Keycode,
    /// The grab it pressed.
    grab: Id,
    /// Whether the key still holds the grab down: false once Skarn let go of the grab without
    /// the key coming up, or when the grab was gone or inactive at the press. Its release is
    /// swallowed either way.
    down: bool,
}

/// What a chord collides with, for the shortcuts dialog's warning.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Conflict {
    /// A `[binds]` entry, by what it does in the config's words (`reload-config`, `spawn kitty`).
    Skarn(String),
    /// A virtual terminal switch ([`Chord::vt_switch`] says which).
    VtSwitch,
    /// An active grab of another application, or of the same one for a shortcut the dialog does
    /// not replace.
    App { app_id: String, shortcut_id: String },
}

/// A chord an IPC connection holds as a runtime bind ([`crate::ipc::binds`]): no grab may have
/// it, as no runtime bind may have a grab's.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClientChord {
    pub chord: Chord,
    /// The program holding it, for the shortcuts dialog's warning.
    pub owner: String,
    /// The bind's description.
    pub description: String,
}

/// Every global shortcut grab and the keys holding them down (see the [module docs](self)).
#[derive(Debug)]
pub struct ShortcutGrabs<G: GrabObject = SkarnShortcutV1> {
    /// In the order they were registered.
    grabs: Vec<Grab<G>>,
    held: Vec<Held<G::Id>>,
    /// The runtime binds' chords, which the IPC keeps up to date.
    client_chords: Vec<ClientChord>,
}

impl<G: GrabObject> Default for ShortcutGrabs<G> {
    fn default() -> Self {
        ShortcutGrabs {
            grabs: Vec::new(),
            held: Vec::new(),
            client_chords: Vec::new(),
        }
    }
}

impl<G: GrabObject> ShortcutGrabs<G> {
    /// Whether `trigger` may become a grab now, for `register_shortcut`: the chord it is, to
    /// answer `registered` with, or why not (see the [module docs](self)). The same application
    /// cannot have a chord twice either.
    pub fn validate(&self, trigger: &str, binds: &[Keybind]) -> Result<Chord, RejectReason> {
        let chord = parse_chord(trigger).map_err(|_| RejectReason::Invalid)?;
        if !chord.is_safe() {
            return Err(RejectReason::Unsafe);
        }
        match self.find_conflict(&chord, binds, None) {
            None => Ok(chord),
            Some(Conflict::App { .. }) => Err(RejectReason::Taken),
            Some(Conflict::Skarn(_) | Conflict::VtSwitch) => Err(RejectReason::Reserved),
        }
    }

    /// What `chord` collides with, for the shortcuts dialog: a virtual terminal switch, then
    /// `[binds]`, then the active grabs but those the dialog replaces: the grabs of `app_id`, the
    /// application the dialog assigns shortcuts to, whose shortcut is one of the dialog's `rows`
    /// (the portal destroys them before it registers what the user chose). The application's
    /// other grabs, shortcuts another of its sessions bound, stay, so they collide as any other
    /// application's do: [`ShortcutGrabs::validate`] would answer `rejected(taken)`.
    pub fn conflict(&self, chord: &Chord, binds: &[Keybind], app_id: &str, rows: &[&str]) -> Option<Conflict> {
        self.find_conflict(chord, binds, Some((app_id, rows)))
    }

    fn find_conflict(&self, chord: &Chord, binds: &[Keybind], replaced: Option<(&str, &[&str])>) -> Option<Conflict> {
        if let Some(conflict) = reserved(chord, binds) {
            return Some(conflict);
        }
        // A runtime bind reads to the application as another application's shortcut.
        if let Some(client) = self.client_chords.iter().find(|client| client.chord == *chord) {
            return Some(Conflict::App {
                app_id: client.owner.clone(),
                shortcut_id: client.description.clone(),
            });
        }
        let replaced = |grab: &Grab<G>| {
            replaced.is_some_and(|(app_id, rows)| grab.app_id == app_id && rows.contains(&grab.shortcut_id.as_str()))
        };
        self.grabs
            .iter()
            .find(|grab| grab.active && grab.chord == *chord && !replaced(grab))
            .map(|grab| Conflict::App {
                app_id: grab.app_id.clone(),
                shortcut_id: grab.shortcut_id.clone(),
            })
    }

    /// Adds a grab on the chord [`ShortcutGrabs::validate`] accepted, which the caller then
    /// answers with `registered`.
    pub fn add(&mut self, resource: G, app_id: String, shortcut_id: String, chord: Chord) {
        self.grabs.push(Grab {
            resource,
            app_id,
            shortcut_id,
            chord,
            active: true,
        });
    }

    /// The portal destroyed the grab `id`. A key holding it gets no `deactivated`, and its
    /// release is still swallowed.
    pub fn remove(&mut self, id: &G::Id) {
        self.grabs.retain(|grab| grab.resource.grab_id() != *id);
        for held in self.held.iter_mut().filter(|held| held.grab == *id) {
            held.down = false;
        }
    }

    /// The IPC's runtime binds are on `chords` now: grabs are refused them from here on
    /// (`rejected(taken)`). A runtime bind is never registered on an active grab's chord, so no
    /// grab has to go.
    pub fn set_client_chords(&mut self, chords: Vec<ClientChord>) {
        self.client_chords = chords;
    }

    /// The runtime binds' chords, for the shortcuts dialog.
    pub fn client_chords(&self) -> impl Iterator<Item = &ClientChord> {
        self.client_chords.iter()
    }

    /// Every grab, in the order they were registered.
    pub fn iter(&self) -> impl Iterator<Item = &Grab<G>> {
        self.grabs.iter()
    }

    /// For the keyboard filter: the grab a key press with these modifiers and keysyms presses,
    /// if any (the inputs of [`Chord::matches`]).
    pub fn match_press(&self, mods: &ModifiersState, raw_latin: Option<Keysym>, modified: Keysym) -> Option<G::Id> {
        self.grabs
            .iter()
            .find(|grab| grab.active && grab.chord.matches(mods, raw_latin, modified))
            .map(|grab| grab.resource.grab_id())
    }

    /// For the keyboard filter: whether `keycode` pressed a grab's chord and has not come up,
    /// so that its release belongs to the grab and is swallowed ([`ShortcutGrabs::release`]).
    pub fn holds(&self, keycode: Keycode) -> bool {
        self.held.iter().any(|held| held.keycode == keycode)
    }

    /// `keycode` pressed the chord of `grab` ([`ShortcutGrabs::match_press`]) at `now`: the grab
    /// gets `activated` unless another key holds it down already.
    pub fn press(&mut self, keycode: Keycode, grab: G::Id, now: Duration) {
        // A key pressed again that never came up lost its release.
        self.release(keycode, now);
        let target = self
            .grabs
            .iter()
            .find(|candidate| candidate.active && candidate.resource.grab_id() == grab);
        if let Some(target) = target {
            if !self.is_down(&grab) {
                target.resource.send_activated(now);
            }
        }
        let down = target.is_some();
        self.held.push(Held { keycode, grab, down });
    }

    /// `keycode` came up at `now`. The grab it held down gets `deactivated`, unless another key
    /// still holds it or Skarn let go of it already. True when the release is the grab's and
    /// the client must not see it.
    pub fn release(&mut self, keycode: Keycode, now: Duration) -> bool {
        let Some(index) = self.held.iter().position(|held| held.keycode == keycode) else {
            return false;
        };
        let held = self.held.remove(index);
        if held.down && !self.is_down(&held.grab) {
            if let Some(grab) = self.grabs.iter().find(|grab| grab.resource.grab_id() == held.grab) {
                grab.resource.send_deactivated(now);
            }
        }
        true
    }

    /// Skarn stops delivering keys (the session went to another virtual terminal, or one of its
    /// dialogs took the keyboard): every grab held down gets `deactivated` at `now`. The keys'
    /// releases are still swallowed when they come.
    pub fn release_all(&mut self, now: Duration) {
        for grab in &self.grabs {
            if self.is_down(&grab.resource.grab_id()) {
                grab.resource.send_deactivated(now);
            }
        }
        for held in &mut self.held {
            held.down = false;
        }
    }

    /// The config was reloaded: every active grab whose chord `[binds]` uses now gets
    /// `rejected(reserved)` and becomes inert, after `deactivated` at `now` if it is held down.
    /// Grabs never take a chord back from `[binds]`: a rejected grab stays rejected when the
    /// binding goes again, and the portal may register the trigger anew.
    pub fn revalidate(&mut self, binds: &[Keybind], now: Duration) {
        for grab in self.grabs.iter_mut().filter(|grab| grab.active) {
            if reserved(&grab.chord, binds).is_none() {
                continue;
            }
            let id = grab.resource.grab_id();
            let mut down = false;
            for held in self.held.iter_mut().filter(|held| held.grab == id && held.down) {
                held.down = false;
                down = true;
            }
            if down {
                grab.resource.send_deactivated(now);
            }
            info!(
                app_id = grab.app_id,
                shortcut_id = grab.shortcut_id,
                trigger = grab.chord.canonical(),
                "a global shortcut's trigger is one of Skarn's key bindings now, the grab is rejected"
            );
            grab.resource.send_rejected(RejectReason::Reserved);
            grab.active = false;
        }
    }

    /// Whether a key holds the grab `id` down.
    fn is_down(&self, id: &G::Id) -> bool {
        self.held.iter().any(|held| held.down && held.grab == *id)
    }
}

/// Skarn's own use of `chord`, if it has one: a virtual terminal switch or a `[binds]` entry.
fn reserved(chord: &Chord, binds: &[Keybind]) -> Option<Conflict> {
    if chord.is_vt_switch() {
        return Some(Conflict::VtSwitch);
    }
    binds
        .iter()
        .find(|bind| bind.chord() == *chord)
        .map(|bind| Conflict::Skarn(describe_action(&bind.action)))
}

/// A `[binds]` action in the config's words, for the shortcuts dialog's warning ("Used by
/// Skarn: reload-config"), so the user finds the entry in their config.
fn describe_action(action: &Action) -> String {
    let name = action.name();
    if let Action::Spawn { command, .. } = action {
        return format!("{name} {command}");
    }
    // The action and its primary field's value, as the short form writes it: `vt 2`,
    // `toggle-hdr DP-1`, `focus-workspace 3`.
    let value = action.to_value();
    let primary = Action::primary_field(name).and_then(|field| value.get(name)?.get(field));
    match primary {
        Some(serde_json::Value::String(text)) => format!("{name} {text}"),
        Some(other) => format!("{name} {other}"),
        None => name.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, rc::Rc};

    use super::*;
    use crate::config::{parse_keybind, Command};

    /// An event a [`Recorder`] was sent.
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Sent {
        Activated(Duration),
        Deactivated(Duration),
        Rejected(RejectReason),
    }

    /// A grab object that writes down what it is sent, with its id, into a log it shares.
    #[derive(Debug)]
    struct Recorder {
        id: u32,
        log: Rc<RefCell<Vec<(u32, Sent)>>>,
    }

    impl GrabObject for Recorder {
        type Id = u32;

        fn grab_id(&self) -> u32 {
            self.id
        }

        fn send_activated(&self, time: Duration) {
            self.log.borrow_mut().push((self.id, Sent::Activated(time)));
        }

        fn send_deactivated(&self, time: Duration) {
            self.log.borrow_mut().push((self.id, Sent::Deactivated(time)));
        }

        fn send_rejected(&self, reason: RejectReason) {
            self.log.borrow_mut().push((self.id, Sent::Rejected(reason)));
        }
    }

    /// Grabs with recorders, and the `[binds]` they are checked against.
    struct Harness {
        grabs: ShortcutGrabs<Recorder>,
        log: Rc<RefCell<Vec<(u32, Sent)>>>,
        binds: Vec<Keybind>,
        next_id: u32,
    }

    impl Harness {
        fn new(binds: &[(&str, Action)]) -> Self {
            Harness {
                grabs: ShortcutGrabs::default(),
                log: Rc::default(),
                binds: binds
                    .iter()
                    .map(|(chord, action)| parse_keybind(chord, action.clone()).unwrap())
                    .collect(),
                next_id: 1,
            }
        }

        /// Registers `trigger` for `app` as `register_shortcut` does: the grab's id, or why not.
        fn register(&mut self, app: &str, shortcut: &str, trigger: &str) -> Result<u32, RejectReason> {
            let chord = self.grabs.validate(trigger, &self.binds)?;
            let id = self.next_id;
            self.next_id += 1;
            let recorder = Recorder {
                id,
                log: self.log.clone(),
            };
            self.grabs.add(recorder, app.into(), shortcut.into(), chord);
            Ok(id)
        }

        /// What was sent since the last call.
        fn sent(&self) -> Vec<(u32, Sent)> {
            self.log.borrow_mut().drain(..).collect()
        }

        /// Whether the grab `id` is registered and active.
        fn active(&self, id: u32) -> bool {
            self.grabs.iter().any(|grab| grab.resource.id == id && grab.active)
        }
    }

    fn mods(logo: bool, ctrl: bool, alt: bool, shift: bool) -> ModifiersState {
        ModifiersState {
            logo,
            ctrl,
            alt,
            shift,
            ..ModifiersState::default()
        }
    }

    fn ctrl_alt() -> ModifiersState {
        mods(false, true, true, false)
    }

    fn ms(millis: u64) -> Duration {
        Duration::from_millis(millis)
    }

    const KEY_R: Keycode = Keycode::new(27);
    const KEY_T: Keycode = Keycode::new(28);
    const KEY_P: Keycode = Keycode::new(33);

    #[test]
    fn triggers_are_checked_in_order() {
        let mut h = Harness::new(&[
            ("Super+Return", Action::spawn(Command::Shell("kitty".into()))),
            ("Super+Shift+R", Action::ReloadConfig {}),
        ]);
        let invalid = ["", "Ctrl+", "Hyper+r", "Ctrl+NoSuchKey", "CTRL+NUM+KP_1", "Ctrl+Alt+\0"];
        for trigger in invalid {
            assert_eq!(
                h.grabs.validate(trigger, &h.binds),
                Err(RejectReason::Invalid),
                "{trigger:?}"
            );
        }
        // Keys that type, bare or with Shift only.
        for trigger in ["r", "Shift+r", "SHIFT+a", "space", "Shift+Return", "KP_1", "Escape"] {
            assert_eq!(
                h.grabs.validate(trigger, &h.binds),
                Err(RejectReason::Unsafe),
                "{trigger:?}"
            );
        }
        // Modifier and lock keys, whatever the modifiers: the grab would swallow every press of
        // the modifier, and clients would lose it or keep it stuck.
        for trigger in [
            "CTRL+Control_L",
            "ALT+Alt_L",
            "LOGO+Super_L",
            "ALT+SHIFT+Shift_L",
            "CTRL+Caps_Lock",
            "CTRL+ISO_Level3_Shift",
            "ALT+ISO_Next_Group",
            "CTRL+Num_Lock",
            "Super+Ctrl+Alt+Shift+Hyper_R",
        ] {
            assert_eq!(
                h.grabs.validate(trigger, &h.binds),
                Err(RejectReason::Unsafe),
                "{trigger:?}"
            );
        }
        // Skarn's own: a virtual terminal switch and [binds], in either spelling. The safety
        // check comes first, and the chord is what counts, not how it is written.
        for trigger in [
            "Ctrl+Alt+F2",
            "XF86Switch_VT_3",
            "LOGO+Return",
            "super+shift+r",
            "Mod4+Shift+R",
        ] {
            assert_eq!(
                h.grabs.validate(trigger, &h.binds),
                Err(RejectReason::Reserved),
                "{trigger:?}"
            );
        }

        // The XDG spelling is registered in Skarn's canonical form.
        let chord = h.grabs.validate("CTRL+ALT+r", &h.binds).unwrap();
        assert_eq!(
            (chord.canonical(), chord.describe()),
            ("Ctrl+Alt+r".into(), "Ctrl+Alt+R".into())
        );
        // Keys that type nothing need no modifier.
        for trigger in [
            "F13",
            "Shift+F5",
            "XF86AudioMute",
            "Print",
            "Pause",
            "Scroll_Lock",
            "Shift+Print",
        ] {
            assert!(h.grabs.validate(trigger, &h.binds).is_ok(), "{trigger:?}");
        }
        // Ctrl+Alt+Shift+F2 is F2 to xkb, not a switch.
        assert!(h.grabs.validate("Ctrl+Alt+Shift+F2", &h.binds).is_ok());
        assert!(h.sent().is_empty(), "validating sends nothing");

        // A chord belongs to one grab: any other application's, or the same one's.
        let obs = h.register("com.obsproject.Studio", "record", "CTRL+ALT+r").unwrap();
        assert_eq!(
            h.register("org.example.Other", "mute", "Ctrl+Alt+R"),
            Err(RejectReason::Taken)
        );
        assert_eq!(
            h.register("com.obsproject.Studio", "stream", "ctrl+alt+r"),
            Err(RejectReason::Taken)
        );
        assert_eq!(h.register("", "record", "Alt+Ctrl+r"), Err(RejectReason::Taken));
        // Another chord is free.
        h.register("org.example.Other", "mute", "Ctrl+Alt+m").unwrap();
        // Until the grab is destroyed.
        h.grabs.remove(&obs);
        h.register("org.example.Other", "record", "Ctrl+Alt+r").unwrap();
        assert!(h.sent().is_empty());
    }

    #[test]
    fn conflicts_name_what_has_the_chord() {
        let mut h = Harness::new(&[
            (
                "Super+Return",
                Action::spawn(Command::Argv(vec!["kitty".into(), "-1".into()])),
            ),
            ("Super+Shift+R", Action::ReloadConfig {}),
            ("Super+F3", Action::vt(3)),
        ]);
        let chord = |trigger: &str| parse_chord(trigger).unwrap();
        h.register("com.obsproject.Studio", "record", "Ctrl+Alt+r").unwrap();
        h.register("", "mute", "Ctrl+Alt+m").unwrap();

        // The dialog's rows, whichever application it is for.
        let rows = ["record", "mute"];
        let conflict =
            |h: &Harness, trigger: &str, app_id: &str| h.grabs.conflict(&chord(trigger), &h.binds, app_id, &rows);
        assert_eq!(conflict(&h, "Ctrl+Alt+F2", "x"), Some(Conflict::VtSwitch));
        assert_eq!(conflict(&h, "Super+Ctrl+Alt+F12", "x"), Some(Conflict::VtSwitch));
        assert_eq!(
            conflict(&h, "LOGO+SHIFT+r", "x"),
            Some(Conflict::Skarn("reload-config".into()))
        );
        assert_eq!(
            conflict(&h, "Super+Return", "x"),
            Some(Conflict::Skarn("spawn kitty -1".into()))
        );
        assert_eq!(conflict(&h, "Super+F3", "x"), Some(Conflict::Skarn("vt 3".into())));
        let obs = Conflict::App {
            app_id: "com.obsproject.Studio".into(),
            shortcut_id: "record".into(),
        };
        assert_eq!(conflict(&h, "Ctrl+Alt+R", "org.example.Other"), Some(obs.clone()));
        // The grabs of the dialog's own rows do not conflict: the dialog's answer replaces them.
        assert_eq!(conflict(&h, "Ctrl+Alt+R", "com.obsproject.Studio"), None);
        // The application's other grabs do: they are shortcuts of another of its sessions, which
        // stay, and registering the chord again would be refused as taken.
        for rows in [&["stream"][..], &[]] {
            assert_eq!(
                h.grabs
                    .conflict(&chord("Ctrl+Alt+R"), &h.binds, "com.obsproject.Studio", rows),
                Some(obs.clone()),
                "{rows:?}"
            );
        }
        assert_eq!(
            h.register("com.obsproject.Studio", "stream", "Ctrl+Alt+r"),
            Err(RejectReason::Taken)
        );
        // An application without an id is one application, not a wildcard.
        let host = Conflict::App {
            app_id: String::new(),
            shortcut_id: "mute".into(),
        };
        assert_eq!(conflict(&h, "Ctrl+Alt+m", "com.obsproject.Studio"), Some(host));
        assert_eq!(conflict(&h, "Ctrl+Alt+m", ""), None);
        assert_eq!(conflict(&h, "Super+Alt+x", "x"), None);
        // Nor does safety: the dialog refuses unsafe chords on its own.
        assert_eq!(conflict(&h, "Shift+a", "x"), None);
    }

    #[test]
    fn a_held_chord_is_activated_once_and_deactivated_on_release() {
        let mut h = Harness::new(&[]);
        let record = h.register("com.obsproject.Studio", "record", "Ctrl+Alt+r").unwrap();
        let talk = h.register("org.mumble.Mumble", "talk", "Super+t").unwrap();

        // Only the exact modifiers match; Caps Lock and Num Lock do not matter.
        assert_eq!(
            h.grabs.match_press(&ctrl_alt(), Some(Keysym::r), Keysym::r),
            Some(record)
        );
        let locked = ModifiersState {
            caps_lock: true,
            num_lock: true,
            ..ctrl_alt()
        };
        assert_eq!(h.grabs.match_press(&locked, Some(Keysym::r), Keysym::R), Some(record));
        assert_eq!(
            h.grabs
                .match_press(&mods(false, true, true, true), Some(Keysym::r), Keysym::R),
            None
        );
        assert_eq!(
            h.grabs
                .match_press(&mods(false, true, false, false), Some(Keysym::r), Keysym::r),
            None
        );
        assert_eq!(h.grabs.match_press(&ctrl_alt(), Some(Keysym::t), Keysym::t), None);
        // A non-latin layout presses it through its latin fallback.
        assert_eq!(
            h.grabs.match_press(&ctrl_alt(), Some(Keysym::r), Keysym::Cyrillic_ka),
            Some(record)
        );

        h.grabs.press(KEY_R, record, ms(1000));
        assert!(h.grabs.holds(KEY_R));
        assert!(!h.grabs.holds(KEY_T));
        h.grabs.press(KEY_T, talk, ms(1001));
        assert_eq!(
            h.sent(),
            [(record, Sent::Activated(ms(1000))), (talk, Sent::Activated(ms(1001)))]
        );

        assert!(h.grabs.release(KEY_R, ms(1250)));
        assert!(!h.grabs.holds(KEY_R));
        assert_eq!(h.sent(), [(record, Sent::Deactivated(ms(1250)))]);
        // Its second release, and a key that pressed no chord, are the client's.
        assert!(!h.grabs.release(KEY_R, ms(1260)));
        assert!(!h.grabs.release(KEY_P, ms(1270)));
        assert!(h.grabs.release(KEY_T, ms(1300)));
        assert_eq!(h.sent(), [(talk, Sent::Deactivated(ms(1300)))]);
    }

    #[test]
    fn two_keys_with_one_chord_hold_the_grab_until_both_are_up() {
        let mut h = Harness::new(&[]);
        let record = h.register("com.obsproject.Studio", "record", "Ctrl+Alt+r").unwrap();
        h.grabs.press(KEY_R, record, ms(10));
        h.grabs.press(KEY_P, record, ms(20));
        assert_eq!(h.sent(), [(record, Sent::Activated(ms(10)))]);
        assert!(h.grabs.release(KEY_R, ms(30)));
        assert!(h.sent().is_empty(), "the other key still holds it");
        assert!(h.grabs.release(KEY_P, ms(40)));
        assert_eq!(h.sent(), [(record, Sent::Deactivated(ms(40)))]);
    }

    #[test]
    fn a_key_pressed_again_lost_its_release() {
        let mut h = Harness::new(&[]);
        let record = h.register("com.obsproject.Studio", "record", "Ctrl+Alt+r").unwrap();
        h.grabs.press(KEY_R, record, ms(10));
        h.grabs.press(KEY_R, record, ms(20));
        assert_eq!(
            h.sent(),
            [
                (record, Sent::Activated(ms(10))),
                (record, Sent::Deactivated(ms(20))),
                (record, Sent::Activated(ms(20))),
            ]
        );
        assert!(h.grabs.release(KEY_R, ms(30)));
        assert_eq!(h.sent(), [(record, Sent::Deactivated(ms(30)))]);
        assert!(!h.grabs.holds(KEY_R));
    }

    #[test]
    fn release_all_lets_go_now_and_swallows_the_releases_later() {
        let mut h = Harness::new(&[]);
        let record = h.register("com.obsproject.Studio", "record", "Ctrl+Alt+r").unwrap();
        let talk = h.register("org.mumble.Mumble", "talk", "Super+t").unwrap();
        h.register("org.mumble.Mumble", "mute", "Super+m").unwrap();
        h.grabs.press(KEY_R, record, ms(10));
        h.grabs.press(KEY_P, record, ms(11));
        h.grabs.press(KEY_T, talk, ms(12));
        h.sent();

        // A dialog took the keyboard: one deactivated per grab held down, none for the others.
        h.grabs.release_all(ms(20));
        assert_eq!(
            h.sent(),
            [(record, Sent::Deactivated(ms(20))), (talk, Sent::Deactivated(ms(20)))]
        );
        h.grabs.release_all(ms(21));
        assert!(h.sent().is_empty(), "nothing is held down any more");

        // The keys come up later: their releases stay away from the client, and send nothing.
        assert!(h.grabs.holds(KEY_R) && h.grabs.holds(KEY_P) && h.grabs.holds(KEY_T));
        assert!(h.grabs.release(KEY_R, ms(30)));
        assert!(h.grabs.release(KEY_T, ms(31)));
        assert!(h.sent().is_empty());

        // The grabs still work.
        h.grabs.press(KEY_T, talk, ms(40));
        assert!(h.grabs.release(KEY_T, ms(50)));
        assert_eq!(
            h.sent(),
            [(talk, Sent::Activated(ms(40))), (talk, Sent::Deactivated(ms(50)))]
        );
        // The key whose release never came is released by its next press, without events.
        h.grabs.press(KEY_P, record, ms(60));
        assert_eq!(h.sent(), [(record, Sent::Activated(ms(60)))]);
    }

    #[test]
    fn a_destroyed_grab_gets_nothing_but_its_release_is_swallowed() {
        let mut h = Harness::new(&[]);
        let record = h.register("com.obsproject.Studio", "record", "Ctrl+Alt+r").unwrap();
        h.grabs.press(KEY_R, record, ms(10));
        h.sent();
        h.grabs.remove(&record);
        assert_eq!(h.grabs.iter().count(), 0);
        assert!(h.grabs.release(KEY_R, ms(20)));
        assert!(h.sent().is_empty());
        assert_eq!(h.grabs.match_press(&ctrl_alt(), Some(Keysym::r), Keysym::r), None);

        // A press that matched a grab destroyed before it was handled is swallowed as well.
        let talk = h.register("org.mumble.Mumble", "talk", "Super+t").unwrap();
        h.grabs.remove(&talk);
        h.grabs.press(KEY_T, talk, ms(30));
        assert!(h.grabs.holds(KEY_T));
        assert!(h.grabs.release(KEY_T, ms(40)));
        assert!(h.sent().is_empty());
    }

    #[test]
    fn a_reload_takes_chords_back_for_binds() {
        let mut h = Harness::new(&[]);
        let record = h.register("com.obsproject.Studio", "record", "Ctrl+Alt+r").unwrap();
        let talk = h.register("org.mumble.Mumble", "talk", "Super+t").unwrap();
        let mute = h.register("org.mumble.Mumble", "mute", "Super+m").unwrap();
        h.grabs.press(KEY_T, talk, ms(10));
        h.sent();

        // Nothing changed.
        h.grabs.revalidate(&h.binds, ms(15));
        assert!(h.sent().is_empty());

        // The reloaded config binds two of the chords, in its own spelling.
        h.binds = vec![
            parse_keybind("Ctrl+Alt+R", Action::CycleWindow {}).unwrap(),
            parse_keybind("Super+T", Action::spawn(Command::Shell("kitty".into()))).unwrap(),
            parse_keybind("Super+Shift+E", Action::EXIT).unwrap(),
        ];
        h.grabs.revalidate(&h.binds, ms(20));
        assert_eq!(
            h.sent(),
            [
                (record, Sent::Rejected(RejectReason::Reserved)),
                // Held down: deactivated first, so the application does not think it still is.
                (talk, Sent::Deactivated(ms(20))),
                (talk, Sent::Rejected(RejectReason::Reserved)),
            ]
        );
        assert!(!h.active(record) && !h.active(talk) && h.active(mute));
        // Rejected grabs match nothing and get nothing more, not even when the binding goes
        // again, and they keep their chord from nobody.
        assert_eq!(h.grabs.match_press(&ctrl_alt(), Some(Keysym::r), Keysym::r), None);
        assert!(h.grabs.release(KEY_T, ms(30)), "the release of the swallowed press");
        h.grabs.revalidate(&h.binds, ms(40));
        h.binds.clear();
        h.grabs.revalidate(&h.binds, ms(50));
        assert!(h.sent().is_empty());
        assert!(!h.active(record) && !h.active(talk));
        h.register("org.example.Other", "talk", "Super+t").unwrap();
    }

    #[test]
    fn times_are_split_as_the_protocol_sends_them() {
        assert_eq!(split_time(Duration::new(0x1_0000_0002, 5)), (1, 2, 5));
        assert_eq!(split_time(Duration::new(1_234, 999_999_999)), (0, 1_234, 999_999_999));
        assert_eq!(split_time(Duration::ZERO), (0, 0, 0));
    }

    #[test]
    fn actions_are_described_in_the_configs_words() {
        assert_eq!(describe_action(&Action::EXIT), "exit");
        assert_eq!(
            describe_action(&Action::ToggleFullscreen {}),
            "toggle-fullscreen"
        );
        assert_eq!(
            describe_action(&Action::RestoreWindow { id: None }),
            "restore-window"
        );
        assert_eq!(
            describe_action(&Action::StopSharing {}),
            "stop-sharing"
        );
        assert_eq!(
            describe_action(&Action::spawn(Command::Shell("kitty -1".into()))),
            "spawn kitty -1"
        );
        assert_eq!(describe_action(&Action::vt(2)), "vt 2");
        assert_eq!(describe_action(&Action::toggle_hdr(skarn_ipc::OutputRef::Name("DP-1".into()))), "toggle-hdr DP-1");
    }
}
