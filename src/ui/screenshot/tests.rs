//! The screenshot editor through its model and through the modal manager (03 §16.1
//! `ui::screenshot`), with made-up outputs and windows and no compositor.

use skarn_ipc::ErrorCode;
use smithay::{
    input::keyboard::Keycode,
    output::{Mode, PhysicalProperties, Subpixel},
};

use super::*;
use crate::{
    decor::DecorationsConfig,
    screenshot::cancel_error,
    ui::{Modal, ModalOwner, Ui, UiCommand},
};

fn ms(ms: u64) -> Duration {
    Duration::from_millis(ms)
}

fn theme() -> Theme {
    Theme::new(&DecorationsConfig::default(), 1)
}

/// The user's DP-1 (2560×1440 logical at 1.5) and, right of it, a 1920×1080 monitor at 1.0.
fn infos() -> Vec<OutputInfo> {
    vec![
        OutputInfo {
            name: "DP-1".into(),
            area: Rectangle::new((0, 0).into(), (2560, 1440).into()),
            scale: 1.5,
            transform: Transform::Normal,
            mode: (3840, 2160).into(),
        },
        OutputInfo {
            name: "HDMI-A-1".into(),
            area: Rectangle::new((2560, 0).into(), (1920, 1080).into()),
            scale: 1.0,
            transform: Transform::Normal,
            mode: (1920, 1080).into(),
        },
    ]
}

/// The outputs of [`infos`] as the compositor has them.
fn outputs() -> Vec<Output> {
    infos()
        .into_iter()
        .map(|info| {
            let properties = PhysicalProperties {
                size: (0, 0).into(),
                subpixel: Subpixel::Unknown,
                make: String::new(),
                model: String::new(),
                serial_number: String::new(),
            };
            let output = Output::new(info.name.clone(), properties);
            let mode = Mode {
                size: info.mode,
                refresh: 60_000,
            };
            output.change_current_state(
                Some(mode),
                Some(info.transform),
                Some(smithay::output::Scale::Fractional(info.scale)),
                Some(info.area.loc),
            );
            output
        })
        .collect()
}

/// A window in front (with a 30 px titlebar) and one behind it, on DP-1.
fn windows() -> Vec<FrozenWindow> {
    let rect = |x, y, w, h| Rectangle::new((x, y).into(), (w, h).into());
    vec![
        FrozenWindow {
            identifier: Some("front".into()),
            frame: rect(200, 170, 400, 330),
            client: rect(200, 200, 400, 300),
        },
        FrozenWindow {
            identifier: Some("back".into()),
            frame: rect(100, 70, 1000, 730),
            client: rect(100, 100, 1000, 700),
        },
    ]
}

fn config() -> UiConfig {
    UiConfig::new(&ScreenshotConfig::default(), "")
}

fn editor(start: InteractiveStart, requester: Option<&str>) -> ScreenshotUi {
    let prepared = Prepared {
        outputs: infos(),
        views: Vec::new(),
        windows: windows(),
        focused_output: Some("HDMI-A-1".into()),
        focused_window: Some(0),
        max_side: 16384,
        clipboard: false,
    };
    ScreenshotUi::with_views(ScreenshotId(1), start, requester.map(str::to_owned), config(), prepared)
}

fn spot(x: f64, y: f64) -> PointerSpot {
    let outputs = outputs();
    let output = if x < 2560.0 { &outputs[0] } else { &outputs[1] };
    let area = infos()
        .into_iter()
        .find(|info| info.name == output.name())
        .unwrap()
        .area;
    PointerSpot::on(output, area, (x, y).into()).unwrap_or(PointerSpot {
        output: output.name(),
        location: (x, y).into(),
        pixel: (0, 0).into(),
        global: (x, y).into(),
    })
}

fn no_mods() -> ModifiersState {
    ModifiersState::default()
}

/// Moves the pointer to (`x`, `y`) (global).
fn point(ui: &mut ScreenshotUi, x: f64, y: f64) {
    ui.pointer_moved(Some(&spot(x, y)));
}

