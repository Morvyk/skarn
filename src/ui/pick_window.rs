//! The window picker: the user clicks a window for a program that asked the IPC's `pick-window`
//! (02 §15.6).
//!
//! It is built like the colour picker ([`super::color_picker`]): a dialog of the modal manager,
//! as modal as the others (the keyboard and the pointer are its alone, it waits behind the
//! dialogs asked for before it, Esc cancels it), that dims nothing because it is about what the
//! screen shows. A small card at the top of the output says what to do and for whom; the pointer
//! is a crosshair everywhere; and the window under the pointer is outlined with a [`RING`] pixel
//! ring in the theme's accent colour around its frame (Skarn's titlebar and border included),
//! on every output the window is on.
//!
//! Which window is under the pointer is Skarn's own pointer targeting, worked out with every
//! motion ([`Dialog::follows_windows`], [`Skarn::pick_window_under`]): a window's surface, its
//! popups and Skarn's decoration of it count as the window; a layer surface above the windows,
//! the desktop and windows that are not listed (X11 menus and tooltips) are no window, so a
//! click there does nothing. A click picks the window outlined; so do Enter and Space. Neither
//! does anything in the first [`GUARD`] after the picker appeared, or appeared anew: a click
//! meant for the window underneath, landing on a picker that appeared in its way, must not pick.
//!
//! The answer is the window's IPC id; the IPC replies with its window object
//! ([`crate::ipc::shot`]). Nothing is captured, so unlike the colour picker it holds nothing
//! after the answer.

use std::{collections::HashMap, time::Duration};

use smithay::{
    input::{keyboard::Keysym, pointer::CursorIcon},
    output::Output,
    utils::{Logical, Point, Rectangle, Scale, Size},
};
use tracing::debug;

use super::{
    color_picker,
    kit::{
        paint::{NoThumbnails, Painter},
        rect, widget_id,
        widgets::{card, label, Ctx},
        Align, Frame, TextStyle, Theme, WidgetId, WidgetState,
    },
    output_logical, strings, Activation, DamagedOutputs, Dialog, PointerSpot, Reaction, UiKey, WindowOutcome,
    WindowUnder,
};
use crate::{
    backend::render_elements::{decoration_frame, SkarnRenderElement},
    color::OutputColorState,
    decor::{Decorations, PointerTarget, Rgba},
    render::VulkanRenderer,
    state::Skarn,
    ui::Outcome,
};

/// How long clicks and keys do nothing after the picker appeared: the colour picker's.
pub const GUARD: Duration = color_picker::GUARD;

/// The width of the ring around the window under the pointer, in logical pixels.
pub const RING: i32 = 2;

/// The ring's four sides.
const RING_ID: WidgetId = widget_id("pick-window-ring");

/// Padding inside the card.
const PAD: i32 = 16;
/// Between the card's heading and its line.
const LINE_GAP: i32 = 4;
/// The card's width, where the output has room for it.
const CARD_WIDTH: i32 = 560;
/// The card keeps this far from the top and the sides of its output.
const SCREEN_MARGIN: i32 = 24;

/// The window picker (see the module documentation).
pub struct PickWindow {
    /// The program asking, as the card names it.
    app: Option<String>,
    /// The ring's colour: the theme's accent (`[decorations] accent`).
    accent: Rgba,
    /// The window under the pointer.
    under: Option<WindowUnder>,
    /// When it appeared, or appeared anew.
    shown_at: Option<Duration>,
    /// The ring moved: every output is drawn again.
    damaged: bool,
    /// Draw the ring, one per output (the ring may cross outputs).
    painters: HashMap<String, Painter>,
}

impl PickWindow {
    /// A window picker asked for by the program named `app`, if it is known, drawing its ring in
    /// `accent`.
    pub fn new(app: Option<String>, accent: Rgba) -> PickWindow {
        PickWindow {
            app,
            accent,
            under: None,
            shown_at: None,
            damaged: false,
            painters: HashMap::new(),
        }
    }

    /// Whether a click or a key picks at `now`: [`GUARD`] has passed since it appeared.
    fn armed(&self, now: Duration) -> bool {
        self.shown_at.is_some_and(|shown| now >= shown + GUARD)
    }

    /// Picks the window outlined, if there is one and a pick counts at `now`.
    fn pick(&self, now: Duration) -> Reaction {
        let Some(window) = &self.under else {
            return Reaction::Ignored;
        };
        if !self.armed(now) {
            debug!(
                window = window.id,
                "a click right after the window picker appeared; ignored"
            );
            return Reaction::Ignored;
        }
        Reaction::Answer(Outcome::PickWindow(WindowOutcome::Picked(window.id.clone())))
    }

