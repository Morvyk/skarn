//! wlr-foreign-toplevel-management as taskbars see it.
//!
//! Most tests drive the protocol state on its own: [`TestState`] is a compositor with two outputs
//! and the real [`ForeignToplevelManagementState`], fed [`ToplevelView`]s the test makes up, and
//! records every [`FtmRequest`]. Clients are wayland-client connections over socket pairs, taking
//! turns with the compositor on the test thread until the answer to a `wl_display.sync` arrives
//! (as in `src/foreign/tests.rs`); every event a client receives is written down as a line.
//!
//! The last tests run on a whole Skarn ([`crate::input::seat_tests`]'s harness, skipped on a
//! machine without a render node): what the views say of visible, hidden and minimized windows,
//! the order of the handles against the ext list's, what the requests do, and a `wl_output`
//! bound late through the real hook.

use std::os::unix::net::UnixStream;

use smithay::{
    input::{SeatHandler, SeatState},
    output::{Mode, PhysicalProperties, Subpixel},
    reexports::wayland_server::{
        backend::ClientData,
        protocol::{wl_output::WlOutput as ServerOutput, wl_surface::WlSurface as ServerSurface},
        Display,
    },
    wayland::{
        compositor::{CompositorClientState, CompositorHandler, CompositorState},
        output::OutputHandler,
        security_context::SecurityContext,
    },
};
use wayland_client::{
    backend::protocol::ProtocolError,
    delegate_noop, event_created_child,
    protocol::{
        wl_callback::WlCallback,
        wl_compositor::WlCompositor,
        wl_output::WlOutput,
        wl_registry::{self, WlRegistry},
        wl_seat::WlSeat,
        wl_surface::WlSurface,
    },
    Connection, DispatchError, EventQueue, Proxy, QueueHandle,
};
use wayland_protocols::ext::foreign_toplevel_list::v1::client::{
    ext_foreign_toplevel_handle_v1::{self, ExtForeignToplevelHandleV1},
    ext_foreign_toplevel_list_v1::{self, ExtForeignToplevelListV1},
};
use wayland_protocols_wlr::foreign_toplevel::v1::client::{
    zwlr_foreign_toplevel_handle_v1::{self, ZwlrForeignToplevelHandleV1},
    zwlr_foreign_toplevel_manager_v1::{self, ZwlrForeignToplevelManagerV1},
};

use super::*;
use crate::client::{test_client, ClientRole, ClientState, ForeignClientData};

/*
 * The compositor
 */

/// A compositor with surfaces, a seat, outputs and wlr-foreign-toplevel-management.
struct TestState {
    compositor: CompositorState,
    seat_state: SeatState<TestState>,
    ftm: ForeignToplevelManagementState,
    /// The requests that reached the compositor, in order.
    requests: Vec<(ToplevelId, FtmRequest)>,
}

impl ForeignToplevelManagementHandler for TestState {
    fn ftm_state(&mut self) -> &mut ForeignToplevelManagementState {
        &mut self.ftm
    }

    fn ftm_request(&mut self, identifier: &ToplevelId, request: FtmRequest) {
        self.requests.push((identifier.clone(), request));
    }
}
crate::delegate_ftm!(TestState);

impl CompositorHandler for TestState {
    fn compositor_state(&mut self) -> &mut CompositorState {
        &mut self.compositor
    }

    fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
        &client
            .get_data::<ClientState>()
            .expect("a client with a ClientState")
            .compositor_state
    }

    fn commit(&mut self, _surface: &ServerSurface) {}
}
crate::dispatch::delegate_compositor!(TestState);

impl smithay::wayland::pointer_constraints::PointerConstraintsHandler for TestState {}

impl SeatHandler for TestState {
    type KeyboardFocus = ServerSurface;
    type PointerFocus = ServerSurface;
    type TouchFocus = ServerSurface;

    fn seat_state(&mut self) -> &mut SeatState<Self> {
        &mut self.seat_state
    }
}
crate::dispatch::delegate_seat!(TestState);

impl OutputHandler for TestState {
    fn output_bound(&mut self, output: Output, wl_output: ServerOutput) {
        self.ftm.output_bound(&output.name(), &wl_output);
    }
}
crate::dispatch::delegate_output!(TestState);

/// The display serving [`TestState`], and its outputs "A" and "B" (globals in that order).
struct Harness {
    display: Display<TestState>,
    state: TestState,
    outputs: Vec<Output>,
}

impl Harness {
    fn new() -> Self {
        let display = Display::<TestState>::new().unwrap();
        let dh = display.handle();
        let ftm =
            ForeignToplevelManagementState::new::<TestState>(&dh, |client| may_manage_windows(client_class(client)));
        let outputs = ["A", "B"]
            .into_iter()
            .map(|name| {
                let output = Output::new(
                    name.into(),
                    PhysicalProperties {
                        size: (600, 340).into(),
                        subpixel: Subpixel::Unknown,
                        make: "Skarn".into(),
                        model: "Test".into(),
                        serial_number: String::new(),
                    },
                );
                let mode = Mode {
                    size: (1920, 1080).into(),
                    refresh: 60_000,
                };
                output.change_current_state(Some(mode), None, None, None);
                output.create_global::<TestState>(&dh);
                output
            })
            .collect();
        let compositor = CompositorState::new::<TestState>(&dh);
        let mut seat_state = SeatState::new();
        seat_state.new_wl_seat(&dh, "seat0");
        let state = TestState {
            compositor,
            seat_state,
            ftm,
            requests: Vec::new(),
        };
        Harness {
            display,
            state,
            outputs,
        }
    }

