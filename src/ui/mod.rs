//! The compositor's own UI: dialogs Skarn draws itself instead of leaving them to a client, so
//! that no client can cover, imitate or answer them — the screencast (and screenshot) picker,
//! the global shortcuts dialog and the colour picker xdg-desktop-portal-skarn asks for (see
//! [`crate::portal`]), and the Alt+Tab window switcher ([`switcher`]) — and the indicator that
//! shows while the screen is shared ([`indicator`]).
//!
//! What the UI shows is drawn by
//! [`overlay_elements`](crate::backend::overlay::overlay_elements), in front of every client on
//! every output, and never appears in a screen capture. The dialogs take their fonts, text,
//! icons and glyphs from [`crate::decor`], so they follow `[decorations]`; the pointer shape
//! they want goes into [`Skarn::ui_cursor`](crate::state::Skarn::ui_cursor).
//!
//! The dialogs are built with a small retained widget kit ([`kit`]): a dialog lays itself out
//! into a display list, and a painter turns that into render elements that stay the same from
//! frame to frame, so an idle dialog costs nothing to redraw. Every string they show is in
//! [`strings`]. `skarn --ui-preview` ([`preview`]) renders sample dialogs offscreen, checks them
//! and writes them to PNGs, without KMS.
//!
//! # Modal dialogs
//!
//! Every dialog is system-modal. While one is up the keyboard and the pointer are its alone
//! ([`grab`]), no client has the keyboard focus, and a scrim dims every output behind it; the
//! dialog's card is drawn over the scrim on one output, its host. Only switching virtual
//! terminals and the `exit` binding still work ([`crate::input`]), so a dialog can never trap
//! the user, and Esc always cancels it.
//!
//! [`Ui`] is the modal manager. A dialog is asked for with [`Skarn::ui_open`], by the protocol
//! object that gets its answer (its [`ModalOwner`]) and the window it was asked from, if any.
//! One dialog shows at a time; the others wait in the order they came, [`MAX_MODALS`] in all,
//! and the next is refused. A dialog goes on the output that shows most of the window it was
//! asked from, else of the window the user was working in, else under the pointer, and moves
//! when that output goes away. What a dialog shows and what it does with input is the
//! [`Dialog`]'s business: the manager lays it out, paints it, and turns keys and clicks into
//! navigation between its widgets and activations of them. An application has one screencast
//! picker up or waiting at a time; another one it asks for meanwhile is refused too, so that it
//! cannot line pickers up for the user to dismiss one after another.
//!
//! From the first dialog shown to the last closed, the seat is held (a session): the keyboard
//! focus of that moment, and any focus change asked for while the dialogs are up, is applied
//! when the session ends, so the user is back where they were, or where a window that appeared
//! meanwhile asked to be.
//!
//! A dialog may be about the screen rather than a card: the colour picker ([`color_picker`])
//! dims nothing, places its card (a hint) where it covers little, shows its own pointer shape
//! everywhere, follows the pointer over every output ([`PointerSpot`]), draws there besides its
//! card, and takes clicks off its card. These are hooks of [`Dialog`], which the other dialogs
//! leave as they are. The window picker ([`pick_window`]), which the IPC's `pick-window` opens,
//! is built the same way: it outlines the window under the pointer instead of a crosshair.
//!
//! The screenshot tool goes further ([`Dialog::raw_pointer`]): it takes every button and the
//! wheel off its card as they are, with the modifiers held, draws on every output and tells the
//! manager which of them changed ([`Dialog::take_damage`]), chooses the output its card (the
//! toolbar) is on ([`Dialog::preferred_host`]), and does its work with the whole compositor
//! before it shows ([`Dialog::prepare`]: it freezes the outputs there).
//!
//! # Deferred work
//!
//! Smithay calls grab callbacks with the seat's internal lock held, and a call on the keyboard
//! or the pointer from there would deadlock. The grabs therefore only change the [`Ui`], which
//! records what that leaves to do (answers to send, the next dialog to show, the end of the
//! session, repaints, the pointer's shape) for [`Skarn::ui_apply`]. It runs right after each
//! input event ([`crate::input`]) and, for grab callbacks reached from anywhere else, from a
//! ping source, which the event loop dispatches as soon as it polls again. Nothing waits for an
//! idle callback: calloop runs one inserted while idle callbacks are dispatched only after the
//! next event.
//!
//! # Time
//!
//! While dialogs are up, a tick every [`TICK`] brings the visible one up to date with the
//! compositor (outputs, windows, titles, the live pictures of the tiles in view, see [`thumbs`]),
//! moves it off an output that went away and lets it act on time (such as ignoring clicks in the
//! first moments after it appeared). Navigation keys
//! repeat at the keyboard's rate, as they would in a client. Everything that depends on the
//! time takes it as an argument (the monotonic clock, as a [`Duration`]), so the tests run on a
//! made-up clock.

pub mod color_picker;
pub mod consent;
pub mod grab;
pub mod indicator;
mod identify;
pub mod kit;
pub mod pick_window;
pub mod picker;
pub mod preview;
pub mod screenshot;
pub mod shortcuts;
pub mod strings;
pub mod switcher;
pub mod thumbs;

use std::{
    collections::{HashMap, VecDeque},
    fmt,
    time::Duration,
};

use skarn_protocols::portal::v1::server::{
    skarn_color_picker_v1::CancelReason as ColorCancelReason, skarn_screencast_picker_v1::CancelReason,
    skarn_shortcuts_dialog_v1::CancelReason as ShortcutsCancelReason,
};
use smithay::{
    backend::{
        input::ButtonState,
        renderer::{
            element::{solid::SolidColorRenderElement, Id, Kind},
            utils::CommitCounter,
            Color32F,
        },
    },
    desktop::{find_popup_root_surface, PopupManager, Window},
    input::{
        keyboard::{xkb::keysym_to_utf32, Keycode, Keysym, KeysymHandle, ModifiersState},
        pointer::{CursorIcon, MotionEvent},
    },
    output::{Output, WeakOutput},
    reexports::{
        calloop::{
            ping::{make_ping, Ping},
            timer::{TimeoutAction, Timer},
        },
        wayland_server::backend::ObjectId,
    },
    utils::{Buffer, IsAlive, Logical, Physical, Point, Rectangle, Scale, Size, SERIAL_COUNTER},
};
use tracing::{debug, warn};

use self::{
    consent::ConsentOutcome,
    grab::{UiKeyboardGrab, UiPointerGrab},
    kit::{
        centred,
        nav::{self, Direction, NavKey},
        paint::{Painter, ThumbImage, ThumbSource},
        Frame, Theme, ThumbKey, WidgetId, WidgetState,
    },
};
use crate::{
    backend::render_elements::{ColorManaged, SkarnRenderElement},
    capture::{geometry::SourceGeometry, CaptureState},
    color::{ImageDescription, OutputColorState},
    config::Chord,
    decor::Decorations,
    ipc::{ConnId, JobId},
    render::VulkanRenderer,
    screenshot::{annotate::Annotation, FinishAction, ScreenshotId},
    state::{KeyboardFocusTarget, Skarn},
};

/// The most dialogs there are at once, the visible one and those waiting; the next one asked
/// for is refused (`unavailable`), so no application can pile dialogs up without end.
pub const MAX_MODALS: usize = 8;

/// How often the visible dialog is brought up to date while dialogs are up.
pub const TICK: Duration = Duration::from_millis(250);

/// Two clicks on one widget closer together than this are a double click.
pub const DOUBLE_CLICK: Duration = Duration::from_millis(400);

/// The Linux input code of the left mouse button, the one that operates dialogs.
const BTN_LEFT: u32 = 0x110;

// ---- what dialogs answer --------------------------------------------------------------------

/// Who asked for a dialog: the protocol object that gets its answer.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ModalOwner {
    /// A `skarn_screencast_picker_v1` (a screencast or a screenshot picker).
    Picker(ObjectId),
    /// A `skarn_shortcuts_dialog_v1`.
    Shortcuts(ObjectId),
    /// A `skarn_color_picker_v1`.
    ColorPicker(ObjectId),
    /// A `skarn_remote_session_v1` that waits for the user's answer ([`consent`]).
    Remote(ObjectId),
    /// An interactive screenshot ([`crate::screenshot`]): Skarn's own, answered on the main loop.
    Screenshot(ScreenshotId),
    /// The IPC's `pick-color` or `pick-window` (`pick`) of connection `conn`, answered through
    /// its job `job` ([`crate::ipc::shot`]). The connection closing removes the dialog.
    Ipc { conn: ConnId, job: JobId, pick: IpcPick },
    /// The panel's polkit dialog for request `req` ([`crate::panel::polkit`], S2 CMP.15): Skarn's
    /// own, answered on the main loop. It answers only a cancellation; the rest of its
    /// conversation goes through the panel.
    Polkit(u64),
    /// The window switcher ([`switcher`], [`crate::switcher`]): Skarn's own, answered on the main
    /// loop. There is at most one.
    Switcher,
}

/// What an IPC dialog picks.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum IpcPick {
    /// A pixel, whose colour the IPC reads (the colour picker).
    Color,
    /// A window ([`pick_window`]).
    Window,
}

impl ModalOwner {
    /// The answer that cancels this owner's dialog for `reason`.
    pub fn cancelled(&self, reason: Cancel) -> Outcome {
        match self {
            ModalOwner::Picker(_) => Outcome::Picker(PickerOutcome::Cancel(match reason {
                Cancel::Dismissed => CancelReason::Dismissed,
                Cancel::ParentClosed => CancelReason::ParentClosed,
                Cancel::Unavailable => CancelReason::Unavailable,
            })),
            ModalOwner::Shortcuts(_) => Outcome::Shortcuts(ShortcutsOutcome::Cancel(match reason {
                // A shortcuts dialog's window only chose its output: it is never cancelled for
                // closing ([`Skarn::ui_window_closed`]), and the protocol has no reason for it.
                // Were it, nobody allowed anything, as when the user cancels.
                Cancel::Dismissed | Cancel::ParentClosed => ShortcutsCancelReason::Dismissed,
                Cancel::Unavailable => ShortcutsCancelReason::Unavailable,
            })),
            // The colour picker's window, like a shortcuts dialog's, only chose where its hint
            // goes.
            ModalOwner::ColorPicker(_) => Outcome::ColorPicker(ColorOutcome::Cancel(match reason {
                Cancel::Dismissed | Cancel::ParentClosed => ColorCancelReason::Dismissed,
                Cancel::Unavailable => ColorCancelReason::Unavailable,
            })),
            // The remote control dialog's window only chose its output too; nobody allowed
            // anything, whatever the reason.
            ModalOwner::Remote(_) => Outcome::Consent(ConsentOutcome::Deny(reason)),
            // Skarn's own: the screenshot maps the reason to its error itself.
            ModalOwner::Screenshot(_) => Outcome::Screenshot(ScreenshotOutcome::Cancel(reason)),
            // The IPC answers a pick nobody made with `null`, and one that could not be shown
            // with an error.
            ModalOwner::Ipc {
                pick: IpcPick::Color, ..
            } => Outcome::ColorPicker(ColorOutcome::Cancel(match reason {
                Cancel::Dismissed | Cancel::ParentClosed => ColorCancelReason::Dismissed,
                Cancel::Unavailable => ColorCancelReason::Unavailable,
            })),
            ModalOwner::Ipc {
                pick: IpcPick::Window, ..
            } => Outcome::PickWindow(WindowOutcome::Cancel(reason)),
            ModalOwner::Polkit(_) => Outcome::Polkit(reason),
            ModalOwner::Switcher => Outcome::Switcher(SwitcherOutcome::Cancel(reason)),
        }
    }
}

/// A source the screencast picker offers, by the name the portal knows it by.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum SourceKey {
    /// An output, by connector name.
    Output(String),
    /// A toplevel, by its `ext_foreign_toplevel_handle_v1` identifier.
    Toplevel(String),
    /// Every output at once ("All monitors").
    AllOutputs,
}

/// The screencast picker's answer.
#[derive(Clone, Debug, PartialEq)]
pub enum PickerOutcome {
    /// Share `sources`, in the order they were chosen; a window with its logical size at the
    /// time. The switches as the user left them.
    Share {
        sources: Vec<(SourceKey, Option<Size<i32, Logical>>)>,
        cursor_visible: bool,
        remember: bool,
    },
    /// Nothing is shared.
    Cancel(CancelReason),
}

/// The global shortcuts dialog's answer.
#[derive(Clone, Debug, PartialEq)]
pub enum ShortcutsOutcome {
    /// The user allowed (or saved) the shortcuts: every row's id with its trigger, `None` for a
    /// row left unassigned, in the order the rows were added.
    Done(Vec<(String, Option<Chord>)>),
    /// Nothing is assigned.
    Cancel(ShortcutsCancelReason),
}

/// The colour picker's answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ColorOutcome {
    /// The user clicked pixel (`x`, `y`) of the captures of output `output`: upright, at its
    /// native resolution ([`PointerSpot::pixel`]).
    Picked { output: String, x: i32, y: i32 },
    /// No pixel was chosen.
    Cancel(ColorCancelReason),
}