fn press(ui: &mut ScreenshotUi, button: u32, x: f64, y: f64, now: Duration) -> Reaction {
    point(ui, x, y);
    ui.pointer_button(button, ButtonState::Pressed, Some(&spot(x, y)), &no_mods(), now)
}

fn release(ui: &mut ScreenshotUi, button: u32, x: f64, y: f64, now: Duration) -> Reaction {
    point(ui, x, y);
    ui.pointer_button(button, ButtonState::Released, Some(&spot(x, y)), &no_mods(), now)
}

/// A drag with the left button from `from` to `to`, through the middle.
fn drag(ui: &mut ScreenshotUi, from: (f64, f64), to: (f64, f64), now: Duration) -> Reaction {
    press(ui, BTN_LEFT, from.0, from.1, now);
    point(ui, (from.0 + to.0) / 2.0, (from.1 + to.1) / 2.0);
    release(ui, BTN_LEFT, to.0, to.1, now)
}

fn click(ui: &mut ScreenshotUi, x: f64, y: f64, now: Duration) -> Reaction {
    press(ui, BTN_LEFT, x, y, now);
    release(ui, BTN_LEFT, x, y, now)
}

fn key(keysym: Keysym, ctrl: bool, shift: bool) -> UiKey {
    UiKey {
        keycode: Keycode::new(36),
        modified: keysym,
        raw_latin: Some(keysym),
        mods: ModifiersState {
            ctrl,
            shift,
            ..ModifiersState::default()
        },
        text: None,
    }
}

fn typed(c: char) -> UiKey {
    let keysym = Keysym::from_char(c);
    UiKey {
        keycode: Keycode::new(30),
        modified: keysym,
        raw_latin: Some(keysym),
        mods: ModifiersState::default(),
        text: Some(c),
    }
}

fn answer(reaction: Reaction) -> Option<ScreenshotOutcome> {
    match reaction {
        Reaction::Answer(Outcome::Screenshot(outcome)) => Some(outcome),
        _ => None,
    }
}

fn finished(reaction: Reaction) -> Option<(FinishAction, Region, Vec<Annotation>)> {
    match answer(reaction)? {
        ScreenshotOutcome::Finish {
            action,
            selection,
            annotations,
        } => Some((action, selection, annotations)),
        ScreenshotOutcome::Cancel(_) => None,
    }
}

fn r(x: f64, y: f64, w: f64, h: f64) -> Region {
    Rectangle::new((x, y).into(), (w, h).into())
}

fn on_pixels(selection: Region, scale: f64) -> bool {
    [
        selection.loc.x,
        selection.loc.y,
        selection.loc.x + selection.size.w,
        selection.loc.y + selection.size.h,
    ]
    .iter()
    .all(|edge| ((edge * scale) - (edge * scale).round()).abs() < 1e-6)
}

#[test]
fn a_drag_gives_a_snapped_selection() {
    let mut ui = editor(InteractiveStart::Region, None);
    assert_eq!(ui.selection(), None);
    assert!(matches!(ui.take_damage(), DamagedOutputs::All));
    // A press and a little motion is no selection yet.
    press(&mut ui, BTN_LEFT, 100.3, 100.3, ms(0));
    point(&mut ui, 101.0, 101.0);
    assert_eq!(ui.selection(), None);
    let reaction = release(&mut ui, BTN_LEFT, 901.2, 701.9, ms(10));
    assert!(matches!(reaction, Reaction::Changed));
    let selection = ui.selection().expect("a selection");
    assert!(on_pixels(selection, 1.5), "{selection:?}");
    assert!((selection.loc.x - 100.3).abs() < 1.0 && (selection.size.w - 800.9).abs() < 1.0);
    assert_eq!(ui.phase, Phase::Selected);
    // Drawn again where it is: DP-1.
    ui.take_damage();
    // Dragged backwards, it is the same rectangle.
    let mut backwards = editor(InteractiveStart::Region, None);
    drag(&mut backwards, (901.2, 701.9), (100.3, 100.3), ms(0));
    assert_eq!(backwards.selection(), Some(selection));
}

