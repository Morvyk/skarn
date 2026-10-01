//! The lock screen in the whole compositor with both helpers faked (contract A12): the lock and
//! its unlock only through PAM's `Unlocked`, the keys a person types and those a program types,
//! the keyboard given back at the unlock, the refused lock (A11), logind's `Lock` and the sleep
//! lock through CORE.5, the panel switched off while locked, and nothing logged at `error`.
//! The password is testkit's `TEST_PASSWORD`, never a real one.

use std::time::Duration;

use serde_json::json;
use skarn_ipc::action::Action;
use skarn_panel_proto::{
    auth::{FromAuth, Service, ServiceState, ToAuth, UnlockOutcome},
    common::Unavailable,
    panel::{Event, ToHelper},
};
use smithay::backend::input::KeyState;

use super::*;
use crate::{
    input::{seat_tests::Watchdog, InputSource},
    ipc::actions::{ActionContext, ActionStart},
    lock::{LockStart, PhaseKind},
    panel::testkit::{PanelHarness, OUT},
    state::KeyboardFocusTarget,
};

/// testkit's `TEST_PASSWORD` (`skarn_testkit::TEST_PASSWORD`, which the root crate does not link).
const PASSWORD: &str = "skarn-test-password";

/// The xkb keycode of `a` (evdev 30 + 8).
const KEY_A: u32 = 38;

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

/// The `lock` action, as `Super+L` runs it.
fn lock_action(h: &mut PanelHarness) -> Result<skarn_ipc::ActionReply, skarn_ipc::ErrorBody> {
    match h.state.run_action(&Action::Lock {}, &ActionContext::bind()) {
        ActionStart::Done(result) => result,
        ActionStart::Pending(_) => panic!("lock answers at once"),
    }
}

/// Locks with the action; the lock screen shows on the output.
fn lock(h: &mut PanelHarness) -> u64 {
    lock_action(h).expect("the lock action locks");
    h.turn();
    assert_eq!(h.state.lock.phase(), PhaseKind::Internal);
    h.anchor("lock");
    h.state.lock.generation()
}

fn dots(h: &PanelHarness) -> usize {
    h.state.panel.ui.lock.dots()
}

/// The next `UnlockTry` Skarn sends skarn-auth (other messages skipped), with its secret.
fn unlock_try(h: &mut PanelHarness) -> Vec<u8> {
    loop {
        if let ToAuth::UnlockTry { secret, .. } = h.auth_next() {
            return secret.expose().to_vec();
        }
    }
}

/// Types the password and Enter; returns what skarn-auth received.
fn submit(h: &mut PanelHarness, password: &str) -> Vec<u8> {
    type_text(h, password);
    assert_eq!(dots(h), password.chars().count());
    h.key("Return");
    let sent = unlock_try(h);
    assert_eq!(dots(h), 0, "the field is emptied as it is sent");
    sent
}

#[test]
fn internal_phase_transitions() {
    let Some(mut h) = PanelHarness::new() else {
        return;
    };
    let _watchdog = Watchdog::new("the lock screen's phases");
    assert_eq!(
        h.state.testctl_panel_layout(OUT).unwrap()["lock"],
        json!({"phase": "unlocked", "internal": false})
    );
    let generation = lock(&mut h);
    assert!(h.state.is_locked());
    assert_eq!(
        h.state.testctl_panel_layout(OUT).unwrap()["lock"],
        json!({"phase": "locked", "internal": true})
    );
    // Only the secure band shows: no bar, no anchor of it.
    let keys: Vec<String> = h.anchors().into_iter().map(|(_, anchor)| anchor.key).collect();
    assert!(keys.contains(&"lock:field".to_owned()), "{keys:?}");
    assert!(!keys.contains(&"launcher".to_owned()), "{keys:?}");
    assert_eq!(h.anchor("lock:field").1.label.as_deref(), Some("0"));

    // Locking again is fine and changes nothing.
    assert!(lock_action(&mut h).is_ok());
    assert_eq!(h.state.lock_internal(LockReason::Idle), LockStart::Already);
    assert_eq!(h.state.lock.generation(), generation);

    // Only this lock's generation unlocks it.
    assert!(!h.state.unlock_internal(generation + 1));
    assert!(h.state.is_locked());
    assert!(h.state.unlock_internal(generation));
    h.turn();
    assert_eq!(h.state.lock.phase(), PhaseKind::Unlocked);
    assert!(!h.state.panel.ui.lock.shown());
    assert!(h.state.panel.ui.lock_surfaces().is_empty());
    assert!(!h.state.panel.host.is_open(Band::Secure, None));
    assert_eq!(
        h.state.testctl_panel_layout(OUT).unwrap()["lock"],
        json!({"phase": "unlocked", "internal": false})
    );
    // The next lock is a new generation.
    assert!(lock(&mut h) > generation);
}

