//! The panel core in process (01 §13.2, contract A12): a whole compositor
//! ([`crate::input::seat_tests::Harness`]) with a test's [`Peer`] attached in the helper's place
//! (`attach_for_test`), turned as the main loop turns it (dispatch, then `panel_refresh`).
//!
//! The peer runs on the test's thread, in turns with the compositor, except where it floods the
//! link: then it sends from a thread of its own while the compositor reads within its budget. The
//! core's clock is moved by hand for the deadlines. A few cases start a real process instead (a
//! shell script standing in for the helper) to cover the spawn, the exit and the policy.

use std::{
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use skarn_panel_proto::{
    common::DomainSet,
    panel::{
        Answer, Domain, Failure as ReqFailure, HelperHello, ImageDef, ImageId, ImageUse, NodeId, Object, Req, ReqId,
        Service, ServiceState, ToHelper, ToSkarn,
    },
    testing::{sealed_memfd, Peer},
    wire, BuildId, BUILD_ID,
};
use smithay::reexports::calloop::timer::{TimeoutAction, Timer};

use super::{
    model::tests_support::{app, stats},
    ControlKey, ControlValue, PanelEvent, ReplyTarget, HELLO_TIMEOUT,
};
use crate::{
    config::{parse, Config},
    helpers::{Failure, ProcState},
    input::seat_tests::Harness,
    panel::{config::PanelConfigDiff, stats::HelperState},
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

/// Moves the core's clock and has the next turn look at the deadlines, as the core's timer would.
fn advance(h: &mut Harness, by: Duration) {
    h.state.panel.core.clock.advance(by);
    h.state.panel.core.dirty = true;
}

fn helper_hello(build: BuildId) -> ToSkarn {
    ToSkarn::Hello(HelperHello {
        build,
        pid: 4242,
        version: "0.1.0 (test)".into(),
        services: vec![Service::Apps, Service::Notifications, Service::TrayWatcher],
    })
}

/// Attaches a new peer in the helper's place with the config as it is, and checks Skarn's
/// `Hello`, without answering it.
fn attach(h: &mut Harness) -> Peer {
    h.state.config.general.panel = true;
    let (mut peer, fd) = Peer::pair().unwrap();
    h.state.attach_for_test(fd, None);
    match peer.recv::<ToHelper>().unwrap() {
        (ToHelper::Hello(hello), fds) => {
            assert!(fds.is_empty());
            assert_eq!(hello.build, BUILD_ID);
            assert_eq!(hello.skarn_pid, std::process::id());
            assert!(!hello.locked);
        }
        (other, _) => panic!("{other:?} before the hello"),
    }
    peer
}

/// A peer attached and past the handshake.
fn connected(h: &mut Harness) -> Peer {
    let peer = attach(h);
    peer.send(&helper_hello(BUILD_ID), Vec::new()).unwrap();
    turn_until(h, "the handshake", |state| state.panel.core.connected());
    peer
}

fn send(peer: &Peer, messages: &[ToSkarn]) {
    for message in messages {
        peer.send(message, Vec::new()).unwrap();
    }
}

fn app_names(state: &Skarn) -> Vec<String> {
    state.panel.core.model.apps().map(|app| app.id.0.clone()).collect()
}

/// The link was closed on Skarn's side and the helper is to be restarted by the policy.
fn assert_restarting(h: &mut Harness, mut peer: Peer, why: &str) {
    peer.set_timeout(Duration::from_secs(5));
    assert!(peer.wait_closed().is_ok(), "{why}: the link is closed");
    assert!(!h.state.panel.core.connected(), "{why}");
    assert!(
        h.state.panel.core.helper.is_backing_off(),
        "{why}: restarted by the policy"
    );
    assert_eq!(h.state.panel_status().state, HelperState::Restarting, "{why}");
}

#[test]
fn the_handshake_then_statuses_open_the_startup_gate() {
    let Some(mut h) = Harness::new() else {
        return;
    };
    h.state.portal.gate.wait_for(GateWaiter::PanelNames);
    h.state.panel.core.gate_pending = true;
    let peer = attach(&mut h);
    assert_eq!(h.state.panel_status().state, HelperState::Starting);
    assert!(
        h.state.panel_request(Req::WeatherRefresh, ReplyTarget::None).is_err(),
        "no requests before the hello"
    );
    peer.send(&helper_hello(BUILD_ID), Vec::new()).unwrap();
    turn(&mut h);
    let status = h.state.panel_status();
    assert_eq!(status.state, HelperState::Running);
    assert_eq!(status.version.as_deref(), Some("0.1.0 (test)"));

    send(
        &peer,
        &[
            ToSkarn::Status {
                service: Service::Notifications,
                state: ServiceState::Starting,
            },
            ToSkarn::Status {
                service: Service::TrayWatcher,
                state: ServiceState::Taken {
                    owner_pid: Some(7),
                    owner: Some("qs".into()),
                },
            },
        ],
    );
    turn(&mut h);
    let pending: Vec<GateWaiter> = h.state.portal.gate.pending().collect();
    assert!(pending.contains(&GateWaiter::PanelNames), "Starting is not final");
    send(
        &peer,
        &[ToSkarn::Status {
            service: Service::Notifications,
            state: ServiceState::Ready,
        }],
    );
    turn(&mut h);
    let pending: Vec<GateWaiter> = h.state.portal.gate.pending().collect();
    assert!(!pending.contains(&GateWaiter::PanelNames), "{pending:?}");
    assert_eq!(
        h.state.panel.core.services[&Service::Notifications],
        ServiceState::Ready
    );
    assert!(matches!(
        h.state.panel.core.services[&Service::TrayWatcher],
        ServiceState::Taken { .. }
    ));
}

#[test]
fn a_helper_of_another_build_is_refused_and_not_restarted() {
    let Some(mut h) = Harness::new() else {
        return;
    };
    let mut peer = attach(&mut h);
    peer.send(&helper_hello(BuildId([0x3f; 16])), Vec::new()).unwrap();
    turn(&mut h);
    assert!(peer.wait_closed().is_ok());
    assert!(matches!(
        h.state.panel.core.helper.state,
        ProcState::Failed(Failure::FatalExit(2))
    ));
    assert_eq!(h.state.panel_status().state, HelperState::Outdated);
    assert_eq!(h.state.panel.core.test.spawns, 0);
}

#[test]
fn a_batch_applies_at_its_done_and_the_ui_hears_once() {
    let Some(mut h) = Harness::new() else {
        return;
    };
    let peer = connected(&mut h);
    let _ = h.state.panel_take_changes();
    let refreshes = h.state.panel.core.ui_refreshes;
    send(
        &peer,
        &[
            ToSkarn::Snapshot { domain: Domain::Apps },
            ToSkarn::Upsert(Object::App(app("a", "A"))),
        ],
    );
    turn(&mut h);
    send(&peer, &[ToSkarn::Upsert(Object::App(app("b", "B")))]);
    turn(&mut h);
    assert!(app_names(&h.state).is_empty(), "nothing before the Done");
    assert_eq!(h.state.panel.core.ui_refreshes, refreshes);
    send(&peer, &[ToSkarn::Done { seq: 1 }]);
    turn(&mut h);
    assert_eq!(app_names(&h.state), ["a", "b"]);
    assert!(h.state.panel.core.model.domain(Domain::Apps).synced);
    assert_eq!(h.state.panel.core.ui_refreshes, refreshes + 1);
    let (changed, events) = h.state.panel_take_changes();
    assert_eq!(changed, DomainSet::APPS);
    assert!(events.is_empty());
    // Nothing new: nothing to tell.
    turn(&mut h);
    assert_eq!(h.state.panel.core.ui_refreshes, refreshes + 1);

    // Events apply at their batch's Done, in order, after the objects.
    send(
        &peer,
        &[
            ToSkarn::Event(skarn_panel_proto::panel::Event::LockRequested),
            ToSkarn::Event(skarn_panel_proto::panel::Event::SleepImminent { cookie: 9 }),
        ],
    );
    turn(&mut h);
    assert!(h.state.panel_take_changes().1.is_empty());
    send(&peer, &[ToSkarn::Done { seq: 2 }]);
    turn(&mut h);
    assert_eq!(
        h.state.panel_take_changes().1,
        [PanelEvent::LockRequested, PanelEvent::SleepImminent { cookie: 9 }]
    );
}

#[test]
fn a_dead_helpers_domains_turn_stale_and_are_replaced_without_an_empty_state() {
    let Some(mut h) = Harness::new() else {
        return;
    };
    let peer = connected(&mut h);
    send(
        &peer,
        &[
            ToSkarn::Snapshot { domain: Domain::Apps },
            ToSkarn::Upsert(Object::App(app("a", "A"))),
            ToSkarn::Upsert(Object::App(app("b", "B"))),
            ToSkarn::Done { seq: 1 },
        ],
    );
    turn(&mut h);
    let calc = h
        .state
        .panel_request(
            Req::Calc {
                generation: 3,
                query: "1+1".into(),
            },
            ReplyTarget::Calc { generation: 3 },
        )
        .unwrap();
    turn(&mut h);
    let _ = h.state.panel_take_changes();

    // The helper crashes.
    peer.close();
    turn(&mut h);
    assert!(!h.state.panel.core.connected());
    assert!(h.state.panel.core.helper.is_backing_off());
    assert!(h.state.panel.core.model.domain(Domain::Apps).stale);
    assert_eq!(app_names(&h.state), ["a", "b"], "stale, still there");
    let (changed, events) = h.state.panel_take_changes();
    assert_eq!(changed, DomainSet::APPS);
    assert_eq!(
        events,
        [PanelEvent::Reply {
            target: ReplyTarget::Calc { generation: 3 },
            result: Err(ReqFailure::HelperGone),
        }]
    );
    let _ = calc;

    // The next helper's snapshot replaces the stale copy at its Done, not before.
    let peer = connected(&mut h);
    send(
        &peer,
        &[
            ToSkarn::Snapshot { domain: Domain::Apps },
            ToSkarn::Upsert(Object::App(app("c", "C"))),
        ],
    );
    turn(&mut h);
    assert_eq!(app_names(&h.state), ["a", "b"]);
    assert!(h.state.panel.core.model.domain(Domain::Apps).stale);
    send(&peer, &[ToSkarn::Done { seq: 1 }]);
    turn(&mut h);
    assert_eq!(app_names(&h.state), ["c"]);
    assert!(!h.state.panel.core.model.domain(Domain::Apps).stale);
}

/// Every broken rule of 01 §4.5 ends the link, and the policy restarts the helper; Skarn never
/// panics on it.
#[test]
fn every_protocol_error_ends_the_link_through_the_policy() {
    let Some(mut h) = Harness::new() else {
        return;
    };
    let done = wire::encode(&ToSkarn::Done { seq: 1 }).unwrap();
    let mut trailing = done.to_vec();
    trailing.push(0);
    let long_name = "x".repeat(257);
    type Case = (&'static str, bool, Box<dyn Fn(&Peer)>);
    let cases: Vec<Case> = vec![
        (
            "garbage",
            true,
            Box::new(|peer| peer.send_payload(&[0xff; 7], Vec::new()).unwrap()),
        ),
        (
            "trailing bytes",
            true,
            Box::new(move |peer| peer.send_payload(&trailing, Vec::new()).unwrap()),
        ),
        (
            "an fd the message does not declare",
            true,
            Box::new(move |peer| {
                let fd = sealed_memfd(&[0; 4]).unwrap();
                peer.send_payload(&wire::encode(&ToSkarn::Done { seq: 1 }).unwrap(), vec![fd])
                    .unwrap()
            }),
        ),
        (
            "a reserved field",
            true,
            Box::new(|peer| peer.send_raw(&[0, 0, 1, 0], &[]).unwrap()),
        ),
        (
            "an unknown flag",
            true,
            Box::new(|peer| peer.send_raw(&[2, 0, 0, 0, 5], &[]).unwrap()),
        ),
        (
            "a frame too large",
            true,
            Box::new(|peer| peer.send_raw(&vec![0; wire::MAX_FRAME + 1], &[]).unwrap()),
        ),
        (
            "a header naming fds that did not come",
            true,
            Box::new(|peer| peer.send_raw(&[0, 1, 0, 0, 5], &[]).unwrap()),
        ),
        (
            "fds on a frame that is not the last",
            true,
            Box::new(|peer| {
                let fd = sealed_memfd(&[0; 4]).unwrap();
                peer.send_raw(&[1, 1, 0, 0, 5], &[std::os::fd::AsFd::as_fd(&fd)])
                    .unwrap()
            }),
        ),
        (
            "a message before the hello",
            false,
            Box::new(|peer| peer.send(&ToSkarn::Done { seq: 1 }, Vec::new()).unwrap()),
        ),
        (
            "a second hello",
            true,
            Box::new(|peer| peer.send(&helper_hello(BUILD_ID), Vec::new()).unwrap()),
        ),
        (
            "a second snapshot of an open domain",
            true,
            Box::new(|peer| {
                send(
                    peer,
                    &[
                        ToSkarn::Snapshot { domain: Domain::Tray },
                        ToSkarn::Snapshot { domain: Domain::Tray },
                    ],
                )
            }),
        ),
        (
            "a reply to a request never sent",
            true,
            Box::new(|peer| {
                send(
                    peer,
                    &[ToSkarn::Reply {
                        req: ReqId(99),
                        result: Ok(Answer::Ok),
                    }],
                )
            }),
        ),
        (
            "a broken bound",
            true,
            Box::new(move |peer| send(peer, &[ToSkarn::Upsert(Object::App(app("a", &long_name)))])),
        ),
        (
            "an image that fails validation",
            true,
            Box::new(|peer| {
                let def = ImageDef {
                    id: ImageId([1; 16]),
                    usage: ImageUse::TrayIcon,
                    width: 0,
                    height: 1,
                    stride: 4,
                };
                peer.send(&ToSkarn::Image(def), vec![sealed_memfd(&[0; 4]).unwrap()])
                    .unwrap()
            }),
        ),
        (
            "a done that does not follow the last",
            true,
            Box::new(|peer| send(peer, &[ToSkarn::Done { seq: 5 }, ToSkarn::Done { seq: 5 }])),
        ),
    ];
    for (why, handshake, bad) in cases {
        h.state.panel.core.helper.policy.reset();
        let peer = if handshake { connected(&mut h) } else { attach(&mut h) };
        bad(&peer);
        turn(&mut h);
        assert_restarting(&mut h, peer, why);
    }
}

/// A message over 4 MiB, sent from a thread while the compositor reads within its budget.
#[test]
fn a_message_larger_than_4_mib_ends_the_link() {
    let Some(mut h) = Harness::new() else {
        return;
    };
    let peer = connected(&mut h);
    let sender = std::thread::spawn(move || {
        let frame = [&[1u8, 0, 0, 0][..], &[0u8; wire::MAX_FRAME_PAYLOAD][..]].concat();
        for _ in 0..=wire::MAX_MESSAGE / wire::MAX_FRAME_PAYLOAD + 1 {
            if peer.send_raw(&frame, &[]).is_err() {
                break;
            }
        }
        peer
    });
    turn_until(&mut h, "the link's end", |state| !state.panel.core.connected());
    let peer = sender.join().unwrap();
    assert_restarting(&mut h, peer, "a message too large");
}

#[test]
fn requests_time_out_late_replies_are_dropped_and_three_timeouts_mean_a_hang() {
    let Some(mut h) = Harness::new() else {
        return;
    };
    let mut peer = connected(&mut h);
    let req = h.state.panel_request(Req::WeatherRefresh, ReplyTarget::None).unwrap();
    turn(&mut h);
    assert_eq!(
        peer.recv::<ToHelper>().unwrap().0,
        ToHelper::Request {
            req,
            body: Req::WeatherRefresh
        }
    );
    assert!(h.state.panel.core.wake.is_some(), "a timer for the deadline");
    advance(&mut h, Duration::from_millis(4999));
    turn(&mut h);
    assert!(h.state.panel_take_changes().1.is_empty());
    advance(&mut h, Duration::from_millis(1));
    turn(&mut h);
    assert_eq!(
        h.state.panel_take_changes().1,
        [PanelEvent::Reply {
            target: ReplyTarget::None,
            result: Err(ReqFailure::Timeout),
        }]
    );
    assert!(h.state.panel.core.wake.is_none(), "nothing left to wait for: no timer");
    // The late reply is dropped quietly, and counts as a sign of life.
    send(
        &peer,
        &[ToSkarn::Reply {
            req,
            result: Ok(Answer::Ok),
        }],
    );
    turn(&mut h);
    assert!(h.state.panel.core.connected());
    assert!(h.state.panel_take_changes().1.is_empty());

    // A request that breaks a bound never leaves.
    let invalid = Req::Calc {
        generation: 1,
        query: "x".repeat(2000),
    };
    h.state
        .panel_request(invalid, ReplyTarget::Calc { generation: 1 })
        .unwrap();
    turn(&mut h);
    assert!(matches!(
        &h.state.panel_take_changes().1[..],
        [PanelEvent::Reply {
            result: Err(ReqFailure::Invalid(_)),
            ..
        }]
    ));

    for _ in 0..3 {
        h.state.panel_request(Req::WeatherRefresh, ReplyTarget::None).unwrap();
    }
    turn(&mut h);
    advance(&mut h, Duration::from_secs(5));
    turn(&mut h);
    assert_restarting(&mut h, peer, "hung");
}

#[test]
fn a_helper_that_never_answers_the_hello_or_stops_reading_is_restarted() {
    let Some(mut h) = Harness::new() else {
        return;
    };
    let peer = attach(&mut h);
    advance(&mut h, HELLO_TIMEOUT - Duration::from_millis(1));
    turn(&mut h);
    assert!(h.state.panel.core.link.is_some());
    advance(&mut h, Duration::from_millis(1));
    turn(&mut h);
    assert_restarting(&mut h, peer, "no hello");

    h.state.panel.core.helper.policy.reset();
    let peer = connected(&mut h);
    // Far more than the socket holds: the rest waits in the queue, which the peer never reads.
    for _ in 0..2000 {
        h.state.panel_queue(ToHelper::LockState { locked: false });
    }
    turn(&mut h);
    assert!(h.state.panel.core.link.as_ref().unwrap().link.has_queued());
    assert!(h.state.panel.core.link.as_ref().unwrap().link.write_token.is_some());
    advance(&mut h, super::link::STUCK_AFTER);
    turn(&mut h);
    assert_restarting(&mut h, peer, "stuck");
}

#[test]
fn a_control_has_one_request_in_flight_the_last_value_lands_and_echoes_are_suppressed() {
    let Some(mut h) = Harness::new() else {
        return;
    };
    let mut peer = connected(&mut h);
    let key = ControlKey::Volume(NodeId(7));
    let mut requests = Vec::new();
    for step in 0..1000u32 {
        h.state
            .panel_set_control(key, ControlValue::Volume(step as f32 / 1000.0));
        turn(&mut h);
        while let Some((message, _)) = peer.try_recv::<ToHelper>().unwrap() {
            requests.push(message);
        }
        assert_eq!(
            h.state.panel.core.control_shown(key),
            Some(ControlValue::Volume(step as f32 / 1000.0))
        );
        // The helper answers every 250th step.
        if step % 250 == 249 {
            let Some(ToHelper::Request { req, .. }) = requests.last() else {
                panic!("a request is in flight");
            };
            send(
                &peer,
                &[ToSkarn::Reply {
                    req: *req,
                    result: Ok(Answer::Ok),
                }],
            );
        }
    }
    turn(&mut h);
    while let Some((message, _)) = peer.try_recv::<ToHelper>().unwrap() {
        requests.push(message);
    }
    let volumes: Vec<f32> = requests
        .iter()
        .map(|message| match message {
            ToHelper::Request {
                body: Req::SetVolume { node, volume },
                ..
            } => {
                assert_eq!(*node, NodeId(7));
                *volume
            }
            other => panic!("{other:?}"),
        })
        .collect();
    // One request per round trip: the first value, then the latest after each of 4 replies.
    assert_eq!(volumes, [0.0, 0.25, 0.5, 0.75, 0.999]);

    // While held, and for 250 ms after the release, the UI shows its own value.
    h.state.panel_release_control(key);
    turn(&mut h);
    let _ = h.state.panel_take_changes();
    advance(&mut h, Duration::from_millis(249));
    turn(&mut h);
    assert_eq!(h.state.panel.core.control_shown(key), Some(ControlValue::Volume(0.999)));
    advance(&mut h, Duration::from_millis(1));
    turn(&mut h);
    assert_eq!(h.state.panel.core.control_shown(key), None);
    assert_eq!(
        h.state.panel_take_changes().0,
        DomainSet::AUDIO,
        "the model's value shows again"
    );
}

/// 100 000 upserts in batches of 1000, flooded from a thread: every turn reads within the budget
/// and the UI hears at most once per turn; the counters move as 04 §2.2.1 says.
#[test]
fn a_flood_of_upserts_is_read_within_the_budget_with_one_ui_call_per_turn() {
    let Some(mut h) = Harness::new() else {
        return;
    };
    let peer = connected(&mut h);
    let packets_in = h.state.panel.stats.helpers.panel.packets_in;
    let packets_out = h.state.panel.stats.helpers.panel.packets_out;
    assert!(packets_in >= 1 && packets_out >= 1, "the hellos");
    let sender = std::thread::spawn(move || {
        for batch in 0..100u64 {
            for n in 0..1000u64 {
                peer.send(&ToSkarn::Upsert(Object::Stats(stats(batch * 1000 + n))), Vec::new())
                    .unwrap();
            }
            peer.send(&ToSkarn::Done { seq: batch + 1 }, Vec::new()).unwrap();
        }
        peer
    });
    let deadline = Instant::now() + Duration::from_secs(120);
    let (mut turns, mut refreshes) = (0u64, 0u64);
    while h.state.panel.core.model.stats().map(|stats| stats.ram_used) != Some(99_999) {
        assert!(Instant::now() < deadline, "the flood was not read");
        let before_packets = h.state.panel.stats.helpers.panel.packets_in;
        let before_refreshes = h.state.panel.core.ui_refreshes;
        h.event_loop
            .dispatch(Some(Duration::from_millis(1)), &mut h.state)
            .unwrap();
        h.state.panel_refresh();
        turns += 1;
        let read = h.state.panel.stats.helpers.panel.packets_in - before_packets;
        assert!(read <= super::link::READ_FRAMES as u64, "{read} packets in one turn");
        let called = h.state.panel.core.ui_refreshes - before_refreshes;
        assert!(called <= 1, "{called} UI calls in one turn");
        refreshes += called;
        let _ = h.state.panel_take_changes();
    }
    let _peer = sender.join().unwrap();
    assert!(turns >= 100_100 / super::link::READ_FRAMES as u64, "{turns} turns");
    assert!((1..=100).contains(&refreshes), "{refreshes} UI calls for 100 batches");
    assert_eq!(h.state.panel.stats.helpers.panel.packets_in - packets_in, 100_100);
    assert!(h.state.panel.stats.max_apply_us > 0);
    // Skarn's own packets.
    h.state.panel_request(Req::WeatherRefresh, ReplyTarget::None).unwrap();
    turn(&mut h);
    assert_eq!(h.state.panel.stats.helpers.panel.packets_out, packets_out + 1);
}

/// The id of a calloop registration, from its `Debug` form: the loop's sources live in a slab,
/// so a probe inserted after another with nothing inserted in between gets the next id.
fn registration_id(token: impl std::fmt::Debug) -> u64 {
    let text = format!("{token:?}");
    let start = text.find("id: ").expect("the token names its id") + 4;
    text[start..]
        .chars()
        .take_while(char::is_ascii_digit)
        .collect::<String>()
        .parse()
        .unwrap()
}

fn probe(h: &Harness) -> u64 {
    let token = h
        .state
        .handle
        .insert_source(Timer::from_duration(Duration::from_secs(3600)), |_, _, _| {
            TimeoutAction::Drop
        })
        .unwrap();
    registration_id(token)
}

#[test]
fn with_the_panel_off_nothing_is_registered_and_no_hook_body_goes_past_its_test() {
    let Some(mut h) = Harness::new() else {
        return;
    };
    assert!(!h.state.config.general.panel);
    let first = probe(&h);
    let second = probe(&h);
    let consecutive = second == first + 1;
    h.state.start_panel();
    let after = probe(&h);
    if consecutive {
        assert_eq!(after, second + 1, "the panel core registered a source");
    }
    let diff = PanelConfigDiff {
        helper: Some(h.state.config.panel.helper_config(
            &h.state.config.lock,
            &h.state.config.decorations,
            &crate::screenshot::config::PathEnv::current(),
        )),
        idle: true,
        ..PanelConfigDiff::default()
    };
    h.state.on_panel_config_changed(&diff);
    h.state.panel_lock_changed(true);
    h.state
        .panel_set_control(ControlKey::Brightness, ControlValue::Volume(1.0));
    assert!(h.state.panel_request(Req::WeatherRefresh, ReplyTarget::None).is_err());
    turn(&mut h);
    turn(&mut h);
    let core = &h.state.panel.core;
    assert!(core.link.is_none() && core.wake.is_none() && !core.dirty);
    assert!(matches!(core.helper.state, ProcState::Disabled));
    assert_eq!(core.ui_refreshes, 0);
    assert_eq!(h.state.panel_status().state, HelperState::Disabled);
    assert!(!h
        .state
        .portal
        .gate
        .pending()
        .any(|waiter| waiter == GateWaiter::PanelNames));
    if consecutive {
        assert_eq!(
            probe(&h),
            after + 1,
            "nothing registered by the hooks or the step either"
        );
    }
}

fn config(text: &str) -> Config {
    parse(text).unwrap()
}

fn favourites_config(sandbox: bool, favourites: &str) -> Config {
    config(&format!(
        "[general]\npanel = true\n[panel]\nsandbox = {sandbox}\n[panel.launcher]\nfavourites_file = \"{favourites}\"\n"
    ))
}

/// Applies `new` as a reload from the config the compositor has.
fn reload(h: &mut Harness, new: Config) {
    let old = std::mem::replace(&mut h.state.config, new.clone());
    h.state.apply_panel_config(&old, &new);
}

/// The helper's Landlock domain allows the favourites file's directory and is fixed at its start
/// (contract A28): a file in another directory restarts a sandboxed helper; any other change of
/// its config is sent as `Config`.
#[test]
fn a_favourites_file_in_a_new_directory_restarts_only_a_sandboxed_helper() {
    let Some(mut h) = Harness::new() else {
        return;
    };
    h.state.config = favourites_config(true, "/tmp/skarn-core-a/favourites.json");
    let mut peer = connected(&mut h);
    reload(&mut h, favourites_config(true, "/tmp/skarn-core-b/favourites.json"));
    turn(&mut h);
    assert!(peer.wait_closed().is_ok(), "restarted");
    assert_eq!(h.state.panel.core.test.spawns, 1);
    assert_eq!(h.state.panel_status().restarts, 1);

    // Its successor gets the new file in its hello; another name in the same directory is only
    // a `Config`.
    let mut peer = connected(&mut h);
    reload(&mut h, favourites_config(true, "/tmp/skarn-core-b/other.json"));
    turn(&mut h);
    match peer.recv::<ToHelper>().unwrap().0 {
        ToHelper::Config(config) => {
            assert_eq!(config.favourites_file, Path::new("/tmp/skarn-core-b/other.json"))
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(h.state.panel.core.test.spawns, 1);

    // Without the sandbox a new directory is only a `Config` too.
    h.state.config = favourites_config(false, "/tmp/skarn-core-a/favourites.json");
    let mut peer = connected(&mut h);
    reload(&mut h, favourites_config(false, "/tmp/skarn-core-c/favourites.json"));
    turn(&mut h);
    assert!(matches!(peer.recv::<ToHelper>().unwrap().0, ToHelper::Config(_)));
    assert!(h.state.panel.core.connected());
    assert_eq!(h.state.panel.core.test.spawns, 1);

    // Switching the panel off stops the helper and drops the replicas; on again starts one.
    reload(&mut h, config("[general]\npanel = false\n"));
    turn(&mut h);
    assert!(peer.wait_closed().is_ok());
    assert_eq!(h.state.panel_status().state, HelperState::Disabled);
    assert!(h.state.panel.core.model.apps().next().is_none());
}

/// Writes an executable shell script standing in for the helper.
fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    let path = dir.join(name);
    std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

/// The real process path, with shell scripts for the helper: exit code 2 is final and reports
/// the gate's waiter, a helper that never says hello is stopped and restarted, and switching the
/// panel off stops it.
#[test]
fn a_helper_process_is_started_watched_and_stopped() {
    let Some(mut h) = Harness::new() else {
        return;
    };
    let dir = std::env::temp_dir().join(format!("skarn-test-panel-core-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let cannot_run = script(&dir, "cannot-run", "exit 2");
    let silent = script(&dir, "silent", "exec sleep 30");
    // A script just written may still be open in a child another test forked.
    std::thread::sleep(Duration::from_millis(100));

    h.state.config.general.panel = true;
    h.state.panel.core.test.binary = Some(cannot_run);
    h.state.start_panel();
    assert!(h
        .state
        .portal
        .gate
        .pending()
        .any(|waiter| waiter == GateWaiter::PanelNames));
    assert!(matches!(h.state.panel.core.helper.state, ProcState::Running(_)));
    turn_until(&mut h, "the exit", |state| {
        matches!(state.panel.core.helper.state, ProcState::Failed(_))
    });
    assert_eq!(h.state.panel_status().state, HelperState::Outdated);
    assert!(!h
        .state
        .portal
        .gate
        .pending()
        .any(|waiter| waiter == GateWaiter::PanelNames));

    h.state.panel.core.test.binary = Some(silent);
    h.state.set_panel_enabled(false);
    h.state.set_panel_enabled(true);
    let status = h.state.panel_status();
    assert_eq!(status.state, HelperState::Starting);
    assert!(status.pid.is_some());
    advance(&mut h, HELLO_TIMEOUT);
    turn(&mut h);
    turn_until(&mut h, "the restart", |state| state.panel.core.helper.is_backing_off());
    h.state.set_panel_enabled(false);
    assert_eq!(h.state.panel_status().state, HelperState::Disabled);
    turn_until(&mut h, "nothing left running", |state| {
        state.panel.core.helper.stopping.is_empty()
    });
    let _ = std::fs::remove_dir_all(&dir);
}

/// Without a helper installed, the panel's start reports the gate's waiter at once.
#[test]
fn a_missing_helper_fails_and_does_not_hold_the_gate() {
    let Some(mut h) = Harness::new() else {
        return;
    };
    if h.state.panel.core.helper.binary().is_some() {
        eprintln!("skipped: a panel helper is installed where Skarn looks for one");
        return;
    }
    h.state.config.general.panel = true;
    h.state.start_panel();
    assert!(matches!(
        h.state.panel.core.helper.state,
        ProcState::Failed(Failure::NotInstalled)
    ));
    assert_eq!(h.state.panel_status().state, HelperState::Missing);
    assert!(!h
        .state
        .portal
        .gate
        .pending()
        .any(|waiter| waiter == GateWaiter::PanelNames));
    // Nothing else of the panel runs: no link, no timer.
    assert!(h.state.panel.core.link.is_none() && h.state.panel.core.wake.is_none());
}