#[test]
fn a_click_selects_the_output_or_with_window_snap_the_window() {
    let mut ui = editor(InteractiveStart::Region, None);
    click(&mut ui, 3000.0, 500.0, ms(0));
    assert_eq!(ui.selection(), Some(r(2560.0, 0.0, 1920.0, 1080.0)));
    // W: window snap. The highlight follows the pointer; a click selects the frame.
    let mut ui = editor(InteractiveStart::Region, None);
    ui.key(&key(Keysym::w, false, false), &mut WidgetState::default(), ms(0));
    assert!(ui.window_snap);
    point(&mut ui, 300.0, 180.0);
    assert_eq!(ui.highlight, Some(0), "the front window's titlebar");
    point(&mut ui, 700.0, 180.0);
    assert_eq!(ui.highlight, Some(1));
    click(&mut ui, 300.0, 180.0, ms(0));
    assert_eq!(ui.selection(), Some(r(200.0, 170.0, 400.0, 330.0)));
    // With `window_snap = "client"`, the client area.
    let config = ScreenshotConfig {
        window_snap: WindowSnap::Client,
        ..ScreenshotConfig::default()
    };
    let mut ui = ScreenshotUi::with_views(
        ScreenshotId(1),
        InteractiveStart::Window,
        None,
        UiConfig::new(&config, ""),
        Prepared {
            outputs: infos(),
            windows: windows(),
            focused_window: Some(0),
            max_side: 16384,
            ..Prepared::default()
        },
    );
    assert_eq!(ui.selection(), Some(r(200.0, 200.0, 400.0, 300.0)), "preselected");
    click(&mut ui, 300.0, 180.0, ms(0));
    assert_eq!(
        ui.selection(),
        Some(r(100.0, 100.0, 1000.0, 700.0)),
        "the window behind"
    );
}

#[test]
fn the_start_preselects() {
    assert_eq!(
        editor(InteractiveStart::Output, None).selection(),
        Some(r(2560.0, 0.0, 1920.0, 1080.0))
    );
    assert_eq!(
        editor(InteractiveStart::AllOutputs, None).selection(),
        Some(r(0.0, 0.0, 4480.0, 1440.0))
    );
    let window = editor(InteractiveStart::Window, None);
    assert!(window.window_snap);
    assert_eq!(window.selection(), Some(r(200.0, 170.0, 400.0, 330.0)));
    assert_eq!(editor(InteractiveStart::Region, None).phase, Phase::Idle);
}

#[test]
fn handles_resize_and_moving_clamps() {
    let mut ui = editor(InteractiveStart::Region, None);
    drag(&mut ui, (100.0, 100.0), (500.0, 400.0), ms(0));
    let start = ui.selection().unwrap();
    // The bottom-right handle.
    let corner = (start.loc.x + start.size.w, start.loc.y + start.size.h);
    press(&mut ui, BTN_LEFT, corner.0, corner.1, ms(100));
    assert!(matches!(ui.phase, Phase::Resizing { .. }));
    assert_eq!(
        ui.cursor_at(Some(&spot(corner.0, corner.1))),
        Some(CursorIcon::SeResize)
    );
    release(&mut ui, BTN_LEFT, corner.0 + 100.0, corner.1 + 50.0, ms(200));
    let resized = ui.selection().unwrap();
    assert_eq!(resized.loc, start.loc);
    assert!((resized.size.w - (start.size.w + 100.0)).abs() < 1.0);
    assert!(on_pixels(resized, 1.5));
    // Moving it far left and up: it stops at the outputs' edge, the same size.
    press(&mut ui, BTN_LEFT, 300.0, 300.0, ms(300));
    assert_eq!(ui.cursor_at(Some(&spot(300.0, 300.0))), Some(CursorIcon::Move));
    release(&mut ui, BTN_LEFT, -900.0, -900.0, ms(400));
    let moved = ui.selection().unwrap();
    assert_eq!(moved.loc, (0.0, 0.0).into());
    assert!((moved.size.w - resized.size.w).abs() < 1e-9 && (moved.size.h - resized.size.h).abs() < 1e-9);
    // Arrows: one export pixel; Shift the far edges; Alt ten.
    let mut state = WidgetState::default();
    ui.key(&key(Keysym::Right, false, false), &mut state, ms(500));
    assert!((ui.selection().unwrap().loc.x - 1.0 / 1.5).abs() < 1e-9);
    ui.key(&key(Keysym::Down, false, true), &mut state, ms(500));
    assert!((ui.selection().unwrap().size.h - (moved.size.h + 1.0 / 1.5)).abs() < 1e-9);
}

