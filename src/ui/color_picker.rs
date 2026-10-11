//! The colour picker: the user points at a pixel for an application that asked the portal for
//! the colour of one (`skarn_color_picker_v1`).
//!
//! It is a dialog of the modal manager like the others, and as modal: the keyboard and the
//! pointer are its alone while it is up, it waits behind the dialogs asked for before it, and Esc
//! cancels it. But it is about what the screen shows, so it dims nothing ([`Dialog::scrim`]). A
//! small card at the top of the output of the window it was asked from says what to do and for
//! whom; the pointer is a crosshair everywhere; and on the output under the pointer a crosshair
//! of lines across the whole output marks the pixel a click picks, a dark line in a light halo
//! that shows on any background, broken for [`GAP`] around the pointer's hotspot so that the
//! pixel itself stays in view.
//!
//! A click anywhere but on the card (the left button pressed and released off it) picks the
//! pixel under the pointer, and so do Enter and Space. Neither does anything in the first
//! [`GUARD`] after the picker appeared, or appeared anew (back from another virtual terminal,
//! moved to another output): a click meant for the window underneath, landing on a picker that
//! appeared in its way, must not pick.
//!
//! The answer names the output and the pixel of that output's captures under the pointer
//! ([`PointerSpot`]): upright, at the output's native resolution. The portal captures the output
//! itself and reads the colour there, so Skarn never hands out a pixel's colour, and the card and
//! the crosshair never show in what the portal reads: they are overlays, which no capture
//! contains.
//!
//! That capture comes after the answer, so the picker holds the seat until the portal has it: a
//! pick leaves the card and the crosshair gone and every click and key ignored, and the seat is
//! given back once the portal destroys the picker, or after [`HOLD`] at the latest
//! ([`Dialog::hold_after`]). Were it given back with the answer, the window under the pointer
//! would get it at once and could change the pixel (a button lighting up under the pointer, a
//! click the user went on with) before the portal's frame was drawn.

use std::time::Duration;

use smithay::{
    input::{keyboard::Keysym, pointer::CursorIcon},
    output::Output,
    reexports::wayland_server::backend::ObjectId,
    utils::{Logical, Point, Scale, Size},
};
use tracing::debug;

use super::{
    kit::{
        paint::{NoThumbnails, Painter},
        rect, widget_id,
        widgets::{card, label, Ctx},
        Align, Frame, Rect, TextStyle, Theme, WidgetId, WidgetState,
    },
    output_logical, picker, strings, Activation, ColorOutcome, Dialog, Modal, ModalOwner, Outcome, PointerSpot,
    Reaction, UiKey,
};
use crate::{
    backend::render_elements::SkarnRenderElement,
    color::OutputColorState,
    decor::{Decorations, Rgba},
    render::VulkanRenderer,
    state::Skarn,
};

/// How long clicks and keys do nothing after the picker appeared: the screencast picker's.
pub const GUARD: Duration = picker::GUARD;

/// How long the seat stays held after a pick for the portal to capture the pixel, at most: a
/// still of an output is one frame, drawn at once.
pub const HOLD: Duration = Duration::from_secs(2);

/// How far the crosshair's lines keep from the pointer's hotspot, in logical pixels.
pub const GAP: i32 = 12;

/// The width of the crosshair's dark line and of the halo on either side of it.
const LINE: i32 = 1;
const HALO: i32 = 1;

/// The crosshair's colours, the same on every theme: dark on light shows on anything.
const LINE_COLOUR: Rgba = Rgba::rgba(0x10, 0x10, 0x10, 0xe0);
const HALO_COLOUR: Rgba = Rgba::rgba(0xff, 0xff, 0xff, 0xa0);

/// The crosshair's parts: four halos, then the four lines in front of them.
const CROSSHAIR: WidgetId = widget_id("crosshair");

/// Padding inside the card.
const PAD: i32 = 16;
/// Between the card's heading and its line.
const LINE_GAP: i32 = 4;
/// The card's width, where the output has room for it.
const CARD_WIDTH: i32 = 560;
/// The card keeps this far from the top and the sides of its output.
const SCREEN_MARGIN: i32 = 24;

/// The colour picker (see the module documentation).
pub struct ColorPicker {
    /// The application asking, as the card names it.
    app: Option<String>,
    /// Where the pointer is.
    spot: Option<PointerSpot>,
    /// When it appeared, or appeared anew.
    shown_at: Option<Duration>,
    /// Draws the crosshair, on one output at a time.
    painter: Painter,
}

