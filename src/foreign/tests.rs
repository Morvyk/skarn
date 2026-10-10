//! xdg-foreign as clients see it, in one process, and its handles and table on their own.
//!
//! [`TestState`] is a compositor with surfaces, xdg-shell and the real [`ForeignState`]; it
//! records every [`XdgShellHandler::parent_changed`], which is what the shell hears of the parents
//! imports set. Clients are wayland-client connections over socket pairs, inserted with the
//! [`ClientState`] (and so the role) a real client would have; both ends run on the test thread
//! and take turns until the answer to a `wl_display.sync` arrives, as in the portal harness
//! (`src/portal/tests.rs`). A client that goes away is killed by the compositor, so nothing waits
//! for the other end of a socket to notice a close.
//!
//! What is covered: what handles are made of, the table's bookkeeping, who sees the globals, what
//! each version exports, imports of live, unknown and dead handles across both versions,
//! `set_parent_of` and its errors, the parents that are ignored, and every order in which exports,
//! imports, exported surfaces, children and clients go away.

use std::{
    collections::{HashMap, HashSet},
    os::unix::net::UnixStream,
};

use smithay::{
    input::{SeatHandler, SeatState},
    reexports::wayland_server::{
        backend::{protocol::ProtocolError as ServerProtocolError, ClientData},
        protocol::{wl_seat, wl_surface::WlSurface as ServerSurface},
        Client, Display,
    },
    utils::Serial,
    wayland::{
        compositor::{self, CompositorClientState, CompositorHandler, CompositorState},
        security_context::SecurityContext,
        shell::xdg::{
            PopupSurface, PositionerState, ToplevelSurface, XdgShellHandler, XdgShellState, XdgToplevelSurfaceData,
        },
    },
};
use wayland_client::{
    backend::protocol::ProtocolError,
    delegate_noop,
    protocol::{
        wl_callback::WlCallback, wl_compositor::WlCompositor, wl_registry::WlRegistry,
        wl_subcompositor::WlSubcompositor, wl_subsurface::WlSubsurface, wl_surface::WlSurface,
    },
    Connection, DispatchError, EventQueue, Proxy, QueueHandle,
};
use wayland_protocols::xdg::{
    foreign::{
        zv1::client::{
            zxdg_exported_v1::{self, ZxdgExportedV1},
            zxdg_exporter_v1::ZxdgExporterV1,
            zxdg_imported_v1::{self, ZxdgImportedV1},
            zxdg_importer_v1::ZxdgImporterV1,
        },
        zv2::client::{
            zxdg_exported_v2::{self, ZxdgExportedV2},
            zxdg_exporter_v2::ZxdgExporterV2,
            zxdg_imported_v2::{self, ZxdgImportedV2},
            zxdg_importer_v2::ZxdgImporterV2,
        },
    },
    shell::client::{xdg_surface::XdgSurface, xdg_toplevel::XdgToplevel, xdg_wm_base::XdgWmBase},
};

use super::{
    create_globals, new_handle, push_handle_chars, ForeignHandler, ForeignState, Table, HANDLE_ALPHABET, HANDLE_LEN,
};
use crate::client::{test_client, ClientRole, ClientState};

const INTERFACES: [&str; 4] = [
    "zxdg_exporter_v2",
    "zxdg_importer_v2",
    "zxdg_exporter_v1",
    "zxdg_importer_v1",
];

/*
 * Handles
 */

#[test]
fn handles_are_32_letters_and_digits_and_never_repeat() {
    let handles: HashSet<String> = (0..1000).map(|_| new_handle()).collect();
    assert_eq!(handles.len(), 1000);
    for handle in &handles {
        assert_eq!(handle.len(), HANDLE_LEN, "{handle}");
        assert!(handle.bytes().all(|byte| byte.is_ascii_alphanumeric()), "{handle}");
    }
}

#[test]
fn every_character_is_drawn_from_four_byte_values() {
    let mut counts: HashMap<char, usize> = HashMap::new();
    let bytes: Vec<u8> = (0..=u8::MAX).collect();
    for chunk in bytes.chunks(HANDLE_LEN) {
        let mut handle = String::new();
        push_handle_chars(&mut handle, chunk);
        for char in handle.chars() {
            *counts.entry(char).or_default() += 1;
        }
    }
    assert_eq!(counts.len(), HANDLE_ALPHABET.len());
    assert!(counts.values().all(|&count| count == 4), "{counts:?}");
}

#[test]
fn a_handle_takes_what_it_lacks_and_skips_the_top_bytes() {
    let mut handle = String::new();
    push_handle_chars(&mut handle, &[255, 248, 0, 61, 62, 247]);
    assert_eq!(handle, "A9A9");
    push_handle_chars(&mut handle, &[1; 64]);
    assert_eq!(handle, format!("A9A9{}", "B".repeat(HANDLE_LEN - 4)));
    // A full handle takes nothing more.
    push_handle_chars(&mut handle, &[2; 8]);
    assert_eq!(handle.len(), HANDLE_LEN);
}

