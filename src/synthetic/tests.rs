//! The synthetic-input core: its buckets and flood guard on a made-up clock, and the IPC's input
//! actions on a whole compositor (the seat harness of [`crate::input`]'s tests), with a client
//! that writes down the keys and buttons it is sent.
//!
//! The seat tests need a DRM render node for the backend to name; without one they print why
//! and pass.

use std::time::{Duration, Instant};

use serde_json::json;
use skarn_ipc::{model::Peer, Action, ActionReply, Class, ClassSet, ErrorCode};
use smithay::reexports::wayland_server::backend::ObjectId;

use super::*;
use crate::{
    config::{parse_keybind, Command},
    input::seat_tests::{App, Harness},
    ipc::{
        actions::{ActionContext, ActionOrigin, ActionStart, IpcError},
        ConnId,
    },
    ui::{color_picker::ColorPicker, Modal, ModalOwner},
};

/*
 * Rates on a made-up clock
 */

#[test]
fn a_bucket_gives_its_burst_then_its_rate() {
    let t0 = Instant::now();
    let at = |ms: u64| t0 + Duration::from_millis(ms);
    let mut bucket = TokenBucket::new(IPC_RATE, IPC_BURST, t0);
    assert_eq!(bucket.take(200, t0), Ok(()), "a whole burst at once");
    assert_eq!(bucket.take(1, t0), Err(1));
    assert_eq!(bucket.take(2, t0), Err(2), "1000 a second: one per millisecond");
    // 100 ms later, 100 events are there and no more.
    assert_eq!(bucket.take(100, at(100)), Ok(()));
    assert_eq!(bucket.take(1, at(100)), Err(1));
    // It never holds more than a burst, however long it waits.
    assert_eq!(
        bucket.take(201, at(60_000)),
        Ok(()),
        "more than a burst counts as a burst"
    );
    assert_eq!(bucket.take(1, at(60_000)), Err(1));
}

#[test]
fn a_bucket_takes_all_or_nothing() {
    let t0 = Instant::now();
    let mut bucket = TokenBucket::new(IPC_RATE, IPC_BURST, t0);
    assert_eq!(bucket.take(50, t0), Ok(()));
    // 150 left: a request of 151 is refused whole, and the 150 are still there.
    assert_eq!(bucket.take(151, t0), Err(1));
    assert_eq!(bucket.take(150, t0), Ok(()));
    assert_eq!(bucket.take(12, t0), Err(12));
}

#[test]
fn the_flood_guard_trips_past_20000_events_in_a_second() {
    let t0 = Instant::now();
    let mut guard = FloodGuard::new();
    for _ in 0..20_000 {
        assert!(!guard.note(t0));
    }
    assert!(guard.note(t0), "the 20 001st event within the second");

    // 15 000 a second for three seconds is busy, not a flood.
    let mut guard = FloodGuard::new();
    for event in 0..45_000u64 {
        let at = t0 + Duration::from_micros(event * 1_000_000 / 15_000);
        assert!(!guard.note(at), "event {event}");
    }
}

#[test]
fn errors_answer_the_ipc_codes() {
    let blocked = SynthError::Blocked(GateReason::Locked).to_ipc();
    assert_eq!(blocked.code, ErrorCode::InputBlocked);
    assert_eq!(blocked.data, Some(json!({ "reason": "locked" })));
    let dialog = SynthError::Blocked(GateReason::Dialog).to_ipc();
    assert_eq!(dialog.data, Some(json!({ "reason": "dialog" })));
    let limited = SynthError::RateLimited { retry_ms: 7 }.to_ipc();
    assert_eq!(limited.code, ErrorCode::RateLimited);
    assert_eq!(limited.data, Some(json!({ "retry_ms": 7 })));
    assert_eq!(SynthError::PointerLocked.to_ipc().code, ErrorCode::PointerLocked);
}

/*
 * The IPC's input actions through the seat
 */

/// Evdev codes (the protocol's key codes) of the keys the tests press.
const EV_SHIFT: u32 = 42;
const EV_CTRL: u32 = 29;
const EV_ALT: u32 = 56;
const EV_SUPER: u32 = 125;
const EV_A: u32 = 30;
const EV_E: u32 = 18;
const EV_T: u32 = 20;
const EV_F2: u32 = 60;
const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;

