//! Input on the panel's surfaces without a Wayland client (02 §9; A26): the pointer target, the
//! light popup grab, clicks, drags, the wheel, hover timing and the keys the key filter hands
//! over.
//!
//! # The pointer
//!
//! `Skarn::pointer_target` asks the host for a [`ShellHit`] at each of its bands' places in the
//! stack ([`ShellHost::hit`]); a panel surface is no client's, so `surface_under` finds nothing
//! there and the client below gets `leave`. What the pointer does on a surface only changes its
//! [`WidgetState`] and queues [`ShellActivation`]s for the surface's owner
//! ([`ShellHost::take_events`]). Before each pointer or key event the surfaces that show and
//! whose layout is stale are laid out (the modal manager's `ensure_layout` pattern), so hit
//! testing and navigation run on the frames the next paint shows.
//!
//! # Buttons
//!
//! A press on a surface that takes input is **swallowed** with its release: neither Smithay nor
//! a client sees it, so no window is raised or focused and Smithay's button state stays
//! consistent (it saw neither). Before it, while a client holds a grab, the client's grabs end
//! (`end_client_grabs`, A26), or its `xdg_popup` grab would outlive the press. While a popup
//! chain that closes on outside clicks is open, a press anywhere but on that output's popups or
//! bar closes the chain and is swallowed too, so the client under it never sees that click; the
//! next one reaches it. A press on the bar with a popup open reaches the bar (switching popups is
//! one click). The release over the widget the button went down on clicks it, `double` within
//! [`DOUBLE_CLICK`] of the last click on it; right and middle clicks activate on release as well.
//! The wallpaper band is the bare desktop: its presses reach the owner and also do what S1 does
//! on the desktop (the keyboard focus is cleared, the output clicked is the focused one).
//!
//! # Drags, wheel, hover
//!
//! A left press on a [`DragArea`] captures the pointer: `DragStart`, then `DragMove` on every
//! motion wherever the pointer is (no client sees that motion), then `DragEnd` on the release, or
//! as soon as the surface closes, the session locks or a dialog opens. The wheel scrolls the
//! innermost scroll view of its axis under the pointer (a notch is 48 px), else it is a `Wheel`
//! for the widget under it. Hovering is timed per hit ([`HitOpts`]): `HoverEnter` after the
//! widget's delay, `HoverLeave` after its grace (none if the pointer comes back meanwhile), and a
//! tooltip is due once the pointer rested on a widget that has one for [`TOOLTIP_DELAY`]. The
//! times are monotonic and given by the caller, so tests drive a made-up clock; one timer wakes
//! the host for the earliest of them.
//!
//! # Keys
//!
//! A key the filter hands over (`KeyAction::Shell`) goes to the surface with the keyboard: the
//! kit's navigation (Tab, the arrows, Home, End, Page Up and Down) moves its focus, Enter and
//! Space activate the focused widget, and everything else, the text a field types, Escape,
//! Delete, chords, an arrow with nowhere to go (a menu's Left and Right), is queued for the owner
//! ([`ShellHost::take_keys`]), and so is Home, End, Page Up or Down that moves no focus (within a
//! virtual grid, or with nothing to page: the calendar turns its months with them). A submenu
//! open over the surface gets its keys. In a text field the keys that edit text (Left, Right,
//! Home, End, Space) are the owner's too. Arrows, Backspace and Delete repeat at the keyboard's
//! rate while held. Synthetic input never reaches the secure band: its presses and scrolls are
//! dropped here, and the key filter refuses its keys.

use std::time::Duration;

use smithay::{
    backend::input::{AxisSource, ButtonState},
    input::{keyboard::Keycode, pointer::AxisFrame, pointer::CursorIcon},
    reexports::{
        calloop::{
            timer::{TimeoutAction, Timer},
            RegistrationToken,
        },
        wayland_server::protocol::wl_surface::WlSurface,
    },
    utils::{Logical, Point, SERIAL_COUNTER},
};
use tracing::{trace, warn};

use super::{Band, Dismiss, KeyboardMode, MouseButton, ShellActivation, ShellHost, ShellId};
use crate::{
    decor::PointerTarget,
    input::InputSource,
    state::{KeyboardFocusTarget, Skarn},
    ui::{
        kit::{
            nav::{self, Direction, NavKey},
            Axis, DragArea, Frame, HitOpts, WidgetId, WidgetState, TOOLTIP_DELAY,
        },
        Activation, RepeatInfo, UiKey, DOUBLE_CLICK,
    },
};

/// The Linux input codes of the mouse buttons shell surfaces act on.
const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;
const BTN_MIDDLE: u32 = 0x112;

/// How far a wheel notch scrolls a scroll view (02 §9.6): three 16 px rows.
const NOTCH: f64 = 48.0;

