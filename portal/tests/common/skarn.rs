//! A fake Skarn: a wayland-server display on a thread of the test, serving one end of a socket
//! pair with the globals the media thread binds, as Skarn serves the portal it spawned.
//!
//! The compositor is a stub in the manner of `protocols/tests/roundtrip.rs`: its outputs,
//! windows, identities and environment come from the test ([`Setup`], then [`FakeSkarn::with`]),
//! and it logs what the portal asks of it (binds with their versions, `ready`, queries, capture
//! requests) for the test to check. Dropping it is Skarn exiting: the display goes, and with it
//! the socket.
//!
//! Captures behave as Skarn's do. Every source has an image of its own (a gradient, see
//! [`pattern`]) that the test paints on ([`Skarn::paint`]), which a new session of it starts
//! from. A session's first frame is answered at once and whole, later ones only once the source
//! changed, whatever the client says its buffer lacks; a frame writes into the client's buffer
//! only what the client said the buffer lacks and what changed since the previous frame, so a
//! client that keeps its damage wrong ends up with wrong pixels. The test can also answer frames
//! itself, fail them, stop sessions and resize sources.
//!
//! Screencast pickers are answered as [`Skarn::picker_answer`] says: by default as Skarn
//! without a picker answers them, `cancelled(unavailable)`; the requests that described them are
//! logged. With [`Setup::screenshots`] the fake offers `skarn_screenshot_manager_v1` as well: its
//! screenshot pickers are answered like screencast pickers, and its colour pickers as
//! [`Skarn::color_answer`] says, by default `cancelled(unavailable)`. The all-outputs source of
//! `skarn_portal_manager_v1.create_all_outputs_source` is the source [`ALL_OUTPUTS`]: with the
//! `all_outputs_source` capability it is as big as Skarn makes it, the outputs' bounding box at
//! their largest scale; without, it is inert, as Skarn's is, and its sessions stop at once.
//!
//! With [`Setup::notifier`] it offers `skarn_notifier_v1` too: the test sends notifications
//! ([`Skarn::notify`]), numbered per bound object from 1 as Skarn numbers them, and the portal's
//! answers are logged (`sent N`, `failed N reason`).
//!
//! With [`Setup::remote_desktop`] it offers `skarn_remote_desktop_manager_v1`: a remote session
//! is answered as [`Skarn::remote_answer`] says, by default `denied(unavailable)`, as Skarn
//! without an output answers; every input request of one is logged (`remote …`), whatever it
//! was answered, and a `connect_eis` of an allowed one gets a socket while
//! [`Skarn::remote_eis`] is set, whose other end the fake keeps and writes to
//! ([`Skarn::eis_write`]). The test ends the allowed sessions as the user does
//! ([`Skarn::close_remotes`]).
//!
//! Global shortcuts are grabbed and the shortcuts dialog answered as Skarn at M4.3 does, by a
//! stand-in for its rules: without the `shortcuts` capability every grab is
//! `rejected(unavailable)` and every dialog `cancelled(unavailable)`; with it, a grab is
//! registered with the trigger's canonical form, or rejected when the trigger does not parse,
//! lacks Super, Ctrl or Alt (on a key that types), is [`Skarn::reserved`] for Skarn's bindings
//! or taken by another grab. The test presses and releases triggers ([`Skarn::press`],
//! [`Skarn::release`]), reserves a trigger as a configuration reload does ([`Skarn::reserve`]),
//! and can hold the answers back ([`Skarn::answer_grabs`], then
//! [`Skarn::answer_waiting_grabs`]). Dialogs are answered as [`Skarn::dialog_answer`] says; the
//! requests that described them are logged.
//!
//! Dialog clients are taken as Skarn takes them: the socket must be a connected unix socket
//! (else `invalid_socket`), and becomes a client of the display. With the `dialog_clients`
//! capability the parent is the window [`Skarn::dialog_parents`] names, and the test closes it
//! ([`Skarn::close_dialog_parents`]); without, the answer is `parent(0, "")`, as Skarn's before
//! it parents dialogs.
//!
//! The pointer is followed as Skarn follows it for cursor sessions, on the seat's pointer: the
//! test says where it is over a source, or that it left ([`Skarn::point`]), and what it looks
//! like ([`Skarn::set_pointer_image`]). A cursor session hears `enter`, `position` and `leave`;
//! its capture session has the image's size and ARGB8888 only, and delivers a frame only while
//! the pointer is inside, its first at once and later ones when the image changed, each after
//! the image's `hotspot` when the portal does not know it. Destroying a cursor session stops its
//! capture session.
//!
//! Buffers are shm buffers or dma-bufs imported through `zwp_linux_buffer_params_v1.create`,
//! which the fake answers with `created`, or with `failed` while [`Skarn::fail_imports`] is set.
//! The tests' dma-bufs are memfds from a stand-in GPU (`gpu.rs`), which the fake writes like shm
//! buffers, at their planes' offsets and strides; a real one cannot be written, and is left as
//! it is.

use std::collections::HashMap;
use std::fs::File;
use std::io::Write;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::fs::FileExt;
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use calloop::channel::{self, Sender};
use calloop::generic::Generic;
use calloop::{EventLoop, Interest, Mode, PostAction};
use skarn_protocols::portal::v1::server::skarn_color_picker_v1::{self, SkarnColorPickerV1};
use skarn_protocols::portal::v1::server::skarn_notifier_v1::{self, SkarnNotifierV1};
use skarn_protocols::portal::v1::server::skarn_portal_dialog_v1::{self, SkarnPortalDialogV1};
use skarn_protocols::portal::v1::server::skarn_portal_manager_v1::{
    self, Capability, DialogFlags, SkarnPortalManagerV1,
};
use skarn_protocols::portal::v1::server::skarn_remote_desktop_manager_v1::{
    self, Device, SkarnRemoteDesktopManagerV1,
};
use skarn_protocols::portal::v1::server::skarn_remote_session_v1::{self, DenyReason, SkarnRemoteSessionV1};
use skarn_protocols::portal::v1::server::skarn_screencast_picker_v1::{self, CancelReason, SkarnScreencastPickerV1};
use skarn_protocols::portal::v1::server::skarn_screenshot_manager_v1::{self, SkarnScreenshotManagerV1};
use skarn_protocols::portal::v1::server::skarn_shortcut_v1::{self, RejectReason, SkarnShortcutV1};
use skarn_protocols::portal::v1::server::skarn_shortcuts_dialog_v1::{self, RowFlags, SkarnShortcutsDialogV1};
use wayland_protocols::ext::foreign_toplevel_list::v1::server::{
    ext_foreign_toplevel_handle_v1::{self, ExtForeignToplevelHandleV1},
    ext_foreign_toplevel_list_v1::{self, ExtForeignToplevelListV1},
};
use wayland_protocols::ext::image_capture_source::v1::server::{
    ext_foreign_toplevel_image_capture_source_manager_v1::{self, ExtForeignToplevelImageCaptureSourceManagerV1},
    ext_image_capture_source_v1::{self, ExtImageCaptureSourceV1},
    ext_output_image_capture_source_manager_v1::{self, ExtOutputImageCaptureSourceManagerV1},
};
use wayland_protocols::ext::image_copy_capture::v1::server::{
    ext_image_copy_capture_cursor_session_v1::{self, ExtImageCopyCaptureCursorSessionV1},
    ext_image_copy_capture_frame_v1::{self, ExtImageCopyCaptureFrameV1, FailureReason},
    ext_image_copy_capture_manager_v1::{self, ExtImageCopyCaptureManagerV1},
    ext_image_copy_capture_session_v1::{self, ExtImageCopyCaptureSessionV1},
};
use wayland_protocols::wp::linux_dmabuf::zv1::server::zwp_linux_buffer_params_v1::{self, ZwpLinuxBufferParamsV1};
use wayland_protocols::wp::linux_dmabuf::zv1::server::zwp_linux_dmabuf_v1::{self, ZwpLinuxDmabufV1};
use wayland_protocols::xdg::xdg_output::zv1::server::{
    zxdg_output_manager_v1::{self, ZxdgOutputManagerV1},
    zxdg_output_v1::{self, ZxdgOutputV1},
};
use wayland_server::backend::{ClientData, ClientId, DisconnectReason, GlobalId};
use wayland_server::protocol::wl_buffer::{self, WlBuffer};
use wayland_server::protocol::wl_output::{self, WlOutput};
use wayland_server::protocol::wl_pointer::{self, WlPointer};
use wayland_server::protocol::wl_seat::{self, WlSeat};
use wayland_server::protocol::wl_shm::{self, WlShm};
use wayland_server::protocol::wl_shm_pool::{self, WlShmPool};
use wayland_server::{Client, DataInit, Dispatch, Display, DisplayHandle, GlobalDispatch, New, Resource, WEnum};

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
    /// The scale of the output it is on: its captures are `size` times this.
    pub scale: i32,
}

