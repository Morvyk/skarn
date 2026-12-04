//! wlr-output-management on a whole headless compositor (the seat harness made headless), whose
//! outputs take any name and list the modes a test gives them: what a manager is told, what it
//! hears when the outputs change, what a configuration does, and what is refused. The
//! compositor tests need a render node Skarn can render on; without one they print why and pass.

use std::os::unix::net::UnixStream;

use smithay::reexports::wayland_protocols_wlr::output_management::v1::client::{
    zwlr_output_configuration_head_v1::ZwlrOutputConfigurationHeadV1 as ClientConfigurationHead,
    zwlr_output_configuration_v1::{self as client_configuration, ZwlrOutputConfigurationV1 as ClientConfiguration},
    zwlr_output_head_v1::{self as client_head, AdaptiveSyncState as ClientSync, ZwlrOutputHeadV1 as ClientHead},
    zwlr_output_manager_v1::{self as client_manager, ZwlrOutputManagerV1 as ClientManager},
    zwlr_output_mode_v1::{self as client_mode, ZwlrOutputModeV1 as ClientMode},
};
use wayland_client::{
    backend::{protocol::ProtocolError, ObjectId},
    protocol::{
        wl_callback::WlCallback,
        wl_output::Transform as ClientTransform,
        wl_registry::{self, WlRegistry},
    },
    Connection, DispatchError, EventQueue, Proxy, QueueHandle, WEnum,
};

use super::*;
use crate::{
    backend::{
        apply::parse_transform,
        headless::{headless_for_tests, HeadlessOutputSpec},
    },
    client::ClientRole,
    config::Action,
    input::seat_tests::{Harness, Watchdog},
    ipc::actions::{ActionContext, ActionStart},
};

/// A head as a client was told it.
#[derive(Clone, Debug, Default)]
struct SeenHead {
    name: String,
    description: String,
    make: Option<String>,
    model: Option<String>,
    physical: Option<(i32, i32)>,
    modes: Vec<ClientMode>,
    enabled: Option<bool>,
    current_mode: Option<ClientMode>,
    position: Option<(i32, i32)>,
    transform: Option<ClientTransform>,
    scale: Option<f64>,
    adaptive_sync: Option<bool>,
    finished: bool,
    /// Every event since the test last looked, by name.
    events: Vec<&'static str>,
}

/// What a client received.
#[derive(Default)]
struct Seen {
    globals: Vec<(u32, String, u32)>,
    syncs: u32,
    heads: Vec<(ClientHead, SeenHead)>,
    /// Each mode's width, height, refresh and whether it is the preferred one.
    modes: Vec<(ClientMode, (i32, i32, i32, bool))>,
    done: Vec<u32>,
    finished: bool,
    /// `succeeded`, `failed` or `cancelled`, by configuration.
    results: Vec<(ObjectId, &'static str)>,
}

impl wayland_client::Dispatch<WlRegistry, ()> for Seen {
    fn event(seen: &mut Self, _: &WlRegistry, event: wl_registry::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let wl_registry::Event::Global { name, interface, version } = event {
            seen.globals.push((name, interface, version));
        }
    }
}

impl wayland_client::Dispatch<WlCallback, ()> for Seen {
    fn event(
        seen: &mut Self,
        _: &WlCallback,
        _: wayland_client::protocol::wl_callback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        seen.syncs += 1;
    }
}

impl wayland_client::Dispatch<ClientManager, ()> for Seen {
    fn event(
        seen: &mut Self,
        _: &ClientManager,
        event: client_manager::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            client_manager::Event::Head { head } => seen.heads.push((head, SeenHead::default())),
            client_manager::Event::Done { serial } => seen.done.push(serial),
            client_manager::Event::Finished => seen.finished = true,
            _ => {}
        }
    }

    wayland_client::event_created_child!(Seen, ClientManager, [
        client_manager::EVT_HEAD_OPCODE => (ClientHead, ()),
    ]);
}

