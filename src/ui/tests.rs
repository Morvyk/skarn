//! The modal manager's tests: the queue, a dialog's life from shown to answered, keyboard and
//! pointer input, key repeat and the tick on a made-up clock, where dialogs go and where the
//! keyboard focus goes afterwards.
//!
//! They drive the [`Ui`] without a seat: [`Harness::apply`] does with the manager's commands
//! what `Skarn::ui_apply` does, minus the seat and the protocol (answers are collected).

use std::{
    cell::{Cell, RefCell},
    os::unix::net::UnixStream,
    rc::Rc,
    sync::Arc,
};

use smithay::{
    output::{Mode, PhysicalProperties, Subpixel},
    reexports::wayland_server::{
        protocol::wl_callback::WlCallback, Client, DataInit, Dispatch, Display, DisplayHandle, Resource,
    },
    utils::Transform,
};

use super::*;
use crate::{
    client::ClientState,
    decor::DecorationsConfig,
    input::seat_tests::Harness as SkarnHarness,
    ui::kit::{
        rect, widget_id,
        widgets::{button, card, ButtonKind, Ctx},
    },
};

const ZERO: Duration = Duration::ZERO;

fn ms(ms: u64) -> Duration {
    Duration::from_millis(ms)
}

fn theme() -> Theme {
    Theme::new(&DecorationsConfig::default(), 1)
}

/// An output of `size` pixels at `scale`, turned by `transform`.
fn output(name: &str, size: (i32, i32), scale: f64, transform: Transform) -> Output {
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
        Some((0, 0).into()),
    );
    output
}

/// Protocol objects to own dialogs: `wl_callback`s of a client of a display that lives as long
/// as the test.
struct Objects {
    display: Display<Objects>,
    client: Client,
    _peer: UnixStream,
}

impl Dispatch<WlCallback, ()> for Objects {
    fn request(
        _state: &mut Self,
        _client: &Client,
        _resource: &WlCallback,
        _request: <WlCallback as Resource>::Request,
        _data: &(),
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
    }
}

impl Objects {
    fn new() -> Objects {
        let display = Display::<Objects>::new().unwrap();
        let (server, peer) = UnixStream::pair().unwrap();
        let client = display
            .handle()
            .insert_client(server, Arc::new(ClientState::default()))
            .unwrap();
        Objects {
            display,
            client,
            _peer: peer,
        }
    }

    /// A new owner, told from every other.
    fn owner(&self) -> ModalOwner {
        let object = self
            .client
            .create_resource::<WlCallback, (), Objects>(&self.display.handle(), 1, ())
            .unwrap();
        ModalOwner::Picker(object.id())
    }
}

/// What the test dialogs did, in order.
type Log = Rc<RefCell<Vec<String>>>;

const COUNT: WidgetId = widget_id("button/count");
const OK: WidgetId = widget_id("button/ok");

/// How long OK is disabled after the dialog appeared.
const GUARD: Duration = Duration::from_millis(500);

/// A 400 x 200 dialog with two buttons: Count (the first focus), and OK, which is enabled
/// [`GUARD`] after the dialog appeared and shares the output named like the dialog.
struct TestDialog {
    name: &'static str,
    log: Log,
    /// How often it was laid out.
    layouts: Rc<Cell<usize>>,
    shown: Option<Duration>,
    armed: bool,
}

impl Dialog for TestDialog {
    fn layout(&self, theme: &Theme, state: &WidgetState, _host: Size<i32, Logical>) -> Frame {
        self.layouts.set(self.layouts.get() + 1);
        let ctx = Ctx { theme, state };
        let mut frame = Frame::new((400, 200).into());
        let bounds = frame.bounds();
        card(&mut frame, &ctx, bounds);
        button(
            &mut frame,
            &ctx,
            COUNT,
            rect(24, 24, 120, 36),
            "Count",
            ButtonKind::Secondary,
            true,
        );
        button(
            &mut frame,
            &ctx,
            OK,
            rect(280, 140, 96, 36),
            "OK",
            ButtonKind::Primary,
            self.armed,
        );
        frame
    }

    fn shown(&mut self, state: &mut WidgetState, now: Duration) {
        self.shown = Some(now);
        state.focused = Some(COUNT);
        self.log.borrow_mut().push(format!("{} shown", self.name));
    }

    fn activate(&mut self, id: WidgetId, how: Activation, _now: Duration) -> Reaction {
        let what = if id == OK { "ok" } else { "count" };
        self.log.borrow_mut().push(format!("{} {what} {how:?}", self.name));
        if id == OK {
            Reaction::Answer(share(self.name))
        } else {
            Reaction::Changed
        }
    }

    fn tick(&mut self, now: Duration) -> bool {
        let due = self.shown.is_some_and(|shown| now >= shown + GUARD);
        let changed = due && !self.armed;
        self.armed |= due;
        changed
    }
}

/// What OK answers in the dialog named `name`.
fn share(name: &str) -> Outcome {
    Outcome::Picker(PickerOutcome::Share {
        sources: vec![(SourceKey::Output(name.into()), None)],
        cursor_visible: true,
        remember: false,
    })
}

fn cancelled(reason: CancelReason) -> Outcome {
    Outcome::Picker(PickerOutcome::Cancel(reason))
}

/// Everything commands asked for that is not about the dialogs themselves.
#[derive(Debug, Default)]
struct Asked {
    cursors: Vec<CursorIcon>,
    repeats: Vec<(u64, Duration)>,
    repaint_host: usize,
    repaint_all: usize,
    regrabs: usize,
    /// Dialogs that closed and gave back what they hold.
    closed: usize,
    /// The outputs drawn again for what a dialog draws besides its card, when the test allows
    /// it (`None`: the test dialogs draw nothing there, and asking is a bug).
    outputs: Option<Vec<String>>,
    /// The outputs the visible dialog asked to move its card to.
    hosts: Vec<String>,
    /// What a dialog that stayed asked of the compositor.
    requests: Vec<Request>,
}

/// A modal manager on a 1920 x 1080 output at the origin of the global space.
struct Harness {
    ui: Ui,
    host: Output,
    /// More outputs, with their areas in the global space (`host` is at the origin).
    outputs: Vec<(Output, Rectangle<i32, Logical>)>,
    objects: Objects,
    names: Vec<(ModalOwner, &'static str)>,
    log: Log,
    layouts: Rc<Cell<usize>>,
    answers: Vec<(ModalOwner, Outcome)>,
    asked: Asked,
}

impl Harness {
    fn new() -> Harness {
        Harness {
            ui: Ui::default(),
            host: output("TEST-1", (1920, 1080), 1.0, Transform::Normal),
            outputs: Vec::new(),
            objects: Objects::new(),
            names: Vec::new(),
            log: Log::default(),
            layouts: Rc::default(),
            answers: Vec::new(),
            asked: Asked::default(),
        }
    }