impl Window {
    pub fn new(identifier: &str, app_id: &str, title: &str) -> Self {
        Window {
            identifier: identifier.into(),
            app_id: app_id.into(),
            title: title.into(),
            size: (1280, 800),
            scale: 1,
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
    /// The `dmabuf_device` of every session.
    pub dmabuf_device: u64,
    /// The dma-buf formats of every session, with their modifiers.
    pub dmabuf_formats: Vec<(u32, Vec<u64>)>,
    /// Whether it offers a seat, which has a pointer.
    pub seat: bool,
    /// Whether it offers `skarn_screenshot_manager_v1`, as Skarn with screenshots does.
    pub screenshots: bool,
    /// Whether it offers `skarn_notifier_v1`, as Skarn that sends notifications does.
    pub notifier: bool,
    /// Whether it offers `skarn_remote_desktop_manager_v1`, as Skarn with remote control does.
    pub remote_desktop: bool,
}

/// What the pointer looks like: its image, `0xAARRGGBB` premultiplied for every pixel, row
/// after row, and where its hotspot is in it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PointerImage {
    pub size: (i32, i32),
    pub hotspot: (i32, i32),
    pub pixels: Vec<u32>,
}

impl PointerImage {
    /// A triangle of `color` (`0xRRGGBB`, opaque) over transparency, pointing up and left, with
    /// its hotspot at `hotspot`.
    pub fn arrow(size: (i32, i32), hotspot: (i32, i32), color: u32) -> Self {
        let mut pixels = Vec::new();
        for y in 0..size.1 {
            for x in 0..size.0 {
                pixels.push(if x <= y { 0xff00_0000 | color } else { 0 });
            }
        }
        PointerImage { size, hotspot, pixels }
    }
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
            dmabuf_device: RENDER_NODE,
            dmabuf_formats: DMABUF_FORMATS
                .iter()
                .map(|(fourcc, modifiers)| (*fourcc, modifiers.to_vec()))
                .collect(),
            seat: true,
            screenshots: false,
            notifier: false,
            remote_desktop: false,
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
    /// Every capture session the portal created and has not destroyed.
    sessions: Vec<CaptureSession>,
    last_session: u64,
    /// What the sources painted on show, by name: a new session of one starts from there.
    images: HashMap<String, Vec<u32>>,
    /// Answer captures by themselves, as Skarn does: the first at once, later ones when the
    /// source changed. Off, only [`Skarn::deliver`] answers them.
    pub answer_captures: bool,
    /// Send no constraints to new sessions.
    pub withhold_constraints: bool,
    /// Answer dma-buf imports with `failed`.
    pub fail_imports: bool,
    /// How screencast pickers are answered when shown.
    pub picker_answer: PickerAnswer,
    /// The pickers shown and not answered ([`PickerAnswer::Wait`]).
    pickers: Vec<SkarnScreencastPickerV1>,
    /// How colour pickers are answered when asked for.
    pub color_answer: ColorAnswer,
    /// The colour pickers asked for and not answered ([`ColorAnswer::Wait`]).
    color_pickers: Vec<SkarnColorPickerV1>,
    /// Every shortcut grab the portal holds, answered or not.
    grabs: Vec<Grab>,
    /// Answer grabs at once, as Skarn does. Off, they wait for [`Skarn::answer_waiting_grabs`].
    pub answer_grabs: bool,
    /// The canonical triggers of Skarn's own bindings: grabbing one is `rejected(reserved)`.
    pub reserved: Vec<String>,
    /// How shortcuts dialogs are answered when shown.
    pub dialog_answer: DialogAnswer,
    /// The shortcuts dialogs shown and not answered ([`DialogAnswer::Wait`]).
    dialogs: Vec<SkarnShortcutsDialogV1>,
    /// With the `dialog_clients` capability: the parent windows there are, each with its
    /// application id; any other `parent_window` names none.
    pub dialog_parents: HashMap<String, String>,
    /// The dialog clients' objects the portal has not destroyed, with the parent each was
    /// given.
    dialog_clients: Vec<(SkarnPortalDialogV1, String)>,
    /// Every cursor session the portal created and has not destroyed.
    cursor_sessions: Vec<CursorSession>,
    /// Where the pointer's hotspot is over each source it is over.
    pointer: HashMap<String, (i32, i32)>,
    /// What the pointer looks like.
    pointer_image: PointerImage,
    /// The bound notifiers, each with the serial of its last notification.
    notifiers: Vec<(SkarnNotifierV1, u32)>,
    /// How remote sessions are answered when asked for.
    pub remote_answer: RemoteAnswer,
    /// Whether an allowed session's `connect_eis` gets a socket; without, `eis_unavailable`.
    pub remote_eis: bool,
    /// The remote sessions the portal has not destroyed.
    remotes: Vec<RemoteSession>,
    /// The fake's ends of the libei sockets it handed out.
    eis_sockets: Vec<UnixStream>,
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

    /// Closes the parent window `parent_window`: every dialog client given it hears
    /// `parent_closed`, as Skarn sends it once.
    pub fn close_dialog_parent(&mut self, parent_window: &str) {
        self.dialog_parents.remove(parent_window);
        for (dialog, _) in self.dialog_clients.iter().filter(|(_, parent)| parent == parent_window) {
            dialog.parent_closed();
        }
    }
}

/// Logs the portal's disconnection.
struct ClientLog(Log);

impl ClientData for ClientLog {
    fn disconnected(&self, _client_id: ClientId, _reason: DisconnectReason) {
        self.0.lock().unwrap().push("disconnected".into());
    }
}

/// Logs a dialog client's disconnection.
struct DialogClientLog(Log);

impl ClientData for DialogClientLog {
    fn disconnected(&self, _client_id: ClientId, _reason: DisconnectReason) {
        self.0.lock().unwrap().push("dialog client disconnected".into());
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

    /// Runs `action` on the server thread and returns what it returned.
    pub fn query<T: Send + 'static>(&self, action: impl FnOnce(&mut Skarn, &DisplayHandle) -> T + Send + 'static) -> T {
        let (answer, answered) = mpsc::sync_channel(1);
        self.with(move |skarn, dh| {
            let _ = answer.send(action(skarn, dh));
        });
        answered.recv().unwrap()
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
    if setup.seat {
        dh.create_global::<Skarn, WlSeat, ()>(9, ());
    }
    if setup.screenshots {
        dh.create_global::<Skarn, SkarnScreenshotManagerV1, ()>(1, ());
    }
    if setup.notifier {
        dh.create_global::<Skarn, SkarnNotifierV1, ()>(1, ());
    }
    if setup.remote_desktop {
        dh.create_global::<Skarn, SkarnRemoteDesktopManagerV1, ()>(1, ());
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
            sessions: Vec::new(),
            last_session: 0,
            images: HashMap::new(),
            answer_captures: true,
            withhold_constraints: false,
            fail_imports: false,
            picker_answer: PickerAnswer::default(),
            pickers: Vec::new(),
            color_answer: ColorAnswer::default(),
            color_pickers: Vec::new(),
            grabs: Vec::new(),
            answer_grabs: true,
            reserved: Vec::new(),
            dialog_answer: DialogAnswer::default(),
            dialogs: Vec::new(),
            dialog_parents: HashMap::new(),
            dialog_clients: Vec::new(),
            cursor_sessions: Vec::new(),
            pointer: HashMap::new(),
            pointer_image: PointerImage::arrow((16, 16), (1, 1), 0x202020),
            notifiers: Vec::new(),
            remote_answer: RemoteAnswer::default(),
            remote_eis: true,
            remotes: Vec::new(),
            eis_sockets: Vec::new(),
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
plain_global!(SkarnScreenshotManagerV1);
plain_global!(SkarnRemoteDesktopManagerV1);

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
        state: &mut Skarn,
        _client: &Client,
        _shm: &WlShm,
        request: wl_shm::Request,
        _data: &(),
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, Skarn>,
    ) {
        match request {
            wl_shm::Request::CreatePool { id, fd, size } => {
                data_init.init(id, Arc::new(File::from(fd)));
                state.log(format!("create_pool {size}"));
            }
            wl_shm::Request::Release => {}
            request => panic!("the fake Skarn does not implement {request:?}"),
        }
    }
}

/*
 * Captures
 */

/// The source name of all outputs as laid out, in the log and for
/// [`Skarn::paint`] and the like.
pub const ALL_OUTPUTS: &str = "all-outputs";

/// `/dev/dri/renderD128`, the `dmabuf_device` of every session unless the setup says otherwise.
pub const RENDER_NODE: u64 = (226 << 8) | 128;

/// `/dev/null`: a `dmabuf_device` that is no GPU, for a portal in a process of its own, which
/// has no stand-in GPU and would otherwise allocate on this machine's.
pub const NOT_A_GPU: u64 = (1 << 8) | 3;

/// NVIDIA's block-linear modifier for 16-row blocks.
pub const BLOCK_LINEAR: u64 = 0x0300_0000_0060_6014;

/// XRGB8888 as a DRM fourcc.
pub const XR24: u32 = u32::from_le_bytes(*b"XR24");

/// ARGB8888 as a DRM fourcc.
pub const AR24: u32 = u32::from_le_bytes(*b"AR24");

/// The dma-buf formats of every session unless the setup says otherwise: XRGB8888 as LINEAR and
/// NVIDIA block-linear, ARGB8888 as LINEAR.
pub const DMABUF_FORMATS: [(u32, &[u64]); 2] = [(XR24, &[0, BLOCK_LINEAR]), (AR24, &[0])];

/// The shm formats of every session, in Skarn's order.
pub const SHM_FORMATS: [wl_shm::Format; 4] = [
    wl_shm::Format::Xrgb8888,
    wl_shm::Format::Argb8888,
    wl_shm::Format::Xbgr8888,
    wl_shm::Format::Abgr8888,
];

/// The presentation time of a session's frame `seq`: 1000 s, then 60 frames a second.
pub fn frame_time(seq: u64) -> Duration {
    Duration::from_secs(1000) + Duration::from_nanos(16_666_667) * seq as u32
}

/// What a source shows until it is painted on: a gradient, `0xRRGGBB` for every pixel, row
/// after row.
pub fn pattern((width, height): (i32, i32)) -> Vec<u32> {
    let mut image = Vec::new();
    for y in 0..height as u32 {
        for x in 0..width as u32 {
            image.push((((x * 4) & 0xff) << 16) | (((y * 4) & 0xff) << 8) | 0x80);
        }
    }
    image
}

/// Paints `rect` of `image`, a picture of `size`, in `color`.
fn fill(image: &mut [u32], (width, height): (i32, i32), [x, y, rect_width, rect_height]: [i32; 4], color: u32) {
    for row in y.max(0)..(y + rect_height).min(height) {
        for column in x.max(0)..(x + rect_width).min(width) {
            image[(row * width + column) as usize] = color;
        }
    }
}

/// What a `wl_buffer` is.
#[derive(Clone, Copy, Debug)]
pub enum BufferFormat {
    /// A buffer of an shm pool.
    Shm(WEnum<wl_shm::Format>),
    /// An imported dma-buf.
    Dmabuf { fourcc: u32, modifier: u64 },
}

/// A `wl_buffer`: of an shm pool, or an imported dma-buf of one plane.
pub struct BufferData {
    /// The pool, or the plane's fd.
    pool: Arc<File>,
    offset: i32,
    size: (i32, i32),
    stride: i32,
    format: BufferFormat,
}

impl BufferData {
    /// Writes the pixels of `rect` of `image` (a picture of this buffer's size) into the buffer,
    /// opaque, or with the alpha of each pixel's top byte for `alpha`.
    fn write(&self, image: &[u32], rect: [i32; 4], alpha: bool) {
        let [x, y, width, height] = rect;
        let (buffer_width, buffer_height) = self.size;
        let (left, top) = (x.max(0), y.max(0));
        let (right, bottom) = ((x + width).min(buffer_width), (y + height).min(buffer_height));
        let rgb_first = match self.format {
            BufferFormat::Shm(format) => matches!(
                format,
                WEnum::Value(wl_shm::Format::Xbgr8888 | wl_shm::Format::Abgr8888)
            ),
            BufferFormat::Dmabuf { fourcc, .. } => [*b"XB24", *b"AB24"].map(u32::from_le_bytes).contains(&fourcc),
        };
        for row in top..bottom {
            let mut bytes = Vec::new();
            for column in left..right {
                let pixel = image[(row * buffer_width + column) as usize];
                let [blue, green, red, top] = pixel.to_le_bytes();
                let alpha = if alpha { top } else { 0xff };
                if rgb_first {
                    bytes.extend_from_slice(&[red, green, blue, alpha]);
                } else {
                    bytes.extend_from_slice(&[blue, green, red, alpha]);
                }
            }
            let offset = self.offset + row * self.stride + left * 4;
            let written = self.pool.write_all_at(&bytes, offset as u64);
            // A real GPU's dma-buf cannot be written through its fd: its pixels are left as they
            // are.
            if matches!(self.format, BufferFormat::Shm(_)) {
                written.unwrap();
            }
        }
    }
}

/// A DRM fourcc as its four characters.
fn fourcc_name(fourcc: u32) -> String {
    String::from_utf8_lossy(&fourcc.to_le_bytes()).into_owned()
}

/// A buffer's format as the log names it: the `wl_shm` format, or the fourcc and modifier.
fn format_name(format: BufferFormat) -> String {
    match format {
        BufferFormat::Shm(WEnum::Value(format)) => format!("{format:?}"),
        BufferFormat::Shm(WEnum::Unknown(code)) => format!("{code:#x}"),
        BufferFormat::Dmabuf { fourcc, modifier } => format!("{} {modifier:#x}", fourcc_name(fourcc)),
    }
}

/// A rectangle as the log names it.
fn rect_name([x, y, width, height]: [i32; 4]) -> String {
    format!("{x},{y} {width}x{height}")
}

/// One capture session.
pub struct CaptureSession {
    id: u64,
    resource: ExtImageCopyCaptureSessionV1,
    /// The output's name or the window's identifier.
    source: String,
    size: (i32, i32),
    /// The `dmabuf_device` and dma-buf formats it offers.
    dmabuf: (u64, Vec<(u32, Vec<u64>)>),
    stopped: bool,
    delivered: u64,
    /// What the source shows.
    image: Vec<u32>,
    /// What changed on the source since the session's last frame.
    damage: Vec<[i32; 4]>,
    frame: Option<CaptureFrame>,
    /// It is a cursor session's: the pointer's image, in ARGB8888 only.
    pointer: bool,
}

/// The one frame of a session.
struct CaptureFrame {
    resource: ExtImageCopyCaptureFrameV1,
    buffer: Option<WlBuffer>,
    /// What the client said the buffer lacks.
    damage: Vec<[i32; 4]>,
    /// `capture` came.
    captured: bool,
    /// `ready` or `failed` went out.
    done: bool,
}

impl CaptureFrame {
    fn fail(&mut self, reason: FailureReason) {
        self.resource.failed(reason);
        self.done = true;
    }