    /// A client with `data` (its role).
    fn connect(&mut self, data: impl ClientData + 'static) -> Peer {
        let (client, stream) = test_client(&self.display, data);
        let mut peer = Peer::new(Some(client), stream);
        peer.sync(&mut || self.dispatch());
        peer
    }

    /// A regular client.
    fn app(&mut self) -> Peer {
        self.connect(ClientState::default())
    }

    /// Handles what the clients sent and sends the answers.
    fn dispatch(&mut self) {
        self.display.dispatch_clients(&mut self.state).unwrap();
        self.display.flush_clients().unwrap();
    }

    /// An update to `views`, as the main loop makes it.
    fn update(&mut self, views: &[ToplevelView]) {
        let outputs = &self.outputs;
        self.state.ftm.update::<TestState>(views, |name, client| {
            outputs
                .iter()
                .filter(|output| output.name() == name)
                .flat_map(|output| output.client_outputs(client).collect::<Vec<_>>())
                .collect()
        });
        self.display.flush_clients().unwrap();
    }

    /// The requests that reached the compositor since the last call.
    fn requests(&mut self) -> Vec<(ToplevelId, FtmRequest)> {
        std::mem::take(&mut self.state.requests)
    }
}

/// A window titled `title`, listed `serial`-th, with identifier `id`, on output A.
fn view(id: &str, serial: u64, title: &str) -> ToplevelView {
    ToplevelView {
        identifier: id.into(),
        listing_serial: serial,
        title: title.into(),
        app_id: "org.example.App".into(),
        maximized: false,
        minimized: false,
        activated: false,
        fullscreen: false,
        outputs: vec!["A".into()],
        parent: None,
    }
}

/*
 * The clients
 */

/// What a client received.
#[derive(Default)]
struct Seen {
    globals: Vec<(u32, String, u32)>,
    syncs: usize,
    /// The wlr handles, in the order they were announced: handle `n` is written `hn`.
    handles: Vec<ZwlrForeignToplevelHandleV1>,
    /// Every wlr event, written out.
    log: Vec<String>,
    /// The ext list's handles, in the order they were announced, with their identifiers and
    /// titles.
    ext: Vec<(ExtForeignToplevelHandleV1, String, String)>,
}

impl Seen {
    fn name(&self, handle: &ZwlrForeignToplevelHandleV1) -> String {
        match self.handles.iter().position(|other| other == handle) {
            Some(index) => format!("h{index}"),
            None => "h?".into(),
        }
    }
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

impl wayland_client::Dispatch<ZwlrForeignToplevelManagerV1, ()> for Seen {
    fn event(
        seen: &mut Self,
        _manager: &ZwlrForeignToplevelManagerV1,
        event: zwlr_foreign_toplevel_manager_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_foreign_toplevel_manager_v1::Event::Toplevel { toplevel } => {
                seen.handles.push(toplevel);
                seen.log.push(format!("toplevel h{}", seen.handles.len() - 1));
            }
            zwlr_foreign_toplevel_manager_v1::Event::Finished => seen.log.push("finished".into()),
            _ => {}
        }
    }

    event_created_child!(Seen, ZwlrForeignToplevelManagerV1, [
        zwlr_foreign_toplevel_manager_v1::EVT_TOPLEVEL_OPCODE => (ZwlrForeignToplevelHandleV1, ())
    ]);
}

/// The names of the states in a `state` array.
fn state_names(bytes: &[u8]) -> String {
    let names: Vec<&str> = bytes
        .chunks_exact(4)
        .map(|chunk| match u32::from_ne_bytes(chunk.try_into().unwrap()) {
            0 => "maximized",
            1 => "minimized",
            2 => "activated",
            3 => "fullscreen",
            _ => "?",
        })
        .collect();
    names.join(",")
}

impl wayland_client::Dispatch<ZwlrForeignToplevelHandleV1, ()> for Seen {
    fn event(
        seen: &mut Self,
        handle: &ZwlrForeignToplevelHandleV1,
        event: zwlr_foreign_toplevel_handle_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        use zwlr_foreign_toplevel_handle_v1::Event;
        let name = seen.name(handle);
        let line = match event {
            Event::Title { title } => format!("{name} title {title}"),
            Event::AppId { app_id } => format!("{name} app_id {app_id}"),
            Event::OutputEnter { output } => format!("{name} enter {}", output_label(&output)),
            Event::OutputLeave { output } => format!("{name} leave {}", output_label(&output)),
            Event::State { state } => format!("{name} state [{}]", state_names(&state)),
            Event::Done => format!("{name} done"),
            Event::Closed => format!("{name} closed"),
            Event::Parent { parent } => match parent {
                Some(parent) => format!("{name} parent {}", seen.name(&parent)),
                None => format!("{name} parent null"),
            },
            _ => format!("{name} ?"),
        };
        seen.log.push(line);
    }
}

/// The label a client bound `output` with.
fn output_label(output: &WlOutput) -> String {
    output.data::<String>().cloned().unwrap_or_else(|| "?".into())
}