#[test]
fn only_auth_success_unlocks() {
    let Some(mut h) = PanelHarness::new() else {
        return;
    };
    let _watchdog = Watchdog::new("only PAM unlocks");
    lock(&mut h);
    h.auth.watch_secret(PASSWORD);

    // A wrong password: still locked, the field empty, "Wrong password" under it.
    assert_eq!(submit(&mut h, "wrong-one"), b"wrong-one");
    assert!(matches!(h.state.panel.ui.lock.conversation, Conversation::Checking(_)));
    // While it runs the field takes nothing.
    type_text(&mut h, "x");
    assert_eq!(dots(&h), 0);
    h.auth.pam_result(false);
    h.turn_until("the wrong password", |state| {
        state.panel.ui.lock.conversation == Conversation::Idle
    });
    assert!(h.state.is_locked());
    assert_eq!(h.anchor("lock:error").1.label.as_deref(), Some(strings::LOCK_WRONG));

    // An error, and a restarting service: still locked, each said.
    submit(&mut h, PASSWORD);
    h.auth
        .pam_outcome(UnlockOutcome::Error("pam_unix: something broke".into()));
    h.turn_until("the error", |state| {
        state.panel.ui.lock.conversation == Conversation::Idle
    });
    assert!(h.state.is_locked());
    assert_eq!(
        h.anchor("lock:error").1.label.as_deref(),
        Some("pam_unix: something broke")
    );

    // The unlock action does not exist, and a logind lock or another lock action leaves it be.
    assert!(lock_action(&mut h).is_ok());
    assert!(h.state.is_locked());

    // PAM's yes for another attempt is not this one's.
    assert_eq!(submit(&mut h, PASSWORD), PASSWORD.as_bytes());
    let attempt = h.auth.attempt().unwrap();
    h.auth.send(&FromAuth::UnlockResult {
        attempt: attempt + 7,
        outcome: UnlockOutcome::Unlocked,
    });
    h.turn();
    h.turn();
    assert!(h.state.is_locked());

    // Its own yes unlocks.
    h.auth.pam_result(true);
    h.turn_until("the unlock", |state| !state.is_locked());
    assert!(!h.state.panel.ui.lock.shown());
    assert!(h.state.panel.ui.lock_surfaces().is_empty());
}

#[test]
fn a_second_prompt_is_answered_from_the_field() {
    let Some(mut h) = PanelHarness::new() else {
        return;
    };
    let _watchdog = Watchdog::new("a second prompt");
    lock(&mut h);
    submit(&mut h, PASSWORD);
    h.auth.pam_prompt(true, "Verification code: ");
    h.turn_until("the prompt", |state| {
        matches!(state.panel.ui.lock.conversation, Conversation::Prompt(_))
    });
    assert_eq!(h.state.panel.ui.lock.placeholder, "Verification code");
    type_text(&mut h, "123");
    h.key("Return");
    loop {
        match h.auth_next() {
            ToAuth::UnlockRespond { secret, .. } => {
                assert_eq!(secret.expose(), b"123");
                break;
            }
            other => assert!(!matches!(other, ToAuth::UnlockTry { .. }), "a new attempt"),
        }
    }
    h.auth.pam_info(false, "Your password has expired; change it soon");
    h.auth.pam_result(true);
    h.turn_until("the unlock", |state| !state.is_locked());
}

#[test]
fn escape_clears_the_field_and_a_field_left_alone_is_zeroed() {
    let Some(mut h) = PanelHarness::new() else {
        return;
    };
    let _watchdog = Watchdog::new("Escape and the idle field");
    lock(&mut h);
    type_text(&mut h, "abc");
    assert_eq!(dots(&h), 3);
    h.key("BackSpace");
    assert_eq!(dots(&h), 2);
    h.key("Escape");
    assert_eq!(dots(&h), 0);
    // Enter on an empty field sends nothing (past the lock's own news).
    while h.auth.try_next().is_some() {}
    h.key("Return");
    h.auth.nothing_for(Duration::from_millis(20));
    assert_eq!(h.state.panel.ui.lock.conversation, Conversation::Idle);
    type_text(&mut h, "abc");
    assert!(h.state.panel.ui.lock.clear_timer.is_some(), "the idle clear is armed");
}