    /// Captured and not answered yet.
    fn pending(&self) -> bool {
        self.captured && !self.done
    }
}

impl CaptureSession {
    /// Sends the constraints as Skarn does: the size, the shm formats, the dma-buf device and
    /// formats, done.
    fn send_constraints(&self) {
        let (width, height) = self.size;
        self.resource.buffer_size(width as u32, height as u32);
        for format in SHM_FORMATS.into_iter().filter(|format| self.accepts(*format)) {
            self.resource.shm_format(format);
        }
        let (device, formats) = &self.dmabuf;
        self.resource.dmabuf_device(device.to_ne_bytes().to_vec());
        for (fourcc, modifiers) in formats.iter().filter(|(fourcc, _)| !self.pointer || *fourcc == AR24) {
            let modifiers = modifiers.iter().flat_map(|modifier| modifier.to_ne_bytes()).collect();
            self.resource.dmabuf_format(*fourcc, modifiers);
        }
        self.resource.done();
    }

    /// Whether shm buffers in `format` are accepted: any 8-bit layout, the pointer's image only
    /// in ARGB8888.
    fn accepts(&self, format: wl_shm::Format) -> bool {
        !self.pointer || format == wl_shm::Format::Argb8888
    }

    /// Whether the frame's buffer fits the constraints.
    fn buffer_fits(&self) -> bool {
        let Some(frame) = &self.frame else {
            return false;
        };
        let data = frame.buffer.as_ref().and_then(|buffer| buffer.data::<BufferData>());
        data.is_some_and(|data| {
            data.size == self.size
                && match data.format {
                    BufferFormat::Shm(WEnum::Value(format)) => SHM_FORMATS.contains(&format) && self.accepts(format),
                    BufferFormat::Shm(WEnum::Unknown(_)) => false,
                    BufferFormat::Dmabuf { fourcc, modifier } => self
                        .dmabuf
                        .1
                        .iter()
                        .any(|(offered, modifiers)| *offered == fourcc && modifiers.contains(&modifier)),
                }
        })
    }

    /// Answers the pending frame: writes what the client said its buffer lacks and what
    /// changed since the last frame, then sends the metadata and `ready`.
    fn ready(&mut self) {
        let Some(frame) = self.frame.as_mut().filter(|frame| frame.pending()) else {
            return;
        };
        let full = [0, 0, self.size.0, self.size.1];
        let damage = if self.delivered == 0 {
            vec![full]
        } else {
            std::mem::take(&mut self.damage)
        };
        let buffer = frame.buffer.as_ref().unwrap().data::<BufferData>().unwrap();
        for rect in frame.damage.iter().chain(&damage) {
            buffer.write(&self.image, *rect, self.pointer);
        }
        frame.resource.transform(wl_output::Transform::Normal);
        for [x, y, width, height] in &damage {
            frame.resource.damage(*x, *y, *width, *height);
        }
        let presented = frame_time(self.delivered);
        let secs = presented.as_secs();
        frame
            .resource
            .presentation_time((secs >> 32) as u32, secs as u32, presented.subsec_nanos());
        frame.resource.ready();
        frame.done = true;
        self.delivered += 1;
        self.damage.clear();
    }
}

impl Skarn {
    /// The size of source `name`: an output's mode, a window's size at its scale, that of
    /// all outputs. `None` for a source that is gone or inert.
    fn source_size(&self, name: &str) -> Option<(i32, i32)> {
        if name == ALL_OUTPUTS {
            return self.all_outputs_size();
        }
        let output = self.output(name).map(|output| output.mode);
        output.or_else(|| {
            self.setup
                .windows
                .iter()
                .find(|window| window.identifier == name)
                .map(|window| (window.size.0 * window.scale, window.size.1 * window.scale))
        })
    }

    /// The size of all outputs as Skarn makes it: the logical bounding box of the outputs at their
    /// largest scale, lowered so that no side exceeds 8192 pixels. `None` without outputs, or
    /// without the `all_outputs_source` capability, which makes all-outputs sources inert.
    fn all_outputs_size(&self) -> Option<(i32, i32)> {
        if !self.setup.capabilities.contains(Capability::AllOutputsSource) {
            return None;
        }
        let outputs = &self.setup.outputs;
        let left = outputs.iter().map(|output| output.position.0).min()?;
        let top = outputs.iter().map(|output| output.position.1).min()?;
        let right = outputs
            .iter()
            .map(|output| output.position.0 + output.logical_size.0)
            .max()?;
        let bottom = outputs
            .iter()
            .map(|output| output.position.1 + output.logical_size.1)
            .max()?;
        let (width, height) = (f64::from(right - left), f64::from(bottom - top));
        let scale = outputs.iter().map(|output| output.scale).max()?;
        let scale = f64::from(scale).min(8192.0 / width).min(8192.0 / height);
        Some(((width * scale).round() as i32, (height * scale).round() as i32))
    }

    /// The live sessions of source `name`.
    fn sessions_of<'a>(&'a mut self, name: &'a str) -> impl Iterator<Item = &'a mut CaptureSession> + 'a {
        self.sessions
            .iter_mut()
            .filter(move |session| session.source == name && !session.stopped)
    }

    /// Paints `rect` of source `name` in `color` (`0xRRGGBB`). Its sessions' next frames report
    /// the change, and a frame that waited for one is answered; later sessions start with it.
    pub fn paint(&mut self, name: &str, rect: [i32; 4], color: u32) {
        if let Some(size) = self.source_size(name) {
            let image = self.images.entry(name.to_owned()).or_insert_with(|| pattern(size));
            fill(image, size, rect, color);
        }
        let answer = self.answer_captures;
        for session in self.sessions_of(name) {
            fill(&mut session.image, session.size, rect, color);
            session.damage.push(rect);
            if answer {
                session.ready();
            }
        }
    }

    /// Answers the pending frame of source `name`, changed or not.
    pub fn deliver(&mut self, name: &str) {
        for session in self.sessions_of(name) {
            session.ready();
        }
    }

    /// Fails the pending frame of source `name`.
    pub fn fail_frame(&mut self, name: &str, reason: FailureReason) {
        for session in self.sessions_of(name) {
            if let Some(frame) = session.frame.as_mut().filter(|frame| frame.pending()) {
                frame.fail(reason);
            }
        }
    }

    /// Stops the sessions of source `name`, as when it goes away: `stopped`, and a pending
    /// frame fails with `stopped`. Its cursor sessions hear `leave` if the pointer was inside,
    /// and their capture sessions stop too.
    pub fn stop_capture(&mut self, name: &str) {
        let mut sources = vec![name.to_owned()];
        for cursor in self.cursor_sessions.iter_mut().filter(|cursor| cursor.source == name) {
            if std::mem::take(&mut cursor.inside) {
                cursor.resource.leave();
            }
            sources.push(format!("cursor {name}"));
        }
        for source in sources {
            for session in self.sessions_of(&source) {
                session.resource.stopped();
                session.stopped = true;
                if let Some(frame) = session.frame.as_mut().filter(|frame| frame.pending()) {
                    frame.fail(FailureReason::Stopped);
                }
            }
        }
    }

    /// Resizes source `name` to captures of `size` (a window's logical size follows at its
    /// scale): its sessions get new constraints, a new image and full damage, and a pending
    /// frame whose buffer no longer fits fails with `buffer_constraints`, after the constraints,
    /// as Skarn does it.
    pub fn resize_source(&mut self, name: &str, size: (i32, i32)) {
        for output in self.setup.outputs.iter_mut().filter(|output| output.name == name) {
            output.mode = size;
        }
        for window in self.setup.windows.iter_mut().filter(|window| window.identifier == name) {
            window.size = (size.0 / window.scale, size.1 / window.scale);
        }
        self.images.remove(name);
        for session in self.sessions_of(name) {
            session.size = size;
            session.image = pattern(size);
            session.damage = vec![[0, 0, size.0, size.1]];
            session.send_constraints();
            if session.frame.as_ref().is_some_and(CaptureFrame::pending) && !session.buffer_fits() {
                session.frame.as_mut().unwrap().fail(FailureReason::BufferConstraints);
            }
        }
    }

