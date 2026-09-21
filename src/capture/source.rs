//! ext-image-capture-source-v1: what a capture session captures.
//!
//! A client says what it wants captured by creating an `ext_image_capture_source_v1`, an opaque
//! object it then opens ext-image-copy-capture-v1 sessions on. Sources come from three factories:
//!
//! * `ext_output_image_capture_source_manager_v1.create_source(output)`: an output as it is shown
//!   (`grim -o`, the portal's monitor streams);
//! * `ext_foreign_toplevel_image_capture_source_manager_v1.create_source(handle)`: a window of the
//!   toplevel list ([`super::toplevels`]; `grim -T`, the portal's window streams);
//! * `skarn_portal_manager_v1.create_workspace_source`: every output at once, the portal's "All
//!   monitors", through [`init_source`].
//!
//! Every source object carries a [`CaptureSourceData`] whichever factory made it, so the capture
//! protocol reads what to capture back with [`CaptureSource::from_resource`] without caring where
//! the object came from. A source only names its target and keeps nothing alive: an output is
//! held weakly, a window by its identifier in the list. A source made from an object that was
//! already inert (the `wl_output` of an output that is gone, a toplevel handle the list closed)
//! is [`CaptureSource::Invalid`], and sessions on it stop at once. A target that goes away later
//! is the sessions' business: they keep a copy of the source rather than the object, since the
//! protocol lets a client destroy a source (or its manager) while its sessions go on. Destroying
//! either therefore needs no cleanup.
//!
//! # Who sees the managers
//!
//! Both managers are capture globals ([`CaptureGlobalData`]): the portal always sees them,
//! regular clients only under `[capture] clients = "unsandboxed"`, and sandboxed clients, dialog
//! clients and XWayland never. With the default policy a `wayland-info` started from a terminal
//! lists `ext_output_image_capture_source_manager_v1` and
//! `ext_foreign_toplevel_image_capture_source_manager_v1` (version 1 each); after a reload to
//! `clients = "portal"` the next one lists neither, while the toplevel list stays. Nothing is
//! removed or re-created for that: wayland-server asks the filter whenever it announces globals
//! to a new registry and on every bind, and the filter reads the policy cell the reload wrote.
//! A client that saw the managers before the reload keeps its (stale) listing, but binding one
//! afterwards is refused with a protocol error that disconnects it. Managers it had bound
//! already still make sources; a source captures nothing by itself, and the sessions opened on
//! it answer to the same policy.

use std::{fmt, sync::Arc};

use smithay::{
    output::{Output, WeakOutput},
    reexports::{
        wayland_protocols::ext::{
            foreign_toplevel_list::v1::server::ext_foreign_toplevel_handle_v1::ExtForeignToplevelHandleV1,
            image_capture_source::v1::server::{
                ext_foreign_toplevel_image_capture_source_manager_v1::{
                    self, ExtForeignToplevelImageCaptureSourceManagerV1,
                },
                ext_image_capture_source_v1::{self, ExtImageCaptureSourceV1},
                ext_output_image_capture_source_manager_v1::{self, ExtOutputImageCaptureSourceManagerV1},
            },
        },
        wayland_server::{
            protocol::wl_output::WlOutput, Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
        },
    },
    wayland::foreign_toplevel_list::ForeignToplevelHandle,
};
use tracing::debug;

use super::{
    policy::{CaptureGlobalData, PolicyCell},
    toplevels::ToplevelId,
    CaptureState,
};
use crate::{client::ClientState, state::Skarn};

/// Version of both source managers (the only one there is).
const VERSION: u32 = 1;

/// What a capture source shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CaptureSource {
    /// An output as it is shown. Held weakly: a source does not keep an unplugged output alive.
    Output(WeakOutput),
    /// A window of the toplevel list, by its identifier there.
    Toplevel(ToplevelId),
    /// Every output, composed in the global layout. Only
    /// `skarn_portal_manager_v1.create_workspace_source` makes one.
    // Made by the portal protocol, which does not exist yet.
    #[cfg_attr(not(test), allow(dead_code))]
    Workspace,
    /// Made from an inert object: the `wl_output` of an output that is gone, or a toplevel handle
    /// the list closed. Sessions on it are stopped at once.
    Invalid,
}

