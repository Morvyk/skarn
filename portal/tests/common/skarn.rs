//! A fake Skarn: a wayland-server display on a thread of the test, serving one end of a socket
//! pair with the globals the media thread binds, as Skarn serves the portal it spawned.
//!
//! The compositor is a stub in the manner of `protocols/tests/roundtrip.rs`: its outputs,
//! windows, identities and environment come from the test ([`Setup`], then [`FakeSkarn::with`]),
//! and it logs what the portal asks of it (binds with their versions, `ready`, queries) for the
//! test to check. Dropping it is Skarn exiting: the display goes, and with it the socket.

use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::Instant;

use calloop::channel::{self, Sender};
use calloop::generic::Generic;
use calloop::{EventLoop, Interest, Mode, PostAction};
use skarn_protocols::portal::v1::server::skarn_portal_manager_v1::{self, Capability, SkarnPortalManagerV1};
use wayland_protocols::ext::foreign_toplevel_list::v1::server::{
    ext_foreign_toplevel_handle_v1::{self, ExtForeignToplevelHandleV1},
    ext_foreign_toplevel_list_v1::{self, ExtForeignToplevelListV1},
};
use wayland_protocols::ext::image_capture_source::v1::server::{
    ext_foreign_toplevel_image_capture_source_manager_v1::{self, ExtForeignToplevelImageCaptureSourceManagerV1},
    ext_output_image_capture_source_manager_v1::{self, ExtOutputImageCaptureSourceManagerV1},
};
use wayland_protocols::ext::image_copy_capture::v1::server::ext_image_copy_capture_manager_v1::{
    self, ExtImageCopyCaptureManagerV1,
};
use wayland_protocols::wp::linux_dmabuf::zv1::server::zwp_linux_dmabuf_v1::{self, ZwpLinuxDmabufV1};
use wayland_protocols::xdg::xdg_output::zv1::server::{
    zxdg_output_manager_v1::{self, ZxdgOutputManagerV1},
    zxdg_output_v1::{self, ZxdgOutputV1},
};
use wayland_server::backend::{ClientData, ClientId, DisconnectReason, GlobalId};
use wayland_server::protocol::wl_output::{self, WlOutput};
use wayland_server::protocol::wl_shm::{self, WlShm};
use wayland_server::{Client, DataInit, Dispatch, Display, DisplayHandle, GlobalDispatch, New, Resource};

use super::PATIENCE;

/// One output of the fake Skarn.
#[derive(Clone, Debug)]
pub struct Output {
    pub name: String,
    pub description: String,
    pub position: (i32, i32),
    pub logical_size: (i32, i32),
    pub mode: (i32, i32),
    pub refresh_mhz: i32,
    pub scale: i32,
    /// `make`, `model` and `serial` for `output_identity`; `None` sends none.
    pub identity: Option<[String; 3]>,
}

impl Output {
    /// A 1920x1080 at 60 Hz output with scale 1 at `x`, 0.
    pub fn new(name: &str, x: i32, identity: Option<[&str; 3]>) -> Self {
        Output {
            name: name.into(),
            description: format!("Test Monitor ({name})"),
            position: (x, 0),
            logical_size: (1920, 1080),
            mode: (1920, 1080),
            refresh_mhz: 60_000,
            scale: 1,
            identity: identity.map(|identity| identity.map(String::from)),
        }
    }
}

/// One window of the fake Skarn.
#[derive(Clone, Debug)]
pub struct Window {
    pub identifier: String,
    pub app_id: String,
    pub title: String,
    /// The client area's logical size, what `query_toplevel` answers.
    pub size: (i32, i32),
}

impl Window {
    pub fn new(identifier: &str, app_id: &str, title: &str) -> Self {
        Window {
            identifier: identifier.into(),
            app_id: app_id.into(),
            title: title.into(),
            size: (1280, 800),
        }
    }
}

/// What the fake Skarn starts with.
#[derive(Clone, Debug)]
pub struct Setup {
    /// Whether it offers `skarn_portal_manager_v1` at all.
    pub portal_manager: bool,
    pub capabilities: Capability,
    pub outputs: Vec<Output>,
    pub windows: Vec<Window>,
    /// The first export batch, sent on every bind of the manager; `None` sends none.
    pub environment: Option<Vec<(String, String)>>,
}