    /// The window under the pointer is `window` now.
    fn set_under(&mut self, window: Option<WindowUnder>) {
        if self.under != window {
            self.under = window;
            self.damaged = true;
        }
    }
}

impl Dialog for PickWindow {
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
            strings::PICK_WINDOW_HEADING,
            TextStyle::Strong,
            None,
            Align::Start,
        );
        let line = rect(PAD, PAD + heading + LINE_GAP, text_w, body);
        let text = strings::pick_window_body(self.app.as_deref());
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

    /// Enter and Space pick the window outlined.
    fn key(&mut self, key: &UiKey, _state: &mut WidgetState, now: Duration) -> Reaction {
        let picks = matches!(key.modified, Keysym::Return | Keysym::KP_Enter | Keysym::space);
        if picks && !(key.mods.ctrl || key.mods.alt || key.mods.logo) {
            self.pick(now)
        } else {
            Reaction::Ignored
        }
    }

    /// There are no widgets.
    fn activate(&mut self, _id: WidgetId, _how: Activation, _now: Duration) -> Reaction {
        Reaction::Ignored
    }

    /// Windows move and close while the picker is up: the window under the pointer is worked
    /// out again, and the ring follows it. The ring's colour follows `[decorations]`.
    fn refresh(&mut self, skarn: &mut Skarn) -> bool {
        self.accent = skarn.decorations.config().accent.with_alpha(255);
        let under = skarn.pick_window_under(skarn.pointer.current_location());
        self.set_under(under);
        false
    }

    /// At the top of the output, where it covers little of the windows.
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

    fn follows_windows(&self) -> bool {
        true
    }

    fn window_under(&mut self, window: Option<&WindowUnder>) {
        self.set_under(window.cloned());
    }

    /// A click picks the window outlined; on the desktop or a layer surface it does nothing.
    fn clicked(&mut self, _spot: &PointerSpot, now: Duration) -> Reaction {
        self.pick(now)
    }

    /// The ring, on every output the window is on.
    fn output_elements(
        &mut self,
        output: &Output,
        renderer: &mut VulkanRenderer,
        deco: &mut Decorations,
        scale: Scale<f64>,
        output_color: &OutputColorState,
    ) -> Vec<SkarnRenderElement> {
        let Some(window) = &self.under else {
            return Vec::new();
        };
        let Some((host, _)) = output_logical(output) else {
            return Vec::new();
        };
        let area = Rectangle::new(output.current_location(), host);
        let frame = ring(window.frame, area, self.accent);
        if frame.prims.is_empty() {
            return Vec::new();
        }
        self.painters.entry(output.name()).or_default().elements(
            &frame,
            (0, 0).into(),
            scale,
            renderer,
            deco,
            &NoThumbnails,
            output_color,
        )
    }

    fn take_damage(&mut self) -> DamagedOutputs {
        if std::mem::take(&mut self.damaged) {
            DamagedOutputs::All
        } else {
            DamagedOutputs::None
        }
    }
}

/// The ring around `window` (a frame, global logical) in `colour`, as drawn on the output at
/// `area` (global logical): a frame as large as the output holding the four sides of a [`RING`]
/// pixel band just outside the window, each cut to the output, those off it left out.
pub fn ring(window: Rectangle<i32, Logical>, area: Rectangle<i32, Logical>, colour: Rgba) -> Frame {
    let mut frame = Frame::new(area.size);
    let bounds = frame.bounds();
    let (x, y) = (window.loc.x - area.loc.x, window.loc.y - area.loc.y);
    let (w, h) = (window.size.w, window.size.h);
    let sides = [
        rect(x - RING, y - RING, w + 2 * RING, RING),
        rect(x - RING, y + h, w + 2 * RING, RING),
        rect(x - RING, y, RING, h),
        rect(x + w, y, RING, h),
    ];
    for (part, side) in (0u8..).zip(sides) {
        if let Some(visible) = side.intersection(bounds).filter(|visible| !visible.is_empty()) {
            frame.fill((RING_ID, part), visible, colour, [0.0; 4]);
        }
    }
    frame
}

impl Skarn {
    /// The window under `location` (global logical) for the window picker, by Skarn's own
    /// pointer targeting (as `window-at` finds it): a window's surface, a popup of it and
    /// Skarn's decoration of it are the window; a layer surface, the desktop and a window that is
    /// not listed are none. Its frame is its decoration's, else its geometry.
    pub(crate) fn pick_window_under(&self, location: Point<f64, Logical>) -> Option<WindowUnder> {
        let window = match self.pointer_target(location)? {
            PointerTarget::Decoration(window, _) => window,
            PointerTarget::Surface(surface, _) => self.window_for_surface_tree(&surface)?,
            PointerTarget::Shell(_) => return None,
        };
        let id = self.ipc_window_id(&window)?;
        let geometry = self.space.element_geometry(&window)?;
        let frame = decoration_frame(&self.decorations, &self.space, &window).map_or(geometry, |(frame, _)| frame);
        Some(WindowUnder { id, frame })
    }
}

