//! Pointer bindings and focus follows mouse (contract A34, 01 §4.8).
//!
//! **Pointer bindings.** A `[binds]` chord whose key is a mouse button (`MouseLeft`,
//! `MouseRight`, `MouseMiddle`, `MouseBack`, `MouseForward`) is a pointer chord
//! ([`parse_pointer_chord`]): at least one modifier and a button, bound to
//! `move-window-interactive` or `resize-window-interactive` and nothing else, which [`check_bind`]
//! enforces when the config is parsed, so a mistake is an error with its line and column rather
//! than a bind that silently does nothing. Skarn's defaults are `Super+MouseLeft` (move) and
//! `Super+MouseRight` (resize), in `DEFAULT_BINDS` beside the key defaults, and `[binds]` merges
//! over them as it does over those ([`compile_pointer_binds`]).
//!
//! A physical press that matches a pointer bind over a window ([`Skarn::pointer_bind_press`])
//! focuses and raises the window and starts the titlebar's move grab or a border's resize grab
//! (from the edges of the quarter of the frame the pointer is in, [`quarter_edges`]), held by the
//! bind's button. Neither the press nor its release reaches the client: the user was talking to
//! Skarn, and a client that saw half a click (or a click at all) would act on it. Everything that
//! owns the pointer or the keyboard at that moment wins over a bind: the lock screen, Skarn's
//! dialogs, a grab (a popup's, a drag already running) and a surface that inhibits shortcuts (a
//! virtual machine wants its `Super`). A fullscreen window is never grabbed, nor a maximized one
//! for a resize: the press goes to the client as usual. Synthetic presses (the IPC's
//! `pointer-button`, virtual pointers) never match, so a script cannot drag windows around by
//! holding a modifier.
//!
//! **Focus follows mouse** (`[input] focus_follows_mouse`, off by default: click to focus). After
//! pointer motion, the window under the pointer (its surface or its decoration) gets the keyboard
//! focus without being raised ([`Skarn::activate_window_no_raise`]); over the background or a
//! layer surface the focus stays where it was (sloppy focus), so the pointer can cross a panel or
//! the wallpaper on its way to a window without losing the one it left. Nothing changes while a
//! button is held, a grab is active, an `exclusive` layer surface (a launcher) or one of Skarn's
//! dialogs has the keyboard, or the session is locked. Only motion moves the focus: a window that
//! appears under a still pointer does not take it. A click still raises. It is independent of
//! `[workspaces] focus_follows_pointer`, which only moves the focused output (01 W10).

use smithay::{
    backend::input::ButtonState,
    desktop::Window,
    input::{keyboard::ModifiersState, pointer::ButtonEvent},
    utils::{Logical, Point, Rectangle, SERIAL_COUNTER},
};
use tracing::{debug, error};

use crate::{
    config::{default_bind_table, parse_modifiers, Action, BindFlags, BindOrigin, BindValue, Chord, Config},
    decor::PointerTarget,
    shell::ResizeEdge,
    state::Skarn,
    window as win,
    workspace::ActivationSource,
};

#[cfg(test)]
mod tests;

/// The mouse buttons a pointer chord can name, with their Linux input codes (`BTN_LEFT` …
/// `BTN_EXTRA`, `linux/input-event-codes.h`).
pub const BUTTONS: [(&str, u32); 5] = [
    ("MouseLeft", 0x110),
    ("MouseRight", 0x111),
    ("MouseMiddle", 0x112),
    ("MouseBack", 0x113),
    ("MouseForward", 0x114),
];

/// The Linux input code of the button `name` (`MouseLeft`, any case), if it names one.
pub fn button_named(name: &str) -> Option<u32> {
    BUTTONS
        .iter()
        .find(|(known, _)| known.eq_ignore_ascii_case(name.trim()))
        .map(|(_, code)| *code)
}

/// The name of the button with the Linux input code `code`, as [`BUTTONS`] spells it.
fn button_name(code: u32) -> &'static str {
    BUTTONS
        .iter()
        .find(|(_, known)| *known == code)
        .map(|(name, _)| *name)
        .unwrap_or("Mouse?")
}

/// A pointer chord: modifiers, as key chords have them, and a mouse button.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PointerChord {
    pub logo: bool,
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    /// The Linux input code of the button.
    pub button: u32,
}