#[test]
fn escape_in_each_phase() {
    let cancelled = |reaction: Reaction| matches!(answer(reaction), Some(ScreenshotOutcome::Cancel(Cancel::Dismissed)));
    let mut state = WidgetState::default();
    let esc = key(Keysym::Escape, false, false);
    // Idle: cancelled.
    let mut ui = editor(InteractiveStart::Region, None);
    assert!(cancelled(ui.key(&esc, &mut state, ms(0))));
    // Moving: the drag is undone.
    let mut ui = editor(InteractiveStart::Region, None);
    drag(&mut ui, (100.0, 100.0), (500.0, 400.0), ms(0));
    let before = ui.selection();
    press(&mut ui, BTN_LEFT, 300.0, 300.0, ms(100));
    point(&mut ui, 600.0, 600.0);
    assert_ne!(ui.selection(), before);
    assert!(matches!(ui.key(&esc, &mut state, ms(100)), Reaction::Changed));
    assert_eq!(ui.selection(), before);
    assert_eq!(ui.phase, Phase::Selected);
    // Drawing: the shape is dropped.
    ui.key(&key(Keysym::r, false, false), &mut state, ms(200));
    press(&mut ui, BTN_LEFT, 150.0, 150.0, ms(200));
    point(&mut ui, 250.0, 250.0);
    assert!(ui.drawing.is_some());
    assert!(matches!(ui.key(&esc, &mut state, ms(200)), Reaction::Changed));
    assert!(ui.drawing.is_none() && ui.annotations().is_empty());
    // Editing text: committed.
    ui.key(&key(Keysym::t, false, false), &mut state, ms(300));
    press(&mut ui, BTN_LEFT, 150.0, 150.0, ms(300));
    assert_eq!(ui.phase, Phase::EditingText);
    ui.key(&typed('å'), &mut state, ms(300));
    assert!(matches!(ui.key(&esc, &mut state, ms(300)), Reaction::Changed));
    assert_eq!(ui.annotations().len(), 1);
    // Selected: cancelled.
    assert!(cancelled(ui.key(&esc, &mut state, ms(400))));
}

#[test]
fn enter_is_done_unless_a_toolbar_button_has_the_focus_ring() {
    let mut ui = editor(InteractiveStart::Output, None);
    let enter = key(Keysym::Return, false, false);
    let mut focused = WidgetState {
        focused: Some(toolbar::SAVE),
        focus_visible: true,
        ..WidgetState::default()
    };
    assert!(matches!(ui.key(&enter, &mut focused, ms(0)), Reaction::Ignored));
    let (action, selection, _) = finished(ui.key(&enter, &mut WidgetState::default(), ms(0))).unwrap();
    assert_eq!(action, FinishAction::Done);
    assert_eq!(selection, r(2560.0, 0.0, 1920.0, 1080.0));
    // Nothing selected: nothing to confirm.
    let mut idle = editor(InteractiveStart::Region, None);
    assert!(matches!(
        idle.key(&enter, &mut WidgetState::default(), ms(0)),
        Reaction::Ignored
    ));
}