impl wayland_client::Dispatch<WlOutput, String> for Seen {
    fn event(
        _seen: &mut Self,
        _output: &WlOutput,
        _event: wayland_client::protocol::wl_output::Event,
        _data: &String,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl wayland_client::Dispatch<ExtForeignToplevelListV1, ()> for Seen {
    fn event(
        seen: &mut Self,
        _list: &ExtForeignToplevelListV1,
        event: ext_foreign_toplevel_list_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let ext_foreign_toplevel_list_v1::Event::Toplevel { toplevel } = event {
            seen.ext.push((toplevel, String::new(), String::new()));
        }
    }

    event_created_child!(Seen, ExtForeignToplevelListV1, [
        ext_foreign_toplevel_list_v1::EVT_TOPLEVEL_OPCODE => (ExtForeignToplevelHandleV1, ())
    ]);
}

impl wayland_client::Dispatch<ExtForeignToplevelHandleV1, ()> for Seen {
    fn event(
        seen: &mut Self,
        handle: &ExtForeignToplevelHandleV1,
        event: ext_foreign_toplevel_handle_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        let Some(entry) = seen.ext.iter_mut().find(|(other, _, _)| other == handle) else {
            return;
        };
        match event {
            ext_foreign_toplevel_handle_v1::Event::Identifier { identifier } => entry.1 = identifier,
            ext_foreign_toplevel_handle_v1::Event::Title { title } => entry.2 = title,
            _ => {}
        }
    }
}

delegate_noop!(Seen: ignore WlSurface);
delegate_noop!(Seen: WlCompositor);
delegate_noop!(Seen: ignore WlSeat);

/// One client: its connection and what it received.
struct Peer {
    client: Option<Client>,
    conn: Connection,
    queue: EventQueue<Seen>,
    qh: QueueHandle<Seen>,
    registry: WlRegistry,
    seen: Seen,
    manager: Option<ZwlrForeignToplevelManagerV1>,
}

impl Peer {
    fn new(client: Option<Client>, stream: UnixStream) -> Self {
        let conn = Connection::from_socket(stream).expect("client connection");
        let queue = conn.new_event_queue();
        let qh = queue.handle();
        let registry = conn.display().get_registry(&qh, ());
        Peer {
            client,
            conn,
            queue,
            qh,
            registry,
            seen: Seen::default(),
            manager: None,
        }
    }

    /// Sends what is queued and returns once everything the compositor answered, taking a turn
    /// with `server` each time, has been dispatched; or the protocol error that ended the
    /// connection (`None`: it was just closed).
    fn roundtrip(&mut self, server: &mut dyn FnMut()) -> Result<(), Option<ProtocolError>> {
        let syncs = self.seen.syncs;
        let _callback = self.conn.display().sync(&self.qh, ());
        for _ in 0..16 {
            let _ = self.conn.flush();
            server();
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
    fn sync(&mut self, server: &mut dyn FnMut()) {
        if let Err(err) = self.roundtrip(server) {
            panic!("the connection ended: {err:?}");
        }
    }

    /// The version of the global `interface` the client was told about.
    fn global_version(&self, interface: &str) -> Option<u32> {
        self.seen
            .globals
            .iter()
            .find(|(_, other, _)| other == interface)
            .map(|(_, _, version)| *version)
    }

    /// Binds the global `interface` at `version`.
    fn bind_global<I: Proxy + 'static>(&mut self, interface: &str, version: u32) -> I
    where
        Seen: wayland_client::Dispatch<I, ()>,
    {
        let (name, _, _) = self
            .seen
            .globals
            .iter()
            .find(|(_, other, _)| other == interface)
            .unwrap_or_else(|| panic!("{interface} is not listed"));
        self.registry.bind(*name, version, &self.qh, ())
    }

    /// Binds the manager at `version`.
    fn bind_manager(&mut self, version: u32) {
        let (name, _, _) = self
            .seen
            .globals
            .iter()
            .find(|(_, interface, _)| interface == "zwlr_foreign_toplevel_manager_v1")
            .expect("the manager is listed");
        self.manager = Some(self.registry.bind(*name, version, &self.qh, ()));
    }

    /// Binds the ext list.
    fn bind_ext_list(&mut self) -> ExtForeignToplevelListV1 {
        let (name, _, _) = self
            .seen
            .globals
            .iter()
            .find(|(_, interface, _)| interface == "ext_foreign_toplevel_list_v1")
            .expect("the ext list is listed");
        self.registry.bind(*name, 1, &self.qh, ())
    }

    /// Binds the `index`-th `wl_output` global, labelled `label`.
    fn bind_output(&mut self, index: usize, label: &str) -> WlOutput {
        let (name, _, _) = self
            .seen
            .globals
            .iter()
            .filter(|(_, interface, _)| interface == "wl_output")
            .nth(index)
            .expect("the output is listed");
        self.registry.bind(*name, 4, &self.qh, label.to_owned())
    }

    /// The wlr events received since the last call.
    fn log(&mut self) -> Vec<String> {
        std::mem::take(&mut self.seen.log)
    }

    /// The `index`-th wlr handle.
    fn handle(&self, index: usize) -> &ZwlrForeignToplevelHandleV1 {
        &self.seen.handles[index]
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

/// A regular client that bound both outputs and a manager of `version`, and has read the
/// handles of `views`.
fn taskbar(harness: &mut Harness, version: u32, views: &[ToplevelView]) -> Peer {
    let mut peer = harness.app();
    peer.bind_output(0, "A");
    peer.bind_output(1, "B");
    peer.bind_manager(version);
    peer.sync(&mut || harness.dispatch());
    harness.update(views);
    peer.sync(&mut || harness.dispatch());
    peer
}

/*
 * Who sees it
 */

#[test]
fn only_regular_clients_see_the_manager() {
    let mut harness = Harness::new();
    let regular = harness.app();
    assert_eq!(regular.global_version("zwlr_foreign_toplevel_manager_v1"), Some(3));

    let portal = harness.connect(ClientState::with_role(ClientRole::Portal));
    let dialog = harness.connect(ClientState::with_role(ClientRole::PortalDialog { dialog: 1 }));
    let sandboxed = harness.connect(ClientState::with_role(ClientRole::Sandboxed(SecurityContext {
        sandbox_engine: Some("org.flatpak".into()),
        app_id: Some("org.example.App".into()),
        instance_id: None,
        creator_client_id: regular.client.as_ref().unwrap().id(),
    })));
    let xwayland = harness.connect(ForeignClientData);
    for peer in [&portal, &dialog, &sandboxed, &xwayland] {
        assert_eq!(peer.global_version("zwlr_foreign_toplevel_manager_v1"), None);
        assert!(peer.global_version("wl_output").is_some());
    }
}

/*
 * New handles
 */

#[test]
fn a_new_handle_gets_its_events_in_order() {
    let mut harness = Harness::new();
    let mut peer = taskbar(&mut harness, 3, &[]);
    assert_eq!(peer.log(), Vec::<String>::new(), "nothing is listed");
    assert!(harness.state.ftm.has_manager(&peer.client.as_ref().unwrap().id()));

    let mut foot = view("foot", 1, "~");
    foot.app_id = "foot".into();
    foot.activated = true;
    foot.maximized = true;
    foot.outputs = vec!["A".into(), "B".into()];
    harness.update(&[foot]);
    peer.sync(&mut || harness.dispatch());
    assert_eq!(
        peer.log(),
        [
            "toplevel h0",
            "h0 title ~",
            "h0 app_id foot",
            "h0 enter A",
            "h0 enter B",
            "h0 state [maximized,activated]",
            "h0 done",
        ]
    );
}

#[test]
fn a_manager_bound_later_gets_every_listed_window() {
    let mut harness = Harness::new();
    let views = [view("a", 1, "first"), view("b", 2, "second")];
    harness.update(&views);
    let mut peer = taskbar(&mut harness, 3, &views);
    let log = peer.log();
    assert_eq!(&log[..2], ["toplevel h0", "toplevel h1"]);
    assert!(log.contains(&"h0 title first".to_owned()) && log.contains(&"h1 title second".to_owned()));
}

#[test]
fn handles_are_announced_in_listing_order() {
    let mut harness = Harness::new();
    let mut peer = taskbar(&mut harness, 3, &[]);
    // The views come in any order; the handles in listing order.
    harness.update(&[view("c", 7, "third"), view("a", 2, "first"), view("b", 5, "second")]);
    peer.sync(&mut || harness.dispatch());
    let log = peer.log();
    assert_eq!(&log[..3], ["toplevel h0", "toplevel h1", "toplevel h2"]);
    let titles: Vec<&String> = log.iter().filter(|line| line.contains(" title ")).collect();
    assert_eq!(titles, ["h0 title first", "h1 title second", "h2 title third"]);
    let listed: Vec<&str> = harness.state.ftm.views().iter().map(|view| &*view.identifier).collect();
    assert_eq!(listed, ["a", "b", "c"]);
}

#[test]
fn titles_and_app_ids_are_clipped_as_the_ext_list_clips_them() {
    let mut harness = Harness::new();
    let mut peer = taskbar(&mut harness, 3, &[]);
    // Two-byte characters: 1024 bytes end in the middle of none.
    let mut long = view("a", 1, &"é".repeat(3000));
    long.app_id = "x".repeat(5000);
    harness.update(&[long]);
    peer.sync(&mut || harness.dispatch());
    let log = peer.log();
    let title = log.iter().find_map(|line| line.strip_prefix("h0 title ")).unwrap();
    assert_eq!(title, "é".repeat(512));
    let app_id = log.iter().find_map(|line| line.strip_prefix("h0 app_id ")).unwrap();
    assert_eq!(app_id.len(), 1024);
}

/*
 * Versions
 */

#[test]
fn each_version_gets_only_its_states_and_events() {
    let mut harness = Harness::new();
    let parent = view("parent", 1, "editor");
    let mut child = view("child", 2, "dialog");
    child.fullscreen = true;
    child.activated = true;
    child.parent = Some("parent".into());
    let views = [parent, child];
    harness.update(&views);

    let mut v1 = taskbar(&mut harness, 1, &views);
    let mut v2 = taskbar(&mut harness, 2, &views);
    let mut v3 = taskbar(&mut harness, 3, &views);
    let (log1, log2, log3) = (v1.log(), v2.log(), v3.log());
    assert!(log1.contains(&"h1 state [activated]".to_owned()), "{log1:?}");
    assert!(log2.contains(&"h1 state [activated,fullscreen]".to_owned()), "{log2:?}");
    assert!(log3.contains(&"h1 state [activated,fullscreen]".to_owned()), "{log3:?}");
    assert!(!log1.iter().chain(&log2).any(|line| line.contains(" parent ")));
    assert!(log3.contains(&"h1 parent h0".to_owned()), "{log3:?}");

    // Going out of fullscreen changes nothing a v1 handle shows.
    let mut changed = views.clone();
    changed[1].fullscreen = false;
    harness.update(&changed);
    for peer in [&mut v1, &mut v2, &mut v3] {
        peer.sync(&mut || harness.dispatch());
    }
    assert_eq!(v1.log(), Vec::<String>::new());
    assert_eq!(v2.log(), ["h1 state [activated]", "h1 done"]);
    assert_eq!(v3.log(), ["h1 state [activated]", "h1 done"]);
}

/*
 * Changes
 */

#[test]
fn changes_are_sent_with_one_done() {
    let mut harness = Harness::new();
    let first = view("a", 1, "one");
    let mut peer = taskbar(&mut harness, 3, std::slice::from_ref(&first));
    peer.log();

    // Nothing changed: nothing is sent.
    harness.update(std::slice::from_ref(&first));
    peer.sync(&mut || harness.dispatch());
    assert_eq!(peer.log(), Vec::<String>::new());

    let mut changed = first.clone();
    changed.title = "two".into();
    changed.maximized = true;
    changed.activated = true;
    harness.update(&[changed.clone()]);
    peer.sync(&mut || harness.dispatch());
    assert_eq!(
        peer.log(),
        ["h0 title two", "h0 state [maximized,activated]", "h0 done"]
    );

    changed.minimized = true;
    changed.activated = false;
    changed.app_id = "org.example.Other".into();
    harness.update(&[changed]);
    peer.sync(&mut || harness.dispatch());
    assert_eq!(
        peer.log(),
        [
            "h0 app_id org.example.Other",
            "h0 state [maximized,minimized]",
            "h0 done"
        ]
    );
}

#[test]
fn outputs_are_entered_and_left() {
    let mut harness = Harness::new();
    let mut window = view("a", 1, "window");
    let mut peer = taskbar(&mut harness, 3, &[window.clone()]);
    assert!(peer.log().contains(&"h0 enter A".to_owned()));

    // Dragged across both, then onto B alone.
    window.outputs = vec!["A".into(), "B".into()];
    harness.update(&[window.clone()]);
    peer.sync(&mut || harness.dispatch());
    assert_eq!(peer.log(), ["h0 enter B", "h0 done"]);
    window.outputs = vec!["B".into()];
    harness.update(&[window.clone()]);
    peer.sync(&mut || harness.dispatch());
    assert_eq!(peer.log(), ["h0 leave A", "h0 done"]);

    // A dangling window is on no output.
    window.outputs = Vec::new();
    harness.update(&[window]);
    peer.sync(&mut || harness.dispatch());
    assert_eq!(peer.log(), ["h0 leave B", "h0 done"]);
}

#[test]
fn a_wl_output_bound_later_is_entered() {
    let mut harness = Harness::new();
    let mut peer = harness.app();
    peer.bind_output(0, "A");
    peer.bind_manager(3);
    peer.sync(&mut || harness.dispatch());
    let mut on_b = view("b", 1, "on B");
    on_b.outputs = vec!["B".into()];
    let on_a = view("a", 2, "on A");
    harness.update(&[on_b, on_a]);
    peer.sync(&mut || harness.dispatch());
    let log = peer.log();
    assert!(
        !log.iter().any(|line| line.starts_with("h0 enter")),
        "B is not bound: {log:?}"
    );
    assert!(log.contains(&"h1 enter A".to_owned()));

    peer.bind_output(1, "B");
    peer.sync(&mut || harness.dispatch());
    assert_eq!(peer.log(), ["h0 enter B", "h0 done"]);
    // A second binding of A is entered as well; the other handle stays as it was.
    peer.bind_output(0, "A2");
    peer.sync(&mut || harness.dispatch());
    assert_eq!(peer.log(), ["h1 enter A2", "h1 done"]);
}

/*
 * Parents and closing
 */

#[test]
fn a_parent_is_named_and_cleared_before_it_closes() {
    let mut harness = Harness::new();
    let mut peer = taskbar(&mut harness, 3, &[]);
    // The child is listed first: its parent's handle is created in the same update, before
    // either handle's events.
    let mut child = view("child", 1, "dialog");
    child.parent = Some("parent".into());
    let parent = view("parent", 2, "editor");
    harness.update(&[child.clone(), parent.clone()]);
    peer.sync(&mut || harness.dispatch());
    let log = peer.log();
    assert_eq!(&log[..2], ["toplevel h0", "toplevel h1"]);
    assert!(log.contains(&"h0 parent h1".to_owned()), "{log:?}");
    let parent_line = log.iter().position(|line| line == "h0 parent h1").unwrap();
    let done_line = log.iter().position(|line| line == "h0 done").unwrap();
    assert!(parent_line < done_line);

    // The parent goes: the child is told first.
    child.parent = None;
    harness.update(&[child.clone()]);
    peer.sync(&mut || harness.dispatch());
    assert_eq!(peer.log(), ["h0 parent null", "h0 done", "h1 closed"]);

    // A parent that is listed later is named when it comes.
    child.parent = Some("late".into());
    harness.update(&[child.clone()]);
    peer.sync(&mut || harness.dispatch());
    assert_eq!(peer.log(), Vec::<String>::new(), "the parent is not listed");
    harness.update(&[child, view("late", 3, "late")]);
    peer.sync(&mut || harness.dispatch());
    let log = peer.log();
    assert_eq!(
        log[0], "toplevel h2",
        "the parent's handle exists before the child names it"
    );
    let named = log
        .iter()
        .position(|line| line == "h0 parent h2")
        .expect("the child names it");
    assert_eq!(log[named + 1], "h0 done", "{log:?}");
}

#[test]
fn windows_no_longer_listed_are_closed_and_their_handles_inert() {
    let mut harness = Harness::new();
    let views = [view("a", 1, "a"), view("b", 2, "b")];
    let mut peer = taskbar(&mut harness, 3, &views);
    peer.log();
    harness.update(&views[1..]);
    peer.sync(&mut || harness.dispatch());
    assert_eq!(peer.log(), ["h0 closed"]);

    // Requests on the closed handle are ignored; on the other they arrive.
    let seat = seat(&mut peer);
    peer.handle(0).activate(&seat);
    peer.handle(0).close();
    peer.handle(1).close();
    peer.sync(&mut || harness.dispatch());
    assert_eq!(harness.requests(), [(ToplevelId::from("b"), FtmRequest::Close)]);

    // Destroying the inert handle is fine, and the manager forgets it.
    peer.handle(0).destroy();
    peer.sync(&mut || harness.dispatch());
    harness.update(&views[1..]);
    peer.sync(&mut || harness.dispatch());
    assert_eq!(peer.log(), Vec::<String>::new());
}

/// The harness's `wl_seat`, bound by `peer`, for `activate`.
fn seat(peer: &mut Peer) -> WlSeat {
    peer.bind_global("wl_seat", 1)
}

#[test]
fn stop_finishes_the_manager_and_its_handles_stay_up_to_date() {
    let mut harness = Harness::new();
    let first = view("a", 1, "a");
    let mut peer = taskbar(&mut harness, 3, std::slice::from_ref(&first));
    peer.log();
    peer.manager.as_ref().unwrap().stop();
    peer.sync(&mut || harness.dispatch());
    assert_eq!(peer.log(), ["finished"]);

    // No new handles; the old one still hears of its window.
    let mut renamed = first;
    renamed.title = "renamed".into();
    harness.update(&[renamed, view("b", 2, "b")]);
    peer.sync(&mut || harness.dispatch());
    assert_eq!(peer.log(), ["h0 title renamed", "h0 done"]);
    harness.update(&[]);
    peer.sync(&mut || harness.dispatch());
    assert_eq!(peer.log(), ["h0 closed"]);
    peer.handle(0).destroy();
    peer.sync(&mut || harness.dispatch());
    assert!(!harness.state.ftm.has_manager(&peer.client.as_ref().unwrap().id()));
}

/*
 * Requests
 */

#[test]
fn every_request_reaches_the_compositor_with_its_window() {
    let mut harness = Harness::new();
    let views = [view("a", 1, "a"), view("b", 2, "b")];
    let mut peer = taskbar(&mut harness, 3, &views);
    let seat = seat(&mut peer);
    let (a, b) = (peer.handle(0).clone(), peer.handle(1).clone());
    a.set_maximized();
    b.unset_maximized();
    a.set_minimized();
    b.unset_minimized();
    a.activate(&seat);
    b.close();
    a.set_fullscreen(None);
    b.unset_fullscreen();
    peer.sync(&mut || harness.dispatch());
    let (id_a, id_b) = (ToplevelId::from("a"), ToplevelId::from("b"));
    assert_eq!(
        harness.requests(),
        [
            (id_a.clone(), FtmRequest::SetMaximized(true)),
            (id_b.clone(), FtmRequest::SetMaximized(false)),
            (id_a.clone(), FtmRequest::SetMinimized(true)),
            (id_b.clone(), FtmRequest::SetMinimized(false)),
            (id_a.clone(), FtmRequest::Activate),
            (id_b.clone(), FtmRequest::Close),
            (id_a.clone(), FtmRequest::SetFullscreen(None)),
            (id_b.clone(), FtmRequest::UnsetFullscreen),
        ]
    );

    // The output of `set_fullscreen` arrives as the compositor's object for it.
    let output = peer.bind_output(1, "B");
    b.set_fullscreen(Some(&output));
    peer.sync(&mut || harness.dispatch());
    let requests = harness.requests();
    let [(id, FtmRequest::SetFullscreen(Some(server_output)))] = requests.as_slice() else {
        panic!("{requests:?}");
    };
    assert_eq!(id, &id_b);
    assert_eq!(
        Output::from_resource(server_output).map(|output| output.name()),
        Some("B".into())
    );
}

#[test]
fn set_rectangle_is_validated_and_stored() {
    let mut harness = Harness::new();
    let mut peer = taskbar(&mut harness, 3, &[view("a", 1, "a")]);
    let compositor: WlCompositor = peer.bind_global("wl_compositor", 1);
    let surface = compositor.create_surface(&peer.qh, ());
    let rectangle = |harness: &Harness| {
        let handle = &harness.state.ftm.managers[0].handles[0];
        let data = handle.resource.data::<FtmHandleData>().unwrap();
        data.rectangle().map(|(_, rectangle)| rectangle)
    };

    peer.handle(0).set_rectangle(&surface, 10, 20, 30, 40);
    peer.sync(&mut || harness.dispatch());
    assert_eq!(
        rectangle(&harness),
        Some(Rectangle::new((10, 20).into(), (30, 40).into()))
    );
    // 0 x 0 forgets it.
    peer.handle(0).set_rectangle(&surface, 5, 5, 0, 0);
    peer.sync(&mut || harness.dispatch());
    assert_eq!(rectangle(&harness), None);
    assert!(harness.requests().is_empty(), "nothing else hears of it");

    peer.handle(0).set_rectangle(&surface, 0, 0, -1, 10);
    assert_error(
        peer.roundtrip(&mut || harness.dispatch()),
        "zwlr_foreign_toplevel_handle_v1",
        zwlr_foreign_toplevel_handle_v1::Error::InvalidRectangle as u32,
    );
}

/*
 * A whole Skarn
 */

mod skarn {
    use smithay::{
        desktop::Window,
        reexports::wayland_server::Resource,
        wayland::{compositor, seat::WaylandFocus, shell::xdg::XdgToplevelSurfaceData},
    };

    use super::{Peer, ToplevelView};
    use crate::{
        client::ClientRole,
        hooks::WindowChange,
        input::seat_tests::{App, Harness},
        ipc::actions::{ActionContext, ActionStart},
        state::Skarn,
    };

    /// Two 1920 × 1080 outputs side by side, A (focused, showing workspace 1) and B (showing 2),
    /// with `wl_output` globals, as a backend makes them.
    fn two_outputs() -> Option<Harness> {
        let mut harness = Harness::new()?;
        for (name, x) in [("A", 0), ("B", 1920)] {
            let output = harness.add_output(name, (1920, 1080), (x, 0));
            output.create_global::<Skarn>(&harness.state.display_handle);
        }
        Some(harness)
    }

    /// A turn of the main loop, up to the flush: what the clients sent, the ext list's sync and
    /// the handles'.
    fn turn(harness: &mut Harness) {
        harness.dispatch();
        harness.state.capture_refresh();
        harness.state.ftm_refresh();
        harness.state.display_handle.flush_clients().unwrap();
    }

    /// A regular client with the globals listed; it binds nothing yet.
    fn client(harness: &mut Harness) -> Peer {
        let (server, stream) = std::os::unix::net::UnixStream::pair().expect("a socket pair");
        harness.state.accept_client(server, ClientRole::Regular);
        let mut peer = Peer::new(None, stream);
        peer.sync(&mut || turn(harness));
        peer
    }

    /// A taskbar that bound both outputs and a v3 manager.
    fn taskbar(harness: &mut Harness) -> Peer {
        let mut peer = client(harness);
        peer.bind_output(0, "A");
        peer.bind_output(1, "B");
        peer.bind_manager(3);
        peer.sync(&mut || turn(harness));
        peer
    }

    /// Opens a window of `app` and returns it once the compositor has mapped and placed it.
    fn open(harness: &mut Harness, app: &mut App) -> Window {
        let toplevel = app.window(harness, 300, 200);
        let client_id = wayland_client::Proxy::id(&toplevel.surface).protocol_id();
        harness
            .state
            .managed_windows()
            .find(|window| {
                window
                    .wl_surface()
                    .is_some_and(|surface| surface.id().protocol_id() == client_id)
            })
            .cloned()
            .expect("the window is managed")
    }

    /// Gives `window` the title `title`, as its client would.
    fn retitle(harness: &mut Harness, window: &Window, title: &str) {
        let surface = window.toplevel().expect("an xdg toplevel").wl_surface().clone();
        compositor::with_states(&surface, |states| {
            let data = states.data_map.get::<XdgToplevelSurfaceData>().unwrap();
            data.lock().unwrap().title = Some(title.into());
        });
        harness.state.on_window_changed(window, WindowChange::TITLE);
    }

    /// Runs `action` as a key binding does.
    fn run(harness: &mut Harness, action: &str) {
        let action: skarn_ipc::Action = action.parse().expect("a valid action");
        match harness.state.run_action(&action, &ActionContext::bind()) {
            ActionStart::Done(result) => {
                result.expect("the action succeeds");
            }
            ActionStart::Pending(_) => panic!("workspace actions answer at once"),
        }
    }

    /// The view of `window`, as the handles show it now.
    fn view_of(harness: &mut Harness, window: &Window) -> ToplevelView {
        harness.state.capture_refresh();
        let state = &harness.state;
        state
            .ftm_views()
            .into_iter()
            .find(|view| {
                state
                    .capture
                    .toplevel(&view.identifier)
                    .is_some_and(|info| info.window == window)
            })
            .expect("the window is listed")
    }

    #[test]
    fn handles_come_in_the_ext_lists_order() {
        let Some(mut harness) = two_outputs() else {
            return;
        };
        let mut app = harness.connect();
        let mut peer = taskbar(&mut harness);
        let _list = peer.bind_ext_list();
        peer.sync(&mut || turn(&mut harness));
        let mut windows = Vec::new();
        for title in ["one", "two", "three"] {
            let window = open(&mut harness, &mut app);
            retitle(&mut harness, &window, title);
            windows.push(window);
        }
        // A title change of an older window does not reorder anything.
        retitle(&mut harness, &windows[0], "first");
        peer.sync(&mut || turn(&mut harness));

        let serials: Vec<u64> = harness
            .state
            .ftm
            .views()
            .iter()
            .map(|view| view.listing_serial)
            .collect();
        assert!(serials.windows(2).all(|pair| pair[0] < pair[1]), "{serials:?}");
        let ids: Vec<&str> = harness.state.ftm.views().iter().map(|view| &*view.identifier).collect();
        let ext_ids: Vec<&str> = peer.seen.ext.iter().map(|(_, id, _)| id.as_str()).collect();
        assert_eq!(ids, ext_ids, "the same windows in the same order");

        // The client pairs the lists by rank: the titles agree.
        let ext_titles: Vec<String> = peer.seen.ext.iter().map(|(_, _, title)| title.clone()).collect();
        let mut wlr_titles = vec![String::new(); peer.seen.handles.len()];
        for line in peer.log() {
            if let Some((handle, title)) = line.split_once(" title ") {
                let index: usize = handle[1..].parse().unwrap();
                wlr_titles[index] = title.to_owned();
            }
        }
        assert_eq!(ext_titles, ["first", "two", "three"]);
        assert_eq!(wlr_titles, ext_titles);
    }

    #[test]
    fn hidden_and_minimized_windows_stay_on_their_workspaces_output() {
        let Some(mut harness) = two_outputs() else {
            return;
        };
        let mut app = harness.connect();
        let mut peer = taskbar(&mut harness);
        let window = open(&mut harness, &mut app);
        peer.sync(&mut || turn(&mut harness));
        let log = peer.log();
        assert!(log.contains(&"h0 enter A".to_owned()), "{log:?}");
        assert!(log.contains(&"h0 state [activated]".to_owned()), "{log:?}");
        let visible = view_of(&mut harness, &window);
        assert_eq!(
            (visible.outputs.clone(), visible.minimized),
            (vec!["A".to_owned()], false)
        );

        // Hidden with its workspace: still on A, and not minimized.
        run(&mut harness, r#"{"focus-workspace": 3}"#);
        peer.sync(&mut || turn(&mut harness));
        let hidden = view_of(&mut harness, &window);
        assert_eq!((hidden.outputs, hidden.minimized), (vec!["A".to_owned()], false));
        let log = peer.log();
        assert!(!log.iter().any(|line| line.contains("leave")), "{log:?}");
        assert!(!log.iter().any(|line| line.contains("minimized")), "{log:?}");

        // Shown again, then minimized: on A, minimized.
        run(&mut harness, r#"{"focus-workspace": "previous"}"#);
        peer.sync(&mut || turn(&mut harness));
        peer.log();
        harness.state.minimize_window(&window);
        peer.sync(&mut || turn(&mut harness));
        let minimized = view_of(&mut harness, &window);
        assert_eq!((minimized.outputs, minimized.minimized), (vec!["A".to_owned()], true));
        let log = peer.log();
        assert_eq!(log.last().map(String::as_str), Some("h0 done"));
        assert!(
            log.iter().any(|line| line.starts_with("h0 state [minimized")),
            "{log:?}"
        );
        assert!(!log.iter().any(|line| line.contains("leave")), "{log:?}");
    }

    #[test]
    fn a_wl_output_bound_later_is_entered_through_the_hook() {
        let Some(mut harness) = two_outputs() else {
            return;
        };
        let mut app = harness.connect();
        let mut peer = client(&mut harness);
        peer.bind_manager(3);
        peer.sync(&mut || turn(&mut harness));
        open(&mut harness, &mut app);
        peer.sync(&mut || turn(&mut harness));
        assert!(!peer.log().iter().any(|line| line.contains("enter")));

        peer.bind_output(0, "A");
        peer.sync(&mut || turn(&mut harness));
        assert_eq!(peer.log(), ["h0 enter A", "h0 done"]);
    }

    #[test]
    fn requests_act_on_the_window_without_changing_its_workspace() {
        let Some(mut harness) = two_outputs() else {
            return;
        };
        let mut app = harness.connect();
        let mut peer = taskbar(&mut harness);
        let seat = super::seat(&mut peer);
        let window = open(&mut harness, &mut app);
        peer.sync(&mut || turn(&mut harness));
        let handle = peer.handle(0).clone();
        let workspace = harness.state.window_workspace(&window);

        // `activate` on a window of a hidden workspace shows it on the focused output (A6).
        run(&mut harness, r#"{"focus-workspace": 3}"#);
        peer.sync(&mut || turn(&mut harness));
        assert!(harness.state.focused_window().is_none());
        handle.activate(&seat);
        peer.sync(&mut || turn(&mut harness));
        assert_eq!(harness.state.focused_window().as_ref(), Some(&window));
        assert!(harness.state.space.element_location(&window).is_some(), "shown");

        // Fullscreen on B: made fullscreen on A, its workspace's output, and it stays there.
        let output_b = peer.bind_output(1, "B again");
        handle.set_fullscreen(Some(&output_b));
        peer.sync(&mut || turn(&mut harness));
        let view = view_of(&mut harness, &window);
        assert!(view.fullscreen);
        assert_eq!(view.outputs, ["A"]);
        assert_eq!(harness.state.window_workspace(&window), workspace);
        handle.unset_fullscreen();
        peer.sync(&mut || turn(&mut harness));

        handle.set_maximized();
        peer.sync(&mut || turn(&mut harness));
        assert!(view_of(&mut harness, &window).maximized);

        handle.set_minimized();
        peer.sync(&mut || turn(&mut harness));
        assert!(harness.state.is_minimized(&window));
        handle.unset_minimized();
        peer.sync(&mut || turn(&mut harness));
        assert!(!harness.state.is_minimized(&window));
        assert_eq!(harness.state.focused_window().as_ref(), Some(&window));
        assert_eq!(harness.state.window_workspace(&window), workspace);
    }
}