/// The screenshot tool's answer.
#[derive(Clone, Debug, PartialEq)]
pub enum ScreenshotOutcome {
    /// The user finished with `action`: the image is the snapped `selection` (global logical
    /// coordinates) with `annotations` drawn on it (none for OCR).
    Finish {
        action: FinishAction,
        selection: Rectangle<f64, Logical>,
        annotations: Vec<Annotation>,
    },
    /// No screenshot is taken.
    Cancel(Cancel),
}

/// The window picker's answer ([`pick_window`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WindowOutcome {
    /// The user clicked the window with this IPC id (its toplevel identifier).
    Picked(String),
    /// No window was chosen.
    Cancel(Cancel),
}

/// The window switcher's answer ([`switcher`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SwitcherOutcome {
    /// The user chose the window with this IPC id (its toplevel identifier).
    Activate(String),
    /// No window was chosen: the focus stays where it was.
    Cancel(Cancel),
}

/// A dialog's answer to its owner.
#[derive(Clone, Debug, PartialEq)]
pub enum Outcome {
    Picker(PickerOutcome),
    Shortcuts(ShortcutsOutcome),
    ColorPicker(ColorOutcome),
    Consent(ConsentOutcome),
    Screenshot(ScreenshotOutcome),
    PickWindow(WindowOutcome),
    /// The polkit dialog's request is cancelled, for this reason (S2 CMP.15).
    Polkit(Cancel),
    Switcher(SwitcherOutcome),
}

/// Where the pointer is, for a dialog that follows it over every output (the colour picker).
#[derive(Clone, Debug, PartialEq)]
pub struct PointerSpot {
    /// The output under the pointer, by name.
    pub output: String,
    /// Where on that output, output-local.
    pub location: Point<f64, Logical>,
    /// The pixel under the pointer in the buffer a capture of that output produces: upright
    /// (a rotated output's sides swap), at the output's native resolution, as the capture
    /// subsystem draws it ([`SourceGeometry::output`]).
    pub pixel: Point<i32, Buffer>,
    /// Where the pointer is in the global space: a dialog that spans outputs (the screenshot
    /// tool's selection) works there.
    pub global: Point<f64, Logical>,
}

impl PointerSpot {
    /// Where the pointer at `location` (global) is on `output`, which the space shows at
    /// `area`; `None` when it is not on it, or the output has no mode. The pixel is the one
    /// whose square holds the pointer's hotspot, kept inside the buffer where the logical size
    /// rounded up.
    pub fn on(output: &Output, area: Rectangle<i32, Logical>, location: Point<f64, Logical>) -> Option<PointerSpot> {
        if !area.to_f64().contains(location) {
            return None;
        }
        let mode = output.current_mode()?;
        let scale = output.current_scale().fractional_scale();
        let geometry = SourceGeometry::output(area.loc, mode.size, output.current_transform(), scale);
        let pixel = (location - geometry.origin).to_physical(geometry.scale);
        let (width, height) = (geometry.size.w.max(1), geometry.size.h.max(1));
        let x = (pixel.x.floor() as i32).clamp(0, width - 1);
        let y = (pixel.y.floor() as i32).clamp(0, height - 1);
        Some(PointerSpot {
            output: output.name(),
            location: location - area.loc.to_f64(),
            pixel: (x, y).into(),
            global: location,
        })
    }
}

/// A window under the pointer, for a dialog that follows windows ([`Dialog::window_under`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowUnder {
    /// Its IPC id: the identifier of its toplevel handle.
    pub id: String,
    /// Its frame, Skarn's decoration included, in the global space.
    pub frame: Rectangle<i32, Logical>,
}

/// Why a dialog ends without an answer of its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cancel {
    /// The user cancelled it (Esc, the Cancel button).
    Dismissed,
    /// The window it was asked from closed.
    ParentClosed,
    /// Skarn cannot show it: no output, or too many dialogs.
    Unavailable,
}

// ---- dialogs --------------------------------------------------------------------------------

/// How a widget was activated.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Activation {
    /// Clicked; `double` for the second click on it within [`DOUBLE_CLICK`] of the first.
    Click { double: bool },
    /// Enter (or the keypad's) with the keyboard focus on it.
    Enter,
    /// Space with the keyboard focus on it.
    Space,
}

/// What a dialog made of some input.
#[derive(Debug)]
pub enum Reaction {
    /// Nothing: a key the manager handles itself, or input without an effect.
    Ignored,
    /// The dialog's model changed: it is laid out and drawn again.
    Changed,
    /// The dialog is done: `outcome` goes to its owner, and it closes.
    Answer(Outcome),
    /// The dialog stays, and asks the compositor for something ([`Request`]).
    Request(Request),
}

/// What a dialog that stays up asks of the compositor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Request {
    /// Ask the window of this toplevel identifier to close (the window switcher's close button).
    CloseWindow(String),
}

/// A key pressed while dialogs are up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UiKey {
    pub keycode: Keycode,
    /// The keysym with the modifiers applied (`E` with Shift, `ISO_Left_Tab` for Shift+Tab).
    pub modified: Keysym,
    /// The layout-independent level-0 keysym (`e`), the one key bindings match on.
    pub raw_latin: Option<Keysym>,
    pub mods: ModifiersState,
    /// The character the key types, if it types one ([`key_text`]): what a text box inserts.
    pub text: Option<char>,
}

impl UiKey {
    /// The key `keycode`, as `handle` reads it, pressed with `mods` held.
    pub fn new(keycode: Keycode, mods: &ModifiersState, handle: &KeysymHandle<'_>) -> UiKey {
        let modified = handle.modified_sym();
        UiKey {
            keycode,
            modified,
            raw_latin: handle.raw_latin_sym_or_raw_current_sym(),
            mods: *mods,
            text: key_text(modified),
        }
    }
}

/// The character `keysym` types: its Unicode value, or `None` for keysyms that type nothing
/// (0), control characters (Tab, Return, BackSpace, Escape, Delete) and private-use values,
/// which fonts draw as boxes if at all. Only what the layout types directly (å, ä, ö on a
/// Swedish layout, AltGr levels): Skarn keeps no compose state, so dead keys and compose
/// sequences type nothing.
pub fn key_text(keysym: Keysym) -> Option<char> {
    let value = keysym_to_utf32(keysym);
    // The Private Use Area and the two supplementary private-use planes.
    let private = (0xE000..=0xF8FF).contains(&value) || value >= 0xF_0000;
    char::from_u32(value).filter(|text| !text.is_control() && !private)
}

/// A dialog the modal manager shows: the screencast picker, the global shortcuts dialog, the
/// colour picker, the screenshot editor, the window picker, the window switcher.
///
/// The manager keeps the dialog's [`WidgetState`] and its laid-out [`Frame`], which it lays out
/// again only when the dialog, the state, the host output or the theme changed; it handles
/// navigation (Tab, the arrows, Home, End, Page Up and Down), Esc (the dialog is cancelled as
/// [`Cancel::Dismissed`]), Enter and Space on the focused widget and clicks, and hands the
/// dialog what they activate.
pub trait Dialog {
    /// Lays the dialog out for a host output of logical size `host` (see [`kit`]): a pure
    /// function of the dialog's model, `state` and `theme`.
    fn layout(&self, theme: &Theme, state: &WidgetState, host: Size<i32, Logical>) -> Frame;

    /// The dialog becomes the visible one, at `now`; it may choose the widget that has the
    /// keyboard focus first.
    fn shown(&mut self, _state: &mut WidgetState, _now: Duration) {}

    /// The visible dialog could not be seen, and is seen again from `now`: it came up while
    /// the session was on another virtual terminal, or it moved to another output. A dialog
    /// that takes no answer in the first moments after it appears (the picker's
    /// [`GUARD`](picker::GUARD)) waits as long again, since that is when the user sees it
    /// appear. Returns whether the model changed.
    fn reshown(&mut self, _now: Duration) -> bool {
        false
    }

    /// A key press, before the manager's own keys: a dialog that takes keys as they are (a
    /// shortcut being assigned) answers anything but [`Reaction::Ignored`] to keep one.
    fn key(&mut self, _key: &UiKey, _state: &mut WidgetState, _now: Duration) -> Reaction {
        Reaction::Ignored
    }

    /// The modifiers held are `mods` now, after a key came up (a key going down brings its own
    /// to [`Dialog::key`]). Returns whether the model changed: a dialog that shows the
    /// modifiers held (a shortcut being assigned) follows them.
    fn modifiers_changed(&mut self, _mods: &ModifiersState) -> bool {
        false
    }

    /// The modifiers held are `mods` now, after a key came up, at `now`: a dialog that confirms
    /// when the modifiers that opened it are let go (the window switcher) answers here. Called
    /// along with [`Dialog::modifiers_changed`].
    fn modifiers_released(&mut self, _mods: &ModifiersState, _now: Duration) -> Reaction {
        Reaction::Ignored
    }

    /// The pointer moved onto the widget `hover` (`None`: onto no widget): called only when the
    /// pointer really moved, not when a dialog appeared or scrolled under a pointer at rest.
    /// Returns whether the model changed.
    fn hover_changed(&mut self, _hover: Option<WidgetId>) -> bool {
        false
    }

    /// The widget the dialog has selected, if it keeps a selection of its own: the manager keeps
    /// the keyboard focus on it and scrolls it into view when it changes.
    fn selection(&self) -> Option<WidgetId> {
        None
    }

    /// Whether the manager repeats `key`, which the dialog took ([`Dialog::key`] answered
    /// anything but [`Reaction::Ignored`]), at the keyboard's rate while it is held.
    fn repeats(&self, _key: &UiKey) -> bool {
        false
    }

    /// The dialog is asked to move on (`backward`: or back), by the chord that opened it or the
    /// IPC; `None` (the default) when it has no such thing.
    fn cycle(&mut self, _backward: bool) -> Option<Reaction> {
        None
    }

    /// The dialog has nothing left to show and ends with the outcome returned; asked after the
    /// model was brought up to date ([`Dialog::refresh`]) and after every call into the dialog.
    fn done(&mut self) -> Option<Outcome> {
        None
    }

    /// Widget `id` was activated, `how`, at `now`.
    fn activate(&mut self, id: WidgetId, how: Activation, now: Duration) -> Reaction;

    /// The application the dialog was asked for, when that application may have only one
    /// dialog of this kind up or waiting at a time: another one it asks for meanwhile is
    /// refused ([`Ui::enqueue`]). `None` (the default) when there is no such limit, or the
    /// application is not known.
    fn one_per_app(&self) -> Option<&str> {
        None
    }

    /// Brings the model up to date with the compositor (outputs, windows, titles); called
    /// right before the dialog is shown and by the tick. Returns whether it changed.
    fn refresh(&mut self, _skarn: &mut Skarn) -> bool {
        false
    }

    /// Lets time pass up to `now`; called by the tick. Returns whether the model changed.
    fn tick(&mut self, _now: Duration) -> bool {
        false
    }

    /// The live picture of the thumbnail slot `key`, from the thumbnails of `capture` (absent
    /// in the offscreen preview, whose dialogs bring stand-ins).
    fn thumbnail<'a>(&'a self, _key: ThumbKey, _capture: Option<&'a CaptureState>) -> Option<ThumbImage<'a>> {
        None
    }

    /// Makes and drops the thumbnails of the live pictures in `frame`, the dialog's layout for a
    /// host output at `scale`, at `now` ([`thumbs`]): the pictures in view get one, those out of
    /// view for a while lose theirs. Called whenever the visible dialog is to be drawn again
    /// (it was shown, changed, scrolled or moved) and by the tick.
    fn update_thumbnails(&mut self, _skarn: &mut Skarn, _frame: &Frame, _scale: f64, _now: Duration) {}

    /// The dialog closed (answered, cancelled, or its owner went away): it gives back what it
    /// holds in the compositor, such as its thumbnails and their video memory, before the next
    /// dialog shows.
    fn closed(&mut self, _skarn: &mut Skarn) {}

    /// How long the seat stays held after the dialog answered `outcome`, at most: `None` (the
    /// default) closes it with the answer. A dialog whose owner still has to look at the screen
    /// (the colour picker's, which captures the pixel picked) is held, drawing nothing and deaf
    /// to input, until its owner goes ([`Ui::remove_owner`]) or this time passed, so that no
    /// client reacts to the pointer before the owner looked.
    fn hold_after(&self, _outcome: &Outcome) -> Option<Duration> {
        None
    }

    /// Where its card of size `card` goes on a host output of logical size `host`,
    /// output-local: centred ([`card_origin`]) unless the dialog says otherwise.
    fn card_origin(&self, host: Size<i32, Logical>, card: Size<i32, Logical>) -> Point<i32, Logical> {
        card_origin(host, card)
    }

    /// Whether every output is dimmed while the dialog is up (the default): a dialog about what
    /// the screen shows leaves it as it is.
    fn scrim(&self) -> bool {
        true
    }

    /// The pointer's shape everywhere while the dialog is up; `None` (the default) lets its
    /// widgets choose it.
    fn cursor(&self) -> Option<CursorIcon> {
        None
    }

    /// The pointer is at `spot` now (`None`: over no output), anywhere, not only over the card;
    /// also when the dialog is shown. Returns whether what the dialog draws besides its card
    /// ([`Dialog::output_elements`]) follows the pointer: the outputs it left and reached are
    /// drawn again.
    fn pointer_moved(&mut self, _spot: Option<&PointerSpot>) -> bool {
        false
    }