impl wayland_client::Dispatch<ClientHead, ()> for Seen {
    fn event(seen: &mut Self, head: &ClientHead, event: client_head::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        use client_head::Event as E;
        let (_, entry) = seen.heads.iter_mut().find(|(known, _)| known == head).expect("a head the manager named");
        let name = match event {
            E::Name { name } => {
                entry.name = name;
                "name"
            }
            E::Description { description } => {
                entry.description = description;
                "description"
            }
            E::PhysicalSize { width, height } => {
                entry.physical = Some((width, height));
                "physical_size"
            }
            E::Mode { mode } => {
                entry.modes.push(mode);
                "mode"
            }
            E::Enabled { enabled } => {
                entry.enabled = Some(enabled != 0);
                "enabled"
            }
            E::CurrentMode { mode } => {
                entry.current_mode = Some(mode);
                "current_mode"
            }
            E::Position { x, y } => {
                entry.position = Some((x, y));
                "position"
            }
            E::Transform { transform } => {
                entry.transform = transform.into_result().ok();
                "transform"
            }
            E::Scale { scale } => {
                entry.scale = Some(scale);
                "scale"
            }
            E::Finished => {
                entry.finished = true;
                "finished"
            }
            E::Make { make } => {
                entry.make = Some(make);
                "make"
            }
            E::Model { model } => {
                entry.model = Some(model);
                "model"
            }
            E::SerialNumber { .. } => "serial_number",
            E::AdaptiveSync { state } => {
                entry.adaptive_sync = Some(state == WEnum::Value(ClientSync::Enabled));
                "adaptive_sync"
            }
            _ => "?",
        };
        entry.events.push(name);
    }

    wayland_client::event_created_child!(Seen, ClientHead, [
        client_head::EVT_MODE_OPCODE => (ClientMode, ()),
    ]);
}

impl wayland_client::Dispatch<ClientMode, ()> for Seen {
    fn event(seen: &mut Self, mode: &ClientMode, event: client_mode::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if !seen.modes.iter().any(|(known, _)| known == mode) {
            seen.modes.push((mode.clone(), (0, 0, 0, false)));
        }
        let (_, entry) = seen.modes.iter_mut().find(|(known, _)| known == mode).unwrap();
        match event {
            client_mode::Event::Size { width, height } => (entry.0, entry.1) = (width, height),
            client_mode::Event::Refresh { refresh } => entry.2 = refresh,
            client_mode::Event::Preferred => entry.3 = true,
            _ => {}
        }
    }
}

impl wayland_client::Dispatch<ClientConfiguration, ()> for Seen {
    fn event(
        seen: &mut Self,
        configuration: &ClientConfiguration,
        event: client_configuration::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let result = match event {
            client_configuration::Event::Succeeded => "succeeded",
            client_configuration::Event::Failed => "failed",
            client_configuration::Event::Cancelled => "cancelled",
            _ => "?",
        };
        seen.results.push((configuration.id(), result));
    }
}

wayland_client::delegate_noop!(Seen: ClientConfigurationHead);

/// A client of the output manager.
struct Tool {
    conn: Connection,
    queue: EventQueue<Seen>,
    qh: QueueHandle<Seen>,
    registry: WlRegistry,
    seen: Seen,
    manager: Option<ClientManager>,
}

impl Tool {
    /// A client of `role`, which has seen the registry.
    fn connect(harness: &mut Harness, role: ClientRole) -> Tool {
        let (server, client) = UnixStream::pair().expect("a socket pair");
        harness.state.accept_client(server, role);
        let conn = Connection::from_socket(client).expect("client connection");
        let queue = conn.new_event_queue();
        let qh = queue.handle();
        let registry = conn.display().get_registry(&qh, ());
        let mut tool = Tool {
            conn,
            queue,
            qh,
            registry,
            seen: Seen::default(),
            manager: None,
        };
        tool.sync(harness);
        tool
    }

    /// A regular client that bound the manager at `version` and was told the heads.
    fn bound(harness: &mut Harness, version: u32) -> Tool {
        let mut tool = Tool::connect(harness, ClientRole::Regular);
        let (name, _, _) = tool.global().expect("the output manager is listed").clone();
        tool.manager = Some(tool.registry.bind(name, version, &tool.qh, ()));
        tool.sync(harness);
        tool
    }