#[test]
fn ctrl_c_s_t_give_their_outcomes_and_ocr_has_no_annotations() {
    for (letter, action) in [
        (Keysym::c, FinishAction::Copy),
        (Keysym::s, FinishAction::Save),
        (Keysym::t, FinishAction::Ocr),
    ] {
        let mut ui = editor(InteractiveStart::Output, None);
        let mut state = WidgetState::default();
        ui.key(&key(Keysym::p, false, false), &mut state, ms(0));
        drag(&mut ui, (2700.0, 100.0), (2800.0, 200.0), ms(0));
        assert_eq!(ui.annotations().len(), 1);
        let (got, _, annotations) = finished(ui.key(&key(letter, true, false), &mut state, ms(10))).unwrap();
        assert_eq!(got, action);
        assert_eq!(
            annotations.len(),
            usize::from(action != FinishAction::Ocr),
            "{action:?}"
        );
    }
}

#[test]
fn a_program_s_editor_waits_for_its_guard() {
    let mut ui = editor(InteractiveStart::Output, Some("skarn"));
    let mut state = WidgetState::default();
    ui.shown(&mut state, ms(1000));
    let enter = key(Keysym::Return, false, false);
    assert!(matches!(ui.key(&enter, &mut state, ms(1100)), Reaction::Ignored));
    // A double click right away does nothing either; cancelling always works.
    click(&mut ui, 3000.0, 500.0, ms(1200));
    assert!(finished(click(&mut ui, 3000.0, 500.0, ms(1300))).is_none());
    assert!(finished(ui.key(&enter, &mut state, ms(1000) + GUARD)).is_some());
    // The toolbar names the program.
    let frame = ui.layout(&theme(), &WidgetState::default(), (1920, 1080).into());
    assert!(frame.prims.iter().any(|prim| matches!(
        prim,
        crate::ui::kit::Prim::Text { text, .. } if text == "Screenshot for skarn"
    )));
    // A bind's editor has no guard.
    let mut bind = editor(InteractiveStart::Output, None);
    bind.shown(&mut WidgetState::default(), ms(1000));
    assert!(finished(bind.key(&enter, &mut WidgetState::default(), ms(1001))).is_some());
}

#[test]
fn a_double_click_inside_is_done() {
    let mut ui = editor(InteractiveStart::Region, None);
    drag(&mut ui, (100.0, 100.0), (500.0, 400.0), ms(0));
    assert!(finished(click(&mut ui, 300.0, 300.0, ms(1000))).is_none());
    let (action, ..) = finished(click(&mut ui, 300.5, 300.0, ms(1200))).expect("a double click");
    assert_eq!(action, FinishAction::Done);
    // Too slow: two clicks.
    let mut ui = editor(InteractiveStart::Region, None);
    drag(&mut ui, (100.0, 100.0), (500.0, 400.0), ms(0));
    click(&mut ui, 300.0, 300.0, ms(1000));
    assert!(finished(click(&mut ui, 300.0, 300.0, ms(1000) + DOUBLE_CLICK)).is_none());
}

