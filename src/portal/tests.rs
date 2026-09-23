//! `skarn_portal_v1` as the portal sees it, in one process.
//!
//! [`TestState`] is a compositor with nothing but what the manager reads: outputs carrying their
//! identities, the sizes of listed windows, a session environment, and the real [`PortalState`]
//! (its supervisor stays `Idle`: no process is started). Clients are wayland-client connections
//! over socket pairs, inserted with the [`ClientState`] (and so the role) a real client would
//! have; both ends run on the test thread and take turns until the answer to a
//! `wl_display.sync` arrives, as in the capture harness (`src/capture/tests.rs`).
//!
//! What is covered: who sees the manager (per role, with and without the development switch),
//! what a bind gets and in which order, the identities of outputs that appear later, export
//! batches, `ready` and the startup gate, every request of a feature Skarn does not have yet
//! with its checks and errors, the workspace source, dialog clients and the sockets they come
//! from, window sizes, and what becomes of a string that is too long.

use std::{
    collections::HashMap,
    fmt::Debug,
    os::{
        fd::{AsFd, OwnedFd},
        unix::net::{UnixDatagram, UnixStream},
    },
};

use skarn_protocols::portal::v1::client::{
    skarn_portal_dialog_v1::{self, SkarnPortalDialogV1},
    skarn_portal_manager_v1::{self, DialogFlags, SkarnPortalManagerV1},
    skarn_screencast_picker_v1::{self, PersistMode, SkarnScreencastPickerV1, SourceType},
    skarn_shortcut_v1::{self, SkarnShortcutV1},
    skarn_shortcuts_dialog_v1::{self, Mode, RowFlags, SkarnShortcutsDialogV1},
};
use smithay::{
    output::{Output, PhysicalProperties, Subpixel},
    reexports::{
        wayland_protocols::ext::image_capture_source::v1::server::ext_image_capture_source_v1::ExtImageCaptureSourceV1 as ServerSource,
        wayland_server::{backend::ClientData, Client, Display},
    },
    utils::{Logical, Size},
    wayland::security_context::SecurityContext,
};
use wayland_client::{
    backend::protocol::ProtocolError,
    protocol::{wl_callback::WlCallback, wl_registry::WlRegistry},
    Connection, DispatchError, EventQueue, Proxy, QueueHandle, WEnum,
};
use wayland_protocols::ext::image_capture_source::v1::client::ext_image_capture_source_v1::ExtImageCaptureSourceV1;

use super::{
    protocol::{self, PortalHandler, MAX_ROWS, MAX_STRING},
    PortalState,
};
use crate::{
    backend::scanner::OutputIdentity,
    capture::CaptureSource,
    client::{test_client, ClientRole, ClientState, DialogId, ForeignClientData},
    config::GeneralConfig,
    state::Skarn,
};

const MANAGER: &str = "skarn_portal_manager_v1";
/// A window the compositor lists: identifier, client area width and height.
const WINDOW: (&str, i32, i32) = ("f3a9c0de5b7a4e1f8d2c6b9a0e4f7d13", 1280, 800);

/*
 * The compositor
 */

/// A compositor with outputs, windows and an environment, and the portal state under test.
struct TestState {
    portal: PortalState,
    outputs: Vec<Output>,
    /// The listed windows' client area sizes, by identifier.
    windows: HashMap<String, Size<i32, Logical>>,
    /// The session environment as a bind rebuilds it.
    env: Vec<(&'static str, String)>,
    /// How often the environment was rebuilt.
    refreshes: usize,
    /// The startup commands the gate let through.
    started: Vec<String>,
}

impl PortalHandler for TestState {
    fn portal_state(&mut self) -> &mut PortalState {
        &mut self.portal
    }

    fn portal_outputs(&self) -> Vec<Output> {
        self.outputs.clone()
    }

    fn portal_refresh_env(&mut self) {
        self.refreshes += 1;
        let env = self.env.iter().map(|(name, value)| (*name, value.as_str()));
        self.portal.supervisor.update_env(env);
    }

    /// What `Skarn::release_startup_gate` does, without spawning.
    fn portal_ready(&mut self) {
        let commands = self.portal.gate.open();
        self.started.extend(commands);
    }