    fn global(&self) -> Option<&(u32, String, u32)> {
        self.seen.globals.iter().find(|(_, interface, _)| interface == "zwlr_output_manager_v1")
    }

    /// A turn of the compositor's loop, with the output-management step the real loop has, and
    /// the answers read; the protocol error that killed the client, if one did.
    fn roundtrip(&mut self, harness: &mut Harness) -> Result<(), ProtocolError> {
        let syncs = self.seen.syncs;
        let _callback = self.conn.display().sync(&self.qh, ());
        for _ in 0..16 {
            let _ = self.conn.flush();
            harness.dispatch();
            harness.state.output_management_refresh();
            harness.state.display_handle.flush_clients().expect("the clients are flushed");
            match self.queue.blocking_dispatch(&mut self.seen) {
                Ok(_) => {}
                Err(DispatchError::Backend(_)) => {
                    return Err(self.conn.protocol_error().expect("the client was killed by a protocol error"));
                }
                Err(err) => panic!("client dispatch: {err}"),
            }
            if self.seen.syncs > syncs {
                return Ok(());
            }
        }
        panic!("the compositor never answered wl_display.sync");
    }

    fn sync(&mut self, harness: &mut Harness) {
        if let Err(err) = self.roundtrip(harness) {
            panic!("unexpected protocol error: {err:?}");
        }
    }

    /// The head `name` that is not finished.
    fn head(&self, name: &str) -> (ClientHead, SeenHead) {
        let found = self.seen.heads.iter().find(|(_, head)| head.name == name && !head.finished);
        found.cloned().unwrap_or_else(|| panic!("no head {name}"))
    }

    /// The events the head `name` got since they were last taken.
    fn take_events(&mut self, name: &str) -> Vec<&'static str> {
        let entry = self.seen.heads.iter_mut().find(|(_, head)| head.name == name && !head.finished);
        std::mem::take(&mut entry.unwrap_or_else(|| panic!("no head {name}")).1.events)
    }

    /// Width, height, refresh and preference of `mode`.
    fn mode(&self, mode: &ClientMode) -> (i32, i32, i32, bool) {
        self.seen.modes.iter().find(|(known, _)| known == mode).expect("a mode a head named").1
    }

    /// The mode of the head `name` with these numbers.
    fn mode_of(&self, name: &str, width: i32, height: i32, refresh: i32) -> ClientMode {
        let (_, head) = self.head(name);
        let found = head.modes.iter().find(|mode| {
            let (w, h, r, _) = self.mode(mode);
            (w, h, r) == (width, height, refresh)
        });
        found.cloned().unwrap_or_else(|| panic!("{name} has no mode {width}x{height}@{refresh}"))
    }

    fn serial(&self) -> u32 {
        *self.seen.done.last().expect("a done")
    }

    /// A configuration made with the serial the client knows.
    fn configuration(&self) -> ClientConfiguration {
        self.manager.as_ref().unwrap().create_configuration(self.serial(), &self.qh, ())
    }

    fn enable(&self, configuration: &ClientConfiguration, name: &str) -> ClientConfigurationHead {
        configuration.enable_head(&self.head(name).0, &self.qh, ())
    }

    /// What `configuration` was answered, after a turn of the loop.
    fn result(&mut self, harness: &mut Harness, configuration: &ClientConfiguration) -> &'static str {
        self.sync(harness);
        let id = configuration.id();
        let results: Vec<_> = self.seen.results.iter().filter(|(of, _)| *of == id).map(|(_, result)| *result).collect();
        assert_eq!(results.len(), 1, "one answer for a configuration: {results:?}");
        results[0]
    }
}

/// A headless compositor with the outputs `specs` (`NAME=WxH@HZ[,modes=…]`), or `None` (and
/// why, printed) on a machine without a render node.
fn compositor(specs: &[&str]) -> Option<Harness> {
    let mut harness = Harness::new()?;
    if let Err(why) = headless_for_tests(&mut harness.state) {
        eprintln!("skipped: {why}");
        return None;
    }
    for spec in specs {
        harness.state.add_headless_output(&HeadlessOutputSpec::parse(spec).unwrap()).unwrap();
    }
    Some(harness)
}