/// What the pointer is over on one of the panel's surfaces (02 §9.1).
#[derive(Clone, Debug, PartialEq)]
pub struct ShellHit {
    pub id: ShellId,
    pub band: Band,
    /// The output the surface is on.
    pub output: String,
    /// Where on the surface (surface-local logical pixels).
    pub local: Point<f64, Logical>,
    /// The front-most widget there, if any.
    pub widget: Option<WidgetId>,
    /// The pointer's shape there.
    pub cursor: CursorIcon,
}

/// The button a Linux input code is, for the owner; `None` for the others (side buttons), which
/// are swallowed on a surface without clicking anything.
pub fn mouse_button(code: u32) -> Option<MouseButton> {
    match code {
        BTN_LEFT => Some(MouseButton::Left),
        BTN_RIGHT => Some(MouseButton::Right),
        BTN_MIDDLE => Some(MouseButton::Middle),
        _ => None,
    }
}

/// A button that went down on a surface.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Press {
    id: ShellId,
    code: u32,
    /// Whether it was swallowed (every press but the wallpaper's).
    swallowed: bool,
}

/// A drag running (02 §9.5).
#[derive(Clone, Debug, PartialEq)]
struct Drag {
    id: ShellId,
    code: u32,
    /// The area, surface-local.
    area: DragArea,
}

/// The widget under the pointer, and how far its hover timing got.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Hovered {
    id: ShellId,
    widget: WidgetId,
    opts: HitOpts,
    /// When the pointer came onto it.
    since: Duration,
    /// Whether it heard `HoverEnter`.
    entered: bool,
    /// Whether a button went down on it since (no tooltip then).
    pressed: bool,
}

/// A widget the pointer left that hears `HoverLeave` at `at` unless the pointer comes back.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Leaving {
    id: ShellId,
    widget: WidgetId,
    at: Duration,
}

/// A key held on a surface, repeated at the keyboard's rate.
#[derive(Clone, Copy, Debug)]
struct Repeat {
    serial: u64,
    id: ShellId,
    key: UiKey,
    interval: Duration,
}

/// What the host keeps of the seat (see the module documentation).
#[derive(Debug, Default)]
pub(crate) struct HostInput {
    /// Buttons whose press the panel took: their releases are the panel's too.
    swallowed: Vec<u32>,
    press: Option<Press>,
    drag: Option<Drag>,
    /// The last click, for double clicks: the widget, the button and when.
    last_click: Option<(ShellId, WidgetId, MouseButton, Duration)>,
    hovered: Option<Hovered>,
    leaving: Vec<Leaving>,
    /// The widget whose tooltip is due.
    tooltip: Option<(ShellId, WidgetId)>,
    /// The hover timer and when it fires.
    hover_timer: Option<(RegistrationToken, Duration)>,
    repeat: Option<Repeat>,
    repeats: u64,
    /// Whether the pointer event being delivered is synthetic (dropped on the secure band).
    pub(super) synthetic: bool,
    /// The keyboard (`focus`): the surface holding it and what it gives it back to.
    pub(super) keyboard: Option<super::focus::Hold>,
    /// A surface that asked for the keyboard (opened `OnOpen`, clicked `OnClick`).
    pub(super) wish: Option<ShellId>,
    /// The keyboard's holder closed: where the keyboard goes back to.
    pub(super) released: Option<super::focus::Released>,
}

impl ShellHost {
    /// The surface of `band` on `output` at `point` (output-local) that takes the pointer, front
    /// to back, if one shows there (02 §9.1). Surfaces not placed yet are not there: they are
    /// not on screen either.
    pub fn hit(&self, band: Band, output: &str, point: Point<f64, Logical>) -> Option<ShellHit> {
        if !self.visible(output).band(band) || (band == Band::Bar && !self.bar_takes_input(output)) {
            return None;
        }
        self.stack(band, output).into_iter().rev().find_map(|id| {
            let surface = &self.surfaces[&id];
            let rect = surface.rect.filter(|_| surface.spec.input)?;
            if !rect.to_f64().contains(point) {
                return None;
            }
            let local = point - rect.loc.to_f64();
            let hit = surface.laid.as_ref().and_then(|laid| laid.frame.hit_at(local));
            Some(ShellHit {
                id,
                band,
                output: output.to_owned(),
                local,
                widget: hit.map(|hit| hit.id),
                cursor: hit.map_or(CursorIcon::Default, |hit| hit.cursor),
            })
        })
    }

