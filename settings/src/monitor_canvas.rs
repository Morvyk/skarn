//! Event-driven monitor canvas. Pixel/world conversion is shared by drawing,
//! hit testing, dragging, zoom and keyboard movement.
use crate::app::Message;
use iced::{
    keyboard, mouse,
    widget::{
        canvas::{self, Frame, Path, Stroke, Text},
        Action,
    },
    Color, Point, Rectangle, Renderer, Size, Theme,
};
use skarn_settings::{
    geometry::{Guide, Placement, Rect, Viewport},
    monitors::{Layout, Monitor},
};

#[derive(Clone, Debug)]
pub enum Edit {
    Select(String),
    Move(String, [i32; 2]),
    Rejected,
    Fit,
    Arrange,
}

#[derive(Clone)]
struct Drag {
    name: String,
    offset: [f64; 2],
    original: Rect,
    connected: bool,
    desired: Rect,
    accepted: Option<Placement>,
}
#[derive(Default)]
pub struct State {
    viewport: Viewport,
    manual: bool,
    fit_revision: u64,
    drag: Option<Drag>,
    pan: Option<Point>,
    focused: bool,
}

pub struct Canvas<'a> {
    pub layout: &'a Layout,
}
impl Canvas<'_> {
    fn shown(&self) -> Vec<(&Monitor, Rect)> {
        let bottom = self
            .layout
            .monitors
            .iter()
            .filter_map(|m| m.rect.map(|r| r.bottom()))
            .max()
            .unwrap_or(0)
            .min(i64::from(i32::MAX) - 400) as i32;
        let mut placeholder = 0;
        let mut shown: Vec<_> = self
            .layout
            .monitors
            .iter()
            .map(|m| {
                let rect = m.rect.unwrap_or_else(|| {
                    let rect = Rect {
                        x: placeholder * 400,
                        y: bottom + 80,
                        width: 360,
                        height: 200,
                    };
                    placeholder += 1;
                    rect
                });
                (m, rect)
            })
            .collect();
        shown.sort_by_key(|(m, _)| Some(&m.name) == self.layout.selected.as_ref());
        shown
    }
    fn viewport(&self, state: &State, bounds: Rectangle) -> Viewport {
        if state.manual && state.fit_revision == self.layout.fit_revision {
            state.viewport
        } else {
            Viewport::fit(
                &self.shown().iter().map(|(_, r)| *r).collect::<Vec<_>>(),
                [f64::from(bounds.width), f64::from(bounds.height)],
            )
        }
    }
    fn hit(&self, world: [f64; 2]) -> Option<&Monitor> {
        self.shown()
            .into_iter()
            .rev()
            .find(|(_, r)| r.contains(world[0], world[1]))
            .map(|(m, _)| m)
    }
}

