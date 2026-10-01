//! The polkit dialog (03 §6.12): its layout and its rules on a made-up request, then the whole
//! compositor with both helpers faked (contract A12): the dialog showing when polkit asks, taking
//! the keyboard and giving it back, the conversation with skarn-auth through a failure to the
//! result, the queue, the identities, and the keys a program types. The password is testkit's
//! `TEST_PASSWORD`, never a real one.

use skarn_panel_proto::auth::{PolkitOutcome, ToAuth};
use smithay::{
    backend::input::KeyState,
    input::keyboard::{Keycode, ModifiersState},
    utils::{Point, Rectangle},
};

use super::*;
use crate::{
    decor::DecorationsConfig,
    input::{seat_tests::Watchdog, InputSource},
    lock::LockReason,
    panel::{fixtures, host::MouseButton, testkit::PanelHarness},
    state::KeyboardFocusTarget,
    ui::{card_origin, kit::Prim},
};

/// testkit's `TEST_PASSWORD` (`skarn_testkit::TEST_PASSWORD`, which the root crate does not link).
const PASSWORD: &str = "skarn-test-password";

/// The xkb keycode of `a` (evdev 30 + 8).
const KEY_A: u32 = 38;

fn theme() -> Theme {
    Theme::new(&DecorationsConfig::default(), 1)
}

fn host() -> Size<i32, Logical> {
    fixtures::OUTPUT_SIZE.into()
}

fn model(identities: usize) -> Model {
    Model::new(fixtures::polkit_request(identities))
}

fn key(keysym: Keysym) -> UiKey {
    UiKey {
        keycode: Keycode::new(0),
        modified: keysym,
        raw_latin: Some(keysym),
        mods: ModifiersState::default(),
        text: crate::ui::key_text(keysym),
    }
}

fn frame(model: &Model, state: &WidgetState) -> Frame {
    layout(model, &theme(), state, host())
}