#[test]
fn shapes_undo_and_redo() {
    let mut ui = editor(InteractiveStart::Output, None);
    let mut state = WidgetState::default();
    for (tool, from, to) in [
        (Keysym::_2, (2700.0, 100.0), (2800.0, 150.0)),
        (Keysym::_3, (2700.0, 300.0), (2900.0, 300.0)),
        (Keysym::_4, (2700.0, 400.0), (2800.0, 500.0)),
        (Keysym::_6, (3000.0, 400.0), (3100.0, 500.0)),
    ] {
        ui.key(&key(tool, false, false), &mut state, ms(0));
        drag(&mut ui, from, to, ms(0));
    }
    // A shape shorter than 2 px is not kept; the right button drops one.
    drag(&mut ui, (3000.0, 900.0), (3001.0, 900.0), ms(0));
    press(&mut ui, BTN_LEFT, 3000.0, 800.0, ms(0));
    point(&mut ui, 3100.0, 850.0);
    press(&mut ui, BTN_RIGHT, 3100.0, 850.0, ms(0));
    release(&mut ui, BTN_LEFT, 3100.0, 850.0, ms(0));
    let shapes: Vec<&Shape> = ui.annotations().iter().map(|a| &a.shape).collect();
    assert_eq!(shapes.len(), 4);
    assert!(matches!(shapes[0], Shape::Pen(points) if points.len() >= 2));
    assert!(matches!(shapes[1], Shape::Arrow { .. }));
    assert_eq!(*shapes[2], Shape::Rectangle(r(2700.0, 400.0, 100.0, 100.0)));
    assert!(matches!(shapes[3], Shape::Ellipse(_)));
    // Each in the current colour and width.
    assert!(ui
        .annotations()
        .iter()
        .all(|a| a.color == config().colors[0] && a.width == 4.0));
    // Undo twice, redo once.
    ui.key(&key(Keysym::z, true, false), &mut state, ms(0));
    ui.key(&key(Keysym::z, true, false), &mut state, ms(0));
    assert_eq!(ui.annotations().len(), 2);
    ui.key(&key(Keysym::z, true, true), &mut state, ms(0));
    assert_eq!(ui.annotations().len(), 3);
    ui.key(&key(Keysym::y, true, false), &mut state, ms(0));
    assert_eq!(ui.annotations().len(), 4);
    // Undo and redo touched the layer of the output they are on.
    let layer = ui.outputs[1].layer.as_ref().expect("HDMI-A-1 has a layer");
    assert!(layer.is_dirty());
    assert!(ui.outputs[0].layer.is_none(), "nothing was drawn on DP-1");
    // Shift keeps a rectangle square.
    ui.key(&key(Keysym::_4, false, false), &mut state, ms(0));
    ui.pointer_button(
        BTN_LEFT,
        ButtonState::Pressed,
        Some(&spot(2600.0, 600.0)),
        &no_mods(),
        ms(0),
    );
    ui.mods.shift = true;
    point(&mut ui, 2700.0, 650.0);
    let shift = ModifiersState {
        shift: true,
        ..ModifiersState::default()
    };
    ui.pointer_button(
        BTN_LEFT,
        ButtonState::Released,
        Some(&spot(2700.0, 650.0)),
        &shift,
        ms(0),
    );
    assert_eq!(
        ui.annotations().last().unwrap().shape,
        Shape::Rectangle(r(2600.0, 600.0, 100.0, 100.0))
    );
}

#[test]
fn a_text_box_is_committed_and_edited_again() {
    let mut ui = editor(InteractiveStart::Output, None);
    let mut state = WidgetState::default();
    ui.key(&key(Keysym::_5, false, false), &mut state, ms(0));
    click(&mut ui, 2700.0, 100.0, ms(0));
    assert_eq!(ui.phase, Phase::EditingText);
    for c in "åäö test".chars() {
        ui.key(&typed(c), &mut state, ms(0));
    }
    // Enter is a new line; the tool keys type.
    ui.key(&key(Keysym::Return, false, false), &mut state, ms(0));
    ui.key(&typed('1'), &mut state, ms(0));
    assert!(ui.annotations().is_empty(), "not committed yet");
    // A press outside the box commits it and starts another.
    press(&mut ui, BTN_LEFT, 3500.0, 800.0, ms(0));
    release(&mut ui, BTN_LEFT, 3500.0, 800.0, ms(0));
    assert_eq!(ui.annotations().len(), 1);
    let Shape::Text { text, at, size } = &ui.annotations()[0].shape else {
        panic!("not text");
    };
    assert_eq!(text, "åäö test\n1");
    assert_eq!(*at, (2700.0, 100.0).into());
    assert_eq!(*size, 24.0);
    // Ctrl+Enter commits the empty box: nothing is added.
    ui.key(&key(Keysym::Return, true, false), &mut state, ms(0));
    assert_eq!(ui.annotations().len(), 1);
    // A click on it edits it again; a colour change applies to it and is one Change.
    click(&mut ui, 2705.0, 105.0, ms(0));
    assert_eq!(ui.text.as_ref().and_then(|text| text.index), Some(0));
    ui.activate(toolbar::color_id(4), Activation::Click { double: false }, ms(0));
    ui.key(&key(Keysym::Escape, false, false), &mut state, ms(0));
    assert_eq!(ui.annotations().len(), 1);
    assert_eq!(ui.annotations()[0].color, config().colors[4]);
    ui.key(&key(Keysym::z, true, false), &mut state, ms(0));
    assert_eq!(ui.annotations()[0].color, config().colors[0], "the change undone");
}