    /// Sends the constraints of source `name`'s sessions again, unchanged.
    pub fn send_constraints(&mut self, name: &str) {
        for session in self.sessions_of(name) {
            session.send_constraints();
        }
    }

    /// What source `name` shows, as its newest session sees it.
    pub fn image(&self, name: &str) -> Vec<u32> {
        let session = self.sessions.iter().rev().find(|session| session.source == name);
        session.expect("a capture session of the source").image.clone()
    }

    /// `capture` of the frame of session `id`: fails at once on a stopped session or with a
    /// buffer that does not fit, else it is answered at once for a session's first frame or a
    /// changed source.
    fn capture(&mut self, id: u64) {
        let answer = self.answer_captures;
        let cursor = self
            .cursor_sessions
            .iter()
            .find(|cursor| cursor.capture == Some(id))
            .map(|cursor| cursor.id);
        let Some(session) = self.sessions.iter_mut().find(|session| session.id == id) else {
            return;
        };
        let stopped = session.stopped;
        let fits = session.buffer_fits();
        let Some(frame) = session.frame.as_mut() else {
            return;
        };
        let Some(buffer) = &frame.buffer else {
            frame.resource.post_error(
                ext_image_copy_capture_frame_v1::Error::NoBuffer,
                "capture without a buffer",
            );
            return;
        };
        frame.captured = true;
        let data = buffer.data::<BufferData>();
        let described = data.map_or("a foreign buffer".into(), |data| {
            format!("{}x{} {}", data.size.0, data.size.1, format_name(data.format))
        });
        let damage: Vec<String> = frame.damage.iter().copied().map(rect_name).collect();
        let damage = if damage.is_empty() {
            "none".into()
        } else {
            damage.join("; ")
        };
        let line = format!("capture {} into {described}, damage {damage}", session.source);
        if stopped {
            frame.fail(FailureReason::Stopped);
        } else if !fits {
            frame.fail(FailureReason::BufferConstraints);
        } else if answer && cursor.is_none() && (session.delivered == 0 || !session.damage.is_empty()) {
            session.ready();
        }
        self.log(line);
        if let Some(cursor) = cursor.filter(|_| answer) {
            self.answer_pointer(cursor);
        }
    }
}

impl Dispatch<ExtOutputImageCaptureSourceManagerV1, ()> for Skarn {
    fn request(
        state: &mut Skarn,
        _client: &Client,
        _manager: &ExtOutputImageCaptureSourceManagerV1,
        request: ext_output_image_capture_source_manager_v1::Request,
        _data: &(),
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, Skarn>,
    ) {
        use ext_output_image_capture_source_manager_v1::Request;
        match request {
            Request::CreateSource { source, output } => {
                let name = output.data::<String>().cloned().unwrap_or_default();
                state.log(format!("create_source output {name}"));
                data_init.init(source, name);
            }
            Request::Destroy => state.log("ext_output_image_capture_source_manager_v1.destroy".into()),
            _ => {}
        }
    }
}

impl Dispatch<ExtForeignToplevelImageCaptureSourceManagerV1, ()> for Skarn {
    fn request(
        state: &mut Skarn,
        _client: &Client,
        _manager: &ExtForeignToplevelImageCaptureSourceManagerV1,
        request: ext_foreign_toplevel_image_capture_source_manager_v1::Request,
        _data: &(),
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, Skarn>,
    ) {
        use ext_foreign_toplevel_image_capture_source_manager_v1::Request;
        match request {
            Request::CreateSource {
                source,
                toplevel_handle,
            } => {
                let identifier = toplevel_handle.data::<String>().cloned().unwrap_or_default();
                state.log(format!("create_source toplevel {identifier}"));
                data_init.init(source, identifier);
            }
            Request::Destroy => state.log("ext_foreign_toplevel_image_capture_source_manager_v1.destroy".into()),
            _ => {}
        }
    }
}

/// The data is what the source captures: the output's name or the window's identifier.
impl Dispatch<ExtImageCaptureSourceV1, String> for Skarn {
    fn request(
        state: &mut Skarn,
        _client: &Client,
        _source: &ExtImageCaptureSourceV1,
        request: ext_image_capture_source_v1::Request,
        name: &String,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, Skarn>,
    ) {
        if let ext_image_capture_source_v1::Request::Destroy = request {
            state.log(format!("ext_image_capture_source_v1.destroy {name}"));
        }
    }
}

impl Dispatch<ExtImageCopyCaptureManagerV1, ()> for Skarn {
    fn request(
        state: &mut Skarn,
        _client: &Client,
        _manager: &ExtImageCopyCaptureManagerV1,
        request: ext_image_copy_capture_manager_v1::Request,
        _data: &(),
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, Skarn>,
    ) {
        use ext_image_copy_capture_manager_v1::{Options, Request};
        match request {
            Request::CreateSession {
                session,
                source,
                options,
            } => {
                let name = source.data::<String>().cloned().unwrap_or_default();
                let paint_cursors = matches!(options, WEnum::Value(options) if options.contains(Options::PaintCursors));
                state.last_session += 1;
                let id = state.last_session;
                let resource = data_init.init(session, id);
                let flag = if paint_cursors { " paint_cursors" } else { "" };
                state.log(format!("create_session {name}{flag}"));
                let size = state.source_size(&name);
                let (width, height) = size.unwrap_or((1, 1));
                let image = state
                    .images
                    .get(&name)
                    .filter(|image| image.len() == (width * height) as usize)
                    .cloned()
                    .unwrap_or_else(|| pattern((width, height)));
                let mut session = CaptureSession {
                    id,
                    resource,
                    source: name,
                    size: (width, height),
                    dmabuf: (state.setup.dmabuf_device, state.setup.dmabuf_formats.clone()),
                    stopped: false,
                    delivered: 0,
                    image,
                    damage: Vec::new(),
                    frame: None,
                    pointer: false,
                };
                if size.is_none() {
                    // A source that is gone gives a session that is stopped at once.
                    session.resource.stopped();
                    session.stopped = true;
                } else if !state.withhold_constraints {
                    session.send_constraints();
                }
                state.sessions.push(session);
            }
            Request::CreatePointerCursorSession {
                session,
                source,
                pointer: _,
            } => {
                let name = source.data::<String>().cloned().unwrap_or_default();
                state.last_session += 1;
                let id = state.last_session;
                let resource = data_init.init(session, id);
                state.log(format!("create_pointer_cursor_session {name}"));
                let mut cursor = CursorSession {
                    id,
                    resource,
                    source: name,
                    capture: None,
                    inside: false,
                    hotspot: None,
                };
                if let Some(position) = state.pointer.get(&cursor.source) {
                    cursor.resource.enter();
                    cursor.resource.position(position.0, position.1);
                    cursor.inside = true;
                }
                state.cursor_sessions.push(cursor);
            }
            Request::Destroy => state.log("ext_image_copy_capture_manager_v1.destroy".into()),
            request => panic!("the fake Skarn does not implement {request:?}"),
        }
    }
}

/// The data is the session's id.
impl Dispatch<ExtImageCopyCaptureSessionV1, u64> for Skarn {
    fn request(
        state: &mut Skarn,
        _client: &Client,
        _session: &ExtImageCopyCaptureSessionV1,
        request: ext_image_copy_capture_session_v1::Request,
        id: &u64,
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, Skarn>,
    ) {
        use ext_image_copy_capture_session_v1::Request;
        match request {
            Request::CreateFrame { frame } => {
                let resource = data_init.init(frame, *id);
                let Some(session) = state.sessions.iter_mut().find(|session| session.id == *id) else {
                    return;
                };
                if session.frame.is_some() {
                    session.resource.post_error(
                        ext_image_copy_capture_session_v1::Error::DuplicateFrame,
                        "the session has a frame already",
                    );
                    return;
                }
                session.frame = Some(CaptureFrame {
                    resource,
                    buffer: None,
                    damage: Vec::new(),
                    captured: false,
                    done: false,
                });
            }
            Request::Destroy => {
                if let Some(index) = state.sessions.iter().position(|session| session.id == *id) {
                    let session = state.sessions.remove(index);
                    state.log(format!("ext_image_copy_capture_session_v1.destroy {}", session.source));
                }
            }
            _ => {}
        }
    }
}

/// The data is the session's id.
impl Dispatch<ExtImageCopyCaptureFrameV1, u64> for Skarn {
    fn request(
        state: &mut Skarn,
        _client: &Client,
        resource: &ExtImageCopyCaptureFrameV1,
        request: ext_image_copy_capture_frame_v1::Request,
        id: &u64,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, Skarn>,
    ) {
        use ext_image_copy_capture_frame_v1::Request;
        let session = state.sessions.iter_mut().find(|session| session.id == *id);
        let frame = session.and_then(|session| {
            let is_this = session.frame.as_ref().is_some_and(|frame| frame.resource == *resource);
            if is_this && matches!(request, Request::Destroy) {
                session.frame = None;
            }
            session.frame.as_mut().filter(|_| is_this)
        });
        match request {
            Request::Destroy => state.log("ext_image_copy_capture_frame_v1.destroy".into()),
            Request::AttachBuffer { buffer } => {
                if let Some(frame) = frame {
                    frame.buffer = Some(buffer);
                }
            }
            Request::DamageBuffer { x, y, width, height } => {
                if let Some(frame) = frame {
                    frame.damage.push([x, y, width, height]);
                }
            }
            Request::Capture => state.capture(*id),
            _ => {}
        }
    }
}

/*
 * The seat, the pointer and cursor sessions
 */

impl GlobalDispatch<WlSeat, ()> for Skarn {
    fn bind(
        state: &mut Skarn,
        _dh: &DisplayHandle,
        _client: &Client,
        resource: New<WlSeat>,
        _data: &(),
        data_init: &mut DataInit<'_, Skarn>,
    ) {
        let seat = data_init.init(resource, ());
        seat.capabilities(wl_seat::Capability::Pointer | wl_seat::Capability::Keyboard);
        if seat.version() >= 2 {
            seat.name("seat0".into());
        }
        state.log(format!("bind wl_seat {}", seat.version()));
    }
}

impl Dispatch<WlSeat, ()> for Skarn {
    fn request(
        state: &mut Skarn,
        _client: &Client,
        _seat: &WlSeat,
        request: wl_seat::Request,
        _data: &(),
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, Skarn>,
    ) {
        match request {
            wl_seat::Request::GetPointer { id } => {
                data_init.init(id, ());
                state.log("get_pointer".into());
            }
            wl_seat::Request::Release => {}
            request => panic!("the fake Skarn does not implement {request:?}"),
        }
    }
}

impl Dispatch<WlPointer, ()> for Skarn {
    fn request(
        state: &mut Skarn,
        _client: &Client,
        _pointer: &WlPointer,
        request: wl_pointer::Request,
        _data: &(),
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, Skarn>,
    ) {
        if let wl_pointer::Request::Release = request {
            state.log("wl_pointer.release".into());
        }
    }
}

/// One cursor session.
pub struct CursorSession {
    id: u64,
    resource: ExtImageCopyCaptureCursorSessionV1,
    /// The output's name or the window's identifier.
    source: String,
    /// Its capture session's id, once the portal asked for it.
    capture: Option<u64>,
    /// `enter` went out, and `leave` not since.
    inside: bool,
    /// The last `hotspot` sent.
    hotspot: Option<(i32, i32)>,
}

impl Skarn {
    /// Moves the pointer's hotspot to `position` of source `name` (its buffer coordinates), or
    /// out of it with `None`: its cursor sessions hear `enter` and `position`, or `leave`, and
    /// a frame of the image waiting for the pointer to come in is answered.
    pub fn point(&mut self, name: &str, position: Option<(i32, i32)>) {
        match position {
            Some(position) => self.pointer.insert(name.to_owned(), position),
            None => self.pointer.remove(name),
        };
        let mut entered = Vec::new();
        for cursor in self.cursor_sessions.iter_mut().filter(|cursor| cursor.source == name) {
            match position {
                Some((x, y)) => {
                    if !cursor.inside {
                        cursor.resource.enter();
                        cursor.inside = true;
                    }
                    cursor.resource.position(x, y);
                    entered.push(cursor.id);
                }
                None if cursor.inside => {
                    cursor.resource.leave();
                    cursor.inside = false;
                }
                None => {}
            }
        }
        for id in entered {
            self.answer_pointer(id);
        }
    }

