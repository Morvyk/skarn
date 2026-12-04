//! Drawing tablets.
//!
//! A tablet says where on itself a pen (a "tool": a pen, its eraser end, an airbrush, a tablet's
//! own mouse) is, so it is laid over one output ([`crate::config::devices::mapped_output`]),
//! corner to corner, not turned with the output: it lies on the desk whichever way the screen
//! is hung.
//!
//! The pointer goes where the tool is: Skarn has one cursor, and its panel, title bars and
//! dialogs take a pointer. Whose the tool is depends on what is under it:
//!
//! * **A client that takes tablet events** (it bound `zwp_tablet_manager_v2` and has the tool:
//!   GTK, Qt, Xwayland, Krita): it gets the tool as a tool, with pressure, tilt and the pen's
//!   own buttons, and *not* the pointer, which has no focus there for as long
//!   ([`TabletState::over_client`]). Getting both would be every stroke twice. The cursor is
//!   the image the client gives the tool.
//! * **Anything else** (a client that knows no tablets, the panel, a title bar, the desktop),
//!   or anything at all while the pointer is held by a grab: the tool is the pointer. The tip
//!   is the left button, the pen's lower button the right, its upper the middle.
//!
//! Which of the two a press is, is decided when it goes down and holds until it comes up
//! ([`Hold`]): a stroke that leaves its window stays that window's, a title bar dragged over a
//! canvas stays dragged.
//!
//! Not done: a tablet's pad (its own buttons, rings and strips), which Smithay has no part for.

use std::collections::HashMap;

use smithay::{
    backend::input::{
        ButtonState, Device, Event, InputBackend, InputTime, ProximityState, TabletToolButtonEvent,
        TabletToolCapabilities, TabletToolDescriptor, TabletToolEvent, TabletToolProximityEvent, TabletToolTipEvent,
        TabletToolTipState,
    },
    input::{
        pointer::CursorImageStatus,
        tablet::{
            tool::{AxisFrame, ButtonEvent, DownEvent, MotionEvent, ProximityInEvent, ProximityOutEvent, TabletToolHandle, UpEvent},
            Tablet, TabletDescriptor, TabletSeatHandler, TabletSeatTrait,
        },
    },
    reexports::{
        wayland_protocols::wp::tablet::zv2::server::{
            zwp_tablet_manager_v2::ZwpTabletManagerV2, zwp_tablet_seat_v2::ZwpTabletSeatV2,
            zwp_tablet_tool_v2::ZwpTabletToolV2, zwp_tablet_v2::ZwpTabletV2,
        },
        wayland_server::{protocol::wl_surface::WlSurface, DisplayHandle, Resource},
    },
    utils::{IsAlive, Logical, Point, SERIAL_COUNTER},
    wayland::{
        tablet_manager::{TabletManagerState, TabletSeatUserData, TabletToolUserData, TabletUserData},
        GlobalData,
    },
};
use tracing::{debug, info};

use crate::{config::devices::AbsoluteKind, hooks::ActivityKind, input::InputSource, state::Skarn, touch::fraction};

const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;
const BTN_MIDDLE: u32 = 0x112;
const BTN_SIDE: u32 = 0x113;
/// A pen's buttons, the lowest first.
const BTN_STYLUS: u32 = 0x14b;
const BTN_STYLUS2: u32 = 0x14c;
const BTN_STYLUS3: u32 = 0x149;

crate::dispatch::forward_global_dispatch!(Skarn: [ZwpTabletManagerV2: GlobalData]);
crate::dispatch::forward_dispatch!(Skarn: [
    ZwpTabletManagerV2: GlobalData,
    ZwpTabletSeatV2: TabletSeatUserData<Skarn>,
    ZwpTabletV2: TabletUserData,
    ZwpTabletToolV2: TabletToolUserData<Skarn>,
]);

/// The pointer button a tool's button is where the tool is the pointer: a pen's lower button
/// is the right one (the menu), its upper the middle; a tablet mouse's are what they are.
pub fn pointer_button_of(button: u32) -> u32 {
    match button {
        BTN_STYLUS => BTN_RIGHT,
        BTN_STYLUS2 => BTN_MIDDLE,
        BTN_STYLUS3 => BTN_SIDE,
        other => other,
    }
}

