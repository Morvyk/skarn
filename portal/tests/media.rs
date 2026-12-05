//! The media thread against a fake Skarn in the test process (`common/skarn.rs`): the globals
//! it binds, the capabilities it reports, the model it keeps through hotplug and retitles, the
//! environment batches it forwards, `ready`, and how the end of the connection ends it.
//!
//! No test reaches the desktop's compositor: every connection is one end of a socket pair whose
//! other end the fake serves.

mod common;

use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;

use common::skarn::{Output, Setup, Window};
use common::{FakeSkarn, PATIENCE};
use skarn_protocols::portal::v1::server::skarn_portal_manager_v1::{self, Capability};
use tokio::sync::oneshot;
use wayland_client::Connection;
use wayland_server::Resource;
use xdg_desktop_portal_skarn::media::api::{
    self, Capabilities, CursorModes, MediaCommand, MediaEvent, MediaEvents, MediaHandle, PickOutcome, PickRequest,
    Registration, RejectReason, ShortcutKey, SourceTypes,
};
use xdg_desktop_portal_skarn::media::skarn_portal::MAX_STRING;
use xdg_desktop_portal_skarn::media::{self, Ended, Media, MediaThread};

/// The next event, failing the test after [`PATIENCE`].
fn next_event(events: &mut MediaEvents) -> MediaEvent {
    let deadline = std::time::Instant::now() + PATIENCE;
    loop {
        match events.try_recv() {
            Ok(event) => return event,
            Err(tokio::sync::mpsc::error::TryRecvError::Empty) if std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(err) => panic!("no media event: {err}"),
        }
    }
}

/// A fake Skarn with `setup` and the media thread on its socket.
fn start(setup: Setup) -> (FakeSkarn, MediaHandle, MediaEvents, MediaThread) {
    let (skarn, portal_end) = FakeSkarn::start(setup);
    let (media, events, end) = api::channels();
    let thread = media::spawn(Connection::from_socket(portal_end).unwrap(), end).unwrap();
    (skarn, media, events, thread)
}

/// A fake Skarn with `setup` and the media side on this thread, without a loop.
fn connect(setup: Setup) -> (FakeSkarn, Media, MediaEvents) {
    let (skarn, portal_end) = FakeSkarn::start(setup);
    let (_media, events, end) = api::channels();
    let media = Media::connect(Connection::from_socket(portal_end).unwrap(), end.events).unwrap();
    (skarn, media, events)
}

/// Two roundtrips: the first brings a new global, the second the events of what was bound for it.
fn settle(media: &mut Media) {
    media.roundtrip().unwrap();
    media.roundtrip().unwrap();
}