    /// Asks for the dialog `name` at `now`, as `Skarn::ui_open` does.
    fn open(&mut self, name: &'static str, now: Duration) -> ModalOwner {
        let dialog = TestDialog {
            name,
            log: self.log.clone(),
            layouts: self.layouts.clone(),
            shown: None,
            armed: false,
        };
        self.open_dialog(name, dialog, now)
    }

    /// Asks for `dialog`, named `name`, at `now`, as `Skarn::ui_open` does.
    fn open_dialog(&mut self, name: &'static str, dialog: impl Dialog + 'static, now: Duration) -> ModalOwner {
        let owner = self.objects.owner();
        self.names.push((owner.clone(), name));
        if self.ui.enqueue(Modal::new(dialog), owner.clone(), None) && !self.ui.is_modal() {
            self.show_next(now);
        }
        self.apply(now);
        owner
    }

    /// What `Skarn::ui_show_next` does.
    fn show_next(&mut self, now: Duration) {
        match self.ui.next_entry() {
            Some(entry) => {
                if !self.ui.is_modal() {
                    self.ui.begin(None);
                }
                self.ui.show(entry, &self.host, theme(), now);
            }
            None if self.ui.is_modal() => {
                self.ui.end();
            }
            None => {}
        }
    }

    /// What `Skarn::ui_apply` does.
    fn apply(&mut self, now: Duration) {
        loop {
            let commands = self.ui.take_commands();
            if commands.is_empty() {
                return;
            }
            for command in commands {
                match command {
                    UiCommand::Answer(owner, outcome) => self.answers.push((owner, outcome)),
                    UiCommand::Closed(_) => self.asked.closed += 1,
                    UiCommand::Next => self.show_next(now),
                    UiCommand::RepaintHost => self.asked.repaint_host += 1,
                    // The test dialogs draw nothing besides their cards, unless the test says.
                    UiCommand::RepaintOutput(name) => match &mut self.asked.outputs {
                        Some(outputs) => outputs.push(name),
                        None => panic!("{name} drawn again for a card"),
                    },
                    UiCommand::RepaintAll => self.asked.repaint_all += 1,
                    // What `Skarn::ui_rehost` does, with the outputs the harness has.
                    UiCommand::Host(name) => {
                        let found = self.areas().into_iter().find(|(output, _)| output.name() == name);
                        if let Some((output, _)) = found {
                            self.ui.rehost(&output);
                        }
                        self.asked.hosts.push(name);
                    }
                    UiCommand::Cursor(icon) => self.asked.cursors.push(icon),
                    UiCommand::Repeat { serial, after } => self.asked.repeats.push((serial, after)),
                    UiCommand::Regrab => self.asked.regrabs += 1,
                    UiCommand::Request(request) => self.asked.requests.push(request),
                }
            }
        }
    }

    /// The name of the visible dialog.
    fn visible(&self) -> Option<&'static str> {
        let owner = &self.ui.active.as_ref()?.entry.owner;
        self.names.iter().find(|(o, _)| o == owner).map(|(_, name)| *name)
    }

    fn take_answers(&mut self) -> Vec<(ModalOwner, Outcome)> {
        std::mem::take(&mut self.answers)
    }

    fn take_log(&mut self) -> Vec<String> {
        std::mem::take(&mut self.log.borrow_mut())
    }

    fn state(&self) -> &WidgetState {
        self.ui.widget_state().expect("a dialog is visible")
    }

    /// Presses the key `keysym` (key code `code`) with `mods` at `now`.
    fn key_with(&mut self, code: u32, keysym: Keysym, mods: ModifiersState, now: Duration, repeat: RepeatInfo) {
        let key = UiKey {
            keycode: Keycode::new(code),
            modified: keysym,
            raw_latin: Some(keysym),
            text: None,
            mods,
        };
        self.ui.key(&key, now, repeat);
        self.apply(now);
    }

    fn key(&mut self, keysym: Keysym, now: Duration) {
        self.key_with(9, keysym, ModifiersState::default(), now, RepeatInfo::new(600, 0));
    }

    /// Moves the pointer to `point` on the card (400 x 200, centred at (760, 440)).
    fn point(&mut self, point: (f64, f64)) {
        let location = Point::from((760.0 + point.0, 440.0 + point.1));
        self.ui
            .pointer_motion(location, Some(Rectangle::from_size((1920, 1080).into())));
        self.apply(ZERO);
    }

    /// Every output with its area in the global space, the host first.
    fn areas(&self) -> Vec<(Output, Rectangle<i32, Logical>)> {
        let host = (self.host.clone(), Rectangle::from_size((1920, 1080).into()));
        std::iter::once(host).chain(self.outputs.iter().cloned()).collect()
    }

    /// Moves the pointer to `location` in the global space, as the dialogs' pointer grab does:
    /// the card and the dialog both learn where it is.
    fn pointer_to(&mut self, location: (f64, f64)) {
        let location = Point::from(location);
        let areas = self.areas();
        let host = self.ui.host();
        let host_area = areas.iter().find(|(output, _)| Some(output) == host.as_ref());
        self.ui.pointer_motion(location, host_area.map(|(_, area)| *area));
        let spot = areas
            .iter()
            .find_map(|(output, area)| PointerSpot::on(output, *area, location));
        self.ui.pointer_spot(spot);
        self.apply(ZERO);
    }

    /// Presses and releases the left button at `now`.
    fn click(&mut self, now: Duration) {
        self.ui.pointer_button(BTN_LEFT, ButtonState::Pressed, now);
        self.ui.pointer_button(BTN_LEFT, ButtonState::Released, now);
        self.apply(now);
    }
}

/// The middle of Count and of OK on the card.
const ON_COUNT: (f64, f64) = (84.0, 42.0);
const ON_OK: (f64, f64) = (328.0, 158.0);