impl Default for Setup {
    /// Skarn at M2: the manager without capabilities, a monitor with an EDID and one without,
    /// one window, and the variables of a first batch.
    fn default() -> Self {
        Setup {
            portal_manager: true,
            capabilities: Capability::empty(),
            outputs: vec![
                Output::new("DP-1", 0, Some(["DEL", "DELL U2723QE", "7XK2F83"])),
                Output::new("HDMI-A-1", 1920, None),
            ],
            windows: vec![Window::new("f3a9c0de5b7a4e1f", "org.gnome.Nautilus", "Home")],
            environment: Some(
                [
                    ("WAYLAND_DISPLAY", "wayland-1"),
                    ("XDG_CURRENT_DESKTOP", "skarn"),
                    ("XDG_SESSION_DESKTOP", "skarn"),
                    ("XDG_SESSION_TYPE", "wayland"),
                ]
                .map(|(name, value)| (name.to_owned(), value.to_owned()))
                .to_vec(),
            ),
        }
    }
}

/// The compositor's state, which [`FakeSkarn::with`] hands to the test on the server thread.
pub struct Skarn {
    setup: Setup,
    /// The globals of `setup.outputs`, by name.
    output_globals: Vec<(String, GlobalId)>,
    /// Every bound window handle, with its identifier.
    handles: Vec<(String, ExtForeignToplevelHandleV1)>,
    lists: Vec<ExtForeignToplevelListV1>,
    pub managers: Vec<SkarnPortalManagerV1>,
    log: Log,
}

type Log = Arc<Mutex<Vec<String>>>;

impl Skarn {
    fn log(&self, line: String) {
        self.log.lock().unwrap().push(line);
    }

    fn output(&self, name: &str) -> Option<&Output> {
        self.setup.outputs.iter().find(|output| output.name == name)
    }

    /// Plugs `output` in: its global, then its identity, in Skarn's order (the identity is
    /// sent once the output is fully set up).
    pub fn add_output(&mut self, dh: &DisplayHandle, output: Output) {
        let global = dh.create_global::<Skarn, WlOutput, String>(4, output.name.clone());
        self.output_globals.push((output.name.clone(), global));
        if let Some([make, model, serial]) = &output.identity {
            for manager in &self.managers {
                manager.output_identity(output.name.clone(), make.clone(), model.clone(), serial.clone());
            }
        }
        self.setup.outputs.push(output);
    }

    /// Unplugs output `name`.
    pub fn remove_output(&mut self, dh: &DisplayHandle, name: &str) {
        let index = self.output_globals.iter().position(|(known, _)| known == name).unwrap();
        let (_, global) = self.output_globals.remove(index);
        dh.remove_global::<Skarn>(global);
        self.setup.outputs.retain(|output| output.name != name);
    }

    /// Sends an identity for output `name`, which need not exist.
    pub fn send_identity(&mut self, name: &str, [make, model, serial]: [&str; 3]) {
        for manager in &self.managers {
            manager.output_identity(name.into(), make.into(), model.into(), serial.into());
        }
    }

    /// Opens `window` in every bound list.
    pub fn open_window(&mut self, dh: &DisplayHandle, window: Window) {
        for list in self.lists.clone() {
            self.announce(dh, &list, &window);
        }
        self.setup.windows.push(window);
    }

    /// Retitles window `identifier`.
    pub fn set_title(&mut self, identifier: &str, title: &str) {
        for (_, handle) in self.handles.iter().filter(|(known, _)| known == identifier) {
            handle.title(title.into());
            handle.done();
        }
        for window in self
            .setup
            .windows
            .iter_mut()
            .filter(|window| window.identifier == identifier)
        {
            window.title = title.into();
        }
    }

    /// Closes window `identifier`.
    pub fn close_window(&mut self, identifier: &str) {
        for (_, handle) in self.handles.iter().filter(|(known, _)| known == identifier) {
            handle.closed();
        }
        self.setup.windows.retain(|window| window.identifier != identifier);
    }

    /// Sends an export batch to every bound manager.
    pub fn export(&mut self, variables: &[(&str, &str)]) {
        for manager in &self.managers {
            for (name, value) in variables {
                manager.export_environment((*name).into(), (*value).into());
            }
            manager.export_environment_done();
        }
    }