    /// Whether the dialog follows the window under the pointer ([`Dialog::window_under`]): the
    /// compositor then works it out with every motion. Only the window picker does.
    fn follows_windows(&self) -> bool {
        false
    }

    /// The window under the pointer is `window` now, by Skarn's own pointer targeting (`None`:
    /// the desktop, a layer surface, or a window that is not listed, such as an X11 menu). Told
    /// only to a dialog that [`follows windows`](Dialog::follows_windows); what it draws
    /// differently is reported by [`Dialog::take_damage`].
    fn window_under(&mut self, _window: Option<&WindowUnder>) {}

    /// The left button was pressed and released off the card, the pointer at `spot`, at `now`.
    /// The dialogs ignore it (the default); one about the screen takes it.
    fn clicked(&mut self, _spot: &PointerSpot, _now: Duration) -> Reaction {
        Reaction::Ignored
    }

    /// What the dialog draws on `output` besides its card, front to back, behind the card and in
    /// front of the scrim; drawn at `scale` for the colour state `output_color`. Nothing, for
    /// the dialogs that are a card.
    fn output_elements(
        &mut self,
        _output: &Output,
        _renderer: &mut VulkanRenderer,
        _deco: &mut Decorations,
        _scale: Scale<f64>,
        _output_color: &OutputColorState,
    ) -> Vec<SkarnRenderElement> {
        Vec::new()
    }

    /// Does what the dialog needs the whole compositor for before it shows, right after
    /// [`Dialog::refresh`] and before [`Dialog::shown`]. `Err(reason)` refuses the dialog: its
    /// owner is answered as cancelled for `reason`, the dialog is closed ([`Dialog::closed`])
    /// and the next one shows. The screenshot tool freezes the outputs here.
    fn prepare(&mut self, _skarn: &mut Skarn) -> Result<(), Cancel> {
        Ok(())
    }

    /// Whether the dialog takes the pointer as it is: every button pressed or released off the
    /// card, and the wheel off the card, go to [`Dialog::pointer_button`] and
    /// [`Dialog::pointer_axis`] (instead of [`Dialog::clicked`]), and the pointer's shape off
    /// the card is [`Dialog::cursor_at`]'s.
    fn raw_pointer(&self) -> bool {
        false
    }

    /// A raw-pointer dialog's button `button` (Linux input code) went `state`, with the pointer
    /// at `spot` (`None`: over no output) and `mods` held, at `now`. The release of a button
    /// pressed off the card comes here even when it ends over the card, and while one is down
    /// every other button comes here too, wherever it is.
    fn pointer_button(
        &mut self,
        _button: u32,
        _state: ButtonState,
        _spot: Option<&PointerSpot>,
        _mods: &ModifiersState,
        _now: Duration,
    ) -> Reaction {
        Reaction::Ignored
    }

    /// The wheel off the card of a raw-pointer dialog: `delta` logical pixels (positive: down),
    /// with the pointer at `spot` and `mods` held.
    fn pointer_axis(&mut self, _delta: f64, _spot: Option<&PointerSpot>, _mods: &ModifiersState) -> Reaction {
        Reaction::Ignored
    }

    /// The output the card should be on, by name. The manager moves the card there when it
    /// differs from the host and the output exists ([`Ui::rehost`]); unlike an output going
    /// away, this does not count as appearing anew ([`Dialog::reshown`]).
    fn preferred_host(&self) -> Option<String> {
        None
    }

    /// The pointer's shape at `spot` off the card of a raw-pointer dialog, for dialogs whose
    /// shape depends on where the pointer is; [`Dialog::cursor`] unless the dialog says
    /// otherwise.
    fn cursor_at(&self, _spot: Option<&PointerSpot>) -> Option<CursorIcon> {
        self.cursor()
    }

    /// The outputs whose [`Dialog::output_elements`] changed since the manager last asked: it
    /// asks after every call into the dialog, and draws them again.
    fn take_damage(&mut self) -> DamagedOutputs {
        DamagedOutputs::None
    }
}

/// The outputs whose drawing a dialog changed ([`Dialog::take_damage`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum DamagedOutputs {
    /// None.
    #[default]
    None,
    /// These, by name.
    Outputs(Vec<String>),
    /// Every output.
    All,
}

/// A dialog to show (see [`Skarn::ui_open`]).
pub struct Modal(Box<dyn Dialog>);

impl Modal {
    pub fn new(dialog: impl Dialog + 'static) -> Modal {
        Modal(Box::new(dialog))
    }
}

impl fmt::Debug for Modal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Modal")
    }
}

/// The keyboard's repeat settings, which the dialogs' navigation keys follow.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RepeatInfo {
    /// How long a key is held before it repeats.
    pub delay: Duration,
    /// The time between repeats; `None` when keys do not repeat.
    pub interval: Option<Duration>,
}

impl RepeatInfo {
    /// From `[general] repeat_delay` (milliseconds) and `repeat_rate` (repeats a second, 0 for
    /// none), as the keyboard uses them.
    pub fn new(delay_ms: i32, rate: i32) -> RepeatInfo {
        RepeatInfo {
            delay: Duration::from_millis(delay_ms.max(0) as u64),
            interval: (rate > 0).then(|| Duration::from_secs(1) / rate as u32),
        }
    }
}

/// The keyboard focus a session of dialogs took away, and the last one asked for while the
/// dialogs were up.
#[derive(Clone, Debug)]
pub struct FocusRestore<T> {
    previous: Option<T>,
    requested: Option<T>,
}

impl<T> Default for FocusRestore<T> {
    fn default() -> Self {
        FocusRestore {
            previous: None,
            requested: None,
        }
    }
}

impl<T: IsAlive + Clone> FocusRestore<T> {
    /// A session that took the focus away from `previous`.
    pub fn new(previous: Option<T>) -> Self {
        FocusRestore {
            previous,
            requested: None,
        }
    }

    /// The focus was asked to go to `focus` (a window that mapped, a launcher, the window under
    /// one that closed). The last request wins; asking for no focus leaves it to the previous.
    pub fn request(&mut self, focus: Option<T>) {
        self.requested = focus;
    }

    /// Where the focus goes when the dialogs close: the last target asked for, if it still
    /// exists and is `shown`, else the one it was taken from, if that still exists and is
    /// shown. `None` when neither is (the topmost window gets it then). A window minimized
    /// while the dialogs were up still exists, but typing into it would go nowhere the user
    /// can see.
    pub fn target(&self, shown: impl Fn(&T) -> bool) -> Option<T> {
        self.requested
            .iter()
            .chain(&self.previous)
            .find(|target| target.alive() && shown(target))
            .cloned()
    }
}

// ---- the manager ----------------------------------------------------------------------------

/// What the `Ui` leaves for [`Skarn::ui_apply`], which has the whole compositor to do it with
/// (see the module documentation).
#[derive(Debug)]
enum UiCommand {
    /// Send `outcome` to the owner of a dialog that closed.
    Answer(ModalOwner, Outcome),
    /// A dialog closed: it gives back what it holds ([`Dialog::closed`]).
    Closed(Modal),
    /// The visible dialog closed: show the next one, or end the session.
    Next,
    /// The visible dialog changed: draw its output again.
    RepaintHost,
    /// What the visible dialog draws besides its card changed on the output of this name: draw
    /// it again.
    RepaintOutput(String),
    /// The scrim came, went or moved: draw every output again.
    RepaintAll,
    /// The visible dialog wants its card on the output of this name ([`Dialog::preferred_host`]):
    /// move it there if that output exists ([`Ui::rehost`]).
    Host(String),
    /// The pointer's shape over the dialogs.
    Cursor(CursorIcon),
    /// A navigation key went down: repeat it after `after`, while repeat `serial` lasts.
    Repeat { serial: u64, after: Duration },
    /// Something else took the keyboard or the pointer from the dialogs: take them back.
    Regrab,
    /// The visible dialog asks for something and stays.
    Request(Request),
}

/// A dialog and who asked for it.
pub(crate) struct Entry {
    dialog: Box<dyn Dialog>,
    owner: ModalOwner,
    /// The window it was asked from.
    parent: Option<Window>,
}

/// What a frame was laid out for.
#[derive(Clone, Debug, PartialEq)]
struct LayoutKey {
    state: WidgetState,
    host: Size<i32, Logical>,
    scale: f64,
    theme: Theme,
}

/// A laid-out frame and what it was laid out for.
struct Layout {
    frame: Frame,
    key: LayoutKey,
}

/// The visible dialog.
struct ActiveModal {
    entry: Entry,
    /// The output its card is on.
    host: WeakOutput,
    state: WidgetState,
    /// The frame as last laid out.
    layout: Option<Layout>,
    /// The dialog's model changed since.
    dirty: bool,
    painter: Painter,
    /// The pointer's position and the host output's area in the global space, while the
    /// pointer is on the host output.
    pointer: Option<(Point<f64, Logical>, Rectangle<i32, Logical>)>,
    /// The last click: on which widget and when.
    last_click: Option<(WidgetId, Duration)>,
    /// The left button went down off the card, and is still down.
    press_outside: bool,
    /// The button that went down off the card of a raw-pointer dialog and is still down: until
    /// it comes up, every button goes to the dialog as it is ([`Dialog::pointer_button`]).
    raw_press: Option<u32>,
    /// The pointer is over the card, as last hovered.
    on_card: bool,
    /// The shape the card's widgets give the pointer where it is, as last hovered.
    kit_cursor: CursorIcon,
    /// It answered and holds the seat until then, or until its owner goes
    /// ([`Dialog::hold_after`]): it draws nothing and takes no input.
    held: Option<Duration>,
    /// The widget the dialog selected ([`Dialog::selection`]) that the focus and the scroll
    /// views were last brought to.
    synced: Option<WidgetId>,
}

impl ActiveModal {
    /// Lays the dialog out again if anything it is laid out from changed; false when there is
    /// nothing to lay it out for (its output is gone).
    fn ensure_layout(&mut self, theme: &Theme) -> bool {
        let Some((host, scale)) = self.host.upgrade().as_ref().and_then(output_logical) else {
            return false;
        };
        let key = LayoutKey {
            state: self.state.clone(),
            host,
            scale,
            theme: theme.clone(),
        };
        let current = !self.dirty && self.layout.as_ref().is_some_and(|layout| layout.key == key);
        if !current {
            let frame = self.entry.dialog.layout(theme, &self.state, host);
            self.layout = Some(Layout { frame, key });
            self.dirty = false;
        }
        true
    }

    /// Where the pointer is on the card (card-local); `None` off the host output.
    fn card_point(&self) -> Option<Point<f64, Logical>> {
        let (location, area) = self.pointer?;
        let layout = self.layout.as_ref()?;
        if !area.to_f64().contains(location) {
            return None;
        }
        let origin = self.entry.dialog.card_origin(layout.key.host, layout.frame.size);
        Some(location - area.loc.to_f64() - origin.to_f64())
    }

    /// The card's render elements, front to back, for its host output drawn at `scale`.
    fn paint(
        &mut self,
        theme: &Theme,
        renderer: &mut VulkanRenderer,
        deco: &mut Decorations,
        capture: Option<&CaptureState>,
        scale: Scale<f64>,
        output_color: &OutputColorState,
    ) -> Vec<SkarnRenderElement> {
        if !self.ensure_layout(theme) {
            return Vec::new();
        }
        let Some(layout) = &self.layout else {
            return Vec::new();
        };
        let origin = self.entry.dialog.card_origin(layout.key.host, layout.frame.size);
        let pictures = DialogPictures {
            dialog: &*self.entry.dialog,
            capture,
        };
        self.painter
            .elements(&layout.frame, origin, scale, renderer, deco, &pictures, output_color)
    }
}

/// The live pictures of a dialog's thumbnail slots.
struct DialogPictures<'a> {
    dialog: &'a dyn Dialog,
    capture: Option<&'a CaptureState>,
}

impl ThumbSource for DialogPictures<'_> {
    fn thumbnail(&self, key: ThumbKey) -> Option<ThumbImage<'_>> {
        self.dialog.thumbnail(key, self.capture)
    }
}

/// What a held key does again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Repeated {
    /// The manager's own navigation.
    Nav(NavKey),
    /// A key the dialog took ([`Dialog::repeats`]): the dialog is given it again.
    Replay(UiKey),
}

/// A navigation key held down.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Repeat {
    /// Tells this repeat's timer from those of earlier ones.
    serial: u64,
    keycode: Keycode,
    key: Repeated,
    /// When it repeats next.
    next: Duration,
    interval: Duration,
}

/// What dims one output behind the dialogs: one element over the whole output, which keeps its
/// identity while the session lasts, so it is drawn when it appears and when it goes and never
/// in between.
#[derive(Debug)]
struct Scrim {
    id: Id,
    commit: CommitCounter,
    size: Size<i32, Physical>,
    color: Color32F,
}

impl Scrim {
    fn new() -> Scrim {
        Scrim {
            id: Id::new(),
            commit: CommitCounter::default(),
            size: Size::default(),
            color: Color32F::TRANSPARENT,
        }
    }

    /// The scrim over an output of `size` pixels, in `color` (premultiplied).
    fn element(&mut self, size: Size<i32, Physical>, color: Color32F) -> SolidColorRenderElement {
        if size != self.size || color != self.color {
            self.size = size;
            self.color = color;
            self.commit.increment();
        }
        SolidColorRenderElement::new(
            self.id.clone(),
            Rectangle::from_size(size),
            self.commit,
            color,
            Kind::Unspecified,
        )
    }
}