#[test]
fn dialogs_wait_their_turn_and_the_ninth_is_refused() {
    let mut h = Harness::new();
    assert!(!h.ui.is_modal());
    let names = ["a", "b", "c", "d", "e", "f", "g", "h"];
    let owners: Vec<_> = names.iter().map(|name| h.open(name, ZERO)).collect();
    assert!(h.ui.is_modal());
    assert_eq!(h.visible(), Some("a"));
    assert_eq!(h.ui.queue.len(), MAX_MODALS - 1);
    assert_eq!(h.take_log(), ["a shown"], "one dialog at a time");
    let listed: Vec<_> = h.ui.modals().map(|(owner, _)| owner.clone()).collect();
    assert_eq!(listed, owners, "the visible one first, then the queue in order");

    // The ninth is answered at once, and the others do not notice.
    let ninth = h.open("i", ZERO);
    assert_eq!(h.take_answers(), [(ninth, cancelled(CancelReason::Unavailable))]);
    assert_eq!(h.visible(), Some("a"));

    // Esc dismisses the visible one; the next appears, in the order they came.
    for (owner, name) in owners.iter().zip(names) {
        assert_eq!(h.visible(), Some(name));
        h.key(Keysym::Escape, ZERO);
        assert_eq!(h.take_answers(), [(owner.clone(), cancelled(CancelReason::Dismissed))]);
    }
    assert_eq!(h.visible(), None);
    assert!(!h.ui.is_modal(), "the session ends with the last dialog");
    assert!(h.ui.end().target(|_| true).is_none() && h.ui.modals().next().is_none());

    // A new session starts with the next dialog.
    h.take_log();
    h.open("j", ZERO);
    assert!(h.ui.is_modal());
    assert_eq!(h.take_log(), ["j shown"]);
}

#[test]
fn a_dialog_goes_when_its_owner_does() {
    let mut h = Harness::new();
    let a = h.open("a", ZERO);
    let b = h.open("b", ZERO);
    let c = h.open("c", ZERO);
    let d = h.open("d", ZERO);

    // The owner of a waiting dialog is gone: it leaves the queue, unanswered.
    h.ui.remove_owner(b.clone());
    h.apply(ZERO);
    assert_eq!(h.visible(), Some("a"));
    assert_eq!(h.ui.queue.len(), 2);
    // The owner of the visible one is gone: the next is shown, nobody is answered.
    h.ui.remove_owner(a.clone());
    h.apply(ZERO);
    assert_eq!(h.visible(), Some("c"));
    assert!(h.take_answers().is_empty());
    assert_eq!(h.asked.closed, 1, "a closed, b never showed");
    // An owner that has nothing (any more) changes nothing.
    h.ui.remove_owner(a);
    h.apply(ZERO);
    assert_eq!(h.visible(), Some("c"));

    // Cancelling answers: a waiting one leaves the queue, the visible one closes.
    h.ui.cancel(d.clone(), Cancel::ParentClosed);
    h.apply(ZERO);
    assert_eq!(h.take_answers(), [(d, cancelled(CancelReason::ParentClosed))]);
    assert_eq!(h.visible(), Some("c"));
    h.ui.cancel(c.clone(), Cancel::ParentClosed);
    h.apply(ZERO);
    assert_eq!(h.take_answers(), [(c, cancelled(CancelReason::ParentClosed))]);
    assert!(!h.ui.is_modal());

    // With no output left, everything is cancelled at once.
    let e = h.open("e", ZERO);
    let f = h.open("f", ZERO);
    h.ui.cancel_all(Cancel::Unavailable);
    h.apply(ZERO);
    let unavailable = cancelled(CancelReason::Unavailable);
    assert_eq!(h.take_answers(), [(e, unavailable.clone()), (f, unavailable)]);
    assert!(!h.ui.is_modal());
    assert_eq!(h.take_log(), ["a shown", "c shown", "e shown"], "f was never shown");
    assert_eq!(
        h.asked.closed, 3,
        "every dialog that showed gave back what it holds, once"
    );
}

#[test]
fn pickers_go_with_the_window_they_were_asked_from() {
    let objects = Objects::new();
    let (a, b, c) = (objects.owner(), objects.owner(), objects.owner());
    let ModalOwner::Picker(object) = objects.owner() else {
        unreachable!("owners are pickers")
    };
    let shortcuts = ModalOwner::Shortcuts(object);
    // Windows stand in as names.
    let (one, two) = ("one", "two");
    let modals = [(&a, Some(&one)), (&b, None), (&c, Some(&two)), (&shortcuts, Some(&two))];
    let orphaned = |gone: &dyn Fn(&&str) -> bool| orphaned_pickers(modals.into_iter(), gone);
    assert_eq!(orphaned(&|window| *window == "two"), std::slice::from_ref(&c));
    assert!(orphaned(&|_| false).is_empty());
    assert_eq!(
        orphaned(&|_| true),
        [a, c],
        "a picker asked from no window stays whatever closes, and a shortcuts dialog's window only \
         chose its output"
    );
}

#[test]
fn keys_navigate_activate_and_dismiss() {
    let mut h = Harness::new();
    let a = h.open("a", ZERO);
    assert_eq!(h.state().focused, Some(COUNT), "the dialog chose the first focus");
    assert!(!h.state().focus_visible);

    // OK is disabled at first: Tab has nowhere else to go (but the focus ring shows).
    h.key(Keysym::Tab, ms(100));
    assert_eq!(h.state().focused, Some(COUNT));
    assert!(h.state().focus_visible);
    h.ui.tick(GUARD);
    h.key(Keysym::Tab, ms(600));
    assert_eq!(h.state().focused, Some(OK));
    let shift = ModifiersState {
        shift: true,
        ..Default::default()
    };
    h.key_with(23, Keysym::Tab, shift, ms(700), RepeatInfo::new(600, 0));
    assert_eq!(h.state().focused, Some(COUNT), "Shift+Tab");
    h.key(Keysym::ISO_Left_Tab, ms(700));
    assert_eq!(h.state().focused, Some(OK), "Shift+Tab as most layouts spell it");
    h.key(Keysym::Up, ms(700));
    assert_eq!(h.state().focused, Some(COUNT), "the arrows move spatially");

    // Enter and Space activate the focused widget; a chord is not navigation.
    h.key(Keysym::Return, ms(800));
    h.key(Keysym::space, ms(800));
    let ctrl = ModifiersState {
        ctrl: true,
        ..Default::default()
    };
    h.key_with(23, Keysym::Tab, ctrl, ms(800), RepeatInfo::new(600, 0));
    h.key_with(36, Keysym::Return, ctrl, ms(800), RepeatInfo::new(600, 0));
    assert_eq!(h.state().focused, Some(COUNT));
    assert_eq!(h.take_log(), ["a shown", "a count Enter", "a count Space"]);
    assert!(h.answers.is_empty());

    // Enter on OK answers.
    h.key(Keysym::End, ms(900));
    h.key(Keysym::KP_Enter, ms(900));
    assert_eq!(h.take_answers(), [(a, share("a"))]);
    assert!(!h.ui.is_modal());
}

