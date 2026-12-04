//! Wheel and swipe bindings, and the touchpad gestures applications get.
//!
//! **Gestures for applications.** Swipes, pinches and holds of a touchpad go to the client under
//! the pointer by `zwp_pointer_gestures_v1`, as motion and buttons do: a pinch zooms a picture, a
//! swipe turns a page. Skarn keeps none of them but the swipes it has a binding for.
//!
//! **Trigger chords.** Two more kinds of `[binds]` chord beside keys and mouse buttons
//! ([`crate::pointer_binds`]), which run any action a key can:
//!
//! - `Super+WheelUp`, `WheelDown`, `WheelLeft`, `WheelRight`: one notch of a wheel (or as much
//!   scrolling of a touchpad, [`CONTINUOUS_STEP`]) with the modifiers held. At least one modifier
//!   is needed, since a bare wheel is every scroll the user makes. Each notch runs the action
//!   once, so there are no bind flags.
//! - `Swipe3Left`, `Swipe3Right`, `Swipe3Up`, `Swipe3Down` and the same with `4`: three or four
//!   fingers moved together across a touchpad, with or without modifiers. The action runs when
//!   the fingers have travelled `[input.touchpad] swipe_distance`; with `repeat = true` it runs
//!   again for each further distance, without it once per direction until the fingers turn back
//!   or lift.
//!
//! Skarn's defaults are `Swipe3Left` and `Swipe3Right`, to the workspace to the right and to the
//! left (the fingers push the workspaces along, as on a phone). A swipe with as many fingers as
//! any binding has is Skarn's whole, in every direction: an application that saw the begin of a
//! swipe and then nothing would wait for it for ever. Swipes with a finger count nothing is bound
//! to, pinches and holds are the applications'.
//!
//! Like pointer bindings, these stand back for the lock screen, Skarn's dialogs, every grab and a
//! surface that inhibits shortcuts, and synthetic input never fires them.

use smithay::{
    backend::input::{
        Event, GestureBeginEvent as _, GestureEndEvent as _, GesturePinchUpdateEvent as _,
        GestureSwipeUpdateEvent as _, InputBackend,
    },
    input::{
        keyboard::{Keysym, ModifiersState},
        pointer::{
            GestureHoldBeginEvent, GestureHoldEndEvent, GesturePinchBeginEvent, GesturePinchEndEvent,
            GesturePinchUpdateEvent, GestureSwipeBeginEvent, GestureSwipeEndEvent, GestureSwipeUpdateEvent,
        },
    },
    utils::SERIAL_COUNTER,
};
use tracing::{debug, error};

use crate::{
    config::{default_bind_table, parse_modifiers, Action, BindFlags, BindOrigin, BindValue, Chord, Config},
    hooks::ActivityKind,
    input::InputSource,
    pointer_binds::{split_chord, BindProblem},
    state::Skarn,
};

/// How much scrolling without notches (two fingers on a touchpad, in libinput's pixels) is one
/// notch of a wheel for a wheel binding. A wheel's own notch is 15.
pub const CONTINUOUS_STEP: f64 = 45.0;

/// A wheel that rests this long (ms) starts its next notch from nothing.
const WHEEL_REST_MS: u32 = 600;

/// The most runs of an action one event gives, whatever it claims to have scrolled.
const MAX_STEPS: u32 = 8;

/// The range of `[input.touchpad] swipe_distance`, in libinput's units of pointer motion.
pub const SWIPE_DISTANCE_RANGE: (f64, f64) = (20.0, 2000.0);

/// Where a wheel turns or fingers go.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Direction {
    Left,
    Right,
    Up,
    Down,
}

impl Direction {
    const ALL: [(Direction, &'static str); 4] = [
        (Direction::Left, "Left"),
        (Direction::Right, "Right"),
        (Direction::Up, "Up"),
        (Direction::Down, "Down"),
    ];

    fn name(self) -> &'static str {
        Self::ALL.iter().find(|(direction, _)| *direction == self).map_or("?", |(_, name)| name)
    }

    /// The direction of a movement along one axis: positive is right and down, as libinput and
    /// the screen have it.
    fn of(horizontal: bool, amount: f64) -> Direction {
        match (horizontal, amount < 0.0) {
            (true, true) => Direction::Left,
            (true, false) => Direction::Right,
            (false, true) => Direction::Up,
            (false, false) => Direction::Down,
        }
    }
}

/// What a trigger chord waits for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Trigger {
    /// A notch of a wheel.
    Wheel(Direction),
    /// `fingers` (3 or 4) fingers moved together.
    Swipe { fingers: u8, direction: Direction },
}