/// Runs the `configure-output` the JSON `arguments` spell.
fn configure(harness: &mut Harness, arguments: serde_json::Value) {
    let action: Action = serde_json::from_value(serde_json::json!({ "configure-output": arguments })).unwrap();
    match harness.state.run_action(&action, &ActionContext::bind()) {
        ActionStart::Done(Ok(_)) => {}
        ActionStart::Done(Err(err)) => panic!("configure-output: {}", err.message),
        _ => panic!("configure-output did not finish at once"),
    }
}

/// An output as the compositor has it: its mode's size, scale, transform and position.
type Arranged = ((i32, i32), f64, Transform, (i32, i32));

/// The output `name` of the compositor.
fn output(harness: &Harness, name: &str) -> Option<Arranged> {
    let output = harness.state.space.outputs().find(|output| output.name() == name)?;
    let mode = output.current_mode()?;
    let location = output.current_location();
    Some((
        (mode.size.w, mode.size.h),
        output.current_scale().fractional_scale(),
        output.current_transform(),
        (location.x, location.y),
    ))
}

const TWO: [&str; 2] = ["DP-1=1920x1080@60,modes=1280x720@60;1920x1080@120", "DP-2=1280x720@60"];

#[test]
fn a_manager_is_told_every_monitor_with_its_modes_and_its_state() {
    let _watchdog = Watchdog::new("the output-management head test");
    let Some(mut harness) = compositor(&TWO) else {
        return;
    };
    let tool = Tool::bound(&mut harness, 4);
    assert_eq!(tool.seen.done.len(), 1, "one done after the heads");
    assert_eq!(tool.seen.heads.len(), 2);

    let (_, first) = tool.head("DP-1");
    assert!(first.description.contains("DP-1"), "{}", first.description);
    assert!(first.make.is_some() && first.model.is_some());
    let modes: Vec<_> = first.modes.iter().map(|mode| tool.mode(mode)).collect();
    assert_eq!(modes, [(1920, 1080, 60_000, true), (1280, 720, 60_000, false), (1920, 1080, 120_000, false)]);
    assert_eq!(first.enabled, Some(true));
    assert_eq!(first.current_mode.as_ref().map(|mode| tool.mode(mode)), Some((1920, 1080, 60_000, true)));
    assert_eq!(first.position, Some((0, 0)));
    assert_eq!(first.transform, Some(ClientTransform::Normal));
    assert_eq!(first.scale, Some(1.0));
    assert_eq!(first.adaptive_sync, Some(false));

    let (_, second) = tool.head("DP-2");
    assert_eq!(second.modes.len(), 1);
    assert_eq!(second.position, Some((1920, 0)), "right of the first");

    // An older client is told no more than its version has.
    let old = Tool::bound(&mut harness, 1);
    let (_, head) = old.head("DP-1");
    assert_eq!((head.make, head.adaptive_sync), (None, None));
    assert_eq!(head.enabled, Some(true));
    assert_eq!(old.serial(), tool.serial());
}

#[test]
fn the_manager_is_for_the_users_own_tools() {
    let _watchdog = Watchdog::new("the output-management global test");
    let Some(mut harness) = compositor(&["DP-1=800x600@60"]) else {
        return;
    };
    let regular = Tool::connect(&mut harness, ClientRole::Regular);
    assert_eq!(regular.global().map(|(_, _, version)| *version), Some(4));
    let portal = Tool::connect(&mut harness, ClientRole::Portal);
    assert!(portal.global().is_none(), "the portal arranges no monitors");
    let dialog = Tool::connect(&mut harness, ClientRole::PortalDialog { dialog: 1 });
    assert!(dialog.global().is_none());
}