#[test]
fn the_wheel_and_brackets_step_the_width_and_colour() {
    let mut ui = editor(InteractiveStart::Output, None);
    let mut state = WidgetState::default();
    assert_eq!(ui.width, 1);
    // The selection tool ignores the wheel.
    assert!(matches!(ui.pointer_axis(-45.0, None, &no_mods()), Reaction::Ignored));
    ui.key(&key(Keysym::p, false, false), &mut state, ms(0));
    assert!(matches!(ui.pointer_axis(-45.0, None, &no_mods()), Reaction::Changed));
    assert_eq!(ui.width, 2);
    ui.pointer_axis(-45.0, None, &no_mods());
    assert_eq!(ui.width, 2, "kept within the widths");
    let shift = ModifiersState {
        shift: true,
        ..ModifiersState::default()
    };
    ui.pointer_axis(-22.5, None, &shift);
    ui.pointer_axis(-22.5, None, &shift);
    assert_eq!(ui.color, 1, "two half notches are a step");
    ui.key(&key(Keysym::bracketleft, false, false), &mut state, ms(0));
    assert_eq!(ui.width, 1);
}

/// A modal manager showing `dialog` on `host` since 0; nobody gets its answer.
fn shown(dialog: ScreenshotUi, host: &Output) -> Ui {
    let mut ui = Ui::default();
    ui.enqueue(Modal::new(dialog), ModalOwner::Screenshot(ScreenshotId(1)), None);
    let entry = ui.next_entry().unwrap();
    ui.begin(None);
    ui.show(entry, host, theme(), Duration::ZERO);
    ui
}

/// The manager's answers and the outputs it asked to move the card to.
fn commands(ui: &mut Ui) -> (Vec<Outcome>, Vec<String>, bool) {
    let (mut answers, mut hosts, mut all) = (Vec::new(), Vec::new(), false);
    for command in ui.take_commands() {
        match command {
            UiCommand::Answer(_, outcome) => answers.push(outcome),
            UiCommand::Host(name) => hosts.push(name),
            UiCommand::RepaintAll => all = true,
            _ => {}
        }
    }
    (answers, hosts, all)
}

fn manager_point(ui: &mut Ui, outputs: &[Output], x: f64, y: f64) {
    let infos = infos();
    let host = &infos[0];
    ui.pointer_motion((x, y).into(), Some(host.area));
    let spot = outputs
        .iter()
        .zip(&infos)
        .find_map(|(output, info)| PointerSpot::on(output, info.area, (x, y).into()));
    ui.pointer_spot(spot);
}