impl canvas::Program<Message> for Canvas<'_> {
    type State = State;
    fn update(
        &self,
        state: &mut State,
        event: &canvas::Event,
        bounds: Rectangle,
        cursor: mouse::Cursor,
    ) -> Option<Action<Message>> {
        let viewport = self.viewport(state, bounds);
        if state.fit_revision != self.layout.fit_revision {
            state.manual = false;
            state.fit_revision = self.layout.fit_revision;
        }
        state.viewport = viewport;
        if state.drag.as_ref().is_some_and(|d| {
            !self.layout.monitors.iter().any(|m| {
                m.name == d.name && m.connected == d.connected && m.rect == Some(d.original)
            })
        }) {
            state.drag = None;
        }
        let position = cursor
            .position()
            .map(|p| Point::new(p.x - bounds.x, p.y - bounds.y));
        let inside = cursor.is_over(bounds);
        let send = |edit| Some(Action::publish(Message::Monitor(edit)).and_capture());
        match event {
            canvas::Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)) => {
                state.focused = inside;
                if !inside {
                    return None;
                }
                let p = position?;
                let world = viewport.world([f64::from(p.x), f64::from(p.y)]);
                let monitor = self.hit(world)?;
                if let Some(rect) = monitor.rect {
                    state.drag = Some(Drag {
                        name: monitor.name.clone(),
                        offset: [world[0] - f64::from(rect.x), world[1] - f64::from(rect.y)],
                        original: rect,
                        desired: rect,
                        accepted: None,
                        connected: monitor.connected,
                    });
                }
                send(Edit::Select(monitor.name.clone()))
            }
            canvas::Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Middle)) if inside => {
                state.pan = position;
                Some(Action::capture())
            }
            canvas::Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Middle)) => {
                state.pan = None;
                None
            }
            canvas::Event::Mouse(mouse::Event::CursorMoved { .. }) => {
                let p = position?;
                if let Some(previous) = state.pan {
                    state.pan = Some(p);
                    state.viewport.pan[0] += f64::from(p.x - previous.x);
                    state.viewport.pan[1] += f64::from(p.y - previous.y);
                    state.manual = true;
                    return Some(Action::request_redraw().and_capture());
                }
                state.pan = None;
                if let Some(drag) = &mut state.drag {
                    let world = viewport.world([f64::from(p.x), f64::from(p.y)]);
                    let wanted = [
                        (world[0] - drag.offset[0]).round() as i32,
                        (world[1] - drag.offset[1]).round() as i32,
                    ];
                    drag.desired = Rect {
                        x: wanted[0],
                        y: wanted[1],
                        ..drag.original
                    };
                    drag.accepted = self
                        .layout
                        .placement(&drag.name, wanted, 8.0 / viewport.zoom);
                    return Some(Action::request_redraw().and_capture());
                }
                None
            }
            canvas::Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)) => {
                let drag = state.drag.take()?;
                if drag.desired == drag.original {
                    return Some(Action::request_redraw());
                }
                send(match drag.accepted {
                    Some(accepted) => Edit::Move(drag.name, [accepted.rect.x, accepted.rect.y]),
                    None => Edit::Rejected,
                })
            }
            canvas::Event::Mouse(mouse::Event::WheelScrolled { delta }) if inside => {
                let p = position?;
                let amount = match delta {
                    mouse::ScrollDelta::Lines { y, .. } => f64::from(*y),
                    mouse::ScrollDelta::Pixels { y, .. } => f64::from(*y) / 50.0,
                };
                state
                    .viewport
                    .zoom_at(1.15f64.powf(amount), [f64::from(p.x), f64::from(p.y)]);
                state.manual = true;
                Some(Action::request_redraw().and_capture())
            }
            canvas::Event::Keyboard(keyboard::Event::KeyPressed { key, modifiers, .. })
                if state.focused =>
            {
                use keyboard::key::Named;
                if *key == keyboard::Key::Named(Named::Escape) {
                    state.drag = None;
                    return Some(Action::request_redraw().and_capture());
                }
                let step = if modifiers.shift() { 10 } else { 1 };
                let delta = match key {
                    keyboard::Key::Named(Named::ArrowLeft) => [-step, 0],
                    keyboard::Key::Named(Named::ArrowRight) => [step, 0],
                    keyboard::Key::Named(Named::ArrowUp) => [0, -step],
                    keyboard::Key::Named(Named::ArrowDown) => [0, step],
                    _ => return None,
                };
                let monitor = self.layout.selected()?;
                let rect = monitor.rect?;
                let wanted = [
                    rect.x.saturating_add(delta[0]),
                    rect.y.saturating_add(delta[1]),
                ];
                send(match self.layout.placement(&monitor.name, wanted, 0.0) {
                    Some(placement) => {
                        Edit::Move(monitor.name.clone(), [placement.rect.x, placement.rect.y])
                    }
                    None => Edit::Rejected,
                })
            }
            _ => None,
        }
    }

    fn draw(
        &self,
        state: &State,
        renderer: &Renderer,
        theme: &Theme,
        bounds: Rectangle,
        _cursor: mouse::Cursor,
    ) -> Vec<canvas::Geometry> {
        let mut frame = Frame::new(renderer, bounds.size());
        let palette = theme.palette();
        let viewport = self.viewport(state, bounds);
        frame.fill_rectangle(Point::ORIGIN, bounds.size(), palette.background);
        let screen_rect = |r: Rect| {
            let p = viewport.screen([f64::from(r.x), f64::from(r.y)]);
            Rectangle::new(
                Point::new(p[0] as f32, p[1] as f32),
                Size::new(
                    (f64::from(r.width) * viewport.zoom) as f32,
                    (f64::from(r.height) * viewport.zoom) as f32,
                ),
            )
        };
        for (monitor, rect) in self.shown() {
            let r = screen_rect(rect);
            let selected = Some(&monitor.name) == self.layout.selected.as_ref();
            let border = if selected {
                palette.primary
            } else {
                Color {
                    a: 0.6,
                    ..palette.text
                }
            };
            frame.fill_rectangle(
                r.position(),
                r.size(),
                Color {
                    a: if monitor.active() { 0.2 } else { 0.08 },
                    ..palette.primary
                },
            );
            frame.stroke_rectangle(
                r.position(),
                r.size(),
                Stroke::default()
                    .with_width(if selected { 3.0 } else { 1.0 })
                    .with_color(border),
            );
            if !monitor.active() {
                let clipped = r
                    .intersection(&Rectangle::new(Point::ORIGIN, bounds.size()))
                    .unwrap_or_default();
                let mut x = clipped.x;
                while x < clipped.x + clipped.width {
                    frame.stroke(
                        &Path::line(
                            Point::new(x, clipped.y),
                            Point::new(
                                (x + clipped.height).min(clipped.x + clipped.width),
                                clipped.y + (clipped.x + clipped.width - x).min(clipped.height),
                            ),
                        ),
                        Stroke::default().with_color(Color {
                            a: 0.12,
                            ..palette.text
                        }),
                    );
                    x += 14.0;
                }
            }
            let tags = format!(
                "{}{}{}{}",
                if !monitor.connected {
                    "Disconnected  ".to_owned()
                } else if !monitor.enabled {
                    "Disabled  ".to_owned()
                } else if let Some(source) = &monitor.mirror {
                    format!("Mirrors {source}  ")
                } else {
                    String::new()
                },
                if monitor.focused { "Focused  " } else { "" },
                if monitor.pointer { "Pointer  " } else { "" },
                if monitor.rect.is_none() {
                    "No saved mode"
                } else {
                    ""
                }
            );
            for (line, offset, size) in [
                (monitor.name.clone(), 10.0, 18.0),
                (monitor.label.clone(), 34.0, 12.0),
                (
                    mode_line(&monitor.mode, monitor.scale, &monitor.transform),
                    52.0,
                    11.0,
                ),
                (tags, 70.0, 11.0),
            ] {
                if r.height > offset + 15.0 && r.width > 70.0 {
                    frame.fill_text(Text {
                        content: line,
                        position: Point::new(r.x + 10.0, r.y + offset),
                        color: palette.text,
                        size: size.into(),
                        ..Text::default()
                    });
                }
            }
            // A transformed asymmetric arrow shows flips as well as rotations.
            let angle = if monitor.transform.ends_with("270") {
                270.0f32
            } else if monitor.transform.ends_with("180") {
                180.0
            } else if monitor.transform.ends_with("90") {
                90.0
            } else {
                0.0
            }
            .to_radians();
            let arrow = |x: f32, y: f32| {
                let x = if monitor.transform.starts_with("flipped") {
                    -x
                } else {
                    x
                };
                Point::new(
                    r.x + r.width - 22.0 + x * angle.cos() - y * angle.sin(),
                    r.y + r.height - 22.0 + x * angle.sin() + y * angle.cos(),
                )
            };
            if r.width > 50.0 && r.height > 50.0 {
                frame.stroke(
                    &Path::new(|p| {
                        p.move_to(arrow(0.0, 10.0));
                        p.line_to(arrow(0.0, -10.0));
                        p.line_to(arrow(8.0, -3.0));
                    }),
                    Stroke::default().with_width(2.0).with_color(border),
                );
            }
        }
        if let Some(drag) = state.drag.as_ref().filter(|d| {
            self.layout
                .monitors
                .iter()
                .any(|m| m.name == d.name && m.connected == d.connected)
        }) {
            let ghost = screen_rect(drag.desired);
            frame.fill_rectangle(
                ghost.position(),
                ghost.size(),
                Color {
                    a: 0.15,
                    ..palette.text
                },
            );
            let r = screen_rect(drag.accepted.as_ref().map_or(drag.desired, |p| p.rect));
            frame.stroke_rectangle(
                r.position(),
                r.size(),
                Stroke::default()
                    .with_width(2.0)
                    .with_color(if drag.accepted.is_some() {
                        palette.success
                    } else {
                        palette.danger
                    }),
            );
            if let Some(placement) = &drag.accepted {
                for guide in &placement.guides {
                    let (a, b) = match guide {
                        Guide::Vertical(x) => {
                            let x = viewport.screen([f64::from(*x), 0.0])[0] as f32;
                            (Point::new(x, 0.0), Point::new(x, bounds.height))
                        }
                        Guide::Horizontal(y) => {
                            let y = viewport.screen([0.0, f64::from(*y)])[1] as f32;
                            (Point::new(0.0, y), Point::new(bounds.width, y))
                        }
                    };
                    frame.stroke(
                        &Path::line(a, b),
                        Stroke::default().with_color(palette.success),
                    );
                }
            }
        }
        if self.layout.monitors.is_empty() {
            frame.fill_text(Text {
                content: "No connected or configured displays".into(),
                position: Point::new(24.0, 24.0),
                color: palette.text,
                ..Text::default()
            });
        }
        vec![frame.into_geometry()]
    }
    fn mouse_interaction(
        &self,
        state: &State,
        bounds: Rectangle,
        cursor: mouse::Cursor,
    ) -> mouse::Interaction {
        if state.drag.is_some() || state.pan.is_some() {
            mouse::Interaction::Grabbing
        } else if cursor.is_over(bounds) {
            mouse::Interaction::Grab
        } else {
            mouse::Interaction::default()
        }
    }
}