fn environment(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

#[test]
fn startup_binds_the_globals_and_reports_the_capabilities() {
    let (skarn, _media, mut events, thread) = start(Setup {
        capabilities: Capability::Picker | Capability::AllOutputsSource | Capability::DialogClients,
        ..Setup::default()
    });
    assert_eq!(
        thread.capabilities,
        Capabilities {
            source_types: SourceTypes::MONITOR | SourceTypes::WINDOW,
            cursor_modes: CursorModes::HIDDEN | CursorModes::EMBEDDED,
            picker: true,
            all_outputs_source: true,
            shortcuts: false,
            dialog_clients: true,
            cursor_sessions: false,
            screenshots: false,
            remote_desktop: false,
        }
    );

    // Every global of 03 §8.1, at the versions the media thread asks for: linux-dmabuf is
    // offered at 5 and bound at 4, the seat at 9 and bound at 7. The seat's pointer is taken only
    // when a cursor session needs it.
    let mut binds: Vec<String> = skarn
        .requests()
        .into_iter()
        .filter(|request| request.starts_with("bind "))
        .collect();
    binds.sort();
    assert_eq!(
        binds,
        [
            "bind ext_foreign_toplevel_image_capture_source_manager_v1 1",
            "bind ext_foreign_toplevel_list_v1 1",
            "bind ext_image_copy_capture_manager_v1 1",
            "bind ext_output_image_capture_source_manager_v1 1",
            "bind skarn_portal_manager_v1 1",
            "bind wl_output 4 DP-1",
            "bind wl_output 4 HDMI-A-1",
            "bind wl_seat 7",
            "bind wl_shm 1",
            "bind zwp_linux_dmabuf_v1 4",
            "bind zxdg_output_manager_v1 3",
        ]
    );
    assert_eq!(skarn.count("get_pointer"), 0);

    // The first batch is waiting when the startup returns.
    match events.try_recv() {
        Ok(MediaEvent::Environment(batch)) => assert_eq!(batch, Setup::default().environment.unwrap()),
        other => panic!("expected the first environment batch, got {other:?}"),
    }
    assert_eq!(skarn.count("ready"), 0, "ready before the D-Bus side asked");
}

/// The Metadata cursor mode (AvailableCursorModes 7) needs Skarn's cursor sessions and a seat
/// with a pointer for them to follow.
#[test]
fn metadata_needs_cursor_sessions_and_a_pointer() {
    let capabilities = |setup: Setup| {
        let (_skarn, media, _events) = connect(setup);
        media.capabilities()
    };
    let with = capabilities(Setup {
        capabilities: Capability::CursorSessions,
        ..Setup::default()
    });
    assert!(with.cursor_sessions);
    assert_eq!(with.cursor_modes, CursorModes::all());
    assert_eq!(with.cursor_modes.bits(), 7);

    let without_seat = capabilities(Setup {
        capabilities: Capability::CursorSessions,
        seat: false,
        ..Setup::default()
    });
    assert_eq!(without_seat.cursor_modes, CursorModes::HIDDEN | CursorModes::EMBEDDED);

    let without_sessions = capabilities(Setup::default());
    assert_eq!(without_sessions.cursor_modes.bits(), 3);
}

/// Skarn raises a protocol error on a second `ready`; the media thread sends it once, however
/// often the D-Bus side asks, and only after it forwarded the first batch.
#[test]
fn ready_is_sent_once_after_the_first_batch() {
    let (skarn, media, mut events, thread) = start(Setup::default());
    assert!(matches!(next_event(&mut events), MediaEvent::Environment(_)));
    media.send(MediaCommand::Ready).unwrap();
    media.send(MediaCommand::Ready).unwrap();
    skarn.wait_for("ready").unwrap();
    // A later batch goes to the D-Bus side and changes nothing about ready.
    skarn.with(|skarn, _| skarn.export(&[("DISPLAY", ":0")]));
    match next_event(&mut events) {
        MediaEvent::Environment(batch) => assert_eq!(batch, environment(&[("DISPLAY", ":0")])),
        other => panic!("expected a batch, got {other:?}"),
    }
    media.send(MediaCommand::Ready).unwrap();
    // Every command before this answer was handled, and what it sent is on the wire.
    let answer = ask_pick(&media);
    assert_eq!(answer, PickOutcome::Unavailable);
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(skarn.count("ready"), 1, "{:?}", skarn.requests());

    media.send(MediaCommand::Shutdown).unwrap();
    assert!(thread.join(PATIENCE));
    assert!(events.try_recv().is_err(), "a shutdown is no event");
}

/// A Skarn that has not sent its environment yet gets `ready` right after the first batch.
#[test]
fn ready_waits_for_the_first_batch() {
    let (skarn, media, mut events, _thread) = start(Setup {
        environment: None,
        ..Setup::default()
    });
    media.send(MediaCommand::Ready).unwrap();
    assert_eq!(ask_pick(&media), PickOutcome::Unavailable);
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(skarn.count("ready"), 0, "ready before any batch");
    assert!(events.try_recv().is_err());

    skarn.with(|skarn, _| skarn.export(&[("WAYLAND_DISPLAY", "wayland-1")]));
    assert!(matches!(next_event(&mut events), MediaEvent::Environment(_)));
    skarn.wait_for("ready").unwrap();
    assert_eq!(skarn.count("ready"), 1);
}

/// Without the portal manager (`--dev` against a Skarn that hides it) there is nobody to tell,
/// no capability beyond capture and no batch.
#[test]
fn without_the_manager_nothing_is_ready() {
    let (skarn, media, mut events, thread) = start(Setup {
        portal_manager: false,
        ..Setup::default()
    });
    assert_eq!(
        thread.capabilities,
        Capabilities {
            source_types: SourceTypes::MONITOR | SourceTypes::WINDOW,
            cursor_modes: CursorModes::HIDDEN | CursorModes::EMBEDDED,
            ..Capabilities::default()
        }
    );
    media.send(MediaCommand::Ready).unwrap();
    assert_eq!(ask_pick(&media), PickOutcome::Unavailable);
    assert!(events.try_recv().is_err());
    assert!(!skarn.requests().iter().any(|request| request.contains("skarn_portal")));
}

fn ask_pick(media: &MediaHandle) -> PickOutcome {
    let (reply, answer) = oneshot::channel();
    media
        .send(MediaCommand::Pick {
            id: 1,
            req: PickRequest {
                app_id: "org.example.App".into(),
                app_name: String::new(),
                parent_window: String::new(),
                types: api::PickerTypes::MONITOR,
                multiple: false,
                persist_mode: api::PersistMode::None,
                cursor_default_visible: true,
                remember_default: true,
                preselect: Vec::new(),
            },
            reply,
        })
        .unwrap();
    answer.blocking_recv().expect("the media thread dropped the reply")
}

/// Commands of features that come later are answered the way Skarn answers a missing
/// capability, so that no D-Bus method waits for good.
#[test]
fn later_features_are_answered_unavailable() {
    let (skarn, media, _events, _thread) = start(Setup::default());
    // Pickers work (tests/screencast.rs): Skarn without the picker capability answers them
    // unavailable.
    assert_eq!(ask_pick(&media), PickOutcome::Unavailable);
    assert_eq!(skarn.count("picker show"), 1);

    let (reply, answer) = oneshot::channel();
    let key = ShortcutKey {
        app_id: "org.example.App".into(),
        shortcut_id: "record".into(),
    };
    media
        .send(MediaCommand::RegisterShortcut {
            key,
            trigger: "Ctrl+Alt+r".into(),
            reply,
        })
        .unwrap();
    assert_eq!(
        answer.blocking_recv().unwrap(),
        Registration::Rejected(RejectReason::Unavailable)
    );

    // StartCasts works now (tests/stream.rs, against a private PipeWire).
    let (reply, answer) = oneshot::channel();
    media
        .send(MediaCommand::ResolveRestore {
            sources: vec![api::PersistedSource::AllOutputs; 2],
            types: SourceTypes::MONITOR,
            reply,
        })
        .unwrap();
    assert_eq!(answer.blocking_recv().unwrap(), [None, None]);
}

/// Skarn exiting closes the socket: the media thread reports a disconnection (the portal exits
/// 0) and ends.
#[test]
fn skarn_exiting_is_a_disconnection() {
    let (skarn, _media, mut events, thread) = start(Setup::default());
    assert!(matches!(next_event(&mut events), MediaEvent::Environment(_)));
    drop(skarn);
    assert!(matches!(next_event(&mut events), MediaEvent::Disconnected));
    assert!(thread.join(PATIENCE));
}

/// A Skarn that is gone before the portal starts ends the startup the same way.
#[test]
fn skarn_gone_before_the_startup_is_a_disconnection() {
    let (skarn, portal_end) = FakeSkarn::start(Setup::default());
    drop(skarn);
    let (_media, _events, end) = api::channels();
    let started = media::spawn(Connection::from_socket(portal_end).unwrap(), end);
    assert_eq!(started.err(), Some(Ended::Disconnected));
}

/// A protocol error Skarn raises is fatal (the portal exits 1 and is restarted), and names the
/// error and the object. (Skarn's message comes along only with wayland-client's Rust backend:
/// libwayland, which a workspace build links since the file chooser's toolkit asks for it,
/// does not hand it out.)
#[test]
fn a_protocol_error_is_fatal() {
    let (skarn, _media, mut events, thread) = start(Setup::default());
    assert!(matches!(next_event(&mut events), MediaEvent::Environment(_)));
    skarn.with(|skarn, _| {
        skarn.managers[0].post_error(skarn_portal_manager_v1::Error::InvalidString, "a string was too long")
    });
    match next_event(&mut events) {
        MediaEvent::Fatal(reason) => assert!(
            reason.contains("Protocol error 2 on object skarn_portal_manager_v1@"),
            "{reason}"
        ),
        other => panic!("expected Fatal, got {other:?}"),
    }
    assert!(thread.join(PATIENCE));
}

/// The D-Bus side dropping its handles (it ended) stops the thread without an event.
#[test]
fn the_thread_ends_with_the_dbus_side() {
    let (_skarn, media, mut events, thread) = start(Setup::default());
    assert!(matches!(next_event(&mut events), MediaEvent::Environment(_)));
    drop(media);
    assert!(thread.join(PATIENCE));
    assert!(events.try_recv().is_err());
}

#[test]
fn the_model_follows_hotplug_identities_and_windows() {
    let (skarn, mut media, _events) = connect(Setup::default());
    let model = media.state().model();
    let names: Vec<_> = model.outputs().map(|output| output.info.name.clone()).collect();
    assert_eq!(names, ["DP-1", "HDMI-A-1"]);
    let dp1 = model.output("DP-1").unwrap();
    assert_eq!(dp1.identity.unwrap().serial, "7XK2F83");
    assert_eq!(dp1.info.position, (0, 0));
    assert_eq!(model.output("HDMI-A-1").unwrap().info.position, (1920, 0));
    assert_eq!(model.output("HDMI-A-1").unwrap().identity, None);
    assert!(media.state().wl_output("DP-1").is_some());
    assert_eq!(model.toplevel("f3a9c0de5b7a4e1f").unwrap().title, "Home");
    assert!(media.state().toplevel_handle("f3a9c0de5b7a4e1f").is_some());

    // A monitor is plugged in: its identity follows its global, as Skarn sends it.
    skarn.with(|skarn, dh| skarn.add_output(dh, Output::new("DP-2", 3840, Some(["GSM", "LG ULTRAGEAR", "104"]))));
    settle(&mut media);
    let dp2 = media.state().model().output("DP-2").expect("DP-2 listed");
    assert_eq!(dp2.info.position, (3840, 0));
    assert_eq!(dp2.identity.unwrap().make, "GSM");

    // An identity ahead of its output waits for it.
    skarn.with(|skarn, dh| {
        skarn.send_identity("DP-3", ["AUS", "PG32UCDM", ""]);
        skarn.add_output(dh, Output::new("DP-3", 5760, None));
    });
    settle(&mut media);
    assert_eq!(
        media.state().model().output("DP-3").unwrap().identity.unwrap().model,
        "PG32UCDM"
    );

    // DP-1 is unplugged: it and its objects go.
    skarn.with(|skarn, dh| skarn.remove_output(dh, "DP-1"));
    settle(&mut media);
    let names: Vec<_> = media
        .state()
        .model()
        .outputs()
        .map(|output| output.info.name.clone())
        .collect();
    assert_eq!(names, ["HDMI-A-1", "DP-2", "DP-3"]);
    assert!(media.state().wl_output("DP-1").is_none());
    skarn.wait_for("wl_output.release DP-1").unwrap();
    skarn.wait_for("zxdg_output_v1.destroy DP-1").unwrap();

    // Windows: a title change, a new window, a closed one.
    skarn.with(|skarn, dh| {
        skarn.set_title("f3a9c0de5b7a4e1f", "Downloads");
        skarn.open_window(dh, Window::new("0b7e", "org.mozilla.firefox", "Mozilla Firefox"));
    });
    settle(&mut media);
    let titles: Vec<_> = media
        .state()
        .model()
        .toplevels()
        .map(|info| (info.identifier.clone(), info.title.clone()))
        .collect();
    assert_eq!(
        titles,
        [
            ("f3a9c0de5b7a4e1f".to_owned(), "Downloads".to_owned()),
            ("0b7e".to_owned(), "Mozilla Firefox".to_owned())
        ]
    );
    skarn.with(|skarn, _| skarn.close_window("f3a9c0de5b7a4e1f"));
    settle(&mut media);
    assert!(media.state().model().toplevel("f3a9c0de5b7a4e1f").is_none());
    assert!(media.state().toplevel_handle("f3a9c0de5b7a4e1f").is_none());
    skarn
        .wait_for("ext_foreign_toplevel_handle_v1.destroy f3a9c0de5b7a4e1f")
        .unwrap();

    // What `debug model` prints follows too.
    let text = media.state().to_string();
    assert!(text.contains("  DP-3: Test Monitor (DP-3)\n"), "{text}");
    assert!(!text.contains("DP-1"), "{text}");
    assert!(
        text.contains(r#"  0b7e: app_id "org.mozilla.firefox", title "Mozilla Firefox""#),
        "{text}"
    );
}

/// `query_toplevel` (A2): Skarn answers each query in order; an unknown window has no size, and
/// an identifier Skarn would refuse is not sent at all.
#[test]
fn window_sizes_come_from_skarn() {
    let (skarn, mut media, _events) = connect(Setup::default());
    let answers = Rc::new(Cell::new(Vec::new()));
    for identifier in ["f3a9c0de5b7a4e1f", "gone", &"x".repeat(MAX_STRING + 1)] {
        let answers = answers.clone();
        let asked = identifier.len();
        media.state_mut().query_toplevel(
            identifier,
            Box::new(move |_, size| {
                let mut list = answers.take();
                list.push((asked, size));
                answers.set(list);
            }),
        );
    }
    // The too long one is answered at once.
    assert_eq!(answers.take(), [(MAX_STRING + 1, None)]);
    media.roundtrip().unwrap();
    assert_eq!(answers.take(), [(16, Some((1280, 800))), (4, None)]);
    assert_eq!(skarn.count("query_toplevel f3a9c0de5b7a4e1f"), 1);
    assert_eq!(skarn.count("query_toplevel gone"), 1);
    assert_eq!(
        skarn
            .requests()
            .iter()
            .filter(|request| request.starts_with("query_toplevel"))
            .count(),
        2
    );
}