#[test]
fn what_changes_about_the_outputs_is_told_once_with_a_new_serial() {
    let _watchdog = Watchdog::new("the output-management change test");
    let Some(mut harness) = compositor(&TWO) else {
        return;
    };
    let mut tool = Tool::bound(&mut harness, 4);
    let serial = tool.serial();
    tool.take_events("DP-1");
    tool.take_events("DP-2");

    // Nothing changed: nothing is said.
    tool.sync(&mut harness);
    assert_eq!(tool.seen.done.len(), 1);

    // A scale and a transform: just those, and what moved because of them.
    configure(&mut harness, serde_json::json!({ "output": "DP-1", "scale": 2.0, "transform": "180" }));
    tool.sync(&mut harness);
    assert_eq!(tool.take_events("DP-1"), ["transform", "scale"]);
    assert_eq!(tool.take_events("DP-2"), ["position"], "DP-2 is right of a narrower DP-1 now");
    let (_, first) = tool.head("DP-1");
    assert_eq!((first.scale, first.transform), (Some(2.0), Some(ClientTransform::_180)));
    assert_eq!(tool.head("DP-2").1.position, Some((960, 0)));
    assert_eq!(tool.seen.done, [serial, serial + 1]);

    // Another mode.
    configure(&mut harness, serde_json::json!({ "output": "DP-1", "mode": "1920x1080@120" }));
    tool.sync(&mut harness);
    assert_eq!(tool.take_events("DP-1"), ["current_mode"]);
    let (_, first) = tool.head("DP-1");
    assert_eq!(first.current_mode.as_ref().map(|mode| tool.mode(mode)), Some((1920, 1080, 120_000, false)));

    // Switched off: the head stays, disabled. Back on: all it shows is told again.
    configure(&mut harness, serde_json::json!({ "output": "DP-2", "enabled": false }));
    tool.sync(&mut harness);
    assert_eq!(tool.take_events("DP-2"), ["enabled"]);
    assert_eq!(tool.head("DP-2").1.enabled, Some(false));
    configure(&mut harness, serde_json::json!({ "output": "DP-2", "enabled": true }));
    tool.sync(&mut harness);
    assert_eq!(tool.take_events("DP-2"), ["enabled", "current_mode", "position", "transform", "scale", "adaptive_sync"]);

    // Unplugged: the head is finished. Plugged in: a new head.
    let before = tool.seen.done.len();
    harness.state.remove_headless_output("DP-2").unwrap();
    tool.sync(&mut harness);
    assert!(tool.seen.heads.iter().any(|(_, head)| head.name == "DP-2" && head.finished));
    harness.state.add_headless_output(&HeadlessOutputSpec::parse("HDMI-A-1=1024x768@75").unwrap()).unwrap();
    tool.sync(&mut harness);
    let (_, new) = tool.head("HDMI-A-1");
    assert_eq!(new.modes.iter().map(|mode| tool.mode(mode)).collect::<Vec<_>>(), [(1024, 768, 75_000, true)]);
    assert_eq!(tool.seen.done.len(), before + 2);
    assert_eq!(tool.serial(), harness.state.output_management.serial());

    // `stop`: `finished`, and nothing after it.
    tool.manager.as_ref().unwrap().stop();
    tool.sync(&mut harness);
    assert!(tool.seen.finished);
    let told = tool.seen.done.len();
    configure(&mut harness, serde_json::json!({ "output": "DP-1", "scale": 1.0 }));
    tool.sync(&mut harness);
    assert_eq!(tool.seen.done.len(), told);
}