    /// Creates the handle of `window` for `list`'s client and sends it with its properties.
    fn announce(&mut self, dh: &DisplayHandle, list: &ExtForeignToplevelListV1, window: &Window) {
        let Some(client) = list.client() else {
            return;
        };
        let handle = client
            .create_resource::<ExtForeignToplevelHandleV1, String, Skarn>(dh, list.version(), window.identifier.clone())
            .unwrap();
        list.toplevel(&handle);
        handle.identifier(window.identifier.clone());
        handle.app_id(window.app_id.clone());
        handle.title(window.title.clone());
        handle.done();
        self.handles.push((window.identifier.clone(), handle));
    }
}

/// Logs the portal's disconnection.
struct ClientLog(Log);

impl ClientData for ClientLog {
    fn disconnected(&self, _client_id: ClientId, _reason: DisconnectReason) {
        self.0.lock().unwrap().push("disconnected".into());
    }
}

type Action = Box<dyn FnOnce(&mut Skarn, &DisplayHandle) + Send>;

/// What the server thread's loop owns.
struct Server {
    display: Display<Skarn>,
    skarn: Skarn,
    /// Cleared when the test drops its [`FakeSkarn`].
    running: bool,
}

/// An action of the test, and where to say that it ran.
type Request = (Action, mpsc::SyncSender<()>);

/// The fake Skarn on its thread. Dropped, it exits.
pub struct FakeSkarn {
    /// Dropping it stops the thread: its loop sees the channel close, however early.
    actions: Option<Sender<Request>>,
    thread: Option<JoinHandle<()>>,
    log: Log,
}

impl FakeSkarn {
    /// Starts one with `setup` and returns the portal's end of its socket.
    pub fn start(setup: Setup) -> (FakeSkarn, UnixStream) {
        let (skarn_end, portal_end) = UnixStream::pair().unwrap();
        let log = Log::default();
        let (actions, receiver) = channel::channel::<Request>();
        let thread_log = log.clone();
        let thread = std::thread::Builder::new()
            .name("fake-skarn".into())
            .spawn(move || serve(setup, skarn_end, thread_log, receiver))
            .unwrap();
        let skarn = FakeSkarn {
            actions: Some(actions),
            thread: Some(thread),
            log,
        };
        (skarn, portal_end)
    }

    /// The default setup, with the portal's end as an fd for its stdin (`WAYLAND_SOCKET=0`).
    pub fn new() -> (FakeSkarn, OwnedFd) {
        let (skarn, portal_end) = FakeSkarn::start(Setup::default());
        (skarn, OwnedFd::from(portal_end))
    }

    /// Runs `action` on the server thread and returns once what it sent is on the socket.
    pub fn with(&self, action: impl FnOnce(&mut Skarn, &DisplayHandle) + Send + 'static) {
        let (done, finished) = mpsc::sync_channel(1);
        let actions = self.actions.as_ref().unwrap();
        actions.send((Box::new(action), done)).unwrap();
        finished
            .recv_timeout(PATIENCE)
            .expect("the fake Skarn did not run the action");
    }

    /// Everything the portal asked so far, in order.
    pub fn requests(&self) -> Vec<String> {
        self.log.lock().unwrap().clone()
    }

    /// How often the portal asked `line`.
    pub fn count(&self, line: &str) -> usize {
        self.requests().iter().filter(|request| *request == line).count()
    }