impl ColorPicker {
    /// A colour picker asked for by the application named `app`, if it is known.
    pub fn new(app: Option<String>) -> ColorPicker {
        ColorPicker {
            app,
            spot: None,
            shown_at: None,
            painter: Painter::new(),
        }
    }

    /// Whether a click or a key picks at `now`: [`GUARD`] has passed since it appeared.
    fn armed(&self, now: Duration) -> bool {
        self.shown_at.is_some_and(|shown| now >= shown + GUARD)
    }

    /// Picks the pixel at `spot`, if a pick counts at `now`.
    fn pick(&self, spot: &PointerSpot, now: Duration) -> Reaction {
        if !self.armed(now) {
            debug!(
                output = spot.output,
                "a click right after the colour picker appeared; ignored"
            );
            return Reaction::Ignored;
        }
        Reaction::Answer(Outcome::ColorPicker(ColorOutcome::Picked {
            output: spot.output.clone(),
            x: spot.pixel.x,
            y: spot.pixel.y,
        }))
    }
}

impl Dialog for ColorPicker {
    /// The card: the heading, and who asks and what to do.
    fn layout(&self, theme: &Theme, state: &WidgetState, host: Size<i32, Logical>) -> Frame {
        let ctx = Ctx { theme, state };
        let heading = theme.line(TextStyle::Strong);
        let body = theme.line(TextStyle::Body);
        let width = CARD_WIDTH.min(host.w - 2 * SCREEN_MARGIN).max(2 * PAD + 1);
        let mut frame = Frame::new((width, PAD + heading + LINE_GAP + body + PAD).into());
        let bounds = frame.bounds();
        card(&mut frame, &ctx, bounds);
        let text_w = width - 2 * PAD;
        let title = rect(PAD, PAD, text_w, heading);
        label(
            &mut frame,
            &ctx,
            title,
            strings::COLOR_PICKER_HEADING,
            TextStyle::Strong,
            None,
            Align::Start,
        );
        let line = rect(PAD, PAD + heading + LINE_GAP, text_w, body);
        let text = strings::color_picker_body(self.app.as_deref());
        label(
            &mut frame,
            &ctx,
            line,
            &text,
            TextStyle::Body,
            Some(theme.text_dim),
            Align::Start,
        );
        frame
    }

    /// Starts the guard.
    fn shown(&mut self, _state: &mut WidgetState, now: Duration) {
        self.shown_at = Some(now);
    }

    /// Starts the guard again: the user sees the picker appear now.
    fn reshown(&mut self, now: Duration) -> bool {
        self.shown_at = Some(now);
        false
    }

    /// Enter and Space pick the pixel under the pointer.
    fn key(&mut self, key: &UiKey, _state: &mut WidgetState, now: Duration) -> Reaction {
        let picks = matches!(key.modified, Keysym::Return | Keysym::KP_Enter | Keysym::space);
        match &self.spot {
            Some(spot) if picks && !(key.mods.ctrl || key.mods.alt || key.mods.logo) => self.pick(spot, now),
            _ => Reaction::Ignored,
        }
    }

    /// There are no widgets.
    fn activate(&mut self, _id: WidgetId, _how: Activation, _now: Duration) -> Reaction {
        Reaction::Ignored
    }

    /// At the top of the output, where it covers little of what the user points at.
    fn card_origin(&self, host: Size<i32, Logical>, card: Size<i32, Logical>) -> Point<i32, Logical> {
        ((host.w - card.w) / 2, SCREEN_MARGIN.min((host.h - card.h).max(0))).into()
    }

    /// The screen stays as it is: the user picks from what it shows.
    fn scrim(&self) -> bool {
        false
    }

    fn cursor(&self) -> Option<CursorIcon> {
        Some(CursorIcon::Crosshair)
    }

    /// The crosshair follows the pointer.
    fn pointer_moved(&mut self, spot: Option<&PointerSpot>) -> bool {
        self.spot = spot.cloned();
        true
    }

    /// A click picks the pixel under the pointer.
    fn clicked(&mut self, spot: &PointerSpot, now: Duration) -> Reaction {
        self.pick(spot, now)
    }

    /// A pick holds the seat until the portal captured the pixel (see the module documentation).
    fn hold_after(&self, outcome: &Outcome) -> Option<Duration> {
        matches!(outcome, Outcome::ColorPicker(ColorOutcome::Picked { .. })).then_some(HOLD)
    }