#[test]
fn the_pointer_hovers_and_clicks() {
    let mut h = Harness::new();
    let a = h.open("a", ZERO);
    h.asked = Asked::default();

    // Over Count: hovered, the hand.
    h.point(ON_COUNT);
    assert_eq!(h.state().hover, Some(COUNT));
    assert_eq!(h.asked.cursors, [CursorIcon::Pointer]);
    assert_eq!(h.asked.repaint_host, 1);
    // Along it: nothing changes; once the frame shows the hover, nothing is laid out again.
    h.point((90.0, 40.0));
    let layouts = h.layouts.get();
    h.point((92.0, 41.0));
    assert_eq!((h.asked.cursors.len(), h.asked.repaint_host), (1, 1));
    assert_eq!(h.layouts.get(), layouts);
    // Next to the card, and on another output: the arrow.
    h.point((-10.0, 42.0));
    assert_eq!(h.state().hover, None);
    assert_eq!(h.asked.cursors, [CursorIcon::Pointer, CursorIcon::Default]);
    h.ui.pointer_motion((3000.0, 10.0).into(), Some(Rectangle::from_size((1920, 1080).into())));
    h.ui.pointer_motion((10.0, 10.0).into(), None);
    h.apply(ZERO);
    assert_eq!(h.state().hover, None);

    // Clicks; the second within 400 ms is a double click, a third starts over.
    h.point(ON_COUNT);
    h.click(ms(1000));
    h.click(ms(1300));
    h.click(ms(1500));
    h.click(ms(2000));
    assert_eq!(
        h.take_log()[1..],
        [
            "a count Click { double: false }",
            "a count Click { double: true }",
            "a count Click { double: false }",
            "a count Click { double: false }",
        ]
    );
    // Pressed on Count, released elsewhere: no click. Other buttons do nothing, and neither
    // does the left one next to the card or on OK while OK is disabled.
    h.ui.pointer_button(BTN_LEFT, ButtonState::Pressed, ms(3000));
    h.point((200.0, 100.0));
    h.ui.pointer_button(BTN_LEFT, ButtonState::Released, ms(3000));
    h.point(ON_COUNT);
    h.ui.pointer_button(0x111, ButtonState::Pressed, ms(3100));
    h.ui.pointer_button(0x111, ButtonState::Released, ms(3100));
    h.point((-50.0, -50.0));
    h.click(ms(3200));
    h.point(ON_OK);
    h.click(ms(3300));
    // No scroll view under the pointer: the wheel does nothing.
    h.ui.pointer_axis(45.0);
    h.apply(ms(3300));
    assert!(h.take_log().is_empty());
    assert_eq!(h.state().pressed, None);

    // Once OK is enabled, clicking it answers.
    h.ui.tick(ms(3300));
    h.apply(ms(3300));
    h.point(ON_OK);
    h.click(ms(3400));
    assert_eq!(h.take_answers(), [(a, share("a"))]);
    assert!(!h.ui.is_modal());
}

#[test]
fn navigation_keys_repeat_at_the_keyboard_rate() {
    let repeat = RepeatInfo::new(600, 25);
    assert_eq!(repeat.delay, ms(600));
    assert_eq!(repeat.interval, Some(ms(40)));
    assert_eq!(RepeatInfo::new(600, 0).interval, None, "rate 0: no repeat");
    assert_eq!(RepeatInfo::new(-5, 25).delay, ZERO);

    let mut h = Harness::new();
    h.open("a", ZERO);
    h.ui.tick(GUARD);
    let tab = |h: &mut Harness, code: u32, now: Duration| {
        h.key_with(code, Keysym::Tab, ModifiersState::default(), now, repeat);
        h.asked.repeats.last().copied().expect("a repeat was armed")
    };

    // Held from 1 s: the first repeat 600 ms later, then every 40 ms.
    let (serial, after) = tab(&mut h, 23, ms(1000));
    assert_eq!(after, ms(600));
    assert_eq!(h.state().focused, Some(OK));
    assert_eq!(h.ui.repeat(serial, ms(1599)), Some(ms(1)), "early: not yet");
    assert_eq!(h.state().focused, Some(OK));
    assert_eq!(h.ui.repeat(serial, ms(1600)), Some(ms(40)));
    assert_eq!(h.state().focused, Some(COUNT));
    assert_eq!(h.ui.repeat(serial, ms(1640)), Some(ms(40)));
    assert_eq!(h.state().focused, Some(OK));
    // Another key coming up does not end it; its own does.
    h.ui.key_released(Keycode::new(50));
    assert_eq!(h.ui.repeat(serial, ms(1680)), Some(ms(40)));
    assert_eq!(h.state().focused, Some(COUNT));
    h.ui.key_released(Keycode::new(23));
    assert_eq!(h.ui.repeat(serial, ms(1720)), None);
    assert_eq!(h.state().focused, Some(COUNT));

    // A second key ends the repeat of the first, whether it repeats itself or not.
    let (first, _) = tab(&mut h, 23, ms(2000));
    let (second, _) = tab(&mut h, 24, ms(2100));
    assert_ne!(first, second);
    assert_eq!(h.ui.repeat(first, ms(2700)), None);
    assert!(h.ui.repeat(second, ms(2700)).is_some());
    h.key(Keysym::a, ms(2710));
    assert_eq!(h.ui.repeat(second, ms(2800)), None);
    // Only navigation keys repeat, and only when the keyboard repeats.
    let armed = h.asked.repeats.len();
    h.key_with(36, Keysym::Return, ModifiersState::default(), ms(3000), repeat);
    h.key_with(
        23,
        Keysym::Tab,
        ModifiersState::default(),
        ms(3000),
        RepeatInfo::new(600, 0),
    );
    assert_eq!(h.asked.repeats.len(), armed);
    // The dialog closing ends it too.
    let (serial, _) = tab(&mut h, 23, ms(4000));
    h.key(Keysym::Escape, ms(4100));
    assert_eq!(h.ui.repeat(serial, ms(4600)), None);
}

#[test]
fn the_tick_lets_dialogs_act_on_time() {
    let mut h = Harness::new();
    h.open("a", ms(1000));
    let is_stop = |h: &mut Harness, id| {
        let theme = theme();
        let active = h.ui.active.as_mut().unwrap();
        assert!(active.ensure_layout(&theme));
        active.layout.as_ref().unwrap().frame.stop_of(id).is_some()
    };
    assert!(!is_stop(&mut h, OK));
    h.asked = Asked::default();
    h.ui.tick(ms(1400));
    h.apply(ms(1400));
    assert_eq!(h.asked.repaint_host, 0, "nothing changed yet");
    let layouts = h.layouts.get();
    h.ui.tick(ms(1500));
    h.apply(ms(1500));
    assert_eq!(h.asked.repaint_host, 1);
    assert!(is_stop(&mut h, OK), "OK is enabled 500 ms after the dialog appeared");
    assert_eq!(h.layouts.get(), layouts + 1, "laid out again for the change");
    h.ui.tick(ms(1750));
    h.apply(ms(1750));
    assert_eq!(h.asked.repaint_host, 1, "and only once");
    assert!(is_stop(&mut h, OK));
    assert_eq!(h.layouts.get(), layouts + 1);
}

