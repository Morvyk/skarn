//! Zoom: an output shown magnified, for reading what is small.
//!
//! The `zoom` action sets how much an output is magnified: `"+25"` and `"-25"` zoom in and out
//! by a quarter, `"200"` shows it twice as large, `"100"` as it is. A zoomed output shows a part
//! of its picture ([`view`]) drawn over its whole screen, and that part follows the pointer: it
//! moves across the picture as the pointer moves across the output, so the pointer stays on the
//! screen about where it is on the output, every part of the output is reached by moving to
//! it, and nothing has to be scrolled.
//!
//! Zoom changes what the display shows and nothing else. The session is laid out, focused and
//! pointed at as before; windows are told nothing; a capture (a screenshot, a recording, a
//! shared screen) is of the output as it is, not of the magnified part. An output that mirrors a
//! zoomed one shows what it shows, magnified part included.
//!
//! The picture is the output's composed frame, in the output's own encoding
//! (`crate::backend::brightness`), and magnifying it converts no colour: on an HDR output every
//! shown pixel is the picture's own value, or an interpolation between neighbours where the
//! screen has more pixels than the part. An output at 100 % is drawn as if there were no zoom.
//!
//! A finger on a zoomed touchscreen touches what is shown under it ([`Skarn::zoom_unmap`]).

use std::collections::HashMap;

use skarn_ipc::{
    action::{ActionReply, ZoomChange},
    error::{ErrorBody, ErrorCode},
};
use smithay::{
    output::Output,
    utils::{Logical, Physical, Point, Rectangle, Size},
};
use tracing::info;

use crate::state::Skarn;

/// The most an output is magnified: 32 times.
pub const MAX: f64 = 32.0;

/// A factor this close to 1 is 1: zooming out by the steps that zoomed in ends at 100 %.
const SNAP: f64 = 1e-6;

/// A magnified output.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Zoom {
    /// How many times as large it is shown: more than 1.
    pub factor: f64,
    /// Where the pointer last was on the output, as fractions of its width and height: what the
    /// shown part is placed by ([`view`]).
    pub focus: (f64, f64),
}

/// The zoom's part of the compositor state: the outputs that are magnified, by name. One that
/// is unplugged keeps its zoom for when it is back.
#[derive(Debug, Default)]
pub struct ZoomState {
    outputs: HashMap<String, Zoom>,
}

impl ZoomState {
    /// The zoom of the output `name`; `None` at 100 %.
    pub fn of(&self, name: &str) -> Option<Zoom> {
        self.outputs.get(name).copied()
    }

    /// How many times as large the output `name` is shown: 1 at 100 %.
    pub fn factor(&self, name: &str) -> f64 {
        self.of(name).map_or(1.0, |zoom| zoom.factor)
    }
}

/// The factor after `change` of `factor`, within 1 ..= [`MAX`]. A step in and the same step out
/// undo each other.
pub fn changed(factor: f64, change: ZoomChange) -> f64 {
    let step = |percent: u16| 1.0 + f64::from(percent) / 100.0;
    let factor = match change {
        ZoomChange::In(percent) => factor * step(percent),
        ZoomChange::Out(percent) => factor / step(percent),
        ZoomChange::Set(percent) => f64::from(percent) / 100.0,
    };
    let factor = if factor.is_finite() { factor.clamp(1.0, MAX) } else { 1.0 };
    if (factor - 1.0).abs() < SNAP {
        1.0
    } else {
        factor
    }
}

/// The part of a picture of `size` pixels that an output zoomed by `factor` shows, with the
/// pointer at `focus` (fractions of the output's width and height).
///
/// The part has the output's shape and is `1 / factor` of it in each direction. It lies where
/// the pointer is on the output: with the pointer at the left edge the part is the picture's
/// left, at the right edge its right, and in between it moves in proportion, so the pointer is
/// always in it and nothing of the picture is out of reach.
pub fn view(size: Size<i32, Physical>, factor: f64, focus: (f64, f64)) -> Rectangle<f64, Physical> {
    let (w, h) = (f64::from(size.w.max(0)), f64::from(size.h.max(0)));
    let factor = if factor.is_finite() { factor.clamp(1.0, MAX) } else { 1.0 };
    let part = (w / factor, h / factor);
    let at = |focus: f64| if focus.is_finite() { focus.clamp(0.0, 1.0) } else { 0.5 };
    Rectangle::new(
        (at(focus.0) * (w - part.0), at(focus.1) * (h - part.1)).into(),
        part.into(),
    )
}