    /// The crosshair, on the output under the pointer.
    fn output_elements(
        &mut self,
        output: &Output,
        renderer: &mut VulkanRenderer,
        deco: &mut Decorations,
        scale: Scale<f64>,
        output_color: &OutputColorState,
    ) -> Vec<SkarnRenderElement> {
        let Some(spot) = self.spot.as_ref().filter(|spot| spot.output == output.name()) else {
            return Vec::new();
        };
        let Some((host, _)) = output_logical(output) else {
            return Vec::new();
        };
        let frame = crosshair(host, spot.location);
        self.painter.elements(
            &frame,
            (0, 0).into(),
            scale,
            renderer,
            deco,
            &NoThumbnails,
            output_color,
        )
    }
}

/// The crosshair over an output of logical size `host` for the pointer at `at` (output-local),
/// as a frame as large as the output: a line across the output each way through the pointer,
/// broken for [`GAP`] around it, each piece a dark line in a light halo. Pieces that the
/// pointer's place leaves no room for are left out.
pub fn crosshair(host: Size<i32, Logical>, at: Point<f64, Logical>) -> Frame {
    let mut frame = Frame::new(host);
    let bounds = frame.bounds();
    let (x, y) = (at.x.floor() as i32, at.y.floor() as i32);
    // A rectangle by its edges, within the output; empty where they cross.
    let edges = |left: i32, top: i32, right: i32, bottom: i32| {
        let r = rect(left, top, (right - left).max(0), (bottom - top).max(0));
        r.intersection(bounds).unwrap_or_default()
    };
    // Above, below, left of and right of the pointer.
    let arms: [Rect; 4] = [
        edges(x, 0, x + LINE, y - GAP),
        edges(x, y + GAP + 1, x + LINE, host.h),
        edges(0, y, x - GAP, y + LINE),
        edges(x + GAP + 1, y, host.w, y + LINE),
    ];
    for (part, arm) in (0u8..).zip(arms) {
        let (right, bottom) = (arm.loc.x + arm.size.w, arm.loc.y + arm.size.h);
        let halo = edges(arm.loc.x - HALO, arm.loc.y - HALO, right + HALO, bottom + HALO);
        let halo = if arm.is_empty() { arm } else { halo };
        frame.fill((CROSSHAIR, part), halo, HALO_COLOUR, [0.0; 4]);
    }
    for (part, arm) in (4u8..).zip(arms) {
        frame.fill((CROSSHAIR, part), arm, LINE_COLOUR, [0.0; 4]);
    }
    frame
}

impl Skarn {
    /// Shows the colour picker the portal asked for through its object `picker`, its card over
    /// the window `parent_window` names (else where the user works): now, or after the dialogs
    /// before it. The answer goes back through [`Skarn::ui_answer`](super); the window closing
    /// changes nothing, as it only chose where the card goes.
    pub fn show_color_picker(&mut self, picker: ObjectId, parent_window: &str) {
        let parent = self.resolve_parent_window(parent_window);
        // The request names no application: the parent window's is the one asking.
        let app = self.dialog_app("", "", parent.as_ref());
        debug!(
            ?picker,
            app = app.name,
            parent = parent.is_some(),
            "colour picker asked for"
        );
        let dialog = ColorPicker::new(app.name);
        self.ui_open(Modal::new(dialog), ModalOwner::ColorPicker(picker), parent);
    }
}

#[cfg(test)]
mod tests {
    use skarn_protocols::portal::v1::server::skarn_color_picker_v1::CancelReason;
    use smithay::{
        backend::input::ButtonState,
        input::keyboard::{Keycode, ModifiersState},
        output::{Mode, PhysicalProperties, Subpixel},
        utils::{Rectangle, Transform},
    };

    use super::*;
    use crate::{
        decor::DecorationsConfig,
        ui::{kit::Prim, Cancel, RepeatInfo, Ui, UiCommand, BTN_LEFT},
    };

    fn ms(ms: u64) -> Duration {
        Duration::from_millis(ms)
    }

    fn theme() -> Theme {
        Theme::new(&DecorationsConfig::default(), 1)
    }