impl PointerChord {
    /// The spelling for people and `--check-config`: the modifiers in the order Super, Ctrl, Alt,
    /// Shift, then the button (`Super+MouseLeft`). Two spellings of one chord have the same one.
    pub fn describe(&self) -> String {
        let modifiers = [
            (self.logo, "Super"),
            (self.ctrl, "Ctrl"),
            (self.alt, "Alt"),
            (self.shift, "Shift"),
        ];
        let mut spelled: Vec<&str> = modifiers
            .into_iter()
            .filter_map(|(held, name)| held.then_some(name))
            .collect();
        spelled.push(button_name(self.button));
        spelled.join("+")
    }

    /// Whether a press of `button` with `mods` held is the chord: the four chord modifiers must
    /// match exactly, as for key chords ([`Chord::matches`]); the locks are ignored.
    pub fn matches(&self, mods: &ModifiersState, button: u32) -> bool {
        self.button == button
            && mods.logo == self.logo
            && mods.ctrl == self.ctrl
            && mods.alt == self.alt
            && mods.shift == self.shift
    }
}

/// What a pointer bind does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PointerAction {
    /// `move-window-interactive`: the titlebar's move grab.
    Move,
    /// `resize-window-interactive`: a border's resize grab.
    Resize,
}

impl PointerAction {
    /// The pointer action `action` is, if it is one.
    pub fn from_action(action: &Action) -> Option<PointerAction> {
        match action {
            Action::MoveWindowInteractive {} => Some(PointerAction::Move),
            Action::ResizeWindowInteractive {} => Some(PointerAction::Resize),
            _ => None,
        }
    }

    /// The action as `[binds]` and the IPC spell it.
    pub fn name(self) -> &'static str {
        match self {
            PointerAction::Move => "move-window-interactive",
            PointerAction::Resize => "resize-window-interactive",
        }
    }
}

/// A compiled pointer binding.
#[derive(Clone, Debug, PartialEq)]
pub struct PointerBind {
    pub chord: PointerChord,
    pub action: PointerAction,
    /// Skarn's default or the config's, for `--check-config`.
    pub origin: BindOrigin,
}

/// The modifiers and the key of a chord, split as [`crate::config::parse_chord`] splits them.
pub(crate) fn split_chord(chord: &str) -> (&str, &str) {
    let trimmed = chord.trim();
    // `Super++` binds the `+` key: never a button.
    if trimmed.ends_with("++") || trimmed == "+" {
        return (trimmed, "plus");
    }
    match trimmed.rsplit_once('+') {
        Some((modifiers, key)) => (modifiers, key.trim()),
        None => ("", trimmed),
    }
}

/// Whether `chord` names a mouse button as its key, which makes it a pointer chord whether or
/// not the rest of it is right, or a wheel's notch or a swipe ([`crate::gestures`]): whether it
/// is no key chord, that is, which is what the key bindings ask before they parse one.
pub fn is_pointer_chord(chord: &str) -> bool {
    button_named(split_chord(chord).1).is_some() || crate::gestures::is_trigger_chord(chord)
}

/// Parses a pointer chord (`"Super+MouseLeft"`): `None` when `chord`'s key is not a mouse button
/// (a key chord), else the chord or why it is wrong. The modifiers are spelt as for key chords;
/// at least one is needed, since a bare button is every click the user makes.
pub fn parse_pointer_chord(chord: &str) -> Option<Result<PointerChord, String>> {
    let (modifiers, key) = split_chord(chord);
    let button = button_named(key)?;
    let mut parsed = Chord {
        logo: false,
        ctrl: false,
        alt: false,
        shift: false,
        keysym: smithay::input::keyboard::Keysym::NoSymbol,
    };
    if let Err(err) = parse_modifiers(chord, modifiers, &mut parsed) {
        return Some(Err(err));
    }
    if !(parsed.logo || parsed.ctrl || parsed.alt || parsed.shift) {
        return Some(Err(format!(
            "chord {chord:?}: a mouse button needs at least one modifier (\"Super+{key}\"), or every click would be \
             Skarn's"
        )));
    }
    Some(Ok(PointerChord {
        logo: parsed.logo,
        ctrl: parsed.ctrl,
        alt: parsed.alt,
        shift: parsed.shift,
        button,
    }))
}

/// What is wrong with a `[binds]` entry, and whether its chord or its value is to blame (the
/// error points at that).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BindProblem {
    Chord(String),
    Value(String),
}