#[test]
fn a_dialog_is_laid_out_again_only_when_something_changed() {
    let mut h = Harness::new();
    h.open("a", ZERO);
    h.key(Keysym::Tab, ZERO);
    h.point(ON_COUNT);
    h.point((80.0, 40.0));
    let layouts = h.layouts.get();
    // The same hover, the same focus: the cached frame.
    h.point((82.0, 41.0));
    h.key(Keysym::Left, ZERO);
    assert_eq!(h.layouts.get(), layouts);
    // A new state, a new frame, when it is next needed.
    h.point((-10.0, -10.0));
    assert_eq!(h.layouts.get(), layouts);
    h.point((-12.0, -12.0));
    assert_eq!(h.layouts.get(), layouts + 1);
    // A config reload restyles it.
    let active = h.ui.active.as_mut().unwrap();
    let reloaded = Theme::new(&DecorationsConfig::default(), 2);
    assert!(active.ensure_layout(&reloaded));
    assert_eq!(h.layouts.get(), layouts + 2);
    // So does another output.
    let other = output("TEST-2", (1280, 720), 2.0, Transform::Normal);
    h.ui.move_to(&other, ZERO);
    h.apply(ZERO);
    assert_eq!(h.ui.host().as_ref(), Some(&other));
    assert!(h.ui.active.as_mut().unwrap().ensure_layout(&reloaded));
    assert_eq!(h.layouts.get(), layouts + 3);
    assert_eq!(h.asked.repaint_all, 2, "shown, then moved");
}

#[test]
fn the_seat_is_taken_back_only_while_dialogs_are_up() {
    let mut h = Harness::new();
    h.ui.grab_ended();
    h.ui.focus_requested(None);
    h.apply(ZERO);
    assert_eq!(h.asked.regrabs, 0, "no session: a grab that ends is ours");
    h.open("a", ZERO);
    h.ui.grab_ended();
    h.apply(ZERO);
    assert_eq!(h.asked.regrabs, 1);
    h.key(Keysym::Escape, ZERO);
    h.ui.grab_ended();
    h.apply(ZERO);
    assert_eq!(h.asked.regrabs, 1);
}

#[test]
fn a_dialog_shows_the_widget_it_gives_the_focus_first() {
    use picker::{tile_id, AppInfo, OutputEntry, PickerSpec, ScreencastPicker, WindowEntry};
    use skarn_protocols::portal::v1::server::skarn_screencast_picker_v1::SourceType;

    // A picker whose portal preselected the last of more windows than the output shows: its
    // tile has the focus, and the list is scrolled to it.
    let objects = Objects::new();
    let windows = (0..30)
        .map(|index| WindowEntry {
            identifier: format!("w{index}"),
            title: format!("Window {index}"),
            app: "Foot".into(),
            icon: Default::default(),
            size: (1280, 800).into(),
        })
        .collect();
    let monitor = OutputEntry {
        name: "DP-1".into(),
        label: "Monitor".into(),
        detail: String::new(),
        size: (1920, 1080).into(),
    };
    let last = SourceKey::Toplevel("w29".into());
    let spec = PickerSpec {
        types: SourceType::all(),
        multiple: true,
        preselect: vec![last.clone()],
        ..PickerSpec::default()
    };
    let mut picker = ScreencastPicker::new(spec, AppInfo::default());
    picker.update(vec![monitor], windows);
    let mut ui = Ui::default();
    assert!(ui.enqueue(Modal::new(picker), objects.owner(), None));
    let entry = ui.next_entry().unwrap();
    ui.begin(None);
    let host = output("TEST-1", (1920, 1080), 1.0, Transform::Normal);
    ui.show(entry, &host, theme(), ZERO);

    let state = ui.widget_state().unwrap().clone();
    assert_eq!(state.focused, Some(tile_id(&last)));
    let active = ui.active.as_mut().unwrap();
    assert!(active.ensure_layout(&theme()));
    let frame = &active.layout.as_ref().unwrap().frame;
    let list = &frame.scrolls[0];
    assert!(list.offset > 0 && list.offset == list.max_offset(), "{list:?}");
    let tile = frame.stop_of(tile_id(&last)).unwrap().rect;
    assert!(list.viewport.contains_rect(tile), "{tile:?} out of {list:?}");
}