/// A compositor with one output and a client whose window has the keyboard focus and the
/// pointer over its centre; `None` without a render node.
fn focused() -> Option<(Harness, App)> {
    let mut harness = Harness::new()?;
    harness.add_output("A", (1920, 1080), (0, 0));
    let mut app = harness.connect();
    let _window = app.window(&mut harness, 300, 200);
    let mapped = harness
        .state
        .space
        .elements()
        .next()
        .cloned()
        .expect("the window is mapped");
    let geometry = harness
        .state
        .space
        .element_geometry(&mapped)
        .expect("it is in the space");
    let centre = (
        f64::from(geometry.loc.x + geometry.size.w / 2),
        f64::from(geometry.loc.y + geometry.size.h / 2),
    );
    // A person clicks it: it has the keyboard, and the pointer is over it.
    let physical = crate::input::InputSource::Physical;
    harness.state.pointer_motion_to(centre.into(), 1, physical);
    let (pressed, released) = (
        smithay::backend::input::ButtonState::Pressed,
        smithay::backend::input::ButtonState::Released,
    );
    harness.state.pointer_button(BTN_LEFT, pressed, 2, physical);
    harness.state.pointer_button(BTN_LEFT, released, 3, physical);
    app.sync(&mut harness);
    assert!(harness.state.focused_window().is_some(), "the window has the keyboard");
    app.events();
    Some((harness, app))
}

/// The context of IPC connection `conn` allowed `classes`.
fn ipc(conn: u64, classes: &[Class]) -> ActionContext {
    ActionContext {
        origin: ActionOrigin::Ipc {
            conn: ConnId(conn),
            peer: Peer::default(),
        },
        allowed: classes.iter().copied().collect::<ClassSet>(),
    }
}

/// Runs `action` (its JSON form) for `ctx`, as the IPC's `action` method does.
fn run(harness: &mut Harness, action: serde_json::Value, ctx: &ActionContext) -> Result<ActionReply, IpcError> {
    let action: Action = action.to_string().parse().expect("a valid action");
    match harness.state.run_action(&action, ctx) {
        ActionStart::Done(result) => result,
        ActionStart::Pending(_) => panic!("input actions answer at once"),
    }
}

/// The keys and buttons the client was sent since the last call.
fn input(harness: &mut Harness, app: &mut App) -> Vec<String> {
    app.sync(harness);
    app.events()
        .into_iter()
        .filter(|event| event.starts_with("keyboard.key") || event.starts_with("pointer.button"))
        .collect()
}

fn key(code: u32, pressed: bool) -> String {
    format!("keyboard.key {code} {}", if pressed { "pressed" } else { "released" })
}

fn button(code: u32, pressed: bool) -> String {
    format!("pointer.button {code} {}", if pressed { "pressed" } else { "released" })
}

/// The source of IPC connection `conn`.
fn source(harness: &Harness, conn: u64) -> Option<SyntheticId> {
    harness.state.synthetic.ipc_source(ConnId(conn))
}

fn blocked(result: Result<ActionReply, IpcError>, reason: &str) {
    let err = result.expect_err("the gate is closed");
    assert_eq!(err.code, ErrorCode::InputBlocked, "{}", err.message);
    assert_eq!(err.data, Some(json!({ "reason": reason })));
}

#[test]
fn a_key_without_binds_reaches_the_client_and_fires_no_bind() {
    let Some((mut harness, mut app)) = focused() else {
        return;
    };
    let ctx = ipc(1, &[Class::Input, Class::Session]);
    let tap = json!({ "key": { "key": "Super+Shift+E" } });
    assert_eq!(run(&mut harness, tap, &ctx), Ok(ActionReply::default()));
    assert!(harness.state.running, "exit did not fire");
    assert_eq!(
        input(&mut harness, &mut app),
        [
            key(EV_SHIFT, true),
            key(EV_SUPER, true),
            key(EV_E, true),
            key(EV_E, false),
            key(EV_SUPER, false),
            key(EV_SHIFT, false),
        ]
    );
    let id = source(&harness, 1).expect("the connection is a source");
    assert_eq!(harness.state.synthetic.held(id), Some((vec![], vec![])));
}