    /// Runs `f` on `id`'s last frame (if laid out) and widget state; its output is repainted when
    /// the state changed. `None` when there is no such surface.
    fn with_state<R>(&mut self, id: ShellId, f: impl FnOnce(Option<&Frame>, &mut WidgetState) -> R) -> Option<R> {
        let surface = self.surfaces.get_mut(&id)?;
        let before = surface.state.clone();
        let frame = surface.laid.as_ref().map(|laid| &laid.frame);
        let result = f(frame, &mut surface.state);
        if surface.state != before {
            let (output, band) = (surface.spec.output.clone(), surface.spec.band);
            self.mark(&output, band);
        }
        Some(result)
    }

    /// Where output-local `point` is on `id` (surface-local).
    fn local(&self, id: ShellId, point: Point<f64, Logical>) -> Option<Point<f64, Logical>> {
        let rect = self.surfaces.get(&id)?.rect?;
        Some(point - rect.loc.to_f64())
    }

    /// The root of `id`'s chain: the surface it belongs to, through its parents.
    pub(super) fn root(&self, mut id: ShellId) -> ShellId {
        while let Some(parent) = self.surfaces.get(&id).and_then(|surface| surface.spec.parent) {
            if !self.surfaces.contains_key(&parent) {
                break;
            }
            id = parent;
        }
        id
    }

    /// The popup chains a press at `hit` is outside of: the roots, closed by an outside click, of
    /// every chain but the one on `hit`'s output when `hit` is on that output's popups or bar. A
    /// press on the secure band is outside nothing.
    fn chains_outside(&self, hit: Option<&ShellHit>) -> Vec<ShellId> {
        if hit.is_some_and(|hit| hit.band == Band::Secure) {
            return Vec::new();
        }
        self.surfaces
            .iter()
            .filter(|(_, surface)| {
                let spec = &surface.spec;
                spec.band == Band::Popup && spec.parent.is_none() && spec.dismiss == Dismiss::Outside
            })
            .filter(|(_, surface)| {
                !hit.is_some_and(|hit| hit.output == surface.spec.output && matches!(hit.band, Band::Popup | Band::Bar))
            })
            .map(|(id, _)| *id)
            .collect()
    }

    /// Whether a press anywhere outside them closes some popup: a menu is open.
    pub(crate) fn closes_on_outside_press(&self) -> bool {
        !self.chains_outside(None).is_empty()
    }

    /// Whether a drag is running.
    pub fn dragging(&self) -> bool {
        self.input.drag.is_some()
    }

    /// The output of the surface a button went down on (or a drag runs on), whose coordinates
    /// its release and the drag's moves are given in.
    pub(crate) fn pressed_output(&self) -> Option<String> {
        let id = self
            .input
            .drag
            .as_ref()
            .map(|drag| drag.id)
            .or(self.input.press.map(|press| press.id))?;
        self.surfaces.get(&id).map(|surface| surface.spec.output.clone())
    }

    /// The widget whose tooltip is due: the pointer rested on it for [`TOOLTIP_DELAY`] and no
    /// button went down since. Its owner shows it (KIT.11).
    pub fn tooltip(&self) -> Option<(ShellId, WidgetId)> {
        self.input.tooltip
    }

    /// A button (`code`) went down on `hit`: the widget there is pressed and focused, a drag
    /// area starts its drag, and a surface that takes the keyboard when clicked asks for it.
    /// `swallowed`: the press is the panel's alone (every surface but the wallpaper).
    pub(crate) fn press(&mut self, hit: &ShellHit, code: u32, swallowed: bool) {
        let Some(surface) = self.surfaces.get(&hit.id) else {
            return;
        };
        let keyboard = surface.spec.keyboard;
        self.input.tooltip = None;
        if let Some(hovered) = self.input.hovered.as_mut() {
            hovered.pressed = true;
        }
        self.input.press = Some(Press {
            id: hit.id,
            code,
            swallowed,
        });
        let button = mouse_button(code);
        let drag = self
            .with_state(hit.id, |frame, state| {
                let frame = frame?;
                nav::press(frame, state, hit.local);
                if button != Some(MouseButton::Left) {
                    return None;
                }
                nav::drag_start(frame, hit.local).map(|(area, at)| (area.clone(), at))
            })
            .flatten();
        if let Some((area, at)) = drag {
            self.events
                .push((hit.id, area.id, ShellActivation::DragStart { x: at.x, y: at.y }));
            self.input.drag = Some(Drag { id: hit.id, code, area });
        }
        if keyboard == KeyboardMode::OnClick {
            self.input.wish = Some(hit.id);
            self.ping();
        }
    }