/*
 * The table
 */

/// A table of surfaces and imports named by strings and numbers.
fn table() -> Table<&'static str, u32> {
    Table::default()
}

#[test]
fn a_surface_exported_twice_has_two_handles() {
    let mut table = table();
    table.export("h1".into(), "gimp");
    table.export("h2".into(), "gimp");
    table.export("h3".into(), "foot");
    let mut handles = table.handles_of(&"gimp");
    handles.sort();
    assert_eq!(handles, ["h1", "h2"]);
    assert_eq!(table.surface("h2"), Some(&"gimp"));

    assert!(table.revoke("h1").is_some());
    assert_eq!(table.surface("h1"), None);
    assert_eq!(table.surface("h2"), Some(&"gimp"));
    assert_eq!(table.handles_of(&"gimp"), ["h2"]);
    assert!(table.revoke("h1").is_none());
}

#[test]
fn imports_count_only_while_their_handle_lives() {
    let mut table = table();
    table.export("h".into(), "gimp");
    assert!(table.import("h", 1));
    assert!(!table.import("nothing", 2));
    assert_eq!(table.imported_surface("h", &1), Some(&"gimp"));
    // Not an import of `h`.
    assert_eq!(table.imported_surface("h", &2), None);

    let export = table.revoke("h").unwrap();
    assert_eq!((export.surface, export.imports), ("gimp", vec![1]));
    assert_eq!(table.imported_surface("h", &1), None);
    assert!(!table.import("h", 3));
}

#[test]
fn an_import_that_goes_takes_back_only_its_own_children() {
    let mut table = table();
    table.export("h".into(), "gimp");
    table.import("h", 1);
    table.import("h", 2);
    table.set_parent_of("h", 1, "export dialog");
    table.set_parent_of("h", 2, "open dialog");
    table.set_parent_of("h", 1, "print dialog");

    assert_eq!(
        table.unimport("h", &1),
        Some(("gimp", vec!["export dialog", "print dialog"]))
    );
    assert_eq!(table.unimport("h", &1), Some(("gimp", vec![])));
    let export = table.revoke("h").unwrap();
    assert_eq!(export.imports, [2]);
    assert_eq!(export.children, [("open dialog", 2)]);
    // A dead handle took its children back already.
    assert_eq!(table.unimport("h", &2), None);
}

#[test]
fn a_toplevel_has_one_foreign_parent_at_a_time() {
    let mut table = table();
    table.export("gimp's".into(), "gimp");
    table.export("inkscape's".into(), "inkscape");
    table.import("gimp's", 1);
    table.import("inkscape's", 2);
    table.set_parent_of("gimp's", 1, "dialog");
    table.set_parent_of("inkscape's", 2, "dialog");
    table.set_parent_of("inkscape's", 2, "dialog");
    assert_eq!(table.revoke("gimp's").unwrap().children, []);
    assert_eq!(table.revoke("inkscape's").unwrap().children, [("dialog", 2)]);
}

#[test]
fn children_can_be_forgotten() {
    let mut table = table();
    table.export("h".into(), "gimp");
    table.import("h", 1);
    table.set_parent_of("h", 1, "gone");
    table.set_parent_of("h", 1, "dialog");
    table.retain_children(|child| *child != "gone");
    assert_eq!(table.revoke("h").unwrap().children, [("dialog", 1)]);
}

/*
 * The compositor
 */

/// A compositor with surfaces, xdg-shell and xdg-foreign.
struct TestState {
    compositor: CompositorState,
    xdg_shell: XdgShellState,
    seat_state: SeatState<TestState>,
    foreign: ForeignState,
    /// The toplevels whose parent changed, in order.
    parent_changes: Vec<ServerSurface>,
}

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

impl XdgShellHandler for TestState {
    fn xdg_shell_state(&mut self) -> &mut XdgShellState {
        &mut self.xdg_shell
    }

    fn new_toplevel(&mut self, _surface: ToplevelSurface) {}

    fn new_popup(&mut self, _surface: PopupSurface, _positioner: PositionerState) {}

    fn grab(&mut self, _surface: PopupSurface, _seat: wl_seat::WlSeat, _serial: Serial) {}

    fn reposition_request(&mut self, _surface: PopupSurface, _positioner: PositionerState, _token: u32) {}

    fn parent_changed(&mut self, surface: ToplevelSurface) {
        self.parent_changes.push(surface.wl_surface().clone());
    }
}
crate::dispatch::delegate_xdg_shell!(TestState);

/// xdg-shell's popups need a seat handler; no seat is created.
impl smithay::wayland::pointer_constraints::PointerConstraintsHandler for TestState {}