    /// An output named `name` of `size` pixels at `scale`, turned by `transform`, at `location`.
    fn output(name: &str, size: (i32, i32), scale: f64, transform: Transform, location: (i32, i32)) -> Output {
        let properties = PhysicalProperties {
            size: (0, 0).into(),
            subpixel: Subpixel::Unknown,
            make: String::new(),
            model: String::new(),
            serial_number: String::new(),
        };
        let output = Output::new(name.to_owned(), properties);
        let mode = Mode {
            size: size.into(),
            refresh: 60_000,
        };
        output.change_current_state(
            Some(mode),
            Some(transform),
            Some(smithay::output::Scale::Fractional(scale)),
            Some(location.into()),
        );
        output
    }

    /// The area `output` covers in the global space, at `location`.
    fn area(output: &Output, location: (i32, i32)) -> Rectangle<i32, Logical> {
        let (size, _) = output_logical(output).unwrap();
        Rectangle::new(location.into(), size)
    }

    fn spot(output: &str, global: (f64, f64), location: (f64, f64), pixel: (i32, i32)) -> PointerSpot {
        PointerSpot {
            output: output.into(),
            location: location.into(),
            pixel: pixel.into(),
            global: global.into(),
        }
    }

    fn picked(output: &str, x: i32, y: i32) -> Outcome {
        Outcome::ColorPicker(ColorOutcome::Picked {
            output: output.into(),
            x,
            y,
        })
    }

    #[test]
    fn the_pixel_is_the_one_a_capture_of_the_output_has_under_the_pointer() {
        // At scale 1, right of another output: the pointer's pixel, output-local.
        let plain = output("DP-1", (1920, 1080), 1.0, Transform::Normal, (1920, 0));
        let at = |output: &Output, location: (i32, i32), point: (f64, f64)| {
            PointerSpot::on(output, area(output, location), point.into())
        };
        let found = at(&plain, (1920, 0), (1920.0 + 10.75, 20.25)).unwrap();
        assert_eq!(found, spot("DP-1", (1930.75, 20.25), (10.75, 20.25), (10, 20)));
        assert_eq!(at(&plain, (1920, 0), (100.0, 20.0)), None, "on the other output");
        // At 1.5 the pixel is 1.5 times as far, and the last pixel holds the rounded-up edge.
        let hidpi = output("DP-2", (2560, 1440), 1.5, Transform::Normal, (0, 0));
        assert_eq!(at(&hidpi, (0, 0), (100.5, 10.0)).unwrap().pixel, (150, 15).into());
        assert_eq!(at(&hidpi, (0, 0), (1706.9, 959.9)).unwrap().pixel, (2559, 1439).into());
        // A portrait output's captures are upright: its buffer is 1080 wide.
        let portrait = output("HDMI-A-1", (1920, 1080), 1.0, Transform::_90, (0, 0));
        let found = at(&portrait, (0, 0), (1079.5, 1919.5)).unwrap();
        assert_eq!(found.pixel, (1079, 1919).into());
    }

    #[test]
    fn the_crosshair_crosses_the_output_and_leaves_the_pointer_free() {
        let host = Size::from((800, 600));
        let frame = crosshair(host, (400.6, 300.2).into());
        let fills: Vec<(u8, Rect, Rgba)> = frame
            .prims
            .iter()
            .filter_map(|prim| match prim {
                Prim::Fill { key, rect, color, .. } => Some((key.1, *rect, *color)),
                _ => None,
            })
            .collect();
        assert_eq!(fills.len(), 8);
        let lines: Vec<Rect> = fills[4..].iter().map(|(_, rect, _)| *rect).collect();
        assert_eq!(
            lines,
            [
                rect(400, 0, 1, 300 - GAP),
                rect(400, 300 + GAP + 1, 1, 600 - (300 + GAP + 1)),
                rect(0, 300, 400 - GAP, 1),
                rect(400 + GAP + 1, 300, 800 - (400 + GAP + 1), 1),
            ]
        );
        // The halos behind the lines, a pixel around each within the output.
        for ((_, halo, halo_colour), line) in fills[..4].iter().zip(&lines) {
            assert!(halo.contains_rect(*line));
            assert!(frame.bounds().contains_rect(*halo));
            assert_eq!(*halo_colour, HALO_COLOUR);
        }
        // The pixel under the pointer and those around it stay clear.
        let near = rect(400 - GAP + 1, 300 - GAP + 1, 2 * GAP - 1, 2 * GAP - 1);
        assert!(fills.iter().all(|(_, rect, _)| !rect.overlaps(near)));
        // In a corner, the arms that have no room are left out.
        let corner = crosshair(host, (3.0, 5.0).into());
        assert_eq!(corner.prims.len(), 4, "below and right, with their halos");
        assert_eq!(crosshair(host, (400.6, 300.2).into()), frame, "a pure function");
    }

