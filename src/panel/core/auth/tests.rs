//! The auth glue in process (01 §13.2, contract A11, A12): a whole compositor
//! ([`crate::input::seat_tests::Harness`]) with test peers attached in the places of both
//! helpers, turned as the main loop turns it, the core's clock moved by hand for the attempts'
//! deadlines and the sleep lock's patience. The lock is set directly
//! ([`Skarn::lock_abandoned_for_test`]); the sleep lock with a real client locker, which needs
//! frames, is in the lock's own tests (`src/lock/tests.rs`).

use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use skarn_panel_proto::{
    auth::{
        FromAuth, HelperHello, Identity, IdentityKind, PolkitOutcome, PolkitRequest, Service, ServiceState, ToAuth,
        UnlockOutcome,
    },
    common::Unavailable,
    panel::{Event, Service as PanelService, ToHelper, ToSkarn},
    testing::Peer,
    Secret, BUILD_ID,
};
use smithay::reexports::calloop::timer::{TimeoutAction, Timer};

use super::{
    can_lock, lock_shown, sleep_lock_due, AttemptId, PolkitEvent, UnlockEvent, ATTEMPT_KILL, ATTEMPT_TIMEOUT,
    MAX_POLKIT, SLEEP_LOCK_PATIENCE,
};
use crate::{
    helpers::{Failure, ProcState},
    input::seat_tests::Harness,
    lock::PhaseKind,
    panel::{core::PanelEvent, stats::HelperState},
    portal::supervisor::GateWaiter,
    state::Skarn,
};

/// One main-loop turn as the backend runs it: the sources, then the panel's step.
fn turn(h: &mut Harness) {
    h.dispatch();
    h.state.panel_refresh();
}

/// Turns until `done` holds, for at most 10 s.
fn turn_until(h: &mut Harness, what: &str, done: impl Fn(&Skarn) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !done(&h.state) {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        h.event_loop
            .dispatch(Some(Duration::from_millis(5)), &mut h.state)
            .expect("the event loop dispatches");
        h.state.panel_refresh();
    }
}

/// Moves the core's clock and has the next turn look at the deadlines, as its timer would.
fn advance(h: &mut Harness, by: Duration) {
    h.state.panel.core.clock.advance(by);
    h.state.panel.core.dirty = true;
    turn(h);
}

/// Both helpers' places taken by peers, past both handshakes; skarn-auth reported `services`.
struct Peers {
    panel: Peer,
    auth: Peer,
}

fn connected(h: &mut Harness, services: &[(Service, ServiceState)]) -> Peers {
    h.state.config.general.panel = true;
    // The tests play the lock screen's part themselves (S2 CMP.14 locks on the sleep notice).
    h.state.panel.ui.lock.deaf = true;
    // ... and the polkit dialog's (S2 CMP.15).
    h.state.panel.polkit.deaf = true;
    let (mut panel, panel_fd) = Peer::pair().unwrap();
    let (mut auth, auth_fd) = Peer::pair().unwrap();
    h.state.attach_for_test(panel_fd, Some(auth_fd));
    assert!(matches!(panel.recv::<ToHelper>().unwrap().0, ToHelper::Hello(_)));
    match auth.recv::<ToAuth>().unwrap().0 {
        ToAuth::Hello(hello) => {
            assert_eq!(hello.build, BUILD_ID);
            assert_eq!(hello.skarn_pid, std::process::id());
            assert_eq!(hello.config.pam_service, "skarn-lock");
            assert!(!hello.locked);
        }
        other => panic!("{other:?} before the hello"),
    }
    panel
        .send(
            &ToSkarn::Hello(skarn_panel_proto::panel::HelperHello {
                build: BUILD_ID,
                pid: 4242,
                version: "0.1.0 (test)".into(),
                services: vec![PanelService::SleepLock],
            }),
            Vec::new(),
        )
        .unwrap();
    auth.send(
        &FromAuth::Hello(HelperHello {
            build: BUILD_ID,
            pid: 4343,
            version: "0.1.0 (auth)".into(),
            services: vec![Service::Pam, Service::Polkit],
        }),
        Vec::new(),
    )
    .unwrap();
    for (service, state) in services {
        auth.send(
            &FromAuth::Status {
                service: *service,
                state: state.clone(),
            },
            Vec::new(),
        )
        .unwrap();
    }
    turn_until(h, "both handshakes", |state| {
        state.panel.core.connected()
            && state.panel.core.auth.connected()
            && state.panel.core.auth.services.len() == services.len()
    });
    h.state.panel_take_heard();
    Peers { panel, auth }
}