    /// The button `code` came up at `point` (output-local on [`ShellHost::pressed_output`]) at
    /// `now`: a drag ends, or the widget it went down on is clicked if the pointer is still over
    /// it. Returns whether that press was a swallowed one.
    pub(crate) fn release(&mut self, code: u32, point: Point<f64, Logical>, now: Duration) -> bool {
        if let Some(drag) = self.input.drag.take_if(|drag| drag.code == code) {
            self.events.push((drag.id, drag.area.id, ShellActivation::DragEnd));
            self.with_state(drag.id, |_, state| state.pressed = None);
            self.input.press = None;
            return true;
        }
        let Some(press) = self.input.press.take_if(|press| press.code == code) else {
            return false;
        };
        let Some(local) = self.local(press.id, point) else {
            return press.swallowed;
        };
        let clicked = self
            .with_state(press.id, |frame, state| match frame {
                Some(frame) => nav::release(frame, state, local),
                None => {
                    state.pressed = None;
                    None
                }
            })
            .flatten();
        if let (Some(widget), Some(button)) = (clicked, mouse_button(code)) {
            let double = self.input.last_click.is_some_and(|(id, last, last_button, at)| {
                id == press.id && last == widget && last_button == button && now.saturating_sub(at) < DOUBLE_CLICK
            });
            self.input.last_click = (!double).then_some((press.id, widget, button, now));
            self.events
                .push((press.id, widget, ShellActivation::Click { button, double }));
        }
        press.swallowed
    }

    /// The pointer moved to `point` (output-local on [`ShellHost::pressed_output`]) while a drag
    /// runs: the drag area hears where, clamped to it.
    pub(crate) fn drag_moved(&mut self, point: Point<f64, Logical>) {
        let Some(drag) = self.input.drag.clone() else {
            return;
        };
        let Some(local) = self.local(drag.id, point) else {
            return;
        };
        let at = nav::drag_point(&drag.area, local);
        self.events
            .push((drag.id, drag.area.id, ShellActivation::DragMove { x: at.x, y: at.y }));
        // Heard this turn, whether a frame follows or not.
        self.ping();
    }

    /// Ends a drag early (the session locked, a dialog opened): the area hears `DragEnd`.
    pub(crate) fn end_drag(&mut self) {
        if let Some(drag) = self.input.drag.take() {
            self.events.push((drag.id, drag.area.id, ShellActivation::DragEnd));
            self.with_state(drag.id, |_, state| state.pressed = None);
        }
    }

    /// The pointer is over `hit` (`None`: over no panel surface) at `now`: the surfaces' hover
    /// follows, and the hover timing of the widgets it left and reached starts (see the module
    /// documentation). Returns the pointer's shape over the surface.
    pub(crate) fn pointer_moved(&mut self, hit: Option<&ShellHit>, now: Duration) -> Option<CursorIcon> {
        let previous = self.input.hovered.map(|hovered| hovered.id);
        if let Some(previous) = previous.filter(|previous| Some(*previous) != hit.map(|hit| hit.id)) {
            self.with_state(previous, |frame, state| {
                if let Some(frame) = frame {
                    nav::pointer_motion(frame, state, None);
                } else {
                    state.hover = None;
                }
            });
        }
        let cursor = hit.map(|hit| {
            let local = hit.local;
            self.with_state(hit.id, |frame, state| match frame {
                Some(frame) => nav::pointer_motion(frame, state, Some(local)),
                None => hit.cursor,
            })
            .unwrap_or(hit.cursor)
        });
        let reached = hit.and_then(|hit| {
            let widget = hit.widget?;
            let opts = self.surfaces.get(&hit.id)?.laid.as_ref()?.frame.hit_at(hit.local)?.opts;
            Some((hit.id, widget, opts))
        });
        self.hover(reached, now);
        cursor
    }

    /// The widget under the pointer is `reached` now: the one it was over is left.
    fn hover(&mut self, reached: Option<(ShellId, WidgetId, HitOpts)>, now: Duration) {
        let same =
            |hovered: &Hovered| reached.is_some_and(|(id, widget, _)| (hovered.id, hovered.widget) == (id, widget));
        if self.input.hovered.as_ref().is_some_and(same) {
            return;
        }
        if let Some(left) = self.input.hovered.take() {
            if self.input.tooltip == Some((left.id, left.widget)) {
                self.input.tooltip = None;
            }
            if left.entered {
                if left.opts.leave_grace.is_zero() {
                    self.events.push((left.id, left.widget, ShellActivation::HoverLeave));
                } else {
                    self.input.leaving.push(Leaving {
                        id: left.id,
                        widget: left.widget,
                        at: now + left.opts.leave_grace,
                    });
                }
            }
        }
        let Some((id, widget, opts)) = reached else {
            return;
        };
        // Back within the grace: it never heard it was left.
        let back = self
            .input
            .leaving
            .iter()
            .position(|leaving| (leaving.id, leaving.widget) == (id, widget));
        let entered = match back {
            Some(index) => {
                self.input.leaving.remove(index);
                true
            }
            None if opts.hover_delay.is_zero() => {
                self.events.push((id, widget, ShellActivation::HoverEnter));
                true
            }
            None => false,
        };
        self.input.hovered = Some(Hovered {
            id,
            widget,
            opts,
            since: now,
            entered,
            pressed: false,
        });
    }