#[test]
fn a_configuration_arranges_the_outputs_as_one() {
    let _watchdog = Watchdog::new("the output-management apply test");
    let Some(mut harness) = compositor(&TWO) else {
        return;
    };
    let mut tool = Tool::bound(&mut harness, 4);
    let before = (output(&harness, "DP-1"), output(&harness, "DP-2"));

    // The plan: DP-2 on the left, DP-1 right of it at 120 Hz, scaled and turned.
    let plan = |tool: &Tool| {
        let configuration = tool.configuration();
        let first = tool.enable(&configuration, "DP-1");
        first.set_mode(&tool.mode_of("DP-1", 1920, 1080, 120_000));
        first.set_position(1280, 0);
        first.set_scale(1.5);
        first.set_transform(ClientTransform::_90);
        tool.enable(&configuration, "DP-2").set_position(0, 0);
        configuration
    };

    // `test` checks and changes nothing.
    let tested = plan(&tool);
    tested.test();
    assert_eq!(tool.result(&mut harness, &tested), "succeeded");
    assert_eq!((output(&harness, "DP-1"), output(&harness, "DP-2")), before);
    assert_eq!(tool.seen.done.len(), 1);

    // `apply` does it, and the manager hears of what changed.
    let applied = plan(&tool);
    applied.apply();
    assert_eq!(tool.result(&mut harness, &applied), "succeeded");
    assert_eq!(output(&harness, "DP-1"), Some(((1920, 1080), 1.5, Transform::_90, (1280, 0))));
    assert_eq!(output(&harness, "DP-2"), Some(((1280, 720), 1.0, Transform::Normal, (0, 0))));
    let mode = harness.state.space.outputs().find(|output| output.name() == "DP-1").unwrap().current_mode().unwrap();
    assert_eq!(mode.refresh, 120_000);
    assert_eq!(tool.seen.done.len(), 2);
    let (_, first) = tool.head("DP-1");
    assert_eq!((first.scale, first.position), (Some(1.5), Some((1280, 0))));
    // An override like `configure-output`'s: the file is not touched, and a reload undoes it.
    assert!(harness.state.backend.output_overrides.contains("DP-1"));

    // The configuration is spent, and one made before the change is out of date.
    let stale = tool.manager.as_ref().unwrap().create_configuration(tool.serial() - 1, &tool.qh, ());
    stale.disable_head(&tool.head("DP-2").0);
    stale.apply();
    assert_eq!(tool.result(&mut harness, &stale), "cancelled");
    assert!(output(&harness, "DP-2").is_some());

    // One output takes over from the other in a single configuration; a head left out stays.
    let swap = tool.configuration();
    swap.disable_head(&tool.head("DP-1").0);
    swap.apply();
    assert_eq!(tool.result(&mut harness, &swap), "succeeded");
    assert_eq!(output(&harness, "DP-1"), None);
    assert!(output(&harness, "DP-2").is_some());
    let back = tool.configuration();
    tool.enable(&back, "DP-1");
    back.disable_head(&tool.head("DP-2").0);
    back.apply();
    assert_eq!(tool.result(&mut harness, &back), "succeeded");
    assert!(output(&harness, "DP-1").is_some(), "on again, as it was configured");
    assert_eq!(output(&harness, "DP-2"), None);
}

#[test]
fn what_cannot_be_done_fails_and_changes_nothing() {
    let _watchdog = Watchdog::new("the output-management refusal test");
    let Some(mut harness) = compositor(&TWO) else {
        return;
    };
    let mut tool = Tool::bound(&mut harness, 4);
    let before = (output(&harness, "DP-1"), output(&harness, "DP-2"));
    let refused = |tool: &mut Tool, harness: &mut Harness, what: &str, plan: &dyn Fn(&Tool, &ClientConfiguration)| {
        let configuration = tool.configuration();
        plan(tool, &configuration);
        configuration.apply();
        assert_eq!(tool.result(harness, &configuration), "failed", "{what}");
        assert_eq!((output(harness, "DP-1"), output(harness, "DP-2")), before, "{what}");
        assert!(!harness.state.backend.output_overrides.contains("DP-1"), "{what}");
        assert!(!harness.state.backend.output_overrides.contains("DP-2"), "{what}");
    };
    refused(&mut tool, &mut harness, "every monitor off", &|tool, configuration| {
        configuration.disable_head(&tool.head("DP-1").0);
        configuration.disable_head(&tool.head("DP-2").0);
    });
    refused(&mut tool, &mut harness, "a scale of 20", &|tool, configuration| {
        tool.enable(configuration, "DP-1").set_scale(20.0);
    });
    refused(&mut tool, &mut harness, "a mode of the client's own", &|tool, configuration| {
        tool.enable(configuration, "DP-1").set_custom_mode(1600, 900, 60_000);
    });
    // The second head's mistake undoes nothing of the first: nothing was done yet.
    refused(&mut tool, &mut harness, "one good head and one bad", &|tool, configuration| {
        tool.enable(configuration, "DP-1").set_scale(2.0);
        tool.enable(configuration, "DP-2").set_custom_mode(640, 480, 0);
    });

    // A custom mode that is one of the monitor's own is that mode; a refresh of 0 leaves it open.
    let custom = tool.configuration();
    tool.enable(&custom, "DP-1").set_custom_mode(1920, 1080, 119_880);
    custom.apply();
    assert_eq!(tool.result(&mut harness, &custom), "succeeded");
    let mode = harness.state.space.outputs().find(|output| output.name() == "DP-1").unwrap().current_mode().unwrap();
    assert_eq!((mode.size.w, mode.refresh), (1920, 120_000));
    let custom = tool.configuration();
    tool.enable(&custom, "DP-1").set_custom_mode(1280, 720, 0);
    custom.apply();
    assert_eq!(tool.result(&mut harness, &custom), "succeeded");
    assert_eq!(output(&harness, "DP-1").map(|(size, ..)| size), Some((1280, 720)));
}