/// The pointer rules of a `[binds]` entry, checked when the config is parsed: a pointer chord
/// needs a modifier and takes `move-window-interactive`, `resize-window-interactive` or `"none"`
/// without bind flags (a button neither repeats nor fires while locked), and those two actions go
/// on pointer chords only. Key chords are otherwise left to [`crate::config::compile_binds`].
pub fn check_bind(chord: &str, value: &BindValue) -> Result<(), BindProblem> {
    // A wheel's notch or a swipe has rules of its own.
    if let Some(checked) = crate::gestures::check_trigger_bind(chord, value) {
        return checked;
    }
    match parse_pointer_chord(chord) {
        Some(Err(err)) => Err(BindProblem::Chord(err)),
        Some(Ok(_)) => match value {
            BindValue::Unbind => Ok(()),
            BindValue::Bind { action, .. } if PointerAction::from_action(action).is_none() => {
                Err(BindProblem::Value(format!(
                    "{chord:?} is a mouse button: it takes \"move-window-interactive\" or \
                     \"resize-window-interactive\", not `{}`",
                    action.name()
                )))
            }
            BindValue::Bind { flags, .. } if *flags != BindFlags::default() => Err(BindProblem::Value(format!(
                "{chord:?} is a mouse button: repeat, when-locked and when-inhibited are for key bindings"
            ))),
            BindValue::Bind { .. } => Ok(()),
        },
        None => match value {
            BindValue::Bind { action, .. } if action.pointer_only() => Err(BindProblem::Value(format!(
                "`{}` is for mouse buttons only (\"Super+MouseLeft\"), not the key chord {chord:?}",
                action.name()
            ))),
            _ => Ok(()),
        },
    }
}