    /// The hover timing at `now`: delayed `HoverEnter`s and graced `HoverLeave`s that are due are
    /// queued, a tooltip that is due is set.
    pub fn hover_tick(&mut self, now: Duration) {
        let due: Vec<Leaving> = self
            .input
            .leaving
            .iter()
            .filter(|leaving| leaving.at <= now)
            .copied()
            .collect();
        self.input.leaving.retain(|leaving| leaving.at > now);
        for leaving in due {
            self.events
                .push((leaving.id, leaving.widget, ShellActivation::HoverLeave));
        }
        let Some(hovered) = self.input.hovered.as_mut() else {
            return;
        };
        if !hovered.entered && hovered.since + hovered.opts.hover_delay <= now {
            hovered.entered = true;
            let (id, widget) = (hovered.id, hovered.widget);
            self.events.push((id, widget, ShellActivation::HoverEnter));
        }
        let hovered = *self.input.hovered.as_ref().expect("checked above");
        let due = hovered.opts.tooltip && !hovered.pressed && hovered.since + TOOLTIP_DELAY <= now;
        if due && self.input.tooltip != Some((hovered.id, hovered.widget)) {
            self.input.tooltip = Some((hovered.id, hovered.widget));
            let output = self
                .surfaces
                .get(&hovered.id)
                .map(|surface| surface.spec.output.clone());
            if let Some(output) = output {
                self.mark(&output, Band::Popup);
            }
        }
    }

    /// When the pointer came onto the widget it is over (the instant [`Skarn`] gave the host),
    /// for the in-process harness's fake clock (A12): its delays count from there.
    #[cfg(test)]
    pub(crate) fn hovered_since(&self) -> Option<Duration> {
        self.input.hovered.map(|hovered| hovered.since)
    }

    /// The next instant the hover timing has something to do at, if any.
    pub fn hover_deadline(&self) -> Option<Duration> {
        let leaving = self.input.leaving.iter().map(|leaving| leaving.at).min();
        let hovered = self.input.hovered.and_then(|hovered| {
            let enter = (!hovered.entered).then_some(hovered.since + hovered.opts.hover_delay);
            let tooltip = (hovered.opts.tooltip && !hovered.pressed && self.input.tooltip.is_none())
                .then_some(hovered.since + TOOLTIP_DELAY);
            enter.into_iter().chain(tooltip).min()
        });
        leaving.into_iter().chain(hovered).min()
    }

    /// A scroll on `hit`: `amount` per axis (horizontal, vertical) in logical pixels, `v120` the
    /// wheel's steps if it is a wheel's. Each axis scrolls the innermost scroll view of that axis
    /// under the pointer (a notch is [`NOTCH`] pixels); what no view takes is a `Wheel` for the
    /// widget under the pointer.
    pub(crate) fn axis(&mut self, hit: &ShellHit, amount: (f64, f64), v120: Option<(i32, i32)>) {
        let local = hit.local;
        let steps = |value: i32, amount: f64| {
            if v120.is_some() {
                f64::from(value) / 120.0 * NOTCH
            } else {
                amount
            }
        };
        let (dx, dy) = amount;
        let (vx, vy) = v120.unwrap_or_default();
        let taken = self
            .with_state(hit.id, |frame, state| {
                let Some(frame) = frame else {
                    return (false, false);
                };
                let mut scroll =
                    |axis, delta: f64| delta != 0.0 && nav::scroll_along(frame, state, local, axis, delta).is_some();
                (
                    scroll(Axis::Horizontal, steps(vx, dx)),
                    scroll(Axis::Vertical, steps(vy, dy)),
                )
            })
            .unwrap_or((true, true));
        let (dx, dy) = (if taken.0 { 0.0 } else { dx }, if taken.1 { 0.0 } else { dy });
        let Some(widget) = hit.widget.filter(|_| dx != 0.0 || dy != 0.0) else {
            return;
        };
        let v120 = v120
            .map(|(h, v)| if v != 0 { v } else { h })
            .filter(|steps| *steps != 0);
        self.events
            .push((hit.id, widget, ShellActivation::Wheel { dx, dy, v120 }));
    }

    /// Whether `id`'s focused widget takes typed text.
    pub(super) fn text_focused(&self, id: ShellId) -> bool {
        let Some(surface) = self.surfaces.get(&id) else {
            return false;
        };
        let (Some(focused), Some(laid)) = (surface.state.focused, surface.laid.as_ref()) else {
            return false;
        };
        laid.frame.stop_of(focused).is_some_and(|stop| stop.text)
    }