const READY: &[(Service, ServiceState)] = &[
    (Service::Pam, ServiceState::Ready),
    (Service::Polkit, ServiceState::Ready),
];

/// The events the UI would take now.
fn events(h: &mut Harness) -> Vec<PanelEvent> {
    h.state.panel_take_heard().1
}

/// How many events the UI took or would take now (`panel_ui_refresh` takes them, L32).
fn heard(state: &Skarn) -> usize {
    state.panel.core.events.len() + state.panel.ui.heard.1.len()
}

fn secret(text: &str) -> Secret {
    Secret::from_bytes(text.as_bytes()).unwrap()
}

/// Nothing arrives at `peer` within a short wait.
fn nothing_for<T: skarn_panel_proto::WireMessage + std::fmt::Debug>(peer: &mut Peer, what: &str) {
    peer.set_timeout(Duration::from_millis(50));
    match peer.recv::<T>() {
        Err(skarn_panel_proto::testing::PeerError::Timeout) => {}
        other => panic!("{what}: {other:?}"),
    }
    peer.set_timeout(skarn_panel_proto::testing::DEFAULT_TIMEOUT);
}

#[test]
fn the_polkit_agents_final_state_opens_the_startup_gate() {
    let Some(mut h) = Harness::new() else {
        return;
    };
    h.state.portal.gate.wait_for(GateWaiter::AuthAgent);
    h.state.panel.core.auth.gate_pending = true;
    let peers = connected(&mut h, &[(Service::Polkit, ServiceState::Starting)]);
    let status = h.state.panel_status().auth;
    assert_eq!(status.state, HelperState::Running);
    assert_eq!(status.version.as_deref(), Some("0.1.0 (auth)"));
    assert!(
        h.state
            .portal
            .gate
            .pending()
            .any(|waiter| waiter == GateWaiter::AuthAgent),
        "Starting is not final"
    );
    peers
        .auth
        .send(
            &FromAuth::Status {
                service: Service::Polkit,
                state: ServiceState::Taken {
                    owner_pid: None,
                    owner: None,
                },
            },
            Vec::new(),
        )
        .unwrap();
    turn_until(&mut h, "the agent's state", |state| {
        !state
            .portal
            .gate
            .pending()
            .any(|waiter| waiter == GateWaiter::AuthAgent)
    });
    assert!(matches!(
        h.state.panel.core.auth.services[&Service::Polkit],
        ServiceState::Taken { .. }
    ));
}