/// What a press of a tool went to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Hold {
    /// The client, as the tool's.
    Client,
    /// The pointer, as this button.
    Pointer(u32),
}

/// What a tool in reach holds down.
#[derive(Debug, Default)]
struct ToolUse {
    tip: Option<Hold>,
    /// The tool's buttons that are down.
    buttons: Vec<(u32, Hold)>,
}

impl ToolUse {
    fn holds(&self) -> impl Iterator<Item = Hold> + '_ {
        self.tip.into_iter().chain(self.buttons.iter().map(|(_, hold)| *hold))
    }
}

/// The tablets' part of the seat.
#[derive(Debug)]
pub struct TabletState {
    _manager: TabletManagerState,
    tools: HashMap<TabletToolDescriptor, ToolUse>,
    /// A tool is over a client that takes it as a tool: the pointer has no focus there
    /// ([`Skarn::pointer_focus_under`]), and the cursor is the tool's.
    over_client: bool,
    /// The image the client gave the tool, for when the pointer comes back from a mouse.
    tool_image: Option<CursorImageStatus>,
}

impl TabletState {
    pub fn new(display: &DisplayHandle) -> Self {
        TabletState {
            _manager: TabletManagerState::new::<Skarn>(display),
            tools: HashMap::new(),
            over_client: false,
            tool_image: None,
        }
    }

    /// Whether a tool has the pointer's place over a client.
    pub fn over_client(&self) -> bool {
        self.over_client
    }
}

impl TabletSeatHandler for Skarn {
    type ToolFocus = WlSurface;

    fn tablet_tool_image(&mut self, _tool: &TabletToolDescriptor, image: CursorImageStatus) {
        self.tablet.tool_image = Some(image.clone());
        if self.tablet.over_client {
            self.client_cursor = image;
            self.refresh_cursor_status();
        }
    }
}

/// The axes an event tells of: all the tool has when it comes into reach (`all`), else those
/// that changed.
fn axes<B: InputBackend, E: TabletToolEvent<B>>(event: &E, all: bool) -> AxisFrame {
    let has = event.tool().capabilities;
    let mut frame = AxisFrame::new();
    if has.contains(TabletToolCapabilities::PRESSURE) && (all || event.pressure_has_changed()) {
        frame = frame.pressure(event.pressure());
    }
    if has.contains(TabletToolCapabilities::DISTANCE) && (all || event.distance_has_changed()) {
        frame = frame.distance(event.distance());
    }
    if has.contains(TabletToolCapabilities::TILT) && (all || event.tilt_has_changed()) {
        let (x, y) = event.tilt();
        frame = frame.tilt(x, y);
    }
    if has.contains(TabletToolCapabilities::ROTATION) && (all || event.rotation_has_changed()) {
        frame = frame.rotation(event.rotation());
    }
    if has.contains(TabletToolCapabilities::SLIDER) && (all || event.slider_has_changed()) {
        frame = frame.slider(event.slider_position());
    }
    if has.contains(TabletToolCapabilities::WHEEL) && event.wheel_has_changed() {
        frame = frame.wheel(event.wheel_delta(), event.wheel_delta_discrete());
    }
    frame
}

impl Skarn {
    /// A tablet was plugged in: clients that take tablets are told of it.
    pub(crate) fn tablet_added(&mut self, tablet: &TabletDescriptor) {
        let dh = self.display_handle.clone();
        self.seat.tablet_seat().add_wp_tablet(&dh, tablet);
        info!(name = %tablet.name, "tablet added");
    }

    /// A tablet was unplugged; with the last one its tools go.
    pub(crate) fn tablet_removed(&mut self, tablet: &TabletDescriptor) {
        let seat = self.seat.tablet_seat();
        seat.remove_tablet(tablet);
        if seat.count_tablets() == 0 {
            let time = self.clock.now().as_millis();
            let tools: Vec<TabletToolDescriptor> = self.tablet.tools.keys().cloned().collect();
            for tool in tools {
                self.tablet_proximity_out(&tool, time);
            }
            seat.clear_tools();
        }
        info!(name = %tablet.name, "tablet removed");
    }