impl Trigger {
    /// The key of a chord: `WheelUp`, `Swipe3Left`.
    pub fn name(self) -> String {
        match self {
            Trigger::Wheel(direction) => format!("Wheel{}", direction.name()),
            Trigger::Swipe { fingers, direction } => format!("Swipe{fingers}{}", direction.name()),
        }
    }
}

/// The trigger `name` spells (`WheelUp`, `swipe3left`: any case), if it spells one.
pub fn trigger_named(name: &str) -> Option<Trigger> {
    let name = name.trim().to_ascii_lowercase();
    let direction = |rest: &str| {
        Direction::ALL
            .iter()
            .find(|(_, spelt)| spelt.eq_ignore_ascii_case(rest))
            .map(|(direction, _)| *direction)
    };
    if let Some(rest) = name.strip_prefix("wheel") {
        return direction(rest).map(Trigger::Wheel);
    }
    let rest = name.strip_prefix("swipe")?;
    let fingers = match rest.as_bytes().first()? {
        b'3' => 3,
        b'4' => 4,
        _ => return None,
    };
    direction(&rest[1..]).map(|direction| Trigger::Swipe { fingers, direction })
}

/// A trigger chord: modifiers, as key chords have them, and a wheel's notch or a swipe.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TriggerChord {
    pub logo: bool,
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub trigger: Trigger,
}

impl TriggerChord {
    /// The spelling for people, `--check-config` and the IPC: the modifiers in the order Super,
    /// Ctrl, Alt, Shift, then the trigger (`Super+WheelUp`).
    pub fn describe(&self) -> String {
        let modifiers = [
            (self.logo, "Super"),
            (self.ctrl, "Ctrl"),
            (self.alt, "Alt"),
            (self.shift, "Shift"),
        ];
        let mut spelled: Vec<String> = modifiers
            .into_iter()
            .filter(|(held, _)| *held)
            .map(|(_, name)| name.to_owned())
            .collect();
        spelled.push(self.trigger.name());
        spelled.join("+")
    }

    /// Whether `mods` are the chord's, exactly, as for key chords; the locks are ignored.
    fn held(&self, mods: &Held) -> bool {
        *mods == Held { logo: self.logo, ctrl: self.ctrl, alt: self.alt, shift: self.shift }
    }
}

/// The four chord modifiers that are down.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Held {
    pub logo: bool,
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
}

impl From<&ModifiersState> for Held {
    fn from(mods: &ModifiersState) -> Held {
        Held { logo: mods.logo, ctrl: mods.ctrl, alt: mods.alt, shift: mods.shift }
    }
}

/// A compiled wheel or swipe binding.
#[derive(Clone, Debug, PartialEq)]
pub struct TriggerBind {
    pub chord: TriggerChord,
    pub action: Action,
    /// A swipe's: run again for each further `swipe_distance`.
    pub repeat: bool,
    /// Skarn's default or the config's, for `--check-config`.
    pub origin: BindOrigin,
}

/// Whether `chord`'s key is a wheel's notch or a swipe, which makes it a trigger chord whether or
/// not the rest of it is right.
pub fn is_trigger_chord(chord: &str) -> bool {
    trigger_named(split_chord(chord).1).is_some()
}

/// Parses a trigger chord (`"Super+WheelUp"`, `"Swipe3Left"`): `None` when `chord`'s key is
/// neither a wheel's notch nor a swipe, else the chord or why it is wrong.
pub fn parse_trigger_chord(chord: &str) -> Option<Result<TriggerChord, String>> {
    let (modifiers, key) = split_chord(chord);
    let trigger = trigger_named(key)?;
    let mut parsed = Chord {
        logo: false,
        ctrl: false,
        alt: false,
        shift: false,
        keysym: Keysym::NoSymbol,
    };
    if let Err(err) = parse_modifiers(chord, modifiers, &mut parsed) {
        return Some(Err(err));
    }
    if matches!(trigger, Trigger::Wheel(_)) && !(parsed.logo || parsed.ctrl || parsed.alt || parsed.shift) {
        return Some(Err(format!(
            "chord {chord:?}: a wheel needs at least one modifier (\"Super+{key}\"), or every scroll would be Skarn's"
        )));
    }
    Some(Ok(TriggerChord {
        logo: parsed.logo,
        ctrl: parsed.ctrl,
        alt: parsed.alt,
        shift: parsed.shift,
        trigger,
    }))
}