impl CaptureSource {
    /// What `source` shows; `None` for an object that is not one of Skarn's sources.
    // Read by the capture sessions, which do not exist yet.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn from_resource(source: &ExtImageCaptureSourceV1) -> Option<CaptureSource> {
        source.data::<CaptureSourceData>().map(|data| data.source.clone())
    }

    /// The source `create_source` makes of `output`: its output, unless that is gone.
    fn of_output(output: &WlOutput) -> CaptureSource {
        match Output::from_resource(output) {
            Some(output) => CaptureSource::Output(output.downgrade()),
            None => CaptureSource::Invalid,
        }
    }

    /// The source `create_source` makes of `handle`: its window, unless the list closed it.
    fn of_toplevel(handle: &ExtForeignToplevelHandleV1) -> CaptureSource {
        match ForeignToplevelHandle::from_resource(handle) {
            Some(handle) if !handle.is_closed() => CaptureSource::Toplevel(handle.identifier().into()),
            _ => CaptureSource::Invalid,
        }
    }
}

/// How a source is named in the log: `output DP-1`, `toplevel <identifier>`, `workspace` or
/// `invalid`.
impl fmt::Display for CaptureSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CaptureSource::Output(output) => match output.upgrade() {
                Some(output) => write!(f, "output {}", output.name()),
                None => f.write_str("output (removed)"),
            },
            CaptureSource::Toplevel(identifier) => write!(f, "toplevel {identifier}"),
            CaptureSource::Workspace => f.write_str("workspace"),
            CaptureSource::Invalid => f.write_str("invalid"),
        }
    }
}

/// User data of every `ext_image_capture_source_v1`, whichever factory created it. Only data,
/// so it is `Send + Sync` as user data must be; everything that changes lives in
/// [`CaptureState`].
#[derive(Debug)]
pub struct CaptureSourceData {
    /// What the source shows, fixed for the object's lifetime.
    pub source: CaptureSource,
}

/// Initialises `id`, a source created by a request of another protocol, as `source`. This is how
/// `skarn_portal_manager_v1.create_workspace_source` makes the workspace source: the `New` its
/// generated request carries names wayland-protocols' `ExtImageCaptureSourceV1`, the very type
/// Smithay re-exports, so it comes here unchanged.
pub fn init_source<D>(
    data_init: &mut DataInit<'_, D>,
    id: New<ExtImageCaptureSourceV1>,
    source: CaptureSource,
) -> ExtImageCaptureSourceV1
where
    D: Dispatch<ExtImageCaptureSourceV1, CaptureSourceData> + 'static,
{
    data_init.init(id, CaptureSourceData { source })
}

/// All the `Dispatch` / `GlobalDispatch` impls a compositor state needs for the capture sources
/// (provided by [`crate::delegate_capture_sources!`]).
pub trait CaptureSourceDispatch:
    GlobalDispatch<ExtOutputImageCaptureSourceManagerV1, CaptureGlobalData>
    + Dispatch<ExtOutputImageCaptureSourceManagerV1, ()>
    + GlobalDispatch<ExtForeignToplevelImageCaptureSourceManagerV1, CaptureGlobalData>
    + Dispatch<ExtForeignToplevelImageCaptureSourceManagerV1, ()>
    + Dispatch<ExtImageCaptureSourceV1, CaptureSourceData>
    + 'static
{
}

impl<D> CaptureSourceDispatch for D where
    D: GlobalDispatch<ExtOutputImageCaptureSourceManagerV1, CaptureGlobalData>
        + Dispatch<ExtOutputImageCaptureSourceManagerV1, ()>
        + GlobalDispatch<ExtForeignToplevelImageCaptureSourceManagerV1, CaptureGlobalData>
        + Dispatch<ExtForeignToplevelImageCaptureSourceManagerV1, ()>
        + Dispatch<ExtImageCaptureSourceV1, CaptureSourceData>
        + 'static
{
}

/// Creates both source manager globals, shown to whom `policy` allows at the time of asking.
pub fn create_globals<D: CaptureSourceDispatch>(dh: &DisplayHandle, policy: &Arc<PolicyCell>) {
    dh.create_global::<D, ExtOutputImageCaptureSourceManagerV1, _>(
        VERSION,
        CaptureGlobalData { policy: policy.clone() },
    );
    dh.create_global::<D, ExtForeignToplevelImageCaptureSourceManagerV1, _>(
        VERSION,
        CaptureGlobalData { policy: policy.clone() },
    );
}

