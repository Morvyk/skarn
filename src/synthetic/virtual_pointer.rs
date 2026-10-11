//! `zwlr_virtual_pointer_v1`, version 2, in tree (02 §13.8): wlrctl, wayvnc and lan-mouse move
//! the pointer, click and scroll with it.
//!
//! Every virtual pointer is a [`SourceKind::VirtualPointer`] source of the core from its
//! creation until it is destroyed (or its client goes), so its motion, buttons and scrolling
//! reach the seat through the same functions as the IPC's, behind the same gate: while the
//! session is locked or one of Skarn's dialogs is up, motion, presses and scrolling are dropped
//! (a release of a button it holds goes through). A pointer destroyed with buttons down has them
//! released, so a remote desktop that drops its connection mid-drag leaves no drag running. What
//! passes is user activity (contract A8), and more than
//! [`FLOOD_LIMIT`](super::FLOOD_LIMIT) requests within a second disconnect the client.
//!
//! Motion is in logical pixels, unaccelerated (the client applied whatever acceleration it
//! wanted). Absolute motion maps `x / x_extent`, `y / y_extent` onto the output the pointer was
//! created for, or onto the bounding box of every output when it named none (or that output is
//! gone). Motion and buttons are sent at once, each followed by `wl_pointer.frame` as libinput's
//! are; axis requests are gathered until `frame`, which sends them as one scroll.

use std::sync::Mutex;

use smithay::{
    backend::input::{Axis, AxisSource},
    input::pointer::AxisFrame,
    output::{Output, WeakOutput},
    reexports::{
        wayland_protocols_wlr::virtual_pointer::v1::server::{
            zwlr_virtual_pointer_manager_v1::{self, ZwlrVirtualPointerManagerV1},
            zwlr_virtual_pointer_v1::{self, ZwlrVirtualPointerV1},
        },
        wayland_server::{
            backend::{ClientId, GlobalId},
            protocol::wl_pointer,
            Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, WEnum,
        },
    },
    utils::{Logical, Point, Rectangle},
};
use tracing::{debug, trace};

use super::{may_use_virtual_devices, SourceKind};
use crate::{hooks::ActivityKind, state::Skarn};

/// The version of `zwlr_virtual_pointer_manager_v1` Skarn offers.
const MANAGER_VERSION: u32 = 2;

/// Creates the `zwlr_virtual_pointer_manager_v1` global, visible to the clients
/// [`may_use_virtual_devices`] lets through.
pub fn create_manager(dh: &DisplayHandle) -> GlobalId {
    dh.create_global::<Skarn, ZwlrVirtualPointerManagerV1, ()>(MANAGER_VERSION, ())
}

/// What a virtual pointer carries.
#[derive(Debug)]
pub struct VirtualPointerData {
    /// The output absolute motion maps onto (`create_virtual_pointer_with_output`).
    output: Option<WeakOutput>,
    /// The scroll gathered since the last `frame`.
    axis: Mutex<Option<AxisFrame>>,
}

impl GlobalDispatch<ZwlrVirtualPointerManagerV1, ()> for Skarn {
    fn bind(
        _state: &mut Skarn,
        _dh: &DisplayHandle,
        _client: &Client,
        resource: New<ZwlrVirtualPointerManagerV1>,
        _data: &(),
        init: &mut DataInit<'_, Skarn>,
    ) {
        init.init(resource, ());
    }

    fn can_view(client: Client, _data: &()) -> bool {
        may_use_virtual_devices(&client)
    }
}

impl Dispatch<ZwlrVirtualPointerManagerV1, ()> for Skarn {
    fn request(
        state: &mut Skarn,
        _client: &Client,
        _manager: &ZwlrVirtualPointerManagerV1,
        request: zwlr_virtual_pointer_manager_v1::Request,
        _data: &(),
        _dh: &DisplayHandle,
        init: &mut DataInit<'_, Skarn>,
    ) {
        // Skarn has one seat: the one a client names is only a suggestion.
        let (id, output) = match request {
            zwlr_virtual_pointer_manager_v1::Request::CreateVirtualPointer { id, .. } => (id, None),
            zwlr_virtual_pointer_manager_v1::Request::CreateVirtualPointerWithOutput { id, output, .. } => {
                (id, output.as_ref().and_then(Output::from_resource))
            }
            zwlr_virtual_pointer_manager_v1::Request::Destroy => return,
            _ => return,
        };
        let data = VirtualPointerData {
            output: output.map(|output| output.downgrade()),
            axis: Mutex::new(None),
        };
        let pointer = init.init(id, data);
        state.synthetic_register(SourceKind::VirtualPointer(pointer.id()));
    }
}