/// The modal manager (see the module documentation).
#[derive(Default)]
pub struct Ui {
    /// The visible dialog.
    active: Option<ActiveModal>,
    /// The dialogs waiting, oldest first.
    queue: VecDeque<Entry>,
    /// The serial of the session running, if one is.
    session: Option<u64>,
    /// The last session's serial.
    sessions: u64,
    /// Where the keyboard focus goes when the session ends.
    restore: FocusRestore<KeyboardFocusTarget>,
    /// The theme the dialogs are laid out and drawn with.
    theme: Option<Theme>,
    /// The scrim of each output, by output name.
    scrims: HashMap<String, Scrim>,
    /// The pointer's shape last asked for.
    cursor: Option<CursorIcon>,
    /// Where the pointer is, anywhere, while dialogs are up ([`Ui::pointer_spot`]).
    spot: Option<PointerSpot>,
    /// The modifiers held, as the last key pressed or released left them: raw-pointer dialogs
    /// get them with the pointer's buttons and the wheel.
    mods: ModifiersState,
    /// The time of the last key, button or tick.
    now: Duration,
    /// The navigation key being repeated.
    repeat: Option<Repeat>,
    /// The last repeat's serial.
    repeats: u64,
    /// What is left for [`Skarn::ui_apply`].
    commands: Vec<UiCommand>,
    /// Runs [`Skarn::ui_apply`] after a grab callback (made when the first dialog is asked for).
    wake: Option<Ping>,
    /// A grab callback is running: [`Skarn::ui_apply`] must not be (a debug check).
    in_grab: bool,
    /// The sharing indicator, which shows whether dialogs are up or not.
    pub(crate) indicator: indicator::Indicator,
    pub(crate) identify: identify::Identify,
    /// The session is locked ([`Skarn::ui_suspend`]): the dialogs up or waiting stay, but none
    /// shows, holds the seat or starts a session until the unlock.
    suspended: bool,
}

impl fmt::Debug for Ui {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Ui")
            .field("active", &self.active.as_ref().map(|active| &active.entry.owner))
            .field("queued", &self.queue.len())
            .field("session", &self.session)
            .field("commands", &self.commands)
            .finish_non_exhaustive()
    }
}

impl Ui {
    /// Whether dialogs hold the seat: from the moment the first one is shown until the last
    /// one closed. Key bindings other than VT switching and `exit` do not run
    /// ([`crate::input`]), and interactive moves and resizes do not start ([`crate::shell`]).
    ///
    /// Not while the session is locked: the dialogs are suspended then, and the shell and the
    /// key filter behave as without them ([`Skarn::ui_suspend`]).
    pub fn is_modal(&self) -> bool {
        self.session.is_some() && !self.suspended
    }

    /// Whether the dialogs are suspended because the session is locked.
    pub fn is_suspended(&self) -> bool {
        self.suspended
    }

    /// The output the visible dialog is on.
    pub fn host(&self) -> Option<Output> {
        self.active.as_ref()?.host.upgrade()
    }

    /// The dialogs there are, the visible one first, then those waiting in order: who asked for
    /// each and the window it was asked from.
    pub fn modals(&self) -> impl Iterator<Item = (&ModalOwner, Option<&Window>)> {
        self.active
            .iter()
            .map(|active| &active.entry)
            .chain(&self.queue)
            .map(|entry| (&entry.owner, entry.parent.as_ref()))
    }

    /// The owner's protocol object is gone (the application closed its request, or the portal
    /// went away): its dialog closes, or leaves the queue, without an answer.
    pub fn remove_owner(&mut self, owner: ModalOwner) {
        if self.active.as_ref().is_some_and(|active| active.entry.owner == owner) {
            self.finish(None);
        }
        self.queue.retain(|entry| entry.owner != owner);
        self.wake();
    }

    /// Cancels the owner's dialog, visible or waiting, for `reason`: the owner is answered and
    /// the dialog closes. One that answered and holds the seat closes without a second answer.
    pub fn cancel(&mut self, owner: ModalOwner, reason: Cancel) {
        if let Some(active) = self.active.as_ref().filter(|active| active.entry.owner == owner) {
            let outcome = active.held.is_none().then(|| owner.cancelled(reason));
            self.finish(outcome);
        } else if let Some(index) = self.queue.iter().position(|entry| entry.owner == owner) {
            self.queue.remove(index);
            self.commands
                .push(UiCommand::Answer(owner.clone(), owner.cancelled(reason)));
        }
        self.wake();
    }

    /// Cancels every dialog for `reason`.
    pub(crate) fn cancel_all(&mut self, reason: Cancel) {
        if let Some(active) = &self.active {
            let outcome = active.held.is_none().then(|| active.entry.owner.cancelled(reason));
            self.finish(outcome);
        }
        for entry in self.queue.drain(..) {
            let outcome = entry.owner.cancelled(reason);
            self.commands.push(UiCommand::Answer(entry.owner, outcome));
        }
    }

    /// Queues `modal` for `owner`, asked from `parent`. False when it is refused because there
    /// are [`MAX_MODALS`] dialogs already, or because its application has one of its kind up or
    /// waiting and may have only one ([`Dialog::one_per_app`]): the owner is answered
    /// `unavailable`. An application that asks again and again thus has one picker at a time,
    /// not a queue of them that shows the next the moment the user dismisses one.
    pub(crate) fn enqueue(&mut self, modal: Modal, owner: ModalOwner, parent: Option<Window>) -> bool {
        let count = self.queue.len() + usize::from(self.active.is_some());
        if count >= MAX_MODALS {
            warn!(?owner, "{MAX_MODALS} dialogs are up or waiting already; refused");
            self.refuse(owner, Cancel::Unavailable);
            return false;
        }
        if let Some(app) = modal.0.one_per_app() {
            let kind = std::mem::discriminant(&owner);
            let pending = self
                .active
                .iter()
                .map(|active| &active.entry)
                .chain(&self.queue)
                .any(|entry| std::mem::discriminant(&entry.owner) == kind && entry.dialog.one_per_app() == Some(app));
            if pending {
                warn!(?owner, app, "its application has one up or waiting; refused");
                self.refuse(owner, Cancel::Unavailable);
                return false;
            }
        }
        debug!(?owner, waiting = self.queue.len(), "dialog asked for");
        self.queue.push_back(Entry {
            dialog: modal.0,
            owner,
            parent,
        });
        true
    }

    /// Answers `owner` that its dialog cannot be shown, for `reason`.
    pub(crate) fn refuse(&mut self, owner: ModalOwner, reason: Cancel) {
        let outcome = owner.cancelled(reason);
        self.commands.push(UiCommand::Answer(owner, outcome));
    }

    /// The dialog to show next, oldest first.
    pub(crate) fn next_entry(&mut self) -> Option<Entry> {
        self.queue.pop_front()
    }

    /// Starts a session that took the keyboard focus from `previous`. Returns its serial.
    pub(crate) fn begin(&mut self, previous: Option<KeyboardFocusTarget>) -> u64 {
        self.sessions += 1;
        self.session = Some(self.sessions);
        self.restore = FocusRestore::new(previous);
        self.cursor = None;
        self.sessions
    }

    /// Shows `entry` on `host`, laid out with `theme`, at `now`. The widget the dialog gives the
    /// keyboard focus first is scrolled into view: a selected tile further down the picker's
    /// list must not be shared unseen.
    pub(crate) fn show(&mut self, mut entry: Entry, host: &Output, theme: Theme, now: Duration) {
        self.now = now;
        let mut state = WidgetState::default();
        entry.dialog.shown(&mut state, now);
        // Every output is drawn again anyway.
        entry.dialog.pointer_moved(self.spot.as_ref());
        debug!(owner = ?entry.owner, output = host.name(), "dialog shown");
        let mut active = ActiveModal {
            entry,
            host: host.downgrade(),
            state,
            layout: None,
            dirty: false,
            painter: Painter::new(),
            pointer: None,
            last_click: None,
            press_outside: false,
            raw_press: None,
            on_card: false,
            kit_cursor: CursorIcon::Default,
            held: None,
            synced: None,
        };
        if active.ensure_layout(&theme) {
            if let (Some(layout), Some(id)) = (&active.layout, active.state.focused) {
                nav::scroll_into_view(&layout.frame, &mut active.state, id);
            }
        }
        self.active = Some(active);
        self.theme = Some(theme);
        self.commands.push(UiCommand::RepaintAll);
        // It may want another output than the one chosen for it.
        self.dialog_called();
    }

    /// Ends the session: the scrims go. Returns where the keyboard focus may go
    /// ([`FocusRestore::target`]).
    pub(crate) fn end(&mut self) -> FocusRestore<KeyboardFocusTarget> {
        self.session = None;
        self.active = None;
        self.repeat = None;
        self.cursor = None;
        self.spot = None;
        self.scrims.clear();
        self.commands.push(UiCommand::RepaintAll);
        std::mem::take(&mut self.restore)
    }

    /// Moves the visible dialog to `host` (its output went away) at `now`: it appears there
    /// anew ([`Dialog::reshown`]).
    pub(crate) fn move_to(&mut self, host: &Output, now: Duration) {
        if let Some(active) = &mut self.active {
            debug!(owner = ?active.entry.owner, output = host.name(), "dialog moved to another output");
            active.host = host.downgrade();
            active.layout = None;
            active.pointer = None;
            active.entry.dialog.reshown(now);
            self.commands.push(UiCommand::RepaintAll);
        }
    }

    /// Moves the visible dialog's card to `host`, the output the dialog asked for
    /// ([`Dialog::preferred_host`]): it is laid out for that output and every output is drawn
    /// again, but the dialog does not appear anew ([`Dialog::reshown`] is not called) and a
    /// drag under way goes on.
    pub(crate) fn rehost(&mut self, host: &Output) {
        let Some(active) = self.active.as_mut().filter(|active| active.host != *host) else {
            return;
        };
        debug!(owner = ?active.entry.owner, output = host.name(), "dialog moved to the output it asked for");
        active.host = host.downgrade();
        active.layout = None;
        // Where the pointer is on the card is worked out again for the new host.
        active.pointer = None;
        active.on_card = false;
        self.commands.push(UiCommand::RepaintAll);
    }

    /// The visible dialog is seen again from `now`, after it could not be ([`Dialog::reshown`]):
    /// the session is back from another virtual terminal.
    pub(crate) fn reshown(&mut self, now: Duration) {
        if self
            .active
            .as_mut()
            .is_some_and(|active| active.entry.dialog.reshown(now))
        {
            self.changed();
        }
        self.dialog_called();
    }

    /// Forgets the scrims of outputs other than `outputs` (by name).
    pub(crate) fn prune_scrims(&mut self, outputs: &[String]) {
        self.scrims.retain(|name, _| outputs.contains(name));
    }

    /// The visible dialog was brought up to date with the compositor ([`Dialog::refresh`]),
    /// which `changed` its model or not.
    pub(crate) fn refreshed(&mut self, changed: bool) {
        if changed {
            self.changed();
        }
        self.dialog_called();
    }

    /// Lets the visible dialog act on the time, `now` ([`Dialog::tick`]). One that answered and
    /// holds the seat closes once its time is up: its owner is slow, or never let go.
    pub(crate) fn tick(&mut self, now: Duration) {
        self.now = now;
        let Some(active) = self.active.as_mut() else {
            return;
        };
        match active.held {
            Some(until) if now >= until => {
                warn!(owner = ?active.entry.owner, "an answered dialog held the seat too long; giving it back");
                self.finish(None);
            }
            Some(_) => {}
            None => {
                if active.entry.dialog.tick(now) {
                    self.changed();
                }
                self.dialog_called();
            }
        }
    }

    /// Whether the visible dialog answered and holds the seat ([`Dialog::hold_after`]).
    fn held(&self) -> bool {
        self.active.as_ref().is_some_and(|active| active.held.is_some())
    }

    /// The visible dialog is done: `outcome` goes to its owner (none when the owner is gone),
    /// and the next dialog is shown.
    fn finish(&mut self, outcome: Option<Outcome>) {
        let Some(active) = self.active.take() else {
            return;
        };
        match outcome {
            Some(outcome) => {
                debug!(owner = ?active.entry.owner, ?outcome, "dialog answered");
                self.commands.push(UiCommand::Answer(active.entry.owner, outcome));
            }
            None => debug!(owner = ?active.entry.owner, "dialog closed without an answer"),
        }
        self.commands.push(UiCommand::Closed(Modal(active.entry.dialog)));
        self.repeat = None;
        self.commands.push(UiCommand::Next);
    }

    /// The visible dialog answered `outcome` at `now`: it closes, or holds the seat for a while
    /// ([`Dialog::hold_after`]) with its card and what it draws gone.
    fn answer(&mut self, outcome: Outcome, now: Duration) {
        let Some(active) = self.active.as_mut() else {
            return;
        };
        let Some(hold) = active.entry.dialog.hold_after(&outcome) else {
            self.finish(Some(outcome));
            return;
        };
        debug!(owner = ?active.entry.owner, ?outcome, ?hold, "dialog answered; its owner has the seat held");
        active.held = Some(now + hold);
        active.press_outside = false;
        self.commands
            .push(UiCommand::Answer(active.entry.owner.clone(), outcome));
        self.repeat = None;
        // Its card and what it draws besides go.
        self.commands.push(UiCommand::RepaintAll);
    }