/// The rules of a `[binds]` entry on a trigger chord, checked when the config is parsed: `None`
/// when `chord` is none. A trigger chord takes any action a key does, so not the two that hold a
/// mouse button; a wheel takes no bind flags (each notch runs the action), a swipe `repeat` only.
pub fn check_trigger_bind(chord: &str, value: &BindValue) -> Option<Result<(), BindProblem>> {
    let parsed = match parse_trigger_chord(chord)? {
        Ok(parsed) => parsed,
        Err(err) => return Some(Err(BindProblem::Chord(err))),
    };
    let BindValue::Bind { action, flags } = value else {
        return Some(Ok(()));
    };
    if action.pointer_only() {
        return Some(Err(BindProblem::Value(format!(
            "`{}` is for mouse buttons only (\"Super+MouseLeft\"), not {chord:?}",
            action.name()
        ))));
    }
    let allowed = match parsed.trigger {
        Trigger::Wheel(_) => BindFlags::default(),
        Trigger::Swipe { .. } => BindFlags { repeat: flags.repeat, ..BindFlags::default() },
    };
    if *flags != allowed {
        return Some(Err(BindProblem::Value(match parsed.trigger {
            Trigger::Wheel(_) => format!(
                "{chord:?} is a wheel: every notch runs the action, and repeat, on, when-locked and \
                 when-inhibited are for key bindings"
            ),
            Trigger::Swipe { .. } => {
                format!("{chord:?} is a swipe: it takes repeat, while on, when-locked and when-inhibited are for key bindings")
            }
        })));
    }
    Some(Ok(()))
}

/// The trigger binds of the entries of `table` with `origin`, merged over `binds` chord by chord
/// as [`crate::pointer_binds`] merges its own: an entry replaces the bind of its chord, `"none"`
/// removes it. Entries [`check_trigger_bind`] refuses are logged and skipped (a parsed config
/// has none).
fn merge(binds: &mut Vec<TriggerBind>, table: &std::collections::BTreeMap<String, BindValue>, origin: BindOrigin) {
    for (spelt, value) in table {
        let chord = match parse_trigger_chord(spelt) {
            None => continue,
            Some(Ok(chord)) => chord,
            Some(Err(err)) => {
                error!("ignoring binding: {err}");
                continue;
            }
        };
        if let Some(Err(BindProblem::Chord(err) | BindProblem::Value(err))) = check_trigger_bind(spelt, value) {
            error!("ignoring binding: {err}");
            continue;
        }
        let bind = match value {
            BindValue::Unbind => None,
            BindValue::Bind { action, flags } => Some(TriggerBind {
                chord,
                action: action.clone(),
                repeat: flags.repeat,
                origin,
            }),
        };
        let existing = binds.iter().position(|bound| bound.chord == chord);
        match (existing, bind) {
            (Some(index), Some(bind)) => binds[index] = bind,
            (Some(index), None) => {
                binds.remove(index);
            }
            (None, Some(bind)) => binds.push(bind),
            (None, None) => debug!("[binds] unbinds {spelt:?}, which had no bind"),
        }
    }
}

/// Wheel and swipe bindings compiled from a config: Skarn's defaults (unless `[general]
/// default_binds = false`) with the trigger chords of `[binds]` merged over them.
pub fn compile_trigger_binds(config: &Config) -> Vec<TriggerBind> {
    let mut binds = Vec::new();
    if config.general.default_binds {
        merge(&mut binds, default_bind_table(), BindOrigin::Default);
    }
    merge(&mut binds, &config.binds, BindOrigin::Config);
    binds
}

/// What a wheel has turned towards its next notch, per axis.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct WheelTrack {
    horizontal: f64,
    vertical: f64,
    /// When it last turned (ms, the events' clock).
    last: u32,
}

impl WheelTrack {
    /// The wheel turned along one axis at `time`: by `v120` 120ths of a notch if it has notches,
    /// else by `amount` pixels ([`CONTINUOUS_STEP`] of which are one). Returns the direction and
    /// how many whole notches that completes; what is left over counts towards the next, unless
    /// the wheel turns back or rests first.
    pub fn turn(&mut self, horizontal: bool, amount: f64, v120: Option<f64>, time: u32) -> Option<(Direction, u32)> {
        let notches = match v120 {
            Some(v120) if v120 != 0.0 => v120 / 120.0,
            _ => amount / CONTINUOUS_STEP,
        };
        if notches == 0.0 || !notches.is_finite() {
            return None;
        }
        if time.wrapping_sub(self.last) > WHEEL_REST_MS {
            (self.horizontal, self.vertical) = (0.0, 0.0);
        }
        self.last = time;
        let sum = if horizontal { &mut self.horizontal } else { &mut self.vertical };
        if (*sum < 0.0) != (notches < 0.0) {
            *sum = 0.0;
        }
        *sum += notches;
        let whole = sum.abs().floor();
        if whole < 1.0 {
            return None;
        }
        *sum -= whole.copysign(*sum);
        Some((Direction::of(horizontal, notches), (whole as u32).min(MAX_STEPS)))
    }
}