    pub(crate) fn on_tablet_proximity<B: InputBackend>(&mut self, event: B::TabletToolProximityEvent) {
        let device = event.device();
        let tool = event.tool();
        let time = event.time().millis();
        match event.state() {
            ProximityState::In => {
                let Some(location) = self.absolute_location(&device.name(), AbsoluteKind::Tablet, fraction::<B, _>(&event)) else {
                    return;
                };
                let frame = axes::<B, _>(&event, true);
                self.tablet_proximity_in(&TabletDescriptor::from(&device), &tool, location, frame, time);
            }
            ProximityState::Out => self.tablet_proximity_out(&tool, time),
        }
    }

    pub(crate) fn on_tablet_axis<B: InputBackend>(&mut self, event: B::TabletToolAxisEvent) {
        let device = event.device();
        let Some(location) = self.absolute_location(&device.name(), AbsoluteKind::Tablet, fraction::<B, _>(&event)) else {
            return;
        };
        let frame = axes::<B, _>(&event, false);
        self.tablet_motion(&event.tool(), location, frame, event.time().millis());
    }

    pub(crate) fn on_tablet_tip<B: InputBackend>(&mut self, event: B::TabletToolTipEvent) {
        let device = event.device();
        let Some(location) = self.absolute_location(&device.name(), AbsoluteKind::Tablet, fraction::<B, _>(&event)) else {
            return;
        };
        let frame = axes::<B, _>(&event, false);
        let down = event.tip_state() == TabletToolTipState::Down;
        self.tablet_tip(&event.tool(), location, down, frame, event.time().millis());
    }

    pub(crate) fn on_tablet_button<B: InputBackend>(&mut self, event: B::TabletToolButtonEvent) {
        self.tablet_button(&event.tool(), event.button(), event.button_state(), event.time().millis());
    }

    /// The tablet and tool the descriptors name, made known to the clients if they are new.
    fn tablet_handles(&mut self, tablet: &TabletDescriptor, tool: &TabletToolDescriptor) -> (Tablet, TabletToolHandle<Skarn>) {
        let seat = self.seat.tablet_seat();
        let dh = self.display_handle.clone();
        let tablet = seat.get_tablet(tablet).unwrap_or_else(|| seat.add_wp_tablet(&dh, tablet));
        let tool = match seat.get_tool(tool) {
            Some(tool) => tool,
            None => seat.add_wp_tool(self, &dh, tool),
        };
        (tablet, tool)
    }

    /// The tool `tool` if it is in reach of a tablet.
    fn tablet_tool_in_reach(&self, tool: &TabletToolDescriptor) -> Option<TabletToolHandle<Skarn>> {
        self.seat
            .tablet_seat()
            .get_tool(tool)
            .filter(|tool| tool.current_tablet().is_some())
    }

    /// A tool has, or has no longer, the pointer's place over a client.
    pub(crate) fn tablet_set_over_client(&mut self, over: bool) {
        if self.tablet.over_client == over {
            return;
        }
        self.tablet.over_client = over;
        if !over {
            // The image a client gave the tool is not the pointer's.
            self.client_cursor = CursorImageStatus::default_named();
            self.refresh_cursor_status();
        }
    }

    /// The tool is at `location`: the pointer goes there, and the surface whose the tool is as
    /// a tool is returned, with its origin; `None` where the tool is the pointer.
    fn tablet_place(
        &mut self,
        tool: &TabletToolHandle<Skarn>,
        location: Point<f64, Logical>,
        time_msec: u32,
    ) -> Option<(WlSurface, Point<f64, Logical>)> {
        // The surface under the tool, if its client takes the tool as a tool.
        let under = self.surface_under(location).filter(|(surface, _)| {
            surface
                .client()
                .is_some_and(|client| tool.client_tools(&client).next().is_some())
        });
        // What the tool holds down decides; with nothing held, what is under it does.
        let held = self
            .tablet
            .tools
            .get(tool.descriptor())
            .and_then(|held| held.holds().next());
        let over = match held {
            Some(Hold::Client) => true,
            Some(Hold::Pointer(_)) => false,
            None => under.is_some() && !self.pointer_busy(),
        };
        self.tablet_set_over_client(over);
        let _ = self.move_pointer_to(location, time_msec);
        if !over {
            return None;
        }
        // (The pointer left the surface, which put the pointer's image back.)
        if let Some(image) = self.tablet.tool_image.clone() {
            let alive = !matches!(&image, CursorImageStatus::Surface(surface) if !surface.alive());
            if alive && self.client_cursor != image {
                self.client_cursor = image;
                self.refresh_cursor_status();
            }
        }
        under
    }