/// Logs who bound a source manager `I`: the program behind a client that may capture is worth
/// knowing when something captures that should not.
fn bound<I: Resource>(client: &Client) {
    let program = client.get_data::<ClientState>().and_then(|state| state.program.as_deref());
    debug!(client = ?client.id(), program, interface = I::interface().name, "capture source manager bound");
}

/// Initialises a source one of the managers created for `client`.
fn create<D: CaptureSourceDispatch>(
    data_init: &mut DataInit<'_, D>,
    client: &Client,
    id: New<ExtImageCaptureSourceV1>,
    source: CaptureSource,
) {
    debug!(client = ?client.id(), %source, "capture source created");
    init_source(data_init, id, source);
}

/*
 * ext_output_image_capture_source_manager_v1
 */

impl<D: CaptureSourceDispatch> GlobalDispatch<ExtOutputImageCaptureSourceManagerV1, CaptureGlobalData, D>
    for CaptureState
{
    fn bind(
        _state: &mut D,
        _dh: &DisplayHandle,
        client: &Client,
        resource: New<ExtOutputImageCaptureSourceManagerV1>,
        _global_data: &CaptureGlobalData,
        data_init: &mut DataInit<'_, D>,
    ) {
        data_init.init(resource, ());
        bound::<ExtOutputImageCaptureSourceManagerV1>(client);
    }

    fn can_view(client: Client, global_data: &CaptureGlobalData) -> bool {
        global_data.can_view(&client)
    }
}

impl<D: CaptureSourceDispatch> Dispatch<ExtOutputImageCaptureSourceManagerV1, (), D> for CaptureState {
    fn request(
        _state: &mut D,
        client: &Client,
        _manager: &ExtOutputImageCaptureSourceManagerV1,
        request: ext_output_image_capture_source_manager_v1::Request,
        _data: &(),
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, D>,
    ) {
        match request {
            ext_output_image_capture_source_manager_v1::Request::CreateSource { source, output } => {
                create(data_init, client, source, CaptureSource::of_output(&output));
            }
            // The sources it made stay valid.
            ext_output_image_capture_source_manager_v1::Request::Destroy => {}
            _ => {}
        }
    }
}

/*
 * ext_foreign_toplevel_image_capture_source_manager_v1
 */

impl<D: CaptureSourceDispatch> GlobalDispatch<ExtForeignToplevelImageCaptureSourceManagerV1, CaptureGlobalData, D>
    for CaptureState
{
    fn bind(
        _state: &mut D,
        _dh: &DisplayHandle,
        client: &Client,
        resource: New<ExtForeignToplevelImageCaptureSourceManagerV1>,
        _global_data: &CaptureGlobalData,
        data_init: &mut DataInit<'_, D>,
    ) {
        data_init.init(resource, ());
        bound::<ExtForeignToplevelImageCaptureSourceManagerV1>(client);
    }

    fn can_view(client: Client, global_data: &CaptureGlobalData) -> bool {
        global_data.can_view(&client)
    }
}

impl<D: CaptureSourceDispatch> Dispatch<ExtForeignToplevelImageCaptureSourceManagerV1, (), D> for CaptureState {
    fn request(
        _state: &mut D,
        client: &Client,
        _manager: &ExtForeignToplevelImageCaptureSourceManagerV1,
        request: ext_foreign_toplevel_image_capture_source_manager_v1::Request,
        _data: &(),
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, D>,
    ) {
        match request {
            ext_foreign_toplevel_image_capture_source_manager_v1::Request::CreateSource {
                source,
                toplevel_handle,
            } => {
                create(data_init, client, source, CaptureSource::of_toplevel(&toplevel_handle));
            }
            // The sources it made stay valid.
            ext_foreign_toplevel_image_capture_source_manager_v1::Request::Destroy => {}
            _ => {}
        }
    }
}

/*
 * ext_image_capture_source_v1
 */

impl<D: CaptureSourceDispatch> Dispatch<ExtImageCaptureSourceV1, CaptureSourceData, D> for CaptureState {
    fn request(
        _state: &mut D,
        _client: &Client,
        _source: &ExtImageCaptureSourceV1,
        _request: ext_image_capture_source_v1::Request,
        _data: &CaptureSourceData,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, D>,
    ) {
        // `destroy` is the only request, and it leaves nothing to clean up: the sessions on the
        // source keep a copy of what it shows and go on.
    }
}