    /// A key for `id`, the surface with the keyboard (see the module documentation), or for the
    /// submenu open over it ([`ShellHost::key_target`]). Returns whether it repeats while held.
    pub(crate) fn key(&mut self, id: ShellId, key: &UiKey) -> bool {
        use smithay::input::keyboard::Keysym;
        if !self.surfaces.contains_key(&id) {
            return false;
        }
        let id = self.key_target(id);
        let text = self.text_focused(id);
        let chord = key.mods.ctrl || key.mods.alt || key.mods.logo;
        if !chord {
            // In a text field the keys that move along the text are the field's.
            let nav = nav_key(key).filter(|nav| {
                !text
                    || matches!(
                        nav,
                        NavKey::Next
                            | NavKey::Previous
                            | NavKey::Arrow(Direction::Up | Direction::Down)
                            | NavKey::PageUp
                            | NavKey::PageDown
                    )
            });
            if let Some(nav) = nav {
                let moved = self
                    .with_state(id, |frame, state| {
                        let before = state.focused;
                        if let Some(frame) = frame {
                            nav::navigate(frame, state, nav);
                        }
                        state.focused != before
                    })
                    .unwrap_or(false);
                if !moved && !matches!(nav, NavKey::Next | NavKey::Previous) {
                    // Nowhere to go that way: the owner's (a menu opens or closes a submenu, the
                    // calendar turns its month).
                    self.keys.push((id, *key));
                    self.ping();
                }
                return !matches!(nav, NavKey::Next | NavKey::Previous);
            }
            let how = match key.modified {
                Keysym::Return | Keysym::KP_Enter => Some(Activation::Enter),
                Keysym::space if !text => Some(Activation::Space),
                _ => None,
            };
            let focused = self.surfaces[&id].state.focused;
            if let (Some(how), Some(widget)) = (how, focused) {
                self.events.push((id, widget, ShellActivation::Key(how)));
                return false;
            }
        }
        self.keys.push((id, *key));
        self.ping();
        matches!(key.modified, Keysym::BackSpace | Keysym::Delete)
            || (text && !chord && matches!(key.modified, Keysym::Left | Keysym::Right))
    }

    /// Asks the event loop to flush the host (a change without a repaint of its own).
    pub(super) fn ping(&self) {
        if let Some(wake) = &self.wake {
            wake.ping();
        }
    }

    /// `id` closed: what the seat had going on it ends (a drag hears `DragEnd`; a surface with
    /// the keyboard gives it back, [`ShellHost::take_released`]).
    pub(super) fn input_closed(&mut self, id: ShellId) {
        let input = &mut self.input;
        if let Some(drag) = input.drag.take_if(|drag| drag.id == id) {
            self.events.push((id, drag.area.id, ShellActivation::DragEnd));
        }
        let input = &mut self.input;
        // The release of a swallowed press stays swallowed, but clicks nothing.
        input.press.take_if(|press| press.id == id);
        input.hovered.take_if(|hovered| hovered.id == id);
        input.leaving.retain(|leaving| leaving.id != id);
        input.tooltip.take_if(|(tooltip, _)| *tooltip == id);
        input.last_click.take_if(|(clicked, ..)| *clicked == id);
        input.repeat.take_if(|repeat| repeat.id == id);
        input.wish.take_if(|wish| *wish == id);
        if let Some(hold) = input.keyboard.take_if(|hold| hold.id == id) {
            input.released = Some(super::focus::Released { restore: hold.restore });
        }
    }
}

/// The navigation a key asks for, as in the dialogs.
fn nav_key(key: &UiKey) -> Option<NavKey> {
    crate::ui::nav_key(key)
}