    fn portal_toplevel_size(&self, identifier: &str) -> Option<Size<i32, Logical>> {
        self.windows.get(identifier).copied()
    }
}
crate::delegate_portal!(TestState);
crate::delegate_capture_sources!(TestState);

/// The display serving [`TestState`].
struct Harness {
    display: Display<TestState>,
    state: TestState,
    /// Where [`PortalState::new`] put the global it creates for Skarn. No client connects to it:
    /// the global under test is created for [`TestState`] on `display`.
    _skarn: Display<Skarn>,
}

impl Harness {
    /// A compositor whose manager global has the development switch `allow_unprivileged`.
    fn new(allow_unprivileged: bool) -> Self {
        let display = Display::<TestState>::new().unwrap();
        let skarn = Display::<Skarn>::new().unwrap();
        let portal = PortalState::new(&skarn.handle(), &GeneralConfig::default());
        protocol::create_global::<TestState>(&display.handle(), allow_unprivileged);
        let state = TestState {
            portal,
            outputs: Vec::new(),
            windows: HashMap::from([(WINDOW.0.to_string(), Size::from((WINDOW.1, WINDOW.2)))]),
            env: vec![
                ("WAYLAND_DISPLAY", "wayland-1".into()),
                ("XDG_CURRENT_DESKTOP", "skarn".into()),
            ],
            refreshes: 0,
            started: Vec::new(),
        };
        Harness {
            display,
            state,
            _skarn: skarn,
        }
    }

    /// An output named `name` with `identity` in its user data, as `connector_connected` stores
    /// it; `None` stores none.
    fn output(&mut self, name: &str, identity: Option<[&str; 3]>) -> Output {
        let physical = PhysicalProperties {
            size: (600, 340).into(),
            subpixel: Subpixel::Unknown,
            make: "Skarn".into(),
            model: "Test".into(),
        };
        let output = Output::new(name.into(), physical);
        if let Some([make, model, serial]) = identity {
            output.user_data().insert_if_missing(|| OutputIdentity {
                make: make.into(),
                model: model.into(),
                serial: serial.into(),
            });
        }
        self.state.outputs.push(output.clone());
        output
    }

    /// A client with `data` (its role), and its end of the connection.
    fn connect(&mut self, data: impl ClientData + 'static) -> (Client, Peer) {
        let (client, stream) = test_client(&self.display, data);
        (client, Peer::new(stream))
    }

    /// The portal's connection.
    fn portal(&mut self) -> Peer {
        self.connect(ClientState::with_role(ClientRole::Portal)).1
    }