    /// The visible dialog's model changed: it is laid out and drawn again.
    fn changed(&mut self) {
        if let Some(active) = &mut self.active {
            active.dirty = true;
        }
        self.commands.push(UiCommand::RepaintHost);
    }

    /// Acts on what the visible dialog made of some input at `now`.
    fn react(&mut self, reaction: Reaction, now: Duration) {
        match reaction {
            Reaction::Ignored => {}
            Reaction::Changed => self.changed(),
            Reaction::Answer(outcome) => self.answer(outcome, now),
            Reaction::Request(request) => self.commands.push(UiCommand::Request(request)),
        }
        self.dialog_called();
    }

    /// What follows every call into the visible dialog: the outputs it draws on differently
    /// are drawn again ([`Dialog::take_damage`]), its card goes to the output it asks for
    /// ([`Dialog::preferred_host`]), and a raw-pointer dialog's pointer shape follows its model
    /// ([`Dialog::cursor_at`]).
    fn dialog_called(&mut self) {
        let Some(active) = self.active.as_mut().filter(|active| active.held.is_none()) else {
            return;
        };
        if let Some(outcome) = active.entry.dialog.done() {
            let now = self.now;
            self.answer(outcome, now);
            return;
        }
        self.sync_selection();
        let Some(active) = self.active.as_mut() else {
            return;
        };
        let damage = active.entry.dialog.take_damage();
        let host = active.host.upgrade().map(|host| host.name());
        let wanted = active
            .entry
            .dialog
            .preferred_host()
            .filter(|name| host.as_ref() != Some(name));
        let raw = active.entry.dialog.raw_pointer();
        match damage {
            DamagedOutputs::None => {}
            DamagedOutputs::Outputs(names) => {
                for name in names {
                    self.repaint_output(name);
                }
            }
            DamagedOutputs::All => self.commands.push(UiCommand::RepaintAll),
        }
        if let Some(name) = wanted {
            let queued = self
                .commands
                .iter()
                .any(|command| matches!(command, UiCommand::Host(queued) if *queued == name));
            if !queued {
                self.commands.push(UiCommand::Host(name));
            }
        }
        if raw {
            self.update_cursor();
        }
    }

    /// Brings the keyboard focus and the scroll views to the widget the dialog selected
    /// ([`Dialog::selection`]) when that changed.
    fn sync_selection(&mut self) {
        let (Some(active), Some(theme)) = (&mut self.active, &self.theme) else {
            return;
        };
        let Some(id) = active.entry.dialog.selection() else {
            return;
        };
        if active.synced == Some(id) {
            return;
        }
        if active.state.focused != Some(id) {
            active.state.focused = Some(id);
            self.commands.push(UiCommand::RepaintHost);
        }
        if !active.ensure_layout(theme) {
            return;
        }
        let Some(layout) = &active.layout else {
            return;
        };
        // Not before the widget is laid out: a dialog that appears later scrolls to it then.
        if layout.frame.stop_of(id).is_some() {
            if nav::scroll_into_view(&layout.frame, &mut active.state, id) {
                self.commands.push(UiCommand::RepaintHost);
            }
            active.synced = Some(id);
        }
    }

    /// Has the output named `name` drawn again, unless that is asked for already.
    fn repaint_output(&mut self, name: String) {
        let queued = self
            .commands
            .iter()
            .any(|command| matches!(command, UiCommand::RepaintOutput(queued) if *queued == name));
        if !queued {
            self.commands.push(UiCommand::RepaintOutput(name));
        }
    }

    // ---- input ------------------------------------------------------------------------------

    /// A key went down at `now`; navigation keys repeat as `repeat` says.
    pub(crate) fn key(&mut self, key: &UiKey, now: Duration, repeat: RepeatInfo) {
        // Another key ends the repeat of the last.
        self.repeat = None;
        self.now = now;
        // Every press comes here, modifiers' included (`grab`).
        self.mods = key.mods;
        let Some(active) = self.active.as_mut().filter(|active| active.held.is_none()) else {
            return;
        };
        // The dialog first: one that takes keys as they are gets them all.
        let before = active.state.clone();
        let reaction = active.entry.dialog.key(key, &mut active.state, now);
        if active.state != before {
            self.commands.push(UiCommand::RepaintHost);
        }
        let ignored = matches!(reaction, Reaction::Ignored);
        let replayed = !ignored && active.entry.dialog.repeats(key);
        // Also for an ignored key: what the dialog draws may follow a modifier.
        self.react(reaction, now);
        if replayed && self.active.is_some() {
            self.start_repeat(key, Repeated::Replay(*key), now, repeat);
        }
        if !ignored {
            return;
        }
        if key.modified == Keysym::Escape {
            if let Some(active) = &self.active {
                let outcome = active.entry.owner.cancelled(Cancel::Dismissed);
                self.finish(Some(outcome));
            }
            return;
        }
        // Chords are not navigation.
        if key.mods.ctrl || key.mods.alt || key.mods.logo {
            return;
        }
        if let Some(nav) = nav_key(key) {
            self.navigate(nav);
            self.start_repeat(key, Repeated::Nav(nav), now, repeat);
            return;
        }
        let how = match key.modified {
            Keysym::Return | Keysym::KP_Enter => Activation::Enter,
            Keysym::space => Activation::Space,
            _ => return,
        };
        self.activate_focused(how, now);
    }

    /// `key`, held, does `what` again after `repeat`'s delay and then at its rate.
    fn start_repeat(&mut self, key: &UiKey, what: Repeated, now: Duration, repeat: RepeatInfo) {
        let Some(interval) = repeat.interval else {
            return;
        };
        self.repeats += 1;
        self.repeat = Some(Repeat {
            serial: self.repeats,
            keycode: key.keycode,
            key: what,
            next: now + repeat.delay,
            interval,
        });
        self.commands.push(UiCommand::Repeat {
            serial: self.repeats,
            after: repeat.delay,
        });
    }

    /// A key went up.
    pub(crate) fn key_released(&mut self, keycode: Keycode) {
        if self.repeat.is_some_and(|repeat| repeat.keycode == keycode) {
            self.repeat = None;
        }
    }

    /// The modifiers held are `mods` now, after a key went up ([`Dialog::modifiers_changed`]).
    pub(crate) fn modifiers_changed(&mut self, mods: &ModifiersState) {
        self.mods = *mods;
        if self
            .active
            .as_mut()
            .is_some_and(|active| active.held.is_none() && active.entry.dialog.modifiers_changed(mods))
        {
            self.changed();
        }
        let now = self.now;
        let reaction = match self.active.as_mut().filter(|active| active.held.is_none()) {
            Some(active) => active.entry.dialog.modifiers_released(mods, now),
            None => Reaction::Ignored,
        };
        self.react(reaction, now);
    }

    /// The visible dialog is asked to move on, or back ([`Dialog::cycle`]). False when none is
    /// up or it has no such thing.
    pub(crate) fn cycle(&mut self, backward: bool) -> bool {
        let Some(active) = self.active.as_mut().filter(|active| active.held.is_none()) else {
            return false;
        };
        let Some(reaction) = active.entry.dialog.cycle(backward) else {
            return false;
        };
        let now = self.now;
        self.react(reaction, now);
        true
    }

    /// Repeat `serial`'s timer fired at `now`: the key repeats if it is due. Returns how long
    /// until it is due next, `None` when it has ended.
    pub(crate) fn repeat(&mut self, serial: u64, now: Duration) -> Option<Duration> {
        let repeat = self.repeat.filter(|repeat| repeat.serial == serial)?;
        if now < repeat.next {
            return Some(repeat.next - now);
        }
        match repeat.key {
            Repeated::Nav(nav) => self.navigate(nav),
            Repeated::Replay(key) => {
                if let Some(active) = self.active.as_mut().filter(|active| active.held.is_none()) {
                    let reaction = active.entry.dialog.key(&key, &mut active.state, now);
                    self.commands.push(UiCommand::RepaintHost);
                    self.react(reaction, now);
                }
            }
        }
        // A repeat that answered the dialog is over with it.
        let next = repeat.interval;
        self.repeat = self.repeat.map(|_| Repeat {
            next: now + next,
            ..repeat
        });
        self.repeat.map(|_| next)
    }

    /// Moves the keyboard focus as `nav` says.
    fn navigate(&mut self, nav: NavKey) {
        if self.held() {
            return;
        }
        let (Some(active), Some(theme)) = (&mut self.active, &self.theme) else {
            return;
        };
        if !active.ensure_layout(theme) {
            return;
        }
        let Some(layout) = &active.layout else {
            return;
        };
        if nav::navigate(&layout.frame, &mut active.state, nav) {
            self.commands.push(UiCommand::RepaintHost);
        }
    }

    /// Activates the widget with the keyboard focus, `how`.
    fn activate_focused(&mut self, how: Activation, now: Duration) {
        if self.held() {
            return;
        }
        let (Some(active), Some(theme)) = (&mut self.active, &self.theme) else {
            return;
        };
        if !active.ensure_layout(theme) {
            return;
        }
        // Only a widget that can still be focused (a button may have been disabled since).
        let focused = active.state.focused.filter(|id| {
            active
                .layout
                .as_ref()
                .is_some_and(|layout| layout.frame.stop_of(*id).is_some())
        });
        let Some(id) = focused else {
            return;
        };
        let reaction = active.entry.dialog.activate(id, how, now);
        self.react(reaction, now);
    }

    /// The pointer moved to `location` (global); `host_area` is the host output's area in the
    /// global space.
    pub(crate) fn pointer_motion(&mut self, location: Point<f64, Logical>, host_area: Option<Rectangle<i32, Logical>>) {
        let Some(active) = self.active.as_mut().filter(|active| active.held.is_none()) else {
            return;
        };
        active.pointer = host_area.map(|area| (location, area));
        self.hover(true);
    }

    /// The pointer is at `location` (global) without having moved: the dialog appeared, or moved
    /// to another output, where the pointer is. What it hovers is worked out, but the dialog is
    /// not told it moved onto it ([`Dialog::hover_changed`]).
    pub(crate) fn pointer_placed(&mut self, location: Point<f64, Logical>, host_area: Option<Rectangle<i32, Logical>>) {
        let Some(active) = self.active.as_mut().filter(|active| active.held.is_none()) else {
            return;
        };
        active.pointer = host_area.map(|area| (location, area));
        self.hover(false);
    }

    /// The pointer is at `spot` now (`None`: over no output), as the compositor works it out
    /// after each motion, wherever the pointer is. A dialog that follows it anywhere (the colour
    /// picker) is told; when what it draws follows, the outputs the pointer left and reached are
    /// drawn again.
    pub(crate) fn pointer_spot(&mut self, spot: Option<PointerSpot>) {
        if self.spot == spot {
            return;
        }
        let left = std::mem::replace(&mut self.spot, spot).map(|spot| spot.output);
        let Some(active) = self.active.as_mut().filter(|active| active.held.is_none()) else {
            return;
        };
        if active.entry.dialog.pointer_moved(self.spot.as_ref()) {
            let reached = self.spot.as_ref().map(|spot| spot.output.clone());
            for output in left.into_iter().chain(reached) {
                self.repaint_output(output);
            }
        }
        self.dialog_called();
    }

    /// Whether the visible dialog follows the window under the pointer
    /// ([`Dialog::follows_windows`]), and is not held.
    pub(crate) fn follows_windows(&self) -> bool {
        self.active
            .as_ref()
            .is_some_and(|active| active.held.is_none() && active.entry.dialog.follows_windows())
    }

    /// The window under the pointer is `window` now: the visible dialog, if it follows windows,
    /// is told, and what it draws differently is drawn again.
    pub(crate) fn window_under(&mut self, window: Option<WindowUnder>) {
        if !self.follows_windows() {
            return;
        }
        if let Some(active) = self.active.as_mut() {
            active.entry.dialog.window_under(window.as_ref());
        }
        self.dialog_called();
    }

    /// Updates what the pointer hovers, after it or the dialog under it moved; `moved`: the pointer
    /// did.
    fn hover(&mut self, moved: bool) {
        if self.held() {
            return;
        }
        let (Some(active), Some(theme)) = (&mut self.active, &self.theme) else {
            return;
        };
        if !active.ensure_layout(theme) {
            return;
        }
        let point = active.card_point();
        let Some(layout) = &active.layout else {
            return;
        };
        let before = active.state.hover;
        active.kit_cursor = nav::pointer_motion(&layout.frame, &mut active.state, point);
        active.on_card = point.is_some_and(|point| layout.frame.bounds().to_f64().contains(point));
        let hovered = active.state.hover != before;
        if hovered {
            self.commands.push(UiCommand::RepaintHost);
        }
        if hovered && moved && active.entry.dialog.hover_changed(active.state.hover) {
            active.dirty = true;
            self.commands.push(UiCommand::RepaintHost);
        }
        self.update_cursor();
        if hovered && moved {
            self.dialog_called();
        }
    }