/// An attempt has 60 s: then the lock screen hears it timed out and skarn-auth is told to
/// cancel it; with still no result at 90 s skarn-auth is killed (its PAM module hangs) and
/// restarted. A result after the timeout is dropped.
#[test]
fn an_attempt_times_out_at_60_s_and_a_hung_skarn_auth_is_killed_at_90_s() {
    let Some(mut h) = Harness::new() else {
        return;
    };
    let mut peers = connected(&mut h, READY);
    let attempt = h.state.panel_unlock(secret("pw one"));
    assert_eq!(attempt, AttemptId(1));
    turn(&mut h);
    match peers.auth.recv::<ToAuth>().unwrap().0 {
        ToAuth::UnlockTry { attempt, secret } => {
            assert_eq!(attempt, 1);
            assert_eq!(secret.expose(), b"pw one");
        }
        other => panic!("{other:?}"),
    }
    assert!(h.state.panel.core.auth.attempt_in_flight());
    assert!(h.state.panel.core.wake.is_some(), "a timer for the attempt's deadline");

    advance(&mut h, ATTEMPT_TIMEOUT - Duration::from_secs(1));
    assert!(events(&mut h).is_empty(), "not yet");
    nothing_for::<ToAuth>(&mut peers.auth, "before the timeout");
    advance(&mut h, Duration::from_secs(1));
    assert_eq!(events(&mut h), [PanelEvent::Unlock(UnlockEvent::TimedOut { attempt })]);
    assert_eq!(
        peers.auth.recv::<ToAuth>().unwrap().0,
        ToAuth::UnlockCancel { attempt: 1 }
    );
    assert!(!h.state.panel.core.auth.attempt_in_flight());

    advance(&mut h, ATTEMPT_KILL - ATTEMPT_TIMEOUT - Duration::from_secs(1));
    assert_eq!(h.state.panel.core.auth.test.kills, 0);
    advance(&mut h, Duration::from_secs(1));
    assert_eq!(h.state.panel.core.auth.test.kills, 1, "killed at 90 s");
    assert!(peers.auth.wait_closed().is_ok());
    assert!(
        h.state.panel.core.auth.helper.is_backing_off(),
        "restarted by the policy"
    );
    assert_eq!(h.state.panel_status().auth.state, HelperState::Restarting);
    assert!(
        events(&mut h).is_empty(),
        "the attempt was over for the lock screen already"
    );
    assert!(h.state.panel_can_lock(), "restarting: locking still works");

    // While skarn-auth restarts, an attempt ends at once, the lock staying.
    let attempt = h.state.panel_unlock(secret("pw two"));
    assert_eq!(
        events(&mut h),
        [PanelEvent::Unlock(UnlockEvent::Result {
            attempt,
            outcome: UnlockOutcome::ServiceRestarting,
        })]
    );
}

/// A second prompt goes to the lock screen and its answer back; the result ends the attempt;
/// a result arriving after the timeout is dropped; skarn-auth ending takes the attempt in
/// flight with it (`ServiceRestarting`).
#[test]
fn prompts_answers_and_results_follow_the_attempt() {
    let Some(mut h) = Harness::new() else {
        return;
    };
    let mut peers = connected(&mut h, READY);
    let attempt = h.state.panel_unlock(secret("first"));
    turn(&mut h);
    assert!(matches!(
        peers.auth.recv::<ToAuth>().unwrap().0,
        ToAuth::UnlockTry { .. }
    ));
    for msg in [
        FromAuth::UnlockInfo {
            attempt: 1,
            error: false,
            text: "Touch the key".into(),
        },
        FromAuth::UnlockPrompt {
            attempt: 1,
            echo: false,
            text: "Verification code: ".into(),
        },
        // Of no attempt in flight: dropped.
        FromAuth::UnlockPrompt {
            attempt: 9,
            echo: true,
            text: "x".into(),
        },
    ] {
        peers.auth.send(&msg, Vec::new()).unwrap();
    }
    turn_until(&mut h, "the prompt", |state| heard(state) >= 2);
    turn(&mut h);
    assert_eq!(
        events(&mut h),
        [
            PanelEvent::Unlock(UnlockEvent::Info {
                attempt,
                error: false,
                text: "Touch the key".into()
            }),
            PanelEvent::Unlock(UnlockEvent::Prompt {
                attempt,
                echo: false,
                text: "Verification code: ".into()
            }),
        ]
    );
    h.state.panel_unlock_respond(attempt, secret("123456"));
    h.state.panel_unlock_respond(AttemptId(9), secret("never sent"));
    turn(&mut h);
    match peers.auth.recv::<ToAuth>().unwrap().0 {
        ToAuth::UnlockRespond { attempt, secret } => {
            assert_eq!(attempt, 1);
            assert_eq!(secret.expose(), b"123456");
        }
        other => panic!("{other:?}"),
    }
    peers
        .auth
        .send(
            &FromAuth::UnlockResult {
                attempt: 1,
                outcome: UnlockOutcome::Unlocked,
            },
            Vec::new(),
        )
        .unwrap();
    turn_until(&mut h, "the result", |state| !state.panel.core.auth.attempt_in_flight());
    assert_eq!(
        events(&mut h),
        [PanelEvent::Unlock(UnlockEvent::Result {
            attempt,
            outcome: UnlockOutcome::Unlocked
        })]
    );

    // Timed out, then its result: dropped.
    let late = h.state.panel_unlock(secret("second"));
    turn(&mut h);
    advance(&mut h, ATTEMPT_TIMEOUT);
    assert_eq!(
        events(&mut h),
        [PanelEvent::Unlock(UnlockEvent::TimedOut { attempt: late })]
    );
    peers
        .auth
        .send(
            &FromAuth::UnlockResult {
                attempt: late.0,
                outcome: UnlockOutcome::Unlocked,
            },
            Vec::new(),
        )
        .unwrap();
    turn_until(&mut h, "the late result", |state| {
        state.panel.core.auth.attempts.is_empty()
    });
    assert!(events(&mut h).is_empty());

    // In flight when skarn-auth goes.
    let lost = h.state.panel_unlock(secret("third"));
    turn(&mut h);
    drop(peers.auth);
    turn_until(&mut h, "the end of the link", |state| {
        !state.panel.core.auth.connected()
    });
    assert_eq!(
        events(&mut h),
        [PanelEvent::Unlock(UnlockEvent::Result {
            attempt: lost,
            outcome: UnlockOutcome::ServiceRestarting
        })]
    );
}