/// A swipe Skarn keeps: how far the fingers are towards the next run of a binding.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SwipeTrack {
    pub fingers: u8,
    /// The modifiers held when the fingers came down: the chord of the whole swipe.
    pub held: Held,
    x: f64,
    y: f64,
    /// The direction that last ran, for the bindings that do not repeat.
    last: Option<Direction>,
}

impl SwipeTrack {
    pub fn new(fingers: u8, held: Held) -> SwipeTrack {
        SwipeTrack { fingers, held, x: 0.0, y: 0.0, last: None }
    }

    /// The fingers moved by (`dx`, `dy`): the directions in which they completed `distance`,
    /// each with whether it is the one that ran last (a binding without `repeat` then waits).
    /// Only the axis they travel along counts; what they wander across it is forgotten with
    /// every step, so that a swipe to the left is not also one upwards.
    pub fn moved(&mut self, dx: f64, dy: f64, distance: f64) -> Vec<(Direction, bool)> {
        let mut steps = Vec::new();
        if !(dx.is_finite() && dy.is_finite() && distance > 0.0) {
            return steps;
        }
        self.x += dx;
        self.y += dy;
        while steps.len() < MAX_STEPS as usize {
            let horizontal = self.x.abs() >= self.y.abs();
            let along = if horizontal { self.x } else { self.y };
            if along.abs() < distance {
                break;
            }
            let direction = Direction::of(horizontal, along);
            if horizontal {
                self.x -= distance.copysign(along);
                self.y = 0.0;
            } else {
                self.y -= distance.copysign(along);
                self.x = 0.0;
            }
            steps.push((direction, self.last == Some(direction)));
            self.last = Some(direction);
        }
        steps
    }
}

/// What the gestures in progress have got to.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct GestureTracks {
    pub wheel: WheelTrack,
    /// The swipe Skarn keeps, between its begin and its end.
    pub swipe: Option<SwipeTrack>,
}

/// The binding of `trigger` with exactly `held` down.
fn bind_of<'a>(binds: &'a [TriggerBind], held: &Held, trigger: Trigger) -> Option<&'a TriggerBind> {
    binds.iter().find(|bind| bind.chord.trigger == trigger && bind.chord.held(held))
}

impl Skarn {
    /// The modifiers held, if the wheel and swipe bindings may fire now: not while the session
    /// is locked, a dialog of Skarn's is up, anything is grabbed or the focused surface inhibits
    /// shortcuts (a virtual machine wants its `Super` + wheel).
    fn trigger_binds_held(&self) -> Option<Held> {
        if self.trigger_binds.is_empty() {
            return None;
        }
        let keyboard = self.seat.get_keyboard()?;
        if self.is_locked() || self.ui.is_modal() || self.pointer.is_grabbed() || keyboard.is_grabbed() {
            return None;
        }
        if self.shortcuts_inhibited() {
            return None;
        }
        Some(Held::from(&keyboard.modifier_state()))
    }

    /// A physical scroll, before it goes to a client: `(amount, v120)` along each axis at `time`.
    /// With the modifiers of a wheel binding held, each notch in a bound direction runs its
    /// action, and `true` says the scroll is Skarn's: no client sees it.
    pub(crate) fn wheel_bind_turn(&mut self, horizontal: (f64, Option<f64>), vertical: (f64, Option<f64>), time: u32) -> bool {
        let Some(held) = self.trigger_binds_held() else {
            return false;
        };
        let wheels = |bind: &TriggerBind| matches!(bind.chord.trigger, Trigger::Wheel(_)) && bind.chord.held(&held);
        if !self.trigger_binds.iter().any(wheels) {
            return false;
        }
        let mut taken = false;
        for (is_horizontal, (amount, v120)) in [(true, horizontal), (false, vertical)] {
            if amount == 0.0 && v120.unwrap_or(0.0) == 0.0 {
                continue;
            }
            let towards = Direction::of(is_horizontal, if amount != 0.0 { amount } else { v120.unwrap_or(0.0) });
            let Some(bind) = bind_of(&self.trigger_binds, &held, Trigger::Wheel(towards)).cloned() else {
                continue;
            };
            taken = true;
            let Some((_, steps)) = self.gestures.wheel.turn(is_horizontal, amount, v120, time) else {
                continue;
            };
            debug!(chord = bind.chord.describe(), action = bind.action.name(), steps, "wheel binding");
            for _ in 0..steps {
                self.run_bind(&bind.action, InputSource::Physical);
            }
        }
        if taken {
            self.on_user_activity(ActivityKind::Pointer);
        }
        taken
    }