    /// The tool `tool` came into reach of `tablet` at `location` (global logical coordinates),
    /// `axes` being its pressure, tilt and so on there.
    pub(crate) fn tablet_proximity_in(
        &mut self,
        tablet: &TabletDescriptor,
        tool: &TabletToolDescriptor,
        location: Point<f64, Logical>,
        axes: AxisFrame,
        time_msec: u32,
    ) {
        if !self.pointer_input_allowed(InputSource::Physical, ActivityKind::Pointer) {
            return;
        }
        let (tablet, tool) = self.tablet_handles(tablet, tool);
        let location = self.clamp_to_layout(location);
        self.touch_show_cursor();
        self.panel_before_pointer(InputSource::Physical);
        self.tablet.tools.insert(tool.descriptor().clone(), ToolUse::default());
        self.tablet.tool_image = None;
        let focus = self.tablet_place(&tool, location, time_msec);
        debug!(tool = ?tool.descriptor().tool_type, ?location, as_tool = focus.is_some(), "tablet tool in reach");
        tool.proximity_in(
            self,
            focus,
            tablet,
            &ProximityInEvent {
                location,
                axis: Some(axes),
                serial: SERIAL_COUNTER.next_serial(),
                time: InputTime::from_millis(time_msec),
            },
        );
        tool.frame(self, InputTime::from_millis(time_msec));
        self.finish_seat_input();
    }

    /// The tool `tool` moved to `location`, or its `axes` changed.
    pub(crate) fn tablet_motion(&mut self, tool: &TabletToolDescriptor, location: Point<f64, Logical>, axes: AxisFrame, time_msec: u32) {
        if !self.pointer_input_allowed(InputSource::Physical, ActivityKind::Pointer) {
            return;
        }
        let Some(tool) = self.tablet_tool_in_reach(tool) else {
            return;
        };
        self.tablet_move(&tool, location, axes, time_msec);
        tool.frame(self, InputTime::from_millis(time_msec));
        self.finish_seat_input();
    }

    /// What every event of a tool in reach begins with: where it is and its axes there.
    fn tablet_move(&mut self, tool: &TabletToolHandle<Skarn>, location: Point<f64, Logical>, axes: AxisFrame, time_msec: u32) {
        let location = self.clamp_to_layout(location);
        self.touch_show_cursor();
        self.panel_before_pointer(InputSource::Physical);
        let focus = self.tablet_place(tool, location, time_msec);
        tool.motion(
            self,
            focus,
            &MotionEvent {
                location,
                serial: SERIAL_COUNTER.next_serial(),
                time: InputTime::from_millis(time_msec),
            },
        );
        tool.axis(self, axes);
    }

    /// What `tool` held came up: whose it is is decided anew where it is, so that the pen let go
    /// over another window is that window's at once, not with its next move.
    fn tablet_settle(&mut self, tool: &TabletToolHandle<Skarn>, time_msec: u32) {
        // (While it holds something else, that decides.)
        let holds = self
            .tablet
            .tools
            .get(tool.descriptor())
            .is_some_and(|held| held.holds().next().is_some());
        if holds {
            return;
        }
        let location = self.pointer.current_location();
        let focus = self.tablet_place(tool, location, time_msec);
        tool.motion(
            self,
            focus,
            &MotionEvent {
                location,
                serial: SERIAL_COUNTER.next_serial(),
                time: InputTime::from_millis(time_msec),
            },
        );
    }