    #[test]
    fn the_card_says_what_to_do_at_the_top_of_the_output() {
        let theme = theme();
        for host in [(1920, 1080), (1280, 720), (400, 300)] {
            let host = Size::from(host);
            let picker = ColorPicker::new(Some("Inkscape".into()));
            let frame = picker.layout(&theme, &WidgetState::default(), host);
            let texts: Vec<&str> = frame
                .prims
                .iter()
                .filter_map(|prim| match prim {
                    Prim::Text { text, .. } => Some(text.as_str()),
                    _ => None,
                })
                .collect();
            let body = strings::color_picker_body(Some("Inkscape"));
            assert_eq!(texts, [strings::COLOR_PICKER_HEADING, body.as_str()]);
            for prim in &frame.prims {
                assert!(frame.bounds().contains_rect(prim.rect()), "{prim:?} leaves the card");
            }
            assert!(frame.hits.is_empty() && frame.stops.is_empty(), "no widgets");
            let origin = picker.card_origin(host, frame.size);
            assert!(
                origin.x >= 0 && origin.x + frame.size.w <= host.w,
                "{host:?}: {origin:?}"
            );
            assert!(origin.y <= SCREEN_MARGIN, "at the top");
            assert_eq!(origin.x * 2 + frame.size.w, host.w, "centred");
        }
    }

    /// A modal manager showing a colour picker on `host` since 0; nobody gets its answer.
    fn shown(host: &Output) -> Ui {
        let mut ui = Ui::default();
        let owner = ModalOwner::ColorPicker(ObjectId::null());
        ui.enqueue(Modal::new(ColorPicker::new(None)), owner, None);
        let entry = ui.next_entry().unwrap();
        ui.begin(None);
        ui.show(entry, host, theme(), Duration::ZERO);
        ui
    }

    /// Takes the manager's commands: the answers, the outputs it asked to draw again and the
    /// pointer's shapes.
    fn commands(ui: &mut Ui) -> (Vec<Outcome>, Vec<String>, Vec<CursorIcon>) {
        let (mut answers, mut repaint, mut cursors) = (Vec::new(), Vec::new(), Vec::new());
        for command in ui.take_commands() {
            match command {
                UiCommand::Answer(_, outcome) => answers.push(outcome),
                UiCommand::RepaintOutput(name) => repaint.push(name),
                UiCommand::Cursor(icon) => cursors.push(icon),
                _ => {}
            }
        }
        (answers, repaint, cursors)
    }

    /// Moves the pointer to `location` on `host` (at the origin), as the grab does.
    fn point(ui: &mut Ui, host: &Output, location: (f64, f64)) {
        let area = area(host, (0, 0));
        ui.pointer_motion(location.into(), Some(area));
        ui.pointer_spot(PointerSpot::on(host, area, location.into()));
    }

    fn click(ui: &mut Ui, now: Duration) {
        ui.pointer_button(BTN_LEFT, ButtonState::Pressed, now);
        ui.pointer_button(BTN_LEFT, ButtonState::Released, now);
    }

    #[test]
    fn a_click_off_the_card_picks_the_pixel_under_the_pointer() {
        let host = output("DP-1", (2560, 1440), 1.5, Transform::Normal, (0, 0));
        let mut ui = shown(&host);
        commands(&mut ui);
        // The pointer: a crosshair everywhere, and the crosshair drawn again where it goes.
        point(&mut ui, &host, (100.5, 900.0));
        let (answers, repaint, cursors) = commands(&mut ui);
        assert!(answers.is_empty());
        assert_eq!(repaint, ["DP-1"]);
        assert_eq!(cursors, [CursorIcon::Crosshair]);
        // Right after it appeared a click does nothing.
        click(&mut ui, ms(100));
        assert!(commands(&mut ui).0.is_empty());
        // On the card a click does nothing either; off it, it picks.
        let theme = theme();
        let host_size = output_logical(&host).unwrap().0;
        let card = ColorPicker::new(None).layout(&theme, &WidgetState::default(), host_size);
        let origin = ColorPicker::new(None).card_origin(host_size, card.size);
        let on_card = (f64::from(origin.x) + 20.0, f64::from(origin.y) + 10.0);
        point(&mut ui, &host, on_card);
        click(&mut ui, ms(600));
        assert!(commands(&mut ui).0.is_empty());
        // Pressed on the card and released off it is no click either.
        ui.pointer_button(BTN_LEFT, ButtonState::Pressed, ms(700));
        point(&mut ui, &host, (100.5, 900.0));
        ui.pointer_button(BTN_LEFT, ButtonState::Released, ms(700));
        assert!(commands(&mut ui).0.is_empty());
        click(&mut ui, ms(800));
        let (answers, _, _) = commands(&mut ui);
        assert_eq!(answers, [picked("DP-1", 150, 1350)]);
        assert!(held(&ui), "the picker holds the seat for the portal's capture");
    }