    /// Changes what the pointer looks like: the capture sessions of cursor sessions get new
    /// constraints if its size changed (a frame waiting in a buffer of the old size fails with
    /// `buffer_constraints`), and the new image once the pointer is inside.
    pub fn set_pointer_image(&mut self, image: PointerImage) {
        self.pointer_image = image.clone();
        let captures: Vec<(u64, u64)> = self
            .cursor_sessions
            .iter()
            .filter_map(|cursor| Some((cursor.id, cursor.capture?)))
            .collect();
        for (cursor, capture) in captures {
            let Some(session) = self
                .sessions
                .iter_mut()
                .find(|session| session.id == capture && !session.stopped)
            else {
                continue;
            };
            let full = [0, 0, image.size.0, image.size.1];
            session.image = image.pixels.clone();
            session.damage = vec![full];
            if session.size != image.size {
                session.size = image.size;
                session.send_constraints();
                if session.frame.as_ref().is_some_and(CaptureFrame::pending) && !session.buffer_fits() {
                    session.frame.as_mut().unwrap().fail(FailureReason::BufferConstraints);
                }
            }
            self.answer_pointer(cursor);
        }
    }

    /// Answers the pending frame of cursor session `id`'s capture session as Skarn does: only
    /// while the pointer is inside, at once for the first frame and later only for a new
    /// image, and the image's hotspot first when the portal does not know it.
    fn answer_pointer(&mut self, id: u64) {
        if !self.answer_captures {
            return;
        }
        let hotspot = self.pointer_image.hotspot;
        let Some(cursor) = self.cursor_sessions.iter_mut().find(|cursor| cursor.id == id) else {
            return;
        };
        let Some(session) = self
            .sessions
            .iter_mut()
            .find(|session| Some(session.id) == cursor.capture && !session.stopped)
        else {
            return;
        };
        let pending = session.frame.as_ref().is_some_and(CaptureFrame::pending) && session.buffer_fits();
        if !cursor.inside || !pending || (session.delivered > 0 && session.damage.is_empty()) {
            return;
        }
        if cursor.hotspot != Some(hotspot) {
            cursor.resource.hotspot(hotspot.0, hotspot.1);
            cursor.hotspot = Some(hotspot);
        }
        session.ready();
    }
}

/// The data is the cursor session's id.
impl Dispatch<ExtImageCopyCaptureCursorSessionV1, u64> for Skarn {
    fn request(
        state: &mut Skarn,
        _client: &Client,
        resource: &ExtImageCopyCaptureCursorSessionV1,
        request: ext_image_copy_capture_cursor_session_v1::Request,
        id: &u64,
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, Skarn>,
    ) {
        use ext_image_copy_capture_cursor_session_v1::Request;
        let Some(index) = state.cursor_sessions.iter().position(|cursor| cursor.id == *id) else {
            return;
        };
        match request {
            Request::GetCaptureSession { session } => {
                if state.cursor_sessions[index].capture.is_some() {
                    resource.post_error(
                        ext_image_copy_capture_cursor_session_v1::Error::DuplicateSession,
                        "the cursor session has a capture session already",
                    );
                    return;
                }
                state.last_session += 1;
                let capture = state.last_session;
                let resource = data_init.init(session, capture);
                state.cursor_sessions[index].capture = Some(capture);
                let source = state.cursor_sessions[index].source.clone();
                state.log(format!("get_capture_session {source}"));
                let image = &state.pointer_image;
                let session = CaptureSession {
                    id: capture,
                    resource,
                    source: format!("cursor {source}"),
                    size: image.size,
                    dmabuf: (state.setup.dmabuf_device, state.setup.dmabuf_formats.clone()),
                    stopped: false,
                    delivered: 0,
                    image: image.pixels.clone(),
                    damage: Vec::new(),
                    frame: None,
                    pointer: true,
                };
                session.send_constraints();
                state.sessions.push(session);
            }
            Request::Destroy => {
                let cursor = state.cursor_sessions.remove(index);
                state.log(format!(
                    "ext_image_copy_capture_cursor_session_v1.destroy {}",
                    cursor.source
                ));
                // Its capture session stops, as Skarn stops it.
                if let Some(session) = state
                    .sessions
                    .iter_mut()
                    .find(|session| Some(session.id) == cursor.capture && !session.stopped)
                {
                    session.resource.stopped();
                    session.stopped = true;
                    if let Some(frame) = session.frame.as_mut().filter(|frame| frame.pending()) {
                        frame.fail(FailureReason::Stopped);
                    }
                }
            }
            _ => {}
        }
    }
}

/// The data is the pool's memory.
impl Dispatch<WlShmPool, Arc<File>> for Skarn {
    fn request(
        state: &mut Skarn,
        _client: &Client,
        _pool: &WlShmPool,
        request: wl_shm_pool::Request,
        pool: &Arc<File>,
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, Skarn>,
    ) {
        match request {
            wl_shm_pool::Request::CreateBuffer {
                id,
                offset,
                width,
                height,
                stride,
                format,
            } => {
                state.log(format!(
                    "create_buffer {width}x{height} stride {stride} {}",
                    format_name(BufferFormat::Shm(format))
                ));
                data_init.init(
                    id,
                    BufferData {
                        pool: pool.clone(),
                        offset,
                        size: (width, height),
                        stride,
                        format: BufferFormat::Shm(format),
                    },
                );
            }
            wl_shm_pool::Request::Destroy => {}
            request => panic!("the fake Skarn does not implement {request:?}"),
        }
    }
}

impl Dispatch<ZwpLinuxDmabufV1, ()> for Skarn {
    fn request(
        state: &mut Skarn,
        _client: &Client,
        _dmabuf: &ZwpLinuxDmabufV1,
        request: zwp_linux_dmabuf_v1::Request,
        _data: &(),
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, Skarn>,
    ) {
        match request {
            zwp_linux_dmabuf_v1::Request::CreateParams { params_id } => {
                data_init.init(params_id, Mutex::new(Vec::new()));
            }
            zwp_linux_dmabuf_v1::Request::Destroy => state.log("zwp_linux_dmabuf_v1.destroy".into()),
            request => panic!("the fake Skarn does not implement {request:?}"),
        }
    }
}

/// One plane `add`ed to the params.
pub struct PlaneData {
    fd: OwnedFd,
    index: u32,
    offset: u32,
    stride: u32,
    modifier: u64,
}

/// The data is the planes added so far.
impl Dispatch<ZwpLinuxBufferParamsV1, Mutex<Vec<PlaneData>>> for Skarn {
    fn request(
        state: &mut Skarn,
        client: &Client,
        params: &ZwpLinuxBufferParamsV1,
        request: zwp_linux_buffer_params_v1::Request,
        planes: &Mutex<Vec<PlaneData>>,
        dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, Skarn>,
    ) {
        use zwp_linux_buffer_params_v1::Request;
        match request {
            Request::Add {
                fd,
                plane_idx,
                offset,
                stride,
                modifier_hi,
                modifier_lo,
            } => planes.lock().unwrap().push(PlaneData {
                fd,
                index: plane_idx,
                offset,
                stride,
                modifier: (u64::from(modifier_hi) << 32) | u64::from(modifier_lo),
            }),
            Request::Create {
                width,
                height,
                format,
                flags: _,
            } => {
                let planes = std::mem::take(&mut *planes.lock().unwrap());
                let [plane] = &planes[..] else {
                    panic!("the fake Skarn imports single-plane dma-bufs, not {}", planes.len());
                };
                assert_eq!(plane.index, 0);
                state.log(format!(
                    "import {width}x{height} {} {:#x} stride {} offset {}",
                    fourcc_name(format),
                    plane.modifier,
                    plane.stride,
                    plane.offset
                ));
                if state.fail_imports {
                    params.failed();
                    return;
                }
                let data = BufferData {
                    pool: Arc::new(File::from(plane.fd.try_clone().unwrap())),
                    offset: plane.offset as i32,
                    size: (width, height),
                    stride: plane.stride as i32,
                    format: BufferFormat::Dmabuf {
                        fourcc: format,
                        modifier: plane.modifier,
                    },
                };
                let buffer = client
                    .create_resource::<WlBuffer, BufferData, Skarn>(dh, 1, data)
                    .unwrap();
                params.created(&buffer);
            }
            Request::CreateImmed { .. } => panic!("the portal must never import with create_immed"),
            Request::Destroy => state.log("zwp_linux_buffer_params_v1.destroy".into()),
            _ => {}
        }
    }
}

impl Dispatch<WlBuffer, BufferData> for Skarn {
    fn request(
        state: &mut Skarn,
        _client: &Client,
        _buffer: &WlBuffer,
        request: wl_buffer::Request,
        data: &BufferData,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, Skarn>,
    ) {
        if let wl_buffer::Request::Destroy = request {
            state.log(format!("wl_buffer.destroy {}x{}", data.size.0, data.size.1));
        }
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
        dh: &DisplayHandle,
        data_init: &mut DataInit<'_, Skarn>,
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
            Request::CreateScreencastPicker { id } => {
                data_init.init(id, ());
                state.log("create_screencast_picker".into());
            }
            Request::CreateAllOutputsSource { source } => {
                data_init.init(source, ALL_OUTPUTS.to_owned());
                state.log("create_all_outputs_source".into());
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
            Request::RegisterShortcut {
                id,
                app_id,
                shortcut_id,
                trigger,
            } => {
                let resource = data_init.init(id, ());
                state.log(format!("register_shortcut {app_id} {shortcut_id} {trigger}"));
                state.grabs.push(Grab {
                    resource,
                    app_id,
                    shortcut_id,
                    trigger,
                    state: GrabState::Waiting,
                });
                if state.answer_grabs {
                    state.answer_waiting_grabs();
                }
            }
            Request::CreateShortcutsDialog {
                id,
                app_id,
                app_name,
                parent_window,
                mode,
            } => {
                data_init.init(id, Mutex::new(Vec::<DialogRow>::new()));
                state.log(format!(
                    "create_shortcuts_dialog {app_id} {app_name:?} {parent_window:?} {}",
                    enum_name(mode)
                ));
            }
            Request::CreateDialogClient {
                id,
                socket,
                parent_window,
                flags,
            } => {
                let dialog = data_init.init(id, ());
                // As Skarn: a connected unix socket, which becomes a client of the display.
                let socket = UnixStream::from(socket);
                if let Err(err) = socket.peer_addr() {
                    manager.post_error(skarn_portal_manager_v1::Error::InvalidSocket, err.to_string());
                    return;
                }
                let modal = match flags {
                    WEnum::Value(flags) if flags.contains(DialogFlags::Modal) => "modal",
                    _ => "-",
                };
                state.log(format!("create_dialog_client {parent_window:?} {modal}"));
                let log = DialogClientLog(state.log.clone());
                dh.clone().insert_client(socket, Arc::new(log)).unwrap();
                let parent = state
                    .setup
                    .capabilities
                    .contains(Capability::DialogClients)
                    .then(|| state.dialog_parents.get(&parent_window))
                    .flatten();
                match parent {
                    Some(app_id) => dialog.parent(1, app_id.clone()),
                    None => dialog.parent(0, String::new()),
                }
                state.dialog_clients.push((dialog, parent_window));
            }
            Request::Destroy => state.log("skarn_portal_manager_v1.destroy".into()),
            request => panic!("the fake Skarn does not implement {request:?}"),
        }
    }
}

/*
 * Screencast pickers
 */

/// One source the user of a fake picker shares.
#[derive(Clone, Debug)]
pub enum Picked {
    /// An output, by name.
    Output(String),
    /// A window, by identifier, with its logical size.
    Toplevel(String, (i32, i32)),
    /// All outputs.
    AllOutputs,
}

/// How the fake answers a screencast picker once it is shown.
#[derive(Clone, Debug, Default)]
pub enum PickerAnswer {
    /// `cancelled(unavailable)`, as Skarn does before it has a picker.
    #[default]
    Unavailable,
    /// Not at all: the picker stays up until the test answers it ([`Skarn::answer_pickers`])
    /// or the portal destroys it.
    Wait,
    /// The user shares `sources` (the `selected_*` events in this order), then `done`.
    Share {
        sources: Vec<Picked>,
        cursor_visible: bool,
        remember: bool,
    },
    /// The picker is cancelled for `reason`.
    Cancel(CancelReason),
}

impl PickerAnswer {
    /// The user shares output `name` with the switches as they started.
    pub fn output(name: &str) -> Self {
        PickerAnswer::Share {
            sources: vec![Picked::Output(name.into())],
            cursor_visible: false,
            remember: false,
        }
    }