#[cfg(test)]
mod tests {
    use smithay::{
        backend::input::ButtonState,
        input::keyboard::{Keycode, ModifiersState},
        output::{Mode, PhysicalProperties, Subpixel},
        utils::Transform,
    };

    use super::*;
    use crate::{
        decor::DecorationsConfig,
        ipc::{ConnId, JobId},
        ui::{
            kit::{Prim, Rect},
            Cancel, IpcPick, Modal, ModalOwner, RepeatInfo, Ui, UiCommand, BTN_LEFT,
        },
    };

    fn ms(ms: u64) -> Duration {
        Duration::from_millis(ms)
    }

    fn theme() -> Theme {
        Theme::new(&DecorationsConfig::default(), 1)
    }

    const ACCENT: Rgba = Rgba::rgb(0x5e, 0x81, 0xac);

    fn output(name: &str, size: (i32, i32), location: (i32, i32)) -> Output {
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
        output.change_current_state(Some(mode), Some(Transform::Normal), None, Some(location.into()));
        output
    }

    fn owner() -> ModalOwner {
        ModalOwner::Ipc {
            conn: ConnId(1),
            job: JobId(1),
            pick: IpcPick::Window,
        }
    }

    /// A modal manager showing a window picker on `host` since 0.
    fn shown(host: &Output) -> Ui {
        let mut ui = Ui::default();
        ui.enqueue(Modal::new(PickWindow::new(Some("qs".into()), ACCENT)), owner(), None);
        let entry = ui.next_entry().unwrap();
        ui.begin(None);
        ui.show(entry, host, theme(), Duration::ZERO);
        ui
    }

    fn window(id: &str, frame: (i32, i32, i32, i32)) -> WindowUnder {
        WindowUnder {
            id: id.into(),
            frame: rect(frame.0, frame.1, frame.2, frame.3),
        }
    }

    /// The answers the manager sends, and whether it asked to draw every output again.
    fn commands(ui: &mut Ui) -> (Vec<Outcome>, bool) {
        let (mut answers, mut all) = (Vec::new(), false);
        for command in ui.take_commands() {
            match command {
                UiCommand::Answer(_, outcome) => answers.push(outcome),
                UiCommand::RepaintAll => all = true,
                _ => {}
            }
        }
        (answers, all)
    }

    fn point(ui: &mut Ui, host: &Output, location: (f64, f64)) {
        let area = Rectangle::new((0, 0).into(), output_logical(host).unwrap().0);
        ui.pointer_motion(location.into(), Some(area));
        ui.pointer_spot(PointerSpot::on(host, area, location.into()));
    }

    fn click(ui: &mut Ui, now: Duration) {
        ui.pointer_button(BTN_LEFT, ButtonState::Pressed, now);
        ui.pointer_button(BTN_LEFT, ButtonState::Released, now);
    }

    fn picked(id: &str) -> Outcome {
        Outcome::PickWindow(WindowOutcome::Picked(id.into()))
    }

