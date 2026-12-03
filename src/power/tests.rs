//! Output power: the state machine of one output and the wake rules (pure), then on a whole
//! headless compositor (the seat harness made headless, with a render node that renders): the
//! test control socket reads a powered-off output back black and a key of its keyboard turns it
//! on, the `set-output-power` action, and wlr-output-power-management as its clients see it.
//! The compositor tests need a render node Skarn can render on; without one they print why and
//! pass.

use std::{
    io::{Read, Write},
    os::unix::{fs::DirBuilderExt, net::UnixStream},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use serde_json::{json, Value};
use smithay::{
    output::Output,
    reexports::wayland_server::{backend::ClientData, Client, Resource},
    wayland::security_context::SecurityContext,
};
use wayland_client::{
    protocol::{
        wl_callback::WlCallback,
        wl_output::WlOutput,
        wl_registry::{self, WlRegistry},
    },
    Connection, EventQueue, Proxy, QueueHandle, WEnum,
};
use wayland_protocols_wlr::output_power_management::v1::client::{
    zwlr_output_power_manager_v1::ZwlrOutputPowerManagerV1,
    zwlr_output_power_v1::{self, ZwlrOutputPowerV1},
};

use super::*;
use crate::{
    backend::headless::{headless_for_tests, HeadlessOutputSpec},
    capture::policy::ClientClass,
    client::{ClientRole, ClientState},
    input::seat_tests::Harness,
    ipc::actions::{ActionContext, ActionStart},
};
use skarn_ipc::Action;

/*
 * The state machine
 */

#[test]
fn off_without_a_flip_in_flight_clears_at_once() {
    let mut power = PowerState::default();
    assert_eq!(power.mode, OutputPower::On);
    assert_eq!(power.request_off(false), OffStep::Clear);
    power.switched_off();
    assert!(power.is_off());
    assert_eq!(power.pending, None);
    // Off again: nothing to do.
    assert_eq!(power.request_off(false), OffStep::Nothing);
    assert_eq!(power.request_off(true), OffStep::Nothing);
}

#[test]
fn off_with_a_flip_in_flight_waits_for_it() {
    let mut power = PowerState::default();
    assert_eq!(power.request_off(true), OffStep::Deferred);
    assert_eq!(power.pending, Some(OutputPower::Off));
    assert_eq!(power.mode, OutputPower::On, "on until the flip completes");
    // Asked again while waiting: still one off.
    assert_eq!(power.request_off(true), OffStep::Nothing);
    assert_eq!(power.request_off(false), OffStep::Nothing);
    // The flip completes: it goes off now, once.
    assert!(power.flip_done());
    power.switched_off();
    assert!(!power.flip_done());
    assert!(power.is_off());
}

#[test]
fn on_before_the_flip_cancels_the_off() {
    let mut power = PowerState::default();
    assert_eq!(power.request_off(true), OffStep::Deferred);
    assert_eq!(power.request_on(), OnStep::Cancelled);
    assert!(!power.flip_done(), "the flip no longer switches it off");
    assert_eq!(power.mode, OutputPower::On);
    // An output that is on and not going off: nothing.
    assert_eq!(power.request_on(), OnStep::Nothing);
}

#[test]
fn a_failed_clear_leaves_the_output_on() {
    let mut power = PowerState::default();
    assert_eq!(power.request_off(false), OffStep::Clear);
    power.off_failed();
    assert_eq!(power.mode, OutputPower::On);
    assert_eq!(power.request_off(false), OffStep::Clear, "it may be tried again");
}

#[test]
fn on_re_enables_an_output_that_is_off() {
    let mut power = PowerState::default();
    power.request_off(false);
    power.switched_off();
    assert_eq!(power.request_on(), OnStep::Enable);
    assert_eq!(power.mode, OutputPower::On);
    assert_eq!(power.request_on(), OnStep::Nothing);
    // The first frame's time is reported once.
    power.woke_at = Some(Instant::now());
    assert!(power.first_frame_presented().is_some());
    assert!(power.first_frame_presented().is_none());
}

#[test]
fn colour_changes_are_held_while_off_only() {
    let mut power = PowerState::default();
    assert!(!power.hold_color(), "an output that is on applies them");
    assert!(!power.held_color);
    power.request_off(true);
    assert!(!power.hold_color(), "going off after the flip: still on, still applied");
    power.switched_off();
    assert!(power.hold_color());
    assert!(power.held_color);
    // Back on: the held state is the caller's to apply, the flag goes.
    assert_eq!(power.request_on(), OnStep::Enable);
    assert!(!power.held_color);
    assert!(!power.hold_color());
}

#[test]
fn wake_rules_follow_the_idle_table() {
    let both = IdleConfig::default();
    assert_eq!(
        both,
        IdleConfig {
            wake_on_key: true,
            wake_on_pointer: true,
            lock_after: 300,
            screen_off_after: 600,
            lock_inhibit_fullscreen: true,
            lock_inhibit_mpris: true,
            screen_off_inhibit_fullscreen: true,
            screen_off_inhibit_mpris: true,
        }
    );
    // A key going down on an idle keyboard wakes; a release (the key is down until it) or a
    // press with another key held does not.
    assert!(wake_due(ActivityKind::Key, &both, false));
    assert!(!wake_due(ActivityKind::Key, &both, true));
    assert!(wake_due(ActivityKind::Pointer, &both, false));
    assert!(wake_due(ActivityKind::Pointer, &both, true));

    let keys_only = IdleConfig {
        wake_on_key: true,
        wake_on_pointer: false,
        ..both
    };
    assert!(wake_due(ActivityKind::Key, &keys_only, false));
    assert!(!wake_due(ActivityKind::Pointer, &keys_only, false));

    let pointer_only = IdleConfig {
        wake_on_key: false,
        wake_on_pointer: true,
        ..both
    };
    assert!(!wake_due(ActivityKind::Key, &pointer_only, false));
    assert!(wake_due(ActivityKind::Pointer, &pointer_only, false));
}

#[test]
fn toggle_lights_everything_if_anything_is_dark() {
    assert_eq!(toggle_target(true), OutputPower::On);
    assert_eq!(toggle_target(false), OutputPower::Off);
}

#[test]
fn the_idle_table_parses_with_positions() {
    let config: crate::config::Config = toml::from_str("[idle]\nwake_on_pointer = false\n").unwrap();
    assert_eq!(
        config.idle,
        IdleConfig {
            wake_on_pointer: false,
            ..IdleConfig::default()
        }
    );
    assert_eq!(
        config.idle.describe(),
        "wake_on_key=true wake_on_pointer=false lock_after=300 screen_off_after=600 lock_inhibit_fullscreen=true lock_inhibit_mpris=true screen_off_inhibit_fullscreen=true screen_off_inhibit_mpris=true"
    );
    assert_eq!(crate::config::Config::without_panel().idle, IdleConfig::default());
    let err = toml::from_str::<crate::config::Config>("[idle]\nwake_on_mouse = true\n").unwrap_err();
    assert!(err.to_string().contains("wake_on_mouse"), "{err}");
    assert!(err.span().is_some(), "the error has a position");
}

#[test]
fn the_idle_timers_take_zero_to_a_day() {
    let idle = |text: &str| toml::from_str::<crate::config::Config>(text).map(|config| config.idle);
    let set = idle("[idle]\nlock_after = 120\nscreen_off_after = 0\n").unwrap();
    assert_eq!((set.lock_after, set.screen_off_after), (120, 0));
    assert_eq!(set.lock_timeout(), Some(Duration::from_secs(120)));
    assert_eq!(set.screen_off_timeout(), None, "0 = never");
    let defaults = IdleConfig::default();
    assert_eq!(defaults.lock_timeout(), Some(Duration::from_secs(300)));
    assert_eq!(defaults.screen_off_timeout(), Some(Duration::from_secs(600)));

    for key in ["lock_after", "screen_off_after"] {
        for good in [0, 1, 86_400] {
            let config = idle(&format!("[idle]\n{key} = {good}\n")).unwrap_or_else(|err| panic!("{key} {good}: {err}"));
            let value = if key == "lock_after" {
                config.lock_after
            } else {
                config.screen_off_after
            };
            assert_eq!(value, good);
        }
        for bad in ["86401", "-1", "4294967296", "1.5", "\"300\""] {
            let text = format!("[idle]\n{key} = {bad}\n");
            let err = idle(&text).unwrap_err();
            // The value's own line and column: line 2, just after "key = ".
            let span = err
                .span()
                .unwrap_or_else(|| panic!("{key} = {bad}: no position in {err}"));
            assert_eq!(&text[span], bad, "{key} = {bad}: {err}");
            if !bad.contains(['.', '"']) {
                assert!(
                    err.to_string().contains(&format!("{key} {bad} is outside 0 ..= 86400")),
                    "{err}"
                );
            }
        }
    }
}

#[test]
fn the_example_config_has_the_idle_defaults() {
    let example = include_str!("../../config.example.toml");
    let config: crate::config::Config = toml::from_str(example).unwrap();
    assert_eq!(config.idle, IdleConfig::default());
}

#[test]
fn only_regular_clients_control_output_power() {
    let classes = [
        ClientClass::Portal,
        ClientClass::Regular,
        ClientClass::Dialog,
        ClientClass::Sandboxed,
        ClientClass::Denied,
    ];
    let allowed: Vec<ClientClass> = classes
        .into_iter()
        .filter(|class| may_control_output_power(*class))
        .collect();
    assert_eq!(allowed, [ClientClass::Regular]);
}

/*
 * The compositor
 */

/// The seat harness made headless, with one 320x240 output that has shown its first frame.
fn headless() -> Option<(Harness, Output)> {
    let mut harness = Harness::new()?;
    if let Err(why) = headless_for_tests(&mut harness.state) {
        eprintln!("skipped: {why}");
        return None;
    }
    let spec = HeadlessOutputSpec::parse("HEADLESS-1=320x240@60").unwrap();
    let output = harness
        .state
        .add_headless_output(&spec)
        .expect("the output is added")
        .expect("the output is enabled");
    let presented = presented(&harness, &output);
    pump_until(&mut harness, "the first frame", |state| {
        state.backend.devices.values().any(|device| {
            device
                .surfaces
                .values()
                .any(|surface| surface.sink.headless().is_some_and(|sink| sink.presented > presented))
        })
    });
    Some((harness, output))
}

/// Frames presented on `output`.
fn presented(harness: &Harness, output: &Output) -> u64 {
    sink_counter(harness, output, |sink| sink.presented)
}

/// Frames rendered on `output`.
fn rendered(harness: &Harness, output: &Output) -> u64 {
    sink_counter(harness, output, |sink| sink.rendered)
}

fn sink_counter(
    harness: &Harness,
    output: &Output,
    counter: impl Fn(&crate::backend::sink::HeadlessSink) -> u64,
) -> u64 {
    let id = output.user_data().get::<OutputId>().copied().expect("a backend output");
    let sink = harness.state.backend.devices[&id.node].surfaces[&id.crtc]
        .sink
        .headless()
        .expect("a headless sink");
    counter(sink)
}

/// Turns the event loop (with a short wait, for timers and fences) until `done` holds.
fn pump_until(harness: &mut Harness, what: &str, mut done: impl FnMut(&mut Skarn) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !done(&mut harness.state) {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        harness
            .event_loop
            .dispatch(Some(Duration::from_millis(5)), &mut harness.state)
            .expect("the event loop dispatches");
        harness
            .state
            .display_handle
            .flush_clients()
            .expect("the clients are flushed");
    }
}

/// Turns the event loop until `output` is off (it may wait for a frame on its way).
fn pump_until_off(harness: &mut Harness, output: &Output) {
    pump_until(harness, "the output to go off", |state| {
        state.output_power(output) == OutputPower::Off
    });
}

/// Turns the event loop for `time`.
fn pump_for(harness: &mut Harness, time: Duration) {
    let until = Instant::now() + time;
    pump_until(harness, "time to pass", |_| Instant::now() >= until);
}

/// A private directory for the socket and the readbacks, removed when dropped.
struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Dir {
        let dir = std::env::temp_dir().join(format!("sk-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        Dir(dir)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A connection to the test control socket.
struct TestSocket {
    stream: UnixStream,
    buffer: Vec<u8>,
    next_id: u64,
}

impl TestSocket {
    fn connect(harness: &mut Harness, path: &Path) -> TestSocket {
        harness.state.start_test_socket(path).expect("the test socket listens");
        let stream = UnixStream::connect(path).expect("the test socket accepts");
        stream.set_nonblocking(true).unwrap();
        TestSocket {
            stream,
            buffer: Vec::new(),
            next_id: 1,
        }
    }

    /// Sends `request` (an object without its id) and waits for its reply's `ok`.
    fn request(&mut self, harness: &mut Harness, mut request: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        request["id"] = json!(id);
        let mut line = request.to_string();
        line.push('\n');
        self.stream.write_all(line.as_bytes()).unwrap();
        let mut reply = None;
        pump_until(harness, "a test socket reply", |_| {
            let mut chunk = [0u8; 4096];
            loop {
                match self.stream.read(&mut chunk) {
                    Ok(0) => panic!("the test socket closed"),
                    Ok(n) => self.buffer.extend_from_slice(&chunk[..n]),
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(err) => panic!("reading the test socket: {err}"),
                }
            }
            while let Some(end) = self.buffer.iter().position(|byte| *byte == b'\n') {
                let line: Vec<u8> = self.buffer.drain(..=end).collect();
                let value: Value = serde_json::from_slice(&line).unwrap();
                if value["id"] == json!(id) {
                    reply = Some(value);
                }
            }
            reply.is_some()
        });
        let reply = reply.unwrap();
        assert!(reply.get("error").is_none(), "{request}: {reply}");
        reply["ok"].clone()
    }

    /// The pixels (RGB, 8-bit) of a readback of `output`.
    fn readback(&mut self, harness: &mut Harness, dir: &Dir, output: &str) -> Vec<u8> {
        let path = dir.0.join(format!("readback-{}.png", self.next_id));
        self.request(harness, json!({"verb": "readback", "output": output, "path": path}));
        let bytes = std::fs::read(&path).unwrap();
        let mut reader = png::Decoder::new(std::io::Cursor::new(bytes)).read_info().unwrap();
        let mut buf = vec![0; reader.output_buffer_size().unwrap()];
        let frame = reader.next_frame(&mut buf).unwrap();
        buf.truncate(frame.buffer_size());
        buf
    }
}

#[test]
fn a_powered_off_output_reads_back_black_and_a_test_socket_key_lights_it() {
    let Some((mut harness, output)) = headless() else {
        return;
    };
    let dir = Dir::new("power-readback");
    let mut socket = TestSocket::connect(&mut harness, &dir.0.join("test.sock"));

    let lit = socket.readback(&mut harness, &dir, "HEADLESS-1");
    assert!(lit.iter().any(|sample| *sample != 0), "the desktop is not black");

    // Off through the action a bind runs.
    let off: Action = r#"{"set-output-power":"off"}"#.parse().unwrap();
    let reply = harness.state.run_action(&off, &ActionContext::bind());
    assert_eq!(
        reply,
        ActionStart::Done(Ok(ActionReply {
            outputs: Some(vec!["HEADLESS-1".into()]),
            ..ActionReply::default()
        }))
    );
    pump_until_off(&mut harness, &output);
    let dark = socket.readback(&mut harness, &dir, "HEADLESS-1");
    assert_eq!(dark.len(), lit.len());
    assert!(dark.iter().all(|sample| *sample == 0), "a dark screen reads back black");

    // Nothing is rendered while it is off, whatever asks for a repaint.
    let before = rendered(&harness, &output);
    harness.state.schedule_repaint_all();
    pump_for(&mut harness, Duration::from_millis(100));
    assert_eq!(rendered(&harness, &output), before);

    // A key of the test socket's keyboard (A) is physical input: it wakes the output.
    socket.request(&mut harness, json!({"verb": "key", "keycode": 30, "state": "tap"}));
    assert_eq!(harness.state.output_power(&output), OutputPower::On);
    let presented_before = presented(&harness, &output);
    pump_until(&mut harness, "a frame after waking", |state| {
        let id = output.user_data().get::<OutputId>().copied().unwrap();
        state.backend.devices[&id.node].surfaces[&id.crtc]
            .sink
            .headless()
            .is_some_and(|sink| sink.presented > presented_before)
    });
    assert_eq!(
        socket.readback(&mut harness, &dir, "HEADLESS-1"),
        lit,
        "the desktop is back"
    );
}

#[test]
fn the_release_of_the_key_that_switched_the_outputs_off_does_not_wake_them() {
    let Some((mut harness, output)) = headless() else {
        return;
    };
    let key = smithay::input::keyboard::Keycode::new(30 + 8);
    harness.state.keyboard_key(
        key,
        smithay::backend::input::KeyState::Pressed,
        0,
        None,
        crate::input::InputSource::Physical,
        false,
    );
    harness.state.set_all_outputs_power(OutputPower::Off, PowerCause::Bind);
    pump_until_off(&mut harness, &output);
    harness.state.keyboard_key(
        key,
        smithay::backend::input::KeyState::Released,
        0,
        None,
        crate::input::InputSource::Physical,
        false,
    );
    assert_eq!(
        harness.state.output_power(&output),
        OutputPower::Off,
        "a release does not wake"
    );

    // `wake_on_key = false`: a key press does not either; the pointer does.
    harness.state.config.idle.wake_on_key = false;
    harness.state.on_user_activity(ActivityKind::Key);
    assert_eq!(harness.state.output_power(&output), OutputPower::Off);
    harness.state.on_user_activity(ActivityKind::Pointer);
    assert_eq!(harness.state.output_power(&output), OutputPower::On);
}

#[test]
fn toggle_and_output_references() {
    let Some((mut harness, output)) = headless() else {
        return;
    };
    let run = |harness: &mut Harness, action: &str| {
        let action: Action = action.parse().unwrap();
        harness.state.run_action(&action, &ActionContext::bind())
    };
    // Toggle with everything on: off.
    assert!(matches!(
        run(&mut harness, r#"{"set-output-power":"toggle"}"#),
        ActionStart::Done(Ok(_))
    ));
    pump_until_off(&mut harness, &output);
    // Off again changes nothing; toggle with something off: on.
    run(&mut harness, r#"{"set-output-power":"off"}"#);
    assert_eq!(harness.state.output_power(&output), OutputPower::Off);
    run(
        &mut harness,
        r#"{"set-output-power":{"state":"toggle","output":"HEADLESS-1"}}"#,
    );
    assert_eq!(harness.state.output_power(&output), OutputPower::On);
    // An output that does not exist.
    let ActionStart::Done(Err(err)) = run(&mut harness, r#"{"set-output-power":{"state":"off","output":"DP-9"}}"#)
    else {
        panic!("an unknown output is an error");
    };
    assert_eq!(err.code, ErrorCode::NoSuchOutput);
    assert_eq!(harness.state.output_power(&output), OutputPower::On);
}

/*
 * wlr-output-power-management
 */

const MANAGER: &str = "zwlr_output_power_manager_v1";

/// What a client received.
#[derive(Default)]
struct Seen {
    globals: Vec<(u32, String, u32)>,
    syncs: usize,
    /// Per `zwlr_output_power_v1` (by its index among the client's), what it was told.
    events: Vec<(usize, String)>,
}

impl wayland_client::Dispatch<WlRegistry, ()> for Seen {
    fn event(
        seen: &mut Self,
        _registry: &WlRegistry,
        event: wl_registry::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            seen.globals.push((name, interface, version));
        }
    }
}

impl wayland_client::Dispatch<WlCallback, ()> for Seen {
    fn event(
        seen: &mut Self,
        _callback: &WlCallback,
        _event: wayland_client::protocol::wl_callback::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        seen.syncs += 1;
    }
}

impl wayland_client::Dispatch<ZwlrOutputPowerV1, usize> for Seen {
    fn event(
        seen: &mut Self,
        _object: &ZwlrOutputPowerV1,
        event: zwlr_output_power_v1::Event,
        index: &usize,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        let event = match event {
            zwlr_output_power_v1::Event::Mode {
                mode: WEnum::Value(zwlr_output_power_v1::Mode::On),
            } => "on".to_owned(),
            zwlr_output_power_v1::Event::Mode {
                mode: WEnum::Value(zwlr_output_power_v1::Mode::Off),
            } => "off".to_owned(),
            zwlr_output_power_v1::Event::Failed => "failed".to_owned(),
            other => format!("{other:?}"),
        };
        seen.events.push((*index, event));
    }
}

wayland_client::delegate_noop!(Seen: ignore WlOutput);
wayland_client::delegate_noop!(Seen: ZwlrOutputPowerManagerV1);

/// A client of the compositor, inserted with `data`.
struct Peer {
    conn: Connection,
    queue: EventQueue<Seen>,
    qh: QueueHandle<Seen>,
    registry: WlRegistry,
    seen: Seen,
    objects: usize,
    /// Its server side.
    client: Client,
}

impl Peer {
    fn connect(harness: &mut Harness, data: std::sync::Arc<dyn ClientData>) -> Peer {
        let (server, client) = UnixStream::pair().expect("a socket pair");
        let server = harness
            .state
            .display_handle
            .insert_client(server, data)
            .expect("the client is inserted");
        let conn = Connection::from_socket(client).expect("client connection");
        let queue = conn.new_event_queue();
        let qh = queue.handle();
        let registry = conn.display().get_registry(&qh, ());
        let mut peer = Peer {
            conn,
            queue,
            qh,
            registry,
            seen: Seen::default(),
            objects: 0,
            client: server,
        };
        peer.sync(harness);
        peer
    }

    fn with_role(harness: &mut Harness, role: ClientRole) -> Peer {
        Peer::connect(harness, std::sync::Arc::new(ClientState::with_role(role)))
    }

    /// Sends what is queued and returns once the compositor answered everything; `false` when
    /// the connection died (a protocol error).
    fn sync(&mut self, harness: &mut Harness) -> bool {
        let syncs = self.seen.syncs;
        let _callback = self.conn.display().sync(&self.qh, ());
        for _ in 0..16 {
            if self.conn.flush().is_err() {
                return false;
            }
            pump_for(harness, Duration::from_millis(2));
            if self.queue.blocking_dispatch(&mut self.seen).is_err() {
                return false;
            }
            if self.seen.syncs > syncs {
                return true;
            }
        }
        panic!("the compositor never answered wl_display.sync");
    }

    fn offered(&self, interface: &str) -> Option<u32> {
        self.seen
            .globals
            .iter()
            .find(|(_, other, _)| other == interface)
            .map(|(_, _, version)| *version)
    }

    fn bind<I: Proxy + 'static>(&self, interface: &str, version: u32) -> I
    where
        Seen: wayland_client::Dispatch<I, ()>,
    {
        let name = self
            .seen
            .globals
            .iter()
            .find(|(_, other, _)| other == interface)
            .unwrap_or_else(|| panic!("{interface} is not listed"))
            .0;
        self.registry.bind(name, version, &self.qh, ())
    }

    /// A `zwlr_output_power_v1` for the client's `wl_output`; its events are filed under the
    /// index returned.
    fn power(&mut self, manager: &ZwlrOutputPowerManagerV1, output: &WlOutput) -> (ZwlrOutputPowerV1, usize) {
        let index = self.objects;
        self.objects += 1;
        (manager.get_output_power(output, &self.qh, index), index)
    }

    fn events(&mut self, index: usize) -> Vec<String> {
        let (mine, others): (Vec<_>, Vec<_>) = std::mem::take(&mut self.seen.events)
            .into_iter()
            .partition(|(of, _)| *of == index);
        self.seen.events = others;
        mine.into_iter().map(|(_, event)| event).collect()
    }
}

#[test]
fn the_manager_is_offered_to_regular_clients_only() {
    let Some((mut harness, _output)) = headless() else {
        return;
    };
    let regular = Peer::with_role(&mut harness, ClientRole::Regular);
    assert_eq!(regular.offered(MANAGER), Some(1));
    let sandboxed = ClientRole::Sandboxed(SecurityContext {
        sandbox_engine: Some("org.flatpak".into()),
        app_id: Some("org.example.App".into()),
        instance_id: Some("1".into()),
        creator_client_id: regular.client.id(),
    });
    for (who, role) in [
        ("sandboxed", sandboxed),
        ("dialog", ClientRole::PortalDialog { dialog: 1 }),
        ("portal", ClientRole::Portal),
    ] {
        let peer = Peer::with_role(&mut harness, role);
        assert!(peer.offered("wl_output").is_some(), "{who} lists the globals");
        assert_eq!(peer.offered(MANAGER), None, "{who}");
    }
}

#[test]
fn every_object_hears_the_mode_and_fails_when_its_output_goes() {
    let Some((mut harness, output)) = headless() else {
        return;
    };
    let mut first = Peer::with_role(&mut harness, ClientRole::Regular);
    let mut second = Peer::with_role(&mut harness, ClientRole::Regular);
    let manager_a: ZwlrOutputPowerManagerV1 = first.bind(MANAGER, 1);
    let output_a: WlOutput = first.bind("wl_output", 4);
    let manager_b: ZwlrOutputPowerManagerV1 = second.bind(MANAGER, 1);
    let output_b: WlOutput = second.bind("wl_output", 4);
    let (power_a, a) = first.power(&manager_a, &output_a);
    let (_power_a2, a2) = first.power(&manager_a, &output_a);
    let (_power_b, b) = second.power(&manager_b, &output_b);
    assert!(first.sync(&mut harness) && second.sync(&mut harness));
    // The mode at once.
    assert_eq!(first.events(a), ["on"]);
    assert_eq!(first.events(a2), ["on"]);
    assert_eq!(second.events(b), ["on"]);

    // One client switches it off: every object hears it, the other client's too.
    power_a.set_mode(zwlr_output_power_v1::Mode::Off);
    assert!(first.sync(&mut harness));
    pump_until_off(&mut harness, &output);
    assert!(first.sync(&mut harness) && second.sync(&mut harness));
    assert_eq!(first.events(a), ["off"]);
    assert_eq!(first.events(a2), ["off"]);
    assert_eq!(second.events(b), ["off"]);
    // Off again: no change, no event.
    power_a.set_mode(zwlr_output_power_v1::Mode::Off);
    assert!(first.sync(&mut harness));
    assert!(first.events(a).is_empty());

    // Woken by input: the objects hear that too.
    harness.state.on_user_activity(ActivityKind::Pointer);
    assert!(first.sync(&mut harness) && second.sync(&mut harness));
    assert_eq!(first.events(a), ["on"]);
    assert_eq!(first.events(a2), ["on"]);
    assert_eq!(second.events(b), ["on"]);

    // A new object for an output that is off says so. The frame drawn on waking may still be
    // on its way: the output goes off once it is shown.
    harness
        .state
        .set_output_power(&output, OutputPower::Off, PowerCause::Ipc);
    pump_until_off(&mut harness, &output);
    let (_late, late) = second.power(&manager_b, &output_b);
    assert!(second.sync(&mut harness));
    assert_eq!(second.events(late), ["off"]);
    assert_eq!(second.events(b), ["off"]);
    assert!(first.sync(&mut harness));
    assert_eq!(first.events(a), ["off"]);
    assert_eq!(first.events(a2), ["off"]);

    // The output goes: its objects fail, and a request on one is ignored.
    harness.state.remove_headless_output("HEADLESS-1").unwrap();
    assert!(first.sync(&mut harness) && second.sync(&mut harness));
    assert_eq!(first.events(a), ["failed"]);
    assert_eq!(first.events(a2), ["failed"]);
    assert_eq!(second.events(b), ["failed"]);
    assert_eq!(second.events(late), ["failed"]);
    power_a.set_mode(zwlr_output_power_v1::Mode::On);
    assert!(first.sync(&mut harness), "an inert object is no error");
    assert!(first.events(a).is_empty());
    assert!(harness.state.output_power.objects.is_empty());
}

#[test]
fn an_unknown_mode_is_a_protocol_error() {
    let Some((mut harness, output)) = headless() else {
        return;
    };
    let mut peer = Peer::with_role(&mut harness, ClientRole::Regular);
    let manager: ZwlrOutputPowerManagerV1 = peer.bind(MANAGER, 1);
    let wl_output: WlOutput = peer.bind("wl_output", 4);
    let (power, _) = peer.power(&manager, &wl_output);
    assert!(peer.sync(&mut harness));
    power
        .send_request(zwlr_output_power_v1::Request::SetMode {
            mode: WEnum::Unknown(7),
        })
        .unwrap();
    assert!(!peer.sync(&mut harness), "the client is disconnected");
    let err = peer.conn.protocol_error().expect("a protocol error");
    assert_eq!(err.code, zwlr_output_power_v1::Error::InvalidMode as u32);
    assert_eq!(err.object_interface, "zwlr_output_power_v1");
    assert_eq!(harness.state.output_power(&output), OutputPower::On);
    // Its object is forgotten with it.
    pump_for(&mut harness, Duration::from_millis(10));
    assert!(harness
        .state
        .output_power
        .objects
        .iter()
        .all(|object| object.is_alive()));
}