    /// Answers `picker` this way; returns false for [`PickerAnswer::Wait`], which does not.
    fn send(&self, picker: &SkarnScreencastPickerV1) -> bool {
        match self {
            PickerAnswer::Unavailable => picker.cancelled(CancelReason::Unavailable),
            PickerAnswer::Wait => return false,
            PickerAnswer::Share {
                sources,
                cursor_visible,
                remember,
            } => {
                for source in sources {
                    match source {
                        Picked::Output(name) => picker.selected_output(name.clone()),
                        Picked::Toplevel(identifier, (width, height)) => {
                            picker.selected_toplevel(identifier.clone(), *width, *height)
                        }
                        Picked::AllOutputs => picker.selected_all_outputs(),
                    }
                }
                picker.done((*cursor_visible).into(), (*remember).into());
            }
            PickerAnswer::Cancel(reason) => picker.cancelled(*reason),
        }
        true
    }
}

impl Skarn {
    /// Answers the pickers that wait with `answer`.
    pub fn answer_pickers(&mut self, answer: PickerAnswer) {
        for picker in std::mem::take(&mut self.pickers) {
            answer.send(&picker);
        }
    }

    /// How many pickers wait for an answer.
    pub fn waiting_pickers(&self) -> usize {
        self.pickers.len()
    }
}

/// An enum argument as the log names it.
fn enum_name<T: std::fmt::Debug>(value: WEnum<T>) -> String {
    match value {
        WEnum::Value(value) => format!("{value:?}"),
        WEnum::Unknown(raw) => format!("{raw:#x}"),
    }
}

/// A picker logs its configuration and is answered when shown.
impl Dispatch<SkarnScreencastPickerV1, ()> for Skarn {
    fn request(
        state: &mut Skarn,
        _client: &Client,
        picker: &SkarnScreencastPickerV1,
        request: skarn_screencast_picker_v1::Request,
        _data: &(),
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, Skarn>,
    ) {
        use skarn_screencast_picker_v1::Request;
        let line = match request {
            Request::SetApp { app_id, app_name } => format!("set_app {app_id:?} {app_name:?}"),
            Request::SetParentWindow { parent_window } => format!("set_parent_window {parent_window:?}"),
            Request::SetSourceTypes { types } => {
                let bits = match types {
                    WEnum::Value(types) => types.bits(),
                    WEnum::Unknown(raw) => raw,
                };
                format!("set_source_types {bits}")
            }
            Request::SetMultiple { multiple } => format!("set_multiple {multiple}"),
            Request::SetCursorVisible { visible } => format!("set_cursor_visible {visible}"),
            Request::SetPersist { mode, remember } => format!("set_persist {} {remember}", enum_name(mode)),
            Request::PreselectOutput { name } => format!("preselect_output {name}"),
            Request::PreselectToplevel { identifier } => format!("preselect_toplevel {identifier}"),
            Request::PreselectAllOutputs => "preselect_all_outputs".into(),
            Request::Show => {
                if !state.picker_answer.send(picker) {
                    state.pickers.push(picker.clone());
                }
                "show".into()
            }
            Request::Destroy => {
                state.pickers.retain(|known| known != picker);
                state.log("skarn_screencast_picker_v1.destroy".into());
                return;
            }
            _ => return,
        };
        state.log(format!("picker {line}"));
    }
}

/// The screenshot manager makes screenshot pickers, which are screencast pickers, and colour
/// pickers.
impl Dispatch<SkarnScreenshotManagerV1, ()> for Skarn {
    fn request(
        state: &mut Skarn,
        _client: &Client,
        _manager: &SkarnScreenshotManagerV1,
        request: skarn_screenshot_manager_v1::Request,
        _data: &(),
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, Skarn>,
    ) {
        use skarn_screenshot_manager_v1::Request;
        match request {
            Request::CreateScreenshotPicker { id } => {
                data_init.init(id, ());
                state.log("create_screenshot_picker".into());
            }
            Request::CreateColorPicker { id, parent_window } => {
                let picker = data_init.init(id, ());
                state.log(format!("create_color_picker {parent_window:?}"));
                if !state.color_answer.send(&picker) {
                    state.color_pickers.push(picker);
                }
            }
            Request::Destroy => state.log("skarn_screenshot_manager_v1.destroy".into()),
            request => panic!("the fake Skarn does not implement {request:?}"),
        }
    }
}

/// How the fake answers a colour picker once it is asked for.
#[derive(Clone, Debug, Default)]
pub enum ColorAnswer {
    /// `cancelled(unavailable)`, as Skarn does without an output.
    #[default]
    Unavailable,
    /// Not at all: the picker stays up until the test answers it
    /// ([`Skarn::answer_color_pickers`]) or the portal destroys it.
    Wait,
    /// The user clicked pixel (`x`, `y`) of output `output`.
    Pick { output: String, x: i32, y: i32 },
    /// The picker is cancelled for `reason`.
    Cancel(skarn_color_picker_v1::CancelReason),
}

impl ColorAnswer {
    /// Answers `picker` this way; returns false for [`ColorAnswer::Wait`], which does not.
    fn send(&self, picker: &SkarnColorPickerV1) -> bool {
        match self {
            ColorAnswer::Unavailable => picker.cancelled(skarn_color_picker_v1::CancelReason::Unavailable),
            ColorAnswer::Wait => return false,
            ColorAnswer::Pick { output, x, y } => picker.picked(output.clone(), *x, *y),
            ColorAnswer::Cancel(reason) => picker.cancelled(*reason),
        }
        true
    }
}

impl Skarn {
    /// Answers the colour pickers that wait with `answer`.
    pub fn answer_color_pickers(&mut self, answer: ColorAnswer) {
        for picker in std::mem::take(&mut self.color_pickers) {
            answer.send(&picker);
        }
    }

    /// How many colour pickers wait for an answer.
    pub fn waiting_color_pickers(&self) -> usize {
        self.color_pickers.len()
    }
}

impl Dispatch<SkarnColorPickerV1, ()> for Skarn {
    fn request(
        state: &mut Skarn,
        _client: &Client,
        picker: &SkarnColorPickerV1,
        request: skarn_color_picker_v1::Request,
        _data: &(),
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, Skarn>,
    ) {
        if let skarn_color_picker_v1::Request::Destroy = request {
            state.color_pickers.retain(|known| known != picker);
            state.log("skarn_color_picker_v1.destroy".into());
        }
    }
}

/// How the fake answers a remote session once it is asked for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RemoteAnswer {
    /// `denied(unavailable)`, as Skarn does without an output.
    #[default]
    Unavailable,
    /// Not at all: the dialog stays up until the test answers it ([`Skarn::answer_remotes`]) or
    /// the portal destroys the session.
    Wait,
    /// The user allowed it: `granted` with the devices asked for.
    Allow,
    /// The user refused: `denied(dismissed)`.
    Refuse,
}

/// Where a remote session of the fake stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RemotePhase {
    Asking,
    Granted,
    /// Denied or closed.
    Over,
}

/// One remote session the portal created.
struct RemoteSession {
    session: SkarnRemoteSessionV1,
    /// The devices it asked for.
    devices: Device,
    phase: RemotePhase,
}