fn request(req: u64) -> PolkitRequest {
    PolkitRequest {
        req,
        action_id: format!("org.example.action{req}"),
        message: "Authentication is needed".into(),
        icon_name: "dialog-password".into(),
        details: Vec::new(),
        identities: vec![Identity {
            kind: IdentityKind::User,
            id: 1000,
            name: "me".into(),
        }],
    }
}

/// Requests queue, at most eight (the ninth is cancelled at once), and none is shown while the
/// session is locked; after the unlock they are shown one at a time as each ends.
#[test]
fn polkit_requests_queue_wait_for_the_unlock_and_the_ninth_is_cancelled() {
    let Some(mut h) = Harness::new() else {
        return;
    };
    let mut peers = connected(&mut h, READY);
    h.state.lock_abandoned_for_test();
    turn(&mut h);
    assert_eq!(
        peers.auth.recv::<ToAuth>().unwrap().0,
        ToAuth::LockState { locked: true }
    );
    for req in 1..=MAX_POLKIT as u64 + 1 {
        peers
            .auth
            .send(&FromAuth::PolkitBegin(request(req)), Vec::new())
            .unwrap();
    }
    turn_until(&mut h, "the requests", |state| {
        state.panel.core.auth.polkit_pending() == MAX_POLKIT
    });
    turn(&mut h);
    assert_eq!(
        peers.auth.recv::<ToAuth>().unwrap().0,
        ToAuth::PolkitCancel { req: 9 },
        "the ninth"
    );
    assert!(events(&mut h).is_empty(), "nothing shown while locked");
    assert!(h.state.panel_polkit_current().is_none());
    // The dialog cannot start a conversation for a request that is not queued.
    h.state.panel_polkit_start(9, 0);

    h.state.unlock_for_test();
    turn(&mut h);
    assert_eq!(
        peers.auth.recv::<ToAuth>().unwrap().0,
        ToAuth::LockState { locked: false }
    );
    assert_eq!(events(&mut h), [PanelEvent::Polkit(PolkitEvent::Show(request(1)))]);
    assert_eq!(h.state.panel_polkit_current(), Some(&request(1)));

    // A conversation: prompt, answer, a failure (the dialog stays), then success.
    h.state.panel_polkit_start(1, 0);
    turn(&mut h);
    assert_eq!(
        peers.auth.recv::<ToAuth>().unwrap().0,
        ToAuth::PolkitStart { req: 1, identity: 0 }
    );
    peers
        .auth
        .send(
            &FromAuth::PolkitPrompt {
                req: 1,
                echo: false,
                text: "Password: ".into(),
            },
            Vec::new(),
        )
        .unwrap();
    peers
        .auth
        .send(
            &FromAuth::PolkitResult {
                req: 1,
                outcome: PolkitOutcome::Failed,
            },
            Vec::new(),
        )
        .unwrap();
    turn_until(&mut h, "the prompt", |state| heard(state) >= 2);
    turn(&mut h);
    assert_eq!(
        events(&mut h),
        [
            PanelEvent::Polkit(PolkitEvent::Prompt {
                req: 1,
                echo: false,
                text: "Password: ".into()
            }),
            PanelEvent::Polkit(PolkitEvent::Result {
                req: 1,
                outcome: PolkitOutcome::Failed
            }),
        ]
    );
    h.state.panel_polkit_respond(1, secret("root pw"));
    h.state.panel_polkit_respond(9, secret("never sent"));
    turn(&mut h);
    match peers.auth.recv::<ToAuth>().unwrap().0 {
        ToAuth::PolkitRespond { req, secret } => {
            assert_eq!(req, 1);
            assert_eq!(secret.expose(), b"root pw");
        }
        other => panic!("{other:?}"),
    }
    peers
        .auth
        .send(
            &FromAuth::PolkitResult {
                req: 1,
                outcome: PolkitOutcome::Authorised,
            },
            Vec::new(),
        )
        .unwrap();
    turn_until(&mut h, "the success", |state| heard(state) >= 2);
    turn(&mut h);
    assert_eq!(
        events(&mut h),
        [
            PanelEvent::Polkit(PolkitEvent::Result {
                req: 1,
                outcome: PolkitOutcome::Authorised
            }),
            PanelEvent::Polkit(PolkitEvent::Show(request(2))),
        ]
    );

    // The dialog cancels the second: it goes at once, the third shows.
    h.state.panel_polkit_cancel(2);
    turn(&mut h);
    assert_eq!(peers.auth.recv::<ToAuth>().unwrap().0, ToAuth::PolkitCancel { req: 2 });
    assert_eq!(events(&mut h), [PanelEvent::Polkit(PolkitEvent::Show(request(3)))]);
    // polkitd cancels the third (shown) and the fifth (waiting).
    for req in [5, 3, 2] {
        peers.auth.send(&FromAuth::PolkitCancelled { req }, Vec::new()).unwrap();
    }
    turn_until(&mut h, "the cancels", |state| {
        state.panel.core.auth.polkit_pending() == MAX_POLKIT - 4
    });
    turn(&mut h);
    assert_eq!(
        events(&mut h),
        [
            PanelEvent::Polkit(PolkitEvent::Closed { req: 3 }),
            PanelEvent::Polkit(PolkitEvent::Show(request(4))),
        ]
    );

    // A lock while one is shown leaves it to the modal manager; skarn-auth going closes it.
    h.state.lock_abandoned_for_test();
    turn(&mut h);
    drop(peers.auth);
    turn_until(&mut h, "the end of the link", |state| {
        !state.panel.core.auth.connected()
    });
    assert_eq!(events(&mut h), [PanelEvent::Polkit(PolkitEvent::Closed { req: 4 })]);
    assert_eq!(h.state.panel.core.auth.polkit_pending(), 0);
}