#[test]
fn the_manager_hands_the_pointer_over_and_moves_the_card() {
    let outputs = outputs();
    let mut ui = shown(editor(InteractiveStart::Region, None), &outputs[0]);
    let (_, _, all) = commands(&mut ui);
    assert!(all, "every output is drawn when it shows");
    // A drag off the card (there is none yet) selects on HDMI-A-1: the card goes there.
    manager_point(&mut ui, &outputs, 2700.0, 100.0);
    ui.pointer_button(BTN_LEFT, ButtonState::Pressed, ms(0));
    manager_point(&mut ui, &outputs, 2900.0, 300.0);
    ui.pointer_button(BTN_LEFT, ButtonState::Released, ms(10));
    let (answers, hosts, _) = commands(&mut ui);
    assert!(answers.is_empty());
    assert_eq!(hosts, ["HDMI-A-1"]);
    ui.rehost(&outputs[1]);
    // Moved back onto DP-1: back there.
    manager_point(&mut ui, &outputs, 2800.0, 200.0);
    ui.pointer_button(BTN_LEFT, ButtonState::Pressed, ms(100));
    manager_point(&mut ui, &outputs, 600.0, 200.0);
    ui.pointer_button(BTN_LEFT, ButtonState::Released, ms(110));
    let (_, hosts, _) = commands(&mut ui);
    assert_eq!(hosts, ["DP-1"]);
    // Enter answers through the manager.
    ui.key(
        &key(Keysym::Return, false, false),
        ms(200),
        crate::ui::RepeatInfo::new(600, 25),
    );
    let (answers, ..) = commands(&mut ui);
    assert!(matches!(
        answers.as_slice(),
        [Outcome::Screenshot(ScreenshotOutcome::Finish {
            action: FinishAction::Done,
            ..
        })]
    ));
}

#[test]
fn the_toolbar_goes_below_above_or_inside() {
    let theme = theme();
    let host = Size::from((2560, 1440));
    for (selection, place) in [
        (r(100.0, 100.0, 400.0, 300.0), "below"),
        (r(100.0, 1200.0, 400.0, 230.0), "above"),
        (r(0.0, 0.0, 2560.0, 1440.0), "inside"),
    ] {
        let mut ui = editor(InteractiveStart::Region, None);
        ui.selection = Some(selection);
        ui.phase = Phase::Selected;
        let card = ui.layout(&theme, &WidgetState::default(), host);
        assert!(card.size.w > 0);
        let origin = ui.card_origin(host, card.size);
        let (top, bottom) = (origin.y as f64, (origin.y + card.size.h) as f64);
        let (sel_top, sel_bottom) = (selection.loc.y, selection.loc.y + selection.size.h);
        match place {
            "below" => assert!(top >= sel_bottom, "{origin:?}"),
            "above" => assert!(bottom <= sel_top, "{origin:?}"),
            _ => assert!(top >= sel_top && bottom <= sel_bottom, "{origin:?}"),
        }
    }
    // No selection, or a drag under way: no toolbar.
    let mut ui = editor(InteractiveStart::Region, None);
    assert_eq!(ui.layout(&theme, &WidgetState::default(), host).size, Size::default());
    press(&mut ui, BTN_LEFT, 10.0, 10.0, ms(0));
    point(&mut ui, 300.0, 300.0);
    assert_eq!(ui.layout(&theme, &WidgetState::default(), host).size, Size::default());
}

#[test]
fn outputs_changing_cancel_as_outputs_changed() {
    // The manager cancels the editor as unavailable (its output went away, all dialogs
    // cancelled), which the screenshot tool answers as `outputs-changed`.
    let outputs = outputs();
    let mut ui = shown(editor(InteractiveStart::Region, None), &outputs[0]);
    commands(&mut ui);
    ui.cancel_all(Cancel::Unavailable);
    let (answers, ..) = commands(&mut ui);
    let [Outcome::Screenshot(ScreenshotOutcome::Cancel(reason))] = answers.as_slice() else {
        panic!("{answers:?}");
    };
    assert_eq!(cancel_error(*reason).code, ErrorCode::OutputsChanged);
    assert_eq!(cancel_error(Cancel::Dismissed).code, ErrorCode::Cancelled);
    // What the tick compares: an output moved or rescaled is a change.
    let now = infos();
    assert!(same_outputs(&now, infos().iter()));
    let mut moved = infos();
    moved[1].area.loc.x += 10;
    assert!(!same_outputs(&moved, infos().iter()));
    let mut rescaled = infos();
    rescaled[0].scale = 2.0;
    assert!(!same_outputs(&rescaled, infos().iter()));
    assert!(!same_outputs(&now[..1], infos().iter()));
}