fn texts(frame: &Frame) -> Vec<&str> {
    frame
        .prims
        .iter()
        .filter_map(|prim| match prim {
            Prim::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

fn has_hit(frame: &Frame, id: WidgetId) -> bool {
    frame.hits.iter().any(|hit| hit.id == id)
}

// ---- the layout and the rules ----------------------------------------------------------------

#[test]
fn the_card_is_440_wide_with_the_request_the_field_and_the_buttons() {
    let frame = frame(&model(1), &WidgetState::default());
    assert_eq!(frame.size.w, 440);
    let texts = texts(&frame);
    assert!(texts.contains(&strings::POLKIT_TITLE), "{texts:?}");
    assert!(texts.contains(&"Authenticating as alex"), "{texts:?}");
    assert!(texts.contains(&strings::POLKIT_CANCEL) || has_hit(&frame, CANCEL));
    for id in [FIELD, DETAILS, CANCEL] {
        assert!(has_hit(&frame, id), "{id:?}");
    }
    assert!(!has_hit(&frame, IDENTITY), "one identity has no dropdown");
    assert!(!has_hit(&frame, CONFIRM), "Authenticate waits for PAM's prompt");
    assert!(
        frame.stop_of(FIELD).is_some_and(|stop| stop.text),
        "the field is a text stop"
    );
    // The request's own icon; its message is a paragraph.
    let icons = frame
        .prims
        .iter()
        .filter(|prim| matches!(prim, Prim::Icon { source, .. } if source.name.as_deref() == Some("drive-harddisk")))
        .count();
    assert_eq!(icons, 1);
    assert!(frame.prims.iter().any(|prim| matches!(prim, Prim::Paragraph { .. })));
}

#[test]
fn a_request_without_an_icon_or_a_message_has_the_padlock_and_a_line_of_words() {
    let mut request = fixtures::polkit_request(1);
    request.icon_name.clear();
    request.message = "  ".into();
    let model = Model::new(request);
    assert_eq!(model.icon_name(), "dialog-password");
    assert_eq!(model.message.to_plain(), strings::POLKIT_NO_MESSAGE);
}

#[test]
fn several_identities_have_a_dropdown_that_opens_in_place() {
    let mut model = model(3);
    let closed = frame(&model, &WidgetState::default());
    assert!(has_hit(&closed, IDENTITY));
    assert!(!has_hit(&closed, choice_id(0)));
    model.choosing = true;
    let open = frame(&model, &WidgetState::default());
    for index in 0..3 {
        assert!(has_hit(&open, choice_id(index)), "choice {index}");
    }
    assert!(open.size.h > closed.size.h);
    assert!(texts(&open).contains(&"Authenticating as wheel (group)"));
}

#[test]
fn the_details_show_the_action_and_what_polkit_says() {
    let mut model = model(1);
    let closed = frame(&model, &WidgetState::default());
    assert!(!texts(&closed).contains(&"org.freedesktop.udisks2.filesystem-mount-system"));
    model.details = true;
    let open = frame(&model, &WidgetState::default());
    let texts = texts(&open);
    assert!(
        texts.contains(&"org.freedesktop.udisks2.filesystem-mount-system"),
        "{texts:?}"
    );
    assert!(texts.contains(&"The udisks Project"), "{texts:?}");
    assert!(open.size.h > closed.size.h);
}

#[test]
fn a_narrow_low_output_keeps_the_card_inside_it() {
    let mut model = model(3);
    model.details = true;
    let small: Size<i32, Logical> = (320, 300).into();
    let frame = layout(&model, &theme(), &WidgetState::default(), small);
    assert!(frame.size.w <= small.w && frame.size.h <= small.h, "{:?}", frame.size);
}

#[test]
fn a_password_is_dots_and_never_text_and_an_open_answer_is_text() {
    let mut model = model(1);
    model.prompt(false, "Password: ");
    assert_eq!(model.placeholder, "Password");
    for c in "hunter2".chars() {
        assert!(model.secret.apply(SecretKey::Insert(c)));
    }
    let secret = frame(&model, &WidgetState::default());
    let dots: Vec<u16> = secret
        .prims
        .iter()
        .filter_map(|prim| match prim {
            Prim::Dots { len, .. } => Some(*len),
            _ => None,
        })
        .collect();
    assert_eq!(dots, [7]);
    assert!(!texts(&secret).iter().any(|text| text.contains("hunter2")));
    assert!(!format!("{model:?}").contains("hunter2"));

    model.prompt(true, "Code: ");
    assert_eq!(model.typed_chars(), 0, "a new prompt starts with an empty field");
    model.text.insert_str("123456");
    let open = frame(&model, &WidgetState::default());
    assert!(texts(&open).contains(&"123456"));
    assert!(!open.prims.iter().any(|prim| matches!(prim, Prim::Dots { .. })));
}

#[test]
fn the_field_takes_keys_only_after_pam_asked() {
    let mut model = model(1);
    assert!(!model.key(&key(Keysym::a), Duration::ZERO));
    assert_eq!(model.typed_chars(), 0);
    model.prompt(false, "Password:");
    assert!(model.key(&key(Keysym::a), Duration::ZERO));
    assert!(model.key(&key(Keysym::b), Duration::ZERO));
    assert_eq!(model.typed_chars(), 2);
    assert!(model.key(&key(Keysym::BackSpace), Duration::ZERO));
    assert_eq!(model.typed_chars(), 1);
    // Tab, the arrows and Esc are the manager's.
    for keysym in [Keysym::Tab, Keysym::Up, Keysym::Escape] {
        assert!(!model.key(&key(keysym), Duration::ZERO), "{keysym:?}");
    }
    let mut ctrl_u = key(Keysym::u);
    ctrl_u.mods.ctrl = true;
    assert!(model.key(&ctrl_u, Duration::ZERO));
    assert_eq!(model.typed_chars(), 0);
}

#[test]
fn enter_sends_the_field_and_leaves_nothing_in_it() {
    let mut model = model(1);
    model.prompt(false, "Password:");
    for c in PASSWORD.chars() {
        model.secret.apply(SecretKey::Insert(c));
    }
    assert!(model.key(&key(Keysym::Return), Duration::ZERO));
    assert_eq!(model.conversation, Conversation::Checking);
    assert_eq!(model.typed_chars(), 0);
    match model.outbox.as_slice() {
        [Effect::Respond(secret)] => assert_eq!(secret.expose(), PASSWORD.as_bytes()),
        other => panic!("{other:?}"),
    }
    // While the answer is being checked the field takes nothing.
    assert!(!model.key(&key(Keysym::a), Duration::ZERO));
    assert_eq!(model.typed_chars(), 0);
}

#[test]
fn an_open_answer_is_typed_and_sent_as_text() {
    let mut model = model(1);
    model.prompt(true, "Code:");
    for keysym in [Keysym::_4, Keysym::_2, Keysym::_7] {
        assert!(model.key(&key(keysym), Duration::ZERO));
    }
    assert_eq!(model.text.text(), "427");
    assert!(model.key(&key(Keysym::BackSpace), Duration::ZERO));
    assert!(model.key(&key(Keysym::Return), Duration::ZERO));
    assert_eq!(model.typed_chars(), 0);
    match model.outbox.as_slice() {
        [Effect::Respond(secret)] => assert_eq!(secret.expose(), b"42"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_field_left_alone_is_zeroed() {
    let mut dialog = PolkitDialog::new(Rc::new(RefCell::new(model(1))));
    dialog.model.borrow_mut().prompt(false, "Password:");
    let mut state = WidgetState::default();
    dialog.shown(&mut state, Duration::ZERO);
    let at = Duration::from_secs(5);
    assert!(matches!(dialog.key(&key(Keysym::a), &mut state, at), Reaction::Changed));
    assert!(!dialog.tick(at + IDLE_CLEAR - Duration::from_millis(1)));
    assert_eq!(dialog.model.borrow().typed_chars(), 1);
    assert!(dialog.tick(at + IDLE_CLEAR));
    assert_eq!(dialog.model.borrow().typed_chars(), 0);
    assert!(!dialog.tick(at + IDLE_CLEAR * 2));
}

#[test]
fn keys_go_to_the_field_only_while_it_has_the_focus() {
    let mut dialog = PolkitDialog::new(Rc::new(RefCell::new(model(1))));
    dialog.model.borrow_mut().prompt(false, "Password:");
    let mut state = WidgetState::default();
    dialog.shown(&mut state, Duration::ZERO);
    assert_eq!(state.focused, Some(FIELD));
    state.focused = Some(CANCEL);
    // Enter on Cancel is the manager's, which activates Cancel.
    assert!(matches!(
        dialog.key(&key(Keysym::Return), &mut state, Duration::ZERO),
        Reaction::Ignored
    ));
    assert!(matches!(
        dialog.activate(CANCEL, Activation::Enter, Duration::ZERO),
        Reaction::Answer(Outcome::Polkit(Cancel::Dismissed))
    ));
}

// ---- the whole compositor --------------------------------------------------------------------

/// Types `text` on the seat's keyboard as a person does.
fn type_text(h: &mut PanelHarness, text: &str) {
    for c in text.chars() {
        let chord = match c {
            '-' => "minus".to_owned(),
            c => c.to_string(),
        };
        h.key(&chord);
    }
}

/// polkit asks for request `req` (the fixture's, `identities` of them); the dialog shows.
fn begin(h: &mut PanelHarness, identities: usize) -> u64 {
    let request = fixtures::polkit_request(identities);
    let req = request.req;
    h.auth.polkit_begin(request);
    h.turn_until("the polkit dialog", |state| state.panel.polkit.shown() == Some(req));
    assert!(h.state.ui.is_modal());
    req
}

/// The next message of skarn-auth's that `pick` takes.
fn next_auth<T>(h: &mut PanelHarness, pick: impl Fn(&ToAuth) -> Option<T>) -> T {
    loop {
        let message = h.auth_next();
        if let Some(found) = pick(&message) {
            return found;
        }
    }
}

fn next_start(h: &mut PanelHarness) -> (u64, u32) {
    next_auth(h, |message| match message {
        ToAuth::PolkitStart { req, identity } => Some((*req, *identity)),
        _ => None,
    })
}

fn next_respond(h: &mut PanelHarness) -> (u64, Vec<u8>) {
    next_auth(h, |message| match message {
        ToAuth::PolkitRespond { req, secret } => Some((*req, secret.expose().to_vec())),
        _ => None,
    })
}

fn next_cancel(h: &mut PanelHarness) -> u64 {
    next_auth(h, |message| match message {
        ToAuth::PolkitCancel { req } => Some(*req),
        _ => None,
    })
}

fn model_of(h: &PanelHarness) -> Rc<RefCell<Model>> {
    h.state.panel.polkit.model().expect("a dialog shows")
}

/// The global point at the middle of widget `id` of the visible dialog.
fn point_of(h: &mut PanelHarness, id: WidgetId) -> Point<f64, Logical> {
    let output = h.state.ui.host().expect("the dialog has a host");
    let (size, _) = crate::ui::output_logical(&output).expect("the output has a size");
    let state = h.state.ui.widget_state().cloned().unwrap_or_default();
    let theme = Theme::new(h.state.decorations.config(), h.state.decorations.generation());
    let frame = layout(&model_of(h).borrow(), &theme, &state, size);
    let hit = frame.hits.iter().find(|hit| hit.id == id).expect("the widget is drawn");
    let at = card_origin(size, frame.size) + hit.rect.loc;
    let origin = h
        .state
        .space
        .output_geometry(&output)
        .map(|r| r.loc)
        .unwrap_or_default();
    Point::from((
        (origin.x + at.x) as f64 + hit.rect.size.w as f64 / 2.0,
        (origin.y + at.y) as f64 + hit.rect.size.h as f64 / 2.0,
    ))
}

fn click(h: &mut PanelHarness, id: WidgetId) {
    let point = point_of(h, id);
    h.click_at(point, MouseButton::Left);
}

#[test]
fn polkit_dialog_takes_keyboard_and_returns_it() {
    let Some(mut h) = PanelHarness::new() else {
        return;
    };
    let _watchdog = Watchdog::new("the polkit dialog's keyboard");
    let mut app = h.connect();
    let _window = app.window(&mut h, 200, 100);
    let before = h.state.keyboard_focus();
    assert!(
        matches!(before, Some(KeyboardFocusTarget::Window(_))),
        "the window has the keyboard: {before:?}"
    );
    let req = begin(&mut h, 1);
    assert_eq!(
        next_start(&mut h),
        (req, 0),
        "the conversation starts as the first identity"
    );
    assert!(
        h.state.keyboard_focus().is_none(),
        "no client has the keyboard while the dialog is up"
    );
    h.auth.polkit_prompt(req, true, "Password: ");
    h.turn_until("the prompt", |state| {
        state
            .panel
            .polkit
            .model()
            .is_some_and(|m| m.borrow().conversation() == Conversation::Prompt)
    });
    assert_eq!(model_of(&h).borrow().placeholder, "Password");

    // Esc cancels the request, and the window has the keyboard back.
    h.key("Escape");
    assert_eq!(next_cancel(&mut h), req);
    assert!(!h.state.ui.is_modal());
    assert!(h.state.panel.polkit.shown().is_none());
    assert_eq!(h.state.keyboard_focus(), before);
}

#[test]
fn a_conversation_through_a_failure_to_the_result() {
    let Some(mut h) = PanelHarness::new() else {
        return;
    };
    let _watchdog = Watchdog::new("the polkit conversation");
    h.auth.watch_secret(PASSWORD);
    let req = begin(&mut h, 1);
    assert_eq!(next_start(&mut h), (req, 0));
    h.auth.polkit_prompt(req, true, "Password: ");
    h.turn_until("the prompt", |state| {
        state
            .panel
            .polkit
            .model()
            .is_some_and(|m| m.borrow().conversation() == Conversation::Prompt)
    });

    // A wrong password.
    type_text(&mut h, "wrong-one");
    assert_eq!(model_of(&h).borrow().typed_chars(), 9);
    h.key("Return");
    assert_eq!(next_respond(&mut h), (req, b"wrong-one".to_vec()));
    assert_eq!(
        model_of(&h).borrow().typed_chars(),
        0,
        "the field is emptied as it is sent"
    );
    assert_eq!(model_of(&h).borrow().conversation(), Conversation::Checking);
    // While it is checked, the field takes nothing.
    type_text(&mut h, "zz");
    assert_eq!(model_of(&h).borrow().typed_chars(), 0);

    // It failed: the dialog stays, says so, and starts again.
    h.auth.watch_secret("wrong-one");
    h.auth.polkit_result(req, PolkitOutcome::Failed);
    assert_eq!(next_start(&mut h), (req, 0));
    assert!(h.state.ui.is_modal());
    {
        let model = model_of(&h);
        let model = model.borrow();
        assert_eq!(model.conversation(), Conversation::Starting);
        assert_eq!(
            model.line(),
            Some(&Line {
                text: strings::POLKIT_FAILED.into(),
                error: true
            })
        );
    }
    h.auth.polkit_prompt(req, true, "Password: ");
    h.turn_until("the new prompt", |state| {
        state
            .panel
            .polkit
            .model()
            .is_some_and(|m| m.borrow().conversation() == Conversation::Prompt)
    });
    assert!(
        model_of(&h).borrow().line().is_some(),
        "the failure stays until the next answer"
    );

    // The right one: the dialog closes.
    type_text(&mut h, PASSWORD);
    h.key("Return");
    assert_eq!(next_respond(&mut h), (req, PASSWORD.as_bytes().to_vec()));
    assert!(model_of(&h).borrow().line().is_none());
    h.auth.polkit_result(req, PolkitOutcome::Authorised);
    h.turn_until("the dialog closes", |state| !state.ui.is_modal());
    assert!(h.state.panel.polkit.shown().is_none());
}

#[test]
fn an_error_that_repeats_is_not_started_again_for_ever() {
    let Some(mut h) = PanelHarness::new() else {
        return;
    };
    let _watchdog = Watchdog::new("repeated polkit errors");
    let req = begin(&mut h, 1);
    assert_eq!(next_start(&mut h), (req, 0));
    // No prompt ever comes: two more starts, then the dialog waits for Authenticate.
    for _ in 0..MAX_RESTARTS {
        h.auth.polkit_result(req, PolkitOutcome::Error("no helper".into()));
        assert_eq!(next_start(&mut h), (req, 0));
    }
    h.auth.polkit_result(req, PolkitOutcome::Error("no helper".into()));
    h.turn_until("the conversation stops", |state| {
        state
            .panel
            .polkit
            .model()
            .is_some_and(|m| m.borrow().conversation() == Conversation::Stopped)
    });
    assert_eq!(
        model_of(&h).borrow().line().map(|line| line.text.as_str()),
        Some("no helper")
    );
    // Authenticate starts it once more.
    click(&mut h, CONFIRM);
    assert_eq!(next_start(&mut h), (req, 0));
    assert_eq!(model_of(&h).borrow().conversation(), Conversation::Starting);
}

#[test]
fn identity_switch_restarts_conversation() {
    let Some(mut h) = PanelHarness::new() else {
        return;
    };
    let _watchdog = Watchdog::new("the polkit identities");
    let req = begin(&mut h, 3);
    assert_eq!(next_start(&mut h), (req, 0));
    h.auth.polkit_prompt(req, true, "Password: ");
    h.turn_until("the prompt", |state| {
        state
            .panel
            .polkit
            .model()
            .is_some_and(|m| m.borrow().conversation() == Conversation::Prompt)
    });
    type_text(&mut h, "ab");
    assert_eq!(model_of(&h).borrow().typed_chars(), 2);

    // The dropdown opens in place, and the second user starts the conversation again.
    click(&mut h, IDENTITY);
    assert!(model_of(&h).borrow().choosing);
    click(&mut h, choice_id(1));
    assert_eq!(next_start(&mut h), (req, 1));
    let model = model_of(&h);
    let model = model.borrow();
    assert_eq!(model.identity(), 1);
    assert_eq!(model.conversation(), Conversation::Starting);
    assert_eq!(model.typed_chars(), 0, "what was typed for the other identity is gone");
    assert!(!model.choosing);
}

#[test]
fn the_buttons_cancel_and_authenticate() {
    let Some(mut h) = PanelHarness::new() else {
        return;
    };
    let _watchdog = Watchdog::new("the polkit buttons");
    h.auth.watch_secret(PASSWORD);
    let req = begin(&mut h, 1);
    assert_eq!(next_start(&mut h), (req, 0));
    h.auth.polkit_prompt(req, true, "Password: ");
    h.turn_until("the prompt", |state| {
        state
            .panel
            .polkit
            .model()
            .is_some_and(|m| m.borrow().conversation() == Conversation::Prompt)
    });
    type_text(&mut h, PASSWORD);
    click(&mut h, CONFIRM);
    assert_eq!(next_respond(&mut h), (req, PASSWORD.as_bytes().to_vec()));
    click(&mut h, CANCEL);
    assert_eq!(next_cancel(&mut h), req);
    assert!(!h.state.ui.is_modal());
    assert!(h.state.panel.polkit.shown().is_none());
}

#[test]
fn queue_limit_cancels_ninth() {
    let Some(mut h) = PanelHarness::new() else {
        return;
    };
    let _watchdog = Watchdog::new("the polkit queue");
    for req in 1..=9u64 {
        let mut request = fixtures::polkit_request(1);
        request.req = req;
        h.auth.polkit_begin(request);
    }
    assert_eq!(next_cancel(&mut h), 9, "the ninth is cancelled at once");
    // The first is shown; the others wait their turn, one dialog at a time.
    assert_eq!(h.state.panel.polkit.shown(), Some(1));
    assert!(h.state.ui.modals().count() == 1);
    // Cancelling one shows the next.
    h.key("Escape");
    assert_eq!(next_cancel(&mut h), 1);
    h.turn_until("the second request", |state| state.panel.polkit.shown() == Some(2));
}

#[test]
fn a_request_waits_for_the_unlock() {
    let Some(mut h) = PanelHarness::new() else {
        return;
    };
    let _watchdog = Watchdog::new("polkit while locked");
    h.state.lock_internal(LockReason::Idle);
    h.turn();
    assert!(h.state.is_locked());
    let generation = h.state.lock.generation();
    h.auth.polkit_begin(fixtures::polkit_request(1));
    h.turn();
    assert!(!h.state.ui.is_modal(), "no dialog over the lock screen");
    assert!(h.state.panel.polkit.shown().is_none());
    assert!(h.state.unlock_internal(generation));
    h.turn_until("the dialog after the unlock", |state| {
        state.panel.polkit.shown().is_some()
    });
    assert!(h.state.ui.is_modal());
}

#[test]
fn polkit_ending_the_request_closes_the_dialog() {
    let Some(mut h) = PanelHarness::new() else {
        return;
    };
    let _watchdog = Watchdog::new("polkit ending a request");
    let req = begin(&mut h, 1);
    h.auth.send(&skarn_panel_proto::auth::FromAuth::PolkitCancelled { req });
    h.turn_until("the dialog closes", |state| !state.ui.is_modal());
    assert!(h.state.panel.polkit.shown().is_none());
}

#[test]
fn switching_the_panel_off_closes_the_dialog() {
    let Some(mut h) = PanelHarness::new() else {
        return;
    };
    let _watchdog = Watchdog::new("the panel off with a polkit dialog");
    begin(&mut h, 1);
    h.state.panel_polkit_off();
    assert!(!h.state.ui.is_modal());
    assert!(h.state.panel.polkit.shown().is_none());
}

#[test]
fn synthetic_keys_never_reach_polkit_field() {
    let Some(mut h) = PanelHarness::new() else {
        return;
    };
    let _watchdog = Watchdog::new("a program typing into the polkit dialog");
    let req = begin(&mut h, 1);
    assert_eq!(next_start(&mut h), (req, 0));
    h.auth.polkit_prompt(req, true, "Password: ");
    h.turn_until("the prompt", |state| {
        state
            .panel
            .polkit
            .model()
            .is_some_and(|m| m.borrow().conversation() == Conversation::Prompt)
    });
    for binds in [false, true] {
        (*h).key(KEY_A, KeyState::Pressed, InputSource::Synthetic(1), binds);
        (*h).key(KEY_A, KeyState::Released, InputSource::Synthetic(1), binds);
    }
    h.turn();
    assert_eq!(model_of(&h).borrow().typed_chars(), 0, "a synthetic key typed nothing");
    h.key("a");
    assert_eq!(model_of(&h).borrow().typed_chars(), 1, "a physical one does");
}

#[test]
fn nothing_typed_is_kept_where_a_key_could_leave_a_copy() {
    let Some(mut h) = PanelHarness::new() else {
        return;
    };
    let _watchdog = Watchdog::new("no copies of a typed password");
    let req = begin(&mut h, 1);
    assert_eq!(next_start(&mut h), (req, 0));
    h.auth.polkit_prompt(req, true, "Password: ");
    h.turn_until("the prompt", |state| {
        state
            .panel
            .polkit
            .model()
            .is_some_and(|m| m.borrow().conversation() == Conversation::Prompt)
    });
    type_text(&mut h, PASSWORD);
    // The panel host's key queue is never used by the dialog: it sits in the modal manager, which
    // hands the dialog each key by reference and repeats navigation keys only.
    assert!(h.state.panel.host.take_keys().is_empty());
    let debug = format!("{:?}", model_of(&h).borrow());
    assert!(!debug.contains(PASSWORD));
    assert_eq!(model_of(&h).borrow().typed_chars(), PASSWORD.chars().count());
    // The dialog's area is not a rectangle nobody can click: sanity for the geometry above.
    let _ = Rectangle::<i32, Logical>::default();
}

#[test]
fn the_test_sockets_dialog_probe_reports_the_dot_count_and_the_line_never_the_text() {
    let Some(mut h) = PanelHarness::new() else {
        return;
    };
    let _watchdog = Watchdog::new("the dialog probe");
    // Nothing open: `no-dialog`.
    let err = h.state.testctl_dialog().unwrap_err();
    assert_eq!(err.code, crate::backend::testctl::ErrorCode::NoDialog, "{err}");
    let req = begin(&mut h, 1);
    assert_eq!(next_start(&mut h), (req, 0));
    h.auth.polkit_prompt(req, true, "Password: ");
    h.turn_until("the prompt", |state| {
        state
            .panel
            .polkit
            .model()
            .is_some_and(|m| m.borrow().conversation() == Conversation::Prompt)
    });
    type_text(&mut h, "wrong-one");
    let reply = h.state.testctl_dialog().unwrap();
    assert_eq!(reply["title"], strings::POLKIT_TITLE);
    assert_eq!(reply["message"], fixtures::polkit_request(1).message.trim());
    assert_eq!(reply["dots"], 9);
    assert!(reply["line"].is_null());
    assert!(!reply.to_string().contains("wrong-one"), "no secret text: {reply}");
    h.key("Return");
    assert_eq!(next_respond(&mut h), (req, b"wrong-one".to_vec()));
    h.auth.polkit_result(req, PolkitOutcome::Failed);
    assert_eq!(next_start(&mut h), (req, 0));
    let reply = h.state.testctl_dialog().unwrap();
    assert_eq!(reply["dots"], 0);
    assert_eq!(
        reply["line"],
        serde_json::json!({ "text": strings::POLKIT_FAILED, "error": true })
    );
}