/// The attempt's secret is zeroed by the time `panel_unlock` returns (the page it lived in stays
/// mapped in this thread's pool, so the very bytes are read back), and so are the answers'.
#[test]
fn secrets_are_zeroed_once_sent() {
    let Some(mut h) = Harness::new() else {
        return;
    };
    let mut peers = connected(&mut h, READY);
    let zeroed = |ptr: *const u8| {
        // The page is pooled by this thread, which makes no other secret before this read.
        unsafe { std::slice::from_raw_parts(ptr, skarn_panel_proto::MAX_SECRET) }
            .iter()
            .all(|&byte| byte == 0)
    };

    let sentinel = secret("hunter2-sentinel");
    let ptr = sentinel.page().as_ptr();
    h.state.panel_unlock(sentinel);
    assert!(zeroed(ptr), "the attempt's secret");
    turn(&mut h);
    assert!(
        !h.state.panel.core.auth.link.as_ref().unwrap().link.has_queued(),
        "sent"
    );
    assert!(matches!(
        peers.auth.recv::<ToAuth>().unwrap().0,
        ToAuth::UnlockTry { .. }
    ));

    let answer = secret("654321-sentinel");
    let ptr = answer.page().as_ptr();
    h.state.panel_unlock_respond(AttemptId(1), answer);
    assert!(zeroed(ptr), "the answer");

    // Not sent at all (no such attempt): zeroed all the same.
    let stray = secret("stray-sentinel");
    let ptr = stray.page().as_ptr();
    h.state.panel_unlock_respond(AttemptId(7), stray);
    assert!(zeroed(ptr), "a dropped answer");

    // A newline cannot be sent (polkit's line protocol): refused, zeroed, the attempt wrong.
    let newline = secret("a\nb");
    let ptr = newline.page().as_ptr();
    let attempt = h.state.panel_unlock(newline);
    assert!(zeroed(ptr));
    let changes = events(&mut h);
    assert!(
        changes.contains(&PanelEvent::Unlock(UnlockEvent::Result {
            attempt,
            outcome: UnlockOutcome::Wrong
        })),
        "{changes:?}"
    );
}