    /// Asks for the pointer's shape over the dialogs where it is, if it changed: the dialog's
    /// own ([`Dialog::cursor`]), else the card's widgets' — or off the card of a raw-pointer
    /// dialog, the one it gives there ([`Dialog::cursor_at`]).
    fn update_cursor(&mut self) {
        let Some(active) = self.active.as_ref().filter(|active| active.held.is_none()) else {
            return;
        };
        let dialog = &active.entry.dialog;
        let cursor = if dialog.raw_pointer() && !active.on_card {
            dialog.cursor_at(self.spot.as_ref()).unwrap_or(CursorIcon::Default)
        } else {
            dialog.cursor().unwrap_or(active.kit_cursor)
        };
        if self.cursor != Some(cursor) {
            self.cursor = Some(cursor);
            self.commands.push(UiCommand::Cursor(cursor));
        }
    }

    /// A pointer button went down or up at `now`. The left one operates the dialog; a click
    /// anywhere but on its widgets does nothing, unless the dialog takes clicks off its card
    /// ([`Dialog::clicked`]): a press and a release both off the card. A raw-pointer dialog
    /// gets every button off its card as it is ([`Dialog::pointer_button`]).
    pub(crate) fn pointer_button(&mut self, button: u32, state: ButtonState, now: Duration) {
        self.now = now;
        if self.held() {
            return;
        }
        let (Some(active), Some(theme)) = (&mut self.active, &self.theme) else {
            return;
        };
        if !active.ensure_layout(theme) {
            return;
        }
        let point = active.card_point();
        let Some(layout) = &active.layout else {
            return;
        };
        let on_card = point.is_some_and(|point| layout.frame.bounds().to_f64().contains(point));
        if active.entry.dialog.raw_pointer() {
            let raw = match state {
                // A press off the card starts a raw press; while one lasts, every button is raw.
                ButtonState::Pressed => {
                    let raw = !on_card || active.raw_press.is_some();
                    if raw && active.raw_press.is_none() {
                        active.raw_press = Some(button);
                    }
                    raw
                }
                ButtonState::Released => match active.raw_press {
                    Some(pressed) => {
                        if pressed == button {
                            active.raw_press = None;
                        }
                        true
                    }
                    // The left button's release after a press on the card is the widgets'.
                    None => button != BTN_LEFT && !on_card,
                },
            };
            if raw {
                let reaction = active
                    .entry
                    .dialog
                    .pointer_button(button, state, self.spot.as_ref(), &self.mods, now);
                self.react(reaction, now);
                return;
            }
        }
        if button != BTN_LEFT {
            return;
        }
        let outside = match state {
            ButtonState::Pressed => {
                active.press_outside = !on_card;
                false
            }
            ButtonState::Released => std::mem::take(&mut active.press_outside) && !on_card,
        };
        if outside {
            if let Some(spot) = &self.spot {
                let reaction = active.entry.dialog.clicked(spot, now);
                self.react(reaction, now);
            }
            return;
        }
        let before = active.state.clone();
        let clicked = match (state, point) {
            (ButtonState::Pressed, Some(point)) => {
                nav::press(&layout.frame, &mut active.state, point);
                None
            }
            (ButtonState::Released, Some(point)) => nav::release(&layout.frame, &mut active.state, point),
            (ButtonState::Released, None) => {
                active.state.pressed = None;
                None
            }
            (ButtonState::Pressed, None) => None,
        };
        if active.state != before {
            self.commands.push(UiCommand::RepaintHost);
        }
        let Some(id) = clicked else {
            return;
        };
        let double = active
            .last_click
            .is_some_and(|(last, at)| last == id && now.saturating_sub(at) < DOUBLE_CLICK);
        // A third click starts over.
        active.last_click = (!double).then_some((id, now));
        let reaction = active.entry.dialog.activate(id, Activation::Click { double }, now);
        self.react(reaction, now);
    }

    /// The wheel or a touchpad scrolled `delta` logical pixels (positive: down): the scroll view
    /// under the pointer scrolls; off the card, a raw-pointer dialog gets it
    /// ([`Dialog::pointer_axis`]).
    pub(crate) fn pointer_axis(&mut self, delta: f64) {
        if self.held() {
            return;
        }
        let (Some(active), Some(theme)) = (&mut self.active, &self.theme) else {
            return;
        };
        if !active.ensure_layout(theme) {
            return;
        }
        let point = active.card_point();
        let Some(layout) = &active.layout else {
            return;
        };
        let on_card = point.is_some_and(|point| layout.frame.bounds().to_f64().contains(point));
        if !on_card && active.entry.dialog.raw_pointer() {
            let reaction = active.entry.dialog.pointer_axis(delta, self.spot.as_ref(), &self.mods);
            // The wheel brings no time: an answer from it is as of the last input that did.
            self.react(reaction, self.now);
            return;
        }
        let Some(point) = point else {
            return;
        };
        if nav::scroll(&layout.frame, &mut active.state, point, delta) {
            self.commands.push(UiCommand::RepaintHost);
            // The content moved under the pointer.
            self.hover(false);
        }
    }

    /// The keyboard focus was asked to go to `focus` while the dialogs hold the keyboard: it
    /// goes there when they close.
    pub(crate) fn focus_requested(&mut self, focus: Option<KeyboardFocusTarget>) {
        if self.is_modal() {
            self.restore.request(focus);
        }
    }

    /// One of the grabs ended. Unless the session ended it, something else took its place.
    pub(crate) fn grab_ended(&mut self) {
        if self.is_modal() {
            self.commands.push(UiCommand::Regrab);
        }
    }

    // ---- deferred work ----------------------------------------------------------------------

    /// Whether [`Skarn::ui_apply`] has something to do.
    pub(crate) fn has_commands(&self) -> bool {
        !self.commands.is_empty()
    }

    fn take_commands(&mut self) -> Vec<UiCommand> {
        std::mem::take(&mut self.commands)
    }

    /// Has [`Skarn::ui_apply`] run once the event loop polls again, if there is something to do.
    fn wake(&self) {
        if let (false, Some(ping)) = (self.commands.is_empty(), &self.wake) {
            ping.ping();
        }
    }

    // ---- drawing ----------------------------------------------------------------------------

    /// The dialogs' render elements on `output`, front to back: the visible dialog's card on its
    /// host, what it draws besides ([`Dialog::output_elements`]), and the scrim on every output
    /// while dialogs are up, unless the visible dialog leaves the screen undimmed. Drawn at
    /// `scale` for the colour state `output_color`; the pictures come from `capture` (none in
    /// the offscreen preview).
    pub(crate) fn output_elements(
        &mut self,
        output: &Output,
        renderer: &mut VulkanRenderer,
        deco: &mut Decorations,
        capture: Option<&CaptureState>,
        scale: Scale<f64>,
        output_color: &OutputColorState,
    ) -> Vec<SkarnRenderElement> {
        if !self.is_modal() {
            return Vec::new();
        }
        // A config reload restyles the dialogs.
        let generation = deco.generation();
        let theme = match self.theme.take() {
            Some(theme) if theme.generation == generation => theme,
            _ => Theme::new(deco.config(), generation),
        };
        let mut elements = Vec::new();
        // One that answered and holds the seat draws nothing.
        if let Some(active) = self.active.as_mut().filter(|active| active.held.is_none()) {
            if active.host == *output {
                elements = active.paint(&theme, renderer, deco, capture, scale, output_color);
            }
            let dialog = &mut active.entry.dialog;
            elements.extend(dialog.output_elements(output, renderer, deco, scale, output_color));
        }
        let scrim = self.active.as_ref().map_or(true, |active| active.entry.dialog.scrim());
        if let Some(mode) = output.current_mode().filter(|_| scrim) {
            let size = output.current_transform().transform_size(mode.size);
            let scrim = self.scrims.entry(output.name()).or_insert_with(Scrim::new);
            let element = scrim.element(size, theme.scrim.to_color32f());
            elements.push(SkarnRenderElement::Solid(ColorManaged::new(
                element,
                ImageDescription::SDR_SRGB,
                output_color,
            )));
        }
        self.theme = Some(theme);
        elements
    }

    /// The visible dialog's widget state (for the preview's checks).
    pub(crate) fn widget_state(&self) -> Option<&WidgetState> {
        self.active.as_ref().map(|active| &active.state)
    }
}

#[cfg(test)]
impl Ui {
    /// Whether the visible dialog draws anything: a card with something on it, or the scrim.
    pub(crate) fn draws(&mut self) -> bool {
        let (Some(theme), Some(active)) = (self.theme.clone(), self.active.as_mut()) else {
            return false;
        };
        let card = active.ensure_layout(&theme) && active.layout.as_ref().is_some_and(|l| !l.frame.prims.is_empty());
        card || active.entry.dialog.scrim()
    }

    /// Where widget `id` has its centre on the visible dialog's host output, output-local.
    pub(crate) fn centre_of(&mut self, id: WidgetId) -> Option<Point<f64, Logical>> {
        let (theme, active) = (self.theme.clone()?, self.active.as_mut()?);
        active.ensure_layout(&theme);
        let layout = active.layout.as_ref()?;
        // A widget that is no focus stop (a tile's close button) is where the pointer finds it.
        let at = layout.frame.stop_of(id).map(|stop| stop.rect).or_else(|| {
            let hit = layout.frame.hits.iter().rev().find(|hit| hit.id == id)?;
            Some(hit.rect)
        })?;
        let origin = active.entry.dialog.card_origin(layout.key.host, layout.frame.size);
        Some(origin.to_f64() + at.loc.to_f64() + Point::from((f64::from(at.size.w) / 2.0, f64::from(at.size.h) / 2.0)))
    }

    /// What [`Skarn::ui_apply`] does with dialogs, for the tests of their owners (the portal
    /// protocol's): shows the next waiting dialog on `host` at `now` (refused as `unavailable`
    /// without one), ends the session when none is left, and returns the answers, which the
    /// tests send themselves. There is no seat to take, nothing to repaint and no pointer.
    pub(crate) fn apply_detached(&mut self, host: Option<&Output>, now: Duration) -> Vec<(ModalOwner, Outcome)> {
        if !self.is_modal() && !self.queue.is_empty() {
            self.commands.push(UiCommand::Next);
        }
        let mut answers = Vec::new();
        loop {
            let commands = self.take_commands();
            if commands.is_empty() {
                return answers;
            }
            for command in commands {
                match command {
                    UiCommand::Answer(owner, outcome) => answers.push((owner, outcome)),
                    UiCommand::Next => self.show_next_detached(host, now),
                    _ => {}
                }
            }
        }
    }

    /// What [`Skarn::ui_show_next`] does, for [`Ui::apply_detached`].
    fn show_next_detached(&mut self, host: Option<&Output>, now: Duration) {
        while let Some(entry) = self.next_entry() {
            let Some(host) = host else {
                self.refuse(entry.owner, Cancel::Unavailable);
                continue;
            };
            if !self.is_modal() {
                self.begin(None);
            }
            let theme = Theme::new(&crate::decor::DecorationsConfig::default(), 1);
            self.show(entry, host, theme, now);
            return;
        }
        if self.is_modal() {
            self.end();
        }
    }
}

/// The navigation a key asks for: Tab and Shift+Tab, the arrows, Home and End, Page Up and
/// Page Down, the keypad's too.
pub(crate) fn nav_key(key: &UiKey) -> Option<NavKey> {
    Some(match key.modified {
        Keysym::Tab if key.mods.shift => NavKey::Previous,
        Keysym::Tab => NavKey::Next,
        Keysym::ISO_Left_Tab => NavKey::Previous,
        Keysym::Up | Keysym::KP_Up => NavKey::Arrow(Direction::Up),
        Keysym::Down | Keysym::KP_Down => NavKey::Arrow(Direction::Down),
        Keysym::Left | Keysym::KP_Left => NavKey::Arrow(Direction::Left),
        Keysym::Right | Keysym::KP_Right => NavKey::Arrow(Direction::Right),
        Keysym::Home | Keysym::KP_Home => NavKey::First,
        Keysym::End | Keysym::KP_End => NavKey::Last,
        Keysym::Page_Up | Keysym::KP_Page_Up => NavKey::PageUp,
        Keysym::Page_Down | Keysym::KP_Page_Down => NavKey::PageDown,
        _ => return None,
    })
}

/// The screencast pickers among `modals` (owners and the windows they were asked from) whose
/// window is `gone`.
fn orphaned_pickers<'a, W: 'a>(
    modals: impl Iterator<Item = (&'a ModalOwner, Option<&'a W>)>,
    gone: impl Fn(&W) -> bool,
) -> Vec<ModalOwner> {
    modals
        .filter(|(owner, parent)| matches!(owner, ModalOwner::Picker(_)) && parent.is_some_and(&gone))
        .map(|(owner, _)| owner.clone())
        .collect()
}

/// Where a card of size `card` goes on a host output of logical size `host`: centred on the
/// whole output (not the part panels leave free, so a panel coming or going does not move it),
/// output-local.
pub fn card_origin(host: Size<i32, Logical>, card: Size<i32, Logical>) -> Point<i32, Logical> {
    centred(Rectangle::from_size(host), card).loc
}

/// The size of `output` in logical pixels, as the space lays it out, and its scale; `None`
/// without a mode.
pub fn output_logical(output: &Output) -> Option<(Size<i32, Logical>, f64)> {
    let mode = output.current_mode()?;
    let scale = output.current_scale().fractional_scale();
    let size = output
        .current_transform()
        .transform_size(mode.size)
        .to_f64()
        .to_logical(scale)
        .to_i32_ceil();
    Some((size, scale))
}