/// Delegates the dispatch of the capture source managers and the sources to [`CaptureState`].
#[macro_export]
macro_rules! delegate_capture_sources {
    ($ty: ty) => {
        ::smithay::reexports::wayland_server::delegate_global_dispatch!($ty: [
            ::smithay::reexports::wayland_protocols::ext::image_capture_source::v1::server::ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1: $crate::capture::policy::CaptureGlobalData
        ] => $crate::capture::CaptureState);
        ::smithay::reexports::wayland_server::delegate_dispatch!($ty: [
            ::smithay::reexports::wayland_protocols::ext::image_capture_source::v1::server::ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1: ()
        ] => $crate::capture::CaptureState);
        ::smithay::reexports::wayland_server::delegate_global_dispatch!($ty: [
            ::smithay::reexports::wayland_protocols::ext::image_capture_source::v1::server::ext_foreign_toplevel_image_capture_source_manager_v1::ExtForeignToplevelImageCaptureSourceManagerV1: $crate::capture::policy::CaptureGlobalData
        ] => $crate::capture::CaptureState);
        ::smithay::reexports::wayland_server::delegate_dispatch!($ty: [
            ::smithay::reexports::wayland_protocols::ext::image_capture_source::v1::server::ext_foreign_toplevel_image_capture_source_manager_v1::ExtForeignToplevelImageCaptureSourceManagerV1: ()
        ] => $crate::capture::CaptureState);
        ::smithay::reexports::wayland_server::delegate_dispatch!($ty: [
            ::smithay::reexports::wayland_protocols::ext::image_capture_source::v1::server::ext_image_capture_source_v1::ExtImageCaptureSourceV1: $crate::capture::source::CaptureSourceData
        ] => $crate::capture::CaptureState);
    };
}

crate::delegate_capture_sources!(Skarn);

#[cfg(test)]
mod tests {
    use std::{
        io::{ErrorKind, Read, Write},
        os::unix::net::UnixStream,
    };

    use skarn_protocols::portal::v1::server::skarn_portal_manager_v1::{self, SkarnPortalManagerV1};
    use smithay::{
        output::{Mode, PhysicalProperties, Subpixel},
        reexports::{
            wayland_protocols::ext::foreign_toplevel_list::v1::server::ext_foreign_toplevel_list_v1,
            wayland_server::{
                backend::{ClientData, GlobalId},
                protocol::{wl_registry, wl_surface::WlSurface},
                Display,
            },
        },
        wayland::{
            compositor::{CompositorClientState, CompositorHandler, CompositorState},
            foreign_toplevel_list::{ForeignToplevelListHandler, ForeignToplevelListState},
            output::OutputHandler,
            security_context::SecurityContext,
        },
    };

    use super::*;
    use crate::{
        capture::policy::CapturePolicy,
        client::{test_client, ClientRole, ForeignClientData},
    };

    const OUTPUT_MANAGER: &str = "ext_output_image_capture_source_manager_v1";
    const TOPLEVEL_MANAGER: &str = "ext_foreign_toplevel_image_capture_source_manager_v1";

    /// A compositor with nothing but what sources are made of: outputs, the toplevel list, the
    /// source managers and the portal manager's workspace source.
    struct TestState {
        toplevels: ForeignToplevelListState,
    }

    impl ForeignToplevelListHandler for TestState {
        fn foreign_toplevel_list_state(&mut self) -> &mut ForeignToplevelListState {
            &mut self.toplevels
        }
    }
    smithay::delegate_foreign_toplevel_list!(TestState);

    impl OutputHandler for TestState {}
    smithay::delegate_output!(TestState);

    /// Binding a `wl_output` reads the client's scale from its compositor state; nothing else of
    /// the compositor is used.
    impl CompositorHandler for TestState {
        fn compositor_state(&mut self) -> &mut CompositorState {
            unreachable!("these tests have no surfaces")
        }

        fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
            &client.get_data::<ClientState>().expect("a client with a ClientState").compositor_state
        }