    /// Whether the picker answered and holds the seat.
    fn held(ui: &Ui) -> bool {
        ui.is_modal() && ui.active.as_ref().is_some_and(|active| active.held.is_some())
    }

    /// Whether the manager moved on to the next dialog, or to the end of the session.
    fn moved_on(ui: &mut Ui) -> bool {
        ui.take_commands()
            .iter()
            .any(|command| matches!(command, UiCommand::Next))
    }

    /// A pick is answered at once, but the picker holds the seat until the portal destroys it
    /// (its capture of the pixel is done), drawing nothing and deaf to clicks, keys and Esc, so
    /// that no window reacts to the pointer before the portal looked. A cancellation meanwhile
    /// is no second answer.
    #[test]
    fn a_pick_holds_the_seat_until_the_portal_lets_go() {
        let host = output("DP-1", (1920, 1080), 1.0, Transform::Normal, (0, 0));
        let repeat = RepeatInfo::new(600, 25);
        let key = |keysym: Keysym| UiKey {
            keycode: Keycode::new(36),
            modified: keysym,
            raw_latin: Some(keysym),
            text: None,
            mods: ModifiersState::default(),
        };
        for release in [Cancel::Dismissed, Cancel::Unavailable] {
            let mut ui = shown(&host);
            point(&mut ui, &host, (10.0, 20.0));
            commands(&mut ui);
            click(&mut ui, ms(600));
            let commands_after_pick = ui.take_commands();
            assert!(commands_after_pick
                .iter()
                .any(|command| matches!(command, UiCommand::Answer(_, outcome) if *outcome == picked("DP-1", 10, 20))));
            assert!(
                commands_after_pick
                    .iter()
                    .any(|command| matches!(command, UiCommand::RepaintAll)),
                "the crosshair and the card go"
            );
            assert!(
                !commands_after_pick
                    .iter()
                    .any(|command| matches!(command, UiCommand::Next)),
                "no next dialog yet"
            );
            assert!(held(&ui));

            // Deaf: the crosshair does not follow, clicks and keys pick nothing, Esc cancels
            // nothing.
            point(&mut ui, &host, (300.0, 400.0));
            click(&mut ui, ms(900));
            ui.key(&key(Keysym::Return), ms(900), repeat);
            ui.key(&key(Keysym::Escape), ms(900), repeat);
            let (answers, repaint, _) = commands(&mut ui);
            assert!(answers.is_empty() && repaint.is_empty(), "{answers:?} {repaint:?}");
            assert!(held(&ui));
            ui.tick(ms(600) + HOLD - ms(1));
            assert!(held(&ui) && !moved_on(&mut ui), "within the hold");

            // Cancelled meanwhile (its output went away, all dialogs cancelled): it closes
            // without a second answer.
            let owner = ModalOwner::ColorPicker(ObjectId::null());
            match release {
                Cancel::Dismissed => ui.cancel(owner, Cancel::Dismissed),
                _ => ui.cancel_all(release),
            }
            let closing = ui.take_commands();
            assert!(!closing.iter().any(|command| matches!(command, UiCommand::Answer(..))));
            assert!(closing.iter().any(|command| matches!(command, UiCommand::Next)));
            assert!(ui.active.is_none());
        }

        // The portal destroys the picker once it has the pixel: the seat goes back.
        let mut ui = shown(&host);
        point(&mut ui, &host, (10.0, 20.0));
        click(&mut ui, ms(600));
        commands(&mut ui);
        ui.remove_owner(ModalOwner::ColorPicker(ObjectId::null()));
        assert!(moved_on(&mut ui));
        assert!(ui.active.is_none());

        // A cancellation is no reason to hold anything.
        let mut ui = shown(&host);
        ui.key(&key(Keysym::Escape), ms(10), repeat);
        assert!(moved_on(&mut ui));
        assert!(ui.active.is_none());
    }