/// The pointer binds of the entries of `table` with `origin`, merged over `binds` chord by chord:
/// an entry replaces the bind of its chord, `"none"` removes it. Entries [`check_bind`] refuses are
/// logged and skipped (a parsed config has none).
fn merge(binds: &mut Vec<PointerBind>, table: &std::collections::BTreeMap<String, BindValue>, origin: BindOrigin) {
    for (spelt, value) in table {
        let chord = match parse_pointer_chord(spelt) {
            None => continue,
            Some(Ok(chord)) => chord,
            Some(Err(err)) => {
                error!("ignoring pointer binding: {err}");
                continue;
            }
        };
        let bind = match value {
            BindValue::Unbind => None,
            BindValue::Bind { action, .. } => match PointerAction::from_action(action) {
                Some(action) => Some(PointerBind { chord, action, origin }),
                None => {
                    error!(
                        "ignoring pointer binding {spelt:?}: `{}` is not a pointer action",
                        action.name()
                    );
                    continue;
                }
            },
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

/// Pointer bindings compiled from a config: Skarn's two defaults (unless `[general]
/// default_binds = false`) with the pointer chords of `[binds]` merged over them, as
/// [`crate::config::compile_binds`] merges key chords (contract A33, A34).
pub fn compile_pointer_binds(config: &Config) -> Vec<PointerBind> {
    let mut binds = Vec::new();
    if config.general.default_binds {
        merge(&mut binds, default_bind_table(), BindOrigin::Default);
    }
    merge(&mut binds, &config.binds, BindOrigin::Config);
    binds
}

/// The edges a resize from `pos` drags: those of the quarter of `frame` the pointer is in (the
/// top-left quarter gives the top and left edges, the bottom-right one the bottom and right
/// edges, …), so the corner nearest the pointer follows it.
pub fn quarter_edges(frame: Rectangle<i32, Logical>, pos: Point<f64, Logical>) -> ResizeEdge {
    let centre_x = f64::from(frame.loc.x) + f64::from(frame.size.w) / 2.0;
    let centre_y = f64::from(frame.loc.y) + f64::from(frame.size.h) / 2.0;
    let horizontal = if pos.x < centre_x {
        ResizeEdge::LEFT
    } else {
        ResizeEdge::RIGHT
    };
    let vertical = if pos.y < centre_y {
        ResizeEdge::TOP
    } else {
        ResizeEdge::BOTTOM
    };
    horizontal | vertical
}

/// Whether `window`'s surface holds an active keyboard shortcuts inhibitor, which keeps pointer
/// binds away from it as it keeps key binds (a virtual machine wants its `Super` + drag).
fn shortcuts_inhibited(state: &Skarn, window: &Window) -> bool {
    smithay::wayland::seat::WaylandFocus::wl_surface(window)
        .is_some_and(|surface| state.shortcuts_inhibit.inhibits(&surface))
}

impl Skarn {
    /// The window a pointer bind or focus follows mouse acts on at `location`: the one whose
    /// surface (or popup) or whose decoration is under the pointer, as a click finds it. Layer
    /// surfaces, the background, lock surfaces and override-redirect windows (X11 menus and
    /// tooltips) have none.
    fn pointer_window_at(&self, location: Point<f64, Logical>) -> Option<Window> {
        let window = match self.pointer_target(location)? {
            PointerTarget::Surface(surface, _) => {
                if self.layer_for_surface(&surface).is_some() {
                    return None;
                }
                self.window_for_surface_tree(&surface)?
            }
            PointerTarget::Decoration(window, _) => window,
            PointerTarget::Shell(_) => return None,
        };
        (!win::is_override_redirect(&window)).then_some(window)
    }

    /// A pointer button went down or up (physical input, before the focus-on-click): when a
    /// press is a pointer bind's over a window, the window is focused and raised and the bind's
    /// grab starts, and `true` says the press is Skarn's (the client never gets it, nor its
    /// release, which ends the grab). `false` leaves the event to the usual path. See the
    /// [module docs](self) for when a bind fires.
    pub(crate) fn pointer_bind_press(&mut self, button: u32, state: ButtonState, time: u32) -> bool {
        if state != ButtonState::Pressed || self.pointer_binds.is_empty() {
            return false;
        }
        let Some(keyboard) = self.seat.get_keyboard() else {
            return false;
        };
        let mods = keyboard.modifier_state();
        let Some(bind) = self
            .pointer_binds
            .iter()
            .find(|bind| bind.chord.matches(&mods, button))
            .cloned()
        else {
            return false;
        };
        // The lock screen, Skarn's dialogs and every grab (a popup menu's, a drag already
        // running, the dialogs' keyboard) keep the pointer.
        if self.is_locked() || self.ui.is_modal() || self.pointer.is_grabbed() || keyboard.is_grabbed() {
            return false;
        }
        let location = self.pointer.current_location();
        let Some(window) = self.pointer_window_at(location) else {
            return false;
        };
        if shortcuts_inhibited(self, &window) {
            return false;
        }
        if win::is_fullscreen(&window) || (bind.action == PointerAction::Resize && win::is_maximized(&window)) {
            return false;
        }
        let serial = SERIAL_COUNTER.next_serial();
        self.focus_window(&window, serial);
        match bind.action {
            PointerAction::Move => self.begin_bind_move(&window, button, location, serial),
            PointerAction::Resize => {
                let frame = self
                    .window_frame(&window)
                    .map(|(frame, _)| frame)
                    .or_else(|| self.space.element_geometry(&window));
                let Some(frame) = frame else {
                    return false;
                };
                let edges = quarter_edges(frame, location);
                self.begin_bind_resize(&window, button, location, edges, serial);
            }
        }
        if !self.pointer.is_grabbed() {
            // The window could not be grabbed after all (it is not in the space): the press
            // goes on as a click, which focuses what `focus_window` focused already.
            return false;
        }
        debug!(
            chord = bind.chord.describe(),
            action = bind.action.name(),
            title = win::title(&window),
            "pointer binding"
        );
        // The press goes through the seat all the same, so that it counts the button as held and
        // the grab sees its release; the grab holds the pointer without a focus, so no client
        // gets either.
        let pointer = self.pointer.clone();
        pointer.button(
            self,
            &ButtonEvent {
                button,
                state,
                serial,
                time: smithay::backend::input::InputTime::from_millis(time),
            },
        );
        pointer.frame(self);
        self.schedule_repaint_all();
        true
    }

    /// Focus follows mouse, after pointer motion (and after the pointer focus followed it, so the
    /// client under the pointer has both): the window under the pointer gets the keyboard focus
    /// without being raised, unless it has it already (see the [module docs](self)).
    pub(crate) fn focus_follows_mouse(&mut self) {
        if !self.config.input.focus_follows_mouse {
            return;
        }
        if self.is_locked() || self.ui.is_modal() || self.pointer.is_grabbed() || self.exclusive_layer().is_some() {
            return;
        }
        // No keyboard, or a grab (a popup menu's) holds it.
        if self.seat.get_keyboard().map_or(true, |keyboard| keyboard.is_grabbed()) {
            return;
        }
        let Some(window) = self.pointer_window_at(self.pointer.current_location()) else {
            return;
        };
        // A window with a modal dialog up hands the keyboard to the dialog: that counts as
        // having it, or every motion over the parent would focus it again.
        let target = self.modal_target(&window);
        if self
            .focused_window()
            .is_some_and(|focused| focused == target || focused == window)
        {
            return;
        }
        self.activate_window_no_raise(&window, ActivationSource::Pointer);
    }
}