    /// Handles what the clients sent and sends the answers.
    fn dispatch(&mut self) {
        self.display.dispatch_clients(&mut self.state).unwrap();
        self.display.flush_clients().unwrap();
    }
}

fn sandboxed(creator: &Client) -> ClientState {
    ClientState::with_role(ClientRole::Sandboxed(SecurityContext {
        sandbox_engine: Some("org.flatpak".into()),
        app_id: Some("org.example.App".into()),
        instance_id: None,
        creator_client_id: creator.id(),
    }))
}

/*
 * The client
 */

/// What a client received: the globals it was told about and every event of the portal
/// protocol, as `label.event(arguments)`.
#[derive(Default)]
struct Seen {
    globals: Vec<(u32, String, u32)>,
    syncs: usize,
    events: Vec<String>,
}

impl Seen {
    fn log(&mut self, label: &str, event: String) {
        self.events.push(format!("{label}.{event}"));
    }
}

/// An enum argument as its name, `unknown N` for a value the client does not know.
fn value<T: Debug>(value: WEnum<T>) -> String {
    match value {
        WEnum::Value(value) => format!("{value:?}"),
        WEnum::Unknown(raw) => format!("unknown {raw}"),
    }
}

impl wayland_client::Dispatch<WlRegistry, ()> for Seen {
    fn event(
        seen: &mut Self,
        _registry: &WlRegistry,
        event: wayland_client::protocol::wl_registry::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let wayland_client::protocol::wl_registry::Event::Global {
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

impl wayland_client::Dispatch<SkarnPortalManagerV1, String> for Seen {
    fn event(
        seen: &mut Self,
        _manager: &SkarnPortalManagerV1,
        event: skarn_portal_manager_v1::Event,
        label: &String,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        use skarn_portal_manager_v1::Event;
        let event = match event {
            Event::Capabilities { flags } => {
                let bits = match flags {
                    WEnum::Value(flags) => flags.bits(),
                    WEnum::Unknown(bits) => bits,
                };
                format!("capabilities({bits:#x})")
            }
            Event::OutputIdentity {
                name,
                make,
                model,
                serial,
            } => format!("output_identity({name:?}, {make:?}, {model:?}, {serial:?})"),
            Event::ExportEnvironment { name, value } => format!("export_environment({name:?}, {value:?})"),
            Event::ExportEnvironmentDone => "export_environment_done".into(),
            Event::ToplevelInfo {
                identifier,
                width,
                height,
            } => format!("toplevel_info({identifier:?}, {width}, {height})"),
            event => panic!("unexpected manager event {event:?}"),
        };
        seen.log(label, event);
    }
}

impl wayland_client::Dispatch<SkarnScreencastPickerV1, String> for Seen {
    fn event(
        seen: &mut Self,
        _picker: &SkarnScreencastPickerV1,
        event: skarn_screencast_picker_v1::Event,
        label: &String,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        use skarn_screencast_picker_v1::Event;
        let event = match event {
            Event::Cancelled { reason } => format!("cancelled({})", value(reason)),
            event => format!("{event:?}"),
        };
        seen.log(label, event);
    }
}

impl wayland_client::Dispatch<SkarnShortcutV1, String> for Seen {
    fn event(
        seen: &mut Self,
        _grab: &SkarnShortcutV1,
        event: skarn_shortcut_v1::Event,
        label: &String,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        use skarn_shortcut_v1::Event;
        let event = match event {
            Event::Rejected { reason } => format!("rejected({})", value(reason)),
            event => format!("{event:?}"),
        };
        seen.log(label, event);
    }
}

impl wayland_client::Dispatch<SkarnShortcutsDialogV1, String> for Seen {
    fn event(
        seen: &mut Self,
        _dialog: &SkarnShortcutsDialogV1,
        event: skarn_shortcuts_dialog_v1::Event,
        label: &String,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        use skarn_shortcuts_dialog_v1::Event;
        let event = match event {
            Event::Cancelled { reason } => format!("cancelled({})", value(reason)),
            event => format!("{event:?}"),
        };
        seen.log(label, event);
    }
}

impl wayland_client::Dispatch<SkarnPortalDialogV1, String> for Seen {
    fn event(
        seen: &mut Self,
        _dialog: &SkarnPortalDialogV1,
        event: skarn_portal_dialog_v1::Event,
        label: &String,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        use skarn_portal_dialog_v1::Event;
        let event = match event {
            Event::Parent { found, app_id } => format!("parent({found}, {app_id:?})"),
            event => format!("{event:?}"),
        };
        seen.log(label, event);
    }
}

wayland_client::delegate_noop!(Seen: ExtImageCaptureSourceV1);

/// One client connection.
struct Peer {
    conn: Connection,
    queue: EventQueue<Seen>,
    qh: QueueHandle<Seen>,
    registry: WlRegistry,
    seen: Seen,
}

impl Peer {
    fn new(stream: UnixStream) -> Self {
        let conn = Connection::from_socket(stream).expect("client connection");
        let queue = conn.new_event_queue();
        let qh = queue.handle();
        let registry = conn.display().get_registry(&qh, ());
        Peer {
            conn,
            queue,
            qh,
            registry,
            seen: Seen::default(),
        }
    }

    /// Sends what is queued and returns once everything the compositor answered has been
    /// dispatched. When the compositor ended the connection instead, the protocol error it
    /// posted, or `None` when it just closed it.
    fn roundtrip(&mut self, harness: &mut Harness) -> Result<(), Option<ProtocolError>> {
        let syncs = self.seen.syncs;
        let _callback = self.conn.display().sync(&self.qh, ());
        for _ in 0..16 {
            let _ = self.conn.flush();
            harness.dispatch();
            match self.queue.blocking_dispatch(&mut self.seen) {
                Ok(_) => {}
                Err(DispatchError::Backend(_)) => return Err(self.conn.protocol_error()),
                Err(err) => panic!("client dispatch: {err}"),
            }
            if self.seen.syncs > syncs {
                return Ok(());
            }
        }
        panic!("the compositor never answered wl_display.sync");
    }

    /// A roundtrip that must not end the connection.
    fn sync(&mut self, harness: &mut Harness) {
        if let Err(err) = self.roundtrip(harness) {
            panic!("the connection ended: {err:?}");
        }
    }

    /// Reads what the compositor sent without sending anything (it sent it on its own).
    fn receive(&mut self) {
        let _ = self.conn.flush();
        if let Some(guard) = self.queue.prepare_read() {
            // Nothing to read is fine.
            let _ = guard.read();
        }
        self.queue.dispatch_pending(&mut self.seen).unwrap();
    }

    /// Whether the registry announced the manager.
    fn sees_manager(&mut self, harness: &mut Harness) -> bool {
        self.sync(harness);
        self.seen.globals.iter().any(|(_, interface, _)| interface == MANAGER)
    }

    /// Binds the manager (the global `name`) as `label`.
    fn bind_as(&mut self, name: u32, label: &str) -> SkarnPortalManagerV1 {
        self.registry
            .bind::<SkarnPortalManagerV1, String, Seen>(name, 1, &self.qh, label.into())
    }

    /// Binds the manager as `label` and takes what the bind sent.
    fn bind_manager(&mut self, harness: &mut Harness, label: &str) -> (SkarnPortalManagerV1, Vec<String>) {
        if self.seen.globals.is_empty() {
            self.sync(harness);
        }
        let (name, _, _) = *self
            .seen
            .globals
            .iter()
            .find(|(_, interface, _)| interface == MANAGER)
            .expect("the manager is listed");
        let manager = self.bind_as(name, label);
        self.sync(harness);
        (manager, self.take())
    }

    /// Every event received since the last call.
    fn take(&mut self) -> Vec<String> {
        std::mem::take(&mut self.seen.events)
    }
}

/// Asserts that `result` is the protocol error `code` of `interface`.
fn assert_error(result: Result<(), Option<ProtocolError>>, interface: &str, code: u32) {
    let err = result
        .expect_err("a protocol error")
        .expect("a protocol error, not just a closed connection");
    assert_eq!(
        (err.object_interface.as_str(), err.code),
        (interface, code),
        "{}",
        err.message
    );
}

/// The export batch of `pairs`, as a manager labelled `label` receives it.
fn batch(label: &str, pairs: &[(&str, &str)]) -> Vec<String> {
    pairs
        .iter()
        .map(|(name, value)| format!("{label}.export_environment({name:?}, {value:?})"))
        .chain([format!("{label}.export_environment_done")])
        .collect()
}

/*
 * Who sees the manager
 */

#[test]
fn only_the_portal_sees_the_manager_and_regular_clients_with_the_switch() {
    for allow_unprivileged in [false, true] {
        let mut harness = Harness::new(allow_unprivileged);
        let (regular, mut regular_peer) = harness.connect(ClientState::default());
        let mut portal = harness.portal();
        let mut sandboxed_peer = harness.connect(sandboxed(&regular)).1;
        let mut dialog = harness
            .connect(ClientState::with_role(ClientRole::PortalDialog { dialog: 1 }))
            .1;
        let mut xwayland = harness.connect(ForeignClientData).1;

        assert!(portal.sees_manager(&mut harness));
        assert_eq!(regular_peer.sees_manager(&mut harness), allow_unprivileged);
        assert!(!sandboxed_peer.sees_manager(&mut harness), "never sandboxed clients");
        assert!(!dialog.sees_manager(&mut harness), "never dialog clients");
        assert!(!xwayland.sees_manager(&mut harness), "never XWayland");

        // With the switch a regular client gets everything the portal gets (and Skarn logs an
        // error).
        if allow_unprivileged {
            let (_manager, bind) = regular_peer.bind_manager(&mut harness, "m");
            assert_eq!(bind.first().map(String::as_str), Some("m.capabilities(0x2)"));
        }

        // A client that does not see the manager cannot bind it by its name either (global
        // names are the same for everyone).
        let (name, _, _) = *portal
            .seen
            .globals
            .iter()
            .find(|(_, interface, _)| interface == MANAGER)
            .unwrap();
        let _manager = dialog.bind_as(name, "m");
        // `wl_display.error.invalid_object`, which ends the client. libwayland-client (the
        // workspace build links it through winit) reports it as EINVAL, not as a protocol error.
        assert!(dialog.roundtrip(&mut harness).is_err(), "the bind is refused");
        let bound = harness.state.portal.supervisor.managers().len();
        assert_eq!(
            bound,
            usize::from(allow_unprivileged),
            "only the regular client's bind counts"
        );
    }
}

/*
 * A bind
 */

#[test]
fn a_bind_gets_capabilities_then_identities_then_the_environment() {
    let mut harness = Harness::new(false);
    harness.output("DP-1", Some(["DEL", "DELL U2723QE", "7XK2F83"]));
    harness.output("HDMI-A-1", None);
    // A change that happened before the portal bound: it comes with the whole map.
    harness.state.portal.supervisor.set_env("DISPLAY", ":1");

    let mut portal = harness.portal();
    let (_manager, bind) = portal.bind_manager(&mut harness, "m");
    let mut expected = vec![
        "m.capabilities(0x2)".to_string(),
        r#"m.output_identity("DP-1", "DEL", "DELL U2723QE", "7XK2F83")"#.into(),
        r#"m.output_identity("HDMI-A-1", "", "", "")"#.into(),
    ];
    expected.extend(batch(
        "m",
        &[
            ("DISPLAY", ":1"),
            ("WAYLAND_DISPLAY", "wayland-1"),
            ("XDG_CURRENT_DESKTOP", "skarn"),
        ],
    ));
    assert_eq!(bind, expected);
    assert_eq!(harness.state.refreshes, 1, "the environment was rebuilt for the bind");
    assert_eq!(
        harness.state.portal.capabilities(),
        skarn_protocols::portal::v1::server::skarn_portal_manager_v1::Capability::WorkspaceSource,
        "workspace sources capture; nothing else is implemented yet"
    );
}

#[test]
fn outputs_that_appear_later_are_announced_to_every_manager() {
    let mut harness = Harness::new(false);
    harness.output("DP-1", None);
    let mut portal = harness.portal();
    let (first, _) = portal.bind_manager(&mut harness, "m1");
    let (_second, _) = portal.bind_manager(&mut harness, "m2");
    assert_eq!(harness.state.portal.supervisor.managers().len(), 2);

    // A hotplug: `on_output_added` calls `output_added` once the output is up.
    let output = harness.output("DP-2", Some(["GSM", "LG ULTRAGEAR", "112NTAB1C234"]));
    harness.state.portal.output_added(&output);
    harness.display.flush_clients().unwrap();
    portal.receive();
    let identity = r#"output_identity("DP-2", "GSM", "LG ULTRAGEAR", "112NTAB1C234")"#;
    assert_eq!(portal.take(), [format!("m1.{identity}"), format!("m2.{identity}")]);

    // A destroyed manager is forgotten.
    first.destroy();
    portal.sync(&mut harness);
    assert_eq!(harness.state.portal.supervisor.managers().len(), 1);
    let output = harness.output("HDMI-A-1", None);
    harness.state.portal.output_added(&output);
    harness.display.flush_clients().unwrap();
    portal.receive();
    assert_eq!(portal.take(), [r#"m2.output_identity("HDMI-A-1", "", "", "")"#]);
}

#[test]
fn environment_changes_reach_every_manager_as_batches() {
    let mut harness = Harness::new(false);
    let mut portal = harness.portal();
    let (first, _) = portal.bind_manager(&mut harness, "m1");

    // XWayland came up; the same value again is no change; XWayland is gone for good.
    let supervisor = &mut harness.state.portal.supervisor;
    supervisor.set_env("DISPLAY", ":0");
    supervisor.set_env("DISPLAY", ":0");
    supervisor.set_env("DISPLAY", "");
    harness.display.flush_clients().unwrap();
    portal.receive();
    let mut expected = batch("m1", &[("DISPLAY", ":0")]);
    expected.extend(batch("m1", &[("DISPLAY", "")]));
    assert_eq!(portal.take(), expected);

    // A second bind rebuilds the map: the first manager gets what that changed, the new one the
    // whole map.
    harness.state.env.push(("XCURSOR_SIZE", "32".into()));
    let (second, bind) = portal.bind_manager(&mut harness, "m2");
    let mut expected = vec!["m2.capabilities(0x2)".to_string()];
    expected.extend(batch("m1", &[("XCURSOR_SIZE", "32")]));
    expected.extend(batch(
        "m2",
        &[
            ("DISPLAY", ""),
            ("WAYLAND_DISPLAY", "wayland-1"),
            ("XCURSOR_SIZE", "32"),
            ("XDG_CURRENT_DESKTOP", "skarn"),
        ],
    ));
    assert_eq!(bind, expected);

    // Without a manager, changes wait for the next bind.
    first.destroy();
    second.destroy();
    portal.sync(&mut harness);
    assert!(harness.state.portal.supervisor.managers().is_empty());
    harness.state.portal.supervisor.set_env("DISPLAY", ":1");
    harness.display.flush_clients().unwrap();
    portal.receive();
    assert!(portal.take().is_empty(), "nobody to send it to");
    let (_manager, bind) = portal.bind_manager(&mut harness, "m3");
    assert!(bind.contains(&r#"m3.export_environment("DISPLAY", ":1")"#.to_string()));
}

#[test]
fn ready_opens_the_startup_gate_and_a_second_one_is_an_error() {
    let mut harness = Harness::new(false);
    assert_eq!(harness.state.portal.gate.arm(vec!["waybar".into()]), None, "held back");
    let mut portal = harness.portal();
    let (manager, _) = portal.bind_manager(&mut harness, "m1");
    portal.sync(&mut harness);
    assert!(harness.state.started.is_empty(), "binding is not being ready");

    manager.ready();
    portal.sync(&mut harness);
    assert_eq!(harness.state.started, ["waybar"]);
    assert!(harness.state.portal.gate.is_open());

    // `ready` counts per manager: another bind may say it once more (the gate stays open).
    let (second, _) = portal.bind_manager(&mut harness, "m2");
    second.ready();
    portal.sync(&mut harness);
    assert_eq!(harness.state.started, ["waybar"], "once per compositor lifetime");

    manager.ready();
    assert_error(portal.roundtrip(&mut harness), MANAGER, 0);
}

/*
 * Requests of features Skarn does not have yet
 */

#[test]
fn a_picker_is_checked_and_cancelled_as_unavailable() {
    let mut harness = Harness::new(false);
    let mut portal = harness.portal();
    let (manager, _) = portal.bind_manager(&mut harness, "m");
    let picker = manager.create_screencast_picker(&portal.qh, "p".into());
    picker.set_app("org.mozilla.firefox".into(), String::new());
    picker.set_parent_window("x11:4600003".into());
    // An unknown bit next to known ones is ignored.
    picker.set_source_types(SourceType::Monitor | SourceType::Window | SourceType::from_bits_retain(0x10));
    picker.set_multiple(1);
    picker.set_cursor_visible(1);
    picker.set_persist(PersistMode::Persistent, 1);
    picker.preselect_output("DP-1".into());
    picker.preselect_toplevel(WINDOW.0.into());
    picker.preselect_workspace();
    picker.show();
    portal.sync(&mut harness);
    assert_eq!(portal.take(), ["p.cancelled(Unavailable)"]);

    picker.destroy();
    portal.sync(&mut harness);
    assert!(harness.state.portal.pickers.is_empty(), "forgotten with the object");

    // A picker's setters end with `show`.
    let picker = manager.create_screencast_picker(&portal.qh, "p".into());
    picker.show();
    picker.set_multiple(1);
    assert_error(portal.roundtrip(&mut harness), "skarn_screencast_picker_v1", 0);
    assert!(
        harness.state.portal.pickers.is_empty(),
        "the client's objects went with it"
    );

    // Source types without a known one.
    for types in [SourceType::empty(), SourceType::from_bits_retain(0x18)] {
        let mut portal = harness.portal();
        let (manager, _) = portal.bind_manager(&mut harness, "m");
        let picker = manager.create_screencast_picker(&portal.qh, "p".into());
        picker.set_source_types(types);
        assert_error(portal.roundtrip(&mut harness), "skarn_screencast_picker_v1", 1);
    }
}

#[test]
fn shortcut_grabs_are_rejected_as_unavailable() {
    let mut harness = Harness::new(false);
    let mut portal = harness.portal();
    let (manager, _) = portal.bind_manager(&mut harness, "m");
    let grab = manager.register_shortcut(
        "com.obsproject.Studio".into(),
        "toggle-recording".into(),
        "Ctrl+Alt+r".into(),
        &portal.qh,
        "g".into(),
    );
    portal.sync(&mut harness);
    assert_eq!(portal.take(), ["g.rejected(Unavailable)"]);
    grab.destroy();
    portal.sync(&mut harness);
}

#[test]
fn a_shortcuts_dialog_is_checked_and_cancelled_as_unavailable() {
    let mut harness = Harness::new(false);
    let mut portal = harness.portal();
    let (manager, _) = portal.bind_manager(&mut harness, "m");
    let qh = portal.qh.clone();
    let create = |mode| {
        manager.create_shortcuts_dialog(
            "com.obsproject.Studio".into(),
            String::new(),
            "x11:4600003".into(),
            mode,
            &qh,
            "d".into(),
        )
    };
    let dialog = create(Mode::Bind);
    dialog.add_shortcut(
        "toggle-recording".into(),
        "Toggle recording".into(),
        Some("CTRL+ALT+r".into()),
        None,
        RowFlags::New | RowFlags::from_bits_retain(0x4),
    );
    dialog.add_shortcut(
        "push-to-talk".into(),
        "Push to talk".into(),
        None,
        Some(String::new()),
        RowFlags::empty(),
    );
    dialog.show();
    portal.sync(&mut harness);
    assert_eq!(portal.take(), ["d.cancelled(Unavailable)"]);
    dialog.destroy();
    portal.sync(&mut harness);
    assert!(harness.state.portal.shortcuts_dialogs.is_empty());

    // A full dialog is fine; one row more is not.
    let dialog = create(Mode::Configure);
    for row in 0..MAX_ROWS {
        dialog.add_shortcut(format!("row-{row}"), "A row".into(), None, None, RowFlags::empty());
    }
    portal.sync(&mut harness);
    dialog.add_shortcut("one-too-many".into(), "A row".into(), None, None, RowFlags::empty());
    assert_error(portal.roundtrip(&mut harness), "skarn_shortcuts_dialog_v1", 2);

    // Two rows with one id; a row after `show`.
    for show in [false, true] {
        let mut portal = harness.portal();
        let (manager, _) = portal.bind_manager(&mut harness, "m");
        let dialog = manager.create_shortcuts_dialog(
            "org.example.App".into(),
            "Example".into(),
            String::new(),
            Mode::Bind,
            &portal.qh,
            "d".into(),
        );
        dialog.add_shortcut("same".into(), "First".into(), None, None, RowFlags::empty());
        if show {
            dialog.show();
            dialog.add_shortcut("other".into(), "Second".into(), None, None, RowFlags::empty());
            assert_error(portal.roundtrip(&mut harness), "skarn_shortcuts_dialog_v1", 0);
        } else {
            dialog.add_shortcut("same".into(), "Second".into(), None, None, RowFlags::empty());
            assert_error(portal.roundtrip(&mut harness), "skarn_shortcuts_dialog_v1", 1);
        }
    }
}

#[test]
fn the_workspace_source_is_a_capture_source_of_the_workspace() {
    let mut harness = Harness::new(false);
    let (client, mut portal) = harness.connect(ClientState::with_role(ClientRole::Portal));
    let (manager, _) = portal.bind_manager(&mut harness, "m");
    let source = manager.create_workspace_source(&portal.qh, ());
    portal.sync(&mut harness);
    let resource = client
        .object_from_protocol_id::<ServerSource>(&harness.display.handle(), source.id().protocol_id())
        .expect("the source exists");
    // What the capture protocol reads back; capturing it is the capture subsystem's business.
    assert_eq!(CaptureSource::from_resource(&resource), Some(CaptureSource::Workspace));
}

#[test]
fn query_toplevel_answers_the_window_size_or_zero() {
    let mut harness = Harness::new(false);
    let mut portal = harness.portal();
    let (manager, _) = portal.bind_manager(&mut harness, "m");
    manager.query_toplevel(WINDOW.0.into());
    manager.query_toplevel("gone".into());
    portal.sync(&mut harness);
    assert_eq!(
        portal.take(),
        [
            format!("m.toplevel_info({:?}, 1280, 800)", WINDOW.0),
            r#"m.toplevel_info("gone", 0, 0)"#.to_string(),
        ]
    );
}

/*
 * Dialog clients
 */

#[test]
fn a_dialog_client_is_accepted_without_a_parent() {
    // With the development switch, so that a regular client would see the manager.
    let mut harness = Harness::new(true);
    let mut portal = harness.portal();
    let (manager, _) = portal.bind_manager(&mut harness, "m");
    let (skarn_end, chooser_end) = UnixStream::pair().unwrap();
    // An unknown flag next to `modal` is ignored.
    let flags = DialogFlags::Modal | DialogFlags::from_bits_retain(0x8);
    let _dialog = manager.create_dialog_client(skarn_end.as_fd(), "x11:4600003".into(), flags, &portal.qh, "c".into());
    drop(skarn_end);
    portal.sync(&mut harness);
    assert_eq!(portal.take(), [r#"c.parent(0, "")"#]);

    // The chooser's end is a connection of its own: a dialog client, which does not see the
    // manager although a regular client would.
    let mut chooser = Peer::new(chooser_end);
    assert!(!chooser.sees_manager(&mut harness));
    let handle = harness.display.handle().backend_handle();
    let mut clients = Vec::new();
    handle.with_all_clients(|client| clients.push(client));
    let dialogs: Vec<(DialogId, Option<String>)> = clients
        .into_iter()
        .filter_map(|client| handle.get_client_data(client).ok())
        .filter_map(|data| {
            let state = data.downcast_ref::<ClientState>()?;
            match state.role {
                ClientRole::PortalDialog { dialog } => Some((dialog, state.program.clone())),
                _ => None,
            }
        })
        .collect();
    assert_eq!(dialogs, [(1, None)], "the first dialog client, of no known program");
}

#[test]
fn a_dialog_client_needs_a_connected_unix_stream_socket() {
    let (pipe_read, _pipe_write) = rustix::pipe::pipe().unwrap();
    let (datagram, _datagram_peer) = UnixDatagram::pair().unwrap();
    let unconnected =
        rustix::net::socket(rustix::net::AddressFamily::UNIX, rustix::net::SocketType::STREAM, None).unwrap();
    let udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let not_sockets: [OwnedFd; 4] = [pipe_read, datagram.into(), unconnected, udp.into()];

    let mut harness = Harness::new(false);
    for fd in not_sockets {
        let mut portal = harness.portal();
        let (manager, _) = portal.bind_manager(&mut harness, "m");
        let _dialog =
            manager.create_dialog_client(fd.as_fd(), String::new(), DialogFlags::empty(), &portal.qh, "c".into());
        assert_error(portal.roundtrip(&mut harness), MANAGER, 1);
    }
}

/*
 * Strings
 */

#[test]
fn variables_too_long_for_one_event_are_not_exported() {
    assert!(protocol::exportable("XCURSOR_THEME", &"x".repeat(protocol::MAX_EXPORTED - 13)));
    assert!(!protocol::exportable("XCURSOR_THEME", &"x".repeat(protocol::MAX_EXPORTED - 12)));
    // An empty value (unset) always fits.
    assert!(protocol::exportable("DISPLAY", ""));
}

#[test]
fn strings_over_max_string_bytes_are_too_long() {
    let longest = "x".repeat(MAX_STRING);
    let too_long = "x".repeat(MAX_STRING + 1);
    assert_eq!(protocol::too_long(&[("app_id", &longest), ("trigger", "Ctrl+a")]), None);
    assert_eq!(
        protocol::too_long(&[("app_id", "org.example.App"), ("trigger", &too_long)]),
        Some(("trigger", MAX_STRING + 1))
    );

    // Through the wire: the longest string fits a request, and the event that echoes it.
    let mut harness = Harness::new(false);
    let mut portal = harness.portal();
    let (manager, _) = portal.bind_manager(&mut harness, "m");
    let long = "x".repeat(MAX_STRING);
    manager.query_toplevel(long.clone());
    portal.sync(&mut harness);
    assert_eq!(portal.take(), [format!("m.toplevel_info({long:?}, 0, 0)")]);

    // A 5000-byte string does not fit the 4096 bytes wayland-server reads a request into: the
    // request can never be read, and the connection ends before it is dispatched.
    manager.query_toplevel("x".repeat(5000));
    let ended = portal.roundtrip(&mut harness);
    assert!(portal.take().is_empty(), "never answered");
    assert!(matches!(ended, Err(None)), "closed without a protocol error: {ended:?}");
    assert!(
        harness.state.portal.supervisor.managers().is_empty(),
        "Skarn dropped the client"
    );
}