#[test]
fn a_key_with_binds_fires_them_with_the_connections_classes() {
    let Some((mut harness, mut app)) = focused() else {
        return;
    };
    let spawn = parse_keybind("Super+Return", Action::spawn(Command::Shell("true".into()))).unwrap();
    harness.state.binds.insert(0, spawn);
    let tap = |chord: &str| json!({ "key": { "key": chord, "binds": true } });

    // Without `session`, the exit bind is refused; the client never sees its key, only the
    // modifiers.
    let input_only = ipc(1, &[Class::Input]);
    assert_eq!(
        run(&mut harness, tap("Super+Shift+E"), &input_only),
        Ok(ActionReply::default())
    );
    assert!(harness.state.running, "exit needs the session class");
    let seen = input(&mut harness, &mut app);
    assert!(
        !seen.contains(&key(EV_E, true)) && !seen.contains(&key(EV_E, false)),
        "{seen:?}"
    );
    assert!(harness.state.suppressed_keys.is_empty(), "its release was swallowed");

    // Without `exec`, a spawn bind is refused.
    assert_eq!(
        run(&mut harness, tap("Super+Return"), &input_only),
        Ok(ActionReply::default())
    );
    assert!(harness.state.children.is_empty(), "nothing was spawned");

    // The bind context is the connection's.
    let id = source(&harness, 1).unwrap();
    let ctx = harness.state.bind_context(crate::input::InputSource::Synthetic(id));
    assert_eq!(ctx.origin, ActionOrigin::SyntheticBind { conn: ConnId(1) });
    assert_eq!(ctx.allowed, input_only.allowed);

    // With `session`, it fires.
    let session = ipc(2, &[Class::Input, Class::Session]);
    assert_eq!(
        run(&mut harness, tap("Super+Shift+E"), &session),
        Ok(ActionReply::default())
    );
    assert!(!harness.state.running, "exit fired");
}

#[test]
fn a_vt_keysym_is_forwarded_not_acted_on() {
    let Some((mut harness, mut app)) = focused() else {
        return;
    };
    let ctx = ipc(1, &[Class::Input, Class::Session]);
    // Ctrl+Alt+F2 is XF86Switch_VT_2 on a US keyboard: a physical press switches.
    let tap = json!({ "key": { "key": "Ctrl+Alt+F2", "binds": true } });
    assert_eq!(run(&mut harness, tap, &ctx), Ok(ActionReply::default()));
    assert_eq!(
        input(&mut harness, &mut app),
        [
            key(EV_CTRL, true),
            key(EV_ALT, true),
            key(EV_F2, true),
            key(EV_F2, false),
            key(EV_ALT, false),
            key(EV_CTRL, false),
        ],
        "the client got F2"
    );
    assert!(harness.state.suppressed_keys.is_empty());
}

#[test]
fn a_locked_session_blocks_presses_and_releases_what_every_source_holds() {
    let Some((mut harness, mut app)) = focused() else {
        return;
    };
    let (one, two) = (ipc(1, &[Class::Input]), ipc(2, &[Class::Input]));
    let press = json!({ "key": { "key": "a", "state": "press" } });
    assert!(run(&mut harness, press, &one).is_ok());
    let right = json!({ "pointer-button": { "button": "right", "state": "press" } });
    assert!(run(&mut harness, right, &two).is_ok());
    assert_eq!(
        input(&mut harness, &mut app),
        [key(EV_A, true), button(BTN_RIGHT, true)]
    );

    harness.state.on_lock_changed(true);
    assert_eq!(harness.state.synthetic_gate(), Err(GateReason::Locked));
    assert_eq!(
        input(&mut harness, &mut app),
        [key(EV_A, false), button(BTN_RIGHT, false)],
        "the gate released both connections' input"
    );
    for conn in [1, 2] {
        let id = source(&harness, conn).unwrap();
        assert_eq!(harness.state.synthetic.held(id), Some((vec![], vec![])));
    }

    blocked(run(&mut harness, json!({ "key": { "key": "a" } }), &one), "locked");
    blocked(run(&mut harness, json!({ "pointer-button": {} }), &one), "locked");
    blocked(
        run(&mut harness, json!({ "pointer-move": { "x": 1.0, "y": 1.0 } }), &one),
        "locked",
    );
    blocked(
        run(&mut harness, json!({ "pointer-scroll": { "dy": 1.0 } }), &one),
        "locked",
    );
    // Releases pass (of nothing held, they do nothing), and so does release-input.
    let release = json!({ "key": { "key": "a", "state": "release" } });
    assert!(run(&mut harness, release, &one).is_ok());
    assert!(run(&mut harness, json!("release-input"), &one).is_ok());
    assert!(input(&mut harness, &mut app).is_empty(), "nothing reached the client");

    harness.state.on_lock_changed(false);
    assert_eq!(harness.state.synthetic_gate(), Ok(()));
    assert!(run(&mut harness, json!({ "key": { "key": "a" } }), &one).is_ok());
    assert_eq!(input(&mut harness, &mut app), [key(EV_A, true), key(EV_A, false)]);
}