/// Which of `outputs` (their areas in the global space) a dialog goes on: the one that shows
/// most of `parent`, the window it was asked from; else the one that shows most of `focused`,
/// where the user was working; else the one under `pointer`; else the first. The first of
/// outputs that show as much. `None` without outputs.
fn choose_host(
    outputs: &[Rectangle<i32, Logical>],
    parent: Option<Rectangle<i32, Logical>>,
    focused: Option<Rectangle<i32, Logical>>,
    pointer: Point<f64, Logical>,
) -> Option<usize> {
    let most = |area: Rectangle<i32, Logical>| {
        outputs
            .iter()
            .enumerate()
            .filter_map(|(index, output)| {
                let shown = output.intersection(area)?;
                Some((index, i64::from(shown.size.w) * i64::from(shown.size.h)))
            })
            .filter(|(_, shown)| *shown > 0)
            .fold(None, |best: Option<(usize, i64)>, (index, shown)| match best {
                Some((_, most)) if most >= shown => best,
                _ => Some((index, shown)),
            })
            .map(|(index, _)| index)
    };
    parent
        .and_then(most)
        .or_else(|| focused.and_then(most))
        .or_else(|| outputs.iter().position(|output| output.to_f64().contains(pointer)))
        .or_else(|| (!outputs.is_empty()).then_some(0))
}

// ---- the compositor's side ------------------------------------------------------------------

impl Skarn {
    /// Shows `modal` for `owner`, asked from the window `parent`: now, or after the dialogs
    /// before it. The owner is answered through [`Skarn::ui_answer`] exactly once, unless it
    /// goes away first ([`Ui::remove_owner`]); at once with `unavailable` when there is no
    /// output or there are [`MAX_MODALS`] dialogs already.
    pub fn ui_open(&mut self, modal: Modal, owner: ModalOwner, parent: Option<Window>) {
        self.ui_ensure_wake();
        if self.space.outputs().next().is_none() {
            debug!(?owner, "no output to show a dialog on; refused");
            self.ui.refuse(owner, Cancel::Unavailable);
        } else if self.ui.enqueue(modal, owner, parent) && !self.ui.is_modal() {
            self.ui_show_next();
        }
        self.ui_apply();
    }

    /// Does what the UI left to do (see the module documentation): sends answers, shows the
    /// next dialog or ends the session, repaints, sets the pointer's shape, arms key repeat and
    /// takes the seat back. Never called from a grab callback.
    pub fn ui_apply(&mut self) {
        debug_assert!(!self.ui.in_grab, "ui_apply runs inside a grab callback");
        // What the panel's polkit dialog left for the panel (an answer to send, S2 CMP.15).
        self.panel_polkit_drain();
        let (mut repaint_host, mut repaint_all) = (false, false);
        let mut repaint = Vec::new();
        loop {
            let commands = self.ui.take_commands();
            if commands.is_empty() {
                break;
            }
            for command in commands {
                match command {
                    UiCommand::Answer(owner, outcome) => self.ui_answer(owner, outcome),
                    UiCommand::Closed(Modal(mut dialog)) => dialog.closed(self),
                    UiCommand::Next => self.ui_show_next(),
                    UiCommand::RepaintHost => repaint_host = true,
                    UiCommand::RepaintOutput(name) => repaint.push(name),
                    UiCommand::RepaintAll => repaint_all = true,
                    UiCommand::Host(name) => self.ui_rehost(&name),
                    UiCommand::Cursor(icon) => self.ui_set_cursor(icon),
                    UiCommand::Repeat { serial, after } => self.ui_arm_repeat(serial, after),
                    UiCommand::Regrab => self.ui_regrab(),
                    UiCommand::Request(Request::CloseWindow(identifier)) => self.switcher_close(&identifier),
                }
            }
        }
        // What the visible dialog shows changed: its live pictures follow.
        if repaint_all || repaint_host {
            self.ui_update_thumbnails();
        }
        if repaint_all {
            self.schedule_repaint_all();
            return;
        }
        if let Some(host) = self.ui.host().filter(|_| repaint_host) {
            repaint.push(host.name());
        }
        let outputs: Vec<Output> = self
            .space
            .outputs()
            .filter(|output| repaint.contains(&output.name()))
            .cloned()
            .collect();
        for output in outputs {
            self.schedule_repaint_output(&output);
        }
    }

    /// The visible dialog answers `outcome`, as its user has it answer: for the tests of what
    /// follows an answer, which need not wait for a button's guard.
    #[cfg(test)]
    pub(crate) fn ui_answer_visible(&mut self, outcome: Outcome) {
        self.ui.finish(Some(outcome));
        self.ui_apply();
    }

    /// Sends `outcome` to `owner`, whose dialog closed, through [`crate::portal::protocol`].
    fn ui_answer(&mut self, owner: ModalOwner, outcome: Outcome) {
        debug!(?owner, ?outcome, "dialog answer");
        match (owner, outcome) {
            (ModalOwner::Picker(picker), Outcome::Picker(outcome)) => {
                crate::portal::protocol::answer_picker(&mut self.portal, &picker, outcome);
            }
            (ModalOwner::Shortcuts(dialog), Outcome::Shortcuts(outcome)) => {
                crate::portal::protocol::answer_shortcuts(&mut self.portal, &dialog, outcome);
            }
            (ModalOwner::ColorPicker(picker), Outcome::ColorPicker(outcome)) => {
                crate::portal::protocol::answer_color_picker(&mut self.portal, &picker, outcome);
            }
            (ModalOwner::Remote(session), Outcome::Consent(outcome)) => self.remote_consent_answered(&session, outcome),
            (ModalOwner::Screenshot(id), Outcome::Screenshot(outcome)) => self.screenshot_ui_answered(id, outcome),
            (ModalOwner::Ipc { conn, job, pick }, outcome) => self.ipc_pick_answered(conn, job, pick, outcome),
            (ModalOwner::Polkit(req), Outcome::Polkit(_)) => self.panel_polkit_answered(req),
            (ModalOwner::Switcher, Outcome::Switcher(outcome)) => self.switcher_answered(outcome),
            // A dialog answers in its own kind, and a cancelled one as its owner says
            // (`ModalOwner::cancelled`): anything else is a bug, and the owner gets nothing.
            (owner, outcome) => warn!(?owner, ?outcome, "a dialog answered what its owner does not take"),
        }
    }

    /// `window` closed for good ([`Skarn::on_window_closed`]): the screencast pickers asked from
    /// it, shown or waiting, are cancelled (`parent_closed`). Other dialogs stay: a shortcuts
    /// dialog's window only chose its output.
    pub(crate) fn ui_window_closed(&mut self, window: &Window) {
        for owner in orphaned_pickers(self.ui.modals(), |parent| parent == window) {
            debug!(?owner, "the window a picker was asked from closed");
            self.ui.cancel(owner, Cancel::ParentClosed);
        }
        // The window switcher drops the tile of a window that went.
        if self.ui.modals().any(|(owner, _)| *owner == ModalOwner::Switcher) {
            self.ui_refresh_active();
            self.ui.wake();
        }
    }

    /// A key went down while dialogs are up (the keyboard filter hands it over, see
    /// [`crate::input`]).
    pub(crate) fn ui_key(&mut self, key: UiKey) {
        let now = self.clock.now().into();
        let general = &self.config.general;
        let repeat = RepeatInfo::new(general.repeat_delay, general.repeat_rate);
        self.ui.key(&key, now, repeat);
        self.ui_apply();
    }

    /// A key went up whose press went to the dialogs.
    pub(crate) fn ui_key_released(&mut self, keycode: Keycode) {
        self.ui.key_released(keycode);
        // The keyboard's modifiers are those after the release: the keyboard handling is over.
        if let Some(keyboard) = self.seat.get_keyboard() {
            self.ui.modifiers_changed(&keyboard.modifier_state());
        }
    }

    /// Shows the next waiting dialog, starting a session if none runs; ends the session when
    /// none is left. A dialog that has no output to go on is answered `unavailable`.
    fn ui_show_next(&mut self) {
        // Nothing shows while the session is locked. A session whose dialogs all closed
        // meanwhile ends; the focus it took goes where the lock gives the keyboard at unlock.
        if self.ui.suspended {
            if self.ui.session.is_some() && self.ui.active.is_none() && self.ui.queue.is_empty() {
                let target = self.ui.end().target(|focus| self.ui_focus_shown(focus));
                self.lock_keeps_keyboard(target);
                debug!("the dialogs closed while the session was locked");
            }
            return;
        }
        while let Some(mut entry) = self.ui.next_entry() {
            let Some(host) = self.ui_host(entry.parent.as_ref()) else {
                debug!(owner = ?entry.owner, "no output to show a dialog on; refused");
                self.ui.refuse(entry.owner, Cancel::Unavailable);
                continue;
            };
            if !self.ui.is_modal() {
                self.ui_start_session();
            }
            // What the dialog shows is as things are now, not as they were when it was asked
            // for (a picker waiting in the queue saw no windows come and go).
            entry.dialog.refresh(self);
            if let Err(reason) = entry.dialog.prepare(self) {
                debug!(owner = ?entry.owner, ?reason, "the dialog cannot show; refused");
                self.ui.refuse(entry.owner, reason);
                // It gives back whatever it took before it failed.
                entry.dialog.closed(self);
                continue;
            }
            let theme = Theme::new(self.decorations.config(), self.decorations.generation());
            self.ui.show(entry, &host, theme, self.clock.now().into());
            // What the pointer is over, and its shape, from the start.
            let location = self.pointer.current_location();
            let area = self.space.output_geometry(&host);
            self.ui.pointer_placed(location, area);
            let spot = self.ui_pointer_spot(location);
            self.ui.pointer_spot(spot);
            return;
        }
        if self.ui.is_modal() {
            self.ui_end_session();
        }
    }

    /// Moves the visible dialog's card to the output named `name`, which it asked for, if that
    /// output exists ([`Ui::rehost`]), and works out again what the pointer is over there.
    fn ui_rehost(&mut self, name: &str) {
        let Some(output) = self.space.outputs().find(|output| output.name() == name).cloned() else {
            return;
        };
        if self.ui.host().as_ref() == Some(&output) {
            return;
        }
        self.ui.rehost(&output);
        let area = self.space.output_geometry(&output);
        self.ui.pointer_placed(self.pointer.current_location(), area);
    }

    /// Where the pointer at `location` (global) is, for the dialogs: the output under it and the
    /// pixel of that output's captures ([`PointerSpot::on`]); `None` off every output. A dialog
    /// that follows windows is told the window there first ([`Ui::window_under`]).
    pub(crate) fn ui_pointer_spot(&mut self, location: Point<f64, Logical>) -> Option<PointerSpot> {
        if self.ui.follows_windows() {
            let under = self.pick_window_under(location);
            self.ui.window_under(under);
        }
        let output = self.space.output_under(location).next()?;
        let area = self.space.output_geometry(output)?;
        PointerSpot::on(output, area, location)
    }

    /// The output a dialog asked from `parent` goes on (see [`choose_host`]).
    fn ui_host(&self, parent: Option<&Window>) -> Option<Output> {
        let outputs: Vec<(Output, Rectangle<i32, Logical>)> = self
            .space
            .outputs()
            .filter_map(|output| Some((output.clone(), self.space.output_geometry(output)?)))
            .collect();
        let parent = parent.and_then(|window| self.space.element_bbox(window));
        // During a session nothing has the focus: where the user was is where it goes back to.
        let focus = if self.ui.is_modal() {
            self.ui.restore.target(|focus| self.ui_focus_shown(focus))
        } else {
            self.keyboard_focus()
        };
        let focused = focus.and_then(|focus| self.ui_focus_area(&focus));
        let areas: Vec<_> = outputs.iter().map(|(_, area)| *area).collect();
        let host = choose_host(&areas, parent, focused, self.pointer.current_location())?;
        Some(outputs[host].0.clone())
    }

    /// Whether `focus` is shown, so that the keyboard focus can go back to it: a window in the
    /// space (not minimized), a layer surface of an output, a menu of either.
    pub(crate) fn ui_focus_shown(&self, focus: &KeyboardFocusTarget) -> bool {
        let mapped = |window: &Window| self.space.elements().any(|mapped| mapped == window);
        match focus {
            KeyboardFocusTarget::Window(window) => mapped(window),
            KeyboardFocusTarget::Popup(popup) => match self.window_for_surface_tree(popup.wl_surface()) {
                Some(window) => mapped(&window),
                None => self.layer_for_surface(popup.wl_surface()).is_some(),
            },
            KeyboardFocusTarget::Layer(layer) => self.layer_for_surface(layer.wl_surface()).is_some(),
            // Only while the session is locked, and the lock never gives it back.
            KeyboardFocusTarget::Lock(_) => false,
            KeyboardFocusTarget::Shell(shell) => shell.alive(),
        }
    }

    /// Where `focus` is in the global space: its window, or a layer surface's output.
    fn ui_focus_area(&self, focus: &KeyboardFocusTarget) -> Option<Rectangle<i32, Logical>> {
        match focus {
            KeyboardFocusTarget::Window(window) => self.space.element_bbox(window),
            KeyboardFocusTarget::Popup(popup) => self
                .window_for_surface_tree(popup.wl_surface())
                .and_then(|window| self.space.element_bbox(&window)),
            KeyboardFocusTarget::Layer(layer) => self
                .layer_for_surface(layer.wl_surface())
                .and_then(|(output, _)| self.space.output_geometry(&output)),
            KeyboardFocusTarget::Lock(_) | KeyboardFocusTarget::Shell(_) => None,
        }
    }