/// The second line of a monitor on the canvas: `3840 × 2160 · 240 Hz · 150%`, and its rotation
/// when it has one.
fn mode_line(mode: &str, scale: f64, transform: &str) -> String {
    let mut parts = Vec::new();
    match mode.split_once('@') {
        _ if mode.is_empty() || mode == "preferred" => parts.push("Preferred mode".to_owned()),
        _ if mode == "max" => parts.push("Highest mode".to_owned()),
        Some((size, hz)) => {
            parts.push(size.replace('x', " × "));
            let hz = hz.trim().trim_end_matches("Hz").trim();
            let rate = hz
                .parse::<f64>()
                .map(|hz| format!("{} Hz", (hz * 100.0).round() / 100.0));
            parts.push(rate.unwrap_or_else(|_| format!("{hz} Hz")));
        }
        None => parts.push(mode.replace('x', " × ")),
    }
    parts.push(format!("{:.0}%", scale * 100.0));
    if !transform.is_empty() && transform != "normal" {
        parts.push(
            transform
                .replace("flipped-", "flipped ")
                .replace("flipped", "Flipped")
                + if transform.chars().last().is_some_and(|c| c.is_ascii_digit()) {
                    "°"
                } else {
                    ""
                },
        );
    }
    parts.join("  ·  ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use iced::{widget::canvas, Event, Fill};
    use iced_test::simulator::{self, Simulator};

    fn layout() -> Layout {
        let mut layout = Layout::default();
        layout.monitors = ["A", "B"]
            .into_iter()
            .enumerate()
            .map(|(i, name)| Monitor {
                name: name.into(),
                label: name.into(),
                mode: "200x100@60".into(),
                rect: Some(Rect {
                    x: i as i32 * 200,
                    y: 0,
                    width: 200,
                    height: 100,
                }),
                scale: 1.0,
                transform: "normal".into(),
                enabled: true,
                connected: true,
                focused: false,
                pointer: false,
                mirror: None,
            })
            .collect();
        layout.selected = Some("B".into());
        layout
    }

    #[test]
    fn real_canvas_drag_snaps_and_arrow_keys_nudge() {
        let layout = layout();
        let widget = canvas(Canvas { layout: &layout }).width(Fill).height(Fill);
        let mut ui = Simulator::with_size(iced::Settings::default(), (800.0, 400.0), widget);
        ui.point_at((580.0, 200.0));
        ui.simulate([Event::Mouse(mouse::Event::ButtonPressed(
            mouse::Button::Left,
        ))]);
        ui.point_at((220.0, 380.0));
        ui.simulate([
            Event::Mouse(mouse::Event::CursorMoved {
                position: Point::new(220.0, 380.0),
            }),
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
        ]);
        ui.tap_key(keyboard::key::Named::ArrowDown);
        let mut shift = simulator::press_key(keyboard::key::Named::ArrowDown, None);
        if let Event::Keyboard(keyboard::Event::KeyPressed { modifiers, .. }) = &mut shift {
            *modifiers = keyboard::Modifiers::SHIFT;
        }
        ui.simulate([shift]);
        let messages: Vec<_> = ui.into_messages().collect();
        assert!(messages
            .iter()
            .any(|m| matches!(m, Message::Monitor(Edit::Select(name)) if name == "B")));
        assert!(
            messages
                .iter()
                .any(|m| matches!(m, Message::Monitor(Edit::Move(name, [0, 100])) if name == "B")),
            "{messages:?}"
        );
        assert!(messages
            .iter()
            .any(|m| matches!(m, Message::Monitor(Edit::Move(_, [200, 1])))));
        assert!(messages
            .iter()
            .any(|m| matches!(m, Message::Monitor(Edit::Move(_, [200, 10])))));
    }

    #[test]
    fn zoom_pan_and_hotplug_cancel_do_not_create_position_edits() {
        use canvas::Program;
        let mut layout = layout();
        let mut state = State::default();
        let bounds = Rectangle::new(Point::ORIGIN, Size::new(800.0, 400.0));
        let cursor = mouse::Cursor::Available(Point::new(580.0, 200.0));
        let event = |event| Event::Mouse(event);
        let _ = Canvas { layout: &layout }.update(
            &mut state,
            &event(mouse::Event::ButtonPressed(mouse::Button::Left)),
            bounds,
            cursor,
        );
        assert!(state.drag.is_some());
        layout.monitors.pop();
        let result = Canvas { layout: &layout }.update(
            &mut state,
            &event(mouse::Event::ButtonReleased(mouse::Button::Left)),
            bounds,
            cursor,
        );
        assert!(state.drag.is_none());
        assert!(result.is_none());
        let before = layout.monitors[0].rect;
        let result = Canvas { layout: &layout }
            .update(
                &mut state,
                &event(mouse::Event::WheelScrolled {
                    delta: mouse::ScrollDelta::Lines { x: 0.0, y: 2.0 },
                }),
                bounds,
                cursor,
            )
            .unwrap();
        assert!(result.into_inner().0.is_none());
        assert!(state.manual);
        let _ = Canvas { layout: &layout }.update(
            &mut state,
            &event(mouse::Event::ButtonPressed(mouse::Button::Middle)),
            bounds,
            cursor,
        );
        let before_pan = state.viewport.pan;
        let _ = Canvas { layout: &layout }.update(
            &mut state,
            &event(mouse::Event::CursorMoved {
                position: Point::new(590.0, 210.0),
            }),
            bounds,
            mouse::Cursor::Available(Point::new(590.0, 210.0)),
        );
        assert_eq!(
            state.viewport.pan,
            [before_pan[0] + 10.0, before_pan[1] + 10.0]
        );
        assert_eq!(layout.monitors[0].rect, before);
    }
}