/// Set to run [`secret_log_child`].
const LOG_CHILD: &str = "SKARN_AUTH_LOG_CHILD";

/// No secret reaches the log at any level (PN-32's in-process half): the whole conversation,
/// logged at `trace`, names the messages' kinds only. Runs in a process of its own
/// ([`secret_log_child`]): `tracing` caches whether a call site is enabled across threads, so
/// other tests running meanwhile would leave the scoped subscriber deaf.
#[test]
fn secrets_never_reach_the_log() {
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "panel::core::auth::tests::secret_log_child",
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

/// A `MakeWriter` into a shared buffer.
#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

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

/// The conversation of [`secrets_never_reach_the_log`], at `trace`. Returns at once unless that
/// test runs it alone in a child process.
#[test]
fn secret_log_child() {
    if std::env::var_os(LOG_CHILD).is_none() {
        return;
    }
    let captured = Captured::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(captured.clone())
        .with_max_level(tracing::Level::TRACE)
        .with_ansi(false)
        .finish();
    tracing::subscriber::with_default(subscriber, || {
        let Some(mut h) = Harness::new() else {
            return;
        };
        let mut peers = connected(&mut h, READY);
        let attempt = h.state.panel_unlock(secret("correct-horse-sentinel"));
        turn(&mut h);
        assert!(matches!(
            peers.auth.recv::<ToAuth>().unwrap().0,
            ToAuth::UnlockTry { .. }
        ));
        peers
            .auth
            .send(
                &FromAuth::UnlockPrompt {
                    attempt: attempt.0,
                    echo: false,
                    text: "Code: ".into(),
                },
                Vec::new(),
            )
            .unwrap();
        turn_until(&mut h, "the prompt", |state| heard(state) > 0);
        h.state.panel_unlock_respond(attempt, secret("battery-staple-sentinel"));
        peers.auth.send(&FromAuth::PolkitBegin(request(1)), Vec::new()).unwrap();
        turn_until(&mut h, "the request", |state| state.panel_polkit_current().is_some());
        h.state.panel_polkit_respond(1, secret("polkit-sentinel"));
        turn(&mut h);
        let debug = format!("{:?}", h.state.panel.core);
        assert!(!debug.contains("sentinel"), "the core's Debug: {debug}");
    });
    let log = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
    assert!(log.contains("unlock-try"), "the trace lines are there:\n{log}");
    assert!(log.contains("polkit-respond"), "{log}");
    assert!(!log.contains("sentinel"), "a secret in the log:\n{log}");
}

/// The sleep lock's decision (contract A11), with the lock phase set directly: answered at the
/// deadline whatever happened; before it only once asked for and the session is not half-locked.
#[test]
fn the_sleep_lock_answers_once_the_lock_shows_or_at_its_deadline() {
    let shown = |phase: PhaseKind, ready: bool| lock_shown(phase, || ready);
    assert!(shown(PhaseKind::Unlocked, false), "unlocked: nothing to wait for");
    assert!(!shown(PhaseKind::Locking, true), "locking: `locked` not sent yet");
    assert!(
        shown(PhaseKind::Locked, false),
        "locked: every output presented a locked frame"
    );
    assert!(!shown(PhaseKind::Abandoned, false));
    assert!(shown(PhaseKind::Abandoned, true));

    for phase in [
        PhaseKind::Unlocked,
        PhaseKind::Locking,
        PhaseKind::Locked,
        PhaseKind::Abandoned,
    ] {
        for ready in [false, true] {
            let shown = shown(phase, ready);
            assert!(!sleep_lock_due(false, shown, false), "not asked, not due: {phase:?}");
            assert!(sleep_lock_due(false, shown, true), "the deadline: {phase:?}");
            assert!(sleep_lock_due(true, shown, true), "the deadline: {phase:?}");
            assert_eq!(sleep_lock_due(true, shown, false), shown, "{phase:?} {ready}");
        }
    }
}

/// Sends `SleepImminent { cookie }` in a batch and turns until the UI has it.
fn sleep_imminent(h: &mut Harness, peers: &Peers, cookie: u64) {
    peers
        .panel
        .send(&ToSkarn::Event(Event::SleepImminent { cookie }), Vec::new())
        .unwrap();
    peers.panel.send(&ToSkarn::Done { seq: cookie }, Vec::new()).unwrap();
    turn_until(h, "the sleep notice", |state| !state.panel.core.auth.sleeps.is_empty());
    assert_eq!(events(h), [PanelEvent::SleepImminent { cookie }]);
}

#[test]
fn the_sleep_lock_is_answered_when_asked_or_after_4_s() {
    let Some(mut h) = Harness::new() else {
        return;
    };
    let mut peers = connected(&mut h, READY);

    // Nobody answers: 4 s after the notice.
    sleep_imminent(&mut h, &peers, 1);
    advance(&mut h, SLEEP_LOCK_PATIENCE - Duration::from_secs(1));
    nothing_for::<ToHelper>(&mut peers.panel, "before the patience ends");
    advance(&mut h, Duration::from_secs(1));
    assert_eq!(
        peers.panel.recv::<ToHelper>().unwrap().0,
        ToHelper::SleepLockReady { cookie: 1 }
    );
    h.state.panel_sleep_lock_ready(1);
    turn(&mut h);
    nothing_for::<ToHelper>(&mut peers.panel, "answered once");

    // Locking was refused: the session is unlocked, answered at once.
    sleep_imminent(&mut h, &peers, 2);
    h.state.panel_sleep_lock_ready(2);
    turn(&mut h);
    assert_eq!(
        peers.panel.recv::<ToHelper>().unwrap().0,
        ToHelper::SleepLockReady { cookie: 2 }
    );

    // Locked (a lock whose every output is dark or shows it): at once too.
    sleep_imminent(&mut h, &peers, 3);
    h.state.lock_abandoned_for_test();
    assert!(h.state.lock_is_shown());
    h.state.panel_sleep_lock_ready(3);
    turn(&mut h);
    assert_eq!(
        peers.panel.recv::<ToHelper>().unwrap().0,
        ToHelper::LockState { locked: true }
    );
    assert_eq!(
        peers.panel.recv::<ToHelper>().unwrap().0,
        ToHelper::SleepLockReady { cookie: 3 }
    );
    h.state.unlock_for_test();

    // The helper going away takes its inhibitor: nothing waits any more.
    sleep_imminent(&mut h, &peers, 4);
    drop(peers.panel);
    turn_until(&mut h, "the end of the link", |state| !state.panel.core.connected());
    assert!(h.state.panel.core.auth.sleeps.is_empty());
}

/// A registration token for a `Backoff` state.
fn token(h: &Harness) -> smithay::reexports::calloop::RegistrationToken {
    h.state
        .handle
        .insert_source(Timer::from_duration(Duration::from_secs(3600)), |_, _, _| {
            TimeoutAction::Drop
        })
        .unwrap()
}

/// Contract A11: locking is refused when skarn-auth cannot unlock (missing, given up on, PAM
/// unavailable), allowed while it (re)starts.
#[test]
fn locking_is_refused_only_when_skarn_auth_cannot_unlock() {
    let Some(mut h) = Harness::new() else {
        return;
    };
    let unavailable = ServiceState::Unavailable {
        reason: Unavailable::NotInstalled,
        detail: "no PAM service file skarn-lock".into(),
    };
    let backoff: ProcState<()> = ProcState::Backoff { timer: token(&h) };
    assert!(can_lock(&backoff, None), "restarting");
    assert!(can_lock(&backoff, Some(&ServiceState::Ready)));
    assert!(
        !can_lock(&backoff, Some(&unavailable)),
        "the last word was PAM unavailable"
    );
    assert!(can_lock(&ProcState::<()>::Idle, Some(&ServiceState::Starting)));
    for failure in [Failure::NotInstalled, Failure::FatalExit(2), Failure::TooManyRestarts] {
        assert!(!can_lock(&ProcState::<()>::Failed(failure), None), "{failure:?}");
    }
    assert!(!can_lock(&ProcState::<()>::Disabled, None));

    // On the compositor: the panel off, then on and ready, then PAM unavailable.
    assert!(!h.state.panel_can_lock(), "the panel is off");
    let peers = connected(&mut h, READY);
    assert!(h.state.panel_can_lock());
    peers
        .auth
        .send(
            &FromAuth::Status {
                service: Service::Pam,
                state: unavailable,
            },
            Vec::new(),
        )
        .unwrap();
    turn_until(&mut h, "PAM unavailable", |state| !state.panel_can_lock());
    // The process goes: restarting, locking allowed again (its successor reports afresh).
    drop(peers.auth);
    turn_until(&mut h, "the restart", |state| {
        state.panel.core.auth.helper.is_backing_off()
    });
    assert!(h.state.panel_can_lock());
}

/// A missing binary gives up at once, reports the gate's waiter, and refuses locking.
#[test]
fn a_missing_skarn_auth_refuses_locking_and_does_not_hold_the_gate() {
    let Some(mut h) = Harness::new() else {
        return;
    };
    if h.state.panel.core.auth.helper.binary().is_some() {
        eprintln!("skipped: a skarn-auth is installed where Skarn looks for one");
        return;
    }
    h.state.config.general.panel = true;
    // No panel helper either (or a test binary that is not there).
    h.state.start_panel();
    assert!(matches!(
        h.state.panel.core.auth.helper.state,
        ProcState::Failed(Failure::NotInstalled)
    ));
    assert_eq!(h.state.panel_status().auth.state, HelperState::Missing);
    assert!(!h.state.panel_can_lock());
    assert!(!h
        .state
        .portal
        .gate
        .pending()
        .any(|waiter| waiter == GateWaiter::AuthAgent));
    let attempt = h.state.panel_unlock(secret("pw"));
    assert!(matches!(
        &events(&mut h)[..],
        [PanelEvent::Unlock(UnlockEvent::Result {
            attempt: a,
            outcome: UnlockOutcome::Error(_)
        })] if *a == attempt
    ));
}

/// Switching the panel off while the session is locked keeps skarn-auth until the unlock; a
/// reload of the `[lock]` keys reaches the running one.
#[test]
fn skarn_auth_outlives_the_panel_while_locked_and_hears_reloads() {
    let Some(mut h) = Harness::new() else {
        return;
    };
    let mut peers = connected(&mut h, READY);
    let mut config = h.state.config.clone();
    config.lock.pam_service = "login".to_string().try_into().unwrap();
    let old = std::mem::replace(&mut h.state.config, config.clone());
    h.state.apply_panel_config(&old, &config);
    turn(&mut h);
    match peers.auth.recv::<ToAuth>().unwrap().0 {
        ToAuth::Config(config) => assert_eq!(config.pam_service, "login"),
        other => panic!("{other:?}"),
    }

    h.state.lock_abandoned_for_test();
    turn(&mut h);
    assert_eq!(
        peers.auth.recv::<ToAuth>().unwrap().0,
        ToAuth::LockState { locked: true }
    );
    h.state.set_panel_enabled(false);
    turn(&mut h);
    assert!(h.state.panel.core.auth.connected(), "kept while locked");
    assert!(h.state.panel_can_lock(), "the lock that holds can be opened");
    assert_eq!(h.state.panel_status().auth.state, HelperState::Running);

    h.state.unlock_for_test();
    turn(&mut h);
    assert!(peers.auth.wait_closed().is_ok(), "stopped at the unlock");
    assert_eq!(h.state.panel_status().auth.state, HelperState::Disabled);
    assert!(!h.state.panel_can_lock());
}