#[test]
fn a_dialog_blocks_presses_and_takes_nothing_held_from_a_source() {
    let Some((mut harness, mut app)) = focused() else {
        return;
    };
    let ctx = ipc(1, &[Class::Input]);
    let press = json!({ "key": { "key": "ctrl+a", "state": "press" } });
    assert!(run(&mut harness, press, &ctx).is_ok());
    let left = json!({ "pointer-button": { "state": "press" } });
    assert!(run(&mut harness, left, &ctx).is_ok());
    assert_eq!(
        input(&mut harness, &mut app),
        [key(EV_CTRL, true), key(EV_A, true), button(BTN_LEFT, true)]
    );

    // The colour picker, as the portal asks for it.
    let owner = ModalOwner::ColorPicker(ObjectId::null());
    harness
        .state
        .ui_open(Modal::new(ColorPicker::new(None)), owner.clone(), None);
    assert!(harness.state.ui.is_modal(), "the picker holds the seat");
    assert_eq!(harness.state.synthetic_gate(), Err(GateReason::Dialog));
    let id = source(&harness, 1).unwrap();
    assert_eq!(harness.state.synthetic.held(id), Some((vec![], vec![])));
    let keyboard = harness.state.seat.get_keyboard().unwrap();
    assert!(
        keyboard.pressed_keys().is_empty(),
        "the seat holds no key of the connection"
    );

    blocked(run(&mut harness, json!({ "key": { "key": "Return" } }), &ctx), "dialog");
    blocked(run(&mut harness, json!({ "key": { "code": 1 } }), &ctx), "dialog");
    blocked(run(&mut harness, json!({ "pointer-button": {} }), &ctx), "dialog");
    blocked(
        run(
            &mut harness,
            json!({ "pointer-move-relative": { "dx": 5.0, "dy": 0.0 } }),
            &ctx,
        ),
        "dialog",
    );
    assert!(harness.state.ui.is_modal(), "nothing the IPC sent answered the picker");
    assert!(keyboard.pressed_keys().is_empty());

    harness.state.ui.remove_owner(owner);
    harness.state.ui_apply();
    assert!(!harness.state.ui.is_modal());
    assert_eq!(harness.state.synthetic_gate(), Ok(()));
    app.sync(&mut harness);
    app.events();
    assert!(run(&mut harness, json!({ "key": { "key": "a" } }), &ctx).is_ok());
    assert_eq!(input(&mut harness, &mut app), [key(EV_A, true), key(EV_A, false)]);
}

#[test]
fn a_closed_connection_releases_what_it_holds() {
    let Some((mut harness, mut app)) = focused() else {
        return;
    };
    let ctx = ipc(4, &[Class::Input]);
    let press = json!({ "key": { "key": "ctrl+t", "state": "press" } });
    assert!(run(&mut harness, press, &ctx).is_ok());
    let left = json!({ "pointer-button": { "state": "press" } });
    assert!(run(&mut harness, left, &ctx).is_ok());
    assert_eq!(
        input(&mut harness, &mut app),
        [key(EV_CTRL, true), key(EV_T, true), button(BTN_LEFT, true)]
    );

    harness.state.on_ipc_connection_closed(ConnId(4));
    assert_eq!(
        input(&mut harness, &mut app),
        [key(EV_T, false), key(EV_CTRL, false), button(BTN_LEFT, false)],
        "last pressed first, then the buttons"
    );
    assert_eq!(source(&harness, 4), None, "the source is gone");
    // Another connection closing changes nothing.
    harness.state.on_ipc_connection_closed(ConnId(5));
    assert!(input(&mut harness, &mut app).is_empty());
}