impl SeatHandler for TestState {
    type KeyboardFocus = ServerSurface;
    type PointerFocus = ServerSurface;
    type TouchFocus = ServerSurface;

    fn seat_state(&mut self) -> &mut SeatState<Self> {
        &mut self.seat_state
    }
}

impl ForeignHandler for TestState {
    fn foreign_state(&mut self) -> &mut ForeignState {
        &mut self.foreign
    }
}
crate::delegate_foreign!(TestState);

/// The display serving [`TestState`].
struct Harness {
    display: Display<TestState>,
    state: TestState,
}

impl Harness {
    fn new() -> Self {
        let display = Display::<TestState>::new().unwrap();
        let dh = display.handle();
        let compositor = CompositorState::new::<TestState>(&dh);
        let xdg_shell = XdgShellState::new::<TestState>(&dh);
        create_globals::<TestState>(&dh);
        let state = TestState {
            compositor,
            xdg_shell,
            seat_state: SeatState::new(),
            foreign: ForeignState::default(),
            parent_changes: Vec::new(),
        };
        Harness { display, state }
    }

    /// A client with `data` (its role), which has bound the globals of [`Globals`].
    fn connect(&mut self, data: impl ClientData + 'static) -> Peer {
        let (client, stream) = test_client(&self.display, data);
        let mut peer = Peer::new(client, stream);
        peer.sync(self);
        peer.bind_globals();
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

    /// The compositor's object for `peer`'s `surface`.
    fn surface(&self, peer: &Peer, surface: &WlSurface) -> ServerSurface {
        peer.client
            .object_from_protocol_id(&self.display.handle(), surface.id().protocol_id())
            .expect("a live surface")
    }

    /// What the compositor has as the parent of `peer`'s toplevel `surface`.
    fn parent_of(&self, peer: &Peer, surface: &WlSurface) -> Option<ServerSurface> {
        compositor::with_states(&self.surface(peer, surface), |states| {
            states
                .data_map
                .get::<XdgToplevelSurfaceData>()
                .and_then(|data| data.lock().ok())
                .and_then(|data| data.parent.clone())
        })
    }

    /// What `handle` names.
    fn resolve(&self, handle: &str) -> Option<ServerSurface> {
        self.state.foreign.surface_for_handle(handle)
    }

    /// The toplevels whose parent changed since the last call.
    fn parent_changes(&mut self) -> Vec<ServerSurface> {
        std::mem::take(&mut self.state.parent_changes)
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
 * The clients
 */

/// What a client received: the globals it was told about, the handles its exports got and the
/// imports told that their handle died, by label.
#[derive(Default)]
struct Seen {
    globals: Vec<(u32, String, u32)>,
    syncs: usize,
    handles: HashMap<String, String>,
    destroyed: Vec<String>,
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

impl wayland_client::Dispatch<ZxdgExportedV2, String> for Seen {
    fn event(
        seen: &mut Self,
        _exported: &ZxdgExportedV2,
        event: zxdg_exported_v2::Event,
        label: &String,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        let zxdg_exported_v2::Event::Handle { handle } = event else {
            panic!("unexpected event {event:?}");
        };
        seen.handles.insert(label.clone(), handle);
    }
}

impl wayland_client::Dispatch<ZxdgExportedV1, String> for Seen {
    fn event(
        seen: &mut Self,
        _exported: &ZxdgExportedV1,
        event: zxdg_exported_v1::Event,
        label: &String,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        let zxdg_exported_v1::Event::Handle { handle } = event else {
            panic!("unexpected event {event:?}");
        };
        seen.handles.insert(label.clone(), handle);
    }
}

impl wayland_client::Dispatch<ZxdgImportedV2, String> for Seen {
    fn event(
        seen: &mut Self,
        _imported: &ZxdgImportedV2,
        event: zxdg_imported_v2::Event,
        label: &String,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        assert!(matches!(event, zxdg_imported_v2::Event::Destroyed), "{event:?}");
        seen.destroyed.push(label.clone());
    }
}

impl wayland_client::Dispatch<ZxdgImportedV1, String> for Seen {
    fn event(
        seen: &mut Self,
        _imported: &ZxdgImportedV1,
        event: zxdg_imported_v1::Event,
        label: &String,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        assert!(matches!(event, zxdg_imported_v1::Event::Destroyed), "{event:?}");
        seen.destroyed.push(label.clone());
    }
}

delegate_noop!(Seen: WlCompositor);
delegate_noop!(Seen: WlSubcompositor);
delegate_noop!(Seen: WlSubsurface);
delegate_noop!(Seen: ZxdgExporterV2);
delegate_noop!(Seen: ZxdgImporterV2);
delegate_noop!(Seen: ZxdgExporterV1);
delegate_noop!(Seen: ZxdgImporterV1);
// The compositor never pings, and nothing is committed that would be configured.
delegate_noop!(Seen: ignore WlSurface);
delegate_noop!(Seen: ignore XdgWmBase);
delegate_noop!(Seen: ignore XdgSurface);
delegate_noop!(Seen: ignore XdgToplevel);

/// The globals a client binds.
struct Globals {
    compositor: WlCompositor,
    subcompositor: WlSubcompositor,
    wm_base: XdgWmBase,
    exporter_v2: ZxdgExporterV2,
    importer_v2: ZxdgImporterV2,
    exporter_v1: ZxdgExporterV1,
    importer_v1: ZxdgImporterV1,
}

/// A toplevel of a client.
struct Toplevel {
    surface: WlSurface,
    xdg_surface: XdgSurface,
    toplevel: XdgToplevel,
}

impl Toplevel {
    /// Destroys the toplevel, then its surface, as a toolkit closes a window.
    fn close(&self) {
        self.toplevel.destroy();
        self.xdg_surface.destroy();
        self.surface.destroy();
    }
}

/// One client: its connection and what it received.
struct Peer {
    client: Client,
    conn: Connection,
    queue: EventQueue<Seen>,
    qh: QueueHandle<Seen>,
    registry: WlRegistry,
    seen: Seen,
    globals: Option<Globals>,
}

impl Peer {
    fn new(client: Client, stream: UnixStream) -> Self {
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
            globals: None,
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

    /// The interfaces of the globals the client was told about, with their versions.
    fn interfaces(&self) -> HashMap<&str, u32> {
        self.seen
            .globals
            .iter()
            .map(|(_, interface, version)| (interface.as_str(), *version))
            .collect()
    }

    /// Binds the globals of [`Globals`], each at version 1.
    fn bind_globals(&mut self) {
        let name = |interface: &str| {
            self.seen
                .globals
                .iter()
                .find(|(_, other, _)| other == interface)
                .unwrap_or_else(|| panic!("{interface} is not listed"))
                .0
        };
        let (registry, qh) = (&self.registry, &self.qh);
        self.globals = Some(Globals {
            compositor: registry.bind(name("wl_compositor"), 1, qh, ()),
            subcompositor: registry.bind(name("wl_subcompositor"), 1, qh, ()),
            wm_base: registry.bind(name("xdg_wm_base"), 1, qh, ()),
            exporter_v2: registry.bind(name("zxdg_exporter_v2"), 1, qh, ()),
            importer_v2: registry.bind(name("zxdg_importer_v2"), 1, qh, ()),
            exporter_v1: registry.bind(name("zxdg_exporter_v1"), 1, qh, ()),
            importer_v1: registry.bind(name("zxdg_importer_v1"), 1, qh, ()),
        });
    }

    fn globals(&self) -> &Globals {
        self.globals.as_ref().expect("the globals are bound")
    }

    /// A surface without a role.
    fn surface(&self) -> WlSurface {
        self.globals().compositor.create_surface(&self.qh, ())
    }

    /// A toplevel, never committed.
    fn toplevel(&self) -> Toplevel {
        let surface = self.surface();
        let xdg_surface = self.globals().wm_base.get_xdg_surface(&surface, &self.qh, ());
        let toplevel = xdg_surface.get_toplevel(&self.qh, ());
        Toplevel {
            surface,
            xdg_surface,
            toplevel,
        }
    }

    /// A subsurface of `parent`, and its role object.
    fn subsurface(&self, parent: &WlSurface) -> (WlSurface, WlSubsurface) {
        let surface = self.surface();
        let subsurface = self
            .globals()
            .subcompositor
            .get_subsurface(&surface, parent, &self.qh, ());
        (surface, subsurface)
    }

    /// Exports `surface` through v2; its handle arrives as `label`.
    fn export_v2(&self, surface: &WlSurface, label: &str) -> ZxdgExportedV2 {
        self.globals()
            .exporter_v2
            .export_toplevel(surface, &self.qh, label.into())
    }

    /// Exports `surface` through v1; its handle arrives as `label`.
    fn export_v1(&self, surface: &WlSurface, label: &str) -> ZxdgExportedV1 {
        self.globals().exporter_v1.export(surface, &self.qh, label.into())
    }

    /// Imports `handle` through v2 as `label`.
    fn import_v2(&self, handle: &str, label: &str) -> ZxdgImportedV2 {
        self.globals()
            .importer_v2
            .import_toplevel(handle.into(), &self.qh, label.into())
    }

    /// Imports `handle` through v1 as `label`.
    fn import_v1(&self, handle: &str, label: &str) -> ZxdgImportedV1 {
        self.globals().importer_v1.import(handle.into(), &self.qh, label.into())
    }

    /// The handle the export `label` got.
    fn handle(&self, label: &str) -> String {
        self.seen
            .handles
            .get(label)
            .unwrap_or_else(|| panic!("no handle for {label}"))
            .clone()
    }

    /// The imports told that their handle died since the last call.
    fn destroyed(&mut self) -> Vec<String> {
        std::mem::take(&mut self.seen.destroyed)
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

/// A toplevel of `app` exported through v2, and its handle.
fn exported_window(harness: &mut Harness, app: &mut Peer) -> (Toplevel, ZxdgExportedV2, String) {
    let window = app.toplevel();
    let exported = app.export_v2(&window.surface, "window");
    app.sync(harness);
    let handle = app.handle("window");
    (window, exported, handle)
}

/*
 * Who sees it
 */

#[test]
fn every_client_sees_both_versions() {
    let mut harness = Harness::new();
    let regular = harness.app();
    let clients = [
        ClientState::with_role(ClientRole::Portal),
        ClientState::with_role(ClientRole::PortalDialog { dialog: 1 }),
        sandboxed(&regular.client),
    ];
    let mut peers = vec![regular];
    peers.extend(clients.into_iter().map(|data| harness.connect(data)));
    for peer in &peers {
        let interfaces = peer.interfaces();
        for interface in INTERFACES {
            assert_eq!(interfaces.get(interface), Some(&1), "{interface}");
        }
    }
}

/*
 * Exports
 */

#[test]
fn an_exported_toplevel_gets_a_handle_that_names_it() {
    let mut harness = Harness::new();
    let mut app = harness.app();
    let window = app.toplevel();
    let _v2 = app.export_v2(&window.surface, "v2");
    let _v1 = app.export_v1(&window.surface, "v1");
    app.sync(&mut harness);

    let (v2, v1) = (app.handle("v2"), app.handle("v1"));
    assert_ne!(v2, v1);
    let surface = harness.surface(&app, &window.surface);
    for handle in [&v2, &v1] {
        assert_eq!(handle.len(), HANDLE_LEN);
        assert_eq!(harness.resolve(handle), Some(surface.clone()));
    }
    for other in ["", "wayland:", &v2[1..], &v2.to_lowercase(), &format!("{v2} ")] {
        assert_eq!(harness.resolve(other), None, "{other:?}");
    }
}

#[test]
fn v2_exports_only_toplevels() {
    let mut harness = Harness::new();

    let mut app = harness.app();
    let surface = app.surface();
    app.export_v2(&surface, "roleless");
    assert_error(app.roundtrip(&mut harness), "zxdg_exporter_v2", 0);

    let mut app = harness.app();
    let window = app.toplevel();
    let (surface, _subsurface) = app.subsurface(&window.surface);
    app.export_v2(&surface, "subsurface");
    assert_error(app.roundtrip(&mut harness), "zxdg_exporter_v2", 0);

    // A surface keeps its role when its toplevel is destroyed, so a toolkit that exports a window
    // it is tearing down is not ended for it.
    let mut app = harness.app();
    let window = app.toplevel();
    window.toplevel.destroy();
    app.export_v2(&window.surface, "torn down");
    app.sync(&mut harness);
    let surface = harness.surface(&app, &window.surface);
    assert_eq!(harness.resolve(&app.handle("torn down")), Some(surface));
}

#[test]
fn v1_exports_any_surface_with_a_role() {
    let mut harness = Harness::new();

    let mut app = harness.app();
    let window = app.toplevel();
    let (surface, _subsurface) = app.subsurface(&window.surface);
    app.export_v1(&surface, "subsurface");
    app.sync(&mut harness);
    let surface = harness.surface(&app, &surface);
    assert_eq!(harness.resolve(&app.handle("subsurface")), Some(surface));

    let mut app = harness.app();
    let surface = app.surface();
    app.export_v1(&surface, "roleless");
    assert_error(app.roundtrip(&mut harness), "zxdg_exporter_v1", 0);
}

/*
 * Imports and parents
 */

#[test]
fn an_import_makes_a_toplevel_a_child_of_the_exported_one() {
    let mut harness = Harness::new();
    let mut app = harness.app();
    let (window, _exported, handle) = exported_window(&mut harness, &mut app);
    let parent = harness.surface(&app, &window.surface);

    let mut portal = harness.app();
    let imported = portal.import_v2(&handle, "import");
    let dialog = portal.toplevel();
    imported.set_parent_of(&dialog.surface);
    portal.sync(&mut harness);
    assert_eq!(harness.parent_of(&portal, &dialog.surface), Some(parent.clone()));
    assert_eq!(harness.parent_changes(), [harness.surface(&portal, &dialog.surface)]);

    // The same parent again changes nothing.
    imported.set_parent_of(&dialog.surface);
    portal.sync(&mut harness);
    assert!(harness.parent_changes().is_empty());

    // One import parents any number of toplevels.
    let second = portal.toplevel();
    imported.set_parent_of(&second.surface);
    portal.sync(&mut harness);
    assert_eq!(harness.parent_of(&portal, &second.surface), Some(parent));
    assert_eq!(harness.parent_changes(), [harness.surface(&portal, &second.surface)]);
    assert_eq!(portal.destroyed(), Vec::<String>::new());
}

#[test]
fn handles_work_across_versions() {
    let mut harness = Harness::new();
    let mut app = harness.app();
    let window = app.toplevel();
    app.export_v1(&window.surface, "old");
    app.export_v2(&window.surface, "new");
    app.sync(&mut harness);
    let parent = harness.surface(&app, &window.surface);

    let mut portal = harness.app();
    let (first, second) = (portal.toplevel(), portal.toplevel());
    portal.import_v2(&app.handle("old"), "v2").set_parent_of(&first.surface);
    portal
        .import_v1(&app.handle("new"), "v1")
        .set_parent_of(&second.surface);
    portal.sync(&mut harness);
    assert_eq!(harness.parent_of(&portal, &first.surface), Some(parent.clone()));
    assert_eq!(harness.parent_of(&portal, &second.surface), Some(parent));
    assert_eq!(portal.destroyed(), Vec::<String>::new());
}

#[test]
fn set_parent_of_takes_only_a_toplevel() {
    let mut harness = Harness::new();
    let mut app = harness.app();
    let (window, _exported, handle) = exported_window(&mut harness, &mut app);

    let mut portal = harness.app();
    let surface = portal.surface();
    portal.import_v2(&handle, "import").set_parent_of(&surface);
    assert_error(portal.roundtrip(&mut harness), "zxdg_imported_v2", 0);

    let mut portal = harness.app();
    let dialog = portal.toplevel();
    let (surface, _subsurface) = portal.subsurface(&dialog.surface);
    portal.import_v2(&handle, "import").set_parent_of(&surface);
    assert_error(portal.roundtrip(&mut harness), "zxdg_imported_v2", 0);

    let mut portal = harness.app();
    let surface = portal.surface();
    portal.import_v1(&handle, "import").set_parent_of(&surface);
    assert_error(portal.roundtrip(&mut harness), "zxdg_imported_v1", 0);

    // The exporter never noticed.
    app.sync(&mut harness);
    assert!(harness.resolve(&handle).is_some());
    assert!(harness.parent_of(&app, &window.surface).is_none());
}

#[test]
fn unknown_handles_are_destroyed_at_once() {
    let mut harness = Harness::new();
    let mut app = harness.app();
    let (_window, _exported, handle) = exported_window(&mut harness, &mut app);

    let mut portal = harness.app();
    let dialog = portal.toplevel();
    let long = "x".repeat(4000);
    let imports = [
        portal.import_v2("garbage", "garbage"),
        portal.import_v2("", "empty"),
        portal.import_v2(&handle[..HANDLE_LEN - 1], "prefix"),
        portal.import_v2(&handle.to_uppercase(), "upper case"),
        portal.import_v2(&long, "long"),
    ];
    let v1 = portal.import_v1("garbage", "v1");
    portal.sync(&mut harness);
    assert_eq!(
        portal.destroyed(),
        ["garbage", "empty", "prefix", "upper case", "long", "v1"]
    );

    // They are inert: parenting through them is no error and does nothing.
    for imported in &imports {
        imported.set_parent_of(&dialog.surface);
    }
    v1.set_parent_of(&dialog.surface);
    portal.sync(&mut harness);
    assert_eq!(harness.parent_of(&portal, &dialog.surface), None);
    assert!(harness.parent_changes().is_empty());
}

#[test]
fn a_later_parent_replaces_an_earlier_one() {
    let mut harness = Harness::new();
    let mut gimp = harness.app();
    let (_gimp_window, _gimp_export, gimp_handle) = exported_window(&mut harness, &mut gimp);
    let mut inkscape = harness.app();
    let (inkscape_window, inkscape_export, inkscape_handle) = exported_window(&mut harness, &mut inkscape);

    let mut portal = harness.app();
    let dialog = portal.toplevel();
    let first = portal.import_v2(&gimp_handle, "gimp");
    let second = portal.import_v2(&inkscape_handle, "inkscape");
    first.set_parent_of(&dialog.surface);
    second.set_parent_of(&dialog.surface);
    portal.sync(&mut harness);
    let inkscape_surface = harness.surface(&inkscape, &inkscape_window.surface);
    assert_eq!(harness.parent_of(&portal, &dialog.surface), Some(inkscape_surface));
    assert_eq!(harness.parent_changes().len(), 2);

    // The first import no longer holds the dialog.
    first.destroy();
    portal.sync(&mut harness);
    assert!(harness.parent_of(&portal, &dialog.surface).is_some());
    assert!(harness.parent_changes().is_empty());

    // The second does.
    inkscape_export.destroy();
    inkscape.sync(&mut harness);
    portal.sync(&mut harness);
    assert_eq!(portal.destroyed(), ["inkscape"]);
    assert_eq!(harness.parent_of(&portal, &dialog.surface), None);
    assert_eq!(harness.parent_changes(), [harness.surface(&portal, &dialog.surface)]);
}

#[test]
fn loops_and_parents_that_are_no_toplevel_are_ignored() {
    let mut harness = Harness::new();
    let mut gimp = harness.app();
    let (gimp_window, _gimp_export, gimp_handle) = exported_window(&mut harness, &mut gimp);
    let mut inkscape = harness.app();
    let (inkscape_window, _inkscape_export, inkscape_handle) = exported_window(&mut harness, &mut inkscape);
    let inkscape_surface = harness.surface(&inkscape, &inkscape_window.surface);

    // GIMP's window becomes a child of Inkscape's ...
    gimp.import_v2(&inkscape_handle, "inkscape")
        .set_parent_of(&gimp_window.surface);
    gimp.sync(&mut harness);
    assert_eq!(
        harness.parent_of(&gimp, &gimp_window.surface),
        Some(inkscape_surface.clone())
    );
    harness.parent_changes();

    // ... so Inkscape's cannot become a child of GIMP's, and no window its own child. Neither
    // client could have known: nothing happens, and neither is ended.
    inkscape
        .import_v2(&gimp_handle, "gimp")
        .set_parent_of(&inkscape_window.surface);
    inkscape.sync(&mut harness);
    gimp.import_v1(&gimp_handle, "own").set_parent_of(&gimp_window.surface);
    gimp.sync(&mut harness);
    assert_eq!(harness.parent_of(&inkscape, &inkscape_window.surface), None);
    assert_eq!(harness.parent_of(&gimp, &gimp_window.surface), Some(inkscape_surface));
    assert!(harness.parent_changes().is_empty());

    // A v1 export of a subsurface names a window, but is no parent.
    let mut app = harness.app();
    let window = app.toplevel();
    let (surface, _subsurface) = app.subsurface(&window.surface);
    app.export_v1(&surface, "subsurface");
    app.sync(&mut harness);
    let mut portal = harness.app();
    let dialog = portal.toplevel();
    portal
        .import_v2(&app.handle("subsurface"), "subsurface")
        .set_parent_of(&dialog.surface);
    portal.sync(&mut harness);
    assert_eq!(harness.parent_of(&portal, &dialog.surface), None);
    assert!(harness.parent_changes().is_empty());
}

/*
 * What goes away
 */

#[test]
fn unexporting_takes_the_parents_back() {
    let mut harness = Harness::new();
    let mut app = harness.app();
    let (_window, exported, handle) = exported_window(&mut harness, &mut app);

    let mut portal = harness.app();
    let dialog = portal.toplevel();
    let first = portal.import_v2(&handle, "first");
    let second = portal.import_v1(&handle, "second");
    first.set_parent_of(&dialog.surface);
    portal.sync(&mut harness);
    harness.parent_changes();

    exported.destroy();
    app.sync(&mut harness);
    assert_eq!(harness.resolve(&handle), None);
    assert_eq!(harness.parent_of(&portal, &dialog.surface), None);
    assert_eq!(harness.parent_changes(), [harness.surface(&portal, &dialog.surface)]);
    portal.sync(&mut harness);
    assert_eq!(portal.destroyed(), ["first", "second"]);

    // The imports are inert, and the handle is dead for new ones.
    first.set_parent_of(&dialog.surface);
    second.set_parent_of(&dialog.surface);
    first.destroy();
    second.destroy();
    portal.import_v2(&handle, "late");
    portal.sync(&mut harness);
    assert_eq!(portal.destroyed(), ["late"]);
    assert_eq!(harness.parent_of(&portal, &dialog.surface), None);
    assert!(harness.parent_changes().is_empty());
}

#[test]
fn destroying_an_import_takes_back_only_its_own_parents() {
    let mut harness = Harness::new();
    let mut app = harness.app();
    let (window, _exported, handle) = exported_window(&mut harness, &mut app);
    let parent = harness.surface(&app, &window.surface);

    let mut portal = harness.app();
    let (open, save) = (portal.toplevel(), portal.toplevel());
    let first = portal.import_v2(&handle, "first");
    let second = portal.import_v2(&handle, "second");
    first.set_parent_of(&open.surface);
    second.set_parent_of(&save.surface);
    portal.sync(&mut harness);
    harness.parent_changes();

    first.destroy();
    portal.sync(&mut harness);
    assert_eq!(harness.parent_of(&portal, &open.surface), None);
    assert_eq!(harness.parent_of(&portal, &save.surface), Some(parent.clone()));
    assert_eq!(harness.parent_changes(), [harness.surface(&portal, &open.surface)]);
    assert_eq!(harness.resolve(&handle), Some(parent));
    assert_eq!(portal.destroyed(), Vec::<String>::new());
}

#[test]
fn a_handle_dies_with_its_surface() {
    let mut harness = Harness::new();
    let mut app = harness.app();
    let (window, exported, handle) = exported_window(&mut harness, &mut app);
    let _second = app.export_v1(&window.surface, "second");
    app.sync(&mut harness);
    let second = app.handle("second");

    let mut portal = harness.app();
    let dialog = portal.toplevel();
    portal.import_v2(&handle, "first").set_parent_of(&dialog.surface);
    portal.import_v2(&second, "second");
    portal.sync(&mut harness);
    harness.parent_changes();

    // The window closes; the exports are still there.
    window.close();
    app.sync(&mut harness);
    assert_eq!(harness.resolve(&handle), None);
    assert_eq!(harness.resolve(&second), None);
    assert_eq!(harness.parent_of(&portal, &dialog.surface), None);
    assert_eq!(harness.parent_changes(), [harness.surface(&portal, &dialog.surface)]);
    portal.sync(&mut harness);
    let mut destroyed = portal.destroyed();
    destroyed.sort();
    assert_eq!(destroyed, ["first", "second"]);

    exported.destroy();
    app.sync(&mut harness);
    portal.sync(&mut harness);
    assert_eq!(portal.destroyed(), Vec::<String>::new());
}

#[test]
fn a_handle_dies_with_its_client() {
    let mut harness = Harness::new();
    let mut app = harness.app();
    let (_window, _exported, handle) = exported_window(&mut harness, &mut app);

    let mut portal = harness.app();
    let dialog = portal.toplevel();
    portal.import_v2(&handle, "import").set_parent_of(&dialog.surface);
    portal.sync(&mut harness);
    harness.parent_changes();

    let error = ServerProtocolError {
        code: 0,
        object_id: 1,
        object_interface: "wl_display".into(),
        message: "the test ends the client".into(),
    };
    app.client.kill(&harness.display.handle(), error);
    // wayland-server lets a killed client go on the next dispatch that reads a request, which the
    // portal's roundtrip sends. The event comes after the roundtrip's answer.
    portal.sync(&mut harness);
    assert_eq!(harness.resolve(&handle), None);
    assert_eq!(harness.parent_of(&portal, &dialog.surface), None);
    assert_eq!(harness.parent_changes(), [harness.surface(&portal, &dialog.surface)]);
    portal.sync(&mut harness);
    assert_eq!(portal.destroyed(), ["import"]);
}

#[test]
fn a_child_that_is_gone_is_left_alone() {
    let mut harness = Harness::new();
    let mut app = harness.app();
    let (_window, exported, handle) = exported_window(&mut harness, &mut app);

    let mut portal = harness.app();
    let (closed, torn_down) = (portal.toplevel(), portal.toplevel());
    let imported = portal.import_v2(&handle, "import");
    imported.set_parent_of(&closed.surface);
    imported.set_parent_of(&torn_down.surface);
    portal.sync(&mut harness);
    harness.parent_changes();

    // One dialog closes for good, the other only loses its toplevel (and with it its parent).
    closed.close();
    torn_down.toplevel.destroy();
    portal.sync(&mut harness);
    harness.parent_changes();

    exported.destroy();
    app.sync(&mut harness);
    portal.sync(&mut harness);
    assert_eq!(portal.destroyed(), ["import"]);
    assert_eq!(harness.parent_of(&portal, &torn_down.surface), None);
    assert!(harness.parent_changes().is_empty());
    imported.destroy();
    portal.sync(&mut harness);
}

#[test]
fn a_parent_the_child_was_given_since_is_kept() {
    let mut harness = Harness::new();
    let mut app = harness.app();
    let (_window, exported, handle) = exported_window(&mut harness, &mut app);

    let mut portal = harness.app();
    let (main, dialog) = (portal.toplevel(), portal.toplevel());
    let imported = portal.import_v2(&handle, "import");
    imported.set_parent_of(&dialog.surface);
    portal.sync(&mut harness);
    // The client gives the dialog a parent of its own.
    dialog.toplevel.set_parent(Some(&main.toplevel));
    portal.sync(&mut harness);
    let main_surface = harness.surface(&portal, &main.surface);
    assert_eq!(harness.parent_of(&portal, &dialog.surface), Some(main_surface.clone()));
    harness.parent_changes();

    imported.destroy();
    portal.sync(&mut harness);
    exported.destroy();
    app.sync(&mut harness);
    assert_eq!(harness.parent_of(&portal, &dialog.surface), Some(main_surface));
    assert!(harness.parent_changes().is_empty());
}