        fn commit(&mut self, _surface: &WlSurface) {}
    }

    crate::delegate_capture_sources!(TestState);

    impl GlobalDispatch<SkarnPortalManagerV1, ()> for TestState {
        fn bind(
            _state: &mut Self,
            _dh: &DisplayHandle,
            _client: &Client,
            resource: New<SkarnPortalManagerV1>,
            _global_data: &(),
            data_init: &mut DataInit<'_, Self>,
        ) {
            data_init.init(resource, ());
        }
    }

    impl Dispatch<SkarnPortalManagerV1, ()> for TestState {
        fn request(
            _state: &mut Self,
            _client: &Client,
            _manager: &SkarnPortalManagerV1,
            request: skarn_portal_manager_v1::Request,
            _data: &(),
            _dh: &DisplayHandle,
            data_init: &mut DataInit<'_, Self>,
        ) {
            match request {
                // Exactly what the portal protocol does with the request.
                skarn_portal_manager_v1::Request::CreateWorkspaceSource { source } => {
                    crate::capture::init_source(data_init, source, crate::capture::CaptureSource::Workspace);
                }
                request => panic!("not used by these tests: {request:?}"),
            }
        }
    }

    /// A message on the wire: the object it is for, its opcode and its argument bytes.
    struct Message {
        object: u32,
        opcode: u16,
        args: Vec<u8>,
    }

    impl Message {
        fn args(&self) -> Args<'_> {
            Args(&self.args)
        }

        /// Whether this is the `wl_display.error` that ends a client killed by a protocol error.
        fn is_display_error(&self) -> bool {
            self.object == Wire::DISPLAY && self.opcode == Wire::ERROR
        }
    }

    /// Reads the arguments of a message in order.
    struct Args<'a>(&'a [u8]);

    impl Args<'_> {
        fn uint(&mut self) -> u32 {
            let (value, rest) = self.0.split_at(4);
            self.0 = rest;
            u32::from_ne_bytes(value.try_into().unwrap())
        }

        fn string(&mut self) -> String {
            // The length counts the terminating NUL; the bytes are padded to 32 bits.
            let len = self.uint() as usize;
            let (bytes, rest) = self.0.split_at(len.next_multiple_of(4));
            self.0 = rest;
            String::from_utf8(bytes[..len - 1].to_vec()).unwrap()
        }
    }

    /// An argument of a request.
    enum Arg<'a> {
        Uint(u32),
        Str(&'a str),
    }

    /// The client end of a connection, speaking the Wayland wire format itself: just enough to
    /// read the registry, bind globals and create sources, as the compositor crate has no client
    /// library.
    struct Wire {
        stream: UnixStream,
        /// The id the next object the client creates gets.
        next_id: u32,
        /// What was read but does not make a whole message yet.
        received: Vec<u8>,
    }

    impl Wire {
        /// The id of `wl_display`. wayland-server generates no code for it, hence its numbers:
        const DISPLAY: u32 = 1;
        /// `wl_display.get_registry`.
        const GET_REGISTRY: u16 = 1;
        /// The `wl_display.error` event.
        const ERROR: u16 = 0;
        /// The `wl_display.error.invalid_object` code.
        const INVALID_OBJECT: u32 = 0;

        fn new(stream: UnixStream) -> Self {
            stream.set_nonblocking(true).unwrap();
            Wire {
                stream,
                next_id: Self::DISPLAY + 1,
                received: Vec::new(),
            }
        }

        fn new_id(&mut self) -> u32 {
            self.next_id += 1;
            self.next_id - 1
        }

        fn send(&mut self, object: u32, opcode: u16, args: &[Arg<'_>]) {
            let mut body = Vec::new();
            for arg in args {
                match arg {
                    Arg::Uint(value) => body.extend(value.to_ne_bytes()),
                    Arg::Str(string) => {
                        body.extend((string.len() as u32 + 1).to_ne_bytes());
                        body.extend(string.as_bytes());
                        body.resize((body.len() + 1).next_multiple_of(4), 0);
                    }
                }
            }
            let size = 8 + body.len() as u32;
            let mut message = Vec::new();
            message.extend(object.to_ne_bytes());
            message.extend((size << 16 | u32::from(opcode)).to_ne_bytes());
            message.extend(body);
            self.stream.write_all(&message).unwrap();
        }

        /// Every whole message the compositor has sent so far.
        fn receive(&mut self) -> Vec<Message> {
            let mut chunk = [0; 4096];
            loop {
                match self.stream.read(&mut chunk) {
                    // The compositor hung up (after a protocol error).
                    Ok(0) => break,
                    Ok(len) => self.received.extend(&chunk[..len]),
                    Err(err) if err.kind() == ErrorKind::WouldBlock => break,
                    Err(err) => panic!("reading from the compositor: {err}"),
                }
            }
            let mut messages = Vec::new();
            while self.received.len() >= 8 {
                let word = |at: usize| u32::from_ne_bytes(self.received[at..at + 4].try_into().unwrap());
                let (object, header) = (word(0), word(4));
                let size = (header >> 16) as usize;
                if self.received.len() < size {
                    break;
                }
                let args = self.received[8..size].to_vec();
                self.received.drain(..size);
                messages.push(Message {
                    object,
                    opcode: header as u16,
                    args,
                });
            }
            messages
        }

        /// `wl_registry.bind` of the global `registry` announced for `interface`; returns the
        /// new object's id.
        fn bind(&mut self, registry: &Registry, interface: &str, version: u32) -> u32 {
            let id = self.new_id();
            let name = registry.name(interface);
            let args = [Arg::Uint(name), Arg::Str(interface), Arg::Uint(version), Arg::Uint(id)];
            self.send(registry.id, wl_registry::REQ_BIND_OPCODE, &args);
            id
        }
    }

    /// What a new registry announced: the (name, interface) of every global the client may see,
    /// which is what `wayland-info` lists.
    struct Registry {
        id: u32,
        globals: Vec<(u32, String)>,
    }

    impl Registry {
        fn lists(&self, interface: &str) -> bool {
            self.globals.iter().any(|(_, listed)| listed == interface)
        }

        fn name(&self, interface: &str) -> u32 {
            let global = self.globals.iter().find(|(_, listed)| listed == interface);
            global.unwrap_or_else(|| panic!("{interface} is not listed")).0
        }
    }

    /// A display serving [`TestState`], with the source managers filtered by a shared policy
    /// cell, as `CaptureState::new` creates them.
    struct Harness {
        display: Display<TestState>,
        state: TestState,
        policy: Arc<PolicyCell>,
    }

    impl Harness {
        fn new() -> Self {
            let display = Display::<TestState>::new().unwrap();
            let dh = display.handle();
            let policy = Arc::new(PolicyCell::new(CapturePolicy::default()));
            create_globals::<TestState>(&dh, &policy);
            dh.create_global::<TestState, SkarnPortalManagerV1, _>(1, ());
            let state = TestState {
                toplevels: ForeignToplevelListState::new::<TestState>(&dh),
            };
            Harness { display, state, policy }
        }

        /// A new client with `data`, and its end of the connection.
        fn connect(&mut self, data: impl ClientData + 'static) -> (Client, Wire) {
            let (client, stream) = test_client(&self.display, data);
            (client, Wire::new(stream))
        }

        /// An output named `name` with its `wl_output` global.
        fn output(&mut self, name: &str) -> (Output, GlobalId) {
            let physical = PhysicalProperties {
                size: (600, 340).into(),
                subpixel: Subpixel::Unknown,
                make: "Skarn".into(),
                model: "Test".into(),
            };
            let output = Output::new(name.into(), physical);
            let mode = Mode {
                size: (1920, 1080).into(),
                refresh: 60_000,
            };
            output.change_current_state(Some(mode), None, None, None);
            output.set_preferred(mode);
            let global = output.create_global::<TestState>(&self.display.handle());
            (output, global)
        }

        /// Lets the compositor handle what `wire` sent, and returns its answers.
        fn roundtrip(&mut self, wire: &mut Wire) -> Vec<Message> {
            self.display.dispatch_clients(&mut self.state).unwrap();
            self.display.flush_clients().unwrap();
            wire.receive()
        }

        /// The globals a new registry of `wire`'s client announces.
        fn registry(&mut self, wire: &mut Wire) -> Registry {
            let id = wire.new_id();
            wire.send(Wire::DISPLAY, Wire::GET_REGISTRY, &[Arg::Uint(id)]);
            let globals = self
                .roundtrip(wire)
                .into_iter()
                .filter(|message| message.object == id && message.opcode == wl_registry::EVT_GLOBAL_OPCODE)
                .map(|message| {
                    let mut args = message.args();
                    (args.uint(), args.string())
                })
                .collect();
            Registry { id, globals }
        }

        /// `create_source` on `manager` for the object `target`; returns the new source's id.
        fn create_source(&mut self, wire: &mut Wire, manager: u32, target: u32) -> u32 {
            let source = wire.new_id();
            // Both managers have the same request at the same opcode.
            let opcode = ext_output_image_capture_source_manager_v1::REQ_CREATE_SOURCE_OPCODE;
            wire.send(manager, opcode, &[Arg::Uint(source), Arg::Uint(target)]);
            let answer = self.roundtrip(wire);
            assert!(!answer.iter().any(Message::is_display_error), "create_source is no error");
            source
        }

        /// What the capture protocol reads from `client`'s source `id`.
        fn source(&self, client: &Client, id: u32) -> Option<CaptureSource> {
            let source = client
                .object_from_protocol_id::<ExtImageCaptureSourceV1>(&self.display.handle(), id)
                .expect("the source exists");
            CaptureSource::from_resource(&source)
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

    #[test]
    fn regular_clients_see_the_managers_until_the_policy_says_portal() {
        let mut harness = Harness::new();
        let (_regular, mut wire) = harness.connect(ClientState::default());
        let before = harness.registry(&mut wire);
        assert!(before.lists(OUTPUT_MANAGER) && before.lists(TOPLEVEL_MANAGER), "what wayland-info lists");

        // `clients = "portal"` from a config reload writes the cell and nothing else.
        harness.policy.set(CapturePolicy::Portal);
        let after = harness.registry(&mut wire);
        assert!(!after.lists(OUTPUT_MANAGER) && !after.lists(TOPLEVEL_MANAGER), "hidden at once");
        assert!(after.lists("skarn_portal_manager_v1"), "only the capture globals are hidden");
        let (_portal, mut portal_wire) = harness.connect(ClientState::with_role(ClientRole::Portal));
        let portal = harness.registry(&mut portal_wire);
        assert!(portal.lists(OUTPUT_MANAGER) && portal.lists(TOPLEVEL_MANAGER), "the portal always sees them");

        // The listing from before the reload is stale: binding from it is refused.
        wire.bind(&before, OUTPUT_MANAGER, 1);
        let answer = harness.roundtrip(&mut wire);
        let error = answer.iter().find(|message| message.is_display_error()).expect("the bind is refused");
        let mut args = error.args();
        let (_object, code) = (args.uint(), args.uint());
        assert_eq!(code, Wire::INVALID_OBJECT);

        // Back to "unsandboxed": the next client sees them again.
        harness.policy.set(CapturePolicy::Unsandboxed);
        let (_again, mut wire) = harness.connect(ClientState::default());
        let listed = harness.registry(&mut wire);
        assert!(listed.lists(OUTPUT_MANAGER) && listed.lists(TOPLEVEL_MANAGER));
    }

    #[test]
    fn sandboxed_dialog_and_xwayland_clients_never_see_the_managers() {
        let mut harness = Harness::new();
        let (regular, mut regular_wire) = harness.connect(ClientState::default());
        let names = harness.registry(&mut regular_wire);
        for policy in [CapturePolicy::Unsandboxed, CapturePolicy::Portal] {
            harness.policy.set(policy);
            let clients = [
                harness.connect(sandboxed(&regular)),
                harness.connect(ClientState::with_role(ClientRole::PortalDialog { dialog: 1 })),
                harness.connect(ForeignClientData),
            ];
            for (_client, mut wire) in clients {
                let registry = harness.registry(&mut wire);
                assert!(!registry.lists(OUTPUT_MANAGER) && !registry.lists(TOPLEVEL_MANAGER));
            }
        }

        // Nor can they bind one by guessing its name (global names are the same for everyone).
        let (_sandboxed, mut wire) = harness.connect(sandboxed(&regular));
        let registry = harness.registry(&mut wire);
        let guessed = Registry {
            id: registry.id,
            globals: names.globals,
        };
        wire.bind(&guessed, TOPLEVEL_MANAGER, 1);
        let answer = harness.roundtrip(&mut wire);
        assert!(answer.iter().any(Message::is_display_error));
    }

    #[test]
    fn an_output_source_names_the_output_weakly() {
        let mut harness = Harness::new();
        let (output, global) = harness.output("DP-1");
        let (client, mut wire) = harness.connect(ClientState::default());
        let registry = harness.registry(&mut wire);
        let wl_output = wire.bind(&registry, "wl_output", 4);
        let manager = wire.bind(&registry, OUTPUT_MANAGER, 1);
        harness.roundtrip(&mut wire);

        let early = harness.create_source(&mut wire, manager, wl_output);
        assert_eq!(harness.source(&client, early), Some(CaptureSource::Output(output.downgrade())));
        assert_eq!(harness.source(&client, early).unwrap().to_string(), "output DP-1");

        // The output is unplugged: its global goes, and nothing holds the output any more.
        harness.display.handle().remove_global::<TestState>(global);
        drop(output);
        harness.roundtrip(&mut wire);

        // The client's wl_output is inert now; a source made of it is too.
        let late = harness.create_source(&mut wire, manager, wl_output);
        assert_eq!(harness.source(&client, late), Some(CaptureSource::Invalid));
        // The earlier source still names the output, and whoever captures it finds it gone.
        let early = harness.source(&client, early).unwrap();
        assert!(matches!(&early, CaptureSource::Output(output) if output.upgrade().is_none()));
        assert_eq!(early.to_string(), "output (removed)");
    }

    #[test]
    fn a_toplevel_source_names_the_window_by_its_identifier() {
        let mut harness = Harness::new();
        let handle = harness
            .state
            .toplevels
            .new_toplevel::<TestState>("Editor", "org.example.Editor");
        let (client, mut wire) = harness.connect(ClientState::default());
        let registry = harness.registry(&mut wire);
        let list = wire.bind(&registry, "ext_foreign_toplevel_list_v1", 1);
        let manager = wire.bind(&registry, TOPLEVEL_MANAGER, 1);
        let toplevel = ext_foreign_toplevel_list_v1::EVT_TOPLEVEL_OPCODE;
        let listed = harness
            .roundtrip(&mut wire)
            .iter()
            .find(|message| message.object == list && message.opcode == toplevel)
            .expect("the list announces the window")
            .args()
            .uint();

        let identifier: ToplevelId = handle.identifier().into();
        let source = harness.create_source(&mut wire, manager, listed);
        assert_eq!(harness.source(&client, source), Some(CaptureSource::Toplevel(identifier.clone())));
        assert_eq!(
            harness.source(&client, source).unwrap().to_string(),
            format!("toplevel {identifier}")
        );

        // The window closes: the list sends `closed`, and the client's handle is inert.
        harness.state.toplevels.remove_toplevel(&handle);
        let late = harness.create_source(&mut wire, manager, listed);
        assert_eq!(harness.source(&client, late), Some(CaptureSource::Invalid));
        assert_eq!(harness.source(&client, late).unwrap().to_string(), "invalid");
        // The earlier source keeps the identifier, which no longer names a listed window.
        assert_eq!(harness.source(&client, source), Some(CaptureSource::Toplevel(identifier)));
    }

    #[test]
    fn the_portal_makes_the_workspace_source_through_init_source() {
        let mut harness = Harness::new();
        let (portal, mut wire) = harness.connect(ClientState::with_role(ClientRole::Portal));
        let registry = harness.registry(&mut wire);
        let manager = wire.bind(&registry, "skarn_portal_manager_v1", 1);
        let source = wire.new_id();
        let opcode = skarn_portal_manager_v1::REQ_CREATE_WORKSPACE_SOURCE_OPCODE;
        wire.send(manager, opcode, &[Arg::Uint(source)]);
        let answer = harness.roundtrip(&mut wire);
        assert!(!answer.iter().any(Message::is_display_error));

        assert_eq!(harness.source(&portal, source), Some(CaptureSource::Workspace));
        assert_eq!(CaptureSource::Workspace.to_string(), "workspace");
    }

    #[test]
    fn destroying_a_source_leaves_what_sessions_copied() {
        let mut harness = Harness::new();
        let (output, _global) = harness.output("HDMI-A-1");
        let (client, mut wire) = harness.connect(ClientState::default());
        let registry = harness.registry(&mut wire);
        let wl_output = wire.bind(&registry, "wl_output", 4);
        let manager = wire.bind(&registry, OUTPUT_MANAGER, 1);
        harness.roundtrip(&mut wire);
        let id = harness.create_source(&mut wire, manager, wl_output);
        let resource = client
            .object_from_protocol_id::<ExtImageCaptureSourceV1>(&harness.display.handle(), id)
            .unwrap();
        // What a session keeps.
        let copy = CaptureSource::from_resource(&resource).unwrap();

        // The client destroys the source, then the manager; neither is an error.
        wire.send(id, ext_image_capture_source_v1::REQ_DESTROY_OPCODE, &[]);
        let opcode = ext_output_image_capture_source_manager_v1::REQ_DESTROY_OPCODE;
        wire.send(manager, opcode, &[]);
        let answer = harness.roundtrip(&mut wire);
        assert!(!answer.iter().any(Message::is_display_error));
        assert!(!resource.is_alive());
        assert_eq!(copy, CaptureSource::Output(output.downgrade()));
    }
}