impl RemoteSession {
    /// Answers the session with `answer`, if it still asks and `answer` is one.
    fn answer(&mut self, answer: RemoteAnswer) {
        if self.phase != RemotePhase::Asking {
            return;
        }
        self.phase = match answer {
            RemoteAnswer::Wait => return,
            RemoteAnswer::Allow => {
                self.session.granted(self.devices);
                RemotePhase::Granted
            }
            RemoteAnswer::Refuse => {
                self.session.denied(DenyReason::Dismissed);
                RemotePhase::Over
            }
            RemoteAnswer::Unavailable => {
                self.session.denied(DenyReason::Unavailable);
                RemotePhase::Over
            }
        };
    }
}

impl Skarn {
    /// Answers the remote sessions that wait with `answer`.
    pub fn answer_remotes(&mut self, answer: RemoteAnswer) {
        for remote in &mut self.remotes {
            remote.answer(answer);
        }
    }

    /// How many remote sessions wait for an answer.
    pub fn waiting_remotes(&self) -> usize {
        self.remotes
            .iter()
            .filter(|remote| remote.phase == RemotePhase::Asking)
            .count()
    }

    /// How many remote sessions control the seat.
    pub fn granted_remotes(&self) -> usize {
        self.remotes
            .iter()
            .filter(|remote| remote.phase == RemotePhase::Granted)
            .count()
    }

    /// Ends every allowed remote session, as the user does with the stop-sharing binding:
    /// `closed`, and the libei connections go.
    pub fn close_remotes(&mut self) {
        for remote in &mut self.remotes {
            if remote.phase == RemotePhase::Granted {
                remote.session.closed();
                remote.phase = RemotePhase::Over;
            }
        }
        self.eis_sockets.clear();
    }

    /// Writes `data` to the libei sockets handed out, for the test to find on the other end.
    pub fn eis_write(&mut self, data: &[u8]) {
        for socket in &mut self.eis_sockets {
            socket.write_all(data).unwrap();
        }
    }
}

/// The remote desktop manager makes remote sessions, which are answered as
/// [`Skarn::remote_answer`] says.
impl Dispatch<SkarnRemoteDesktopManagerV1, ()> for Skarn {
    fn request(
        state: &mut Skarn,
        _client: &Client,
        _manager: &SkarnRemoteDesktopManagerV1,
        request: skarn_remote_desktop_manager_v1::Request,
        _data: &(),
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, Skarn>,
    ) {
        use skarn_remote_desktop_manager_v1::Request;
        match request {
            Request::CreateSession {
                id,
                app_id,
                app_name,
                parent_window,
                devices,
            } => {
                let session = data_init.init(id, ());
                let devices = match devices {
                    WEnum::Value(devices) => devices,
                    WEnum::Unknown(bits) => Device::from_bits_truncate(bits),
                };
                state.log(format!(
                    "create_remote_session {app_id:?} {app_name:?} {parent_window:?} {}",
                    devices.bits()
                ));
                let mut remote = RemoteSession {
                    session,
                    devices,
                    phase: RemotePhase::Asking,
                };
                remote.answer(state.remote_answer);
                state.remotes.push(remote);
            }
            Request::Destroy => state.log("skarn_remote_desktop_manager_v1.destroy".into()),
            request => panic!("the fake Skarn does not implement {request:?}"),
        }
    }
}

/// Every input request is logged as it came; `connect_eis` is answered.
impl Dispatch<SkarnRemoteSessionV1, ()> for Skarn {
    fn request(
        state: &mut Skarn,
        _client: &Client,
        session: &SkarnRemoteSessionV1,
        request: skarn_remote_session_v1::Request,
        _data: &(),
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, Skarn>,
    ) {
        use skarn_remote_session_v1::{Axis, Request, State, Target};
        let state_name = |pressed: WEnum<State>| match pressed {
            WEnum::Value(State::Pressed) => "pressed",
            WEnum::Value(State::Released) => "released",
            _ => "?",
        };
        let target_name = |target: WEnum<Target>, name: &str| match target {
            WEnum::Value(Target::Output) => format!("output {name}"),
            WEnum::Value(Target::Toplevel) => format!("toplevel {name}"),
            WEnum::Value(Target::AllOutputs) => "all_outputs".to_owned(),
            _ => "?".to_owned(),
        };
        let line = match request {
            Request::Destroy => {
                state.remotes.retain(|remote| remote.session != *session);
                state.log("skarn_remote_session_v1.destroy".into());
                return;
            }
            Request::PointerMotion { dx, dy } => format!("pointer_motion {dx} {dy}"),
            Request::PointerMotionAbsolute { target, name, x, y } => {
                format!("pointer_motion_absolute {} {x} {y}", target_name(target, &name))
            }
            Request::PointerButton { button, state } => format!("pointer_button {button} {}", state_name(state)),
            Request::PointerAxis { dx, dy, finish } => format!("pointer_axis {dx} {dy} {finish}"),
            Request::PointerAxisDiscrete { axis, steps } => {
                let axis = match axis {
                    WEnum::Value(Axis::Vertical) => "vertical",
                    WEnum::Value(Axis::Horizontal) => "horizontal",
                    _ => "?",
                };
                format!("pointer_axis_discrete {axis} {steps}")
            }
            Request::KeyboardKeycode { keycode, state } => format!("keyboard_keycode {keycode} {}", state_name(state)),
            Request::KeyboardKeysym { keysym, state } => format!("keyboard_keysym {keysym} {}", state_name(state)),
            Request::TouchDown {
                target,
                name,
                slot,
                x,
                y,
            } => format!("touch_down {} {slot} {x} {y}", target_name(target, &name)),
            Request::TouchMotion {
                target,
                name,
                slot,
                x,
                y,
            } => format!("touch_motion {} {slot} {x} {y}", target_name(target, &name)),
            Request::TouchUp { slot } => format!("touch_up {slot}"),
            Request::ConnectEis => {
                let granted = state
                    .remotes
                    .iter()
                    .any(|remote| remote.session == *session && remote.phase == RemotePhase::Granted);
                if granted && state.remote_eis {
                    let (ours, theirs) = UnixStream::pair().unwrap();
                    session.eis(theirs.as_fd());
                    state.eis_sockets.push(ours);
                } else {
                    session.eis_unavailable();
                }
                "connect_eis".to_owned()
            }
            request => panic!("the fake Skarn does not implement {request:?}"),
        };
        state.log(format!("remote {line}"));
    }
}

impl Skarn {
    fn requests_contain(&self, line: &str) -> bool {
        self.log.lock().unwrap().iter().any(|request| request == line)
    }
}

/*
 * Global shortcuts
 */

/// Where a fake grab stands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GrabState {
    /// Not answered yet.
    Waiting,
    Registered,
    Rejected,
}

/// A shortcut grab of the portal.
pub struct Grab {
    resource: SkarnShortcutV1,
    pub app_id: String,
    pub shortcut_id: String,
    /// As asked for; the canonical form once registered.
    pub trigger: String,
    pub state: GrabState,
}

/// A trigger in Skarn's canonical form, and described for people; `None` when it does not
/// parse. A stand-in for Skarn's `parse_chord`: the modifiers in Skarn's order, a single-letter
/// key in lower case (upper case for people).
pub fn canonical(trigger: &str) -> Option<(String, String)> {
    let (modifiers, key) = trigger.rsplit_once('+').unwrap_or(("", trigger));
    if key.is_empty() || !key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return None;
    }
    let mut held = [false; 4];
    for modifier in modifiers.split('+').filter(|_| !modifiers.is_empty()) {
        let index = match modifier.to_ascii_lowercase().as_str() {
            "super" | "logo" => 0,
            "ctrl" | "control" => 1,
            "alt" => 2,
            "shift" => 3,
            _ => return None,
        };
        held[index] = true;
    }
    let names = ["Super", "Ctrl", "Alt", "Shift"];
    let spell = |key: String| {
        let mut parts: Vec<String> = names
            .iter()
            .zip(held)
            .filter(|(_, on)| *on)
            .map(|(name, _)| (*name).to_owned())
            .collect();
        parts.push(key);
        parts.join("+")
    };
    let single = key.len() == 1;
    let lower = if single {
        key.to_ascii_lowercase()
    } else {
        key.to_owned()
    };
    let upper = if single {
        key.to_ascii_uppercase()
    } else {
        key.to_owned()
    };
    Some((spell(lower), spell(upper)))
}

/// Whether an application may hold the canonical `trigger`: Super, Ctrl or Alt, or a key that
/// types nothing.
fn safe(trigger: &str) -> bool {
    let key = trigger.rsplit('+').next().unwrap_or_default();
    ["Super+", "Ctrl+", "Alt+"]
        .iter()
        .any(|modifier| trigger.contains(modifier))
        || (key.len() > 1 && key.starts_with('F') && key[1..].parse::<u32>().is_ok_and(|n| (1..=24).contains(&n)))
        || key.starts_with("XF86")
        || ["Print", "Pause", "Scroll_Lock"].contains(&key)
}

impl Skarn {
    /// Answers every grab that waits, as Skarn answers `register_shortcut`.
    pub fn answer_waiting_grabs(&mut self) {
        let shortcuts = self.setup.capabilities.contains(Capability::Shortcuts);
        for index in 0..self.grabs.len() {
            if self.grabs[index].state != GrabState::Waiting {
                continue;
            }
            let answer = if !shortcuts {
                Err(RejectReason::Unavailable)
            } else {
                match canonical(&self.grabs[index].trigger) {
                    None => Err(RejectReason::Invalid),
                    Some((trigger, _)) if !safe(&trigger) => Err(RejectReason::Unsafe),
                    Some((trigger, _)) if self.reserved.contains(&trigger) => Err(RejectReason::Reserved),
                    Some((trigger, _))
                        if self
                            .grabs
                            .iter()
                            .any(|grab| grab.state == GrabState::Registered && grab.trigger == trigger) =>
                    {
                        Err(RejectReason::Taken)
                    }
                    Some(described) => Ok(described),
                }
            };
            let grab = &mut self.grabs[index];
            match answer {
                Ok((trigger, description)) => {
                    grab.resource.registered(trigger.clone(), description);
                    grab.trigger = trigger;
                    grab.state = GrabState::Registered;
                }
                Err(reason) => {
                    grab.resource.rejected(reason);
                    grab.state = GrabState::Rejected;
                }
            }
        }
    }

    /// The grab of shortcut `shortcut_id` of `app_id`, registered.
    fn registered_grab(&self, app_id: &str, shortcut_id: &str) -> &Grab {
        self.grabs
            .iter()
            .find(|grab| {
                grab.app_id == app_id && grab.shortcut_id == shortcut_id && grab.state == GrabState::Registered
            })
            .unwrap_or_else(|| panic!("no registered grab of {app_id} {shortcut_id}"))
    }