impl Skarn {
    /// A pointer button (`code`) went down or up from `source`, before S1's path: `true` when it
    /// is the panel's (swallowed: neither Smithay nor a client sees it), see the module
    /// documentation. Pointer binds ran before.
    pub(crate) fn panel_button(&mut self, code: u32, state: ButtonState, source: InputSource) -> bool {
        let input = &self.panel.host.input;
        if self.panel.host.is_empty() && input.swallowed.is_empty() && input.press.is_none() {
            return false;
        }
        let now: Duration = self.clock.now().into();
        let location = self.pointer.current_location();
        if state == ButtonState::Released {
            let swallowed = match self.panel.host.input.swallowed.iter().position(|held| *held == code) {
                Some(index) => {
                    self.panel.host.input.swallowed.remove(index);
                    true
                }
                None => false,
            };
            if let Some(output) = self.panel.host.pressed_output() {
                let point = self.panel_output_local(&output, location);
                let was_drag = self.panel.host.dragging();
                self.panel.host.release(code, point, now);
                if was_drag && !self.panel.host.dragging() {
                    // The client under the pointer gets it back.
                    self.refresh_pointer_focus();
                }
            }
            return swallowed;
        }
        let swallow = |state: &mut Skarn| {
            state.panel.host.input.swallowed.push(code);
            true
        };
        if self.panel.host.dragging() {
            return swallow(self);
        }
        let hit = match self.pointer_target(location) {
            Some(PointerTarget::Shell(hit)) => Some(hit),
            _ => None,
        };
        if source.is_synthetic() && hit.as_ref().is_some_and(|hit| hit.band == Band::Secure) {
            trace!(?source, "synthetic press on the secure band dropped");
            return swallow(self);
        }
        let outside = self.panel.host.chains_outside(hit.as_ref());
        if !outside.is_empty() {
            for root in outside {
                self.panel.host.close_tree(root, true);
            }
            self.panel_host_flush();
            return swallow(self);
        }
        let Some(hit) = hit else {
            return false;
        };
        if hit.band == Band::Wallpaper {
            // The bare desktop: its owner hears the press, and S1 does what it does there.
            self.panel.host.press(&hit, code, false);
            return false;
        }
        let keyboard_grabbed = self.keyboard_held();
        if self.pointer.is_grabbed() || keyboard_grabbed {
            self.panel_end_grabs_for_press();
        }
        self.panel.host.press(&hit, code, true);
        self.panel_arm_hover();
        swallow(self)
    }

    /// A press on a panel surface while a client held a grab (A26): the grabs end, and a client's
    /// menu that had the keyboard gives it back to its window.
    fn panel_end_grabs_for_press(&mut self) {
        let menu = matches!(self.keyboard_focus(), Some(KeyboardFocusTarget::Popup(_)));
        let back = self.end_client_grabs();
        if !menu {
            return;
        }
        let Some(keyboard) = self.seat.get_keyboard() else {
            return;
        };
        let serial = SERIAL_COUNTER.next_serial();
        match back {
            Some(KeyboardFocusTarget::Window(window)) => self.focus_window(&window, serial),
            Some(focus) => keyboard.set_focus(self, Some(focus), serial),
            None => {
                keyboard.set_focus(self, None, serial);
                // Smithay does not report a cleared focus.
                self.on_focus_changed(None);
            }
        }
    }

    /// `location` (global) in `output`'s coordinates.
    fn panel_output_local(&self, output: &str, location: Point<f64, Logical>) -> Point<f64, Logical> {
        let origin = self
            .space
            .outputs()
            .find(|candidate| candidate.name() == output)
            .and_then(|output| self.space.output_geometry(output))
            .map_or(Point::default(), |geometry| geometry.loc.to_f64());
        location - origin
    }

    /// The surface the pointer's focus goes to at `location`: none while a drag runs (no client
    /// sees its motion), else `surface_under`'s.
    pub(crate) fn pointer_focus_under(
        &self,
        location: Point<f64, Logical>,
    ) -> Option<(WlSurface, Point<f64, Logical>)> {
        if self.panel.host.dragging() {
            return None;
        }
        // Nor while a pen is the client's as a tablet tool ([`crate::tablet`]).
        if self.tablet.over_client() {
            return None;
        }
        self.surface_under(location)
    }

    /// Before a pointer event from `source` is delivered: the surfaces whose layout is stale are
    /// laid out (what the pointer hits is what they show now), and whether the event is synthetic
    /// is recorded (the secure band takes only a person's).
    pub(crate) fn panel_before_pointer(&mut self, source: InputSource) {
        self.panel.host.input.synthetic = source.is_synthetic();
        self.panel_ensure_layouts();
    }

    /// The pointer moved to `location` (after the decorations' hover): a drag hears where, the
    /// surfaces' hover and the cursor follow, the hover timer is armed (02 §9.2).
    pub(crate) fn panel_pointer_moved(&mut self, location: Point<f64, Logical>) {
        let host = &self.panel.host;
        if host.is_empty() && self.shell_cursor.is_none() && host.input.hovered.is_none() {
            return;
        }
        // An autohiding or dodging bar reads the pointer at the output's edge.
        self.panel_react_pointer(location);
        let now: Duration = self.clock.now().into();
        if let Some(output) = self.panel.host.pressed_output().filter(|_| self.panel.host.dragging()) {
            let point = self.panel_output_local(&output, location);
            self.panel.host.drag_moved(point);
            return;
        }
        let hit = match self.pointer_target(location) {
            Some(PointerTarget::Shell(hit)) => Some(hit),
            _ => None,
        }
        .filter(|hit| !(self.panel.host.input.synthetic && hit.band == Band::Secure));
        let cursor = self.panel.host.pointer_moved(hit.as_ref(), now);
        if cursor != self.shell_cursor {
            self.shell_cursor = cursor;
            self.refresh_cursor_status();
        }
        self.panel_arm_hover();
    }