    /// The keyboard focus a session that starts with `focus` gives back when it ends. A menu
    /// (a popup with the focus) is closed: the dialogs take over its grab, without which it
    /// would stay open and deaf to clicks elsewhere. The focus then goes back to its window or
    /// layer surface.
    fn ui_focus_before(&self, focus: Option<KeyboardFocusTarget>) -> Option<KeyboardFocusTarget> {
        // The panel closes its popups for the dialogs: where it had the keyboard from.
        if let Some(KeyboardFocusTarget::Shell(shell)) = &focus {
            return self.panel_focus_before(shell);
        }
        let Some(KeyboardFocusTarget::Popup(popup)) = focus else {
            return focus;
        };
        let root = find_popup_root_surface(&popup).ok()?;
        let popups: Vec<_> = PopupManager::popups_for_surface(&root)
            .map(|(popup, _)| popup)
            .collect();
        for popup in popups {
            // Children of a popup dismissed before are dismissed already.
            let _ = PopupManager::dismiss_popup(&root, &popup);
        }
        if let Some(window) = self.window_for_surface(&root) {
            return Some(KeyboardFocusTarget::Window(window));
        }
        self.layer_for_surface(&root)
            .map(|(_, layer)| KeyboardFocusTarget::Layer(layer))
    }

    /// Takes the seat for the dialogs: clears the keyboard focus (clients get `leave`, so no
    /// key or modifier stays pressed in them) and grabs the keyboard and the pointer, which
    /// ends an interactive move or resize, a menu's grab and a drag (cancelled). The clients
    /// are sent the leaves under one serial, and the grabs hold another, which no client is
    /// sent ([`grab::take_pointer`]).
    fn ui_start_session(&mut self) {
        let keyboard = self.seat.get_keyboard();
        let previous = keyboard.as_ref().and_then(|keyboard| keyboard.current_focus());
        let previous = self.ui_focus_before(previous);
        let session = self.ui.begin(previous);
        self.ui_take_seat(true, true);
        self.ui_arm_tick(session);
        // The dialogs have every key now: global shortcuts held down come up, and their keys'
        // releases stay away from the dialogs and from clients.
        self.portal.grabs.release_all(self.clock.now().into());
        debug!("dialogs hold the keyboard and the pointer");
        self.on_modal_changed(true);
    }

    /// Gives the seat back: the keyboard focus goes where the session says, if that is still
    /// shown (else to the topmost window), to a window's modal dialog if it has one on screen,
    /// the pointer enters whatever is under it now, the scrim goes.
    fn ui_end_session(&mut self) {
        let target = self.ui.end().target(|focus| self.ui_focus_shown(focus));
        let serial = SERIAL_COUNTER.next_serial();
        let time = self.clock.now().as_millis();
        if let Some(keyboard) = self.seat.get_keyboard() {
            keyboard.unset_grab(self);
            match target {
                // A window under a modal dialog (a menu of it had the focus when the session
                // began) gives the keys to the dialog, as focusing it does.
                Some(KeyboardFocusTarget::Window(window)) if self.modal_dialog(&window).is_some() => {
                    self.focus_window(&window, serial)
                }
                Some(target) => keyboard.set_focus(self, Some(target), serial),
                None => self.refocus_topmost(serial),
            }
        }
        let pointer = self.pointer.clone();
        pointer.unset_grab(self, serial, smithay::backend::input::InputTime::from_millis(time));
        // Not necessarily what was under it when the dialogs appeared.
        let location = pointer.current_location();
        let under = self.surface_under(location);
        let over_surface = under.is_some();
        let focus = under.as_ref().map(|(surface, _)| surface.clone());
        let motion = MotionEvent {
            location,
            serial: SERIAL_COUNTER.next_serial(),
            time: smithay::backend::input::InputTime::from_millis(time),
        };
        pointer.motion(self, under, &motion);
        pointer.frame(self);
        // A pointer lock or confinement the client asked for (a game's) ended when the dialogs took
        // the pointer; it takes effect again now, not with the next motion.
        if let Some(surface) = focus {
            self.activate_pointer_constraint(&surface, location);
        }
        self.ui_cursor = None;
        self.update_decoration_hover(location, over_surface);
        self.refresh_cursor_status();
        debug!("dialogs gave the keyboard and the pointer back");
        self.on_modal_changed(false);
    }

    /// Suspends the dialogs while the session is locked (01 §9.6): a dialog that is up gives
    /// the keyboard and the pointer back (the lock takes them), draws nothing and takes no key;
    /// those waiting keep waiting, and new ones are queued as usual, but none shows before the
    /// unlock ([`Skarn::ui_resume`]).
    pub(crate) fn ui_suspend(&mut self) {
        if self.ui.suspended {
            return;
        }
        let modal = self.ui.is_modal();
        // First, so that the grabs' `unset` does not ask for them back.
        self.ui.suspended = true;
        self.ui.repeat = None;
        if modal {
            let serial = SERIAL_COUNTER.next_serial();
            let time = self.clock.now().as_millis();
            if let Some(keyboard) = self.seat.get_keyboard() {
                keyboard.unset_grab(self);
            }
            let pointer = self.pointer.clone();
            pointer.unset_grab(self, serial, smithay::backend::input::InputTime::from_millis(time));
            self.ui_cursor = None;
            self.refresh_cursor_status();
            debug!("dialogs suspended: the session is locked");
            self.on_modal_changed(false);
        }
        self.schedule_repaint_all();
    }

    /// Brings the dialogs back at unlock (01 §9.6): the visible one takes the seat again and
    /// is seen anew ([`Ui::reshown`]: keys typed into the lock screen cannot land on it), or the
    /// next one waiting shows.
    pub(crate) fn ui_resume(&mut self) {
        if !self.ui.suspended {
            return;
        }
        self.ui.suspended = false;
        let now = self.clock.now().into();
        if self.ui.session.is_some() {
            self.ui_take_seat(true, true);
            debug!("dialogs back: the session is unlocked");
            self.on_modal_changed(true);
            if self.ui.active.is_some() {
                self.ui.reshown(now);
                self.ui.commands.push(UiCommand::RepaintAll);
            } else {
                self.ui_show_next();
            }
        } else if !self.ui.queue.is_empty() {
            self.ui_show_next();
        }
        self.ui_apply();
    }

    /// Takes the keyboard or the pointer back from whatever grab replaced the dialogs' (a
    /// client that guessed the serial of a grab, for instance).
    fn ui_regrab(&mut self) {
        if !self.ui.is_modal() {
            return;
        }
        let keyboard = self.seat.get_keyboard().is_some_and(|keyboard| {
            !keyboard
                .with_grab(|_, grab| grab.is::<UiKeyboardGrab>())
                .unwrap_or(false)
        });
        if keyboard {
            warn!("another grab took the keyboard from the dialogs; taking it back");
        }
        let pointer = !self
            .pointer
            .with_grab(|_, grab| grab.is::<UiPointerGrab>())
            .unwrap_or(false);
        if pointer {
            warn!("another grab took the pointer from the dialogs; taking it back");
        }
        self.ui_take_seat(keyboard, pointer);
    }

    /// Grabs the keyboard and the pointer, as asked, for the dialogs: the clients are sent the
    /// leaves under one serial, and the grabs hold another, which no client is sent, so that no
    /// client can start a drag with it ([`grab::take_pointer`]). A drag in progress is
    /// cancelled.
    fn ui_take_seat(&mut self, keyboard: bool, pointer: bool) {
        let leave = SERIAL_COUNTER.next_serial();
        let serial = SERIAL_COUNTER.next_serial();
        if let Some(keyboard) = self.seat.get_keyboard().filter(|_| keyboard) {
            grab::take_keyboard(self, &keyboard, UiKeyboardGrab::default(), leave, serial);
        }
        if pointer {
            let handle = self.pointer.clone();
            let location = handle.current_location();
            let time = self.clock.now().as_millis();
            grab::take_pointer(self, &handle, || UiPointerGrab::new(location), leave, serial, time);
        }
    }

    /// The pointer's shape over the dialogs, while they are up.
    fn ui_set_cursor(&mut self, icon: CursorIcon) {
        if self.ui.is_modal() && self.ui_cursor != Some(icon) {
            self.ui_cursor = Some(icon);
            self.refresh_cursor_status();
        }
    }

    /// Makes [`Skarn::ui_apply`] run from a ping source when grab callbacks leave work for it.
    fn ui_ensure_wake(&mut self) {
        if self.ui.wake.is_some() {
            return;
        }
        let (ping, source) = match make_ping() {
            Ok(ping) => ping,
            Err(err) => {
                warn!("dialogs react to clicks only with the next input event: {err}");
                return;
            }
        };
        match self.handle.insert_source(source, |(), _, state| state.ui_apply()) {
            Ok(_) => self.ui.wake = Some(ping),
            Err(err) => warn!("dialogs react to clicks only with the next input event: {}", err.error),
        }
    }

    /// Starts the tick of session `session`; it stops with the session.
    fn ui_arm_tick(&mut self, session: u64) {
        let timer = Timer::from_duration(TICK);
        if let Err(err) = self
            .handle
            .insert_source(timer, move |_, _, state| state.ui_tick(session))
        {
            warn!("dialogs will not follow outputs and windows: {}", err.error);
        }
    }

    /// The tick (see the module documentation).
    fn ui_tick(&mut self, session: u64) -> TimeoutAction {
        if self.ui.session != Some(session) {
            return TimeoutAction::Drop;
        }
        // A dialog whose output went away moves to another one; with none left, every
        // dialog is cancelled.
        let lost = self
            .ui
            .active
            .as_ref()
            .filter(|active| {
                !active
                    .host
                    .upgrade()
                    .is_some_and(|host| self.space.outputs().any(|output| *output == host))
            })
            .map(|active| active.entry.parent.clone());
        if let Some(parent) = lost {
            match self.ui_host(parent.as_ref()) {
                Some(host) => self.ui.move_to(&host, self.clock.now().into()),
                None => self.ui.cancel_all(Cancel::Unavailable),
            }
        }
        let outputs: Vec<String> = self.space.outputs().map(|output| output.name()).collect();
        self.ui.prune_scrims(&outputs);
        // Pickers whose window is gone. `Skarn::on_window_closed` cancels them the moment it
        // closes; this is the fallback for a window that went some way it does not see.
        for owner in orphaned_pickers(self.ui.modals(), |parent| !parent.alive()) {
            self.ui.cancel(owner, Cancel::ParentClosed);
        }
        self.ui_refresh_active();
        self.ui.tick(self.clock.now().into());
        // Pictures out of view for a while go, whether anything else changed or not.
        self.ui_update_thumbnails();
        self.ui_apply();
        TimeoutAction::ToDuration(TICK)
    }

    /// Brings the visible dialog's model up to date with the compositor ([`Dialog::refresh`]).
    fn ui_refresh_active(&mut self) {
        // The dialog reads the compositor while it is out of the `Ui`.
        if let Some(mut active) = self.ui.active.take() {
            let changed = active.entry.dialog.refresh(self);
            self.ui.active = Some(active);
            self.ui.refreshed(changed);
        }
    }

    /// Lets the visible dialog act on the time after `after`, once ([`Dialog::tick`]): for a dialog
    /// that waits for a delay of its own, which the tick is too coarse for (the window switcher
    /// appears after 150 ms).
    pub(crate) fn ui_wake_after(&mut self, after: Duration) {
        let inserted = self.handle.insert_source(Timer::from_duration(after), |_, _, state| {
            state.ui.tick(state.clock.now().into());
            state.ui_apply();
            TimeoutAction::Drop
        });
        if let Err(err) = inserted {
            warn!("the dialog appears with the next tick: {}", err.error);
        }
    }

    /// Lets the visible dialog make and drop the thumbnails of its live pictures for its layout
    /// as it is now ([`Dialog::update_thumbnails`]).
    fn ui_update_thumbnails(&mut self) {
        // The dialog reads the compositor while it is out of the `Ui`.
        let Some(mut active) = self.ui.active.take() else {
            return;
        };
        let laid_out = self.ui.theme.as_ref().is_some_and(|theme| active.ensure_layout(theme));
        if let (true, Some(layout)) = (laid_out, &active.layout) {
            let now = self.clock.now().into();
            active
                .entry
                .dialog
                .update_thumbnails(self, &layout.frame, layout.key.scale, now);
        }
        self.ui.active = Some(active);
    }

    /// Repeats the navigation key of repeat `serial` after `after`, and on at the keyboard's
    /// rate while it is held.
    fn ui_arm_repeat(&mut self, serial: u64, after: Duration) {
        let timer = Timer::from_duration(after);
        let inserted = self.handle.insert_source(timer, move |_, _, state| {
            let next = state.ui.repeat(serial, state.clock.now().into());
            state.ui_apply();
            match next {
                Some(after) => TimeoutAction::ToDuration(after),
                None => TimeoutAction::Drop,
            }
        });
        if let Err(err) = inserted {
            warn!("the dialogs' navigation keys do not repeat: {}", err.error);
        }
    }
}

#[cfg(test)]
mod seat_tests;
#[cfg(test)]
mod tests;