    /// `fingers` came down together to swipe: whether the swipe is Skarn's, which it is when a
    /// binding with the modifiers held has that many fingers (see the [module docs](self)).
    pub(crate) fn swipe_bind_begin(&mut self, fingers: u32) -> bool {
        self.gestures.swipe = self.trigger_binds_held().and_then(|held| {
            let fingers = u8::try_from(fingers).ok()?;
            let bound = |bind: &TriggerBind| {
                matches!(bind.chord.trigger, Trigger::Swipe { fingers: of, .. } if of == fingers) && bind.chord.held(&held)
            };
            self.trigger_binds.iter().any(bound).then(|| SwipeTrack::new(fingers, held))
        });
        self.gestures.swipe.is_some()
    }

    /// The fingers of a swipe moved by (`dx`, `dy`): `false` when the swipe is not Skarn's, else
    /// the bindings of the directions they completed `[input.touchpad] swipe_distance` in run.
    pub(crate) fn swipe_bind_update(&mut self, dx: f64, dy: f64) -> bool {
        let Some(mut track) = self.gestures.swipe else {
            return false;
        };
        let steps = track.moved(dx, dy, self.config.input.touchpad.swipe_distance);
        self.gestures.swipe = Some(track);
        for (direction, again) in steps {
            let trigger = Trigger::Swipe { fingers: track.fingers, direction };
            let Some(bind) = bind_of(&self.trigger_binds, &track.held, trigger).cloned() else {
                continue;
            };
            if again && !bind.repeat {
                continue;
            }
            debug!(chord = bind.chord.describe(), action = bind.action.name(), "swipe binding");
            self.run_bind(&bind.action, InputSource::Physical);
        }
        true
    }

    /// The fingers of a swipe lifted: whether the swipe was Skarn's.
    pub(crate) fn swipe_bind_end(&mut self) -> bool {
        self.gestures.swipe.take().is_some()
    }

    pub(crate) fn on_gesture_swipe_begin<B: InputBackend>(&mut self, event: B::GestureSwipeBeginEvent) {
        self.on_user_activity(ActivityKind::Pointer);
        let fingers = event.fingers();
        if self.swipe_bind_begin(fingers) {
            return;
        }
        let pointer = self.pointer.clone();
        pointer.gesture_swipe_begin(
            self,
            &GestureSwipeBeginEvent {
                serial: SERIAL_COUNTER.next_serial(),
                time: event.time(),
                fingers,
            },
        );
    }

    pub(crate) fn on_gesture_swipe_update<B: InputBackend>(&mut self, event: B::GestureSwipeUpdateEvent) {
        self.on_user_activity(ActivityKind::Pointer);
        let delta = event.delta();
        if self.swipe_bind_update(delta.x, delta.y) {
            return;
        }
        let pointer = self.pointer.clone();
        pointer.gesture_swipe_update(self, &GestureSwipeUpdateEvent { time: event.time(), delta });
    }

    pub(crate) fn on_gesture_swipe_end<B: InputBackend>(&mut self, event: B::GestureSwipeEndEvent) {
        if self.swipe_bind_end() {
            return;
        }
        let pointer = self.pointer.clone();
        pointer.gesture_swipe_end(
            self,
            &GestureSwipeEndEvent {
                serial: SERIAL_COUNTER.next_serial(),
                time: event.time(),
                cancelled: event.cancelled(),
            },
        );
    }

    pub(crate) fn on_gesture_pinch_begin<B: InputBackend>(&mut self, event: B::GesturePinchBeginEvent) {
        self.on_user_activity(ActivityKind::Pointer);
        let pointer = self.pointer.clone();
        pointer.gesture_pinch_begin(
            self,
            &GesturePinchBeginEvent {
                serial: SERIAL_COUNTER.next_serial(),
                time: event.time(),
                fingers: event.fingers(),
            },
        );
    }

    pub(crate) fn on_gesture_pinch_update<B: InputBackend>(&mut self, event: B::GesturePinchUpdateEvent) {
        self.on_user_activity(ActivityKind::Pointer);
        let pointer = self.pointer.clone();
        pointer.gesture_pinch_update(
            self,
            &GesturePinchUpdateEvent {
                time: event.time(),
                delta: event.delta(),
                scale: event.scale(),
                rotation: event.rotation(),
            },
        );
    }

    pub(crate) fn on_gesture_pinch_end<B: InputBackend>(&mut self, event: B::GesturePinchEndEvent) {
        let pointer = self.pointer.clone();
        pointer.gesture_pinch_end(
            self,
            &GesturePinchEndEvent {
                serial: SERIAL_COUNTER.next_serial(),
                time: event.time(),
                cancelled: event.cancelled(),
            },
        );
    }

    pub(crate) fn on_gesture_hold_begin<B: InputBackend>(&mut self, event: B::GestureHoldBeginEvent) {
        self.on_user_activity(ActivityKind::Pointer);
        let pointer = self.pointer.clone();
        pointer.gesture_hold_begin(
            self,
            &GestureHoldBeginEvent {
                serial: SERIAL_COUNTER.next_serial(),
                time: event.time(),
                fingers: event.fingers(),
            },
        );
    }