#[test]
fn internal_lock_routes_physical_keys_only() {
    let Some(mut h) = PanelHarness::new() else {
        return;
    };
    let _watchdog = Watchdog::new("physical keys only");
    let mut app = h.connect();
    let _window = app.window(&mut h, 200, 100);
    lock(&mut h);
    assert!(h.state.keyboard_focus().is_none(), "nobody has the keyboard (A10)");

    // A program's key reaches nothing, not even with binds.
    for binds in [false, true] {
        (*h).key(KEY_A, KeyState::Pressed, InputSource::Synthetic(1), binds);
        (*h).key(KEY_A, KeyState::Released, InputSource::Synthetic(1), binds);
        h.turn();
    }
    assert_eq!(dots(&h), 0, "a typist's key never reaches the field");
    // A person's does, and the client under the lock hears nothing of it.
    app.events();
    h.key("a");
    assert_eq!(dots(&h), 1);
    app.sync(&mut h);
    let heard = app.events();
    assert!(
        !heard.iter().any(|event| event.starts_with("keyboard.key")),
        "{heard:?}"
    );
    assert!(h.state.keyboard_focus().is_none());
}

#[test]
fn unlock_restores_focus() {
    let Some(mut h) = PanelHarness::new() else {
        return;
    };
    let _watchdog = Watchdog::new("the focus at the unlock");
    let mut app = h.connect();
    let _window = app.window(&mut h, 200, 100);
    let before = h.state.keyboard_focus();
    assert!(
        matches!(before, Some(KeyboardFocusTarget::Window(_))),
        "the window has the keyboard: {before:?}"
    );
    lock(&mut h);
    assert!(h.state.keyboard_focus().is_none());
    submit(&mut h, PASSWORD);
    h.auth.pam_result(true);
    h.turn_until("the unlock", |state| !state.is_locked());
    assert_eq!(h.state.keyboard_focus(), before, "the window has the keyboard back");
}

#[test]
fn locking_is_refused_when_pam_cannot_unlock() {
    let Some(mut h) = PanelHarness::new() else {
        return;
    };
    let _watchdog = Watchdog::new("a refused lock");
    h.auth.status(
        Service::Pam,
        ServiceState::Unavailable {
            reason: Unavailable::NotInstalled,
            detail: "no PAM service file skarn-lock".into(),
        },
    );
    h.turn_until("PAM unavailable", |state| !state.panel_can_lock());
    let err = lock_action(&mut h).unwrap_err();
    assert_eq!(err.code, skarn_ipc::ErrorCode::Unsupported);
    assert_eq!(err.data, Some(json!({ "feature": "auth" })));
    assert!(!h.state.is_locked());
    assert_eq!(h.state.lock_internal(LockReason::Idle), LockStart::Refused);

    // The sleep lock refused: answered at once, the session unlocked.
    h.helper.event(Event::SleepImminent { cookie: 3 });
    h.helper.done();
    loop {
        if h.helper_next() == (ToHelper::SleepLockReady { cookie: 3 }) {
            break;
        }
    }
    assert!(!h.state.is_locked());
}

#[test]
fn the_sleep_notice_locks_and_then_answers() {
    let Some(mut h) = PanelHarness::new() else {
        return;
    };
    let _watchdog = Watchdog::new("the sleep lock");
    h.helper.event(Event::SleepImminent { cookie: 7 });
    h.helper.done();
    let mut heard = Vec::new();
    loop {
        let message = h.helper_next();
        if message == (ToHelper::SleepLockReady { cookie: 7 }) {
            // Every output of this harness is without backend state: dark, so shown.
            assert_eq!(h.state.lock.phase(), PhaseKind::Internal);
            break;
        }
        heard.push(message);
    }
    assert!(heard.contains(&ToHelper::LockState { locked: true }), "{heard:?}");

    // logind's `Lock` while locked: nothing new.
    let generation = h.state.lock.generation();
    h.helper.event(Event::LockRequested);
    h.helper.done();
    h.turn();
    h.turn();
    assert_eq!(h.state.lock.generation(), generation);
}

#[test]
fn logind_lock_request_locks() {
    let Some(mut h) = PanelHarness::new() else {
        return;
    };
    let _watchdog = Watchdog::new("logind's Lock");
    h.helper.event(Event::LockRequested);
    h.helper.done();
    h.turn_until("the lock", |state| state.lock.phase() == PhaseKind::Internal);
}