impl Dispatch<ZwlrVirtualPointerV1, VirtualPointerData> for Skarn {
    fn request(
        state: &mut Skarn,
        client: &Client,
        pointer: &ZwlrVirtualPointerV1,
        request: zwlr_virtual_pointer_v1::Request,
        data: &VirtualPointerData,
        _dh: &DisplayHandle,
        _init: &mut DataInit<'_, Skarn>,
    ) {
        let Some(id) = state.synthetic.source_of(&SourceKind::VirtualPointer(pointer.id())) else {
            return;
        };
        if state.synthetic_flood(id, client.id()) {
            return;
        }
        use zwlr_virtual_pointer_v1::Request;
        let result = match request {
            Request::Motion { dx, dy, .. } => state.synthetic_motion(id, (dx, dy).into()),
            Request::MotionAbsolute {
                x,
                y,
                x_extent,
                y_extent,
                ..
            } => {
                if x_extent == 0 || y_extent == 0 {
                    return;
                }
                let Some(area) = state.virtual_pointer_area(data) else {
                    return;
                };
                let to = area.loc
                    + Point::from((
                        f64::from(x) / f64::from(x_extent) * area.size.w,
                        f64::from(y) / f64::from(y_extent) * area.size.h,
                    ));
                state.synthetic_motion_absolute(id, to)
            }
            Request::Button {
                button,
                state: button_state,
                ..
            } => {
                let pressed = match button_state {
                    WEnum::Value(wl_pointer::ButtonState::Pressed) => true,
                    WEnum::Value(wl_pointer::ButtonState::Released) => false,
                    _ => {
                        trace!(id, ?button_state, "virtual pointer button state unknown: ignored");
                        return;
                    }
                };
                state.synthetic_button(id, button, pressed)
            }
            Request::Axis { time, axis, value } => {
                let Some(axis) = checked_axis(pointer, axis) else {
                    return;
                };
                gather(data, time, |frame| frame.value(axis, value));
                return;
            }
            Request::AxisSource { axis_source } => {
                let source = match axis_source {
                    WEnum::Value(wl_pointer::AxisSource::Wheel) => AxisSource::Wheel,
                    WEnum::Value(wl_pointer::AxisSource::Finger) => AxisSource::Finger,
                    WEnum::Value(wl_pointer::AxisSource::Continuous) => AxisSource::Continuous,
                    WEnum::Value(wl_pointer::AxisSource::WheelTilt) => AxisSource::WheelTilt,
                    _ => {
                        pointer.post_error(
                            zwlr_virtual_pointer_v1::Error::InvalidAxisSource,
                            format!("{axis_source:?} is not a wl_pointer.axis_source"),
                        );
                        return;
                    }
                };
                gather(data, None, |frame| frame.source(source));
                return;
            }
            Request::AxisStop { time, axis } => {
                let Some(axis) = checked_axis(pointer, axis) else {
                    return;
                };
                gather(data, time, |frame| frame.stop(axis));
                return;
            }
            Request::AxisDiscrete {
                time,
                axis,
                value,
                discrete,
            } => {
                let Some(axis) = checked_axis(pointer, axis) else {
                    return;
                };
                gather(data, time, |frame| {
                    let steps = frame
                        .v120
                        .map_or(0, |(h, v)| if axis == Axis::Horizontal { h } else { v });
                    frame
                        .value(axis, value)
                        .v120(axis, steps.saturating_add(discrete.saturating_mul(120)))
                });
                return;
            }
            Request::Frame => {
                let Some(frame) = data.axis.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).take() else {
                    return;
                };
                state.synthetic_axis(id, frame)
            }
            // Destroying releases through `destroyed`.
            _ => return,
        };
        match result {
            Ok(()) => {
                state.synthetic_delivered(id);
                state.on_user_activity(ActivityKind::Pointer);
            }
            Err(err) => state.synthetic_dropped(id, err),
        }
    }

    fn destroyed(state: &mut Skarn, _client: ClientId, pointer: &ZwlrVirtualPointerV1, _data: &VirtualPointerData) {
        if let Some(id) = state.synthetic.source_of(&SourceKind::VirtualPointer(pointer.id())) {
            state.synthetic_unregister(id);
        }
    }
}

impl Skarn {
    /// Where absolute motion of the virtual pointer with `data` lands: its output, else the
    /// bounding box of every output; `None` without outputs.
    fn virtual_pointer_area(&self, data: &VirtualPointerData) -> Option<Rectangle<f64, Logical>> {
        let own = data
            .output
            .as_ref()
            .and_then(WeakOutput::upgrade)
            .and_then(|output| self.space.output_geometry(&output));
        let area = own.or_else(|| {
            self.space
                .outputs()
                .filter_map(|output| self.space.output_geometry(output))
                .reduce(|all, geometry| all.merge(geometry))
        });
        if area.is_none() {
            debug!("virtual pointer absolute motion without an output: ignored");
        }
        area.map(|area| area.to_f64())
    }
}

/// The axis a request names, or `None` after the protocol error `invalid_axis`.
fn checked_axis(pointer: &ZwlrVirtualPointerV1, axis: WEnum<wl_pointer::Axis>) -> Option<Axis> {
    match axis {
        WEnum::Value(wl_pointer::Axis::VerticalScroll) => Some(Axis::Vertical),
        WEnum::Value(wl_pointer::Axis::HorizontalScroll) => Some(Axis::Horizontal),
        _ => {
            pointer.post_error(
                zwlr_virtual_pointer_v1::Error::InvalidAxis,
                format!("{axis:?} is not a wl_pointer.axis"),
            );
            None
        }
    }
}

/// Adds to the scroll gathered for the next `frame`, stamping it with `time` when given.
fn gather(data: &VirtualPointerData, time: impl Into<Option<u32>>, add: impl FnOnce(AxisFrame) -> AxisFrame) {
    let mut gathered = data.axis.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let time = time.into();
    let mut frame = gathered.unwrap_or_else(|| AxisFrame::new(smithay::backend::input::InputTime::from_millis(time.unwrap_or_default())));
    if let Some(time) = time {
        frame.time = smithay::backend::input::InputTime::from_millis(time);
    }
    *gathered = Some(add(frame));
}