    /// The tip of `tool` touched the tablet at `location` (`down`) or left it.
    pub(crate) fn tablet_tip(
        &mut self,
        tool: &TabletToolDescriptor,
        location: Point<f64, Logical>,
        down: bool,
        axes: AxisFrame,
        time_msec: u32,
    ) {
        // (What is down comes up whatever is allowed by now.)
        if !self.pointer_input_allowed(InputSource::Physical, ActivityKind::Pointer) && down {
            return;
        }
        let Some(tool) = self.tablet_tool_in_reach(tool) else {
            return;
        };
        self.tablet_move(&tool, location, axes, time_msec);
        let location = self.pointer.current_location();
        let serial = SERIAL_COUNTER.next_serial();
        let time = InputTime::from_millis(time_msec);
        let held = self.tablet.tools.entry(tool.descriptor().clone()).or_default().tip;
        match (down, held) {
            (true, None) if self.tablet.over_client => {
                self.tablet_hold_tip(&tool, Some(Hold::Client));
                // A stroke on a window is a click on it.
                self.update_keyboard_focus(location, serial);
                tool.down(self, &DownEvent { serial, time });
            }
            (true, None) => {
                self.tablet_hold_tip(&tool, Some(Hold::Pointer(BTN_LEFT)));
                self.pointer_button(BTN_LEFT, ButtonState::Pressed, time_msec, InputSource::Physical);
            }
            (false, Some(Hold::Client)) => {
                self.tablet_hold_tip(&tool, None);
                tool.up(self, &UpEvent { serial, time });
                self.tablet_settle(&tool, time_msec);
            }
            (false, Some(Hold::Pointer(button))) => {
                self.tablet_hold_tip(&tool, None);
                self.pointer_button(button, ButtonState::Released, time_msec, InputSource::Physical);
                self.tablet_settle(&tool, time_msec);
            }
            (true, Some(_)) | (false, None) => {}
        }
        tool.frame(self, time);
        self.finish_seat_input();
    }

    fn tablet_hold_tip(&mut self, tool: &TabletToolHandle<Skarn>, hold: Option<Hold>) {
        self.tablet.tools.entry(tool.descriptor().clone()).or_default().tip = hold;
    }

    /// A button of `tool` (a Linux input code, `BTN_STYLUS` …) went down or up.
    pub(crate) fn tablet_button(&mut self, tool: &TabletToolDescriptor, button: u32, state: ButtonState, time_msec: u32) {
        if !self.pointer_input_allowed(InputSource::Physical, ActivityKind::Pointer) && state == ButtonState::Pressed {
            return;
        }
        let Some(tool) = self.tablet_tool_in_reach(tool) else {
            return;
        };
        let serial = SERIAL_COUNTER.next_serial();
        let time = InputTime::from_millis(time_msec);
        let over_client = self.tablet.over_client;
        let held = self.tablet.tools.entry(tool.descriptor().clone()).or_default();
        let position = held.buttons.iter().position(|(code, _)| *code == button);
        let hold = match (state, position) {
            (ButtonState::Pressed, None) => {
                let hold = if over_client {
                    Hold::Client
                } else {
                    Hold::Pointer(pointer_button_of(button))
                };
                held.buttons.push((button, hold));
                hold
            }
            (ButtonState::Released, Some(index)) => held.buttons.remove(index).1,
            (ButtonState::Pressed, Some(_)) | (ButtonState::Released, None) => return,
        };
        match hold {
            Hold::Client => tool.button(self, &ButtonEvent { serial, button, state, time }),
            Hold::Pointer(as_button) => self.pointer_button(as_button, state, time_msec, InputSource::Physical),
        }
        if state == ButtonState::Released {
            self.tablet_settle(&tool, time_msec);
        }
        tool.frame(self, time);
        self.finish_seat_input();
    }

    /// The tool `tool` went out of reach: what it held comes up, and the pointer has what is
    /// under it again.
    pub(crate) fn tablet_proximity_out(&mut self, tool: &TabletToolDescriptor, time_msec: u32) {
        let held = self.tablet.tools.remove(tool).unwrap_or_default();
        // (Smithay lets go for the client what the tool held as a tool.)
        for hold in held.holds() {
            if let Hold::Pointer(button) = hold {
                self.pointer_button(button, ButtonState::Released, time_msec, InputSource::Physical);
            }
        }
        if let Some(tool) = self.tablet_tool_in_reach(tool) {
            let time = InputTime::from_millis(time_msec);
            tool.proximity_out(
                self,
                &ProximityOutEvent {
                    serial: SERIAL_COUNTER.next_serial(),
                    time,
                },
            );
            tool.frame(self, time);
        }
        self.tablet.tool_image = None;
        if self.tablet.over_client {
            self.tablet_set_over_client(false);
            self.refresh_pointer_focus();
        }
        self.finish_seat_input();
    }
}

#[cfg(test)]
mod tests;