#[test]
fn misuse_of_a_configuration_is_a_protocol_error() {
    let _watchdog = Watchdog::new("the output-management misuse test");
    let Some(mut harness) = compositor(&TWO) else {
        return;
    };
    let code = |result: Result<(), ProtocolError>| {
        let err = result.expect_err("a protocol error");
        (err.object_interface, err.code)
    };
    let configuration = "zwlr_output_configuration_v1".to_owned();
    let configuration_head = "zwlr_output_configuration_head_v1".to_owned();

    // A head named twice.
    let mut tool = Tool::bound(&mut harness, 4);
    let twice = tool.configuration();
    tool.enable(&twice, "DP-1");
    twice.disable_head(&tool.head("DP-1").0);
    assert_eq!(code(tool.roundtrip(&mut harness)), (configuration.clone(), 1));

    // Anything after `apply`.
    let mut tool = Tool::bound(&mut harness, 4);
    let used = tool.configuration();
    tool.enable(&used, "DP-1");
    used.test();
    tool.enable(&used, "DP-2");
    assert_eq!(code(tool.roundtrip(&mut harness)), (configuration, 3));

    // A property set twice.
    let mut tool = Tool::bound(&mut harness, 4);
    let head = tool.enable(&tool.configuration(), "DP-1");
    head.set_scale(1.0);
    head.set_scale(2.0);
    assert_eq!(code(tool.roundtrip(&mut harness)), (configuration_head.clone(), 1));

    // Another head's mode.
    let mut tool = Tool::bound(&mut harness, 4);
    let head = tool.enable(&tool.configuration(), "DP-2");
    head.set_mode(&tool.mode_of("DP-1", 1920, 1080, 120_000));
    assert_eq!(code(tool.roundtrip(&mut harness)), (configuration_head.clone(), 2));

    // No size, no scale.
    let mut tool = Tool::bound(&mut harness, 4);
    tool.enable(&tool.configuration(), "DP-1").set_custom_mode(0, 1080, 60_000);
    assert_eq!(code(tool.roundtrip(&mut harness)), (configuration_head.clone(), 3));
    let mut tool = Tool::bound(&mut harness, 4);
    tool.enable(&tool.configuration(), "DP-1").set_scale(0.0);
    assert_eq!(code(tool.roundtrip(&mut harness)), (configuration_head, 5));
}