    /// A scroll from `source` where the pointer is: `true` when it was over a panel surface,
    /// which took it (the client below has no pointer focus there and gets nothing).
    pub(crate) fn panel_axis(&mut self, frame: &AxisFrame, source: InputSource) -> bool {
        if self.panel.host.is_empty() {
            return false;
        }
        let location = self.pointer.current_location();
        let Some(PointerTarget::Shell(hit)) = self.pointer_target(location) else {
            return false;
        };
        if source.is_synthetic() && hit.band == Band::Secure {
            trace!(?source, "synthetic scroll on the secure band dropped");
            return true;
        }
        // A wheel's notches, when it has them; a touchpad scrolls by its amounts.
        let v120 = frame.v120.filter(|_| frame.source != Some(AxisSource::Finger));
        self.panel.host.axis(&hit, frame.axis, v120);
        self.panel_host_flush();
        true
    }

    /// Arms the hover timer for the host's next hover deadline (one timer; an earlier one that is
    /// no longer wanted is removed).
    pub(crate) fn panel_arm_hover(&mut self) {
        let deadline = self.panel.host.hover_deadline();
        let armed = self.panel.host.input.hover_timer.as_ref().map(|(_, at)| *at);
        if deadline == armed {
            return;
        }
        if let Some((token, _)) = self.panel.host.input.hover_timer.take() {
            self.handle.remove(token);
        }
        let Some(at) = deadline else {
            return;
        };
        let now: Duration = self.clock.now().into();
        let timer = Timer::from_duration(at.saturating_sub(now));
        match self.handle.insert_source(timer, |_, _, state: &mut Skarn| {
            state.panel.host.input.hover_timer = None;
            state.panel.stats.timer_wakeups += 1;
            let now: Duration = state.clock.now().into();
            state.panel.host.hover_tick(now);
            state.panel_arm_hover();
            state.panel_host_flush();
            TimeoutAction::Drop
        }) {
            Ok(token) => self.panel.host.input.hover_timer = Some((token, at)),
            Err(err) => warn!("cannot arm the panel's hover timer ({err}); hover delays wait for the pointer"),
        }
    }

    /// A key the filter handed to the panel (`KeyAction::Shell`): it goes to the surface with the
    /// keyboard, and repeats while held if it is a key that does.
    pub(crate) fn panel_key(&mut self, key: UiKey) {
        self.panel.host.input.repeat = None;
        let Some(KeyboardFocusTarget::Shell(focus)) = self.keyboard_focus() else {
            return;
        };
        if !self.panel.host.key(focus.id, &key) {
            self.panel_host_flush();
            return;
        }
        self.panel_host_flush();
        let general = &self.config.general;
        let repeat = RepeatInfo::new(general.repeat_delay, general.repeat_rate);
        let Some(interval) = repeat.interval else {
            return;
        };
        let input = &mut self.panel.host.input;
        input.repeats += 1;
        let serial = input.repeats;
        input.repeat = Some(Repeat {
            serial,
            id: focus.id,
            key,
            interval,
        });
        let inserted = self
            .handle
            .insert_source(Timer::from_duration(repeat.delay), move |_, _, state: &mut Skarn| {
                state.panel_key_repeat(serial)
            });
        if let Err(err) = inserted {
            warn!("a key held on the panel does not repeat: {}", err.error);
        }
    }

    /// Repeat `serial`'s timer fired: the key goes again while it is held and its surface still
    /// has the keyboard.
    fn panel_key_repeat(&mut self, serial: u64) -> TimeoutAction {
        let Some(repeat) = self.panel.host.input.repeat.filter(|repeat| repeat.serial == serial) else {
            return TimeoutAction::Drop;
        };
        let focused = matches!(self.keyboard_focus(), Some(KeyboardFocusTarget::Shell(focus)) if focus.id == repeat.id);
        if !focused || self.is_locked() || self.ui.is_modal() {
            self.panel.host.input.repeat = None;
            return TimeoutAction::Drop;
        }
        self.panel.host.key(repeat.id, &repeat.key);
        self.panel_host_flush();
        TimeoutAction::ToDuration(repeat.interval)
    }

    /// A key whose press went to the panel came up: it stops repeating.
    pub(crate) fn panel_key_released(&mut self, keycode: Keycode) {
        let input = &mut self.panel.host.input;
        input.repeat.take_if(|repeat| repeat.key.keycode == keycode);
    }
}