    /// Waits until the portal has asked `line`; fails when it disconnected first or never does.
    pub fn wait_for(&self, line: &str) -> Result<(), String> {
        let deadline = Instant::now() + PATIENCE;
        loop {
            let requests = self.requests();
            if requests.iter().any(|request| request == line) {
                return Ok(());
            }
            if requests.iter().any(|request| request == "disconnected") {
                return Err(format!("the portal disconnected without {line:?}: {requests:?}"));
            }
            if Instant::now() > deadline {
                return Err(format!("the portal never asked {line:?}: {requests:?}"));
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    /// Waits until the portal has bound the portal manager, which it does once its logging is up
    /// and its media thread runs.
    pub fn wait_bound(&self) -> Result<(), String> {
        self.wait_for("bind skarn_portal_manager_v1 1")
    }
}

impl Drop for FakeSkarn {
    fn drop(&mut self) {
        drop(self.actions.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// The server thread: the display, the globals of `setup`, and a loop serving the portal and
/// the test's actions until the test drops its end of `actions`. The display goes with the
/// thread, and the portal reads the end of its socket.
fn serve(setup: Setup, socket: UnixStream, log: Log, actions: channel::Channel<Request>) {
    let mut event_loop = EventLoop::<Server>::try_new().unwrap();
    let mut display = Display::<Skarn>::new().unwrap();
    let mut dh = display.handle();
    dh.insert_client(socket, Arc::new(ClientLog(log.clone()))).unwrap();

    dh.create_global::<Skarn, ZxdgOutputManagerV1, ()>(3, ());
    dh.create_global::<Skarn, WlShm, ()>(1, ());
    dh.create_global::<Skarn, ZwpLinuxDmabufV1, ()>(5, ());
    dh.create_global::<Skarn, ExtOutputImageCaptureSourceManagerV1, ()>(1, ());
    dh.create_global::<Skarn, ExtForeignToplevelImageCaptureSourceManagerV1, ()>(1, ());
    dh.create_global::<Skarn, ExtImageCopyCaptureManagerV1, ()>(1, ());
    dh.create_global::<Skarn, ExtForeignToplevelListV1, ()>(1, ());
    if setup.portal_manager {
        dh.create_global::<Skarn, SkarnPortalManagerV1, ()>(1, ());
    }
    let output_globals = setup
        .outputs
        .iter()
        .map(|output| {
            let global = dh.create_global::<Skarn, WlOutput, String>(4, output.name.clone());
            (output.name.clone(), global)
        })
        .collect();

    let handle = event_loop.handle();
    let fd = display.backend().poll_fd().try_clone_to_owned().unwrap();
    handle
        .insert_source(
            Generic::new(fd, Interest::READ, Mode::Level),
            |_, _, server: &mut Server| {
                server.display.dispatch_clients(&mut server.skarn)?;
                server.display.flush_clients()?;
                Ok(PostAction::Continue)
            },
        )
        .unwrap();
    handle
        .insert_source(actions, |event, _, server: &mut Server| match event {
            channel::Event::Msg((action, done)) => {
                action(&mut server.skarn, &server.display.handle());
                let _ = server.display.flush_clients();
                let _ = done.send(());
            }
            channel::Event::Closed => server.running = false,
        })
        .unwrap();

    let mut server = Server {
        display,
        skarn: Skarn {
            setup,
            output_globals,
            handles: Vec::new(),
            lists: Vec::new(),
            managers: Vec::new(),
            log,
        },
        running: true,
    };
    while server.running {
        event_loop.dispatch(None, &mut server).unwrap();
        let _ = server.display.flush_clients();
    }
}

/// Binds that need nothing but the log.
macro_rules! plain_global {
    ($interface:ty) => {
        impl GlobalDispatch<$interface, ()> for Skarn {
            fn bind(
                state: &mut Skarn,
                _dh: &DisplayHandle,
                _client: &Client,
                resource: New<$interface>,
                _data: &(),
                data_init: &mut DataInit<'_, Skarn>,
            ) {
                let resource = data_init.init(resource, ());
                state.log(format!(
                    "bind {} {}",
                    <$interface>::interface().name,
                    resource.version()
                ));
            }
        }
    };
}

plain_global!(ZxdgOutputManagerV1);
plain_global!(ZwpLinuxDmabufV1);
plain_global!(ExtOutputImageCaptureSourceManagerV1);
plain_global!(ExtForeignToplevelImageCaptureSourceManagerV1);
plain_global!(ExtImageCopyCaptureManagerV1);

/// Requests the media thread does not make yet: logged, and, for their new objects, fatal to
/// the stub.
macro_rules! unexpected_requests {
    ($interface:ty, $module:ident) => {
        impl Dispatch<$interface, ()> for Skarn {
            fn request(
                state: &mut Skarn,
                _client: &Client,
                _resource: &$interface,
                request: $module::Request,
                _data: &(),
                _dh: &DisplayHandle,
                _data_init: &mut DataInit<'_, Skarn>,
            ) {
                match request {
                    $module::Request::Destroy => state.log(format!("{}.destroy", <$interface>::interface().name)),
                    request => panic!("the fake Skarn does not implement {request:?}"),
                }
            }
        }
    };
}

unexpected_requests!(ZwpLinuxDmabufV1, zwp_linux_dmabuf_v1);
unexpected_requests!(
    ExtOutputImageCaptureSourceManagerV1,
    ext_output_image_capture_source_manager_v1
);
unexpected_requests!(
    ExtForeignToplevelImageCaptureSourceManagerV1,
    ext_foreign_toplevel_image_capture_source_manager_v1
);
unexpected_requests!(ExtImageCopyCaptureManagerV1, ext_image_copy_capture_manager_v1);

impl GlobalDispatch<WlShm, ()> for Skarn {
    fn bind(
        state: &mut Skarn,
        _dh: &DisplayHandle,
        _client: &Client,
        resource: New<WlShm>,
        _data: &(),
        data_init: &mut DataInit<'_, Skarn>,
    ) {
        let shm = data_init.init(resource, ());
        shm.format(wl_shm::Format::Argb8888);
        shm.format(wl_shm::Format::Xrgb8888);
        state.log(format!("bind wl_shm {}", shm.version()));
    }
}

impl Dispatch<WlShm, ()> for Skarn {
    fn request(
        _state: &mut Skarn,
        _client: &Client,
        _shm: &WlShm,
        request: wl_shm::Request,
        _data: &(),
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, Skarn>,
    ) {
        panic!("the fake Skarn does not implement {request:?}");
    }
}

/// The global data is the output's name.
impl GlobalDispatch<WlOutput, String> for Skarn {
    fn bind(
        state: &mut Skarn,
        _dh: &DisplayHandle,
        _client: &Client,
        resource: New<WlOutput>,
        name: &String,
        data_init: &mut DataInit<'_, Skarn>,
    ) {
        let output = data_init.init(resource, name.clone());
        state.log(format!("bind wl_output {} {name}", output.version()));
        let Some(spec) = state.output(name) else {
            return;
        };
        output.geometry(
            spec.position.0,
            spec.position.1,
            600,
            340,
            wl_output::Subpixel::Unknown,
            "Test".into(),
            "Monitor".into(),
            wl_output::Transform::Normal,
        );
        output.mode(
            wl_output::Mode::Current | wl_output::Mode::Preferred,
            spec.mode.0,
            spec.mode.1,
            spec.refresh_mhz,
        );
        output.scale(spec.scale);
        output.name(spec.name.clone());
        output.description(spec.description.clone());
        output.done();
    }
}

impl Dispatch<WlOutput, String> for Skarn {
    fn request(
        state: &mut Skarn,
        _client: &Client,
        _output: &WlOutput,
        request: wl_output::Request,
        name: &String,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, Skarn>,
    ) {
        if let wl_output::Request::Release = request {
            state.log(format!("wl_output.release {name}"));
        }
    }
}

impl Dispatch<ZxdgOutputManagerV1, ()> for Skarn {
    fn request(
        state: &mut Skarn,
        _client: &Client,
        _manager: &ZxdgOutputManagerV1,
        request: zxdg_output_manager_v1::Request,
        _data: &(),
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, Skarn>,
    ) {
        match request {
            zxdg_output_manager_v1::Request::GetXdgOutput { id, output } => {
                let name = output.data::<String>().cloned().unwrap_or_default();
                let xdg_output = data_init.init(id, name.clone());
                if let Some(spec) = state.output(&name) {
                    xdg_output.logical_position(spec.position.0, spec.position.1);
                    xdg_output.logical_size(spec.logical_size.0, spec.logical_size.1);
                    xdg_output.name(spec.name.clone());
                    xdg_output.description(spec.description.clone());
                    // Version 3: wl_output.done closes the batch.
                    output.done();
                }
            }
            zxdg_output_manager_v1::Request::Destroy => {}
            _ => {}
        }
    }
}

impl Dispatch<ZxdgOutputV1, String> for Skarn {
    fn request(
        state: &mut Skarn,
        _client: &Client,
        _output: &ZxdgOutputV1,
        request: zxdg_output_v1::Request,
        name: &String,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, Skarn>,
    ) {
        if let zxdg_output_v1::Request::Destroy = request {
            state.log(format!("zxdg_output_v1.destroy {name}"));
        }
    }
}

impl GlobalDispatch<ExtForeignToplevelListV1, ()> for Skarn {
    fn bind(
        state: &mut Skarn,
        dh: &DisplayHandle,
        _client: &Client,
        resource: New<ExtForeignToplevelListV1>,
        _data: &(),
        data_init: &mut DataInit<'_, Skarn>,
    ) {
        let list = data_init.init(resource, ());
        state.log(format!("bind ext_foreign_toplevel_list_v1 {}", list.version()));
        for window in state.setup.windows.clone() {
            state.announce(dh, &list, &window);
        }
        state.lists.push(list);
    }
}

impl Dispatch<ExtForeignToplevelListV1, ()> for Skarn {
    fn request(
        state: &mut Skarn,
        _client: &Client,
        list: &ExtForeignToplevelListV1,
        request: ext_foreign_toplevel_list_v1::Request,
        _data: &(),
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, Skarn>,
    ) {
        match request {
            ext_foreign_toplevel_list_v1::Request::Stop => list.finished(),
            ext_foreign_toplevel_list_v1::Request::Destroy => state.lists.retain(|known| known != list),
            _ => {}
        }
    }
}

/// The data is the window's identifier.
impl Dispatch<ExtForeignToplevelHandleV1, String> for Skarn {
    fn request(
        state: &mut Skarn,
        _client: &Client,
        handle: &ExtForeignToplevelHandleV1,
        request: ext_foreign_toplevel_handle_v1::Request,
        identifier: &String,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, Skarn>,
    ) {
        if let ext_foreign_toplevel_handle_v1::Request::Destroy = request {
            state.handles.retain(|(_, known)| known != handle);
            state.log(format!("ext_foreign_toplevel_handle_v1.destroy {identifier}"));
        }
    }
}

impl GlobalDispatch<SkarnPortalManagerV1, ()> for Skarn {
    fn bind(
        state: &mut Skarn,
        _dh: &DisplayHandle,
        _client: &Client,
        resource: New<SkarnPortalManagerV1>,
        _data: &(),
        data_init: &mut DataInit<'_, Skarn>,
    ) {
        let manager = data_init.init(resource, ());
        state.log(format!("bind skarn_portal_manager_v1 {}", manager.version()));
        // The order the protocol promises: capabilities, the identities, the first batch.
        manager.capabilities(state.setup.capabilities);
        for output in &state.setup.outputs {
            if let Some([make, model, serial]) = &output.identity {
                manager.output_identity(output.name.clone(), make.clone(), model.clone(), serial.clone());
            }
        }
        if let Some(environment) = &state.setup.environment {
            for (name, value) in environment {
                manager.export_environment(name.clone(), value.clone());
            }
            manager.export_environment_done();
        }
        state.managers.push(manager);
    }
}

impl Dispatch<SkarnPortalManagerV1, ()> for Skarn {
    fn request(
        state: &mut Skarn,
        _client: &Client,
        manager: &SkarnPortalManagerV1,
        request: skarn_portal_manager_v1::Request,
        _data: &(),
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, Skarn>,
    ) {
        use skarn_portal_manager_v1::Request;
        match request {
            Request::Ready => {
                // As Skarn does: a second ready is a protocol error.
                if state.requests_contain("ready") {
                    manager.post_error(skarn_portal_manager_v1::Error::AlreadyReady, "ready was sent twice");
                }
                state.log("ready".into());
            }
            Request::QueryToplevel { identifier } => {
                let size = state
                    .setup
                    .windows
                    .iter()
                    .find(|window| window.identifier == identifier)
                    .map_or((0, 0), |window| window.size);
                state.log(format!("query_toplevel {identifier}"));
                manager.toplevel_info(identifier, size.0, size.1);
            }
            Request::Destroy => state.log("skarn_portal_manager_v1.destroy".into()),
            request => panic!("the fake Skarn does not implement {request:?}"),
        }
    }
}

impl Skarn {
    fn requests_contain(&self, line: &str) -> bool {
        self.log.lock().unwrap().iter().any(|request| request == line)
    }
}