    /// A portal that never destroys the picker (slow, or stuck) has the seat back after [`HOLD`]:
    /// the user is never left with a picker that shows nothing and takes nothing.
    #[test]
    fn a_held_pick_gives_the_seat_back_after_the_hold() {
        let host = output("DP-1", (1920, 1080), 1.0, Transform::Normal, (0, 0));
        let mut ui = shown(&host);
        point(&mut ui, &host, (10.0, 20.0));
        click(&mut ui, ms(700));
        commands(&mut ui);
        assert!(held(&ui));
        ui.tick(ms(700) + HOLD - ms(1));
        assert!(held(&ui) && !moved_on(&mut ui));
        ui.tick(ms(700) + HOLD);
        assert!(moved_on(&mut ui), "the next dialog, or the seat back");
        assert!(ui.active.is_none());
        // Its owner going later changes nothing.
        ui.remove_owner(ModalOwner::ColorPicker(ObjectId::null()));
        assert!(!moved_on(&mut ui));
    }

    #[test]
    fn enter_picks_and_esc_cancels() {
        let host = output("DP-1", (1920, 1080), 1.0, Transform::Normal, (0, 0));
        let key = |keysym: Keysym, ctrl: bool| UiKey {
            keycode: Keycode::new(36),
            modified: keysym,
            raw_latin: Some(keysym),
            text: None,
            mods: ModifiersState {
                ctrl,
                ..ModifiersState::default()
            },
        };
        let repeat = RepeatInfo::new(600, 0);
        let mut ui = shown(&host);
        // Without a pointer on an output there is nothing to pick.
        ui.key(&key(Keysym::Return, false), ms(600), repeat);
        assert!(commands(&mut ui).0.is_empty());
        point(&mut ui, &host, (5.0, 6.0));
        ui.key(&key(Keysym::Return, false), ms(100), repeat);
        ui.key(&key(Keysym::Return, true), ms(600), repeat);
        assert!(commands(&mut ui).0.is_empty(), "within the guard, and a chord");
        ui.key(&key(Keysym::space, false), ms(600), repeat);
        assert_eq!(commands(&mut ui).0, [picked("DP-1", 5, 6)]);

        let mut ui = shown(&host);
        ui.key(&key(Keysym::Escape, false), ms(10), repeat);
        let dismissed = Outcome::ColorPicker(ColorOutcome::Cancel(CancelReason::Dismissed));
        assert_eq!(commands(&mut ui).0, std::slice::from_ref(&dismissed));
        // Its window closing is no reason to cancel it; were it cancelled so, it is dismissed.
        let owner = ModalOwner::ColorPicker(ObjectId::null());
        assert_eq!(owner.cancelled(Cancel::ParentClosed), dismissed);
        assert_eq!(
            owner.cancelled(Cancel::Unavailable),
            Outcome::ColorPicker(ColorOutcome::Cancel(CancelReason::Unavailable))
        );
    }

    #[test]
    fn the_crosshair_moves_with_the_pointer_across_outputs() {
        let left = output("DP-1", (1920, 1080), 1.0, Transform::Normal, (0, 0));
        let right = output("DP-2", (1920, 1080), 1.0, Transform::Normal, (1920, 0));
        let mut ui = shown(&left);
        commands(&mut ui);
        ui.pointer_spot(PointerSpot::on(&left, area(&left, (0, 0)), (10.0, 10.0).into()));
        assert_eq!(commands(&mut ui).1, ["DP-1"]);
        // Onto the other output: both are drawn again, once each.
        ui.pointer_spot(PointerSpot::on(&right, area(&right, (1920, 0)), (1930.0, 10.0).into()));
        ui.pointer_spot(PointerSpot::on(&right, area(&right, (1920, 0)), (1930.0, 10.0).into()));
        assert_eq!(commands(&mut ui).1, ["DP-1", "DP-2"]);
        assert_eq!(ui.spot, Some(spot("DP-2", (1930.0, 10.0), (10.0, 10.0), (10, 10))));
        assert!(!ui.active.as_ref().unwrap().entry.dialog.scrim(), "nothing is dimmed");
    }
}