    #[test]
    fn the_ring_surrounds_the_frame_and_is_cut_to_the_output() {
        let area = rect(0, 0, 800, 600);
        let frame = ring(rect(100, 50, 300, 200), area, ACCENT);
        let sides: Vec<Rect> = frame
            .prims
            .iter()
            .map(|prim| match prim {
                Prim::Fill { rect, color, .. } => {
                    assert_eq!(*color, ACCENT);
                    *rect
                }
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(
            sides,
            [
                rect(98, 48, 304, 2),
                rect(98, 250, 304, 2),
                rect(98, 50, 2, 200),
                rect(400, 50, 2, 200),
            ]
        );
        // Nothing of the ring is inside the window.
        assert!(sides.iter().all(|side| !side.overlaps(rect(100, 50, 300, 200))));
        // A window across two outputs: each draws its part, in its own coordinates.
        let right = ring(rect(700, 50, 300, 200), rect(800, 0, 800, 600), ACCENT);
        let parts: Vec<Rect> = right.prims.iter().map(Prim::rect).collect();
        assert_eq!(
            parts,
            [rect(0, 48, 202, 2), rect(0, 250, 202, 2), rect(200, 50, 2, 200)]
        );
        // A window on another output altogether draws nothing here.
        assert!(ring(rect(2000, 50, 300, 200), area, ACCENT).prims.is_empty());
    }

    #[test]
    fn the_card_says_what_to_do_at_the_top_of_the_output() {
        let theme = theme();
        for host in [(1920, 1080), (1280, 720), (400, 300)] {
            let host = Size::from(host);
            let picker = PickWindow::new(Some("qs".into()), ACCENT);
            let frame = picker.layout(&theme, &WidgetState::default(), host);
            let texts: Vec<&str> = frame
                .prims
                .iter()
                .filter_map(|prim| match prim {
                    Prim::Text { text, .. } => Some(text.as_str()),
                    _ => None,
                })
                .collect();
            let body = strings::pick_window_body(Some("qs"));
            assert_eq!(texts, [strings::PICK_WINDOW_HEADING, body.as_str()]);
            for prim in &frame.prims {
                assert!(frame.bounds().contains_rect(prim.rect()), "{prim:?} leaves the card");
            }
            assert!(frame.hits.is_empty() && frame.stops.is_empty(), "no widgets");
            let origin = picker.card_origin(host, frame.size);
            assert!(origin.x >= 0 && origin.x + frame.size.w <= host.w);
            assert!(origin.y <= SCREEN_MARGIN, "at the top");
        }
    }

    #[test]
    fn a_click_on_a_window_picks_it_and_elsewhere_does_nothing() {
        let host = output("DP-1", (1920, 1080), (0, 0));
        let mut ui = shown(&host);
        commands(&mut ui);
        assert!(ui.follows_windows());
        // The pointer over the desktop: no ring, and a click does nothing.
        point(&mut ui, &host, (1500.0, 900.0));
        ui.window_under(None);
        click(&mut ui, ms(600));
        assert_eq!(commands(&mut ui), (Vec::new(), false));
        // Over a window: the ring shows (every output is drawn again), the pointer a crosshair.
        point(&mut ui, &host, (200.0, 300.0));
        ui.window_under(Some(window("abc", (100, 200, 400, 300))));
        let (answers, all) = commands(&mut ui);
        assert!(answers.is_empty() && all);
        // The same window again changes nothing.
        ui.window_under(Some(window("abc", (100, 200, 400, 300))));
        assert_eq!(commands(&mut ui), (Vec::new(), false));
        // Right after it appeared a click does nothing; later it picks.
        click(&mut ui, ms(100));
        assert!(commands(&mut ui).0.is_empty());
        click(&mut ui, ms(600));
        assert_eq!(commands(&mut ui).0, [picked("abc")]);
        assert!(ui.active.is_none(), "no hold: nothing is captured");
    }

    #[test]
    fn enter_picks_and_esc_cancels() {
        let host = output("DP-1", (1920, 1080), (0, 0));
        let key = |keysym: Keysym| UiKey {
            keycode: Keycode::new(36),
            modified: keysym,
            raw_latin: Some(keysym),
            text: None,
            mods: ModifiersState::default(),
        };
        let repeat = RepeatInfo::new(600, 0);
        let mut ui = shown(&host);
        ui.key(&key(Keysym::Return), ms(600), repeat);
        assert!(commands(&mut ui).0.is_empty(), "no window under the pointer");
        ui.window_under(Some(window("def", (0, 0, 10, 10))));
        ui.key(&key(Keysym::space), ms(600), repeat);
        assert_eq!(commands(&mut ui).0, [picked("def")]);

        let mut ui = shown(&host);
        ui.key(&key(Keysym::Escape), ms(10), repeat);
        let cancelled = Outcome::PickWindow(WindowOutcome::Cancel(Cancel::Dismissed));
        assert_eq!(commands(&mut ui).0, std::slice::from_ref(&cancelled));
        assert_eq!(owner().cancelled(Cancel::Dismissed), cancelled);
        // The connection closing removes it without an answer.
        let mut ui = shown(&host);
        ui.remove_owner(owner());
        assert!(commands(&mut ui).0.is_empty());
        assert!(ui.active.is_none());
    }

    #[test]
    fn only_the_window_picker_follows_windows() {
        let host = output("DP-1", (1920, 1080), (0, 0));
        let mut ui = Ui::default();
        assert!(!ui.follows_windows());
        let colour = ModalOwner::Ipc {
            conn: ConnId(1),
            job: JobId(2),
            pick: IpcPick::Color,
        };
        ui.enqueue(Modal::new(color_picker::ColorPicker::new(None)), colour, None);
        let entry = ui.next_entry().unwrap();
        ui.begin(None);
        ui.show(entry, &host, theme(), Duration::ZERO);
        assert!(!ui.follows_windows());
        commands(&mut ui);
        // Telling it anyway changes nothing.
        ui.window_under(Some(window("abc", (0, 0, 10, 10))));
        assert!(!commands(&mut ui).1);
    }
}