/// A focus target that can die.
#[derive(Clone, Debug, PartialEq)]
struct Target(&'static str, Rc<Cell<bool>>);

impl Target {
    fn new(name: &'static str) -> Target {
        Target(name, Rc::new(Cell::new(true)))
    }

    fn kill(&self) {
        self.1.set(false);
    }
}

impl IsAlive for Target {
    fn alive(&self) -> bool {
        self.1.get()
    }
}

#[test]
fn focus_goes_back_where_it_was_or_was_asked_to_go() {
    let (a, b, c) = (Target::new("a"), Target::new("b"), Target::new("c"));
    // Nothing asked for: back where it was.
    let restore = FocusRestore::new(Some(a.clone()));
    assert_eq!(restore.target(everywhere), Some(a.clone()));
    // The last request wins.
    let mut restore = FocusRestore::new(Some(a.clone()));
    restore.request(Some(b.clone()));
    restore.request(Some(c.clone()));
    assert_eq!(restore.target(everywhere), Some(c.clone()));
    // A request that died falls back to where it was; asking for nothing too.
    c.kill();
    assert_eq!(restore.target(everywhere), Some(a.clone()));
    restore.request(Some(b.clone()));
    restore.request(None);
    assert_eq!(restore.target(everywhere), Some(a.clone()));
    // Nothing alive: the topmost window gets it (None).
    a.kill();
    assert_eq!(restore.target(everywhere), None);
    let mut restore = FocusRestore::new(None);
    assert_eq!(restore.target(everywhere), None);
    restore.request(Some(b.clone()));
    assert_eq!(restore.target(everywhere), Some(b));
    assert_eq!(FocusRestore::<Target>::default().target(everywhere), None);
}

/// Every target is shown.
fn everywhere(_: &Target) -> bool {
    true
}

#[test]
fn focus_does_not_go_back_to_a_window_hidden_meanwhile() {
    let (a, b) = (Target::new("a"), Target::new("b"));
    let minimized = RefCell::new(Vec::<&str>::new());
    let shown = |target: &Target| !minimized.borrow().contains(&target.0);
    // The window the focus was taken from was minimized while the dialogs were up (a game
    // that hides itself when it loses the keyboard): alive, but not where the focus goes.
    let mut restore = FocusRestore::new(Some(a.clone()));
    minimized.borrow_mut().push("a");
    assert_eq!(restore.target(shown), None, "the topmost window gets it");
    // A window asked for that is hidden in turn falls back to the one before, if shown.
    restore.request(Some(b.clone()));
    assert_eq!(restore.target(shown), Some(b.clone()));
    minimized.borrow_mut().push("b");
    assert_eq!(restore.target(shown), None);
    minimized.borrow_mut().retain(|name| *name != "a");
    assert_eq!(restore.target(shown), Some(a));
}

#[test]
fn dialogs_go_on_the_output_of_their_window() {
    let outputs = [
        Rectangle::new((0, 0).into(), (1920, 1080).into()),
        Rectangle::new((1920, 0).into(), (2560, 1440).into()),
    ];
    let window = |x, y, w, h| Some(Rectangle::new((x, y).into(), (w, h).into()));
    let nowhere: Point<f64, Logical> = (-100.0, -100.0).into();
    // The parent window, 120 px on the first output and 680 on the second.
    assert_eq!(
        choose_host(&outputs, window(1800, 100, 800, 600), None, nowhere),
        Some(1)
    );
    // It wins over the focused window and the pointer.
    let pointer: Point<f64, Logical> = (100.0, 100.0).into();
    assert_eq!(
        choose_host(&outputs, window(2000, 0, 100, 100), window(0, 0, 100, 100), pointer),
        Some(1)
    );
    // A parent on no output (off every output): the focused window's output.
    assert_eq!(
        choose_host(&outputs, window(-900, 0, 800, 600), window(2000, 0, 100, 100), pointer),
        Some(1)
    );
    // Neither: under the pointer; the pointer nowhere: the first.
    assert_eq!(choose_host(&outputs, None, None, (2500.0, 50.0).into()), Some(1));
    assert_eq!(choose_host(&outputs, None, None, nowhere), Some(0));
    // A window shown equally on both: the first.
    assert_eq!(choose_host(&outputs, window(1820, 0, 200, 100), None, nowhere), Some(0));
    assert_eq!(choose_host(&[], window(0, 0, 10, 10), None, pointer), None);
}

#[test]
fn keys_cards_and_outputs() {
    let key = |keysym: Keysym, shift: bool| {
        nav_key(&UiKey {
            keycode: Keycode::new(9),
            modified: keysym,
            raw_latin: None,
            text: None,
            mods: ModifiersState {
                shift,
                ..Default::default()
            },
        })
    };
    assert_eq!(key(Keysym::Tab, false), Some(NavKey::Next));
    assert_eq!(key(Keysym::Tab, true), Some(NavKey::Previous));
    assert_eq!(key(Keysym::ISO_Left_Tab, true), Some(NavKey::Previous));
    assert_eq!(key(Keysym::KP_Down, false), Some(NavKey::Arrow(Direction::Down)));
    assert_eq!(key(Keysym::Left, false), Some(NavKey::Arrow(Direction::Left)));
    assert_eq!(key(Keysym::Home, false), Some(NavKey::First));
    assert_eq!(key(Keysym::KP_End, false), Some(NavKey::Last));
    assert_eq!(key(Keysym::Prior, false), Some(NavKey::PageUp));
    assert_eq!(key(Keysym::KP_Page_Down, false), Some(NavKey::PageDown));
    assert_eq!(key(Keysym::a, false), None);
    assert_eq!(key(Keysym::Escape, false), None);

    assert_eq!(
        card_origin((1920, 1080).into(), (400, 200).into()),
        Point::from((760, 440))
    );
    let hidpi = output("TEST-2", (2560, 1440), 1.5, Transform::Normal);
    assert_eq!(output_logical(&hidpi), Some(((1707, 960).into(), 1.5)));
    let portrait = output("TEST-3", (1920, 1080), 1.0, Transform::_90);
    assert_eq!(output_logical(&portrait), Some(((1080, 1920).into(), 1.0)));
}

/// A dialog about the screen that takes the pointer as it is ([`Dialog::raw_pointer`]): the card
/// of [`TestDialog`] without Count. It writes down the buttons and the wheel it gets, draws on
/// the outputs it is told to, asks for the output it is told to, and gives the pointer a
/// crosshair off its card.
struct RawDialog {
    name: &'static str,
    log: Log,
    /// What [`Dialog::take_damage`] answers next.
    damage: Rc<RefCell<DamagedOutputs>>,
    /// What [`Dialog::preferred_host`] answers.
    host: Rc<RefCell<Option<String>>>,
    /// Why [`Dialog::prepare`] refuses the dialog, if it does.
    refuse: Option<Cancel>,
}

impl RawDialog {
    fn new(name: &'static str, log: &Log) -> RawDialog {
        RawDialog {
            name,
            log: log.clone(),
            damage: Rc::default(),
            host: Rc::default(),
            refuse: None,
        }
    }

    fn write(&self, what: String) {
        self.log.borrow_mut().push(format!("{} {what}", self.name));
    }
}

impl Dialog for RawDialog {
    fn layout(&self, theme: &Theme, state: &WidgetState, _host: Size<i32, Logical>) -> Frame {
        let ctx = Ctx { theme, state };
        let mut frame = Frame::new((400, 200).into());
        let bounds = frame.bounds();
        card(&mut frame, &ctx, bounds);
        button(
            &mut frame,
            &ctx,
            OK,
            rect(280, 140, 96, 36),
            "OK",
            ButtonKind::Primary,
            true,
        );
        frame
    }

    fn shown(&mut self, _state: &mut WidgetState, _now: Duration) {
        self.write("shown".into());
    }

    fn reshown(&mut self, _now: Duration) -> bool {
        self.write("reshown".into());
        false
    }

    fn activate(&mut self, _id: WidgetId, how: Activation, _now: Duration) -> Reaction {
        self.write(format!("ok {how:?}"));
        Reaction::Changed
    }

    fn prepare(&mut self, _skarn: &mut Skarn) -> Result<(), Cancel> {
        self.write("prepare".into());
        self.refuse.map_or(Ok(()), Err)
    }

    fn closed(&mut self, _skarn: &mut Skarn) {
        self.write("closed".into());
    }

    fn scrim(&self) -> bool {
        false
    }

    fn raw_pointer(&self) -> bool {
        true
    }

    fn pointer_button(
        &mut self,
        button: u32,
        state: ButtonState,
        spot: Option<&PointerSpot>,
        mods: &ModifiersState,
        _now: Duration,
    ) -> Reaction {
        let spot = spot.map_or("nowhere".into(), |spot| {
            format!("{} ({}, {})", spot.output, spot.global.x, spot.global.y)
        });
        self.write(format!("button {button:#x} {state:?} at {spot} shift {}", mods.shift));
        Reaction::Changed
    }

    fn pointer_axis(&mut self, delta: f64, spot: Option<&PointerSpot>, mods: &ModifiersState) -> Reaction {
        let output = spot.map_or("nowhere", |spot| &spot.output);
        self.write(format!("axis {delta} on {output} shift {}", mods.shift));
        Reaction::Ignored
    }

    fn preferred_host(&self) -> Option<String> {
        self.host.borrow().clone()
    }

    fn cursor_at(&self, spot: Option<&PointerSpot>) -> Option<CursorIcon> {
        Some(if spot.is_some() {
            CursorIcon::Crosshair
        } else {
            CursorIcon::NotAllowed
        })
    }

    fn take_damage(&mut self) -> DamagedOutputs {
        std::mem::take(&mut *self.damage.borrow_mut())
    }
}

/// The Linux input code of the right mouse button.
const BTN_RIGHT: u32 = 0x111;

/// The global position of `point` on the card, which is centred on the 1920 x 1080 host.
fn on_card(point: (f64, f64)) -> (f64, f64) {
    (760.0 + point.0, 440.0 + point.1)
}

#[test]
fn a_raw_pointer_dialog_takes_the_pointer_off_its_card() {
    let mut h = Harness::new();
    h.asked.outputs = Some(Vec::new());
    let dialog = RawDialog::new("r", &h.log);
    let damage = dialog.damage.clone();
    h.open_dialog("r", dialog, ZERO);
    assert_eq!(h.take_log(), ["r shown"]);

    // Off the card the dialog chooses the pointer's shape; on it, its widgets do.
    h.pointer_to((100.0, 100.0));
    assert_eq!(h.asked.cursors.last(), Some(&CursorIcon::Crosshair));
    h.pointer_to(on_card(ON_OK));
    assert_eq!(h.asked.cursors.last(), Some(&CursorIcon::Pointer));
    h.pointer_to((100.0, 100.0));
    assert_eq!(h.asked.cursors.last(), Some(&CursorIcon::Crosshair));

    // Shift goes down: the buttons come with it.
    let shift = ModifiersState {
        shift: true,
        ..ModifiersState::default()
    };
    h.key_with(50, Keysym::Shift_L, shift, ZERO, RepeatInfo::new(600, 0));
    // A press off the card, the right button while it is down (over the card), and its
    // release over the card all reach the dialog; the card's button is not clicked.
    h.ui.pointer_button(BTN_LEFT, ButtonState::Pressed, ms(10));
    h.pointer_to(on_card(ON_OK));
    h.ui.pointer_button(BTN_RIGHT, ButtonState::Pressed, ms(20));
    h.ui.pointer_button(BTN_RIGHT, ButtonState::Released, ms(30));
    h.ui.pointer_button(BTN_LEFT, ButtonState::Released, ms(40));
    h.apply(ms(40));
    assert_eq!(
        h.take_log(),
        [
            "r button 0x110 Pressed at TEST-1 (100, 100) shift true",
            "r button 0x111 Pressed at TEST-1 (1088, 598) shift true",
            "r button 0x111 Released at TEST-1 (1088, 598) shift true",
            "r button 0x110 Released at TEST-1 (1088, 598) shift true",
        ]
    );
    assert_eq!(h.state().pressed, None);
    // Shift comes up.
    h.ui.modifiers_changed(&ModifiersState::default());

    // With no raw press, the card is the widgets': a click on OK activates it, the right
    // button there does nothing, and neither does a left press on the card released off it.
    h.click(ms(1000));
    h.ui.pointer_button(BTN_RIGHT, ButtonState::Pressed, ms(1100));
    h.ui.pointer_button(BTN_RIGHT, ButtonState::Released, ms(1100));
    h.ui.pointer_button(BTN_LEFT, ButtonState::Pressed, ms(1200));
    h.pointer_to((100.0, 100.0));
    h.ui.pointer_button(BTN_LEFT, ButtonState::Released, ms(1300));
    h.apply(ms(1300));
    assert_eq!(h.take_log(), ["r ok Click { double: false }"]);
    assert_eq!(h.state().pressed, None);

    // Off the card, every button is the dialog's, and so is the wheel; on it, the wheel
    // scrolls the card (which has nothing to scroll).
    h.ui.pointer_button(BTN_RIGHT, ButtonState::Pressed, ms(2000));
    h.ui.pointer_button(BTN_RIGHT, ButtonState::Released, ms(2000));
    h.ui.pointer_axis(45.0);
    h.pointer_to(on_card(ON_OK));
    h.ui.pointer_axis(45.0);
    h.pointer_to((-5.0, -5.0));
    h.ui.pointer_button(BTN_LEFT, ButtonState::Pressed, ms(2100));
    h.ui.pointer_button(BTN_LEFT, ButtonState::Released, ms(2100));
    h.apply(ms(2100));
    assert_eq!(
        h.take_log(),
        [
            "r button 0x111 Pressed at TEST-1 (100, 100) shift false",
            "r button 0x111 Released at TEST-1 (100, 100) shift false",
            "r axis 45 on TEST-1 shift false",
            "r button 0x110 Pressed at nowhere shift false",
            "r button 0x110 Released at nowhere shift false",
        ]
    );
    // Over no output: the shape the dialog gives there.
    assert_eq!(h.asked.cursors.last(), Some(&CursorIcon::NotAllowed));

    // What it draws changed on some outputs: those are drawn again, each once.
    let repaint_all = h.asked.repaint_all;
    *damage.borrow_mut() = DamagedOutputs::Outputs(vec!["TEST-1".into(), "TEST-2".into(), "TEST-1".into()]);
    h.ui.pointer_button(BTN_LEFT, ButtonState::Pressed, ms(3000));
    h.apply(ms(3000));
    assert_eq!(h.asked.outputs, Some(vec!["TEST-1".to_owned(), "TEST-2".to_owned()]));
    *damage.borrow_mut() = DamagedOutputs::All;
    h.ui.pointer_button(BTN_LEFT, ButtonState::Released, ms(3100));
    h.apply(ms(3100));
    assert_eq!(h.asked.repaint_all, repaint_all + 1);
    // Nothing changed: nothing is drawn again.
    h.ui.tick(ms(3200));
    h.apply(ms(3200));
    assert_eq!(h.asked.repaint_all, repaint_all + 1);
    assert_eq!(h.asked.outputs.as_ref().map(Vec::len), Some(2));
}

#[test]
fn a_dialog_moves_its_card_to_the_output_it_asks_for() {
    let mut h = Harness::new();
    let hidpi = output("TEST-2", (2560, 1440), 1.5, Transform::Normal);
    h.outputs
        .push((hidpi.clone(), Rectangle::new((1920, 0).into(), (1707, 960).into())));
    let dialog = RawDialog::new("r", &h.log);
    let host = dialog.host.clone();
    h.open_dialog("r", dialog, ZERO);
    assert_eq!(h.ui.host().as_ref(), Some(&h.host));
    h.pointer_to(on_card(ON_OK));
    assert_eq!(h.state().hover, Some(OK));

    // It asks for the other output: the card goes there and is laid out for it, without
    // appearing anew; the pointer is no longer over it.
    *host.borrow_mut() = Some("TEST-2".into());
    let repaint_all = h.asked.repaint_all;
    h.ui.tick(ms(250));
    h.apply(ms(250));
    assert_eq!(h.asked.hosts, ["TEST-2"]);
    assert_eq!(h.ui.host().as_ref(), Some(&hidpi));
    assert_eq!(h.asked.repaint_all, repaint_all + 1);
    let active = h.ui.active.as_ref().unwrap();
    assert!(active.layout.is_none() && active.pointer.is_none());
    assert_eq!(h.take_log(), ["r shown"]);
    // The card is centred on its new host, at that output's scale.
    h.pointer_to((1920.0 + 653.0 + ON_OK.0, 380.0 + ON_OK.1));
    assert_eq!(h.state().hover, Some(OK));
    let layout = h.ui.active.as_ref().unwrap().layout.as_ref().unwrap();
    assert_eq!((layout.key.host, layout.key.scale), ((1707, 960).into(), 1.5));

    // Where it is already: nothing to do. An output that does not exist: it stays.
    h.ui.tick(ms(500));
    h.apply(ms(500));
    assert_eq!(h.asked.hosts.len(), 1);
    *host.borrow_mut() = Some("DP-9".into());
    h.ui.tick(ms(750));
    h.apply(ms(750));
    assert_eq!(h.asked.hosts, ["TEST-2", "DP-9"]);
    assert_eq!(h.ui.host().as_ref(), Some(&hidpi));
    assert!(h.take_log().is_empty());
}

#[test]
fn a_dialog_that_cannot_prepare_is_refused() {
    let Some(mut skarn) = SkarnHarness::new() else {
        return;
    };
    skarn.add_output("HEADLESS-1", (1920, 1080), (0, 0));
    skarn.add_output("HEADLESS-2", (1920, 1080), (1920, 0));
    let log = Log::default();
    let mut refused = RawDialog::new("a", &log);
    refused.refuse = Some(Cancel::Unavailable);
    let shown = RawDialog::new("b", &log);
    *shown.host.borrow_mut() = Some("HEADLESS-2".into());
    let a = ModalOwner::Screenshot(ScreenshotId(1));
    let b = ModalOwner::Screenshot(ScreenshotId(2));
    let state = &mut skarn.state;
    assert!(state.ui.enqueue(Modal::new(refused), a.clone(), None));
    assert!(state.ui.enqueue(Modal::new(shown), b.clone(), None));

    state.ui_show_next();
    // The first is answered as cancelled and gives back what it holds; the second shows, and
    // asks for its output.
    assert_eq!(*log.borrow(), ["a prepare", "a closed", "b prepare", "b shown"]);
    let commands = state.ui.take_commands();
    let answers: Vec<_> = commands
        .iter()
        .filter_map(|command| match command {
            UiCommand::Answer(owner, outcome) => Some((owner.clone(), outcome.clone())),
            _ => None,
        })
        .collect();
    let cancelled = Outcome::Screenshot(ScreenshotOutcome::Cancel(Cancel::Unavailable));
    assert_eq!(answers, [(a, cancelled)]);
    assert!(commands
        .iter()
        .any(|command| matches!(command, UiCommand::Host(name) if name == "HEADLESS-2")));
    let modals: Vec<_> = state.ui.modals().map(|(owner, _)| owner.clone()).collect();
    assert_eq!(modals, std::slice::from_ref(&b));
    assert!(state.ui.is_modal());

    // What `Skarn::ui_apply` does with the output it asks for: the card moves there.
    state.ui.commands = commands
        .into_iter()
        .filter(|command| matches!(command, UiCommand::Host(_)))
        .collect();
    state.ui_apply();
    assert_eq!(state.ui.host().map(|host| host.name()).as_deref(), Some("HEADLESS-2"));

    state.ui.cancel(b, Cancel::Dismissed);
    state.ui_apply();
    assert!(!state.ui.is_modal());
    assert_eq!(log.borrow().last().map(String::as_str), Some("b closed"));
}

#[test]
fn keys_type_what_the_layout_gives() {
    assert_eq!(key_text(Keysym::a), Some('a'));
    assert_eq!(key_text(Keysym::A), Some('A'));
    assert_eq!(key_text(Keysym::aring), Some('å'));
    assert_eq!(key_text(Keysym::odiaeresis), Some('ö'));
    assert_eq!(key_text(Keysym::EuroSign), Some('€'));
    assert_eq!(key_text(Keysym::space), Some(' '));
    assert_eq!(key_text(Keysym::KP_1), Some('1'));
    // Keys that type nothing, and control characters.
    for keysym in [
        Keysym::NoSymbol,
        Keysym::Shift_L,
        Keysym::Return,
        Keysym::Tab,
        Keysym::BackSpace,
        Keysym::Escape,
        Keysym::Delete,
    ] {
        assert_eq!(key_text(keysym), None, "{keysym:?}");
    }
    // Unicode keysyms: in the Private Use Area and in plane 16, and a letter.
    assert_eq!(key_text(Keysym::new(0x0100_E000)), None);
    assert_eq!(key_text(Keysym::new(0x0110_0000)), None);
    assert_eq!(key_text(Keysym::new(0x0100_00E5)), Some('å'));
}

#[test]
fn a_screenshot_is_cancelled_in_its_own_terms_and_follows_the_pointer_everywhere() {
    for reason in [Cancel::Dismissed, Cancel::ParentClosed, Cancel::Unavailable] {
        assert_eq!(
            ModalOwner::Screenshot(ScreenshotId(4)).cancelled(reason),
            Outcome::Screenshot(ScreenshotOutcome::Cancel(reason))
        );
    }
    let hidpi = output("TEST-2", (2560, 1440), 1.5, Transform::Normal);
    let area = Rectangle::new((1920, 0).into(), (1707, 960).into());
    let spot = PointerSpot::on(&hidpi, area, (2000.5, 10.0).into()).unwrap();
    assert_eq!(spot.global, Point::from((2000.5, 10.0)));
    assert_eq!(spot.location, Point::from((80.5, 10.0)));
    assert_eq!(spot.pixel, Point::from((120, 15)));
}