#[test]
fn release_input_and_release_lift_only_what_the_connection_holds() {
    let Some((mut harness, mut app)) = focused() else {
        return;
    };
    let ctx = ipc(1, &[Class::Input]);
    let other = ipc(2, &[Class::Input]);
    let press = json!({ "key": { "key": "ctrl+t", "state": "press" } });
    assert!(run(&mut harness, press, &ctx).is_ok());
    input(&mut harness, &mut app);

    // Another connection cannot lift them.
    let release = json!({ "key": { "key": "ctrl+t", "state": "release" } });
    assert!(run(&mut harness, release.clone(), &other).is_ok());
    assert!(run(&mut harness, json!("release-input"), &other).is_ok());
    assert!(input(&mut harness, &mut app).is_empty());

    // `release` lifts the key, then its modifiers.
    assert!(run(&mut harness, release, &ctx).is_ok());
    assert_eq!(input(&mut harness, &mut app), [key(EV_T, false), key(EV_CTRL, false)]);

    let press = json!({ "key": { "key": "shift+a", "state": "press" } });
    assert!(run(&mut harness, press, &ctx).is_ok());
    input(&mut harness, &mut app);
    assert!(run(&mut harness, json!("release-input"), &ctx).is_ok());
    assert_eq!(input(&mut harness, &mut app), [key(EV_A, false), key(EV_SHIFT, false)]);
}

#[test]
fn a_connection_over_its_rate_is_refused_whole() {
    let Some((mut harness, mut app)) = focused() else {
        return;
    };
    let ctx = ipc(1, &[Class::Input]);
    let click = json!({ "pointer-button": {} });
    let mut clicks = 0;
    let err = loop {
        match run(&mut harness, click.clone(), &ctx) {
            Ok(_) => clicks += 1,
            Err(err) => break err,
        }
        assert!(clicks < 10_000, "the bucket never ran out");
    };
    assert_eq!(err.code, ErrorCode::RateLimited);
    let retry = err.data.as_ref().and_then(|data| data["retry_ms"].as_u64());
    assert!(retry.is_some_and(|ms| (1..=2).contains(&ms)), "{:?}", err.data);
    assert!(clicks >= 100, "a burst of 200 events is 100 clicks");
    let buttons = input(&mut harness, &mut app);
    assert_eq!(buttons.len(), 2 * clicks, "the refused click sent nothing");
}

#[test]
fn keys_the_layout_lacks_are_unmapped_and_bad_chords_invalid() {
    let Some((mut harness, mut app)) = focused() else {
        return;
    };
    let ctx = ipc(1, &[Class::Input]);
    let err = run(&mut harness, json!({ "key": { "key": "Cyrillic_a" } }), &ctx).unwrap_err();
    assert_eq!(err.code, ErrorCode::UnmappedKey);
    assert!(err.message.contains("send-keys"), "{}", err.message);
    let err = run(&mut harness, json!({ "key": { "key": "Super+Nonsense" } }), &ctx).unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidParams);
    // An evdev code needs no keymap.
    assert!(run(&mut harness, json!({ "key": { "code": EV_A } }), &ctx).is_ok());
    assert_eq!(input(&mut harness, &mut app), [key(EV_A, true), key(EV_A, false)]);
}

#[test]
fn pointer_actions_move_and_scroll() {
    let Some((mut harness, _app)) = focused() else {
        return;
    };
    let ctx = ipc(1, &[Class::Input]);
    assert!(run(&mut harness, json!({ "pointer-move": { "x": 10.5, "y": 20.25 } }), &ctx).is_ok());
    assert_eq!(harness.pointer(), (10.5, 20.25).into());
    assert!(run(
        &mut harness,
        json!({ "pointer-move-relative": { "dx": 4.5, "dy": -0.25 } }),
        &ctx
    )
    .is_ok());
    assert_eq!(harness.pointer(), (15.0, 20.0).into());
    // Off the output: to the nearest point on it.
    assert!(run(
        &mut harness,
        json!({ "pointer-move": { "x": -5.0, "y": 5000.0 } }),
        &ctx
    )
    .is_ok());
    assert_eq!(harness.pointer(), (0.0, 1079.0).into());
    assert!(run(&mut harness, json!({ "pointer-scroll": { "dy": 2.0 } }), &ctx).is_ok());
}