/// Where `point` of an output's geometry `geometry` is as fractions of it, when it is on it: 0
/// at the left and top, 1 at the last pixel of the right and bottom, which is as far as the
/// pointer goes (`Skarn::clamp_to_outputs`).
pub fn focus_in(geometry: Rectangle<i32, Logical>, point: Point<f64, Logical>) -> Option<(f64, f64)> {
    if geometry.size.w <= 0 || geometry.size.h <= 0 || !geometry.to_f64().contains(point) {
        return None;
    }
    let along = |at: f64, from: i32, length: i32| ((at - f64::from(from)) / f64::from((length - 1).max(1))).clamp(0.0, 1.0);
    Some((
        along(point.x, geometry.loc.x, geometry.size.w),
        along(point.y, geometry.loc.y, geometry.size.h),
    ))
}

/// The point of an output's geometry that is shown at `shown` of its screen, when it is zoomed
/// by `zoom`: [`view`] in the layout's coordinates.
pub fn unmap(geometry: Rectangle<i32, Logical>, zoom: Zoom, shown: Point<f64, Logical>) -> Point<f64, Logical> {
    let (w, h) = (f64::from(geometry.size.w), f64::from(geometry.size.h));
    let (x, y) = (f64::from(geometry.loc.x), f64::from(geometry.loc.y));
    let factor = zoom.factor.clamp(1.0, MAX);
    let origin = (
        zoom.focus.0.clamp(0.0, 1.0) * (w - w / factor),
        zoom.focus.1.clamp(0.0, 1.0) * (h - h / factor),
    );
    Point::from((
        x + origin.0 + (shown.x - x) / factor,
        y + origin.1 + (shown.y - y) / factor,
    ))
}

impl Skarn {
    /// The `zoom` action: `change` of the output named `output`, or of the one the pointer is on.
    pub fn zoom_action(&mut self, change: ZoomChange, output: Option<&str>) -> Result<ActionReply, ErrorBody> {
        let found = match output {
            Some(name) => self.space.outputs().find(|output| output.name() == name).cloned(),
            None => self.zoom_pointer_output(),
        };
        let Some(output) = found else {
            return Err(match output {
                Some(name) => ErrorBody::new(ErrorCode::NoSuchOutput, format!("no output `{name}`"))
                    .with_data(serde_json::json!({ "output": name })),
                None => ErrorBody::new(ErrorCode::NoSuchOutput, "no output to zoom"),
            });
        };
        let name = output.name();
        let before = self.zoom.factor(&name);
        let factor = changed(before, change);
        if factor == before {
            return Ok(ActionReply::default());
        }
        if factor == 1.0 {
            self.zoom.outputs.remove(&name);
        } else {
            let focus = self
                .zoom_pointer_focus(&output)
                .or(self.zoom.of(&name).map(|zoom| zoom.focus))
                .unwrap_or((0.5, 0.5));
            self.zoom.outputs.insert(name.clone(), Zoom { factor, focus });
        }
        info!(output = name, factor, "zoom");
        self.schedule_repaint_output(&output);
        self.ipc.touch(skarn_ipc::event::Topic::Outputs);
        Ok(ActionReply {
            output: Some(name),
            ..ActionReply::default()
        })
    }

    /// The output the pointer is on, else the focused one.
    fn zoom_pointer_output(&self) -> Option<Output> {
        let location = self.pointer.current_location();
        self.space
            .outputs()
            .find(|output| {
                self.space
                    .output_geometry(output)
                    .is_some_and(|geometry| geometry.to_f64().contains(location))
            })
            .or_else(|| self.space.outputs().next())
            .cloned()
    }

    /// Where the pointer is on `output`, as fractions of it; `None` while it is elsewhere.
    fn zoom_pointer_focus(&self, output: &Output) -> Option<(f64, f64)> {
        focus_in(self.space.output_geometry(output)?, self.pointer.current_location())
    }

    /// The zoom `output` is to be drawn with now: its factor, and the part the pointer's place
    /// asks for. Remembers that place, so the part stays where it is while the pointer is on
    /// another output. `None` at 100 %.
    pub(crate) fn zoom_for_frame(&mut self, output: &Output) -> Option<Zoom> {
        let name = output.name();
        let zoom = self.zoom.outputs.get(&name).copied()?;
        let Some(focus) = self.zoom_pointer_focus(output) else {
            return Some(zoom);
        };
        let zoom = Zoom { focus, ..zoom };
        self.zoom.outputs.insert(name, zoom);
        Some(zoom)
    }

    /// The point of the layout that is shown at `shown` of `output`'s screen: `shown` itself at
    /// 100 %. A touchscreen says where on the screen a finger is; what it touches is this.
    pub(crate) fn zoom_unmap(&self, output: &Output, shown: Point<f64, Logical>) -> Point<f64, Logical> {
        match (self.zoom.of(&output.name()), self.space.output_geometry(output)) {
            (Some(zoom), Some(geometry)) => unmap(geometry, zoom, shown),
            _ => shown,
        }
    }
}

#[cfg(test)]
mod tests;