#[test]
fn a_plan_becomes_the_overrides_that_do_it() {
    let head = |name: &str, current: Option<HeadCurrent>| HeadState {
        name: name.to_owned(),
        description: String::new(),
        make: String::new(),
        model: String::new(),
        serial: String::new(),
        physical_size: (0, 0),
        modes: vec![
            HeadMode { width: 2560, height: 1440, refresh: 143_856, preferred: true },
            HeadMode { width: 2560, height: 1440, refresh: 59_951, preferred: false },
            HeadMode { width: 1920, height: 1080, refresh: 60_000, preferred: false },
        ],
        current,
    };
    let on = |adaptive_sync| HeadCurrent {
        mode: Some(0),
        position: (0, 0),
        transform: Transform::Normal,
        scale: 1.0,
        adaptive_sync,
    };
    let heads = [head("DP-1", Some(on(true))), head("DP-2", None)];
    let one = |name: &str, wanted: Option<HeadPlan>| {
        planned_actions(&[(name.to_owned(), wanted)], &heads).map(|mut actions| actions.remove(0))
    };

    // Disabled, and enabled with nothing said: only that.
    assert_eq!(one("DP-1", None).unwrap(), ConfigureOutput { output: "DP-1".into(), enabled: Some(false), ..Default::default() });
    assert_eq!(one("DP-2", Some(HeadPlan::default())).unwrap(), ConfigureOutput { output: "DP-2".into(), enabled: Some(true), ..Default::default() });
    assert!(one("DP-3", None).is_err(), "no such head");

    let all = HeadPlan {
        mode: Some(PlannedMode::Listed(2560, 1440, 143_856)),
        position: Some((-1920, 300)),
        transform: Some(Transform::Flipped270),
        scale: Some(1.19921875),
        adaptive_sync: Some(false),
    };
    let action = one("DP-1", Some(all)).unwrap();
    assert_eq!(action.mode.as_deref(), Some("2560x1440@143.856"));
    assert_eq!(action.position, Some([-1920, 300]));
    assert_eq!(action.transform.as_deref(), Some("flipped-270"));
    assert_eq!(action.scale, Some(1.2), "the fixed-point 1.2 is 1.2");
    assert_eq!(action.vrr.as_deref(), Some("off"));

    // Adaptive sync as it is already is no change: "auto" must not become "on".
    let echo = |asked| one("DP-1", Some(HeadPlan { adaptive_sync: Some(asked), ..HeadPlan::default() })).unwrap().vrr;
    assert_eq!(echo(true), None);
    assert_eq!(echo(false).as_deref(), Some("off"));
    // A head that is off has no state to echo: what is asked is set.
    let asked = one("DP-2", Some(HeadPlan { adaptive_sync: Some(true), ..HeadPlan::default() })).unwrap();
    assert_eq!(asked.vrr.as_deref(), Some("on"));

    // Custom modes: one of the monitor's own within half a hertz, or its size alone.
    let custom = |width, height, refresh| {
        let plan = HeadPlan { mode: Some(PlannedMode::Custom(width, height, refresh)), ..HeadPlan::default() };
        one("DP-1", Some(plan)).map(|action| action.mode.unwrap())
    };
    assert_eq!(custom(2560, 1440, 144_000).as_deref(), Ok("2560x1440@143.856"));
    assert_eq!(custom(2560, 1440, 60_000).as_deref(), Ok("2560x1440@59.951"));
    assert_eq!(custom(2560, 1440, 0).as_deref(), Ok("2560x1440"));
    assert!(custom(2560, 1440, 75_000).is_err());
    assert!(custom(1600, 900, 0).is_err());
}

#[test]
fn scales_snap_to_what_clients_are_told_and_transforms_keep_their_names() {
    for (sent, used) in [(1.0, 1.0), (1.19921875, 1.2), (1.25, 1.25), (1.328125, 1.325), (1.5, 1.5), (1.75, 1.75), (2.0, 2.0)] {
        assert!((snapped_scale(sent) - used).abs() < 1e-9, "{sent} becomes {}", snapped_scale(sent));
    }
    let transforms = [
        Transform::Normal,
        Transform::_90,
        Transform::_180,
        Transform::_270,
        Transform::Flipped,
        Transform::Flipped90,
        Transform::Flipped180,
        Transform::Flipped270,
    ];
    for transform in transforms {
        assert_eq!(parse_transform(transform_name(transform)), Some(transform));
    }
    assert_eq!(mode_text(3840, 2160, 60_000), "3840x2160@60.000");
    assert_eq!(mode_text(1920, 1080, 59_940), "1920x1080@59.940");
    assert_eq!(mode_text(2560, 1440, 143_856), "2560x1440@143.856");
}