    /// Presses the trigger of shortcut `shortcut_id` of `app_id` at `time` (CLOCK_MONOTONIC).
    pub fn press(&mut self, app_id: &str, shortcut_id: &str, time: Duration, token: Option<&str>) {
        let secs = time.as_secs();
        self.registered_grab(app_id, shortcut_id).resource.activated(
            (secs >> 32) as u32,
            secs as u32,
            time.subsec_nanos(),
            token.map(str::to_owned),
        );
    }

    /// Releases the trigger of shortcut `shortcut_id` of `app_id` at `time`.
    pub fn release(&mut self, app_id: &str, shortcut_id: &str, time: Duration) {
        let secs = time.as_secs();
        self.registered_grab(app_id, shortcut_id).resource.deactivated(
            (secs >> 32) as u32,
            secs as u32,
            time.subsec_nanos(),
        );
    }

    /// Gives `trigger` to one of Skarn's bindings, as a configuration reload does: the grabs
    /// that have it are rejected as reserved.
    pub fn reserve(&mut self, trigger: &str) {
        self.reserved.push(trigger.to_owned());
        for grab in &mut self.grabs {
            if grab.state == GrabState::Registered && grab.trigger == trigger {
                grab.resource.rejected(RejectReason::Reserved);
                grab.state = GrabState::Rejected;
            }
        }
    }

    /// The live grabs as `(app_id, shortcut_id, trigger, state)`, in the order they came.
    pub fn grabs(&self) -> Vec<(String, String, String, GrabState)> {
        self.grabs
            .iter()
            .map(|grab| {
                (
                    grab.app_id.clone(),
                    grab.shortcut_id.clone(),
                    grab.trigger.clone(),
                    grab.state.clone(),
                )
            })
            .collect()
    }

    /// Answers the shortcuts dialogs that wait with `answer`.
    pub fn answer_dialogs(&mut self, answer: DialogAnswer) {
        let shortcuts = self.setup.capabilities.contains(Capability::Shortcuts);
        for dialog in std::mem::take(&mut self.dialogs) {
            answer.send(&dialog, shortcuts);
        }
    }

    /// How many shortcuts dialogs wait for an answer.
    pub fn waiting_dialogs(&self) -> usize {
        self.dialogs.len()
    }
}

/// A grab logs its release.
impl Dispatch<SkarnShortcutV1, ()> for Skarn {
    fn request(
        state: &mut Skarn,
        _client: &Client,
        resource: &SkarnShortcutV1,
        request: skarn_shortcut_v1::Request,
        _data: &(),
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, Skarn>,
    ) {
        if let skarn_shortcut_v1::Request::Destroy = request {
            let Some(index) = state.grabs.iter().position(|grab| grab.resource == *resource) else {
                return;
            };
            let grab = state.grabs.remove(index);
            state.log(format!(
                "skarn_shortcut_v1.destroy {} {}",
                grab.app_id, grab.shortcut_id
            ));
        }
    }
}

/// One row of a fake shortcuts dialog.
#[derive(Clone, Debug)]
pub struct DialogRow {
    id: String,
    preferred: Option<String>,
    current: Option<String>,
}

/// How the fake answers a shortcuts dialog once it is shown.
#[derive(Clone, Debug, Default)]
pub enum DialogAnswer {
    /// `cancelled(unavailable)`, as Skarn does before it has the dialog.
    #[default]
    Unavailable,
    /// Not at all: the dialog stays up until the test answers it ([`Skarn::answer_dialogs`])
    /// or the portal destroys it.
    Wait,
    /// The user confirms the rows as they start (the current trigger, else the suggested one,
    /// else unassigned), with the triggers of these `(id, trigger)` changed ("" unassigns).
    Confirm(Vec<(String, String)>),
    /// The dialog is cancelled for `reason`.
    Cancel(skarn_shortcuts_dialog_v1::CancelReason),
}

impl DialogAnswer {
    /// The user confirms every row as it starts.
    pub fn confirm() -> Self {
        DialogAnswer::Confirm(Vec::new())
    }

    /// Answers `dialog` this way, or unavailable without the `shortcuts` capability; returns
    /// false for [`DialogAnswer::Wait`], which does not.
    fn send(&self, dialog: &SkarnShortcutsDialogV1, shortcuts: bool) -> bool {
        use skarn_shortcuts_dialog_v1::CancelReason;
        if !shortcuts {
            dialog.cancelled(CancelReason::Unavailable);
            return true;
        }
        match self {
            DialogAnswer::Unavailable => dialog.cancelled(CancelReason::Unavailable),
            DialogAnswer::Wait => return false,
            DialogAnswer::Confirm(changed) => {
                let rows = dialog.data::<Mutex<Vec<DialogRow>>>().unwrap().lock().unwrap().clone();
                for row in rows {
                    let starts = row
                        .current
                        .filter(|current| !current.is_empty())
                        .or(row.preferred)
                        .unwrap_or_default();
                    let trigger = changed
                        .iter()
                        .find(|(id, _)| *id == row.id)
                        .map_or(starts, |(_, trigger)| trigger.clone());
                    let (trigger, description) = canonical(&trigger).unwrap_or_default();
                    dialog.assigned(row.id, trigger, description);
                }
                dialog.done();
            }
            DialogAnswer::Cancel(reason) => dialog.cancelled(*reason),
        }
        true
    }
}

/// A shortcuts dialog logs its rows and is answered when shown.
impl Dispatch<SkarnShortcutsDialogV1, Mutex<Vec<DialogRow>>> for Skarn {
    fn request(
        state: &mut Skarn,
        _client: &Client,
        dialog: &SkarnShortcutsDialogV1,
        request: skarn_shortcuts_dialog_v1::Request,
        rows: &Mutex<Vec<DialogRow>>,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, Skarn>,
    ) {
        use skarn_shortcuts_dialog_v1::Request;
        let line = match request {
            Request::AddShortcut {
                shortcut_id,
                description,
                preferred_trigger,
                current_trigger,
                flags,
            } => {
                let new = match flags {
                    WEnum::Value(flags) => flags.contains(RowFlags::New),
                    WEnum::Unknown(raw) => raw & 1 != 0,
                };
                let line = format!(
                    "add_shortcut {shortcut_id} {description:?} {preferred_trigger:?} {current_trigger:?}{}",
                    if new { " new" } else { "" }
                );
                rows.lock().unwrap().push(DialogRow {
                    id: shortcut_id,
                    preferred: preferred_trigger,
                    current: current_trigger,
                });
                line
            }
            Request::Show => {
                let shortcuts = state.setup.capabilities.contains(Capability::Shortcuts);
                if !state.dialog_answer.send(dialog, shortcuts) {
                    state.dialogs.push(dialog.clone());
                }
                "show".into()
            }
            Request::Destroy => {
                state.dialogs.retain(|known| known != dialog);
                state.log("skarn_shortcuts_dialog_v1.destroy".into());
                return;
            }
            _ => return,
        };
        state.log(format!("dialog {line}"));
    }
}

/*
 * Dialog clients
 */

/// Destroying a dialog client's object ends its parent relationship; the client stays.
impl Dispatch<SkarnPortalDialogV1, ()> for Skarn {
    fn request(
        state: &mut Skarn,
        _client: &Client,
        dialog: &SkarnPortalDialogV1,
        request: skarn_portal_dialog_v1::Request,
        _data: &(),
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, Skarn>,
    ) {
        if let skarn_portal_dialog_v1::Request::Destroy = request {
            state.dialog_clients.retain(|(known, _)| known != dialog);
            state.log("skarn_portal_dialog_v1.destroy".into());
        }
    }
}

/*
 * Notifications
 */

/// A notification the fake sends, as `skarn_notifier_v1.notify` carries it.
#[derive(Clone, Debug)]
pub struct Notification {
    pub app_name: String,
    pub app_icon: String,
    pub summary: String,
    pub body: String,
    pub image: String,
    pub file: String,
    pub actions: skarn_notifier_v1::Action,
    pub urgency: skarn_notifier_v1::Urgency,
    pub timeout: i32,
}

impl Notification {
    /// What Skarn sends for a screenshot saved as `file` and copied: both actions, the file as
    /// the image, as 03 §13.1 has it.
    pub fn saved(file: &str) -> Self {
        let name = std::path::Path::new(file).file_name().unwrap().to_string_lossy();
        Notification {
            app_name: "Screenshot".into(),
            app_icon: "applets-screenshooter".into(),
            summary: "Screenshot copied".into(),
            body: format!("Saved as {name}"),
            image: file.into(),
            file: file.into(),
            actions: skarn_notifier_v1::Action::Open | skarn_notifier_v1::Action::ShowInFolder,
            urgency: skarn_notifier_v1::Urgency::Normal,
            timeout: -1,
        }
    }
}

impl Skarn {
    /// Sends `notification` to the newest bound notifier, as Skarn does, and returns its serial.
    pub fn notify(&mut self, notification: Notification) -> u32 {
        let (notifier, serial) = self
            .notifiers
            .last_mut()
            .expect("the portal bound no skarn_notifier_v1");
        *serial += 1;
        notifier.notify(
            *serial,
            notification.app_name,
            notification.app_icon,
            notification.summary,
            notification.body,
            notification.image,
            notification.file,
            notification.actions,
            notification.urgency,
            notification.timeout,
        );
        *serial
    }
}

impl GlobalDispatch<SkarnNotifierV1, ()> for Skarn {
    fn bind(
        state: &mut Skarn,
        _dh: &DisplayHandle,
        _client: &Client,
        resource: New<SkarnNotifierV1>,
        _data: &(),
        data_init: &mut DataInit<'_, Skarn>,
    ) {
        let notifier = data_init.init(resource, ());
        state.log(format!("bind skarn_notifier_v1 {}", notifier.version()));
        state.notifiers.push((notifier, 0));
    }
}

/// The portal's answers are logged: `sent N`, `failed N reason`.
impl Dispatch<SkarnNotifierV1, ()> for Skarn {
    fn request(
        state: &mut Skarn,
        _client: &Client,
        notifier: &SkarnNotifierV1,
        request: skarn_notifier_v1::Request,
        _data: &(),
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, Skarn>,
    ) {
        use skarn_notifier_v1::Request;
        match request {
            Request::Sent { serial } => state.log(format!("sent {serial}")),
            Request::Failed { serial, reason } => state.log(format!("failed {serial} {reason}")),
            Request::Destroy => {
                state.notifiers.retain(|(known, _)| known != notifier);
                state.log("skarn_notifier_v1.destroy".into());
            }
            request => panic!("the fake Skarn does not implement {request:?}"),
        }
    }
}