    pub(crate) fn on_gesture_hold_end<B: InputBackend>(&mut self, event: B::GestureHoldEndEvent) {
        let pointer = self.pointer.clone();
        pointer.gesture_hold_end(
            self,
            &GestureHoldEndEvent {
                serial: SERIAL_COUNTER.next_serial(),
                time: event.time(),
                cancelled: event.cancelled(),
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::parse;

    fn chord(text: &str) -> TriggerChord {
        parse_trigger_chord(text).expect("a trigger chord").expect("that parses")
    }

    #[test]
    fn triggers_are_spelt_in_any_case_and_keys_and_buttons_are_not_triggers() {
        assert_eq!(trigger_named("WheelUp"), Some(Trigger::Wheel(Direction::Up)));
        assert_eq!(trigger_named(" wheelleft "), Some(Trigger::Wheel(Direction::Left)));
        let swipe = |fingers, direction| Some(Trigger::Swipe { fingers, direction });
        assert_eq!(trigger_named("Swipe3Left"), swipe(3, Direction::Left));
        assert_eq!(trigger_named("SWIPE4DOWN"), swipe(4, Direction::Down));
        for other in ["Wheel", "WheelIn", "Swipe2Left", "Swipe5Up", "Swipe3", "Swipe", "MouseLeft", "Up", "w", ""] {
            assert_eq!(trigger_named(other), None, "{other}");
            assert!(parse_trigger_chord(&format!("Super+{other}")).is_none(), "{other}");
        }
        // Every trigger reads back from its own name.
        for (direction, _) in Direction::ALL {
            for trigger in [
                Trigger::Wheel(direction),
                Trigger::Swipe { fingers: 3, direction },
                Trigger::Swipe { fingers: 4, direction },
            ] {
                assert_eq!(trigger_named(&trigger.name()), Some(trigger));
            }
        }
    }

    #[test]
    fn a_wheel_needs_a_modifier_and_a_swipe_does_not() {
        assert_eq!(
            chord("ctrl+super+wheeldown"),
            TriggerChord { logo: true, ctrl: true, alt: false, shift: false, trigger: Trigger::Wheel(Direction::Down) }
        );
        assert_eq!(chord("ctrl+super+wheeldown").describe(), "Super+Ctrl+WheelDown");
        assert_eq!(chord("Swipe3Left").describe(), "Swipe3Left");
        assert_eq!(chord("Shift+swipe4up").describe(), "Shift+Swipe4Up");
        let bare = parse_trigger_chord("WheelUp").unwrap().unwrap_err();
        assert!(bare.contains("at least one modifier"), "{bare}");
        assert!(parse_trigger_chord("Hyper+WheelUp").unwrap().is_err());
        assert!(is_trigger_chord("Nonsense+Swipe3Left"), "its key makes it one, right or not");
        assert!(!is_trigger_chord("Super+Left"));
    }

    #[test]
    fn the_file_takes_key_actions_on_triggers_and_says_what_is_wrong() {
        let config = parse(
            "[binds]\n\"Super+WheelUp\" = { focus-workspace = \"r-1\" }\n\
             \"Swipe4Up\" = { toggle-fullscreen = {}, repeat = true }\n\"Swipe3Left\" = \"none\"\n",
        )
        .unwrap();
        let binds = compile_trigger_binds(&config);
        let spelt: Vec<(String, bool, &str)> = binds
            .iter()
            .map(|bind| (bind.chord.describe(), bind.repeat, bind.origin.as_str()))
            .collect();
        assert_eq!(
            spelt,
            [
                ("Swipe3Right".to_string(), false, "default"),
                ("Super+WheelUp".to_string(), false, "config"),
                ("Swipe4Up".to_string(), true, "config"),
            ],
            "the default to the left is unbound, the one to the right stays"
        );
        // The key bindings and the pointer bindings leave them alone.
        assert!(crate::config::compile_binds(&config).iter().all(|bind| !bind.chord().describe().contains("Wheel")));
        assert_eq!(crate::pointer_binds::compile_pointer_binds(&config).len(), 2);

        for (wrong, says) in [
            ("\"WheelUp\" = \"exit\"", "at least one modifier"),
            ("\"Super+WheelUp\" = \"move-window-interactive\"", "for mouse buttons only"),
            ("\"Swipe3Up\" = \"resize-window-interactive\"", "for mouse buttons only"),
            ("\"Super+WheelUp\" = { exit = {}, repeat = true }", "is a wheel"),
            ("\"Swipe3Up\" = { exit = {}, when-locked = true }", "is a swipe"),
            ("\"Swipe3Up\" = { exit = {}, on = \"release\" }", "is a swipe"),
        ] {
            let error = parse(&format!("[binds]\n{wrong}\n")).unwrap_err();
            assert!(error.contains(says), "{wrong}: {error}");
            assert!(error.starts_with("line 2, column "), "{error}");
        }
    }

    #[test]
    fn the_defaults_swipe_between_workspaces_and_can_be_switched_off() {
        let defaults = compile_trigger_binds(&Config::default());
        let to = |workspace: &str| Action::from_value(serde_json::json!({ "focus-workspace": workspace })).unwrap();
        let spelt: Vec<(String, Action)> = defaults
            .iter()
            .map(|bind| (bind.chord.describe(), bind.action.clone()))
            .collect();
        // The fingers push the workspaces along: to the left brings the one to the right.
        assert_eq!(
            spelt,
            [("Swipe3Left".to_string(), to("r+1")), ("Swipe3Right".to_string(), to("r-1"))]
        );
        assert!(defaults.iter().all(|bind| !bind.repeat && bind.origin == BindOrigin::Default));
        let none = parse("[general]\ndefault_binds = false\n").unwrap();
        assert!(compile_trigger_binds(&none).is_empty());
    }

    #[test]
    fn a_wheel_counts_notches_and_forgets_a_part_when_it_turns_or_rests() {
        let mut wheel = WheelTrack::default();
        // A wheel with notches: one each.
        assert_eq!(wheel.turn(false, 15.0, Some(120.0), 1000), Some((Direction::Down, 1)));
        assert_eq!(wheel.turn(false, -15.0, Some(-120.0), 1010), Some((Direction::Up, 1)));
        assert_eq!(wheel.turn(true, 30.0, Some(240.0), 1020), Some((Direction::Right, 2)));
        // A wheel with finer steps: four quarters are one notch.
        for time in [1100, 1110, 1120] {
            assert_eq!(wheel.turn(false, 3.75, Some(30.0), time), None);
        }
        assert_eq!(wheel.turn(false, 3.75, Some(30.0), 1130), Some((Direction::Down, 1)));
        // Turned back, or left to rest, a part of a notch is forgotten.
        assert_eq!(wheel.turn(false, 11.0, Some(90.0), 1200), None);
        assert_eq!(wheel.turn(false, -11.0, Some(-90.0), 1210), None);
        assert_eq!(wheel.turn(false, -11.0, Some(-90.0), 1220), Some((Direction::Up, 1)));
        assert_eq!(wheel.turn(false, 11.0, Some(90.0), 2000), None);
        assert_eq!(wheel.turn(false, 11.0, Some(90.0), 2000 + WHEEL_REST_MS + 1), None);
        // Two fingers on a touchpad have no notches: so many pixels are one.
        let mut pad = WheelTrack::default();
        assert_eq!(pad.turn(true, -CONTINUOUS_STEP / 2.0, None, 10), None);
        assert_eq!(pad.turn(true, -CONTINUOUS_STEP / 2.0, None, 20), Some((Direction::Left, 1)));
        // Nothing, and what is no number, is no turn; a wild event is capped.
        assert_eq!(pad.turn(true, 0.0, None, 30), None);
        assert_eq!(pad.turn(true, f64::NAN, None, 30), None);
        assert_eq!(pad.turn(false, 1e9, None, 40), Some((Direction::Down, MAX_STEPS)));
    }

    #[test]
    fn a_swipe_steps_along_its_own_axis_and_says_when_it_repeats() {
        let mut swipe = SwipeTrack::new(3, Held::default());
        // Short of the distance: nothing yet.
        assert_eq!(swipe.moved(-60.0, 5.0, 100.0), []);
        // Past it: once, and what the fingers wandered upwards is forgotten.
        assert_eq!(swipe.moved(-60.0, 30.0, 100.0), [(Direction::Left, false)]);
        assert_eq!(swipe.moved(0.0, 80.0, 100.0), [], "the 35 from before no longer count");
        // On in the same direction: a repeat. Back: the other direction, which is new.
        let mut swipe = SwipeTrack::new(3, Held::default());
        assert_eq!(swipe.moved(-100.0, 0.0, 100.0), [(Direction::Left, false)]);
        assert_eq!(swipe.moved(-100.0, 0.0, 100.0), [(Direction::Left, true)]);
        assert_eq!(swipe.moved(100.0, 0.0, 100.0), [(Direction::Right, false)]);
        assert_eq!(swipe.moved(-100.0, 0.0, 100.0), [(Direction::Left, false)]);
        // One long movement is several steps, the later ones repeats; up and down as well.
        let mut swipe = SwipeTrack::new(4, Held::default());
        assert_eq!(swipe.moved(3.0, 250.0, 100.0), [(Direction::Down, false), (Direction::Down, true)]);
        assert_eq!(swipe.moved(0.0, -160.0, 100.0), [(Direction::Up, false)]);
        // Nonsense moves nothing.
        assert_eq!(swipe.moved(f64::NAN, 0.0, 100.0), []);
        assert_eq!(swipe.moved(500.0, 0.0, 0.0), []);
    }

    /// The shown workspace of the one output.
    fn shown(harness: &crate::input::seat_tests::Harness) -> String {
        let set = &harness.state.workspaces.set;
        let slot = &set.outputs()[0];
        set.get(slot.active).unwrap().reference().to_string()
    }

    #[test]
    fn swipes_and_the_wheel_run_their_bindings_on_a_whole_compositor() {
        use crate::input::seat_tests::{Harness, Watchdog};
        use smithay::backend::input::KeyState;
        const KEY_SUPER_L: u32 = 133;
        let _watchdog = Watchdog::new("the wheel and swipe bindings");
        let Some(mut harness) = Harness::new() else {
            return;
        };
        harness.add_output("A", (1920, 1080), (0, 0));
        let config = parse(
            "[general]\npanel = false\n[input.touchpad]\nswipe_distance = 100.0\n\
             [binds]\n\"Super+WheelDown\" = { focus-workspace = \"r+1\" }\n\
             \"Super+WheelUp\" = { focus-workspace = \"r-1\" }\n\
             \"Swipe4Down\" = { focus-workspace = \"r+1\", repeat = true }\n",
        )
        .unwrap();
        harness.state.config = config.clone();
        harness.state.apply_input_config(&config);
        assert_eq!(shown(&harness), "1");

        // Three fingers to the left: the workspace to the right, once however far they go on.
        assert!(harness.state.swipe_bind_begin(3));
        assert!(harness.state.swipe_bind_update(-60.0, 0.0));
        assert_eq!(shown(&harness), "1", "short of the distance");
        assert!(harness.state.swipe_bind_update(-60.0, 4.0));
        assert_eq!(shown(&harness), "2");
        assert!(harness.state.swipe_bind_update(-150.0, 0.0));
        assert_eq!(shown(&harness), "2", "the default does not repeat");
        // Back to the right in the same swipe (past where they were, and a distance on): the
        // workspace to the left.
        assert!(harness.state.swipe_bind_update(200.0, 0.0));
        assert_eq!(shown(&harness), "1");
        // Up is not bound: the swipe is Skarn's all the same, and does nothing.
        assert!(harness.state.swipe_bind_update(0.0, -300.0));
        assert_eq!(shown(&harness), "1");
        assert!(harness.state.swipe_bind_end());
        assert!(!harness.state.swipe_bind_end(), "it is over");
        assert!(!harness.state.swipe_bind_update(-500.0, 0.0), "and nothing moves without a begin");
        assert_eq!(shown(&harness), "1");

        // Four fingers down, with repeat: a workspace for each distance.
        assert!(harness.state.swipe_bind_begin(4));
        assert!(harness.state.swipe_bind_update(0.0, 250.0));
        assert_eq!(shown(&harness), "3");
        assert!(harness.state.swipe_bind_end());
        // Two fingers are bound to nothing: the application's.
        assert!(!harness.state.swipe_bind_begin(2));
        assert!(!harness.state.swipe_bind_update(-500.0, 0.0));
        assert_eq!(shown(&harness), "3");

        // The wheel is the applications' until Super is held.
        let notch = |amount: f64| (amount, Some(amount * 8.0));
        assert!(!harness.state.wheel_bind_turn((0.0, None), notch(-15.0), 10));
        assert_eq!(shown(&harness), "3");
        harness.key(KEY_SUPER_L, KeyState::Pressed, InputSource::Physical, true);
        assert!(harness.state.wheel_bind_turn((0.0, None), notch(-15.0), 20));
        assert_eq!(shown(&harness), "2");
        assert!(harness.state.wheel_bind_turn((0.0, None), notch(15.0), 30));
        assert_eq!(shown(&harness), "3");
        // Sideways is bound to nothing: it goes on to the application.
        assert!(!harness.state.wheel_bind_turn(notch(15.0), (0.0, None), 40));
        // With Super held, three fingers have no binding either (the defaults have no modifier).
        assert!(!harness.state.swipe_bind_begin(3));
        harness.key(KEY_SUPER_L, KeyState::Released, InputSource::Physical, true);
        assert!(!harness.state.wheel_bind_turn((0.0, None), notch(15.0), 50));

        // Without a binding no swipe is Skarn's.
        harness.state.apply_input_config(&parse("[general]\ndefault_binds = false\n").unwrap());
        assert!(!harness.state.swipe_bind_begin(3), "no binding, no swipe of Skarn's");
    }
}