#[test]
fn switching_the_panel_off_waits_for_the_unlock() {
    let Some(mut h) = PanelHarness::new() else {
        return;
    };
    let _watchdog = Watchdog::new("the panel off while locked");
    lock(&mut h);
    let on = h.state.config.clone();
    let mut off = on.clone();
    off.general.panel = false;
    h.state.config = off.clone();
    h.state.apply_panel_config(&on, &off);
    h.turn();
    assert!(h.state.panel.enabled, "the lock screen is the panel's");
    assert!(h.state.panel.ui.lock.shown());
    // A second reload meanwhile changes nothing either.
    h.state.apply_panel_config(&off, &off);
    h.turn();
    assert!(h.state.panel.enabled && h.state.panel.host.is_open(Band::Secure, None));

    submit(&mut h, PASSWORD);
    h.auth.pam_result(true);
    h.turn_until("the unlock", |state| !state.is_locked());
    h.turn_until("the panel off", |state| !state.panel.enabled);
    assert!(h.state.panel.host.is_empty());
}

#[test]
fn caps_lock_shows_under_the_field() {
    let Some(mut h) = PanelHarness::new() else {
        return;
    };
    let _watchdog = Watchdog::new("Caps Lock");
    lock(&mut h);
    assert!(!h.anchors().iter().any(|(_, anchor)| anchor.key == "lock:caps"));
    h.key("Caps_Lock");
    assert_eq!(h.anchor("lock:caps").1.label.as_deref(), Some(strings::CAPS_LOCK_ON));
    h.key("Caps_Lock");
    assert!(!h.anchors().iter().any(|(_, anchor)| anchor.key == "lock:caps"));
}

#[test]
fn the_placeholder_is_pams_prompt_without_its_colon_and_the_field_shakes() {
    assert_eq!(placeholder("Password: "), "Password");
    assert_eq!(placeholder("Verification code:"), "Verification code");
    assert_eq!(placeholder("  "), strings::LOCK_PASSWORD);
    assert_eq!(shake_offset(Duration::ZERO), 0);
    assert!((1..=8).contains(&shake_offset(Duration::from_millis(15)).abs()));
    assert_eq!(shake_offset(SHAKE), 0);
    assert_eq!(shake_offset(Duration::from_secs(1)), 0);
}

/// Set to run [`lock_and_unlock_log_child`].
const LOG_CHILD: &str = "SKARN_LOCK_SCREEN_LOG_CHILD";

/// A `MakeWriter` into a shared buffer.
#[derive(Clone, Default)]
struct Captured(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for Captured {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Captured {
    type Writer = Captured;

    fn make_writer(&'a self) -> Captured {
        self.clone()
    }
}

/// A lock, a wrong password, the right one and the unlock log nothing at `error` (the focus
/// rules of A10 hold: the keyboard is nobody's all along) and never the password. Runs in a
/// process of its own ([`lock_and_unlock_log_child`]), as `tracing` caches whether a call site
/// is enabled across threads.
#[test]
fn no_error_is_logged_during_an_internal_lock_and_unlock() {
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "panel::lock_screen::tests::lock_and_unlock_log_child",
            "--exact",
            "--test-threads=1",
            "--nocapture",
        ])
        .env(LOG_CHILD, "1")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stdout}\n{stderr}");
    assert!(stdout.contains("1 passed"), "the child ran nothing:\n{stdout}");
}

/// The lock and unlock of [`no_error_is_logged_during_an_internal_lock_and_unlock`], at `trace`.
/// Returns at once unless that test runs it alone in a child process.
#[test]
fn lock_and_unlock_log_child() {
    if std::env::var_os(LOG_CHILD).is_none() {
        return;
    }
    let captured = Captured::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(captured.clone())
        .with_max_level(tracing::Level::TRACE)
        .with_ansi(false)
        .finish();
    let ran = tracing::subscriber::with_default(subscriber, || {
        let Some(mut h) = PanelHarness::new() else {
            return false;
        };
        let mut app = h.connect();
        let _window = app.window(&mut h, 200, 100);
        lock(&mut h);
        submit(&mut h, "wrong-one");
        h.auth.pam_result(false);
        h.turn_until("the wrong password", |state| {
            state.panel.ui.lock.conversation == Conversation::Idle
        });
        submit(&mut h, PASSWORD);
        h.auth.pam_result(true);
        h.turn_until("the unlock", |state| !state.is_locked());
        h.turn();
        true
    });
    let log = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
    if !ran {
        return;
    }
    assert!(log.contains("session locked by the lock screen"), "{log}");
    assert!(log.contains("session unlocked"), "{log}");
    assert!(!log.contains("ERROR"), "an error was logged:\n{log}");
    assert!(!log.contains(PASSWORD), "the password in the log:\n{log}");
}
